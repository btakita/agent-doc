//! `#selfcontainedresponse`: a queue response tree reads on its own.
//!
//! Live 2026-12-18 (a session document, anonymized here): a rebased pull
//! request's row read "successfully rebased … all applicable hosted checks
//! passed" and a `**Details:**` pointer to the worker hand-back in
//! `agent:exchange`; the pull request URL and the published head were only
//! in that hand-back. A struck question under the same work read only "This
//! struck question has no answer beneath it." The operator keeps queue rows
//! after `agent:exchange` is compacted, so both rows must carry what they
//! mean themselves.

use crate::queue_consume::attach_stopped_row_responses;
use crate::response_tree_sync::{name_handback_work, sync_response_trees};
use crate::struck_prompt_response::{
    LEGACY_QUESTION_GAP_SUMMARIES, QUESTION_GAP_SUMMARY, is_question_gap_summary,
    repair_unanswered_struck_questions,
};

const AT: &str = "2026-12-18T22:30:57.000Z";
const WORK: &str = "Rebase the sample change onto the integration branch.";
const SIBLING: &str = "Check the release notes.";
const PR: &str = "https://github.com/example/project/pull/42";
const HEAD: &str = "038f590323b7c55c07e20a51452c6b6d9ac2b977";
const BRANCH: &str = "fix/sample-change";

fn handback() -> String {
    format!(
        "**Summary**\n\n\
         The sample change is rebased onto the integration branch. All hosted checks passed.\n\n\
         **What changed**\n\n\
         - Branch `{BRANCH}`\n\
         - Published head `{HEAD}`\n\
         - Reviewed tree `60179c92fc1339d23c47311c36262016e45dabbb`\n\n\
         Updated the [integration evidence]({PR}#issuecomment-7860350916).\n\n\
         **Verification**\n\n\
         - [Release CI](https://github.com/example/project/actions/runs/50439129166) passed.\n\n\
         **Notes**\n\n\
         - The earlier review of https://github.com/example/other/pull/7 still applies.\n"
    )
}

fn cell() -> String {
    agent_doc_document::subagent_completion::cell_with_response(
        "subagent:rebase",
        WORK,
        "rebase-key",
        &handback(),
    )
    .unwrap()
}

fn run(leaf: &str, exchange: &str) -> String {
    format!(
        "---\nqueue_active: true\n---\n\n\
         <!-- agent:exchange -->\n{exchange}\n<!-- /agent:exchange -->\n\n\
         <!-- agent:run id=\"bugs\" subagents -->\n\
         - {leaf}\n\
         - {SIBLING}\n\
         <!-- /agent:run -->\n"
    )
}

/// The response tree under `row`, up to the next column-0 row.
fn tree_under<'a>(document: &'a str, row: &str) -> &'a str {
    let (_, rest) = document.split_once(row).expect("row");
    rest.split_once(&format!("\n- {SIBLING}"))
        .map_or(rest, |(tree, _)| tree)
}

/// `agent:exchange` compacted away: its body is gone, the queue kept.
fn compacted(document: &str) -> String {
    let open = document.find("<!-- agent:exchange -->").unwrap() + "<!-- agent:exchange -->".len();
    let close = document.find("<!-- /agent:exchange -->").unwrap();
    format!("{}\n{}", &document[..open], &document[close..])
}

fn struck_with_handback() -> String {
    let before = run(WORK, &cell());
    let after = run(&format!("~~{WORK}~~"), &cell());
    attach_stopped_row_responses(&before, &after, "", AT).expect("projected hand-back")
}

#[test]
fn a_struck_handback_tree_names_its_pull_request_branch_and_head() {
    let projected = struck_with_handback();
    let tree = tree_under(&projected, &format!("~~{WORK}~~"));
    let work = tree
        .lines()
        .find(|line| line.trim_start().starts_with("- **Work:** "))
        .unwrap_or_else(|| panic!("a Work row:\n{tree}"));
    assert_eq!(
        work.trim_start(),
        format!("- **Work:** {PR}, branch `{BRANCH}`, head `{HEAD}`"),
        "the pull request (cut from its comment link), branch and head; not the CI run, the tree or the Notes' other PR:\n{tree}"
    );
    let work_at = tree.find("**Work:**").unwrap();
    let details_at = tree.find("**Details:**").expect("Details stays as extra");
    let state_at = tree.find("**State:**").unwrap();
    assert!(work_at < details_at && details_at < state_at, "{tree}");
    assert!(!tree.contains("**What changed:**"), "{tree}");
}

/// The tree still answers the row once `agent:exchange` is compacted: the
/// Summary says what was done and the Work row says where it is.
#[test]
fn the_tree_still_reads_with_agent_exchange_compacted() {
    let projected = struck_with_handback();
    let kept = compacted(&projected);
    assert!(!kept.contains("subagent:rebase` returned work"), "{kept}");
    // Sync passes leave the self-contained rows alone without the hand-back.
    let synced = sync_response_trees(&kept).map_or(kept.clone(), |(synced, _, _)| synced);
    // The sync may add the tree glyph to the row; find it by its work text.
    let tree = tree_under(&synced, WORK);
    for salient in [
        "**Summary:** The sample change is rebased onto the integration branch.",
        PR,
        BRANCH,
        HEAD,
    ] {
        assert!(
            tree.contains(salient),
            "{salient} stays on the row:\n{tree}"
        );
    }
}

