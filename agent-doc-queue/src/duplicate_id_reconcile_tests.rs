use super::*;

fn queue(rows: &str) -> String {
    format!("<!-- agent:run id=\"prs\" subagents keep -->\n{rows}<!-- /agent:run -->\n")
}

fn ids_of(content: &str) -> Vec<String> {
    executable_queue_nodes(content)
        .iter()
        .filter_map(node_id)
        .collect()
}

/// The live shape: a top-level operator-verify approval row owns the id, and
/// the published `#address` row under the pull request quotes it as the row
/// it waits on. The parser read the quoted id as that row's own id.
const LIVE_APPROVAL_ROW: &str = "- ### [#address] follow-up: human (reviewer other than the pusher): re-review and approve https://example.test/pull/459 at c17edfc0, then merge into main after required CI passes. [operator-verify] [#q-e19ee564c8fc]\n";
const LIVE_ADDRESS_ROW: &str = "  - 🙋 #address |> #adversarial | #push [operator-verify] (fix published at c17edfc0; awaiting independent re-review [#q-e19ee564c8fc])\n";

fn live_document() -> String {
    queue(&format!(
        "{LIVE_APPROVAL_ROW}  > **Duplicate #q-e19ee564c8fc · 1 of 2:** no claim is held; claim fencing admits only one occurrence. ▫️\n\
         - ### https://example.test/pull/459\n\
         \x20 - %% fix(ci): count linked module files as API inputs %%\n\
         {LIVE_ADDRESS_ROW}\
         \x20   > **Duplicate #q-e19ee564c8fc · 2 of 2:** no claim is held; claim fencing admits only one occurrence. ▫️\n"
    ))
}

#[test]
fn live_shape_gives_the_quoting_row_its_own_id_and_keeps_the_reference() {
    let content = live_document();
    assert_eq!(
        ids_of(&content)
            .iter()
            .filter(|id| *id == "q-e19ee564c8fc")
            .count(),
        2,
        "fixture reproduces the shared id"
    );

    let result = reconcile(&content, "doc", &[]);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    let [DuplicateIdRepair::Reminted { old_id, new_id, .. }] = result.repairs.as_slice() else {
        panic!("one remint expected: {:?}", result.repairs);
    };
    assert_eq!(old_id, "q-e19ee564c8fc");
    assert!(new_id.starts_with("q-") && new_id != old_id);

    // The approval row keeps the id and its bytes.
    assert!(
        result.content.contains(LIVE_APPROVAL_ROW),
        "{}",
        result.content
    );
    // The quoting row keeps its reference and gets its own trailing id.
    assert!(
        result.content.contains(&format!(
            "awaiting independent re-review [#q-e19ee564c8fc]) [#{new_id}]\n"
        )),
        "{}",
        result.content
    );
    let ids = ids_of(&result.content);
    assert_eq!(ids.iter().filter(|id| *id == "q-e19ee564c8fc").count(), 1);
    assert_eq!(ids.iter().filter(|id| *id == new_id).count(), 1);

    // Prompt identity no longer projects a duplicate diagnostic.
    let projected = crate::prompt_identity::project(&result.content, "doc");
    assert!(
        !projected.content.contains("**Duplicate #"),
        "{}",
        projected.content
    );
    assert!(
        projected
            .relations
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != "queue_prompt_identity_duplicate"),
        "{:?}",
        projected.relations.diagnostics
    );

    // A second pass is a fixed point.
    let again = reconcile(&projected.content, "doc", &[]);
    assert!(again.repairs.is_empty(), "{:?}", again.repairs);
    assert_eq!(again.content, projected.content);
}

#[test]
fn same_work_collapses_to_the_copy_with_lifecycle_state() {
    let content = queue(concat!(
        "- ### review the docs PR [#q-aaaaaaaaaaaa]\n",
        "- 🙋 review the docs PR [#q-aaaaaaaaaaaa]\n",
        "- [#q-aaaaaaaaaaaa] follow-up: operator: merge it. [operator-verify] [#q-bbbbbbbbbbbb]\n",
    ));
    let result = reconcile(&content, "doc", &[]);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    assert!(
        matches!(result.repairs.as_slice(), [DuplicateIdRepair::Collapsed { id, .. }] if id == "q-aaaaaaaaaaaa"),
        "{:?}",
        result.repairs
    );
    assert_eq!(
        result.content,
        queue(concat!(
            "- 🙋 review the docs PR [#q-aaaaaaaaaaaa]\n",
            "- [#q-aaaaaaaaaaaa] follow-up: operator: merge it. [operator-verify] [#q-bbbbbbbbbbbb]\n",
        )),
        "the lifecycle copy stays and the follow-up still names its id"
    );
}

