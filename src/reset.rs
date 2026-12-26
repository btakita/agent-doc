//! # Module: reset
//!
//! ## Spec
//! - Resets a session document to a clean state by clearing the agent conversation resume pointer and deleting or rebuilding associated state files.
//! - `run(file, from_current, preserve_session, force_disk)` performs three operations in sequence:
//!   1. Reads YAML frontmatter, sets `resume` to `None` (clears the conversation ID), rewrites the frontmatter while preserving all other fields and the document body.
//!   2. Clears the durable baseline, or with `--from-current` checkpoints the current markdown.
//!   3. With `--from-current`, refreshes the cold CRDT restart projection in `state.db`.
//! - `--from-current --preserve-session` is non-destructive: it leaves the
//!   markdown, resume pointer, cycle state, and captured response payload/state
//!   untouched while refreshing snapshot/CRDT/baseline recovery projections from the visible
//!   file. If a response capture is active, its replay baseline hashes are
//!   explicitly rebased to that operator-approved visible state.
//! - The `session` frontmatter field (routing key) is intentionally preserved; only `resume` (conversation continuity pointer) is cleared.
//! - After reset, the next `agent-doc submit` or `agent-doc stream` starts a fresh agent conversation.
//!
//! ## Agentic Contracts
//! - `run(file, from_current, preserve_session, force_disk)` — returns `Err` if the file is missing or any I/O operation fails; returns `Ok(())` on success with a confirmation message on stderr.
//! - Callers may rely on the baseline being cleared after a default reset.
//! - Callers may rely on the baseline and cold restart projection matching the visible markdown after `--from-current`.
//! - Callers may rely on `--from-current --preserve-session` not rewriting the
//!   document or clearing `resume`.
//! - Session identity (`session` field) is unaffected; document routing continues to work after reset.
//!
//! ## Evals
//! - file_not_found: missing path → Err containing "file not found"
//! - clears_resume: document with `resume: abc` → after reset, frontmatter has no `resume` field
//! - preserves_session: document with `session: xyz` → after reset, `session` field unchanged
//! - baseline_cleared: baseline exists before reset → cleared after successful run
//! - from_current_rebuilds_recovery_projections: `--from-current` saves current markdown to the recovery projections
//! - preserve_session_from_current_keeps_document_and_recovery_projections: `--from-current
//!   --preserve-session` leaves the document/capture/cycle files intact and
//!   refreshes snapshot/CRDT/baseline

use anyhow::Result;
use std::path::Path;

use agent_doc_frontmatter::frontmatter;

/// `#resetclosedactor`: when no editor endpoint is attached, the retained
/// authority can never converge on its own; `--force-disk` is the documented
/// headless path. `None` while an editor is attached (keep waiting).
fn closed_actor_reset_guidance(file: &Path, editor_attached: bool) -> Option<String> {
    (!editor_attached).then(|| {
        format!(
            "reset --from-current --preserve-session: {} has retained editor authority that differs from disk, but NO live editor is attached, so no automatic convergence can arrive. The visible markdown on disk is what you want to rebuild from: rerun `agent-doc reset {} --from-current --preserve-session --force-disk` (or reopen the document in the editor first to let it converge).",
            file.display(),
            file.display()
        )
    })
}

/// Whether `--from-current` may fold unanswered operator steering into the
/// rebuilt baseline (`#admissionsteeringagree`, GH #118).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteeringPolicy {
    /// Refuse while a closed cycle's document carries an unanswered operator
    /// prompt: the rebuilt baseline would contain it, it would stop being a diff,
    /// and no cycle would ever answer it. The CLI default.
    Preserve,
    /// The caller explicitly accepts the visible file, prompt included, as the new
    /// baseline (`--absorb-steering`, or a structural `exchange` edit that just
    /// rewrote the document itself, see [`rebaseline_after_structural_edit`]).
    Absorb,
}

/// The CLI default policy (`SteeringPolicy::Preserve`); the binary dispatches
/// through [`run_with_steering_policy`] so `--absorb-steering` can opt out.
#[cfg(test)]
pub fn run(
    file: &Path,
    from_current: bool,
    preserve_session: bool,
    force_disk: bool,
) -> Result<()> {
    run_with_steering_policy(
        file,
        from_current,
        preserve_session,
        force_disk,
        SteeringPolicy::Preserve,
    )
}

