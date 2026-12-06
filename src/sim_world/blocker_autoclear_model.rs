//! `#prblockerautoclear` SimWorld: a queue row `⛔` behind an external pull
//! request runs once that pull request merges, with no operator prompt.
//!
//! The live miss (sdk-dev.md, 2026-12-06): `#448` waited on `#pr461`. The
//! controller's scheduled upstream refresh cached `merged`, but blocker
//! settlement and dispatch ran only inside an admitted turn, so the row stayed
//! `⛔` until someone started one.
//!
//! The scenario drives the PRODUCTION pieces: the scheduled refresh
//! (`agent_doc_preflight_io::upstream_state::refresh_project_upstreams`) and
//! its settlement step (`settle_observed_blockers`), the queue's blocker
//! derivation (`agent_doc_queue::queue_blocked`), the controller idle wake's
//! cheap evidence and wake projection
//! (`agent_doc_queue_io::subagent_pool::{dispatch_settle_pending,
//! pool_heartbeat_wake_for_content}`), and the tick's pure decision
//! (`agent_doc_controller::pool_heartbeat::pool_heartbeat_decision`). Only
//! GitHub, the owner pane, and the delivered-wake receipt are simulated.
//!
//! Invariants:
//! - an open blocker settles nothing and wakes nothing;
//! - the refresh that caches `merged` writes the settlement marker, the row
//!   is no longer blocked, and the wake is recorded;
//! - a busy owner pane receives no trigger; an idle one receives exactly one,
//!   and an unchanged head set never triggers twice;
//! - a later refresh settles nothing again, and once the head is claimed the
//!   wake record is dropped.

use std::path::{Path, PathBuf};

use agent_doc_answer_ledger::graph::{GithubUpstream, UpstreamState};
use agent_doc_controller::pool_heartbeat::{
    POOL_HEARTBEAT_MIN_ATTEMPT_INTERVAL_SECS, PoolHeartbeatDecision, PoolHeartbeatObservation,
    pool_heartbeat_decision,
};
use agent_doc_preflight_io::upstream_state;
use agent_doc_queue::queue_blocked::QueueBlockers;
use agent_doc_queue_io::subagent_pool::{dispatch_settle_pending, pool_heartbeat_wake_for_content};

const ROW: &str = "do [#promote]";
const DOC: &str = concat!(
    "---\nsession: sid\nagent_doc_format: template\n---\n\n",
    "## Queue\n\n",
    "<!-- agent:queue subagents=2 go -->\n",
    "- do [#promote]\n",
    "<!-- /agent:queue -->\n\n",
    "## Backlog\n\n",
    "<!-- agent:backlog -->\n",
    "- [ ] [#promote] Promote dev to main. (stays open: blocked behind #pr461; ",
    "waiting on https://github.com/o/r/pull/461 to merge)\n",
    "<!-- /agent:backlog -->\n",
);

/// The owner pane and the controller's delivered-wake receipt.
#[derive(Default)]
struct Pane {
    busy: bool,
    triggers: usize,
    receipt: Option<String>,
}

/// One controller idle tick for `file`, as the production tick decides it:
/// the cheap evidence first, then the wake projection over the current text,
/// then the pure decision. A dispatch is one trigger into the pane.
fn tick(file: &Path, pane: &mut Pane) {
    if !dispatch_settle_pending(file) {
        return;
    }
    let content = std::fs::read_to_string(file).unwrap();
    let Some(wake) = pool_heartbeat_wake_for_content(file, &content).unwrap() else {
        return;
    };
    let decision = pool_heartbeat_decision(
        PoolHeartbeatObservation {
            delivered: pane.receipt.as_deref() == Some(wake.fingerprint.as_str()),
            queue_paused: false,
            loop_owns_drain: false,
            pane_busy: pane.busy,
            secs_since_last_attempt: None,
        },
        POOL_HEARTBEAT_MIN_ATTEMPT_INTERVAL_SECS,
    );
    if decision == PoolHeartbeatDecision::Dispatch {
        pane.triggers += 1;
        pane.receipt = Some(wake.fingerprint);
    }
}

fn scheduled_pass(root: &Path, file: &Path, now: u64, state: UpstreamState) -> Vec<String> {
    let documents = vec![(file.to_path_buf(), std::fs::read_to_string(file).unwrap())];
    let lookup = |batch: &[GithubUpstream]| vec![Some(state); batch.len()];
    upstream_state::refresh_project_upstreams(root, &documents, now, &lookup).unwrap();
    upstream_state::settle_observed_blockers(&documents)
        .into_iter()
        .flat_map(|(settled, ids)| {
            assert_eq!(settled, file);
            ids
        })
        .collect()
}

fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    let file = root.join("sdk-dev.md");
    std::fs::write(&file, DOC).unwrap();
    (dir, root, file)
}

#[test]
fn a_merged_blocker_settles_and_wakes_the_idle_owner_once() {
    let (_dir, root, file) = project();
    assert!(
        QueueBlockers::from_content(DOC).blocks_row(ROW),
        "⛔ to start"
    );
    let mut pane = Pane::default();

    // The pull request is still open: nothing settles, nothing wakes.
    assert!(scheduled_pass(&root, &file, 1_000, UpstreamState::Open).is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DOC);
    assert!(!dispatch_settle_pending(&file));
    tick(&file, &mut pane);
    assert_eq!(pane.triggers, 0);

    // The next due refresh caches `merged`: the marker is written and the
    // row is released, with no turn admitted.
    let merged_at = 1_000 + upstream_state::OPEN_TTL_SECS;
    assert_eq!(
        scheduled_pass(&root, &file, merged_at, UpstreamState::Merged),
        vec!["pr461".to_string()]
    );
    let settled = std::fs::read_to_string(&file).unwrap();
    assert!(
        settled.contains("<!-- agent-doc:blocker-settled pr461 -->"),
        "{settled}"
    );
    assert!(
        !QueueBlockers::from_content(&settled).blocks_row(ROW),
        "📥 again"
    );
    assert!(dispatch_settle_pending(&file), "the wake is recorded");

    // A busy owner pane is never typed into; its turn dispatches the head.
    pane.busy = true;
    tick(&file, &mut pane);
    assert_eq!(pane.triggers, 0, "none to a busy pane");

    // Idle: exactly one trigger, and never a second for the same head set.
    pane.busy = false;
    tick(&file, &mut pane);
    assert_eq!(pane.triggers, 1, "one trigger to the idle owner");
    tick(&file, &mut pane);
    tick(&file, &mut pane);
    assert_eq!(pane.triggers, 1, "none twice");

    // A later scheduled pass finds nothing left to settle.
    assert!(scheduled_pass(&root, &file, merged_at + 60, UpstreamState::Merged).is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), settled);

    // The woken coordinator dispatches the head: the wake has nothing left to
    // deliver, so its record is dropped and the tick stops reading the text.
    let (_, claim) =
        agent_doc_queue_io::queue_claim::claim(&file, ROW, "subagent:promote", 7_200).unwrap();
    agent_doc_queue_io::queue_claim::start_attempt(
        &file,
        ROW,
        "subagent:promote",
        "worker:subagent:promote",
        7_200,
        claim.generation,
    )
    .unwrap();
    tick(&file, &mut pane);
    assert!(!dispatch_settle_pending(&file), "the record is dropped");
    assert_eq!(pane.triggers, 1);
}