#[test]
fn same_work_collapses_to_the_claimed_copy() {
    let content = queue(concat!(
        "- do the release cut [#q-cccccccccccc]\n",
        "- 🚧 [#subagent:cut#2] do the release cut [#q-cccccccccccc]\n",
    ));
    let held = [HeldClaimEvidence {
        item_text: "do the release cut [#q-cccccccccccc]".to_string(),
        owner: "subagent:cut".to_string(),
        generation: 2,
    }];
    let result = reconcile(&content, "doc", &held);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    assert_eq!(
        result.content,
        queue("- 🚧 [#subagent:cut#2] do the release cut [#q-cccccccccccc]\n")
    );
}

#[test]
fn different_work_reminting_follows_the_live_claim() {
    let content = queue(concat!(
        "- first piece of work [#q-dddddddddddd]\n",
        "- 🚧 [#subagent:w#1] second piece of work [#q-dddddddddddd]\n",
    ));
    let held = [HeldClaimEvidence {
        item_text: "second piece of work [#q-dddddddddddd]".to_string(),
        owner: "subagent:w".to_string(),
        generation: 1,
    }];
    let result = reconcile(&content, "doc", &held);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    let [DuplicateIdRepair::Reminted { new_id, .. }] = result.repairs.as_slice() else {
        panic!("{:?}", result.repairs);
    };
    assert_eq!(
        result.content,
        queue(&format!(
            "- first piece of work [#{new_id}]\n- 🚧 [#subagent:w#1] second piece of work [#q-dddddddddddd]\n"
        )),
        "the claimed copy keeps the id; the trailing annotation of the other is replaced"
    );
}

#[test]
fn different_work_without_a_claim_reminting_the_later_copy() {
    let content = queue(concat!(
        "- first piece of work [#q-eeeeeeeeeeee]\n",
        "- second piece of work [#q-eeeeeeeeeeee]\n",
    ));
    let result = reconcile(&content, "doc", &[]);
    let [DuplicateIdRepair::Reminted { new_id, .. }] = result.repairs.as_slice() else {
        panic!("{:?}", result.repairs);
    };
    assert_eq!(
        result.content,
        queue(&format!(
            "- first piece of work [#q-eeeeeeeeeeee]\n- second piece of work [#{new_id}]\n"
        ))
    );
    assert_eq!(
        reconcile(&result.content, "doc", &[]).content,
        result.content
    );
}

#[test]
fn copies_held_by_different_claims_are_left_for_the_operator() {
    let content = queue(concat!(
        "- 🚧 [#subagent:a#1] first piece of work [#q-ffffffffffff]\n",
        "- 🚧 [#subagent:b#1] second piece of work [#q-ffffffffffff]\n",
    ));
    let result = reconcile(&content, "doc", &[]);
    assert!(result.repairs.is_empty());
    assert_eq!(result.content, content);
    assert_eq!(result.unresolved.len(), 1, "{:?}", result.unresolved);
    assert_eq!(result.unresolved[0].id, "q-ffffffffffff");
}

#[test]
fn a_live_claim_that_matches_no_copy_is_left_for_the_operator() {
    let content = queue(concat!(
        "- first piece of work [#q-111111111111]\n",
        "- second piece of work [#q-111111111111]\n",
    ));
    let held = [HeldClaimEvidence {
        item_text: "reworded piece of work [#q-111111111111]".to_string(),
        owner: "subagent:w".to_string(),
        generation: 1,
    }];
    let result = reconcile(&content, "doc", &held);
    assert!(result.repairs.is_empty());
    assert_eq!(result.content, content);
    assert_eq!(result.unresolved.len(), 1);
}

