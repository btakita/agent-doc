use agent_doc_commit_io::commit_clean_document_during_live_turn;
use agent_doc_controller_io::project_controller::LiveTurnCommitOutcome;
use agent_doc_cycle_state_io::start_preflight;
use agent_doc_git_io::revision::show_head;
use agent_doc_preflight_io::run_queue_maintenance;
use agent_doc_queue_io::queue_tombstone::current_tombstones;
use agent_doc_snapshot_io::{checkpoint_document_baseline, load_document_baseline};
use std::fs;

#[test]
fn live_turn_commit_keeps_mirror_deletion_evidence_until_queue_maintenance() {
    check_mirror_deletion_evidence(false);
}

#[test]
fn live_turn_commit_keeps_mirror_deletion_evidence_across_a_strike() {
    check_mirror_deletion_evidence(true);
}

fn check_mirror_deletion_evidence(strike_first: bool) {
    let _env_guard = agent_doc_test_support::env_lock();
    let repo = tempfile::TempDir::new().unwrap();
    let head = concat!(
        "---\nagent_doc_session: queue-deletion\nagent_doc_format: template\nqueue: go\n---\n\n",
        "<!-- agent:exchange patch=append -->\n### Re: earlier\nDone.\n",
        "<!-- agent:boundary:head -->\n<!-- /agent:exchange -->\n\n",
        "<!-- agent:run id=main go -->\n- do [#alpha]\n<!-- /agent:run -->\n\n",
        "<!-- agent:backlog queue -->\n- [ ] [#alpha] handle the tracked item\n<!-- /agent:backlog -->\n",
    );
    let doc = agent_doc_test_support::init_repo_with_doc(repo.path(), "deletion.md", head);
    fs::create_dir(repo.path().join(".agent-doc")).unwrap();
    checkpoint_document_baseline(&doc, head, |_, _| {}).unwrap();
    start_preflight(&doc, Some(head), Some(head)).unwrap();
    assert!(current_tombstones(&doc).is_empty());

    let schedule = |content: &str| {
        commit_clean_document_during_live_turn(&doc, content, None, &|publish| publish()).unwrap()
    };
    if strike_first {
        let struck = head.replace("- do [#alpha]\n", "- ~~do [#alpha]~~\n");
        fs::write(&doc, &struck).unwrap();
        assert_eq!(schedule(&struck), LiveTurnCommitOutcome::Settled);
        assert_eq!(show_head(&doc).unwrap().as_deref(), Some(head));
        assert_eq!(load_document_baseline(&doc).unwrap().as_deref(), Some(head));
        assert_eq!(fs::read_to_string(&doc).unwrap(), struck);
        assert!(current_tombstones(&doc).is_empty());
    }

    let edited = head.replace("- do [#alpha]\n", "");
    fs::write(&doc, &edited).unwrap();
    assert_eq!(schedule(&edited), LiveTurnCommitOutcome::Settled);
    assert_eq!(show_head(&doc).unwrap().as_deref(), Some(head));
    assert_eq!(load_document_baseline(&doc).unwrap().as_deref(), Some(head));
    assert_eq!(fs::read_to_string(&doc).unwrap(), edited);

    run_queue_maintenance(&doc, None).unwrap();
    let maintained = fs::read_to_string(&doc).unwrap();
    assert!(!maintained.contains("do [#alpha]"));
    assert!(current_tombstones(&doc).contains("alpha"));
    assert_eq!(schedule(&maintained), LiveTurnCommitOutcome::Committed);
    assert_eq!(
        show_head(&doc).unwrap().as_deref(),
        Some(maintained.as_str())
    );

    run_queue_maintenance(&doc, None).unwrap();
    assert!(!fs::read_to_string(&doc).unwrap().contains("do [#alpha]"));
}
