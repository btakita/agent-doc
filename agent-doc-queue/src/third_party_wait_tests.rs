//! `#thirdpartywait` across every operator projection: the resting glyph,
//! the Loose ends digest, a response's
//! Remaining tally, and `queue tree-status`, each read from one document the
//! way preflight and `queue sync` run them.

use crate::loose_ends::{LooseEndGroup, loose_ends, reconcile_loose_ends_ensuring};
use crate::response_remaining::reconcile_response_remaining;

/// A worker hand-back (anonymized from haiven-dev `fpe.md`, 2026-11): one
/// action item is another reviewer's approval, one is the operator's own
/// decision. `queue report-complete` queued both as `[operator-verify]`
/// follow-up rows, and both were painted `🙋`.
const DOCUMENT: &str = "---
agent_doc_session: third-party-wait-fixture
---

## Loose ends <!-- agent:loose-ends -->
Nothing open
<!-- /agent:loose-ends -->

<!-- agent:exchange -->
<!-- /agent:exchange -->

<!-- agent:run id=\"main\" subagents -->
- ### #gh-fix https://github.com/acme/widgets/issues/9
  - **Response [#r-aaaaaaaaaaaa]**
    - **Timestamp:** 2026-12-02T08:31:41.000Z
    - **Summary:** Fixed and pushed to `main`.
    - **Action items:** <!-- agent-doc:response-detail -->
      - human (fpe maintainer): approve PR 231 <!-- agent-doc:response-detail -->
      - operator: decide whether to keep the flaky check <!-- agent-doc:response-detail -->
    - **State:** Follow-up work remains.
    - **Guidance:** More work remains. Keep this tree and follow the action items in this response.
  - 🙋 [#q-origin1] follow-up: human (fpe maintainer): approve PR 231 [operator-verify] [#q-111111111111]
  - 🙋 [#q-origin1] follow-up: operator: decide whether to keep the flaky check [operator-verify] [#q-222222222222]
<!-- /agent:run -->
";

const THIRD_PARTY_ID: &str = "q-111111111111";
const OPERATOR_ID: &str = "q-222222222222";

/// The document after preflight's lifecycle projection of its queue rows.
fn painted(document: &str) -> String {
    let components = agent_doc_element::element::parse(document).unwrap();
    let queue = components
        .iter()
        .find(|component| matches!(component.name.as_str(), "queue" | "run"))
        .expect("queue component");
    let entries = crate::document_queue::parse(queue.content(document)).unwrap();
    let none = std::collections::HashSet::new();
    match crate::document_queue::set_prompts_lifecycle_markers(&entries, &none, &none) {
        Some(marked) => queue.replace_content(document, &crate::document_queue::render(&marked)),
        None => document.to_string(),
    }
}

fn row<'a>(document: &'a str, id: &str) -> &'a str {
    document
        .lines()
        .find(|line| {
            line.contains(&format!("[#{id}]"))
                && line.trim_start().starts_with("- ")
                && !line.contains(&format!("`[#{id}]`"))
        })
        .expect("row")
}

/// Every pass that renders a tally or the digest, in order (the retired
/// count token is cleared, `#looseends`).
fn synced(document: &str) -> String {
    let document = painted(document);
    let document = reconcile_response_remaining(&document)
        .map(|(synced, _)| synced)
        .unwrap_or(document);
    let document = crate::open_count::clear_open_counts(&document)
        .unwrap()
        .unwrap_or(document);
    reconcile_loose_ends_ensuring(&document, true)
        .unwrap()
        .unwrap_or(document)
}

#[test]
fn a_third_party_row_rests_bare_and_the_operator_row_keeps_its_glyph() {
    let document = painted(DOCUMENT);
    let third = row(&document, THIRD_PARTY_ID);
    assert_eq!(
        third,
        "  - [#q-origin1] follow-up: human (fpe maintainer): approve PR 231 [operator-verify] [#q-111111111111]"
    );
    assert!(row(&document, OPERATOR_ID).starts_with("  - 🙋 "));
    // The tag stays, so no agent drain scope selects either row.
    for scope in [
        crate::queue_continuation::DrainScope::InSessionLoop,
        crate::queue_continuation::DrainScope::Supervisor,
    ] {
        let head = crate::queue_continuation::live_drainable_continuation_head_entry(
            &document.replacen("---\n", "---\nqueue: go\n", 1),
            scope,
        )
        .map(|entry| entry.prompt_text)
        .unwrap_or_default();
        assert!(!head.contains("follow-up"), "{scope:?}: {head}");
    }
    // A second paint changes nothing, and the inbox glyph is not restored.
    assert_eq!(painted(&document), document);
    let inboxed = document.replace(
        "  - [#q-origin1] follow-up: human (fpe maintainer)",
        "  - 📥 [#q-origin1] follow-up: human (fpe maintainer)",
    );
    assert_eq!(painted(&inboxed), document);
}

#[test]
fn the_operator_tally_leaves_the_third_party_row_out() {
    let document = synced(DOCUMENT);

    // Loose ends: Decide holds the operator's decision; the approval waits on
    // the maintainer, outside Decide and Do.
    let ends = loose_ends(&document).unwrap();
    let groups: Vec<(LooseEndGroup, &str)> = ends
        .iter()
        .map(|end| (end.group, end.id.as_str()))
        .collect();
    assert!(
        groups.contains(&(LooseEndGroup::Decide, OPERATOR_ID)),
        "{groups:?}"
    );
    assert!(
        groups.contains(&(LooseEndGroup::WaitingOnOthers, THIRD_PARTY_ID)),
        "{groups:?}"
    );
    assert!(
        !groups.iter().any(|(group, id)| *id == THIRD_PARTY_ID
            && matches!(group, LooseEndGroup::Decide | LooseEndGroup::Do)),
        "{groups:?}"
    );
    assert!(
        document.contains(
            "- **Waiting on others** (1)\n  - human (fpe maintainer): approve PR 231 `[#q-111111111111]`"
        ),
        "{document}"
    );

    // The root carries no open-work count (`#looseends`): the digest
    // above is the signal.
    let root = document
        .lines()
        .find(|line| line.starts_with("- ### "))
        .expect("root row");
    assert!(!root.contains("(1 decision"), "{root}");

    // The response: one item is the operator's, the approval is not.
    let guidance = document
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("- **Guidance:** "))
        .expect("guidance");
    assert!(guidance.contains(", 1 yours."), "{guidance}");
    assert!(!guidance.contains("2 yours"), "{guidance}");
    assert!(
        document.contains("- ⏳ human (fpe maintainer): approve PR 231"),
        "{document}"
    );
    assert!(
        document.contains("- 🙋 operator: decide whether to keep the flaky check"),
        "{document}"
    );

    // A second sync is a no-op.
    assert_eq!(synced(&document), document);
}

