//! `#prgroup` tests. The fixtures are the 2026-12-14 live shape, anonymized:
//! a queue of pull-request rows with follow-up rows as column-0 siblings.

use super::*;

const PR12: &str = "https://github.com/example/app/pull/12";
const PR13: &str = "https://github.com/example/app/pull/13";

fn unclaimed(_: &str) -> bool {
    false
}

fn group(document: &str) -> String {
    group_followups_under_heads(document, &unclaimed).0
}

/// The intermixed queue: asks of pull request 12 and 13 sit beside the pull
/// requests, with rows that belong to no pull request.
fn flat() -> String {
    format!(
        concat!(
            "## Pull requests <!-- agent:run id=prs subagents keep -->\n",
            "- ### {pr12}\n",
            "  - %% feat(app): add the export %%\n",
            "  - %% review required %%\n",
            "  - ~~#review [#q-aaaa00000001]~~\n",
            "    - **Response [#r-0123456789ab]**\n",
            "      - **Summary:** Reviewed.\n",
            "      - **State:** Complete.\n",
            "- ### 🙋 [#q-aaaa00000001] follow-up: operator: decide the export format. [operator-verify] [#q-aaaa00000002]\n",
            "  - CSV only.\n",
            "    - **Response [#r-1123456789ab]**\n",
            "      - **Summary:** Recorded.\n",
            "      - **State:** Complete.\n",
            "- ### ~~Implement {pr13} |> #review [#q-bbbb00000001]~~\n",
            "- ### [#q-bbbb00000001] follow-up: human (reviewer): approve the fix. [operator-verify] [#q-bbbb00000002]\n",
            "- ### {pr13}\n",
            "  - %% fix(app): repair the import %%\n",
            "- ### 🙋 [#q-cccc00000001] follow-up: operator: rotate the deploy token. [operator-verify] [#q-cccc00000002]\n",
            "- ### [#q-dddd00000001] follow-up: human (reviewer): re-review {pr13} at `abc1234`. [operator-verify] [#q-dddd00000002]\n",
            "- 📥 [#q-eeee00000001] follow-up: agent: rebase app#12 onto main. [#q-eeee00000002]\n",
            "- ### 🙋 [#q-eeee00000002] follow-up: operator: confirm the rebase. [operator-verify] [#q-eeee00000003]\n",
            "- ### 🙋 [#q-ffff00000001] follow-up: operator: merge app #12, then app #13. [operator-verify] [#q-ffff00000002]\n",
            "<!-- /agent:run -->\n",
        ),
        pr12 = PR12,
        pr13 = PR13,
    )
}

fn grouped() -> String {
    format!(
        concat!(
            "## Pull requests <!-- agent:run id=prs subagents keep -->\n",
            "- ### {pr12}\n",
            "  - %% feat(app): add the export %%\n",
            "  - %% review required %%\n",
            "  - ~~#review [#q-aaaa00000001]~~\n",
            "    - **Response [#r-0123456789ab]**\n",
            "      - **Summary:** Reviewed.\n",
            "      - **State:** Complete.\n",
            "  - 🙋 [#q-aaaa00000001] follow-up: operator: decide the export format. [operator-verify] [#q-aaaa00000002]\n",
            "    - CSV only.\n",
            "      - **Response [#r-1123456789ab]**\n",
            "        - **Summary:** Recorded.\n",
            "        - **State:** Complete.\n",
            "  - 📥 [#q-eeee00000001] follow-up: agent: rebase app#12 onto main. [#q-eeee00000002]\n",
            "  - 🙋 [#q-eeee00000002] follow-up: operator: confirm the rebase. [operator-verify] [#q-eeee00000003]\n",
            "- ### ~~Implement {pr13} |> #review [#q-bbbb00000001]~~\n",
            "- ### {pr13}\n",
            "  - %% fix(app): repair the import %%\n",
            "  - [#q-bbbb00000001] follow-up: human (reviewer): approve the fix. [operator-verify] [#q-bbbb00000002]\n",
            "  - [#q-dddd00000001] follow-up: human (reviewer): re-review {pr13} at `abc1234`. [operator-verify] [#q-dddd00000002]\n",
            "- ### 🙋 [#q-cccc00000001] follow-up: operator: rotate the deploy token. [operator-verify] [#q-cccc00000002]\n",
            "- ### 🙋 [#q-ffff00000001] follow-up: operator: merge app #12, then app #13. [operator-verify] [#q-ffff00000002]\n",
            "<!-- /agent:run -->\n",
        ),
        pr12 = PR12,
        pr13 = PR13,
    )
}

