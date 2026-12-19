//! `#followupmovedrows`: a struck row's Guidance says where its action items
//! went, by row id, instead of claiming follow-up rows the queue may not have.
//!
//! The live shape (sdk-dev, 2026-12-19): the worker on
//! `[#wait-pr532] [#q-2ae491864d63] follow-up: agent: After SDK #532 merges,
//! retarget …` reported one action item, `human (SDK reviewers): updates
//! [#q-5c545b4905a6] Review SDK #537 at 038f…`. Report-complete did not add a
//! row for it: it added the item to the live `🙋` review ask
//! `[#q-5c545b4905a6]` as an `Update:` (`#consolidateasks`). The strike then
//! rendered `**Guidance:** 🔒 Keep: 1 open — [#wait-pr532]. Its action items
//! moved to follow-up rows.`, and the operator found no follow-up rows in the
//! queue.

use super::*;

const ASK: &str = "- 🙋 [#q-2ae491864d63] follow-up: human (SDK reviewers): Review SDK #537 at 7537876368; tmstorm and pickuperast requested. [operator-verify] [#q-5c545b4905a6]\n";

const ORIGIN: &str = "[#wait-pr532] [#q-2ae491864d63] follow-up: agent: After SDK #532 merges, retarget private SDK #537 onto sdk-dev and update the reviewed private PR. [#q-e3d58f3f6468]";

const UPDATE_ITEM: &str = "human (SDK reviewers): updates [#q-5c545b4905a6] Review SDK #537 at 038f590323. Existing tmstorm and pickuperast review requests remain active.";

const AGENT_ITEM: &str = "agent: refresh the SDK #537 release notes after the retarget.";

fn session(action_items: &[&str]) -> String {
    let items = action_items
        .iter()
        .map(|item| format!("- {item}\n"))
        .collect::<String>();
    let handback = format!(
        "**Summary**\n\nSDK #537 rebased onto sdk-dev after #532 merged.\n\n**Action items**\n\n{items}"
    );
    let cell = agent_doc_document::subagent_completion::cell_with_response(
        "subagent:sdk537_retarget",
        ORIGIN,
        "retarget-key",
        &handback,
    )
    .unwrap();
    let document = format!(
        "---\nagent_doc_session: s\nagent_doc_format: template\n---\n\n\
         <!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n\n\
         <!-- agent:queue id=main -->\n{ASK}- ☑️ [#subagent:sdk537_retarget#1] {ORIGIN}\n- do [#unrelated] later work\n<!-- /agent:queue -->\n"
    );
    // Report-complete's own placement (`queue report-complete`); preflight
    // then admits the new row its `[#q-…]` id.
    let (placed, _) = crate::handback_followups::plan_handback_followups(
        &document,
        &format!("☑️ [#subagent:sdk537_retarget#1] {ORIGIN}"),
        &handback,
    );
    placed.replace(
        "follow-up: agent: refresh the SDK #537 release notes after the retarget.\n",
        &format!("follow-up: agent: refresh the SDK #537 release notes after the retarget. [#{AGENT_ROW_ID}]\n"),
    )
}

/// The id preflight admitted the agent item's own follow-up row.
const AGENT_ROW_ID: &str = "q-0a1b2c3d4e5f";

/// Strike the origin row the way the coordinator's closeout does, and return
/// the document with the strike's response tree.
fn strike(document: &str) -> String {
    let live = format!("- ☑️ [#subagent:sdk537_retarget#1] {ORIGIN}\n");
    assert!(document.contains(&live), "{document}");
    let after = document.replace(&live, &format!("- ~~{ORIGIN}~~\n"));
    crate::queue_consume::attach_stopped_row_responses(document, &after, "", "2026-12-19T03:18Z")
        .unwrap()
}

fn origin_guidance(document: &str) -> String {
    let at = document
        .match_indices("\n- ~~")
        .map(|(at, _)| at)
        .find(|&at| {
            document[at..]
                .lines()
                .nth(1)
                .is_some_and(|line| line.contains("follow-up: agent: After SDK #532 merges"))
        })
        .unwrap_or_else(|| panic!("struck origin row:\n{document}"));
    let rest = &document[at..];
    let lead = "**Guidance:** ";
    let start = rest.find(lead).unwrap_or_else(|| panic!("{rest}")) + lead.len();
    rest[start..].lines().next().unwrap().trim().to_string()
}

