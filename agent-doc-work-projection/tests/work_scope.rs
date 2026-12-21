//! `<!-- agent:work scope=… -->` renders the order tree of the node kinds it
//! names (`#agentworkscope`); without `scope=` the frontier is unchanged.

use agent_doc_work_projection::work::reconcile;

fn with_marker(marker: &str, rest: &str) -> String {
    format!(
        "## Status <!-- agent:status -->\n<!-- /agent:status -->\n\n## Work {marker}\n<!-- /agent:work -->\n{rest}"
    )
}

fn body(doc: &str) -> String {
    doc.split_once("<!-- /agent:work -->")
        .unwrap()
        .0
        .rsplit_once("-->\n")
        .unwrap()
        .1
        .to_string()
}

fn render(marker: &str, rest: &str) -> String {
    let doc = with_marker(marker, rest);
    let updated = reconcile(&doc).unwrap().unwrap_or(doc);
    assert!(
        reconcile(&updated).unwrap().is_none(),
        "a second render of an unchanged document is identical:\n{updated}"
    );
    assert!(
        updated.contains(&format!("## Work {marker}\n")),
        "the marker keeps its attribute:\n{updated}"
    );
    body(&updated)
}

/// The sdk-dev shape: four pull requests across repos, merged in order, with
/// one task between the last two.
const MERGE_CHAIN: &str = concat!(
    "\n## Run <!-- agent:run id=\"prs\" -->\n",
    "- do [#docs153] rebase https://github.com/o/docs/pull/153\n",
    "- do [#api1064] rebase https://github.com/o/api/pull/1064 until=pr:merged:https://github.com/o/docs/pull/153\n",
    "- do [#ct267] rebase https://github.com/o/contracts/pull/267 until=pr:merged:https://github.com/o/api/pull/1064\n",
    "- do [#sdk533] rebase https://github.com/o/sdk/pull/533 after=#bridge until=pr:merged:https://github.com/o/contracts/pull/267\n",
    "- do [#lonely] rebase https://github.com/o/sdk/pull/600\n",
    "- https://github.com/o/web/pull/12: #rebase |> #adversarial | #push until=pr:merged:https://github.com/o/api/pull/1064\n",
    "<!-- /agent:run -->\n",
    "\n## Backlog <!-- agent:backlog -->\n",
    "- [ ] [#bridge] regenerate clients until=pr:merged:https://github.com/o/api/pull/1064\n",
    "- [ ] [#wait-pr9] wait for the vendor until=pr:merged:https://github.com/v/r/pull/9\n",
    "- [ ] [#iss] close out until=issue:closed:https://github.com/o/api/issues/77\n",
    "- [ ] [#held] held work\n",
    "  (stays open: blocked behind #vendorgate)\n",
    "- [ ] [#after-held] follow on after=#held\n",
    "- [ ] [#plain] no edges\n",
    "<!-- /agent:backlog -->\n",
);

