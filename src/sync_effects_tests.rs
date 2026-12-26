//! `#q-6d8e84ff9cf4`: the document write that the CLI installs for `sync`. The
//! races themselves are in `agent-doc-sync-io/src/document_race_tests.rs`.

use agent_doc_sync_io::{SyncRuntimeEffects, WriteGuard};

#[test]
fn a_sync_write_lands_only_over_the_text_it_was_derived_from() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
    let file = dir.path().canonicalize().unwrap().join("session.md");
    let effects = &crate::SYNC_RUNTIME_EFFECTS;
    for guard in [WriteGuard::WholeDocument, WriteGuard::Frontmatter] {
        std::fs::write(&file, "read\n").unwrap();
        effects
            .write_current_document(&file, "read\n", "derived\n", guard, "test")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "derived\n");

        std::fs::write(&file, "theirs\n").unwrap();
        let mut attempts = 0;
        let error = effects
            .rederive_on_lost_write(&file, "test", &mut || {
                attempts += 1;
                effects.write_current_document(&file, "read\n", "derived\n", guard, "test")
            })
            .unwrap_err();
        assert!(attempts > 1, "{guard:?}: {error:#}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs\n");
    }
}
