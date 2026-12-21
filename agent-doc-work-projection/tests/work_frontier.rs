//! `agent:work` shows the frontier of the synced graph and sits between
//! `agent:status` and `agent:loose-ends`.

use agent_doc_work_projection::work::reconcile;

const POINTER: &str = "See `agent-doc queue tree` for the full graph.\n";

fn project(doc: &str) -> String {
    reconcile(doc)
        .unwrap()
        .expect("the frontier projection changes the document")
}

fn section_at(doc: &str, marker: &str) -> usize {
    doc.find(marker)
        .unwrap_or_else(|| panic!("missing {marker} in:\n{doc}"))
}

#[test]
fn frontier_lands_after_status_and_before_loose_ends() {
    let doc = concat!(
        "## Status <!-- agent:status -->\n",
        "<!-- /agent:status -->\n",
        "\n## Worktrees <!-- agent:worktrees -->\n",
        "<!-- /agent:worktrees -->\n",
        "\n## Loose ends <!-- agent:loose-ends -->\n",
        "<!-- /agent:loose-ends -->\n",
        "\n## Run <!-- agent:run -->\n",
        "- do [#root] (stays open: blocked behind #vendor)\n",
        "- do [#later] until=time:2099-01-01T00:00:00Z\n",
        "- remember the milk\n",
        "- ~~do [#struck] after=#finished~~\n",
        "- do [#queued] follow up after=#finished\n",
        "  - do [#child] nested after=#finished\n",
        "<!-- /agent:run -->\n",
        "\n## Review <!-- agent:review -->\n",
        "- [ ] [#rev] review the gate\n",
        "  (stays open: blocked behind #gate)\n",
        "<!-- /agent:review -->\n",
        "\n## Todo <!-- agent:todo -->\n",
        "- [ ] [#td] operator step after=#finished\n",
        "<!-- /agent:todo -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#root] ship the root\n",
        "- [ ] [#next] ship the next after=#root\n",
        "- [ ] [#plain] no edges here\n",
        "- [ ] [#hold] wait on vendor\n",
        "  (stays open: blocked behind #gate)\n",
        "- [ ] [#later] scheduled\n",
        "  until=time:2099-01-01T00:00:00Z\n",
        "- [x] [#finished] already done\n",
        "- [ ] [#afterdone] continue after=#finished\n",
        "<!-- /agent:backlog -->\n",
        "\n## Icebox <!-- agent:icebox -->\n",
        "- [ ] [#parked] parked after=#root\n",
        "<!-- /agent:icebox -->\n",
    );
    let updated = project(doc);
    let status = section_at(&updated, "<!-- /agent:status -->");
    let work = section_at(&updated, "<!-- agent:work -->");
    let worktrees = section_at(&updated, "<!-- agent:worktrees -->");
    let loose = section_at(&updated, "<!-- agent:loose-ends -->");
    assert!(
        status < work && work < worktrees && worktrees < loose,
        "agent:work sits after status and before loose ends:\n{updated}"
    );
    let body = updated
        .split_once("<!-- agent:work -->")
        .unwrap()
        .1
        .split_once("<!-- /agent:work -->")
        .unwrap()
        .0;
    assert_eq!(
        body,
        concat!(
            "\n- **Ready** (3)\n",
            "  - [#afterdone] continue after=#finished — after #finished\n",
            "  - [#td] operator step after=#finished — after #finished\n",
            "  - [#queued] do  follow up after=#finished — after #finished\n",
            "- **Blocked behind** (3)\n",
            "  - [#rev] review the gate — blocked by #gate\n",
            "  - [#root] ship the root — blocked by #vendor\n",
            "  - [#hold] wait on vendor — blocked by #gate\n",
            "- **Until** (1)\n",
            "  - [#later] scheduled — until time:2099-01-01T00:00:00Z\n",
            "\n",
            "See `agent-doc queue tree` for the full graph.\n",
        ),
        "{updated}"
    );
    for absent in [
        "[#next]",
        "[#plain]",
        "[#parked]",
        "[#child]",
        "[#struck]",
        "remember the milk",
    ] {
        assert!(
            !body.contains(absent),
            "{absent} is not on the frontier:\n{body}"
        );
    }
    assert!(reconcile(&updated).unwrap().is_none());
}

