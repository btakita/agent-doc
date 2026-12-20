//! `#guidancescope`, `#queuecruft`: a struck row with an operator line directly
//! under its head still has its Guidance re-rendered from the tree, and the
//! operator line survives byte for byte.
//!
//! The live shape (sdk-dev, 2026-12-19): the operator typed
//! `{q [#q-42feac3210af]` at column zero directly under the
//! `[#wait-pr532] … follow-up: agent: After SDK #532 merges, …` row. The
//! strike put the row's response tree beneath that line, with
//! `**Guidance:** 🔒 Keep: 1 open — [#wait-pr532].`, rendered while the
//! row's own waiting work was still open. Once it closed, the tree-scoped
//! guidance pass never re-rendered it. The row's item span ends at its head
//! (`#queuecruft` keeps a bullet-less line under a struck row as separate
//! residue), the column-zero line ended the row's scope, and the pass found
//! no response under the row, so the Guidance kept counting the struck row
//! itself as open.

use super::*;

const STRAY: &str = "{q [#q-42feac3210af]\n";

const ORIGIN: &str = "[#wait-pr532] [#q-2ae491864d63] follow-up: agent: After SDK #532 merges, retarget private SDK #537 onto sdk-dev. [#q-e3d58f3f6468]";

const LIVE: &str = "- ☑️ [#subagent:sdk537_retarget#1] ";

/// An operator question nested under the row, still open at the strike.
const NESTED: &str = "  - Is the rebased tree verified? [#nested-open]\n";

/// The session before the strike: the worker's hand-back in
/// `agent:exchange`, and the reported origin row with the operator's stray
/// line under it and an open operator question nested beneath that.
fn session(component: &str) -> String {
    let handback = "**Summary**\n\nSDK #537 rebased onto sdk-dev after #532 merged.\n\n**Action items**\n\n- none\n";
    let cell = agent_doc_document::subagent_completion::cell_with_response(
        "subagent:sdk537_retarget",
        ORIGIN,
        "retarget-key",
        handback,
    )
    .unwrap();
    format!(
        "---\nagent_doc_session: s\nagent_doc_format: template\n---\n\n\
         <!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n\n\
         <!-- agent:{component} id=main subagents -->\n\
         - ### Implement your recommendations [#q-2ae491864d63]\n\
         - 🙋 [#q-2ae491864d63] follow-up: human (SDK reviewers): Review SDK #537. [operator-verify] [#q-5c545b4905a6]\n\
         {LIVE}{ORIGIN}\n\
         {STRAY}\
         {NESTED}\
         <!-- /agent:{component} -->\n"
    )
}

/// Strike the origin row the way the coordinator's closeout does.
fn strike(document: &str) -> String {
    let live = format!("{LIVE}{ORIGIN}\n");
    assert!(document.contains(&live), "{document}");
    let after = document.replace(&live, &format!("- ~~{ORIGIN}~~\n"));
    crate::queue_consume::attach_stopped_row_responses(document, &after, "", "2026-12-19T03:18Z")
        .unwrap()
}

/// The origin row's Guidance value.
fn origin_guidance(document: &str) -> &str {
    let row = document
        .find(&format!("{ORIGIN}~~\n"))
        .unwrap_or_else(|| panic!("struck origin row:\n{document}"));
    let lead = "**Guidance:** ";
    let start = row + document[row..].find(lead).expect("origin Guidance") + lead.len();
    document[start..].lines().next().unwrap()
}

/// The bytes from the struck head through the line before its Guidance: the
/// head, the operator's stray line, and every response row above Guidance.
fn above_guidance(document: &str) -> &str {
    let row = document.find(&format!("{ORIGIN}~~\n")).unwrap();
    let row = document[..row].rfind('\n').map_or(0, |at| at + 1);
    let guidance = row + document[row..].find("- **Guidance:** ").unwrap();
    &document[row..guidance]
}