/// Each ask moves under its pull request with its answers: by an origin in
/// the head's tree, by an origin row naming the pull request, by its own
/// URL, by `<repo>#<n>`, and by an origin that was grouped a round earlier.
/// A row about no pull request and a row naming two stay at column 0.
#[test]
fn followups_group_under_their_pull_request_head() {
    let (repaired, repairs) = group_followups_under_heads(&flat(), &unclaimed);
    assert_eq!(repaired, grouped());
    assert_eq!(repairs.len(), 5, "{repairs:?}");
    assert!(
        repairs
            .iter()
            .all(|repair| repair.kind == SelfRepairKind::UngroupedFollowupRow)
    );
    assert!(repairs[0].detail.contains("(now under "), "{repairs:?}");
}

#[test]
fn a_second_run_changes_nothing() {
    let (again, repairs) = group_followups_under_heads(&grouped(), &unclaimed);
    assert_eq!(again, grouped());
    assert!(repairs.is_empty(), "{repairs:?}");
}

/// The whole self-repair pass reaches the same document and stays there.
#[test]
fn self_repair_groups_and_is_idempotent() {
    let repair = |document: &str| {
        crate::self_repair::self_repair_document_with_claims(
            document,
            &|_, _| false,
            &|_| false,
            &|_| false,
            &unclaimed,
        )
    };
    let (repaired, repairs) = repair(&flat()).expect("repaired");
    assert_eq!(repaired, grouped());
    assert!(
        repairs
            .iter()
            .any(|repair| repair.kind.as_str() == "ungrouped_followup_row")
    );
    assert_eq!(repair(&repaired), None);
}

fn queue(rows: &str) -> String {
    format!("<!-- agent:run id=prs -->\n{rows}<!-- /agent:run -->\n")
}

/// Rows the rule cannot place keep their bytes and their place.
#[test]
fn rows_without_one_provable_head_stay() {
    let cases = [
        // The origin is gone and the row names no pull request.
        "- 🙋 [#q-gone00000001] follow-up: operator: decide the name. [operator-verify] [#q-1]\n",
        // A bare number alone names nothing.
        "- 🙋 [#q-gone00000001] follow-up: operator: approve #12. [operator-verify] [#q-1]\n",
        // Two pull requests.
        "- 🙋 [#q-gone00000001] follow-up: operator: merge app#12 after https://github.com/example/app/pull/13. [operator-verify]\n",
        // One pull request and an unrelated number.
        "- 🙋 [#q-gone00000001] follow-up: operator: approve app#12 once #40 is in. [operator-verify]\n",
        // Another repository's pull request with the same number.
        "- 🙋 [#q-gone00000001] follow-up: operator: approve other#12 and https://github.com/example/other/pull/12.\n",
        // A pull request with no head in this queue.
        "- 🙋 [#q-gone00000001] follow-up: operator: approve https://github.com/example/app/pull/99.\n",
        // A struck follow-up row is finished work.
        "- ~~🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify]~~\n",
        // A worker holds the row.
        "- 🚧 [#subagent:fix#1] [#q-gone00000001] follow-up: agent: fix app#12.\n",
        // A worker holds an answer under the row.
        "- 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify]\n  - ☑️ [#subagent:ans#1] yes\n",
        // Not a follow-up row.
        "- #gh-fix https://github.com/example/app/pull/12#discussion_r1\n",
        // A fenced line in the subtree.
        "- 🙋 [#q-gone00000001] follow-up: operator: approve app#12.\n  ```\n  code\n  ```\n",
    ];
    for case in cases {
        let document = queue(&format!(
            "- {PR12}\n  - %% a %%\n- {PR13}\n  - %% b %%\n{case}"
        ));
        assert_eq!(group(&document), document, "{case}");
    }
}

