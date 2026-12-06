use super::*;
use crate::queue_blocked::QueueBlockers;

const PR_URL: &str = "https://github.com/o/r/pull/461";

fn pr461() -> UntilGithubRef {
    UntilGithubRef {
        owner: "o".to_string(),
        repo: "r".to_string(),
        number: 461,
    }
}

fn never(_: &UntilGithubRef, _: bool) -> Option<(ObservedUpstream, u64)> {
    None
}

#[test]
fn the_vocabulary_parses_and_canonicalizes() {
    assert_eq!(
        parse_condition("time:2026-12-07T15:00Z"),
        Ok(UntilCondition::Time {
            at: parse_instant("2026-12-07T15:00:00Z").unwrap()
        })
    );
    assert_eq!(
        parse_condition(&format!("pr:merged:{PR_URL}")),
        Ok(UntilCondition::PrMerged(pr461()))
    );
    assert_eq!(
        parse_condition("PR:merged https://GitHub.com/O/R/pull/461"),
        Ok(UntilCondition::PrMerged(pr461()))
    );
    assert_eq!(
        parse_condition("issue:closed github.com/o/r/issues/12"),
        Ok(UntilCondition::IssueClosed(UntilGithubRef {
            number: 12,
            ..pr461()
        }))
    );
    assert_eq!(
        parse_condition(&format!("pr:merged {PR_URL}"))
            .unwrap()
            .key(),
        format!("pr:merged:{PR_URL}")
    );
    assert_eq!(
        parse_condition("time:2026-12-07").unwrap().key(),
        "time:2026-12-07T00:00:00Z"
    );
}

#[test]
fn unsupported_and_malformed_conditions_are_diagnosed() {
    for (spec, kind) in [
        ("ci:red o/r@main", "ci:red"),
        ("release:notes o/r@v1", "release:notes"),
        (
            "issue:labeled https://github.com/o/r/issues/1 bug",
            "issue:labeled",
        ),
        ("pr:approved https://github.com/o/r/pull/1", "pr:approved"),
        ("deploy:done prod", "deploy:done"),
    ] {
        assert_eq!(
            parse_condition(spec),
            Err(UntilError::Unsupported {
                kind: kind.to_string()
            }),
            "{spec}"
        );
    }
    for spec in [
        "time:tomorrow",
        "time:2026-13-01",
        "pr:merged https://github.com/o/r/issues/461",
        "pr:merged",
        "nonsense",
        "issue:comment-after https://github.com/o/r/issues/1",
        "issue:comment-after https://github.com/o/r/issues/1 yesterday",
        "issue:comment-after 2026-12-06",
        "ci:green main",
        "ci:green o/r",
        "ci:green o/r@",
        "ci:green o/r@main extra",
        "release:asset v1 *.tar.gz",
        "release:asset o/r@v1",
        "release:asset o/r@ *.whl",
        "release:asset o/r@v1 *.whl extra",
    ] {
        assert!(
            matches!(parse_condition(spec), Err(UntilError::Malformed { .. })),
            "{spec}: {:?}",
            parse_condition(spec)
        );
    }
    let clause = item_until_clauses("ship until=ci:red:o/r@main")
        .pop()
        .unwrap();
    assert_eq!(clause.blocker_label(), "until-unsupported");
    let diagnostic = clause.diagnostic().unwrap();
    assert!(
        diagnostic.contains("unsupported condition type `ci:red`")
            && diagnostic.contains("`ci:green <owner>/<repo>@<ref>`")
            && diagnostic.contains("`release:asset <owner>/<repo>@<tag> <glob>`")
            && diagnostic.contains("`issue:comment-after <issue URL> <iso>`"),
        "{diagnostic}"
    );
}

#[test]
fn instants_honor_offsets_and_round_trip() {
    let utc = parse_instant("2026-12-07T15:00:00Z").unwrap();
    assert_eq!(parse_instant("2026-12-07T10:00-05:00"), Some(utc));
    assert_eq!(parse_instant("2026-12-07T16:00:00+0100"), Some(utc));
    assert_eq!(parse_instant("2026-12-07T15:00"), Some(utc));
    assert_eq!(format_utc(utc), "2026-12-07T15:00:00Z");
    assert_eq!(parse_instant("1970-01-01"), Some(0));
    assert_eq!(parse_instant("2026-12-07T25:00Z"), None);
}

