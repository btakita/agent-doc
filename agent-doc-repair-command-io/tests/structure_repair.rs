//! `agent-doc repair <FILE> --restore-structure` repairs a
//! session document whose component structure is damaged in the live editor
//! buffer, through editor authority, or fails closed with the exact span.
//!
//! The fixtures are the `tasks/sdk/sdk-dev.md` shape observed 2026-12-20: an
//! `agent:run` opener cut to `id="?7=8[` with its closing marker lost (every
//! `queue sync` refused with `malformed_attr:agent:run:line635`), plus the
//! doubled `## Status ## Status` heading, doubled status body and stray
//! `## Status <!-- agent-doc:blocker-settled ... -->` line that the 2026-12-14
//! merge had already committed.

use agent_doc_element::structure_repair::StructureRepairKind;
use agent_doc_repair_command_io::structure::{
    StructureRepairRefused, StructureRestoreOutcome, restore_document_structure,
    restore_document_structure_waiting_for_owner,
};
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

const LEGEND: &str = "Queue markers: 👀 seen · 📥 pending · ⛔ blocked ([legend](https://github.com/btakita/agent-doc/blob/main/docs/guide/queue-markers.md#queue-markers))";
const CHAT_OPENER: &str = "## haiven-sdk-unreal-chat-prs <!-- agent:run id=\"haiven-sdk-unreal-chat-prs\" subagents preset=\"haiven-sdk-unreal-chat: #ip: #pr-preset\" -->\n";
const DAMAGED_CHAT_LINE: &str = "## haiven-sdk-unreal-chat-prs <!-- agent:run id=\"?7=8[\n";

fn committed_doc() -> String {
    format!(
        concat!(
            "# SDK dev\n\n",
            "<!-- agent-doc:blocker-settled pr1001 pr240 pr250 sdk385merged -->\n\n",
            "## Status <!-- agent-doc:blocker-settled pr1001 pr240 sdk385merged -->\n\n",
            "## Status ## Status <!-- agent:status patch=replace -->\n\n",
            "ok\n\n{legend}\nok\n\n{legend}\n",
            "<!-- /agent:status -->\n\n",
            "## haiven-sdk-unreal-lyra-prs <!-- agent:run id=\"haiven-sdk-unreal-lyra-prs\" subagents preset=\"haiven-sdk-unreal-lyra: #ip: #pr-preset\" keep -->\n",
            "<!-- /agent:run -->\n\n",
            "{chat}",
            "<!-- /agent:run -->\n\n",
            "## haiven-sdk-godot-prs <!-- agent:run id=\"haiven-sdk-godot-prs\" subagents preset=\"haiven-sdk-godot: #ip: #pr-preset\" keep -->\n",
            "<!-- /agent:run -->\n",
        ),
        legend = LEGEND,
        chat = CHAT_OPENER,
    )
}

/// The live editor buffer: the damaged chat opener, plus an operator line
/// typed after the last commit that the repair must keep.
fn live_doc() -> String {
    committed_doc()
        .replace(
            "# SDK dev\n",
            "# SDK dev\n\noperator note typed after the commit\n",
        )
        .replace(
            &format!("{CHAT_OPENER}<!-- /agent:run -->\n\n"),
            DAMAGED_CHAT_LINE,
        )
}

fn repaired_doc() -> String {
    format!(
        concat!(
            "# SDK dev\n\noperator note typed after the commit\n\n",
            "<!-- agent-doc:blocker-settled pr1001 pr240 pr250 sdk385merged -->\n\n",
            "## Status <!-- agent:status patch=replace -->\n\n",
            "ok\n\n{legend}\n",
            "<!-- /agent:status -->\n\n",
            "## haiven-sdk-unreal-lyra-prs <!-- agent:run id=\"haiven-sdk-unreal-lyra-prs\" subagents preset=\"haiven-sdk-unreal-lyra: #ip: #pr-preset\" keep -->\n",
            "<!-- /agent:run -->\n\n",
            "{chat}",
            "<!-- /agent:run -->\n\n",
            "## haiven-sdk-godot-prs <!-- agent:run id=\"haiven-sdk-godot-prs\" subagents preset=\"haiven-sdk-godot: #ip: #pr-preset\" keep -->\n",
            "<!-- /agent:run -->\n",
        ),
        legend = LEGEND,
        chat = CHAT_OPENER,
    )
}

fn setup_project() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/locks")).unwrap();
    dir
}

fn authority(doc: &Path) -> String {
    agent_doc_document_realtime_io::try_resolve_current_document_content(
        doc,
        "structure_repair_test",
    )
    .unwrap()
}

