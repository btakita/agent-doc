//! Tests for [`super`] (`#exchangeresponseid`).

use super::*;
use agent_doc_document::subagent_completion as completion;

const AT: &str = "2026-11-24T16:46:45.000Z";
const OWNER: &str = "subagent:selfsteer3";

/// The operator's live row quoted another response's id; its tree's id must
/// still be the one its exchange entry carries.
const ITEM: &str = "`[#r-35be26482ddb]` was not printed into the agent:exchange [#q-086ae2160fa7]";

const HANDBACK: &str = "**Summary**\n\nEvery response tree now has an exchange entry.\n\n**What changed**\n\nBranch `respid`, commit `abc1234`.\n\n**Verification**\n\n`cargo test -p agent-doc-queue` passed.\n\n**Action items**\n\nnone\n";

fn doc(queue: &str, exchange: &str) -> String {
    format!(
        "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n### Re: earlier — opus\n\nEarlier answer.\n{exchange}<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n"
    )
}

fn cell() -> String {
    completion::cell_with_response(OWNER, ITEM, "attemptkey", HANDBACK).unwrap()
}

/// The live document before and after the strike `report-complete` closes.
fn reported() -> (String, String) {
    let exchange = format!("\n{}\n", cell());
    let live = doc(&format!("- ☑️ [#{OWNER}#1] {ITEM}\n"), &exchange);
    let struck = doc(&format!("- ~~{ITEM}~~\n"), &exchange);
    (live, struck)
}

fn tree_id(document: &str) -> String {
    let queue = &document[document.find("<!-- agent:queue -->").unwrap()..];
    let at = queue.find("**Response [#r-").expect("a response tree") + "**Response ".len();
    let end = queue[at..].find(']').unwrap() + at + 1;
    queue[at..end].to_string()
}

fn exchange_body(document: &str) -> &str {
    let start = document.find("<!-- agent:exchange -->").unwrap();
    let end = document.find("<!-- /agent:exchange -->").unwrap();
    &document[start..end]
}

fn cell_heading(document: &str) -> &str {
    document
        .lines()
        .find(|line| line.starts_with(completion::HEADING_PREFIX))
        .expect("completion cell heading")
}

/// `report-complete` → strike: the hand-back's own completion cell carries
/// the tree's id on its heading, the tree's Details row names that id, and
/// the cell is still attested completion evidence.
#[test]
fn a_handback_tree_tags_its_completion_cell_with_its_id() {
    let (live, struck) = reported();
    let projected =
        crate::queue_consume::attach_stopped_row_responses(&live, &struck, "", AT).unwrap();
    let id = tree_id(&projected);
    let heading = cell_heading(&projected);
    assert!(
        heading.ends_with(&format!(" — agent-doc {id}")),
        "{heading}"
    );
    assert_eq!(
        agent_doc_markdown_ast::exchange_tree::response_id_from_heading(heading),
        Some(id.as_str()),
        "the response index reads the trailing id, not the quoted one"
    );
    assert_eq!(completion::completion_evidence(&projected).len(), 1);
    assert_eq!(completion::completion_evidence(&projected)[0].item, ITEM);
    assert!(
        projected.contains(&format!("hand-back in agent:exchange under {id}.")),
        "{projected}"
    );
    assert!(exchange_response_ids(exchange_body(&projected)).contains(&id));
    assert!(
        !exchange_response_ids(exchange_body(&projected)).contains("[#r-35be26482ddb]"),
        "a quoted id is not an entry"
    );
    // The completion cell is the entry: no extra record is written.
    assert!(!projected.contains(agent_doc_document::queue_response_record::HEADING_PREFIX));
    assert!(link_response_trees_to_exchange(Some(&struck), &projected).is_none());
    assert_eq!(
        crate::queue_consume::attach_stopped_row_responses(&live, &projected, "", AT).unwrap(),
        projected,
        "replaying the strike changes nothing"
    );
}