#[test]
fn tokens_and_clauses_are_read_but_quoted_syntax_and_prose_are_not() {
    let text = format!(
        "Promote. until=time:2026-12-07T15:00Z (stays open: until pr:merged {PR_URL}; then rebase)"
    );
    let raws: Vec<String> = item_until_clauses(&text)
        .into_iter()
        .map(|clause| clause.raw)
        .collect();
    assert_eq!(
        raws,
        vec![
            "time:2026-12-07T15:00Z".to_string(),
            format!("pr:merged {PR_URL}")
        ]
    );
    // The #untilcondition backlog item itself quotes the syntax in code.
    assert!(
        item_until_clauses(
            "Typed primitive: an `until=` (or `(stays open: until <condition>)`) clause, e.g. `pr:merged <url>`."
        )
        .is_empty()
    );
    assert!(item_until_clauses("(stays open: blocked until the vendor ships)").is_empty());
    assert!(
        item_until_clauses(&format!("(stays open: blocked behind #x until {PR_URL})")).is_empty()
    );
    assert!(item_until_clauses("hereuntil=time:2026-01-01 notuntil=x").is_empty());
}

#[test]
fn spans_locate_each_condition_as_written() {
    let text = format!(
        "Promote {PR_URL}. until=pr:merged:{PR_URL}, (stays open: until pr:merged {PR_URL}; then rebase)"
    );
    let spans: Vec<&str> = item_until_spans(&text)
        .into_iter()
        .map(|span| &text[span])
        .collect();
    assert_eq!(
        spans,
        vec![format!("pr:merged:{PR_URL}"), format!("pr:merged {PR_URL}")]
    );
    assert!(item_until_spans(&format!("Promote {PR_URL}")).is_empty());
    assert!(item_until_spans("an `until=pr:merged:x` quote").is_empty());
}

fn doc(item: &str, markers: &str) -> String {
    format!(
        concat!(
            "---\nsession: s\n---\n{}",
            "<!-- agent:queue go -->\n",
            "- do [#gated]\n",
            "- do [#free]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#gated] {}\n",
            "- [ ] [#free] Unconditional.\n",
            "<!-- /agent:backlog -->\n",
        ),
        markers, item
    )
}

#[test]
fn a_false_condition_blocks_the_row_as_a_clause_and_a_met_marker_releases_it() {
    let content = doc(&format!("Promote. until=pr:merged:{PR_URL}"), "");
    let blockers = QueueBlockers::from_content(&content);
    assert_eq!(
        blockers.blockers_for_row("do [#gated]"),
        Some(&["until-pr-merged".to_string()][..])
    );
    assert!(
        blockers.deferred_ids().contains("gated"),
        "quiescent: no drain, no dispatch, closeout admitted"
    );
    assert!(!blockers.blocks_row("do [#free]"));

    // Still open: nothing is met.
    let open = |_: &UntilGithubRef, _: bool| Some((ObservedUpstream::Open, 60));
    assert!(newly_met(&content, 0, &open).is_empty());

    // Merged: the observation becomes the marker, and the row is 📥 again.
    let merged = |found: &UntilGithubRef, pull: bool| {
        (pull && *found == pr461()).then_some((ObservedUpstream::Merged, 120))
    };
    let met = newly_met(&content, 0, &merged);
    assert_eq!(
        met,
        vec![UntilMet {
            item: "gated".to_string(),
            key: format!("pr:merged:{PR_URL}"),
            observation: "merged@1970-01-01T00:02:00Z".to_string(),
        }]
    );
    let released = merge_until_met_markers(&content, &met).unwrap();
    assert!(
        released.starts_with(&format!(
            "---\nsession: s\n---\n\n<!-- agent-doc:until-met gated pr:merged:{PR_URL} merged@1970-01-01T00:02:00Z -->\n"
        )),
        "{released}"
    );
    assert!(!QueueBlockers::from_content(&released).blocks_row("do [#gated]"));
    assert!(newly_met(&released, 0, &merged).is_empty(), "met once");
    assert_eq!(merge_until_met_markers(&released, &met), None, "idempotent");
}

