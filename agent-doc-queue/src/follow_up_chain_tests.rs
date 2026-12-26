use crate::document_queue::{parse, render, settle_inert_group_parents};

const OPEN: &str = "<!-- agent:run id=\"main\" subagents -->\n";
const CLOSE: &str = "<!-- /agent:run -->\n";
const RECONCILE: &str = "Reconcile the reported work, then complete the parent item.";
const OWNER: &str = "☑️ [#subagent:salientresp#1]";

fn session(body: &str) -> String {
    format!(
        "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n\n<!-- /agent:exchange -->\n\n{OPEN}{body}{CLOSE}"
    )
}

fn body(doc: &str) -> &str {
    let start = doc.find(OPEN).expect("queue open") + OPEN.len();
    let end = doc.find(CLOSE).expect("queue close");
    &doc[start..end]
}

/// One maintenance cycle: preflight's context settlement
/// (`#queueactionablecontext`), then queue sync's reported-row response
/// projection (`#reportedrowresponse`). Each cycle answers new rows with a
/// later timestamp, as the live document did.
fn cycle(doc: &str, n: usize) -> String {
    let entries = parse(body(doc)).unwrap();
    let settled = settle_inert_group_parents(&entries, &Default::default())
        .map(|settled| render(&settled))
        .unwrap_or_else(|| body(doc).to_string());
    let start = doc.find(OPEN).expect("queue open") + OPEN.len();
    let end = doc.find(CLOSE).expect("queue close");
    let doc = format!("{}{settled}{}", &doc[..start], &doc[end..]);
    let at = format!("2026-12-19T{:02}:00:00.000Z", n % 24);
    crate::queue_consume::attach_reported_row_responses(&doc, &at).unwrap()
}

fn reconcile_rows(doc: &str) -> Vec<&str> {
    body(doc)
        .lines()
        .filter(|line| line.contains(RECONCILE))
        .collect()
}

/// Run `cycles` cycles and assert the shape from cycle `from` on: exactly
/// one reconcile row per reported attempt in `owners`, each carrying its own
/// attempt, and a document that stops changing one cycle later.
fn assert_reconcile_rows(mut doc: String, owners: &[&str], from: usize, cycles: usize) -> String {
    let mut previous: Option<String> = None;
    for n in 0..cycles {
        doc = cycle(&doc, n);
        if n < from {
            continue;
        }
        let rows = reconcile_rows(&doc);
        assert_eq!(
            rows.len(),
            owners.len(),
            "cycle {n}: one reconcile row per reported attempt\n{}",
            body(&doc)
        );
        for owner in owners {
            assert_eq!(
                doc.matches(owner).count(),
                1,
                "cycle {n}: {owner} marks one row only\n{}",
                body(&doc)
            );
            assert!(
                rows.iter().any(|row| row
                    .trim_start()
                    .starts_with(&format!("- {owner} {RECONCILE}"))),
                "cycle {n}: {owner} stays on its reconcile row\n{}",
                body(&doc)
            );
        }
        if n > from {
            assert_eq!(
                previous.as_deref(),
                Some(doc.as_str()),
                "cycle {n}: the tree stops growing"
            );
        }
        previous = Some(doc.clone());
    }
    doc
}

fn assert_one_reconcile_row(doc: String, from: usize, cycles: usize) -> String {
    assert_reconcile_rows(doc, &[OWNER], from, cycles)
}

/// One unmarked copy left by an older binary, answered with the reported-gap
/// response, at `indent`.
fn gap_copy(indent: usize, effect: &str, response: &str) -> String {
    let pad = " ".repeat(indent);
    format!(
        "{pad}- {RECONCILE} ⟦effect:{effect}\n\
         {pad}  - **Response [#r-{response}]**\n\
         {pad}    - **Timestamp:** 2026-12-19T02:33:04.000Z\n\
         {pad}    - **Summary:** The worker reported. No hand-back is recorded in this document.\n\
         {pad}    - **State:** Complete.\n\
         {pad}    - **Guidance:** ✅ Done. 🔒 Keep: 1 open — `Reconcile the reported work, then complete the parent item`.\n"
    )
}

