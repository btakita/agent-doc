use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use agent_doc_commit_io::{
    canonicalize_and_commit_duplicate_queue_response_projections, commit,
    commit_document_only_drift, commit_proven_response_replay_canonicalization,
    commit_with_authoritative_compaction, detach_and_commit_orphaned_queue_response_projections,
    pending_committed_response_evidence_repair, restore_and_commit_historical_response_evidence,
};
use agent_doc_document::transient_markers::normalize_transient_agent_doc_markers;

#[cfg(test)]
mod th {
    use super::*;
    pub(crate) fn init_repo(repo: &Path) {
        Command::new("git")
            .current_dir(repo)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(repo)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(repo)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(repo)
            .args(["config", "protocol.file.allow", "always"])
            .output()
            .unwrap();
    }
    pub(crate) fn commit_file(repo: &Path, rel: &str, content: &str, msg: &str) {
        let path = repo.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
        Command::new("git")
            .current_dir(repo)
            .args(["add", "--", rel])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(repo)
            .args(["commit", "-m", msg, "--no-verify"])
            .output()
            .unwrap();
    }
    // --- Bug 2B regression tests ---
    // Verify that commit does NOT overwrite the snapshot with user edits.
    // The divergence detection was removed from commit because is_stale_baseline
    // cannot distinguish "file has user edits" from "file has a missed agent response" —
    // both look like "file has content snapshot doesn't have".
    // --- #73tv: repo-scoped commit serialization + full transaction retry ---
    /// `#flakyreceipthelpers`: the simulated editor is the shared
    /// warm-controller fixture, which records each visible-write receipt
    /// strictly instead of dropping a cold-launch timeout.
    pub(crate) fn start_fake_listener(
        project_root: &Path,
    ) -> agent_doc_test_support::SimulatedEditorListener {
        agent_doc_test_support::SimulatedEditorListener::start(
            project_root,
            "test_socket_listener",
            |message| {
                let patch_id = message
                    .get("patch_id")
                    .and_then(|p| p.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                // Model the JB plugin's behavior: refresh_content messages carry
                // the new content in the message body (the IDE applies it to its
                // in-memory buffer without reading disk). Other message types
                // fall back to disk (patch files, etc.).
                let file_path = message.get("file").and_then(|f| f.as_str()).unwrap_or("");
                if file_path.is_empty() {
                    return agent_doc_test_support::SimulatedEditorReply::Raw(
                        serde_json::json!({"type": "receipt", "status": "applied", "id": patch_id})
                            .to_string(),
                    );
                }
                let content =
                    if message.get("type").and_then(|t| t.as_str()) == Some("refresh_content") {
                        message
                            .get("content")
                            .and_then(|c| c.as_str())
                            .unwrap_or("")
                            .to_string()
                    } else {
                        std::fs::read_to_string(file_path).unwrap_or_default()
                    };
                agent_doc_test_support::SimulatedEditorReply::Visible {
                    file: PathBuf::from(file_path),
                    patch_id,
                    content,
                    write_to_disk: false,
                }
            },
        )
    }
    pub(crate) fn wait_for_listener(project_root: &Path) {
        for _ in 0..100 {
            if agent_doc_ipc_io::is_listener_active(project_root) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("fake socket listener did not start within 1s");
    }
    // --- Retired: run_stream unproven-IPC direct write ---
    // Unproven IPC now fails closed without saving snapshots or writing the document.
    // --- Submodule-aware commit routing ---
    // --- relative_to path normalization ---
}
#[cfg(test)]
pub(crate) use th::{commit_file, init_repo, start_fake_listener, wait_for_listener};

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;

    #[test]
    fn document_only_commit_stages_current_authority_not_stale_snapshot() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let file = root.join("session.md");
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:status -->\nidle\n<!-- /agent:status -->\n\n",
            "<!-- agent:queue -->\n- do [#one]\n<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n- [ ] [#one] first\n<!-- /agent:backlog -->\n",
        );
        commit_file(root, "session.md", head, "initial");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &head.replace("idle\n", "stale snapshot\n"),
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Binary-owned advancement: the queue head was consumed (struck) and the
        // next item queued. Replacing a live queue revision in place instead
        // would be operator steering (`#admissionsteeringagree`), which this
        // recovery must never adopt — see
        // `document_only_commit_never_adopts_current_over_pending_operator_steering`.
        let current = head
            .replace("- do [#one]", "- ~~do [#one]~~\n- do [#two]")
            .replace("- [ ] [#one] first", "- [ ] [#two] second");
        fs::write(&file, &current).unwrap();

        assert!(commit_document_only_drift(&file).unwrap());
        let committed = agent_doc_git_io::revision::show_head(&file)
            .unwrap()
            .expect("document-only recovery must commit the document");
        assert!(
            committed.contains("- do [#two]")
                && committed.contains("- [ ] [#two] second")
                && !committed.contains("stale snapshot")
                && !committed.contains("- do [#one]")
                && !committed.contains("[#one] first"),
            "the explicit document-only recovery must stage current authority, allowing only normal boundary projection:\n{committed}"
        );
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(["diff", "--quiet", "--", "session.md"])
                .status()
                .unwrap()
                .success(),
            "a successful recovery must not strand the authoritative document after commit"
        );
    }

    /// `#admissionsteeringagree` (GH #118): `agent-doc commit` is a recovery
    /// preflight and `session-check` name. Its document-only path may adopt the
    /// current authority as the new baseline — which, with an operator's queue
    /// revision still unanswered, folds that steering into history so no cycle
    /// ever answers it. With steering present the snapshot stays the staging side.
    #[test]
    fn document_only_commit_never_adopts_current_over_pending_operator_steering() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let file = root.join("session.md");
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:status -->\nidle\n<!-- /agent:status -->\n\n",
            "<!-- agent:queue -->\n- do [#one] old option\n<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", head, "initial");
        let snapshot = head.replace("idle\n", "stale snapshot\n");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let current = head.replace(
            "- do [#one] old option",
            "- do [#one] keep the cursor box visible on the remote terminal",
        );
        fs::write(&file, &current).unwrap();
        assert!(
            agent_doc_document_realtime::baseline_comparison::closed_cycle_steering_between(
                Some(head),
                Some(&snapshot),
                &current,
            )
            .is_present(),
            "fixture: the queue revision is operator steering"
        );
        assert!(!agent_doc_commit_io::current_document_only_drift_is_safe_to_commit(&file));

        let _ = commit_document_only_drift(&file);

        let baseline = agent_doc_snapshot_io::load_document_baseline(&file)
            .unwrap()
            .unwrap();
        assert!(
            !baseline.contains("keep the cursor box visible"),
            "the baseline absorbed the operator's unanswered revision:\n{baseline}"
        );
        let committed = agent_doc_git_io::revision::show_head(&file)
            .unwrap()
            .unwrap();
        assert!(
            !committed.contains("keep the cursor box visible"),
            "the operator's unanswered revision was committed as metadata:\n{committed}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("document_only_commit_kept_snapshot_for_operator_steering"),
            "{log}"
        );
    }

    #[test]
    fn document_only_commit_rejects_current_authority_with_uncommitted_response() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let file = root.join("session.md");
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ question\n",
            "<!-- /agent:exchange -->\n",
        );
        commit_file(root, "session.md", head, "initial");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            head,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        fs::write(
            &file,
            head.replace(
                "<!-- /agent:exchange -->",
                "### Re: question — gpt-5\n\nUncaptured answer.\n<!-- /agent:exchange -->",
            ),
        )
        .unwrap();

        let error = commit_document_only_drift(&file).unwrap_err();
        assert!(
            error.to_string().contains("uncommitted response"),
            "response-shaped drift must retain the captured closeout path: {error:#}"
        );
        assert_eq!(
            agent_doc_git_io::revision::show_head(&file)
                .unwrap()
                .as_deref(),
            Some(head),
            "the refusal must leave HEAD unchanged"
        );
    }

    #[test]
    fn commit_adopts_manual_escaped_tail_cleanup_after_head_current_snapshot() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:head -->\n\
            <!-- /agent:exchange -->\n\n\
            The routed prompt escaped below the exchange block.\n\
            It should be cleaned up without being treated as later drift.\n\n\
            do #oobtaildel. spec-test-build-install-commit-push\n\n\
            <!-- agent:backlog -->\n\
            - [ ] keep me\n\
            <!-- /agent:backlog -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let cleaned = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:head -->\n\
            <!-- /agent:exchange -->\n\n\
            <!-- agent:backlog -->\n\
            - [ ] keep me\n\
            <!-- /agent:backlog -->\n";
        fs::write(&doc, cleaned).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("escaped tail cleanup should commit");
        assert!(did_commit, "cleanup deletion should create a commit");

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            normalize_transient_agent_doc_markers(&head),
            normalize_transient_agent_doc_markers(cleaned),
            "HEAD should contain the cleanup deletion"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            normalize_transient_agent_doc_markers(&snap),
            normalize_transient_agent_doc_markers(cleaned),
            "snapshot should advance to the cleaned file"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("post_commit_escaped_tail_cleanup file="),
            "cleanup should get a specific ops-log marker:\n{log}"
        );
        assert!(
            !log.contains("post_commit_local_drift file="),
            "cleanup-only deletion must not be classified as local drift:\n{log}"
        );
    }

    #[test]
    fn commit_allows_current_snapshot_to_replace_committed_historical_patchback() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let clean = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "clean exchange\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#tmv7] Release workflow\n",
            "<!-- /agent:icebox -->\n",
        );
        fs::write(&doc, clean).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            clean,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let historical_head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "clean exchange\n\n",
            "#code-review\n",
            "### Re: code review — gpt-5\n\n",
            "Historical patchback.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#tmv7] Release workflow\n",
            "<!-- /agent:icebox -->\n",
        );
        fs::write(&doc, historical_head).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .output()
            .unwrap();

        let compacted = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "*Compacted.*\n\n",
            "❯ #code-review\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [x] [#tmv7] Release workflow\n",
            "<!-- /agent:icebox -->\n",
        );
        fs::write(&doc, compacted).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            compacted,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(compacted), Some(compacted)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(compacted),
            Some(compacted),
        )
        .unwrap();

        let did_commit =
            commit(&doc).expect("current snapshot/file should replace the historical patchback");
        assert!(did_commit, "replacement commit should be created");

        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            normalize_transient_agent_doc_markers(&head_doc),
            normalize_transient_agent_doc_markers(compacted),
            "HEAD should advance to the compacted document:\n{head_doc}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("commit_blocked_committed_historical_patchback file="),
            "historical patchback should not block replacement commit:\n{log}"
        );
    }

    #[test]
    fn commit_dedupes_duplicate_response_snapshot_before_staging() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let initial = "\
---
agent_doc_session: test
agent_doc_format: template
---

<!-- agent:exchange patch=append -->
❯ do #pbdupchurn
<!-- /agent:exchange -->
";
        commit_file(root, "session.md", initial, "add session");

        let duplicated = "\
---
agent_doc_session: test
agent_doc_format: template
---

<!-- agent:exchange patch=append -->
❯ do #pbdupchurn
### Re: #pbdupchurn — gpt-5

Implemented.
### Re: #pbdupchurn — gpt-5

Implemented.
<!-- /agent:exchange -->
";
        let doc = root.join("session.md");
        fs::write(&doc, duplicated).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            duplicated,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let before = Command::new("git")
            .current_dir(root)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        let before_count: usize = String::from_utf8_lossy(&before.stdout)
            .trim()
            .parse()
            .unwrap();

        let did_commit = commit(&doc).expect("deduped closeout should commit");
        assert!(did_commit);

        let after = Command::new("git")
            .current_dir(root)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        let after_count: usize = String::from_utf8_lossy(&after.stdout)
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            after_count,
            before_count + 1,
            "dedupe must happen before the first closeout commit, not in a second cleanup commit"
        );

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(head.matches("### Re: #pbdupchurn — gpt-5").count(), 1);
        assert_eq!(snapshot.matches("### Re: #pbdupchurn — gpt-5").count(), 1);
        assert_eq!(working.matches("### Re: #pbdupchurn — gpt-5").count(), 1);
    }
    #[test]
    fn commit_blocks_snapshot_absorb_after_ipc_snapshot_adoption_blocked() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/state/cycles")).unwrap();

        let initial = "\
---
agent_doc_session: test
agent_doc_format: template
---

<!-- agent:exchange patch=append -->
❯ do #snapabsorb
<!-- /agent:exchange -->
";
        commit_file(root, "session.md", initial, "add session");

        let snapshot = "\
---
agent_doc_session: test
agent_doc_format: template
---

<!-- agent:exchange patch=append -->
❯ do #snapabsorb
### Re: #snapabsorb — gpt-5

Implemented.
<!-- /agent:exchange -->
";
        let live = "\
---
agent_doc_session: test
agent_doc_format: template
---

<!-- agent:exchange patch=append -->
❯ do #snapabsorb
### Re: #snapabsorb — gpt-5

Implemented.
### Re: late socket replay — gpt-5