#[test]
fn a_time_condition_releases_at_its_instant_and_reports_the_rearm() {
    let content = doc("Wake later. until=time:2026-12-07T15:00Z", "");
    let at = parse_instant("2026-12-07T15:00Z").unwrap();
    assert_eq!(
        QueueBlockers::from_content(&content).blockers_for_row("do [#gated]"),
        Some(&["until-time".to_string()][..])
    );
    assert_eq!(earliest_pending_time(&content), Some(at));
    assert!(newly_met(&content, at - 1, &never).is_empty());
    let met = newly_met(&content, at, &never);
    assert_eq!(met.len(), 1);
    assert_eq!(met[0].observation, "time-reached@2026-12-07T15:00:00Z");
    let released = merge_until_met_markers(&content, &met).unwrap();
    assert!(!QueueBlockers::from_content(&released).blocks_row("do [#gated]"));
    assert_eq!(earliest_pending_time(&released), None);
}

#[test]
fn every_condition_must_hold_and_an_edited_condition_regates() {
    let content = doc(
        &format!("Both. until=time:2026-01-01 (stays open: until pr:merged {PR_URL})"),
        "",
    );
    let time_met = newly_met(&content, 4_000_000_000, &never);
    assert_eq!(time_met.len(), 1);
    let half = merge_until_met_markers(&content, &time_met).unwrap();
    assert_eq!(
        QueueBlockers::from_content(&half).blockers_for_row("do [#gated]"),
        Some(&["until-pr-merged".to_string()][..]),
        "the pull request condition still holds the row"
    );

    // The operator moves the instant: the old marker no longer applies.
    let edited = half.replace("until=time:2026-01-01", "until=time:2027-01-01");
    assert_eq!(
        QueueBlockers::from_content(&edited).blockers_for_row("do [#gated]"),
        Some(&["until-time".to_string(), "until-pr-merged".to_string()][..])
    );
}

#[test]
fn an_unsupported_condition_fails_closed_and_a_closed_item_never_gates() {
    let content = doc("Deploy. until=deploy:done:prod", "");
    assert_eq!(
        QueueBlockers::from_content(&content).blockers_for_row("do [#gated]"),
        Some(&["until-unsupported".to_string()][..])
    );
    assert!(newly_met(&content, 4_000_000_000, &never).is_empty());
    let closed = content.replace("- [ ] [#gated]", "- [x] [#gated]");
    assert!(pending_conditions(&closed).is_empty());
    assert!(!QueueBlockers::from_content(&closed).blocks_row("do [#gated]"));
}

#[test]
fn markers_append_after_the_last_marker_line() {
    let first = UntilMet {
        item: "a".to_string(),
        key: "time:2026-01-01T00:00:00Z".to_string(),
        observation: "time-reached@2026-01-01T00:00:00Z".to_string(),
    };
    let second = UntilMet {
        item: "b".to_string(),
        key: format!("pr:merged:{PR_URL}"),
        observation: "merged --> sneaky".to_string(),
    };
    let one = merge_until_met_markers("# Doc\n", std::slice::from_ref(&first)).unwrap();
    let two = merge_until_met_markers(&one, std::slice::from_ref(&second)).unwrap();
    assert_eq!(
        two,
        format!(
            "<!-- agent-doc:until-met a time:2026-01-01T00:00:00Z time-reached@2026-01-01T00:00:00Z -->\n\
             <!-- agent-doc:until-met b pr:merged:{PR_URL} merged -> sneaky -->\n# Doc\n"
        )
    );
    let records = until_met_records(&two);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].observation, "merged -> sneaky");
}

fn repo() -> UntilRepoRef {
    UntilRepoRef {
        owner: "o".to_string(),
        repo: "r".to_string(),
    }
}

