use super::*;

use agent_doc_element_queue::{
    queue_head_identity, queue_prompt_stable_identity, strip_attempt_projection_prefix,
    struck_work_text,
};

/// The anonymized live Run section as an earlier binary left it
/// (`#looseends`): the recovery row carries `(1 decision, 1 running)`, a
/// cleanup row `(1 decision)`, a blocked row `(1 blocked)`, and a nested
/// running row a stale `(2 actions)`.
const SESSION: &str = include_str!("../tests/fixtures/open_count_session.md");

const RECOVERY_COUNTED: &str = "- ### 🙋 (1 decision, 1 running) [from:recovery key=q-0e29d5fdf1c4-restore] follow up on an action item from `jbdocdrift`: operator: Decide whether to retain separate 262 and 263 modular ZIPs or authorize the combined `262` through `263.*` ZIP. [operator-verify] [#q-0e29d5fdf1c4]";
const RECOVERY_ROW: &str = "- ### 🙋 [from:recovery key=q-0e29d5fdf1c4-restore] follow up on an action item from `jbdocdrift`: operator: Decide whether to retain separate 262 and 263 modular ZIPs or authorize the combined `262` through `263.*` ZIP. [operator-verify] [#q-0e29d5fdf1c4]";
const CLEANUP_PREFIX: &str = "- ### 🙋 follow up on an action item from queue item “follow up on an action item from queue item 'follow up on an action item from qu…”";

fn cleared(document: &str) -> String {
    clear_open_counts(document)
        .unwrap()
        .unwrap_or_else(|| document.to_string())
}

