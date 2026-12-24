//! `#lineageack`: a `---` fenced reported head and the follow-up rows
//! `queue report-complete` inserts stay executable lineages.
//!
//! Observed 2026-12-23: the fence's first line is a bare checkbox, and an
//! unmatched backtick in the pasted report hid every later `- ` row, so
//! `queue follow-up --after` the checkbox line and `queue claim` of the
//! inserted `[#q-…]` follow-ups both missed.

use crate::document_queue::{self, QueueEntry};
use crate::queue_claim::resolve_claim_target;
use crate::queue_continuation::all_queue_head_texts;
use crate::queue_inbound::plan_queue_followups;
use crate::reported_closeout::{ReportedRowStrike, reported_row_strike};

const CHECKBOX: &str =
    "☑️ [#subagent:compactex#4] #doc-issue(agent-doc-bugs.md): Compact Exchange error: response.";
const WORK: &str = "#doc-issue(agent-doc-bugs.md): Compact Exchange error: response.";
const SDK_CHECKBOX: &str = "☑️ [#subagent:sdkstop#2] #sdk-dev-issue: hook stopped";
const FOLLOW_UP: &str = "- [#audit-stale] follow-up: agent: strike the stale row [#q-e5cc287c378b]";

fn todays_shape() -> String {
    format!(
        "<!-- agent:run id=\"main\" go -->\n\
         ---\n\
         {CHECKBOX}\n\
         \n\
         Agent Doc couldn't compact this document (exit 1).\n\
         - pasted bullet inside the report\n\
         \n\
         Error: project controller command `compact_document` failed: compact --commit did not land. Recover with `agent-doc reset` then `agent-doc co\n\
         ---\n\
         ---\n\
         {SDK_CHECKBOX}\n\
         ---\n\
         ---\n\
         - ☑️ [#subagent:auditstale#4] #audit-stale\n\
           - **Response [#r-1]**\n\
             - **State:** Complete.\n\
         {FOLLOW_UP}\n\
         - [#audit-stale] follow-up: agent: strike the second row [#q-ba3162cf9a09]\n\
         <!-- /agent:run -->\n"
    )
}

fn heads_of(doc: &str) -> Vec<String> {
    all_queue_head_texts(doc).unwrap_or_default()
}

#[test]
fn fenced_report_does_not_hide_followups_and_they_are_claimable_heads() {
    let doc = todays_shape();
    let heads = heads_of(&doc);
    let by_id = resolve_claim_target("#q-e5cc287c378b", &heads)
        .unwrap_or_else(|err| panic!("q-id is a live head: {err}\nheads={heads:?}"));
    assert!(
        by_id.contains("strike the stale row"),
        "claim of the q-id resolved to {by_id:?}"
    );
    let by_line = resolve_claim_target(FOLLOW_UP, &heads)
        .unwrap_or_else(|err| panic!("exact follow-up line is a live head: {err}"));
    assert_eq!(by_id, by_line);
    let second = resolve_claim_target("#q-ba3162cf9a09", &heads)
        .unwrap_or_else(|err| panic!("sibling q-id is a live head: {err}"));
    assert!(second.contains("strike the second row"));

    let fence = heads
        .iter()
        .find(|head| head.contains("Compact Exchange error"))
        .expect("fenced report is a live head");
    assert!(
        fence.contains("- pasted bullet inside the report"),
        "a pasted list line stays inside the fence: {fence:?}"
    );
    assert_eq!(
        heads
            .iter()
            .filter(|head| head.contains("pasted bullet inside the report"))
            .count(),
        1,
        "the pasted bullet is not its own head: {heads:?}"
    );
    assert!(
        heads.iter().any(|head| head.contains("#sdk-dev-issue")),
        "the second fence stays its own head: {heads:?}"
    );
}

#[test]
fn followup_after_a_fenced_checkbox_line_lands_outside_the_fence() {
    let doc = todays_shape();
    let item = "[#audit-stale] follow-up: agent: record the fence [#q-aaaaaaaaaaaa]";
    let updated = plan_queue_followups(&doc, "main", CHECKBOX, &[item.to_string()])
        .unwrap_or_else(|err| panic!("checkbox line is an origin: {err}"));
    let closer = format!("then `agent-doc co\n---\n- {item}\n");
    assert!(
        updated.contains(&closer),
        "follow-up must sit after the closing ---:\n{updated}"
    );
    let heads = heads_of(&updated);
    resolve_claim_target("#q-aaaaaaaaaaaa", &heads)
        .unwrap_or_else(|err| panic!("inserted follow-up is claimable: {err}\n{updated}"));
    let fence = heads
        .iter()
        .find(|head| head.contains("Compact Exchange error"))
        .expect("fence head");
    assert!(
        !fence.contains("record the fence"),
        "the new row is not inside the fence: {fence:?}"
    );

    let work_updated = plan_queue_followups(&doc, "main", WORK, &[item.to_string()])
        .unwrap_or_else(|err| panic!("work sentence is the same origin: {err}"));
    assert_eq!(updated, work_updated);

    let sdk = plan_queue_followups(&doc, "main", SDK_CHECKBOX, &["note the hook".to_string()])
        .unwrap_or_else(|err| panic!("sdk checkbox line is an origin: {err}"));
    assert!(
        sdk.contains("hook stopped\n---\n- note the hook\n"),
        "sdk follow-up lands after its closer:\n{sdk}"
    );

    let buried = plan_queue_followups(
        &doc,
        "main",
        "pasted bullet inside the report",
        &["nope".to_string()],
    )
    .unwrap_err()
    .to_string();
    assert!(
        buried.contains("not found"),
        "an interior fence line is not an origin: {buried}"
    );
}

#[test]
fn report_complete_ack_handle_of_a_multiline_fence_is_the_work_sentence() {
    let item = format!("{CHECKBOX}\n\nAgent Doc couldn't compact this document (exit 1).");
    match reported_row_strike(&item, Some(("subagent:compactex", 4))) {
        ReportedRowStrike::AckText { handle, owner } => {
            assert_eq!(handle, WORK);
            assert_eq!(owner, "subagent:compactex#4");
        }
        other => panic!("multiline free-text report strikes by ack-text, got {other:?}"),
    }
}

#[test]
fn a_quote_outside_a_queue_fence_still_hides_list_shaped_lines() {
    let body = "`quoted status\n- ### quoted line\nstill quoted`\n- run tests\n";
    let entries = document_queue::parse(body).unwrap();
    let prompts: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            QueueEntry::Prompt(prompt) => Some(prompt.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, vec!["run tests"]);
}

#[test]
fn an_unclosed_bare_fence_does_not_swallow_a_later_followup() {
    let doc = format!(
        "<!-- agent:run id=\"main\" go -->\n\
         ---\n\
         {CHECKBOX}\n\
         {FOLLOW_UP}\n\
         <!-- /agent:run -->\n"
    );
    let heads = heads_of(&doc);
    resolve_claim_target("#q-e5cc287c378b", &heads)
        .unwrap_or_else(|err| panic!("unclosed fence leaves the follow-up claimable: {err}"));
}
