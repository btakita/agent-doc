//! `#lineageack`: `--ack-text` of a fenced reported head's work sentence
//! resolves that fence and does not strike a neighbour.

use agent_doc_document::queue_projection::QueueOwnerProjection;
use agent_doc_queue::queue_consume::consume_queue_nodes_by_key;

use super::{AckTextSelector, addressable_rows, exact_acknowledgement_rows};

const CHECKBOX: &str =
    "☑️ [#subagent:compactex#4] #doc-issue(agent-doc-bugs.md): Compact Exchange error: response.";
const WORK: &str = "#doc-issue(agent-doc-bugs.md): Compact Exchange error: response.";

fn todays_shape() -> String {
    format!(
        "<!-- agent:run id=\"main\" go -->\n\
         ---\n\
         {CHECKBOX}\n\
         \n\
         Agent Doc couldn't compact this document (exit 1).\n\
         \n\
         Error: project controller command `compact_document` failed: compact --commit did not land. Recover with `agent-doc reset` then `agent-doc co\n\
         ---\n\
         ---\n\
         ☑️ [#subagent:sdkstop#2] #sdk-dev-issue: hook stopped\n\
         ---\n\
         - ☑️ [#subagent:auditstale#4] #audit-stale\n\
           - **Response [#r-1]**\n\
             - **State:** Complete.\n\
         - [#audit-stale] follow-up: agent: strike the stale row [#q-e5cc287c378b]\n\
         - neighbour: leave this row\n\
         <!-- /agent:run -->\n"
    )
}

#[test]
fn ack_text_of_the_fenced_work_sentence_resolves_that_fence_only() {
    let doc = todays_shape();
    let rows = addressable_rows(&doc, true, false).expect("addressable rows");
    assert!(
        rows.iter()
            .any(|row| row.lineage.contains("#q-e5cc287c378b")),
        "the follow-up row is addressable: {:?}",
        rows.iter()
            .map(|row| row.lineage.as_str())
            .collect::<Vec<_>>()
    );
    let owner = AckTextSelector::Owner(QueueOwnerProjection {
        owner: "subagent:compactex".to_string(),
        generation: 4,
    });
    for selector in [WORK, CHECKBOX] {
        let selected = exact_acknowledgement_rows(&rows, selector, Some(&owner), &[])
            .unwrap_or_else(|err| panic!("ack-text {selector:?} resolves: {err}"))
            .unwrap_or_else(|| panic!("ack-text {selector:?} missed every row"));
        assert_eq!(selected.len(), 1, "{selector:?} -> {selected:?}");
        assert!(
            selected[0].lineage.contains("Compact Exchange error"),
            "{selector:?} struck {:?}",
            selected[0].lineage
        );
        assert!(!selected[0].lineage.contains("sdk-dev-issue"));
        assert!(!selected[0].lineage.contains("neighbour"));
        assert!(!selected[0].node_key.is_empty());
    }
    let selected = exact_acknowledgement_rows(
        &rows,
        WORK,
        Some(&AckTextSelector::Owner(QueueOwnerProjection {
            owner: "subagent:compactex".to_string(),
            generation: 4,
        })),
        &[],
    )
    .unwrap()
    .unwrap();
    let struck = consume_queue_nodes_by_key(&doc, &[selected[0].node_key.clone()])
        .expect("fence node strikes");
    assert!(
        struck.contains("~~~done"),
        "the fenced head strikes as a done fence:\n{struck}"
    );
    assert!(
        !struck.contains("☑️ [#subagent:compactex#4]"),
        "the reported checkbox line is consumed:\n{struck}"
    );
    assert!(
        struck.contains("#q-e5cc287c378b"),
        "the follow-up stays:\n{struck}"
    );
    assert!(
        struck.contains("#sdk-dev-issue: hook stopped"),
        "the neighbour fence stays:\n{struck}"
    );
    assert!(
        struck.contains("neighbour: leave this row"),
        "the neighbour list row stays:\n{struck}"
    );
}