/// The live defect: the one action item became an update on the existing ask,
/// so no follow-up row of its own exists. The Guidance names that row and
/// says it was an update.
#[test]
fn an_action_item_consolidated_into_an_existing_ask_names_that_row() {
    let placed = session(&[UPDATE_ITEM]);
    assert!(
        placed.contains(
            "Update: [#q-e3d58f3f6468] follow-up: human (SDK reviewers): updates [#q-5c545b4905a6]"
        ),
        "report-complete consolidated the item into the ask:\n{placed}"
    );
    assert_eq!(
        placed.matches("follow-up: human (SDK reviewers)").count(),
        2,
        "no new row was added:\n{placed}"
    );

    let struck = strike(&placed);
    let guidance = origin_guidance(&struck);
    assert!(
        guidance.ends_with("Its action item moved to an update on existing row [#q-5c545b4905a6]."),
        "{guidance}\n{struck}"
    );
    assert!(
        !guidance.contains(FOLLOW_UP_MOVED_GUIDANCE_NOTE),
        "no follow-up rows were added, so the Guidance must not say so: {guidance}"
    );
    // The tree passes recognize the named note as generated guidance and
    // leave a converged tree alone.
    assert_eq!(
        crate::response_tree_sync::sync_response_trees(&struck)
            .map(|(document, _, _)| origin_guidance(&document))
            .unwrap_or_else(|| guidance.clone()),
        guidance
    );
}

/// An action item that became its own follow-up row is named by that row's
/// id, beside an item that updated an existing ask.
#[test]
fn own_follow_up_rows_and_updates_are_named_together() {
    let placed = session(&[UPDATE_ITEM, AGENT_ITEM]);
    let row = placed
        .lines()
        .find(|line| line.starts_with("- ") && line.contains("refresh the SDK #537 release notes"))
        .unwrap_or_else(|| panic!("follow-up row:\n{placed}"));
    let id = crate::followup_moved_state::row_own_generated_id(row)
        .unwrap_or_else(|| panic!("row id: {row}"));
    assert_eq!(id, AGENT_ROW_ID);

    let guidance = origin_guidance(&strike(&placed));
    assert!(
        guidance.ends_with(&format!(
            "Its action items moved to follow-up row [#{id}] and an update on existing row [#q-5c545b4905a6]."
        )),
        "{guidance}"
    );
}

/// A follow-up row deleted after the strike is no longer named: the next tree
/// pass says the action item lost its row, with the repair.
#[test]
fn a_deleted_follow_up_row_is_not_named_after_it_is_gone() {
    let placed = session(&[AGENT_ITEM]);
    let struck = strike(&placed);
    assert!(
        origin_guidance(&struck).ends_with(&format!(
            "Its action item moved to follow-up row [#{AGENT_ROW_ID}]."
        )),
        "{}",
        origin_guidance(&struck)
    );
    let row = struck
        .lines()
        .find(|line| line.contains("refresh the SDK #537 release notes") && line.starts_with("- "))
        .unwrap()
        .to_string();
    let deleted = struck.replace(&format!("{row}\n"), "");
    let (synced, _) = crate::response_tree_sync::reconcile_tree_scoped_guidance(&deleted)
        .expect("guidance re-rendered");
    let guidance = origin_guidance(&synced);
    assert!(
        guidance.ends_with(FOLLOW_UP_LOST_GUIDANCE_NOTE),
        "{guidance}\n{synced}"
    );
    assert!(
        crate::response_tree_sync::reconcile_tree_scoped_guidance(&synced).is_none(),
        "a second pass changes nothing"
    );
}

#[test]
fn moved_notes_parse_strictly() {
    for note in [
        FOLLOW_UP_MOVED_GUIDANCE_NOTE,
        FOLLOW_UP_LOST_GUIDANCE_NOTE,
        "Its action item moved to follow-up row [#q-0123456789ab].",
        "Its action items moved to follow-up rows [#q-a1], [#q-b2].",
        "Its action item moved to an update on existing row [#q-5c545b4905a6].",
        "Its action items moved to follow-up row [#q-a1] and an update on existing row [#q-b2] and 2 finished follow-up rows since deleted.",
        "Its action item moved to a finished follow-up row since deleted.",
    ] {
        assert!(is_moved_followup_note(note), "{note}");
        assert_eq!(
            strip_moved_followup_note(&format!("✅ Done. {note}")),
            Some("✅ Done."),
            "{note}"
        );
    }
    for note in [
        "Its action items moved to follow-up rows. Operator note.",
        "Its action item moved to follow-up row [#q-a1] (see below).",
        "Its action item moved to follow-up rows [#q-a1].",
        "Its action item moved to an update on existing row q-a1.",
    ] {
        assert!(!is_moved_followup_note(note), "{note}");
    }
}
