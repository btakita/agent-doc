//! A retained write projected over its own projection
//! must be a fixed point, never another copy of the rows it added.
//!
//! Live shape (2026-12-04 04:21–04:23Z): a legacy write retained a deferred
//! intent whose target carried a queue row the operator was still typing (a
//! heading with an empty `%% %%` comment leaf and a `#fix-ci` child). Its base
//! lacked the row. The retained rebase cannot carry the comment leaf, so its
//! projection never held the intent's exact delta. Every later derivation
//! therefore missed the fixed point and appended the heading and child again:
//! the controller projected the same retained intent five times
//! (`retained_transition_projected`, one more copy each), and the row the
//! operator deleted came back three times before a worker claimed all three.

use super::*;

const HEAD: &str = "---\nagent_doc_session: s1\n---\n\n# Doc\n\n## Queue <!-- agent:run id=\"main\" subagents keep -->\n";
const TAIL: &str = "<!-- /agent:run -->\n";
/// A struck item and a follow-up row that both name `q-aaaaaaaaaaaa`. That
/// shared id is what moves the merge off the lossless queue-tree path.
const KEPT: &str = "- ### https://example.com/pull/1\n  - ~~#rebase [#q-aaaaaaaaaaaa]~~\n  - [#q-aaaaaaaaaaaa] follow-up: operator: decide on the changelog note. [operator-verify] [#q-bbbbbbbbbbbb]\n";
/// A finished tree the operator deleted in the editor cut.
const DONE: &str =
    "- ### ~~finished question [#q-cccccccccccc]~~\n  - **Guidance:** Safe to delete this tree.\n";
/// The row the retained target carries over its base.
const ROW: &str = "- https://example.com/pull/2\n  - %% %%\n  - #fix-ci\n";
const ROW_HEADING: &str = "- https://example.com/pull/2\n";

fn doc(body: &str) -> String {
    format!("{HEAD}{body}{TAIL}")
}

fn copies(text: &str) -> usize {
    text.matches(ROW_HEADING).count()
}

#[test]
fn a_retained_rebase_over_its_own_projection_is_a_fixed_point() {
    let base = doc(&format!("{KEPT}{DONE}"));
    let target = doc(&format!("{KEPT}{DONE}{ROW}"));
    let cut = doc(KEPT);

    let first = rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap();
    assert_eq!(copies(&first), 1, "{first}");

    // The controller re-derives the same retained intent over the cut its
    // own projection produced. That cut already carries everything the
    // rebase can place, so the projection must not change it.
    let second = rebase_retained_target_over_editor_cut(&base, &target, &first).unwrap();
    assert_eq!(second, first, "a second projection appended another copy");
    assert!(
        retained_target_carried_by_cut(&base, &target, &first),
        "the retained write is carried by its own projection"
    );

    let third = rebase_retained_target_over_editor_cut(&base, &target, &second).unwrap();
    assert_eq!(copies(&third), 1, "{third}");
}

#[test]
fn a_retained_rebase_never_repeats_a_heading_the_cut_already_holds() {
    // The 04:22:09Z step: the cut holds the projected heading and child; the
    // rebase must not append the heading line again on its own.
    let base = doc(&format!("{KEPT}{DONE}"));
    let target = doc(&format!("{KEPT}{DONE}{ROW}"));
    let cut = doc(&format!(
        "{KEPT}- https://example.com/pull/2\n  - #fix-ci\n"
    ));
    let rebased = rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap();
    assert_eq!(copies(&rebased), 1, "{rebased}");
}

#[test]
fn a_rebase_that_only_repeats_cut_lines_is_recognized() {
    let cut = "a\nb\n- row\n  - child\nz\n";
    assert!(rebase_only_repeats_cut_lines(
        cut,
        "a\nb\n- row\n  - child\n- row\n  - child\nz\n"
    ));
    // Blank lines may ride along with the repeated rows.
    assert!(rebase_only_repeats_cut_lines(
        cut,
        "a\nb\n- row\n  - child\n\n- row\nz\n"
    ));
}

#[test]
fn a_rebase_that_adds_moves_or_removes_text_is_not_a_repeat() {
    let cut = "a\nb\n- row\n  - child\nz\n";
    // Unchanged, or only blank lines: not a decision this predicate makes.
    assert!(!rebase_only_repeats_cut_lines(cut, cut));
    assert!(!rebase_only_repeats_cut_lines(
        cut,
        "a\nb\n- row\n  - child\n\nz\n"
    ));
    // A new line is the agent's op.
    assert!(!rebase_only_repeats_cut_lines(
        cut,
        "a\nb\n- row\n  - child\n- new row\nz\n"
    ));
    // A repeat alongside a new line still carries new text.
    assert!(!rebase_only_repeats_cut_lines(
        cut,
        "a\nb\n- row\n  - child\n- row\n- new row\nz\n"
    ));
    // A reorder keeps every line count but is still a change.
    assert!(!rebase_only_repeats_cut_lines(
        cut,
        "b\na\n- row\n  - child\nz\n"
    ));
    // A removal is a change.
    assert!(!rebase_only_repeats_cut_lines(
        cut,
        "a\n- row\n  - child\n- row\nz\n"
    ));
}