pub fn run_with_steering_policy(
    file: &Path,
    from_current: bool,
    preserve_session: bool,
    force_disk: bool,
    steering_policy: SteeringPolicy,
) -> Result<()> {
    reset(
        file,
        from_current,
        preserve_session,
        force_disk,
        steering_policy,
        None,
    )
}

/// Re-baseline after a structural `exchange` edit landed, preserving the
/// session and any active response capture. `checkpoint` records the baseline of
/// the edit (`compared_rewrite::Landed::checkpoint`) and returns the one that is
/// now stored, or `None` when another command cleared it.
///
/// The edit rewrote the visible document, so its baseline deliberately adopts
/// that text, pending prompts included ([`SteeringPolicy::Absorb`]). Text that
/// arrived during or after the edit is not adopted: a prompt folded into the
/// baseline is never answered (`#q-05743df60840`).
pub(crate) fn rebaseline_after_structural_edit(
    file: &Path,
    checkpoint: impl FnOnce() -> Result<Option<String>>,
) -> Result<()> {
    reset(
        file,
        true,
        true,
        false,
        SteeringPolicy::Absorb,
        Some(Box::new(checkpoint)),
    )
}

/// Records the baseline of a structural edit and returns the stored one.
type StructuralCheckpoint<'a> = Box<dyn FnOnce() -> Result<Option<String>> + 'a>;

