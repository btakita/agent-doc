//! Exact document commit during the editing phase of a live turn.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use agent_doc_controller_io::project_controller::{
    LiveTurnCommitOutcome, LiveTurnCommitPublication, LiveTurnQueueSettlement,
};
use agent_doc_element::element::{self, Component};
use agent_doc_git::doc_stem_or;
use agent_doc_git_io::ref_cas::GitRefCas;
use agent_doc_git_io::transaction::{
    CommitFencePhase, CommitTransactionError, CommitTransactionFence, LiveTurnGitOperation,
    ensure_live_turn_git_available, stage_and_commit_live_turn_cut_once,
};
use agent_doc_template::escaped_conversation_range_outside_exchange;
use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveTurnCleanCommitPlan {
    NothingToCommit,
    Commit(String),
    Defer(&'static str),
}

/// A protocol boundary can move on every cumulative checkpoint. Only HEAD
/// proves that exchange text is irrevocable. In particular, the first and all
/// subsequent checkpoint bodies remain replaceable until closeout.
fn live_turn_clean_commit_document(head: &str, current: &str) -> LiveTurnCleanCommitPlan {
    use LiveTurnCleanCommitPlan::*;
    if head == current {
        return NothingToCommit;
    }
    if element::structural_corruption_reason(head).is_some()
        || element::structural_corruption_reason(current).is_some()
    {
        return Defer("document structure is ambiguous");
    }
    let (Ok(head_components), Ok(current_components)) =
        (element::parse(head), element::parse(current))
    else {
        return Defer("document parse failed");
    };
    let one_component = |components: &[Component], name| {
        let mut matches = components.iter().filter(|component| component.name == name);
        let first = matches.next().cloned();
        if matches.next().is_none() {
            Ok(first)
        } else {
            Err(())
        }
    };
    let (Some(head_exchange), Some(current_exchange)) = (
        one_component(&head_components, "exchange").ok().flatten(),
        one_component(&current_components, "exchange")
            .ok()
            .flatten(),
    ) else {
        return Defer("exchange structure differs or is missing");
    };
    if escaped_conversation_range_outside_exchange(current, &current_components, &current_exchange)
        .is_some()
    {
        return Defer("unsettled conversation outside the exchange");
    }
    let head_body = head_exchange.content(head);
    let current_body = current_exchange.content(current);
    let head_boundaries = element::structural_boundary_ranges(head_body);
    let current_boundaries = element::structural_boundary_ranges(current_body);
    match (head_boundaries.as_slice(), current_boundaries.as_slice()) {
        ([before], [after]) => {
            if head_body[before.clone()] != current_body[after.clone()] {
                return Defer("boundary marker differs");
            }
            let strip_markers = agent_doc_document::transient_markers::strip_head_markers;
            let head_prefix = strip_markers(&head_body[..before.start]);
            let current_prefix = strip_markers(&current_body[..after.start]);
            if !current_prefix
                .trim_end()
                .starts_with(head_prefix.trim_end())
            {
                return Defer("exchange prefix was rewritten");
            }
        }
        ([], []) if head_body == current_body => {}
        _ => return Defer("unique structural boundary missing"),
    }
    let (Ok(head_recap), Ok(current_recap)) = (
        one_component(&head_components, "recap"),
        one_component(&current_components, "recap"),
    ) else {
        return Defer("recap structure is ambiguous");
    };
    let mut edits = vec![(
        current_exchange.open_start..current_exchange.close_end,
        &head[head_exchange.open_start..head_exchange.close_end],
    )];
    match (head_recap, current_recap) {
        (Some(head_recap), Some(current_recap)) => {
            let overlaps = |left: &Component, right: &Component| {
                left.open_start < right.close_end && right.open_start < left.close_end
            };
            if overlaps(&head_exchange, &head_recap) || overlaps(&current_exchange, &current_recap)
            {
                return Defer("recap overlaps the exchange");
            }
            edits.push((
                current_recap.open_start..current_recap.close_end,
                &head[head_recap.open_start..head_recap.close_end],
            ));
        }
        (None, Some(_)) | (Some(_), None) => return Defer("recap structure changed"),
        (None, None) => {}
    }
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut candidate = current.to_string();
    for (range, replacement) in edits {
        candidate.replace_range(range, replacement);
    }
    if candidate == head {
        NothingToCommit
    } else {
        Commit(candidate)
    }
}

/// Finish a debounced request owned by the project controller. The caller
/// supplies the exact authoritative observation and fences ref publication
/// against a later cycle, closeout owner, or delivery frontier.
pub fn commit_clean_document_during_live_turn(
    file: &Path,
    current: &str,
    queue_settlement: Option<&LiveTurnQueueSettlement>,
    publish: &LiveTurnCommitPublication<'_>,
) -> Result<LiveTurnCommitOutcome> {
    let (git_root, resolved) = agent_doc_git_io::dirs::resolve_to_git_root(file)
        .with_context(|| format!("live turn clean commit git root for {}", file.display()))?;
    let (_, submodule) = agent_doc_git_io::dirs::narrow_to_submodule(&git_root, &resolved);
    if submodule {
        return defer(file, "submodule pointer is owned by closeout");
    }
    if let Err(error) = ensure_live_turn_git_available(&git_root) {
        if error.is::<LiveTurnGitOperation>() {
            return defer(file, &error.to_string());
        }
        return Err(error);
    }
    agent_doc_git_io::transaction::recover_live_turn_index(&git_root)?;
    let Some(expected_oid) = head_oid(&git_root)? else {
        return Ok(LiveTurnCommitOutcome::Settled);
    };
    let Some(head) = agent_doc_git_io::revision::show_rev(&resolved, &expected_oid)? else {
        return Ok(LiveTurnCommitOutcome::Settled);
    };
    let candidate = match live_turn_clean_commit_document(&head, current) {
        LiveTurnCleanCommitPlan::NothingToCommit => return Ok(LiveTurnCommitOutcome::Settled),
        LiveTurnCleanCommitPlan::Defer(reason) => return defer(file, reason),
        LiveTurnCleanCommitPlan::Commit(candidate) => candidate,
    };
    if let Err(error) =
        super::guard_committable_document_content(file, &candidate, "live_turn_candidate")
    {
        return defer(file, &format!("{error:#}"));
    }
    if !queue_cut_converged(file, &head, &candidate, queue_settlement)? {
        return defer(file, "queue change awaits lifecycle convergence");
    }
    if requires_closeout_companions(file, &head, &candidate)? {
        return defer(file, "document change has closeout companion effects");
    }
    let message = format!(
        "agent-doc({}): commit clean document during live turn",
        doc_stem_or(file, "unknown"),
    );
    let fence = LiveTurnRefFence { publish };
    let basis = agent_doc_snapshot_io::document_baseline_basis(file)?;
    let receipt = match stage_and_commit_live_turn_cut_once(
        &git_root,
        &resolved,
        &candidate,
        &message,
        &expected_oid,
        &fence,
    ) {
        Ok(receipt) => receipt,
        Err(CommitTransactionError::RetryableHeadMoved { detail }) => {
            return Ok(LiveTurnCommitOutcome::GitParentSuperseded { detail });
        }
        Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
            anyhow::bail!("live turn clean commit index lock during {phase}: {detail}");
        }
        Err(CommitTransactionError::IgnoredPath { .. }) => {
            return Ok(LiveTurnCommitOutcome::Settled);
        }
        Err(CommitTransactionError::Fatal(error)) if error.is::<LiveTurnGitOperation>() => {
            return defer(file, &error.to_string());
        }
        Err(CommitTransactionError::Fatal(error)) => return Err(error),
    };
    if basis.content().is_none_or(|baseline| {
        baseline == head
            || agent_doc_document::transient_markers::strip_head_markers(baseline) == head
    }) && let Err(error) = agent_doc_snapshot_io::advance_document_baseline_from_git(
        file,
        basis,
        &receipt.new,
        candidate,
    ) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_turn_clean_commit_baseline_failed file={} head={} error={error:#}",
                file.display(),
                receipt.new,
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_turn_clean_commit file={} head={} committed=true",
            file.display(),
            receipt.new,
        ),
    );
    Ok(LiveTurnCommitOutcome::Committed)
}

