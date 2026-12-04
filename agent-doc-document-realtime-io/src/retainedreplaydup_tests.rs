//! Retained replay duplication, editor reconnect: replaying a retained write over an
//! editor cut that already carries that write's projection must not append
//! another copy of the rows it added.
//!
//! Live shape (2026-12-04 04:22:55Z): `deferred_document_write_reconnect_content`
//! (`source=editor_reconnect`, `reason=merge_unsaved_editor_cut_with_deferred_target`)
//! replayed the same retained intent the controller had already projected over
//! an editor cut holding those projected rows. The retained target carried an
//! empty `%% %%` comment leaf the merge cannot place, so the replay saw the
//! delta as missing and re-added the rows it could place.
use super::*;

fn temp_doc(disk: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
    let file = dir.path().join("doc.md");
    std::fs::write(&file, disk).unwrap();
    agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(&file).unwrap();
    (dir, file)
}

const HEAD: &str = "---\nagent_doc_session: s1\n---\n\n# Doc\n\n## Queue <!-- agent:run id=\"main\" subagents keep -->\n";
const TAIL: &str = "<!-- /agent:run -->\n";
const KEPT: &str = "- ### https://example.com/pull/1\n  - ~~#rebase [#q-aaaaaaaaaaaa]~~\n  - [#q-aaaaaaaaaaaa] follow-up: operator: decide on the changelog note. [operator-verify] [#q-bbbbbbbbbbbb]\n";
const DONE: &str =
    "- ### ~~finished question [#q-cccccccccccc]~~\n  - **Guidance:** Safe to delete this tree.\n";
const ROW: &str = "- https://example.com/pull/2\n  - %% %%\n  - #fix-ci\n";
const PROJECTED_ROW: &str = "- https://example.com/pull/2\n  - #fix-ci\n";
const ROW_HEADING: &str = "- https://example.com/pull/2\n";

fn doc(body: &str) -> String {
    format!("{HEAD}{body}{TAIL}")
}

#[test]
fn reconnect_replay_over_the_projected_rows_adds_no_copy() {
    let base = doc(&format!("{KEPT}{DONE}"));
    let target = doc(&format!("{KEPT}{DONE}{ROW}"));
    let (_dir, file) = temp_doc(&base);
    ensure_deferred_document_write_intent(
        &file,
        &base,
        &target,
        "retainedreplaydup_test",
        DocumentWriteDeferredReason::EditorProjectionPending,
    )
    .unwrap();

    // The editor holds the controller's projection of that intent (the
    // comment leaf did not land) after the operator deleted the finished tree.
    let editor = doc(&format!("{KEPT}{PROJECTED_ROW}"));
    let merged = deferred_document_write_reconnect_content(&file, &editor)
        .unwrap()
        .unwrap_or_else(|| editor.clone());
    assert_eq!(
        merged.matches(ROW_HEADING).count(),
        1,
        "the reconnect replay appended another copy:\n{merged}"
    );
    assert_eq!(merged, editor, "{merged}");
}
