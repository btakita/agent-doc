//! Tests for [`super`] (`#treetopglyph`).

use super::*;
use crate::response_tree_sync::sync_response_trees_striking;

fn no_claims(_: &str) -> bool {
    false
}

fn doc_with(attrs: &str, queue: &str) -> String {
    format!(
        "---\nagent_doc_session: tree-glyph-fixture\n---\n\n<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n<!-- agent:queue id=\"main\"{attrs} -->\n{queue}<!-- /agent:queue -->\n"
    )
}

fn doc(queue: &str) -> String {
    doc_with("", queue)
}

/// Sync with no claims; asserts a second sync is a no-op.
fn sync(document: &str) -> String {
    let synced = sync_response_trees_striking(document, &no_claims)
        .map_or_else(|| document.to_string(), |synced| synced.document);
    assert!(
        sync_response_trees_striking(&synced, &no_claims).is_none(),
        "a second sync changes nothing:\n{synced}"
    );
    synced
}

/// The queue section of `document`, for readable assertions.
fn queue_of(document: &str) -> &str {
    let start = document.find("<!-- agent:queue").unwrap();
    let start = start + document[start..].find('\n').unwrap() + 1;
    let end = document.find("<!-- /agent:queue -->").unwrap();
    &document[start..end]
}

/// `document` with every tree glyph removed, the way an older binary wrote it.
fn without_glyphs(document: &str) -> String {
    document
        .replace("🗑\u{fe0f} ", "")
        .replace(&format!("{} ", TreeIndicator::Keep.glyph()), "")
}

