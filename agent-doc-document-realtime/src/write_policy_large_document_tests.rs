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
    let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
    let built = crdt_doc_materializations_on_this_thread() - before;

    assert_eq!(
        built, 0,
        "a frontmatter-aware rebase is text work; it built {built} whole-document TextCrdts"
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
    let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
    let built = crdt_doc_materializations_on_this_thread() - before;

    assert_eq!(
        built, 0,
        "a per-component rebase is text work; it built {built} whole-document TextCrdts"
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
