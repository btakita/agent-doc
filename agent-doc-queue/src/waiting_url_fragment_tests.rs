//! `#waitingurlfragmentid` regressions: the Waiting-on-you archiver read the
//! URL fragment of a GitHub comment link (`…/issues/457#issuecomment-…`) in a
//! `🙋` follow-up row as that row's waiting item id. No Todo had that id, so a
//! closeout reported "its Todo closed" and moved the live operator-verify row
//! into `agent:done` while the Todo it followed up was still open.

use crate::queue_consume::project_waiting_on_you_tree;
use crate::waiting_archive::{WAITING_ARCHIVE_MARKER, waiting_tree_segments};

const URL: &str = "https://github.com/sample-org/sample-repo/issues/457#issuecomment-7682674392";

fn followup_row() -> String {
    format!(
        "  - 🙋 [#verifyactivation] follow-up: operator: run the steps in {URL} on the \
         backend and the client, then post the receipts and PASS or FAIL on #457. \
         [operator-verify] [#q-d78a1a93f5bd]\n"
    )
}

fn document() -> String {
    format!(
        "<!-- agent:queue id=\"main\" -->\n\
         - ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n\
         {followup}\
         <!-- /agent:queue -->\n\
         <!-- agent:todo -->\n\
         - [ ] [#verifyactivation] Verify the signed package. Coder steps: {URL}\n\
         <!-- /agent:todo -->\n\
         <!-- agent:done -->\n<!-- /agent:done -->\n",
        followup = followup_row(),
    )
}

fn done_body(document: &str) -> String {
    agent_doc_element::element::parse(document)
        .unwrap()
        .into_iter()
        .find(|component| component.name == "done")
        .map(|component| component.content(document).to_string())
        .unwrap_or_default()
}

#[test]
fn a_url_fragment_never_names_a_waiting_segment() {
    let tree = format!(
        "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n\
         {followup}\
         \x20 - 🙋 Coder steps: {URL} [#alpha] Approve alpha. <!-- agent-doc:waiting-item -->\n",
        followup = followup_row(),
    );
    let segments = waiting_tree_segments(&tree, 0);
    assert_eq!(segments.len(), 2, "{segments:#?}");
    assert_eq!(
        segments[0].id, None,
        "a follow-up row is not a waiting item: {segments:#?}"
    );
    assert!(segments[0].followup, "{segments:#?}");
    assert_eq!(
        segments[1].id.as_deref(),
        Some("alpha"),
        "the row's bracketed id wins over a URL fragment: {segments:#?}"
    );
}

#[test]
fn a_followup_row_citing_a_comment_link_stays_live_while_its_todo_is_open() {
    let doc = document();
    let out = project_waiting_on_you_tree(&doc, "response")
        .unwrap()
        .unwrap_or_else(|| doc.clone());
    let done = done_body(&out);
    assert!(!done.contains(WAITING_ARCHIVE_MARKER), "{out}");
    assert!(!done.contains("issuecomment-7682674392"), "{out}");
    let followup = followup_row();
    assert!(
        out.contains(followup.as_str()),
        "the live operator-verify row stays in the queue byte for byte:\n{out}"
    );
    let again = project_waiting_on_you_tree(&out, "response")
        .unwrap()
        .unwrap_or_else(|| out.clone());
    assert_eq!(again, out, "one fixed point");
}

#[test]
fn a_followup_row_stays_live_after_its_origin_todo_closes() {
    let doc = document().replacen("- [ ] [#verifyactivation]", "- [x] [#verifyactivation]", 1);
    let out = project_waiting_on_you_tree(&doc, "response")
        .unwrap()
        .unwrap_or_else(|| doc.clone());
    assert!(!done_body(&out).contains(WAITING_ARCHIVE_MARKER), "{out}");
    assert!(out.contains(followup_row().as_str()), "{out}");
}

#[test]
fn a_struck_followup_row_is_archived_not_dropped() {
    let struck = followup_row().replacen(
        "🙋 [#verifyactivation] follow-up:",
        "~~[#verifyactivation] follow-up:",
        1,
    );
    let struck = struck.replacen(
        " [operator-verify] [#q-d78a1a93f5bd]\n",
        " [operator-verify] [#q-d78a1a93f5bd]~~\n",
        1,
    );
    let doc = document().replacen(followup_row().as_str(), &struck, 1);
    let out = project_waiting_on_you_tree(&doc, "response")
        .unwrap()
        .unwrap_or_else(|| doc.clone());
    let done = done_body(&out);
    assert!(
        done.contains("archived a Waiting-on-you row (the follow-up row was struck)"),
        "{out}"
    );
    assert!(
        done.contains(&format!("  > {}", struck.trim_end())),
        "{out}"
    );
    assert!(
        !out.split("<!-- agent:done -->")
            .next()
            .unwrap()
            .contains("[#q-d78a1a93f5bd]"),
        "{out}"
    );
}

#[test]
fn reference_ids_skip_url_fragments_but_keep_ids_beside_urls() {
    use crate::document_queue::queue_prompt_reference_ids;
    assert_eq!(
        queue_prompt_reference_ids(&format!("see {URL} then do [#alpha] and #beta")),
        vec!["alpha".to_string(), "beta".to_string()]
    );
    assert_eq!(
        queue_prompt_reference_ids(&format!("(<{URL}>) [comment]({URL})")),
        Vec::<String>::new()
    );
    assert_eq!(
        queue_prompt_reference_ids("[#subagent:gh492#1] #gh-fix"),
        vec![
            "subagent".to_string(),
            "1".to_string(),
            "gh-fix".to_string()
        ],
        "a `#` outside a URL keeps its old reading"
    );
}
