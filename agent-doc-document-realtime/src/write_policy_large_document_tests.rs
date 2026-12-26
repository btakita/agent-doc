//! `#idedeferredspin`: rebasing a retained agent write over a large editor cut is
//! text work. It must not materialize a character-level `TextCrdt` just to carry
//! a merge base or a result as encoded state.
//!
//! Live shape (2026-12-04 23:50Z, JetBrains): the post-register deferred-write
//! replay for the 990 KB `sdk-dev.md` replayed five retained intents. Each rebase
//! built a `TextCrdt` from the whole document five times (the base state, two
//! decodes back to text, the discarded result state), about one second each in
//! a release build. One replay held the document's replica lane at 100% of a core
//! for about 90 s.
use super::*;
use agent_doc_merge::crdt::crdt_doc_materializations_on_this_thread;
use agent_doc_merge::lossless_tree::whole_document_tree_builds_on_this_thread;

/// About 1 MB of committed exchange history.
fn large_history() -> String {
    let mut history = String::new();
    let mut topic = 0usize;
    while history.len() < 1_000_000 {
        topic += 1;
        history.push_str(&format!(
            "### Re: topic {topic} — gpt-5\n\nCommitted response {topic}: the work landed and the checks passed.\n- detail {topic} for the record\n\n",
        ));
    }
    history
}

fn large_doc(frontmatter: &str, run: &str) -> String {
    format!(
        "---\n{frontmatter}---\n\n<!-- agent:exchange patch=append -->\n{}<!-- /agent:exchange -->\n\n<!-- agent:run -->\n{run}<!-- /agent:run -->\n",
        large_history(),
    )
}

#[test]
fn a_managed_frontmatter_rebase_over_a_one_megabyte_cut_builds_no_text_crdt() {
    let base = large_doc(
        "agent_doc_session: s1\nresume:\n  claude: old-conversation\nqueue: go\n",
        "- first row\n",
    );
    assert!(base.len() >= 1_000_000, "{}", base.len());
    let target = base.replace("claude: old-conversation", "claude: new-conversation");
    let cut = base.replace("- first row\n", "- first row\n- the operator is typing\n");

    let before = crdt_doc_materializations_on_this_thread();
    let trees_before = whole_document_tree_builds_on_this_thread();
    let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
    let built = crdt_doc_materializations_on_this_thread() - before;
    let trees = whole_document_tree_builds_on_this_thread() - trees_before;

    assert_eq!(
        built, 0,
        "a frontmatter-aware rebase is text work; it built {built} whole-document TextCrdts"
    );
    // `#q-880291a73792`: a tree's leaves are `TextCrdt`s the first count misses.
    assert_eq!(
        trees, 0,
        "a rebase reads component text; it built {trees} whole-document trees"
    );
    assert_eq!(
        rebased,
        cut.replace("claude: old-conversation", "claude: new-conversation"),
        "the agent's managed key and the operator's typing both survive",
    );
}

#[test]
fn a_component_rebase_over_a_one_megabyte_cut_builds_no_text_crdt() {
    let frontmatter = "agent_doc_session: s1\nqueue: go\n";
    let base = large_doc(frontmatter, "- first row\n");
    let target = large_doc(frontmatter, "- first row\n- agent row\n");
    let cut = base.replace(
        "<!-- /agent:exchange -->",
        "❯ The operator types a new prompt.\n<!-- /agent:exchange -->",
    );

    let before = crdt_doc_materializations_on_this_thread();
    let trees_before = whole_document_tree_builds_on_this_thread();
    let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
    let built = crdt_doc_materializations_on_this_thread() - before;
    let trees = whole_document_tree_builds_on_this_thread() - trees_before;

    assert_eq!(
        built, 0,
        "a per-component rebase is text work; it built {built} whole-document TextCrdts"
    );
    // `#q-880291a73792`: a tree's leaves are `TextCrdt`s the first count misses.
    assert_eq!(
        trees, 0,
        "a rebase reads component text; it built {trees} whole-document trees"
    );
    assert!(
        rebased.contains("- first row\n- agent row\n"),
        "the agent's row is kept"
    );
    assert!(
        rebased.contains("❯ The operator types a new prompt.\n"),
        "the operator's prompt is kept"
    );
    assert_eq!(rebased.len(), cut.len() + "- agent row\n".len());
}

fn queue_doc(rows: &str) -> String {
    format!("<!-- agent:queue -->\n{rows}<!-- /agent:queue -->\n")
}

/// Each row's first characters differ, so the identity bucket holds that one
/// row. A component-wide line scan would compare every row with every other.
fn wide_queue(mut row: impl FnMut(usize) -> String) -> String {
    let mut rows = String::new();
    for index in 0..2_000 {
        rows.push_str(&row(index));
        rows.push('\n');
    }
    queue_doc(&rows)
}

#[test]
fn a_wide_queue_typing_snapshot_uses_row_identity() {
    let base = wide_queue(|index| format!("- q{index:04}zzzz baseline item"));
    let target = wide_queue(|index| format!("- q{index:04}zzzz baseline txet item continued"));
    let cut =
        wide_queue(|index| format!("- q{index:04}zzzz baseline text item continued and more"));

    let started = std::time::Instant::now();
    let neutralized = neutralize_stale_operator_typing_snapshots(&base, &target, &cut);
    let elapsed = started.elapsed();

    assert!(
        elapsed.as_secs() < 2,
        "row-identity typing check took {elapsed:?} on a 2000-row queue"
    );
    assert!(
        neutralized.is_some(),
        "each target row is a revised cut of that same operator row"
    );
}

#[test]
fn a_wide_queue_stale_row_copy_uses_row_identity() {
    let base = wide_queue(|index| format!("- q{index:04}zzzz baseline"));
    let older = wide_queue(|index| format!("- q{index:04}zzzz baseline so far"));
    let newer = wide_queue(|index| format!("- q{index:04}zzzz baseline so far and done"));

    let started = std::time::Instant::now();
    let neutralized = neutralize_stale_queue_row_copies(&base, &older, &newer);
    let elapsed = started.elapsed();

    assert!(
        elapsed.as_secs() < 2,
        "row-identity stale-copy check took {elapsed:?} on a 2000-row queue"
    );
    let neutralized = neutralized.expect("each older row is a prefix of that same newer row");
    assert_eq!(neutralized.reverted, 2_000);
}

#[test]
fn a_multikilobyte_row_rewrite_is_not_a_character_diff() {
    let older = format!("- status {}", "x".repeat(4_000));
    let newer = format!("- status {}", "y".repeat(4_000));
    let started = std::time::Instant::now();
    let revised = super::revised_typing_cut(&older, &newer, 0);
    let elapsed = started.elapsed();
    assert!(
        !revised,
        "a multi-kilobyte row rewrite is a replacement, not a keystroke cut"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "row replacement check took {elapsed:?}"
    );
}
