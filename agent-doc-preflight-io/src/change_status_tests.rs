use super::*;
use std::cell::RefCell;

const MR: &str = "https://gitlab.example.com/platform/core/-/merge_requests/7";

fn request(iid: u64) -> GitlabMergeRequest {
    GitlabMergeRequest {
        host: "gitlab.example.com".to_string(),
        project: "platform/core".to_string(),
        iid,
    }
}

#[test]
fn prstatusmarker_parses_gitlab_states() {
    assert_eq!(
        parse_gitlab_merge_request_state(r#"{"iid":7,"state":"opened"}"#),
        Some(UpstreamState::Open)
    );
    assert_eq!(
        parse_gitlab_merge_request_state(r#"{"state":"locked"}"#),
        Some(UpstreamState::Open)
    );
    assert_eq!(
        parse_gitlab_merge_request_state(r#"{"state":"merged"}"#),
        Some(UpstreamState::Merged)
    );
    assert_eq!(
        parse_gitlab_merge_request_state(r#"{"state":"closed"}"#),
        Some(UpstreamState::Closed)
    );
    assert_eq!(
        parse_gitlab_merge_request_state(r#"{"message":"401"}"#),
        None
    );
    assert_eq!(parse_gitlab_merge_request_state("not json"), None);
}

#[test]
fn prstatusmarker_gitlab_refresh_is_bounded_and_never_erases_a_known_state() {
    let dir = tempfile::tempdir().unwrap();
    let wanted: BTreeSet<GitlabMergeRequest> = (1..=6).map(request).collect();
    let calls = RefCell::new(0);
    let open = |_: &GitlabMergeRequest| {
        *calls.borrow_mut() += 1;
        Some(UpstreamState::Open)
    };
    let report = refresh_gitlab_status(dir.path(), &wanted, 100, 4, PASS_BUDGET, &open).unwrap();
    assert_eq!(report.calls, 4);
    assert_eq!(report.deferred, 2);
    assert_eq!(*calls.borrow(), 4);
    assert_eq!(report.next_due, Some(0), "two were never looked up");

    // The rest are due now; the observed ones wait for the open TTL.
    let report = refresh_gitlab_status(dir.path(), &wanted, 101, 4, PASS_BUDGET, &open).unwrap();
    assert_eq!(report.calls, 2);
    assert_eq!(report.next_due, Some(100 + OPEN_TTL_SECS));

    // A failed lookup keeps the cached state and only defers the retry.
    let failed = |_: &GitlabMergeRequest| None;
    let later = 100 + OPEN_TTL_SECS;
    let report =
        refresh_gitlab_status(dir.path(), &wanted, later, 4, PASS_BUDGET, &failed).unwrap();
    assert_eq!(report.failed.len(), 4);
    let cache = load(dir.path());
    assert_eq!(cache.gitlab_state(&request(1)), Some(UpstreamState::Open));

    // A terminal state is never looked up again.
    let merged = |_: &GitlabMergeRequest| Some(UpstreamState::Merged);
    let much_later = later + FAILED_LOOKUP_TTL_SECS + OPEN_TTL_SECS;
    refresh_gitlab_status(dir.path(), &wanted, much_later, 8, PASS_BUDGET, &merged).unwrap();
    let report = refresh_gitlab_status(
        dir.path(),
        &wanted,
        much_later * 2,
        8,
        PASS_BUDGET,
        &|_: &GitlabMergeRequest| panic!("terminal requests are not looked up"),
    )
    .unwrap();
    assert_eq!(report.calls, 0);
    assert_eq!(report.next_due, None);
}

#[test]
fn prstatusmarker_markers_come_from_the_cache_alone() {
    let pr = "https://github.com/o/r/pull/5";
    let content = format!(
        "<!-- agent:queue -->\n- {pr}\n  - %% title %%\n- {MR}\n  - #review\n<!-- /agent:queue -->\n"
    );
    let mut cache = UpstreamStateCache::default();
    assert_eq!(
        status_markers_for(&cache, &content),
        None,
        "nothing observed: no marker"
    );
    cache.record_gitlab(&request(7), Some(UpstreamState::Merged), 10);
    let (next, urls) = status_markers_for(&cache, &content).expect("gitlab marked");
    assert_eq!(urls, vec![format!("{MR}=merged")]);
    assert!(next.contains(&format!("- {MR}\n  - %% merged %%\n  - #review\n")));
    assert!(next.contains(&format!("- {pr}\n  - %% title %%\n- ")));
    assert_eq!(
        gitlab_wanted(&[(PathBuf::from("d.md"), content)]),
        [request(7)].into_iter().collect()
    );
}
