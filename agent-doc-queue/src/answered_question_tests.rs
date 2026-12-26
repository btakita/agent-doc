//! `#answeredquestionparent`: anonymized from an agent-doc session document on
//! 2026-12-26, where answering a question typed under an operator decision and
//! under a blocked work row struck both parents.

use std::collections::HashSet;

use crate::document_queue::{
    RuntimeProjectionPolicy, parse, project_prompt_runtime_projections_with, prompts, render,
    settle_inert_group_parents, settle_inert_group_parents_with,
};

const DECISION: &str = "[#q-37c2a1000b6e] follow-up: operator: choose reachability. Choosing A keeps bytes private. [operator-verify] [#q-e5a556f3c4b6]";
const WORK: &str = "#gh-fix https://github.com/example/app/issues/623 [#q-db9d30e3b5ab]";
const QUESTION: &str = "Since this is open source, are the minutes free?";

fn answered(question: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    format!(
        "{pad}- ~~{question}~~\n\
         {pad}  - **Response [#r-7f7068510a12]**\n\
         {pad}    - **Timestamp:** 2026-12-26T08:08:00.000Z\n\
         {pad}    - **Summary:** Yes.\n\
         {pad}    - **State:** Complete.\n"
    )
}

fn project(body: &str) -> String {
    project_prompt_runtime_projections_with(body, &[], RuntimeProjectionPolicy::default())
        .unwrap()
        .map_or_else(|| body.to_string(), |(text, _)| text)
}

fn settle(body: &str) -> String {
    settle_inert_group_parents(&parse(body).unwrap(), &HashSet::new())
        .map_or_else(|| body.to_string(), |entries| render(&entries))
}

fn document(body: &str) -> String {
    format!("<!-- agent:run id=\"main\" go -->\n{body}<!-- /agent:run -->\n")
}

fn sync(document: &str) -> String {
    crate::response_tree_sync::sync_response_trees_striking(document, &|_| false)
        .map_or_else(|| document.to_string(), |sync| sync.document)
}

/// Every pass that used to strike the parent, twice.
fn all_passes(body: &str) -> String {
    let mut body = body.to_string();
    for _ in 0..2 {
        body = project(&body);
        let synced = sync(&document(&body));
        body = synced
            .strip_prefix("<!-- agent:run id=\"main\" go -->\n")
            .and_then(|rest| rest.strip_suffix("<!-- /agent:run -->\n"))
            .unwrap()
            .to_string();
    }
    body
}

fn assert_parent(body: &str, parent: &str, live: bool) {
    let row = body
        .lines()
        .find(|line| line.starts_with("- ") && line.contains(parent))
        .unwrap_or_else(|| panic!("{parent} is missing:\n{body}"));
    assert_eq!(!row.contains("~~"), live, "{row}\n{body}");
}

#[test]
fn an_answered_question_leaves_an_operator_decision_live() {
    let body = format!("- ### \u{1f64b} {DECISION}\n{}", answered(QUESTION, 2));
    let after = all_passes(&body);
    assert_parent(&after, DECISION, true);
    assert!(
        after
            .lines()
            .any(|line| line.contains(QUESTION) && line.trim_end().ends_with("~~")),
        "the answered child stays struck: {after}"
    );
    let settled = settle(&body);
    assert_parent(&settled, DECISION, true);
    assert!(
        !settled.contains("for the parent item"),
        "the operator owns the next step: {settled}"
    );
}

#[test]
fn an_answered_question_leaves_a_work_row_live_and_dispatchable() {
    let body = format!("- ### {WORK}\n{}", answered(QUESTION, 2));
    assert_parent(&all_passes(&body), WORK, true);

    let settled = settle(&body);
    assert_parent(&settled, WORK, true);
    let live = parse(&settled).unwrap();
    assert_eq!(
        prompts(&live)
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>(),
        ["Complete the remaining work for the parent item."],
        "{settled}"
    );
    assert_eq!(settle(&settled), settled, "one completion child, once");

    // The completion child finishes: now the parent's own work is done.
    let done = settled.replace(
        "- Complete the remaining work for the parent item.",
        "- ~~Complete the remaining work for the parent item.~~",
    );
    assert_ne!(done, settled);
    assert_parent(&project(&done), WORK, false);
    assert_parent(&settle(&done), WORK, false);
}