#[test]
fn scope_pr_draws_the_merge_order_and_keeps_the_chain_through_a_hidden_task() {
    let body = render("<!-- agent:work scope=pr -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Scope: `pr`.\n",
            "\n",
            "- [#docs153] do  rebase https://github.com/o/docs/pull/153\n",
            "  - [#api1064] do  rebase https://github.com/o/api/pull/1064 until=pr:merged:https://github.com/o/docs/pull/153\n",
            "    - [#ct267] do  rebase https://github.com/o/contracts/pull/267 until=pr:merged:https://github.com/o/api/pull/106…\n",
            "      - [#sdk533] do  rebase https://github.com/o/sdk/pull/533 after=#bridge until=pr:merged:https://github.com/o/cont… — after #bridge; ↑ also after #api1064\n",
            "    - [o/web#12](https://github.com/o/web/pull/12) https://github.com/o/web/pull/12: #rebase |> #adversarial | #push until=pr:merged:https://github.com…\n",
            "- [v/r#9](https://github.com/v/r/pull/9)\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}

#[test]
fn scope_task_hides_pull_requests_and_names_them_as_details() {
    let body = render("<!-- agent:work scope=task -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Scope: `task`.\n",
            "\n",
            "- [#bridge] regenerate clients until=pr:merged:https://github.com/o/api/pull/1064 — until pr:merged:https://github.com/o/api/pull/1064\n",
            "- [#wait-pr9] wait for the vendor until=pr:merged:https://github.com/v/r/pull/9 — until pr:merged:https://github.com/v/r/pull/9\n",
            "- [#iss] close out until=issue:closed:https://github.com/o/api/issues/77 — until issue:closed:https://github.com/o/api/issues/77\n",
            "- [#held] held work — blocked by #vendorgate\n",
            "  - [#after-held] follow on after=#held\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}

#[test]
fn scope_issue_draws_the_issue_a_condition_names() {
    let body = render("<!-- agent:work scope=issue -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Scope: `issue`.\n",
            "\n",
            "- [o/api#77](https://github.com/o/api/issues/77)\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}

#[test]
fn scope_gate_roots_the_gate_and_draws_what_it_holds() {
    let body = render("<!-- agent:work scope=gate -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Scope: `gate`.\n",
            "\n",
            "- [#vendorgate]\n",
            "  - [#held] held work\n",
            "    - [#after-held] follow on after=#held\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}

#[test]
fn comma_values_combine_quoted_spaced_and_in_any_case() {
    let body = render("<!-- agent:work scope=\"Task, ISSUE\" -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Scope: `issue`, `task`.\n",
            "\n",
            "- [#bridge] regenerate clients until=pr:merged:https://github.com/o/api/pull/1064 — until pr:merged:https://github.com/o/api/pull/1064\n",
            "- [#wait-pr9] wait for the vendor until=pr:merged:https://github.com/v/r/pull/9 — until pr:merged:https://github.com/v/r/pull/9\n",
            "- [#held] held work — blocked by #vendorgate\n",
            "  - [#after-held] follow on after=#held\n",
            "- [o/api#77](https://github.com/o/api/issues/77)\n",
            "  - [#iss] close out until=issue:closed:https://github.com/o/api/issues/77\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    let pr_task = render("<!-- agent:work scope=pr,task -->", MERGE_CHAIN);
    assert!(
        pr_task.contains(
            "    - [#ct267] do  rebase https://github.com/o/contracts/pull/267 until=pr:merged:https://github.com/o/api/pull/106…\n"
        ),
        "{pr_task}"
    );
    assert!(
        pr_task.contains("    - [#bridge] regenerate clients"),
        "the task nests under the pull request it waits on:\n{pr_task}"
    );
    assert!(
        pr_task.contains("[#sdk533]") && pr_task.contains("↑ also after #ct267"),
        "{pr_task}"
    );
}

#[test]
fn unknown_values_are_reported_and_known_values_still_apply() {
    let body = render("<!-- agent:work scope=issue,bogus -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Unknown `scope=` value `bogus`: expected `pr`, `issue`, `task`, `gate` or `subject`.\n",
            "\n",
            "Scope: `issue`.\n",
            "\n",
            "- [o/api#77](https://github.com/o/api/issues/77)\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    let body = render("<!-- agent:work scope=bogus -->", MERGE_CHAIN);
    assert_eq!(
        body,
        concat!(
            "Unknown `scope=` value `bogus`: expected `pr`, `issue`, `task`, `gate` or `subject`.\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    let body = render("<!-- agent:work scope -->", MERGE_CHAIN);
    assert!(
        body.starts_with(
            "`scope` names no value: expected `pr`, `issue`, `task`, `gate` or `subject`.\n"
        ),
        "{body}"
    );
}

#[test]
fn an_empty_scope_says_so() {
    let body = render(
        "<!-- agent:work scope=pr -->",
        "\n## Backlog <!-- agent:backlog -->\n- [ ] [#plain] no edges\n<!-- /agent:backlog -->\n",
    );
    assert_eq!(
        body,
        "Scope: `pr`.\n\nNothing in this scope.\n\nSee `agent-doc queue tree` for the full graph.\n"
    );
}

#[test]
fn no_scope_keeps_the_frontier_byte_for_byte() {
    // An edgeless pull-request row is a node only in a scoped render, so it
    // never turns a finished `after=` predecessor back into an open one.
    let rest = concat!(
        "\n## Run <!-- agent:run -->\n",
        "- do [#x] rebase https://github.com/o/r/pull/1\n",
        "<!-- /agent:run -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#next] continue after=#x\n",
        "<!-- /agent:backlog -->\n",
    );
    assert_eq!(
        render("<!-- agent:work -->", rest),
        concat!(
            "- **Ready** (1)\n",
            "  - [#next] continue after=#x — after #x\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    assert_eq!(
        render("<!-- agent:work scope=pr,task -->", rest),
        concat!(
            "Scope: `pr`, `task`.\n",
            "\n",
            "- [#x] do  rebase https://github.com/o/r/pull/1\n",
            "  - [#next] continue after=#x\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}

#[test]
fn a_met_merge_releases_the_edge_and_the_merged_pull_request_leaves_the_tree() {
    let rest = format!(
        "\n<!-- agent-doc:until-met api1064 pr:merged:https://github.com/o/docs/pull/153 merged -->\n{MERGE_CHAIN}"
    );
    let body = render("<!-- agent:work scope=pr -->", &rest);
    assert!(
        !body.contains("[#docs153]"),
        "nothing waits on the merged pull request any more:\n{body}"
    );
    assert!(
        body.starts_with("Scope: `pr`.\n\n- [#api1064] "),
        "the next pull request is a root:\n{body}"
    );
}

/// `#untilcondition`: `after=<pull URL>` is an `after` edge to that pull
/// request's node, drawn like `until=pr:merged:<url>` but named `after`. A
/// merged one is satisfied and draws nothing; an issue URL points at the
/// issue; a malformed reference stays a detail; `after=#id` is unchanged.
#[test]
fn an_after_pull_url_is_an_after_edge_to_the_pull_request() {
    let rest = concat!(
        "\n## Run <!-- agent:run -->\n",
        "- do [#docs153] rebase https://github.com/o/docs/pull/153\n",
        "- do [#api1064] rebase https://github.com/o/api/pull/1064 after=https://github.com/o/docs/pull/153\n",
        "- do [#ct267] rebase https://github.com/o/contracts/pull/267 after=https://github.com/v/r/pull/9,#api1064\n",
        "- do [#web12] rebase https://github.com/o/web/pull/12 after=https://github.com/o/api/issues/77\n",
        "- do [#bad] rebase https://github.com/o/web/pull/13 after=o/web#12\n",
        "<!-- /agent:run -->\n",
    );
    let tree = render("<!-- agent:work scope=pr,issue -->", rest);
    assert_eq!(
        tree,
        concat!(
            "Scope: `pr`, `issue`.\n",
            "\n",
            "- [#docs153] do  rebase https://github.com/o/docs/pull/153\n",
            "  - [#api1064] do  rebase https://github.com/o/api/pull/1064 after=https://github.com/o/docs/pull/153\n",
            "    - [#ct267] do  rebase https://github.com/o/contracts/pull/267 after=https://github.com/v/r/pull/9,#api1064 — ↑ also after v/r#9\n",
            "- [#bad] do  rebase https://github.com/o/web/pull/13 after=o/web#12 — after o/web#12\n",
            "- [v/r#9](https://github.com/v/r/pull/9)\n",
            "- [o/api#77](https://github.com/o/api/issues/77)\n",
            "  - [#web12] do  rebase https://github.com/o/web/pull/12 after=https://github.com/o/api/issues/77\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    assert!(
        !tree.contains("until "),
        "an after= reference is never drawn as an until edge:\n{tree}"
    );

    let merged = format!(
        "<!-- agent-doc:until-met api1064 pr:merged:https://github.com/o/docs/pull/153 merged@2026-12-21T00:00:00Z -->\n{rest}"
    );
    let doc = with_marker("<!-- agent:work scope=pr -->", &merged);
    let updated = reconcile(&doc).unwrap().unwrap_or(doc);
    let satisfied = body(&updated);
    assert!(
        satisfied.contains("- [#api1064] do  rebase https://github.com/o/api/pull/1064 after=https://github.com/o/docs/pull/153\n"),
        "a merged after= pull request is satisfied: the row is a root, still drawn:\n{satisfied}"
    );
    assert!(!satisfied.contains("- [#docs153]"), "{satisfied}");
}

/// `#agentworkscope` `subject`: each subject head (`#subjectgroup`) with the
/// pull-request rows directly under it and the count of live asks in its
/// tree. Its pull requests stay pull-request nodes for `scope=pr`.
const SUBJECTS: &str = concat!(
    "\n## Run <!-- agent:run -->\n",
    "- ### Auth rework [#auth]\n",
    "  - ### https://github.com/o/api/pull/10\n",
    "    - [#origin1] follow-up: operator: approve the api change [#q-a1]\n",
    "  - do [#sdk20] rebase https://github.com/o/sdk/pull/20 until=pr:merged:https://github.com/o/api/pull/10\n",
    "  - [#origin1] follow-up: operator: decide the token format for https://github.com/o/sdk/pull/20 [#q-a2]\n",
    "  - ~~[#origin1] follow-up: operator: an answered ask [#q-a3]~~\n",
    "  - do [#notes] write the migration notes\n",
    "- ### Quiet topic [#quiet]\n",
    "  - do [#idle] look later\n",
    "- do [#web30] rebase https://github.com/o/web/pull/30 until=pr:merged:https://github.com/o/sdk/pull/20\n",
    "<!-- /agent:run -->\n",
);

#[test]
fn scope_subject_draws_each_subject_with_its_pull_requests_and_live_asks() {
    assert_eq!(
        render("<!-- agent:work scope=subject -->", SUBJECTS),
        concat!(
            "Scope: `subject`.\n",
            "\n",
            "- [#auth] Auth rework — 2 live asks\n",
            "  - [o/api#10](https://github.com/o/api/pull/10) https://github.com/o/api/pull/10\n",
            "  - [#sdk20] do  rebase https://github.com/o/sdk/pull/20 until=pr:merged:https://github.com/o/api/pull/10 — ↑ also after o/api#10\n",
            "- [#quiet] Quiet topic\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}

#[test]
fn scope_subject_composes_with_pr_and_pr_alone_still_reads_nested_pull_requests() {
    assert_eq!(
        render("<!-- agent:work scope=pr,subject -->", SUBJECTS),
        concat!(
            "Scope: `pr`, `subject`.\n",
            "\n",
            "- [#auth] Auth rework — 2 live asks\n",
            "  - [o/api#10](https://github.com/o/api/pull/10) https://github.com/o/api/pull/10\n",
            "  - [#sdk20] do  rebase https://github.com/o/sdk/pull/20 until=pr:merged:https://github.com/o/api/pull/10 — ↑ also after o/api#10\n",
            "    - [#web30] do  rebase https://github.com/o/web/pull/30 until=pr:merged:https://github.com/o/sdk/pull/20\n",
            "- [#quiet] Quiet topic\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    assert_eq!(
        render("<!-- agent:work scope=pr -->", SUBJECTS),
        concat!(
            "Scope: `pr`.\n",
            "\n",
            "- [o/api#10](https://github.com/o/api/pull/10) https://github.com/o/api/pull/10\n",
            "  - [#sdk20] do  rebase https://github.com/o/sdk/pull/20 until=pr:merged:https://github.com/o/api/pull/10\n",
            "    - [#web30] do  rebase https://github.com/o/web/pull/30 until=pr:merged:https://github.com/o/sdk/pull/20\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
    assert_eq!(
        render("<!-- agent:work -->", SUBJECTS),
        concat!(
            "- **Until** (1)\n",
            "  - [#web30] do  rebase https://github.com/o/web/pull/30 until=pr:merged:https://github.com/o/sdk/pull/20 — until pr:merged:https://github.com/o/sdk/pull/20\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        ),
        "the unscoped frontier does not read subject trees"
    );
}

#[test]
fn a_subject_title_naming_a_pull_request_is_still_a_subject() {
    let rest = concat!(
        "\n## Run <!-- agent:run -->\n",
        "- ### Rollout of https://github.com/o/api/pull/10 [#rollout]\n",
        "  - do [#docs] write the docs\n",
        "<!-- /agent:run -->\n",
    );
    assert_eq!(
        render("<!-- agent:work scope=pr,subject -->", rest),
        concat!(
            "Scope: `pr`, `subject`.\n",
            "\n",
            "- [#rollout] Rollout of https://github.com/o/api/pull/10\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        )
    );
}