#[test]
fn a_live_claim_not_yet_projected_waits_for_projection() {
    let content = queue(concat!(
        "- the same work [#q-222222222222]\n",
        "- the same work [#q-222222222222]\n",
    ));
    let held = [HeldClaimEvidence {
        item_text: "the same work [#q-222222222222]".to_string(),
        owner: "subagent:w".to_string(),
        generation: 1,
    }];
    let result = reconcile(&content, "doc", &held);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);
    assert_eq!(result.content, content);
    assert_eq!(result.unresolved.len(), 1);
}

#[test]
fn an_authored_id_naming_different_work_is_never_renamed() {
    let content = queue(concat!(
        "- do [#build] first authored occurrence\n",
        "- do [#build] second authored occurrence\n",
    ));
    let result = reconcile(&content, "doc", &[]);
    assert!(result.repairs.is_empty());
    assert_eq!(result.content, content);
    assert_eq!(result.unresolved.len(), 1);
    assert_eq!(result.unresolved[0].id, "build");
}

#[test]
fn identical_authored_directives_are_the_operator_s_repeat_and_stay() {
    let content = queue("- 🚧 [#subagent:a#1] do [#build]\n- do [#build]\n");
    let result = reconcile(&content, "doc", &[]);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);
    assert_eq!(result.content, content);
}

#[test]
fn the_same_tracked_item_mirrored_in_two_queues_is_not_touched() {
    let content = format!(
        "{}{}",
        queue("- do [#layout]\n"),
        "<!-- agent:loop id=issues interval=1h -->\n- do [#layout]\n<!-- /agent:loop -->\n"
    );
    let result = reconcile(&content, "doc", &[]);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);
    assert_eq!(result.content, content);
}

#[test]
fn a_copy_with_nested_operator_content_is_reminted_not_removed() {
    let content = queue(concat!(
        "- the same work [#q-333333333333]\n",
        "- the same work [#q-333333333333]\n",
        "  %% operator note under the second copy %%\n",
    ));
    let result = reconcile(&content, "doc", &[]);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    let [DuplicateIdRepair::Reminted { new_id, .. }] = result.repairs.as_slice() else {
        panic!("{:?}", result.repairs);
    };
    assert!(
        result
            .content
            .contains(&format!("- the same work [#{new_id}]\n  %% operator note")),
        "{}",
        result.content
    );
}

#[test]
fn no_shared_id_leaves_the_cut_byte_for_byte() {
    let content = queue("- one [#q-444444444444]\n- two [#q-555555555555]\n");
    let result = reconcile(&content, "doc", &[]);
    assert_eq!(result.content, content);
    assert!(result.repairs.is_empty() && result.unresolved.is_empty());
}

#[test]
fn removing_a_parent_s_only_child_is_never_done() {
    let content = queue(concat!(
        "- release checklist\n",
        "  - the same work [#q-666666666666]\n",
        "- release checklist\n",
        "  - the same work [#q-666666666666]\n",
    ));
    let result = reconcile(&content, "doc", &[]);
    assert!(
        result
            .repairs
            .iter()
            .all(|repair| !matches!(repair, DuplicateIdRepair::Collapsed { .. })),
        "{:?}",
        result.repairs
    );
    assert_eq!(
        result
            .content
            .matches("- release checklist\n  - the same work [#q-")
            .count(),
        2,
        "{}",
        result.content
    );
}

#[test]
fn the_same_free_text_mirrored_in_two_queues_keeps_its_one_identity() {
    let content = format!(
        "{}{}",
        queue("- onboard new users [#q-777777777777]\n"),
        "<!-- agent:loop id=issues interval=1h -->\n- onboard new users [#q-777777777777]\n<!-- /agent:loop -->\n"
    );
    let result = reconcile(&content, "doc", &[]);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);
    assert_eq!(result.content, content);
    assert_eq!(result.unresolved.len(), 1, "{:?}", result.unresolved);
}

// -------- A written row that ends in another live row's id --------

const OWNER_ROW: &str = "- fix the alpha parser [#q-5d62ae9c26ec]\n";