#[test]
fn a_struck_row_with_a_stray_operator_line_gets_fresh_guidance() {
    for component in ["run", "queue"] {
        let struck = strike(&session(component));
        assert!(
            struck.contains(&format!("{ORIGIN}~~\n{STRAY}{NESTED}  - **Response [#r-")),
            "the strike put the response tree under the stray line:\n{struck}"
        );
        assert_eq!(
            origin_guidance(&struck),
            "🔒 Keep: 1 open — [#nested-open].",
            "the nested question is open at the strike:\n{struck}"
        );

        // The operator deletes the answered question. The next queue sync
        // (the successor preflight, `queue sync` and every strike run it)
        // must re-render the Guidance from the tree.
        assert_eq!(struck.matches(NESTED).count(), 1, "{struck}");
        let checked = struck.replace(NESTED, "");
        let (synced, _, _) = sync_response_trees(&checked)
            .unwrap_or_else(|| panic!("{component}: the stale Guidance must be re-rendered"));
        assert_eq!(
            origin_guidance(&synced),
            TREE_DELETE_GUIDANCE,
            "{component}:\n{synced}"
        );

        // The operator's line is never dropped, moved or folded into
        // generated text: everything from the head through the line above
        // Guidance is byte-identical, apart from the head's `🗑️` glyph.
        let before = above_guidance(&checked).replacen("- ~~", "- ~~🗑\u{fe0f} ", 1);
        assert_eq!(above_guidance(&synced), before, "{component}");
        assert_eq!(synced.matches(STRAY).count(), 1, "{component}");
        assert!(
            !origin_guidance(&synced).contains("{q"),
            "{component}: the stray line never reaches generated text"
        );
        assert!(
            sync_response_trees(&synced).is_none(),
            "{component}: a second pass changes nothing"
        );
    }
}

/// The live document's exact stale value, written by an earlier binary, is
/// re-rendered by the tree-scoped guidance pass alone.
#[test]
fn the_live_stale_guidance_is_re_rendered() {
    let live = "<!-- agent:run id=\"sdk\" subagents -->\n\
- 🙋 [#q-2ae491864d63] follow-up: human (SDK reviewers): Review SDK #537. [operator-verify] [#q-5c545b4905a6]\n\
- ### ~~[#wait-pr532] [#q-2ae491864d63] follow-up: agent: After SDK #532 merges, rebase SDK #537. [#q-e3d58f3f6468] ⟦published⟧~~ — auto-struck: acknowledged\n\
{q [#q-42feac3210af]\n\
\x20 - **Response [#r-e2880b35d044]**\n\
\x20   - **Timestamp:** 2026-12-19T03:18:36.000Z\n\
\x20   - **Summary:** SDK #537 successfully rebased onto sdk-dev after #532 merged.\n\
\x20   - **State:** Complete.\n\
\x20   - **Guidance:** 🔒 Keep: 1 open — [#wait-pr532].\n\
<!-- /agent:run -->\n";
    let (synced, rows) = reconcile_tree_scoped_guidance(live).expect("stale guidance re-rendered");
    assert_eq!(rows, 1);
    assert_eq!(
        synced,
        live.replace("🔒 Keep: 1 open — [#wait-pr532].", TREE_DELETE_GUIDANCE)
    );
    assert!(reconcile_tree_scoped_guidance(&synced).is_none());
}

/// Only prompt-content lines that start no row of their own continue the
/// row. A list row, an `[#id]` lead, a heading, a component marker, a blank
/// line or a fence still ends the row's scope, so a response beneath it is
/// never claimed by the row above.
#[test]
fn only_bare_operator_text_continues_a_row() {
    let row = "- ~~do [#done-row]~~\n";
    let tree = "  - **Response [#r-68b56249d05f]**\n    - **State:** Complete.\n    - **Guidance:** 🗑️ Safe to delete this tree.\n";
    let response_id = |between: &str| {
        let document = format!(
            "<!-- agent:run id=\"q\" subagents -->\n{row}{between}{tree}<!-- /agent:run -->\n"
        );
        let items = crate::derived_memo::queue_items(&document).expect("queue items");
        let node = items
            .iter()
            .find(|item| item.struck)
            .unwrap_or_else(|| panic!("struck row:\n{document}"));
        own_response(&document, node.start_byte, node.end_byte)
            .and_then(|response| response.id)
            .map(str::to_string)
    };
    assert_eq!(response_id("").as_deref(), Some("[#r-68b56249d05f]"));
    for operator in [STRAY, "keep this until the review lands\n{q\n"] {
        assert_eq!(
            response_id(operator).as_deref(),
            Some("[#r-68b56249d05f]"),
            "{operator:?} is operator text under the row"
        );
    }
    for boundary in [
        "- do [#other-row]\n",
        "[#other-row] a bare id line\n",
        "do [#other-row]\n",
        "### A heading\n",
        "<!-- agent:boundary:abc -->\n",
        "\n{q stray after a blank line\n",
        "```\n",
        "---\n",
    ] {
        assert_eq!(
            response_id(boundary),
            None,
            "{boundary:?} ends the row's scope"
        );
    }
}