/// The claim ledger's answer keeps a row in place even with no label on it.
#[test]
fn a_ledger_claimed_row_stays() {
    let document = queue(&format!(
        "- {PR12}\n  - %% a %%\n- 📥 [#q-gone00000001] follow-up: agent: fix app#12. [#q-1]\n"
    ));
    let claimed = |row: &str| row.contains("fix app#12");
    assert_eq!(group_followups_under_heads(&document, &claimed).0, document);
    assert_ne!(group(&document), document);
}

/// A struck head is closed: nothing moves under it, and two live heads for
/// one pull request name no single head.
#[test]
fn a_struck_or_duplicated_head_takes_no_rows() {
    let ask = "- 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify]\n";
    for heads in [
        format!("- ### ~~{PR12}~~\n"),
        format!("- {PR12}\n  - %% a %%\n- {PR12}\n  - %% a %%\n"),
        // Pending work: a childless URL row runs the queue's preset.
        format!("- {PR12}\n"),
        // Running work.
        format!("- 🚧 [#subagent:pr#1] {PR12}\n  - %% a %%\n"),
    ] {
        let document = queue(&format!("{heads}{ask}"));
        assert_eq!(group(&document), document, "{heads}");
    }
}

/// An `agent:loop` restores its rows every pass and is never edited; a
/// Waiting-on-you tree keeps its own shape.
#[test]
fn loops_are_left_alone() {
    let document = format!(
        "<!-- agent:loop id=watch interval=1h -->\n- {PR12}\n  - %% a %%\n- 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify]\n<!-- /agent:loop -->\n"
    );
    assert_eq!(group(&document), document);
}

/// The head's own response tree stays its last child, and a locked or
/// id-carrying head is still a head.
#[test]
fn rows_land_before_the_heads_response_tree() {
    let document = queue(&format!(
        concat!(
            "- ### 🔒 {pr} [#q-aaaa00000009]\n",
            "  - %% draft %%\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Summary:** Waiting on review.\n",
            "- ### 🙋 [#q-aaaa00000009] follow-up: operator: approve it. [operator-verify] [#q-1]\n",
        ),
        pr = PR12
    ));
    assert_eq!(
        group(&document),
        queue(&format!(
            concat!(
                "- ### 🔒 {pr} [#q-aaaa00000009]\n",
                "  - %% draft %%\n",
                "  - 🙋 [#q-aaaa00000009] follow-up: operator: approve it. [operator-verify] [#q-1]\n",
                "  - **Response [#r-0123456789ab]**\n",
                "    - **Summary:** Waiting on review.\n",
            ),
            pr = PR12
        ))
    );
}

/// A row above its head moves down to it; the legacy title form and an
/// `<owner>/<repo>#<n>` reference are read too; a body with no final newline
/// keeps every line whole.
#[test]
fn rows_above_the_head_and_legacy_titles_move() {
    let document = format!(
        "<!-- agent:run id=prs -->\n- 🙋 follow up on an action item from `gone`: operator: approve Example/App#12. [operator-verify]\n- other work\n- {PR12}\n  - %% a %%<!-- /agent:run -->\n"
    );
    assert_eq!(
        group(&document),
        format!(
            "<!-- agent:run id=prs -->\n- other work\n- {PR12}\n  - %% a %%\n  - 🙋 follow up on an action item from `gone`: operator: approve Example/App#12. [operator-verify]\n<!-- /agent:run -->\n"
        )
    );
}