Duplicate replay should stay live.
<!-- /agent:exchange -->
";
        let doc = root.join("session.md");
        fs::write(&doc, live).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(initial), Some(initial)).unwrap();
        agent_doc_cycle_state_io::record_ipc_snapshot_adoption_blocked(&doc).unwrap();

        let did_commit = commit(&doc).expect("commit should stage content_ours snapshot");

        assert!(did_commit);
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        let working = fs::read_to_string(&doc).unwrap();
        assert!(head.contains("### Re: #snapabsorb — gpt-5"));
        assert!(!head.contains("late socket replay"));
        assert!(!snapshot_after.contains("late socket replay"));
        assert!(
            working.contains("late socket replay"),
            "live divergent body should stay in the working tree for the next cycle"
        );
        let ops_log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("snapshot_absorb_blocked_after_ipc_snapshot_adoption"),
            "blocked absorb should be logged:\n{ops_log}"
        );
        assert!(
            !ops_log.contains("snapshot_absorb file="),
            "commit must not silently absorb the divergent disk body after IPC adoption was blocked:\n{ops_log}"
        );
    }

    #[test]
    fn commit_excludes_and_preserves_unrelated_staged_work() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        th::commit_file(root, "session.md", "initial session\n", "add session");
        th::commit_file(root, "foreign.txt", "foreign baseline\n", "add foreign");

        fs::write(root.join("foreign.txt"), "foreign staged work\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "--", "foreign.txt"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        fs::write(&doc, "updated session\n").unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "updated session\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(commit(&doc).expect("session document should commit"));

        let committed_paths = Command::new("git")
            .current_dir(root)
            .args(["show", "--pretty=format:", "--name-only", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&committed_paths.stdout).trim(),
            "session.md",
            "agent-doc must commit only its owned session document"
        );
        let staged_paths = Command::new("git")
            .current_dir(root)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&staged_paths.stdout).trim(),
            "foreign.txt",
            "unrelated staged work must remain staged"
        );
        let foreign_head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:foreign.txt"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&foreign_head.stdout),
            "foreign baseline\n"
        );
        let foreign_index = Command::new("git")
            .current_dir(root)
            .args(["show", ":foreign.txt"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&foreign_index.stdout),
            "foreign staged work\n"
        );
    }

    #[test]
    fn replay_canonicalization_commit_is_exact_idempotent_and_preserves_unrelated_staging() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let duplicated = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n\n",
            "### Re: retained topic — gpt-5\n\nRetained response.\n\n",
            "### Re: intervening topic — gpt-5\n\nIntervening response.\n\n",
            "### Re: retained topic — gpt-5\n\n",
            "### Re: latest topic — gpt-5\n\nLatest response.\n",
            "<!-- agent:boundary:latest -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let repaired =
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication(
                duplicated,
            )
            .expect("fixture must be a losslessly repairable replay");
        th::commit_file(root, "session.md", duplicated, "add replayed session");
        th::commit_file(root, "foreign.txt", "foreign baseline\n", "add foreign");

        fs::write(root.join("foreign.txt"), "foreign staged work\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "--", "foreign.txt"])
            .output()
            .unwrap();
        let doc = root.join("session.md");
        fs::write(&doc, &repaired).unwrap();

        assert!(
            commit_proven_response_replay_canonicalization(&doc)
                .expect("proven replay repair should commit")
        );

        let session_head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&session_head.stdout), repaired);
        let foreign_head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:foreign.txt"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&foreign_head.stdout),
            "foreign baseline\n"
        );
        let foreign_index = Command::new("git")
            .current_dir(root)
            .args(["show", ":foreign.txt"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&foreign_index.stdout),
            "foreign staged work\n"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(repaired.as_str())
        );

        let commit_count_before = Command::new("git")
            .current_dir(root)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        assert!(
            !commit_proven_response_replay_canonicalization(&doc)
                .expect("retry should settle without another commit")
        );
        let commit_count_after = Command::new("git")
            .current_dir(root)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(commit_count_before.stdout, commit_count_after.stdout);
    }

    #[test]
    fn historical_inline_response_evidence_commits_without_changing_the_document() {
        const RESPONSE_ID: &str = "[#r-f656df4698e6]";
        const SUMMARY: &str = "Implemented and installed. Every open agent:todo now emits a selector-preserving todo_sync_required preflight obligation.";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let initial = concat!(
            "<!-- agent:queue -->\n",
            "- agent-doc issues in sdk-dev.md\n",
            "  - The same response was duplicated for several queue items.\n",
            "<!-- /agent:queue -->\n",
        );
        th::commit_file(root, "session.md", initial, "initial queue");
        let historical = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- agent-doc issues in sdk-dev.md\n",
                "  - ~~The same response was duplicated for several queue items.~~ — auto-struck: response: {id}\n",
                "    - **Response {id}:** {summary}\n",
                "<!-- /agent:queue -->\n",
            ),
            id = RESPONSE_ID,
            summary = SUMMARY,
        );
        th::commit_file(root, "session.md", &historical, "committed inline response");
        let doc = root.join("session.md");

        assert!(
            restore_and_commit_historical_response_evidence(&doc)
                .expect("committed inline evidence should be archived")
        );
        let head_document = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head_document.stdout), historical);

        let index = agent_doc_archive_io::parse_response_index_file(
            &agent_doc_archive_io::response_index_path(&doc),
        )
        .unwrap();
        assert_eq!(index[RESPONSE_ID].action, "restored");
        let archive =
            fs::read_to_string(agent_doc_archive_io::exchange_archive_path(&doc)).unwrap();
        assert!(archive.contains(SUMMARY), "{archive}");
        assert!(archive.contains(&format!("**Response {RESPONSE_ID}**")));
        let message = Command::new("git")
            .current_dir(root)
            .args(["log", "-1", "--format=%B"])
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&message.stdout);
        assert!(
            message.contains("Agent-Doc-Response: r-f656df4698e6"),
            "{message}"
        );
        assert!(
            !restore_and_commit_historical_response_evidence(&doc)
                .expect("indexed response should be idempotent")
        );
    }

    /// A completed worker response can outlive the editor projection that was
    /// supposed to materialize it. The hash-verified capture checkpoint is
    /// durable authorship proof, so repair archives that exact cell instead of
    /// leaving the reported row permanently blocked behind an orphan backlink.
    #[test]
    fn retained_checkpoint_heals_completed_response_behind_reported_row() {
        const RESPONSE_ID: &str = "[#r-52dbef4205aa]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let committed = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ☑️ [#subagent:docs_retention_ticket_update#1] Create a JIRA ticket for the docs archive.\n",
                "  - **Response {id}:** ticket created\n",
                "<!-- /agent:queue -->\n",
            ),
            id = RESPONSE_ID,
        );
        th::commit_file(
            root,
            "session.md",
            &committed,
            "reported row missing exchange cell",
        );
        let doc = root.join("session.md");
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .expect("cycle state");
        let response_body = format!(
            concat!(
                "<!-- patch:exchange -->\n",
                "### Re: docs retention ticket\n\n",
                "**Response {id}**\n\n",
                "Created the archive-retention ticket.\n",
                "<!-- /patch:exchange -->\n",
            ),
            id = RESPONSE_ID,
        );
        let response_sha256 = agent_doc_hash::content_hash(&response_body);
        let file_hash = agent_doc_hash::content_hash(&committed);
        agent_doc_cycle_state_io::append_response_captured_body(
            &doc,
            agent_doc_cycle_state_io::CapturedResponseFactInput {
                cycle_id: &state.cycle_id,
                capture_id: "retained-orphan-index-test",
                response_sha256: &response_sha256,
                response_body: &response_body,
                intent_body: None,
                mutation_plan_json: None,
                file_hash: Some(&file_hash),
                snapshot_hash: Some(&file_hash),
                baseline_content: Some(&committed),
            },
        )
        .unwrap();

        let pending = pending_committed_response_evidence_repair(&doc)
            .expect("read-only plan")
            .expect("verified retained response should be repairable");
        assert!(pending.contains(RESPONSE_ID), "{pending}");
        assert!(!agent_doc_archive_io::response_index_path(&doc).exists());

        assert!(
            restore_and_commit_historical_response_evidence(&doc)
                .expect("verified retained response should be archived")
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), committed);
        assert!(
            agent_doc_archive_io::indexed_response_ids(&doc)
                .unwrap()
                .contains(RESPONSE_ID)
        );
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, &committed)
                .unwrap()
                .is_empty()
        );
        let archive =
            fs::read_to_string(agent_doc_archive_io::exchange_archive_path(&doc)).unwrap();
        assert!(archive.contains("Created the archive-retention ticket."));
        assert!(
            !restore_and_commit_historical_response_evidence(&doc)
                .expect("restored checkpoint evidence should be idempotent")
        );
    }

    /// `#archivedupid`: the pre-fix compaction writer archived only the first
    /// of several cells claiming one response id but indexed the LAST one's
    /// checksum, so every response-index reader refused the document forever.
    /// The session-check self-heal restores the exact indexed bytes from the
    /// document's history and commits only the archive.
    #[test]
    fn unproven_index_entry_bytes_are_restored_from_history_and_committed() {
        const RESPONSE_ID: &str = "[#r-0a0b0c0d0e0f]";
        let first = format!("### Re: first claimant {RESPONSE_ID}\n\nFirst claimant body.\n");
        let second = format!(
            "❯ restate the locator\n\n### Re: second claimant {RESPONSE_ID}\n\nSecond claimant body.\n"
        );
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        th::commit_file(
            root,
            "session.md",
            &format!("# Session\n\n{first}\n{second}"),
            "two claimants",
        );
        let doc = root.join("session.md");

        // Checksum the second claimant through the real writer, in a scratch repo.
        let scratch = tempfile::TempDir::new().unwrap();
        th::init_repo(scratch.path());
        let scratch_doc = scratch.path().join("session.md");
        fs::write(&scratch_doc, "scratch\n").unwrap();
        let second_sha = agent_doc_archive_io::write_exchange_archive(&scratch_doc, &second)
            .unwrap()
            .entries
            .remove(0)
            .content_sha256;
        let first_write = agent_doc_archive_io::write_exchange_archive(&doc, &first).unwrap();
        let first_sha = first_write.entries[0].content_sha256.clone();
        assert_ne!(first_sha, second_sha);
        let index_path = agent_doc_archive_io::response_index_path(&doc);
        let wedged_index = fs::read_to_string(&index_path)
            .unwrap()
            .replace(&first_sha, &second_sha);
        fs::write(&index_path, wedged_index).unwrap();
        fs::write(&doc, "# Session\n\ncompacted\n").unwrap();
        for rel in [
            "session.md",
            "session.exchange-archive.md",
            "session.response-index.md",
        ] {
            Command::new("git")
                .current_dir(root)
                .args(["add", "--", rel])
                .output()
                .unwrap();
        }
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "wedged compaction", "--no-verify"])
            .output()
            .unwrap();
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, "compacted\n")
                .unwrap_err()
                .to_string()
                .contains("archive checksum proof failed for [#r-0a0b0c0d0e0f]")
        );

        assert!(
            restore_and_commit_historical_response_evidence(&doc)
                .expect("indexed bytes should be restored from history")
        );
        let show = |rel: &str| {
            let output = Command::new("git")
                .current_dir(root)
                .args(["show", &format!("HEAD:{rel}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert_eq!(show("session.md"), "# Session\n\ncompacted\n");
        assert!(show("session.exchange-archive.md").contains("Second claimant body."));
        assert!(show("session.response-index.md").contains(&second_sha));
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, "compacted\n")
                .unwrap()
                .is_empty()
        );
        assert!(
            !restore_and_commit_historical_response_evidence(&doc)
                .expect("a proven index should be idempotent")
        );
    }

    #[test]
    fn historical_structured_response_evidence_repairs_with_unrelated_live_drift() {
        const RESPONSE_ID: &str = "[#r-00d5833b78bd]";
        const SUMMARY: &str = "The completed work remains authoritative.";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let historical = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~completed prompt~~ — auto-struck: response: {id}\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "    - **Summary:** {summary}\n",
                "    - **State:** Integrated\n",
                "    - **Guidance:** No operator action remains.\n",
                "<!-- /agent:queue -->\n",
            ),
            id = RESPONSE_ID,
            summary = SUMMARY,
        );
        th::commit_file(
            root,
            "session.md",
            &historical,
            "structured response evidence",
        );
        let doc = root.join("session.md");
        let authority = historical.replace(
            "<!-- /agent:queue -->\n",
            "- unrelated live follow-up\n<!-- /agent:queue -->\n",
        );
        fs::write(&doc, &authority).unwrap();

        assert!(
            restore_and_commit_historical_response_evidence(&doc)
                .expect("committed evidence should repair through unrelated live drift")
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            authority,
            "binary-owned index repair must not overwrite live document authority"
        );
        let head_document = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head_document.stdout), historical);
        let index = agent_doc_archive_io::parse_response_index_file(
            &agent_doc_archive_io::response_index_path(&doc),
        )
        .unwrap();
        // `#respindexorphan`: HEAD's own projection is the evidence, indexed
        // without the history bridge.
        assert_eq!(index[RESPONSE_ID].action, "indexed");
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, &authority)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn historical_structured_response_repair_rejects_changed_live_evidence() {
        const RESPONSE_ID: &str = "[#r-56ec02d88801]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let historical = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~completed prompt~~ — auto-struck: response: {id}\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "    - **Summary:** Original authoritative summary.\n",
                "    - **State:** Integrated\n",
                "    - **Guidance:** No operator action remains.\n",
                "<!-- /agent:queue -->\n",
            ),
            id = RESPONSE_ID,
        );
        th::commit_file(
            root,
            "session.md",
            &historical,
            "structured response evidence",
        );
        let doc = root.join("session.md");
        let authority = historical.replace(
            "Original authoritative summary.",
            "Changed live summary requiring an explicit decision.",
        );
        fs::write(&doc, &authority).unwrap();

        assert!(
            !restore_and_commit_historical_response_evidence(&doc)
                .expect("changed response evidence must fail closed")
        );
        assert!(
            !agent_doc_archive_io::response_index_path(&doc).exists(),
            "stale committed bytes are never indexed over a changed live summary"
        );
        // `#respindexorphan`: the changed live projection is its own evidence;
        // the next commit indexes it as the new truth.
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, &authority)
                .unwrap()
                .is_empty(),
            "a present projection is never an orphan"
        );
    }

    /// `#respindexorphan` (2026-11-21, agent-doc-bugs.md: 11 ids; sdk-dev.md:
    /// 6 ids): queue strikes nested worker hand-backs under their rows as
    /// `**Response [#r-…]**` projections whose minted ids no exchange cell and
    /// no index entry owns. With two or more pending at once the heal refused
    /// as "multi-orphan corruption" and session-check stayed INTERRUPTED.
    fn respindexorphan_projection(row: &str, response_id: &str, summary: &str) -> String {
        format!(
            concat!(
                "- ~~{row}~~\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-21T08:23:45.000Z\n",
                "    - **Summary:** {summary}\n",
                "    - **State:** Complete.\n",
                "    - **Guidance:** Delete this tree when you no longer need it.\n",
            ),
            row = row,
            id = response_id,
            summary = summary,
        )
    }

    #[test]
    fn respindexorphan_session_check_heal_indexes_every_committed_projection() {
        const IDS: [&str; 3] = [
            "[#r-0ede87d947fd]",
            "[#r-58237f198f38]",
            "[#r-13c431e927a5]",
        ];
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let document = format!(
            "<!-- agent:queue -->\n{}{}{}- open prompt\n<!-- /agent:queue -->\n",
            respindexorphan_projection("README hand-back", IDS[0], "Seven README PRs are open."),
            respindexorphan_projection("PR #368 hand-back", IDS[1], "PR #368 is merged."),
            respindexorphan_projection("deploy docs", IDS[2], "Docs deployed."),
        );
        th::commit_file(root, "session.md", &document, "struck hand-backs");
        let doc = root.join("session.md");
        // The operator keeps editing: one finished tree is deleted after the
        // commit, which must not stop HEAD's evidence from being indexed.
        let authority = document.replace(
            &respindexorphan_projection("deploy docs", IDS[2], "Docs deployed."),
            &format!("- ~~deploy docs~~ — auto-struck: response: {}\n", IDS[2]),
        );
        fs::write(&doc, &authority).unwrap();

        let pending = pending_committed_response_evidence_repair(&doc)
            .unwrap()
            .expect("unindexed committed projections are a pending heal");
        for response_id in IDS {
            assert!(pending.contains(response_id), "{pending}");
        }
        assert!(
            restore_and_commit_historical_response_evidence(&doc)
                .expect("committed projections index together")
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            authority,
            "the heal never writes the session document"
        );
        let show = |rel: &str| {
            let output = Command::new("git")
                .current_dir(root)
                .args(["show", &format!("HEAD:{rel}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert_eq!(show("session.md"), document);
        let index =
            agent_doc_archive_io::parse_response_index(&show("session.response-index.md")).unwrap();
        for response_id in IDS {
            assert_eq!(index[response_id].action, "indexed", "{response_id}");
        }
        assert!(show("session.exchange-archive.md").contains("PR #368 is merged."));
        // Every tree removed, only backlinks left: still resolved.
        let trees_deleted = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~README hand-back~~ — auto-struck: response: {}\n",
                "- ~~PR #368 hand-back~~ — auto-struck: response: {}\n",
                "- ~~deploy docs~~ — auto-struck: response: {}\n",
                "- open prompt\n",
                "<!-- /agent:queue -->\n",
            ),
            IDS[0], IDS[1], IDS[2],
        );
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, &trees_deleted)
                .unwrap()
                .is_empty()
        );
        assert!(
            !restore_and_commit_historical_response_evidence(&doc).expect("the heal is idempotent")
        );
        assert_eq!(
            pending_committed_response_evidence_repair(&doc).unwrap(),
            None
        );
    }

    #[test]
    fn respindexorphan_commit_indexes_the_projections_it_records() {
        const FIRST: &str = "[#r-1a76051712fb]";
        const SECOND: &str = "[#r-2964a3bfb7af]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let before = "---\nagent_doc_session: test\n---\n\n<!-- agent:queue -->\n- check the CI run\n- land the README\n<!-- /agent:queue -->\n";
        th::commit_file(root, "session.md", before, "add doc");
        let doc = root.join("session.md");
        // Two strikes landed hand-back projections since the last commit.
        let struck = format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:queue -->\n{}{}<!-- /agent:queue -->\n",
            respindexorphan_projection("check the CI run", FIRST, "CI passed."),
            respindexorphan_projection("land the README", SECOND, "The README PR is open."),
        );
        fs::write(&doc, &struck).unwrap();
        let snap_abs = root.join(agent_doc_fs::snapshot_path_for(&doc).unwrap());
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, &struck).unwrap();

        commit(&doc).expect("commit should succeed");

        let show = |rel: &str| {
            let output = Command::new("git")
                .current_dir(root)
                .args(["show", &format!("HEAD:{rel}")])
                .output()
                .unwrap();
            assert!(output.status.success(), "HEAD:{rel} missing");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert!(show("session.md").contains(&format!("**Response {FIRST}**")));
        let index =
            agent_doc_archive_io::parse_response_index(&show("session.response-index.md")).unwrap();
        assert_eq!(index[FIRST].action, "indexed");
        assert_eq!(index[SECOND].action, "indexed");
        assert!(show("session.exchange-archive.md").contains("The README PR is open."));
        assert_eq!(
            pending_committed_response_evidence_repair(&doc).unwrap(),
            None,
            "the reference and its locator landed in one commit"
        );
    }

    #[test]
    fn committed_orphaned_struck_queue_projection_is_detached_and_committed() {
        const STALE: &str = "[#r-0123456789ab]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let separator = " — auto-struck: ";
        let document = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~first answered prompt~~{separator}response: {stale}\n",
                "  - **Response {stale}**\n",
                "    - **Timestamp:** 2026-11-01T03:40:12.000Z\n",
                "- ~~duplicate answered prompt~~{separator}answered this cycle (#ftstrike); response: {stale}\n",
                "- open prompt\n",
                "<!-- /agent:queue -->\n",
            ),
            separator = separator,
            stale = STALE,
        );
        th::commit_file(
            root,
            "session.md",
            &document,
            "committed stale queue projection",
        );
        let doc = root.join("session.md");

        assert!(
            !restore_and_commit_historical_response_evidence(&doc)
                .expect("a lookup-only projection has no response body to restore")
        );
        let newer_authority = document.replace(
            "- open prompt\n",
            "- open prompt updated\n<!-- no-pending-capture -->\n",
        );
        fs::write(&doc, &newer_authority).unwrap();
        assert!(
            detach_and_commit_orphaned_queue_response_projections(&doc)
                .expect("the binary-owned struck projection should be detached")
        );

        let repaired = fs::read_to_string(&doc).unwrap();
        assert!(!repaired.contains(STALE), "{repaired}");
        assert!(
            repaired.contains("- ~~first answered prompt~~\n"),
            "{repaired}"
        );
        assert!(
            repaired.contains(&format!(
                "- ~~duplicate answered prompt~~{separator}answered this cycle (#ftstrike)\n"
            )),
            "{repaired}"
        );
        assert!(repaired.contains("- open prompt updated\n"), "{repaired}");
        assert!(
            repaired.contains("<!-- no-pending-capture -->"),
            "the live authority keeps its transient marker until normal closeout cleanup: {repaired}"
        );
        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(head.status.success());
        let head = String::from_utf8(head.stdout).unwrap();
        assert!(
            !head.contains("<!-- no-pending-capture -->"),
            "the committed projection applies normal commit-time transient cleanup: {head}"
        );
        assert_eq!(
            head,
            agent_doc_git_io::transaction::normalize_session_document_content(&repaired)
        );
        assert!(
            agent_doc_archive_io::dangling_response_references(&doc, &repaired)
                .unwrap()
                .is_empty()
        );
        assert!(
            !detach_and_commit_orphaned_queue_response_projections(&doc)
                .expect("the repair is idempotent")
        );
    }

    #[test]
    fn committed_duplicate_queue_response_projections_are_canonicalized() {
        const RESPONSE_ID: &str = "[#r-0123456789ab]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let document = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~canonical~~ — auto-struck: response: {0}\n",
                "  - **Response {0}**\n",
                "    - **Timestamp:** 2026-11-01T03:40:12.000Z\n",
                "    - **Summary:** Shared result.\n",
                "- ~~duplicate~~ — auto-struck: response: {0}\n",
                "  - **Response {0}**\n",
                "    - **Timestamp:** 2026-11-01T03:40:12.000Z\n",
                "    - **Summary:** Shared result.\n",
                "    - **Choices:**\n",
                "      - **keep**: Keep the result.\n",
                "        - Operator-authored descendant survives.\n",
                "<!-- /agent:queue -->\n",
            ),
            RESPONSE_ID,
        );
        th::commit_file(
            root,
            "session.md",
            &document,
            "committed duplicate projections",
        );
        let doc = root.join("session.md");

        assert!(
            canonicalize_and_commit_duplicate_queue_response_projections(&doc)
                .expect("the historical duplicate projection should migrate")
        );
        let repaired = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            repaired
                .matches(&format!("- **Response {RESPONSE_ID}**"))
                .count(),
            1,
            "{repaired}"
        );
        assert_eq!(
            repaired
                .matches(&format!("- **Closed by:** {RESPONSE_ID}"))
                .count(),
            1,
            "{repaired}"
        );
        assert_eq!(repaired.matches("Shared result.").count(), 1, "{repaired}");
        // The kept operator row moves up to sit directly under the backlink.
        assert!(
            repaired.contains(&format!(
                "  - **Closed by:** {RESPONSE_ID}\n    - Operator-authored descendant survives.\n"
            )),
            "{repaired}"
        );
        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(head.stdout).unwrap(), repaired);
        let message = Command::new("git")
            .current_dir(root)
            .args(["log", "-1", "--format=%B"])
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&message.stdout);
        assert!(
            message.contains("canonicalize duplicate queue response projections")
                && message.contains("Agent-Doc-Response: r-0123456789ab"),
            "{message}"
        );
        assert!(
            !canonicalize_and_commit_duplicate_queue_response_projections(&doc)
                .expect("the migration should be idempotent")
        );
    }

    #[test]
    fn committed_duplicate_projection_repair_preserves_newer_authority_changes() {
        const RESPONSE_ID: &str = "[#r-0123456789ab]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let document = format!(
            concat!(
                "Operator content.\n",
                "<!-- agent:queue -->\n",
                "- ~~canonical~~ — auto-struck: response: {0}\n",
                "  - **Response {0}**\n",
                "    - **Summary:** Shared result.\n",
                "- ~~duplicate~~ — auto-struck: response: {0}\n",
                "  - **Response {0}**\n",
                "    - **Summary:** Shared result.\n",
                "<!-- /agent:queue -->\n",
            ),
            RESPONSE_ID,
        );
        th::commit_file(
            root,
            "session.md",
            &document,
            "committed duplicate projections",
        );
        let doc = root.join("session.md");
        let newer_authority = document.replace(
            "Operator content.",
            "Operator content updated.\n<!-- no-pending-capture -->",
        );
        fs::write(&doc, &newer_authority).unwrap();

        assert!(
            canonicalize_and_commit_duplicate_queue_response_projections(&doc)
                .expect("the committed duplicates should migrate over current authority")
        );
        let repaired = fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains("Operator content updated.\n"),
            "{repaired}"
        );
        assert!(
            repaired.contains("<!-- no-pending-capture -->"),
            "the live authority keeps its transient marker until normal closeout cleanup: {repaired}"
        );
        assert_eq!(
            repaired
                .matches(&format!("- **Response {RESPONSE_ID}**"))
                .count(),
            1,
            "{repaired}"
        );
        assert_eq!(
            repaired
                .matches(&format!("- **Closed by:** {RESPONSE_ID}"))
                .count(),
            1,
            "{repaired}"
        );
        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        let head = String::from_utf8(head.stdout).unwrap();
        assert!(
            !head.contains("<!-- no-pending-capture -->"),
            "the committed projection applies normal commit-time transient cleanup: {head}"
        );
        assert_eq!(
            head,
            agent_doc_git_io::transaction::normalize_session_document_content(&repaired)
        );
    }

    #[test]
    fn orphaned_projection_under_open_queue_work_is_not_detached() {
        const STALE: &str = "[#r-fedcba987654]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let document = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- open prompt\n",
                "  - **Response {stale}**\n",
                "    - **Timestamp:** 2026-11-01T03:40:12.000Z\n",
                "<!-- /agent:queue -->\n",
            ),
            stale = STALE,
        );
        th::commit_file(
            root,
            "session.md",
            &document,
            "committed open queue projection",
        );
        let doc = root.join("session.md");

        assert!(
            !detach_and_commit_orphaned_queue_response_projections(&doc)
                .expect("open work is not an eligible detach target")
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), document);
    }

    #[test]
    fn decision_pinned_orphaned_queue_projection_is_not_detached() {
        const PINNED: &str = "[#r-123456789abc]";
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let document = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~answered decision prompt~~ — auto-struck: response: {pinned}\n",
                "<!-- /agent:queue -->\n",
            ),
            pinned = PINNED,
        );
        th::commit_file(
            root,
            "session.md",
            &document,
            "committed pinned queue projection",
        );
        let decision = agent_doc_decision_io::DecisionRecord {
            id: "DEC-pinned-response".to_string(),
            state: agent_doc_decision_io::DecisionState::Accepted,
            decision: "Keep the response evidence pinned.".to_string(),
            rationale: "The decision still depends on it.".to_string(),
            evidence_response_ids: vec![PINNED.to_string()],
            updated_at: "2026-11-01T03:40:12Z".to_string(),
            supersedes: Vec::new(),
        };
        fs::write(
            root.join(agent_doc_decision_io::REGISTRY_FILE),
            agent_doc_decision_io::render_registry(&agent_doc_decision_io::Registry {
                records: std::collections::BTreeMap::from([(decision.id.clone(), decision)]),
            }),
        )
        .unwrap();
        let doc = root.join("session.md");

        assert!(
            !detach_and_commit_orphaned_queue_response_projections(&doc)
                .expect("decision evidence is never an automatic detach target")
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), document);
    }

    #[test]
    fn replay_canonicalization_commit_uses_capture_scoped_head_proof() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let baseline = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- agent:boundary:abc -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let captured = concat!(
            "Recovered the retained shell.\n\n",
            "### Re: viewport repair — gpt-5\n\n",
            "Restored the owned pane.\n\n",
            "- Expected focus is `%27`.\n",
            "- Active focus is `%27`.\n",
        );
        let duplicated = baseline.replace(
            "<!-- agent:boundary:abc -->",
            &format!(
                concat!(
                    "{captured}\n",
                    "Recovered the retained shell.\n\n",
                    "- Expected focus is `%27`.\n",
                    "- Active focus is `%27`.\n\n",
                    "### Re: viewport repair — gpt-5\n\n",
                    "Restored the owned pane.\n",
                    "Recovered the retained shell.\n\n",
                    "{captured}",
                    "<!-- agent:boundary:latest -->",
                ),
                captured = captured,
            ),
        );
        th::commit_file(root, "session.md", &duplicated, "add captured replay");
        let doc = root.join("session.md");
        agent_doc_capture_io::capture_response_with_current_content_and_intent(
            &doc, captured, baseline, None,
        )
        .unwrap();
        let repaired =
        agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication_for_file(
            &doc,
            &duplicated,
            "test_commit_capture_scoped_head_proof",
        )
        .unwrap()
        .expect("capture-scoped evidence must prove the replay repair");
        assert_ne!(
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication(
                &duplicated
            )
            .as_deref(),
            Some(repaired.as_str()),
            "the fixture must require file-scoped capture evidence"
        );
        fs::write(&doc, &repaired).unwrap();

        assert!(
            commit_proven_response_replay_canonicalization(&doc)
                .expect("capture-scoped replay repair should commit")
        );
        let session_head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&session_head.stdout), repaired);
    }

    const SEPARATOR_BASELINE: &str = concat!(
        "---\nagent_doc_format: template\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ operator prompt\n\n",
        "### Re: recovered response\n\n",
        "Earlier recovered body.\n\n",
        "<!-- agent:boundary:abc -->\n",
        "<!-- /agent:exchange -->\n",
    );
    const SEPARATOR_CAPTURED: &str = concat!(
        "### Re: recovered response\n\n",
        "The cycle is committed.\n\n",
        "Should the PR path proceed, or remain on hold?\n",
    );
    const SEPARATOR_FOLLOWING: &str = concat!(
        "### Re: Subagent completed: `subagent:x` — agent-doc\n\n",
        "> **Subagent response:**\n",
        ">\n",
        "> Done.\n",
    );

    /// Live game-sessions.md wedge: committed HEAD holds one canonical copy of
    /// the retained capture (plus an earlier same-topic response the baseline
    /// accounts for) and a blank line before the next node. Session-check kept
    /// re-deriving a "replay repair" from that HEAD that only deleted the blank
    /// line, then refused to commit it because the glued closing question
    /// canonicalizes to an answered `❯` prompt. A HEAD with no replay must not
    /// produce a pending replay repair at all.
    #[test]
    fn replay_canonicalization_ignores_single_captured_copy_with_trailing_separator() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let head = SEPARATOR_BASELINE.replace(
            "<!-- agent:boundary:abc -->",
            &format!("{SEPARATOR_CAPTURED}\n{SEPARATOR_FOLLOWING}<!-- agent:boundary:latest -->"),
        );
        th::commit_file(root, "session.md", &head, "add captured response");
        let doc = root.join("session.md");
        agent_doc_capture_io::capture_response_with_current_content_and_intent(
            &doc,
            SEPARATOR_CAPTURED,
            SEPARATOR_BASELINE,
            None,
        )
        .unwrap();
        // Editor authority moved on with operator edits; HEAD is still clean.
        let authority = format!(
            "{head}\n## Notes <!-- agent:notes -->\noperator note\n<!-- /agent:notes -->\n"
        );
        fs::write(&doc, &authority).unwrap();
        assert_eq!(
            agent_doc_git_io::transaction::normalize_session_document_content(&head),
            head,
            "fixture HEAD must already be a clean commit surface"
        );

        let candidate =
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication_for_file(
                &doc,
                &head,
                "test_single_captured_copy_head_proof",
            )
            .unwrap();
        assert!(
            candidate
                .as_deref()
                .is_none_or(|candidate| candidate == head),
            "a HEAD without a replay must not yield a repair candidate: {candidate:?}"
        );
        let current_candidate =
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication_for_file(
                &doc,
                &authority,
                "test_single_captured_copy_authority",
            )
            .unwrap();
        assert!(
            current_candidate
                .as_deref()
                .is_none_or(|candidate| candidate == authority),
            "the editor authority must not be self-healed either: {current_candidate:?}"
        );
    }

    /// A genuine replay followed by another exchange node must still collapse,
    /// and the collapsed response must keep its separator so the repair crosses
    /// the commit-surface guard instead of being refused as transient artifacts.
    #[test]
    fn replay_canonicalization_commit_keeps_separator_before_following_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let duplicated = SEPARATOR_BASELINE.replace(
            "<!-- agent:boundary:abc -->",
            &format!(
                "{SEPARATOR_CAPTURED}\n{SEPARATOR_CAPTURED}\n{SEPARATOR_FOLLOWING}<!-- agent:boundary:latest -->"
            ),
        );
        th::commit_file(root, "session.md", &duplicated, "add captured replay");
        let doc = root.join("session.md");
        agent_doc_capture_io::capture_response_with_current_content_and_intent(
            &doc,
            SEPARATOR_CAPTURED,
            SEPARATOR_BASELINE,
            None,
        )
        .unwrap();
        let repaired =
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication_for_file(
                &doc,
                &duplicated,
                "test_separator_replay_head_proof",
            )
            .unwrap()
            .expect("capture-scoped evidence must prove the replay repair");
        assert_eq!(repaired.matches("The cycle is committed.").count(), 1);
        assert!(
            repaired.contains(&format!(
                "Should the PR path proceed, or remain on hold?\n\n{SEPARATOR_FOLLOWING}"
            )),
            "{repaired}"
        );
        fs::write(&doc, &repaired).unwrap();

        assert!(
            commit_proven_response_replay_canonicalization(&doc)
                .expect("the separator-preserving replay repair must commit")
        );
        let session_head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&session_head.stdout), repaired);
    }

    #[test]
    fn replay_canonicalization_commit_preserves_a_concurrent_operator_cut() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        th::init_repo(root);
        let duplicated = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n\n",
            "### Re: retained topic — gpt-5\n\nRetained response.\n\n",
            "### Re: intervening topic — gpt-5\n\nIntervening response.\n\n",
            "### Re: retained topic — gpt-5\n\n",
            "### Re: latest topic — gpt-5\n\nLatest response.\n",
            "<!-- agent:boundary:latest -->\n",
            "<!-- /agent:exchange -->\n",
            "\n<!-- agent:queue preset=\"#build\" priority go -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        let repaired =
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication(
                duplicated,
            )
            .expect("fixture must be a losslessly repairable replay");
        th::commit_file(root, "session.md", duplicated, "add replayed session");
        let doc = root.join("session.md");
        let operator_cut = repaired.replace("preset=\"#build\"", "preset=\"#verify\"");
        fs::write(&doc, &operator_cut).unwrap();

        assert!(
            commit_proven_response_replay_canonicalization(&doc)
                .expect("the narrow repair commit must not absorb or reject a concurrent edit")
        );

        let session_head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&session_head.stdout), repaired);
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            operator_cut,
            "the operator cut remains in the worktree for its own cycle"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(repaired.as_str()),
            "the committed repair, not the concurrent edit, becomes the baseline"
        );
    }

    #[test]
    fn reposition_boundary_to_end_basic() {
        let content = "<!-- agent:exchange patch=append -->\nResponse.\n<!-- agent:boundary:abc123 -->\nUser prompt.\n<!-- /agent:exchange -->\n";
        let result = agent_doc_template::reposition_boundary_to_end(content);
        // Boundary should be after user prompt, before close tag
        assert!(result.contains("User prompt.\n<!-- agent:boundary:"));
        assert!(result.contains("-->\n<!-- /agent:exchange -->"));
        // Old boundary consumed
        assert!(!result.contains("abc123"));
    }
    #[test]
    fn reposition_boundary_no_exchange() {
        let content = "# No exchange component\nJust text.\n";
        let result = agent_doc_template::reposition_boundary_to_end(content);
        // Should return unchanged if no exchange
        assert_eq!(result.trim(), content.trim());
    }
    #[test]
    fn reposition_boundary_preserves_user_edits() {
        let content = "<!-- agent:exchange patch=append -->\n### Re: Answer\nAgent response.\n<!-- agent:boundary:old-id -->\nUser's new prompt here.\nMore user text.\n<!-- /agent:exchange -->\n";
        let result = agent_doc_template::reposition_boundary_to_end(content);
        assert!(
            result.contains("User's new prompt here."),
            "user edit must be preserved"
        );
        assert!(
            result.contains("More user text."),
            "user edit must be preserved"
        );
        let boundary_pos = result.find("<!-- agent:boundary:").unwrap();
        let user_pos = result.find("User's new prompt here.").unwrap();
        assert!(boundary_pos > user_pos, "boundary must be after user text");
    }
    #[test]
    fn reposition_boundary_cleans_multiple_stale() {
        // Simulate a document with multiple stale boundary markers
        let content = "<!-- agent:exchange patch=append -->\n\
            First response.\n\
            <!-- agent:boundary:aaa111 -->\n\
            Second response.\n\
            <!-- agent:boundary:bbb222 -->\n\
            User prompt.\n\
            <!-- /agent:exchange -->\n";
        let result = agent_doc_template::reposition_boundary_to_end(content);
        // All old boundaries should be removed
        assert!(
            !result.contains("aaa111"),
            "first stale boundary must be removed"
        );
        assert!(
            !result.contains("bbb222"),
            "second stale boundary must be removed"
        );
        // Exactly one fresh boundary should exist
        let boundary_count = result.matches("<!-- agent:boundary:").count();
        assert_eq!(
            boundary_count, 1,
            "exactly one boundary marker should remain"
        );
        // The single boundary should be after user prompt
        let boundary_pos = result.find("<!-- agent:boundary:").unwrap();
        let user_pos = result.find("User prompt.").unwrap();
        assert!(boundary_pos > user_pos, "boundary must be after user text");
    }
    #[test]
    fn is_stale_baseline_write_path_user_edits_in_baseline_not_stale() {
        // Write path: baseline has user edits appended, snapshot is the committed state.
        // is_stale_baseline(baseline_with_edits, snapshot) should be FALSE
        // because the baseline's exchange CONTAINS the snapshot's exchange content.
        let snapshot = "<!-- agent:exchange patch=append -->\n\
            ### Re: Response\n\
            Agent response text.\n\
            <!-- /agent:exchange -->\n";
        let baseline_with_user_edits = "<!-- agent:exchange patch=append -->\n\
            ### Re: Response\n\
            Agent response text.\n\
            Implement agent-kit changes.\n\
            Implement updates to agent-doc.\n\
            <!-- /agent:exchange -->\n";

        assert!(
            !agent_doc_template::stale_baseline::is_stale_baseline(
                baseline_with_user_edits,
                snapshot
            ),
            "baseline with user edits should NOT be stale (it contains snapshot content)"
        );
    }
    #[test]
    fn is_stale_baseline_write_path_stale_baseline_detected() {
        // Write path: baseline is from before the last agent response.
        // is_stale_baseline(old_baseline, current_snapshot) should be TRUE.
        let current_snapshot = "<!-- agent:exchange patch=append -->\n\
            ### Re: Response 1\n\
            First response.\n\
            ### Re: Response 2\n\
            Second response.\n\
            <!-- /agent:exchange -->\n";
        let old_baseline = "<!-- agent:exchange patch=append -->\n\
            ### Re: Response 1\n\
            First response.\n\
            <!-- /agent:exchange -->\n";

        assert!(
            agent_doc_template::stale_baseline::is_stale_baseline(old_baseline, current_snapshot),
            "baseline missing committed response should be stale"
        );
    }
    #[test]
    fn is_in_git_repo_true_inside_repo() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("doc.md");
        fs::write(&doc, "# test\n").unwrap();

        assert!(
            agent_doc_git_io::status::is_in_git_repo(&doc),
            "file inside git repo should return true"
        );
    }
    #[test]
    fn is_in_git_repo_false_outside_repo() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let doc = dir.path().join("doc.md");
        fs::write(&doc, "# test\n").unwrap();

        assert!(
            !agent_doc_git_io::status::is_in_git_repo(&doc),
            "file outside git repo should return false"
        );
    }
    #[test]
    fn write_commit_lifecycle() {
        // Full lifecycle: git repo + snapshot + commit → verify commit in log.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        // Set up git repo
        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        // Create and commit an initial file so HEAD exists
        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        // Create a document at its state before response capture and commit it.
        let doc = root.join("session.md");
        let initial_content = "---\nagent_doc_session: test\n---\n\n## User\n\nHello\n\n";
        fs::write(&doc, initial_content).unwrap();

        // Stage + initial commit so the file is tracked
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // Simulate a write cycle landing a new response: update both the
        // working tree and the snapshot with the post-response content so
        // commit staging has something to commit.
        let post_response = "---\nagent_doc_session: test\n---\n\n## User\n\nHello\n\n## Assistant\n\nResponse\n\n## User\n\n";
        fs::write(&doc, post_response).unwrap();

        let snap_path = agent_doc_fs::snapshot_path_for(&doc).unwrap();
        let snap_abs = root.join(&snap_path);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, post_response).unwrap();

        // Now call commit (simulating what --commit does after write)
        commit(&doc).expect("commit should succeed");

        // Verify a new commit exists with the agent-doc message
        let log = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline", "-3"])
            .output()
            .unwrap();
        let log_str = String::from_utf8_lossy(&log.stdout);
        assert!(
            log_str.contains("agent-doc(session):"),
            "git log should contain agent-doc commit, got:\n{log_str}"
        );
    }
    #[test]
    fn commit_retries_full_transaction_when_stage_hits_index_lock() {
        use std::fs;
        use std::thread;
        use std::time::Duration;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let initial = "---\nagent_doc_session: test\n---\n\n## User\n\nHello\n\n";
        fs::write(&doc, initial).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let updated =
            "---\nagent_doc_session: test\n---\n\n## User\n\nHello\n\n## Assistant\n\nFixed.\n\n";
        fs::write(&doc, updated).unwrap();
        let snap_dir = root.join(".agent-doc/snapshots");
        fs::create_dir_all(&snap_dir).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            updated,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let index_lock = root.join(".git/index.lock");
        fs::write(&index_lock, "held").unwrap();

        let remover = thread::spawn({
            let index_lock = index_lock.clone();
            move || {
                thread::sleep(Duration::from_millis(200));
                fs::remove_file(index_lock).unwrap();
            }
        });

        let did_commit = commit(&doc).expect("commit should retry until index.lock clears");
        remover.join().unwrap();

        assert!(
            did_commit,
            "commit should create a git commit after retrying"
        );
        let log = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline", "-2"])
            .output()
            .unwrap();
        let log_str = String::from_utf8_lossy(&log.stdout);
        assert!(
            log_str.contains("agent-doc(session):"),
            "git log should contain the retried agent-doc commit, got:\n{log_str}"
        );
    }
    #[test]
    fn commit_succeeds_when_no_lock_contention() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let content =
            "---\nagent_doc_session: test\n---\n\n## Assistant\n\nResponse\n\n## User\n\n";
        fs::write(&doc, content).unwrap();
        let snap_path = agent_doc_fs::snapshot_path_for(&doc).unwrap();
        let snap_abs = root.join(&snap_path);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, content).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // No lock present — commit should succeed on first try
        let result = commit(&doc);
        assert!(
            result.is_ok(),
            "commit without lock should succeed: {:?}",
            result.err()
        );
    }
    #[test]
    fn commit_staged_blob_has_no_head_markers() {
        // Regression for bug #dsng: (HEAD) is a working-tree-only marker and
        // must never appear in the committed blob. If it does, the next
        // cycle's reposition produces a phantom "strip (HEAD)" diff on
        // prior-cycle headings the user is editing.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        // Initial doc + snapshot, tracked cleanly (no HEAD markers yet).
        let doc = root.join("session.md");
        let initial = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        fs::write(&doc, initial).unwrap();
        let snap_path = agent_doc_fs::snapshot_path_for(&doc).unwrap();
        let snap_abs = root.join(&snap_path);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, initial).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // Simulate a write cycle: snapshot has a new response whose heading
        // still carries a transient `(HEAD)` marker.
        let cycle1 = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: older\nold body\n\n### Re: newer (HEAD)\nnew body\n<!-- /agent:exchange -->\n";
        fs::write(&doc, cycle1).unwrap();
        fs::write(&snap_abs, cycle1).unwrap();

        commit(&doc).expect("commit should succeed");

        // Assert the committed blob has ZERO `(HEAD)` occurrences.
        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let blob = String::from_utf8_lossy(&show.stdout);
        assert!(
            !blob.contains("(HEAD)"),
            "committed blob must not contain (HEAD); got:\n{blob}"
        );
        assert!(
            blob.contains("### Re: newer\n"),
            "committed blob should contain the clean new heading; got:\n{blob}"
        );
        assert!(
            blob.contains("### Re: older\n"),
            "committed blob should still contain the older heading; got:\n{blob}"
        );

        // Post-commit cleanup now converges the working tree back to committed
        // HEAD when the only remaining drift is agent-owned transient churn.
        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains("### Re: newer\n"),
            "working tree should keep the clean newest heading after closeout; got:\n{working}"
        );
        assert_eq!(
            working.matches("(HEAD)").count(),
            0,
            "working tree should not retain transient head markers after closeout; got:\n{working}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("### Re: newer\n"),
            "snapshot should keep the clean heading; got:\n{snap}"
        );
        assert!(
            snap.matches("(HEAD)").count() == 0,
            "snapshot should not retain transient head markers; got:\n{snap}"
        );
    }
    #[test]
    fn reposition_collapses_snapshot_boundaries_even_during_active_run() {
        // Regression for #boundaryaccum1: a wedged finalize leaves a
        // retained response intent in the ledger, and the response lands via a direct
        // commit. The active-run guard must scope ONLY the working-tree rewrite
        // — the binary-owned snapshot collapse must still run, so the
        // staged/committed blob always carries exactly one boundary and a
        // boundary can no longer accrete per wedged cycle.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        init_repo(root);

        let doc = root.join("session.md");
        // Snapshot carries THREE scattered stale boundaries, as a wedged
        // multi-cycle drain would leave them.
        let multi = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange -->\n\
            ### Re: one\nbody one\n\
            <!-- agent:boundary:aaa111 -->\n\
            ### Re: two\nbody two\n\
            <!-- agent:boundary:bbb222 -->\n\
            User prompt.\n\
            <!-- agent:boundary:ccc333 -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, multi).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            multi,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Simulate an active run through its retained response intent.
        agent_doc_cycle_state_io::start_preflight(&doc, Some(multi), Some(multi)).unwrap();
        agent_doc_repair_io::pending::save_pending(&doc, "in-flight").unwrap();

        agent_doc_git_io::boundary_reposition::reposition_boundary_in_snapshot(
            &agent_doc_commit_io::BOUNDARY_REPOSITION_EFFECTS,
            &doc,
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        let count = snap
            .matches(agent_doc_element_boundary::boundary::BOUNDARY_PREFIX)
            .count();
        assert_eq!(
            count, 1,
            "snapshot must collapse to exactly one boundary even during an active run; got {count}:\n{snap}"
        );
    }
    #[test]
    fn commit_skips_ignored_untracked_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        commit_file(
            root,
            ".gitignore",
            "scratch/\n.agent-doc/\n",
            "ignore scratch",
        );

        let doc = root.join("scratch/session.md");
        let content = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: ignored\nbody\n<!-- /agent:exchange -->\n";
        fs::create_dir_all(doc.parent().unwrap()).unwrap();
        fs::write(&doc, content).unwrap();
        let snap_path = agent_doc_fs::snapshot_path_for(&doc).unwrap();
        let snap_abs = root.join(&snap_path);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, content).unwrap();

        let did_commit = commit(&doc).expect("ignored path should be skipped without panicking");
        assert!(
            !did_commit,
            "ignored untracked document must not create an agent-doc commit"
        );

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:scratch/session.md"])
            .output()
            .unwrap();
        assert!(
            !show.status.success(),
            "ignored untracked document must not be present in HEAD"
        );

        let listed = Command::new("git")
            .current_dir(root)
            .args(["ls-files", "--", "scratch/session.md"])
            .output()
            .unwrap();
        assert!(
            listed.stdout.is_empty(),
            "ignored untracked document must not be staged/tracked"
        );
    }
    /// `#splicectlcommit` fixture: an ignored scratch directory with one session
    /// document and an open cycle, so the commit's ignored-path refusal has a
    /// cycle to close.
    fn ignored_session_doc_with_open_cycle(
        root: &Path,
        frontmatter_extra: &str,
    ) -> (PathBuf, String) {
        init_repo(root);
        commit_file(
            root,
            ".gitignore",
            "scratch/\n.agent-doc/\n",
            "ignore scratch",
        );
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("scratch/session.md");
        let content = format!(
            "---\nagent_doc_session: test\n{frontmatter_extra}---\n\n<!-- agent:exchange -->\n### Re: ignored\nbody\n<!-- /agent:exchange -->\n"
        );
        fs::create_dir_all(doc.parent().unwrap()).unwrap();
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content)).unwrap();
        (doc, content)
    }

    fn ops_log_text(root: &Path) -> String {
        fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap_or_default()
    }

    fn assert_not_staged_or_committed(root: &Path) {
        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:scratch/session.md"])
            .output()
            .unwrap();
        assert!(
            !show.status.success(),
            "ignored document must not reach HEAD"
        );
        let listed = Command::new("git")
            .current_dir(root)
            .args(["ls-files", "--", "scratch/session.md"])
            .output()
            .unwrap();
        assert!(
            listed.stdout.is_empty(),
            "ignored document must not be staged"
        );
    }

    #[test]
    fn controller_commit_of_declared_scratch_ignored_doc_is_a_clean_skip() {
        // `#splicectlcommit`: with a live editor attached, `write --commit`
        // hands the commit to the project controller, which runs
        // `commit_document_in_controller` with ITS environment against the
        // product repo. A declared scratch document that the product repo
        // ignores must close there as a clean skip: no staging, no
        // `commit_error`, and a terminal cycle — never a stranded wait.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let (doc, _) = ignored_session_doc_with_open_cycle(root, "agent_doc_scratch: true\n");

        let outcome = agent_doc_commit_io::commit_document_in_controller(&doc, false)
            .expect("a declared scratch skip is not an error");
        assert!(!outcome.did_commit);
        assert_not_staged_or_committed(root);

        let log = ops_log_text(root);
        assert!(
            log.contains("commit_skipped_ignored_scratch") && log.contains("outcome=clean_skip"),
            "the skip must leave its own clean receipt:\n{log}"
        );
        assert!(
            !log.contains("commit_error"),
            "a declared scratch skip must not log commit_error:\n{log}"
        );
        assert!(
            !log.contains("commit_skipped_ignored_path"),
            "the strict refusal receipt belongs to undeclared documents only:\n{log}"
        );
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .unwrap();
        assert!(
            state.closed_by_ignored_path_refusal(),
            "the cycle must close as commit_refused_ignored_path, not stay open: {} / {}",
            state.phase.as_str(),
            state.last_event
        );
    }

    #[test]
    fn controller_commit_of_undeclared_ignored_doc_is_still_refused() {
        // `#splicectlcommit` guard: only the explicit declaration changes the
        // receipt. A normal session document that happens to be ignored keeps
        // the strict refusal (`commit_skipped_ignored_path` + `commit_error`)
        // and is never staged.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let (doc, _) = ignored_session_doc_with_open_cycle(root, "");

        let outcome = agent_doc_commit_io::commit_document_in_controller(&doc, false).unwrap();
        assert!(!outcome.did_commit);
        assert_not_staged_or_committed(root);

        let log = ops_log_text(root);
        assert!(
            log.contains("commit_skipped_ignored_path"),
            "the strict refusal receipt must remain:\n{log}"
        );
        assert!(
            log.contains("commit_error")
                && log.contains("refusing to commit ignored untracked path"),
            "an undeclared ignored document must still report the refusal as commit_error:\n{log}"
        );
        assert!(!log.contains("commit_skipped_ignored_scratch"), "{log}");
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .unwrap();
        assert!(state.closed_by_ignored_path_refusal());
    }

    #[test]
    fn fenced_ignored_path_refusal_cannot_promote_after_owner_loss() {
        let _env = agent_doc_test_support::env_lock();
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let (doc, _) = ignored_session_doc_with_open_cycle(root, "agent_doc_scratch: true\n");
        let cycle = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .expect("open ignored-path cycle");
        let claim = agent_doc_controller_io::project_controller::claim_closeout_owner_guard_for_file(
            &doc,
            agent_doc_controller_io::project_controller::CloseoutOwnerClaimRequest {
                expected_cycle_id: Some(cycle.cycle_id.clone()),
                owner_id: agent_doc_controller_io::project_controller::new_closeout_owner_id(
                    "ignored-path-test",
                ),
                owner_pid: std::process::id(),
                role: agent_doc_controller_io::project_controller::CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME.into(),
                now_secs: 1,
                lease_secs: agent_doc_controller_io::project_controller::CLOSEOUT_OWNER_LEASE_SECS,
                allow_dead_owner_takeover: true,
            },
        )
        .unwrap();
        let agent_doc_controller_io::project_controller::CloseoutOwnerGuardClaimOutcome::Acquired(
            guard,
        ) = claim
        else {
            panic!("ignored-path test must acquire the closeout owner");
        };
        let marker = root.join("ignored-path-fence.marker");
        let release = root.join("ignored-path-fence.release");
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_FILE", &doc);
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_READY",
                &marker,
            );
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_RELEASE",
                &release,
            );
        }
        let commit_doc = doc.clone();
        let attempt = std::thread::spawn(move || {
            agent_doc_commit_io::commit_under_closeout_owner(&commit_doc, guard.capability())
        });
        let started = std::time::Instant::now();
        while !marker.exists() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "ignored-path fence barrier was not reached"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CAPTURED_RESUME_FORCE_LEASE_LOST_FILE", &doc);
        }
        fs::write(&release, b"release").unwrap();
        assert!(
            attempt.join().unwrap().is_err(),
            "lost owner must fail before ignored-path abandonment"
        );
        assert!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("retained ignored-path cycle")
                .is_open(),
            "stale ignored-path transaction must perform zero terminal promotion"
        );
        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_FILE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_READY");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_RELEASE");
            std::env::remove_var("AGENT_DOC_TEST_CAPTURED_RESUME_FORCE_LEASE_LOST_FILE");
        }
        let successor = agent_doc_controller_io::project_controller::claim_closeout_owner_guard_for_file(
            &doc,
            agent_doc_controller_io::project_controller::CloseoutOwnerClaimRequest {
                expected_cycle_id: Some(cycle.cycle_id),
                owner_id: agent_doc_controller_io::project_controller::new_closeout_owner_id(
                    "ignored-path-successor",
                ),
                owner_pid: std::process::id(),
                role: agent_doc_controller_io::project_controller::CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME.into(),
                now_secs: 2,
                lease_secs: agent_doc_controller_io::project_controller::CLOSEOUT_OWNER_LEASE_SECS,
                allow_dead_owner_takeover: true,
            },
        )
        .unwrap();
        let agent_doc_controller_io::project_controller::CloseoutOwnerGuardClaimOutcome::Acquired(
            successor,
        ) = successor
        else {
            panic!("successor must acquire ignored-path closeout");
        };
        let _ = agent_doc_commit_io::commit_under_closeout_owner(&doc, successor.capability());
        assert!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("successor terminal cycle")
                .closed_by_ignored_path_refusal()
        );
    }

    #[test]
    fn declared_scratch_doc_that_is_not_ignored_commits_normally() {
        // The declaration never skips a commit by itself: only an untracked
        // path `.gitignore` matches is skipped.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        init_repo(root);
        commit_file(root, ".gitignore", ".agent-doc/\n", "ignore state");
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("notes/session.md");
        let content = "---\nagent_doc_session: test\nagent_doc_scratch: true\n---\n\n<!-- agent:exchange -->\n### Re: tracked\nbody\n<!-- /agent:exchange -->\n";
        fs::create_dir_all(doc.parent().unwrap()).unwrap();
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(
            commit(&doc).unwrap(),
            "a non-ignored scratch document must commit"
        );
        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:notes/session.md"])
            .output()
            .unwrap();
        assert!(show.status.success());
        assert!(!ops_log_text(root).contains("commit_skipped_ignored_scratch"));
    }

    #[test]
    fn commit_staged_blob_restores_answered_prompt_prefixes() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let initial = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        fs::write(&doc, initial).unwrap();
        let snap_path = agent_doc_fs::snapshot_path_for(&doc).unwrap();
        let snap_abs = root.join(&snap_path);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, initial).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let cycle = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: older\nold body\n\nPlease restart Codex and deploy the 503 fixes again.\n### Re: retry production deploy — gpt-5\nNo state change.\n<!-- /agent:exchange -->\n";
        fs::write(&doc, cycle).unwrap();
        fs::write(&snap_abs, cycle).unwrap();

        commit(&doc).expect("commit should canonicalize answered prompt prefixes");

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let blob = String::from_utf8_lossy(&show.stdout);
        assert!(
            blob.contains("❯ Please restart Codex and deploy the 503 fixes again.\n"),
            "committed blob should preserve the user prompt prefix:\n{blob}"
        );
        assert!(
            !blob.contains("\nPlease restart Codex and deploy the 503 fixes again.\n"),
            "committed blob must not keep the bare prompt line:\n{blob}"
        );

        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains("❯ Please restart Codex and deploy the 503 fixes again.\n"),
            "working tree should preserve the user prompt prefix after closeout:\n{working}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("❯ Please restart Codex and deploy the 503 fixes again.\n"),
            "snapshot should preserve the user prompt prefix after closeout:\n{snap}"
        );
    }
    #[test]
    fn commit_does_not_prefix_prior_response_tail_before_answered_prompt() {
        use std::fs;
        use std::process::Command;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        Command::new("git")
            .current_dir(root)
            .args(["init", "-q"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test User"])
            .output()
            .unwrap();
        fs::write(root.join(".gitignore"), ".agent-doc/\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", ".gitignore"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let cycle = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: prior — gpt-5\n\nCommit / push:\n- `src/agent-doc`: `abc1234` pushed to `origin/main`\n\nI did not create a superproject gitlink commit because the workspace root already had unrelated dirty changes outside this fix.\n\nThere were no actionable follow-up items to capture.\ndo [#tailpatch]. spec-test-build-install-commit-push\n### Re: `#tailpatch` closeout-gap plan — gpt-5\n\nPlan refreshed.\n<!-- /agent:exchange -->\n";
        fs::write(&doc, cycle).unwrap();
        let snap_path = agent_doc_fs::snapshot_path_for(&doc).unwrap();
        let snap_abs = root.join(&snap_path);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, cycle).unwrap();

        commit(&doc).expect("commit should keep prior response tail unprefixed");

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let blob = String::from_utf8_lossy(&show.stdout);
        assert!(
            blob.contains(
                "\nThere were no actionable follow-up items to capture.\n❯ do [#tailpatch]. spec-test-build-install-commit-push\n"
            ),
            "assistant tail must stay bare while the real prompt is prefixed:\n{blob}"
        );
        assert!(
            !blob.contains("\n❯ There were no actionable follow-up items to capture.\n"),
            "assistant tail must not be rewritten as a prompt:\n{blob}"
        );
    }
    #[test]
    fn commit_blocks_out_of_band_exchange_and_pending_mutation() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:oldid -->\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:pending -->\n\
            - [ ] [#a1b2] existing\n\
            <!-- /agent:pending -->\n";
        fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let file = "---\nagent: codex\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer (HEAD)\n\
            new body\n\
            <!-- agent:boundary:newid -->\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:pending -->\n\
            - [ ] [#c3d4] new pending\n\
            - [ ] [#a1b2] existing\n\
            <!-- /agent:pending -->\n";
        fs::write(&doc, file).unwrap();

        let err = commit(&doc).expect_err("typed pending mutations should fail closed");
        let message = err.to_string();
        assert!(
            message.contains("direct response patchback without agent-doc cycle"),
            "error should explain the blocked bypassed patchback:\n{message}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, snapshot, "snapshot must remain unchanged on failure");
    }
    #[test]
    fn commit_does_not_absorb_out_of_band_user_prompt() {
        for per_component in [false, true] {
            for old_capture in [false, true] {
                for prompt in [
                    "❯ follow-up question",
                    "❯ older follow-up question",
                    "Can you answer this follow-up question?\n```text\nexample context\n```",
                ] {
                    assert_unanswered_prompt_preserved(per_component, old_capture, prompt);
                }
            }
        }
    }
    fn assert_unanswered_prompt_preserved(per_component: bool, old_capture: bool, prompt: &str) {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        fs::write(
            root.join(".agent-doc/config.toml"),
            format!("per_component_convergence = {per_component}\n"),
        )
        .unwrap();
        let doc = root.join("session.md");
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:oldid -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        if old_capture {
            agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot))
                .unwrap();
            agent_doc_capture_io::capture_response(&doc, "### Re: older\nold body\n").unwrap();
            agent_doc_cycle_state_io::mark_committed(
                &doc,
                "commit_success",
                Some(snapshot),
                Some(snapshot),
            )
            .unwrap();
        }

        let file = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ❯ follow-up question\n\
            <!-- agent:boundary:newid -->\n\
            <!-- /agent:exchange -->\n";
        let file = file.replace("❯ follow-up question", prompt);
        fs::write(&doc, file).unwrap();

        for _ in 0..3 {
            commit(&doc).expect("retry should preserve the unanswered prompt");
        }

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let committed = String::from_utf8_lossy(&show.stdout);
        assert!(
            !committed.contains("follow-up question"),
            "user prompt should remain uncommitted:\n{committed}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snap.contains("follow-up question"),
            "snapshot should stay at the older committed state:\n{snap}"
        );

        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains(prompt),
            "working tree should retain the user prompt:\n{working}\nops: {}",
            fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap_or_default()
        );
    }
    #[test]
    fn commit_blocks_extreme_drift_resync_for_tracked_user_prompt() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let scaffold = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            ## Status\n\n\
            <!-- agent:status patch=replace -->\n\
            <!-- /agent:status -->\n\n\
            ## Exchange\n\n\
            <!-- agent:exchange patch=append -->\n\
            <!-- /agent:exchange -->\n\n\
            ## Pending / Not Built\n\n\
            <!-- agent:pending -->\n\
            <!-- /agent:pending -->\n";
        fs::write(&doc, scaffold).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            scaffold,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add scaffold", "--no-verify"])
            .output()
            .unwrap();

        let live = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            ## Status\n\n\
            <!-- agent:status patch=replace -->\n\
            <!-- /agent:status -->\n\n\
            ## Exchange\n\n\
            <!-- agent:exchange patch=append -->\n\
            ❯ user question that still needs an answer\n\
            <!-- /agent:exchange -->\n\n\
            ## Pending / Not Built\n\n\
            <!-- agent:pending -->\n\
            <!-- /agent:pending -->\n";
        fs::write(&doc, live).unwrap();

        commit(&doc).expect("commit should succeed without absorbing the prompt");

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let committed = String::from_utf8_lossy(&show.stdout);
        assert!(
            !committed.contains("user question that still needs an answer"),
            "tracked extreme drift must not absorb unanswered prompt:\n{committed}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snap.contains("user question that still needs an answer"),
            "snapshot should remain selective for tracked docs:\n{snap}"
        );

        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains("❯ user question that still needs an answer"),
            "working tree should retain the unanswered prompt:\n{working}"
        );
    }
    #[test]
    fn commit_resyncs_extreme_drift_for_untracked_scaffold_doc() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let scaffold = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            ## Status\n\n\
            <!-- agent:status patch=replace -->\n\
            <!-- /agent:status -->\n\n\
            ## Exchange\n\n\
            <!-- agent:exchange patch=append -->\n\
            <!-- /agent:exchange -->\n\n\
            ## Pending / Not Built\n\n\
            <!-- agent:pending -->\n\
            <!-- /agent:pending -->\n";
        fs::write(&doc, scaffold).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            scaffold,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let live = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            ## Status\n\n\
            <!-- agent:status patch=replace -->\n\
            Ready\n\
            <!-- /agent:status -->\n\n\
            ## Exchange\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: imported\n\
           body from moved file\n\
            <!-- /agent:exchange -->\n\n\
            ## Pending / Not Built\n\n\
            <!-- agent:pending -->\n\
            - [ ] [#a1b2] imported\n\
            <!-- /agent:pending -->\n";
        fs::write(&doc, live).unwrap();

        commit(&doc).expect("commit should resync bootstrap scaffold snapshot");

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let committed = String::from_utf8_lossy(&show.stdout);
        assert!(
            committed.contains("### Re: imported\n"),
            "bootstrap resync should stage the real file content:\n{committed}"
        );
        assert!(
            committed.contains("[#a1b2] imported"),
            "bootstrap resync should carry pending content too:\n{committed}"
        );
    }
    #[test]
    fn commit_blocks_out_of_band_status_and_exchange_mutation() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            Older status\n\
            <!-- /agent:status -->\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:oldid -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let file = "---\nagent: codex\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            Newer status\n\
            <!-- /agent:status -->\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer (HEAD)\n\
            new body\n\
            <!-- agent:boundary:newid -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, file).unwrap();

        let err = commit(&doc).expect_err("typed status mutations should fail closed");
        let message = err.to_string();
        assert!(
            message.contains("direct response patchback without agent-doc cycle"),
            "error should explain the blocked bypassed patchback:\n{message}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, snapshot, "snapshot must remain unchanged on failure");
    }
    #[test]
    fn commit_repairs_committed_historical_snapshot_drift() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let tracked = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, tracked).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            tracked,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let historical = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: historical\n\
            repaired body\n\
            #### #next-steps\n\
            Follow up.\n\
            ### Re: newer\n\
            new body\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, historical).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual repair", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            tracked,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        commit(&doc).expect("commit should repair the stale snapshot");

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("### Re: historical\n"),
            "snapshot should repair to the committed historical response:\n{snap}"
        );
        assert!(
            snap.contains("#### #next-steps\n"),
            "h4 response sub-headings that look like prompt presets should not block repair:\n{snap}"
        );

        let committed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            committed.contains("### Re: historical\n"),
            "committed blob should keep the historical response after repair:\n{committed}"
        );
    }
    #[test]
    fn commit_closes_cycle_when_staged_snapshot_already_matches_head() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- agent:boundary:test-boundary -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let visible_snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer (HEAD)\n\
            new body\n\
            <!-- agent:boundary:test-boundary -->\n\
            <!-- /agent:exchange -->\n";
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            visible_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let with_user_edit = format!("{visible_snapshot}\n❯ follow-up question\n");
        fs::write(&doc, &with_user_edit).unwrap();
        agent_doc_cycle_state_io::start_preflight(
            &doc,
            Some(visible_snapshot),
            Some(&with_user_edit),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(visible_snapshot),
            Some(&with_user_edit),
            "sha256",
            None,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("commit should treat HEAD-current snapshot as no-op");
        assert!(
            !did_commit,
            "HEAD-current closeout should not create a duplicate git commit"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "commit_already_current");

        let capture = agent_doc_capture_io::load_active(&doc).unwrap();
        assert!(
            capture.is_none(),
            "already-committed no-op closeout should clear active capture state"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_already_current file="),
            "ops log should record the dedicated no-op closeout:\n{log}"
        );
        assert!(
            !log.contains("commit_failed"),
            "already-committed no-op must not be logged as commit_failed:\n{log}"
        );
        assert!(
            log.contains("post_commit_local_drift file=")
                && log.contains("kind=working_tree_edits"),
            "out-of-component local edits should be classified as working-tree drift:\n{log}"
        );
    }

    #[test]
    fn commit_absorbs_exact_retained_pending_only_target_when_snapshot_matches_head() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- do [#old]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#old] finish old work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done archive=\"session.done.md\" -->\n",
            "<!-- completed work archived in session.done.md -->\n",
            "<!-- /agent:done -->\n"
        );
        commit_file(root, "session.md", committed, "add doc");
        commit_file(
            root,
            "session.done.md",
            "# Agent Doc Completed Work\n\n- old archive entry\n",
            "add done archive",
        );
        commit_file(root, "unrelated.md", "operator baseline\n", "add unrelated");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let retained_target = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#next] follow-up work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done archive=\"session.done.md\" -->\n",
            "<!-- completed work archived in session.done.md -->\n",
            "<!-- /agent:done -->\n"
        );
        fs::write(&doc, retained_target).unwrap();
        fs::write(
            root.join("session.done.md"),
            "# Agent Doc Completed Work\n\n- old archive entry\n- retained completion\n",
        )
        .unwrap();
        fs::write(root.join("unrelated.md"), "operator staged edit\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "unrelated.md"])
            .output()
            .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(retained_target))
            .unwrap();
        let target_hash = agent_doc_hash::content_hash(retained_target);
        agent_doc_cycle_state_io::record_pending_only_commit_target(&doc, &target_hash).unwrap();

        let did_commit = commit(&doc).expect("exact retained target should commit");
        assert!(did_commit);
        let committed_target = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            committed_target.contains("- [ ] [#next] follow-up work")
                && !committed_target.contains("- [ ] [#old] finish old work"),
            "committed blob should contain the retained tracked-work target:\n{committed_target}"
        );
        let committed_archive =
            agent_doc_git_io::revision::show_head(&root.join("session.done.md"))
                .unwrap()
                .unwrap();
        assert!(
            committed_archive.contains("- retained completion"),
            "the binary-owned archive must land in the same closeout commit:\n{committed_archive}"
        );
        let committed_paths = Command::new("git")
            .current_dir(root)
            .args(["show", "--pretty=format:", "--name-only", "HEAD"])
            .output()
            .unwrap();
        let committed_paths = String::from_utf8_lossy(&committed_paths.stdout);
        assert!(committed_paths.lines().any(|line| line == "session.md"));
        assert!(
            committed_paths
                .lines()
                .any(|line| line == "session.done.md")
        );
        assert!(
            !committed_paths.lines().any(|line| line == "unrelated.md"),
            "unrelated staged work must stay outside the private closeout commit:\n{committed_paths}"
        );
        let staged_unrelated = Command::new("git")
            .current_dir(root)
            .args(["diff", "--cached", "--", "unrelated.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&staged_unrelated.stdout).contains("operator staged edit"),
            "the operator's unrelated staged edit must remain staged"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("reason=pending_only_exact_target"),
            "commit should record the exact retained-target authority:\n{log}"
        );
        assert!(
            log.contains("commit_binary_owned_side_effects") && log.contains("session.done.md"),
            "commit should record the typed archive side effect:\n{log}"
        );
    }

    /// `#preflightvisibleabsorb`: haiven-dev fpe.md 2026-09-29. A finalize stranded
    /// behind a mid-turn install left its response in the snapshot and on disk but
    /// not in HEAD, with no open cycle. Preflight and `agent-doc commit` now run this
    /// absorb; it must land the response in HEAD, and must decline once the
    /// operator has typed a newer exchange prompt.
    #[test]
    fn a_stranded_visible_response_is_absorbed_into_head_but_a_new_prompt_is_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        let doc = root.join("session.md");
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ parameterize a GPU instance\n",
            "<!-- /agent:exchange -->\n",
        );
        commit_file(root, "session.md", head, "add doc");
        let answered = head.replace(
            "<!-- /agent:exchange -->",
            "### Re: parameterize a GPU instance — gpt-5 · 2026-09-29T18:12-04:00\n\nTwo PRs.\n<!-- /agent:exchange -->",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &answered,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let prompted = answered.replace(
            "<!-- /agent:exchange -->",
            "❯ a newer question\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, &prompted).unwrap();
        assert!(
            !agent_doc_commit_io::commit_visible_uncommitted_response(&doc).unwrap(),
            "a newer operator prompt must never be swallowed into the absorb commit"
        );

        fs::write(&doc, &answered).unwrap();
        assert!(agent_doc_commit_io::commit_visible_uncommitted_response(&doc).unwrap());
        let shown = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&shown.stdout).contains("Two PRs."),
            "the stranded response must land in HEAD"
        );
    }

    /// Agent-doc-bugs.md 2026-11-22. `session-check`
    /// named `write --commit` for a visible response its committed cycle never
    /// committed, and the empty-body write refused it as "already committed in
    /// HEAD". The blocker classification is what both commands now render their
    /// next step from; it is `None` exactly when the absorb would run.
    #[test]
    fn visible_response_absorb_blocker_names_why_an_empty_write_cannot_absorb() {
        use agent_doc_commit_io::{
            VisibleResponseAbsorbBlocker as Blocker, visible_uncommitted_response_absorb_blocker,
        };
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ parameterize a GPU instance\n",
            "<!-- /agent:exchange -->\n",
        );
        let answered = head.replace(
            "<!-- /agent:exchange -->",
            "### Re: parameterize a GPU instance — gpt-5 · 2026-09-29T18:12-04:00\n\nTwo PRs.\n<!-- /agent:exchange -->",
        );
        let later = answered.replace(
            "<!-- /agent:exchange -->",
            "### Re: Subagent completed: `subagent:recap` — agent-doc\n\nDone.\n<!-- /agent:exchange -->",
        );

        assert_eq!(
            visible_uncommitted_response_absorb_blocker(head, Some(&answered), &answered),
            None
        );
        assert!(
            agent_doc_commit_io::visible_uncommitted_response_is_absorbable(
                head, &answered, &answered
            )
        );
        assert_eq!(
            visible_uncommitted_response_absorb_blocker(head, Some(&answered), &later),
            Some(Blocker::ExchangeChangedAfterSnapshot)
        );
        assert_eq!(
            visible_uncommitted_response_absorb_blocker(head, Some(head), &answered),
            Some(Blocker::ResponseNewerThanSnapshot)
        );
        assert_eq!(
            visible_uncommitted_response_absorb_blocker(head, None, head),
            Some(Blocker::NoUncommittedResponse)
        );

        let recovery = agent_doc_commit_io::visible_response_absorb_blocked_recovery(
            "session.md",
            Blocker::ExchangeChangedAfterSnapshot,
        );
        assert!(
            recovery.contains("agent-doc write --commit session.md"),
            "{recovery}"
        );
        assert!(recovery.contains("next response"), "{recovery}");
        assert!(
            !recovery.contains("already committed in HEAD"),
            "{recovery}"
        );
    }

    /// Sets up the `#strandedremedydeadlock` shape: `snapshot == HEAD`, and the
    /// only difference is typed-component (queue/backlog) drift in the
    /// editor-authoritative document.
    fn head_current_doc_with_typed_component_drift(root: &Path) -> (PathBuf, String) {
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- do [#old]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#old] finish old work\n",
            "<!-- /agent:backlog -->\n"
        );
        commit_file(root, "session.md", committed, "add doc");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let drifted = committed.replace(
            "- [ ] [#old] finish old work",
            "- [ ] [#old] silently changed work",
        );
        fs::write(&doc, &drifted).unwrap();
        (doc, drifted)
    }

    /// `#strandedremedydeadlock`: refusing is right — a fresh operator queue or
    /// backlog edit is the NEXT turn's prompt, and committing it would swallow
    /// that prompt. What deadlocked was the *instruction*. `session-check` read
    /// the same state through the ownership predicate, found no cycle and no
    /// capture, called it `Stranded`, and told the agent to run `agent-doc
    /// commit <FILE>` — which then answered "refusing to close as already
    /// committed" and named no next move. Observed 2026-08-09 on
    /// `tasks/agent-doc/agent-doc-bugs2.md` with `component_divergence=queue`,
    /// the whole response committed in HEAD and the tree clean.
    ///
    /// So the refusal must never send the agent to a command that refuses: it
    /// resolves to `UnansweredEditPending` and quotes that remedy, which names
    /// `agent-doc <FILE>` — answering the edit is what clears it.
    #[test]
    fn commit_refuses_an_operator_edit_without_naming_itself_as_the_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let (doc, _drifted) = head_current_doc_with_typed_component_drift(root);

        // No cycle, no retained capture: ownership alone reads `Stranded`, and
        // the `Stranded` remedy is what named `agent-doc commit`.
        assert_eq!(
            agent_doc_capture_io::retained_write_ownership(&doc).verdict(),
            agent_doc_turn::write_ownership::RetainedWriteVerdict::Stranded
        );

        let err = commit(&doc).expect_err("a fresh operator edit must still fail closed");
        assert_eq!(
            agent_doc_commit_io::retained_write_commit_refusal_verdict(&err),
            Some(agent_doc_turn::write_ownership::RetainedWriteVerdict::UnansweredEditPending),
            "the refusal must expose the policy verdict without diagnostic parsing"
        );
        let err = format!("{err:#}");
        assert!(
            err.contains("UNANSWERED DOCUMENT EDIT"),
            "the refusal must classify the drift, not just decline: {err}"
        );
        assert!(
            err.contains(&format!("the next `/agent-doc {}` cycle", doc.display()))
                && err.contains("END THIS TURN"),
            "the refusal must name the in-harness way to answer the edit: {err}"
        );
        // `#runchildresumesowner`: from a live harness turn the bare/run path
        // launches a headless child resuming that same session. The remedy
        // may name it only as forbidden there, and as the plain-shell route.
        assert!(
            err.contains(&format!(
                "Do NOT run `agent-doc {}` or `agent-doc run {}` from inside a harness turn",
                doc.display(),
                doc.display()
            )),
            "the remedy must not send a live harness turn to the run path: {err}"
        );
        assert!(
            !err.contains(&format!("Answer it: run `agent-doc {}`", doc.display())),
            "the unconditional run-path instruction is the defect: {err}"
        );
        assert!(
            err.contains(&format!("Do NOT run `agent-doc commit {}`", doc.display())),
            "the deadlock was naming this command as the recovery: {err}"
        );
        assert!(
            !err.contains("STRANDED, not deferred"),
            "an operator edit is not a stranded write: {err}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_unproved_head_current_component_drift")
                && log.contains("verdict=unanswered_edit_pending"),
            "the refusal must record the verdict that decided it:\n{log}"
        );

        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&head.stdout).contains("finish old work"),
            "the operator's edit must stay uncommitted — it is the next turn's prompt"
        );
    }

    /// `#baselinecommitblocked`: a commit that never landed must leave the merge
    /// baseline at the last durably-projected revision.
    ///
    /// Observed 2026-09-27 07:13Z on `tasks/agent-doc/agent-doc-bugs.md`: the
    /// controller refused the projection (`decision=NativeSaveRequired
    /// disk_projection_ready=false`), commit blocked on
    /// `commit_blocked_unproved_head_current_component_drift`, and yet the run
    /// emitted `document_baseline_checkpoint generation=1791` and then
    /// `generation=1792` — both at `len=31112`, the unchanged HEAD content. The
    /// `snapshot_repair … reason=committed_capture basis=head_local_drift` branch
    /// re-asserts HEAD as the baseline on every blocked retry, so each retry burned
    /// another generation and the ledger read as though the baseline had advanced
    /// past a commit that never happened.
    ///
    /// This reproduces that loop: a committed capture materialized in HEAD, the
    /// operator still typing on disk, and the repair driven repeatedly. The first
    /// pass legitimately converges the baseline to HEAD; every pass after it
    /// re-asserts the same content and must not move the generation.
    #[test]
    fn a_blocked_commit_leaves_the_baseline_at_the_last_durably_projected_revision() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let doc = root.join("session.md");
        let stale_snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- [ ] [#old] old work\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", stale_snapshot, "initial session");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: go-mode backlog - gpt-5\n\n",
            "The response is already committed.\n",
            "<!-- /patch:exchange -->\n",
        );
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "### Re: go-mode backlog - gpt-5 (HEAD)\n\n",
            "The response is already committed.\n",
            "<!-- agent:boundary:new -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- [x] [#old] old work\n",
            "- [ ] [#next] next work\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", head, "committed response");
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(stale_snapshot),
            Some(head),
        )
        .unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();

        // The operator keeps typing while the commit is blocked, so disk never
        // equals HEAD. The first repair takes the `basis=head_local_drift`
        // branch; once the baseline equals HEAD, later passes have no forward
        // historical edge to repair and must no-op without advancing it.
        fs::write(
            &doc,
            head.replace(
                "- [ ] [#next] next work",
                "- [ ] [#next] next work, revised",
            ),
        )
        .unwrap();

        let repaired = agent_doc_repair_io::repair_committed_historical_snapshot_drift(&doc)
            .expect("the committed capture must converge the baseline to HEAD");
        assert_eq!(repaired, Some("committed_capture"));
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            Some(head.to_string()),
            "the first pass legitimately converges the baseline to HEAD"
        );
        let converged_generation = agent_doc_snapshot_io::load_document_baseline_generation(&doc)
            .unwrap()
            .expect("the converged baseline is projected");

        for pass in 0..3 {
            assert_eq!(
                agent_doc_repair_io::repair_committed_historical_snapshot_drift(&doc).unwrap(),
                None,
                "blocked-commit retry {pass} must not reassert an already-converged baseline"
            );
            assert_eq!(
                agent_doc_snapshot_io::load_document_baseline_generation(&doc).unwrap(),
                Some(converged_generation),
                "blocked-commit retry {pass} re-asserted the same baseline content and \
                 must not advance the generation"
            );
            assert_eq!(
                agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
                Some(head.to_string()),
                "a commit that never landed must not move the baseline content"
            );
        }

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("reason=committed_capture") && log.contains("basis=head_local_drift"),
            "the fixture must run the branch that churned the generation live:\n{log}"
        );
        assert!(
            !log.contains(&format!(
                "document_baseline_checkpoint file={} generation={}",
                doc.display(),
                converged_generation + 1
            )),
            "no retry may emit a fresh baseline generation at identical content:\n{log}"
        );
    }

    /// Content identity is the gate, not "checkpointing is now a no-op": a genuinely
    /// newer baseline revision must still advance the generation.
    #[test]
    fn a_changed_baseline_revision_still_advances_the_generation() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");
        let doc = root.join("session.md");
        fs::write(&doc, "# doc\n").unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "first\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let first = agent_doc_snapshot_io::load_document_baseline_generation(&doc)
            .unwrap()
            .expect("first checkpoint projects a baseline");

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "first\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline_generation(&doc).unwrap(),
            Some(first),
            "identical content is the same revision"
        );

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "second\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline_generation(&doc).unwrap(),
            Some(first + 1),
            "a newer baseline revision must still advance the generation"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            Some("second\n".to_string())
        );
    }

    #[test]
    fn commit_recovers_exact_late_free_text_strike_or_its_reaped_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = concat!(
            "### Re: finish the plan — gpt-5\n\n",
            "> **Queue prompt:** finish the plan\n\n",
            "Finished and verified.\n",
        );
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n- finish the plan\n<!-- /agent:queue -->\n",
            ),
            response,
        );
        commit_file(
            root,
            "session.md",
            &committed,
            "response without late strike",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        let captured_response =
            format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n");
        let capture = agent_doc_capture_io::capture_response(&doc, &captured_response).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let struck = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &committed, response, None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head")
        .target_content;
        // Terminal free-text resolution clears the queue control atomically
        // (`#queuestopremove`). Model a real later recurrence: the operator
        // re-arms it with an explicit `go` and types the row again.
        assert!(!struck.contains("queue:"), "{struck}");
        let recurring = struck
            .replacen(
                "agent_doc_format: template\n",
                "agent_doc_format: template\nqueue: go\n",
                1,
            )
            .replacen(
                "<!-- /agent:queue -->",
                "- finish the plan\n<!-- /agent:queue -->",
                1,
            );
        fs::write(&doc, &recurring).unwrap();
        commit(&doc).expect_err("a later recurring prompt must break the exact target proof");

        let projection = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &committed, response, None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head");
        let reaped = agent_doc_queue::queue_consume::remove_queue_nodes_by_key(
            &committed,
            &projection.node_keys,
        )
        .unwrap();
        fs::write(&doc, &reaped).unwrap();

        let did_commit = commit(&doc).expect("the exact post-strike reap should commit forward");
        assert!(did_commit);
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            !landed.contains("finish the plan\n<!-- /agent:queue -->")
                && landed.contains("Finished and verified."),
            "normal commit cleanup may reposition boundaries, but must land the response and exact reaped target:\n{landed}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_reconciled_late_answered_free_text_strike")
                && log.contains(&capture.capture_id),
            "recovery must record the capture-scoped exact proof:\n{log}"
        );
    }

    /// `#latequeuehandoffstatus` (GitHub #316): pending maintenance can deliver
    /// the reported-handoff status line after Git has already committed the
    /// response snapshot. The terminal retry must commit that exact binary-owned
    /// projection, while continuing to reject any additional status prose.
    #[test]
    fn commit_recovers_exact_late_reported_queue_status_projection() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = "### Re: worker result — gpt-5\n\nIntegrated and verified.\n";
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:status patch=replace -->\nSession ready.\n<!-- /agent:status -->\n\n",
                "<!-- agent:queue -->\n- do [#reported]\n<!-- /agent:queue -->\n\n",
                "<!-- agent:backlog -->\n- [ ] [#reported] integrate worker result\n<!-- /agent:backlog -->\n",
            ),
            response,
        );
        commit_file(
            root,
            "session.md",
            &committed,
            "response before late status projection",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "#reported", "subagent:worker", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "#reported",
            "subagent:worker",
            "worker:test",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &doc,
            "#reported",
            claim.generation,
            "Integrated and verified.",
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(&doc, "#reported", Some(claim.generation))
            .unwrap();
        agent_doc_queue_io::claim_release_receipt::release_attempt(
            &doc,
            "#reported",
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
            Some(claim.generation),
        )
        .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        let captured_response =
            format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n");
        agent_doc_capture_io::capture_response(&doc, &captured_response).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let projected =
            agent_doc_document::status_projection::reconcile_reported_queue_status_content(
                &committed, 1,
            )
            .unwrap()
            .expect("reported ledger must add the handoff status line");
        assert!(projected.contains(
            "📤 Queue handoff: 1 reported item awaiting coordinator integration, verification, and closeout."
        ));

        let operator_extended = projected.replace(
            "Session ready.\n",
            "Session ready.\nOperator-authored status update.\n",
        );
        fs::write(&doc, &operator_extended).unwrap();
        commit(&doc).expect_err("an inexact status delta must remain blocked");

        fs::write(&doc, &projected).unwrap();
        let did_commit =
            commit(&doc).expect("the exact late status projection must commit forward");
        assert!(did_commit);
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            landed.contains(
                "📤 Queue handoff: 1 reported item awaiting coordinator integration, verification, and closeout."
            ) && !landed.contains("Operator-authored status update."),
            "normal commit cleanup may insert an exchange boundary, but must land only the exact status projection:\n{landed}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_reconciled_late_reported_queue_status")
                && log.contains("reported_count=1"),
            "recovery must record the exact ledger-derived status proof:\n{log}"
        );
    }

    /// `#runchildresumesowner` (agent-doc-bugs.md 2026-10-20 18:23): a skill
    /// closeout's commit landed before its retained tracked-work half. The
    /// captured plan's `--status` and the `#ftstrike` answered-head strike then
    /// converged TOGETHER through the live editor. Each single-projection proof
    /// demands the other be absent, so the terminal retry refused the binary's
    /// own projections as an unanswered operator edit — and the live
    /// coordinator that obeyed that remedy launched a headless child resuming
    /// its own session. The composition must commit forward; any byte that is
    /// not one of the committed cycle's own projections must still refuse.
    #[test]
    fn commit_recovers_late_plan_status_composed_with_free_text_strike() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = concat!(
            "### Re: finish the plan — gpt-5\n\n",
            "> **Queue prompt:** finish the plan\n\n",
            "Finished and verified.\n",
        );
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:status patch=replace sync=\"Track the latest release.\" -->\n",
                "Old prose.\n\n",
                "<!-- status:sync -->\nOld release.\n<!-- /status:sync -->\n",
                "<!-- /agent:status -->\n\n",
                "<!-- agent:exchange patch=append -->\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n- finish the plan\n<!-- /agent:queue -->\n",
            ),
            response,
        );
        commit_file(
            root,
            "session.md",
            &committed,
            "response without its late tracked-work half",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let plan_status = "New prose.\n\n<!-- status:sync -->\nNew release.\n<!-- /status:sync -->";
        let plan = agent_doc_write_command_io::CapturedCloseoutMutationPlan {
            is_template: true,
            status: Some(plan_status.to_string()),
            ..Default::default()
        };
        let plan_json = serde_json::to_string(&plan).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        let captured_response =
            format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n");
        let capture =
            agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
                &doc,
                &captured_response,
                &committed,
                None,
                Some(&plan_json),
            )
            .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let with_status =
            agent_doc_document::status_projection::update_status_content(&committed, plan_status)
                .unwrap();
        assert_ne!(
            with_status, committed,
            "fixture plan must change the status"
        );
        let composed = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &with_status,
            response,
            None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head")
        .target_content;
        assert!(
            composed.contains("New release.") && !composed.contains("- finish the plan\n"),
            "fixture must carry both late projections:\n{composed}"
        );

        // A status the captured plan never carried is operator text, even
        // beside the binary's own strike: the strict refusal must hold.
        let operator_status = agent_doc_document::status_projection::update_status_content(
            &committed,
            "Operator-authored status.",
        )
        .unwrap();
        let operator_composed = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &operator_status,
            response,
            None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head")
        .target_content;
        fs::write(&doc, &operator_composed).unwrap();
        let err = commit(&doc).expect_err("a non-plan status must remain blocked");
        assert_eq!(
            agent_doc_commit_io::retained_write_commit_refusal_verdict(&err),
            Some(agent_doc_turn::write_ownership::RetainedWriteVerdict::UnansweredEditPending),
        );

        // An operator byte beside the exact composition must also hold.
        let extended = composed.replace(
            "<!-- /agent:queue -->",
            "- a fresh operator prompt\n<!-- /agent:queue -->",
        );
        assert_ne!(extended, composed);
        fs::write(&doc, &extended).unwrap();
        commit(&doc).expect_err("an operator queue line beside the composition must stay blocked");

        fs::write(&doc, &composed).unwrap();
        let did_commit =
            commit(&doc).expect("the committed cycle's own composed projections must commit");
        assert!(did_commit);
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            landed.contains("New release.")
                && landed.contains("New prose.")
                && !landed.contains("- finish the plan\n")
                && !landed.contains("a fresh operator prompt"),
            "the commit must land exactly the composed projection:\n{landed}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_reconciled_late_binary_owned_projection")
                && log.contains("parts=plan_status+answered_free_text_strike")
                && log.contains(&capture.capture_id),
            "recovery must record which owned projections it proved:\n{log}"
        );
    }

    /// `#closeoutstrandedmsg` (agent-doc-bugs.md 2026-10-03 00:30): the commit
    /// landed before its own queue strikes; the `--done` projection then struck
    /// the id head plain while `#ftstrike` annotated the free-text head. That
    /// mix must commit forward, not be refused as STRANDED operator drift.
    #[test]
    fn commit_recovers_late_mixed_done_and_free_text_strikes() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = concat!(
            "### Re: deadline — gpt-5\n\n",
            "> **Queue prompt:** #subagents do [#deadline]\n\n",
            "> **Queue prompt:** pick up steering\n\n",
            "Finished and verified.\n",
        );
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\nqueue: go\n---\n\n",
                "<!-- agent:exchange patch=append -->\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n- #subagents do [#deadline]\n- pick up steering\n- later work\n<!-- /agent:queue -->\n",
            ),
            response,
        );
        commit_file(
            root,
            "session.md",
            &committed,
            "response before late strikes",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        let captured_response =
            format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n");
        let capture = agent_doc_capture_io::capture_response(&doc, &captured_response).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let mixed = committed
            .replace(
                "- #subagents do [#deadline]\n",
                "- ### ~~#subagents do [#deadline]~~\n",
            )
            .replace(
                "- pick up steering\n",
                "- ### ~~pick up steering~~ — auto-struck: answered this cycle (#ftstrike)\n",
            );
        fs::write(&doc, &mixed).unwrap();

        let did_commit = commit(&doc).expect("the binary's own late strikes must commit forward");
        assert!(did_commit);
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            landed.contains("~~#subagents do [#deadline]~~")
                && landed.contains("~~pick up steering~~")
                && landed.contains("- later work"),
            "HEAD must carry both binary strikes:\n{landed}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_reconciled_late_answered_free_text_strike")
                && log.contains(&capture.capture_id),
            "recovery must record the capture-scoped proof:\n{log}"
        );
    }

    /// `#lateftstrikewriteapplied` (GitHub #288): Git can commit the response
    /// before snapshot convergence advances the cycle from `WriteApplied` to
    /// `Committed`. If the asynchronous answered-free-text projection lands in
    /// that gap, the retry must recognize its exact annotated strike instead of
    /// reporting the binary's own response-link projection as an unanswered
    /// operator edit. The exact projection includes the full response in its
    /// balanced inert queue child.
    #[test]
    fn commit_recovers_exact_late_free_text_strike_while_cycle_is_write_applied() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = concat!(
            "### Re: finish the plan — gpt-5\n\n",
            "> **Queue prompt:** finish the plan\n\n",
            "Finished and verified.\n",
        );
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\nqueue: go\n---\n\n",
                "<!-- agent:exchange patch=append -->\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n- finish the plan\n- later work\n<!-- /agent:queue -->\n",
            ),
            response,
        );
        commit_file(
            root,
            "session.md",
            &committed,
            "response before late strike",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        let captured_response =
            format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n");
        let capture = agent_doc_capture_io::capture_response(&doc, &captured_response).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied_before_git_commit_finished",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let struck = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &committed, response, None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head")
        .target_content;
        let response_summary = struck
            .lines()
            .find(|line| line.trim_start().starts_with("- **Response [#r-"))
            .expect("the late projection must retain its visible response summary");
        assert!(
            response_summary.ends_with("]**")
                && struck.contains("- **Summary:** Finished and verified."),
            "the exact late projection must retain its visible response summary:\n{struck}"
        );
        fs::write(&doc, &struck).unwrap();

        let did_commit = commit(&doc).expect("the exact late binary strike must commit forward");
        assert!(did_commit);
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            landed
                .contains("- ### ~~finish the plan~~ — auto-struck: answered this cycle (#ftstrike)\n  - **Response [#r-")
                && landed.contains("- later work\n"),
            "HEAD must carry the exact late strike without losing later queue work:\n{landed}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_reconciled_late_answered_free_text_strike")
                && log.contains(&capture.capture_id),
            "recovery must record the capture-scoped exact proof:\n{log}"
        );
    }

    #[test]
    fn commit_recovers_terminal_free_text_drain_after_cycle_capture_is_cleared() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = concat!(
            "### Re: finish the plan — gpt-5\n\n",
            "> **Queue prompt:** finish the plan\n\n",
            "Finished and verified.\n",
        );
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\nqueue: start\n---\n\n",
                "<!-- agent:exchange patch=append -->\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n- finish the plan\n<!-- /agent:queue -->\n",
            ),
            response,
        );
        commit_file(root, "session.md", &committed, "response committed first");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let terminal = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &committed, response, None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head")
        .target_content;
        assert!(
            !terminal.contains("queue:"),
            "a drain clears the control: {terminal}"
        );
        assert!(!terminal.contains("- finish the plan"));
        fs::write(&doc, &terminal).unwrap();

        assert!(commit(&doc).expect("committed HEAD response must prove its terminal queue drain"));
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            !landed.contains("queue:"),
            "a drain clears the control: {landed}"
        );
        assert!(!landed.contains("- finish the plan"));
        assert!(landed.contains("Finished and verified."));
    }

    #[test]
    fn commit_recovers_terminal_drain_after_editor_normalizes_response_separator() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let response = concat!(
            "### Re: finish the plan — gpt-5\n\n",
            "> **Queue prompt:** finish the plan\n\n",
            "Finished and verified.\n",
        );
        let committed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\nqueue: start\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: earlier work — gpt-5\n\nEarlier work.\n\n{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n- finish the plan\n<!-- /agent:queue -->\n",
            ),
            response,
        );
        commit_file(root, "session.md", &committed, "response committed first");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let terminal = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &committed, response, None,
        )
        .unwrap()
        .expect("fixture response must own its free-text queue head")
        .target_content;
        let editor_canonical = terminal.replacen(
            "Earlier work.\n\n### Re: finish the plan",
            "Earlier work.\n### Re: finish the plan",
            1,
        );
        assert_ne!(editor_canonical, terminal);
        fs::write(&doc, &editor_canonical).unwrap();

        assert!(commit(&doc).expect("format-only editor normalization must preserve proof"));
        let landed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(landed.contains("Earlier work.\n### Re: finish the plan"));
        assert!(
            !landed.contains("queue:"),
            "a drain clears the control: {landed}"
        );
        assert!(!landed.contains("- finish the plan"));
    }

    /// The verdict whose remedy DOES name this command must not deadlock the
    /// same way. At `write_applied` the binary's own response write has already
    /// landed, the drift is its own rather than a fresh operator prompt, and
    /// `agent-doc commit` is the only thing that advances it — so it commits.
    #[test]
    fn commit_finishes_typed_component_drift_awaiting_its_terminal_commit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let (doc, drifted) = head_current_doc_with_typed_component_drift(root);

        agent_doc_cycle_state_io::start_preflight(&doc, Some(&drifted), Some(&drifted)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&drifted),
            Some(&drifted),
        )
        .unwrap();
        assert_eq!(
            agent_doc_capture_io::retained_write_ownership(&doc).verdict(),
            agent_doc_turn::write_ownership::RetainedWriteVerdict::AwaitingTerminalCommit
        );

        let did_commit = commit(&doc).expect("the named recovery must run, not refuse");
        assert!(
            did_commit,
            "the drift must reach HEAD, not close as a no-op"
        );

        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        let head = String::from_utf8_lossy(&head.stdout);
        assert!(
            head.contains("silently changed work") && !head.contains("finish old work"),
            "the reconciled document must be what landed:\n{head}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_reconciled_head_current_component_drift")
                && log.contains("verdict=awaiting_terminal_commit"),
            "the reconcile must record the verdict that authorized it:\n{log}"
        );
    }

    #[test]
    fn commit_blocks_head_current_noop_with_uncommitted_response_body_append() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending closeout\n",
            "<!-- /agent:exchange -->\n"
        );
        commit_file(root, "session.md", committed, "add doc");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let live = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending closeout\n",
            "implemented the response body after the snapshot was already HEAD-current\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, live).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(live)).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(committed),
            Some(live),
            "sha256",
            None,
        )
        .unwrap();

        let err = commit(&doc).expect_err("uncommitted response body drift must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("response-bearing exchange edits that are not committed"),
            "error should explain the uncommitted response patchback:\n{message}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::ResponseCaptured);
        assert_eq!(state.last_event, "response_captured");

        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !head_doc.contains("implemented the response body"),
            "HEAD must not appear to contain the uncommitted response body:\n{head_doc}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_response_patchback_uncommitted file="),
            "ops log should record the failed-closed response patchback guard:\n{log}"
        );
        assert!(
            !log.contains("commit_already_current file="),
            "guard must fire before the already-current no-op marks the cycle committed:\n{log}"
        );
    }

    /// `#closedcyclefeedbackcommit`: feedback that reaches the document after
    /// the cycle commit used to sit on disk. A completion cell was stripped
    /// before the already-current no-op, and a queue-response record was
    /// refused as an agent response. Either form must reach HEAD. An operator
    /// queue edit beside that feedback must not.
    #[test]
    fn commit_lands_attested_queue_feedback_left_after_head_current_snapshot() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending closeout — agent-doc\n\n",
            "Already committed.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- keep this row\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", committed, "add doc");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let cell = agent_doc_document::subagent_completion::cell(
            "subagent:work",
            "finish the row",
            "abc123",
        );
        let record = agent_doc_document::queue_response_record::record(
            "keep this row",
            "[#r-0123456789ab]",
            &[
                "- **Summary:** The row is done.".to_string(),
                "- **State:** Complete.".to_string(),
            ],
        )
        .unwrap();
        use agent_doc_queue::cross_harness_handoff::{
            PacketClaim, handoff_packet_header, render_handoff_packet, resume_command,
        };
        let claim = |generation| PacketClaim {
            owner: "subagent:handoff".into(),
            item: "Check the export".into(),
            generation,
            worker_id: "worker-1".into(),
            worktree: None,
            branch: None,
            head: None,
            resume_command: resume_command(
                "session.md",
                "Check the export",
                "subagent:handoff",
                generation,
                "worker-1",
            ),
            missing: vec!["worktree", "branch", "head"],
        };
        let heading = handoff_packet_header(None);
        let handoffs = format!(
            "### Re: {heading}\n\n{}\n### Re: {heading}\n\n{}",
            render_handoff_packet(None, &[claim(1)]),
            render_handoff_packet(None, &[claim(2)]),
        );
        let live = committed.replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n\n{record}\n\n{handoffs}\n<!-- /agent:exchange -->"),
        );
        fs::write(&doc, &live).unwrap();

        let did_commit = commit(&doc).expect("attested feedback must commit");
        assert!(
            did_commit,
            "the cells must reach HEAD, not close as a no-op"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            head.contains("<!-- agent-doc-subagent-completion key=abc123 -->"),
            "completion cell must land:\n{head}"
        );
        assert!(
            head.contains("<!-- agent-doc-queue-response sha256="),
            "queue-response record must land:\n{head}"
        );
        assert_eq!(head.matches(&heading).count(), 2, "{head}");
        assert!(head.contains("- keep this row"), "{head}");
        // Exchange-only feedback is already a safe out-of-band absorb. The
        // adoption below is what lands the same feedback when a queue edit
        // blocks that absorb.

        let mixed = committed.replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n\n{record}\n\n{handoffs}\n<!-- /agent:exchange -->"),
        );
        let mixed = mixed.replace(
            "- keep this row\n",
            "- keep this row\n- operator typed this\n",
        );
        // The first commit landed the feedback. Put HEAD and the snapshot back
        // on the pre-feedback document, then present feedback beside an
        // operator queue line in one cut.
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "--", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "restore head", "--no-verify"])
            .output()
            .unwrap();
        fs::write(&doc, &mixed).unwrap();
        let did_commit = commit(&doc).expect("feedback beside an operator edit must still commit");
        assert!(did_commit);
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("key=abc123") && head.contains("<!-- agent-doc-queue-response sha256="),
            "attested feedback still lands:\n{head}"
        );
        assert_eq!(head.matches(&heading).count(), 2, "{head}");
        assert!(
            !head.contains("operator typed this"),
            "operator queue prose stays out of HEAD:\n{head}"
        );
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("operator typed this"),
            "the worktree keeps the operator edit"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("partial=true"),
            "the operator line is not part of the staged candidate:\n{log}"
        );
    }

    /// A refused commit can checkpoint the candidate before HEAD moves. The
    /// next commit must stage that baseline and still leave the operator's
    /// queue line in the worktree.
    #[test]
    fn commit_retries_attested_feedback_already_checkpointed_ahead_of_head() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending closeout — agent-doc\n\n",
            "Already committed.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- keep this row\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", committed, "add doc");
        let cell = agent_doc_document::subagent_completion::cell(
            "subagent:work",
            "finish the row",
            "abc123",
        );
        let live = committed.replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n<!-- /agent:exchange -->"),
        );
        let candidate =
            agent_doc_document::queue_response_record::merge_missing_attested_queue_feedback(
                committed, &live,
            )
            .expect("cell is attested feedback");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &candidate,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let mixed = live.replace(
            "- keep this row\n",
            "- keep this row\n- operator typed this\n",
        );
        fs::write(&doc, &mixed).unwrap();

        assert!(
            agent_doc_commit_io::attested_queue_feedback_ahead_of_head(&doc).expect("predicate")
        );
        let did_commit = commit(&doc).expect("checkpointed feedback must still commit");
        assert!(did_commit);
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            head.contains("<!-- agent-doc-subagent-completion key=abc123 -->"),
            "completion cell must land:\n{head}"
        );
        assert!(
            !head.contains("operator typed this"),
            "operator queue prose stays out of HEAD:\n{head}"
        );
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("operator typed this"),
            "the worktree keeps the operator edit"
        );
        assert!(
            !agent_doc_commit_io::attested_queue_feedback_ahead_of_head(&doc)
                .expect("predicate after commit")
        );
    }

    /// sdk-dev 2026-12-15: the cycle committed, then mechanical closeout wrote
    /// completion cells, queue-response records, and a retired hand-back into
    /// the snapshot. The hand-back has no digest, so it stayed an uncommitted
    /// response and the snapshot never reached HEAD. The checkpointed queue
    /// closeout lands with that feedback. An operator queue line that exists
    /// only on disk stays in the worktree.
    #[test]
    fn commit_lands_checkpointed_handback_with_the_cycle_closeout() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending closeout — agent-doc\n\n",
            "Already committed.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- keep this row\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", committed, "add doc");
        let cell = agent_doc_document::subagent_completion::cell(
            "subagent:work",
            "finish the row",
            "abc123",
        );
        let record = agent_doc_document::queue_response_record::record(
            "keep this row",
            "[#r-0123456789ab]",
            &[
                "- **Summary:** The row is done.".to_string(),
                "- **State:** Complete.".to_string(),
            ],
        )
        .unwrap();
        let handback = concat!(
            "### Re: Subagent hand-back: `subagent:penvkey` for queue item “do [#envkeypinadvance]” [#r-abcdef012345]\n",
            "> **Subagent response:**\n",
            ">\n",
            "> Pinned.\n",
        );
        let checkpointed = committed
            .replace(
                "<!-- /agent:exchange -->",
                &format!("{cell}\n\n{record}\n\n{handback}\n<!-- /agent:exchange -->"),
            )
            .replace(
                "- keep this row\n",
                "- keep this row\n- reported closeout\n",
            );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &checkpointed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let disk = checkpointed.replace(
            "- reported closeout\n",
            "- reported closeout\n- operator typed this\n",
        );
        fs::write(&doc, &disk).unwrap();

        assert!(
            agent_doc_commit_io::attested_queue_feedback_ahead_of_head(&doc).expect("predicate"),
            "checkpointed attested feedback must be committable"
        );
        let did_commit = commit(&doc).expect("checkpointed closeout must commit");
        assert!(did_commit);
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            head.contains("<!-- agent-doc-subagent-completion key=abc123 -->"),
            "completion cell must land:\n{head}"
        );
        assert!(
            head.contains("<!-- agent-doc-queue-response sha256="),
            "queue-response record must land:\n{head}"
        );
        assert!(
            head.contains("### Re: Subagent hand-back:") && head.contains("> Pinned."),
            "hand-back record must land:\n{head}"
        );
        assert!(
            head.contains("- reported closeout"),
            "queue closeout checkpointed with the feedback must land:\n{head}"
        );
        assert!(
            !head.contains("operator typed this"),
            "an operator queue line that is only on disk stays out of HEAD:\n{head}"
        );
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("operator typed this"),
            "the worktree keeps the operator edit"
        );
    }

    /// A hand-back record does not make the operator response beside it attested.
    /// That prose still fails closed instead of being committed as feedback.
    #[test]
    fn commit_does_not_treat_operator_prose_beside_a_handback_as_attested_feedback() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending closeout — agent-doc\n\n",
            "Already committed.\n",
            "<!-- /agent:exchange -->\n",
        );
        commit_file(root, "session.md", committed, "add doc");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let handback = concat!(
            "### Re: Subagent hand-back: `subagent:penvkey` for queue item “do [#envkeypinadvance]” [#r-abcdef012345]\n",
            "> **Subagent response:**\n",
            ">\n",
            "> Pinned.\n",
        );
        let prompted = committed.replace(
            "<!-- /agent:exchange -->",
            &format!(
                "{handback}\n### Re: operator answer — gpt-5\n\nSecret.\n<!-- /agent:exchange -->"
            ),
        );
        fs::write(&doc, &prompted).unwrap();
        assert!(
            !agent_doc_commit_io::attested_queue_feedback_ahead_of_head(&doc).expect("predicate"),
            "operator exchange prose is not attested feedback"
        );
        let err =
            commit(&doc).expect_err("an operator response beside a hand-back must fail closed");
        assert!(
            err.to_string()
                .contains("found likely direct response patchback without agent-doc cycle"),
            "{err}"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !head.contains("Secret."),
            "the operator response must not be swallowed:\n{head}"
        );
    }

    #[test]
    fn commit_blocks_head_current_noop_when_active_capture_response_missing() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the prompt\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: missed patchback — gpt-5\n\n",
            "Recovered answer.\n",
            "<!-- /patch:exchange -->\n"
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        assert!(!capture.capture_id.is_empty());

        let head_before = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let err = commit(&doc)
            .expect_err("HEAD-current snapshot must not close a missing captured response");
        let head_after = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();

        assert!(
            err.to_string()
                .contains("captured response body is not present"),
            "error should name the missing captured response body:\n{err}"
        );
        assert_eq!(
            String::from_utf8_lossy(&head_before.stdout),
            String::from_utf8_lossy(&head_after.stdout),
            "blocked no-op closeout must not advance HEAD"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::ResponseCaptured);

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !head.contains("Recovered answer."),
            "HEAD should remain prompt-only when response materialization is missing:\n{head}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_missing_captured_response file="),
            "blocked missing materialization should be logged:\n{log}"
        );
        assert!(
            !log.contains("commit_already_current file="),
            "missing response materialization must not be recorded as already-current closeout:\n{log}"
        );
    }
    #[test]
    fn commit_blocks_stale_snapshot_commit_when_active_capture_response_missing() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the prompt\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: stale sidecar — gpt-5\n\n",
            "Recovered answer that must not be lost.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_capture_io::capture_response(&doc, response).unwrap();

        let stale_prompt_only = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the prompt\n",
            "<!-- agent:boundary:head -->\n",
            "❯ Later user follow-up while the response is missing\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, stale_prompt_only).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_prompt_only,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let head_before = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let err = commit(&doc)
            .expect_err("stale prompt-only snapshot must not commit over captured response");
        let head_after = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();

        assert!(
            err.to_string()
                .contains("captured response body is not present"),
            "error should name the missing captured response body:\n{err}"
        );
        assert_eq!(
            String::from_utf8_lossy(&head_before.stdout),
            String::from_utf8_lossy(&head_after.stdout),
            "blocked stale snapshot commit must not advance HEAD"
        );
        assert!(
            !agent_doc_git_io::revision::show_head(&doc)
                .unwrap()
                .unwrap()
                .contains("Later user follow-up"),
            "stale prompt-only snapshot must not be committed"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_missing_captured_response file=")
                && log.contains("basis=staged"),
            "blocked staged commit should be logged with staged basis:\n{log}"
        );
    }
    #[test]
    fn commit_preserves_fresh_prompt_when_escaped_tail_cleanup_is_mixed() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:head -->\n\
            <!-- /agent:exchange -->\n\n\
            do #oobtaildel. spec-test-build-install-commit-push\n\n\
            <!-- agent:backlog -->\n\
            - [ ] keep me\n\
            <!-- /agent:backlog -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let mixed = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ❯ fresh follow-up prompt\n\
            <!-- agent:boundary:live -->\n\
            <!-- /agent:exchange -->\n\n\
            <!-- agent:backlog -->\n\
            - [ ] keep me\n\
            <!-- /agent:backlog -->\n";
        fs::write(&doc, mixed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("mixed cleanup should close as no-op");
        assert!(
            !did_commit,
            "mixed cleanup plus prompt must not commit the fresh prompt"
        );

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            head, committed,
            "HEAD should remain unchanged when fresh prompt drift is present"
        );
        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains("❯ fresh follow-up prompt"),
            "fresh prompt must remain visible for the next cycle:\n{working}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("post_commit_local_drift file=") && log.contains("kind=user_follow_up"),
            "mixed cleanup should be diagnosed as preserved user follow-up drift:\n{log}"
        );
        assert!(
            log.contains("post_commit_user_follow_up file="),
            "mixed cleanup should use the benign user-follow-up marker:\n{log}"
        );
        assert!(
            log.contains("commit_noop file=") && log.contains("drift_kind=user_follow_up"),
            "mixed cleanup noop should record the benign drift kind for ops summary:\n{log}"
        );
        assert!(
            !log.contains("prior_patchback_without_response_body file="),
            "fresh follow-up prompts must not be mislabeled as missing response-body repair:\n{log}"
        );
        assert!(
            !log.contains("out_of_band_write file="),
            "classified follow-up prompt drift must not be mislabeled as out-of-band write:\n{log}"
        );
        assert!(
            !log.contains("post_commit_escaped_tail_cleanup file="),
            "mixed cleanup must not be auto-adopted:\n{log}"
        );
    }
    #[test]
    fn commit_repairs_prompt_prefix_duplicate_drift_before_staging() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n"
        );
        commit_file(root, "session.md", head, "add doc");

        let prompt = "lucas-huang may not have the necessary packages to use the runbooks. Please add development dependencies so any programmer can use the runbooks.";
        let snapshot = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: prior — gpt-5\n\n",
                "Done.\n",
                "{prompt}\n",
                "#spec-test-commit-push\n",
                "<!-- agent:boundary:edf37a04 -->\n",
                "<!-- /agent:exchange -->\n"
            ),
            prompt = prompt
        );
        let working = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: prior — gpt-5\n\n",
                "Done.\n",
                "❯ {prompt}\n",
                "{prompt}\n",
                "#spec-test-commit-push\n",
                "<!-- agent:boundary:edf37a04 -->\n",
                "<!-- /agent:exchange -->\n"
            ),
            prompt = prompt
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        fs::write(&doc, &working).unwrap();

        let did_commit = commit(&doc).expect("prompt duplicate drift should repair and commit");
        assert!(did_commit);

        let head_after = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_after.contains(&format!("❯ {prompt}\n#spec-test-commit-push")),
            "committed prompt should keep one normalized line:\n{head_after}"
        );
        assert!(
            !head_after.contains(&format!("❯ {prompt}\n{prompt}")),
            "duplicate prompt must not be committed:\n{head_after}"
        );
        let working_after = fs::read_to_string(&doc).unwrap();
        assert!(
            !working_after.contains(&format!("❯ {prompt}\n{prompt}")),
            "working tree must be repaired before closeout:\n{working_after}"
        );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot_after.contains(&format!("❯ {prompt}\n{prompt}")),
            "snapshot must be repaired before closeout:\n{snapshot_after}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_pre_stage_prompt_duplicate_repaired file=")
                && log.contains("snapshot_updated=true"),
            "commit pre-stage prompt repair should be logged:\n{log}"
        );
        assert!(
            !log.contains("out_of_band_write file="),
            "repaired prefix duplicate drift must not be left as out-of-band drift:\n{log}"
        );
    }
    #[test]
    fn commit_repairs_committed_head_before_user_follow_up_noop() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let stale_snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:old -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, stale_snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let committed_head = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- agent:boundary:head -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed_head).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let working = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer (HEAD)\n\
            new body\n\
            ❯ follow-up question\n\
            <!-- agent:boundary:live -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, working).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(stale_snapshot), Some(working))
            .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(stale_snapshot),
            Some(working),
            "sha256",
            None,
        )
        .unwrap();

        let head_before = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let did_commit = commit(&doc).expect("commit should not rewind a stale snapshot");
        let head_after = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();

        assert!(
            !did_commit,
            "repairing the snapshot up to committed HEAD should close as a no-op"
        );
        assert_eq!(
            String::from_utf8_lossy(&head_before.stdout),
            String::from_utf8_lossy(&head_after.stdout),
            "HEAD should stay on the already-committed response instead of creating a rewind commit"
        );

        let committed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            committed.contains("### Re: newer\n"),
            "HEAD should keep the newer committed response:\n{committed}"
        );
        assert!(
            !committed.contains("❯ follow-up question"),
            "HEAD should not absorb the user's follow-up prompt:\n{committed}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("### Re: newer\n"),
            "snapshot should repair up to the already-committed response:\n{snap}"
        );
        assert!(
            !snap.contains("❯ follow-up question"),
            "snapshot repair must stop at HEAD, not absorb the follow-up prompt:\n{snap}"
        );

        let working_after = fs::read_to_string(&doc).unwrap();
        assert!(
            working_after.contains("❯ follow-up question"),
            "working tree should keep the user's follow-up prompt uncommitted:\n{working_after}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "commit_already_current");

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("post_commit_local_drift file=") && log.contains("kind=user_follow_up"),
            "follow-up noop closeout should classify post-commit local drift:\n{log}"
        );
        assert!(
            log.contains("post_commit_user_follow_up file="),
            "follow-up noop closeout should record the benign follow-up diagnostic:\n{log}"
        );
        assert!(
            log.contains("commit_noop file=") && log.contains("drift_kind=user_follow_up"),
            "follow-up noop closeout should record the benign drift kind for ops summary:\n{log}"
        );
        assert!(
            !log.contains("prior_patchback_without_response_body file="),
            "follow-up noop closeout must not reopen missed-response repair semantics:\n{log}"
        );
        assert!(
            !log.contains("out_of_band_write file="),
            "classified follow-up prompt drift must not be mislabeled as out-of-band write:\n{log}"
        );
    }
    #[test]
    fn commit_skips_terminal_user_follow_up_noop_closeout() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: previous\n\
            previous body\n\
            <!-- agent:boundary:head -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let committed_state = agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();
        let with_user_follow_up = format!(
            "{}❯ follow-up question\n",
            committed.replace("<!-- /agent:exchange -->\n", "")
        ) + "<!-- /agent:exchange -->\n";
        fs::write(&doc, &with_user_follow_up).unwrap();

        let did_commit =
            commit(&doc).expect("terminal user-follow-up drift should remain a prompt handoff");
        assert!(!did_commit, "no new commit should be created");

        let state_after = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state_after, committed_state,
            "terminal user follow-up drift must not rewrite committed cycle state"
        );

        let working_after = fs::read_to_string(&doc).unwrap();
        assert!(
            working_after.contains("❯ follow-up question"),
            "working tree should preserve the user's follow-up prompt:\n{working_after}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("post_commit_user_follow_up file="),
            "prompt handoff should still be diagnosed:\n{log}"
        );
        assert!(
            log.contains("commit_prompt_handoff_noop file="),
            "prompt handoff should have a non-closeout noop marker:\n{log}"
        );
        assert!(
            !log.contains("commit_noop file=") && !log.contains("commit_already_current file="),
            "terminal prompt handoff must not emit closeout lifecycle noop markers:\n{log}"
        );
    }
    #[test]
    fn postcommit_worktree_check_logs_match_true_for_transient_only_drift() {
        // `#postcommit-ipc-worktree-corruption`: a clean closeout whose working
        // tree differs from HEAD only by the legitimate transient `(HEAD)` /
        // boundary markers must log match=true — the visible document is
        // structurally equal to HEAD, so this is NOT the corruption class.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let head_doc = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: topic\n\
            response body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: commit response");
        let doc = root.join("session.md");

        // Working tree keeps the transient `(HEAD)` annotation + repositioned
        // boundary the user sees post-commit — stripped by the replay normalizer.
        let working = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: topic (HEAD)\n\
            response body\n\
            <!-- agent:boundary:abc123 -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, working).unwrap();

        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            &agent_doc_commit_io::POST_COMMIT_CLEANUP_EFFECTS,
            &doc,
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("postcommit_worktree_check file=") && log.contains("match=true"),
            "transient-only working-tree drift must log a worktree==HEAD proof (match=true):\n{log}"
        );
        assert!(
            !log.contains("match=false"),
            "transient-only drift must not be flagged as corruption:\n{log}"
        );
    }
    #[test]
    fn postcommit_worktree_preserves_carry_forward_superset() {
        // A concurrent user edit carried forward UNCOMMITTED makes the working tree a
        // superset of HEAD (every committed line present, plus a new line). HEAD
        // content is NOT lost, so #pcwc must preserve the tree, never clobber the
        // carried-forward edit.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let head_doc = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: topic\n\
            response body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: commit response");
        let doc = root.join("session.md");

        // Superset: all of HEAD plus a new uncommitted user note after the boundary.
        let superset = format!("{head_doc}\na new uncommitted user note line\n");
        fs::write(&doc, &superset).unwrap();

        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            &agent_doc_commit_io::POST_COMMIT_CLEANUP_EFFECTS,
            &doc,
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("match=false"),
            "superset differs from HEAD:\n{log}"
        );
        assert!(
            !log.contains("postcommit_worktree_auto_reconciled"),
            "a carry-forward superset must NOT be auto-reconciled:\n{log}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            superset,
            "the carried-forward user edit must be preserved untouched"
        );
    }
    #[test]
    fn postcommit_worktree_match_does_not_flush_editor() {
        // When the working tree already equals HEAD there is no drift to clear, so
        // the post-commit check must NOT send a save_document (avoid persisting a
        // possibly-stale editor buffer over an already-correct disk).
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        let _listener = start_fake_listener(root);
        wait_for_listener(root);

        let head_doc = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: topic\n\
            response body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: commit response");
        let doc = root.join("session.md");
        // Working tree already equals HEAD (no edit).

        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            &agent_doc_commit_io::POST_COMMIT_CLEANUP_EFFECTS,
            &doc,
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("postcommit_editor_save_flushed"),
            "a clean match=true working tree must not flush the editor:\n{log}"
        );

        let _ = fs::remove_file(agent_doc_ipc_io::socket_path(root));
    }
    #[test]
    fn postcommit_worktree_preserves_when_content_lost_but_user_work_added() {
        // The tree dropped a committed line BUT also added a carry-forward signal (a
        // `#tag` directive = real next-cycle user work). The ambiguous case fails
        // safe toward PRESERVING the user edit rather than clobbering it to HEAD.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let head_doc = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: first\n\
            first body\n\n\
            ### Re: second\n\
            second body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: commit response");
        let doc = root.join("session.md");

        // `### Re: second` dropped (content loss) AND a new `#tag` directive added.
        let drifted = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: first\n\
            first body\n\
            second body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n\
            follow up on #newtask\n";
        fs::write(&doc, drifted).unwrap();

        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            &agent_doc_commit_io::POST_COMMIT_CLEANUP_EFFECTS,
            &doc,
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("postcommit_worktree_auto_reconciled"),
            "content loss WITH new user work must not be auto-reconciled:\n{log}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            drifted,
            "ambiguous drift with new user work must be preserved"
        );
    }

    #[test]
    fn postcommit_worktree_observe_only_never_reverts_lost_content() {
        // #realtimecutover: the legacy revert tower used to write HEAD back over a
        // working tree that LOST committed content (pure corruption, no new user
        // work). That revert is RIPPED OUT — the realtime replica owns disk
        // reconciliation — so the post-commit check now only LOGS match=false and
        // leaves the working tree exactly as-is (it must never clobber it).
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let head_doc = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: first\n\
            first body\n\n\
            ### Re: second\n\
            second body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: commit response");
        let doc = root.join("session.md");

        // Pure corruption: `### Re: second` dropped, NOTHING added (the exact shape
        // the old code auto-reconciled back to HEAD).
        let corrupted = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: first\n\
            first body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:boundary:abc123 -->\n";
        fs::write(&doc, corrupted).unwrap();

        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            &agent_doc_commit_io::POST_COMMIT_CLEANUP_EFFECTS,
            &doc,
        );

        // Observe-only: drift is logged, but NOTHING is reverted.
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("postcommit_worktree_check") && log.contains("match=false"),
            "drift must be logged for observability:\n{log}"
        );
        assert!(
            !log.contains("postcommit_worktree_auto_reconciled"),
            "the legacy revert must be gone — no auto-reconcile:\n{log}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            corrupted,
            "the working tree must be left untouched (realtime replica owns reconciliation)"
        );
    }

    #[test]
    fn postcommit_worktree_preserves_when_content_lost_but_queue_work_added() {
        // A markdown queue mirror is real next-cycle work too. If the editor
        // buffer lost committed content and gained a pinned queue item, the
        // post-commit check must preserve the buffer instead of reconciling it
        // back to HEAD and deleting the queue addition.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let head_doc = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: first\n\
            first body\n\n\
            ### Re: second\n\
            second body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:queue priority go -->\n\
            - do [#existing]\n\
            <!-- /agent:queue -->\n\
            <!-- agent:backlog priority queue -->\n\
            - [ ] [#existing] existing task\n\
            <!-- /agent:backlog -->\n\
            <!-- agent:boundary:abc123 -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: commit response");
        let doc = root.join("session.md");

        let drifted = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: first\n\
            first body\n\
            second body\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:queue priority go -->\n\
            - do [#existing]\n\
            - :pushpin: do [#advance-review]\n\
            <!-- /agent:queue -->\n\
            <!-- agent:backlog priority queue -->\n\
            - [ ] [#existing] existing task\n\
            <!-- /agent:backlog -->\n\
            <!-- agent:boundary:abc123 -->\n";
        fs::write(&doc, drifted).unwrap();

        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            &agent_doc_commit_io::POST_COMMIT_CLEANUP_EFFECTS,
            &doc,
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("postcommit_worktree_auto_reconciled"),
            "content loss WITH pinned queue work must not be auto-reconciled:\n{log}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            drifted,
            "ambiguous drift with pinned queue work must be preserved"
        );
    }

    #[test]
    fn commit_already_current_commits_preserved_queue_additions_neutralized_by_replay() {
        // #editorbufwin P2: queue-only drift is neutralized by replay hashing, so
        // an already-current snapshot used to close as a no-op and leave the
        // operator's queue addition local. The preserved queue prompt must become
        // durable in a follow-up commit while staying live for the next drain.
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let head_doc = "---\nagent_doc_session: test\nqueue_active: true\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: prior\n\
            response body\n\
            <!-- agent:boundary:abc123 -->\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:queue priority go -->\n\
            - do [#existing]\n\
            <!-- /agent:queue -->\n";
        commit_file(root, "session.md", head_doc, "agent-doc: prior response");
        let doc = root.join("session.md");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            head_doc,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(head_doc), Some(head_doc)).unwrap();
        agent_doc_cycle_state_io::record_ipc_snapshot_adoption_blocked(&doc)
            .unwrap()
            .expect("cycle state should be present");

        let visible_with_queue_add = head_doc.replace(
            "- do [#existing]\n",
            "- do [#existing]\n- :pushpin: do [#advance-review]\n",
        );
        fs::write(&doc, &visible_with_queue_add).unwrap();

        let did_commit = commit(&doc).expect("queue-only drift should commit");
        assert!(
            did_commit,
            "queue-only preserved editor drift must create a follow-up commit"
        );

        let head_after = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_after.contains("- :pushpin: do [#advance-review]\n"),
            "HEAD must include the preserved queue addition:\n{head_after}"
        );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snapshot_after.contains("- :pushpin: do [#advance-review]\n"),
            "snapshot must make the queue addition durable for session-check:\n{snapshot_after}"
        );
        let working_after = fs::read_to_string(&doc).unwrap();
        assert!(
            working_after.contains("- :pushpin: do [#advance-review]\n"),
            "visible document must keep the queue addition live:\n{working_after}"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("reason=preserved_queue_addition_replay_neutralized"),
            "commit should log the replay-neutralized queue recovery:\n{log}"
        );
        assert!(
            !log.contains("commit_already_current file="),
            "the queue addition must not be closed as an already-current no-op:\n{log}"
        );
    }

    #[test]
    fn commit_already_current_repairs_transient_working_tree_churn() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/patches")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: newer\n\
            body\n\
            <!-- agent:boundary:head-boundary -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let transient = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: newer (HEAD)\n\
            body\n\
            <!-- agent:boundary:fresh-boundary -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, transient).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("HEAD-current closeout should succeed");
        assert!(
            !did_commit,
            "transient-only churn should close as already committed"
        );

        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working, committed,
            "working tree should be restored to clean HEAD when only transient churn differed"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snap, committed,
            "snapshot should also be restored to clean HEAD after transient cleanup"
        );

        assert!(
            !root.join(".agent-doc/patches/vcs-refresh.signal").exists(),
            "no-op closeout must not resurrect the removed filesystem VCS-refresh sidecar"
        );
    }
    #[test]
    fn commit_success_repairs_transient_working_tree_churn_after_real_commit() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/patches")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let initial = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ❯ Initial prompt\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, initial).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            initial,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // Opt in to post-closeout publication, then make the configured
        // upstream diverge. The closeout commit below must remain successful
        // even though its best-effort push is rejected as non-fast-forward.
        fs::write(
            root.join(".agent-doc/config.toml"),
            "[commit]\npush = \"ff-only\"\n",
        )
        .unwrap();
        let remote_dir = tempfile::TempDir::new().unwrap();
        Command::new("git")
            .current_dir(remote_dir.path())
            .args(["init", "--bare"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args([
                "remote",
                "add",
                "origin",
                remote_dir.path().to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(["push", "-u", "origin", "HEAD"])
                .status()
                .unwrap()
                .success()
        );
        let peer_dir = tempfile::TempDir::new().unwrap();
        assert!(
            Command::new("git")
                .current_dir(peer_dir.path())
                .args(["clone", remote_dir.path().to_str().unwrap(), "."])
                .status()
                .unwrap()
                .success()
        );
        Command::new("git")
            .current_dir(peer_dir.path())
            .args(["config", "user.email", "peer@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(peer_dir.path())
            .args(["config", "user.name", "Peer"])
            .output()
            .unwrap();
        commit_file(
            peer_dir.path(),
            "peer.txt",
            "remote advance\n",
            "peer advance",
        );
        assert!(
            Command::new("git")
                .current_dir(peer_dir.path())
                .args(["push", "origin", "HEAD"])
                .status()
                .unwrap()
                .success()
        );
        let remote_before = Command::new("git")
            .current_dir(remote_dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(remote_before.status.success());
        let remote_before = String::from_utf8(remote_before.stdout).unwrap();

        let _listener = start_fake_listener(root);
        wait_for_listener(root);

        let committed = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ❯ Initial prompt\n\
            ### Re: closeout follow-up — gpt-5\n\
            body\n\
            <!-- agent:boundary:committed-boundary -->\n\
            <!-- /agent:exchange -->\n";
        let transient = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ❯ Initial prompt\n\
            ### Re: closeout follow-up — gpt-5 (HEAD)\n\
            body\n\
            <!-- agent:boundary:fresh-boundary -->\n\
            <!-- /agent:exchange -->\n";
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        fs::write(&doc, transient).unwrap();

        let did_commit = commit(&doc).expect("real closeout commit should succeed");
        assert!(did_commit, "snapshot should produce a real git commit");

        let remote_after = Command::new("git")
            .current_dir(remote_dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(remote_after.status.success());
        assert_eq!(
            String::from_utf8(remote_after.stdout).unwrap(),
            remote_before,
            "the rejected post-closeout push must not rewrite the remote"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("post_closeout_push status=rejected mode=ff-only"),
            "the advisory rejection should be observable without invalidating closeout:\n{log}"
        );

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document should be readable from HEAD after commit");
        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working, head,
            "post-commit cleanup should restore the working tree to the committed HEAD blob"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snap, head,
            "snapshot should stay aligned with the committed HEAD blob"
        );

        let status = agent_doc_git_io::status::tracked_modified_paths(&doc).unwrap();
        assert!(
            status.is_empty(),
            "post-commit cleanup should leave no tracked worktree dirtiness for the document: {status:?}"
        );
    }
    #[test]
    fn commit_fails_closed_when_committed_historical_response_mutates_status() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let stale_snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Before.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Completed.\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, stale_snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "After.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Completed.\n\n",
            "do #done. spec-test-commit-push\n",
            "### Re: do `#done` — codex\n\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, head).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual repair", "--no-verify"])
            .output()
            .unwrap();

        let working = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "After. Tuned manually.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Completed.\n\n",
            "do #done. spec-test-commit-push\n",
            "### Re: do `#done` — codex\n\n",
            "Done.\n",
            "<!-- agent:boundary:live -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, working).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(stale_snapshot), Some(working))
            .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(stale_snapshot),
            Some(working),
            "sha256",
            None,
        )
        .unwrap();

        let head_before = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let err =
            commit(&doc).expect_err("status-mutating historical patchback should fail closed");
        let head_after = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();

        assert!(
            err.to_string()
                .contains("committed historical response patchback"),
            "error should explain the blocked historical patchback:\n{err}"
        );
        assert_eq!(
            String::from_utf8_lossy(&head_before.stdout),
            String::from_utf8_lossy(&head_after.stdout),
            "HEAD should stay on the already-committed response instead of creating a rewind commit"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snap, stale_snapshot,
            "snapshot must stay on the pre-repair baseline when the historical patchback is rejected"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::ResponseCaptured);
        assert_eq!(state.last_event, "response_captured");

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_committed_historical_patchback file="),
            "blocked historical patchback should be recorded in ops.log:\n{log}"
        );
        assert!(
            !log.contains("snapshot_repair file="),
            "rejected historical patchback must not rewrite the snapshot:\n{log}"
        );
    }
    #[test]
    fn commit_already_current_repairs_response_heading_attribution_drift() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: topic — gpt-5\n\
            body\n\
            <!-- agent:boundary:committed-id -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let drifted = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: topic — codex (HEAD)\n\
            body\n\
            <!-- agent:boundary:stale-id -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, drifted).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("heading attribution drift should self-heal");
        assert!(!did_commit, "repair should close as already committed");

        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working, committed,
            "working tree should be restored to the committed response heading and boundary"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snap, committed,
            "snapshot should also return to committed HEAD"
        );
    }
    #[test]
    fn commit_already_current_repairs_stale_agent_response_collapse_and_commits_queue_follow_up() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/patches")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: #vbc1 next backlog — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> [#jblive160]\n\n",
            "Backlog complete.\n\n",
            "Proof:\n",
            "- Confidence: high.\n",
            "- Escalation: none.\n\n",
            "### Re: #queueeditloss — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> [#queueeditloss]\n\n",
            "Implemented queue fix.\n\n",
            "Proof:\n",
            "- Changed paths: `write.rs`.\n",
            "- Verification: `make check`.\n",
            "- Confidence: high.\n",
            "- Escalation: none.\n",
            "<!-- agent:boundary:head-boundary -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n"
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let drifted = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: #vbc1 next backlog — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> [#queueeditloss]\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> [#jblive160]\n\n",
            "Backlog complete.\n\n",
            "Proof:\n",
            "- Confidence: high.\n",
            "- Escalation: none.\n",
            "Implemented queue fix.\n\n",
            "Proof:\n",
            "- Verification: `make check`.\n",
            "- Changed paths: `write.rs`.\n",
            "- Confidence: high.\n",
            "- Escalation: none.\n",
            "<!-- agent:boundary:live-boundary -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- do [#submitdiag] Add diagnostics for JB Run Agent Doc submit misses?\n",
            "<!-- /agent:queue -->\n"
        );
        fs::write(&doc, drifted).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("stale response collapse should self-heal");
        assert!(
            did_commit,
            "repair should commit the preserved queue follow-up after cleaning the exchange"
        );

        let head_after = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_after.contains("### Re: #vbc1 next backlog"),
            "committed exchange response must be restored:\n{head_after}"
        );
        assert!(
            head_after.contains("### Re: #queueeditloss"),
            "second committed exchange response must be restored:\n{head_after}"
        );
        assert!(
            !head_after.contains("<!-- agent:boundary:live-boundary -->"),
            "stale live boundary must not survive in HEAD:\n{head_after}"
        );
        assert!(
            head_after.contains(
                "- do [#submitdiag] Add diagnostics for JB Run Agent Doc submit misses?\n"
            ),
            "preserved queue follow-up must be durable in HEAD:\n{head_after}"
        );
        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains(
                "- do [#submitdiag] Add diagnostics for JB Run Agent Doc submit misses?\n"
            ),
            "queue follow-up must remain visible:\n{working}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains(
                "- do [#submitdiag] Add diagnostics for JB Run Agent Doc submit misses?\n"
            ),
            "snapshot must include the committed queue follow-up:\n{snap}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("stale_agent_response_collapse_cleanup file=")
                && log.contains("preserved_local_drift=true"),
            "repair should leave durable evidence that only the exchange collapse was cleaned:\n{log}"
        );
        assert!(
            log.contains("reason=preserved_queue_addition_replay_neutralized"),
            "queue follow-up commit should log the replay-neutralized recovery:\n{log}"
        );
    }
    #[test]
    fn commit_identifies_post_commit_local_working_tree_edits() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: state\n\
            clean committed response\n\
            <!-- agent:boundary:head-boundary -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let working = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: state\n\
            clean committed response plus later local edit\n\
            <!-- agent:boundary:live-boundary -->\n\
            <!-- /agent:exchange -->\n\n\
            <!-- later local note -->\n";
        fs::write(&doc, working).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let did_commit = commit(&doc).expect("HEAD-current local edits should close as no-op");
        assert!(
            !did_commit,
            "later local edits on top of HEAD must stay uncommitted"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "commit_already_current");

        let working_after = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working_after, working,
            "commit should not overwrite later local edits when HEAD is already current"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("post_commit_local_drift file=")
                && log.contains("kind=working_tree_edits"),
            "working-tree edits should be classified as post-commit local drift:\n{log}"
        );
        assert!(
            log.contains("commit_noop file=") && log.contains("drift_kind=working_tree_edits"),
            "working-tree noop should record its anomalous drift kind for ops summary:\n{log}"
        );
        assert!(
            !log.contains("out_of_band_write file="),
            "classified post-commit local drift should not be mislabeled as out-of-band write:\n{log}"
        );
        assert!(
            !log.contains("drift_warning file="),
            "post-commit local drift should not be mislabeled as a generic out-of-band write:\n{log}"
        );
    }
    #[test]
    fn commit_fails_closed_when_reaped_backlog_ids_reappear_before_closeout() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let cleaned = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keep1] Keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, cleaned).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            cleaned,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(cleaned), Some(cleaned)).unwrap();
        agent_doc_cycle_state_io::record_reaped_pending_ids(&doc, &["gone1".to_string()])
            .unwrap()
            .unwrap();

        let resurrected = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [/] [#gone1] Resurrected by stale editor state\n",
            "- [ ] [#keep1] Keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, resurrected).unwrap();

        let err = commit(&doc).expect_err("reintroduced reaped ids must fail closed");
        let message = err.to_string();
        assert!(message.contains("#gone1"), "unexpected error: {message}");
        assert!(
            message.contains("reappeared in the live file"),
            "unexpected error: {message}"
        );

        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(head.status.success(), "git show HEAD:session.md failed");
        let committed = String::from_utf8_lossy(&head.stdout);
        assert!(
            !committed.contains("[#gone1]"),
            "HEAD must stay at the cleaned backlog state:\n{committed}"
        );
    }
    #[test]
    fn commit_blocks_bypassed_response_patchback_on_head_current() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let readme = root.join("README.md");
        fs::write(&readme, "# test\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let committed = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: state\n\
            clean committed response\n\
            <!-- agent:boundary:head-boundary -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let bypassed = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: state\n\
            clean committed response\n\
            \n\
            do #later. spec-test-build-install-commit-push\n\
            \n\
            ### Re: bypassed\n\
            landed outside agent-doc\n\
            <!-- agent:boundary:live-boundary -->\n\
            <!-- /agent:exchange -->\n";
        fs::write(&doc, bypassed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(bypassed)).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(committed),
            Some(bypassed),
            "sha256",
            None,
        )
        .unwrap();

        let err = commit(&doc).expect_err("bypassed response patchback should fail closed");
        let message = err.to_string();
        assert!(
            message.contains("direct response patchback without agent-doc cycle"),
            "error should explain the bypassed patchback:\n{message}"
        );
        assert!(
            message.contains("### Re: bypassed"),
            "error should surface the offending heading:\n{message}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::ResponseCaptured);
        assert_eq!(state.last_event, "response_captured");

        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !head_doc.contains("### Re: bypassed"),
            "HEAD must stay on the last binary-owned patchback:\n{head_doc}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_bypassed_patchback file="),
            "ops log should record the blocked bypassed patchback:\n{log}"
        );
    }

    #[test]
    fn commit_accepts_a_materialized_response_owned_by_the_active_capture() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);
        commit_file(root, "README.md", "# test\n", "initial");

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the prompt\n",
            "<!-- agent:boundary:head-boundary -->\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: Please answer the prompt — gpt-5\n\n",
            "Recovered answer from the durable capture.\n",
            "<!-- /patch:exchange -->\n"
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(committed),
            Some(committed),
            &capture.response_sha256,
            Some(&capture.cycle_id),
        )
        .unwrap();

        let visible = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the prompt\n",
            "### Re: Please answer the prompt — gpt-5\n\n",
            "Recovered answer from the durable capture.\n",
            "<!-- agent:boundary:visible-boundary -->\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, visible).unwrap();

        assert!(
            commit(&doc).expect("the active durable capture owns this response patchback"),
            "the recovered response should produce a real commit"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed session document");
        assert!(head.contains("Recovered answer from the durable capture."));
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("commit_blocked_bypassed_patchback file="),
            "capture-owned materialization must not be classified as a direct bypass:\n{log}"
        );
    }

    /// GH #144 follow-up: after the editor route is unregistered and its last
    /// replica disappears, session-check names `agent-doc commit` as the
    /// recovery. The response may exist only in controller authority because
    /// the native save was rejected; commit must materialize that exact durable
    /// capture instead of checking the older snapshot and prescribing itself
    /// forever.
    #[test]
    fn commit_recovers_exact_capture_from_unregistered_zero_replica_authority() {
        use agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD as N;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: zero-live-recovery\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the stranded prompt\n",
            "<!-- agent:boundary:head-boundary -->\n",
            "<!-- /agent:exchange -->\n"
        );
        commit_file(root, "session.md", committed, "add stranded session");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: Please answer the stranded prompt — gpt-5\n\n",
            "Recovered only from controller authority.\n",
            "<!-- /patch:exchange -->\n"
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(committed),
            Some(committed),
            &capture.response_sha256,
            Some(&capture.cycle_id),
        )
        .unwrap();
        agent_doc_cycle_state_io::record_ipc_snapshot_adoption_blocked(&doc).unwrap();

        let authority = concat!(
            "---\nagent_doc_session: zero-live-recovery\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please answer the stranded prompt\n",
            "### Re: Please answer the stranded prompt — gpt-5\n\n",
            "Recovered only from controller authority.\n",
            "<!-- agent:boundary:authority-boundary -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let editor_pid = std::process::id();
        let editor_identity = "test-zero-live-editor-recovery";
        let canonical = doc.canonicalize().unwrap();
        let document_hash = agent_doc_hash::document_id_for_path(&canonical);
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[
                agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
                    document_hash: document_hash.clone(),
                    pid: editor_pid.into(),
                    tag: editor_identity.to_string(),
                },
                agent_doc_reliable_sync_io::liveness::LivenessOp::Register(
                    agent_doc_reliable_sync_io::liveness::EditorRegistration {
                        document_hash,
                        pid: editor_pid.into(),
                        path: canonical.to_string_lossy().into_owned(),
                        editor_id: editor_identity.to_string(),
                        editor_kind: "test".to_string(),
                        editor_version: "test".to_string(),
                        capabilities: vec![
                            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY.to_string(),
                            agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY.to_string(),
                        ],
                        timestamp_ms,
                        activation_receipt: None,
                    },
                ),
            ]);
        let (client_id, _) =
            agent_doc_crdt_relay_io::register_replica_for_file(&doc, editor_identity)
                .unwrap()
                .expect("the fixture editor replica must attach");
        let write = agent_doc_crdt_relay_io::apply_cp_write_for_file(
            &doc,
            committed,
            authority,
            "test_zero_live_capture_authority",
        )
        .unwrap()
        .expect("the captured response must enter controller authority");
        assert_eq!(write.live_editors, 1);
        agent_doc_crdt_relay_io::with_hub(&doc, |hub| {
            assert!(hub.disconnect(client_id));
            assert_eq!(hub.live_count(), 0);
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), committed);

        for attempt in 0..N {
            agent_doc_write_converge_io::record_ipc_socket_ack_failure(
                root,
                &doc,
                Some(&format!("zero-live-{attempt}")),
                "native_editor_save_request",
                agent_doc_ipc_protocol::SocketDeliveryFailure::Rejected,
            )
            .unwrap();
        }
        let ownership = agent_doc_document_realtime_io::observed_retained_write_ownership(&doc);
        assert!(ownership.editor_route_unowned, "{ownership:?}");
        assert!(ownership.verdict().commit_is_the_named_recovery());

        assert!(
            commit(&doc).expect("the prescribed commit recovery must terminate"),
            "the authoritative response cut should produce one real commit"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed session document");
        assert!(head.contains("Recovered only from controller authority."));
        assert_eq!(
            head.matches("Recovered only from controller authority.")
                .count(),
            1,
            "recovery must preserve exact-once response materialization"
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_adopted_unowned_editor_capture_authority"),
            "the narrow recovery must audit its proof basis:\n{log}"
        );
        assert!(
            !log.contains("commit_blocked_missing_captured_response"),
            "the prescribed recovery must not return its old self-loop refusal:\n{log}"
        );
    }

    #[test]
    fn commit_blocks_committed_historical_patchback_that_mutates_status() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Before.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: state\n",
            "clean committed response\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "After.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: state\n",
            "clean committed response\n\n",
            "do #patchbypass. spec-test-build-install-commit-push\n",
            "### Re: #patchbypass — gpt-5\n\n",
            "Implemented.\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, committed).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(committed)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(snapshot),
            Some(committed),
        )
        .unwrap();

        let err =
            commit(&doc).expect_err("status-mutating historical patchback should fail closed");
        let message = err.to_string();
        assert!(
            message.contains("committed historical response patchback"),
            "error should explain the committed historical patchback:\n{message}"
        );
        assert!(
            message.contains("typed_component_drift")
                || message.contains("status+exchange")
                || message.contains("status"),
            "error should surface the out-of-band mutation kind:\n{message}"
        );

        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_blocked_committed_historical_patchback file="),
            "ops log should record the blocked historical patchback:\n{log}"
        );
    }
    // #compactdrift — a clean exchange-only compaction (responses archived, every
    // NON-exchange component preserved) must NOT trip the committed-historical
    // `typed_component_drift` / out-of-band patchback guard. HEAD legitimately still
    // holds the last finalized `### Re:` response(s); the post-compact snapshot/file
    // archived them. With no non-exchange drift this is the benign steady state, so
    // `commit` must adopt the compacted document instead of failing closed with
    // "refusing to auto-adopt committed historical response patchback".
    #[test]
    fn commit_allows_clean_exchange_only_compaction() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        // HEAD: pre-compact committed state with a finalized response carrying the
        // exact `### Re: do [#rtwbcast]` marker the live repro reported, plus a stable
        // status + backlog (non-exchange components).
        let pre_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "rtwbcast landed.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Earlier work.\n\n",
            "do #rtwbcast. spec-test-build-install-commit-push\n",
            "### Re: do [#rtwbcast] — multi-editor CRDT broadcast — opus-4-8\n\n",
            "Implemented the broadcast rung.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#follow] keep an eye on convergence\n",
            "<!-- /agent:backlog -->\n",
        );
        fs::write(&doc, pre_compact).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            pre_compact,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "finalized rtwbcast", "--no-verify"])
            .output()
            .unwrap();

        // Post-compact document: exchange archived to a Session Summary, status +
        // backlog preserved exactly. Snapshot + working tree both hold this (the
        // normal post-archival state after compact refreshes the snapshot).
        let post_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "rtwbcast landed.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "Archived 2 response topic(s) to .agent-doc/archives/session-20260613.md\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#follow] keep an eye on convergence\n",
            "<!-- /agent:backlog -->\n",
        );
        fs::write(&doc, post_compact).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            post_compact,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        commit(&doc).expect("clean exchange-only compaction must not fail closed");

        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_doc.contains("### Session Summary"),
            "HEAD should hold the compacted document after commit:\n{head_doc}"
        );
        assert!(
            !head_doc.contains("### Re: do [#rtwbcast]"),
            "the archived response must not remain in HEAD after compaction:\n{head_doc}"
        );
    }

    // `#jb-compact-commit-historical-patchback-guard`: the live "Compact Exchange
    // left the summary uncommitted" defect. When a compaction's authoritative
    // (post-compact) snapshot diverges from a pre-compact HEAD in a NON-exchange
    // component too (e.g. a concurrent queue/status reconciliation), the commit
    // classifies HEAD's `### Re:` turns as `typed_component_drift` committed
    // historical patchback and fails closed — so `agent-doc compact --commit`
    // silently leaves HEAD pre-compact. The compaction-aware commit entry
    // (`commit_with_authoritative_compaction`) must adopt the compacted document:
    // the dropped turns were archived first and the caller verifies HEAD landed.
    // Plain `commit` must STILL block (the guard is intact for non-compaction).
    #[test]
    fn authoritative_compaction_commits_past_historical_patchback_guard() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let doc = root.join("session.md");
        // Post-compact authoritative state: exchange archived to a Session Summary
        // AND a non-exchange status change (the divergence that trips
        // `typed_component_drift`). Snapshot + working tree both hold it.
        let post_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "compacted.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "Archived 2 response topic(s) to .agent-doc/archives/session-20260712.md\n",
            "<!-- /agent:exchange -->\n",
        );
        // Pre-compact HEAD: the two `### Re:` turns still present, and a DIFFERENT
        // status (non-exchange drift) so the committed-historical guard classifies
        // this as `typed_component_drift`, not a clean exchange-only compaction.
        let pre_compact_head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "before compaction.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: first — gpt-5\n\n",
            "First answer.\n\n",
            "### Re: second — opus-4-8\n\n",
            "Second answer.\n",
            "<!-- /agent:exchange -->\n",
        );
        commit_file(root, "session.md", pre_compact_head, "pre-compact HEAD");
        // `commit_compacted_authoritative` re-asserts the authoritative compacted
        // SNAPSHOT before committing, while the working-tree file still lags
        // pre-compact (the editor-IPC-async window `#jb-compact-commit-editor-ipc-async`):
        // snapshot = compacted, disk = pre-compact. This is the split that makes
        // `snapshot_matches_current_file` false and trips the historical-patchback
        // guard.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            post_compact,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        fs::write(&doc, pre_compact_head).unwrap();

        // Plain commit must still fail closed — the guard is intact for
        // non-compaction callers.
        let err =
            commit(&doc).expect_err("plain commit must still block the historical patchback drift");
        assert!(
            err.to_string()
                .contains("committed historical response patchback"),
            "plain commit should block with the historical patchback error:\n{err}"
        );

        // The compaction-aware entry adopts the compacted document.
        commit_with_authoritative_compaction(&doc)
            .expect("authoritative compaction must commit past the guard");
        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_doc.contains("### Session Summary"),
            "HEAD must hold the compacted document after the compaction commit:\n{head_doc}"
        );
        assert!(
            !head_doc.contains("### Re: first") && !head_doc.contains("### Re: second"),
            "the archived turns must not remain in HEAD after compaction:\n{head_doc}"
        );
    }

    // #jb-compact-commit-left-uncommitted: a CLEAN exchange-only compaction (no
    // non-exchange component divergence) does NOT trip the `typed_component_drift`
    // patchback guard covered by the test above. Instead
    // `repair_committed_historical_snapshot_drift` classifies the compacted
    // snapshot as stale exchange drift and reverts it back to the pre-compact HEAD,
    // so the commit no-ops ("staged snapshot already matches HEAD") and the
    // compaction closeout's `verify_compact_head_landed` reports uncommitted
    // compaction drift — the live `sampleportal.md` incident. The
    // authoritative-compaction scope must suppress that repair so the compacted
    // snapshot lands in HEAD.
    #[test]
    fn authoritative_compaction_commits_past_historical_snapshot_repair() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let doc = root.join("session.md");
        // Clean exchange-only compaction: only the Exchange component changes
        // (the archived `### Re:` turns collapse to a Session Summary). No status
        // divergence, so this exercises the historical-snapshot REPAIR path, not
        // the typed-component-drift guard.
        let post_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "Archived 2 response topic(s) to .agent-doc/archives/session-20260712.md\n",
            "<!-- /agent:exchange -->\n",
        );
        let pre_compact_head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: first — gpt-5\n\n",
            "First answer.\n\n",
            "### Re: second — opus-4-8\n\n",
            "Second answer.\n",
            "<!-- /agent:exchange -->\n",
        );
        commit_file(root, "session.md", pre_compact_head, "pre-compact HEAD");
        // snapshot = compacted (authoritative, re-asserted by the compaction
        // closeout inside the Git-native commit transaction); working tree / realtime
        // resolution = pre-compact (editor-IPC-async lag or a frozen reliable-sync
        // canonical). This is the split that, without the scope guard, lets the
        // historical-snapshot repair revert the compacted snapshot to HEAD.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            post_compact,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        fs::write(&doc, pre_compact_head).unwrap();

        commit_with_authoritative_compaction(&doc)
            .expect("authoritative compaction must commit the compacted snapshot");
        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_doc.contains("### Session Summary"),
            "HEAD must hold the compacted document after the compaction commit:\n{head_doc}"
        );
        assert!(
            !head_doc.contains("### Re: first") && !head_doc.contains("### Re: second"),
            "archived turns must not remain in HEAD after compaction:\n{head_doc}"
        );
    }

    #[test]
    fn repair_historical_snapshot_drift_accepts_committed_capture_with_queue_mutation() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        init_repo(root);

        let doc = root.join("session.md");
        let stale_snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- [ ] [#old] old work\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(root, "session.md", stale_snapshot, "initial session");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: go-mode backlog - gpt-5\n\n",
            "The response is already committed.\n",
            "<!-- /patch:exchange -->\n",
        );
        let head = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "### Re: go-mode backlog - gpt-5 (HEAD)\n\n",
            "The response is already committed.\n",
            "<!-- agent:boundary:new -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- [x] [#old] old work\n",
            "- [ ] [#next] next work\n",
            "<!-- /agent:queue -->\n",
        );
        commit_file(
            root,
            "session.md",
            head,
            "committed response with queue mutation",
        );

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(stale_snapshot),
            Some(head),
        )
        .unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();

        let repaired = agent_doc_repair_io::repair_committed_historical_snapshot_drift(&doc)
            .expect("committed capture proof should repair stale snapshot");

        assert_eq!(repaired, Some("committed_capture"));
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            Some(head.to_string())
        );
        let log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("snapshot_repair file=")
                && log.contains("reason=committed_capture")
                && log.contains("basis=head"),
            "repair should be audited as committed-capture snapshot refresh:\n{log}"
        );
    }

    #[test]
    fn commit_allows_clean_exchange_only_compaction_with_head_marker_worktree() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let pre_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "stable status.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older - gpt-5\n\n",
            "Earlier work.\n\n",
            "do #compactdrift. spec-test-build-install-commit-push\n",
            "### Re: #compactdrift-agent - gpt-5\n\n",
            "Implemented.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- do [#compactdrift-agent]\n",
            "- do [#next]\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, pre_compact).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            pre_compact,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "finalized compactdrift", "--no-verify"])
            .output()
            .unwrap();

        let post_compact_snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "stable status.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "Archived compactdrift responses.\n\n",
            "### Re: #compactdrift-agent - gpt-5\n\n",
            "Verified compact drift.\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- do [#next]\n",
            "<!-- /agent:queue -->\n",
        );
        let post_compact_worktree = post_compact_snapshot.replace(
            "### Re: #compactdrift-agent - gpt-5",
            "### Re: #compactdrift-agent - gpt-5 (HEAD)",
        );
        fs::write(&doc, &post_compact_worktree).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            post_compact_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let result = commit(&doc);
        assert!(
            result.is_ok(),
            "transient (HEAD) marker drift must not trip the committed-historical guard: {:?}",
            result.err().map(|e| e.to_string())
        );

        let head_doc = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head_doc.contains("### Session Summary"),
            "HEAD should hold the compacted document after commit:\n{head_doc}"
        );
        assert!(
            !head_doc.contains("do #compactdrift. spec-test-build-install-commit-push"),
            "the archived historical response prompt must not remain in HEAD:\n{head_doc}"
        );
    }
    // #compactdrift — the recovery shape: compact archived the exchange and refreshed
    // the working tree, but the snapshot was left STALE at the pre-compact size (the
    // reported "snapshot stale at pre-compact size vs the compacted visible file").
    // With no concurrent wedged write and no non-exchange drift, `agent-doc commit`
    // recovery must adopt the compacted file rather than fail closed on the historical
    // `### Re:` marker.
    #[test]
    fn commit_recovers_stale_pre_compact_snapshot_without_wedge() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc = root.join("session.md");
        let pre_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "rtwbcast landed.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Earlier work.\n\n",
            "do #rtwbcast. spec-test-build-install-commit-push\n",
            "### Re: do [#rtwbcast] — multi-editor CRDT broadcast — opus-4-8\n\n",
            "Implemented the broadcast rung.\n",
            "<!-- /agent:exchange -->\n",
        );
        // HEAD is still the pre-compact committed state (compact's own commit failed).
        fs::write(&doc, pre_compact).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            pre_compact,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "finalized rtwbcast", "--no-verify"])
            .output()
            .unwrap();

        // Working tree = compacted; snapshot left STALE at the pre-compact bytes.
        let post_compact = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "rtwbcast landed.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "Archived 2 response topic(s) to .agent-doc/archives/session-20260613.md\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, post_compact).unwrap();
        // snapshot intentionally NOT refreshed — still pre_compact.

        let result = commit(&doc);
        assert!(
            result.is_ok(),
            "stale-pre-compact-snapshot recovery must not fail closed: {:?}",
            result.err().map(|e| e.to_string())
        );
    }
    #[test]
    fn commit_in_submodule_with_symlinked_absolute_path() {
        use std::fs;
        let outer_dir = tempfile::TempDir::new().unwrap();
        let outer = outer_dir.path();
        let link_dir = tempfile::TempDir::new().unwrap();
        let link_path = link_dir.path().join("workspace");

        // Create symlink: workspace -> outer
        std::os::unix::fs::symlink(outer, &link_path).unwrap();

        // Initialize a "submodule" origin repo
        let sub_dir = tempfile::TempDir::new().unwrap();
        let sub_origin = sub_dir.path();
        Command::new("git")
            .current_dir(sub_origin)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(sub_origin)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(sub_origin)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(sub_origin)
            .args(["config", "protocol.file.allow", "always"])
            .output()
            .unwrap();
        fs::write(sub_origin.join("README.md"), "# sub\n").unwrap();
        Command::new("git")
            .current_dir(sub_origin)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(sub_origin)
            .args(["commit", "-m", "init sub", "--no-verify"])
            .output()
            .unwrap();

        // Initialize the outer repo (via real path, as git would)
        Command::new("git")
            .current_dir(outer)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(outer)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(outer)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(outer)
            .args(["config", "protocol.file.allow", "always"])
            .output()
            .unwrap();
        fs::write(outer.join("README.md"), "# outer\n").unwrap();
        Command::new("git")
            .current_dir(outer)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(outer)
            .args(["commit", "-m", "init outer", "--no-verify"])
            .output()
            .unwrap();

        // Add submodule
        let sub_url = format!("file://{}", sub_origin.display());
        let sub_status = Command::new("git")
            .current_dir(outer)
            .args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &sub_url,
                "src/sub",
            ])
            .output()
            .unwrap();
        assert!(
            sub_status.status.success(),
            "submodule add failed: {}",
            String::from_utf8_lossy(&sub_status.stderr)
        );
        Command::new("git")
            .current_dir(outer)
            .args(["commit", "-m", "add submodule", "--no-verify"])
            .output()
            .unwrap();

        let submodule_path = outer.join("src/sub");
        Command::new("git")
            .current_dir(&submodule_path)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(&submodule_path)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        // Create and track the document inside the submodule
        let doc_real = submodule_path.join("session.md");
        let content =
            "---\nagent_doc_session: test\n---\n\n## Assistant\n\nresponse\n\n## User\n\n";
        fs::write(&doc_real, content).unwrap();
        Command::new("git")
            .current_dir(&submodule_path)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(&submodule_path)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // Modify the file and create snapshot
        let new_content = "---\nagent_doc_session: test\n---\n\n## Assistant\n\nresponse\n\n## Assistant\n\nupdated\n\n## User\n\n";
        fs::write(&doc_real, new_content).unwrap();
        let project_root =
            agent_doc_project_root_io::project_root_containing(&doc_real.canonicalize().unwrap())
                .unwrap_or_else(|| outer.to_path_buf());
        let snap_rel = agent_doc_fs::snapshot_path_for(&doc_real).unwrap();
        let snap_abs = project_root.join(&snap_rel);
        fs::create_dir_all(snap_abs.parent().unwrap()).unwrap();
        fs::write(&snap_abs, new_content).unwrap();

        // Access the file via the SYMLINK path — this is the bug scenario
        let doc_via_symlink = link_path.join("src/sub/session.md");
        assert!(doc_via_symlink.exists(), "symlinked path should exist");

        // commit() should succeed even with the symlinked absolute path
        let result = commit(&doc_via_symlink);
        assert!(
            result.is_ok(),
            "commit should succeed for submodule file accessed via symlink: {:?}",
            result.err()
        );

        // Verify the submodule has the agent-doc commit
        let sub_log = Command::new("git")
            .current_dir(&submodule_path)
            .args(["log", "--oneline", "-5"])
            .output()
            .unwrap();
        let sub_log_str = String::from_utf8_lossy(&sub_log.stdout);
        assert!(
            sub_log_str.contains("agent-doc(session)"),
            "submodule git log should contain agent-doc commit, got:\n{sub_log_str}"
        );
    }
    #[test]
    fn is_stale_baseline_write_path_replace_edits_ignored() {
        // Write path: user edited a replace-mode component in the baseline.
        // Only append-mode components are checked. Replace edits are fine.
        let snapshot = "<!-- agent:status patch=replace -->\nOriginal\n<!-- /agent:status -->\n\
            <!-- agent:exchange patch=append -->\nResponse.\n<!-- /agent:exchange -->\n";
        let baseline = "<!-- agent:status patch=replace -->\nUser changed\n<!-- /agent:status -->\n\
            <!-- agent:exchange patch=append -->\nResponse.\nUser question\n<!-- /agent:exchange -->\n";
        assert!(
            !agent_doc_template::stale_baseline::is_stale_baseline(baseline, snapshot),
            "user edits in replace + append components should NOT be stale"
        );
    }
    #[test]
    fn reposition_ignores_legacy_socket_listener_as_editor_authority() {
        use std::fs;
        use std::thread;
        use std::time::Duration;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc_content = "---\nagent_doc_format: template\n---\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: test — opus-4-6 (HEAD)\nResponse.\n\
            <!-- agent:boundary:oldid123 -->\n\
            later prompt\n\
            <!-- /agent:exchange -->\n";
        let doc = root.join("plan.md");
        fs::write(&doc, doc_content).unwrap();

        // Create snapshot
        let snap_dir = root.join(".agent-doc/snapshots");
        fs::create_dir_all(&snap_dir).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            doc_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Initial commit
        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        // Start a live IPC listener to simulate an active editor plugin.
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let root_clone = root.to_path_buf();
        let server = thread::spawn(move || {
            agent_doc_ipc_io::start_listener(&root_clone, |_msg| {
                Some(serde_json::json!({"type": "receipt", "status": "applied"}).to_string())
            })
            .ok();
        });
        thread::sleep(Duration::from_millis(100));

        // A legacy control socket is not live-document authority. Lazily editor
        // attachment is the only reason to defer the visible projection.
        let changed = agent_doc_git_io::boundary_reposition::reposition_boundary_in_snapshot(
            &agent_doc_commit_io::BOUNDARY_REPOSITION_EFFECTS,
            &doc,
        );

        // Snapshot should be repositioned
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snap.matches("<!-- agent:boundary:oldid123 -->").count(),
            1,
            "snapshot reposition should preserve the projected boundary identity"
        );
        assert!(
            snap.contains(
                "later prompt\n<!-- agent:boundary:oldid123 -->\n<!-- /agent:exchange -->"
            )
        );
        assert!(
            snap.contains("### Re: test — opus-4-6\n"),
            "snapshot should be normalized to the clean heading"
        );
        assert_eq!(
            snap.matches("(HEAD)").count(),
            0,
            "snapshot should not retain transient head markers"
        );

        // Working tree is normalized because this test has no Lazily editor.
        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working.matches("<!-- agent:boundary:oldid123 -->").count(),
            1,
            "legacy socket listener must not replace the projected boundary identity"
        );
        assert!(
            working.contains(
                "later prompt\n<!-- agent:boundary:oldid123 -->\n<!-- /agent:exchange -->"
            )
        );
        assert!(
            working.contains("### Re: test — opus-4-6 (HEAD)\n"),
            "boundary reposition should preserve the response heading"
        );
        assert_eq!(
            working.matches("(HEAD)").count(),
            1,
            "boundary reposition alone does not own head-marker normalization"
        );

        assert!(changed, "snapshot change should report changed=true");

        let _ = std::fs::remove_file(agent_doc_ipc_io::socket_path(root));
        drop(server);
    }
    #[test]
    fn reposition_ignores_legacy_patches_directory_as_editor_authority() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc_content = "---\nagent_doc_format: template\n---\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: test — opus-4-6 (HEAD)\nResponse.\n\
            <!-- agent:boundary:oldid456 -->\n\
            later prompt\n\
            <!-- /agent:exchange -->\n";
        let doc = root.join("plan.md");
        fs::write(&doc, doc_content).unwrap();

        // Create snapshot
        let snap_dir = root.join(".agent-doc/snapshots");
        fs::create_dir_all(&snap_dir).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            doc_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Initial commit
        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        // A leftover patches directory is not an authority signal and must not
        // resurrect the retired file-watch hot path.
        fs::create_dir_all(root.join(".agent-doc/patches")).unwrap();

        // Run reposition
        agent_doc_git_io::boundary_reposition::reposition_boundary_in_snapshot(
            &agent_doc_commit_io::BOUNDARY_REPOSITION_EFFECTS,
            &doc,
        );

        // Snapshot is repositioned for commit staging.
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snap.matches("<!-- agent:boundary:oldid456 -->").count(),
            1,
            "snapshot reposition should preserve the projected boundary identity"
        );
        assert!(
            snap.contains(
                "later prompt\n<!-- agent:boundary:oldid456 -->\n<!-- /agent:exchange -->"
            )
        );
        assert!(
            snap.contains("### Re: test — opus-4-6\n"),
            "snapshot should be normalized to the clean heading"
        );
        assert_eq!(
            snap.matches("(HEAD)").count(),
            0,
            "snapshot should not retain transient head markers"
        );

        // With no Lazily editor attached, the working tree is the detached
        // projection and is normalized directly.
        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working.matches("<!-- agent:boundary:oldid456 -->").count(),
            1,
            "legacy patches directory must not replace the projected boundary identity"
        );
        assert!(
            working.contains(
                "later prompt\n<!-- agent:boundary:oldid456 -->\n<!-- /agent:exchange -->"
            )
        );
        assert!(
            working.contains("### Re: test — opus-4-6 (HEAD)\n"),
            "boundary reposition should preserve the response heading; got:\n{working}"
        );
        assert_eq!(
            working.matches("(HEAD)").count(),
            1,
            "boundary reposition alone does not own head-marker normalization; got:\n{working}"
        );

        let patch_file = root.join(".agent-doc/patches").join(format!(
            "{}.json",
            agent_doc_fs::document_state_hash(&doc).unwrap()
        ));
        assert!(
            !patch_file.exists(),
            "reposition must not recreate the retired file IPC sidecar"
        );
    }
    #[test]
    fn reposition_updates_working_tree_when_no_editor_ipc_available() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let doc_content = "---\nagent_doc_format: template\n---\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: test — opus-4-6 (HEAD)\nResponse.\n\
            <!-- agent:boundary:oldid789 -->\n\
            later prompt\n\
            <!-- /agent:exchange -->\n";
        let doc = root.join("plan.md");
        fs::write(&doc, doc_content).unwrap();

        let snap_dir = root.join(".agent-doc/snapshots");
        fs::create_dir_all(&snap_dir).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            doc_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_git_io::boundary_reposition::reposition_boundary_in_snapshot(
            &agent_doc_commit_io::BOUNDARY_REPOSITION_EFFECTS,
            &doc,
        );

        let working = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            working.matches("<!-- agent:boundary:oldid789 -->").count(),
            1,
            "direct reposition should preserve the projected boundary identity"
        );
        assert!(
            working.contains(
                "later prompt\n<!-- agent:boundary:oldid789 -->\n<!-- /agent:exchange -->"
            )
        );
        assert!(
            working.contains("### Re: test — opus-4-6 (HEAD)"),
            "direct fallback must preserve (HEAD) annotations; got:\n{working}"
        );
    }
    #[test]
    fn reposition_repairs_missing_working_tree_prompt_prefix_without_listener() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        Command::new("git")
            .current_dir(root)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();

        let snapshot_content = "---\nagent_doc_format: template\n---\n\
            <!-- agent:exchange patch=append -->\n\
            ❯ do #spfxnorm. spec-test-build-install-commit-push\n\
            ### Re: #spfxnorm — opus-4-6\n\
            Implemented.\n\
            <!-- agent:boundary:clean789 -->\n\
            <!-- /agent:exchange -->\n";
        let working_content = "---\nagent_doc_format: template\n---\n\
            <!-- agent:exchange patch=append -->\n\
            do #spfxnorm. spec-test-build-install-commit-push\n\
            ### Re: #spfxnorm — opus-4-6 (HEAD)\n\
            Implemented.\n\
            <!-- agent:boundary:dirty789 -->\n\
            <!-- /agent:exchange -->\n";
        let doc = root.join("plan.md");
        fs::write(&doc, working_content).unwrap();

        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_git_io::boundary_reposition::reposition_boundary_in_snapshot(
            &agent_doc_commit_io::BOUNDARY_REPOSITION_EFFECTS,
            &doc,
        );

        let working = fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains("❯ do #spfxnorm. spec-test-build-install-commit-push"),
            "working tree should regain the missing prompt prefix:\n{working}"
        );
        assert!(
            !working.contains("<!-- agent:boundary:dirty789 -->"),
            "working tree boundary should also be repositioned:\n{working}"
        );
    }
}