#[test]
fn borrowed_trailing_id_is_reminted_and_kept_as_a_reference() {
    let before = queue(OWNER_ROW);
    let after = queue(&format!(
        "{OWNER_ROW}- port the beta fix [#q-5d62ae9c26ec]\n"
    ));
    let result = remint_borrowed_ids(&before, &after, "doc", &[]);
    assert!(result.unresolved.is_empty(), "{:?}", result.unresolved);
    let [
        DuplicateIdRepair::Reminted {
            old_id,
            new_id,
            source_text,
            target_text,
        },
    ] = result.repairs.as_slice()
    else {
        panic!("one remint expected: {:?}", result.repairs);
    };
    assert_eq!(old_id, "q-5d62ae9c26ec");
    assert_ne!(new_id, old_id);
    assert_eq!(source_text, "port the beta fix [#q-5d62ae9c26ec]");
    assert_eq!(
        target_text,
        &format!("port the beta fix [#q-5d62ae9c26ec] [#{new_id}]")
    );
    // The owner keeps its bytes; the new row keeps the cited id as text.
    assert!(result.content.contains(OWNER_ROW), "{}", result.content);
    assert!(
        result.content.contains(&format!("- {target_text}\n")),
        "{}",
        result.content
    );
    let ids = ids_of(&result.content);
    assert_eq!(ids.iter().filter(|id| *id == "q-5d62ae9c26ec").count(), 1);
    assert_eq!(ids.iter().filter(|id| *id == new_id).count(), 1);
    // Idempotent: the successor has nothing left to repair.
    let again = remint_borrowed_ids(&before, &result.content, "doc", &[]);
    assert!(again.repairs.is_empty(), "{:?}", again.repairs);
}

#[test]
fn borrowed_prose_reference_gets_its_own_trailing_id() {
    let before = queue(OWNER_ROW);
    let after = queue(&format!(
        "{OWNER_ROW}- follow-up on [#q-5d62ae9c26ec] once CI is green\n"
    ));
    let result = remint_borrowed_ids(&before, &after, "doc", &[]);
    let [DuplicateIdRepair::Reminted { new_id, .. }] = result.repairs.as_slice() else {
        panic!("one remint expected: {:?}", result.repairs);
    };
    assert!(
        result.content.contains(&format!(
            "- follow-up on [#q-5d62ae9c26ec] once CI is green [#{new_id}]\n"
        )),
        "{}",
        result.content
    );
}

#[test]
fn rewriting_the_owner_keeps_its_id_and_untouched_rows_stay() {
    // The owner's own text changed: nothing else holds the id, so it stays.
    let before = queue(OWNER_ROW);
    let after = queue("- fix the alpha parser and lexer [#q-5d62ae9c26ec]\n");
    let result = remint_borrowed_ids(&before, &after, "doc", &[]);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);
    assert_eq!(result.content, after);

    // Pre-existing duplicates are preflight's to reconcile, never a write's.
    let shared = queue(&format!("{OWNER_ROW}- other work [#q-5d62ae9c26ec]\n"));
    let result = remint_borrowed_ids(&shared, &shared, "doc", &[]);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);

    // An authored id is the operator's link to tracked work; never reminted.
    let authored = queue("- do [#alpha]\n");
    let with_repeat = queue("- do [#alpha]\n- do [#alpha] again\n");
    let result = remint_borrowed_ids(&authored, &with_repeat, "doc", &[]);
    assert!(result.repairs.is_empty(), "{:?}", result.repairs);
}

#[test]
fn edited_row_gets_back_its_released_own_id() {
    let before = queue(&format!(
        "{OWNER_ROW}- port the beta fix [#q-0000000beta0]\n"
    ));
    let after = queue(&format!(
        "{OWNER_ROW}- port the beta fix [#q-5d62ae9c26ec]\n"
    ));
    let result = remint_borrowed_ids(&before, &after, "doc", &["q-0000000beta0".to_string()]);
    let [DuplicateIdRepair::Reminted { new_id, .. }] = result.repairs.as_slice() else {
        panic!("one remint expected: {:?}", result.repairs);
    };
    assert_eq!(new_id, "q-0000000beta0");
    assert!(
        result
            .content
            .contains("- port the beta fix [#q-5d62ae9c26ec] [#q-0000000beta0]\n"),
        "{}",
        result.content
    );
}
