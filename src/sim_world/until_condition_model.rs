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
use agent_doc_queue::until_condition::{CiState, ProbeObservation, UntilProbe, parse_instant};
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

// `#untilcondition` follow-up: the probe kinds. Each condition's observation
// comes from the scheduled refresh's probe step
// (`agent_doc_preflight_io::until_probe::refresh_condition_probes`), fed by a
// simulated GitHub, in the same pass as the upstream observer.

const REPLY: &str = "do [#reply]";
const SHIP: &str = "do [#ship]";
const ANNOUNCE: &str = "do [#announce]";
const PROBE_DOC: &str = concat!(
    "---\nsession: sid\nagent_doc_format: template\n---\n\n",
    "## Queue\n\n",
    "<!-- agent:queue subagents=3 go -->\n",
    "- do [#reply]\n",
    "- do [#ship]\n",
    "- do [#announce]\n",
    "<!-- /agent:queue -->\n\n",
    "## Backlog\n\n",
    "<!-- agent:backlog -->\n",
    "- [ ] [#reply] Answer the maintainer. ",
    "until=issue:comment-after:https://github.com/o/r/issues/12@2026-12-06T15:00Z\n",
    "- [ ] [#ship] Ship it. (stays open: until ci:green o/r@main)\n",
    "- [ ] [#announce] Announce the wheel. until=release:asset:o/r@v1.2.0:*.whl\n",
    "<!-- /agent:backlog -->\n",
);

/// What the simulated GitHub reports for each probe.
#[derive(Clone)]
struct ProbeWorld {
    latest_comment: Option<u64>,
    ci: CiState,
    release_assets: Option<Vec<String>>,
}

fn probe_project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    let file = root.join("agent-doc-bugs.md");
    std::fs::write(&file, PROBE_DOC).unwrap();
    (dir, root, file)
}

/// One scheduled refresh at `now` against `world`: the upstream observer
/// (the issue stays open), the probe step, and settlement. Returns the ids
/// settled, the probe keys looked up, and the next due instant the probe
/// step reports.
fn probe_pass(
    root: &Path,
    file: &Path,
    now: u64,
    world: &ProbeWorld,
) -> (Vec<String>, Vec<String>, Option<u64>) {
    let documents = vec![(file.to_path_buf(), std::fs::read_to_string(file).unwrap())];
    let upstream = |batch: &[GithubUpstream]| vec![Some(UpstreamState::Open); batch.len()];
    upstream_state::refresh_project_upstreams(root, &documents, now, &upstream).unwrap();
    let looked_up = RefCell::new(Vec::new());
    let probe = |batch: &[UntilProbe]| {
        looked_up
            .borrow_mut()
            .extend(batch.iter().map(UntilProbe::key));
        batch
            .iter()
            .map(|probe| {
                Some(match probe {
                    UntilProbe::IssueComments(_) => ProbeObservation::LatestComment {
                        at: world.latest_comment,
                    },
                    UntilProbe::CiStatus { .. } => ProbeObservation::Ci {
                        state: world.ci,
                        commit: Some("0123456789abcdef".to_string()),
                    },
                    UntilProbe::ReleaseAssets { .. } => ProbeObservation::Release {
                        assets: world.release_assets.clone(),
                    },
                })
            })
            .collect()
    };
    let report = agent_doc_preflight_io::until_probe::refresh_condition_probes(
        root, &documents, now, &probe,
    )
    .unwrap();
    let settled = upstream_state::settle_observed_blockers_at(&documents, now)
        .into_iter()
        .flat_map(|(settled, ids)| {
            assert_eq!(settled, file);
            ids
        })
        .collect();
    (settled, looked_up.into_inner(), report.next_due)
}

