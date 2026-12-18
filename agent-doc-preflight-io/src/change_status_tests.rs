use super::*;
use agent_doc_answer_ledger::graph::UpstreamState;
use std::cell::RefCell;

const MR: &str = "https://gitlab.example.com/platform/core/-/merge_requests/7";
const PR: &str = "https://github.com/o/r/pull/5";

fn mr(iid: u64) -> GitlabMergeRequest {
    GitlabMergeRequest {
        host: "gitlab.example.com".to_string(),
        project: "platform/core".to_string(),
        iid,
    }
}

fn pull(number: u64) -> GithubUpstream {
    GithubUpstream::pull_request("o", "r", number)
}

fn open() -> ChangeObservation {
    ChangeObservation::lifecycle_only(ChangeLifecycle::Open)
}

#[test]
fn prstatusmarker_maps_github_fields() {
    let batch = [pull(1), pull(2), pull(3), pull(4), pull(5)];
    let response = r#"{"data":{
        "p0":{"pullRequest":{"state":"OPEN","isDraft":true,"reviewDecision":null,
              "latestOpinionatedReviews":{"nodes":[]},"reviewThreads":{"nodes":[]}}},
        "p1":{"pullRequest":{"state":"OPEN","isDraft":false,"reviewDecision":"REVIEW_REQUIRED",
              "latestOpinionatedReviews":{"nodes":[]},
              "reviewThreads":{"nodes":[{"isResolved":true},{"isResolved":false}]}}},
        "p2":{"pullRequest":{"state":"OPEN","isDraft":false,"reviewDecision":null,
              "latestOpinionatedReviews":{"nodes":[{"state":"APPROVED"}]},
              "reviewThreads":{"nodes":[{"isResolved":true}]}}},
        "p3":{"pullRequest":{"state":"MERGED","isDraft":false,"reviewDecision":"APPROVED",
              "latestOpinionatedReviews":{"nodes":[]},"reviewThreads":{"nodes":[]}}},
        "p4":null},
        "errors":[{"message":"Could not resolve"}]}"#;
    let statuses: Vec<Option<ChangeStatus>> = parse_github_status_response(&batch, response)
        .into_iter()
        .map(|found| found.map(|found| found.status()))
        .collect();
    assert_eq!(
        statuses,
        vec![
            Some(ChangeStatus::Draft),
            Some(ChangeStatus::UnresolvedThreads),
            Some(ChangeStatus::Approved),
            Some(ChangeStatus::Merged),
            None,
        ]
    );
    assert_eq!(
        parse_github_status_response(&batch, "not json"),
        vec![None; 5]
    );
    let query = github_status_query(&batch[..1]);
    assert!(query.contains("reviewDecision"), "{query}");
    assert!(query.contains("headRefName"), "{query}");
    assert!(query.contains("headRefOid"), "{query}");
    assert!(query.contains("commit{oid}"), "{query}");
    assert!(query.contains("reviewThreads(first:100)"), "{query}");
    let named = r#"{"data":{"p0":{"pullRequest":{"state":"OPEN","isDraft":false,"headRefName":"feat/add-widgets","title":"feat: add widgets","reviewDecision":"APPROVED","latestOpinionatedReviews":{"nodes":[]},"reviewThreads":{"nodes":[]}}}}}"#;
    let parsed = parse_github_status_response(&batch[..1], named);
    assert_eq!(
        parsed[0].as_ref().and_then(|found| found.branch.as_deref()),
        Some("feat/add-widgets")
    );
    assert_eq!(
        parsed[0].as_ref().and_then(|found| found.title.as_deref()),
        Some("feat: add widgets")
    );
    assert!(query.contains("title"), "{query}");
    assert_eq!(
        parsed[0].as_ref().map(|found| found.status()),
        Some(ChangeStatus::Approved)
    );
}