fn reset(
    file: &Path,
    from_current: bool,
    preserve_session: bool,
    force_disk: bool,
    steering_policy: SteeringPolicy,
    structural_checkpoint: Option<StructuralCheckpoint<'_>>,
) -> Result<()> {
    if !file.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }
    if preserve_session && !from_current {
        anyhow::bail!("--preserve-session requires --from-current");
    }
    if from_current && steering_policy == SteeringPolicy::Preserve {
        refuse_to_absorb_pending_steering(file)?;
    }

    let mut content = if force_disk {
        agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "reset_command_document",
        )?
    } else {
        agent_doc_document_realtime_io::try_resolve_current_document_content(
            file,
            "reset_command_document",
        )?
    };
    if force_disk {
        // An explicit disk-authority reset supersedes every retained ordinary
        // document-write lineage for this file. Leave external disk/editor
        // decision state to the force-disk write path, but prevent an older
        // whole-document payload from replaying over the selected disk cut.
        agent_doc_document_realtime_io::clear_all_deferred_document_write_intents(
            file,
            "reset_force_disk_override",
        )?;
    }
    if preserve_session {
        if !force_disk {
            let disk_content =
                agent_doc_document_realtime_io::resolve_disk_current_document_content(
                    file,
                    "reset_command_disk_compare",
                )?;
            if disk_content != content {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "reset_preserve_session_authority_disk_divergence file={} authority_hash={} disk_hash={} component_divergence={} recovery=automatic_native_editor_save operator_action=none",
                        file.display(),
                        agent_doc_hash::content_hash(&content),
                        agent_doc_hash::content_hash(&disk_content),
                        agent_doc_document::authority_hashes::format_authority_disk_component_divergence(
                            &content,
                            &disk_content,
                        ),
                    ),
                );
                if !agent_doc_document_realtime_io::settle_live_editor_projection_through_authority(
                    file,
                    "reset_preserve_session_editor_authority_convergence",
                )? {
                    // `#resetclosedactor` (GH #69 §2): with no editor attached
                    // there is nothing for the promised convergence to come
                    // from, so name the headless path instead of "do nothing".
                    if let Some(guidance) = closed_actor_reset_guidance(
                        file,
                        agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(
                            file,
                        ),
                    ) {
                        anyhow::bail!("{guidance}");
                    }
                    anyhow::bail!(
                        "reset --from-current --preserve-session is waiting for automatic editor-authority convergence for {} (authority_hash={}, disk_hash={}, component_divergence={}); the exact editor revision remains authoritative and retained, and no operator save, reload, or retry is required",
                        file.display(),
                        agent_doc_hash::content_hash(&content),
                        agent_doc_hash::content_hash(&disk_content),
                        agent_doc_document::authority_hashes::format_authority_disk_component_divergence(
                            &content,
                            &disk_content,
                        ),
                    );
                }
                let settled_authority =
                    agent_doc_document_realtime_io::try_resolve_current_document_content(
                        file,
                        "reset_preserve_session_settled_authority",
                    )?;
                let settled_disk =
                    agent_doc_document_realtime_io::resolve_disk_current_document_content(
                        file,
                        "reset_preserve_session_settled_disk",
                    )?;
                anyhow::ensure!(
                    settled_authority == settled_disk,
                    "reset --from-current --preserve-session automatic editor save for {} returned without exact authority/disk convergence (authority_hash={}, disk_hash={}, component_divergence={}); the convergence effect remains controller-owned and no operator save, reload, or retry is required",
                    file.display(),
                    agent_doc_hash::content_hash(&settled_authority),
                    agent_doc_hash::content_hash(&settled_disk),
                    agent_doc_document::authority_hashes::format_authority_disk_component_divergence(
                        &settled_authority,
                        &settled_disk,
                    ),
                );
                content = settled_authority;
            }
        }
        let baseline = match structural_checkpoint {
            Some(checkpoint) => checkpoint()?,
            None => {
                rebuild_recovery_projections_from_current(file, &content)?;
                Some(content.clone())
            }
        };
        if let Some(baseline) = &baseline {
            rebase_active_capture_after_preserve_session_reset(file, baseline)?;
        }
        if force_disk {
            // The live hub normally belongs to the project controller, not this
            // short-lived CLI process. Calling `apply_disk_change_for_file`
            // here only repaired an embedded test hub; in production it saw no
            // local hub and left the controller/editor on the stale canonical.
            // Route the operator-approved disk cut through the ordinary CP
            // compare-and-swap seam so the controller canonical and every live
            // editor are re-bootstrapped from the same exact target.
            let authority = agent_doc_document_realtime_io::try_resolve_current_document_content(
                file,
                "reset_preserve_session_force_disk_authority",
            )?;
            if authority != content {
                let write = agent_doc_document_realtime_io::apply_cp_write_through_relay_authority(
                    file,
                    &authority,
                    &content,
                    "reset_preserve_session_force_disk_reconcile",
                )?;
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "reset_preserve_session_force_disk_reconciled_canonical file={} outcome={write:?}",
                        file.display(),
                    ),
                );
            }
        }
        eprintln!(
            "Reset recovery projections for {} from current file while preserving session state",
            file.display()
        );
        return Ok(());
    }

    // Clear agent conversation ID (resume) — keep session (routing key)
    let (mut fm, body) = frontmatter::parse(&content)?;
    fm.resume = None;
    let updated = frontmatter::write_preserving(&content, &fm, body)?;
    if force_disk {
        agent_doc_document_realtime_io::atomic_write_force_disk_through_authority(file, &updated)?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "reset_resume_clear_writeback file={} transport=disk_force reason=force_disk len={} hash={}",
                file.display(),
                updated.len(),
                agent_doc_hash::content_hash(&updated)
            ),
        );
    } else {
        // `#evmh`: route the resume-clear write through the listener-guarded
        // converge seam so a live JB editor buffer stays in sync with the change
        // instead of diverging from a bare disk write and raising a File Cache
        // Conflict. Without `--force-disk`, no-listener reset fails closed.
        agent_doc_write_converge_io::converge_or_disk_write(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            &content,
            &updated,
            "reset_resume_clear",
        )?;
    }
    // Use the intended content directly: an editor convergence may apply
    // asynchronously, so re-reading disk could race the buffer. `updated` is the
    // authoritative post-reset document either way.
    let updated_content = updated;

    if from_current {
        rebuild_recovery_projections_from_current(file, &updated_content)?;
        eprintln!(
            "Reset session for {} and rebuilt document baseline from current file",
            file.display()
        );
    } else {
        // Delete snapshot
        agent_doc_snapshot_io::delete_recovery_projection_and_clear_baseline(file)?;

        eprintln!("Reset session for {}", file.display());
    }
    Ok(())
}