fn queue_cut_converged(
    file: &Path,
    head: &str,
    candidate: &str,
    settlement: Option<&LiveTurnQueueSettlement>,
) -> Result<bool> {
    use agent_doc_queue::backlog_sync::collect_backlog_queue_sync;
    use agent_doc_queue::document_queue::{self, QueueEntry};
    use agent_doc_queue::queue_graph::is_loop_queue;
    use agent_doc_queue::queue_projection::queue_entry_do_id;
    use agent_doc_queue::queue_set::QueueSet;

    let head_components = element::parse(head)?;
    let head_queues = QueueSet::parse(head, &head_components)?;
    let candidate_components = element::parse(candidate)?;
    let queues = QueueSet::parse(candidate, &candidate_components)?;
    let tombstones = agent_doc_queue_io::queue_tombstone::current_tombstones(file);

    // A duplicate-free cut may still erase the evidence queue maintenance
    // uses to suppress a deleted mirror row. Only active rows are deletion
    // anchors. Keep that evidence in HEAD through a strike while the backlog
    // item is still mirrorable, so deleting the struck row before maintenance
    // can still record its tombstone.
    let mirrored_ids = [
        collect_backlog_queue_sync(&head_components, head),
        collect_backlog_queue_sync(&candidate_components, candidate),
    ]
    .into_iter()
    .flatten()
    .flat_map(|request| request.ids)
    .map(|id| id.to_ascii_lowercase())
    .collect::<HashSet<_>>();
    for before in head_queues.blocks() {
        if mirrored_ids.is_empty() || is_loop_queue(before.component) {
            continue;
        }
        let after = queues.block(&before.id);
        if after.is_some_and(|queue| queue.entries == before.entries) {
            continue;
        }
        let remaining_active_ids = after
            .into_iter()
            .flat_map(|queue| {
                queue
                    .entries
                    .iter()
                    .filter(|entry| matches!(entry, QueueEntry::Prompt(_)))
                    .filter_map(queue_entry_do_id)
            })
            .collect::<HashSet<_>>();
        if before
            .entries
            .iter()
            .filter(|entry| matches!(entry, QueueEntry::Prompt(_)))
            .filter_map(queue_entry_do_id)
            .any(|id| {
                mirrored_ids.contains(&id)
                    && !remaining_active_ids.contains(&id)
                    && !tombstones.contains(&id)
            })
        {
            return Ok(false);
        }
    }
    for queue in queues.blocks() {
        let body = queue.component.content(candidate);
        let before = head_queues.block(&queue.id);
        if before.is_some_and(|old| old.component.content(head) == body) {
            continue;
        }
        let baseline = before.map(|old| old.entries.as_slice()).unwrap_or_default();
        if document_queue::converge_queue_via_lifecycle(&queue.entries, baseline, &tombstones)
            .is_some()
            && !settlement.is_some_and(|receipt| receipt.matches(&queue.id, baseline, body))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn requires_closeout_companions(file: &Path, head: &str, candidate: &str) -> Result<bool> {
    // The normal closeout owns both archive families. A single-file commit
    // cannot take the evidence that tells closeout which rows still need them.
    let decision_trailers = agent_doc_decision_io::trailers_for_diff(head, candidate);
    if !decision_trailers.decision_ids.is_empty()
        || !decision_trailers.response_ids.is_empty()
        || !agent_doc_archive_io::affected_response_ids_for_commit(file, Some(head), candidate)?
            .is_empty()
        || !agent_doc_archive_io::unindexed_inline_response_projection_ids(file, candidate)?
            .is_empty()
    {
        return Ok(true);
    }
    let before_archive =
        agent_doc_element_backlog_io::done_archive::configured_external_done_archive(file, head)?;
    let after_archive =
        agent_doc_element_backlog_io::done_archive::configured_external_done_archive(
            file, candidate,
        )?;
    if before_archive != after_archive {
        return Ok(true);
    }
    if after_archive.is_some()
        && !agent_doc_element_backlog_io::done_archive::unarchived_completed_items_dropped_since(
            file, head, candidate,
        )?
        .is_empty()
    {
        return Ok(true);
    }
    for path in super::binary_owned_commit_side_effects(file, candidate)? {
        let on_disk = match std::fs::read_to_string(&path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if on_disk != agent_doc_git_io::revision::show_head(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn defer(file: &Path, reason: &str) -> Result<LiveTurnCommitOutcome> {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_turn_clean_commit_deferred file={} reason={reason}",
            file.display(),
        ),
    );
    Ok(LiveTurnCommitOutcome::Settled)
}

fn head_oid(git_root: &Path) -> Result<Option<String>> {
    let output = Command::new("git")
        .current_dir(git_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .with_context(|| format!("rev-parse HEAD in {}", git_root.display()))?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
}

struct LiveTurnRefFence<'a> {
    publish: &'a LiveTurnCommitPublication<'a>,
}

impl CommitTransactionFence for LiveTurnRefFence<'_> {
    fn ensure(&self, _target: &Path, _phase: CommitFencePhase) -> Result<()> {
        Ok(())
    }

    fn apply_ref_update(&self, apply: &mut dyn FnMut() -> Result<GitRefCas>) -> Result<GitRefCas> {
        let mut receipt = None;
        (self.publish)(&mut || {
            receipt = Some(apply()?);
            Ok(())
        })?;
        receipt.context("live turn clean commit was not published")
    }

    fn ref_updated(&self, _target: &Path) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const HEAD: &str = "\
<!-- agent:exchange -->
### History

Earlier turn.

<!-- agent:boundary:live1 -->
<!-- /agent:exchange -->

<!-- agent:run id=\"main\" -->
- existing item
<!-- /agent:run -->
";
    const BOUNDARY: &str = "<!-- agent:boundary:live1 -->";

    fn queued(content: &str) -> String {
        content.replace("- existing item", "- existing item\n- new queue text")
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn init_repo(repo: &Path) {
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.name", "Test"]);
        git(repo, &["config", "user.email", "test@example.org"]);
        git(repo, &["config", "commit.gpgsign", "false"]);
    }

    fn fixture(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        fs::create_dir(repo.path().join(".agent-doc")).unwrap();
        let doc = repo.path().join("session.md");
        fs::write(&doc, content).unwrap();
        git(repo.path(), &["add", "session.md"]);
        git(repo.path(), &["commit", "-qm", "initial"]);
        (repo, doc)
    }

    fn commit(file: &Path, content: &str) -> Result<bool> {
        Ok(
            commit_clean_document_during_live_turn(file, content, None, &|publish| publish())?
                == LiveTurnCommitOutcome::Committed,
        )
    }

    #[test]
    fn cumulative_live_turn_checkpoints_and_steering_stay_out_of_history() {
        let current = HEAD.replace(
            BOUNDARY,
            &format!("{BOUNDARY}\n❯ unfinished operator draft"),
        );
        let mut content = current;
        for response in [
            "### Re: status\n\nFirst checkpoint.",
            "### Re: status\n\nLater checkpoint.",
        ] {
            content = agent_doc_merge::response_cell::supersede_uncommitted_response_tail(
                &content, HEAD, response,
            )
            .unwrap()
            .content;
            assert_eq!(
                live_turn_clean_commit_document(HEAD, &content),
                LiveTurnCleanCommitPlan::NothingToCommit,
            );
            assert_eq!(
                live_turn_clean_commit_document(HEAD, &queued(&content)),
                LiveTurnCleanCommitPlan::Commit(queued(HEAD)),
            );
        }
        assert!(content.contains("unfinished operator draft"));
        assert!(content.contains("Later checkpoint."));
    }

    #[test]
    fn a_live_turn_checkpoint_keeps_replaceable_recap_text_out_of_git() {
        let head = format!("<!-- agent:recap -->\nSettled recap.\n<!-- /agent:recap -->\n\n{HEAD}");
        let (repo, doc) = fixture(&head);
        let checkpoint = "### Re: status\n\nReplaceable status.";
        let projection = agent_doc_merge::response_cell::supersede_uncommitted_response_tail(
            &head, &head, checkpoint,
        )
        .unwrap();
        let current = agent_doc_element::recap::project_in_progress_turn_status(
            &projection.content,
            &agent_doc_element::recap::excerpt_turn_status(checkpoint),
        )
        .unwrap();
        assert!(current.contains("<!-- recap-status -->\nReplaceable status."));
        fs::write(&doc, &current).unwrap();
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
        let current = queued(&current);
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(
            git(repo.path(), &["show", "HEAD:session.md"]),
            queued(&head)
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);
    }

    #[test]
    fn a_live_turn_queue_replay_cannot_become_authored_multiplicity() {
        use agent_doc_queue::document_queue;
        let head = HEAD.replace("- existing item", "- do [#alpha]");
        let (repo, doc) = fixture(&head);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &head, |_, _| {}).unwrap();
        let replay = head.replace("- do [#alpha]", "- do [#alpha]\n- do [#alpha]");
        fs::write(&doc, &replay).unwrap();
        assert!(!commit(&doc, &replay).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(head.as_str()),
        );

        let head = HEAD.replace("- existing item", "- parent\n  - #address");
        let (repo, doc) = fixture(&head);
        let baseline_body = "- parent\n  - #address\n";
        let repeated_body = "- parent\n  - #address\n  - #address\n";
        let entries = document_queue::parse(baseline_body).unwrap();
        let allowances = document_queue::operator_repeated_queue_identity_allowances(
            &entries,
            &["\n  - #address\n".to_string()],
        );
        let converged = document_queue::converge_queue_via_lifecycle_with_operator_evidence(
            &document_queue::parse(repeated_body).unwrap(),
            &entries,
            &Default::default(),
            &Default::default(),
            &allowances,
        )
        .unwrap();
        let body = document_queue::render(&converged);
        let authored = head.replace(baseline_body, &body);
        let settlement = LiveTurnQueueSettlement::new("main".into(), &entries, &body);
        assert!(!settlement.matches("main", &entries, repeated_body));
        fs::write(&doc, &authored).unwrap();
        assert!(!commit(&doc, &authored).unwrap());
        assert_eq!(
            commit_clean_document_during_live_turn(
                &doc,
                &authored,
                Some(&settlement),
                &|publish| { publish() }
            )
            .unwrap(),
            LiveTurnCommitOutcome::Committed,
        );
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), authored);
    }

    #[test]
    fn a_fenced_live_turn_boundary_is_prose() {
        let example = format!("````markdown\n{BOUNDARY}\n```\n````\n");
        let head = HEAD.replace("Earlier turn.", &example);
        let (before, after) = head.rsplit_once(BOUNDARY).unwrap();
        let current = queued(&format!("{before}{BOUNDARY}\nDraft.{after}"));
        assert_eq!(
            live_turn_clean_commit_document(&head, &current),
            LiveTurnCleanCommitPlan::Commit(queued(&head)),
        );
    }

    #[test]
    fn missing_moved_or_ambiguous_live_turn_boundaries_fail_closed() {
        for (head, current) in [
            (HEAD, queued(&HEAD.replace(BOUNDARY, ""))),
            (
                HEAD,
                queued(&HEAD.replace(BOUNDARY, "<!-- agent:boundary:different -->")),
            ),
            (
                HEAD,
                queued(&HEAD.replace(BOUNDARY, &format!("{BOUNDARY}\n{BOUNDARY}"))),
            ),
            (HEAD, queued(&HEAD.replace("Earlier turn.", "Rewritten."))),
        ] {
            assert!(matches!(
                live_turn_clean_commit_document(head, &current),
                LiveTurnCleanCommitPlan::Defer(_),
            ));
        }
    }

    #[test]
    fn live_turn_leaves_conversation_that_preflight_relocates_out_of_git() {
        let (repo, doc) = fixture(HEAD);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, HEAD, |_, _| {}).unwrap();
        let outside = HEAD.replace(
            "<!-- /agent:exchange -->\n\n",
            "<!-- /agent:exchange -->\n\ndo [#misplaced]. Inspect the evidence\n###\n\n",
        );
        let preflight_repair = agent_doc_template::repair_prompt_tail_outside_exchange(&outside)
            .unwrap()
            .expect("preflight's supported prompt repair");
        assert!(
            preflight_repair
                .split_once("<!-- /agent:exchange -->")
                .unwrap()
                .0
                .contains("do [#misplaced]"),
        );
        for current in [outside.clone(), queued(&outside)] {
            fs::write(&doc, &current).unwrap();
            assert!(!commit(&doc, &current).unwrap());
            assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), HEAD);
            assert_eq!(fs::read_to_string(&doc).unwrap(), current);
            assert_eq!(
                agent_doc_snapshot_io::load_document_baseline(&doc)
                    .unwrap()
                    .as_deref(),
                Some(HEAD),
            );
        }
        let repaired = queued(&preflight_repair);
        fs::write(&doc, &repaired).unwrap();
        assert!(commit(&doc, &repaired).unwrap());
        assert!(!git(repo.path(), &["show", "HEAD:session.md"]).contains("[#misplaced]"));
    }

    #[test]
    fn live_turn_leaves_a_welded_backlog_response_for_repair() {
        let head = format!(
            "{HEAD}\n<!-- agent:backlog -->\n- [ ] 🚧 [#plcite] push\n\
             - [ ] [#rotate-keys] Rotate terminal keys\n<!-- /agent:backlog -->\n"
        );
        let (repo, doc) = fixture(&head);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &head, |_, _| {}).unwrap();
        let welded = queued(&head).replace(
            "[#plcite] push\n",
            "[#plcite] push### Re: push — fable-5\n> **Queue prompt:** push\n\nPushed `main`.\n",
        );
        assert!(element::structural_corruption_reason(&welded).is_none());
        let error = super::super::guard_committable_document_content(&doc, &welded, "pre_stage")
            .expect_err("ordinary closeout recognizes the welded backlog response");
        assert!(error.to_string().contains("semantically corrupt"));
        assert!(error.to_string().contains("agent-doc repair"));
        fs::write(&doc, &welded).unwrap();

        assert!(!commit(&doc, &welded).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
        assert_eq!(fs::read_to_string(&doc).unwrap(), welded);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(head.as_str()),
        );
    }

    #[test]
    fn live_turn_index_recovery_precedes_same_document_closeout_promotion() {
        #[derive(Debug)]
        struct InterruptedAfterRef;

        impl CommitTransactionFence for InterruptedAfterRef {
            fn ensure(&self, _: &Path, _: CommitFencePhase) -> Result<()> {
                Ok(())
            }

            fn ref_updated(&self, _: &Path) {
                std::panic::panic_any(InterruptedAfterRef);
            }
        }

        let head = concat!(
            "---\nagent_doc_session: closeout-retry\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n### Re: Earlier\n\nEarlier response.\n",
            "<!-- agent:boundary:live1 -->\n<!-- /agent:exchange -->\n",
        );
        let response = head.replace(
            BOUNDARY,
            &format!("\n### Re: New\n\nNew exact response.\n{BOUNDARY}"),
        );
        let (repo, doc) = fixture(head);
        let root = repo.path();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(head), Some(head)).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &response, |_, _| {}).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "same_document_closeout",
            Some(&response),
            Some(&response),
        )
        .unwrap();
        fs::write(&doc, &response).unwrap();

        let interrupted = std::panic::catch_unwind(|| {
            agent_doc_git_io::transaction::stage_and_commit_exact_paths_once_with_fence(
                root,
                &doc,
                Some(&response),
                &[],
                "exact closeout",
                Some(&InterruptedAfterRef),
            )
        })
        .expect_err("stop ordinary publication at the ref/index boundary");
        assert!(interrupted.is::<InterruptedAfterRef>());
        let landed_head = git(root, &["rev-parse", "HEAD"]);
        assert!(git(root, &["show", "HEAD:session.md"]).contains("New exact response."));
        let inverse = git(root, &["diff", "--cached", "--", "session.md"]);
        assert!(inverse.contains("-New exact response."));
        let intent = root.join(".git/index.agent-doc-intent");
        let lock = root.join(".git/index.lock");
        assert!(intent.exists() && lock.exists());

        let error = super::super::commit(&doc)
            .expect_err("a potentially live native index lock must prevent terminal promotion");
        assert!(format!("{error:#}").contains("recover exact-path Git index"));
        assert!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap()
                .is_open()
        );
        assert!(intent.exists() && lock.exists());
        assert_eq!(
            git(root, &["diff", "--cached", "--", "session.md"]),
            inverse
        );

        // The test transaction unwound before installing its prepared index.
        // Simulate Git's normal stale-lock handling before retrying that document.
        fs::remove_file(lock).unwrap();
        fs::write(root.join("unrelated"), "operator stage\n").unwrap();
        git(root, &["add", "unrelated"]);
        assert!(!super::super::commit(&doc).unwrap());
        assert!(!intent.exists());
        assert_eq!(git(root, &["rev-parse", "HEAD"]), landed_head);
        assert_eq!(
            git(root, &["diff", "--cached", "--name-only"]),
            "unrelated\n"
        );
        assert_eq!(git(root, &["show", ":unrelated"]), "operator stage\n");
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap()
                .phase,
            agent_doc_turn::CyclePhase::Committed,
        );
    }

    #[test]
    fn live_turn_defers_to_git_worktree_operations_before_and_after_preparation() {
        let (repo, doc) = fixture(HEAD);
        let metadata = repo.path().join(".git");
        let paused_rebase = metadata.join("rebase-merge");
        fs::create_dir(&paused_rebase).unwrap();
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let initial = git(repo.path(), &["rev-parse", "HEAD"]);
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), initial);
        fs::remove_dir(paused_rebase).unwrap();

        let merge = metadata.join("MERGE_HEAD");
        assert_eq!(
            commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
                fs::write(&merge, initial.as_bytes())?;
                publish()
            })
            .unwrap(),
            LiveTurnCommitOutcome::Settled,
        );
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), initial);
        assert!(git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty());
        assert!(!metadata.join("index.lock").exists());
        assert!(!metadata.join("index.agent-doc-intent").exists());
        fs::remove_file(merge).unwrap();
        assert!(commit(&doc, &current).unwrap());
    }

    #[test]
    fn a_live_turn_cut_preserves_unrelated_staging_and_disk_edits() {
        let (repo, doc) = fixture(HEAD);
        fs::write(repo.path().join("unrelated"), "operator staged").unwrap();
        git(repo.path(), &["add", "unrelated"]);
        fs::write(repo.path().join("unrelated"), "operator working edit").unwrap();
        let current = queued(&HEAD.replace(BOUNDARY, &format!("{BOUNDARY}\nUnfinished.")));
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), queued(HEAD));
        assert_eq!(
            git(repo.path(), &["diff", "--cached", "--name-only"]),
            "unrelated\n"
        );
        assert_eq!(git(repo.path(), &["show", ":unrelated"]), "operator staged");
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            queued(HEAD),
        );
    }

    #[test]
    fn live_turn_index_contention_leaves_head_alone_and_retry_aligns_the_index() {
        let (repo, doc) = fixture(HEAD);
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let lock = repo.path().join(".git/index.lock");
        fs::write(&lock, "owned by Git").unwrap();
        let error = commit(&doc, &current).unwrap_err();
        assert!(error.to_string().contains("index lock"), "{error:#}");
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), HEAD);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "owned by Git");
        fs::remove_file(&lock).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert!(git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty());
    }

    #[test]
    fn a_live_turn_commit_preserves_a_staged_document_edit() {
        let (repo, doc) = fixture(HEAD);
        fs::write(&doc, queued(HEAD)).unwrap();
        git(repo.path(), &["add", "session.md"]);
        let current = queued(&HEAD.replace("- existing item", "- later working edit"));
        fs::write(&doc, &current).unwrap();
        assert!(
            commit(&doc, &current)
                .unwrap_err()
                .to_string()
                .contains("real-index entry")
        );
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), HEAD);
        assert_eq!(git(repo.path(), &["show", ":session.md"]), queued(HEAD));
    }

    #[test]
    fn a_live_turn_head_race_leaves_the_winning_commit_and_real_index_intact() {
        let (repo, doc) = fixture(HEAD);
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let original = git(repo.path(), &["rev-parse", "HEAD"]);
        let tree = git(repo.path(), &["rev-parse", "HEAD^{tree}"]);
        let winner = git(
            repo.path(),
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                original.trim(),
                "-m",
                "winner",
            ],
        );
        assert!(matches!(
            commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
                git(
                    repo.path(),
                    &["update-ref", "HEAD", winner.trim(), original.trim()],
                );
                publish()
            })
            .unwrap(),
            LiveTurnCommitOutcome::GitParentSuperseded { .. }
        ));
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), winner);
        assert!(git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty());
        assert!(!repo.path().join(".git/index.lock").exists());
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD^"]), winner);
    }

    #[test]
    fn a_live_turn_baseline_receipt_cannot_overwrite_a_concurrent_closeout() {
        let (_repo, doc) = fixture(HEAD);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, HEAD, |_, _| {}).unwrap();
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let closeout = current.replace("Earlier turn.", "The closeout response.");
        assert_eq!(
            commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
                publish()?;
                agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &closeout, |_, _| {})?;
                Ok(())
            })
            .unwrap(),
            LiveTurnCommitOutcome::Committed,
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            Some(closeout)
        );
    }

    #[test]
    fn submodule_live_turn_work_is_left_for_the_parent_pointer_closeout() {
        let (source, _) = fixture(HEAD);
        let (parent, _) = fixture(HEAD);
        git(
            parent.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.path().to_str().unwrap(),
                "nested",
            ],
        );
        git(parent.path(), &["commit", "-qm", "add submodule"]);
        let doc = parent.path().join("nested/session.md");
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(
            agent_doc_git_io::revision::show_head(&doc)
                .unwrap()
                .as_deref(),
            Some(HEAD)
        );
    }

    #[test]
    fn live_turn_archive_companions_stay_with_closeout() {
        let head = format!(
            "{HEAD}\n<!-- agent:backlog -->\n- [x] [#old] Completed\n<!-- /agent:backlog -->\n\n<!-- agent:done archive=\"session.done.md\" -->\n<!-- /agent:done -->\n"
        );
        let (repo, doc) = fixture(&head);
        let current = queued(&head.replace("- [x] [#old] Completed\n", ""));
        fs::write(&doc, &current).unwrap();
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
        assert!(!repo.path().join("session.done.md").exists());

        let with_reference = head.replace("- existing item", "- existing item\n  - **Response [#r-123456789abc]**\n    - **Timestamp** 2026-12-01\n    - **Summary** Result");
        fs::write(&doc, &with_reference).unwrap();
        assert!(!commit(&doc, &with_reference).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
    }
}