#[test]
fn prstatusmarker_review_requested_when_later_commits_address_the_change_request() {
    let batch = [pull(1)];
    let status = |head: Option<&str>, reviews: serde_json::Value, threads: serde_json::Value| {
        let mut pull = serde_json::json!({
            "state": "OPEN",
            "isDraft": false,
            "reviewDecision": "CHANGES_REQUESTED",
            "latestOpinionatedReviews": {"nodes": reviews},
            "reviewThreads": {"nodes": threads},
        });
        if let Some(head) = head {
            pull["headRefOid"] = serde_json::Value::String(head.to_string());
        }
        let body = serde_json::json!({"data": {"p0": {"pullRequest": pull}}}).to_string();
        parse_github_status_response(&batch, &body)
            .into_iter()
            .next()
            .flatten()
            .map(|found| found.status())
    };
    let changes_on =
        |oid: &str| serde_json::json!({"state": "CHANGES_REQUESTED", "commit": {"oid": oid}});
    let none = serde_json::json!([]);
    assert_eq!(
        status(
            Some("head"),
            serde_json::json!([changes_on("old")]),
            none.clone()
        ),
        Some(ChangeStatus::ReviewRequested),
        "later head, threads resolved"
    );
    assert_eq!(
        status(
            Some("head"),
            serde_json::json!([changes_on("head")]),
            none.clone()
        ),
        Some(ChangeStatus::ChangesRequested),
        "the change request is on the current head"
    );
    assert_eq!(
        status(
            Some("head"),
            serde_json::json!([changes_on("old")]),
            serde_json::json!([{"isResolved": false}])
        ),
        Some(ChangeStatus::ChangesRequested),
        "an unresolved thread is not addressed"
    );
    assert_eq!(
        status(
            Some("head"),
            serde_json::json!([
                changes_on("old"),
                {"state": "APPROVED", "commit": {"oid": "head"}}
            ]),
            none.clone()
        ),
        Some(ChangeStatus::ReviewRequested),
        "the blocking change request is on an older commit"
    );
    assert_eq!(
        status(
            Some("head"),
            serde_json::json!([changes_on("old"), changes_on("head")]),
            none.clone()
        ),
        Some(ChangeStatus::ChangesRequested),
        "one change request is still on the current head"
    );
    assert_eq!(
        status(
            Some("head"),
            serde_json::json!([{"state": "CHANGES_REQUESTED", "commit": null}]),
            none
        ),
        Some(ChangeStatus::ChangesRequested),
        "a review with no commit is not evidence the head moved"
    );
    assert_eq!(
        status(
            None,
            serde_json::json!([changes_on("old")]),
            serde_json::json!([])
        ),
        Some(ChangeStatus::ChangesRequested)
    );
}

#[test]
fn prstatusmarker_old_observation_without_head_movement_stays_changes_requested() {
    let json = r#"{"lifecycle":"open","decision":"changes_requested"}"#;
    let found: ChangeObservation = serde_json::from_str(json).expect("old cache entry");
    assert!(!found.head_moved_since_changes_requested);
    assert_eq!(found.status(), ChangeStatus::ChangesRequested);
}