/// Retiring the cell keeps it as a hand-back record that still carries the
/// id, so the operator deleting the tree later cannot orphan the id.
#[test]
fn retiring_the_cell_keeps_its_id_on_the_handback_record() {
    let (live, struck) = reported();
    let projected =
        crate::queue_consume::attach_stopped_row_responses(&live, &struck, "", AT).unwrap();
    let id = tree_id(&projected);
    let (retired, keys) =
        crate::queue_consume::retire_consumed_completion_feedback(&projected, &[ITEM.to_string()]);
    assert_eq!(keys.len(), 1);
    assert!(completion::completion_evidence(&retired).is_empty());
    let record = retired
        .lines()
        .find(|line| line.starts_with(completion::HANDBACK_RECORD_HEADING_PREFIX))
        .expect("hand-back record");
    assert!(record.ends_with(&format!("” {id}")), "{record}");
    assert!(exchange_response_ids(exchange_body(&retired)).contains(&id));
    assert!(link_response_trees_to_exchange(None, &retired).is_none());
}

/// A tree whose cell is tagged is kept as a record even when the tree copied
/// every section (no Details row).
#[test]
fn a_tagged_cell_without_a_details_row_is_kept_as_a_record() {
    let (live, struck) = reported();
    let projected =
        crate::queue_consume::attach_stopped_row_responses(&live, &struck, "", AT).unwrap();
    let details = projected
        .lines()
        .find(|line| line.trim_start().starts_with("- **Details:**"))
        .unwrap()
        .to_string();
    let no_details = projected.replace(&format!("{details}\n"), "");
    let (retired, _) =
        crate::queue_consume::retire_consumed_completion_feedback(&no_details, &[ITEM.to_string()]);
    assert!(
        retired.contains(completion::HANDBACK_RECORD_HEADING_PREFIX),
        "{retired}"
    );
}

/// An older binary's document: the tree and the cell (or the record it was
/// retired to) are both present but unlinked. `queue sync` proves the link
/// from the attested hand-back and adds the id to the entry and the Details
/// row.
#[test]
fn queue_sync_repairs_an_unlinked_handback_entry() {
    let (live, struck) = reported();
    let projected =
        crate::queue_consume::attach_stopped_row_responses(&live, &struck, "", AT).unwrap();
    let id = tree_id(&projected);
    let legacy = projected
        .replace(&format!(" under {id}."), ".")
        .replace(&format!(" — agent-doc {id}"), " — agent-doc");
    assert!(!exchange_response_ids(exchange_body(&legacy)).contains(&id));

    let repaired = link_response_trees_to_exchange(None, &legacy).expect("linked");
    assert_eq!(repaired.annotated, vec![id.clone()]);
    assert_eq!(repaired.details, 1);
    assert!(repaired.recorded.is_empty());
    assert_eq!(repaired.document, projected);

    let (legacy_record, _) =
        crate::queue_consume::retire_consumed_completion_feedback(&legacy, &[ITEM.to_string()]);
    assert!(legacy_record.contains(completion::HANDBACK_RECORD_HEADING_PREFIX));
    let repaired = link_response_trees_to_exchange(None, &legacy_record).expect("linked");
    assert_eq!(repaired.annotated, vec![id.clone()]);
    assert!(exchange_response_ids(exchange_body(&repaired.document)).contains(&id));
    assert!(repaired.document.contains(&format!(" under {id}.")));
    assert!(link_response_trees_to_exchange(None, &repaired.document).is_none());
}

/// A hand-back that does not recompute to the tree's id is not its entry.
#[test]
fn an_unprovable_handback_is_left_alone() {
    let (live, struck) = reported();
    let projected =
        crate::queue_consume::attach_stopped_row_responses(&live, &struck, "", AT).unwrap();
    let id = tree_id(&projected);
    let other = "[#r-0123456789ab]";
    let forged = projected
        .replace(&format!(" under {id}."), ".")
        .replace(&format!(" — agent-doc {id}"), " — agent-doc")
        .replace(&id, other);
    assert!(link_response_trees_to_exchange(None, &forged).is_none());
}