fn wait_for_disk(doc: &Path, expected: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::fs::read_to_string(doc).unwrap() != expected {
        assert!(
            std::time::Instant::now() < deadline,
            "the editor's native save never projected the repair to disk:\n{}",
            std::fs::read_to_string(doc).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sdk_dev_shape_is_repaired_without_an_editor() {
    let dir = setup_project();
    let doc =
        agent_doc_test_support::init_repo_with_doc(dir.path(), "sdk-dev.md", &committed_doc());
    std::fs::write(&doc, live_doc()).unwrap();
    assert!(
        agent_doc_element::element::structural_corruption_reason(&live_doc())
            .is_some_and(|reason| reason.starts_with("malformed_attr:agent:run:line"))
    );

    let outcome = restore_document_structure(&doc, true).unwrap();
    let StructureRestoreOutcome::Applied { repairs, .. } = outcome else {
        panic!("expected an applied repair, got {outcome:?}");
    };
    assert_eq!(repairs.len(), 4, "{repairs:#?}");
    assert!(repairs.iter().any(|repair| repair.kind
        == StructureRepairKind::RestoredMalformedMarker
        && repair.span.text == DAMAGED_CHAT_LINE));
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), repaired_doc());

    // Idempotent: a second run finds nothing to repair.
    assert_eq!(
        restore_document_structure(&doc, true).unwrap(),
        StructureRestoreOutcome::Sound
    );
}

#[test]
fn sdk_dev_shape_in_the_live_editor_is_repaired_through_crdt_authority() {
    let dir = setup_project();
    let doc =
        agent_doc_test_support::init_repo_with_doc(dir.path(), "sdk-dev.md", &committed_doc());
    // The disk still holds the committed text; the damage and the operator's
    // newer line exist only in the live editor buffer.
    agent_doc_test_support::publish_editor_text_via_crdt_relay(
        &doc,
        "intellij:structure-repair",
        &live_doc(),
    );
    assert_eq!(authority(&doc), live_doc());

    let outcome = restore_document_structure(&doc, true).unwrap();
    assert!(
        matches!(outcome, StructureRestoreOutcome::Applied { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        authority(&doc),
        repaired_doc(),
        "the editor/CRDT authority carries the repair and the operator's line"
    );
    wait_for_disk(&doc, &repaired_doc());
}

#[test]
fn dry_run_writes_nothing() {
    let dir = setup_project();
    let doc =
        agent_doc_test_support::init_repo_with_doc(dir.path(), "sdk-dev.md", &committed_doc());
    std::fs::write(&doc, live_doc()).unwrap();

    let outcome = restore_document_structure(&doc, false).unwrap();
    let StructureRestoreOutcome::Planned { repairs } = outcome else {
        panic!("expected a planned repair, got {outcome:?}");
    };
    assert_eq!(repairs.len(), 4);
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), live_doc());
}

#[test]
fn damage_that_is_not_local_fails_closed_with_the_exact_span() {
    let dir = setup_project();
    let doc =
        agent_doc_test_support::init_repo_with_doc(dir.path(), "sdk-dev.md", &committed_doc());
    // An operator line right after the damaged opener: the committed
    // neighbours no longer bound the damage to one span.
    let live = live_doc().replace(
        DAMAGED_CHAT_LINE,
        &format!("{DAMAGED_CHAT_LINE}- typed into the broken component\n"),
    );
    agent_doc_test_support::publish_editor_text_via_crdt_relay(
        &doc,
        "intellij:structure-repair-refusal",
        &live,
    );

    let err = restore_document_structure_waiting_for_owner(&doc, true, Duration::from_secs(5))
        .unwrap_err();
    let refused = err
        .downcast_ref::<StructureRepairRefused>()
        .unwrap_or_else(|| panic!("expected a typed refusal, got {err:#}"));
    let span = refused.span.as_ref().expect("the refusal names the span");
    assert_eq!(span.text, DAMAGED_CHAT_LINE);
    let line = live
        .lines()
        .position(|line| line.starts_with("## haiven-sdk-unreal-chat-prs"))
        .unwrap()
        + 1;
    assert_eq!((span.start_line, span.end_line), (line, line));
    assert!(err.to_string().contains("nothing was written"), "{err}");
    assert_eq!(authority(&doc), live, "a refusal changes nothing");
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), committed_doc());
}

#[test]
fn untracked_document_with_a_damaged_marker_fails_closed() {
    let dir = setup_project();
    let doc = dir.path().join("sdk-dev.md");
    std::fs::write(&doc, live_doc()).unwrap();

    let err = restore_document_structure(&doc, true).unwrap_err();
    let refused = err.downcast_ref::<StructureRepairRefused>().expect("typed");
    assert!(refused.reason.contains("no committed revision"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), live_doc());
}