#[test]
fn prstatusmarker_maps_gitlab_fields() {
    let mr_open = |extra: &str| format!(r#"{{"state":"opened","draft":false{extra}}}"#);
    let none_left = r#"{"approvals_left":0,"approved_by":[]}"#;
    let approved = r#"{"approvals_left":0,"approved_by":[{"user":{"username":"a"}}]}"#;
    let one_left = r#"{"approvals_left":1,"approved_by":[]}"#;
    let status = |body: &str, approvals: Option<&str>| {
        parse_gitlab_change(body, approvals).map(|found| found.status())
    };
    assert_eq!(
        status(&mr_open(""), Some(none_left)),
        Some(ChangeStatus::Open)
    );
    assert_eq!(
        status(&mr_open(""), Some(approved)),
        Some(ChangeStatus::Approved)
    );
    assert_eq!(
        status(&mr_open(""), Some(one_left)),
        Some(ChangeStatus::ReviewRequired)
    );
    assert_eq!(
        status(
            &mr_open(r#","blocking_discussions_resolved":false"#),
            Some(approved)
        ),
        Some(ChangeStatus::UnresolvedThreads)
    );
    assert_eq!(
        status(
            &mr_open(r#","detailed_merge_status":"requested_changes""#),
            Some(approved)
        ),
        Some(ChangeStatus::ChangesRequested)
    );
    assert_eq!(
        status(r#"{"state":"locked","draft":true}"#, Some(none_left)),
        Some(ChangeStatus::Draft)
    );
    assert_eq!(
        status(r#"{"state":"merged"}"#, None),
        Some(ChangeStatus::Merged)
    );
    assert_eq!(
        parse_gitlab_change(
            r#"{"state":"opened","draft":false,"source_branch":"bugfix/thing","title":"fix: the thing"}"#,
            Some(none_left)
        )
        .and_then(|found| found.branch),
        Some("bugfix/thing".to_string())
    );
    assert_eq!(
        parse_gitlab_change(
            r#"{"state":"opened","draft":false,"source_branch":"bugfix/thing","title":"fix: the thing"}"#,
            Some(none_left)
        )
        .and_then(|found| found.title),
        Some("fix: the thing".to_string())
    );
    assert_eq!(
        parse_gitlab_change(r#"{"state":"merged","source_branch":"bugfix/thing"}"#, None)
            .and_then(|found| found.branch),
        Some("bugfix/thing".to_string())
    );
    assert_eq!(
        status(r#"{"state":"closed"}"#, None),
        Some(ChangeStatus::Closed)
    );
    // An open merge request whose approvals failed is a failed lookup.
    assert_eq!(status(&mr_open(""), None), None);
    assert_eq!(status(r#"{"message":"401 Unauthorized"}"#, None), None);
}

#[test]
fn prstatusmarker_refresh_is_bounded_and_never_erases_a_known_observation() {
    let dir = tempfile::tempdir().unwrap();
    let mut wanted: BTreeSet<ChangeRequest> =
        (1..=6).map(|n| ChangeRequest::Gitlab(mr(n))).collect();
    wanted.extend((1..=30).map(|n| ChangeRequest::Github(pull(n))));
    let github_calls = RefCell::new(0);
    let github = |batch: &[GithubUpstream]| {
        *github_calls.borrow_mut() += 1;
        vec![Some(open()); batch.len()]
    };
    let gitlab_calls = RefCell::new(0);
    let gitlab = |_: &GitlabMergeRequest| {
        *gitlab_calls.borrow_mut() += 1;
        Some(open())
    };
    let limits = ChangeStatusLimits::default();
    let report =
        refresh_change_status(dir.path(), &wanted, 100, limits, true, &github, &gitlab).unwrap();
    assert_eq!(*github_calls.borrow(), 1, "one batched GitHub call");
    assert_eq!(*gitlab_calls.borrow(), GITLAB_REQUESTS_PER_PASS);
    assert_eq!(
        report.observed.len(),
        GITHUB_REQUESTS_PER_CALL + GITLAB_REQUESTS_PER_PASS
    );
    assert_eq!(report.deferred, 5 + 2);
    assert_eq!(report.next_due, Some(0));

    // A failed lookup keeps the cached observation.
    let later = 100 + OPEN_TTL_SECS + FAILED_LOOKUP_TTL_SECS;
    let failed_github = |batch: &[GithubUpstream]| vec![None; batch.len()];
    let failed_gitlab = |_: &GitlabMergeRequest| None;
    refresh_change_status(
        dir.path(),
        &wanted,
        later,
        limits,
        true,
        &failed_github,
        &failed_gitlab,
    )
    .unwrap();
    let cache = load(dir.path());
    assert_eq!(
        cache.change_status_of(&ChangeRequest::Gitlab(mr(1))),
        Some(ChangeStatus::Open)
    );

    // A pull request the upstream observer saw merge is not looked up.
    let mut cache = load(dir.path());
    cache.upstreams.insert(
        pull(1).node_id(),
        crate::upstream_state::CachedObservation {
            state: Some(UpstreamState::Merged),
            observed_at: later,
        },
    );
    store(dir.path(), &cache).unwrap();
    let only: BTreeSet<ChangeRequest> = [ChangeRequest::Github(pull(1))].into_iter().collect();
    let report = refresh_change_status(
        dir.path(),
        &only,
        later * 2,
        limits,
        true,
        &|_: &[GithubUpstream]| panic!("terminal pull requests are not looked up"),
        &failed_gitlab,
    )
    .unwrap();
    assert_eq!(report.calls, 0);
    assert_eq!(report.next_due, None);
    let cache = load(dir.path());
    assert_eq!(
        cache.change_status_of(&ChangeRequest::Github(pull(1))),
        Some(ChangeStatus::Merged)
    );
    assert_eq!(cache.change_status.len(), 1, "pruned to the wanted set");
}

#[test]
fn prstatusmarker_markers_come_from_the_cache_alone() {
    let content = format!(
        "<!-- agent:queue -->\n- {PR}\n  - %% title %%\n- {MR}\n  - #review\n<!-- /agent:queue -->\n"
    );
    let mut cache = UpstreamStateCache::default();
    assert_eq!(
        status_markers_for(&cache, &content),
        None,
        "nothing observed: no marker"
    );
    cache.record_change(
        &ChangeRequest::Gitlab(mr(7)),
        Some(ChangeObservation {
            decision: Some(ReviewDecision::ChangesRequested),
            ..open()
        }),
        10,
    );
    let (next, urls) = status_markers_for(&cache, &content).expect("gitlab marked");
    assert_eq!(urls, vec![format!("{MR}=changes_requested")]);
    assert!(next.contains(&format!(
        "- {MR}\n  - %% changes requested %%\n  - #review\n"
    )));
    assert!(next.contains(&format!("- {PR}\n  - %% title %%\n- ")));
    cache.record_change(
        &ChangeRequest::Github(pull(5)),
        Some(ChangeObservation {
            branch: Some("feat/add-widgets".to_string()),
            ..open()
        }),
        11,
    );
    let (with_branch, urls) = status_markers_for(&cache, &next).expect("branch added");
    assert!(
        with_branch.contains("  - %% title %%\n  - %% feat/add-widgets %%\n"),
        "{with_branch}"
    );
    assert_eq!(
        urls,
        vec![
            format!("{PR}=open"),
            format!("{PR}=branch:feat/add-widgets"),
        ]
    );
    cache.record_change(
        &ChangeRequest::Github(pull(5)),
        Some(ChangeObservation {
            branch: Some("feat/renamed".to_string()),
            ..open()
        }),
        12,
    );
    assert_eq!(
        cache
            .change_status
            .get(&pull(5).node_id())
            .and_then(|entry| entry.previous_branch.as_deref()),
        Some("feat/add-widgets")
    );
    let (renamed, urls) = status_markers_for(&cache, &with_branch).expect("branch rewritten");
    assert!(renamed.contains("  - %% feat/renamed %%\n"), "{renamed}");
    assert!(!renamed.contains("feat/add-widgets"), "{renamed}");
    assert_eq!(urls, vec![format!("{PR}=branch:feat/renamed")]);
    cache.record_change(
        &ChangeRequest::Github(pull(5)),
        Some(ChangeObservation {
            title: Some("feat: add widgets".to_string()),
            branch: Some("feat/renamed".to_string()),
            ..open()
        }),
        13,
    );
    let (with_title, urls) = status_markers_for(&cache, &renamed).expect("title added");
    let head = format!("- {PR}\n");
    let at = with_title.find(&head).expect("pull request row");
    assert!(
        with_title[at + head.len()..]
            .starts_with("  - %% feat: add widgets %% <!-- agent-doc:pr-title -->\n"),
        "{with_title}"
    );
    assert!(
        urls.iter()
            .any(|url| url.ends_with("=title:feat: add widgets"))
    );
    cache.record_change(
        &ChangeRequest::Github(pull(5)),
        Some(ChangeObservation {
            title: Some("feat: rename widgets".to_string()),
            branch: Some("feat/renamed".to_string()),
            ..open()
        }),
        14,
    );
    assert_eq!(
        cache
            .change_status
            .get(&pull(5).node_id())
            .and_then(|entry| entry.previous_title.as_deref()),
        Some("feat: add widgets")
    );
    let (retitled, urls) = status_markers_for(&cache, &with_title).expect("title rewritten");
    assert!(
        retitled.contains("%% feat: rename widgets %%"),
        "{retitled}"
    );
    assert!(!retitled.contains("feat: add widgets"), "{retitled}");
    assert_eq!(urls, vec![format!("{PR}=title:feat: rename widgets")]);
    assert_eq!(
        change_status_wanted(&[(PathBuf::from("d.md"), content)]),
        [ChangeRequest::Github(pull(5)), ChangeRequest::Gitlab(mr(7))]
            .into_iter()
            .collect()
    );
}
