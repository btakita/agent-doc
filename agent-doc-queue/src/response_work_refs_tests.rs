//! Tests for [`super`] (`#selfcontainedresponse`).

use super::*;

#[test]
fn lifts_pull_request_branch_and_commits_from_what_changed() {
    let what_changed = "- Branch: `fix/sample-change`\n\
                        - Commits: `1a2b3c4d5e`, `9f8e7d6c5b`\n\
                        - Opened https://github.com/example/project/pull/42.\n";
    let value = work_value(&[what_changed], "").expect("references");
    assert_eq!(
        value,
        "https://github.com/example/project/pull/42, branch `fix/sample-change`, \
         commit `1a2b3c4d5e`, commit `9f8e7d6c5b`"
    );
}

#[test]
fn normalizes_a_comment_link_to_its_pull_request_and_labels_head_and_base() {
    let what_changed = "- Base `3f58af95973dcbf06ac459d2c5c38899033a64e0`\n\
                        - Published head `038f590323b7c55c07e20a51452c6b6d9ac2b977`\n\
                        - Reviewed tree `60179c92fc1339d23c47311c36262016e45dabbb`\n\
                        Updated the [evidence](https://github.com/example/project/pull/7#issuecomment-123).";
    let verification = "- [CI](https://github.com/example/project/actions/runs/5043) passed.";
    let value = work_value(&[what_changed, verification], "").expect("references");
    assert_eq!(
        value,
        "https://github.com/example/project/pull/7, \
         head `038f590323b7c55c07e20a51452c6b6d9ac2b977`, \
         base `3f58af95973dcbf06ac459d2c5c38899033a64e0`",
        "a CI run is evidence and a tree is not a commit"
    );
}

#[test]
fn skips_what_the_row_already_shows() {
    let summary = "Opened [PR #42](https://github.com/example/project/pull/42) at `1a2b3c4`.";
    let what_changed = "- https://github.com/example/project/pull/42\n\
                        - head `1a2b3c4d5e6f` on branch `fix/x`";
    assert_eq!(
        work_value(&[what_changed], summary).as_deref(),
        Some("branch `fix/x`")
    );
    assert_eq!(work_value(&["nothing to cite here"], ""), None);
}

#[test]
fn ignores_ids_paths_dates_and_prose_branches() {
    let text = "Answered under [#r-8e72a8fcc5a9] for [#q-2694a889830b] on 20261218. \
                The branch-filtered check and branch protection passed. \
                Wrote /tmp/abc1234def/out.log and deadbeefcafe.md; uuid \
                550e8400-e29b-41d4-a716-446655440000.";
    assert_eq!(work_value(&[text], ""), None);
}

#[test]
fn names_the_worktree_only_when_there_is_no_link() {
    let local = "- Worktree `/tmp/worktrees/sample/agent-doc`\n- Branch `fix/local-only`";
    assert_eq!(
        work_value(&[local], "").as_deref(),
        Some("branch `fix/local-only`, worktree `/tmp/worktrees/sample/agent-doc`")
    );
    let pushed =
        format!("{local}\n- https://gitlab.example.com/group/sub/project/-/merge_requests/9");
    assert_eq!(
        work_value(&[&pushed], "").as_deref(),
        Some(
            "https://gitlab.example.com/group/sub/project/-/merge_requests/9, branch `fix/local-only`"
        )
    );
}

