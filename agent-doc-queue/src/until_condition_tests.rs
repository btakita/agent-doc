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

/// `#untilcondition`: the live 2026-12-19 shape. `subagent:rebase538` handed
/// back "merge PR 538 once PR 534 has landed. until=pr:merged:<534>" for the
/// row parked on `[#wait-pr536-2]`. The follow-up was minted under that park
/// link after `wait-pr536-2` closed and its PR 536 marker was written, so no
/// open tracked item held it: `queue tree` showed it `👀` and the work pool
/// offered it while PR 534 was still open. Its own token must hold it.
const MINTED_UNDER_CLOSED_WAIT: &str = "\
<!-- agent-doc:until-met wait-pr536-2 pr:merged:https://github.com/btakita/agent-doc/pull/536 merged@2026-12-19T07:42:25Z -->

<!-- agent:queue id=\"main\" -->
- ### https://github.com/btakita/agent-doc/pull/536
  - ~~[#wait-pr536-2] [#q-c9679877db5a] follow-up: agent: after PR 536 merges, rebase PR 538 and re-run the queue tests. until=pr:merged:https://github.com/btakita/agent-doc/pull/536 [#q-a8833db2468c]~~
  - 👀 [#wait-pr536-2] follow-up: agent: merge PR 538 once PR 534 has landed. It must not merge before then. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-8825029964d8]
  - [#q-c9679877db5a] follow-up: operator: merge PR 538 by hand. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-0000000000aa]
<!-- /agent:queue -->

<!-- agent:backlog -->
- [x] [#wait-pr536-2] Run queue row `[#q-c9679877db5a] follow-up: agent: rebase`. (stays open: until pr:merged:https://github.com/btakita/agent-doc/pull/536; waiting on https://github.com/btakita/agent-doc/pull/536 to merge)
<!-- /agent:backlog -->
";

const MINTED_ROW: &str = "👀 [#wait-pr536-2] follow-up: agent: merge PR 538 once PR 534 has landed. It must not merge before then. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-8825029964d8]";
const PR534_KEY: &str = "pr:merged:https://github.com/btakita/agent-doc/pull/534";

#[test]
fn a_follow_up_minted_under_a_closed_wait_link_is_held_by_its_own_until_token() {
    let blockers = QueueBlockers::from_content(MINTED_UNDER_CLOSED_WAIT);
    assert_eq!(
        blockers.blockers_for_row(MINTED_ROW),
        Some(&["until-pr-merged".to_string()][..]),
        "the closed `[#wait-pr536-2]` must not release the row's own PR 534 gate"
    );
    assert!(
        blockers.deferred_ids().contains("q-8825029964d8"),
        "the drain defers the row as a clause blocker"
    );
    assert!(
        !blockers.tracked_item_blocks_row(MINTED_ROW),
        "no tracked item holds it yet, so admission still parks it"
    );
    assert!(
        !blockers.blocks_row(
            "[#q-c9679877db5a] follow-up: operator: merge PR 538 by hand. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-0000000000aa]"
        ),
        "a person's row is not an agent listener"
    );
    let pending: Vec<(String, String)> = pending_conditions(MINTED_UNDER_CLOSED_WAIT)
        .into_iter()
        .map(|pending| (pending.item, pending.clause.key()))
        .collect();
    assert_eq!(
        pending,
        vec![("q-8825029964d8".to_string(), PR534_KEY.to_string())],
        "settlement watches the row's condition under its gate id, and the closed \
         wait item's PR 536 condition is not pending"
    );
}

#[test]
fn settlement_releases_a_row_held_by_its_own_until_token() {
    let merged = |found: &UntilGithubRef, pull: bool| {
        (pull && found.number == 534).then_some((ObservedUpstream::Merged, 1_797_700_000))
    };
    let met = newly_met(MINTED_UNDER_CLOSED_WAIT, 0, &merged);
    assert_eq!(met.len(), 1, "{met:?}");
    assert_eq!(met[0].item, "q-8825029964d8");
    assert_eq!(met[0].key, PR534_KEY);
    let released = merge_until_met_markers(MINTED_UNDER_CLOSED_WAIT, &met).unwrap();
    assert!(
        !QueueBlockers::from_content(&released).blocks_row(MINTED_ROW),
        "{released}"
    );
    assert!(pending_conditions(&released).is_empty());
    assert!(
        newly_met(MINTED_UNDER_CLOSED_WAIT, 0, &never).is_empty(),
        "an open PR 534 keeps it held"
    );
}

#[test]
fn a_row_parked_on_an_open_wait_item_is_decided_by_that_item() {
    let content = "\
<!-- agent:queue id=\"main\" -->
- ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-3] [#q-c9679877db5a] follow-up: agent: after PR 534 merges, rebase PR 538. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-afdbff187fd0]
<!-- /agent:queue -->

<!-- agent:backlog -->
- [ ] [#wait-pr534-3] Run queue row once its outside dependency resolves. (stays open: until pr:merged:https://github.com/btakita/agent-doc/pull/534; waiting on https://github.com/btakita/agent-doc/pull/534 to merge)
<!-- /agent:backlog -->
";
    let row = "⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-3] [#q-c9679877db5a] follow-up: agent: after PR 534 merges, rebase PR 538. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-afdbff187fd0]";
    let blockers = QueueBlockers::from_content(content);
    assert!(blockers.tracked_item_blocks_row(row));
    assert_eq!(
        pending_conditions(content)
            .into_iter()
            .map(|pending| pending.item)
            .collect::<Vec<_>>(),
        vec!["wait-pr534-3".to_string()],
        "one pending condition, the tracked item's"
    );
    let marked = format!(
        "<!-- agent-doc:until-met wait-pr534-3 {PR534_KEY} merged@2026-12-20T00:00:00Z -->\n{content}"
    );
    assert!(!QueueBlockers::from_content(&marked).blocks_row(row));
}

#[test]
fn a_row_until_token_inside_code_or_malformed_is_prose() {
    let content = "\
<!-- agent:queue id=\"main\" -->
- agent: explain why `until=pr:merged:<url>` and until=pr:merged alone do not gate. [#q-1111111111aa]
<!-- /agent:queue -->
";
    let row = "agent: explain why `until=pr:merged:<url>` and until=pr:merged alone do not gate. [#q-1111111111aa]";
    assert!(!QueueBlockers::from_content(content).blocks_row(row));
    assert!(pending_conditions(content).is_empty());
}

const ISSUE_URL: &str = "https://github.com/o/r/issues/12";

/// `#untilcondition`: an upstream reference in an `after=` list reads as the
/// `until=` condition it names, under the same key, so one marker settles
/// either spelling. An `#id` in the same list is still an order id only.
#[test]
fn an_after_reference_reads_as_the_condition_it_names() {
    let text = "Ship. after=#a,https://GitHub.com/O/R/pull/461 after=github.com/o/r/issues/12.";
    let clauses = item_until_clauses(text);
    assert_eq!(
        clauses,
        vec![
            UntilClause {
                raw: format!("pr:merged:{PR_URL}"),
                parsed: Ok(UntilCondition::PrMerged(pr461())),
                form: ClauseForm::After,
            },
            UntilClause {
                raw: format!("issue:closed:{ISSUE_URL}"),
                parsed: Ok(UntilCondition::IssueClosed(UntilGithubRef {
                    number: 12,
                    ..pr461()
                })),
                form: ClauseForm::After,
            },
        ]
    );
    assert_eq!(
        backlog::item_after_deps(text),
        vec!["a".to_string()],
        "the URL is not the fake id `https`"
    );
    let spans: Vec<&str> = item_until_spans(text)
        .into_iter()
        .map(|span| &text[span])
        .collect();
    assert_eq!(
        spans,
        vec![
            "https://GitHub.com/O/R/pull/461",
            "github.com/o/r/issues/12"
        ],
        "the reference as written, so it is not completion evidence"
    );
    assert_eq!(
        item_until_clauses(&format!("x until=pr:merged:{PR_URL} after={PR_URL}")).len(),
        1,
        "the same condition is stated once"
    );
    assert!(item_until_clauses("plain after=#a,#b order").is_empty());
    assert!(item_until_clauses(&format!("quotes `after={PR_URL}` only")).is_empty());
    assert!(item_until_clauses(&format!("hereafter={PR_URL}")).is_empty());
}

/// A reference that is not a pull request or issue URL is reported like a
/// malformed `until=` token and fails closed. It never becomes an id.
#[test]
fn a_malformed_after_reference_is_reported_not_an_id() {
    for (reference, says) in [
        (
            "o/r#461",
            "does not say whether it is a pull request or an issue",
        ),
        (
            "https://github.com/o/r/tree/main",
            "takes a pull request URL",
        ),
        ("https://example.com/x", "takes a pull request URL"),
    ] {
        let text = format!("Ship. after={reference}");
        assert!(backlog::item_after_deps(&text).is_empty(), "{reference}");
        let clauses = item_until_clauses(&text);
        assert_eq!(clauses.len(), 1, "{reference}: {clauses:?}");
        let clause = &clauses[0];
        assert_eq!(clause.form, ClauseForm::After);
        assert_eq!(clause.raw, format!("after={reference}"));
        assert_eq!(clause.blocker_label(), "until-malformed");
        let diagnostic = clause.diagnostic().unwrap();
        assert!(
            diagnostic.starts_with(&format!("malformed condition `after={reference}`"))
                && diagnostic.contains(says),
            "{diagnostic}"
        );
        let content = doc(&text, "");
        assert_eq!(
            QueueBlockers::from_content(&content).blockers_for_row("do [#gated]"),
            Some(&["until-malformed".to_string()][..])
        );
        let pending = pending_conditions(&content);
        assert_eq!(pending.len(), 1, "preflight warns on it: {pending:?}");
        assert!(pending[0].clause.diagnostic().is_some());
    }
}

/// `after=<pull URL>` on a tracked item holds its row until the cache
/// records the merge, and `after=<issue URL>` until the close; the met
/// marker is the one an `until=` token would get.
#[test]
fn an_after_reference_gates_the_item_until_the_cache_records_it() {
    let content = doc(&format!("Promote. after={PR_URL}"), "");
    let blockers = QueueBlockers::from_content(&content);
    assert_eq!(
        blockers.blockers_for_row("do [#gated]"),
        Some(&["until-pr-merged".to_string()][..])
    );
    assert!(!blockers.blocks_row("do [#free]"));
    let open = |_: &UntilGithubRef, _: bool| Some((ObservedUpstream::Open, 60));
    assert!(newly_met(&content, 0, &open).is_empty());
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
    assert!(!QueueBlockers::from_content(&released).blocks_row("do [#gated]"));
    assert!(pending_conditions(&released).is_empty());

    let issue = doc(&format!("Promote. after={ISSUE_URL}"), "");
    assert_eq!(
        QueueBlockers::from_content(&issue).blockers_for_row("do [#gated]"),
        Some(&["until-issue-closed".to_string()][..])
    );
    let closed = |found: &UntilGithubRef, pull: bool| {
        (!pull && found.number == 12).then_some((ObservedUpstream::Closed, 180))
    };
    let met = newly_met(&issue, 0, &closed);
    assert_eq!(met.len(), 1, "{met:?}");
    assert_eq!(met[0].key, format!("issue:closed:{ISSUE_URL}"));
    let released = merge_until_met_markers(&issue, &met).unwrap();
    assert!(!QueueBlockers::from_content(&released).blocks_row("do [#gated]"));
}

/// An agent queue row's own `after=<pull URL>` gates that row under its gate
/// id, as its own `until=pr:merged:<url>` token would; a malformed reference
/// on a row is kept, so it fails closed and is reported.
#[test]
fn a_row_after_reference_gates_the_row_and_a_malformed_one_is_reported() {
    let row = format!("agent: rebase PR 538 after={PR_URL} [#q-1111111111aa]");
    let content = format!("<!-- agent:queue id=\"main\" -->\n- {row}\n<!-- /agent:queue -->\n");
    assert_eq!(
        row_until_tokens(&row),
        vec![UntilClause {
            raw: format!("pr:merged:{PR_URL}"),
            parsed: Ok(UntilCondition::PrMerged(pr461())),
            form: ClauseForm::After,
        }]
    );
    assert_eq!(
        QueueBlockers::from_content(&content).blockers_for_row(&row),
        Some(&["until-pr-merged".to_string()][..])
    );
    let merged = |found: &UntilGithubRef, pull: bool| {
        (pull && *found == pr461()).then_some((ObservedUpstream::Merged, 120))
    };
    let met = newly_met(&content, 0, &merged);
    assert_eq!(met.len(), 1, "{met:?}");
    assert_eq!(met[0].item, "q-1111111111aa");
    let released = merge_until_met_markers(&content, &met).unwrap();
    assert!(!QueueBlockers::from_content(&released).blocks_row(&row));

    let bad = "agent: rebase after=o/r#461 [#q-2222222222bb]";
    let content = format!("<!-- agent:queue id=\"main\" -->\n- {bad}\n<!-- /agent:queue -->\n");
    assert_eq!(
        QueueBlockers::from_content(&content).blockers_for_row(bad),
        Some(&["until-malformed".to_string()][..])
    );
    let pending = pending_conditions(&content);
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].clause.raw, "after=o/r#461");

    let ids = "agent: ship after=#a,#b [#q-3333333333cc]";
    assert!(row_until_tokens(ids).is_empty(), "an id list is unchanged");
}