#[test]
fn probe_conditions_are_observed_by_the_scheduled_refresh_and_release_their_rows() {
    let (_dir, root, file) = probe_project();
    let after = parse_instant("2026-12-06T15:00Z").unwrap();
    let start = blockers(&file);
    for (row, label) in [
        (REPLY, "until-issue-comment-after"),
        (SHIP, "until-ci-green"),
        (ANNOUNCE, "until-release-asset"),
    ] {
        assert_eq!(
            start.blockers_for_row(row),
            Some(&[label.to_string()][..]),
            "{row}"
        );
    }
    assert!(
        ["reply", "ship", "announce"]
            .iter()
            .all(|id| start.deferred_ids().contains(*id)),
        "quiescent: no drain, no dispatch, closeout admitted"
    );

    // All false: every probe is looked up once, nothing is written or woken.
    let mut world = ProbeWorld {
        latest_comment: Some(after - 600),
        ci: CiState::Pending,
        release_assets: None,
    };
    let t0 = after + 60;
    let (settled, looked_up, next_due) = probe_pass(&root, &file, t0, &world);
    assert!(settled.is_empty());
    assert_eq!(
        looked_up,
        vec![
            "comments:o/r#12".to_string(),
            "ci:o/r@main".to_string(),
            "release:o/r@v1.2.0".to_string(),
        ]
    );
    assert_eq!(next_due, Some(t0 + upstream_state::GATING_OPEN_TTL_SECS));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), PROBE_DOC);
    assert!(!dispatch_settle_pending(&file));

    // Before the TTL nothing is looked up again, even if GitHub changed.
    world.ci = CiState::Success;
    let (settled, looked_up, _) = probe_pass(&root, &file, t0 + 60, &world);
    assert!(settled.is_empty() && looked_up.is_empty());

    // Due again: the comment and the green run are observed; those two rows
    // are released with their evidence, the release row still waits.
    world.latest_comment = Some(after + 1);
    let t1 = t0 + upstream_state::GATING_OPEN_TTL_SECS;
    let (settled, looked_up, _) = probe_pass(&root, &file, t1, &world);
    assert_eq!(looked_up.len(), 3);
    assert_eq!(
        settled,
        vec!["until:reply".to_string(), "until:ship".to_string()]
    );
    let text = std::fs::read_to_string(&file).unwrap();
    for marker in [
        "<!-- agent-doc:until-met reply issue:comment-after:https://github.com/o/r/issues/12@2026-12-06T15:00:00Z comment@2026-12-06T15:00:01Z -->".to_string(),
        format!(
            "<!-- agent-doc:until-met ship ci:green:o/r@main success:0123456789ab@{} -->",
            agent_doc_queue::until_condition::format_utc(t1)
        ),
    ] {
        assert!(text.contains(&marker), "{marker}\n{text}");
    }
    let now_blocked = blockers(&file);
    assert!(!now_blocked.blocks_row(REPLY) && !now_blocked.blocks_row(SHIP));
    assert!(now_blocked.blocks_row(ANNOUNCE));
    assert!(dispatch_settle_pending(&file), "the wake is recorded");
    assert!(
        pool_heartbeat_wake_for_content(&file, &text)
            .unwrap()
            .is_some(),
        "the released heads are offered to the idle owner"
    );

    // The release is published: only its probe is still watched.
    world.release_assets = Some(vec![
        "agent-doc.tar.gz".to_string(),
        "agent_doc-1.2.0-py3-none-any.whl".to_string(),
    ]);
    let t2 = t1 + upstream_state::GATING_OPEN_TTL_SECS;
    let (settled, looked_up, _) = probe_pass(&root, &file, t2, &world);
    assert_eq!(looked_up, vec!["release:o/r@v1.2.0".to_string()]);
    assert_eq!(settled, vec!["until:announce".to_string()]);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(&format!(
            "<!-- agent-doc:until-met announce release:asset:o/r@v1.2.0:*.whl asset:agent_doc-1.2.0-py3-none-any.whl@{} -->",
            agent_doc_queue::until_condition::format_utc(t2)
        )),
        "{text}"
    );
    assert!(blockers(&file).is_empty(), "every row is 📥");

    // Nothing is left to look up or settle.
    let t3 = t2 + upstream_state::GATING_OPEN_TTL_SECS;
    let (settled, looked_up, next_due) = probe_pass(&root, &file, t3, &world);
    assert!(settled.is_empty() && looked_up.is_empty());
    assert_eq!(next_due, None, "no condition needs a probe");
    assert!(
        upstream_state::load(&root).conditions.is_empty(),
        "met probes leave the cache"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
}

