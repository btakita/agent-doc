use super::*;

const GATE: &str = "  - 🙋 [#q-8679cad2476f] follow-up: operator: Consider lowering `vm.swappiness` from 150. [operator-verify] [#q-ce77e58c72c4]\n";

fn doc(gate: &str, answer_row: &str, backlog: &str) -> String {
    format!(
        concat!(
            "<!-- agent:run id=\"main\" subagents priority go -->\n",
            "- ### Plan how to speed up iteration. [#q-da4cecac6814]\n",
            "{gate}",
            "{answer_row}",
            "<!-- /agent:run -->\n\n",
            "<!-- agent:backlog priority queue=\"main\" -->\n",
            "{backlog}",
            "<!-- /agent:backlog -->\n",
        ),
        gate = gate,
        answer_row = answer_row,
        backlog = backlog,
    )
}

const COINED_ITEM: &str = "- [ ] [#approved] approved\n- [ ] [#other] Some other tracked work.\n";

/// `#replyasbacklog` (agent-doc-bugs.md, 2026-12-20): admission's coined pair
/// folds back onto the gate. The operator's word returns to the row, the
/// coined item goes, and the other item stays.
#[test]
fn a_coined_answer_under_a_generated_id_gate_folds_back() {
    let content = doc(GATE, "    - 📥 do [#approved]\n", COINED_ITEM);
    let fold = fold_coined_gate_answers(&content)
        .unwrap()
        .expect("the coined pair folds");
    assert_eq!(
        fold.folded,
        vec![FoldedCoinedAnswer {
            id: "approved".to_string(),
            gate_id: "q-ce77e58c72c4".to_string(),
            answer: "approved".to_string(),
        }]
    );
    assert!(
        fold.content.contains(&format!("{GATE}    - approved\n")),
        "{}",
        fold.content
    );
    assert!(!fold.content.contains("[#approved]"), "{}", fold.content);
    assert!(
        fold.content
            .contains("- [ ] [#other] Some other tracked work.\n")
    );
    assert_eq!(fold_coined_gate_answers(&fold.content).unwrap(), None);
}

/// Anything the proof cannot pin to one admission stays as it is.
#[test]
fn an_unprovable_pair_is_left_alone() {
    let cases = [
        // The row carries a live claim.
        (
            GATE,
            "    - 🟡 [#subagent:x#1] do [#approved]\n",
            COINED_ITEM,
        ),
        // Another row names the id.
        (
            GATE,
            "    - 📥 do [#approved]\n  - re [#approved] note\n",
            COINED_ITEM,
        ),
        // The item has grown text of its own.
        (
            GATE,
            "    - 📥 do [#approved]\n",
            "- [ ] [#approved] approved (stays open: needs sudo)\n",
        ),
        // The id is authored, not derived from the text.
        (
            GATE,
            "    - 📥 do [#memtune]\n",
            "- [ ] [#memtune] approved\n",
        ),
        // The parent is ordinary work, not an operator gate.
        (
            "  - Tune the memory settings. [#q-ce77e58c72c4]\n",
            "    - 📥 do [#approved]\n",
            COINED_ITEM,
        ),
        // The gate carries no generated id.
        (
            "  - 🙋 Consider lowering `vm.swappiness`. [operator-verify]\n",
            "    - 📥 do [#approved]\n",
            COINED_ITEM,
        ),
    ];
    for (gate, row, backlog) in cases {
        let content = doc(gate, row, backlog);
        assert_eq!(
            fold_coined_gate_answers(&content).unwrap(),
            None,
            "{row:?} under {gate:?} with {backlog:?}"
        );
    }
}