fn changed_lines(before: &str, after: &str) -> Vec<(String, String)> {
    assert_eq!(before.lines().count(), after.lines().count());
    before
        .lines()
        .zip(after.lines())
        .filter(|(a, b)| a != b)
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// Whether any queue row of `document` still carries a count token in its
/// projection prefix.
fn any_row_carries_a_token(document: &str) -> bool {
    let tree = queue_tree(document, &QueueTreeOptions::default()).unwrap();
    tree.nodes.iter().any(|node| {
        let line = document.lines().nth(node.line - 1).unwrap();
        let body = line
            .trim_start()
            .trim_start_matches(['-', '*', '+'])
            .trim_start();
        let text = body.strip_prefix("### ").unwrap_or(body);
        let work = strip_attempt_projection_prefix(text);
        let prefix = &text[..text.len() - work.len()];
        prefix
            .match_indices('(')
            .any(|(at, _)| agent_doc_element_queue::open_count_token(&prefix[at..]).is_some())
    })
}

/// `#looseends` regression: a heading an earlier binary counted is
/// cleaned, every token on a live row (top-level or nested) is removed, and
/// nothing else in the document changes.
#[test]
fn a_counted_heading_is_cleaned_and_only_the_token_is_removed() {
    assert!(SESSION.contains(&format!("{RECOVERY_COUNTED}\n")));
    let after = cleared(SESSION);
    assert!(after.contains(&format!("{RECOVERY_ROW}\n")), "{after}");
    assert!(after.lines().any(|line| line.starts_with(CLEANUP_PREFIX)));
    assert!(after.contains("\n- ### ⛔ do [#ghrecvpolicy]"), "{after}");
    assert!(
        after.contains("\n  - 🚧 [#subagent:cizip#1] follow up"),
        "{after}"
    );
    assert_eq!(changed_lines(SESSION, &after).len(), 4);
    assert!(any_row_carries_a_token(SESSION));
    assert!(!any_row_carries_a_token(&after), "{after}");
}

/// `#looseends` regression: once cleaned, no pass re-renders the
/// token, whatever the tree still holds open: a second clear is a no-op, and
/// the full queue-sync chain (glyphs, tallies, digest) leaves the heading
/// bare.
#[test]
fn a_cleaned_heading_is_never_re_rendered() {
    let once = cleared(SESSION);
    assert_eq!(clear_open_counts(&once).unwrap(), None);
    // The tree beneath the recovery row is still open (its own decision, a
    // running CI check, and now an unanswered restart row), which is exactly
    // what earlier binaries counted.
    let unanswered = once.replacen("    - ~~Restarted~~\n", "", 1);
    let synced = crate::response_tree_sync::sync_response_trees_striking(&unanswered, &|_| false)
        .map_or(unanswered.clone(), |synced| synced.document);
    let synced = crate::loose_ends::reconcile_loose_ends_ensuring(&synced, true)
        .unwrap()
        .unwrap_or(synced);
    assert!(!any_row_carries_a_token(&synced), "{synced}");
    assert_eq!(clear_open_counts(&synced).unwrap(), None);
    let recovery = synced
        .lines()
        .find(|line| line.contains("[#q-0e29d5fdf1c4]") && line.starts_with("- ### "))
        .expect("recovery row");
    assert!(
        recovery.starts_with("- ### 🙋 ") && !recovery.contains("decision,"),
        "{recovery}"
    );
}

/// The Loose ends digest stays the open-work signal: cleaning the token
/// changes no row's classification and no row's parsed text.
#[test]
fn cleaning_changes_no_row_and_no_loose_end() {
    let after = cleared(SESSION);
    assert_eq!(
        crate::loose_ends::loose_ends(&after).unwrap(),
        crate::loose_ends::loose_ends(SESSION).unwrap()
    );
    assert!(!crate::loose_ends::loose_ends(&after).unwrap().is_empty());
    let before = queue_tree(SESSION, &QueueTreeOptions::default()).unwrap();
    let cleaned = queue_tree(&after, &QueueTreeOptions::default()).unwrap();
    assert_eq!(before.nodes.len(), cleaned.nodes.len());
    for (a, b) in before.nodes.iter().zip(&cleaned.nodes) {
        assert_eq!(
            (&a.text, &a.full_text, &a.id, a.state, a.closed, a.depth),
            (&b.text, &b.full_text, &b.id, b.state, b.closed, b.depth)
        );
    }
}

/// A document without a token is answered without a queue parse and never
/// changes; prose that looks like a token outside a row's projection prefix
/// stays.
#[test]
fn a_document_without_tokens_is_untouched() {
    let bare = "---\nagent_doc_format: template\n---\n\n## Run <!-- agent:run id=\"main\" -->\n- ### 🙋 work (see above) [#q-0123456789ab]\n<!-- /agent:run -->\n";
    assert!(!may_carry_open_count(bare));
    assert_eq!(clear_open_counts(bare).unwrap(), None);
    let prose = "---\nagent_doc_format: template\n---\n\n## Run <!-- agent:run id=\"main\" -->\n- ### 🙋 work (see above) [#q-0123456789ab]\n- ### work about (2 actions) in the text [#q-0123456789ac]\n<!-- /agent:run -->\n";
    assert_eq!(clear_open_counts(prose).unwrap(), None);
}

/// Struck rows are never edited, and only the token is removed: spacing
/// elsewhere in the row is kept, and an operator parenthetical is work text.
#[test]
fn only_the_token_is_removed_and_struck_rows_are_left_alone() {
    assert_eq!(line_without_open_count("- ~~(1 running) done work~~"), None);
    assert_eq!(
        line_without_open_count("- ### ~~(2 decisions, 1 action) done~~"),
        None
    );
    assert_eq!(line_without_open_count("- 🙋  work   text"), None);
    assert_eq!(
        line_without_open_count("- ### 🚧 [#subagent:x#1] (1 running) work").as_deref(),
        Some("- ### 🚧 [#subagent:x#1] work")
    );
    assert_eq!(
        line_without_open_count("  - ### (2 actions) plain work").as_deref(),
        Some("  - ### plain work")
    );
    assert_eq!(
        line_without_open_count("- ### 🙋 🔒 (2 actions) work").as_deref(),
        Some("- ### 🙋 🔒 work")
    );
    assert_eq!(line_without_open_count("- (see above) work"), None);
    // A struck row inside a document keeps its token byte-for-byte.
    let struck = "---\nagent_doc_format: template\n---\n\n## Run <!-- agent:run id=\"main\" -->\n- ### ~~(1 decision) finished work [#q-0123456789ab]~~\n<!-- /agent:run -->\n";
    assert_eq!(clear_open_counts(struck).unwrap(), None);
}

/// `#looseends`: the token is never part of a row's identity, claim key,
/// ack-text match or dedupe key. Every parser still strips it with the rest
/// of the projection prefix, so a row is the same row before and after it is
/// cleaned.
#[test]
fn identity_ack_and_dedupe_keys_ignore_the_token() {
    let rows = [
        (
            RECOVERY_ROW.trim_start_matches("- ### "),
            RECOVERY_COUNTED.trim_start_matches("- ### "),
        ),
        (
            "🚧 [#subagent:x#1] do [#jbfrontendswap]: approved",
            "🚧 [#subagent:x#1] (1 decision, 2 actions) do [#jbfrontendswap]: approved",
        ),
        (
            "[from:chat key=topcount] free-text work",
            "(1 running) [from:chat key=topcount] free-text work",
        ),
        (
            "follow up on an action item from `x`: agent: check CI [#q-0123456789ab]",
            "(4 blocked, 1 running) follow up on an action item from `x`: agent: check CI [#q-0123456789ab]",
        ),
    ];
    for (bare, counted) in rows {
        assert_eq!(
            strip_attempt_projection_prefix(counted),
            strip_attempt_projection_prefix(bare),
            "{counted}"
        );
        assert_eq!(struck_work_text(counted), struck_work_text(bare));
        assert_eq!(queue_head_identity(counted), queue_head_identity(bare));
        assert_eq!(
            queue_prompt_stable_identity(counted),
            queue_prompt_stable_identity(bare)
        );
        assert_eq!(
            crate::queue_claim::claim_identity(counted),
            crate::queue_claim::claim_identity(bare)
        );
        // The CRDT / dedupe keyer and the ack-text matcher.
        assert_eq!(
            agent_doc_element_queue::strip_priority_markers(counted),
            agent_doc_element_queue::strip_priority_markers(bare)
        );
        assert_eq!(
            agent_doc_document::queue_projection::strip_priority_markers(counted),
            agent_doc_document::queue_projection::strip_priority_markers(bare)
        );
        for heading in ["", "- ", "- ### "] {
            assert_eq!(
                crate::document_queue::normalized_queue_line_for_match(&format!(
                    "{heading}{counted}"
                )),
                crate::document_queue::normalized_queue_line_for_match(&format!("{heading}{bare}")),
            );
        }
        assert_eq!(
            crate::followup_owner::followup_owner_key(counted),
            crate::followup_owner::followup_owner_key(bare)
        );
        // A strike drops the token with the rest of the projection, and the
        // strike id is the same before and after the heading is cleaned.
        assert_eq!(
            agent_doc_element_queue::render_struck_row_body(counted),
            agent_doc_element_queue::render_struck_row_body(bare)
        );
        assert_eq!(
            crate::struck_prompt_response::strike_response_id(counted),
            crate::struck_prompt_response::strike_response_id(bare)
        );
    }
}