/// `#untilcondition` regression (agent-doc-bugs.md, 2026-12-19): PR 534 was
/// observed `open` at 11:25:40Z and merged at 11:37:28Z, but the gated rows
/// stayed `⛔ until-pr-merged` until 11:55:41Z, because a gating artifact was
/// re-polled on the audit watch set's 30-minute `OPEN_TTL_SECS` like any other
/// citation. (PR 536 looked instant only because its TTL happened to expire
/// three minutes after it merged.) An `make install` recycle of the
/// controller at 11:42Z re-armed the timer; it did not cause the delay.
///
/// The scenario drives the production refresh, settlement, and the
/// controller's re-arm rule (`next_upstream_refresh`, plus the first-run delay
/// a restarted scheduler arms) on a simulated clock, and pins the bound:
/// - without a recycle, a merge is settled at most `GATING_OPEN_TTL_SECS`
///   after it happens;
/// - with a controller recycle in the window, at most
///   `GATING_OPEN_TTL_SECS + UPSTREAM_REFRESH_FIRST_DELAY_SECS`;
/// - an artifact only cited as audit work keeps the 30-minute TTL, so the
///   short cadence costs one batched call per pass for the gating set only.
#[test]
fn a_gated_merge_is_observed_within_the_gating_ttl_even_across_a_recycle() {
    use agent_doc_controller_io::queue_scheduler::{
        UPSTREAM_REFRESH_FIRST_DELAY_SECS, next_upstream_refresh,
    };
    const GATED_DOC: &str = concat!(
        "---\nsession: sid\nagent_doc_format: template\n---\n\n",
        "## Queue\n\n",
        "<!-- agent:queue subagents=2 go -->\n",
        "- do [#wait-pr534]\n",
        "<!-- /agent:queue -->\n\n",
        "## Backlog\n\n",
        "<!-- agent:backlog -->\n",
        "- [ ] [#wait-pr534] Rebase after it lands. ",
        "(stays open: until pr:merged:https://github.com/o/r/pull/534; waiting on it to merge)\n",
        "- [ ] [#audit] Track https://github.com/o/r/pull/538 for the audit pass.\n",
        "<!-- /agent:backlog -->\n",
    );
    let gated = GithubUpstream::pull_request("o", "r", 534);
    let audit = GithubUpstream::pull_request("o", "r", 538);
    for recycle in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("agent-doc-bugs.md");
        std::fs::write(&file, GATED_DOC).unwrap();
        assert!(blockers(&file).blocks_row("do [#wait-pr534]"));

        let t0: u64 = 1_797_679_540; // 11:25:40Z: both observed open.
        let merged_at = t0 + 708; // 11:37:28Z
        let recycle_at = t0 + 710; // the install recycle lands after the merge
        let mut armed = t0;
        let mut recycled = false;
        let mut audit_lookups = 0usize;
        let mut settled_at = None;
        while armed <= t0 + 2 * upstream_state::OPEN_TTL_SECS {
            if recycle && !recycled && armed > recycle_at {
                // A restarted controller's scheduler arms a fresh graph.
                recycled = true;
                armed = recycle_at + UPSTREAM_REFRESH_FIRST_DELAY_SECS;
            }
            let now = armed;
            let state = |upstream: &GithubUpstream| {
                if *upstream == gated && now >= merged_at {
                    UpstreamState::Merged
                } else {
                    UpstreamState::Open
                }
            };
            let documents = vec![(file.clone(), std::fs::read_to_string(&file).unwrap())];
            let looked_up = RefCell::new(Vec::new());
            let lookup = |batch: &[GithubUpstream]| {
                looked_up.borrow_mut().extend(batch.iter().cloned());
                batch.iter().map(|upstream| Some(state(upstream))).collect()
            };
            let report =
                upstream_state::refresh_project_upstreams(&root, &documents, now, &lookup).unwrap();
            audit_lookups += looked_up.borrow().iter().filter(|u| **u == audit).count();
            let settled = upstream_state::settle_observed_blockers_at(&documents, now);
            if settled
                .iter()
                .any(|(_, ids)| ids.contains(&"until:wait-pr534".to_string()))
            {
                settled_at = Some(now);
                break;
            }
            armed = next_upstream_refresh(now, report.next_due);
        }
        let settled_at = settled_at.expect("the merge is observed");
        let bound = if recycle {
            upstream_state::GATING_OPEN_TTL_SECS + UPSTREAM_REFRESH_FIRST_DELAY_SECS
        } else {
            upstream_state::GATING_OPEN_TTL_SECS
        };
        assert!(
            settled_at - merged_at <= bound,
            "recycle={recycle}: settled {}s after the merge, bound {bound}s",
            settled_at - merged_at
        );
        assert!(!blockers(&file).blocks_row("do [#wait-pr534]"), "📥 again");
        assert!(dispatch_settle_pending(&file), "the wake is recorded");
        assert_eq!(
            audit_lookups, 1,
            "recycle={recycle}: the audit-only citation keeps the 30-minute TTL"
        );
    }
}