#[test]
fn the_probe_kinds_parse_in_both_spellings_and_canonicalize() {
    let after = parse_instant("2026-12-06T15:00Z").unwrap();
    let comment = UntilCondition::IssueCommentAfter {
        issue: UntilGithubRef {
            number: 12,
            ..pr461()
        },
        after,
    };
    for spec in [
        "issue:comment-after https://github.com/o/r/issues/12 2026-12-06T15:00Z",
        "issue:comment-after:https://github.com/o/r/issues/12@2026-12-06T15:00Z",
        "issue:comment-after:https://GitHub.com/O/R/pull/12:2026-12-06T10:00-05:00",
    ] {
        assert_eq!(parse_condition(spec), Ok(comment.clone()), "{spec}");
    }
    assert_eq!(
        comment.key(),
        "issue:comment-after:https://github.com/o/r/issues/12@2026-12-06T15:00:00Z"
    );
    assert_eq!(
        comment.probe(),
        Some(UntilProbe::IssueComments(UntilGithubRef {
            number: 12,
            ..pr461()
        }))
    );

    let ci = UntilCondition::CiGreen {
        repo: repo(),
        git_ref: "release/1.2".to_string(),
    };
    for spec in [
        "ci:green O/R@release/1.2",
        "ci:green:o/r@release/1.2",
        "ci:green https://github.com/o/r@release/1.2",
    ] {
        assert_eq!(parse_condition(spec), Ok(ci.clone()), "{spec}");
    }
    assert_eq!(ci.key(), "ci:green:o/r@release/1.2");
    assert_eq!(ci.probe().unwrap().key(), "ci:o/r@release/1.2");

    let release = UntilCondition::ReleaseAsset {
        repo: repo(),
        tag: "v1.2.0".to_string(),
        glob: "*.whl".to_string(),
    };
    for spec in [
        "release:asset o/r@v1.2.0 *.whl",
        "release:asset:o/r@v1.2.0:*.whl",
        "release:asset https://github.com/o/r/releases/tag/v1.2.0 *.whl",
    ] {
        assert_eq!(parse_condition(spec), Ok(release.clone()), "{spec}");
    }
    assert_eq!(release.key(), "release:asset:o/r@v1.2.0:*.whl");
    assert_eq!(release.probe().unwrap().key(), "release:o/r@v1.2.0");

    for (spec, label) in [
        (
            "until=issue:comment-after:https://github.com/o/r/issues/12@2026-12-06",
            "until-issue-comment-after",
        ),
        ("until=ci:green:o/r@main", "until-ci-green"),
        ("until=release:asset:o/r@v1:*.tar.gz", "until-release-asset"),
        (
            "(stays open: until release:asset o/r@v1 *.tar.gz)",
            "until-release-asset",
        ),
        ("(stays open: until ci:green o/r@main)", "until-ci-green"),
    ] {
        let clause = item_until_clauses(spec).pop().unwrap();
        assert_eq!(clause.blocker_label(), label, "{spec}");
        assert_eq!(clause.diagnostic(), None, "{spec}");
    }
}

#[test]
fn globs_match_whole_names() {
    assert!(glob_matches("*.whl", "agent_doc-1.2.0-py3-none-any.whl"));
    assert!(glob_matches("agent-doc-?.tar.gz", "agent-doc-1.tar.gz"));
    assert!(glob_matches("*linux*", "agent-doc-x86_64-linux.tar.gz"));
    assert!(glob_matches("exact.zip", "exact.zip"));
    assert!(!glob_matches("*.whl", "agent-doc.whl.sha256"));
    assert!(!glob_matches("*.WHL", "a.whl"), "case-sensitive");
    assert!(!glob_matches("?", ""));
}

fn probe_doc(item: &str) -> String {
    doc(item, "")
}

#[test]
fn a_comment_condition_waits_for_a_comment_strictly_after_its_instant() {
    let content = probe_doc(
        "Reply. until=issue:comment-after:https://github.com/o/r/issues/12@2026-12-06T15:00Z",
    );
    assert_eq!(
        QueueBlockers::from_content(&content).blockers_for_row("do [#gated]"),
        Some(&["until-issue-comment-after".to_string()][..])
    );
    let after = parse_instant("2026-12-06T15:00Z").unwrap();
    let probe = UntilProbe::IssueComments(UntilGithubRef {
        number: 12,
        ..pr461()
    });
    assert_eq!(
        pending_probes(&content).into_iter().collect::<Vec<_>>(),
        vec![probe.clone()]
    );
    // Never observed, no comments, or only comments at or before the instant.
    assert!(newly_met(&content, after + 10, &never).is_empty());
    for latest in [None, Some(after - 60), Some(after)] {
        let lookup = |found: &UntilProbe| {
            (*found == probe)
                .then_some((ProbeObservation::LatestComment { at: latest }, after + 10))
        };
        assert!(
            newly_met_with(&content, after + 10, &never, &lookup).is_empty(),
            "{latest:?}"
        );
    }
    let lookup = |found: &UntilProbe| {
        (*found == probe).then_some((
            ProbeObservation::LatestComment {
                at: Some(after + 1),
            },
            after + 600,
        ))
    };
    // The probe kinds are never true without the probe cache.
    assert!(newly_met(&content, after + 600, &never).is_empty());
    let met = newly_met_with(&content, after + 600, &never, &lookup);
    assert_eq!(
        met,
        vec![UntilMet {
            item: "gated".to_string(),
            key: "issue:comment-after:https://github.com/o/r/issues/12@2026-12-06T15:00:00Z"
                .to_string(),
            observation: "comment@2026-12-06T15:00:01Z".to_string(),
        }]
    );
    let released = merge_until_met_markers(&content, &met).unwrap();
    assert!(!QueueBlockers::from_content(&released).blocks_row("do [#gated]"));
    assert!(
        pending_probes(&released).is_empty(),
        "a met probe leaves the watch set"
    );
}