/// An exact `--ack-text` strike's summary tree has no exchange response of
/// its own, so the strike writes an attested queue-response record carrying
/// its id. A repair pass never invents one for an older tree.
#[test]
fn an_ack_summary_tree_gets_a_queue_response_record() {
    let before = doc("- #justdoit\n", "");
    let after = doc("- ~~#justdoit~~\n", "");
    let attached = crate::queue_consume::attach_ack_summary_response(
        &before,
        &after,
        Some("Applied the three title edits."),
        AT,
    )
    .unwrap()
    .document;
    let id = tree_id(&attached);
    let exchange = exchange_body(&attached);
    assert!(exchange_response_ids(exchange).contains(&id), "{attached}");
    let heading = format!("### Re: Queue response: “#justdoit” — agent-doc {id}");
    assert!(exchange.contains(&format!("\n\n{heading}\n")), "{attached}");
    assert!(exchange.contains("> - **Summary:** Applied the three title edits.\n"));
    assert!(!exchange.contains("**Guidance:**"), "{exchange}");
    assert_eq!(
        agent_doc_document::queue_response_record::record_heading_lines(&attached).len(),
        1
    );
    assert!(link_response_trees_to_exchange(Some(&after), &attached).is_none());

    let unrecorded = attached.replace(
        &exchange[exchange.find(&format!("\n\n{heading}")).unwrap()..],
        "\n",
    );
    assert!(link_response_trees_to_exchange(None, &unrecorded).is_none());
}

/// A failed row's Response is a response too.
#[test]
fn a_failed_row_gets_a_queue_response_record() {
    let before = doc("- #address\n", "");
    let after = doc("- ~~#address~~\n", "");
    let failed = crate::queue_consume::mark_failed_rows(
        &before,
        &after,
        "The pull request was closed upstream.",
        &["re-fetched the PR".to_string()],
        AT,
    )
    .unwrap();
    let id = tree_id(&failed);
    assert!(
        exchange_response_ids(exchange_body(&failed)).contains(&id),
        "{failed}"
    );
    assert!(
        failed.contains("> - **State:** ❌ Failed (terminal)."),
        "{failed}"
    );
}

/// A tree minted from an exchange response (a coordinator `respond`) is
/// already in the input; it gains no record.
#[test]
fn a_tree_already_in_the_input_gains_no_record() {
    let tree = "- ~~do [#x]~~\n  - **Response [#r-0123456789ab]**\n    - **Summary:** Done.\n";
    let document = doc(tree, "");
    assert!(link_response_trees_to_exchange(Some(&document), &document).is_none());
}

/// Without an exchange component nothing is written.
#[test]
fn a_document_without_an_exchange_is_unchanged() {
    let before = "<!-- agent:queue -->\n- #justdoit\n<!-- /agent:queue -->\n";
    let after = "<!-- agent:queue -->\n- ~~#justdoit~~\n<!-- /agent:queue -->\n";
    let attached =
        crate::queue_consume::attach_ack_summary_response(before, after, Some("Done."), AT)
            .unwrap()
            .document;
    assert!(attached.contains("**Response [#r-"));
    assert!(!attached.contains("Queue response"));
}