#[test]
fn a_claimed_parent_gets_no_second_dispatch() {
    let body = format!("- ### {WORK}\n{}", answered(QUESTION, 2));
    assert!(
        settle_inert_group_parents_with(&parse(&body).unwrap(), &HashSet::new(), &|row| {
            row.contains("q-db9d30e3b5ab")
        })
        .is_none()
    );
}

/// The live shape: the question landed under the blocker's projected row.
#[test]
fn an_open_prompt_blocker_keeps_its_row_live_whatever_the_child_was() {
    let next = "  - **Next actions:** Record the decision, then close the issue. <!-- agent-doc:prompt-blocker-next -->\n";
    for child in [QUESTION, "#next-steps"] {
        let body = format!("- ### {WORK}\n{next}{}", answered(child, 4));
        let projected = project(&body);
        assert_parent(&projected, WORK, true);
        assert_eq!(project(&projected), projected);
        let settled = settle(&body);
        assert_parent(&settled, WORK, true);
        assert!(!settled.contains("for the parent item"), "{settled}");
    }
}

#[test]
fn a_struck_follow_up_beside_the_question_does_not_finish_the_parent() {
    let body = format!(
        "- ### {WORK}\n{}  - ~~[#q-0123456789ab] follow-up: agent: link the pricing page. [#q-ba9876543210]~~\n",
        answered(QUESTION, 2)
    );
    assert_parent(&all_passes(&body), WORK, true);
}

#[test]
fn a_parent_whose_own_response_is_complete_still_closes() {
    let own = "  - **Response [#r-5373e226524b]**\n    - **Summary:** Fixed.\n    - **State:** Complete.\n";
    let body = format!("- ### {WORK}\n{own}{}", answered(QUESTION, 2));
    assert_parent(&project(&body), WORK, false);
    assert_parent(&settle(&body), WORK, false);
    assert_parent(&sync(&document(&body)), WORK, false);
}

#[test]
fn a_finished_directive_or_decision_still_closes_the_parent() {
    let body = format!(
        "- ### {WORK}\n{}{}",
        answered(QUESTION, 2),
        answered("#next-steps", 2)
    );
    assert_parent(&project(&body), WORK, false);
    let body = format!(
        "- ### \u{1f64b} {DECISION}\n{}{}",
        answered(QUESTION, 2),
        answered("Choose A.", 2)
    );
    assert_parent(&project(&body), DECISION, false);
    assert_parent(&sync(&document(&body)), DECISION, false);
}

#[test]
fn labels_and_containers_still_close_with_their_children() {
    for parent in [
        "Release questions",
        "https://github.com/example/app/pull/7",
        "https://github.com/example/app/pull/7 [#q-db9d30e3b5ab]",
        "Billing [#billing] [#q-db9d30e3b5ab]",
    ] {
        let body = format!("- ### {parent}\n{}", answered(QUESTION, 2));
        assert_parent(&project(&body), parent, false);
        assert_parent(&settle(&body), parent, false);
    }
}

#[test]
fn a_struck_parent_is_never_reopened() {
    let body = format!("- ### ~~{WORK}~~\n{}", answered(QUESTION, 2));
    assert_parent(&all_passes(&body), WORK, false);
}

#[test]
fn a_kept_parent_holds_its_ancestors_open() {
    for parent in [WORK, DECISION] {
        let body = format!(
            "- ### Release train\n  - {parent}\n{}",
            answered(QUESTION, 4)
        );
        for after in [all_passes(&body), settle(&body)] {
            assert_parent(&after, "Release train", true);
            let row = after.lines().find(|line| line.contains(parent)).unwrap();
            assert!(!row.contains("~~"), "{after}");
        }
    }
}