#[test]
fn an_empty_frontier_still_points_at_the_full_graph() {
    let doc = concat!(
        "## Status <!-- agent:status -->\n",
        "<!-- /agent:status -->\n",
        "\n## Loose ends <!-- agent:loose-ends -->\n",
        "<!-- /agent:loose-ends -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#plain] no edges here\n",
        "<!-- /agent:backlog -->\n",
        "\n## Icebox <!-- agent:icebox -->\n",
        "- [ ] [#parked] parked after=#plain\n",
        "<!-- /agent:icebox -->\n",
    );
    let updated = project(doc);
    assert!(
        section_at(&updated, "<!-- /agent:status -->")
            < section_at(&updated, "<!-- agent:work -->")
            && section_at(&updated, "<!-- agent:work -->")
                < section_at(&updated, "<!-- agent:loose-ends -->")
    );
    let body = updated
        .split_once("<!-- agent:work -->")
        .unwrap()
        .1
        .split_once("<!-- /agent:work -->")
        .unwrap()
        .0;
    assert_eq!(body, &format!("\nNothing on the frontier.\n\n{POINTER}"));
    assert!(reconcile(&updated).unwrap().is_none());
}

#[test]
fn ready_rows_stop_at_seven() {
    let mut backlog = String::from("## Backlog <!-- agent:backlog -->\n");
    for n in 1..=9 {
        backlog.push_str(&format!("- [ ] [#r{n}] item {n} after=#gone\n"));
    }
    backlog.push_str("<!-- /agent:backlog -->\n");
    let doc = format!("## Status <!-- agent:status -->\n<!-- /agent:status -->\n\n{backlog}");
    let updated = project(&doc);
    let body = updated
        .split_once("<!-- agent:work -->")
        .unwrap()
        .1
        .split_once("<!-- /agent:work -->")
        .unwrap()
        .0;
    assert!(body.contains("- **Ready** (9)\n"));
    assert!(body.contains("  - [#r7] item 7 after=#gone — after #gone\n"));
    assert!(body.contains("  - +2 more\n"));
    assert!(!body.contains("[#r8]"));
    assert!(!body.contains("[#r9]"));
    assert!(body.ends_with(&format!("\n{POINTER}")));
}

#[test]
fn a_met_tracked_until_is_not_resurrected_by_the_queue_row() {
    let doc = concat!(
        "## Status <!-- agent:status -->\n",
        "<!-- /agent:status -->\n",
        "<!-- agent-doc:until-met later time:2099-01-01T00:00:00Z -->\n",
        "\n## Run <!-- agent:run -->\n",
        "- do [#later] until=time:2099-01-01T00:00:00Z\n",
        "<!-- /agent:run -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#later] scheduled\n",
        "  (stays open: blocked behind #gate)\n",
        "  until=time:2099-01-01T00:00:00Z\n",
        "<!-- /agent:backlog -->\n",
    );
    let updated = project(doc);
    assert!(updated.contains("[#later] scheduled — blocked by #gate"));
    assert!(!updated.contains("**Until**"));
    assert!(!updated.contains("until time:"));
}

#[test]
fn a_duplicate_work_section_is_left_unchanged() {
    let doc = concat!(
        "## Status <!-- agent:status -->\n",
        "<!-- /agent:status -->\n",
        "\n## Work <!-- agent:work -->\n",
        "first\n",
        "<!-- /agent:work -->\n",
        "\n## Work <!-- agent:work -->\n",
        "second\n",
        "<!-- /agent:work -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#root] ship the root\n",
        "- [ ] [#next] next after=#root\n",
        "<!-- /agent:backlog -->\n",
    );
    assert!(reconcile(doc).unwrap().is_none());
}