const SIBLING_TREE: &str = "\
- ~~ship the sibling~~
  - **Response [#r-0123456789ab]**
    - **Timestamp:** 2026-11-22T23:06:45.000Z
    - **Summary:** Sibling finished.
    - **State:** Complete.
    - **Guidance:** ✅ Done.
";

/// The last row of a queue whose next line is the component closer. Completed
/// siblings already carry a response tree. GH #468.
fn last_row_document(
    open: &str,
    close: &str,
    last_live: &str,
    last_struck: &str,
) -> (String, String) {
    let queue = |last: &str| format!("{open}\n{SIBLING_TREE}{last}\n{close}\n");
    let document = |last: &str| {
        format!(
            "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n### Re: Queue response: “ship the sibling” — agent-doc [#r-0123456789ab]\n\n> - **Summary:** Sibling finished.\n<!-- /agent:exchange -->\n\n{}\n",
            queue(last)
        )
    };
    (document(last_live), document(last_struck))
}

fn assert_last_row_has_sibling_shape(document: &str, row: &str, kind: &str) {
    let queue_at = document
        .find(kind)
        .unwrap_or_else(|| panic!("{kind} missing\n{document}"));
    let body = &document[queue_at..];
    let close_at = body
        .find("<!-- /agent:")
        .unwrap_or_else(|| panic!("closer missing\n{document}"));
    let component = &body[..close_at];
    let row_at = component
        .rfind(row)
        .unwrap_or_else(|| panic!("row {row:?} missing from component\n{component}"));
    let under = &component[row_at..];
    for marker in [
        "**Response [#r-",
        "**Timestamp:**",
        "**Summary:**",
        "**State:**",
        "**Guidance:**",
    ] {
        assert!(
            under.contains(marker),
            "{kind}: last row before the closer lacks {marker}\n{document}"
        );
    }
    assert!(
        !under.contains("ship the sibling"),
        "{kind}: last row borrowed the sibling tree\n{under}"
    );
    let exchange = exchange_body(document);
    assert!(
        exchange.contains(row),
        "{kind}: agent:exchange has no section for the last row\n{exchange}"
    );
    let id = {
        let at = under.find("**Response [#r-").unwrap() + "**Response ".len();
        let end = under[at..].find(']').unwrap() + at + 1;
        under[at..end].to_string()
    };
    assert!(
        exchange_response_ids(exchange).contains(&id),
        "{kind}: exchange entries do not carry {id}\n{exchange}"
    );
}

/// Finishing the last struck row, the line immediately before the component
/// closer, attaches the same response tree the completed siblings have and a
/// matching `agent:exchange` section. GH #468.
#[test]
fn finishing_the_last_struck_row_before_the_closer_attaches_a_response_tree() {
    let cases = [
        (
            "<!-- agent:queue -->",
            "<!-- /agent:queue -->",
            "- finish the last row",
            "- ~~finish the last row~~",
            "finish the last row",
        ),
        (
            "<!-- agent:run id=\"main\" -->",
            "<!-- /agent:run -->",
            "- ### finish the last run row",
            "- ### ~~finish the last run row~~",
            "finish the last run row",
        ),
        (
            "<!-- agent:queue -->",
            "<!-- /agent:queue -->",
            "- ### parent\n  - finish the nested last row",
            "- ### parent\n  - ~~finish the nested last row~~",
            "finish the nested last row",
        ),
    ];
    for (open, close, live, struck, prose) in cases {
        let (before, after) = last_row_document(open, close, live, struck);
        let attached = crate::queue_consume::attach_ack_summary_response(
            &before,
            &after,
            Some("Finished the last row."),
            AT,
        )
        .unwrap();
        assert!(
            attached.bare_rows.is_empty(),
            "{open}: bare rows {:?}\n{}",
            attached.bare_rows,
            attached.document
        );
        assert_last_row_has_sibling_shape(&attached.document, prose, open);

        let failed = crate::queue_consume::mark_failed_rows(
            &before,
            &after,
            "The last row stopped.",
            &[],
            AT,
        )
        .unwrap();
        assert_last_row_has_sibling_shape(&failed, prose, open);

        let stopped =
            crate::queue_consume::attach_stopped_row_responses(&before, &after, "", AT).unwrap();
        // No hand-back and no stop reason: the ack path is what owes the tree.
        // A stopped attach must not strip the sibling tree that is already there.
        assert!(
            stopped.contains("**Response [#r-0123456789ab]**"),
            "{open}: sibling tree lost\n{stopped}"
        );
    }
}

/// A queue-body round trip keeps a response tree that is the last content
/// before the component closer. GH #468.
#[test]
fn a_response_tree_that_ends_the_queue_body_survives_parse_and_render() {
    let body = format!(
        "{SIBLING_TREE}- ~~finish the last row~~\n  - **Response [#r-abcdefabcdef]**\n    - **Timestamp:** {AT}\n    - **Summary:** Finished the last row.\n    - **State:** Complete.\n    - **Guidance:** ✅ Done.\n"
    );
    let entries = crate::document_queue::parse(&body).unwrap();
    let rendered = crate::document_queue::render(&entries);
    // Top-level completed rows render as `- ### ~~…~~`. The tree bytes stay.
    for marker in [
        "- ### ~~finish the last row~~\n",
        "**Response [#r-abcdefabcdef]**",
        "**Timestamp:**",
        "**Summary:** Finished the last row.",
        "**State:**",
        "**Guidance:**",
        "**Response [#r-0123456789ab]**",
    ] {
        assert!(
            rendered.contains(marker),
            "round trip dropped {marker}\n{rendered}"
        );
    }
    let again = crate::document_queue::render(&crate::document_queue::parse(&rendered).unwrap());
    assert_eq!(again, rendered, "the last tree is not a fixed point");
}

fn assert_tree_survives(label: &str, document: &str, prose: &str) {
    // `keep` opens as `<!-- agent:queue keep -->`, which is not a prefix of
    // the bare closer form. Match the component name, then the closer.
    let queue_at = document
        .find("<!-- agent:queue")
        .unwrap_or_else(|| panic!("{label}: queue missing\n{document}"));
    let body = &document[queue_at..];
    let close_at = body
        .find("<!-- /agent:")
        .unwrap_or_else(|| panic!("{label}: closer missing\n{document}"));
    let component = &body[..close_at];
    let row_at = component
        .rfind(prose)
        .unwrap_or_else(|| panic!("{label}: row {prose:?} missing\n{component}"));
    let under = &component[row_at..];
    for marker in [
        "**Response [#r-",
        "**Timestamp:**",
        "**Summary:**",
        "**State:**",
        "**Guidance:**",
    ] {
        assert!(
            under.contains(marker),
            "{label}: last row before the closer lacks {marker}\n{document}"
        );
    }
    assert!(
        !under.contains("ship the sibling"),
        "{label}: last row borrowed the sibling tree\n{under}"
    );
    let exchange = exchange_body(document);
    assert!(
        exchange.contains(prose),
        "{label}: agent:exchange has no section for the last row\n{exchange}"
    );
    let id = {
        let at = under.find("**Response [#r-").unwrap() + "**Response ".len();
        let end = under[at..].find(']').unwrap() + at + 1;
        under[at..end].to_string()
    };
    assert!(
        exchange_response_ids(exchange).contains(&id),
        "{label}: exchange entries do not carry {id}\n{exchange}"
    );
}

/// The production finish paths, not only `attach_ack_summary_response`, owe
/// the last row before the closer the same tree and exchange section. GH #468.
#[test]
fn production_finish_of_the_last_row_before_the_closer_keeps_its_response_tree() {
    let (before, struck) = last_row_document(
        "<!-- agent:queue -->",
        "<!-- /agent:queue -->",
        "- finish the last row",
        "- ~~finish the last row~~",
    );
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(&before, "queue").unwrap();
    let key = nodes
        .iter()
        .find(|node| node.item.text.contains("finish the last row"))
        .map(|node| node.node_key.clone())
        .expect("last row is a queue node");
    let consumed = crate::queue_consume::consume_queue_nodes_by_key(&before, &[key]).unwrap();
    assert!(
        consumed.contains("finish the last row"),
        "consume dropped the last row\n{consumed}"
    );
    let attached = crate::queue_consume::attach_ack_summary_response(
        &before,
        &consumed,
        Some("Finished the last row."),
        AT,
    )
    .unwrap();
    assert!(
        attached.bare_rows.is_empty(),
        "consume shape left bare rows {:?}\n{}",
        attached.bare_rows,
        attached.document
    );
    assert_tree_survives("consume+ack", &attached.document, "finish the last row");

    let ops =
        crate::queue_consume::node_replace_ops_from_diff(&before, &attached.document, "queue")
            .unwrap();
    assert!(
        !crate::queue_consume::structural_ops_reproduce_target(&before, &ops, &attached.document),
        "node ops reproduced a last-row tree they cannot carry"
    );

    let handback = "\
**Summary**

Finished the last row.

**What changed**

branch fix/gh-468.

**Verification**

cargo test

**Action items**

none

**Notes**

none

**Next actions**

none
";
    let cell = agent_doc_document::subagent_completion::cell_with_response(
        "subagent:last-row",
        "finish the last row",
        "attemptkey",
        handback,
    )
    .unwrap();
    let with_cell = |row: &str| {
        format!(
            "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n### Re: Queue response: “ship the sibling” — agent-doc [#r-0123456789ab]\n\n> - **Summary:** Sibling finished.\n\n{cell}\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n{SIBLING_TREE}{row}\n<!-- /agent:queue -->\n"
        )
    };
    let cell_before = with_cell("- finish the last row");
    let cell_after = with_cell("- ~~finish the last row~~");
    let from_cell =
        crate::queue_consume::attach_stopped_row_responses(&cell_before, &cell_after, "", AT)
            .unwrap();
    assert_tree_survives("completion-cell", &from_cell, "finish the last row");

    let response = "\
### Re: finish the last row

> **Queue prompt:**
>
> finish the last row

Finished the last row.
";
    let annotated = crate::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
        &before, &struck, response, AT,
    )
    .unwrap();
    let annotated =
        crate::exchange_response_link::link_response_trees_to_exchange(Some(&before), &annotated)
            .map(|linked| linked.document)
            .unwrap_or(annotated);
    assert_tree_survives("annotate", &annotated, "finish the last row");

    // A `keep` queue retains the struck row. Finishing the one on the line
    // before the closer must leave the sibling-shaped tree and a matching
    // exchange section. GH #468.
    let (keep_before, _) = last_row_document(
        "<!-- agent:queue keep -->",
        "<!-- /agent:queue -->",
        "- finish the last row",
        "- ~~finish the last row~~",
    );
    let (kept, _) = crate::queue_consume::project_answered_free_text_strike_with_dispatch_at(
        &keep_before,
        response,
        Some(&keep_before),
        &[],
        &[],
        &[],
        AT,
    )
    .unwrap();
    let kept = kept.expect("keep queue strikes the echoed last row");
    assert_tree_survives(
        "keep-answered-strike",
        &kept.target_content,
        "finish the last row",
    );

    // A terminal queue still drains in this projection. The exchange section
    // is written first, so the drain does not leave the row with neither.
    let (projected, _) = crate::queue_consume::project_answered_free_text_strike_with_dispatch_at(
        &before,
        response,
        Some(&before),
        &[],
        &[],
        &[],
        AT,
    )
    .unwrap();
    let projected = projected.expect("the echoed last row strikes");
    let queue_at = projected
        .target_content
        .find("<!-- agent:queue -->")
        .expect("queue");
    let queue_body = &projected.target_content[queue_at..];
    let close_at = queue_body.find("<!-- /agent:queue -->").expect("closer");
    assert!(
        !queue_body[..close_at].contains("finish the last row"),
        "terminal drain left the last row in the queue\n{}",
        projected.target_content
    );
    let exchange = exchange_body(&projected.target_content);
    assert!(
        exchange.contains("finish the last row"),
        "terminal drain left no exchange section for the last row\n{exchange}"
    );
    assert!(
        exchange_response_ids(exchange)
            .iter()
            .any(|id| id != "[#r-0123456789ab]"),
        "terminal drain reused the sibling id or wrote none\n{exchange}"
    );

    let mut maintained = attached.document.clone();
    if let Some(synced) =
        crate::response_tree_sync::sync_response_trees_striking(&maintained, &|_| false)
    {
        maintained = synced.document;
    }
    if let Some((repaired, _)) =
        crate::self_repair::self_repair_document(&maintained, &|_, _| false, &|id| {
            maintained.contains(id)
        })
    {
        maintained = repaired;
    }
    assert_tree_survives("after-maintenance", &maintained, "finish the last row");
}