/// `#followupchain`: a reported row with a response settles its marker onto
/// one `Reconcile …` child. That child's own response used to make it an inert
/// parent, so every cycle minted a nested copy and moved `☑️` down onto it.
#[test]
fn a_reported_row_keeps_one_reconcile_row_across_cycles() {
    let doc = session(concat!(
        "- ☑️ [#subagent:salientresp#1] fix the response [#q-ec7db1a1e445]\n",
        "- 📥 do [#still-open]\n",
    ));
    let doc = assert_one_reconcile_row(doc, 1, 8);
    assert!(
        body(&doc).contains("- ### fix the response [#q-ec7db1a1e445]\n"),
        "the parent stays open while its reconcile row is live:\n{}",
        body(&doc)
    );
    assert_eq!(
        doc.matches("**Response [#r-").count(),
        2,
        "one response on the parent, one on the reconcile row:\n{}",
        body(&doc)
    );
}

/// The live `tasks/agent-doc/agent-doc-bugs.md` chain of 2026-12-19: four
/// unmarked copies (`⟦effect:1⟧`–`⟦effect:4⟧`), each answered with the
/// reported-gap response, and the marker on the newest copy `⟦effect:5⟧`.
/// It heals to the outermost copy, which takes the marker, keeps its id and
/// response, and keeps an operator note typed inside a nested copy.
#[test]
fn a_live_reconcile_chain_heals_to_its_outermost_row() {
    let mut chain = String::from(concat!(
        "- #sdk-dev-issue: answer each question [#q-ec7db1a1e445]\n",
        "  - **Response [#r-dd0ede4431d2]**\n",
        "    - **Summary:** This was a real agent-doc bug, and it is fixed.\n",
        "    - **State:** Complete.\n",
        "    - **Guidance:** 🔒 Keep: 1 open — [#sdk-dev-issue].\n",
    ));
    chain += &gap_copy(2, "1⟧ [#q-c785bcdff336]", "67c349abae6f");
    chain += &gap_copy(4, "2⟧ [#q-ba75cc3b3fee]", "818349c677f0");
    chain += &gap_copy(6, "3⟧ [#q-80cf95dc014a]", "5ac8e7b55090");
    chain += "        - keep this operator note\n";
    chain += &gap_copy(8, "4⟧ [#q-f2798d14f03c]", "b984d12a48d0");
    chain += &format!("          - {OWNER} {RECONCILE} ⟦effect:5⟧ [#q-f40cac8d464f]\n");
    chain += "- 📥 do [#still-open]\n";

    let doc = assert_one_reconcile_row(session(&chain), 0, 6);
    let tree = body(&doc);
    assert_eq!(
        reconcile_rows(&doc),
        vec![format!(
            "  - {OWNER} {RECONCILE} ⟦effect:1⟧ [#q-c785bcdff336]"
        )],
        "{tree}"
    );
    assert!(
        tree.contains("[#r-67c349abae6f]"),
        "the survivor keeps its response\n{tree}"
    );
    for gone in [
        "818349c677f0",
        "5ac8e7b55090",
        "b984d12a48d0",
        "q-f40cac8d464f",
    ] {
        assert!(!tree.contains(gone), "{gone} is debris\n{tree}");
    }
    assert!(
        tree.contains("\n    - keep this operator note\n"),
        "operator text survives, under the survivor\n{tree}"
    );
    assert_eq!(tree.matches("**Response [#r-").count(), 2, "{tree}");
    assert!(
        !tree.contains("~~"),
        "nothing in the open lineage is struck\n{tree}"
    );
}

/// The same sentence that an operator typed as a sibling, and a copy whose
/// subtree forks into two nested copies, are not a chain and are left alone.
#[test]
fn two_nested_copies_are_not_a_chain() {
    let tree = format!(
        "- parent\n  - {RECONCILE}\n    - ☑️ [#subagent:a#1] {RECONCILE}\n    - ☑️ [#subagent:b#1] {RECONCILE}\n"
    );
    let mut entries = parse(&tree).unwrap();
    let before = entries.clone();
    assert!(!crate::follow_up_chain::collapse_follow_up_chains(
        &mut entries
    ));
    assert_eq!(entries, before);
}