#[test]
fn named_pull_request_reads_urls_and_repo_shorthand() {
    let rows_text = format!("- {PR12}\n  - %% a %%\n- {PR13}\n  - %% b %%\n");
    let rows = rows_of(&rows_text);
    let heads = live_heads(&rows, &unclaimed);
    assert_eq!(heads.len(), 2);
    let named = |text: &str| named_pull_request(text, &heads);
    assert_eq!(named("approve app#12").as_deref(), Some(PR12));
    assert_eq!(named("approve app #12 (PR #12)").as_deref(), Some(PR12));
    assert_eq!(named("see example/app#13.").as_deref(), Some(PR13));
    assert_eq!(
        named("see https://github.com/Example/App/pull/12/files#diff-1, then go").as_deref(),
        Some(PR12)
    );
    assert_eq!(named("approve #12"), None);
    assert_eq!(named("approve myapp#12"), None);
    assert_eq!(named("approve app#12 and app#13"), None);
    assert_eq!(named("approve app#12 [#12]").as_deref(), Some(PR12));
    assert_eq!(named("https://github.com/example/app/pull/12x"), None);
    assert_eq!(named("https://github.com/example/app/issues/12"), None);
}

/// Consumers read the same rows before and after the move: the loose-ends
/// digest, the open rows `queue tree` serves an editor, and the rows that
/// hold a turn open.
#[test]
fn consumers_find_the_same_rows_nested() {
    let (before, after) = (flat(), grouped());
    let ends = |document: &str| {
        let mut ends = crate::loose_ends::loose_ends(document)
            .unwrap()
            .into_iter()
            .map(|end| (end.group, end.id))
            .collect::<Vec<_>>();
        ends.sort_by(|a, b| a.1.cmp(&b.1));
        ends
    };
    assert_eq!(ends(&before), ends(&after));
    assert_eq!(ends(&after).len(), 5, "{:?}", ends(&after));

    let open_rows = |document: &str| {
        let tree = crate::queue_tree::queue_tree(
            document,
            &crate::queue_tree::QueueTreeOptions::default(),
        )
        .unwrap();
        let mut rows = tree
            .nodes
            .iter()
            .filter(|node| node.id.as_deref().is_some_and(|id| id.starts_with("q-")))
            .map(|node| (node.id.clone().unwrap(), node.state, node.closed))
            .collect::<Vec<_>>();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    };
    assert_eq!(open_rows(&before), open_rows(&after));

    let debts = |document: &str| {
        let mut rows = crate::transient_closeout::live_transient_debts(document)
            .unwrap()
            .into_iter()
            .map(|debt| crate::followup_provenance::followup_row_key(&debt.row))
            .collect::<Vec<_>>();
        rows.sort();
        rows
    };
    assert_eq!(debts(&before), debts(&after));
}

/// The agent follow-up under a head is still the next dispatchable row, and
/// an operator ask under a head is still never dispatched.
#[test]
fn drain_selection_reads_nested_followups() {
    use crate::queue_continuation::{DrainScope, dispatchable_head_prompt_text};
    let document = |rows: &str| {
        format!(
            "<!-- agent:run id=prs go -->\n- {PR12}\n  - %% draft %%\n{rows}<!-- /agent:run -->\n"
        )
    };
    let agent =
        "- 📥 [#q-gone00000001] follow-up: agent: rebase app#12 onto main. [#q-eeee00000002]\n";
    let ask = "- 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify] [#q-eeee00000003]\n";
    for scope in [DrainScope::InSessionLoop, DrainScope::Supervisor] {
        let flat = document(agent);
        let nested = group(&flat);
        assert_ne!(nested, flat);
        let head = dispatchable_head_prompt_text(&nested, scope).expect("agent row dispatches");
        assert!(head.contains("rebase app#12 onto main"), "{head}");
        let flat = document(ask);
        let nested = group(&flat);
        assert_ne!(nested, flat);
        assert_eq!(
            dispatchable_head_prompt_text(&nested, scope),
            dispatchable_head_prompt_text(&flat, scope)
        );
    }
}

