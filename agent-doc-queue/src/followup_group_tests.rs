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

/// Short names (`#prgroup`): `SDK #515` names the one head repository whose name ends
/// in `-sdk`; a short name two head repositories share, or one that is some
/// head's full repository name, is not an alias.
#[test]
fn named_pull_request_reads_repository_short_names() {
    const SDK: &str = "https://github.com/example/acme-sdk/pull/515";
    const API: &str = "https://github.com/example/acme-api/pull/1064";
    const WEB: &str = "https://github.com/example/acme-web-app/pull/7";
    let rows_text = format!("- {SDK}\n  - %% a %%\n- {API}\n  - %% b %%\n- {WEB}\n  - %% c %%\n");
    let rows = rows_of(&rows_text);
    let heads = live_heads(&rows, &unclaimed);
    assert_eq!(heads.len(), 3);
    let named = |text: &str| named_pull_request(text, &heads);
    assert_eq!(
        named("rebase draft SDK #515 onto main").as_deref(),
        Some(SDK)
    );
    assert_eq!(
        named("re-review API #1064 at `4ddf9b4`").as_deref(),
        Some(API)
    );
    assert_eq!(named("approve sdk#515").as_deref(), Some(SDK));
    assert_eq!(named("approve Web-App #7").as_deref(), Some(WEB));
    assert_eq!(named("approve App #7").as_deref(), Some(WEB));
    // `acme` comes before every `-`: no short name, so a bare `#515`.
    assert_eq!(named("approve acme #515"), None);
    assert_eq!(named("approve acme#515"), None);
    // Not after a `-`: `dk` is no short name of `acme-sdk`.
    assert_eq!(named("approve dk#515"), None);
    // The alias names a repository, not a number: no head is `acme-sdk#516`.
    assert_eq!(named("approve SDK #516"), None);
    // A second pull request still vetoes.
    assert_eq!(named("rebase SDK #515; #498 closed unmerged"), None);
    assert_eq!(named("merge API #1064, then SDK #515"), None);

    // Two repositories share the short name `sdk`: it names neither.
    let shared =
        format!("- {SDK}\n  - %% a %%\n- https://github.com/other/beta-sdk/pull/9\n  - %% b %%\n");
    let rows = rows_of(&shared);
    let heads = live_heads(&rows, &unclaimed);
    assert_eq!(named_pull_request("approve SDK #515", &heads), None);
    assert_eq!(
        named_pull_request("approve acme-sdk #515", &heads).as_deref(),
        Some(SDK)
    );

    // A head repository whose full name is `sdk` keeps the word.
    let full =
        format!("- {SDK}\n  - %% a %%\n- https://github.com/example/sdk/pull/515\n  - %% b %%\n");
    let rows = rows_of(&full);
    let heads = live_heads(&rows, &unclaimed);
    assert_eq!(
        named_pull_request("approve SDK #515", &heads).as_deref(),
        Some("https://github.com/example/sdk/pull/515")
    );
}

