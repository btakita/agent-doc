//! A process that hosts a reloadable editor library forbids controller state
//! connections for good. This is its own test binary, with one test, because
//! the refusal is a process-wide latch.

use agent_doc_sqlite::{op_log, reliable_sync_inbox, state_store, write_lock};

#[test]
fn every_opener_refuses_and_leaves_the_state_directory_alone() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let state_db = state_store::state_db_path(root);
    std::fs::create_dir_all(state_db.parent().unwrap()).unwrap();
    // Present, so that no opener can answer from the file's absence.
    std::fs::write(&state_db, b"").unwrap();

    state_store::forbid_state_db_connections_for_process();
    let refusals = [
        ("open_state_db", state_store::open_state_db(root).err()),
        (
            "open_state_db_read_only",
            state_store::open_state_db_read_only(root).err(),
        ),
        (
            "open_state_db_for_event_ingress",
            state_store::open_state_db_for_event_ingress(root).err(),
        ),
        (
            "inspect_state_db_usage",
            state_store::inspect_state_db_usage(root).err(),
        ),
        (
            "load_controller_bootstrap_json_read_only",
            state_store::load_controller_bootstrap_json_read_only(root, "test").err(),
        ),
        (
            "open_state_db_file",
            write_lock::open_state_db_file(&state_db).err(),
        ),
        ("read_ops", op_log::read_ops(root, "plan.md", 0).err()),
        (
            "reliable_sync_inbox::load",
            reliable_sync_inbox::load(&state_db).err(),
        ),
    ];
    for (opener, refusal) in refusals {
        let refusal = refusal.unwrap_or_else(|| panic!("{opener} opened the database"));
        assert!(
            format!("{refusal:#}").contains("forbidden in this process"),
            "{opener}: {refusal:#}"
        );
    }
    assert_eq!(std::fs::read(&state_db).unwrap(), b"");
    let files = std::fs::read_dir(state_db.parent().unwrap())
        .unwrap()
        .count();
    assert_eq!(files, 1, "a refusal must not create a sidecar or a store");
}