/// The live row of `#exchangeresponseid` (`tasks/agent-doc/agent-doc-bugs.md`,
/// 2026-12-20). The strike tree's id hashed this text with the open-work
/// count token `(2 decisions, 1 action)` in front, which the operator later
/// deleted.
const ECHO_ROW: &str = "feature/bug fix iteration on agent-doc is starting to take a long time. Assess why the time to iterate is increasing. Create a plan to speed up iteration. [#q-da4cecac6814]";
const ECHO_TREE_ID: &str = "[#r-1b6eb49f3b9a]";

/// The damaged shape: the row reads live again (the strike was lost), the
/// strike tree is still its first child above a worker's tree, and no
/// exchange entry carries the strike tree's id.
fn orphaned_echo_strike(echo: bool) -> String {
    let queue = format!(
        concat!(
            "- ### {row}\n",
            "  - **Response {id}**\n",
            "    - **Summary:** Answered by a committed exchange echo of this row.\n",
            "    - **State:** Complete.\n",
            "  - **Response [#r-ceace41a5a07]**\n",
            "    - **Timestamp:** 2026-12-19T18:43:19.000Z\n",
            "    - **Summary:** The hosted CI `check` job is what slows each iteration.\n",
            "    - **State:** Complete.\n",
        ),
        row = ECHO_ROW,
        id = ECHO_TREE_ID,
    );
    let exchange = if echo {
        format!(
            "\n### Re: dispatched — opus\n\n> **Queue prompt:**\n>\n> {ECHO_ROW}\n\nDispatched `subagent:iterslow`.\n"
        )
    } else {
        String::new()
    };
    doc(&queue, &exchange)
}

