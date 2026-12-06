use super::*;
use agent_doc_queue::until_condition::{UntilGithubRef, UntilRepoRef};
use std::cell::RefCell;

fn repo() -> UntilRepoRef {
    UntilRepoRef {
        owner: "o".to_string(),
        repo: "r".to_string(),
    }
}

fn comments(number: u64) -> UntilProbe {
    UntilProbe::IssueComments(UntilGithubRef {
        owner: "o".to_string(),
        repo: "r".to_string(),
        number,
    })
}

fn ci(git_ref: &str) -> UntilProbe {
    UntilProbe::CiStatus {
        repo: repo(),
        git_ref: git_ref.to_string(),
    }
}

fn release(tag: &str) -> UntilProbe {
    UntilProbe::ReleaseAssets {
        repo: repo(),
        tag: tag.to_string(),
    }
}

#[test]
fn the_watch_set_is_the_probes_of_pending_conditions_only() {
    let content = concat!(
        "<!-- agent-doc:until-met done ci:green:o/r@done -->\n",
        "<!-- agent:backlog -->\n",
        "- [ ] [#a] A. until=ci:green:o/r@main\n",
        "- [ ] [#b] B. (stays open: until release:asset o/r@v1 *.whl)\n",
        "- [ ] [#c] C. until=issue:comment-after:https://github.com/o/r/pull/7@2026-12-06\n",
        "- [ ] [#d] D. until=pr:merged:https://github.com/o/r/pull/8 until=time:2026-12-07\n",
        "- [ ] [#done] Done. until=ci:green:o/r@done\n",
        "- [x] [#e] Closed. until=ci:green:o/r@closed\n",
        "<!-- /agent:backlog -->\n",
    );
    let documents = vec![(PathBuf::from("doc.md"), content.to_string())];
    assert_eq!(
        wanted_probes(&documents),
        [ci("main"), release("v1"), comments(7)]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
}

#[test]
fn probes_are_rate_limited_like_the_upstream_observer() {
    let dir = tempfile::tempdir().unwrap();
    let wanted: BTreeSet<UntilProbe> = [ci("main"), release("v1"), comments(7)]
        .into_iter()
        .collect();
    let calls = RefCell::new(Vec::new());
    let lookup = |batch: &[UntilProbe]| {
        calls.borrow_mut().push(batch.to_vec());
        batch
            .iter()
            .map(|probe| match probe {
                UntilProbe::CiStatus { .. } => Some(ProbeObservation::Ci {
                    state: CiState::Pending,
                    commit: Some("abc".to_string()),
                }),
                UntilProbe::ReleaseAssets { .. } => None,
                UntilProbe::IssueComments(_) => Some(ProbeObservation::LatestComment { at: None }),
            })
            .collect()
    };
    // One call of two, then the call cap defers the third.
    let report = refresh_probes(dir.path(), &wanted, 1_000, 1, 2, PASS_BUDGET, &lookup).unwrap();
    assert_eq!(report.calls, 1);
    assert_eq!(report.deferred, 1);
    assert_eq!(report.next_due, Some(0), "one probe was never looked up");
    let report = refresh_probes(dir.path(), &wanted, 1_001, 1, 2, PASS_BUDGET, &lookup).unwrap();
    assert_eq!(report.calls, 1);
    assert_eq!(calls.borrow().iter().map(Vec::len).sum::<usize>(), 3);
    assert_eq!(
        report.next_due,
        Some(1_000 + OPEN_TTL_SECS.min(FAILED_LOOKUP_TTL_SECS))
    );

    // Fresh: nothing is due, nothing is looked up.
    let report = refresh_probes(dir.path(), &wanted, 1_500, 8, 25, PASS_BUDGET, &lookup).unwrap();
    assert_eq!(report.calls, 0);
    assert_eq!(calls.borrow().len(), 2);

    let cache = load(dir.path());
    assert_eq!(
        cache.probe_observation(&ci("main")),
        Some((
            ProbeObservation::Ci {
                state: CiState::Pending,
                commit: Some("abc".to_string())
            },
            1_000
        ))
    );
    assert_eq!(
        cache.probe_observation(&release("v1")),
        None,
        "a failed lookup is not an observation"
    );
    assert!(cache.conditions.contains_key(&release("v1").key()));

    // Due again after the TTL; a failed retry keeps the known observation.
    let fail_all = |batch: &[UntilProbe]| vec![None; batch.len()];
    let later = 1_001 + OPEN_TTL_SECS.max(FAILED_LOOKUP_TTL_SECS);
    let report = refresh_probes(dir.path(), &wanted, later, 8, 25, PASS_BUDGET, &fail_all).unwrap();
    assert_eq!(report.failed.len(), 3);
    assert!(load(dir.path()).probe_observation(&ci("main")).is_some());

    // A probe no pending condition wants is dropped; an empty watch set has
    // nothing due.
    let only: BTreeSet<UntilProbe> = [ci("main")].into_iter().collect();
    let report = refresh_probes(dir.path(), &only, later, 8, 25, PASS_BUDGET, &fail_all).unwrap();
    assert_eq!(report.calls, 0);
    assert_eq!(
        load(dir.path())
            .conditions
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec![ci("main").key()]
    );
    let report = refresh_probes(
        dir.path(),
        &BTreeSet::new(),
        later,
        8,
        25,
        PASS_BUDGET,
        &fail_all,
    )
    .unwrap();
    assert_eq!(report.next_due, None);
    assert!(load(dir.path()).conditions.is_empty());
}

#[test]
fn the_probe_cache_coexists_with_the_upstream_cache() {
    let dir = tempfile::tempdir().unwrap();
    let old = r#"{"upstreams":{"github:o/r/pull/1":{"state":"merged","observed_at":5}}}"#;
    std::fs::create_dir_all(dir.path().join(".agent-doc/state")).unwrap();
    std::fs::write(crate::upstream_state::cache_path(dir.path()), old).unwrap();
    let cache = load(dir.path());
    assert_eq!(cache.upstreams.len(), 1, "an older cache still reads");
    assert!(cache.conditions.is_empty());
    let wanted: BTreeSet<UntilProbe> = [release("v1")].into_iter().collect();
    let lookup = |batch: &[UntilProbe]| {
        vec![
            Some(ProbeObservation::Release {
                assets: Some(vec!["a.whl".to_string()]),
            });
            batch.len()
        ]
    };
    refresh_probes(dir.path(), &wanted, 10, 8, 25, PASS_BUDGET, &lookup).unwrap();
    let cache = load(dir.path());
    assert_eq!(cache.upstreams.len(), 1, "the upstream states are kept");
    assert_eq!(cache.conditions.len(), 1);
}

#[test]
fn the_query_aliases_one_repository_per_probe() {
    let batch = vec![comments(7), ci("v1.0"), release("v\"1")];
    assert_eq!(
        probe_graphql_query(&batch),
        concat!(
            "query{",
            r#"p0:repository(owner:"o",name:"r"){issueOrPullRequest(number:7){...on Issue{comments(last:1){nodes{createdAt}}}...on PullRequest{comments(last:1){nodes{createdAt}}}}}"#,
            r#"p1:repository(owner:"o",name:"r"){object(expression:"v1.0"){...on Commit{oid statusCheckRollup{state}}...on Tag{target{...on Commit{oid statusCheckRollup{state}}}}}}"#,
            r#"p2:repository(owner:"o",name:"r"){release(tagName:"v\"1"){releaseAssets(first:100){nodes{name}}}}"#,
            "}"
        )
    );
}

#[test]
fn a_response_reads_each_probe_and_fails_only_the_missing_ones() {
    let batch = vec![
        comments(7),
        comments(8),
        ci("main"),
        ci("v1"),
        ci("missing"),
        ci("quiet"),
        release("v1"),
        release("v2"),
        ci("gone"),
    ];
    let response = r#"{"data":{
        "p0":{"issueOrPullRequest":{"comments":{"nodes":[{"createdAt":"2026-12-06T15:00:01Z"}]}}},
        "p1":{"issueOrPullRequest":{"comments":{"nodes":[]}}},
        "p2":{"object":{"oid":"abc","statusCheckRollup":{"state":"SUCCESS"}}},
        "p3":{"object":{"target":{"oid":"def","statusCheckRollup":{"state":"FAILURE"}}}},
        "p4":{"object":null},
        "p5":{"object":{"oid":"123","statusCheckRollup":null}},
        "p6":{"release":{"releaseAssets":{"nodes":[{"name":"a.whl"},{"name":"b.tar.gz"}]}}},
        "p7":{"release":null},
        "p8":null
    },"errors":[{"type":"NOT_FOUND","path":["p8"]}]}"#;
    assert_eq!(
        parse_probe_graphql_response(&batch, response),
        vec![
            Some(ProbeObservation::LatestComment {
                at: until_condition::parse_instant("2026-12-06T15:00:01Z"),
            }),
            Some(ProbeObservation::LatestComment { at: None }),
            Some(ProbeObservation::Ci {
                state: CiState::Success,
                commit: Some("abc".to_string()),
            }),
            Some(ProbeObservation::Ci {
                state: CiState::Failure,
                commit: Some("def".to_string()),
            }),
            Some(ProbeObservation::Ci {
                state: CiState::NoCommit,
                commit: None,
            }),
            Some(ProbeObservation::Ci {
                state: CiState::NoChecks,
                commit: Some("123".to_string()),
            }),
            Some(ProbeObservation::Release {
                assets: Some(vec!["a.whl".to_string(), "b.tar.gz".to_string()]),
            }),
            Some(ProbeObservation::Release { assets: None }),
            None,
        ]
    );
    assert_eq!(
        parse_probe_graphql_response(&batch[..2], "not json"),
        vec![None, None]
    );
}

#[cfg(unix)]
#[test]
fn github_probe_observations_run_one_graphql_call() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let args = dir.path().join("args");
    let fake = dir.path().join("gh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '{}'\n",
            args.display(),
            r#"{"data":{"p0":{"object":{"oid":"abc","statusCheckRollup":{"state":"PENDING"}}}}}"#,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let batch = vec![ci("main")];
    assert_eq!(
        github_probe_observations_with(fake.as_os_str(), &batch),
        vec![Some(ProbeObservation::Ci {
            state: CiState::Pending,
            commit: Some("abc".to_string()),
        })]
    );
    assert_eq!(
        std::fs::read_to_string(&args).unwrap(),
        format!("api\ngraphql\n-f\nquery={}\n", probe_graphql_query(&batch))
    );
    assert!(github_probe_observations_with(fake.as_os_str(), &[]).is_empty());
}
