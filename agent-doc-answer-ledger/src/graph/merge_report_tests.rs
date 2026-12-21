use super::*;

const PR535: &str = "https://github.com/haiven-dev/haiven-sdk/pull/535";

fn pr535() -> GithubUpstream {
    GithubUpstream::pull_request("haiven-dev", "haiven-sdk", 535)
}

/// The sdk-dev.md shape: a PR queue with `### <url>` headings, `%% %%`
/// metadata, a response tree, a gated agent child, a row elsewhere that waits
/// on the same tracked id, and backlog/review rows.
fn sdk_dev_like(report_child: &str) -> String {
    format!(
        "\
## Work <!-- agent:work -->
- [#wait-pr535] projection until pr:merged:{PR535}
<!-- /agent:work -->

## sdk-prs <!-- agent:run id=sdk-prs subagents -->
- ### https://github.com/haiven-dev/haiven-sdk/pull/520
  - %% chore!: promote %%
  - ⛔ ⟦blocked by prompt-blocker-a6⟧ [#wait-pr535] #address-adversarial | #pr-ready
- ### https://github.com/haiven-dev/haiven-sdk/pull/530
  - %% unrelated %%
  - [#other-row] agent: unrelated work
- ### {PR535}
  - %% fix(sdk): restore offline saves %%
  - %% open %%
{report_child}
    - **Response [#r-7c5e180c45ef]**
      - **Summary:** SDK #535 merged into sdk-dev.
  - ⛔ ⟦blocked by prompt-blocker-a6⟧ [#wait-prompt-blocker-a6] agent: Verify the release gate, then reconcile [#wait-pr535]. [#q-333b9fcec151]
- ### https://github.com/haiven-dev/haiven-sdk/pull/536
  - %% open %%
<!-- /agent:run -->

## Backlog <!-- agent:backlog queue=\"main\" -->
- [ ] [#wait-pr535] Run queue row `#520` after SDK #535 merged. (stays open: blocked behind #prompt-blocker-a6)
- [ ] [#wait-prompt-blocker-a6] Release-security verification after SDK #535 merged.
- [ ] [#unrelated] Something else.
- [x] [#done-cite] Finished {PR535} work.
- [ ] [#gate] advance after=https://github.com/haiven-dev/haiven-sdk/pull/535
<!-- /agent:backlog -->

## Review <!-- agent:review -->
- [/] [#prompt-blocker-a6] SDK promotion remains blocked by the strict archive check.
  - **Prompt:** {PR535}: #address-adversarial-push
- [ ] [#short] check haiven-dev/haiven-sdk#535 notes
<!-- /agent:review -->

## Exchange <!-- agent:exchange -->
- {PR535} merged
<!-- /agent:exchange -->
"
    )
}

#[test]
fn a_bare_merged_child_under_a_pull_heading_is_a_report() {
    let doc = sdk_dev_like("  - merged");
    let reports = merge_reports(&doc);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].upstream, pr535());
    assert_eq!(reports[0].text, "- merged");
}

#[test]
fn a_url_merged_row_and_a_shorthand_merged_row_are_reports() {
    for row in [
        format!("- {PR535} merged"),
        format!("- {PR535} merged."),
        format!("- {PR535} is merged [#q-abc123def456]"),
        format!("- 📥 {PR535}: merged"),
        "- haiven-dev/haiven-sdk#535 merged".to_string(),
        format!("- [SDK #535]({PR535}) merged"),
    ] {
        let doc = format!("<!-- agent:run id=main -->\n{row}\n<!-- /agent:run -->\n");
        let reports = merge_reports(&doc);
        assert_eq!(reports.len(), 1, "{row}: {reports:?}");
        assert_eq!(reports[0].upstream, pr535(), "{row}");
        assert_eq!(reports[0].line, 2, "{row}");
    }
}

#[test]
fn struck_prose_fenced_outside_queue_and_status_markers_are_not_reports() {
    for doc in [
        // Struck child (already processed).
        sdk_dev_like("  - ~~merged~~"),
        // The pull-request status marker agent-doc writes.
        sdk_dev_like("  - %% merged %%"),
        // A sentence, not a report.
        sdk_dev_like("  - I think it merged yesterday but CI is red"),
        // A bare `merged` with no pull heading above it.
        "<!-- agent:run id=main -->\n- merged\n<!-- /agent:run -->\n".to_string(),
        // Fenced.
        format!("<!-- agent:run id=main -->\n```\n- {PR535} merged\n```\n<!-- /agent:run -->\n"),
        // An issue URL does not merge.
        "<!-- agent:run id=main -->\n- https://github.com/o/r/issues/5 merged\n<!-- /agent:run -->\n"
            .to_string(),
    ] {
        let reports = merge_reports(&doc);
        assert!(reports.is_empty(), "{doc}\n{reports:?}");
    }
}

#[test]
fn a_report_under_a_struck_heading_is_not_live() {
    let doc =
        format!("<!-- agent:run id=main -->\n- ### ~~{PR535}~~\n  - merged\n<!-- /agent:run -->\n");
    assert!(merge_reports(&doc).is_empty());
}

#[test]
fn related_rows_cover_url_until_after_shorthand_heading_children_and_shared_ids() {
    let doc = sdk_dev_like("  - merged");
    let rows = related_rows(&doc, &pr535());
    let summary: Vec<(String, &str, &str)> = rows
        .iter()
        .map(|row| (row.ids.join(","), row.component.as_str(), row.role.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            // `agent:run` parses as a `queue` component.
            // The queue row under PR 520 that runs the backlog gate the merge waits on.
            ("wait-pr535".to_string(), "queue", "shares_id"),
            // The PR heading itself.
            (String::new(), "queue", "cites"),
            // The gated agent child under the PR 535 heading.
            (
                "wait-prompt-blocker-a6".to_string(),
                "queue",
                "under_heading"
            ),
            // Backlog rows the heading child carries by id.
            ("wait-pr535".to_string(), "backlog", "shares_id"),
            ("wait-prompt-blocker-a6".to_string(), "backlog", "shares_id"),
            // An `after=` URL is a condition.
            ("gate".to_string(), "backlog", "until"),
            // A `**Prompt:**` label counts for the row that owns it.
            ("prompt-blocker-a6".to_string(), "review", "cites"),
            ("short".to_string(), "review", "shorthand"),
        ],
        "{rows:#?}"
    );
}

#[test]
fn related_rows_skip_projections_exchange_checked_metadata_responses_and_reports() {
    let doc = sdk_dev_like("  - merged");
    let rows = related_rows(&doc, &pr535());
    let lines: Vec<usize> = rows.iter().map(|row| row.line).collect();
    let line_of = |needle: &str| {
        doc.lines()
            .position(|line| line.contains(needle))
            .map(|index| index + 1)
            .unwrap()
    };
    for needle in [
        "projection until", // agent:work projection
        "#done-cite",       // checked
        "%% open %%",       // metadata
        "**Summary:**",     // response tree
        "  - merged",       // the report itself
        "#other-row",       // under another heading
        "Something else",   // unrelated
    ] {
        assert!(
            !lines.contains(&line_of(needle)),
            "{needle} listed: {rows:#?}"
        );
    }
}