/// `#exchangeresponseid`: the repair pass (`queue sync`) gives a strike tree
/// whose record a merge lost its queue-response record back, proven by the
/// row's exact queue-prompt echo, even though the id no longer recomputes
/// from the row. A second pass changes nothing.
#[test]
fn queue_sync_restores_the_record_of_an_echo_strike_tree() {
    let damaged = orphaned_echo_strike(true);
    assert!(!exchange_response_ids(exchange_body(&damaged)).contains(ECHO_TREE_ID));
    assert!(
        !crate::struck_prompt_response::is_strike_response_id_for_row(ECHO_ROW, ECHO_TREE_ID),
        "the id hashed the deleted count token, so only the echo proves it"
    );
    let linked = link_response_trees_to_exchange(None, &damaged).expect("record restored");
    assert_eq!(linked.recorded, vec![ECHO_TREE_ID.to_string()]);
    assert!(linked.annotated.is_empty());
    let exchange = exchange_body(&linked.document);
    assert!(
        exchange.contains(&format!(
            "### Re: Queue response: “feature/bug fix iteration on agent-doc is starting to take a long time. Assess why the time to iterate is increasing. Create a plan to speed up iteration.” — agent-doc {ECHO_TREE_ID}\n"
        )),
        "{exchange}"
    );
    assert!(
        exchange.contains(
            "> - **Summary:** Answered by a committed exchange echo of this row.\n> - **State:** Complete.\n"
        ),
        "{exchange}"
    );
    assert_eq!(
        agent_doc_document::queue_response_record::record_heading_lines(&linked.document).len(),
        1,
        "the record is attested binary output"
    );
    // The worker's tree, and the queue, are untouched.
    let queue_of =
        |document: &str| document[document.find("<!-- agent:queue -->").unwrap()..].to_string();
    assert_eq!(queue_of(&linked.document), queue_of(&damaged));
    assert!(link_response_trees_to_exchange(None, &linked.document).is_none());
}