/// `#untilcondition`: a row held only by its OWN `until=pr:merged` token (no
/// tracked item names it: a hand-back follow-up minted under a closed
/// `[#wait-…]` link) is on the gating re-poll list too. The scheduled refresh
/// counts it as gating, re-arms within `GATING_OPEN_TTL_SECS`, and settles
/// the merge under the row's gate id within that bound.
#[test]
fn a_row_gated_only_by_its_own_token_is_re_polled_on_the_gating_ttl() {
    use agent_doc_controller_io::queue_scheduler::next_upstream_refresh;
    const ROW: &str = "[#wait-pr536] follow-up: agent: merge PR 538 once PR 534 has landed. until=pr:merged:https://github.com/o/r/pull/534 [#q-8825029964d8]";
    const ROW_DOC: &str = concat!(
        "---\nsession: sid\nagent_doc_format: template\n---\n\n",
        "<!-- agent-doc:until-met wait-pr536 pr:merged:https://github.com/o/r/pull/536 merged@2026-12-19T07:42:25Z -->\n\n",
        "## Queue\n\n",
        "<!-- agent:queue subagents=2 go -->\n",
        "- [#wait-pr536] follow-up: agent: merge PR 538 once PR 534 has landed. until=pr:merged:https://github.com/o/r/pull/534 [#q-8825029964d8]\n",
        "<!-- /agent:queue -->\n\n",
        "## Backlog\n\n",
        "<!-- agent:backlog -->\n",
        "- [x] [#wait-pr536] Run the rebase row. ",
        "(stays open: until pr:merged:https://github.com/o/r/pull/536; waiting on it to merge)\n",
        "<!-- /agent:backlog -->\n",
    );
    let gated = GithubUpstream::pull_request("o", "r", 534);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    let file = root.join("agent-doc-bugs.md");
    std::fs::write(&file, ROW_DOC).unwrap();
    assert!(blockers(&file).blocks_row(ROW), "its own token holds it");
    assert!(
        !blockers(&file).tracked_item_blocks_row(ROW),
        "no tracked item does"
    );
    assert_eq!(
        upstream_state::gating_upstreams(ROW_DOC),
        [gated.clone()].into_iter().collect(),
        "the row's own condition is a gating artifact"
    );

    let t0: u64 = 1_797_679_540;
    let merged_at = t0 + 708;
    let mut armed = t0;
    let mut settled_at = None;
    let mut lookups = 0usize;
    while armed <= t0 + 2 * upstream_state::OPEN_TTL_SECS {
        let now = armed;
        let documents = vec![(file.clone(), std::fs::read_to_string(&file).unwrap())];
        let looked_up = RefCell::new(Vec::new());
        let lookup = |batch: &[GithubUpstream]| {
            looked_up.borrow_mut().extend(batch.iter().cloned());
            batch
                .iter()
                .map(|upstream| {
                    Some(if *upstream == gated && now >= merged_at {
                        UpstreamState::Merged
                    } else {
                        UpstreamState::Open
                    })
                })
                .collect()
        };
        let report =
            upstream_state::refresh_project_upstreams(&root, &documents, now, &lookup).unwrap();
        lookups += looked_up.borrow().iter().filter(|u| **u == gated).count();
        let settled = upstream_state::settle_observed_blockers_at(&documents, now);
        if settled
            .iter()
            .any(|(_, ids)| ids.contains(&"until:q-8825029964d8".to_string()))
        {
            settled_at = Some(now);
            break;
        }
        assert_eq!(report.gating, 1, "the row's PR is counted as gating");
        assert!(
            report
                .next_due
                .is_some_and(|due| due <= now + upstream_state::GATING_OPEN_TTL_SECS),
            "re-armed on the gating TTL: {:?}",
            report.next_due
        );
        armed = next_upstream_refresh(now, report.next_due);
    }
    let settled_at = settled_at.expect("the merge is observed");
    assert!(
        settled_at - merged_at <= upstream_state::GATING_OPEN_TTL_SECS,
        "settled {}s after the merge",
        settled_at - merged_at
    );
    assert!(lookups > 1, "re-polled, not observed once");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("<!-- agent-doc:until-met q-8825029964d8 pr:merged:https://github.com/o/r/pull/534 merged@"),
        "{text}"
    );
    assert!(!blockers(&file).blocks_row(ROW), "📥 again");
}