/// A struck head with a live ask under it is not deletable: `queue
/// delete-tree` removes nothing, and tree status still lists the ask as the
/// operator's.
#[test]
fn a_struck_head_with_a_live_ask_is_not_deletable() {
    let document = format!(
        concat!(
            "<!-- agent:run id=prs -->\n",
            "- ### ~~{pr}~~\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Summary:** Merged.\n",
            "    - **State:** Complete.\n",
            "  - 🙋 [#q-aaaa00000001] follow-up: operator: delete the release branch. [operator-verify] [#q-aaaa00000002]\n",
            "<!-- /agent:run -->\n",
        ),
        pr = PR12
    );
    let status = crate::tree_status::tree_status(&document, 2).unwrap();
    assert!(status.deletable.is_empty(), "{:?}", status.deletable);
    assert_eq!(status.you.len(), 1, "{:?}", status.you);
    let plan = crate::tree_status::plan_delete_deletable(&document, 2).unwrap();
    assert_eq!(plan.removed_lines, 0);
    assert_eq!(plan.document, document);
}

/// `#parentstrike` closes a head without losing its asks: the open follow-up
/// rows are lifted out first, and the struck head takes none back.
#[test]
fn closing_a_head_lifts_its_asks_and_they_stay_out() {
    let document = queue(&format!(
        "- {PR12}\n  - %% draft %%\n  - 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify] [#q-1]\n- later\n"
    ));
    let start = document.find("- https://").unwrap();
    let plan = crate::followup_lift::plan_parent_close(&document, start, &unclaimed).unwrap();
    assert!(plan.open_rows.is_empty(), "{:?}", plan.open_rows);
    assert_eq!(plan.lifted.len(), 1);
    let struck = plan
        .document
        .replacen(&format!("- {PR12}\n"), &format!("- ~~{PR12}~~\n"), 1);
    assert!(
        struck.contains("\n- 🙋 [#q-gone00000001] follow-up: operator: approve app#12."),
        "{struck}"
    );
    assert_eq!(group(&struck), struck);
}

/// A childless pull-request row is pending work for the queue's preset: an
/// ask about it stays beside it, and the row is still the next dispatch.
#[test]
fn a_pending_pull_request_row_keeps_its_dispatch() {
    use crate::queue_continuation::{DrainScope, dispatchable_head_prompt_text};
    let document = format!(
        "<!-- agent:run id=prs go -->\n- {PR12}\n- 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify] [#q-1]\n<!-- /agent:run -->\n"
    );
    assert_eq!(group(&document), document);
    assert_eq!(
        dispatchable_head_prompt_text(&document, DrainScope::Supervisor).as_deref(),
        Some(PR12)
    );
}