#[test]
fn a_ci_condition_is_true_only_for_a_successful_rollup() {
    let content = probe_doc("Ship. until=ci:green:o/r@main");
    let probe = UntilProbe::CiStatus {
        repo: repo(),
        git_ref: "main".to_string(),
    };
    for state in [
        CiState::Pending,
        CiState::Failure,
        CiState::NoChecks,
        CiState::NoCommit,
    ] {
        let lookup = |found: &UntilProbe| {
            (*found == probe).then_some((
                ProbeObservation::Ci {
                    state,
                    commit: None,
                },
                60,
            ))
        };
        assert!(
            newly_met_with(&content, 60, &never, &lookup).is_empty(),
            "{state:?}"
        );
    }
    let lookup = |found: &UntilProbe| {
        (*found == probe).then_some((
            ProbeObservation::Ci {
                state: CiState::Success,
                commit: Some("0123456789abcdef0123".to_string()),
            },
            60,
        ))
    };
    let met = newly_met_with(&content, 60, &never, &lookup);
    assert_eq!(met.len(), 1);
    assert_eq!(met[0].key, "ci:green:o/r@main");
    assert_eq!(
        met[0].observation,
        "success:0123456789ab@1970-01-01T00:01:00Z"
    );
    assert_eq!(CiState::parse_rollup("EXPECTED"), Some(CiState::Pending));
    assert_eq!(CiState::parse_rollup("ERROR"), Some(CiState::Failure));
}

#[test]
fn a_release_condition_needs_a_matching_asset_on_that_release() {
    let content = probe_doc("Announce. (stays open: until release:asset o/r@v1.2.0 *.whl)");
    let probe = UntilProbe::ReleaseAssets {
        repo: repo(),
        tag: "v1.2.0".to_string(),
    };
    for assets in [
        None,
        Some(vec![]),
        Some(vec!["agent-doc.tar.gz".to_string()]),
    ] {
        let lookup = |found: &UntilProbe| {
            (*found == probe).then_some((
                ProbeObservation::Release {
                    assets: assets.clone(),
                },
                60,
            ))
        };
        assert!(
            newly_met_with(&content, 60, &never, &lookup).is_empty(),
            "{assets:?}"
        );
    }
    let lookup = |found: &UntilProbe| {
        (*found == probe).then_some((
            ProbeObservation::Release {
                assets: Some(vec![
                    "agent-doc.tar.gz".to_string(),
                    "agent_doc-1.2.0-py3-none-any.whl".to_string(),
                ]),
            },
            60,
        ))
    };
    let met = newly_met_with(&content, 60, &never, &lookup);
    assert_eq!(met.len(), 1);
    assert_eq!(met[0].key, "release:asset:o/r@v1.2.0:*.whl");
    assert_eq!(
        met[0].observation,
        "asset:agent_doc-1.2.0-py3-none-any.whl@1970-01-01T00:01:00Z"
    );
}

#[test]
fn probe_observations_round_trip_through_json() {
    for observation in [
        ProbeObservation::LatestComment { at: Some(5) },
        ProbeObservation::LatestComment { at: None },
        ProbeObservation::Ci {
            state: CiState::NoChecks,
            commit: Some("abc".to_string()),
        },
        ProbeObservation::Release {
            assets: Some(vec!["a.whl".to_string()]),
        },
        ProbeObservation::Release { assets: None },
    ] {
        let json = serde_json::to_string(&observation).unwrap();
        assert_eq!(
            serde_json::from_str::<ProbeObservation>(&json).unwrap(),
            observation,
            "{json}"
        );
    }
}
