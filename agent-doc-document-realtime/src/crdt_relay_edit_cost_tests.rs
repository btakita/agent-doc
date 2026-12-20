//! Per-edit cost ceilings on a large session document.
//!
//! An editor keystroke reaches the controller hub as a durable document-op
//! delta, then a visible-projection receipt and a history-size check. On a
//! 640k-character document each of these used to do whole-document CRDT work:
//! a graph fork plus full projection to preview the delta (most of a second)
//! and a full-state encode for the size check (about 130 ms). These tests
//! count that work instead of timing it, so they fail on a loaded machine only
//! when the work itself comes back.

use super::*;
use agent_doc_merge::crdt_sync::{
    ReplicaState, encode_state_misses_on_this_thread as encodes,
    preview_graph_forks_on_this_thread as forks,
    text_projection_misses_on_this_thread as projections,
};

/// A generated session document of at least `target_chars` characters with a
/// leading exchange and a trailing queue, the shape of a long-lived session.
pub(crate) fn large_session_document(target_chars: usize) -> String {
    let mut text = String::from("---\nagent_doc_session: sample\n---\n\n<!-- agent:exchange -->\n");
    let mut line = 0usize;
    while text.len() < target_chars {
        text.push_str(&format!(
            "Line {line}: sample operator notes that keep the generated document realistic.\n"
        ));
        line += 1;
    }
    text.push_str(
        "<!-- /agent:exchange -->\n<!-- agent:queue -->\n- [ ] sample item\n<!-- /agent:queue -->\n",
    );
    text
}

#[test]
fn a_small_document_op_on_a_large_document_does_no_whole_document_crdt_work() {
    let text = large_session_document(640_000);
    let mut hub = RelayHub::from_text(1, &text);
    hub.register(2).unwrap();
    let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
    let lineage = hub.lineage().to_string();
    let middle = u32::try_from(text.chars().count() / 2).unwrap();
    let edit = |round: u32| {
        let frontier = editor.state_vector();
        editor.apply_local_edit(middle + round * 7, 0, &"x".repeat(144));
        editor.diff(&frontier).unwrap()
    };
    // Warm-up: the first delta may build the canonical's visible order once.
    let warm = edit(0);
    hub.apply_document_op_delta_in_lineage(Some(&lineage), &warm)
        .unwrap();
    let _ = hub.compact_oversized_history().unwrap();

    let (forks_before, projections_before, encodes_before) = (forks(), projections(), encodes());
    for round in 1..=8 {
        let delta = edit(round);
        let outcome = hub
            .apply_document_op_delta_in_lineage(Some(&lineage), &delta)
            .unwrap();
        assert_eq!(outcome, DocumentOpDeltaOutcome::Applied { changed: true });
        // The readers a controller runs after the same keystroke: the editor's
        // visible-projection receipt and the automatic history-size check.
        let _ = hub.observe_delivery_projection(2, &content_hash(&editor.text()));
        assert!(hub.compact_oversized_history().unwrap().is_none());
    }
    assert_eq!(
        forks() - forks_before,
        0,
        "no graph fork to preview a small delta"
    );
    assert_eq!(
        projections() - projections_before,
        0,
        "no whole-graph text projection per small delta"
    );
    assert_eq!(
        encodes() - encodes_before,
        0,
        "no full-state encode per small delta"
    );
    assert_eq!(hub.canonical_text(), editor.text());
}

/// The cheap size check still compacts a history as soon as it crosses the
/// budget: the estimate only answers "under budget" while it is far below it,
/// and is measured exactly near the limit.
///
/// Every round is checked against the exact encoded size, measured without
/// touching the encode cache or size sample the estimate reads. A full encode
/// lists the graph in hash-map order, so its zstd size is not a smooth
/// function of the history: one 40-character rewrite has grown it by more
/// than 3 KB (2.3% of this budget) and others shrink it, differently on every
/// run. A fixed overshoot tolerance therefore failed about one run in fifty
/// ("compaction ran late: 133010 bytes against a 130911-byte budget") while
/// the check had compacted at the first round over the budget.
#[test]
fn the_estimated_history_size_check_compacts_as_soon_as_the_budget_is_crossed() {
    let text = large_session_document(20_000);
    let mut hub = RelayHub::from_text(1, &text);
    hub.register(2).unwrap();
    let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
    let lineage = hub.lineage().to_string();
    let limit = hub.canonical_encoded_state().len() * 3 / 2;
    // `diff` against an empty frontier encodes the same op list as
    // `encode_state`, but leaves its cache and size sample alone.
    let everything = ReplicaState::new(99).state_vector();
    let mut compacted = None;
    let mut rounds = 0u32;
    // Rounds that end far below the budget, and the full encodes they cost.
    let (mut far_rounds, mut far_encodes) = (0u64, 0u64);
    // Rewrite one span until the tombstoned history exceeds the budget; every
    // round is projected to the only member, so compaction can settle at once.
    while compacted.is_none() && rounds < 20_000 {
        let frontier = editor.state_vector();
        editor.apply_local_edit(200, 40, &format!("rewrite {rounds:032}"));
        let delta = editor.diff(&frontier).unwrap();
        hub.apply_document_op_delta_in_lineage(Some(&lineage), &delta)
            .unwrap();
        let _ = hub.observe_delivery_projection(2, &content_hash(&editor.text()));
        let exact_bytes = hub.canonical.diff(&everything).unwrap().len();
        let encodes_before = encodes();
        compacted = hub.compact_oversized_history_with_limit(limit).unwrap();
        if exact_bytes < limit * 3 / 4 {
            far_rounds += 1;
            far_encodes += encodes() - encodes_before;
        }
        match &compacted {
            None => assert!(
                exact_bytes <= limit,
                "compaction ran late: round {rounds} left {exact_bytes} bytes against a \
                 {limit}-byte budget"
            ),
            Some(compaction) => assert_eq!(
                compaction.before_bytes, exact_bytes,
                "the check compacted on the exact encoded size"
            ),
        }
        rounds += 1;
    }
    let compaction = compacted.expect("an oversized history must still be compacted");
    assert!(compaction.before_bytes > limit);
    assert!(compaction.after_bytes < compaction.before_bytes);
    // The size sample is re-measured once the graph grows by 1/32 (about
    // every eighth round here); every other far-below round is the estimate.
    assert!(
        far_rounds >= 8 && far_encodes * 4 <= far_rounds,
        "the estimate answers far below the budget without an encode \
         ({far_encodes} encodes in {far_rounds} far-below rounds)"
    );
}