/// Placement: a hand-back's follow-up rows of a column-0 origin that names
/// one pull request are written under that pull request's head; a row that
/// is not a follow-up row keeps the origin's slot.
#[test]
fn new_followups_of_a_top_level_origin_are_written_under_the_head() {
    let document = format!(
        concat!(
            "<!-- agent:run id=prs subagents -->\n",
            "- ### {pr12}\n",
            "  - %% review required %%\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Summary:** Waiting on review.\n",
            "- ### ☑️ [#subagent:impl#1] Implement {pr12} |> #review [#q-bbbb00000001]\n",
            "- later work\n",
            "<!-- /agent:run -->\n",
        ),
        pr12 = PR12
    );
    let updated = crate::queue_inbound::plan_queue_followups(
        &document,
        "prs",
        &format!("Implement {PR12} |> #review [#q-bbbb00000001]"),
        &[
            "[#q-bbbb00000001] follow-up: operator: approve the fix. [operator-verify]".to_string(),
            "#gh-fix the lint".to_string(),
            "[#q-bbbb00000001] follow-up: agent: rebase after the merge.".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        updated,
        format!(
            concat!(
                "<!-- agent:run id=prs subagents -->\n",
                "- ### {pr12}\n",
                "  - %% review required %%\n",
                "  - [#q-bbbb00000001] follow-up: operator: approve the fix. [operator-verify]\n",
                "  - [#q-bbbb00000001] follow-up: agent: rebase after the merge.\n",
                "  - **Response [#r-0123456789ab]**\n",
                "    - **Summary:** Waiting on review.\n",
                "- ### ☑️ [#subagent:impl#1] Implement {pr12} |> #review [#q-bbbb00000001]\n",
                "- #gh-fix the lint\n",
                "- later work\n",
                "<!-- /agent:run -->\n",
            ),
            pr12 = PR12
        )
    );
    // Self-repair has nothing left to move.
    assert_eq!(group(&updated), updated);
}

/// Placement keeps today's slot when no head is named, when the origin is
/// the running pull-request row itself, and when the origin is nested.
#[test]
fn new_followups_without_a_head_keep_the_origin_slot() {
    let followup = "[#q-1] follow-up: operator: decide the name. [operator-verify]".to_string();
    let plan = |document: &str, origin: &str| {
        crate::queue_inbound::plan_queue_followups(
            document,
            "prs",
            origin,
            std::slice::from_ref(&followup),
        )
        .unwrap()
    };
    let no_head = queue(&format!(
        "- {PR12}\n  - %% a %%\n- do the work [#q-1]\n- later\n"
    ));
    assert!(
        plan(&no_head, "do the work [#q-1]")
            .contains(&format!("- do the work [#q-1]\n- {followup}\n- later\n")),
        "{}",
        plan(&no_head, "do the work [#q-1]")
    );
    let running = queue(&format!(
        "- ☑️ [#subagent:pr#1] {PR12} [#q-1]\n  - %% a %%\n- later\n"
    ));
    assert!(
        plan(&running, &format!("{PR12} [#q-1]"))
            .contains(&format!("  - %% a %%\n- {followup}\n- later\n"))
    );
    let nested = queue(&format!(
        "- {PR12}\n  - #review [#q-1]\n  - sibling\n- later\n"
    ));
    assert!(plan(&nested, "#review [#q-1]").contains(&format!(
        "  - #review [#q-1]\n  - {followup}\n  - sibling\n"
    )));
}

/// `#consolidateasks` still finds a live ask that sits under a head: a
/// re-review of the same pull request updates that row instead of adding one.
#[test]
fn a_repeated_ask_updates_the_row_under_the_head() {
    let document = queue(&format!(
        concat!(
            "- {pr12}\n",
            "  - %% changes requested %%\n",
            "  - [#q-aaaa00000001] follow-up: human (reviewer): re-review {pr12} at `1111111`. [operator-verify] [#q-aaaa00000002]\n",
            "- ☑️ [#subagent:fix#1] Implement {pr12} |> #review [#q-bbbb00000001]\n",
        ),
        pr12 = PR12
    ));
    let plan = crate::queue_inbound::plan_queue_followups_targeted(
        &document,
        "prs",
        &format!("Implement {PR12} |> #review [#q-bbbb00000001]"),
        &[format!(
            "[#q-bbbb00000001] follow-up: human (reviewer): re-review {PR12} at `2222222`. [operator-verify]"
        )],
    )
    .unwrap();
    assert_eq!(plan.consolidated.len(), 1, "{}", plan.content);
    assert_eq!(
        plan.content.matches("follow-up: human (reviewer)").count(),
        1,
        "{}",
        plan.content
    );
    assert!(plan.content.contains("2222222"), "{}", plan.content);
}

/// `#treefinish`: a nested live copy of an ask is resolved as delegated
/// while a column-0 row carries the same action item. That carrier keeps its
/// place, so the copy does not reopen.
#[test]
fn a_row_that_carries_a_nested_copy_stays() {
    let document = queue(&format!(
        concat!(
            "- {pr12}\n",
            "  - %% a %%\n",
            "- do the work [#q-aaaa00000001]\n",
            "  - 🙋 [#q-aaaa00000001] follow-up: operator: approve app#12. [operator-verify] [#q-1]\n",
            "- 🙋 [#q-aaaa00000001] follow-up: operator: approve app#12. [operator-verify] [#q-2]\n",
        ),
        pr12 = PR12
    ));
    assert_eq!(group(&document), document);
}