/// A slim tree written before Work rows gains one on sync while its
/// hand-back is still in the document; a second pass changes nothing.
#[test]
fn sync_names_the_work_on_an_older_slim_tree() {
    let projected = struck_with_handback();
    let work_line = projected
        .lines()
        .find(|line| line.trim_start().starts_with("- **Work:** "))
        .expect("a Work row")
        .to_string();
    let older = projected.replacen(&format!("{work_line}\n"), "", 1);
    assert!(!older.contains("**Work:**"));

    let (healed, rows) = name_handback_work(&older).expect("Work row added");
    assert_eq!(rows, 1);
    assert_eq!(
        healed, projected,
        "the heal writes exactly the strike's row"
    );
    assert!(
        name_handback_work(&healed).is_none(),
        "a second pass changes nothing"
    );

    // Without the hand-back nothing is guessed.
    assert!(name_handback_work(&compacted(&older)).is_none());
}

/// A tree whose id is not the hand-back's is another response: no Work row
/// is borrowed from an unrelated hand-back.
#[test]
fn sync_never_names_work_under_a_tree_the_handback_did_not_mint() {
    let projected = struck_with_handback();
    let work_line = projected
        .lines()
        .find(|line| line.trim_start().starts_with("- **Work:** "))
        .unwrap()
        .to_string();
    let older = projected.replacen(&format!("{work_line}\n"), "", 1);
    let id_at = older.find("**Response [#r-").unwrap() + "**Response [#r-".len();
    let foreign = format!("{}000000000000{}", &older[..id_at], &older[id_at + 12..]);
    assert!(name_handback_work(&foreign).is_none());
}

/// A coordinator response's tree shows only its lead as the Summary; the
/// pull request named further down still lands on the row.
#[test]
fn a_coordinator_response_tree_names_the_work_beyond_its_lead() {
    let response = format!(
        "### Re: Sample rebase — test\n\n\
         > **Queue prompt:** {WORK}\n\n\
         Rebased the sample change.\n\n\
         The rebased tree matches the reviewed one. It is open as {PR} on branch `{BRANCH}` at head `{HEAD}`.\n"
    );
    let before = run(WORK, "");
    let after = run(&format!("~~{WORK}~~"), &response);
    let projected = crate::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
        &before, &after, &response, AT,
    )
    .unwrap();
    let tree = tree_under(&projected, &format!("~~{WORK}~~"));
    let summary_at = tree
        .find("**Summary:** Rebased the sample change.")
        .unwrap_or_else(|| panic!("{tree}"));
    let work_at = tree
        .find(&format!("**Work:** {PR}, branch `{BRANCH}`, head `{HEAD}`"))
        .unwrap_or_else(|| panic!("a Work row:\n{tree}"));
    let state_at = tree.find("**State:**").unwrap();
    assert!(summary_at < work_at && work_at < state_at, "{tree}");
}

#[test]
fn an_unanswered_struck_question_names_what_is_missing() {
    let question = "What is the status of your work?";
    let document = run(&format!("~~{question}~~"), "");
    let repaired = repair_unanswered_struck_questions(&document).expect("gap tree");
    let tree = tree_under(&repaired, &format!("~~{question}~~"));
    assert!(
        tree.contains(&format!("**Summary:** {QUESTION_GAP_SUMMARY}")),
        "{tree}"
    );
    for missing in [
        "no response, worker hand-back or completion cell",
        "pull request",
    ] {
        assert!(
            QUESTION_GAP_SUMMARY.contains(missing),
            "the gap names {missing}"
        );
    }
    assert!(
        !tree.contains("**State:**"),
        "the gap does not decide it:\n{tree}"
    );
    assert!(is_question_gap_summary(QUESTION_GAP_SUMMARY));
    for legacy in LEGACY_QUESTION_GAP_SUMMARIES {
        assert!(
            is_question_gap_summary(legacy),
            "earlier gap trees still match"
        );
    }
    assert!(!is_question_gap_summary("The rebase is done."));
}

/// Live 2026-12-19: a hand-back holding `→` right before a SHA made every
/// `agent-doc queue sync` panic in `word_before` ("start byte index 73 is
/// not a char boundary; it is inside '→'"). The strike's projection and the
/// sync heal both read the hand-back, so both must take non-ASCII text.
#[test]
fn a_handback_with_non_ascii_text_before_its_shas_still_names_the_work() {
    let handback = format!(
        "**Summary**\n\n\
         Rebased → main; café ✓ 🚀. The sample change → merged.\n\n\
         **What changed**\n\n\
         - Branch `{BRANCH}` → main\n\
         - → 25b834b662 → `9f8e7d6c5b` (é)\n\
         - Published head `{HEAD}` 🎉\n\n\
         Opened {PR} → merged.\n\n\
         **Verification**\n\n\
         - `make check` → green ✓\n"
    );
    let cell = agent_doc_document::subagent_completion::cell_with_response(
        "subagent:rebase",
        WORK,
        "rebase-key",
        &handback,
    )
    .unwrap();
    let before = run(WORK, &cell);
    let after = run(&format!("~~{WORK}~~"), &cell);
    let projected =
        attach_stopped_row_responses(&before, &after, "", AT).expect("projected hand-back");
    let tree = tree_under(&projected, &format!("~~{WORK}~~"));
    let work = tree
        .lines()
        .find(|line| line.trim_start().starts_with("- **Work:** "))
        .unwrap_or_else(|| panic!("a Work row:\n{tree}"));
    assert_eq!(
        work.trim_start(),
        format!("- **Work:** {PR}, branch `{BRANCH}`, head `{HEAD}`"),
        "{tree}"
    );
    // The sync heal over the same hand-back, and a full sync pass.
    let work_line = format!("{work}\n");
    let older = projected.replacen(&work_line, "", 1);
    let (healed, rows) = name_handback_work(&older).expect("Work row added");
    assert_eq!(rows, 1);
    assert_eq!(healed, projected);
    let _ = sync_response_trees(&projected);
}