#[test]
fn tree_status_does_not_list_a_third_party_row_as_yours() {
    let document = synced(DOCUMENT);
    let line = document
        .lines()
        .position(|line| line.starts_with("- ### "))
        .expect("root")
        + 1;
    let status = crate::tree_status::tree_status(&document, line).unwrap();
    let mine: Vec<&str> = status.you.iter().map(|row| row.text.as_str()).collect();
    assert!(
        mine.iter().any(|text| text.contains("decide whether")),
        "{mine:?}"
    );
    assert!(
        !mine.iter().any(|text| text.contains("approve")),
        "{mine:?}"
    );
    let third = status
        .agent
        .iter()
        .find(|row| row.text.contains("approve PR 231"))
        .expect("the third-party row is listed outside Next: you");
    assert!(
        third.action.starts_with("a third-party wait"),
        "{}",
        third.action
    );
}

#[test]
fn an_operator_handled_human_label_stays_in_the_operator_tally() {
    let document = DOCUMENT.replace("human (fpe maintainer)", "human (operator)");
    let document = synced(&document);
    let operator_row = row(&document, THIRD_PARTY_ID);
    assert!(operator_row.starts_with("  - 🙋 "), "{operator_row}");
    let groups: Vec<LooseEndGroup> = loose_ends(&document)
        .unwrap()
        .into_iter()
        .map(|end| end.group)
        .collect();
    assert!(
        !groups.contains(&LooseEndGroup::WaitingOnOthers),
        "{groups:?}"
    );
}