const FINISHED_TREE: &str = "\
- ### ~~Fix the parser. ⟦published⟧~~
  - **Response [#r-aaaaaaaaaaaa]**
    - **Timestamp:** 2026-11-22T00:00:00.000Z
    - **Summary:** Fixed.
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
  - ~~agent: check CI for `abc1234`. [#q-0123456789ab]~~
    - **Response [#r-bbbbbbbbbbbb]**
      - **Timestamp:** 2026-11-22T00:00:00.000Z
      - **Summary:** CI passed.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
";

/// A finished tree: only its top-level row carries 🗑️, inside the strike.
#[test]
fn the_top_most_deletable_row_carries_the_delete_glyph() {
    let synced = sync(&doc(FINISHED_TREE));
    let queue = queue_of(&synced);
    assert!(
        queue.starts_with("- ### ~~🗑\u{fe0f} Fix the parser. ⟦published⟧~~\n"),
        "{queue}"
    );
    assert!(
        queue.contains("  - ~~agent: check CI for `abc1234`. [#q-0123456789ab]~~\n"),
        "a row under the 🗑️ row carries no glyph of its own:\n{queue}"
    );
    assert_eq!(
        queue.matches('🗑').count(),
        3,
        "row + two Guidance lines:\n{queue}"
    );
    // Nothing but the glyph changed.
    assert_eq!(without_glyphs(&synced), without_glyphs(&doc(FINISHED_TREE)));
}

const KEPT_TREE: &str = "\
- ### 🙋 follow up on an action item from queue item “recover”: operator: decide whether to keep the ZIPs. [operator-verify] [#q-0e29d5fdf1c4]
  - ~~follow up on an action item from queue item “recover”: operator: restart the IDE. [operator-verify] [#q-56fa509fdf08]~~
    - ~~Restarted~~
  - ~~follow up on an action item from queue item “recover”: agent: check CI run 45085206369. [#q-f2ec555891ae]~~
    - **Response [#r-56cf9a1ad146]**
      - **Timestamp:** 2026-11-23T00:36:11.000Z
      - **Summary:** CI passed.
      - **State:** Complete.
      - **Guidance:** ✅ Done.
  - 🚧 [#subagent:pub#1] follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]
    - ~~agent: build the ZIP first.~~
";

/// A kept tree with deletable subtrees: 🔒 on the top-level row, after its
/// lifecycle marker; 🗑️ on each top-most deletable subtree; nothing on a
/// struck row whose parent is live work, or on a reply under a 🗑️ row.
#[test]
fn a_kept_root_with_deletable_subtrees_carries_the_keep_glyph() {
    let synced = sync(&doc(KEPT_TREE));
    let queue = queue_of(&synced);
    let expected = "\
- ### 🙋 🔒 follow up on an action item from queue item “recover”: operator: decide whether to keep the ZIPs. [operator-verify] [#q-0e29d5fdf1c4]
  - ~~🗑\u{fe0f} follow up on an action item from queue item “recover”: operator: restart the IDE. [operator-verify] [#q-56fa509fdf08]~~
    - ~~Restarted~~
  - ~~🗑\u{fe0f} follow up on an action item from queue item “recover”: agent: check CI run 45085206369. [#q-f2ec555891ae]~~
";
    assert!(queue.starts_with(expected), "{queue}");
    assert!(
        queue.contains("  - 🚧 [#subagent:pub#1] follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]\n    - ~~🗑\u{fe0f} agent: build the ZIP first.~~\n"),
        "a struck leaf under live work is its own deletable subtree:\n{queue}"
    );
    assert_eq!(without_glyphs(&synced), without_glyphs(&doc(KEPT_TREE)));
}

const LIVE_DELETE_FOLLOWUP: &str = "\
- ### 🙋 [#q-aaaaaaaaaaaa] follow-up: operator: check the panel beside the editor. [operator-verify] [#q-bbbbbbbbbbbb]
  - **State:** Complete.
  - **Guidance:** 🗑️ Safe to delete this tree.
";

/// A live follow-up whose guidance says the tree is safe to delete carries
/// 🗑️ on the heading, in the same slot as 🔒: `- ### 🙋 🗑️ [#q-…]`.
#[test]
fn a_live_followup_with_delete_guidance_carries_the_heading_glyph() {
    for marker in ["👀", "🙋"] {
        let document = doc(&LIVE_DELETE_FOLLOWUP.replace("🙋", marker));
        let synced = sync(&document);
        let queue = queue_of(&synced);
        assert!(
            queue.starts_with(&format!(
                "- ### {marker} 🗑\u{fe0f} [#q-aaaaaaaaaaaa] follow-up: operator: check the panel beside the editor. [operator-verify] [#q-bbbbbbbbbbbb]\n"
            )),
            "{queue}"
        );
        assert!(
            queue.contains("  - **Guidance:** 🗑\u{fe0f} Safe to delete this tree.\n"),
            "{queue}"
        );
        assert_eq!(without_glyphs(&synced), without_glyphs(&document));
    }
}

/// The same guidance under a `**Response [#r-…]**` row paints the heading too.
#[test]
fn a_live_followup_response_that_says_delete_carries_the_heading_glyph() {
    let queue = "\
- ### 🙋 [#q-aaaaaaaaaaaa] follow-up: operator: check the panel beside the editor. [operator-verify] [#q-bbbbbbbbbbbb]
  - **Response [#r-aaaaaaaaaaaa]**
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
";
    let synced = sync(&doc(queue));
    let rendered = queue_of(&synced);
    assert!(
        rendered.starts_with(
            "- ### 🙋 🗑\u{fe0f} [#q-aaaaaaaaaaaa] follow-up: operator: check the panel beside the editor. [operator-verify] [#q-bbbbbbbbbbbb]\n"
        ),
        "{rendered}"
    );
}

/// Delete guidance on a live row that still has open work does not paint 🗑️.
/// A stale 🗑️ already on that heading is removed.
#[test]
fn a_live_row_with_open_work_does_not_keep_a_delete_glyph() {
    let open = "\
- ### 🙋 🗑️ [#q-aaaaaaaaaaaa] follow-up: operator: check the panel beside the editor. [operator-verify] [#q-bbbbbbbbbbbb]
  - 📥 agent: still running. [#q-111111111111]
  - **State:** Complete.
  - **Guidance:** 🗑️ Safe to delete this tree.
";
    let synced = sync(&doc(open));
    let first = queue_of(&synced).lines().next().unwrap();
    assert!(
        first.starts_with("- ### 🙋 [#q-aaaaaaaaaaaa] ") && !first.contains('🗑'),
        "{first}"
    );
}

/// No deletable subtree, no keep glyph: a tree that is all open work, or a
/// struck root that still has open work under it, carries nothing.
#[test]
fn a_kept_tree_without_deletable_subtrees_carries_no_glyph() {
    let open = doc(
        "- ### 🙋 operator: decide. [operator-verify] [#q-aaaaaaaaaaaa]\n  - 📥 agent: do the next step. [#q-bbbbbbbbbbbb]\n",
    );
    assert!(
        sync_response_trees_striking(&open, &no_claims).is_none_or(|s| !s.document.contains('🔒'))
    );
    let synced = sync(&open);
    assert!(!synced.contains('🔒') && !synced.contains('🗑'), "{synced}");
}

/// The glyphs flip as the tree changes: striking the last open rows turns
/// the 🔒 root into the 🗑️ row and removes the subtree glyphs; reopening a row
/// brings the keep glyph back.
#[test]
fn the_glyph_flips_when_the_tree_changes() {
    let kept = sync(&doc(KEPT_TREE));
    let finished = kept
        .replace(
            "- ### 🙋 🔒 follow up on an action item from queue item “recover”: operator: decide whether to keep the ZIPs. [operator-verify] [#q-0e29d5fdf1c4]",
            "- ### ~~follow up on an action item from queue item “recover”: operator: decide whether to keep the ZIPs. [operator-verify] [#q-0e29d5fdf1c4]~~",
        )
        .replace(
            "  - 🚧 [#subagent:pub#1] follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]",
            "  - ~~follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]~~",
        );
    let finished = sync(&finished);
    let queue = queue_of(&finished);
    assert!(
        queue.starts_with("- ### ~~🗑\u{fe0f} follow up on an action item from queue item “recover”: operator: decide whether to keep the ZIPs."),
        "{queue}"
    );
    assert_eq!(
        queue.matches("~~🗑").count(),
        1,
        "only the top-level row carries 🗑️ now:\n{queue}"
    );
    assert!(!queue.contains('🔒'), "{queue}");

    // The operator reopens the publish row: the tree is kept again.
    let reopened = finished.replace(
        "  - ~~follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]~~",
        "  - 📥 follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]",
    );
    let reopened = sync(&reopened);
    let queue = queue_of(&reopened);
    assert!(
        queue.starts_with("- ### ~~🔒 follow up on an action item from queue item “recover”: operator: decide whether to keep the ZIPs."),
        "a struck root that must be kept carries 🔒 inside its strike:\n{queue}"
    );
    assert!(
        queue.contains("  - ~~🗑\u{fe0f} follow up on an action item from queue item “recover”: operator: restart the IDE."),
        "{queue}"
    );
    assert!(
        queue.contains("  - 📥 follow up on an action item from queue item “recover”: agent: publish the plugin. [#q-1111111111aa]\n    - ~~🗑\u{fe0f} agent: build the ZIP first.~~\n"),
        "{queue}"
    );
}

/// A stale, doubled, or misplaced glyph is repaired to the one the tree
/// says, and a glyph on a row that should carry none is removed.
#[test]
fn stale_glyphs_are_repaired() {
    let stale = doc(
        "- ### 📥 🔒 🔒 agent: do it. [#q-aaaaaaaaaaaa]\n- ### ~~🔒 done thing~~\n  - ~~🗑 done child~~\n",
    );
    let synced = sync(&stale);
    let queue = queue_of(&synced);
    assert_eq!(
        queue,
        "- ### 📥 agent: do it. [#q-aaaaaaaaaaaa]\n- ### ~~🗑\u{fe0f} done thing~~\n  - ~~done child~~\n"
    );
}

/// A loop queue's pass roster owns its strikes: it carries no glyph, and a
/// stale one is removed. A keep queue's top-level row is always kept.
#[test]
fn loop_and_keep_queues() {
    let looped = sync(&doc_with(
        " loop",
        "- ### ~~🗑\u{fe0f} pass one~~\n  - ~~step~~\n",
    ));
    assert_eq!(queue_of(&looped), "- ### ~~pass one~~\n  - ~~step~~\n");

    let kept = sync(&doc_with(
        " keep",
        "- ### recurring check\n  - ~~step one~~\n",
    ));
    assert_eq!(
        queue_of(&kept),
        "- ### 🔒 recurring check\n  - ~~🗑\u{fe0f} step one~~\n"
    );
}

/// A keep-queue URL heading whose own guidance says the tree is safe to
/// delete shows 🗑️, not 🔒. A finished child is a deletable subtree, and
/// that cut is not open work. The lock stays only while something under the
/// heading is still open. The shape is a merged pull heading, a struck
/// question, and nested `🗑️ Safe to delete this tree.` guidance.
#[test]
fn a_heading_whose_guidance_says_delete_shows_trash_not_lock() {
    let queue = "\
- ### 🔒 https://github.com/example/sample-app/pull/490 merged: To release the tool, do we merge https://github.com/example/sample-app/pull/520 next?
  - ~~Will the release include the private bundle? It should not.~~
    - **Response [#r-3620ea4eedbb]**
      - **Timestamp:** 2026-12-23T00:02:14.000Z
      - **Summary:** The release remains blocked on a separate row.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - **Response [#r-8d5e2211f1a0]**
    - **Timestamp:** 2026-12-23T00:02:14.000Z
    - **Summary:** Answered. The merged pull's promotion is tracked on its own row.
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
";
    let synced = sync(&doc_with(" keep", queue));
    let rendered = queue_of(&synced);
    let first = rendered.lines().next().unwrap();
    assert!(
        first.starts_with("- ### 🗑\u{fe0f} https://github.com/example/sample-app/pull/490 merged:"),
        "{first}\n{rendered}"
    );
    assert!(!first.contains('🔒'), "{first}");
    assert!(
        rendered.contains("  - ~~Will the release include the private bundle?"),
        "the completed child is covered by the heading's delete glyph:\n{rendered}"
    );
    assert!(
        rendered.contains("    - **Guidance:** 🗑\u{fe0f} Safe to delete this tree.\n"),
        "{rendered}"
    );
}

/// The same heading stays 🔒 while a nested row is still open. Delete
/// guidance does not hide that work.
#[test]
fn a_heading_with_delete_guidance_stays_locked_while_work_is_open() {
    let queue = "\
- ### 🔒 https://github.com/example/sample-app/pull/490 merged: To release the tool, do we merge https://github.com/example/sample-app/pull/520 next?
  - ~~Will the release include the private bundle? It should not.~~
    - **Response [#r-3620ea4eedbb]**
      - **Timestamp:** 2026-12-23T00:02:14.000Z
      - **Summary:** The child question is done.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - **Response [#r-8d5e2211f1a0]**
    - **Timestamp:** 2026-12-23T00:02:14.000Z
    - **Summary:** The heading still names open work.
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
  - still open [#q-111111111111]
";
    let synced = sync(&doc_with(" keep", queue));
    let rendered = queue_of(&synced);
    let first = rendered.lines().next().unwrap();
    assert!(
        first.starts_with("- ### 🔒 https://github.com/example/sample-app/pull/490 merged:"),
        "{first}\n{rendered}"
    );
    assert!(!first.contains('🗑'), "{first}");
}

/// Guidance from a prior response cannot make current work safe to delete.
#[test]
fn a_heading_with_current_work_and_old_delete_guidance_keeps_its_lock() {
    let queue = "\
- ### {projection} Prepare the release notes. [#q-aaaaaaaaaaaa]
  - ~~A finished child.~~
    - **Response [#r-3620ea4eedbb]**
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - **Response [#r-8d5e2211f1a0]**
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
";
    for projection in [
        "🟡 [#subagent:sample#1]",
        "🚧 [#subagent:sample#1]",
        "☑️ [#subagent:sample#1]",
        "⚠️🚧 [#subagent:sample#1]",
        "🔄",
        "❔",
        "👀",
        "🙋",
        "📥",
        "⛔ ⟦blocked by sample-prerequisite⟧",
    ] {
        let document = doc_with(" keep", &queue.replace("{projection}", projection));
        let synced = sync_response_trees_striking(&document, &|_| true)
            .map_or(document, |sync| sync.document);
        let first = queue_of(&synced).lines().next().unwrap();
        assert!(
            first.contains('🔒') && !first.contains('🗑'),
            "live projection {projection}: {first}"
        );
        let line = synced.lines().position(|line| line == first).unwrap() + 1;
        let deletion = crate::tree_status::plan_delete_deletable(&synced, line).unwrap();
        assert!(
            deletion.document.contains(first) && !deletion.document.contains("A finished child."),
            "live projection {projection}: \n{}",
            deletion.document
        );
    }
}

#[test]
fn completed_review_guidance_does_not_make_an_unmerged_pull_deletable() {
    let document = doc_with(
        " keep",
        "\
- ### https://github.com/example/widgets/pull/42
  - %% open %%
  - ~~Review the change.~~
  - **Response [#r-aaaaaaaaaaaa]**
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
",
    );
    let synced = sync(&document);
    let heading = queue_of(&synced).lines().next().unwrap();
    assert!(heading.starts_with("- ### 🔒 "), "{heading}");
    let root = synced
        .lines()
        .position(|line| line.contains("/pull/42"))
        .unwrap()
        + 1;
    let deletion = crate::tree_status::plan_delete_deletable(&synced, root).unwrap();
    assert!(deletion.document.contains(heading), "{}", deletion.document);
    assert!(
        deletion.document.contains("%% open %%"),
        "{}",
        deletion.document
    );
    assert!(
        !deletion.document.contains("Review the change."),
        "{}",
        deletion.document
    );
}

/// A keep-queue heading whose text is only `[#id]` and whose children are all
/// safe to delete is a moot shell. It carries 🗑️, not 🔒, and tree-status
/// lists that heading as deletable. The next heading is a sibling.
#[test]
fn a_moot_anchor_whose_subtree_is_deletable_carries_the_delete_glyph() {
    let queue = "\
- ### [#archived-settings-admin]
  - ~~done?~~
    - **Response [#r-aaaaaaaaaaaa]**
      - **Timestamp:** 2026-12-22T17:24:09.000Z
      - **Summary:** This todo is moot.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - ~~what is this [#q-bbbbbbbbbbbb]~~
    - **Response [#r-cccccccccccc]**
      - **Timestamp:** 2026-12-20T02:30:30.000Z
      - **Summary:** Explained.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
- ### https://github.com/example/widgets/pull/42
  - still open
";
    let synced = sync(&doc_with(" keep", queue));
    let rendered = queue_of(&synced);
    let anchor = rendered.lines().next().unwrap();
    assert_eq!(
        anchor, "- ### 🗑\u{fe0f} [#archived-settings-admin]",
        "{rendered}"
    );
    assert!(
        rendered.contains("- ### https://github.com/example/widgets/pull/42\n"),
        "the next heading is a sibling and stays unmarked:\n{rendered}"
    );
    let line = synced
        .lines()
        .position(|line| line.contains("[#archived-settings-admin]"))
        .unwrap()
        + 1;
    let status = crate::tree_status::tree_status(&synced, line).unwrap();
    assert!(
        status.deletable.iter().any(|row| row.line == line),
        "tree-status lists the anchor as deletable: {status:?}"
    );
    assert!(
        status.agent.iter().all(|row| row.line != line),
        "the moot anchor is not agent work: {status:?}"
    );
}

/// A keep-queue pull heading whose status child is `%% merged %%`, and whose
/// nested prompt is already struck, is the shell of finished work. It carries
/// 🗑️, not 🔒. An approved pull beside it still locks, because that pull is
/// not merged. A merged pull with a live nested row stays locked.
#[test]
fn a_merged_pull_heading_with_no_open_work_carries_the_delete_glyph() {
    let queue = "\
- ### 🔒 https://github.com/example/widgets/pull/564
  - %% fix(release): defer carried CLI until destination recovery %% <!-- agent-doc:pr-title -->
  - %% ci/defer-unreleased-cli-lane %%
  - %% merged %%
  - ~~Is this necessary for the preview.3 release? |> #adversarial-push~~
    - **Response [#r-e009222d6fc6]**
      - **Timestamp:** 2026-12-23T22:32:24.000Z
      - **Summary:** Done.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - **Response [#r-afad5d7bc08e]**
    - **Timestamp:** 2026-12-23T23:30:58.000Z
    - **Summary:** Merged.
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
- ### https://github.com/example/widgets/pull/570
  - %% docs: pin the archive %% <!-- agent-doc:pr-title -->
  - %% docs/preview-pin %%
  - %% approved %%
  - ~~address the review~~
    - **Response [#r-bbbbbbbbbbbb]**
      - **Timestamp:** 2026-12-23T23:30:58.000Z
      - **Summary:** Reviewed.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
- ### 🔒 https://github.com/example/widgets/pull/565
  - %% merged %%
  - ~~finished question~~
    - **Response [#r-cccccccccccc]**
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - 📥 agent: still open. [#q-111111111111]
";
    let synced = sync(&doc_with(" keep", queue));
    let rendered = queue_of(&synced);
    let heading = |url: &str| {
        rendered
            .lines()
            .find(|line| line.contains(url) && line.trim_start().starts_with("- ###"))
            .unwrap_or("")
    };
    let merged = heading("pull/564");
    assert!(
        merged.starts_with("- ### 🗑\u{fe0f} https://github.com/example/widgets/pull/564"),
        "a merged pull heading shows trash, not a lock:\n{merged}\n{rendered}"
    );
    assert!(
        !merged.contains('🔒'),
        "the merged heading does not keep the lock: {merged}"
    );
    assert!(
        rendered.contains(
            "  - ~~Is this necessary for the preview.3 release? |> #adversarial-push~~\n"
        ),
        "the finished child under the trash heading carries no glyph of its own:\n{rendered}"
    );
    let approved = heading("pull/570");
    assert!(
        approved.starts_with("- ### 🔒 https://github.com/example/widgets/pull/570"),
        "an unmerged pull stays locked while a finished child is only a cut:\n{approved}\n{rendered}"
    );
    let open = heading("pull/565");
    assert!(
        open.starts_with("- ### 🔒 https://github.com/example/widgets/pull/565"),
        "a merged pull with open nested work stays locked:\n{open}\n{rendered}"
    );
    let line = synced
        .lines()
        .position(|line| line.contains("pull/564"))
        .unwrap()
        + 1;
    let status = crate::tree_status::tree_status(&synced, line).unwrap();
    assert!(
        status.deletable.iter().any(|row| row.line == line),
        "tree-status lists the merged heading as deletable: {status:?}"
    );
    assert!(
        status.agent.iter().all(|row| row.line != line),
        "the merged heading is not agent work: {status:?}"
    );
}

#[test]
fn a_merged_status_does_not_make_an_issue_heading_deletable() {
    let document = doc_with(
        " keep",
        "- ### https://github.com/example/pull/issues/42\n  - %% merged %%\n  - ~~Review.~~\n",
    );
    let synced = sync(&document);
    let heading = queue_of(&synced).lines().next().unwrap();
    assert!(heading.starts_with("- ### 🔒 "), "{heading}");
}

#[test]
fn a_status_example_in_fenced_evidence_does_not_make_a_pull_deletable() {
    for (open, close, status) in [
        ("```markdown", "```", "  - %% open %%\n"),
        ("````markdown", "````", ""),
    ] {
        let document = doc_with(
            " keep",
            &format!(
                "- ### https://github.com/example/widgets/pull/42\n\
                 {status}  {open}\n  - %% merged %%\n  {close}\n  - ~~Check preview.~~\n"
            ),
        );
        let synced =
            reconcile_tree_indicators(&document).map_or(document, |(document, _)| document);
        let root = synced
            .lines()
            .position(|line| line.contains("/pull/42"))
            .unwrap()
            + 1;
        let deletion = crate::tree_status::plan_delete_deletable(&synced, root).unwrap();
        assert!(
            deletion.document.contains("/pull/42"),
            "{synced}\nDeletion:\n{}",
            deletion.document
        );
    }
}

#[test]
fn a_merged_pull_heading_holds_work_on_its_own_row() {
    for prefix in [
        "🚧 [#subagent:review#1] ",
        "☑️ [#subagent:review#1] ",
        "📥 ",
        "🙋 ",
    ] {
        let document = doc_with(
            " keep",
            &format!(
                "- ### {prefix}https://github.com/example/widgets/pull/42\n  - %% merged %%\n  - ~~Check preview.~~\n"
            ),
        );
        let synced =
            reconcile_tree_indicators(&document).map_or(document, |(document, _)| document);
        let root = synced
            .lines()
            .position(|line| line.contains("/pull/42"))
            .unwrap()
            + 1;
        let deletion = crate::tree_status::plan_delete_deletable(&synced, root).unwrap();
        assert!(
            deletion.document.contains("/pull/42"),
            "{prefix}\n{synced}\nDeletion:\n{}",
            deletion.document
        );
    }
}

/// The same anchor stays 🔒 while a nested row is still open.
#[test]
fn an_anchor_with_open_work_stays_locked() {
    let queue = "\
- ### [#archived-settings-admin]
  - ~~done?~~
    - **Response [#r-aaaaaaaaaaaa]**
      - **Timestamp:** 2026-12-22T17:24:09.000Z
      - **Summary:** Done.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
  - still open
";
    let synced = sync(&doc_with(" keep", queue));
    let rendered = queue_of(&synced);
    let first = rendered.lines().next().unwrap();
    assert!(
        first.starts_with("- ### 🔒 [#archived-settings-admin]"),
        "{first}\n{rendered}"
    );
}

/// The glyph is projection: identity, claim key, ack-text match, merge key
/// and the overlay node key read past it, live or struck.
#[test]
fn identity_and_ack_ignore_the_glyph() {
    use agent_doc_element_queue::{
        queue_head_identity, queue_prompt_stable_id, queue_prompt_stable_identity,
        strip_attempt_projection_prefix, struck_work_text,
    };
    for (marked, bare) in [
        (
            "🙋 🔒 follow up on …: operator: decide. [operator-verify] [#q-0e29d5fdf1c4]",
            "🙋 follow up on …: operator: decide. [operator-verify] [#q-0e29d5fdf1c4]",
        ),
        (
            "🚧 [#subagent:x#1] 🔒 do [#foo]",
            "🚧 [#subagent:x#1] do [#foo]",
        ),
        ("🔒 free text work", "free text work"),
        ("🗑\u{fe0f} do [#foo]: note", "do [#foo]: note"),
        ("🗑 do [#foo]: note", "do [#foo]: note"),
    ] {
        assert_eq!(
            strip_attempt_projection_prefix(marked),
            strip_attempt_projection_prefix(bare),
            "{marked}"
        );
        assert_eq!(struck_work_text(marked), struck_work_text(bare));
        assert_eq!(
            agent_doc_element_queue::strip_priority_markers(marked),
            agent_doc_element_queue::strip_priority_markers(bare)
        );
        // The ack-text matcher's normalizer.
        assert_eq!(
            agent_doc_document::queue_projection::strip_priority_markers(marked),
            agent_doc_document::queue_projection::strip_priority_markers(bare),
            "{marked}"
        );
        assert_eq!(queue_head_identity(marked), queue_head_identity(bare));
        assert_eq!(
            queue_prompt_stable_identity(marked),
            queue_prompt_stable_identity(bare)
        );
        assert_eq!(queue_prompt_stable_id(marked), queue_prompt_stable_id(bare));
        assert_eq!(
            crate::queue_claim::claim_identity(marked),
            crate::queue_claim::claim_identity(bare)
        );
        assert_eq!(
            agent_doc_element_queue::render_struck_row_body(marked),
            agent_doc_element_queue::render_struck_row_body(bare)
        );
    }

    // The overlay keys a struck row on its work text, glyph or not, and the
    // queue tree reads the same id and text.
    let marked = sync(&doc(KEPT_TREE));
    let bare = without_glyphs(&marked);
    let keys = |document: &str| {
        agent_doc_markdown_ast::mutations::item_nodes_all(document, "queue")
            .unwrap()
            .into_iter()
            .map(|node| (node.node_key, node.item.struck, node.item.text))
            .collect::<Vec<_>>()
    };
    let (marked_keys, bare_keys) = (keys(&marked), keys(&bare));
    assert_eq!(
        marked_keys
            .iter()
            .map(|(key, struck, _)| (key, struck))
            .collect::<Vec<_>>(),
        bare_keys
            .iter()
            .map(|(key, struck, _)| (key, struck))
            .collect::<Vec<_>>()
    );
    let tree_rows = |document: &str| {
        queue_tree(document, &QueueTreeOptions::default())
            .unwrap()
            .nodes
            .into_iter()
            .map(|node| (node.id, node.full_text, node.closed, node.state))
            .collect::<Vec<_>>()
    };
    assert_eq!(tree_rows(&marked), tree_rows(&bare));
}

/// One row-line rule: only the glyph is rewritten, every other byte kept.
#[test]
fn line_edits_touch_only_the_glyph() {
    let keep = Some(TreeIndicator::Keep);
    let delete = Some(TreeIndicator::Delete);
    assert_eq!(
        line_with_tree_indicator("- ### 🙋🚧 [#subagent:x#2] do [#a]", keep).as_deref(),
        Some("- ### 🙋🚧 [#subagent:x#2] 🔒 do [#a]")
    );
    assert_eq!(
        line_with_tree_indicator("- ### 🙋🚧 [#subagent:x#2] 🔒 do [#a]", keep),
        None
    );
    assert_eq!(
        line_with_tree_indicator("- ### 🔒 🙋 do [#a]", None).as_deref(),
        Some("- ### 🙋 do [#a]")
    );
    // `#looseends`: a retired open-work count token not yet cleared
    // stays after the keep glyph, wherever either pass found it.
    assert_eq!(
        line_with_tree_indicator(
            "- ### 🙋 (1 decision, 1 running) work [#q-aaaaaaaaaaaa]",
            keep
        )
        .as_deref(),
        Some("- ### 🙋 🔒 (1 decision, 1 running) work [#q-aaaaaaaaaaaa]")
    );
    assert_eq!(
        line_with_tree_indicator("- ### 🙋 🔒 (1 decision) work", keep),
        None
    );
    assert_eq!(
        line_with_tree_indicator("- ### 🙋 (1 decision) 🔒 work", keep),
        None,
        "a glyph the count pass moved is already the right one"
    );
    assert_eq!(
        line_with_tree_indicator("    - ~~x ⟦published⟧~~", delete).as_deref(),
        Some("    - ~~🗑\u{fe0f} x ⟦published⟧~~")
    );
    assert_eq!(
        line_with_tree_indicator("    - ~~🗑\u{fe0f} x~~", keep).as_deref(),
        Some("    - ~~🔒 x~~")
    );
    assert_eq!(
        line_with_tree_indicator("    - ~~🗑\u{fe0f} x~~", delete),
        None
    );
    // Never edited: a column-0 legacy `~~### …~~` row (the heading heal
    // moves `###` in front of the strike), an older strike that still
    // holds a lifecycle marker, a single-tilde strike, a non-list line, an
    // empty row. A nested `~~### …~~` row is not healed, so the glyph is
    // painted inside the strike. A live row takes 🗑️ in the projection
    // prefix when the tree asked for it (`🙋 🗑️ text`), and keeps one that
    // is already there.
    assert_eq!(line_with_tree_indicator("- ~~### old~~", delete), None);
    assert_eq!(
        line_with_tree_indicator("  - ~~### old~~", delete).as_deref(),
        Some("  - ~~🗑\u{fe0f} ### old~~")
    );
    assert_eq!(
        line_with_tree_indicator("  - ~~🗑\u{fe0f} ### old~~", delete),
        None
    );
    assert_eq!(
        line_with_tree_indicator("- ### ~~🚧 do [#done]~~", delete),
        None
    );
    assert_eq!(line_with_tree_indicator("- ~do [#x]~", delete), None);
    assert_eq!(line_with_tree_indicator("- ~do [#x]~", keep), None);
    assert_eq!(
        line_with_tree_indicator("- ### 📥 do [#a]", delete).as_deref(),
        Some("- ### 📥 🗑\u{fe0f} do [#a]")
    );
    assert_eq!(
        line_with_tree_indicator("- ### 📥 🗑\u{fe0f} do [#a]", delete),
        None
    );
    assert_eq!(line_with_tree_indicator("plain prose", keep), None);
    assert_eq!(line_with_tree_indicator("- 🚧", keep), None);
}

/// `#looseends`: a kept root an earlier binary counted keeps its glyph
/// and loses its retired count token; neither pass undoes the other, and the
/// token never comes back.
#[test]
fn the_keep_glyph_stays_when_a_retired_count_is_cleared() {
    let synced = sync(&doc(KEPT_TREE));
    let root = queue_of(&synced).lines().next().unwrap().to_string();
    assert!(root.starts_with("- ### 🙋 🔒 follow up"), "{root}");
    let counted = synced.replacen(
        "- ### 🙋 🔒 follow up",
        "- ### 🙋 🔒 (1 decision, 1 running) follow up",
        1,
    );
    assert_ne!(counted, synced);
    assert!(
        sync_response_trees_striking(&counted, &no_claims).is_none(),
        "the glyph pass leaves the legacy token alone:\n{counted}"
    );
    let cleared = crate::open_count::clear_open_counts(&counted)
        .unwrap()
        .expect("the retired token is removed");
    assert_eq!(cleared, synced);
    assert!(sync_response_trees_striking(&cleared, &no_claims).is_none());
    assert!(
        crate::open_count::clear_open_counts(&cleared)
            .unwrap()
            .is_none()
    );
}

/// `#orderedsteps`: a struck numbered step is a deletable subtree like a
/// bulleted one; its 🗑️ goes inside the strike, after the number.
#[test]
fn a_struck_numbered_step_carries_the_delete_glyph_after_its_number() {
    let steps = "\
- ### 📥 https://github.com/o/r/pull/389
  - steps
    1. ~~#rebase~~
    2. 📥 #address
    3) ⛔ ⟦blocked by step-2⟧ #adversarial-pr
";
    let synced = sync(&doc(steps));
    let queue = queue_of(&synced);
    assert!(
        queue.contains("    1. ~~🗑\u{fe0f} #rebase~~\n"),
        "the glyph sits inside the strike, after the number:\n{queue}"
    );
    assert!(queue.starts_with("- ### 📥 🔒 https://"), "{queue}");
    assert!(
        queue.contains("    2. 📥 #address\n    3) ⛔ ⟦blocked by step-2⟧ #adversarial-pr\n"),
        "later steps keep their numbers:\n{queue}"
    );
    assert_eq!(without_glyphs(&synced), without_glyphs(&doc(steps)));
}

/// A keep-queue heading whose own response says the tree is safe to delete,
/// and whose only nested work row is already safe to delete, has no open
/// next action. The cut at that row does not keep 🔒: the heading carries
/// 🗑️, and the nested row does not carry a second glyph. A sibling
/// follow-up is not nested work.
#[test]
fn a_finished_heading_with_only_deletable_nested_rows_does_not_keep_the_lock() {
    let queue = "\
- ### 🔒 Are we ready to ship the widget? [#q-de27c901143a]
  - **Response [#r-aaaaaaaaaaaa]**
    - **Timestamp:** 2026-12-24T00:00:00.000Z
    - **Summary:** The discussion is recorded.
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree. Its action items no longer have follow-up rows; re-add each from the hand-back with `agent-doc queue follow-up`.
  - ~~agent: draft the note. [#q-111111111111]~~
    - **Response [#r-bbbbbbbbbbbb]**
      - **Timestamp:** 2026-12-24T00:00:00.000Z
      - **Summary:** Drafted.
      - **State:** Complete.
      - **Guidance:** ✅ Done. 🗑️ Safe to delete this tree.
- ### 🙋 follow up on an action item from queue item “widget”: agent: open the pull request. [#q-222222222222]
";
    let synced = sync(&doc_with(" keep", queue));
    let rendered = queue_of(&synced);
    let heading = rendered
        .lines()
        .find(|line| line.contains("Are we ready to ship the widget?"))
        .unwrap_or_else(|| panic!("{rendered}"));
    assert!(
        heading.starts_with("- ### 🗑\u{fe0f} Are we ready to ship the widget?"),
        "{heading}\n{rendered}"
    );
    assert!(!heading.contains('🔒'), "{heading}");
    assert!(
        rendered.contains("  - ~~agent: draft the note. [#q-111111111111]~~\n"),
        "a row under the heading glyph carries no glyph of its own:\n{rendered}"
    );
    assert!(
        rendered.contains("- ### 🙋 follow up on an action item from queue item “widget”: agent: open the pull request. [#q-222222222222]\n"),
        "a sibling follow-up is not nested work:\n{rendered}"
    );
    let line = synced
        .lines()
        .position(|line| line.contains("Are we ready to ship the widget?"))
        .unwrap()
        + 1;
    let status = crate::tree_status::tree_status(&synced, line).unwrap();
    assert!(
        status.deletable.iter().any(|row| row.line == line),
        "tree-status lists the finished heading as deletable: {status:?}"
    );
    assert!(
        status.agent.iter().all(|row| row.line != line),
        "the finished heading is not agent work: {status:?}"
    );
}
