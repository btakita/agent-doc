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
        ("ci:green o/r@main", "ci:green"),
        ("release:asset v1 *.tar.gz", "release:asset"),
        (
            "issue:comment-after https://github.com/o/r/issues/1 2026-12-06",
            "issue:comment-after",
        ),
        ("pr:approved https://github.com/o/r/pull/1", "pr:approved"),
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
    ] {
        assert!(
            matches!(parse_condition(spec), Err(UntilError::Malformed { .. })),
            "{spec}: {:?}",
            parse_condition(spec)
        );
    }
    let clause = item_until_clauses("ship until=ci:green:o/r@main")
        .pop()
        .unwrap();
    assert_eq!(clause.blocker_label(), "until-unsupported");
    assert!(
        clause
            .diagnostic()
            .unwrap()
            .contains("unsupported condition type `ci:green`"),
        "{:?}",
        clause.diagnostic()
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
    let content = doc("CI. until=ci:green:o/r@main", "");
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