/// A follow-up row that names its pull request by short name moves under it.
#[test]
fn a_short_name_row_groups_under_its_head() {
    const SDK: &str = "https://github.com/example/acme-sdk/pull/515";
    let document = queue(&format!(
        concat!(
            "- ### {sdk}\n",
            "  - %% preview cut %%\n",
            "- ### 🙋 [#q-aaaa00000009] follow-up: operator: mark SDK #515 ready for review. [operator-verify] [#q-gone00000001]\n",
        ),
        sdk = SDK,
    ));
    let expected = queue(&format!(
        concat!(
            "- ### {sdk}\n",
            "  - %% preview cut %%\n",
            "  - 🙋 [#q-aaaa00000009] follow-up: operator: mark SDK #515 ready for review. [operator-verify] [#q-gone00000001]\n",
        ),
        sdk = SDK,
    ));
    assert_eq!(group(&document), expected);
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

// `#subjectgroup`: subject heads, `subject=#slug`, and pull-request heads
// nested under a subject.

/// A queue with one subject head holding a pull-request head, a column-0
/// pull-request head outside it, and loose asks.
fn subject_queue(rows: &str) -> String {
    queue(&format!(
        concat!(
            "- ### SDK auth [#sdk-auth]\n",
            "  - %% login flow %%\n",
            "  - ~~#review [#q-orig00000001]~~\n",
            "  - {pr12}\n",
            "    - %% feat(app): add the export %%\n",
            "    - ~~#review [#q-orig00000002]~~\n",
            "- {pr13}\n",
            "  - %% fix(app): repair the import %%\n",
            "{rows}"
        ),
        pr12 = PR12,
        pr13 = PR13,
        rows = rows,
    ))
}

#[test]
fn subject_token_reads_like_until() {
    assert_eq!(
        subject_token("decide it subject=#SDK-auth.").as_deref(),
        Some("sdk-auth")
    );
    assert_eq!(
        subject_token("(subject=#sdk-auth) decide").as_deref(),
        Some("sdk-auth")
    );
    assert_eq!(
        subject_token("subject=#sdk-auth and again subject=#sdk-auth").as_deref(),
        Some("sdk-auth")
    );
    assert_eq!(subject_token("decide it"), None);
    assert_eq!(subject_token("decide `subject=#sdk-auth`"), None);
    assert_eq!(subject_token("decide subject=sdk-auth"), None);
    assert_eq!(subject_token("decide subject=#"), None);
    assert_eq!(subject_token("decide nosubject=#sdk-auth"), None);
    assert_eq!(subject_token("subject=#a then subject=#b"), None);
}

#[test]
fn subject_slug_is_an_authored_trailing_id() {
    assert_eq!(
        subject_slug("### SDK auth [#SDK-auth]").as_deref(),
        Some("sdk-auth")
    );
    assert_eq!(
        subject_slug("### SDK auth [#sdk-auth] [#q-aaaa00000001]").as_deref(),
        Some("sdk-auth")
    );
    assert_eq!(subject_slug("### Do the work [#q-aaaa00000001]"), None);
    assert_eq!(subject_slug("[#sdk-auth]"), None);
    assert_eq!(subject_slug("SDK auth"), None);
    assert_eq!(subject_slug("~~SDK auth [#sdk-auth]~~"), None);
}

/// Each ask moves to the narrowest head it belongs to: the token to the
/// subject, a token plus a reference to the nested pull request inside that
/// subject, a reference alone to the nested pull request, and an origin in
/// the subject's tree to the subject. The token scopes the row to its
/// subject, so a pull request outside it is not a target.
#[test]
fn followups_group_under_subjects_and_nested_pull_requests() {
    let flat = subject_queue(concat!(
        "- ### 🙋 [#q-gone00000001] follow-up: operator: pick the token lifetime subject=#sdk-auth. [operator-verify] [#q-1]\n",
        "  - one hour\n",
        "- 🙋 [#q-gone00000002] follow-up: operator: approve app#12. [operator-verify] [#q-2]\n",
        "- 🙋 [#q-gone00000003] follow-up: operator: approve app#12 subject=#sdk-auth. [operator-verify] [#q-3]\n",
        "- 🙋 [#q-orig00000001] follow-up: operator: confirm the review. [operator-verify] [#q-4]\n",
        "- 🙋 [#q-orig00000002] follow-up: operator: confirm the export review. [operator-verify] [#q-5]\n",
        "- 🙋 [#q-gone00000006] follow-up: operator: approve app#13 subject=#sdk-auth. [operator-verify] [#q-6]\n",
        "- unrelated work\n",
    ));
    let expected = queue(&format!(
        concat!(
            "- ### SDK auth [#sdk-auth]\n",
            "  - %% login flow %%\n",
            "  - ~~#review [#q-orig00000001]~~\n",
            "  - {pr12}\n",
            "    - %% feat(app): add the export %%\n",
            "    - ~~#review [#q-orig00000002]~~\n",
            "    - 🙋 [#q-gone00000002] follow-up: operator: approve app#12. [operator-verify] [#q-2]\n",
            "    - 🙋 [#q-gone00000003] follow-up: operator: approve app#12 subject=#sdk-auth. [operator-verify] [#q-3]\n",
            "    - 🙋 [#q-orig00000002] follow-up: operator: confirm the export review. [operator-verify] [#q-5]\n",
            "  - 🙋 [#q-gone00000001] follow-up: operator: pick the token lifetime subject=#sdk-auth. [operator-verify] [#q-1]\n",
            "    - one hour\n",
            "  - 🙋 [#q-orig00000001] follow-up: operator: confirm the review. [operator-verify] [#q-4]\n",
            "  - 🙋 [#q-gone00000006] follow-up: operator: approve app#13 subject=#sdk-auth. [operator-verify] [#q-6]\n",
            "- {pr13}\n",
            "  - %% fix(app): repair the import %%\n",
            "- unrelated work\n",
        ),
        pr12 = PR12,
        pr13 = PR13,
    ));
    let (repaired, repairs) = group_followups_under_heads(&flat, &unclaimed);
    assert_eq!(repaired, expected);
    assert_eq!(repairs.len(), 6, "{repairs:?}");
    // A second run changes nothing.
    let (again, repairs) = group_followups_under_heads(&expected, &unclaimed);
    assert_eq!(again, expected);
    assert!(repairs.is_empty(), "{repairs:?}");
}

/// The whole self-repair pass reaches the grouped document and stays there.
#[test]
fn self_repair_groups_subject_rows_and_is_idempotent() {
    let repair = |document: &str| {
        crate::self_repair::self_repair_document_with_claims(
            document,
            &|_, _| false,
            &|_| false,
            &|_| false,
            &unclaimed,
        )
    };
    let flat = subject_queue(
        "- 🙋 [#q-gone00000001] follow-up: operator: pick the lifetime subject=#sdk-auth. [operator-verify] [#q-1]\n",
    );
    let (repaired, _) = repair(&flat).expect("repaired");
    assert!(
        repaired.contains(
            "    - ~~#review [#q-orig00000002]~~\n  - 🙋 [#q-gone00000001] follow-up: operator: pick the lifetime subject=#sdk-auth."
        ),
        "{repaired}"
    );
    assert_eq!(repair(&repaired), None);
}

/// In self-repair, a token whose slug names no live subject head leaves the
/// row where it goes without the token: under a pull-request head it names,
/// else in place. Self-repair never writes the missing head; only placement
/// creates one (`subject_head_creation_tests.rs`).
#[test]
fn a_token_naming_a_missing_subject_falls_back_to_todays_slot() {
    let flat = subject_queue(concat!(
        "- 🙋 [#q-gone00000001] follow-up: operator: decide it subject=#missing. [operator-verify] [#q-1]\n",
        "- 🙋 [#q-gone00000002] follow-up: operator: approve app#13 subject=#missing. [operator-verify] [#q-2]\n",
    ));
    let grouped = group(&flat);
    assert!(!grouped.contains("[#missing]"), "{grouped}");
    assert!(
        grouped
            .contains("\n- 🙋 [#q-gone00000001] follow-up: operator: decide it subject=#missing."),
        "{grouped}"
    );
    assert!(
        grouped.contains(&format!(
            "- {PR13}\n  - %% fix(app): repair the import %%\n  - 🙋 [#q-gone00000002]"
        )),
        "{grouped}"
    );
}

/// Rows and heads the rule cannot use keep their bytes and their place.
#[test]
fn subject_rows_without_one_live_subject_head_stay() {
    let ask = "- 🙋 [#q-gone00000001] follow-up: operator: decide it subject=#sdk-auth. [operator-verify] [#q-1]\n";
    for heads in [
        // A struck subject is closed.
        "- ### ~~SDK auth [#sdk-auth]~~\n  - %% a %%\n".to_string(),
        // Two live heads for one slug name none.
        "- SDK auth [#sdk-auth]\n  - %% a %%\n- SDK auth again [#sdk-auth]\n  - %% b %%\n"
            .to_string(),
        // A childless row is pending work, not a heading.
        "- SDK auth [#sdk-auth]\n".to_string(),
        // A row whose only nested line is its response tree is answered work.
        "- SDK auth [#sdk-auth]\n  - **Response [#r-0123456789ab]**\n    - **Summary:** Done.\n"
            .to_string(),
        // Running work.
        "- 🚧 [#subagent:auth#1] SDK auth [#sdk-auth]\n  - %% a %%\n".to_string(),
        // A generated id is never a slug.
        "- SDK auth [#q-aaaa00000009]\n  - %% a %%\n".to_string(),
    ] {
        let document = queue(&format!("{heads}{ask}"));
        assert_eq!(group(&document), document, "{heads}");
    }
    // A generated-id group row is not a subject: a follow-up of its child
    // keeps its place.
    let document = queue(concat!(
        "- Do the work [#q-aaaa00000009]\n",
        "  - ~~#review [#q-orig00000001]~~\n",
        "- 🙋 [#q-orig00000001] follow-up: operator: confirm the review. [operator-verify] [#q-1]\n",
    ));
    assert_eq!(group(&document), document);
}

/// A claimed row, or one a worker holds, stays where it is even when its
/// token names a live subject.
#[test]
fn a_claimed_subject_row_stays() {
    let row = "- 📥 [#q-gone00000001] follow-up: agent: rotate the key subject=#sdk-auth. [#q-1]\n";
    let document = subject_queue(row);
    let claimed = |text: &str| text.contains("rotate the key");
    assert_eq!(group_followups_under_heads(&document, &claimed).0, document);
    assert_ne!(group(&document), document);
    let running = subject_queue(
        "- 🚧 [#subagent:rot#1] [#q-gone00000001] follow-up: agent: rotate the key subject=#sdk-auth. [#q-1]\n",
    );
    assert_eq!(group(&running), running);
}

/// Consuming a pull-request head nested in a subject lifts its open asks to
/// the pull request's own level, which is inside the subject; the struck
/// pull request takes none back, and a second run changes nothing.
#[test]
fn consuming_a_nested_pull_request_leaves_its_asks_under_the_subject() {
    let document = queue(&format!(
        concat!(
            "- ### SDK auth [#sdk-auth]\n",
            "  - %% login flow %%\n",
            "  - {pr12}\n",
            "    - %% draft %%\n",
            "    - 🙋 [#q-gone00000001] follow-up: operator: approve app#12. [operator-verify] [#q-1]\n",
            "- later\n",
        ),
        pr12 = PR12
    ));
    let start = document.find("  - https://").unwrap();
    let plan = crate::followup_lift::plan_parent_close(&document, start, &unclaimed).unwrap();
    assert!(plan.open_rows.is_empty(), "{:?}", plan.open_rows);
    assert_eq!(plan.lifted.len(), 1);
    let struck = plan
        .document
        .replacen(&format!("  - {PR12}\n"), &format!("  - ~~{PR12}~~\n"), 1);
    assert!(
        struck.contains(&format!(
            "  - ~~{PR12}~~\n    - %% draft %%\n  - 🙋 [#q-gone00000001] follow-up: operator: approve app#12."
        )),
        "{struck}"
    );
    assert_eq!(group(&struck), struck);
    assert_eq!(group(&group(&struck)), struck);
}

/// Placement: a hand-back's follow-up rows go to the subject their token
/// names, to the nested pull request they reference, under a head created
/// for a token naming no subject, and keep the origin's slot otherwise; a nested origin outside the named subject sends its token
/// rows there, and one inside it keeps them.
#[test]
fn new_followups_are_written_under_their_subject() {
    let document = subject_queue(concat!(
        "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
        "- later work\n",
    ));
    let updated = crate::queue_inbound::plan_queue_followups(
        &document,
        "prs",
        "do the thing [#q-bbbb00000001]",
        &[
            "[#q-bbbb00000001] follow-up: operator: pick the lifetime subject=#sdk-auth. [operator-verify]".to_string(),
            "[#q-bbbb00000001] follow-up: operator: approve app#12. [operator-verify]".to_string(),
            "[#q-bbbb00000001] follow-up: operator: decide the name. [operator-verify]".to_string(),
            "[#q-bbbb00000001] follow-up: operator: decide subject=#missing. [operator-verify]".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        updated,
        queue(&format!(
            concat!(
                "- ### SDK auth [#sdk-auth]\n",
                "  - %% login flow %%\n",
                "  - ~~#review [#q-orig00000001]~~\n",
                "  - {pr12}\n",
                "    - %% feat(app): add the export %%\n",
                "    - ~~#review [#q-orig00000002]~~\n",
                "    - [#q-bbbb00000001] follow-up: operator: approve app#12. [operator-verify]\n",
                "  - [#q-bbbb00000001] follow-up: operator: pick the lifetime subject=#sdk-auth. [operator-verify]\n",
                "- {pr13}\n",
                "  - %% fix(app): repair the import %%\n",
                "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
                "- [#q-bbbb00000001] follow-up: operator: decide the name. [operator-verify]\n",
                "- ### Missing [#missing]\n",
                "  - [#q-bbbb00000001] follow-up: operator: decide subject=#missing. [operator-verify]\n",
                "- later work\n",
            ),
            pr12 = PR12,
            pr13 = PR13,
        ))
    );
    assert_eq!(group(&updated), updated);

    let followup = "[#q-1] follow-up: operator: pick it subject=#sdk-auth. [operator-verify]";
    let plan = |document: &str, origin: &str| {
        crate::queue_inbound::plan_queue_followups(document, "prs", origin, &[followup.to_string()])
            .unwrap()
    };
    // A nested origin under the column-0 pull request outside the subject.
    let outside = subject_queue("");
    let outside = outside.replace(
        "  - %% fix(app): repair the import %%\n",
        "  - %% fix(app): repair the import %%\n  - #review [#q-1]\n",
    );
    let placed = plan(&outside, "#review [#q-1]");
    assert!(
        placed.contains(&format!(
            "    - ~~#review [#q-orig00000002]~~\n  - {followup}\n- {PR13}"
        )),
        "{placed}"
    );
    // A nested origin already inside the subject keeps its own slot.
    let inside = subject_queue("").replace(
        "  - %% login flow %%\n",
        "  - %% login flow %%\n  - #review [#q-1]\n",
    );
    let placed = plan(&inside, "#review [#q-1]");
    assert!(
        placed.contains(&format!(
            "  - #review [#q-1]\n  - {followup}\n  - ~~#review"
        )),
        "{placed}"
    );
}

/// A subject's last-child slot and its nested pull request's are one offset;
/// whatever order a hand-back lists them in, the deeper row stays inside the
/// pull request and the shallower one follows it.
#[test]
fn rows_for_a_subject_and_its_nested_pull_request_keep_their_depths() {
    let document = subject_queue("- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n");
    let approve = "[#q-bbbb00000001] follow-up: operator: approve app#12. [operator-verify]";
    let pick =
        "[#q-bbbb00000001] follow-up: operator: pick it subject=#sdk-auth. [operator-verify]";
    let expected =
        format!("    - ~~#review [#q-orig00000002]~~\n    - {approve}\n  - {pick}\n- {PR13}\n");
    for items in [[approve, pick], [pick, approve]] {
        let updated = crate::queue_inbound::plan_queue_followups(
            &document,
            "prs",
            "do the thing [#q-bbbb00000001]",
            &items.map(str::to_string),
        )
        .unwrap();
        assert!(updated.contains(&expected), "{items:?}\n{updated}");
    }
}

/// `#agentworkscope`: the read-only view of each subject head, read with the
/// same detector placement uses.
#[test]
fn subject_trees_lists_each_unique_live_head_with_children_and_live_asks() {
    let body = concat!(
        "- ### Auth rework [#Auth] [#q-h1]\n",
        "  - ### https://github.com/example/app/pull/12\n",
        "    - [#o1] follow-up: operator: approve the change [#q-a1]\n",
        "  - do [#sdk] rebase https://github.com/example/app/pull/13\n",
        "  - [#o1] follow-up: operator: decide the format [#q-a2]\n",
        "  - ~~[#o1] follow-up: operator: answered [#q-a3]~~\n",
        "  - [#o1] follow-up: agent: regenerate the clients [#q-a4]\n",
        "- ### Twin [#twin]\n",
        "  - do [#t1] one\n",
        "- ### Twin again [#twin]\n",
        "  - do [#t2] two\n",
        "- ### Childless [#childless]\n",
        "- ~~### Closed [#closed]~~\n",
        "  - do [#c1] left\n",
    );
    assert_eq!(
        subject_trees(body),
        [SubjectTree {
            slug: "auth".to_string(),
            title: "Auth rework".to_string(),
            children: vec![
                "https://github.com/example/app/pull/12".to_string(),
                "do [#sdk] rebase https://github.com/example/app/pull/13".to_string(),
            ],
            live_asks: 2,
        }],
        "a slug two heads hold, a childless row and a struck row are no subject"
    );
}