/// `#admissionsteeringagree`: the same predicate preflight admission and
/// `session-check` decide with. `reset --from-current` is the recovery GH #118's
/// refusal named while an operator prompt was unanswered; it must not be the step
/// that silently answers "nothing is pending" by rebuilding the baseline over it.
fn refuse_to_absorb_pending_steering(file: &Path) -> Result<()> {
    let cycle_open = agent_doc_cycle_state_io::load_with_closeout_projection(file)?
        .is_some_and(|state| state.phase.is_open());
    let verdict = agent_doc_session_check_io::turn_admission(file, cycle_open)?;
    let Some(steering) = verdict.steering else {
        return Ok(());
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "reset_from_current_refused_pending_operator_steering file={} (#admissionsteeringagree)",
            file.display(),
        ),
    );
    anyhow::bail!(
        "reset --from-current refused for {}: rebuilding the baseline from the visible file would fold unanswered operator steering into it, and no cycle would ever answer it. {} If you have read the pending prompt and really mean to discard it as a prompt, rerun with `--absorb-steering`.",
        file.display(),
        agent_doc_turn::turn_admission::steering_preserving_recovery(
            &file.display().to_string(),
            &steering,
        ),
    )
}

fn rebuild_recovery_projections_from_current(file: &Path, content: &str) -> Result<()> {
    agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        content,
        agent_doc_ops_log_io::log_op,
    )?;
    Ok(())
}