#[test]
fn caps_each_kind_and_counts_the_rest() {
    let text = (1..=6)
        .map(|n| format!("https://github.com/example/project/pull/{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        work_value(&[&text], "").as_deref(),
        Some(
            "https://github.com/example/project/pull/1, https://github.com/example/project/pull/2, \
             https://github.com/example/project/pull/3, https://github.com/example/project/pull/4 (+2 more)"
        )
    );
}

#[test]
fn work_row_is_empty_once_the_row_has_one() {
    let sources = ["https://github.com/example/project/pull/42"];
    assert_eq!(
        work_row("  ", &sources, ""),
        "  - **Work:** https://github.com/example/project/pull/42\n"
    );
    assert_eq!(
        work_row("  ", &sources, "- **Work:** https://elsewhere\n"),
        ""
    );
}

#[test]
fn lists_only_the_shas_the_text_names_as_commits() {
    let what_changed = "- `a1b2c3d4` fix(queue): name the work\n\
                        - Corrected the recorded head from `13eae778` to the merged one.\n\
                        - sample-cpp `6de996a` and sample-cli `df141cc` were checked.\n\
                        1. `b2c3d4e5f6` docs: spec the row\n";
    assert_eq!(
        work_value(&[what_changed], "").as_deref(),
        Some("commit `a1b2c3d4`, commit `b2c3d4e5f6`"),
        "list-led commits only; a checked pin or a superseded value is evidence"
    );
}

/// Live 2026-12-19: `agent-doc queue sync` panicked in [`word_before`] with
/// "start byte index 73 is not a char boundary; it is inside '→'". The
/// non-alphabetic char it found before a SHA was multi-byte, and `+ 1`
/// stepped into it. Every scanner here must take non-ASCII text right
/// before (and after) a SHA, a branch or a worktree name.
#[test]
fn word_before_steps_over_a_multibyte_char() {
    let text = "head → 25b834b662";
    let at = text.find("25b8").unwrap();
    assert_eq!(word_before(text, at), "");
    for (text, word) in [
        ("rebased onto→head 25b834b662", "head"),
        ("café commit 25b834b662", "commit"),
        ("😀merge `25b834b662`", "merge"),
        ("é", "é"),
    ] {
        let at = text.find("25b8").unwrap_or(text.len());
        let expected = if word == "é" { "" } else { word };
        assert_eq!(word_before(text, at), expected, "{text}");
    }
    // The word itself may hold the multi-byte char's neighbour.
    let text = "→commit:`25b834b662`";
    assert_eq!(word_before(text, text.find("25b8").unwrap()), "commit");
}

#[test]
fn commits_after_non_ascii_text_are_found_without_panicking() {
    for (text, expected) in [
        ("Rebased → 25b834b662 onto main.", None),
        ("- → `25b834b662` landed", None),
        ("head → `25b834b662`", None),
        (
            "Published head `038f590323b7` → merged",
            Some("head `038f590323b7`"),
        ),
        ("café head 25b834b662", Some("head `25b834b662`")),
        ("é merge `9f8e7d6c5b`", Some("merge `9f8e7d6c5b`")),
        ("🚀 commit 1a2b3c4d5e 🎉", Some("commit `1a2b3c4d5e`")),
        ("- `a1b2c3d4` → fix(queue): é 🚀", Some("commit `a1b2c3d4`")),
        ("1. `b2c3d4e5f6` — docs ✓", Some("commit `b2c3d4e5f6`")),
        (
            "Commits: `1a2b3c4d5e`, `9f8e7d6c5b` → done",
            Some("commit `1a2b3c4d5e`, commit `9f8e7d6c5b`"),
        ),
        ("→25b834b662", None),
        ("é25b834b662", None),
        ("25b834b662→", None),
    ] {
        assert_eq!(work_value(&[text], "").as_deref(), expected, "{text}");
    }
}

#[test]
fn named_refs_and_links_beside_non_ascii_text() {
    let text = "→ branch `fix/é-change` → worktree `/tmp/wt/agent-doc` — \
                branch→fix/arrow 😀branch fix/emoji \
                https://github.com/example/project/pull/42 → \
                é https://github.com/example/project/commit/25b834b662 ✓";
    assert_eq!(
        work_value(&[text], "").as_deref(),
        Some(
            "https://github.com/example/project/pull/42, \
             https://github.com/example/project/commit/25b834b662, \
             branch `fix/é-change`, branch `fix/emoji`"
        )
    );
    // Only non-ASCII text, and a word that ends in a multi-byte char.
    assert_eq!(work_value(&["→ é 😀 ✓ — ü"], ""), None);
    assert_eq!(work_value(&["brancħ fix/x worktreé `/tmp/x`"], ""), None);
}

#[test]
fn a_work_row_from_a_handback_holding_an_arrow() {
    let summary = "Merged the fix → main at merge `b5b394b6db`.";
    let what_changed = "- Branch `fix/self-contained-response-tree` → main\n\
                        - → 25b834b662 was the base; head → `9f8e7d6c5b`\n\
                        - Opened https://github.com/example/project/pull/538 → merged.\n";
    let verification = "- `make check` → green ✓ (café 🚀)";
    assert_eq!(
        work_row(
            "  ",
            &[summary, what_changed, verification],
            "- **Summary:** é →\n"
        ),
        "  - **Work:** https://github.com/example/project/pull/538, \
         branch `fix/self-contained-response-tree`, merge `b5b394b6db`\n"
    );
}