/// Two reported-but-unintegrated rows in one document (2026-12-19): the
/// salientresp chain reached `⟦effect:6⟧`, and the salient2 row grew its own
/// copy `⟦effect:7⟧` from the document-wide effect counter. Each heals or
/// stays at exactly one reconcile row carrying its own attempt.
#[test]
fn two_reported_rows_each_keep_one_reconcile_row() {
    const SECOND: &str = "☑️ [#subagent:salient2#1]";
    let mut doc = String::from(concat!(
        "- #sdk-dev-issue: answer each question [#q-ec7db1a1e445]\n",
        "  - **Response [#r-dd0ede4431d2]**\n",
        "    - **Summary:** Fixed in PR 536.\n",
        "    - **State:** Complete.\n",
    ));
    doc += &gap_copy(2, "1⟧ [#q-c785bcdff336]", "67c349abae6f");
    doc += &gap_copy(4, "2⟧ [#q-ba75cc3b3fee]", "818349c677f0");
    doc += &gap_copy(6, "3⟧ [#q-80cf95dc014a]", "5ac8e7b55090");
    doc += &gap_copy(8, "4⟧ [#q-f2798d14f03c]", "b984d12a48d0");
    doc += &gap_copy(10, "5⟧ [#q-f40cac8d464f]", "c0ffee000005");
    doc += &format!("            - {OWNER} {RECONCILE} ⟦effect:6⟧ [#q-a7fc49f26947]\n");
    doc += concat!(
        "- #sdk-dev-issue: the response tree is non-informative [#q-c9679877db5a]\n",
        "  - **Response [#r-5a11e2000001]**\n",
        "    - **Summary:** Fixed in PR 538.\n",
        "    - **State:** Complete.\n",
    );
    doc += &format!("  - {SECOND} {RECONCILE} ⟦effect:7⟧ [#q-0185dd21ad50]\n");
    doc += "- 📥 do [#still-open]\n";

    let doc = assert_reconcile_rows(session(&doc), &[OWNER, SECOND], 0, 8);
    let tree = body(&doc);
    assert_eq!(
        reconcile_rows(&doc),
        vec![
            format!("  - {OWNER} {RECONCILE} ⟦effect:1⟧ [#q-c785bcdff336]"),
            format!("  - {SECOND} {RECONCILE} ⟦effect:7⟧ [#q-0185dd21ad50]"),
        ],
        "{tree}"
    );
    assert!(!tree.contains("q-a7fc49f26947"), "{tree}");
    assert!(!tree.contains("~~"), "both lineages stay open\n{tree}");
}

/// `#reconcilerowverify`: a struck item closes its reconcile child, except
/// one that still holds a live operator note or its own running worker.
#[test]
fn reconcilerowverify_a_struck_item_closes_only_a_finished_child() {
    let close = |child: &str| {
        super::close_reconciled_children_in_document(&format!(
            "<!-- agent:queue -->\n- ~~do [#part]~~\n{child}- later\n<!-- /agent:queue -->\n"
        ))
    };
    let closed = close(&format!("  - ☑️ [#subagent:a#1] {RECONCILE}\n")).unwrap();
    assert!(
        closed.contains(&format!("  - ~~{RECONCILE}~~\n")),
        "{closed}"
    );
    assert!(closed.contains("- ### later\n"), "{closed}");

    assert_eq!(
        close(&format!(
            "  - ☑️ [#subagent:a#1] {RECONCILE}\n    - keep this open\n"
        )),
        None
    );
    assert_eq!(
        close(&format!("  - 🚧 [#subagent:b#1] {RECONCILE}\n")),
        None
    );
}

/// `#reconcilerowverify`: the bare sentence names one item only when exactly
/// one reported item has such a child; an owner picks among several.
#[test]
fn reconcilerowverify_folding_needs_one_unambiguous_item() {
    let one = format!("- ### part a\n  - ☑️ [#subagent:a#1] {RECONCILE}\n");
    let two = format!("{one}- ### part b\n  - ☑️ [#subagent:b#1] {RECONCILE}\n");
    let document = |rows: &str| format!("<!-- agent:queue -->\n{rows}<!-- /agent:queue -->\n");
    let fold = |rows: &str, expected: &str| {
        super::fold_reconciled_child(&document(rows), expected, None, &|_| true)
    };
    assert_eq!(fold(&one, RECONCILE).unwrap().item, "part a");
    assert_eq!(fold(&two, RECONCILE), None);
    assert_eq!(fold(&two, "unrelated"), None);
    let folded = fold(&two, &format!("[#subagent:b#1] {RECONCILE}")).unwrap();
    assert_eq!(folded.item, "part b");
    assert_eq!(
        folded.document,
        document(&format!(
            "{one}- ### ☑️ [#subagent:b#1] part b\n  - ~~{RECONCILE}~~\n"
        ))
    );
    assert_eq!(
        super::fold_reconciled_child(&document(&one), "part a", None, &|_| false),
        None,
        "an item with no reported attempt is not folded"
    );
}