/// A re-fired strike (`#strucknoresponse`: the tree is already under the row,
/// so the strike writes no second copy) passes a `before` that already holds
/// the tree. The tree's lost record is still restored.
#[test]
fn a_refired_strike_restores_the_record_of_its_existing_tree() {
    let before = orphaned_echo_strike(true);
    let after = before.replacen(
        &format!("- ### {ECHO_ROW}\n"),
        &format!("- ### ~~{ECHO_ROW}~~\n"),
        1,
    );
    assert_ne!(before, after);
    let linked = link_response_trees_to_exchange(Some(&before), &after).expect("record restored");
    assert_eq!(linked.recorded, vec![ECHO_TREE_ID.to_string()]);
}

/// Without the echo, an echo-strike tree whose id does not recompute from
/// its row is not provably binary output, so no record is invented.
#[test]
fn an_unproven_strike_shaped_tree_gains_no_record() {
    assert!(link_response_trees_to_exchange(None, &orphaned_echo_strike(false)).is_none());
    // An extra row in the tree is not the strike shape either.
    let edited = orphaned_echo_strike(true).replace(
        "    - **State:** Complete.\n  - **Response [#r-ceace41a5a07]**",
        "    - **State:** Complete.\n    - **Note:** mine\n  - **Response [#r-ceace41a5a07]**",
    );
    assert!(link_response_trees_to_exchange(None, &edited).is_none());
}

/// A strike tree whose id recomputes from its row is proven by the id alone,
/// whatever its summary, with no echo in the exchange.
#[test]
fn a_strike_tree_whose_id_recomputes_from_its_row_gets_its_record() {
    let row = "ship the release notes for the preview build [#q-0123456789ab]";
    let summary = "Already done: `#notes` completed this work (“ship notes”). Un-strike the row if it still needs doing.";
    let tree = crate::struck_prompt_response::abbreviated_strike_response_lines(row, 0, summary)
        .join("\n");
    let document = doc(&format!("- ~~{row}~~\n{tree}\n"), "");
    let linked = link_response_trees_to_exchange(None, &document).expect("record restored");
    assert_eq!(
        linked.recorded,
        vec![format!(
            "[#{}]",
            crate::struck_prompt_response::strike_response_id(row)
        )]
    );
}