fn rebase_active_capture_after_preserve_session_reset(file: &Path, content: &str) -> Result<()> {
    let Some(capture) = agent_doc_capture_io::load_active(file)? else {
        return Ok(());
    };
    let file_hash = agent_doc_capture_io::replay_file_hash(content);
    let snapshot_hash = agent_doc_hash::content_hash(content);
    agent_doc_capture_io::refresh_replay_baseline_for_recovery(
        file,
        &capture,
        &file_hash,
        Some(&snapshot_hash),
        Some(content),
        "capture_replay_baseline_rebased_after_preserve_session_reset",
        "explicit preserve-session reset accepted the current visible document",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// `#resetclosedactor` (GH #69 §2): a closed actor gets the `--force-disk`
    /// path, never a promise of convergence; an attached editor keeps waiting.
    #[test]
    fn closed_actor_reset_guidance_names_force_disk_only_without_an_editor() {
        let file = Path::new("tasks/work/attention.ad.md");
        let guidance = closed_actor_reset_guidance(file, false).expect("closed actor");
        assert!(guidance.contains("--force-disk"), "{guidance}");
        assert!(guidance.contains("NO live editor"), "{guidance}");
        assert!(closed_actor_reset_guidance(file, true).is_none());
    }

    use super::*;
    use tempfile::TempDir;

    fn assert_legacy_recovery_projection_unchanged(doc: &Path, expected: &str) {
        let projection = agent_doc_snapshot_io::load_crdt_recovery_projection(doc)
            .unwrap()
            .expect("cold recovery projection present");
        let projected = agent_doc_merge::crdt::CrdtDoc::decode_state(&projection.projection)
            .unwrap()
            .to_text();
        assert_eq!(
            projected, expected,
            "reset must not rewrite the retired CRDT recovery sidecar"
        );
    }

    #[test]
    fn from_current_does_not_rewrite_legacy_recovery_projection() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("session.md");
        let current = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\nresume: old\n---\n\nBody\n";
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "stale snapshot",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let stale = agent_doc_merge::crdt::CrdtDoc::from_text("stale crdt").encode_state();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(&doc, &stale, "test:stale")
            .unwrap();

        run(&doc, true, false, true).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(!updated.contains("resume: old"));
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            updated
        );
        assert_legacy_recovery_projection_unchanged(&doc, "stale crdt");
    }

    #[test]
    fn from_current_force_disk_records_audited_no_listener_write() {
        // `#evmh` / realtime cutover: no-listener reset writes must be explicit.
        // `--force-disk` preserves the headless recovery path while recording the
        // audited bypass in ops.log.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        let current = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\nresume: old\n---\n\nBody\n";
        std::fs::write(&doc, current).unwrap();
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &doc,
            current,
            current,
            "legacy_delivery_failed_to_all",
            agent_doc_state_backbone::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
        )
        .unwrap();
        assert!(!agent_doc_document_realtime_io::pending_document_write_journal(&doc).is_empty());

        run(&doc, true, false, true).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !updated.contains("resume: old"),
            "resume must be cleared on disk after reset"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            updated,
            "snapshot must match the resume-cleared document"
        );
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("reset_resume_clear_writeback")
                && ops_log.contains("transport=disk_force")
                && ops_log.contains("reason=force_disk"),
            "reset must record the explicit no-listener force-disk write, got:\n{ops_log}"
        );
        assert!(
            agent_doc_document_realtime_io::pending_document_write_journal(&doc).is_empty(),
            "explicit force-disk reset must retire the superseded retained lineage",
        );
    }

    /// `#admissionsteeringagree` (GH #118): `reset --from-current` is the
    /// recovery the refusal named while an operator prompt was unanswered.
    /// Rebuilding the baseline from the visible file would make that prompt stop
    /// being a diff, so the CLI default refuses and names the steering turn;
    /// `--absorb-steering` is the explicit opt-out.
    #[test]
    fn from_current_refuses_to_fold_pending_operator_steering_into_the_baseline() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: alt+shift\n\nFixed.\n",
            "<!-- /agent:exchange -->\n",
        );
        let visible = baseline.replace(
            "Fixed.\n",
            "Fixed.\n\n❯ bug: the cursor box disappears on the remote terminal\n",
        );
        std::fs::write(&doc, &visible).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        for preserve_session in [false, true] {
            let err = run(&doc, true, preserve_session, preserve_session)
                .expect_err("pending steering must refuse");
            let message = format!("{err:#}");
            assert!(
                message.contains("pending_operator_steering")
                    && message.contains("--absorb-steering")
                    && message.contains("the cursor box disappears"),
                "{message}"
            );
            assert_eq!(
                agent_doc_snapshot_io::load_document_baseline(&doc)
                    .unwrap()
                    .unwrap(),
                baseline,
                "a refused reset must leave the baseline (and so the prompt's diff) intact"
            );
        }

        run_with_steering_policy(&doc, true, true, true, SteeringPolicy::Absorb).unwrap();
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            visible
        );
    }

    /// `#q-05743df60840`: a prompt that arrives between a structural edit's
    /// write and its re-baseline stays a diff, so a cycle still answers it.
    #[test]
    fn a_prompt_after_a_structural_edit_is_not_folded_into_its_baseline() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        let written = "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange -->\n### Re: a\n\nDone.\n<!-- /agent:exchange -->\n";
        let visible = written.replace("Done.\n", "Done.\n\n❯ later prompt\n");
        std::fs::write(&doc, &visible).unwrap();

        rebaseline_after_structural_edit(&doc, || {
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                written,
                agent_doc_ops_log_io::log_op,
            )?;
            Ok(Some(written.to_string()))
        })
        .unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), visible);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            written
        );
    }

    #[test]
    fn preserve_session_from_current_keeps_document_and_refreshes_ledger() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("session.md");
        let current = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\nresume: keep-me\n---\n\nBody\n";
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "stale snapshot",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let stale = agent_doc_merge::crdt::CrdtDoc::from_text("stale crdt").encode_state();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(&doc, &stale, "test:stale")
            .unwrap();

        run(&doc, true, true, false).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(updated, current);
        assert!(updated.contains("resume: keep-me"));
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            current
        );
        assert_legacy_recovery_projection_unchanged(&doc, "stale crdt");
    }

    #[test]
    fn preserve_session_from_current_rebases_active_capture_for_replay() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("session.md");
        let captured_baseline = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n<!-- agent:exchange patch=append -->\n❯ original prompt\n<!-- /agent:exchange -->\n";
        let accepted_current = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n<!-- agent:exchange patch=append -->\n❯ original prompt\n\n❯ later operator prompt\n<!-- /agent:exchange -->\n";
        let response = "### Re: original prompt — gpt-5\n\nRetained response.";
        std::fs::write(&doc, captured_baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            captured_baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(
            &doc,
            Some(captured_baseline),
            Some(captured_baseline),
        )
        .unwrap();
        let captured = agent_doc_capture_io::capture_response_with_current_content(
            &doc,
            response,
            captured_baseline,
        )
        .unwrap();

        std::fs::write(&doc, accepted_current).unwrap();
        run(&doc, true, true, false).unwrap();

        let rebased = agent_doc_capture_io::load_active(&doc)
            .unwrap()
            .expect("active capture remains available");
        assert_eq!(rebased.capture_id, captured.capture_id);
        assert_eq!(rebased.response_body, captured.response_body);
        assert_eq!(rebased.state, captured.state);
        assert_eq!(
            rebased.file_hash.as_deref(),
            Some(agent_doc_capture_io::replay_file_hash(accepted_current).as_str())
        );
        assert_eq!(
            rebased.snapshot_hash.as_deref(),
            Some(agent_doc_hash::content_hash(accepted_current).as_str())
        );
        agent_doc_capture_io::validate_replay(&doc, &rebased)
            .expect("the printed preserve-session recovery must make replay admissible");
    }

    #[test]
    fn preserve_session_from_current_retains_stale_live_authority_for_automatic_save() {
        let dir = TempDir::new().unwrap();
        let agent_doc_dir = dir.path().join(".agent-doc");
        std::fs::create_dir_all(agent_doc_dir.join("logs")).unwrap();
        let doc = dir.path().join("session.md");
        let expanded = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "resume: keep-me\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: old topic - gpt-5\n\n",
            "Old response that was compacted.\n",
            "<!-- /agent:exchange -->\n",
        );
        let compacted = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "resume: keep-me\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "*Compacted. Content archived to `.agent-doc/archives/session.md`*\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, expanded).unwrap();
        let pid = std::process::id();
        let document_hash = agent_doc_hash::document_id_for_path(&doc);
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
                document_hash,
                pid: pid.into(),
                tag: format!("test-editor-{pid}:{}", doc.display()),
            }]);
        agent_doc_crdt_relay_io::register_replica_for_file(&doc, "intellij:reset-stale")
            .unwrap()
            .expect("test relay should attach");

        std::fs::write(&doc, compacted).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            expanded,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let err = run(&doc, true, true, false).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("waiting for automatic editor-authority convergence"),
            "plain preserve reset must retain stale live authority for its save effect: {err:#}"
        );
        assert!(
            message.contains("no operator save, reload, or retry is required"),
            "recovery guidance must never delegate persistence to the operator: {err:#}"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            expanded,
            "failed reset must not adopt the stale live projection or compacted disk"
        );

        run(&doc, true, true, true).unwrap();
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            compacted
        );
        let current = agent_doc_crdt_relay_io::current_text_for_file(&doc).unwrap();
        match current {
            agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => {
                assert_eq!(text, compacted);
                assert!(
                    !text.contains("### Re: old topic"),
                    "force-disk reset must remove compacted cells from live canonical text"
                );
            }
            other => {
                panic!("expected live relay current text after force-disk reset, got {other:?}")
            }
        }
    }

    #[test]
    fn default_reset_clears_baseline_without_touching_legacy_recovery_projection() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        let current = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\nresume: old\n---\n\nBody\n";
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "stale snapshot",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let stale = agent_doc_merge::crdt::CrdtDoc::from_text("stale crdt").encode_state();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(&doc, &stale, "test:stale")
            .unwrap();

        run(&doc, false, false, true).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(!updated.contains("resume: old"));
        assert!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .is_none()
        );
        assert_legacy_recovery_projection_unchanged(&doc, "stale crdt");
    }

    #[test]
    fn preserve_session_requires_from_current() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "---\nagent_doc_session: test\n---\n\nBody\n").unwrap();

        let err = run(&doc, false, true, false).unwrap_err();

        assert!(
            err.to_string()
                .contains("--preserve-session requires --from-current")
        );
    }
}