#[test]
fn a_fragment_without_status_or_work_is_unchanged() {
    let doc = concat!(
        "## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#root] ship the root\n",
        "- [ ] [#next] next after=#root\n",
        "<!-- /agent:backlog -->\n",
    );
    assert!(reconcile(doc).unwrap().is_none());
}

#[test]
fn an_established_work_section_stays_where_it_is() {
    let doc = concat!(
        "## Status <!-- agent:status -->\n",
        "<!-- /agent:status -->\n",
        "\n## Loose ends <!-- agent:loose-ends -->\n",
        "<!-- /agent:loose-ends -->\n",
        "\n## Exchange <!-- agent:exchange -->\n",
        "<!-- anchor -->\n",
        "<!-- /agent:exchange -->\n",
        "\n## Work <!-- agent:work -->\n",
        "stale\n",
        "<!-- /agent:work -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#root] ship the root\n",
        "- [ ] [#next] next after=#root\n",
        "<!-- /agent:backlog -->\n",
    );
    let updated = project(doc);
    assert!(
        section_at(&updated, "<!-- agent:loose-ends -->") < section_at(&updated, "<!-- anchor -->")
    );
    assert!(section_at(&updated, "<!-- anchor -->") < section_at(&updated, "<!-- agent:work -->"));
    let body = updated
        .split_once("<!-- agent:work -->")
        .unwrap()
        .1
        .split_once("<!-- /agent:work -->")
        .unwrap()
        .0;
    assert!(body.contains("[#root] ship the root\n"));
    assert!(!body.contains("[#next]"));
    assert!(!body.contains("stale"));
    assert!(reconcile(&updated).unwrap().is_none());
}

/// `#untilcondition`: `after=<pull URL>` waits on the upstream cache, so the
/// item sits in **Until** until a marker records the merge; its `#id`
/// sibling in the same list is still an ordinary `after` edge.
#[test]
fn an_after_pull_url_is_in_the_until_group_until_the_merge_is_recorded() {
    let doc = concat!(
        "## Status <!-- agent:status -->\n",
        "<!-- /agent:status -->\n",
        "\n## Backlog <!-- agent:backlog -->\n",
        "- [ ] [#root] ship the root\n",
        "- [ ] [#merge] merge next after=https://github.com/o/r/pull/534\n",
        "- [ ] [#next] next after=#root,https://github.com/o/r/pull/534\n",
        "<!-- /agent:backlog -->\n",
    );
    let updated = project(doc);
    assert!(
        updated.contains(concat!(
            "- **Until** (2)\n",
            "  - [#merge] merge next after=https://github.com/o/r/pull/534 — until pr:merged:https://github.com/o/r/pull/534\n",
            "  - [#next] next after=#root,https://github.com/o/r/pull/534 — until pr:merged:https://github.com/o/r/pull/534\n",
        )),
        "{updated}"
    );
    assert!(
        !updated.contains("#https"),
        "no fake `https` id:\n{updated}"
    );

    let merged = format!(
        "<!-- agent-doc:until-met merge pr:merged:https://github.com/o/r/pull/534 merged@2026-12-21T00:00:00Z -->\n\
         <!-- agent-doc:until-met next pr:merged:https://github.com/o/r/pull/534 merged@2026-12-21T00:00:00Z -->\n{doc}"
    );
    let updated = project(&merged);
    let work = updated
        .split_once("<!-- agent:work -->")
        .unwrap()
        .1
        .split_once("<!-- /agent:work -->")
        .unwrap()
        .0;
    assert_eq!(
        work,
        format!("\n- **Ready** (1)\n  - [#root] ship the root\n\n{POINTER}"),
        "released; #next still waits on the open #root"
    );
}
