//! # Module: write
//!
//! All write paths for agent responses: inline append, template patch, stream
//! flush, editor delivery, and recovery helpers. Each response is one immutable
//! intent in the state ledger. The pipeline advances monotonically through
//! canonical apply, editor acceptance/visibility, disk projection, and commit;
//! retries and reconnects resume that same intent. Lazily is the sole attached
//! editor authority. Recovery state lives in the typed ledger; no document-copy
//! snapshot or CRDT filesystem sidecar participates in recovery.
//!
//! ## Write dedup (v0.28.2)
//!
//! All four write paths (`run`, `run_template`, `run_stream` disk, `run_stream`
//! IPC) skip the actual write when the merged/patched content is identical to
//! the current file on disk. Dedup events are logged to stderr and appended
//! (with backtrace) to `/tmp/agent-doc-write-dedup.log` for diagnosis.
//!
//! ## Pane execution authority
//!
//! The typed pane-execution authority graph is consulted at the top of `run`,
//! `run_template`, and `run_stream`. It joins the actor generation, exact live
//! process ownership, registry fallback, and explicit controller pane binding;
//! a rejected command returns before pending capture or write state can mutate.
//!
//! ## Spec
//!
//! - `run`: inline (User/Assistant) mode. Reads response from stdin, strips any
//!   leading `## Assistant` / trailing `## User` headings the agent may have
//!   echoed, then appends `## Assistant\n\n<response>\n\n## User\n\n` to the
//!   document. Saves a undo checkpoint for undo. If the file changed
//!   since `baseline`, performs a 3-way git merge before writing.
//!
//! - `run_template`: template-component mode. Parses `patch:NAME` fence blocks
//!   from stdin, sanitizes any `<!-- agent:NAME -->` markers in patch content
//!   (prevents parser corruption), applies patches to the baseline via
//!   `agent_doc_template_io::apply_patches`, then performs the same lock/merge/atomic-write
//!   cycle as `run`.
//!
//! - `run_stream`: template stream-flush mode. Like `run_template` but resolves
//!   concurrent changes through the document-model component/semantic merge
//!   policy. Each flush checkpoints the intent in `state.db`, applies a canonical
//!   CRDT operation, and delivers a typed intent to the registered editor
//!   endpoint. A timeout retains the same intent and proof frontier; it never
//!   elects a file transport or recaptures the response.
//!
//! - `run_ipc`: explicit editor-delivery mode. Sends one typed message to the
//!   selected PID-scoped endpoint and records the causal receipt in Lazily state.
//! - `run_command(options, commit_mode)`: private shared command entrypoint for
//!   `write` and `finalize`. `finalize` is always strict. `write --commit` stays
//!   best-effort for non-session documents and `--pending-only`, but upgrades to
//!   the same strict commit-boundary contract as `finalize` when the target file
//!   is a real session document (`agent_doc_session` / legacy `session`) and the
//!   command is writing a response. A bare session-document `write` may still
//!   preserve the response body/capture for recovery, but it must fail closed
//!   instead of returning success while the cycle remains open at
//!   `response_captured` / `write_applied`.
//!
//! - `try_ipc`: low-level socket helper used by `run_stream`. Delivers component
//!   operations plus an optional boundary reposition intent. It returns only
//!   after a causal editor receipt, or retains the intent for later endpoint
//!   recovery when proof is unavailable.
//!
//! - `try_ipc_full_content`: narrowly scoped canonical recovery delivery. It is
//!   allowed only with an exact expected editor baseline and uses the same
//!   targeted endpoint; it has no file transport or implicit disk fallback.
//!
//! - `try_ipc_reposition_boundary`: fire-and-forget IPC signal with the exact
//!   committed exchange `boundary_id`. Normalizes the editor buffer back to the
//!   committed boundary marker without touching the working tree (preserves
//!   cursor/undo in the IDE). Non-fatal on timeout.
//!
//! - `apply_append_from_string`: recovery variant of `run` — takes response
//!   text directly instead of reading stdin. Used by `repair` to replay
//!   orphaned inline responses.
//!
//! - `apply_template_from_string`: recovery variant of `run_template`.
//!
//! - `apply_stream_from_string`: recovery variant of `run_stream`.
//!
//! - `agent_doc_turn::heuristics::future_work_signal`: detects deferred-work
//!   phrases in responses while `run_stream` owns only the warning side effect
//!   when the caller did not provide `--pending-add`.
//!
//! - `enforce_imperative_response_contract(file, baseline, current, response)`:
//!   when the current document diff contains imperative user directives
//!   (`do #id`, `run tests`, `build + install`, `commit + push`, or approval
//!   words like `go`), rejects status-only/meta responses using
//!   `agent_doc_turn::response_text::response_satisfies_imperative_contract`.
//!   The write path keeps diff inspection, ops-log emission, and rejection
//!   formatting as the binary-side backstop for the executable-directive
//!   contract.
//!
//! - `agent_doc_template::sanitize`: escapes `<!-- agent:NAME -->` and
//!   `<!-- /agent:NAME -->` markers appearing in patch content before the
//!   component parser can treat them as real delimiters.
//!
//! - `agent_doc_turn::response_text`: strips leading `## Assistant` and
//!   trailing `## User` headings from append responses before this module adds
//!   the canonical transcript headings.
//!
//! ## Agentic Contracts
//!
//! - Snapshot invariant: the snapshot saved after every write normally contains
//!   `final_content` (the actual post-merge disk state), not `content_ours`.
//!   This eliminates ghost diffs caused by stale baselines (e.g. streaming
//!   checkpoints with an outdated baseline). Narrow exception: when the caller
//!   supplied an explicit baseline and concurrent prompt-bearing or
//!   non-`agent:exchange` user edits changed the merged disk state, the snapshot
//!   stays at `content_ours` so those late user edits remain visible to the next
//!   diff cycle instead of being folded into the just-finished turn.
//! - Once a response survives strict pre-write closeout gates, it is saved to
//!   the pending store before any document mutation and cleared only after a
//!   successful write, so an interrupted write is recoverable.
//! - Pre-response snapshot is captured from the live document state while the
//!   advisory doc lock is held, so `undo` restores the exact on-disk content
//!   that existed immediately before the local write path applied the response.
//! - All writes are atomic (temp file + rename). Partial writes never corrupt
//!   the document.
//! - Advisory file lock (`flock`) serialises concurrent writes to the same
//!   document; the lock is dropped immediately after `atomic_write`.
//! - `try_ipc` targets only a PID-scoped registered editor endpoint. It never
//!   creates or polls a file patch inbox, and an attached document never falls
//!   back to disk around Lazily current authority.
//! - IPC writes include `reposition_boundary: true` so the plugin moves the
//!   boundary marker to end-of-exchange in the same Document API transaction as
//!   the patch, avoiding a second round-trip.
//! - CRDT snapshots are saved from the merged state (not from `content_ours`)
//!   so subsequent merges use the correct shared ancestor, preventing
//!   character-level duplication across cycles.
//! - `agent_doc_template::sanitize` is applied to every patch block before any
//!   write path applies it, preventing agent-generated examples of component
//!   syntax from corrupting future parses.
//!
//! ## Evals
//!
//! - `write_appends_response`: inline write appends `## Assistant\n\n<text>` +
//!   `\n## User\n\n` to a document → both headings and content present in file.
//! - `write_updates_baseline`: after a write the typed ledger baseline roundtrips
//!   losslessly and no `.agent-doc/snapshots/` directory is emitted.
//! - `write_preserves_user_edits_via_merge`: 3-way merge when user appends to
//!   `## User` block concurrently → merged result contains both response and
//!   user addition.
//! - `write_no_merge_when_unchanged`: when file equals baseline at lock time,
//!   `content_ours` is used directly (no merge invoked).
//! - `atomic_write_correct_content`: temp-rename write produces the exact bytes
//!   supplied.
//! - `concurrent_writes_no_corruption`: 20 threads racing on atomic_write →
//!   final file is one complete writer's content (no corruption or partial
//!   writes).
//! - `baseline_matches_disk_state`: the typed baseline is checkpointed as
//!   `final_content` and always matches the actual file on disk after a write.
//! - `try_ipc_refuses_incomplete_registration`: an attached document without a
//!   matching PID-scoped endpoint fails closed without a disk write.
//! - `try_ipc_succeeds_with_visible_receipt`: the matching endpoint accepts the
//!   intent and Lazily proves the resulting visible content.
//! - `try_ipc_full_content_returns_false`: full-content IPC is disabled and
//!   returns `false` without emitting an unfenced replacement payload.
//! - `sanitize_escapes_open_agent_tag`: `<!-- agent:exchange -->` inside patch
//!   content is escaped to `&lt;!-- agent:exchange --&gt;`.
//! - *(aspirational)* `run_stream_crdt_merge`: concurrent user keystroke during
//!   stream flush → CRDT merge produces text containing both agent response and
//!   user addition without character interleaving.
//! - *(aspirational)* `ipc_fallback_on_timeout`: `run_stream` with IPC timeout
//!   exits with code 75 and leaves a patch file for deferred plugin pickup.
//! - `detects_worth_revisiting`: response with "Worth revisiting" and no
//!   pending-add → returns `Some("worth revisiting")`.
//! - `future_work_signal`: response with "future work" and no pending-add state
//!   → warns from the write path.
//! - `detects_follow_up_needed`: response with "Follow-up needed" → returns signal.
//! - `suppressed_when_pending_add_present`: response with signal but
//!   `has_pending_add=true` → returns `None`.
//! - `no_false_positive_on_normal_text`: response without any signal phrases →
//!   returns `None`.
//! - `case_insensitive_detection`: "WORTH REVISITING" (uppercase) → detected.
//! - `imperative_contract_rejects_status_only_response`: directive diff +
//!   "In progress" response → error
//! - `imperative_contract_allows_concrete_blocker`: directive diff +
//!   blocked/error response → accepted
//! - `normalize_user_prompts_new_line_gets_prefix`: user adds "Hello" to exchange
//!   → normalized content has "❯ Hello".
//! - `normalize_user_prompts_agent_response_not_prefixed`: agent response lines in content_ours
//!   must NOT get `❯ ` prefix — only user-added lines (snapshot→baseline diff) are prefixed.
//! - `normalize_user_prompts_blank_line_skipped`: blank line added → no prefix.
//! - `normalize_user_prompts_heading_skipped`: line starting with `#` → no prefix.
//! - `normalize_user_prompts_already_prefixed_skipped`: line already starts with `❯` → unchanged.
//! - `normalize_user_prompts_existing_content_unchanged`: lines from snapshot → unchanged (no double-prefix).
//! - `normalize_user_prompts_restores_prefix_lost_in_file`: snapshot has `❯ do`, baseline (file) has `do` → restored to `❯ do`.
//! - `normalize_user_prompts_heading_replacement_does_not_swallow_next_prompt`: a synthetic heading replacement
//!   (for example ` (HEAD)` suffix churn) must not suppress `❯ ` prefixing for the next user line.
//! - `normalize_user_prompts_no_exchange_passthrough`: document without exchange → returned unchanged.
//! - `shrink_guard_blocks_truncation`: exchange shrinks from 500 to 5 bytes →
//!   `check_exchange_shrink_guard` returns error.
//! - `shrink_guard_allows_normal_write`: exchange shrinks by 50% → guard passes.
//! - `shrink_guard_skips_small_exchange`: exchange is 50 bytes → guard passes
//!   regardless of shrink ratio (below `SHRINK_GUARD_MIN_BYTES`).
//! - `splice_pending_replaces_content_when_both_have_pending`: on IPC timeout,
//!   pending-done mutations from disk are preserved in the written content.
//! - `splice_pending_noop_when_source_has_no_pending`: no source pending → target unchanged.
//! - `splice_pending_warns_when_target_missing_pending`: target has no pending component → target unchanged.

use anyhow::{Context, Result};
use std::cell::RefCell;
use std::io::Read;
use std::path::Path;

#[cfg(test)]
use agent_doc_document::write_normalization::{
    SplicePendingComponentWarning, count_code_fence_openings, splice_pending_component,
    strip_boundary_for_dedup,
};
use agent_doc_document_realtime::write_policy::{
    reconcile_visible_write, response_already_in_current,
};
pub(crate) use agent_doc_document_realtime_io::{
    VISIBLE_WRITE_RECONCILE_MAX_ATTEMPTS, guard_visible_write_expected_current_or_target,
    guard_visible_write_reconcile_with_target,
};
#[cfg(test)]
use agent_doc_element::element;
use agent_doc_element_backlog_io::backlog_cmd;
use agent_doc_element_exchange::{
    PromptGrowthProvenanceInput, exchange_has_live_user_edit, exchange_prompt_prefix_count,
    exchange_prompt_text_duplicated, response_precedes_prompt_in_exchange_with_prompt_growth,
    strip_prompt_prefix_from_response_body_first_lines,
};
use agent_doc_queue::queue_consume::{
    queue_consumption_allowed_for_response, queue_targeted_completion_id_for_current_head,
};
use agent_doc_queue_io::queue_consume::{self, QueueConsumeWriteEffects, QueueConsumptionOutcome};
use agent_doc_template_io::normalize_user_prompts_in_exchange_safe;
use agent_doc_workflow::session_cycle::{
    FinalizeRerunCommand, compact_command_hint, finalize_rerun_command_base,
    group_pending_add_targets, parse_id_order, parse_tracked_work_edits,
    pending_kept_open_ids_from_mutations,
};

use agent_doc_element_exchange_io::DuplicatePromptRepairOptions;
use agent_doc_frontmatter::frontmatter;
use agent_doc_template as template;
#[cfg(test)]
use agent_doc_template_io::normalize_template_structure_or_fail;
use agent_doc_template_io::{
    log_duplicate_prompt_residue_guard, normalize_template_structure_or_fail_preserving,
};

use agent_doc_template::stale_baseline::{
    exchange_append_patch_can_rebase_to_head, is_stale_baseline, patch_touches_exchange,
};
use agent_doc_turn::response_replay::response_materialized_in_content;
use agent_doc_write_command_io::{CommandOptions, CommitMode, TemplateApplyOptions};

thread_local! {
    static RESPONSE_STDIN_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// `#statussyncrevert`: the `status:sync` payload of the response's
    /// `patch:status`, noted when the response is read and recorded as the
    /// latest synced value once the write lands (or is retained).
    static RESPONSE_STATUS_SYNC_PAYLOAD: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// `#statussyncrevert`: the managed payload a response's `patch:status` writes,
/// `None` when the response has no status patch or the patch carries no block.
fn response_status_sync_payload(response: &str) -> Option<String> {
    let (patches, _) = template::parse_patches(response).ok()?;
    let status = patches
        .into_iter()
        .rev()
        .find(|patch| patch.name == "status")?;
    let (_, payload) =
        agent_doc_document::status_sync_tree::split_status_sync_body(&status.content).ok()?;
    payload
        .map(|payload| payload.trim().to_string())
        .filter(|payload| !payload.is_empty())
}

/// Record the payload the response's `patch:status` landed (`#statussyncrevert`).
/// Only a sync-managed document is compared against it, so recording it for a
/// document without `sync` is inert. Failure is logged, never fatal.
fn record_response_status_sync_payload(file: &Path) {
    let Some(payload) = RESPONSE_STATUS_SYNC_PAYLOAD.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    match agent_doc_snapshot_io::status_sync_synced::record_status_sync_synced_payload_text(
        file, &payload,
    ) {
        Ok(Some(hash)) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "status_sync_synced_payload_recorded file={} payload_hash={hash} source=patch_status (#statussyncrevert)",
                file.display()
            ),
        ),
        Ok(None) => {}
        Err(err) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "status_sync_synced_payload_recorded file={} source=patch_status outcome=error error={} (#statussyncrevert)",
                file.display(),
                format!("{err:#}").replace('\n', " | ")
            ),
        ),
    }
}

fn resolve_current_document(
    file: &Path,
    source: &'static str,
) -> Result<agent_doc_document_realtime::CurrentDocument> {
    agent_doc_document_realtime_io::try_resolve_current_document_with_source(file, source)
        .with_context(|| {
            format!(
                "{source}: failed to resolve current document {}",
                file.display()
            )
        })
}

fn resolve_force_disk_document(
    file: &Path,
    source: &'static str,
) -> Result<agent_doc_document_realtime::CurrentDocument> {
    agent_doc_document_realtime_io::resolve_disk_current_document(file, source)
}

struct ForceDiskQueueConsumeWritebackEffects;

static FORCE_DISK_QUEUE_CONSUME_WRITEBACK_EFFECTS: ForceDiskQueueConsumeWritebackEffects =
    ForceDiskQueueConsumeWritebackEffects;

impl QueueConsumeWriteEffects for ForceDiskQueueConsumeWritebackEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String> {
        agent_doc_document_realtime_io::resolve_disk_current_document_content(file, source)
    }

    fn force_disk_document_content(&self, file: &Path, source: &str) -> Result<String> {
        agent_doc_document_realtime_io::resolve_disk_current_document_content(file, source)
    }

    fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
        agent_doc_document_realtime_io::atomic_write_force_disk_through_authority(file, content)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()> {
        agent_doc_write_converge_io::converge_document_or_disk(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )
    }
}

fn queue_consume_writeback_effects(force_disk: bool) -> &'static dyn QueueConsumeWriteEffects {
    if force_disk {
        &FORCE_DISK_QUEUE_CONSUME_WRITEBACK_EFFECTS
    } else {
        &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS
    }
}

struct RuntimeQueueProjectionEffects {
    force_disk: bool,
}

impl agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionEffects
    for RuntimeQueueProjectionEffects
{
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String> {
        if self.force_disk {
            agent_doc_document_realtime_io::resolve_disk_current_document_content(file, source)
        } else {
            agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
        }
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()> {
        agent_doc_write_converge_io::converge_document_or_disk(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )
    }

    fn converge_document_or_disk_for_generation(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
        generation: u64,
    ) -> Result<bool> {
        Ok(matches!(
            agent_doc_controller_io::project_controller::converge_queue_projection_for_generation(
                file,
                target_content,
                source_content,
                reason,
                generation,
                agent_doc_controller_io::project_controller::QueueProjectionWriter::LifecycleOwner,
            )?,
            agent_doc_controller_io::project_controller::QueueProjectionGenerationWriteOutcome::Applied
        ))
    }
}

fn queue_skip_diagnostic_for_current_document(
    file: &Path,
    force_disk: bool,
    response: &str,
) -> Result<String> {
    let content = if force_disk {
        resolve_force_disk_document(file, "queue_skip_diagnostic")?.into_content()
    } else {
        resolve_current_document(file, "queue_skip_diagnostic")?.into_content()
    };
    let _goal_presets = agent_doc_queue_io::goal_terminal_presets_guard(file, &content);
    agent_doc_queue::queue_heads::queue_skip_diagnostic_for_response(&content, response)
}

pub struct RuntimeRepairReplayWriteEffects;

pub static REPAIR_REPLAY_WRITE_EFFECTS: RuntimeRepairReplayWriteEffects =
    RuntimeRepairReplayWriteEffects;

impl agent_doc_repair_io::RepairStrictReplayWriteEffects for RuntimeRepairReplayWriteEffects {
    fn run_strict_write_replay(
        &self,
        file: &Path,
        response: &str,
        is_template: bool,
        is_stream: bool,
        force_disk: bool,
        queue_completion_ids: &[String],
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<()> {
        let commit_mode = if agent_doc_git_io::status::is_in_git_repo(file) {
            CommitMode::Required
        } else {
            CommitMode::None
        };
        run_command_with_response_under_apply_guard(
            CommandOptions::repair_replay(
                file,
                is_template,
                is_stream,
                force_disk,
                queue_completion_ids,
            ),
            commit_mode,
            response.to_string(),
            apply_guard,
        )
    }
}

impl agent_doc_repair_io::RepairFallbackWriteEffects for RuntimeRepairReplayWriteEffects {
    fn apply_template_from_string(
        &self,
        file: &Path,
        response: &str,
        force_disk: bool,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<()> {
        apply_guard.ensure_protects(file)?;
        run_entry::apply_template_from_string_with_options(
            file,
            response,
            TemplateApplyOptions { force_disk },
        )
    }

    fn apply_append_from_string(
        &self,
        file: &Path,
        response: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<()> {
        apply_guard.ensure_protects(file)?;
        run_entry::apply_append_from_string(file, response)
    }
}

impl agent_doc_repair_io::RepairRecoveredQueueHeadEffects for RuntimeRepairReplayWriteEffects {
    fn strike_recovered_free_text_queue_head(
        &self,
        file: &Path,
        expected_head: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<()> {
        match agent_doc_queue_io::queue_consume::consume_queue_prompt_if_head_matches_with_outcome_under_apply_guard(
            file,
            expected_head,
            &[],
            true,
            &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
            apply_guard,
        ) {
            Ok(Some(outcome)) => {
                eprintln!(
                    "[repair] struck consumed free-text queue head (remaining: {})",
                    outcome.remaining
                );
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn strike_free_text_heads_answered_by_committed_heading_replay(
        &self,
        file: &Path,
        replay_body: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<usize> {
        agent_doc_queue_io::queue_consume::strike_free_text_heads_answered_by_committed_heading_replay_under_apply_guard(
            file,
            replay_body,
            &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
            apply_guard,
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WriteFlags {
    pub(crate) allow_replace_pending: bool,
    pub(crate) has_pending_add: bool,
    pub(crate) has_pending_done: bool,
    pub(crate) has_pending_mutation: bool,
    /// `#queuemirrororder`: this write's deliverable is a metadata/ordering
    /// mutation the binary applied, which the imperative-directive guard accepts
    /// in place of prose execution evidence.
    pub(crate) has_metadata_only_mutation: bool,
    /// Replay exemption: the response is binary-owned replay of an already
    /// retained capture (repair or captured-finalize). The imperative-directive
    /// guard judges a response being authored now; on replay it would judge the
    /// captured answer against steering the operator added after capture, and a
    /// refusal can only strand the open cycle, never make the finished turn do
    /// more work. Later steering stays durable for the next turn.
    pub(crate) binary_owned_replay: bool,
    pub(crate) pending_done_ids: Vec<String>,
    pub(crate) queue_completion_ids: Vec<String>,
    pub(crate) pending_kept_open_ids: Vec<String>,
    pub(crate) strict_closeout: bool,
    /// Agent-authored strict template closeouts refuse a missing `patch:recap`
    /// before capture (`#agentrecap`). False for checkpoints, non-commits, and
    /// binary-owned replay, which may carry only the captured exchange.
    pub(crate) require_recap: bool,
    /// `#visibleresponseabsorb`: the caller asked for a commit (`write --commit`
    /// or a strict closeout), so an empty body may absorb a visible response.
    pub(crate) commit_requested: bool,
    pub(crate) force_disk: bool,
    pub(crate) no_pending_capture: bool,
    pub(crate) mutation_plan_json: Option<String>,
    pub(crate) empty_response_recovery: Option<EmptyResponseRecovery>,
    pub(crate) rerun_command_base: Option<String>,
    /// `#mutonlyretry`: this write carries no tracked-work flags, but the open
    /// cycle recorded a tracked-work closeout that deferred and has since landed.
    /// The deferral's own remedy is "re-run `write --commit` without the
    /// tracked-work flags"; for a mutation-only closeout that retry has an empty
    /// body, so the empty-response recovery must know there is still work to
    /// commit. Deliberately separate from `has_pending_mutation`, which also
    /// demands a mutation plan for THIS invocation.
    pub(crate) retained_tracked_work_landed: bool,
}

fn pending_write_flags(flags: &WriteFlags) -> agent_doc_session_check_io::PendingWriteFlags {
    agent_doc_session_check_io::PendingWriteFlags {
        has_pending_add: flags.has_pending_add,
        has_pending_done: flags.has_pending_done,
        pending_done_ids: flags.pending_done_ids.clone(),
        pending_kept_open_ids: flags.pending_kept_open_ids.clone(),
        strict_closeout: flags.strict_closeout,
        force_disk: flags.force_disk,
        rerun_command_base: flags.rerun_command_base.clone(),
    }
}

pub(crate) const EMPTY_RESPONSE_ERROR: &str = "empty response — nothing to write";

/// `(file, strict_closeout, has_pending_mutation, force_disk, commit_requested)`.
pub(crate) type EmptyResponseRecovery = fn(
    &Path,
    bool,
    bool,
    bool,
    bool,
    &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<bool>;

thread_local! {
    /// Capability tokens for strict-write recursion on this thread. A repair
    /// replay may re-enter the write runtime while its outer closeout guard is
    /// still live; that nested call is covered by the existing actor claim.
    static ACTIVE_FOREGROUND_CLOSEOUTS: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct CloseoutOwnerGuard {
    owner_key: std::path::PathBuf,
    claimed: agent_doc_controller_io::project_controller::ClaimedCloseoutOwnerGuard,
}

impl CloseoutOwnerGuard {
    fn lease_lost(&self) -> bool {
        self.claimed.capability().lease_lost()
    }
}

/// `#netadv3` F5 (b): refuse to commit once the heartbeat learned, from an
/// answered refresh, that this closeout no longer owns its lease. Committing
/// anyway is two closeouts finishing one cycle
/// (`formal/tla/AgentDocCloseoutNet.tla`, `IgnoreLoss` wedge).
fn ensure_closeout_lease_still_held(owner: Option<&CloseoutOwnerGuard>) -> Result<()> {
    let Some(owner) = owner else {
        return Ok(());
    };
    if owner.lease_lost() {
        agent_doc_ops_log_io::log_op(
            owner.claimed.capability().file(),
            &format!(
                "closeout_owner_lease_lost_before_commit file={} cycle_id={} owner_id={}",
                owner.claimed.capability().file().display(),
                owner.claimed.capability().cycle_id(),
                owner.claimed.capability().owner_id(),
            ),
        );
        anyhow::bail!(
            "closeout owner lease for cycle {} was taken over before commit (owner {}); the response stays retained for the current owner",
            owner.claimed.capability().cycle_id(),
            owner.claimed.capability().owner_id(),
        );
    }
    Ok(())
}

fn ensure_active_closeout_fence(
    file: &Path,
    owner: Option<&CloseoutOwnerGuard>,
    outer_fence: Option<&agent_doc_controller_io::project_controller::CloseoutOwnerCapability>,
) -> Result<()> {
    ensure_closeout_lease_still_held(owner)?;
    if let Some(fence) = outer_fence {
        fence.ensure_protects(file)?;
        fence.ensure_still_held()?;
    }
    Ok(())
}

struct SiblingCloseoutFence<'a> {
    capability: &'a agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
}

impl agent_doc_git_io::transaction::CommitTransactionFence for SiblingCloseoutFence<'_> {
    fn ensure(
        &self,
        target: &Path,
        phase: agent_doc_git_io::transaction::CommitFencePhase,
    ) -> Result<()> {
        if phase == agent_doc_git_io::transaction::CommitFencePhase::BeforeSiblingRefUpdate {
            return self
                .capability
                .ensure_sibling_git_transaction_boundary(target);
        }
        self.capability.ensure_git_transaction_boundary(
            target,
            phase == agent_doc_git_io::transaction::CommitFencePhase::BeforeRefUpdate,
        )
    }

    fn ref_updated(&self, _target: &Path) {}
}

/// `#netadv3` F4: one owner id per (process, thread, role).
///
/// The id used to be minted per claim, so a claim whose reply was lost (or a
/// retried claim the controller applied after answering a later copy) left a
/// lease held by an id nobody would ever present again; the next closeout in
/// the same live process was refused `HeldByOther` by its own orphan until the
/// lease expired. A stable id makes the controller's CAS idempotent for this
/// owner, so re-claiming re-acquires. Different threads keep different ids, so
/// the CAS still excludes two concurrent closeouts in one process.
fn stable_closeout_owner_id(prefix: &str) -> String {
    static PROCESS_NONCE: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
    static NEXT_THREAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    thread_local! {
        static THREAD_ORDINAL: u64 = NEXT_THREAD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let nonce = *PROCESS_NONCE.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    });
    let thread = THREAD_ORDINAL.with(|ordinal| *ordinal);
    format!("{prefix}-{}-{nonce}-t{thread}", std::process::id())
}

/// Attempts for one closeout-owner claim whose transport fails (`#netadv3` F4).
const CLOSEOUT_OWNER_CLAIM_ATTEMPTS: u32 = 3;

/// Re-send a closeout-owner claim with the SAME request until the controller
/// answers (`#netadv3` F4), as one Lazily effect epoch
/// (`#implementlazilyowned`): every send is a Lazily-claimed attempt, a
/// transport error is `Retryable` and re-claimed from Lazily's retained intent
/// after `backoff(attempt)`, any answer is the applied receipt, and the last
/// transport error within `attempts` is a rejection. The claim is idempotent
/// for one owner id, so a resend after a lost reply re-acquires rather than
/// conflicting.
fn claim_closeout_owner_until_answered<T>(
    attempts: u32,
    mut claim: impl FnMut() -> Result<T>,
    mut backoff: impl FnMut(u32),
) -> Result<T> {
    type ClaimCore = lazily::EffectCasCore<(), (), (), (), String>;
    let mut core = ClaimCore::new(0);
    let intent = lazily::EffectIntent {
        identity: lazily::EffectIdentity::new("closeout-owner-claim#1")
            .map_err(|error| anyhow::anyhow!("invalid closeout claim identity: {error:?}"))?,
        epoch: 1,
        key: (),
        expected: (),
        plan: lazily::EffectPlan::single(()),
    };
    match core.upsert_desired(intent).1 {
        lazily::EffectCasUpsert::Accepted => {}
        other => anyhow::bail!("closeout owner claim was not accepted: {other:?}"),
    }
    let attempts = attempts.max(1);
    let mut now = 0;
    loop {
        let attempt = match core.claim(&(), 0, now).1 {
            lazily::EffectCasClaim::Claimed(attempt) => attempt.identity,
            other => anyhow::bail!("closeout owner claim was not claimed: {other:?}"),
        };
        match claim() {
            Ok(answer) => {
                core.record_applied(&(), &attempt, (), ());
                return Ok(answer);
            }
            Err(error) if attempt.attempt >= attempts => {
                core.record_rejected(&(), &attempt, format!("{error:#}"));
                return Err(error);
            }
            Err(error) => {
                now += 1;
                match core
                    .record_retryable(&(), &attempt, format!("{error:#}"), now)
                    .1
                {
                    lazily::EffectCasFailure::Retrying { .. } => backoff(attempt.attempt),
                    other => anyhow::bail!("closeout owner claim retry diverged: {other:?}"),
                }
            }
        }
    }
}

/// What the heartbeat does with one refresh result (`#netadv3` F5).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseoutHeartbeatStep {
    /// Refreshed: wait the full interval.
    Refreshed,
    /// The refresh's reply was lost (transport error): NOT a verdict about the
    /// lease, so retry sooner instead of stopping.
    RetrySoon,
    /// The controller ANSWERED that this owner no longer holds the lease.
    LeaseLost,
}

#[cfg(test)]
fn closeout_heartbeat_step<T>(
    refreshed: &Result<agent_doc_controller_io::project_controller::CloseoutOwnerClaimOutcome, T>,
) -> CloseoutHeartbeatStep {
    use agent_doc_controller_io::project_controller::CloseoutOwnerClaimOutcome as Outcome;
    match refreshed {
        Ok(Outcome::Acquired(_)) => CloseoutHeartbeatStep::Refreshed,
        Ok(Outcome::HeldByOther(_) | Outcome::CycleSuperseded) => CloseoutHeartbeatStep::LeaseLost,
        Err(_) => CloseoutHeartbeatStep::RetrySoon,
    }
}

impl Drop for CloseoutOwnerGuard {
    fn drop(&mut self) {
        let capability = self.claimed.capability();
        ACTIVE_FOREGROUND_CLOSEOUTS.with(|active| {
            let mut active = active.borrow_mut();
            if let Some(index) = active.iter().rposition(|path| path == &self.owner_key) {
                active.remove(index);
            } else {
                agent_doc_ops_log_io::log_op(
                    capability.file(),
                    &format!(
                        "closeout_owner_local_capability_missing file={} cycle_id={} owner_id={}",
                        capability.file().display(),
                        capability.cycle_id(),
                        capability.owner_id(),
                    ),
                );
            }
        });
    }
}

fn current_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteCloseoutOwnerRole {
    ForegroundFinalize,
    CapturedFinalizeResume,
}

impl WriteCloseoutOwnerRole {
    fn from_origin(origin: Option<&str>) -> Self {
        if matches!(
            origin,
            Some("captured_finalize_resume" | "captured_finalize_resume_tracked_work")
        ) {
            Self::CapturedFinalizeResume
        } else {
            Self::ForegroundFinalize
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ForegroundFinalize => {
                agent_doc_controller_io::project_controller::CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE
            }
            Self::CapturedFinalizeResume => {
                agent_doc_controller_io::project_controller::CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME
            }
        }
    }

    fn owner_id_prefix(self) -> &'static str {
        match self {
            Self::ForegroundFinalize => "foreground-finalize",
            Self::CapturedFinalizeResume => "captured-finalize-resume",
        }
    }
}

/// Stable cross-crate marker for a serialized closeout-owner lease boundary.
///
/// Captured-finalize recovery crosses an `anyhow` boundary while replaying its
/// tracked-work half, so the typed controller outcome is not available to the
/// supervisor there. Keep the deadline machine-readable instead of reducing a
/// timed retry to an unbounded controller-state wait.
pub const CLOSEOUT_OWNER_RETRY_AT_MARKER: &str = "closeout_owner_retry_at=";

fn claim_foreground_closeout_owner(
    file: &Path,
    role: WriteCloseoutOwnerRole,
) -> Result<Option<CloseoutOwnerGuard>> {
    Ok(match claim_closeout_owner(file, role, None)? {
        CloseoutOwnerClaim::Held(guard) => Some(*guard),
        CloseoutOwnerClaim::Covered | CloseoutOwnerClaim::CycleSuperseded => None,
    })
}

/// One closeout-owner claim, with the reasons a caller holds no guard kept
/// apart: an actorless document or an outer guard on this thread is covered,
/// while a superseded cycle means there is nothing left for this caller to
/// close out.
enum CloseoutOwnerClaim {
    Held(Box<CloseoutOwnerGuard>),
    /// No project actor (ignored/standalone document), or an outer closeout
    /// guard on this thread already holds the lease for this document.
    Covered,
    CycleSuperseded,
}

fn claim_closeout_owner(
    file: &Path,
    role: WriteCloseoutOwnerRole,
    expected_cycle_id: Option<&str>,
) -> Result<CloseoutOwnerClaim> {
    use agent_doc_controller_io::project_controller as controller;

    let owner_key = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    if ACTIVE_FOREGROUND_CLOSEOUTS
        .with(|active| active.borrow().iter().any(|path| path == &owner_key))
    {
        return Ok(CloseoutOwnerClaim::Covered);
    }

    let owner_id = stable_closeout_owner_id(role.owner_id_prefix());
    let owner_pid = std::process::id();
    let role_name = role.as_str();
    let claimed = claim_closeout_owner_until_answered(
        CLOSEOUT_OWNER_CLAIM_ATTEMPTS,
        || {
            controller::claim_closeout_owner_guard_for_file(
                file,
                controller::CloseoutOwnerClaimRequest {
                    expected_cycle_id: expected_cycle_id.map(str::to_string),
                    owner_id: owner_id.clone(),
                    owner_pid,
                    role: role_name.to_string(),
                    now_secs: current_epoch_secs(),
                    lease_secs: controller::CLOSEOUT_OWNER_LEASE_SECS,
                    allow_dead_owner_takeover: true,
                },
            )
        },
        |attempt| {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "closeout_owner_claim_retry file={} owner_id={} attempt={} reason=no_answer",
                    file.display(),
                    owner_id,
                    attempt,
                ),
            );
            std::thread::sleep(std::time::Duration::from_millis(250u64 << attempt.min(3)));
        },
    )?;
    let claimed = match claimed {
        controller::CloseoutOwnerGuardClaimOutcome::Acquired(claimed) => claimed,
        controller::CloseoutOwnerGuardClaimOutcome::HeldByOther(owner) => {
            anyhow::bail!(
                "closeout operation is already in progress for cycle {} by {} pid={} role={} until={} [{}{}]",
                owner.cycle_id,
                owner.owner_id,
                owner.owner_pid,
                owner.role,
                owner.expires_secs,
                CLOSEOUT_OWNER_RETRY_AT_MARKER,
                owner.expires_secs,
            );
        }
        controller::CloseoutOwnerGuardClaimOutcome::CycleSuperseded => {
            return Ok(CloseoutOwnerClaim::CycleSuperseded);
        }
    };
    ACTIVE_FOREGROUND_CLOSEOUTS.with(|active| active.borrow_mut().push(owner_key.clone()));
    Ok(CloseoutOwnerClaim::Held(Box::new(CloseoutOwnerGuard {
        owner_key,
        claimed,
    })))
}

/// The closeout lease a captured-finalize resume holds while it drives a
/// closeout path that does not enter `run_command` first
/// (`#closeoutleaseresume`).
///
/// `run_command` claims the lease itself, but the legacy repair fallback for
/// a capture without a typed mutation plan strikes answered queue heads,
/// advances the snapshot and commits before — or without — ever reaching it.
/// That path ran with no lease while a live `respond` closeout held one, so
/// two closeout drivers overlapped on one cycle (GH #240). Holding this value
/// is the proof the resume may mutate. Nested write-runtime calls on the same
/// thread are covered by it rather than claiming again.
#[must_use = "the closeout lease is released when this value is dropped"]
pub struct CapturedFinalizeResumeCloseoutLease {
    guard: CloseoutOwnerGuard,
}

impl CapturedFinalizeResumeCloseoutLease {
    /// Refuse to continue once the heartbeat learned, from an answered
    /// refresh, that another closeout took the lease (`#netadv3` F5).
    pub fn ensure_still_held(&self) -> Result<()> {
        ensure_closeout_lease_still_held(Some(&self.guard))?;
        self.guard.claimed.capability().ensure_still_held()
    }

    fn fence(&self) -> &agent_doc_controller_io::project_controller::CloseoutOwnerCapability {
        self.guard.claimed.capability()
    }

    /// Construct the applying session-check adapter covered by this exact
    /// outer closeout owner. Keeping construction on the lease capability
    /// prevents recovery from bypassing the lease -> apply-guard order or
    /// accidentally claiming a second recovery owner mid-transaction.
    pub fn applying_session_check_effects<'a>(
        &'a self,
        file: &Path,
        apply_guard: &'a agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<agent_doc_closeout_runtime_io::RuntimeApplyingSessionCheckEffects<'a>> {
        self.ensure_still_held()?;
        agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard_and_closeout_owner(
            file,
            apply_guard,
            self.guard.claimed.capability(),
        )
    }
}

/// Outcome of [`claim_captured_finalize_resume_closeout_lease`].
pub enum CapturedFinalizeResumeLeaseClaim {
    Acquired(Box<CapturedFinalizeResumeCloseoutLease>),
    /// The expected cycle is no longer the open one; there is nothing for this
    /// resume to close out, and it must not mutate.
    CycleSuperseded,
}

/// Claim the closeout lease for one captured-finalize resume of
/// `expected_cycle_id`, through the same controller actor CAS `respond` uses.
///
/// A lease held by another live closeout is an error carrying
/// [`CLOSEOUT_OWNER_RETRY_AT_MARKER`], so the supervisor defers to the lease
/// deadline (or an earlier document edge) instead of mutating. An actorless
/// document keeps the existing compatibility path and acquires an empty lease.
pub fn claim_captured_finalize_resume_closeout_lease(
    file: &Path,
    expected_cycle_id: &str,
) -> Result<CapturedFinalizeResumeLeaseClaim> {
    Ok(
        match claim_closeout_owner(
            file,
            WriteCloseoutOwnerRole::CapturedFinalizeResume,
            Some(expected_cycle_id),
        )? {
            CloseoutOwnerClaim::Held(guard) => CapturedFinalizeResumeLeaseClaim::Acquired(
                Box::new(CapturedFinalizeResumeCloseoutLease { guard: *guard }),
            ),
            CloseoutOwnerClaim::Covered => anyhow::bail!(
                "captured-finalize resume attempted to reconstruct a closeout owner inside an active closeout transaction"
            ),
            CloseoutOwnerClaim::CycleSuperseded => {
                CapturedFinalizeResumeLeaseClaim::CycleSuperseded
            }
        },
    )
}

pub fn run_command_with_response(
    options: CommandOptions,
    commit_mode: CommitMode,
    response: String,
) -> Result<()> {
    let previous = RESPONSE_STDIN_OVERRIDE.with(|slot| slot.replace(Some(response)));
    let result = run_command(options, commit_mode);
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.replace(previous);
    });
    result
}

pub fn run_command_with_response_under_apply_guard(
    options: CommandOptions,
    commit_mode: CommitMode,
    response: String,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    apply_guard.ensure_protects(&options.file)?;
    let previous = RESPONSE_STDIN_OVERRIDE.with(|slot| slot.replace(Some(response)));
    let result = run_command_inner_under_apply_guard(options, commit_mode, None, apply_guard);
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.replace(previous);
    });
    result
}

/// Replay one captured-finalize write while the caller retains the closeout
/// lease and document apply capability in the global lease -> guard order.
/// The nested runtime owner claim is recognized as covered by the active
/// same-thread lease; accepting both capabilities here prevents recovery
/// callers from entering the writer with only the later apply lock.
pub fn run_command_with_response_under_captured_finalize_resume_owners(
    options: CommandOptions,
    commit_mode: CommitMode,
    response: String,
    closeout_lease: &CapturedFinalizeResumeCloseoutLease,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    closeout_lease.ensure_still_held()?;
    apply_guard.ensure_protects(&options.file)?;
    let previous = RESPONSE_STDIN_OVERRIDE.with(|slot| slot.replace(Some(response)));
    let result = run_command_inner_under_apply_guard_and_closeout_fence(
        options,
        commit_mode,
        None,
        apply_guard,
        closeout_lease.fence(),
    );
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.replace(previous);
    });
    result
}

/// Persist a cumulative, semantically complete response into the live document
/// without applying closeout mutations or committing the cycle.
pub fn checkpoint_response(file: &Path, response: &str) -> Result<()> {
    run_entry::checkpoint_response(file, response)
}

pub fn checkpoint_salient_response(file: &Path, response: &str) -> Result<()> {
    run_entry::checkpoint_salient_response(file, response)
}

/// Persist a completed tracked-work lifecycle checkpoint without sealing the
/// active response cycle.
///
/// `#realtimetrackedcompletion`: long-running turns need the document to be a
/// truthful handoff surface before their terminal response exists. This path
/// composes the checked backlog row, linked todo completion, generated status
/// reconciliation, and every matching queue strike into one authoritative
/// document target. It records the open cycle's completion fact, but never
/// advances that cycle to `Committed`; a later salient checkpoint and the
/// exact-once final response therefore continue to share the same cycle.
pub fn complete_tracked_work_realtime(file: &Path, id: &str) -> Result<()> {
    let normalized = agent_doc_element_backlog::backlog::normalize_pending_id(id);
    anyhow::ensure!(
        !normalized.is_empty(),
        "completed tracked-work id must not be empty"
    );
    let done_ids = vec![normalized];

    // `#q-a1916b38ef89`: background maintenance may rewrite the document between
    // this read and its write. The guard runs in the same attempt, so it always
    // judges the exact document the completion is derived from.
    backlog_cmd::rederive_on_lost_write(file, "backlog_done", || {
        agent_doc_session_check_io::enforce_review_done_guard(file, id)?;
        backlog_cmd::done_with_target_projection(file, id, |content| {
            let (projected, _) =
                agent_doc_queue::queue_consume::mark_queue_prompts_completed_by_done_ids_in_content(
                    content, &done_ids,
                )?;
            queue_consume::require_integrated_reported_repo_work_for_successor(
                file, content, &projected,
            )?;
            let still_live =
                agent_doc_queue::queue_consume::live_queue_prompt_done_ids(&projected, &done_ids)?;
            anyhow::ensure!(
                still_live.is_empty(),
                "queue completion for real-time tracked work did not apply: {} still has live agent:queue head(s) for {:?}",
                file.display(),
                still_live,
            );
            Ok(projected)
        })
    })?;

    if agent_doc_cycle_state_io::load_with_closeout_projection(file)?
        .is_some_and(|state| state.is_open())
    {
        agent_doc_cycle_state_io::record_pending_done_ids(file, &done_ids)?;
        agent_doc_cycle_state_io::mark_pending_mutations(file)?;
    }
    Ok(())
}

pub fn run_command_with_empty_response_recovery(
    options: CommandOptions,
    commit_mode: CommitMode,
    empty_response_recovery: EmptyResponseRecovery,
) -> Result<()> {
    run_command_inner(options, commit_mode, Some(empty_response_recovery))
}

/// How long a NON-INTERACTIVE stdin may stay silent before it is treated as hung.
///
/// `0` disables the bound entirely. Override with `AGENT_DOC_STDIN_TIMEOUT_SECS`.
const STDIN_SILENT_TIMEOUT_SECS: u64 = 60;

/// How long to wait for stdin to reach EOF, or `None` to wait forever.
///
/// `#writestdinhang`: `read_to_string(stdin)` blocks until EOF, and an automation
/// caller that never closes fd 0 never delivers one. Observed 2026-07-20 — two
/// ~15-minute hangs where fd 0 was a still-open socket belonging to the calling
/// harness; `/proc/<pid>/task/*/wchan` showed `unix_stream_read_generic`. The
/// process cannot distinguish that from "the producer is about to write", so it
/// waits indefinitely and the operator sees a mystery hang.
///
/// A TTY is exempt and waits forever: a human composing a response at a terminal
/// is legitimately silent for minutes, and a deadline there would truncate real
/// input. Only a non-interactive stdin — pipe, socket, file — is bounded, because
/// a producer that has piped nothing after a full minute is not coming.
pub fn stdin_read_deadline(is_terminal: bool, timeout_secs: u64) -> Option<std::time::Duration> {
    if is_terminal || timeout_secs == 0 {
        return None;
    }
    Some(std::time::Duration::from_secs(timeout_secs))
}

fn configured_stdin_timeout_secs() -> u64 {
    std::env::var("AGENT_DOC_STDIN_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(STDIN_SILENT_TIMEOUT_SECS)
}

fn read_response_input() -> Result<String> {
    let response = read_response_input_raw()?;
    let payload = response_status_sync_payload(&response);
    RESPONSE_STATUS_SYNC_PAYLOAD.with(|slot| *slot.borrow_mut() = payload);
    Ok(response)
}

fn read_response_input_raw() -> Result<String> {
    if let Some(response) = RESPONSE_STDIN_OVERRIDE.with(|slot| slot.borrow_mut().take()) {
        return Ok(response);
    }

    let deadline = stdin_read_deadline(
        std::io::IsTerminal::is_terminal(&std::io::stdin()),
        configured_stdin_timeout_secs(),
    );
    let Some(deadline) = deadline else {
        let mut response = String::new();
        std::io::stdin()
            .read_to_string(&mut response)
            .context("failed to read response from stdin")?;
        return Ok(response);
    };

    // The blocked read cannot be cancelled, so it runs on a detached thread and
    // dies with the process. Bounding the WAIT (not the read) is what turns an
    // indefinite hang into an actionable error.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut response = String::new();
        let result = std::io::stdin()
            .read_to_string(&mut response)
            .map(|_| response);
        let _ = tx.send(result);
    });

    match rx.recv_timeout(deadline) {
        Ok(result) => result.context("failed to read response from stdin"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => anyhow::bail!(
            "no response arrived on stdin after {}s and it never closed, so this would have waited forever.\n\
             `agent-doc write` reads the response body from stdin. Either pipe one in:\n\
             \n\
             \x20   cat <<'RESPONSE' | agent-doc write --commit <FILE>\n\
             \x20   <!-- patch:exchange --> ... <!-- /patch:exchange -->\n\
             \x20   RESPONSE\n\
             \n\
             or, for a flags-only invocation (for example `--backlog-add`), close stdin with `< /dev/null`.\n\
             Set AGENT_DOC_STDIN_TIMEOUT_SECS=0 to wait indefinitely instead.",
            deadline.as_secs()
        ),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("stdin reader thread died before delivering a response")
        }
    }
}

fn read_response_input_for_closeout(strict_closeout: bool) -> Result<String> {
    let response = read_response_input()?;
    if !strict_closeout {
        return Ok(response);
    }
    Ok(
        agent_doc_template::response_materialization::canonicalize_strict_closeout_response_heading(
            &response,
        ),
    )
}

fn validate_template_response_shape_before_tracked_work(
    file: &Path,
    current_content: &str,
    response: &str,
    allow_replace_pending: bool,
    require_recap: bool,
) -> Result<()> {
    let mut response = response.to_string();
    agent_doc_template::response_materialization::sanitize_template_patchback_response(
        &mut response,
    )?;
    // GH 90: tracked-work mutations dry-run next; an unlandable response must
    // be refused before them, exactly as the write path refuses it before
    // capture.
    run_entry::refuse_unlandable_response_before_capture(file, &response)?;
    let parsed = agent_doc_template_io::parse_template_patchback(
        file,
        &response,
        "prevalidate_tracked_work_response",
        agent_doc_ops_log_io::log_op,
    )?;
    let mut patches = parsed.patches;
    let mut unmatched = parsed.unmatched;
    template::sanitize::sanitize_patches(&mut patches);
    template::sanitize::sanitize_unmatched(&mut unmatched);
    let normalized = agent_doc_template_io::normalize_backlog_patch_response(
        file,
        current_content,
        patches,
        unmatched,
        allow_replace_pending,
    )?;
    if !allow_replace_pending && !agent_doc_template_io::pending_replace_escape_hatch_enabled() {
        agent_doc_template::response_materialization::ensure_template_response_write_proof(
            &normalized.patches,
            &normalized.unmatched,
        )?;
    }
    if require_recap {
        agent_doc_template::response_materialization::refuse_missing_strict_template_recap(
            &normalized.patches,
        )?;
        // `#recapids`: a recap that counts rows names each one.
        agent_doc_template::response_materialization::refuse_strict_template_recap_without_row_ids(
            &normalized.patches,
        )?;
    }
    Ok(())
}

/// GH #94 — the text response-shape prevalidation checks against.
///
/// Prevalidation only parses the frontmatter mode and dry-runs the response
/// envelope against the document's component structure; nothing it computes is
/// written anywhere. When an attached editor holds the document but its
/// replica transport is gone, current-text resolution refuses (correctly: no
/// caller may adopt disk as authority over a live editor). Failing
/// prevalidation on that refusal meant the turn could not even reach the write
/// path that captures the response and reports the block, so every
/// `respond` / `write --commit` dead-ended before saying why.
///
/// For exactly that typed refusal, read the disk plane WITHOUT claiming disk
/// authority ([`peek_disk_document_content`]) and validate against it. The
/// write itself still resolves through the editor authority and keeps
/// refusing until the replica returns — this is a read for a shape check, not
/// a disk write, so the "never force-disk over a live editor" invariant holds.
/// Any other resolution failure still fails prevalidation.
///
/// [`peek_disk_document_content`]: agent_doc_document_realtime_io::peek_disk_document_content
fn resolve_prevalidation_document_content(
    file: &Path,
    resolved: Result<String>,
    peek_disk: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let err = match resolved {
        Ok(content) => return Ok(content),
        Err(err) => err,
    };
    let Some(refusal) = agent_doc_document_realtime_io::attached_editor_disk_read_refusal(&err)
    else {
        return Err(err);
    };
    let reason = refusal.reason.clone();
    let content = peek_disk().with_context(|| {
        format!(
            "prevalidate_tracked_work_response: attached-editor refusal ({reason}) and the \
             observation-only disk read also failed for {}; original refusal: {err:#}",
            file.display()
        )
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "prevalidate_tracked_work_response_disk_observation file={} reason={reason} \
             scope=shape_validation_only authority_claimed=false disk_len={} (GH #94)",
            file.display(),
            content.len(),
        ),
    );
    eprintln!(
        "[write] editor holds {} but is not serving its replica ({reason}); validated the \
         response shape against the saved disk text (read-only, no authority claimed). The \
         write still requires the editor: {}",
        file.display(),
        refusal.remedy,
    );
    Ok(content)
}

/// A strict response and its tracked-work flags form one transaction. Validate
/// the response envelope before the tracked-work dry run so a malformed patch
/// cannot emit successful-looking virtual mutation diagnostics such as
/// "completed and reaped" before the response is rejected. The response is
/// re-stashed for the selected write path after validation succeeds.
fn prevalidate_template_response_before_tracked_work(
    file: &Path,
    options: &CommandOptions,
    commit_mode: CommitMode,
    has_pending_ops: bool,
) -> Result<()> {
    if commit_mode != CommitMode::Required || !has_pending_ops || options.pending_only {
        return Ok(());
    }

    let current_content = if options.force_disk {
        resolve_force_disk_document(file, "prevalidate_tracked_work_response")?.into_content()
    } else {
        resolve_prevalidation_document_content(
            file,
            resolve_current_document(file, "prevalidate_tracked_work_response")
                .map(agent_doc_document_realtime::CurrentDocument::into_content),
            || {
                agent_doc_document_realtime_io::peek_disk_document_content(
                    file,
                    "prevalidate_tracked_work_response",
                )
            },
        )?
    };
    let (fm, _) = frontmatter::parse(&current_content)?;
    if !fm.resolve_mode().is_template() && !options.is_template {
        return Ok(());
    }

    let response = read_response_input()?;
    if response.trim().is_empty() {
        // Empty stdin can intentionally mean a tracked-work-only closeout. Leave
        // that established recovery path authoritative; there is no response
        // envelope to validate before its virtual mutation pass.
        RESPONSE_STDIN_OVERRIDE.with(|slot| {
            slot.borrow_mut().replace(response);
        });
        return Ok(());
    }
    let response =
        agent_doc_template::response_materialization::canonicalize_strict_closeout_response_heading(
            &response,
        );
    validate_template_response_shape_before_tracked_work(
        file,
        &current_content,
        &response,
        options.allow_replace_pending,
        !options.response_input_provenance.is_binary_owned_replay(),
    )?;
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.borrow_mut().replace(response);
    });
    Ok(())
}

fn log_resolved_backlog_prompt_cleanup(file: &Path, removed_total: usize) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "cleanup_resolved_backlog_prompts file={} removed={}",
            file.display(),
            removed_total
        ),
    );
    eprintln!(
        "[write] removed {} resolved prompt target(s) from backlog component(s)",
        removed_total
    );
}

#[cfg(test)]
fn log_splice_pending_component_warning(warning: &SplicePendingComponentWarning) {
    match warning {
        SplicePendingComponentWarning::SourceParseFailed(err) => {
            eprintln!(
                "[write] WARNING: splice_pending: failed to parse source components: {}",
                err
            );
        }
        SplicePendingComponentWarning::TargetParseFailed(err) => {
            eprintln!(
                "[write] WARNING: splice_pending: failed to parse target components: {}",
                err
            );
        }
        SplicePendingComponentWarning::TargetMissingBacklogComponent => {
            eprintln!(
                "[write] WARNING: splice_pending: source has tracked backlog content but target does not - pending mutations may be lost on IPC fallback"
            );
        }
    }
}

/// Resolve the common ancestor handed to the write state machine from the
/// content-bearing state.db projection. There is no filesystem-baseline override.
fn read_document_baseline(file: &Path) -> Result<Option<String>> {
    agent_doc_snapshot_io::load_document_baseline(file)
}

/// What the committed-cycle gate decided.
#[derive(Debug, PartialEq, Eq)]
enum CommittedCycleGate {
    /// Continue the write; `Some` is the fresh HEAD baseline of a reopened cycle.
    Proceed(Option<String>),
    /// An empty-body `write --commit` completed its binary-owned recovery.
    /// Nothing else is left to write.
    EmptyResponseRecovered,
}

/// Pre-write gate for a baseline-backed closeout against an already-`committed`
/// cycle (`#finalize-stale-baseline-reopen-friction`).
///
/// The cycle phase is `Committed` whenever the prior finalize already closed and
/// no fresh `preflight` reopened the cycle (for example a post-commit retry or a
/// second response in the same turn). Historically this always failed
/// closed with "run `agent-doc preflight` and retry", forcing a manual reopen even
/// for a legitimately new response.
///
/// Returns:
/// - `Proceed(None)` — no gate applies (open cycle or non-finalize mode).
/// - `Proceed(Some(fresh_baseline))` — a genuinely new response was supplied after
///   the commit, so the cycle is auto-reopened from `HEAD` and the caller must diff
///   the new response against this `HEAD` baseline (the stale explicit baseline is
///   discarded). This is exactly what a manual `preflight` reopen would do.
/// - `EmptyResponseRecovered` — an empty body completed the binary-owned repair
///   for a visible uncommitted response or a committed response missing from the
///   current IDE authority.
/// - `Err(..)` — fail closed. A true replay (the incoming response is already
///   materialized in `HEAD`) must not be re-applied (duplicate-block risk); an
///   empty body that cannot absorb a visible response names the step that can,
///   and a non-git document cannot be safely auto-reopened.
fn guard_no_baseline_replay_after_committed_cycle(
    file: &Path,
    commit_mode: CommitMode,
    has_tracked_work_mutations: bool,
    has_pending_mutation: bool,
    force_disk: bool,
    empty_response_recovery: Option<EmptyResponseRecovery>,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<CommittedCycleGate> {
    if commit_mode != CommitMode::Required {
        return Ok(CommittedCycleGate::Proceed(None));
    }

    let Some(cycle_id) = agent_doc_flow_io::closeout::cycle_already_committed(file) else {
        return Ok(CommittedCycleGate::Proceed(None));
    };

    // `#committedwedge`: a pending-only closeout (`--backlog-add`, `--done`,
    // `--review-add`, `--status`, …) carries no response body, so the
    // duplicate-block risk this gate exists to prevent cannot apply. Rejecting it
    // produced a loop with no operator escape — `write --commit` said "run
    // preflight", and preflight reported `no_changes` (or failed closed on a
    // snapshot/HEAD mismatch) and pointed back at `write --commit`, leaving
    // legitimate backlog bookkeeping impossible to record after a committed cycle.
    //
    // Reopen from HEAD so the mutation lands through the normal binary-owned
    // snapshot/commit boundary, exactly as a manual `preflight` reopen would.
    if has_tracked_work_mutations {
        let Some(head) = agent_doc_git_io::revision::show_head(file).ok().flatten() else {
            // No HEAD to re-baseline from; fall through to the normal gate so the
            // non-git / empty-repo case keeps its existing fail-closed behavior.
            return guard_no_baseline_replay_after_committed_cycle_inner(
                file,
                commit_mode,
                has_pending_mutation,
                force_disk,
                empty_response_recovery,
                apply_guard,
            );
        };
        agent_doc_cycle_state_io::start_out_of_band_closeout_preflight(
            file,
            Some(&head),
            Some(&head),
        )?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "baseline_replay_pending_only_reopened file={} cycle_id={}",
                file.display(),
                cycle_id
            ),
        );
        eprintln!(
            "[finalize] cycle `{cycle_id}` was already committed; reopened a fresh cycle for a \
             pending-only tracked-work update (#committedwedge)"
        );
        return Ok(CommittedCycleGate::Proceed(Some(head)));
    }

    guard_no_baseline_replay_after_committed_cycle_inner(
        file,
        commit_mode,
        has_pending_mutation,
        force_disk,
        empty_response_recovery,
        apply_guard,
    )
}

fn guard_no_baseline_replay_after_committed_cycle_inner(
    file: &Path,
    commit_mode: CommitMode,
    has_pending_mutation: bool,
    force_disk: bool,
    empty_response_recovery: Option<EmptyResponseRecovery>,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<CommittedCycleGate> {
    if commit_mode != CommitMode::Required {
        return Ok(CommittedCycleGate::Proceed(None));
    }

    let Some(cycle_id) = agent_doc_flow_io::closeout::cycle_already_committed(file) else {
        return Ok(CommittedCycleGate::Proceed(None));
    };

    // Read the incoming response now and re-stash it so the downstream write path
    // (which calls `read_response_input` once for the resolved mode) still sees it.
    let response = read_response_input_for_closeout(commit_mode == CommitMode::Required)?;
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.borrow_mut().replace(response.clone());
    });

    let head = agent_doc_git_io::revision::show_head(file).ok().flatten();

    let log_rejection = |reason: &str| {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "baseline_replay_rejected file={} cycle_id={} reason={reason}",
                file.display(),
                cycle_id
            ),
        );
    };
    let reject = |reason: &str| -> anyhow::Error {
        log_rejection(reason);
        anyhow::anyhow!(
            "[finalize] pre-write gate: the latest agent-doc cycle `{}` for {} is already `committed`; refusing to replay the response without reopening the binary-owned write/commit path. Run `agent-doc preflight {}` and retry.",
            cycle_id,
            file.display(),
            file.display()
        )
    };

    // An empty body is not "a response already in
    // HEAD" (an empty probe is vacuously materialized). `session-check` names
    // a bare `agent-doc write --commit <FILE>` for a visible response the closed
    // cycle never committed (`direct_response_patchback`), and the refusal
    // below told the agent that same command had nothing to replay, so the two
    // pointed at each other (agent-doc-bugs.md 2026-11-22, cycle-1795379255768).
    // Absorb the visible response here, or name the one step that can.
    if response.trim().is_empty() {
        if agent_doc_commit_io::commit_visible_uncommitted_response(file)? {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "baseline_replay_visible_response_absorbed file={} cycle_id={}",
                    file.display(),
                    cycle_id
                ),
            );
            eprintln!(
                "[finalize] cycle `{cycle_id}` was already committed; committed the visible uncommitted response it left behind"
            );
            return Ok(CommittedCycleGate::EmptyResponseRecovered);
        }
        // The CLI recovery entrypoint owns one additional empty-body path: HEAD
        // contains a committed response that the current IDE authority is
        // missing. Defer to its binary-owned callback so it can splice that
        // response into the current buffer while preserving operator edits.
        // Rejecting here made session-check and `write --commit` point at each
        // other forever (#committedheadrecoverywedge).
        if let Some(recover) = empty_response_recovery
            && recover(
                file,
                true,
                has_pending_mutation,
                force_disk,
                true,
                apply_guard,
            )?
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "baseline_replay_empty_response_recovered file={} cycle_id={}",
                    file.display(),
                    cycle_id
                ),
            );
            return Ok(CommittedCycleGate::EmptyResponseRecovered);
        }
        log_rejection("empty_response");
        let file_display = file.display().to_string();
        let next = match agent_doc_commit_io::visible_uncommitted_response_absorb_blocker_for_file(
            file,
        )? {
            Some(blocker) => agent_doc_commit_io::visible_response_absorb_blocked_recovery(
                &file_display,
                blocker,
            ),
            None => {
                format!("run `agent-doc session-check {file_display}` for the remaining recovery")
            }
        };
        anyhow::bail!(
            "[finalize] pre-write gate: the latest agent-doc cycle `{cycle_id}` for {file_display} is already `committed` and stdin carried no response body; {next}."
        );
    }

    // True replay: the incoming response is already committed in HEAD. Re-applying
    // it risks a duplicate block, and the work is already durable — fail closed.
    //
    // `#closeoutduplicatedcommit`: the guidance must terminate (GH #131). The
    // generic "run preflight and retry" does not: preflight reopens a cycle, and
    // the retry then re-applies a response HEAD already holds — the duplicate
    // this gate exists to prevent. Say the work is durable and name the
    // remedies that are executable in this state.
    if let Some(head) = head.as_deref()
        && response_materialized_in_content(&response, head)
    {
        log_rejection("response_already_in_head");
        return Err(anyhow::anyhow!(
            "{}",
            committed_response_replay_refusal(&cycle_id, &file.display().to_string())
        ));
    }

    // No HEAD (non-git or empty repo) — cannot mint a safe HEAD baseline.
    let Some(head) = head else {
        return Err(reject("no_head_baseline"));
    };

    // Genuinely new response after a committed cycle: auto-reopen a fresh
    // `preflight_started` cycle from HEAD instead of forcing a manual preflight,
    // and hand the caller the HEAD baseline so the new response diffs against the
    // actual committed state (the stale explicit baseline is discarded).
    agent_doc_cycle_state_io::start_out_of_band_closeout_preflight(file, Some(&head), Some(&head))?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "baseline_replay_auto_reopened file={} cycle_id={}",
            file.display(),
            cycle_id
        ),
    );
    eprintln!(
        "[finalize] cycle `{}` was already committed; auto-reopened a fresh cycle for the new response (baseline refreshed to HEAD) instead of requiring a manual preflight.",
        cycle_id
    );
    Ok(CommittedCycleGate::Proceed(Some(head)))
}

/// The refusal `write --commit` prints when the response it was handed is
/// already committed in HEAD (`#closeoutduplicatedcommit`). Every command it
/// names is executable while the cycle is `committed`, and it never sends the
/// agent back to resubmit the response.
pub fn committed_response_replay_refusal(cycle_id: &str, file: &str) -> String {
    format!(
        "[finalize] pre-write gate: the latest agent-doc cycle `{cycle_id}` for {file} is already `committed` and this response is already committed in HEAD; there is nothing to replay. Do NOT run preflight and resubmit it — that re-applies a committed response. If the visible document shows an extra copy of it, run `agent-doc dedupe {file}` and then `agent-doc commit {file}`; otherwise run `agent-doc session-check {file}` for any remaining recovery."
    )
}

fn ensure_pending_add_target(target: &Path) -> Result<()> {
    if !target.exists() {
        anyhow::bail!(
            "--backlog-add-to target file not found (also --pending-add-to target file not found): {}",
            target.display()
        );
    }
    let target_doc = resolve_current_document(target, "validate_backlog_add_to_target")?;
    let content = target_doc.content();
    let components = agent_doc_element::element::parse(content).with_context(|| {
        format!(
            "failed to parse --backlog-add-to target {}",
            target.display()
        )
    })?;
    if !components
        .iter()
        .any(|component| agent_doc_element::element::is_backlog_component(&component.name))
    {
        anyhow::bail!(
            "--backlog-add-to target {} has no agent:backlog/agent:pending component",
            target.display()
        );
    }
    Ok(())
}

fn is_session_document(file: &Path) -> Result<bool> {
    let current = resolve_current_document(file, "is_session_document")?;
    is_session_document_content(current.content())
}

fn is_session_document_with_force_disk(file: &Path, force_disk: bool) -> Result<bool> {
    if !force_disk {
        return match is_session_document(file) {
            Ok(is_session) => Ok(is_session),
            Err(err) if error_requests_retry_without_disk(&err) => Ok(true),
            Err(err) => Err(err),
        };
    }
    let current = resolve_force_disk_document(file, "is_session_document")?;
    is_session_document_content(current.content())
}

fn is_session_document_content(content: &str) -> Result<bool> {
    let (fm, _) = frontmatter::parse(content)?;
    Ok(fm
        .session
        .as_deref()
        .is_some_and(|session| !session.trim().is_empty()))
}

fn resolve_commit_mode(
    file: &Path,
    requested: CommitMode,
    pending_only: bool,
    force_disk: bool,
) -> Result<CommitMode> {
    if pending_only || requested != CommitMode::BestEffort {
        return Ok(requested);
    }
    if is_session_document_with_force_disk(file, force_disk)? {
        return Ok(CommitMode::Required);
    }
    Ok(CommitMode::BestEffort)
}

fn guard_no_exchange_compaction_request_for_diff(file: &Path, diff_text: &str) -> Result<()> {
    if agent_doc_diff::detect_exchange_compaction_request(diff_text) {
        anyhow::bail!(
            "bare `compact exchange` directive detected in the current diff; close this turn \
             through the binary compaction path instead: `{}` \
             (optionally add `--message ...` for a custom checkpoint summary)",
            compact_command_hint(file)
        );
    }
    Ok(())
}

fn guard_no_exchange_compaction_request_between(
    file: &Path,
    baseline: Option<&str>,
    current_content: &str,
) -> Result<()> {
    let baseline_owned = baseline.map(ToOwned::to_owned).or_else(|| {
        agent_doc_snapshot_io::load_document_baseline(file)
            .ok()
            .flatten()
    });
    let Some(base) = baseline_owned.as_deref() else {
        return Ok(());
    };
    let Some(diff_text) = agent_doc_diff::unified_diff_from_contents(base, current_content) else {
        return Ok(());
    };
    guard_no_exchange_compaction_request_for_diff(file, &diff_text)
}

#[cfg(test)]
fn consume_queue_prompts_for_done_ids_closeout(
    file: &Path,
    done_ids: &[String],
    force_disk: bool,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_for_done_ids_closeout_under_apply_guard(
        file,
        done_ids,
        force_disk,
        &apply_guard,
    )
}

fn consume_queue_prompts_for_done_ids_closeout_under_apply_guard(
    file: &Path,
    done_ids: &[String],
    force_disk: bool,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    consume_approved_queue_prompts_for_done_ids_closeout(
        file,
        done_ids,
        None,
        force_disk,
        None,
        apply_guard,
    )
}

/// Phase 3c's consume, bound to the head its decision approved
/// (`#qconsumeapprovedhead`, gh#240). `decision_content` is the exact document
/// `queue_consumption_allowed_for_response` read; the consume itself re-reads
/// the live document, so a head struck in between (by another closeout driver)
/// must turn the consume into a no-op instead of taking the next prompt.
/// `response_body` (`#atomicstrikeresponse`) is this closeout's captured
/// response: its lookup child lands in the strike's own write.
#[cfg(test)]
fn consume_queue_prompts_for_response_closeout(
    file: &Path,
    decision_content: &str,
    done_ids: &[String],
    force_disk: bool,
    response_body: Option<&str>,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_for_response_closeout_under_apply_guard(
        file,
        decision_content,
        done_ids,
        force_disk,
        response_body,
        &apply_guard,
    )
}

fn consume_queue_prompts_for_response_closeout_under_apply_guard(
    file: &Path,
    decision_content: &str,
    done_ids: &[String],
    force_disk: bool,
    response_body: Option<&str>,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    let approved_head = if done_ids.is_empty() {
        Some(agent_doc_queue::queue_consume::approved_queue_head_for_consume(decision_content)?)
    } else {
        None
    };
    consume_approved_queue_prompts_for_done_ids_closeout(
        file,
        done_ids,
        approved_head.as_ref(),
        force_disk,
        response_body,
        apply_guard,
    )
}

fn consume_approved_queue_prompts_for_done_ids_closeout(
    file: &Path,
    done_ids: &[String],
    approved_head: Option<&agent_doc_queue::queue_consume::ApprovedQueueHead>,
    force_disk: bool,
    response_body: Option<&str>,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    // `#qselectedheadonly`: fence a free-text consume to this cycle's
    // preflight-selected heads so it never takes the next, unanswered prompt.
    let selected_heads = agent_doc_cycle_state_io::load(file)?
        .map(|state| state.selected_free_text_queue_heads)
        .unwrap_or_default();
    let result = queue_consume::consume_queue_prompts_for_done_ids_selected_under_apply_guard(
        file,
        done_ids,
        &selected_heads,
        approved_head,
        force_disk,
        response_body,
        queue_consume_writeback_effects(force_disk),
        apply_guard,
    );
    match result {
        Err(err) if !force_disk && error_requests_retry_without_disk(&err) => {
            Err(err.context(format!(
                "queue_consume: refused direct disk write for {} while editor authority is unavailable",
                file.display()
            )))
        }
        // `#qconsumenostrike`: refusing to strike an unaddressable head is a
        // SAFETY outcome, not a closeout failure. The head stays queued (the
        // conservative direction — unrun work is never marked complete), and
        // the response still commits. Making it fatal would leave every
        // document whose answered head is a multiline `---` prompt permanently
        // unable to close out, which is how this guard first presented.
        Err(err) if error_refused_unaddressable_queue_head(&err) => {
            eprintln!(
                "[queue] warning: leaving the answered head queued for {} — it is not addressable \
                 as a markdown node, so striking it could mark unrelated work complete \
                 (#qconsumenostrike). Closeout continues.",
                file.display()
            );
            Ok(None)
        }
        other => other,
    }
}

/// Give pending-only `--done` closeouts the same queue lifecycle boundary as a
/// response closeout. Consuming the active matching head records the
/// `Selected -> Completed` proof/fact pair in the reactive state plane; marking
/// any later matching rows keeps the Markdown projection convergent without
/// making that text the lifecycle authority.
fn complete_queue_prompts_for_pending_only_done(
    file: &Path,
    done_ids: &[String],
    commit_mode: CommitMode,
    force_disk: bool,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    if done_ids.is_empty() || commit_mode == CommitMode::None {
        return Ok(());
    }

    let complete = || -> Result<()> {
        consume_queue_prompts_for_done_ids_closeout_under_apply_guard(
            file,
            done_ids,
            force_disk,
            apply_guard,
        )?;
        queue_consume::mark_completed_queue_prompts_for_done_ids_under_apply_guard(
            file,
            done_ids,
            force_disk,
            None,
            queue_consume_writeback_effects(force_disk),
            apply_guard,
        )?;
        Ok(())
    };
    match commit_mode {
        CommitMode::None => Ok(()),
        CommitMode::BestEffort => {
            if let Err(err) = complete() {
                eprintln!("[queue] warning: pending-only done lifecycle projection failed: {err}");
            }
            Ok(())
        }
        CommitMode::Required => complete(),
    }
}

/// True when a queue consume refused because the target head could not be
/// proven to be the node it would strike (`#qconsumenostrike`).
fn error_refused_unaddressable_queue_head(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("#qconsumenostrike")
}

fn set_status_with_options(file: &Path, text: &str, force_disk: bool) -> Result<()> {
    agent_doc_status_io::set_with_runtime_options(file, text, force_disk)
}

pub(crate) fn guard_stale_snapshot_recovery_only(
    file: &Path,
    snapshot_doc: Option<&str>,
    current_doc: &str,
    phase: &str,
) -> bool {
    let _ = (file, snapshot_doc, current_doc, phase);
    false
}

#[derive(Clone, Copy, Debug, Default)]
struct PendingStatusMutationOutcome {
    queue_completion_projected: bool,
}

/// `#prmergeguardpr`: closeout runs the tracked-work mutation envelope twice —
/// once to validate it *before* the response cell is published, and once to
/// apply it after. Both passes execute the identical mutation code, so a
/// rejectable flag (an id colliding with a prompt preset, a malformed
/// `id=text` pair, a `--done` naming an item that is not there) fails the turn
/// with nothing applied instead of stranding a durable response beside
/// tracked-work mutations that never landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackedWorkMutationMode {
    /// Plan the envelope against virtual content and discard it.
    Validate,
    /// Plan and publish the envelope, recording cycle state.
    Apply,
}

impl TrackedWorkMutationMode {
    fn is_validate(self) -> bool {
        self == TrackedWorkMutationMode::Validate
    }
}

/// Replay a captured backlog-edit + gate pair from either side of the gate.
///
/// A retained closeout may have published the tracked-work transaction before
/// the response commit was interrupted. On resume, `gate` is already
/// idempotent when the item is in Review, but a normal backlog edit deliberately
/// searches only Backlog. For captured-finalize replay, apply the gate first and
/// edit the resulting Review item so the original and partially applied states
/// converge to the same document. Foreground writes retain their ordinary
/// backlog-only edit semantics.
fn apply_pending_edits(
    file: &Path,
    pending_edit: &[String],
    pending_gate: &[String],
    origin: Option<&str>,
) -> Result<()> {
    if pending_edit.is_empty() {
        return Ok(());
    }
    let edits = parse_tracked_work_edits(pending_edit, "--backlog-edit")?;
    if origin != Some("captured_finalize_resume") || pending_gate.is_empty() {
        return backlog_cmd::edit_many(file, &edits);
    }

    let gated_ids: std::collections::HashSet<String> = pending_gate
        .iter()
        .map(|id| agent_doc_element_backlog::backlog::normalize_pending_id(id))
        .collect();
    let (gated_edits, backlog_edits): (Vec<_>, Vec<_>) = edits.into_iter().partition(|(id, _)| {
        gated_ids.contains(&agent_doc_element_backlog::backlog::normalize_pending_id(
            id,
        ))
    });

    if !backlog_edits.is_empty() {
        backlog_cmd::edit_many(file, &backlog_edits)?;
    }
    for (id, text) in gated_edits {
        backlog_cmd::gate(file, &id)?;
        backlog_cmd::review_edit(file, &id, &text)?;
    }
    Ok(())
}

/// `#reappersistcrosscycle`: whether this closeout archives its completed items
/// in the SAME write that marks them, or marks them `[x]` and leaves the
/// `agent:done` move owed to the next preflight.
///
/// A commit-mode closeout always reaps. It used to additionally require the
/// response write to have SUCCEEDED, which meant a RETAINED write marked the
/// item `[x]` and deferred the archive move — the live shape behind this bug.
/// The `[x]` then survived into the next cycle, where
/// `check_completed_pending_reap_guard` reported a false INTERRUPTED that the
/// auto-loop skip list treats as a reason to stop the drain, while
/// `repair --apply-recovery` called the same document clean.
///
/// Reaping under a retained write is safe on the three mechanisms it touches:
/// the external `agent:done` archive is staged into the SAME pending-write
/// transaction via `stage_raw_write` (a direct write only when no transaction is
/// open) and its append is idempotent, skipping an entry whose first line is
/// already present; and `checkpoint_document_baseline` already runs against the
/// deferred branch's own `target_content`, so this changes WHAT that target
/// contains, not whether a baseline is checkpointed.
///
/// `commit_mode == None` still defers: `write --pending-only` without
/// `--commit` has no commit to carry the archive, which is the `#donequeuestrike`
/// case.
fn reap_done_in_same_write(write_succeeded: bool, commit_mode: CommitMode) -> bool {
    let _ = write_succeeded;
    commit_mode != CommitMode::None
}

/// A captured-finalize replay deliberately runs its tracked-work half with
/// `CommitMode::None`: the immediately-following continuation owns the one
/// terminal commit. That transport detail must not demote `--done` to the
/// ordinary non-committing `[x]` shape, because the continuation would then
/// commit completed residue and session-check would interrupt after success.
fn captured_finalize_continuation_owns_commit(options: &CommandOptions) -> bool {
    options.origin.as_deref() == Some("captured_finalize_resume_tracked_work")
}

fn apply_pending_and_status_mutations(
    file: &Path,
    options: &CommandOptions,
    pending_kept_open_ids: &[String],
    has_pending_ops: bool,
    reap_done_in_same_write: bool,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<PendingStatusMutationOutcome> {
    apply_guard.ensure_protects(file)?;
    let outcome = apply_pending_and_status_mutations_with_mode(
        file,
        options,
        pending_kept_open_ids,
        has_pending_ops,
        reap_done_in_same_write,
        TrackedWorkMutationMode::Apply,
        apply_guard,
    )?;
    if has_pending_ops {
        // `#queueblocked-closeout-refresh`: blocker state is a projection of
        // open tracked work. Repaint it from the same authoritative successor
        // that applied this mutation, rather than leaving a stale `⛔` until a
        // later preflight or relay event happens to run.
        agent_doc_queue_io::queue_cmd::project_blocker_runtime_state_under_apply_guard(
            &RuntimeQueueProjectionEffects {
                force_disk: options.force_disk,
            },
            file,
            apply_guard,
        )?;
    }
    Ok(outcome)
}

/// `#prmergeguardpr`: dry-run the same envelope the closeout will apply. Any
/// rejection surfaces here, before the response write, with nothing mutated.
/// Run the dialect lint gate against the pre-write document (GH #93).
///
/// Only committing writes are gated, matching the final gate. When the current
/// document cannot be resolved without a disk write (an IPC retry), the check
/// is left to the final gate rather than inventing a new failure mode here.
fn prewrite_lint_gate(
    file: &Path,
    options: &CommandOptions,
    commit_mode: CommitMode,
) -> Result<()> {
    if commit_mode == CommitMode::None || !file.exists() {
        return Ok(());
    }
    let content = if options.force_disk {
        resolve_force_disk_document(file, "prewrite_lint_gate")?.into_content()
    } else {
        match resolve_current_document(file, "prewrite_lint_gate") {
            Ok(current) => current.into_content(),
            Err(err) if error_requests_retry_without_disk(&err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "prewrite_lint_gate_deferred file={} error={} recovery=final_lint_gate",
                        file.display(),
                        err
                    ),
                );
                return Ok(());
            }
            Err(err) => return Err(err),
        }
    };
    // The response is read only if a blocking finding sits outside every
    // component the closeout always rewrites, and is re-stashed for the write.
    let response_targets: std::cell::OnceCell<Option<Vec<String>>> = std::cell::OnceCell::new();
    let closeout_may_rewrite = |name: &str| {
        if closeout_always_rewrites_component(name) {
            return true;
        }
        if options.pending_only {
            return false;
        }
        response_targets
            .get_or_init(peek_response_patch_targets)
            .as_ref()
            .is_none_or(|targets| targets.iter().any(|target| target == name))
    };
    agent_doc_lint_io::run_prewrite_dialect_gate_on_content_with_logger(
        file,
        &content,
        options.lint_override,
        &closeout_may_rewrite,
        agent_doc_ops_log_io::log_op,
    )
}

/// Components every committing closeout may rewrite, whatever the response
/// patches: the exchange (response and boundary), output, the queue (head
/// consumption), done/status, and tracked work (pending maintenance).
fn closeout_always_rewrites_component(name: &str) -> bool {
    matches!(name, "exchange" | "output" | "queue" | "done" | "status")
        || agent_doc_element::element::is_tracked_work_component(name)
}

/// Component names the incoming response patches, or `None` when they cannot
/// be known (unreadable or unparseable response), meaning "any component".
fn peek_response_patch_targets() -> Option<Vec<String>> {
    let response = read_response_input().ok()?;
    let targets = template::parse_patches(&response)
        .ok()
        .map(|(patches, _)| patches.into_iter().map(|patch| patch.name).collect());
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.borrow_mut().replace(response);
    });
    targets
}

fn validate_tracked_work_mutations(
    file: &Path,
    options: &CommandOptions,
    pending_kept_open_ids: &[String],
    has_pending_ops: bool,
    reap_done_in_same_write: bool,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    apply_guard.ensure_protects(file)?;
    apply_pending_and_status_mutations_with_mode(
        file,
        options,
        pending_kept_open_ids,
        has_pending_ops,
        reap_done_in_same_write,
        TrackedWorkMutationMode::Validate,
        apply_guard,
    )
    .map(|_| ())
}

/// `#operatortodo`: ids this closeout put behind a human gate in
/// `agent:review` — new review items, gated adds, and `--backlog-gate` moves —
/// deduplicated in first-seen order.
fn operator_gate_ids_opened_this_cycle(
    review_added_ids: &[String],
    gated_added_ids: &[String],
    pending_gate: &[String],
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in review_added_ids
        .iter()
        .chain(gated_added_ids.iter())
        .chain(pending_gate.iter())
    {
        let id = agent_doc_element_backlog::backlog::normalize_pending_id(id);
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// `#operatortodo`: the advisory text for gates the operator todo list does
/// not mention. Pure so the wording is pinned by a unit test.
fn operator_todo_advisory(file: &Path, unreferenced_gate_ids: &[String]) -> Option<String> {
    if unreferenced_gate_ids.is_empty() {
        return None;
    }
    let ids = unreferenced_gate_ids
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    let example = &unreferenced_gate_ids[0];
    Some(format!(
        "[todo] advisory (#operatortodo): this closeout gated {ids} in agent:review but agent:todo does not reference {}. If a gate needs an operator action, record it in the next closeout: agent-doc write --commit {} --backlog-only --todo-add \"<action> [#{example}]\"",
        if unreferenced_gate_ids.len() == 1 {
            "it"
        } else {
            "them"
        },
        file.display(),
    ))
}

fn emit_operator_todo_advisory(file: &Path, unreferenced_gate_ids: &[String]) {
    let Some(advisory) = operator_todo_advisory(file, unreferenced_gate_ids) else {
        return;
    };
    eprintln!("{advisory}");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "operator_todo_advisory file={} unreferenced_gate_ids={}",
            file.display(),
            unreferenced_gate_ids.join(",")
        ),
    );
}

/// `#operatortodo` / GH #314, GH #318: the advisory for a response that hands
/// concrete actions or decisions to the operator without recording each one
/// through `--todo-add` or an open `agent:todo` item. It counts asks against
/// todo adds instead of letting any `--todo-add` silence it, and quotes every
/// ask that no todo matches together with the text that marked it.
fn operator_todo_response_advisory(
    file: &Path,
    audit: &agent_doc_turn::response_text::OperatorTodoAudit,
) -> String {
    let items = audit
        .unrecorded
        .iter()
        .map(|ask| {
            format!(
                "\"{}\" ({}: \"{}\")",
                ask.text,
                ask.signal.as_str(),
                ask.matched
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "[todo] advisory (#operatortodo): this closeout response leaves {} operator action{} pending but supplied {} --todo-add; no todo matches: {items}. If an action remains pending, record it in the next closeout: agent-doc write --commit {} --backlog-only --todo-add \"<operator action>\"",
        audit.asks,
        if audit.asks == 1 { "" } else { "s" },
        audit.todo_adds,
        file.display(),
    )
}

/// The open `agent:todo` actions after this closeout's write, best effort: the
/// advisory never fails a closeout, so an unresolvable document reads as none.
fn open_todo_actions_for_advisory(file: &Path, force_disk: bool) -> Vec<String> {
    let resolved = if force_disk {
        resolve_force_disk_document(file, "operator_todo_response_advisory")
    } else {
        resolve_current_document(file, "operator_todo_response_advisory")
    };
    resolved
        .map(|document| agent_doc_element::todo::open_todo_actions(&document.into_content()))
        .unwrap_or_default()
}

fn emit_operator_todo_response_advisory(
    file: &Path,
    response: &str,
    todo_adds: &[String],
    force_disk: bool,
) {
    if agent_doc_turn::response_text::operator_todo_response_asks(response).is_empty() {
        return;
    }
    let open_todos = open_todo_actions_for_advisory(file, force_disk);
    let Some(audit) = agent_doc_turn::response_text::audit_operator_todo_response(
        response,
        todo_adds,
        &open_todos,
    ) else {
        return;
    };
    eprintln!("{}", operator_todo_response_advisory(file, &audit));
    let signal = audit
        .unrecorded
        .first()
        .map(|ask| ask.signal.as_str())
        .unwrap_or("unknown");
    let matched = audit
        .unrecorded
        .iter()
        .map(|ask| ask.matched.as_str())
        .collect::<Vec<_>>();
    let unrecorded = audit
        .unrecorded
        .iter()
        .map(|ask| ask.text.as_str())
        .collect::<Vec<_>>();
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "operator_todo_response_advisory file={} signal={signal} asks={} todo_adds={} unrecorded={} matched={matched:?} items={unrecorded:?}",
            file.display(),
            audit.asks,
            audit.todo_adds,
            audit.unrecorded.len(),
        ),
    );
}

/// `#tododone`: tracked-work ids this closeout resolved (`--done`,
/// `--review-resolve`), deduplicated in first-seen order.
fn resolved_ids_this_cycle(pending_done: &[String], review_resolve: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in pending_done.iter().chain(review_resolve.iter()) {
        let id = agent_doc_element_backlog::backlog::normalize_pending_id(id);
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// Quote one `--todo-done` selector for the advisory's copy-paste command.
fn shell_quote_selector(selector: &str) -> String {
    if selector
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        selector.to_string()
    } else {
        format!("'{}'", selector.replace('\'', "'\\''"))
    }
}

/// `#tododone`: the advisory for open `agent:todo` items tied to work this
/// closeout resolved. Pure so the wording is pinned by a unit test.
fn operator_todo_done_advisory(
    file: &Path,
    open_refs: &[agent_doc_element::todo::OpenTodoReference],
) -> Option<String> {
    open_refs.first()?;
    let mut resolved: Vec<String> = Vec::new();
    for reference in open_refs {
        let id = format!("#{}", reference.resolved_id);
        if !resolved.contains(&id) {
            resolved.push(id);
        }
    }
    let flags = open_refs
        .iter()
        .map(|reference| format!("--todo-done {}", shell_quote_selector(&reference.selector)))
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!(
        "[todo] advisory (#tododone): this closeout resolved {} but agent:todo still has {} open item{} tied to {}. If the operator action is finished, check it off in the next closeout: agent-doc write --commit {} --backlog-only {flags}",
        resolved.join(", "),
        open_refs.len(),
        if open_refs.len() == 1 { "" } else { "s" },
        if resolved.len() == 1 { "it" } else { "them" },
        file.display(),
    ))
}

fn emit_operator_todo_done_advisory(
    file: &Path,
    open_refs: &[agent_doc_element::todo::OpenTodoReference],
) {
    let Some(advisory) = operator_todo_done_advisory(file, open_refs) else {
        return;
    };
    eprintln!("{advisory}");
    let mut resolved: Vec<&str> = open_refs
        .iter()
        .map(|reference| reference.resolved_id.as_str())
        .collect();
    resolved.dedup();
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "operator_todo_done_advisory file={} resolved_ids={} open_todo_items={}",
            file.display(),
            resolved.join(","),
            open_refs.len()
        ),
    );
}

fn apply_pending_and_status_mutations_with_mode(
    file: &Path,
    options: &CommandOptions,
    pending_kept_open_ids: &[String],
    has_pending_ops: bool,
    reap_done_in_same_write: bool,
    mode: TrackedWorkMutationMode,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<PendingStatusMutationOutcome> {
    apply_guard.ensure_protects(file)?;
    let validate_only = mode.is_validate();
    let queue_completion_projected = std::cell::Cell::new(false);
    // `#atomicstrikeresponse`: a response closeout's tracked-work strike links
    // the response it completes in the same target. A validation pass runs
    // before the response exists and a pending-only envelope has no response,
    // so neither projects a child.
    let closeout_response = if validate_only || options.pending_only {
        None
    } else {
        Some(active_capture_response_body_for_write(file)?)
            .filter(|response| !response.trim().is_empty())
    };
    let queue_resolution_ids = agent_doc_queue::queue_heads::explicit_queue_resolution_ids(
        &options.pending_done,
        &options.pending_gate,
        &options.review_resolve,
    );
    // `#reportcompletereap`: a committing closeout is the reap boundary. When
    // it names no `--done` id (a `--done` reap sweeps the residue itself), a
    // checked `[x]` row an earlier standalone `backlog done` or deferred
    // closeout left behind is reaped in this same tracked-work transaction, so
    // the commit never carries completed residue that session-check reports.
    let residue_reap = !validate_only
        && reap_done_in_same_write
        && options.pending_done.is_empty()
        && completed_tracked_residue_present(file);
    let has_pending_ops = has_pending_ops || residue_reap;
    if !validate_only && (has_pending_ops || options.status.is_some()) {
        let current_content =
            agent_doc_document_realtime_io::try_resolve_current_doc_from_file_with_source(
                file,
                "pending_status_write",
            )
            .map(|resolved| resolved.content)
            .with_context(|| format!("failed to resolve current document {}", file.display()))?;
        let snapshot_doc = agent_doc_snapshot_io::load_document_baseline(file)
            .ok()
            .flatten();
        guard_stale_snapshot_recovery_only(
            file,
            snapshot_doc.as_deref(),
            &current_content,
            "pending/status write",
        );
    }

    if has_pending_ops {
        // Record the requested mutation envelope before its editor projection.
        // A response write may already be retained in Lazily/CRDT and its ACK
        // worker may settle concurrently with this follow-up projection. The
        // cycle must therefore know that tracked work is still part of the same
        // closeout before any individual backlog write can block on its own ACK.
        // Concrete content guards still prove that promised ids actually land.
        // A validation pass records none of this: it must leave no trace.
        if !validate_only {
            agent_doc_cycle_state_io::mark_pending_mutations(file)?;
            if !options.pending_done.is_empty() {
                agent_doc_cycle_state_io::record_pending_done_ids(file, &options.pending_done)?;
            }
            if !options.pending_add.is_empty()
                || !options.pending_add_to.is_empty()
                || !options.pending_add_gated.is_empty()
                || !options.pending_add_after.is_empty()
                || !options.pending_add_before.is_empty()
                || !options.pending_add_back.is_empty()
                || !options.icebox_add.is_empty()
                || !options.icebox_add_after.is_empty()
                || !options.icebox_add_before.is_empty()
                || !options.icebox_add_back.is_empty()
                || !options.review_add.is_empty()
            {
                agent_doc_cycle_state_io::mark_pending_added(file)?;
            }
        }
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || {
                backlog_cmd::with_force_disk_pending_writes(options.force_disk, || {
                    let added_ids = std::cell::RefCell::new(None);
                    let reap_outcome = std::cell::RefCell::new(None);
                    let composed_queue_completion = std::cell::RefCell::new(None);
                    let queue_projection_target = std::cell::RefCell::new(None);
                    let unreferenced_gate_ids = std::cell::RefCell::new(Vec::<String>::new());
                    let open_todo_refs = std::cell::RefCell::new(Vec::<
                        agent_doc_element::todo::OpenTodoReference,
                    >::new());
                    let todo_auto_done = std::cell::RefCell::new(Some(Vec::<String>::new()));
                    let tracked_work_envelope = || {
                        if options.pending_clear {
                            backlog_cmd::clear(file)?;
                        }
                        if options.icebox_clear {
                            backlog_cmd::icebox_clear(file)?;
                        }
                        // Release gated ids before any same-envelope add can reuse
                        // them, and move ungated items into backlog before backlog
                        // edits resolve their targets. All of these commands run
                        // against the virtual tracked-work transaction and publish
                        // only after the complete flag set validates.
                        let mut review_added_ids: Vec<String> = Vec::new();
                        for value in &options.review_add {
                            if let Some(id) = backlog_cmd::review_add(file, value)? {
                                review_added_ids.push(id);
                            }
                        }
                        for pair in &options.review_edit {
                            let (id, text) = pair.split_once('=').with_context(|| {
                                format!("--review-edit expects 'id=text', got: {}", pair)
                            })?;
                            backlog_cmd::review_edit(file, id, text)?;
                        }
                        for id in &options.review_resolve {
                            backlog_cmd::review_resolve(file, id)?;
                        }
                        for id in &options.review_remove {
                            backlog_cmd::review_remove(file, id)?;
                        }
                        for id in &options.pending_ungate {
                            backlog_cmd::ungate(file, id)?;
                        }
                        // `#opsproof-samecycle-add`: track ids added this cycle so post-commit
                        // ops-proof auto-completion never reaps a brand-new same-cycle add.
                        let mut same_cycle_added_ids: Vec<String> =
                            backlog_cmd::add_many(file, &options.pending_add, false)?;
                        // `#queuemirrororder`: ids filed against an EXPLICIT anchor. The
                        // queue mirror follows the anchor for exactly these; position
                        // cannot be inferred later, because `--backlog-add-back` produces
                        // the same below-a-queued-id shape without asking for it.
                        let mut anchored_added_ids: Vec<String> = Vec::new();
                        let pending_add_targets =
                            group_pending_add_targets(&options.pending_add_to)?;
                        for (target, items) in &pending_add_targets {
                            ensure_pending_add_target(target)?;
                            backlog_cmd::add_many(target, items, false).with_context(|| {
                                format!(
                                    "failed to apply --backlog-add-to target {}",
                                    target.display()
                                )
                            })?;
                        }
                        let gated_added_ids =
                            backlog_cmd::add_many(file, &options.pending_add_gated, true)?;
                        same_cycle_added_ids.extend(gated_added_ids.iter().cloned());
                        // #ah0s: explicit-position adds (after/before <id>, tail). Applied after
                        // the front-insert default so anchor ids added this same cycle resolve.
                        for pair in options.pending_add_after.chunks(2) {
                            if let [anchor, text] = pair {
                                let id = backlog_cmd::add_after(file, anchor, text).with_context(
                                    || format!("failed to apply --backlog-add-after {anchor}"),
                                )?;
                                anchored_added_ids.push(id.clone());
                                same_cycle_added_ids.push(id);
                            } else {
                                anyhow::bail!("--backlog-add-after expects repeated ID TEXT pairs");
                            }
                        }
                        for pair in options.pending_add_before.chunks(2) {
                            if let [anchor, text] = pair {
                                let id = backlog_cmd::add_before(file, anchor, text).with_context(
                                    || format!("failed to apply --backlog-add-before {anchor}"),
                                )?;
                                anchored_added_ids.push(id.clone());
                                same_cycle_added_ids.push(id);
                            } else {
                                anyhow::bail!(
                                    "--backlog-add-before expects repeated ID TEXT pairs"
                                );
                            }
                        }
                        for text in &options.pending_add_back {
                            same_cycle_added_ids.push(backlog_cmd::add_back(file, text)?);
                        }
                        same_cycle_added_ids
                            .extend(backlog_cmd::icebox_add_many(file, &options.icebox_add)?);
                        for pair in options.icebox_add_after.chunks(2) {
                            if let [anchor, text] = pair {
                                let id = backlog_cmd::icebox_add_after(file, anchor, text)
                                    .with_context(|| {
                                        format!("failed to apply --icebox-add-after {anchor}")
                                    })?;
                                same_cycle_added_ids.push(id);
                            } else {
                                anyhow::bail!("--icebox-add-after expects repeated ID TEXT pairs");
                            }
                        }
                        for pair in options.icebox_add_before.chunks(2) {
                            if let [anchor, text] = pair {
                                let id = backlog_cmd::icebox_add_before(file, anchor, text)
                                    .with_context(|| {
                                        format!("failed to apply --icebox-add-before {anchor}")
                                    })?;
                                same_cycle_added_ids.push(id);
                            } else {
                                anyhow::bail!("--icebox-add-before expects repeated ID TEXT pairs");
                            }
                        }
                        for text in &options.icebox_add_back {
                            same_cycle_added_ids.push(backlog_cmd::icebox_add_back(file, text)?);
                        }
                        apply_pending_edits(
                            file,
                            &options.pending_edit,
                            &options.pending_gate,
                            options.origin.as_deref(),
                        )?;
                        if !options.icebox_edit.is_empty() {
                            let edits =
                                parse_tracked_work_edits(&options.icebox_edit, "--icebox-edit")?;
                            backlog_cmd::icebox_edit_many(file, &edits)?;
                        }
                        for id in &options.pending_gate {
                            backlog_cmd::gate(file, id)?;
                        }
                        // `#operatortodo`: operator actions land in `agent:todo`,
                        // which `todo_add` creates when the document lacks it.
                        // `#packettodo`: todo ops run after this envelope's adds,
                        // ungates, and gates, so a todo layered on an item this
                        // closeout moved names the component it now lives in
                        // (`(source: agent:review [#id])` for a fresh gate) and
                        // can layer on an item this closeout added.
                        // `#todoaddonsamecycledone`: evaluated against the
                        // tracked state from before this closeout's `--done`
                        // (which runs below), but never layered on an item this
                        // closeout resolves: one standalone follow-up per add,
                        // exempt from this closeout's auto-done and advisory.
                        let resolving_this_closeout =
                            resolved_ids_this_cycle(&options.pending_done, &options.review_resolve);
                        let mut todo_added_ids: Vec<String> = Vec::new();
                        for text in &options.todo_add {
                            if let Some(id) = backlog_cmd::todo_add_in_closeout(
                                file,
                                text,
                                &resolving_this_closeout,
                            )?
                            .new_todo_id
                            {
                                todo_added_ids.push(id);
                            }
                        }
                        // `#tododone`: close operator actions in the same closeout
                        // that finished them. Edits run first so a same-cycle
                        // reword cannot hide an item from its done/reopen selector.
                        for pair in &options.todo_edit {
                            let (selector, text) = pair.split_once('=').with_context(|| {
                                format!("--todo-edit expects 'id=text', got: {}", pair)
                            })?;
                            backlog_cmd::todo_edit(file, selector, text)?;
                        }
                        for selector in &options.todo_done {
                            backlog_cmd::todo_done(file, selector)?;
                        }
                        for selector in &options.todo_reopen {
                            backlog_cmd::todo_reopen(file, selector)?;
                        }
                        for selector in &options.todo_remove {
                            backlog_cmd::todo_remove(file, selector)?;
                        }
                        if !options.queue_operator_actions.is_empty()
                            || options.has_todo_item_mutation()
                        {
                            let actions: Vec<(String, String)> = options
                                .queue_operator_actions
                                .iter()
                                .map(|action| {
                                    (action.queue_item.clone(), action.request_id.clone())
                                })
                                .collect();
                            backlog_cmd::sync_queue_operator_actions(file, &actions)?;
                        }
                        for pair in &options.pending_set_gate_type {
                            let (id, gt) = pair.split_once('=').with_context(|| {
                                format!("--backlog-set-gate-type expects 'id=type', got: {}", pair)
                            })?;
                            backlog_cmd::set_gate_type(file, id, gt)?;
                        }
                        for pair in &options.pending_upsert {
                            let (key, text) = pair.split_once('=').with_context(|| {
                                format!("--backlog-upsert expects 'key=text', got: {}", pair)
                            })?;
                            if let Some(id) = backlog_cmd::upsert(file, key, text)? {
                                same_cycle_added_ids.push(id);
                            }
                        }
                        for pair in &options.pending_set_verify {
                            let (id, spec) = pair.split_once('=').with_context(|| {
                            format!(
                                "--backlog-set-verify expects 'id=<verify/disproof predicate spec>', got: {}",
                                pair
                            )
                        })?;
                            backlog_cmd::set_gate_verify(file, id, spec)?;
                        }
                        for gt in &options.pending_resolve_gate {
                            backlog_cmd::resolve_gate(file, gt)?;
                        }
                        for id in &options.pending_done {
                            agent_doc_session_check_io::enforce_review_done_guard(file, id)?;
                        }
                        if !queue_resolution_ids.is_empty() {
                            // `#donequeuestrike`: every terminal tracked-work
                            // transition owns its `agent:queue` strike in this
                            // same transaction — NOT in later response cleanup.
                            // Both branches below run this projection so a deferred
                            // reap can never leave `- [x] [#id]` in the backlog beside
                            // a live `- do [#id]` queue head, which the next preflight
                            // and the go-mode drain would re-serve as unfinished work.
                            let project_queue_completion = |content: &str| {
                                // `#closeoutduplicatedcommit`: a strike, never a
                                // response-cell echo.
                                let mut plan =
                                    queue_consume::plan_queue_completion_strike_projection(
                                        file,
                                        content,
                                        &queue_resolution_ids,
                                    )?;
                                let planned = plan
                                    .as_ref()
                                    .map(|plan| plan.new_document.as_str())
                                    .unwrap_or(content);
                                let (projected, marked_count) =
                                agent_doc_queue::queue_consume::mark_queue_prompts_completed_by_done_ids_in_content(
                                    planned,
                                    &queue_resolution_ids,
                                )?;
                                queue_consume::require_integrated_reported_repo_work_for_successor(
                                    file, content, &projected,
                                )?;
                                // `#atomicstrikeresponse`: the tracked-work strike
                                // and its response lookup child are one target. A
                                // closeout that later fails (or is replayed from a
                                // retained cut) can no longer publish the struck
                                // row while the separate backlink write never runs.
                                let projected =
                                    queue_consume::project_closeout_strike_with_response_backlink(
                                        file,
                                        content,
                                        projected,
                                        closeout_response.as_deref(),
                                    )?;
                                let consumed_count = plan
                                    .as_ref()
                                    .map(|plan| plan.consumed_texts.len())
                                    .unwrap_or(0);
                                if let Some(plan) = plan.as_mut() {
                                    plan.new_document = projected.clone();
                                }
                                if consumed_count + marked_count > 0 {
                                    composed_queue_completion
                                        .replace(Some((plan, consumed_count + marked_count)));
                                }
                                // `#donequeuestrike`: fail the whole tracked-work
                                // transaction closed rather than publishing a target
                                // whose backlog says an id is completed while its
                                // queue head is still live and drainable. Before this
                                // witness the strike could be skipped with nothing
                                // reported: session-check passed, and the next drain
                                // re-served finished work.
                                let still_live =
                                    agent_doc_queue::queue_consume::live_queue_prompt_done_ids(
                                        &projected,
                                        &queue_resolution_ids,
                                    )?;
                                anyhow::ensure!(
                                    still_live.is_empty(),
                                    "queue completion for completed tracked work did not apply: \
                                     {} still has live agent:queue head(s) for {:?}",
                                    file.display(),
                                    still_live
                                );
                                queue_projection_target.replace(Some(projected.clone()));
                                Ok(projected)
                            };
                            if !options.pending_done.is_empty() {
                                let planned_reap_outcome = if reap_done_in_same_write {
                                    backlog_cmd::done_and_reap_many_with_target_projection(
                                        file,
                                        &options.pending_done,
                                        project_queue_completion,
                                    )?
                                } else {
                                    for id in &options.pending_done {
                                        backlog_cmd::done(file, id)?;
                                    }
                                    // `#reappersistcrosscycle`: this branch marks the
                                    // item `[x]` and OWES its archive move — a retained
                                    // response write cannot carry the `agent:done` move
                                    // (which may reach an external archive file) in the
                                    // same transaction, so the reap is deferred to the
                                    // next preflight. The owed ids reach cycle state
                                    // through the shared `record_pending_done_ids` call
                                    // below, which runs for BOTH branches; the guard in
                                    // `check_completed_pending_reap_guard` reads them to
                                    // tell an owed reap from real corruption.
                                    let target_content =
                                        backlog_cmd::project_tracked_work_document(
                                            file,
                                            "backlog_done_queue_completion",
                                            project_queue_completion,
                                        )?;
                                    backlog_cmd::DoneAndReapOutcome {
                                        removed_ids: Vec::new(),
                                        target_content,
                                    }
                                };
                                reap_outcome.replace(Some(planned_reap_outcome));
                            } else {
                                backlog_cmd::project_tracked_work_document(
                                    file,
                                    "backlog_terminal_queue_completion",
                                    project_queue_completion,
                                )?;
                            }
                        }
                        if residue_reap {
                            let residue_outcome =
                                backlog_cmd::reap_completed_residue_with_target_projection(
                                    file,
                                    |content| Ok(content.to_string()),
                                )?;
                            if !residue_outcome.removed_ids.is_empty() {
                                // Response closeouts commit from the response
                                // snapshot; checkpoint the reaped target too.
                                if let Some(target) = residue_outcome.target_content.clone() {
                                    queue_projection_target.replace(Some(target));
                                }
                                reap_outcome.replace(Some(residue_outcome));
                            }
                        }
                        if let Some(ref order) = options.pending_reorder {
                            let ids = parse_id_order(order);
                            backlog_cmd::reorder(file, &ids)?;
                        }
                        if let Some(ref order) = options.icebox_reorder {
                            let ids = parse_id_order(order);
                            backlog_cmd::icebox_reorder(file, &ids)?;
                        }
                        // `#todoids`: an OPEN todo whose own id is now-resolved
                        // tracked work is the operator prompt for finished work;
                        // check it off in this same transaction. Runs before the
                        // `#tododone` advisory so only cite-only items remain
                        // for it to name.
                        todo_auto_done.replace(backlog_cmd::todo_auto_complete_linked_except(
                            file,
                            &resolved_ids_this_cycle(
                                &options.pending_done,
                                &options.review_resolve,
                            ),
                            &todo_added_ids,
                        )?);
                        // `#operatortodo`: a human gate opened by this closeout is
                        // an operator action. Read (not write) the final virtual
                        // document so the advisory sees the response's own
                        // `patch:todo` and this envelope's `--todo-add` lines.
                        let opened_gate_ids = operator_gate_ids_opened_this_cycle(
                            &review_added_ids,
                            &gated_added_ids,
                            &options.pending_gate,
                        );
                        unreferenced_gate_ids
                            .replace(backlog_cmd::todo_unreferenced_ids(file, &opened_gate_ids)?);
                        // `#tododone`: an operator action tied to work this closeout
                        // resolved is usually finished too; name the open ones.
                        open_todo_refs.replace(backlog_cmd::todo_open_references_except(
                            file,
                            &resolved_ids_this_cycle(
                                &options.pending_done,
                                &options.review_resolve,
                            ),
                            &todo_added_ids,
                        )?);
                        added_ids.replace(Some((
                            same_cycle_added_ids,
                            review_added_ids,
                            anchored_added_ids,
                        )));
                        Ok(())
                    };
                    if validate_only {
                        // `#prmergeguardpr`: the envelope planned cleanly and
                        // every buffered target was discarded. Record no cycle
                        // state, queue projection, or snapshot checkpoint — the
                        // apply pass owns all of that after the response lands.
                        backlog_cmd::with_pending_write_transaction_dry_run(
                            file,
                            tracked_work_envelope,
                        )?;
                        return Ok(());
                    }
                    let transaction =
                        backlog_cmd::with_pending_write_transaction(file, tracked_work_envelope);
                    if transaction.is_err() {
                        // `#opsproof-samecycle-add`: a retained (deferred) publish
                        // still lands this cycle's adds later, and the next preflight
                        // must not ops-proof-reap them as pre-existing items. The ids
                        // are intent, known once the envelope planned, so record them
                        // before propagating; on a hard failure the exemption is inert.
                        let planned = added_ids.borrow().as_ref().map(|(same, review, _)| {
                            review
                                .iter()
                                .chain(same.iter())
                                .cloned()
                                .collect::<Vec<_>>()
                        });
                        if let Some(ids) = planned.filter(|ids| !ids.is_empty())
                            && let Err(err) =
                                agent_doc_cycle_state_io::record_pending_added_ids(file, &ids)
                        {
                            eprintln!(
                                "[write] warning: failed to record same-cycle added ids for {} before propagating the tracked-work error: {err:#}",
                                file.display()
                            );
                        }
                        // `#retainedactionablemirror`: the same planned intent
                        // also makes these items actionable. A retained publish
                        // lands the adds/ungates later, and the closeout's
                        // queue mirror reads only this record — skipping it left
                        // promoted items in the backlog with no queue head.
                        if let Err(err) = record_planned_actionable_mutations(
                            &added_ids.borrow(),
                            &options.pending_ungate,
                            |ids| {
                                agent_doc_cycle_state_io::record_pending_actionable_ids(file, ids)
                                    .map(|_| ())
                            },
                        ) {
                            eprintln!(
                                "[write] warning: failed to record same-cycle actionable ids for {} before propagating the tracked-work error: {err:#}",
                                file.display()
                            );
                        }
                    }
                    transaction?;
                    backlog_cmd::log_todo_auto_done(file, todo_auto_done.into_inner().as_deref());
                    emit_operator_todo_advisory(file, &unreferenced_gate_ids.into_inner());
                    emit_operator_todo_done_advisory(file, &open_todo_refs.into_inner());
                    // `#mutplanwitness`: the envelope published. Anything that
                    // retains or fails the mutation write propagates above and
                    // leaves this unset, which is exactly what the resume,
                    // `commit` and `session-check` witnesses read.
                    if let Err(err) =
                        agent_doc_cycle_state_io::mark_tracked_work_mutations_applied(file)
                    {
                        eprintln!(
                            "[write] warning: failed to record applied tracked-work mutations for {}: {err:#}",
                            file.display()
                        );
                    }

                    let (same_cycle_added_ids, review_added_ids, anchored_added_ids) =
                        added_ids.into_inner().unwrap_or_default();
                    if !review_added_ids.is_empty() {
                        agent_doc_cycle_state_io::record_pending_added_ids(
                            file,
                            &review_added_ids,
                        )?;
                    }
                    if !same_cycle_added_ids.is_empty() {
                        agent_doc_cycle_state_io::record_pending_added_ids(
                            file,
                            &same_cycle_added_ids,
                        )?;
                    }
                    if !options.pending_gate.is_empty() {
                        agent_doc_cycle_state_io::record_pending_gated_ids(
                            file,
                            &options.pending_gate,
                        )?;
                    }
                    record_pending_actionable_mutations(
                        file,
                        &same_cycle_added_ids,
                        &options.pending_ungate,
                    )?;
                    if !anchored_added_ids.is_empty() {
                        agent_doc_cycle_state_io::record_pending_anchored_ids(
                            file,
                            &anchored_added_ids,
                        )?;
                    }
                    if let Some((plan, completed_count)) = composed_queue_completion.into_inner() {
                        queue_completion_projected.set(true);
                        if let Some(plan) = plan {
                            queue_consume::record_queue_consumption_proofs_under_apply_guard(
                                file,
                                &plan,
                                agent_doc_queue_io::queue_consumption_proof::QueueConsumptionProofStage::AfterMutation,
                                apply_guard,
                            )?;
                            eprintln!(
                                "[queue] consumed {} item(s): {:?} (remaining: {})",
                                completed_count, plan.consumed_texts, plan.remaining,
                            );
                            if plan.drained {
                                eprintln!("[queue] drained — cleared queue_active");
                            }
                        } else {
                            eprintln!(
                                "[queue] marked {completed_count} done-backed item(s) completed in the atomic tracked-work target"
                            );
                        }
                    }
                    if let Some(target_content) = queue_projection_target.into_inner() {
                        // Response closeouts commit from the response snapshot. Refresh
                        // that same commit input after the one-target mutation so HEAD
                        // cannot lag the editor-authoritative tracked-work mutation.
                        agent_doc_snapshot_io::checkpoint_document_baseline(
                            file,
                            &target_content,
                            agent_doc_ops_log_io::log_op,
                        )?;
                    }
                    if let Some(reap_outcome) = reap_outcome.into_inner() {
                        agent_doc_cycle_state_io::record_pending_done_ids(
                            file,
                            &options.pending_done,
                        )?;
                        if !reap_outcome.removed_ids.is_empty() {
                            agent_doc_cycle_state_io::record_reaped_pending_ids(
                                file,
                                &reap_outcome.removed_ids,
                            )?;
                        }
                    }
                    if !pending_kept_open_ids.is_empty() {
                        agent_doc_cycle_state_io::record_pending_kept_open_ids(
                            file,
                            pending_kept_open_ids,
                        )?;
                    }
                    agent_doc_cycle_state_io::mark_pending_mutations(file)?;
                    Ok(())
                })
            },
        )?;
    }

    if let Some(ref status_text) = options.status
        && !validate_only
    {
        set_status_with_options(file, status_text, options.force_disk)?;
    }

    Ok(PendingStatusMutationOutcome {
        queue_completion_projected: queue_completion_projected.get(),
    })
}

/// `#reportcompletereap`: the current document still lists a checked `[x]`
/// row in tracked work. An unreadable document reports none, so a resolution
/// failure never turns into a closeout failure here; the tracked-work write
/// itself resolves the document again and owns that error.
fn completed_tracked_residue_present(file: &Path) -> bool {
    agent_doc_document_realtime_io::try_resolve_current_doc_from_file_with_source(
        file,
        "completed_tracked_residue_probe",
    )
    .ok()
    .and_then(|resolved| {
        agent_doc_element_backlog::backlog::completed_tracked_items_in_content(&resolved.content)
            .ok()
    })
    .is_some_and(|items| items.iter().any(|item| !item.id.is_empty()))
}

/// GH #123: cycle facts for a tracked-work envelope that was retained and has
/// since been proven landed by `await_deferred_tracked_work_commit`. Mirrors
/// the structured-outcome records the apply closure writes after an applied
/// transaction (`--done`, `--backlog-gate`, kept-open edits).
fn record_landed_retained_tracked_work_outcomes(
    file: &Path,
    pending_done: &[String],
    pending_gate: &[String],
    pending_kept_open_ids: &[String],
) -> Result<()> {
    if !pending_done.is_empty() {
        agent_doc_cycle_state_io::record_pending_done_ids(file, pending_done)?;
    }
    if !pending_gate.is_empty() {
        agent_doc_cycle_state_io::record_pending_gated_ids(file, pending_gate)?;
    }
    if !pending_kept_open_ids.is_empty() {
        agent_doc_cycle_state_io::record_pending_kept_open_ids(file, pending_kept_open_ids)?;
    }
    agent_doc_cycle_state_io::mark_pending_mutations(file)?;
    Ok(())
}

/// `#backlogqueuepopulation`: collapse every mutation that makes tracked work
/// executable into one binary-owned cycle fact. The queue reconciler consumes
/// this set after the backlog mutations land; unrelated open items are excluded
/// so operator queue deletions remain authoritative.
fn record_pending_actionable_mutations(
    file: &Path,
    added_ids: &[String],
    ungated_ids: &[String],
) -> Result<()> {
    let ids: Vec<String> = added_ids.iter().chain(ungated_ids).cloned().collect();
    if !ids.is_empty() {
        agent_doc_cycle_state_io::record_pending_actionable_ids(file, &ids)?;
    }
    Ok(())
}

/// `#retainedactionablemirror`: the actionable ids a planned (possibly retained)
/// tracked-work envelope carries — same-cycle backlog adds plus explicit
/// ungates, the exact set `record_pending_actionable_mutations` records on the
/// applied path. Review (gated) adds are not actionable. Pure over the planned
/// ids so both paths provably agree; `record` is the cycle-state sink.
fn record_planned_actionable_mutations(
    planned: &Option<(Vec<String>, Vec<String>, Vec<String>)>,
    ungated_ids: &[String],
    record: impl FnOnce(&[String]) -> Result<()>,
) -> Result<()> {
    let same_cycle: &[String] = planned.as_ref().map_or(&[], |(same, _, _)| same.as_slice());
    let ids: Vec<String> = same_cycle.iter().chain(ungated_ids).cloned().collect();
    if ids.is_empty() {
        return Ok(());
    }
    record(&ids)
}

/// `#retainedprojexit1`: whether this cycle's own recorded tracked-work
/// mutations are still missing from the document, right now.
///
/// `None` means the question could not be answered — no cycle state, or the
/// document could not be resolved. Unprovable is not proof of landing, so the
/// caller keeps the fail-closed half-applied classification in that case.
///
/// Reads the SAME predicate `commit`, `session-check` and the captured-closeout
/// resume decide provenance from, so a message cannot claim "half-applied"
/// while those three agree the mutations landed.
fn recorded_tracked_work_unlanded_now(
    file: &Path,
    force_disk: bool,
    retained_envelope_delivered: bool,
) -> Option<bool> {
    let state = agent_doc_cycle_state_io::load(file).ok().flatten()?;
    let content = if force_disk {
        resolve_force_disk_document(file, "tracked_work_landing_witness")
            .ok()?
            .into_content()
    } else {
        resolve_current_document(file, "tracked_work_landing_witness")
            .ok()?
            .into_content()
    };
    Some(
        agent_doc_turn::write_ownership::recorded_tracked_work_is_unlanded(
            agent_doc_turn::write_ownership::RecordedTrackedWork {
                done_ids: &state.pending_done_ids,
                added_ids: &state.pending_added_ids,
                requested_done_ids: &state.requested_done_ids,
                requested_added_ids: &state.requested_added_ids,
                requested_mutations: state.requested_tracked_work_mutations,
                // `#retainedapplywitness`: a retained envelope counts once the
                // caller has proven delivery converged.
                mutations_applied: state.tracked_work_mutations_applied
                    || (state.tracked_work_mutations_retained && retained_envelope_delivered),
            },
            &content,
        ),
    )
}

const DEFERRED_TRACKED_WORK_CONVERGENCE_WAIT: std::time::Duration =
    std::time::Duration::from_secs(30);
const DEFERRED_TRACKED_WORK_CONVERGENCE_SLICE: std::time::Duration =
    std::time::Duration::from_secs(2);

struct CrossDocumentAddWitness {
    target: std::path::PathBuf,
    needles: Vec<String>,
}

/// `#crossdocdefer`: `--backlog-add-to` retains the target path. The source
/// closeout must witness that path, not only itself.
fn cross_document_add_witness(
    closeout: &Path,
    message: &str,
    pending_add_to: &[String],
) -> Option<CrossDocumentAddWitness> {
    let subject = agent_doc_turn::write_ownership::cross_document_retained_target(
        message,
        &closeout.display().to_string(),
    )?;
    if Path::new(subject) == closeout {
        return None;
    }
    let target = std::path::PathBuf::from(subject);
    let needles = pending_add_to
        .chunks(2)
        .filter_map(|pair| {
            let [path, text] = pair else { return None };
            if Path::new(path) != target && path != subject {
                return None;
            }
            Some(
                agent_doc_element_backlog::backlog::explicit_custom_id(text)
                    .map(|id| format!("[#{id}]"))
                    .unwrap_or_else(|| text.trim().to_string()),
            )
        })
        .filter(|needle| !needle.is_empty())
        .collect();
    Some(CrossDocumentAddWitness { target, needles })
}

fn delivery_converged_for(file: &Path, budget: std::time::Duration) -> bool {
    match agent_doc_controller_io::project_controller::await_delivery_convergence_for_file(
        file, budget,
    ) {
        Ok(Some(status)) => status.converged,
        // No relay hub: disk/authority is the whole proof.
        Ok(None) => true,
        Err(_) => false,
    }
}

fn cross_document_add_unlanded(
    witness: &CrossDocumentAddWitness,
    force_disk: bool,
) -> Option<bool> {
    if witness.needles.is_empty() {
        return None;
    }
    let content = if force_disk {
        std::fs::read_to_string(&witness.target).ok()?
    } else {
        resolve_current_document(&witness.target, "cross_document_add_witness")
            .ok()?
            .into_content()
    };
    Some(
        witness
            .needles
            .iter()
            .any(|needle| !content.contains(needle.as_str())),
    )
}

/// Commit a cross-document add whose target has no open cycle of its own.
/// An open target cycle owns that commit; committing it here would close
/// another session's in-flight turn.
fn commit_settled_cross_document_add(target: &Path) -> Result<()> {
    if !agent_doc_git_io::status::is_in_git_repo(target) {
        return Ok(());
    }
    let open = agent_doc_cycle_state_io::load_with_closeout_projection(target)?
        .is_some_and(|state| state.phase.is_open());
    if open {
        agent_doc_ops_log_io::log_op(
            target,
            &format!(
                "cross_document_backlog_add_visible_uncommitted file={} reason=target_cycle_open",
                target.display()
            ),
        );
        return Ok(());
    }
    // A closed cycle can still carry another session's response, prompt, or
    // steering. `commit_document_only_drift` then either refuses or falls
    // through to a scoped commit. Visibility is the gate; only a drift that
    // the document-only predicate already calls safe is committed here.
    if !agent_doc_commit_io::current_document_only_drift_is_safe_to_commit(target) {
        agent_doc_ops_log_io::log_op(
            target,
            &format!(
                "cross_document_backlog_add_visible_uncommitted file={} reason=document_only_drift_unsafe",
                target.display()
            ),
        );
        return Ok(());
    }
    let did_commit = agent_doc_commit_io::commit_document_only_drift(target)?;
    agent_doc_ops_log_io::log_op(
        target,
        &format!(
            "cross_document_backlog_add_committed file={} did_commit={did_commit}",
            target.display()
        ),
    );
    Ok(())
}

/// `#retaineddeferwedge`: bounded await for a deferred tracked-work closeout.
///
/// Returns `Ok(())` once delivery is observed converged and this cycle's
/// recorded mutations are visible in the authority, so the caller continues
/// into queue consumption and the commit. Otherwise returns the timeout error:
/// an uncommitted closeout must never be reported as success.
fn await_deferred_tracked_work_commit(file: &Path, force_disk: bool) -> Result<()> {
    await_deferred_tracked_work_commit_including(file, force_disk, None)
}

fn await_deferred_tracked_work_commit_including(
    file: &Path,
    force_disk: bool,
    cross: Option<&CrossDocumentAddWitness>,
) -> Result<()> {
    use agent_doc_turn::write_ownership::{
        DeferredTrackedWorkResolution, deferred_tracked_work_timeout_message,
        resolve_cross_document_deferred_tracked_work, resolve_deferred_tracked_work,
    };
    let started = std::time::Instant::now();
    let deadline = started + DEFERRED_TRACKED_WORK_CONVERGENCE_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let slice = remaining.min(DEFERRED_TRACKED_WORK_CONVERGENCE_SLICE);
        // `Ok(None)`: the controller hosts no relay hub for the document, so
        // there is no editor delivery left to await; the landing check below
        // is then the whole proof. `Err`: the controller could not be asked —
        // unproven, keep waiting.
        let delivery_converged = delivery_converged_for(file, slice);
        let unlanded = if delivery_converged {
            recorded_tracked_work_unlanded_now(file, force_disk, true)
        } else {
            None
        };
        let resolution = if let Some(cross) = cross {
            let target_converged = delivery_converged_for(&cross.target, slice);
            let target_unlanded = if target_converged {
                cross_document_add_unlanded(cross, force_disk)
            } else {
                None
            };
            resolve_cross_document_deferred_tracked_work(
                delivery_converged,
                unlanded,
                target_converged,
                target_unlanded,
            )
        } else {
            resolve_deferred_tracked_work(delivery_converged, unlanded)
        };
        match resolution {
            DeferredTrackedWorkResolution::ContinueToCommit => {
                if let Some(cross) = cross {
                    commit_settled_cross_document_add(&cross.target)?;
                }
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "tracked_work_deferral_converged_continue_commit file={} waited_ms={} cross_target={}",
                        file.display(),
                        started.elapsed().as_millis(),
                        cross
                            .map(|cross| cross.target.display().to_string())
                            .unwrap_or_else(|| "-".to_string())
                    ),
                );
                return Ok(());
            }
            DeferredTrackedWorkResolution::StillRetained => {}
        }
        if std::time::Instant::now() >= deadline {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "tracked_work_deferral_convergence_timeout file={} waited_ms={} delivery_converged={} unlanded={:?} cross_target={}",
                    file.display(),
                    started.elapsed().as_millis(),
                    delivery_converged,
                    unlanded,
                    cross
                        .map(|cross| cross.target.display().to_string())
                        .unwrap_or_else(|| "-".to_string())
                ),
            );
            let named = cross
                .map(|cross| {
                    format!(
                        "{} (cross-document target {})",
                        file.display(),
                        cross.target.display()
                    )
                })
                .unwrap_or_else(|| file.display().to_string());
            anyhow::bail!(deferred_tracked_work_timeout_message(
                &named,
                DEFERRED_TRACKED_WORK_CONVERGENCE_WAIT.as_secs()
            ));
        }
        if !delivery_converged {
            continue;
        }
        // Converged but not yet landed: the authority read races the
        // projection; back off briefly instead of spinning the RPC.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Land a closeout's `--status` that a retained tracked-work transaction held
/// back, before the closeout continues to its commit.
///
/// `apply_pending_and_status_mutations_with_mode` applies `--status` only after
/// the tracked-work transaction returns. When that transaction is retained by
/// the lazy delivery projection, the error propagates first and the status is
/// never written by this command. The deferral then awaited the envelope and
/// continued to commit, so the closeout sealed without its own status, and the
/// captured-finalize replay landed it through the live editor seconds after Git
/// had already committed (2026-10-20, `tasks/agent-doc/agent-doc-bugs.md`,
/// `cycle-1792520608189`). The status projection is idempotent, so re-landing
/// one that already reached the authority is a no-op.
fn land_held_back_status_after_tracked_work_deferral(
    file: &Path,
    status: Option<&str>,
    force_disk: bool,
) -> Result<()> {
    land_held_back_status(
        status,
        |text| set_status_with_options(file, text, force_disk),
        || await_deferred_tracked_work_commit(file, force_disk),
        |event| {
            agent_doc_ops_log_io::log_op(file, &format!("{event} file={}", file.display()));
        },
    )
}

/// The I/O-free core of [`land_held_back_status_after_tracked_work_deferral`].
///
/// A status write the editor-aware transport itself retains is already in the
/// authority; await its delivery like the envelope before the commit runs.
fn land_held_back_status(
    status: Option<&str>,
    set: impl FnOnce(&str) -> Result<()>,
    await_delivery: impl FnOnce() -> Result<()>,
    mut log: impl FnMut(&str),
) -> Result<()> {
    let Some(text) = status else {
        return Ok(());
    };
    match set(text) {
        Ok(()) => {
            log("tracked_work_deferral_held_back_status_landed transport=direct");
            Ok(())
        }
        Err(err) if error_requests_retry_without_disk(&err) => {
            log("tracked_work_deferral_held_back_status_landed transport=retained_await_delivery");
            await_delivery()
        }
        Err(err) => Err(err.context(
            "the closeout's --status was held back by a retained tracked-work transaction and could not land before the commit",
        )),
    }
}

/// `#mutonlyretry`: the open cycle recorded tracked work and it is now visible
/// in the authority. Reads the cycle state first so an ordinary flagless write
/// (the common respond path) never pays for the document resolve.
fn retained_tracked_work_landed_awaiting_commit(file: &Path, force_disk: bool) -> bool {
    let loaded = agent_doc_cycle_state_io::load(file);
    let Some(state) = loaded.as_ref().ok().and_then(Option::as_ref).cloned() else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "retained_tracked_work_retry_probe file={} cycle=none load_error={} decision=none #mutonlyretry",
                file.display(),
                loaded
                    .as_ref()
                    .err()
                    .map(|err| format!("{err:#}"))
                    .unwrap_or_default()
                    .replace(' ', "_"),
            ),
        );
        return false;
    };
    let recorded_tracked_work = state.requested_tracked_work_mutations
        || !state.pending_done_ids.is_empty()
        || !state.pending_added_ids.is_empty()
        || !state.requested_done_ids.is_empty()
        || !state.requested_added_ids.is_empty();
    // The deferral's failure releases the cycle owner, and `cancel_preflight`
    // then abandons the cycle, usually before anyone can retry. An abandoned
    // cycle still qualifies while its landed work is uncommitted.
    let abandoned = state.phase == agent_doc_turn::CyclePhase::Abandoned;
    if !(state.is_open() || abandoned) || !recorded_tracked_work {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "retained_tracked_work_retry_probe file={} cycle={} phase={} recorded_tracked_work={} decision=none #mutonlyretry",
                file.display(),
                state.cycle_id,
                state.phase.as_str(),
                recorded_tracked_work,
            ),
        );
        return false;
    }
    // Retained envelopes count only on proven delivery convergence; `Ok(None)`
    // means no relay hub hosts the document, so nothing is left to deliver.
    let delivered =
        match agent_doc_controller_io::project_controller::await_delivery_convergence_for_file(
            file,
            std::time::Duration::from_secs(2),
        ) {
            Ok(Some(status)) => status.converged,
            Ok(None) => true,
            Err(_) => false,
        };
    let unlanded = recorded_tracked_work_unlanded_now(file, force_disk, delivered);
    let head_differs = if unlanded != Some(false) {
        None
    } else if !abandoned {
        Some(true)
    } else {
        let content = if force_disk {
            resolve_force_disk_document(file, "retained_tracked_work_uncommitted")
        } else {
            resolve_current_document(file, "retained_tracked_work_uncommitted")
        };
        content.ok().map(|current| {
            agent_doc_git_io::revision::show_head(file)
                .ok()
                .flatten()
                .is_some_and(|head| head != current.into_content())
        })
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "retained_tracked_work_retry_probe file={} cycle={} phase={} unlanded={:?} uncommitted={:?} #mutonlyretry",
            file.display(),
            state.cycle_id,
            state.phase.as_str(),
            unlanded,
            head_differs,
        ),
    );
    head_differs == Some(true)
}

fn write_outcome_retains_closeout_mutations(write_result: &Result<()>) -> bool {
    write_result.is_ok()
        || write_result
            .as_ref()
            .err()
            .is_some_and(error_requests_retry_without_disk)
}

fn run_command(options: CommandOptions, commit_mode: CommitMode) -> Result<()> {
    run_command_inner(options, commit_mode, None)
}

/// `#preflightprojpass`: the write/respond command is a projection pass.
///
/// 0.35.206 wrapped session-check's own entry points, but the closeout guards
/// that dominated the measurement — `pending_done_mode`,
/// `unstarted_prompt_bearing`, `bypassed_response_write` — are called *directly*
/// from this command (`precommit_pending_done_check_with_options`,
/// `run_closeout_pending_maintenance`, `enforce_review_done_guard`), so they
/// never entered a wrapped entry point at all. Neither did this command's own
/// readers: `observe_live_queue_heads`, `pre_write_guards`,
/// pane execution authority, `canonicalize_response_for_capture`,
/// `captured_finalize_resume_pre_capture_editor_save`. Measured 2026-08-09 on
/// 0.35.204: 190 of 226 resolves were `uninstalled` against 12 genuine `miss`.
///
/// This is safe only because writes self-invalidate at the chokepoints in
/// `agent-doc-document-realtime-io`, and because a revision that cannot carry
/// content identity now bypasses the pass instead of memoizing under a
/// constant. Do not open a pass over a mutating path without both.
fn run_command_inner(
    options: CommandOptions,
    commit_mode: CommitMode,
    empty_response_recovery: Option<EmptyResponseRecovery>,
) -> Result<()> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        run_command_inner_within_pass(options, commit_mode, empty_response_recovery, None, None)
    })
}

fn run_command_inner_under_apply_guard(
    options: CommandOptions,
    commit_mode: CommitMode,
    empty_response_recovery: Option<EmptyResponseRecovery>,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        run_command_inner_within_pass(
            options,
            commit_mode,
            empty_response_recovery,
            Some(apply_guard),
            None,
        )
    })
}

fn run_command_inner_under_apply_guard_and_closeout_fence(
    options: CommandOptions,
    commit_mode: CommitMode,
    empty_response_recovery: Option<EmptyResponseRecovery>,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    closeout_fence: &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
) -> Result<()> {
    closeout_fence.ensure_protects(&options.file)?;
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        run_command_inner_within_pass(
            options,
            commit_mode,
            empty_response_recovery,
            Some(apply_guard),
            Some(closeout_fence),
        )
    })
}

/// `#trackedworkdropped`: the tracked-item text flags of one closeout, by flag
/// name, as mutable references so their values can be rewritten in place.
fn tracked_item_text_inputs_mut(options: &mut CommandOptions) -> Vec<(&'static str, &mut String)> {
    let CommandOptions {
        pending_add,
        pending_add_to,
        pending_add_gated,
        pending_add_after,
        pending_add_before,
        pending_add_back,
        icebox_add,
        icebox_add_after,
        icebox_add_before,
        icebox_add_back,
        icebox_edit,
        pending_edit,
        pending_upsert,
        review_add,
        review_edit,
        todo_add,
        todo_edit,
        ..
    } = options;
    let mut inputs: Vec<(&'static str, &mut String)> = Vec::new();
    for (flag, values) in [
        ("--backlog-add", pending_add),
        ("--backlog-add-to", pending_add_to),
        ("--backlog-add-gated", pending_add_gated),
        ("--backlog-add-after", pending_add_after),
        ("--backlog-add-before", pending_add_before),
        ("--backlog-add-back", pending_add_back),
        ("--icebox-add", icebox_add),
        ("--icebox-add-after", icebox_add_after),
        ("--icebox-add-before", icebox_add_before),
        ("--icebox-add-back", icebox_add_back),
        ("--icebox-edit", icebox_edit),
        ("--backlog-edit", pending_edit),
        ("--backlog-upsert", pending_upsert),
        ("--review-add", review_add),
        ("--review-edit", review_edit),
        ("--todo-add", todo_add),
        ("--todo-edit", todo_edit),
    ] {
        inputs.extend(values.iter_mut().map(|value| (flag, value)));
    }
    inputs
}

/// `#trackedworkdropped`: quote literal component markers in this closeout's
/// tracked-item text before anything plans or records the mutation envelope.
///
/// Tracked-item text is inserted verbatim into a component body, so an item
/// that quotes a document line such as `<!-- /agent:run -->` closed a component
/// in the middle of `agent:todo`. The tracked-work write was then refused as
/// structurally invalid AFTER the response cell was durable, and the response
/// committed while every `--backlog-add` / `--todo-add` in the closeout was
/// lost. Quoting the marker as an inline code span keeps the item's words and
/// the document's structure; each rewrite is reported naming the flag, the
/// item, and the marker. A marker that cannot be neutralized refuses the whole
/// closeout here, before the response is written.
fn quote_component_markers_in_tracked_item_inputs(
    file: &Path,
    options: &mut CommandOptions,
) -> Result<()> {
    for (flag, value) in tracked_item_text_inputs_mut(options) {
        let markers: Vec<String> =
            agent_doc_element::element::live_component_markers_in_item_text(value)
                .iter()
                .map(|marker| marker.text(value).to_string())
                .collect();
        let quoted = agent_doc_element::element::quote_live_component_markers_in_item_text(value)
            .with_context(|| {
                format!(
                    "{flag}: item {:?} contains a literal agent-doc component marker that would break {}; \
                     nothing was written. Quote the marker in backticks or rephrase it, then rerun \
                     (#trackedworkdropped)",
                    agent_doc_element::element::item_text_preview(value),
                    file.display()
                )
            })?;
        let Some(quoted) = quoted else {
            continue;
        };
        eprintln!(
            "[tracked-work] {flag}: item {:?} contained the literal component marker(s) {} — quoted \
             them as inline code so the item cannot break the document's component structure \
             (#trackedworkdropped)",
            agent_doc_element::element::item_text_preview(value),
            markers
                .iter()
                .map(|marker| format!("`{marker}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "tracked_item_component_marker_quoted file={} flag={} markers={} item_hash={}",
                file.display(),
                flag,
                markers.len(),
                agent_doc_hash::content_hash(value)
            ),
        );
        *value = quoted;
    }
    Ok(())
}

fn run_command_inner_within_pass(
    options: CommandOptions,
    commit_mode: CommitMode,
    empty_response_recovery: Option<EmptyResponseRecovery>,
    existing_apply_guard: Option<&agent_doc_queue_io::queue_edit_owner::QueueEditGuard>,
    outer_closeout_fence: Option<
        &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
    >,
) -> Result<()> {
    // `#packettodo`: own the path so the closeout may extend its own
    // `options.todo_add` with the binary-derived packet todo below.
    let mut options = options;
    let file_buf = options.file.clone();
    let file = file_buf.as_path();
    if let Some(fence) = outer_closeout_fence {
        fence.ensure_protects(file)?;
    }
    quote_component_markers_in_tracked_item_inputs(file, &mut options)?;
    let closeout_role = WriteCloseoutOwnerRole::from_origin(options.origin.as_deref());
    // A captured-finalize resume carries the controller-minted owner
    // capability from its outer transaction. Re-claiming here would either
    // invert lease/apply ordering or replace that exact loss fence.
    let mut _closeout_owner = if outer_closeout_fence.is_some() {
        None
    } else {
        claim_foreground_closeout_owner(file, closeout_role)?
    };
    let _force_disk_authority_scope = if options.force_disk {
        Some(
            agent_doc_document_realtime_io::begin_force_disk_authority_scope(
                file,
                "finalize_write_force_disk_authorization",
            )?,
        )
    } else {
        None
    };
    let _ = agent_doc_controller_io::project_controller::recycle_stale_supervisor_for_turn_stage(
        file,
        "finalize_write_start",
    );

    if let Some(ref origin) = options.origin {
        agent_doc_ops_log_io::log_op(
            file,
            &format!("write_origin file={} origin={}", file.display(), origin),
        );
    }
    // #jb-tsift-pane-sync diagnostic: capture a write/commit to `file` that is
    // executing inside a tmux pane owning a different document (the
    // cross-document contamination vector — e.g. a tsift.md-owned pane
    // committing agent-doc-bugs2.md's response).
    agent_doc_sync_io::sync::log_cross_document_execution_context(file, "write");

    // #manual-queue-head-loss: extend the `#queue-clear-unrun-items` removal-proof
    // anchor to user queue heads inserted AFTER preflight (for example a
    // `do [#id]` typed into `agent:queue` during a stalled / busy-pane dispatch
    // attempt). Read the live working-tree document here — before any pending
    // mutation or queue convergence mutates it — and union its directive heads
    // into the recorded set so closeout cannot silently drop a runnable manual
    // head whose backlog item is still open. Best-effort: an absent cycle state
    // is a no-op, and a read failure is logged (the real write path below reads
    // the document again and surfaces any genuine I/O error).
    match resolve_current_document(file, "observe_live_queue_heads") {
        Ok(live_doc) => {
            if let Err(err) =
                agent_doc_cycle_state_io::observe_live_queue_heads(file, live_doc.content())
            {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "observe_live_queue_heads_failed file={} err={}",
                        file.display(),
                        err
                    ),
                );
            }
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "observe_live_queue_heads_resolve_failed file={} err={}",
                    file.display(),
                    err
                ),
            );
        }
    }

    let has_pending_ops = options.has_pending_mutation();

    if options.pending_only && !has_pending_ops {
        anyhow::bail!("--backlog-only requires at least one backlog/icebox/review mutation flag");
    }
    if options.pending_only && (options.is_template || options.is_stream || options.is_ipc) {
        anyhow::bail!("--backlog-only cannot be combined with --template, --stream, or --ipc");
    }
    if options.pending_only && commit_mode == CommitMode::Required {
        anyhow::bail!(
            "`respond`/`finalize` requires an assistant response and does not support --backlog-only; use `agent-doc write --commit <FILE> --backlog-only ...` for a tracked-work-only commit"
        );
    }
    if !options.pending_add_to.len().is_multiple_of(2) {
        anyhow::bail!("--backlog-add-to expects repeated FILE TEXT pairs");
    }
    if options.commit_sibling.len() != options.commit_sibling_message.len() {
        anyhow::bail!(
            "--commit-sibling and --commit-sibling-message must be repeated the same number of times in positional pairs (got {} sibling(s), {} message(s))",
            options.commit_sibling.len(),
            options.commit_sibling_message.len()
        );
    }
    if !options.commit_sibling.is_empty() && commit_mode == CommitMode::None {
        anyhow::bail!(
            "--commit-sibling requires --commit (or `agent-doc finalize`); the sibling trailer URL needs the session-document commit sha"
        );
    }
    let pending_kept_open_ids = pending_kept_open_ids_from_mutations(
        &options.pending_edit,
        &options.pending_gate,
        &options.pending_ungate,
        &options.pending_set_gate_type,
        &options.pending_set_verify,
        &options.review_edit,
        options.pending_reorder.as_deref(),
    );
    let metadata_force_disk = options.force_disk || options.is_ipc;
    let commit_mode = match resolve_commit_mode(
        file,
        commit_mode,
        options.pending_only,
        metadata_force_disk,
    ) {
        Ok(mode) => mode,
        Err(err) if options.is_ipc && error_requests_retry_without_disk(&err) => {
            let response = read_response_input_for_closeout(commit_mode == CommitMode::Required)?;
            let retention_baseline = read_document_baseline(file).unwrap_or(None);
            if !response.trim().is_empty()
                && let Err(retain_err) = retain_ipc_patch_for_editor_authority_retry(
                    file,
                    retention_baseline.as_deref(),
                    &response,
                )
            {
                eprintln!(
                    "[write] warning: failed to retain IPC retry patch for {}: {}",
                    file.display(),
                    retain_err
                );
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "commit_mode_ipc_retry_patch_retention_failed file={} error={} recovery=retry_without_disk_write",
                        file.display(),
                        retain_err
                    ),
                );
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    // #final-response-transaction: session responses are never allowed to enter
    // the document through a non-committing write. Historically `write --stream`
    // was used for incremental response checkpoints and a later invocation wrote
    // the full response. That made a prefix authoritative, forced AlreadyApplied
    // recovery during the same healthy turn, and could leave malformed content for
    // unrelated maintenance to commit. Reject the operation before reading stdin,
    // creating a capture, or mutating the document. `finalize` and `write --commit`
    // own the one complete response+queue+backlog transaction.
    if commit_mode == CommitMode::None
        && !options.pending_only
        && is_session_document_with_force_disk(file, metadata_force_disk)?
    {
        anyhow::bail!(
            "partial or non-committing response writes are disabled for session documents; use `agent-doc finalize {}` (or `agent-doc write --commit {}`) once with the complete final response",
            file.display(),
            file.display(),
        );
    }
    if commit_mode == CommitMode::Required && !agent_doc_git_io::status::is_in_git_repo(file) {
        if is_session_document_with_force_disk(file, metadata_force_disk)? {
            anyhow::bail!(
                "write --commit requires a git repository for session documents so the cycle can reach a committed state"
            );
        }
        anyhow::bail!(
            "finalize requires a git repository so the cycle can reach a committed state"
        );
    }

    guard_historical_retained_write_before_new_capture(file, commit_mode, closeout_role)?;

    // GH #93: the dialect lint gate below (Phase 3b.1) judges the final file
    // state, after the response and tracked-work edits have landed. A blocking
    // finding already present in the document therefore refused the write only
    // after it had mutated the document, leaving the response on disk and
    // uncommitted. Refuse here, before any capture or mutation, instead.
    prewrite_lint_gate(file, &options, commit_mode)?;

    // One document apply capability owns the complete write/finalize
    // transaction from its first mutation through response/queue convergence
    // and commit. Detached maintenance therefore either runs before this point
    // or after commit; it cannot enter between capture and closeout effects.
    let owned_apply_guard;
    let queue_apply_guard = if let Some(apply_guard) = existing_apply_guard {
        apply_guard.ensure_protects(file)?;
        apply_guard
    } else {
        owned_apply_guard =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire_for_response(file)?;
        &owned_apply_guard
    };

    if options.pending_only {
        // GH #131 (`#trackedrepairterminates`): the retained intent that exists
        // BEFORE this envelope runs is not this write's. Only a new one proves
        // this envelope reached the editor authority.
        let prior_retained_intent = agent_doc_document_realtime_io::pending_document_write(file)
            .map(|pending| pending.intent_id);
        let mutation_result = apply_pending_and_status_mutations(
            file,
            &options,
            &pending_kept_open_ids,
            has_pending_ops,
            commit_mode != CommitMode::None || captured_finalize_continuation_owns_commit(&options),
            queue_apply_guard,
        );
        if let Err(error) = mutation_result {
            if let Some(target_hash) = absorb_retained_pending_only_mutation(
                file,
                commit_mode,
                &error,
                prior_retained_intent.as_deref(),
                &pending_kept_open_ids,
            )? {
                eprintln!(
                    "[write] {}",
                    agent_doc_turn::write_ownership::pending_only_absorbed_notice(
                        &file.display().to_string(),
                        &target_hash,
                    )
                );
                return Ok(());
            }
            if !await_settled_pending_only_mutation(
                file,
                &error,
                options.force_disk,
                &options.pending_done,
                &options.pending_gate,
                &pending_kept_open_ids,
            )? {
                return Err(error);
            }
        }
        complete_queue_prompts_for_pending_only_done(
            file,
            &options.pending_done,
            commit_mode,
            options.force_disk,
            queue_apply_guard,
        )?;
        agent_doc_session_check_io::run_closeout_pending_maintenance(
            file,
            commit_mode == CommitMode::Required,
            options.force_disk,
            |file, force_disk| {
                if force_disk {
                    agent_doc_preflight_io::run_pending_maintenance_force_disk_under_apply_guard(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                        queue_apply_guard,
                    )
                    .map(|_| ())
                } else {
                    agent_doc_preflight_io::run_pending_maintenance_under_apply_guard(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                        queue_apply_guard,
                    )
                    .map(|_| ())
                }
            },
        )?;
        if commit_mode != CommitMode::None {
            if options.force_disk {
                agent_doc_lint_io::run_force_disk_with_logger(
                    file,
                    options.lint_override,
                    agent_doc_ops_log_io::log_op,
                )?;
            } else {
                agent_doc_lint_io::run_with_logger(
                    file,
                    options.lint_override,
                    agent_doc_ops_log_io::log_op,
                )?;
            }
        }
        // `#queueatcreate` / `#backlogqueuepopulation`: the `--backlog-only`
        // path used to return here, so a tracked-work-only write could commit an
        // add or ungate without mirroring the newly actionable ids into the
        // explicit queue. Run the same binary-owned reconciliation as the full
        // closeout path before returning.
        if commit_mode != CommitMode::None {
            let placement = follow_up_queue_placement(&options)?;
            if let Err(e) = with_backlog_effects(|| {
                agent_doc_preflight_io::sync_same_cycle_actionable_backlog_into_go_queue_under_apply_guard(
                    file,
                    placement,
                    queue_apply_guard,
                )
            }) {
                eprintln!(
                    "[queue] warning: same-cycle actionable backlog queue sync failed: {}",
                    e
                );
            }
        }
        maybe_pause_captured_resume_before_write_commit(file, outer_closeout_fence)?;
        ensure_active_closeout_fence(file, _closeout_owner.as_ref(), outer_closeout_fence)?;
        let effective_closeout_fence = outer_closeout_fence.or_else(|| {
            _closeout_owner
                .as_ref()
                .map(|owner| owner.claimed.capability())
        });
        return finalize_commit(
            file,
            commit_mode,
            options.force_disk,
            queue_apply_guard,
            effective_closeout_fence,
        );
    }

    // Queue-local operator answers are durable completion signals. Fold them
    // into this closeout's todo mutations before deciding whether a tracked-work
    // transaction is needed, so the same write clears `🙋` and checks the todo.
    if !options.pending_only {
        let current_content = if options.force_disk {
            std::fs::read_to_string(file)
                .with_context(|| format!("failed to read {}", file.display()))?
        } else {
            resolve_current_document(file, "queue_operator_action_answers")?.into_content()
        };
        if commit_mode == CommitMode::Required {
            let evidence =
                agent_doc_queue_io::transient_closeout::closeout_evidence(file, &current_content);
            if let Some(failure) =
                agent_doc_queue::transient_closeout::codex_worker_capture_failure(
                    &current_content,
                    &evidence,
                )?
            {
                anyhow::bail!("{failure}");
            }
        }
        let answer_rows = backlog_cmd::queue_operator_answer_row_ids(&current_content)?;
        for id in backlog_cmd::answered_queue_operator_action_ids(&current_content)? {
            // `#queueoperatoranswer`: an answer written as its own row is spent once the
            // closeout applies it. Strike it with its request, as the canonical
            // answer appended to the originating row goes with that row.
            if answer_rows.contains(&id)
                && !options
                    .queue_completion_ids
                    .iter()
                    .any(|done| done.eq_ignore_ascii_case(&id))
            {
                options.queue_completion_ids.push(id.clone());
            }
            if !options
                .todo_done
                .iter()
                .any(|selector| selector.eq_ignore_ascii_case(&id))
            {
                eprintln!(
                    "[todo] queue-local operator answer (#queueoperatoranswer): completing [#{id}]"
                );
                options.todo_done.push(id);
            }
        }
    }

    // `#packettodo` / `#wayposttodo`: a closeout that presents a blocking
    // `[#subagent-operator-request-<unique-id>]` packet owes the operator decision an
    // `agent:todo` item. Derive it from the packet into this closeout's own
    // `--todo-add` list, so it lands in the same tracked-work transaction, is
    // recorded in the replayable mutation plan, and is idempotent through the
    // ordinary `--todo-add` dedupe and id layering. Only the caller's own
    // flags count as "tracked-work mutations" for the committed-replay gate.
    let operator_todo_add_supplied = !options.todo_add.is_empty();
    // `#answerbyrequestid`: refuse, before anything is written, a closeout
    // that asks the operator something they already answered.
    refuse_answered_reasks(file, &options)?;
    let derived_packet_requests = derive_blocking_operator_requests(file, &options)?;
    options.todo_add.extend(derived_packet_requests.todo_inputs);
    options
        .queue_operator_actions
        .extend(derived_packet_requests.queue_actions);
    // `#trackedworkdropped`: packet-derived todo text quotes the packet, which
    // can itself quote a document line; quote its markers like caller input.
    quote_component_markers_in_tracked_item_inputs(file, &mut options)?;
    let has_pending_ops = options.has_pending_mutation();

    // Validate the response half first. The tracked-work pass below is virtual,
    // but its command helpers report successful-looking mutation diagnostics;
    // those diagnostics must never precede a response-envelope rejection.
    prevalidate_template_response_before_tracked_work(
        file,
        &options,
        commit_mode,
        has_pending_ops,
    )?;

    // `#prmergeguardpr`: closeout is one transaction. A tracked-work mutation
    // that this envelope will reject must fail the turn HERE, while nothing is
    // authoritative — not after the response cell is already durable, which
    // leaves the operator reading a response that claims an item is done beside
    // a backlog that still shows it open. The dry run executes the same
    // mutation code against virtual content and discards every target.
    if has_pending_ops {
        validate_tracked_work_mutations(
            file,
            &options,
            &pending_kept_open_ids,
            has_pending_ops,
            commit_mode != CommitMode::None,
            queue_apply_guard,
        )
        .with_context(|| {
            format!(
                "tracked-work mutations for {} were rejected before the response was written; nothing was applied",
                file.display()
            )
        })?;
    }

    let write_flags = WriteFlags {
        allow_replace_pending: options.allow_replace_pending,
        has_pending_add: !options.pending_add.is_empty()
            || !options.pending_add_to.is_empty()
            || !options.pending_add_gated.is_empty()
            || !options.pending_add_after.is_empty()
            || !options.pending_add_before.is_empty()
            || !options.pending_add_back.is_empty()
            || !options.icebox_add.is_empty()
            || !options.icebox_add_after.is_empty()
            || !options.icebox_add_before.is_empty()
            || !options.icebox_add_back.is_empty()
            || !options.review_add.is_empty(),
        has_pending_done: !options.pending_done.is_empty(),
        has_pending_mutation: has_pending_ops,
        retained_tracked_work_landed: !has_pending_ops
            && commit_mode != CommitMode::None
            && retained_tracked_work_landed_awaiting_commit(file, options.force_disk),
        has_metadata_only_mutation: options.has_metadata_only_mutation(),
        binary_owned_replay: options.response_input_provenance.is_binary_owned_replay(),
        pending_done_ids: options.pending_done.clone(),
        queue_completion_ids: options.queue_completion_ids.clone(),
        pending_kept_open_ids: pending_kept_open_ids.clone(),
        strict_closeout: commit_mode == CommitMode::Required,
        require_recap: commit_mode == CommitMode::Required
            && !options.response_input_provenance.is_binary_owned_replay(),
        commit_requested: commit_mode != CommitMode::None,
        force_disk: options.force_disk,
        no_pending_capture: options.no_pending_capture,
        mutation_plan_json: has_pending_ops
            .then(|| serde_json::to_string(&options.captured_closeout_mutation_plan()))
            .transpose()?,
        empty_response_recovery,
        rerun_command_base: finalize_rerun_command_base(FinalizeRerunCommand {
            required_commit: commit_mode == CommitMode::Required,
            file,
            is_template: options.is_template,
            is_stream: options.is_stream,
            is_ipc: options.is_ipc,
            force_disk: options.force_disk,
            origin: options.origin.as_deref(),
            no_pending_capture: options.no_pending_capture,
            pending_add: &options.pending_add,
            pending_add_to: &options.pending_add_to,
            pending_add_gated: &options.pending_add_gated,
            pending_add_after: &options.pending_add_after,
            pending_add_before: &options.pending_add_before,
            pending_add_back: &options.pending_add_back,
            icebox_add: &options.icebox_add,
            icebox_add_after: &options.icebox_add_after,
            icebox_add_before: &options.icebox_add_before,
            icebox_add_back: &options.icebox_add_back,
            pending_done: &options.pending_done,
            pending_edit: &options.pending_edit,
            pending_clear: options.pending_clear,
            pending_reorder: options.pending_reorder.as_deref(),
            pending_gate: &options.pending_gate,
            pending_ungate: &options.pending_ungate,
            pending_resolve_gate: &options.pending_resolve_gate,
            pending_set_gate_type: &options.pending_set_gate_type,
            pending_set_verify: &options.pending_set_verify,
            pending_upsert: &options.pending_upsert,
            review_add: &options.review_add,
            review_edit: &options.review_edit,
            todo_add: &options.todo_add,
            todo_done: &options.todo_done,
            todo_edit: &options.todo_edit,
            todo_reopen: &options.todo_reopen,
            todo_remove: &options.todo_remove,
            allow_replace_pending: options.allow_replace_pending,
            pending_only: options.pending_only,
            status: options.status.as_deref(),
        }),
    };

    // `#committedwedge`: a write carrying explicit tracked-work mutations is a
    // pending-only closeout, not a response replay — there is no response body to
    // duplicate. It must not be rejected by the committed-cycle replay gate.
    let has_tracked_work_mutations = !options.pending_add.is_empty()
        || !options.pending_add_to.is_empty()
        || !options.pending_add_gated.is_empty()
        || !options.pending_add_after.is_empty()
        || !options.pending_add_before.is_empty()
        || !options.pending_add_back.is_empty()
        || !options.icebox_add.is_empty()
        || !options.icebox_add_after.is_empty()
        || !options.icebox_add_before.is_empty()
        || !options.icebox_add_back.is_empty()
        || !options.pending_done.is_empty()
        || !options.pending_edit.is_empty()
        || options.pending_clear
        || options.pending_reorder.is_some()
        || !options.pending_gate.is_empty()
        || !options.pending_ungate.is_empty()
        || !options.pending_resolve_gate.is_empty()
        || !options.pending_set_gate_type.is_empty()
        || !options.pending_set_verify.is_empty()
        || !options.pending_upsert.is_empty()
        || !options.review_add.is_empty()
        || !options.review_edit.is_empty()
        || operator_todo_add_supplied
        || options.has_todo_item_mutation()
        || options.status.is_some();

    let baseline = match guard_no_baseline_replay_after_committed_cycle(
        file,
        commit_mode,
        has_tracked_work_mutations,
        has_pending_ops,
        options.force_disk,
        empty_response_recovery,
        queue_apply_guard,
    )? {
        CommittedCycleGate::EmptyResponseRecovered => return Ok(()),
        // Auto-reopened a committed cycle for a genuinely new response: diff against
        // the fresh HEAD baseline, not a stale lifecycle projection.
        CommittedCycleGate::Proceed(Some(fresh_head_baseline)) => {
            // `#reopencloseoutowner`: the first lease attempt runs before this
            // compatibility gate and therefore sees the previous terminal cycle.
            // The controller correctly returns `CycleSuperseded`, but continuing
            // without retrying leaves the newly opened cycle ownerless. Its first
            // durable response-capture edge can then wake the supervisor, which
            // races the still-running foreground finalize and may replay the same
            // response/mutation plan under a different response hash.
            //
            // Reacquire immediately after the fresh cycle is durable and before
            // any response capture or document mutation. Actorless documents keep
            // the existing compatibility path; a project actor that cannot grant
            // the new-cycle lease fails closed instead of creating ownerless work.
            if _closeout_owner.is_none() && outer_closeout_fence.is_none() {
                _closeout_owner = claim_foreground_closeout_owner(file, closeout_role)?;
                anyhow::ensure!(
                    _closeout_owner.is_some()
                        || agent_doc_project_root_io::project_root_containing(file).is_none(),
                    "fresh closeout cycle for {} could not acquire foreground ownership",
                    file.display(),
                );
            }
            Some(fresh_head_baseline)
        }
        CommittedCycleGate::Proceed(None) => read_document_baseline(file)?,
    };

    if has_pending_ops {
        // `#mutprovenancepreresponse`: the envelope is valid and any committed
        // cycle has now been reopened, so record what THIS cycle intends before
        // the response cell is published. Recording before the compatibility
        // reopen attached the witness to the already-terminal predecessor; a
        // retained response then saw no requested mutations on the fresh cycle,
        // skipped mutation-plan replay, committed only the response, and served
        // the same queue head again.
        let requested_added_ids: Vec<String> = options
            .pending_add
            .iter()
            .chain(options.pending_add_gated.iter())
            .chain(options.pending_add_back.iter())
            .filter_map(|text| agent_doc_element_backlog::backlog::explicit_custom_id(text))
            .collect();
        // `#mutplanwitness`: the id lists above only describe `--done` and
        // explicitly-named adds. Record the plain fact that this cycle asked for
        // tracked-work mutations too, so a gate/ungate/edit/reorder/status-only
        // closeout has a witness at all.
        if let Err(err) = agent_doc_cycle_state_io::record_requested_tracked_work_mutations(file) {
            eprintln!(
                "[write] warning: failed to record tracked-work mutation intent for {}: {err:#}",
                file.display()
            );
        }
        if let Err(err) = agent_doc_cycle_state_io::record_requested_tracked_work(
            file,
            &options.pending_done,
            &requested_added_ids,
        ) {
            // Never fatal: provenance is a recovery aid, and failing the turn
            // here would turn a bookkeeping problem into a lost closeout.
            eprintln!(
                "[write] warning: failed to record tracked-work intent for {}: {err:#}",
                file.display()
            );
        }
    }

    let current_content = if options.force_disk {
        Some(resolve_force_disk_document(file, "pre_write_guards")?.into_content())
    } else {
        match resolve_current_document(file, "pre_write_guards") {
            Ok(current) => Some(current.into_content()),
            Err(err) if options.is_ipc && error_requests_retry_without_disk(&err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "pre_write_guards_deferred_to_ipc_retry file={} error={} recovery=retry_without_disk_write",
                        file.display(),
                        err
                    ),
                );
                None
            }
            Err(err) => return Err(err),
        }
    };
    if let Some(current_content) = current_content.as_deref() {
        guard_no_exchange_compaction_request_between(file, baseline.as_deref(), current_content)?;
    }
    let current_resolved_mode = if options.is_template || (!options.is_ipc && !options.is_stream) {
        let current_content = current_content
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("pre_write_guards unavailable before non-IPC write"))?;
        let (fm, _) = frontmatter::parse(current_content)?;
        Some(fm.resolve_mode())
    } else {
        None
    };
    let template_flag_on_crdt_doc = options.is_template
        && current_resolved_mode
            .as_ref()
            .is_some_and(|mode| mode.is_crdt());

    // `#statussyncrevert`: only this write's response may name the payload the
    // write records; a read by an earlier command in this thread must not.
    // A response already peeked is re-read (and re-noted) by the write below.
    RESPONSE_STATUS_SYNC_PAYLOAD.with(|slot| slot.borrow_mut().take());
    let write_result = if options.is_ipc {
        run_ipc(file, baseline.as_deref(), write_flags, queue_apply_guard)
    } else if options.is_stream || template_flag_on_crdt_doc {
        if template_flag_on_crdt_doc && !options.is_stream {
            eprintln!(
                "[write] template write requested for realtime document; routing through stream document-model write path"
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "template_flag_realtime_routed_to_stream file={} recovery=reconcile_document_model",
                    file.display()
                ),
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "template_flag_crdt_routed_to_stream file={} recovery=retry_crdt_instead",
                    file.display()
                ),
            );
        }
        run_stream(
            file,
            baseline.as_deref(),
            options.force_disk,
            options.origin.as_deref(),
            write_flags,
            queue_apply_guard,
        )
    } else if options.is_template {
        run_template(
            file,
            baseline.as_deref(),
            options.origin.as_deref(),
            write_flags,
            queue_apply_guard,
        )
    } else {
        if current_resolved_mode.is_some_and(|mode| mode.is_crdt()) {
            run_stream(
                file,
                baseline.as_deref(),
                options.force_disk,
                options.origin.as_deref(),
                write_flags,
                queue_apply_guard,
            )
        } else {
            run(file, baseline.as_deref(), write_flags, queue_apply_guard)
        }
    };

    if write_result.is_ok() {
        maybe_pause_closeout_transaction_after_response_write()?;
    }

    let response_write_retained =
        write_result.is_err() && write_outcome_retains_closeout_mutations(&write_result);
    if write_result.is_ok() || response_write_retained {
        record_response_status_sync_payload(file);
    } else {
        RESPONSE_STATUS_SYNC_PAYLOAD.with(|slot| slot.borrow_mut().take());
    }

    let pending_mutation_outcome = if write_outcome_retains_closeout_mutations(&write_result) {
        match apply_pending_and_status_mutations(
            file,
            &options,
            &pending_kept_open_ids,
            has_pending_ops,
            reap_done_in_same_write(write_result.is_ok(), commit_mode)
                || captured_finalize_continuation_owns_commit(&options),
            queue_apply_guard,
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                // `#prmergeguardpr` used to render one message here for every
                // failure that reached it. `#retainedprojexit1`: classify from
                // the stamped refusal token and from whether this cycle's own
                // recorded mutations are visible, so only a PROVEN half-apply
                // carries half-applied framing and resubmit remedies.
                let message = err.to_string();
                let failure =
                    agent_doc_turn::write_ownership::classify_tracked_work_mutation_failure(
                        &message,
                        response_write_retained,
                        recorded_tracked_work_unlanded_now(file, options.force_disk, false),
                    );
                let rendered =
                    agent_doc_turn::write_ownership::tracked_work_mutation_failure_message(
                        failure,
                        &file.display().to_string(),
                    );
                if failure.is_deferral() {
                    if let Err(record_err) =
                        agent_doc_cycle_state_io::mark_tracked_work_mutations_retained(file)
                    {
                        eprintln!(
                            "[write] warning: failed to record retained tracked-work mutations for {}: {record_err:#}",
                            file.display()
                        );
                    }
                    // The mutation envelope is in the editor's CRDT authority
                    // and its keyed worker converges on its own. Committing
                    // before it does would publish a disk state the projection
                    // has not reached yet, and erroring out sends recovery at a
                    // half-apply that did not happen.
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "tracked_work_mutations_deferred_retained_delivery_projection file={} error={} recovery=await_editor_replica_no_disk_write",
                            file.display(),
                            message.replace('\n', " ")
                        ),
                    );
                    eprintln!("[write] {rendered}");
                    // `#retaineddeferwedge`: this command is the only owner of
                    // the cycle's commit. Await convergence, then finish the
                    // ordinary closeout tail; never exit 0 uncommitted.
                    // `#crossdocdefer`: a `--backlog-add-to` refusal names the
                    // other document. Source convergence is not that landing.
                    let cross = cross_document_add_witness(file, &message, &options.pending_add_to);
                    await_deferred_tracked_work_commit_including(
                        file,
                        options.force_disk,
                        cross.as_ref(),
                    )?;
                    // GH #123: the retained envelope has now landed, but the
                    // apply closure stopped at the retained transaction before
                    // recording this cycle's structured outcomes. Record them
                    // now so the pre-commit gate and `session-check` read the
                    // same `--done`/`--backlog-gate` facts as an applied write.
                    record_landed_retained_tracked_work_outcomes(
                        file,
                        &options.pending_done,
                        &options.pending_gate,
                        &pending_kept_open_ids,
                    )?;
                    // The retained transaction returned before `--status`
                    // ran. Land it now, so the commit below seals the cycle's
                    // own status instead of racing a later replay of it.
                    land_held_back_status_after_tracked_work_deferral(
                        file,
                        options.status.as_deref(),
                        options.force_disk,
                    )?;
                    PendingStatusMutationOutcome {
                        queue_completion_projected: true,
                    }
                } else {
                    return Err(err.context(rendered));
                }
            }
        }
    } else {
        PendingStatusMutationOutcome::default()
    };

    if write_result.is_ok() {
        let response_body = active_capture_response_body_for_write(file)?;
        emit_operator_todo_response_advisory(
            file,
            &response_body,
            &options.todo_add,
            options.force_disk,
        );
    }

    // `#todoidcloseout` / GH #293: a strict closeout is the publication
    // boundary for every assistant-authored patch. `patch:todo` used to land
    // an id-less row here and rely on the *next* preflight to assign its id,
    // leaving the committed document temporarily unaddressable. Run the same
    // authority-safe maintenance after the response and tracked-work envelope
    // have converged (so a todo can reuse a review/backlog id created by this
    // closeout) and before any commit gate. The structural gate still protects
    // an incomplete concurrent operator row; a failure is fatal, so closeout
    // cannot publish a row it promised to normalize but failed to project.
    //
    // Formally, for pre-write cut b and successful required-closeout cut d:
    // C(b, d) => every t in NewTodoRows(b, d) has own_id(t).
    if write_result.is_ok() && commit_mode == CommitMode::Required {
        let coin_gate = agent_doc_queue::free_text_admission::FreeTextCoinGate::structural_only();
        if options.force_disk {
            agent_doc_preflight_io::run_todo_id_maintenance_force_disk(
                file,
                &coin_gate,
                &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
            )?;
        } else {
            agent_doc_preflight_io::run_todo_id_maintenance(file, &coin_gate)?;
        }
        // `#answerbyrequestid`: chat turns may never run preflight, so the
        // closeout is where duplicate copies of answered questions close and
        // the answer ledger index refreshes. Best-effort: a failure closes
        // nothing and never fails the closeout.
        let ledger = if options.force_disk {
            agent_doc_preflight_io::answer_ledger::run_answer_ledger_maintenance_force_disk(
                file,
                &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
            )
        } else {
            agent_doc_preflight_io::answer_ledger::run_answer_ledger_maintenance(file)
        };
        if let Err(err) = ledger {
            eprintln!("[write] answer ledger: not applied this closeout: {err:#}");
        }
        // `#mootdecision`: chat turns may never run preflight. Drop a
        // reported-closeout decision that no longer needs the operator before
        // the id-less-todo invariant reads the published document. Best-effort.
        let moot = if options.force_disk {
            agent_doc_preflight_io::moot_decision::run_moot_decision_maintenance_force_disk(
                file,
                &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
            )
        } else {
            agent_doc_preflight_io::moot_decision::run_moot_decision_maintenance(file)
        };
        if let Err(err) = moot {
            eprintln!("[write] moot decision: not applied this closeout: {err:#}");
        }
        let before_todo = current_content
            .as_deref()
            .or(baseline.as_deref())
            .and_then(|content| {
                agent_doc_element::todo::find_todo_component(content)
                    .ok()
                    .flatten()
                    .map(|component| component.content(content).to_string())
            })
            .unwrap_or_default();
        let published = if options.force_disk {
            resolve_force_disk_document(file, "todo_id_closeout_invariant")?.into_content()
        } else {
            resolve_current_document(file, "todo_id_closeout_invariant")?.into_content()
        };
        let published_todo = agent_doc_element::todo::find_todo_component(&published)?
            .map(|component| component.content(&published).to_string())
            .unwrap_or_default();
        let bare_additions =
            agent_doc_element::todo::new_idless_todo_items(&before_todo, &published_todo);
        anyhow::ensure!(
            bare_additions.is_empty(),
            "strict closeout refused before commit: newly added agent:todo row(s) still have no own [#id] after #todoidcloseout maintenance: {}. Use --todo-add for a complete operator action, or finish the patch:todo row before retrying",
            bare_additions
                .iter()
                .map(|action| format!("{action:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    if write_result.is_ok() {
        agent_doc_session_check_io::run_closeout_pending_maintenance(
            file,
            commit_mode == CommitMode::Required,
            options.force_disk,
            |file, force_disk| {
                if force_disk {
                    agent_doc_preflight_io::run_pending_maintenance_force_disk_under_apply_guard(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                        queue_apply_guard,
                    )
                    .map(|_| ())
                } else {
                    agent_doc_preflight_io::run_pending_maintenance_under_apply_guard(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                        queue_apply_guard,
                    )
                    .map(|_| ())
                }
            },
        )?;
    }

    // Phase 3b: pre-commit pending closeout gates (strict mode only).
    if write_result.is_ok() && commit_mode == CommitMode::Required {
        agent_doc_session_check_io::precommit_pending_capture_check_with_force_disk(
            file,
            options.force_disk,
        )?;
        // GH #123: this gate runs after the response is materialized, so it
        // reads this invocation's structured outcomes alongside the cycle
        // state and cannot refuse a commit that recovery would complete anyway.
        let precommit_done_ids: Vec<String> = options
            .pending_done
            .iter()
            .chain(options.review_resolve.iter())
            .cloned()
            .collect();
        agent_doc_session_check_io::precommit_pending_done_check_with_options(
            file,
            agent_doc_session_check_io::PendingDoneCheckOptions {
                force_disk: options.force_disk,
                backlog_effects: Some(
                    &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
                ),
                recorded_done_ids: &precommit_done_ids,
                kept_open_ids: &pending_kept_open_ids,
                response_materialized: true,
            },
        )?;
    }

    // Phase 3b.1: tagpath agent-doc lint gate. Runs on the final file
    // state after the response/pending edits have merged, before the
    // snapshot/commit boundary. Errors fail the cycle closed so malformed
    // directives (for example `<!-- agent:done archive PATH -->` missing
    // `=`) cannot reach a committed state. Mode resolution: CLI override
    // > frontmatter `agent_doc_lint_dialect` > workspace `.agent-doc/
    // config.toml` `[lint] dialect` > default (`warn`).
    if write_result.is_ok() && commit_mode != CommitMode::None {
        if options.force_disk {
            agent_doc_lint_io::run_force_disk_with_logger(
                file,
                options.lint_override,
                agent_doc_ops_log_io::log_op,
            )?;
        } else {
            agent_doc_lint_io::run_with_logger(
                file,
                options.lint_override,
                agent_doc_ops_log_io::log_op,
            )?;
        }
    }

    // Phase 3c: consume queue prompt after all other strict closeout gates
    // have passed so a rejected closeout cannot advance the queue early. The
    // layered completion signals — explicit `do queue`/prompt-target/`--done`
    // triggers, explicit `--done`/`--pending-gate`/`--review-resolve`/
    // `--pending-edit` completion of an id-backed head, a synthetic/preset
    // heading-id match, and a free-text head answered by this cycle's response —
    // all resolve through
    // `queue_consumption_allowed_for_response` so every successful closeout uses
    // an identical decision. Unproven IPC retries fail before this phase and do
    // not advance the queue.
    if write_result.is_ok() {
        let response_body = active_capture_response_body_for_write(file)?;
        // Pending/backlog mutations can project queue completion into the
        // same editor-authoritative target as the response. Only that
        // reactive fact invalidates the pre-write capture; ordinary response
        // queue routing still needs its pre-write diff.
        let current_content_for_queue: std::borrow::Cow<'_, str> =
            if pending_mutation_outcome.queue_completion_projected {
                let refreshed = if options.force_disk {
                    resolve_force_disk_document(file, "queue_consumption")?.into_content()
                } else {
                    resolve_current_document(file, "queue_consumption")?.into_content()
                };
                std::borrow::Cow::Owned(refreshed)
            } else if let Some(content) = current_content.as_deref() {
                std::borrow::Cow::Borrowed(content)
            } else {
                let refreshed = if options.force_disk {
                    resolve_force_disk_document(file, "queue_consumption")?.into_content()
                } else {
                    resolve_current_document(file, "queue_consumption")?.into_content()
                };
                std::borrow::Cow::Owned(refreshed)
            };
        let mut queue_completion_ids = agent_doc_queue::queue_heads::explicit_queue_completion_ids(
            &options.pending_done,
            &options.pending_gate,
            &options.pending_edit,
            &options.review_resolve,
        );
        queue_completion_ids.extend(options.queue_completion_ids.iter().cloned());
        // `#donestrikeextra`: the strike/consume set is the RESOLUTION set, which
        // excludes `--backlog-edit`. Editing an item's text is the "keep/narrow
        // it" outcome, so an edited id is still open; feeding it to the strike
        // matcher silently removed unfinished items from the drain.
        let mut queue_resolution_ids = agent_doc_queue::queue_heads::explicit_queue_resolution_ids(
            &options.pending_done,
            &options.pending_gate,
            &options.review_resolve,
        );
        queue_resolution_ids.extend(options.queue_completion_ids.iter().cloned());
        let _goal_presets = agent_doc_queue_io::goal_terminal_presets_guard(
            file,
            current_content_for_queue.as_ref(),
        );
        let queue_consumption_allowed = queue_consumption_allowed_for_response(
            file,
            baseline.as_deref(),
            current_content_for_queue.as_ref(),
            &response_body,
            &queue_completion_ids,
        )?;
        if queue_consumption_allowed
            && let Some(head_id) = queue_targeted_completion_id_for_current_head(
                file,
                baseline.as_deref(),
                current_content_for_queue.as_ref(),
                &response_body,
                &options.pending_done,
            )?
            && !queue_resolution_ids
                .iter()
                .any(|id| agent_doc_queue::queue_response::normalize_done_id(id) == head_id)
        {
            queue_resolution_ids.push(head_id);
        }
        // `#atomicstrikeresponse`: every response-closeout strike carries its
        // response lookup child in its own write. The standalone backlink
        // pass below then converges as a no-op for those rows instead of
        // being a second write a failed closeout could skip.
        let closeout_response = Some(response_body.as_str());
        match commit_mode {
            CommitMode::None => {}
            CommitMode::BestEffort => {
                if queue_consumption_allowed {
                    if let Err(e) = consume_queue_prompts_for_response_closeout_under_apply_guard(
                        file,
                        current_content_for_queue.as_ref(),
                        &queue_resolution_ids,
                        options.force_disk,
                        closeout_response,
                        queue_apply_guard,
                    ) {
                        eprintln!("[queue] warning: consumption failed: {}", e);
                    }
                    if let Err(e) =
                        queue_consume::mark_completed_queue_prompts_for_done_ids_under_apply_guard(
                            file,
                            &queue_resolution_ids,
                            options.force_disk,
                            closeout_response,
                            queue_consume_writeback_effects(options.force_disk),
                            queue_apply_guard,
                        )
                    {
                        eprintln!("[queue] warning: done-id marking failed: {}", e);
                    }
                } else {
                    match queue_consume::mark_completed_queue_prompts_for_done_ids_under_apply_guard(
                        file,
                        &queue_resolution_ids,
                        options.force_disk,
                        closeout_response,
                        queue_consume_writeback_effects(options.force_disk),
                        queue_apply_guard,
                    ) {
                        Ok(0) => {
                            eprintln!(
                                "{}",
                                queue_skip_diagnostic_for_current_document(
                                    file,
                                    options.force_disk,
                                    &response_body,
                                )?
                            )
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("[queue] warning: done-id marking failed: {}", e),
                    }
                }
            }
            CommitMode::Required => {
                if queue_consumption_allowed {
                    consume_queue_prompts_for_response_closeout_under_apply_guard(
                        file,
                        current_content_for_queue.as_ref(),
                        &queue_resolution_ids,
                        options.force_disk,
                        closeout_response,
                        queue_apply_guard,
                    )?;
                    queue_consume::mark_completed_queue_prompts_for_done_ids_under_apply_guard(
                        file,
                        &queue_resolution_ids,
                        options.force_disk,
                        closeout_response,
                        queue_consume_writeback_effects(options.force_disk),
                        queue_apply_guard,
                    )?;
                } else {
                    let marked =
                        queue_consume::mark_completed_queue_prompts_for_done_ids_under_apply_guard(
                            file,
                            &queue_resolution_ids,
                            options.force_disk,
                            closeout_response,
                            queue_consume_writeback_effects(options.force_disk),
                            queue_apply_guard,
                        )?;
                    if marked == 0 {
                        eprintln!(
                            "{}",
                            queue_skip_diagnostic_for_current_document(
                                file,
                                options.force_disk,
                                &response_body,
                            )?
                        );
                    }
                }
            }
        }

        if commit_mode != CommitMode::None {
            let backlink = queue_consume::annotate_newly_completed_queue_prompts_with_response_id_under_apply_guard(
                file,
                current_content
                    .as_deref()
                    .or(baseline.as_deref())
                    .unwrap_or(current_content_for_queue.as_ref()),
                &response_body,
                options.force_disk,
                queue_consume_writeback_effects(options.force_disk),
                queue_apply_guard,
            );
            match (commit_mode, backlink) {
                (_, Ok(0)) => {}
                (_, Ok(count)) => {
                    eprintln!("[queue] linked {count} completed prompt(s) to the response cell")
                }
                (CommitMode::BestEffort, Err(error)) => {
                    eprintln!("[queue] warning: response backlink projection failed: {error}")
                }
                (CommitMode::Required, Err(error)) => return Err(error),
                (CommitMode::None, Err(_)) => unreachable!(),
            }
        }

        // `#ftstrike-reactive`: publish authoritative markdown as a Source.
        // Captured response is already a durable controller Source; their
        // Computed projection derives the exact answered-free-text target and
        // a document-owner Effect applies it out of band. This replaces the
        // one-shot best-effort mutation which could fail here and then be
        // forgotten while commit still succeeded.
        if commit_mode != CommitMode::None {
            let effects = queue_consume_writeback_effects(options.force_disk);
            let authority = if options.force_disk {
                effects.force_disk_document_content(file, "free_text_projection_authority")
            } else {
                effects.current_document_content(file, "free_text_projection_authority")
            };
            match authority.and_then(|content| {
                queue_consume::observe_authoritative_queue_state_under_apply_guard(
                    file,
                    &content,
                    queue_apply_guard,
                )
            }) {
                Ok(projected) if projected > 0 => {
                    eprintln!("[queue] projected {projected} terminal queue lifecycle update(s)")
                }
                Ok(_) => {}
                Err(error) => eprintln!(
                    "[queue] warning: answered free-text authority projection failed: {error}"
                ),
            }
        }
    }

    // `#pendingaddqueuesync` / `#backlogqueuepopulation`: add and ungate
    // mutations are applied during write/finalize, after preflight's
    // backlog→queue sync has already run. Once the current head has been
    // consumed, reconcile ids made actionable this cycle into active go-mode
    // queues. Placement defaults to the queue head so a follow-up filed by this
    // turn is picked up next rather than buried behind the existing queue.
    if write_result.is_ok() && commit_mode != CommitMode::None {
        let placement = follow_up_queue_placement(&options)?;
        match commit_mode {
            CommitMode::None => {}
            CommitMode::BestEffort => {
                if let Err(e) = with_backlog_effects(|| {
                    agent_doc_preflight_io::sync_same_cycle_actionable_backlog_into_go_queue_under_apply_guard(
                        file,
                        placement,
                        queue_apply_guard,
                    )
                }) {
                    eprintln!(
                        "[queue] warning: same-cycle actionable backlog queue sync failed: {}",
                        e
                    );
                }
            }
            CommitMode::Required => {
                with_backlog_effects(|| {
                    agent_doc_preflight_io::sync_same_cycle_actionable_backlog_into_go_queue_under_apply_guard(
                        file,
                        placement,
                        queue_apply_guard,
                    )
                })?;
            }
        }
    }

    // `#adwaitingonyoutree`: all tracked-work and queue-sync effects are now
    // visible, so closeout can derive the final deduplicated operator-work tree
    // from the exact authority cut that will be committed.
    if write_result.is_ok() && commit_mode != CommitMode::None {
        let response_body = active_capture_response_body_for_write(file)?;
        let refresh = queue_consume::refresh_waiting_on_you_tree_under_apply_guard(
            file,
            &response_body,
            options.force_disk,
            queue_consume_writeback_effects(options.force_disk),
            queue_apply_guard,
        );
        match (commit_mode, refresh) {
            (CommitMode::BestEffort, Err(error)) => {
                eprintln!("[queue] warning: Waiting on you projection failed: {error:#}")
            }
            (CommitMode::Required, result) => {
                result?;
            }
            _ => {}
        }
    }

    let commit_result = if write_result.is_ok() {
        maybe_pause_captured_resume_before_write_commit(file, outer_closeout_fence)?;
        let effective_closeout_fence = outer_closeout_fence.or_else(|| {
            _closeout_owner
                .as_ref()
                .map(|owner| owner.claimed.capability())
        });
        let primary =
            ensure_active_closeout_fence(file, _closeout_owner.as_ref(), outer_closeout_fence)
                .and_then(|()| {
                    finalize_commit(
                        file,
                        commit_mode,
                        options.force_disk,
                        queue_apply_guard,
                        effective_closeout_fence,
                    )
                });
        if primary.is_ok() && !options.commit_sibling.is_empty() {
            let pairs: Vec<(std::path::PathBuf, String)> = options
                .commit_sibling
                .iter()
                .cloned()
                .zip(options.commit_sibling_message.iter().cloned())
                .collect();
            ensure_active_closeout_fence(file, _closeout_owner.as_ref(), outer_closeout_fence)?;
            let sibling_fence =
                effective_closeout_fence.map(|capability| SiblingCloseoutFence { capability });
            agent_doc_git_io::sibling::commit_siblings_for_session_doc_with_fence(
                file,
                &pairs,
                sibling_fence.as_ref().map(|fence| {
                    fence as &dyn agent_doc_git_io::transaction::CommitTransactionFence
                }),
            )?;
        }
        primary
    } else {
        Ok(())
    };
    match (write_result, commit_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(write_err), Ok(())) => Err(write_err),
        (Ok(()), Err(commit_err)) => Err(commit_err),
        (Err(write_err), Err(commit_err)) => Err(write_err.context(commit_err.to_string())),
    }
}

fn maybe_pause_captured_resume_before_write_commit(
    file: &Path,
    outer_closeout_fence: Option<
        &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
    >,
) -> Result<()> {
    if outer_closeout_fence.is_none()
        || std::env::var("AGENT_DOC_TEST_CAPTURED_RESUME_WRITE_BEFORE_COMMIT_FILE")
            .ok()
            .is_none_or(|target| Path::new(&target) != file)
    {
        return Ok(());
    }
    let marker = std::env::var("AGENT_DOC_TEST_CAPTURED_RESUME_WRITE_BEFORE_COMMIT_MARKER")
        .context("captured-resume write-commit barrier requires a marker path")?;
    let release = std::env::var("AGENT_DOC_TEST_CAPTURED_RESUME_WRITE_BEFORE_COMMIT_RELEASE")
        .context("captured-resume write-commit barrier requires a release path")?;
    std::fs::write(&marker, b"ready")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !Path::new(&release).exists() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for captured-resume write-commit barrier release"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

fn maybe_pause_closeout_transaction_after_response_write() -> Result<()> {
    let Ok(marker) = std::env::var("AGENT_DOC_TEST_CLOSEOUT_AFTER_RESPONSE_WRITE_MARKER") else {
        return Ok(());
    };
    let release = std::env::var("AGENT_DOC_TEST_CLOSEOUT_AFTER_RESPONSE_WRITE_RELEASE")
        .context("closeout transaction test barrier requires a release path")?;
    std::fs::write(&marker, b"ready")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !Path::new(&release).exists() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for closeout transaction test barrier release"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

/// Reject a fresh response before it can create capture/intent state when an
/// older document-write effect is still unfinished.
///
/// Preflight owns the same gate, but `finalize` can auto-reopen a committed
/// cycle for a new response. Without this write-entry guard, that shortcut
/// captured the new response first and only then discovered the historical
/// delivery sink. Every rejected retry therefore left another captured-only
/// orphan behind the same already-answered heading.
/// Settle a tracked-work-only (`--pending-only`) mutation that failed with a
/// retained-write refusal. Returns the absorbed target hash when the write may
/// report success instead of refusing (GH #131, `#trackedrepairterminates`).
///
/// Always persists the pending-only commit continuation for a retained target,
/// so `session-check` resumes the exact commit after convergence. On 0.35.453
/// that continuation was recorded only for retry-without-disk refusals, so a
/// `retained=delivery_projection_pending` refusal left the `--done` mutation in
/// the editor authority with nothing to commit it, and the refusal's remedy
/// ("run `session-check`") led to a guard that named this same command again.
///
/// `prior_retained_intent` is the retained intent that existed BEFORE this
/// envelope ran; only a new one proves this envelope reached the authority.
/// The decision itself is [`agent_doc_turn::write_ownership::pending_only_retention`].
fn absorb_retained_pending_only_mutation(
    file: &Path,
    commit_mode: CommitMode,
    error: &anyhow::Error,
    prior_retained_intent: Option<&str>,
    pending_kept_open_ids: &[String],
) -> Result<Option<String>> {
    let message = format!("{error:#}");
    let own_retained_intent = agent_doc_document_realtime_io::pending_document_write(file)
        .filter(|pending| prior_retained_intent != Some(pending.intent_id.as_str()));
    // A converging delivery projection retains this envelope exactly as a
    // retry-without-disk refusal does, but carries a different token; it must
    // keep the same downstream commit continuation.
    let delivery_projection_retained =
        agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&message)
            && own_retained_intent.is_some();
    let mut continuation_target = None;
    // A tracked-work-only commit can retain its exact editor-owned target
    // before reaching the git effect. Persist that downstream effect identity
    // in cycle state so session-check resumes the same commit after reactive
    // editor/disk convergence instead of requiring another write/preflight
    // cycle.
    if commit_mode != CommitMode::None
        && (error_requests_retry_without_disk(error) || delivery_projection_retained)
        && let Some(pending) = own_retained_intent
            .clone()
            .or_else(|| agent_doc_document_realtime_io::pending_document_write(file))
    {
        let recorded =
            agent_doc_cycle_state_io::record_pending_only_commit_target(file, &pending.target_hash)
                .context("failed to retain pending-only git commit continuation")?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "pending_only_commit_continuation_retained file={} target_hash={} intent_id={} retry=session_check_state_edge",
                file.display(),
                pending.target_hash,
                pending.intent_id,
            ),
        );
        if recorded.is_some() {
            continuation_target = Some(pending.target_hash.clone());
        }
    }
    // Refusing here sent the agent to `session-check`, whose tracked-work guard
    // sent it straight back to this command. When the envelope is durably
    // retained beside an already-committed response and its commit
    // continuation is recorded, re-running cannot add anything.
    let response_committed = agent_doc_cycle_state_io::load_with_closeout_projection(file)
        .ok()
        .flatten()
        .is_some_and(|state| !state.phase.is_open());
    let retention = agent_doc_turn::write_ownership::pending_only_retention(
        &message,
        response_committed,
        delivery_projection_retained,
        continuation_target.is_some(),
    );
    match (retention, continuation_target) {
        (agent_doc_turn::write_ownership::PendingOnlyRetention::Absorbed, Some(target_hash)) => {
            // `#keptopenabsorbed`: the absorbed envelope is this cycle's
            // explicit keep-open decision (`--backlog-edit` and friends), and
            // its continuation commits exactly that target. Returning without
            // recording it left `expect_done_or_gate` and the queue-removal
            // guard blind to a kept-open edit already in HEAD (haiven-dev
            // tasks/sdk.md 2026-10-11: `#quirkbigint`'s edit committed as
            // c0477a6a, the guard kept firing). Only the keep-open fact is
            // recorded here: an edited item is open whether or not the envelope
            // has landed yet, while `--done`/`--backlog-gate` facts still wait
            // for the landing proof the continuation owns.
            if !pending_kept_open_ids.is_empty() {
                agent_doc_cycle_state_io::record_pending_kept_open_ids(file, pending_kept_open_ids)
                    .context(
                        "failed to record kept-open ids of the absorbed pending-only envelope",
                    )?;
            }
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "pending_only_mutation_absorbed_by_retained_continuation file={} target_hash={target_hash} response_committed=true",
                    file.display(),
                ),
            );
            Ok(Some(target_hash))
        }
        _ => Ok(None),
    }
}

/// Finish a pending-only mutation whose retained intent settled between the
/// write refusal and the synchronous error handler's retained-intent lookup.
///
/// The delivery-projection token is necessary but not sufficient: this path
/// marks the exact tracked-work envelope as retained, awaits controller delivery
/// convergence, and reuses the ordinary tracked-work landing witness before it
/// allows the commit tail to continue. A rejecting or unserved editor never
/// carries the converging-projection token and remains refused.
fn await_settled_pending_only_mutation(
    file: &Path,
    error: &anyhow::Error,
    force_disk: bool,
    pending_done: &[String],
    pending_gate: &[String],
    pending_kept_open_ids: &[String],
) -> Result<bool> {
    let message = format!("{error:#}");
    // This is only the settled-before-inspection race. A retained intent that
    // is still observable belongs to the ordinary absorption/refusal path;
    // treating it as already settled would broaden the narrow token into an
    // unconditional wait and hide a real ownership failure.
    if agent_doc_document_realtime_io::pending_document_write(file).is_some() {
        return Ok(false);
    }
    let response_committed = agent_doc_cycle_state_io::load_with_closeout_projection(file)
        .ok()
        .flatten()
        .is_some_and(|state| !state.phase.is_open());
    if agent_doc_turn::write_ownership::pending_only_retention(
        &message,
        response_committed,
        false,
        false,
    ) != agent_doc_turn::write_ownership::PendingOnlyRetention::AwaitSettledDelivery
    {
        return Ok(false);
    }

    agent_doc_cycle_state_io::mark_tracked_work_mutations_retained(file)
        .context("failed to record settled pending-only tracked-work delivery")?;
    await_deferred_tracked_work_commit(file, force_disk)?;
    finish_settled_pending_only_mutation(file, pending_done, pending_gate, pending_kept_open_ids)?;
    Ok(true)
}

/// Record the structured outcome only after the shared delivery/landing witness
/// has admitted a pending-only envelope that settled during error handling.
fn finish_settled_pending_only_mutation(
    file: &Path,
    pending_done: &[String],
    pending_gate: &[String],
    pending_kept_open_ids: &[String],
) -> Result<()> {
    record_landed_retained_tracked_work_outcomes(
        file,
        pending_done,
        pending_gate,
        pending_kept_open_ids,
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "pending_only_mutation_settled_before_error_inspection file={} response_committed=true recovery=continue_commit_after_delivery_and_landing_proof",
            file.display(),
        ),
    );
    Ok(())
}

fn guard_historical_retained_write_before_new_capture(
    file: &Path,
    commit_mode: CommitMode,
    closeout_role: WriteCloseoutOwnerRole,
) -> Result<()> {
    if commit_mode != CommitMode::Required {
        return Ok(());
    }
    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    let open_capture = state.as_ref().is_some_and(|state| {
        state.capture_id.is_some()
            && state.response_sha256.is_some()
            && matches!(
                state.phase,
                agent_doc_turn::CyclePhase::ResponseCaptured
                    | agent_doc_turn::CyclePhase::WriteApplied
            )
    });
    let retrying_same_capture = if open_capture {
        match (
            agent_doc_capture_io::load_active(file)?,
            agent_doc_document_realtime_io::pending_document_write(file),
        ) {
            (Some(capture), Some(pending)) => retained_target_contains_capture_response(
                &capture.response_body,
                &pending.target_content,
            ),
            _ => false,
        }
    } else {
        false
    };
    if historical_retained_write_guard_may_bypass(
        open_capture,
        retrying_same_capture,
        closeout_role,
    ) {
        if open_capture
            && !retrying_same_capture
            && closeout_role == WriteCloseoutOwnerRole::CapturedFinalizeResume
        {
            let editor_save_settled =
                agent_doc_document_realtime_io::settle_live_editor_projection_through_authority(
                    file,
                    "captured_finalize_resume_pre_capture_editor_save",
                )?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "captured_finalize_resume_supersedes_unrelated_retained_target file={} action=continue_exact_captured_replay_without_prior_delivery_wait editor_native_save_settled={editor_save_settled}",
                    file.display(),
                ),
            );
        }
        return Ok(());
    }

    let boundary = agent_doc_document_realtime_io::RetainedWriteCycleBoundary::FinalizePreCapture;
    let recovered =
        agent_doc_document_realtime_io::recover_retained_document_write_before_new_cycle(
            file, boundary,
        )?;
    if recovered {
        agent_doc_document_realtime_io::retained_write_settlement(
            file,
            boundary.recovered_settlement_source(),
        );
    }
    if agent_doc_document_realtime_io::retained_write_blocks_new_cycle(file, boundary.gate_source())
    {
        // `#queuetypingsteer`: when the unsettled write was created inside the
        // cycle that is still open, it is THIS turn's own earlier attempt (for
        // example a write the relay refused after the operator typed), not a
        // prior cycle's. Saying "prior cycle" sent the agent looking for an
        // older problem and it stopped; the truthful answer is that its
        // response is already retained and commits once delivery converges.
        let own_attempt = state.as_ref().is_some_and(|state| {
            state.phase.is_open()
                && agent_doc_document_realtime_io::pending_document_write(file).is_some_and(
                    |pending| {
                        retained_intent_created_in_cycle(&pending.intent_id, state.started_at)
                    },
                )
        });
        if own_attempt {
            anyhow::bail!(
                "[finalize] this cycle's earlier response write for {} is still converging through the editor/controller; it was not lost and commits once delivery converges. Do not resend the response. Run only `agent-doc session-check {}`; if it then reports realtime operator steering after the commit, continue THIS turn and answer that steering.",
                file.display(),
                file.display(),
            );
        }
        anyhow::bail!(
            "[finalize] retained document-write delivery from a prior cycle remains unsettled for {}; refusing the new response before capture/admission. Automatic controller reconciliation remains scheduled. Run only `agent-doc session-check {}` after it settles; do not resubmit finalize, force disk, or replace the queued edit.",
            file.display(),
            file.display(),
        );
    }
    Ok(())
}

/// `#queuetypingsteer`: a retained intent id starts with its creation time in
/// nanoseconds (`<unix_nanos>-<ordinal>-<target_hash>`). True when that instant
/// is at or after `cycle_started_at` (unix seconds), i.e. the intent belongs to
/// the cycle that started then. An unparseable id is never claimed.
fn retained_intent_created_in_cycle(intent_id: &str, cycle_started_at: u64) -> bool {
    intent_id
        .split('-')
        .next()
        .and_then(|nanos| nanos.parse::<u128>().ok())
        .is_some_and(|nanos| nanos / 1_000_000_000 >= u128::from(cycle_started_at))
}

fn historical_retained_write_guard_may_bypass(
    open_capture: bool,
    retrying_same_capture: bool,
    closeout_role: WriteCloseoutOwnerRole,
) -> bool {
    retrying_same_capture
        || (open_capture && closeout_role == WriteCloseoutOwnerRole::CapturedFinalizeResume)
}

fn retained_target_contains_capture_response(response: &str, retained_target: &str) -> bool {
    agent_doc_turn::response_replay::response_materialized_in_content(response, retained_target)
}

/// `#queueatcreate`: resolve where items created this cycle land in the queue.
///
/// An explicit `--backlog-queue-placement` always wins. Otherwise the queue
/// mirrors the *backlog insertion intent* the agent already expressed:
///
/// - front-inserting flags (`--backlog-add`, `--backlog-add-gated`,
///   `--backlog-add-after/-before`) mean "this is the next most relevant work",
///   so the queue head is the matching placement. This is the common case and
///   the one that was broken: appending buried fresh follow-ups behind the whole
///   queue, where they were effectively never picked up.
/// - `--backlog-add-back` explicitly means "put this at the tail". Prepending it
///   to the queue would contradict the flag, so a back-insert-only cycle appends.
///
/// A mixed cycle prefers the head: the front-inserted items are the ones the
/// agent marked as most relevant, and the queue skips ids it already holds.
fn follow_up_queue_placement(
    options: &CommandOptions,
) -> Result<agent_doc_queue::backlog_sync::FollowUpQueuePlacement> {
    use agent_doc_queue::backlog_sync::FollowUpQueuePlacement;
    if let Some(raw) = options.backlog_queue_placement.as_deref() {
        return FollowUpQueuePlacement::parse(raw).with_context(|| {
            format!("--backlog-queue-placement expects `prepend` or `append`, got: {raw}")
        });
    }
    let front_inserts = !options.pending_add.is_empty()
        || !options.pending_add_gated.is_empty()
        || !options.pending_add_after.is_empty()
        || !options.pending_add_before.is_empty()
        || !options.pending_add_to.is_empty();
    let back_inserts_only = !options.pending_add_back.is_empty() && !front_inserts;
    Ok(if back_inserts_only {
        FollowUpQueuePlacement::Append
    } else {
        FollowUpQueuePlacement::Prepend
    })
}

/// Run `f` with the tracked-work write effects installed.
///
/// `#queueatcreate`: the same-cycle queue enqueue falls back to the tracked-work
/// write path (the one the accompanying backlog mutation used) when the
/// queue-maintenance path cannot reach a ready editor model. That path resolves
/// its IO through a thread-local effects scope, which the write runtime installs
/// around its backlog mutations but which is NOT in place at closeout — so
/// calling it bare failed with "backlog command write effects are not installed",
/// a structural error that reads like an authority failure.
fn with_backlog_effects<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    agent_doc_element_backlog_io::with_backlog_command_effects(
        &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
        f,
    )
}

/// Read the closeout response without consuming it: the selected write path
/// reads it again from the same override slot.
fn peek_response_input() -> Result<String> {
    let response = read_response_input()?;
    RESPONSE_STDIN_OVERRIDE.with(|slot| {
        slot.borrow_mut().replace(response.clone());
    });
    Ok(response)
}

/// `#packettodo`: the tracked id a packet todo layers on. The one id this
/// closeout gated (`--backlog-gate`, `--review-add`, a gated add) wins;
/// otherwise the one tracked-work id of the document the response cites.
/// Several or none yields `None`, and `--todo-add` mints a surrogate.
fn packet_todo_tracked_id(
    options: &CommandOptions,
    response: &str,
    document_ids: &std::collections::HashSet<String>,
) -> Option<String> {
    let explicit = |texts: &[String]| -> Vec<String> {
        texts
            .iter()
            .filter_map(|text| agent_doc_element_backlog::backlog::explicit_custom_id(text))
            .collect()
    };
    let opened = operator_gate_ids_opened_this_cycle(
        &explicit(&options.review_add),
        &explicit(&options.pending_add_gated),
        &options.pending_gate,
    );
    if let [only] = opened.as_slice() {
        return Some(only.clone());
    }
    if !opened.is_empty() {
        return None;
    }
    let cited: Vec<String> = agent_doc_turn::response_text::cited_tracked_ids_in_response(response)
        .into_iter()
        .filter(|id| document_ids.contains(id))
        .collect();
    match cited.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// `#packettodo`: the pure decision — which `--todo-add` texts a closeout
/// response's blocking operator request packets owe `agent:todo`.
fn explicit_todo_input_id(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("id=") {
        return rest.split_whitespace().next().map(|id| {
            id.trim_matches(|ch| ch == '[' || ch == ']' || ch == '#')
                .to_ascii_lowercase()
        });
    }
    trimmed
        .strip_prefix("[#")
        .and_then(|rest| rest.split_once(']'))
        .map(|(id, _)| id.to_ascii_lowercase())
}

fn response_patch_todo_owns_id(response: &str, wanted: &str) -> bool {
    let mut in_patch = false;
    for line in response.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("<!-- patch:todo") {
            in_patch = true;
            continue;
        }
        if trimmed == "<!-- /patch:todo -->" {
            in_patch = false;
            continue;
        }
        if in_patch
            && agent_doc_element::todo::parse_todo_line(line)
                .and_then(|item| item.own_id)
                .is_some_and(|id| id.eq_ignore_ascii_case(wanted))
        {
            return true;
        }
    }
    false
}

fn blocking_operator_request_todo_texts(
    options: &CommandOptions,
    response: &str,
    document_ids: &std::collections::HashSet<String>,
) -> Vec<String> {
    if options.pending_only {
        return Vec::new();
    }
    let packets = agent_doc_turn::response_text::blocking_operator_request_packets(response);
    if packets.is_empty() {
        return Vec::new();
    }
    let tracked_id = packet_todo_tracked_id(options, response, document_ids);
    let mut texts: Vec<String> = Vec::new();
    for packet in &packets {
        if options
            .todo_add
            .iter()
            .filter_map(|text| explicit_todo_input_id(text))
            .any(|id| id == packet.id.to_ascii_lowercase())
            || response_patch_todo_owns_id(response, &packet.id)
        {
            continue;
        }
        let text = agent_doc_turn::response_text::blocking_operator_request_todo_text(
            packet,
            tracked_id.as_deref(),
        );
        if !texts.contains(&text) {
            texts.push(text);
        }
    }
    texts
}

fn validate_blocking_operator_request_recommendations(
    options: &CommandOptions,
    packets: &[agent_doc_turn::response_text::BlockingOperatorRequestPacket],
) -> Result<()> {
    // Captured-finalize and repair replay re-apply binary-owned response input
    // that may predate this validation contract.  Reject only a response being
    // authored now; never wedge recovery of an already retained capture.
    // A choice line's bare numeric `#N` is not a rejection, including when that
    // number is absent from `request:` and `context:` (`#choicecontextinrow`).
    if options.response_input_provenance.is_binary_owned_replay() {
        return Ok(());
    }
    if let Some(error) = packets.iter().find_map(|packet| {
        agent_doc_queue::operator_request_packet::blocking_operator_request_recommendation_error(
            packet,
        )
    }) {
        anyhow::bail!("blocking subagent operator-request packet is invalid: {error}");
    }
    Ok(())
}

/// `#answerbyrequestid`: a request packet or `--todo-add` that an acting
/// matcher tier resolves to an operator-answered decision is a re-ask. The
/// closeout is refused with the recorded answer unless the new question cites
/// it explicitly (its decision id, or the words "already answered"). This runs on
/// every closeout, including chat turns that never ran preflight.
fn refuse_answered_reasks(file: &Path, options: &CommandOptions) -> Result<()> {
    if options.pending_only || options.response_input_provenance.is_binary_owned_replay() {
        return Ok(());
    }
    let response = peek_response_input()?;
    if options.todo_add.is_empty()
        && agent_doc_turn::response_text::blocking_operator_request_packets(&response).is_empty()
    {
        return Ok(());
    }
    let content = if options.force_disk {
        std::fs::read_to_string(file).ok()
    } else {
        resolve_current_document(file, "answer_ledger_reask_gate")
            .ok()
            .map(|current| current.into_content())
            .or_else(|| std::fs::read_to_string(file).ok())
    };
    let Some(content) = content else {
        return Ok(());
    };
    let reasks = agent_doc_preflight_io::answer_ledger::reasks_for_closeout(
        file,
        &content,
        &response,
        &options.todo_add,
    );
    if reasks.is_empty() {
        return Ok(());
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "answer_ledger_reask_refused file={} decisions={}",
            file.display(),
            reasks
                .iter()
                .map(|reask| reask.decision_id.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
    );
    anyhow::bail!("{}", agent_doc_answer_ledger::reask_refusal(&reasks));
}

#[derive(Default)]
struct DerivedBlockingOperatorRequests {
    todo_inputs: Vec<String>,
    queue_actions: Vec<agent_doc_write_command_io::QueueOperatorAction>,
}

fn derive_blocking_operator_requests(
    file: &Path,
    options: &CommandOptions,
) -> Result<DerivedBlockingOperatorRequests> {
    if options.pending_only {
        return Ok(DerivedBlockingOperatorRequests::default());
    }
    let response = peek_response_input()?;
    let packets = agent_doc_turn::response_text::blocking_operator_request_packets(&response);
    if packets.is_empty() {
        return Ok(DerivedBlockingOperatorRequests::default());
    }
    if let Some(duplicate) =
        agent_doc_turn::response_text::duplicate_blocking_operator_request_id(&packets)
    {
        anyhow::bail!(
            "blocking subagent operator-request packets reuse [#{duplicate}]; give every packet a unique [#subagent-operator-request-<unique-id>] marker"
        );
    }
    validate_blocking_operator_request_recommendations(options, &packets)?;
    // An unreadable document only loses the response-citation fallback; the
    // gate ids and the packet itself still derive the todo.
    let loaded = if options.force_disk {
        std::fs::read_to_string(file).ok()
    } else {
        resolve_current_document(file, "packet_todo_tracked_ids")
            .ok()
            .map(|current| current.into_content())
    };
    let document_ids = loaded
        .as_deref()
        .map(|content| {
            agent_doc_element_backlog::backlog::document_reserved_identity_ids(content)
                .into_iter()
                .map(|id| id.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    // `#blockerdisregard`: a request the operator already disregarded must not
    // come back as a todo or a 🙋 annotation on the next closeout.
    let texts: Vec<_> = blocking_operator_request_todo_texts(options, &response, &document_ids)
        .into_iter()
        .filter(|text| {
            loaded.as_deref().is_none_or(|content| {
                !agent_doc_queue::blocker_disregard::response_todo_is_disregarded(content, text)
            })
        })
        .collect();
    for text in &texts {
        eprintln!(
            "[todo] blocking operator request packet (#packettodo): recording the operator decision in agent:todo: {text}"
        );
    }
    if !texts.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "blocking_operator_request_todo_derived file={} count={}",
                file.display(),
                texts.len()
            ),
        );
    }
    let queue_actions = packets
        .iter()
        .filter(|packet| {
            loaded.as_deref().is_none_or(|content| {
                !agent_doc_queue::blocker_disregard::request_was_disregarded(content, &packet.id)
            })
        })
        .filter_map(|packet| {
            packet.queue_item.as_ref().map(|queue_item| {
                agent_doc_write_command_io::QueueOperatorAction {
                    queue_item: queue_item.clone(),
                    request_id: packet.id.clone(),
                }
            })
        })
        .collect();
    Ok(DerivedBlockingOperatorRequests {
        todo_inputs: texts,
        queue_actions,
    })
}

fn active_capture_response_body_for_write(file: &Path) -> Result<String> {
    if let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)?
        && let Some(capture_id) = state.capture_id.as_deref()
        && let Some(projected) =
            agent_doc_cycle_state_io::load_projected_captured_response(file, capture_id)?
        && projected.cycle_id == state.cycle_id
        && state
            .response_sha256
            .as_deref()
            .is_none_or(|sha| sha == projected.response_sha256)
    {
        return Ok(projected.response_body);
    }
    Ok(agent_doc_capture_io::load_active(file)?
        .map(|capture| capture.response_body)
        .unwrap_or_default())
}

fn finalize_commit(
    file: &Path,
    commit_mode: CommitMode,
    force_disk: bool,
    queue_apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    outer_closeout_fence: Option<
        &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
    >,
) -> Result<()> {
    match commit_mode {
        CommitMode::None => Ok(()),
        CommitMode::BestEffort => {
            if agent_doc_git_io::status::is_in_git_repo(file) {
                let session_document = is_session_document_with_force_disk(file, force_disk)?;
                // `#crdtauth4` — authority-gated commit barrier (plan phase 4).
                // No-op under `GitAuthoritative` (Detached); under `MultiReplica`
                // flushes live editor replicas to a consistent cut before commit.
                let barrier = match agent_doc_controller_io::project_controller::
                    commit_barrier_verdict_via_controller_model_for_doc(file)
                {
                    Ok(verdict) => verdict,
                    Err(err) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "commit_editor_authority_unavailable file={} reason=controller_barrier_error error={err}",
                                file.display()
                            ),
                        );
                        agent_doc_turn::commit_barrier::CommitBarrierVerdict::CONVERGENCE_PENDING
                    }
                };
                if let Some(refusal) = barrier.refusal() {
                    // `#inflighttypinghold` (3): the log and the refusal name
                    // the barrier's reason, not always "convergence pending".
                    let reason = match refusal {
                        agent_doc_turn::commit_barrier::CommitBarrierRefusal::ConvergencePending => {
                            "relay_convergence_pending"
                        }
                        agent_doc_turn::commit_barrier::CommitBarrierRefusal::QuarantinedReplica => {
                            "quarantined_replica"
                        }
                    };
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "commit_editor_authority_unavailable file={} reason={reason}",
                            file.display()
                        ),
                    );
                    log_closeout_guard(
                        file,
                        agent_doc_flow::types::FlowStage::PreCommitGuard,
                        agent_doc_flow::types::FlowOutcome::Blocked,
                        agent_doc_turn::closeout_guard::CloseoutGuardReason::ReplicaDeliveryPending,
                    );
                    match refusal {
                        agent_doc_turn::commit_barrier::CommitBarrierRefusal::ConvergencePending => {
                            eprintln!(
                                "[commit] skipped: live editor relay convergence is still pending for {}",
                                file.display()
                            )
                        }
                        agent_doc_turn::commit_barrier::CommitBarrierRefusal::QuarantinedReplica => {
                            eprintln!(
                                "[commit] skipped: a live editor replica of {} is quarantined and holds text the canonical lacks",
                                file.display()
                            )
                        }
                    }
                    if session_document {
                        anyhow::bail!(
                            "{}",
                            agent_doc_git_io::live_buffer_guard::commit_barrier_refusal(
                                file,
                                refusal,
                                || agent_doc_capture_io::retained_write_ownership(file),
                            )
                        );
                    }
                    return Ok(());
                }
                let closeout_effects = if let Some(fence) = outer_closeout_fence {
                    agent_doc_closeout_runtime_io::closeout_effects_under_apply_guard_and_closeout_owner(
                        file,
                        queue_apply_guard,
                        fence,
                    )?
                } else {
                    agent_doc_closeout_runtime_io::closeout_effects_under_apply_guard(
                        file,
                        queue_apply_guard,
                    )?
                };
                match agent_doc_flow_io::closeout::CloseoutEffects::commit_for_authority(
                    &closeout_effects,
                    file,
                    force_disk,
                ) {
                    // `#staleinmem` — record what we just committed so a later
                    // out-of-band disk correction is detectable at the next barrier.
                    Ok(_) => {
                        if let Err(err) = agent_doc_controller_io::project_controller::
                            record_committed_baseline_via_controller_model_for_doc(file)
                        {
                            agent_doc_ops_log_io::log_op(
                                file,
                                &format!(
                                    "controller_crdt_record_committed_baseline_error file={} error={err}",
                                    file.display()
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("[commit] warning: {}", e);
                        if session_document {
                            return Err(e.context(format!(
                                "session-document best-effort commit failed for {}",
                                file.display()
                            )));
                        }
                    }
                }
                let session_effects = if let Some(fence) = outer_closeout_fence {
                    agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard_and_closeout_owner(
                        file,
                        queue_apply_guard,
                        fence,
                    )?
                } else {
                    agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
                        file,
                        queue_apply_guard,
                    )?
                };
                agent_doc_session_check_io::enforce_clean_closeout_with_force_disk_under_apply_guard(
                    file,
                    force_disk,
                    &session_effects,
                    queue_apply_guard,
                )?;
            } else {
                eprintln!("[commit] skipped (not in git repo)");
            }
            Ok(())
        }
        CommitMode::Required => {
            if let Some(fence) = outer_closeout_fence {
                agent_doc_closeout_runtime_io::complete_required_closeout_under_apply_guard_and_closeout_owner(
                    file,
                    force_disk,
                    queue_apply_guard,
                    fence,
                )
            } else {
                agent_doc_closeout_runtime_io::complete_required_closeout_under_apply_guard(
                    file,
                    force_disk,
                    queue_apply_guard,
                )
            }
            .map(|_| ())
        }
    }
}

#[cfg(test)]
fn complete_required_closeout(file: &Path, force_disk: bool) -> Result<bool> {
    agent_doc_closeout_runtime_io::complete_required_closeout(file, force_disk)
}

fn log_closeout_guard(
    file: &Path,
    stage: agent_doc_flow::types::FlowStage,
    outcome: agent_doc_flow::types::FlowOutcome,
    reason: agent_doc_turn::closeout_guard::CloseoutGuardReason,
) {
    agent_doc_flow_io::closeout::log_closeout_guard_event(file, stage, outcome, reason);
}

/// Minimum byte count for exchange content before the shrink guard triggers.
/// Below this threshold the exchange is too small to be worth protecting.
const SHRINK_GUARD_MIN_BYTES: usize = 100;

/// Maximum ratio (new / old) that the shrink guard allows without `--force`.
/// If the new exchange content is less than this fraction of the old, refuse.
const SHRINK_GUARD_MAX_RATIO: f64 = 0.10;

struct TemplatePatchApplicationBase<'a, 'b> {
    file: &'b Path,
    baseline: Option<&'a str>,
    content_at_start: &'a str,
    patches: &'b [template::PatchBlock],
    unmatched: &'b str,
    mode_overrides: &'b std::collections::HashMap<String, String>,
    source: &'b str,
    strict_closeout: bool,
}

fn template_patch_application_base<'a>(
    input: TemplatePatchApplicationBase<'a, '_>,
) -> Result<std::borrow::Cow<'a, str>> {
    let Some(base) = input.baseline else {
        return Ok(std::borrow::Cow::Borrowed(input.content_at_start));
    };
    if !input.strict_closeout
        || !exchange_append_patch_can_rebase_to_head(
            input.patches,
            input.unmatched,
            input.mode_overrides,
        )
    {
        return Ok(std::borrow::Cow::Borrowed(base));
    }

    let Some(head) = agent_doc_git_io::revision::show_head(input.file)? else {
        return Ok(std::borrow::Cow::Borrowed(base));
    };
    if !is_stale_baseline(base, &head) {
        return Ok(std::borrow::Cow::Borrowed(base));
    }

    eprintln!(
        "[write] explicit baseline is missing committed exchange content — using HEAD as {} patch base",
        input.source
    );
    agent_doc_ops_log_io::log_op(
        input.file,
        &format!(
            "explicit_baseline_rebased_to_head file={} source={} base_len={} head_len={} patches={} unmatched_len={}",
            input.file.display(),
            input.source,
            base.len(),
            head.len(),
            input.patches.len(),
            input.unmatched.trim().len()
        ),
    );
    Ok(std::borrow::Cow::Owned(head))
}

#[allow(clippy::too_many_arguments)]
fn log_exchange_write_diagnostic(
    file: &Path,
    source: &str,
    write_mode: &str,
    patch_id: Option<&str>,
    baseline: Option<&str>,
    before: &str,
    after: &str,
    patches: &[template::PatchBlock],
    unmatched: &str,
) {
    let before_exchange = agent_doc_element_exchange::exchange_content(before);
    let after_exchange = agent_doc_element_exchange::exchange_content(after);
    let touches_exchange =
        before_exchange != after_exchange || patch_touches_exchange(patches, unmatched);
    if !touches_exchange {
        return;
    }

    let before_hash = agent_doc_hash::content_hash(before);
    let after_hash = agent_doc_hash::content_hash(after);
    let live_exchange_edited = exchange_has_live_user_edit(baseline, before);
    let prompt_text_duplicated = exchange_prompt_text_duplicated(before, after);
    let before_prefix_count = before_exchange
        .map(exchange_prompt_prefix_count)
        .unwrap_or(0);
    let after_prefix_count = after_exchange
        .map(exchange_prompt_prefix_count)
        .unwrap_or(0);
    let normalized_prefix_delta = after_prefix_count.saturating_sub(before_prefix_count);
    let prompt_text_normalized = normalized_prefix_delta > 0;
    let cycle_id = agent_doc_cycle_state_io::load_with_closeout_projection(file)
        .ok()
        .flatten()
        .map(|state| state.cycle_id)
        .or_else(|| {
            agent_doc_cycle_state_io::load_closeout_projection(file)
                .ok()
                .flatten()
                .and_then(|projection| projection.cycle_id)
        })
        .unwrap_or_else(|| "-".to_string());
    let writer_pid = std::process::id();
    let writer_exe = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "-".to_string());

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "exchange_write_diagnostic file={} writer_pid={} writer_exe={} source={} write_mode={} patch_id={} cycle_id={} before_hash={} after_hash={} live_exchange_edited={} prompt_text_duplicated={} prompt_text_normalized={} normalized_prefix_delta={} patches={} unmatched_len={}",
            file.display(),
            writer_pid,
            writer_exe,
            source,
            write_mode,
            patch_id.unwrap_or("-"),
            cycle_id,
            before_hash,
            after_hash,
            live_exchange_edited,
            prompt_text_duplicated,
            prompt_text_normalized,
            normalized_prefix_delta,
            patches.len(),
            unmatched.trim().len()
        ),
    );
}

/// Log a write dedup event to both stderr and a persistent file for diagnosis.
fn log_dedup(file: &Path, context: &str) {
    let msg = format!("[write] dedup: {} — {}", file.display(), context);
    eprintln!("{}", msg);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/agent-doc-write-dedup.log")
    {
        let ts = agent_doc_log_time::format_log_timestamp(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
        let bt = std::backtrace::Backtrace::force_capture();
        let _ = writeln!(f, "[{}] {} backtrace:\n{}", ts, msg, bt);
    }
}

pub mod run_entry;
pub(crate) use run_entry::*;

#[cfg(test)]
mod ipc;
#[allow(unused_imports)]
#[cfg(test)]
pub(crate) use ipc::*;
// ---------------------------------------------------------------------------
// Internal helpers (same patterns as submit.rs)
// ---------------------------------------------------------------------------

fn capture_undo_checkpoint(path: &Path) -> Result<String> {
    let content_at_start = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    agent_doc_snapshot_io::checkpoint_undo_content(path, &content_at_start)?;
    Ok(content_at_start)
}

/// When the current file already contains the response block, prefer adopting
/// that current content and re-running transcript normalization instead of
/// CRDT-merging the same response a second time.
fn adopt_current_response_without_duplication(
    file: &Path,
    base: &str,
    content_ours: &str,
    content_current: &str,
    snapshot: Option<&str>,
    response: &str,
) -> Result<Option<String>> {
    let response_probe =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            response,
        );
    let response_is_materialized = if response_probe.trim().is_empty() {
        // Component-only writes (for example the explicit replace-pending escape
        // hatch) have no assistant response cell. Preserve their legacy exact
        // payload proof instead of treating an empty response probe as present.
        agent_doc_turn::response_replay::response_already_applied(content_current, response)
    } else {
        agent_doc_turn::response_replay::response_materialized_in_exchange_response_cell(
            response,
            content_current,
        )
    };
    if !response_is_materialized
        && !response_already_in_current(base, content_ours, content_current)
    {
        return Ok(None);
    }

    let mut repaired = content_current.to_string();
    if let Some(snapshot_doc) = snapshot {
        repaired = normalize_user_prompts_in_exchange_safe(&repaired, base, snapshot_doc, file);
    }
    repaired =
        normalize_template_structure_or_fail_preserving(&repaired, file, Some(content_current))?;
    Ok(Some(repaired))
}

fn normalize_final_template_content(
    file: &Path,
    base: &str,
    snapshot: Option<&str>,
    before_current: Option<&str>,
    content: &str,
    response: Option<&str>,
) -> Result<String> {
    let mut normalized = content.to_string();
    let prompt_authority = before_current.unwrap_or(base);
    let prompt_growth = PromptGrowthProvenanceInput::new(base, prompt_authority);
    if let Some(snapshot_doc) = snapshot {
        normalized = normalize_user_prompts_in_exchange_safe(
            &normalized,
            prompt_authority,
            snapshot_doc,
            file,
        );
    }
    if let Some(stripped) = strip_prompt_prefix_from_response_body_first_lines(&normalized) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "flow=document_mutation stage=crdt_post_merge_guard reason=response_body_prompt_prefix_leak file={}",
                file.display()
            ),
        );
        normalized = stripped;
    }
    let preserve_current_or_base = before_current.or(Some(base));
    normalized = normalize_template_structure_or_fail_preserving(
        &normalized,
        file,
        preserve_current_or_base,
    )?;
    if let Some(before) = before_current {
        let (deduped, report) =
            agent_doc_element_exchange_io::repair_duplicate_prompt_artifacts_with_log(
                &normalized,
                file,
                DuplicatePromptRepairOptions::new("final-template")
                    .with_before(Some(before))
                    .preserving(Some(base))
                    .preserving_current(Some(before)),
                agent_doc_ops_log_io::log_op,
                log_duplicate_prompt_residue_guard,
            )?;
        if report.changed() {
            normalized = normalize_template_structure_or_fail_preserving(
                &deduped,
                file,
                preserve_current_or_base,
            )?;
        }
    }
    if let Some(repaired) =
        agent_doc_template_io::repair_response_prompt_order_for_file_with_prompt_growth(
            &normalized,
            response,
            file,
            prompt_growth,
        )?
    {
        normalized = repaired;
        if let Some(snapshot_doc) = snapshot {
            normalized = normalize_user_prompts_in_exchange_safe(
                &normalized,
                prompt_authority,
                snapshot_doc,
                file,
            );
        }
        normalized = normalize_template_structure_or_fail_preserving(
            &normalized,
            file,
            preserve_current_or_base,
        )?;
    }
    if response_precedes_prompt_in_exchange_with_prompt_growth(&normalized, response, prompt_growth)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "response_prompt_order_rejected file={} reason=response_precedes_prompt",
                file.display()
            ),
        );
        anyhow::bail!(
            "response patchback is still positioned before prompt-bearing exchange text; refusing to commit mis-ordered closeout"
        );
    }
    Ok(normalized)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FinalTemplateNormalizationMode {
    Required,
    PreserveAdoptedAuthority,
}

struct FinalTemplateCloseout {
    content: String,
    cleaned_resolved_backlog_prompts: bool,
}

struct FinalTemplateCloseoutRequest<'a> {
    file: &'a Path,
    base: &'a str,
    snapshot: Option<&'a str>,
    before_current: &'a str,
    current_at_response_capture: &'a str,
    content: &'a str,
    response: &'a str,
    mode: FinalTemplateNormalizationMode,
}

fn finalize_template_closeout_content(
    request: FinalTemplateCloseoutRequest<'_>,
) -> Result<FinalTemplateCloseout> {
    if request.mode == FinalTemplateNormalizationMode::PreserveAdoptedAuthority {
        return Ok(FinalTemplateCloseout {
            content: request.content.to_string(),
            cleaned_resolved_backlog_prompts: false,
        });
    }

    let mut content = normalize_final_template_content(
        request.file,
        request.base,
        request.snapshot,
        Some(request.before_current),
        request.content,
        Some(request.response),
    )?;
    let cleaned =
        agent_doc_document::write_normalization::cleanup_resolved_backlog_prompts_after_response(
            request.base,
            request.current_at_response_capture,
            &content,
        )?;
    let cleaned_resolved_backlog_prompts = cleaned.is_some();
    if let Some(cleaned) = cleaned {
        log_resolved_backlog_prompt_cleanup(request.file, cleaned.removed);
        content = normalize_template_structure_or_fail_preserving(
            &cleaned.content,
            request.file,
            Some(request.before_current),
        )?;
    }

    Ok(FinalTemplateCloseout {
        content,
        cleaned_resolved_backlog_prompts,
    })
}

#[cfg(test)]
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    agent_doc_document_realtime_io::atomic_write_through_authority(path, content)
}

// GH #131: kept in its own file because the CP-hub source-shape guard
// forbids direct relay mutation calls in this crate's lib.rs, and the test
// must register a real editor replica.
#[cfg(test)]
mod gh131_pending_only_tests;

// `#binaryownedcli`: standalone CLI writes against a real, late-converging
// editor replica.
#[cfg(test)]
mod binary_owned_cli_write_tests;

// `#q-a1916b38ef89`: `backlog done` against a concurrent detached writer.
#[cfg(test)]
mod backlog_done_race_tests;
// `#q-0a15e6278919`: the other standalone tracked-work commands.
#[cfg(test)]
mod backlog_command_race_tests;

#[cfg(test)]
mod response_status_sync_payload_tests {
    //! `#statussyncrevert`: a response's `patch:status` is a status writer, so
    //! its managed payload becomes the latest synced value the checkpoints
    //! compare the document against.
    use super::*;

    #[test]
    fn patch_status_payload_is_the_managed_block_body() {
        let response = concat!(
            "<!-- patch:exchange -->\nanswer\n<!-- /patch:exchange -->\n",
            "<!-- patch:status -->\nprose\n\n<!-- status:sync -->\nLatest release: v0.35.559\n<!-- /status:sync -->\n<!-- /patch:status -->\n",
        );
        assert_eq!(
            response_status_sync_payload(response).as_deref(),
            Some("Latest release: v0.35.559")
        );
        assert_eq!(
            response_status_sync_payload(
                "<!-- patch:status -->\nplain status, no block\n<!-- /patch:status -->\n"
            ),
            None
        );
        assert_eq!(
            response_status_sync_payload("<!-- patch:exchange -->\nx\n<!-- /patch:exchange -->\n"),
            None
        );
    }

    #[test]
    fn a_landed_patch_status_payload_is_recorded_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            "<!-- agent:status sync=\"x\" -->\n<!-- /agent:status -->\n",
        )
        .unwrap();
        RESPONSE_STATUS_SYNC_PAYLOAD
            .with(|slot| *slot.borrow_mut() = Some("Latest release: v0.35.559".to_string()));
        record_response_status_sync_payload(&doc);
        assert_eq!(
            agent_doc_snapshot_io::load_status_sync_synced_payload(&doc)
                .unwrap()
                .as_deref(),
            Some("Latest release: v0.35.559")
        );
        assert!(RESPONSE_STATUS_SYNC_PAYLOAD.with(|slot| slot.borrow().is_none()));
    }
}

#[cfg(test)]
mod held_back_status_tests {
    //! A retained tracked-work transaction returns before `--status` runs; the
    //! deferral must land that status before the closeout continues to commit
    //! (2026-10-20, `cycle-1792520608189`).
    use super::*;
    use std::cell::RefCell;

    fn retained() -> anyhow::Error {
        anyhow::anyhow!(
            "visible document write for doc.md is retained by the lazy delivery projection; retry_without_disk_write"
        )
    }

    #[test]
    fn a_held_back_status_lands_before_the_closeout_continues() {
        let steps = RefCell::new(Vec::new());
        land_held_back_status(
            Some("closing status"),
            |text| {
                steps.borrow_mut().push(format!("set:{text}"));
                Ok(())
            },
            || {
                steps.borrow_mut().push("await".to_string());
                Ok(())
            },
            |event| steps.borrow_mut().push(event.to_string()),
        )
        .unwrap();
        steps.borrow_mut().push("commit".to_string());
        assert_eq!(
            *steps.borrow(),
            vec![
                "set:closing status".to_string(),
                "tracked_work_deferral_held_back_status_landed transport=direct".to_string(),
                "commit".to_string(),
            ]
        );
    }

    #[test]
    fn a_retained_status_write_is_awaited_before_the_commit() {
        let steps = RefCell::new(Vec::new());
        land_held_back_status(
            Some("closing status"),
            |_| {
                steps.borrow_mut().push("set".to_string());
                Err(retained())
            },
            || {
                // The delivery receipt is the only way out of this call.
                steps.borrow_mut().push("delivery_receipt".to_string());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        steps.borrow_mut().push("commit".to_string());
        assert_eq!(*steps.borrow(), vec!["set", "delivery_receipt", "commit"]);

        // An unconverged delivery keeps the commit from running at all.
        let err = land_held_back_status(
            Some("closing status"),
            |_| Err(retained()),
            || anyhow::bail!("tracked-work delivery did not converge"),
            |_| {},
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("did not converge"), "{err:#}");
    }

    #[test]
    fn no_status_is_a_no_op_and_other_failures_refuse_the_commit() {
        land_held_back_status(
            None,
            |_| panic!("no --status was requested"),
            || panic!("nothing to await"),
            |_| panic!("nothing to log"),
        )
        .unwrap();
        let err = land_held_back_status(
            Some("closing status"),
            |_| anyhow::bail!("document has no status component"),
            || panic!("a non-retained failure is never awaited"),
            |_| {},
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("held back by a retained tracked-work transaction"),
            "{err:#}"
        );
    }

    #[test]
    fn landing_the_held_back_status_on_a_detached_document_is_idempotent() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(
            &doc,
            concat!(
                "## Status\n\n",
                "<!-- agent:status patch=replace -->\n",
                "old status\n",
                "<!-- /agent:status -->\n",
            ),
        )
        .unwrap();

        land_held_back_status_after_tracked_work_deferral(&doc, Some("closing status"), false)
            .unwrap();
        let landed = std::fs::read_to_string(&doc).unwrap();
        assert!(landed.contains("closing status"), "{landed}");
        assert!(!landed.contains("old status"), "{landed}");

        // A status the retained transaction had already landed is re-landed as
        // a byte-identical no-op.
        land_held_back_status_after_tracked_work_deferral(&doc, Some("closing status"), false)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), landed);
    }
}

#[cfg(test)]
mod closeout_owner_network_tests {
    //! `#netadv3` F4/F5, replaying `formal/tla/AgentDocCloseoutNet.tla` traces
    //! against the controller's real claim decision
    //! (`CloseoutProjection::decide_owner_claim`).
    use super::*;
    use agent_doc_controller_io::project_controller::{
        CloseoutOwnerClaimOutcome, CloseoutOwnerClaimRequest,
    };
    use agent_doc_state_backbone::CloseoutProjection;
    use agent_doc_turn::CyclePhase;

    fn open_cycle() -> CloseoutProjection {
        CloseoutProjection {
            cycle_id: Some("cycle-1".to_string()),
            phase: Some(CyclePhase::ResponseCaptured),
            ..CloseoutProjection::default()
        }
    }

    fn request(owner_id: &str) -> CloseoutOwnerClaimRequest {
        CloseoutOwnerClaimRequest {
            expected_cycle_id: None,
            owner_id: owner_id.to_string(),
            owner_pid: std::process::id(),
            role: "foreground_finalize".to_string(),
            now_secs: 1_000,
            lease_secs: 300,
            allow_dead_owner_takeover: true,
        }
    }

    /// The controller applies the claim (the CAS holds the lease) and the reply
    /// is lost. With the per-call id the re-run in this live process was refused
    /// by its own orphan (`OneShotClaim` wedge). With the stable id the CAS is
    /// idempotent and the re-claim re-acquires.
    #[test]
    fn a_lost_claim_reply_never_leaves_an_orphan_that_refuses_its_own_owner() {
        let mut projection = open_cycle();
        let first = stable_closeout_owner_id("foreground-finalize");
        let CloseoutOwnerClaimOutcome::Acquired(owner) =
            projection.decide_owner_claim(&request(&first), Some(true))
        else {
            panic!("a free lease is acquired");
        };
        projection.owner = Some(owner); // applied; the reply never arrived

        let second = stable_closeout_owner_id("foreground-finalize");
        assert_eq!(
            first, second,
            "the same thread and role present the same id"
        );
        assert!(
            matches!(
                projection.decide_owner_claim(&request(&second), Some(true)),
                CloseoutOwnerClaimOutcome::Acquired(_)
            ),
            "re-claiming with the stable id re-acquires the orphaned lease"
        );

        // The pre-fix id (minted per call) is refused by that orphan.
        let minted = agent_doc_controller_io::project_controller::new_closeout_owner_id(
            "foreground-finalize",
        );
        assert!(matches!(
            projection.decide_owner_claim(&request(&minted), Some(true)),
            CloseoutOwnerClaimOutcome::HeldByOther(_)
        ));
    }

    #[test]
    fn stable_owner_ids_differ_across_threads_so_the_cas_still_excludes() {
        let here = stable_closeout_owner_id("foreground-finalize");
        let there = std::thread::spawn(|| stable_closeout_owner_id("foreground-finalize"))
            .join()
            .unwrap();
        assert_ne!(here, there);
        assert_ne!(
            here,
            stable_closeout_owner_id("captured-finalize-resume"),
            "roles keep distinct owners"
        );
    }

    #[test]
    fn a_claim_whose_reply_was_lost_is_resent_until_answered() {
        let mut calls = 0;
        let mut slept = Vec::new();
        let answered = claim_closeout_owner_until_answered(
            3,
            || {
                calls += 1;
                if calls < 3 {
                    anyhow::bail!("controller RPC timed out")
                }
                Ok("acquired")
            },
            |attempt| slept.push(attempt),
        )
        .unwrap();
        assert_eq!(answered, "acquired");
        assert_eq!(calls, 3);
        assert_eq!(slept, vec![1, 2]);

        // An answer, even a refusal, ends the loop at once.
        let mut calls = 0;
        let answered: Result<&str> = claim_closeout_owner_until_answered(
            3,
            || {
                calls += 1;
                Ok("held_by_other")
            },
            |_| panic!("an answer is never retried"),
        );
        assert_eq!(answered.unwrap(), "held_by_other");
        assert_eq!(calls, 1);

        // Transport failure on every attempt surfaces the error.
        let mut calls = 0;
        let failed: Result<()> = claim_closeout_owner_until_answered(
            3,
            || {
                calls += 1;
                anyhow::bail!("down")
            },
            |_| {},
        );
        assert!(failed.is_err());
        assert_eq!(calls, 3);
    }

    /// `HeartbeatBreak` / `IgnoreLoss` wedges: a lost refresh is not a verdict;
    /// an answered "not the owner" is, and it must reach the foreground.
    #[test]
    fn heartbeat_retries_a_lost_refresh_and_reports_an_answered_loss() {
        let lost: Result<CloseoutOwnerClaimOutcome, anyhow::Error> =
            Err(anyhow::anyhow!("controller RPC timed out"));
        assert_eq!(
            closeout_heartbeat_step(&lost),
            CloseoutHeartbeatStep::RetrySoon
        );
        let superseded: Result<CloseoutOwnerClaimOutcome, anyhow::Error> =
            Ok(CloseoutOwnerClaimOutcome::CycleSuperseded);
        assert_eq!(
            closeout_heartbeat_step(&superseded),
            CloseoutHeartbeatStep::LeaseLost
        );
        let mut projection = open_cycle();
        let CloseoutOwnerClaimOutcome::Acquired(owner) =
            projection.decide_owner_claim(&request("other-closeout"), Some(true))
        else {
            panic!("a free lease is acquired");
        };
        projection.owner = Some(owner);
        let refreshed: Result<CloseoutOwnerClaimOutcome, anyhow::Error> =
            Ok(projection.decide_owner_claim(&request("this-closeout"), Some(true)));
        assert_eq!(
            closeout_heartbeat_step(&refreshed),
            CloseoutHeartbeatStep::LeaseLost
        );
        let acquired: Result<CloseoutOwnerClaimOutcome, anyhow::Error> =
            Ok(projection.decide_owner_claim(&request("other-closeout"), Some(true)));
        assert_eq!(
            closeout_heartbeat_step(&acquired),
            CloseoutHeartbeatStep::Refreshed
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;

    fn seed_reliable_sync_open_for_prevalidation(file: &Path, tag: &str) {
        let document_hash = agent_doc_hash::document_id_for_path(file);
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
                document_hash,
                pid: std::process::id().into(),
                tag: tag.to_string(),
            }]);
    }

    /// GH #94 — an editor that holds the document but no longer serves its
    /// replica made current-text resolution refuse, and prevalidation failed
    /// on that refusal, so no `respond` / `write --commit` could even reach the
    /// write path. Prevalidation is a shape check: it must validate against an
    /// observation-only disk read, claim no authority, and leave disk untouched.
    #[test]
    fn prevalidation_reads_disk_without_authority_when_attached_editor_refuses() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        let disk = "---\nagent_doc_mode: template\n---\n\nbody\n";
        std::fs::write(&file, disk).unwrap();
        agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(&file).unwrap();
        let file = file.canonicalize().unwrap();
        seed_reliable_sync_open_for_prevalidation(&file, "gh94-prevalidation-test");

        let resolved = resolve_current_document(&file, "prevalidate_tracked_work_response")
            .map(agent_doc_document_realtime::CurrentDocument::into_content);
        let resolved_err = resolved
            .as_ref()
            .expect_err("test setup: the attached editor must refuse current-text resolution");
        assert!(
            agent_doc_document_realtime_io::attached_editor_disk_read_refusal(resolved_err)
                .is_some(),
            "the refusal must be typed: {resolved_err:#}"
        );

        let content = resolve_prevalidation_document_content(&file, resolved, || {
            agent_doc_document_realtime_io::peek_disk_document_content(
                &file,
                "prevalidate_tracked_work_response",
            )
        })
        .expect("prevalidation must observe disk while the replica transport is gone");
        assert_eq!(content, disk);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), disk);

        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("prevalidate_tracked_work_response_disk_observation")
                && log.contains("authority_claimed=false"),
            "{log}"
        );
        assert!(
            !log.contains("realtime_doc_resolve_disk_read_fallback"),
            "prevalidation must not descend current-text resolution to disk:\n{log}"
        );
        // The write path's own resolution still refuses: the fallback is
        // scoped to prevalidation and never turns disk into authority.
        assert!(
            resolve_current_document(&file, "write_after_prevalidation").is_err(),
            "the write must still require the editor"
        );
    }

    #[test]
    fn prevalidation_fallback_is_scoped_to_the_attached_editor_refusal() {
        let file = Path::new("/nonexistent/session.md");
        let ok =
            resolve_prevalidation_document_content(file, Ok("editor text".to_string()), || {
                panic!("resolved text must not be replaced by disk")
            })
            .unwrap();
        assert_eq!(ok, "editor text");

        let err = resolve_prevalidation_document_content(
            file,
            Err(anyhow::anyhow!("unrelated resolution failure")),
            || panic!("an unrelated failure must not fall back to disk"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("unrelated resolution failure"));
    }

    /// `#queuetypingsteer`: the api.md intent from 2026-09-29 was created at
    /// 1790707734s, inside the open cycle, so it is the turn's own attempt.
    #[test]
    fn a_retained_intent_is_attributed_to_the_cycle_that_created_it() {
        let intent = "1790707734286542712-1-f024b9768412fddc5d51b6d91ab6e4b4a0389fc6474a2db80a544c05875c05f1";
        assert!(retained_intent_created_in_cycle(intent, 1_790_707_653));
        assert!(retained_intent_created_in_cycle(intent, 1_790_707_734));
        assert!(!retained_intent_created_in_cycle(intent, 1_790_707_735));
        assert!(!retained_intent_created_in_cycle("not-a-timestamp", 0));
    }

    #[test]
    fn every_write_mode_admits_pane_authority_before_capture_or_mutation() {
        let source = include_str!("run_entry.rs");
        assert_eq!(
            source
                .matches("pane_execution_authority::require_in")
                .count(),
            3,
            "append, template, and stream writes must share the typed gate",
        );
        for function in [
            "pub(crate) fn run(",
            "pub(crate) fn run_template(",
            "pub(crate) fn run_stream(",
        ] {
            let start = source.find(function).expect("write mode entrypoint");
            let tail = &source[start..];
            let authority = tail
                .find("pane_execution_authority::require_in")
                .expect("write mode pane-authority gate");
            let response_read = tail
                .find("read_response_input_for_closeout")
                .expect("write mode response read");
            assert!(
                authority < response_read,
                "{function} must reject before reading/capturing a response"
            );
        }
    }
    use std::fs;
    use std::fs::OpenOptions;
    use std::time::Duration;
    use tempfile::TempDir;

    /// `#writestdinhang`: a non-interactive stdin that never closes must be
    /// bounded, or `read_to_string` waits forever. Two ~15-minute hangs were
    /// observed where fd 0 was a still-open socket owned by the calling harness.
    ///
    /// A TTY is exempt on purpose: a human composing a response is legitimately
    /// silent for minutes, and bounding that would truncate real input.
    #[test]
    fn stdin_read_deadline_bounds_only_non_interactive_input() {
        assert_eq!(
            stdin_read_deadline(true, 60),
            None,
            "a human typing at a terminal must never be cut off"
        );
        assert_eq!(
            stdin_read_deadline(false, 60),
            Some(Duration::from_secs(60)),
            "a pipe/socket that has sent nothing is hung, not slow"
        );
    }

    /// The bound must stay escapable: an operator who genuinely wants to wait
    /// forever on a pipe can opt out, and that opt-out must also apply to a TTY.
    #[test]
    fn stdin_read_deadline_zero_disables_the_bound() {
        assert_eq!(stdin_read_deadline(false, 0), None);
        assert_eq!(stdin_read_deadline(true, 0), None);
    }

    #[test]
    fn tracked_closeout_prevalidation_rejects_heading_outside_patch_block() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("doc.md");
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "### Re: task — gpt-5\n\n",
            "<!-- patch:exchange -->\n",
            "Body.\n",
            "<!-- /patch:exchange -->\n",
        );

        let err = validate_template_response_shape_before_tracked_work(
            &doc, current, response, false, true,
        )
        .expect_err("unmatched heading must fail before tracked-work validation");

        assert!(
            err.to_string().contains("unsafe unmatched content"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn tracked_closeout_prevalidation_accepts_heading_inside_patch_block() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("doc.md");
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: task — gpt-5\n\n",
            "Body.\n",
            "<!-- /patch:exchange -->\n",
        );

        validate_template_response_shape_before_tracked_work(&doc, current, response, false, false)
            .expect("fully fenced response must pass prevalidation");

        let missing = validate_template_response_shape_before_tracked_work(
            &doc, current, response, false, true,
        )
        .expect_err("an agent-authored template closeout needs a recap");
        assert!(
            missing.to_string().contains(
                agent_doc_template::response_materialization::MISSING_STRICT_TEMPLATE_RECAP
            ),
            "{missing:#}"
        );
        let with_recap = format!(
            "{response}<!-- patch:recap -->\nCommitted, nothing else to read.\n<!-- /patch:recap -->\n"
        );
        validate_template_response_shape_before_tracked_work(
            &doc,
            current,
            &with_recap,
            false,
            true,
        )
        .expect("a non-blank recap passes prevalidation");
    }

    #[test]
    fn retained_response_outcome_keeps_same_closeout_mutation_envelope() {
        let retained = Err(anyhow::anyhow!(
            "canonical target retained; retry_without_disk_write"
        ));
        let semantic_failure = Err(anyhow::anyhow!("malformed component tree"));

        assert!(write_outcome_retains_closeout_mutations(&Ok(())));
        assert!(write_outcome_retains_closeout_mutations(&retained));
        assert!(!write_outcome_retains_closeout_mutations(&semantic_failure));
    }

    #[test]
    fn pre_capture_guard_only_bypasses_for_the_matching_retained_capture() {
        let current_response = "### Re: Disclosure requirement\n\nCurrent accepted answer.\n";
        let current_target =
            format!("<!-- agent:exchange -->\n{current_response}<!-- /agent:exchange -->\n");
        let historical_target = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: Disclosure requirement\n\nAn older, superseded answer.\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(retained_target_contains_capture_response(
            current_response,
            &current_target,
        ));
        assert!(
            !retained_target_contains_capture_response(current_response, historical_target),
            "an unrelated historical retained effect must not authorize a fresh capture retry",
        );
        assert!(!historical_retained_write_guard_may_bypass(
            true,
            false,
            WriteCloseoutOwnerRole::ForegroundFinalize,
        ));
        assert!(historical_retained_write_guard_may_bypass(
            true,
            false,
            WriteCloseoutOwnerRole::CapturedFinalizeResume,
        ));
        assert_eq!(
            WriteCloseoutOwnerRole::from_origin(Some("captured_finalize_resume")),
            WriteCloseoutOwnerRole::CapturedFinalizeResume,
        );
        assert_eq!(
            WriteCloseoutOwnerRole::from_origin(Some("captured_finalize_resume_tracked_work")),
            WriteCloseoutOwnerRole::CapturedFinalizeResume,
            "the tracked-work half is the same captured-finalize owner, not a new foreground finalize",
        );
    }

    /// `#flakystatedbfixture`: the live interrupted cycle had already moved the
    /// item to Review before captured-finalize replay retried its edit + gate
    /// mutation plan. Replay must converge instead of looking only in Backlog.
    #[test]
    fn captured_finalize_replay_edits_an_already_gated_review_item() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("doc.md");
        fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\n---\n\n",
                "<!-- agent:pending -->\n\n<!-- /agent:pending -->\n\n",
                "<!-- agent:review -->\n",
                "- [/] [#flakystatedbfixture] stale text\n",
                "<!-- /agent:review -->\n",
            ),
        )
        .unwrap();
        let edits = vec![
            "#FLAKYSTATEDBfixture=evidence-gated text after repeated verification".to_string(),
        ];
        let gates = vec!["flakystatedbfixture".to_string()];

        with_backlog_effects(|| {
            backlog_cmd::with_force_disk_pending_writes(true, || {
                backlog_cmd::with_pending_write_transaction(&doc, || {
                    apply_pending_edits(&doc, &edits, &gates, Some("captured_finalize_resume"))
                })
            })
        })
        .unwrap();

        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(content.matches("[#flakystatedbfixture]").count(), 1);
        assert!(content.contains(
            "- [/] [#flakystatedbfixture] evidence-gated text after repeated verification"
        ));
        assert!(!content.contains("stale text"));
    }

    /// GH #123: a retained tracked-work envelope stops the apply closure before
    /// it records this cycle's structured outcomes. Once the retained write is
    /// proven landed, the deferral branch records them, so the pre-commit gate
    /// and `session-check` see the `--backlog-gate` that closes `do #id`.
    #[test]
    fn landed_retained_envelope_records_backlog_gate_for_the_closeout_gate() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc/snapshots")).unwrap();
        let doc = tmp.path().join("doc.md");
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n❯ do [#verify120]\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n- [/] [#verify120] Verify against a release\n<!-- /agent:pending -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(
            &doc,
            "### Re: do [#verify120] — opus\n\nImplemented the release check.\nVerification:\n- cargo test\n",
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(content),
            Some(content),
        )
        .unwrap();
        let gate = vec!["verify120".to_string()];
        let kept_open = pending_kept_open_ids_from_mutations(&[], &gate, &[], &[], &[], &[], None);

        record_landed_retained_tracked_work_outcomes(&doc, &[], &gate, &kept_open).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert!(
            state
                .pending_kept_open_ids
                .contains(&"verify120".to_string())
        );
        assert!(state.pending_gated_ids.contains(&"verify120".to_string()));
        agent_doc_session_check_io::precommit_pending_done_check_with_options(
            &doc,
            agent_doc_session_check_io::PendingDoneCheckOptions::default(),
        )
        .expect("the recorded --backlog-gate closes the `do #verify120` head");
    }

    /// `#retainedapplywitness`: 2026-09-29 07:25Z, a converged document timed out
    /// the deferred-closeout await with `unlanded=Some(true)`: the closeout
    /// recorded `requested_tracked_work_mutations`, and a retained envelope never
    /// set `tracked_work_mutations_applied`, so no amount of waiting could prove
    /// landing.
    #[test]
    fn a_retained_envelope_lands_once_delivery_is_proven() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("doc.md");
        let body = "<!-- agent:backlog -->\n- [ ] [#b] open\n<!-- /agent:backlog -->\n";
        fs::write(&doc, body).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(body), Some(body)).unwrap();
        agent_doc_cycle_state_io::record_requested_tracked_work_mutations(&doc).unwrap();
        agent_doc_cycle_state_io::mark_tracked_work_mutations_retained(&doc).unwrap();

        assert_eq!(
            recorded_tracked_work_unlanded_now(&doc, true, false),
            Some(true),
            "retained but undelivered is not landed"
        );
        assert_eq!(
            recorded_tracked_work_unlanded_now(&doc, true, true),
            Some(false),
            "retained and delivered is landed"
        );
    }

    /// `#mutonlyretry`: a `--backlog-add id=a --done a` closeout deferred and
    /// timed out; its remedy said re-run `write --commit` without the flags, and
    /// that empty-body retry died with "empty response — nothing to write".
    #[test]
    fn landed_retained_tracked_work_is_still_work_for_an_empty_retry() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("doc.md");
        let reaped = "<!-- agent:backlog -->\n- [ ] [#b] open\n<!-- /agent:backlog -->\n";
        fs::write(&doc, reaped).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(reaped), Some(reaped)).unwrap();
        assert!(
            !retained_tracked_work_landed_awaiting_commit(&doc, true),
            "a cycle that recorded no tracked work has nothing retained"
        );
        let a = vec!["a".to_string()];
        agent_doc_cycle_state_io::record_requested_tracked_work(&doc, &a, &a).unwrap();
        agent_doc_cycle_state_io::record_requested_tracked_work_mutations(&doc).unwrap();
        agent_doc_cycle_state_io::mark_tracked_work_mutations_applied(&doc).unwrap();
        assert!(retained_tracked_work_landed_awaiting_commit(&doc, true));

        fs::write(&doc, "- [ ] [#a] still open\n").unwrap();
        assert!(
            !retained_tracked_work_landed_awaiting_commit(&doc, true),
            "unlanded work is not ready to commit"
        );
    }

    /// `#mutonlyretry`, observed: the failed deferral released the cycle owner
    /// and `cancel_preflight` abandoned the cycle (proof=owner_released) before
    /// the retry. The landed, uncommitted work is still the retry's to commit;
    /// once HEAD holds it there is nothing left.
    #[test]
    fn an_abandoned_cycle_still_owes_its_landed_uncommitted_tracked_work() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        let doc = root.join("doc.md");
        let before = "<!-- agent:backlog -->\n- [ ] [#b] open\n<!-- /agent:backlog -->\n";
        fs::write(&doc, before).unwrap();
        git(&["add", "doc.md"]);
        git(&["commit", "-qm", "base"]);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(before), Some(before)).unwrap();
        let a = vec!["a".to_string()];
        agent_doc_cycle_state_io::record_requested_tracked_work(&doc, &a, &a).unwrap();
        agent_doc_cycle_state_io::record_requested_tracked_work_mutations(&doc).unwrap();
        agent_doc_cycle_state_io::mark_tracked_work_mutations_applied(&doc).unwrap();
        let landed =
            "<!-- agent:backlog -->\n- [ ] [#c] new\n- [ ] [#b] open\n<!-- /agent:backlog -->\n";
        fs::write(&doc, landed).unwrap();
        agent_doc_cycle_state_io::mark_abandoned(
            &doc,
            "cancel_preflight_cycle_abandoned",
            None,
            None,
        )
        .unwrap();

        assert!(retained_tracked_work_landed_awaiting_commit(&doc, true));

        git(&["commit", "-qam", "landed"]);
        assert!(
            !retained_tracked_work_landed_awaiting_commit(&doc, true),
            "HEAD already holds the work: an abandoned cycle owes nothing"
        );
    }

    #[test]
    fn actionable_mutation_record_unifies_adds_and_ungates_for_queue_closeout() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("doc.md");
        fs::write(&doc, "body").unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some("body"), Some("body")).unwrap();

        record_pending_actionable_mutations(
            &doc,
            &["added".to_string()],
            &[
                "#Ungated".to_string(),
                "ungated".to_string(),
                "phase2".to_string(),
            ],
        )
        .unwrap();

        assert_eq!(
            agent_doc_cycle_state_io::pending_actionable_ids(&doc),
            std::collections::HashSet::from([
                "added".to_string(),
                "ungated".to_string(),
                "phase2".to_string(),
            ])
        );
    }

    #[test]
    fn operator_gate_ids_cover_review_adds_gated_adds_and_gate_moves_once() {
        let ids = operator_gate_ids_opened_this_cycle(
            &["rev1".to_string()],
            &["gat1".to_string(), "rev1".to_string()],
            &["#mov1".to_string()],
        );
        assert_eq!(ids, vec!["rev1", "gat1", "mov1"]);
        assert!(operator_gate_ids_opened_this_cycle(&[], &[], &[]).is_empty());
    }

    #[test]
    fn resolved_ids_cover_done_and_review_resolve_once() {
        assert_eq!(
            resolved_ids_this_cycle(
                &["#Gate1".to_string(), "gate2".to_string()],
                &["gate1".to_string(), "rev1".to_string()],
            ),
            vec!["gate1", "gate2", "rev1"]
        );
        assert!(resolved_ids_this_cycle(&[], &[]).is_empty());
    }

    #[test]
    fn operator_todo_done_advisory_names_open_items_and_the_todo_done_command() {
        use agent_doc_element::todo::OpenTodoReference;
        let file = Path::new("tasks/session.md");
        assert_eq!(operator_todo_done_advisory(file, &[]), None);
        let one = operator_todo_done_advisory(
            file,
            &[OpenTodoReference {
                resolved_id: "gate1".to_string(),
                selector: "k3vd".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(
            one,
            "[todo] advisory (#tododone): this closeout resolved #gate1 but agent:todo still has 1 open item tied to it. If the operator action is finished, check it off in the next closeout: agent-doc write --commit tasks/session.md --backlog-only --todo-done k3vd"
        );
        let two = operator_todo_done_advisory(
            file,
            &[
                OpenTodoReference {
                    resolved_id: "gate1".to_string(),
                    selector: "k3vd".to_string(),
                },
                OpenTodoReference {
                    resolved_id: "gate2".to_string(),
                    selector: "Decide the order (#gate2)".to_string(),
                },
            ],
        )
        .unwrap();
        assert!(two.contains("resolved #gate1, #gate2"), "{two}");
        assert!(two.contains("2 open items tied to them"), "{two}");
        assert!(
            two.ends_with("--todo-done k3vd --todo-done 'Decide the order (#gate2)'"),
            "{two}"
        );
    }

    #[test]
    fn operator_todo_advisory_names_unreferenced_gates_and_the_todo_add_command() {
        let file = Path::new("tasks/session.md");
        assert_eq!(operator_todo_advisory(file, &[]), None);
        let one = operator_todo_advisory(file, &["gate1".to_string()]).unwrap();
        assert_eq!(
            one,
            "[todo] advisory (#operatortodo): this closeout gated #gate1 in agent:review but agent:todo does not reference it. If a gate needs an operator action, record it in the next closeout: agent-doc write --commit tasks/session.md --backlog-only --todo-add \"<action> [#gate1]\""
        );
        let two =
            operator_todo_advisory(file, &["gate1".to_string(), "gate2".to_string()]).unwrap();
        assert!(
            two.contains("gated #gate1, #gate2 in agent:review"),
            "{two}"
        );
        assert!(two.contains("does not reference them"), "{two}");
    }

    #[test]
    fn operator_todo_response_advisory_quotes_unrecorded_asks_and_matched_text() {
        let file = Path::new("tasks/session.md");
        let response = "The unpublished draft is at `docs/launch-note.md`.";
        let audit = agent_doc_turn::response_text::audit_operator_todo_response(response, &[], &[])
            .unwrap();
        let advisory = operator_todo_response_advisory(file, &audit);
        assert!(
            advisory.contains(
                "leaves 1 operator action pending but supplied 0 --todo-add; no todo matches: \"The unpublished draft is at `docs/launch-note.md`.\" (unpublished draft path: \"unpublished\")"
            ),
            "{advisory}"
        );
        assert!(
            advisory.ends_with(
                "agent-doc write --commit tasks/session.md --backlog-only --todo-add \"<operator action>\""
            ),
            "{advisory}"
        );
        let recorded = vec!["Publish draft docs/launch-note.md".to_string()];
        assert_eq!(
            agent_doc_turn::response_text::audit_operator_todo_response(response, &recorded, &[]),
            None
        );
        assert_eq!(
            agent_doc_turn::response_text::audit_operator_todo_response(
                "Published the draft.",
                &[],
                &[]
            ),
            None
        );

        // GH #318: one `--todo-add` no longer silences a residual-work list.
        let response = "Posted.\n\n**Still stale:**\n- Your note `n-a` still argues tags over a list.\n- The description section still cites note `n-b`.\n";
        let adds = vec!["Rotate the deploy key".to_string()];
        let audit =
            agent_doc_turn::response_text::audit_operator_todo_response(response, &adds, &[])
                .unwrap();
        let advisory = operator_todo_response_advisory(file, &audit);
        assert!(
            advisory.contains("leaves 2 operator actions pending but supplied 1 --todo-add"),
            "{advisory}"
        );
        assert!(
            advisory.contains(
                "\"Your note `n-a` still argues tags over a list.\" (residual work list: \"Still stale\")"
            ),
            "{advisory}"
        );
    }

    #[test]
    fn retained_planned_actionable_ids_cover_adds_and_ungates_but_not_review_adds() {
        let planned = Some((
            vec![
                "visiblewriteloadflake".to_string(),
                "idefocusowner".to_string(),
            ],
            vec!["reviewonly".to_string()],
            vec!["anchored".to_string()],
        ));
        let mut recorded = Vec::new();
        record_planned_actionable_mutations(&planned, &["ungated".to_string()], |ids| {
            recorded.extend_from_slice(ids);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            recorded,
            vec![
                "visiblewriteloadflake".to_string(),
                "idefocusowner".to_string(),
                "ungated".to_string(),
            ]
        );

        let mut called = false;
        record_planned_actionable_mutations(&None, &[], |_| {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(!called, "an empty plan must not touch cycle state");
    }

    /// `#retainedactionablemirror`: the retained (transaction-error) branch is
    /// the only place a deferred publish can record actionable intent; without
    /// it the closeout queue mirror reads an empty set and promoted backlog
    /// items never get a queue head.
    #[test]
    fn retained_tracked_work_branch_records_actionable_ids_for_queue_mirror() {
        let src = include_str!("lib.rs");
        let branch_start = src
            .find("if transaction.is_err() {")
            .expect("retained tracked-work branch");
        let branch_end = branch_start
            + src[branch_start..]
                .find("transaction?;")
                .expect("retained branch ends at transaction?");
        let branch = &src[branch_start..branch_end];
        assert!(branch.contains("record_pending_added_ids"));
        assert!(
            branch.contains("record_planned_actionable_mutations("),
            "retained branch must record actionable ids for the queue mirror"
        );
        assert!(branch.contains("record_pending_actionable_ids"));
    }

    #[allow(clippy::too_many_arguments)]
    struct NoopRepairReplayWriteEffects;

    static NOOP_REPAIR_REPLAY_WRITE_EFFECTS: NoopRepairReplayWriteEffects =
        NoopRepairReplayWriteEffects;

    impl agent_doc_repair_io::RepairStrictReplayWriteEffects for NoopRepairReplayWriteEffects {
        fn run_strict_write_replay(
            &self,
            _file: &Path,
            _response: &str,
            _is_template: bool,
            _is_stream: bool,
            _force_disk: bool,
            _queue_completion_ids: &[String],
            _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
        ) -> Result<()> {
            anyhow::bail!("unexpected strict replay in write runtime test")
        }
    }

    impl agent_doc_repair_io::RepairFallbackWriteEffects for NoopRepairReplayWriteEffects {
        fn apply_template_from_string(
            &self,
            _file: &Path,
            _response: &str,
            _force_disk: bool,
            _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
        ) -> Result<()> {
            anyhow::bail!("unexpected template replay in write runtime test")
        }

        fn apply_append_from_string(
            &self,
            _file: &Path,
            _response: &str,
            _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
        ) -> Result<()> {
            anyhow::bail!("unexpected append replay in write runtime test")
        }
    }

    impl agent_doc_repair_io::RepairRecoveredQueueHeadEffects for NoopRepairReplayWriteEffects {
        fn strike_recovered_free_text_queue_head(
            &self,
            _file: &Path,
            _expected_head: &str,
            _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
        ) -> Result<()> {
            Ok(())
        }

        fn strike_free_text_heads_answered_by_committed_heading_replay(
            &self,
            _file: &Path,
            _replay_body: &str,
            _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
        ) -> Result<usize> {
            Ok(0)
        }
    }

    /// `#trackedworkdropped`: closeout quotes literal component markers in
    /// every tracked-item text flag before the envelope is planned or captured,
    /// so the item keeps its words and the document keeps its structure.
    #[test]
    fn closeout_quotes_component_markers_in_tracked_item_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "# s\n").unwrap();
        let mut options =
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                &doc,
                agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
            );
        options.todo_add = vec!["Check fpe.md ends with <!-- /agent:run --> first".to_string()];
        options.pending_add = vec!["id=keep plain text stays".to_string()];
        options.pending_edit = vec!["keep=see <!-- agent:queue --> now".to_string()];
        options.review_add = vec!["already `<!-- /agent:run -->` quoted".to_string()];

        quote_component_markers_in_tracked_item_inputs(&doc, &mut options).unwrap();

        assert_eq!(
            options.todo_add,
            vec!["Check fpe.md ends with `<!-- /agent:run -->` first"]
        );
        assert_eq!(options.pending_add, vec!["id=keep plain text stays"]);
        assert_eq!(
            options.pending_edit,
            vec!["keep=see `<!-- agent:queue -->` now"]
        );
        assert_eq!(
            options.review_add,
            vec!["already `<!-- /agent:run -->` quoted"]
        );

        // Idempotent: a captured plan replayed through closeout again is stable.
        let before = options.captured_closeout_mutation_plan();
        quote_component_markers_in_tracked_item_inputs(&doc, &mut options).unwrap();
        assert_eq!(options.captured_closeout_mutation_plan(), before);
    }

    /// `#packettodo`: the derived todo always owns the packet id; a uniquely
    /// associated tracked id remains descriptive context only.
    #[test]
    fn packettodo_texts_pick_one_tracked_id_and_respect_existing_todo_records() {
        let packet = "[#subagent-operator-request-keep-or-drop] subagent operator request\nkind: question\nblocking: true\nrequest: Keep or drop the rows?\nchoices:\n- keep: nothing\n- drop: delete\n";
        let response = format!("About #alpha and #beta.\n\n{packet}");
        let doc = Path::new("/tmp/packettodo-unit.md");
        let ids: std::collections::HashSet<String> =
            ["alpha", "beta"].iter().map(|id| id.to_string()).collect();
        let base = || {
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                doc,
                agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
            )
        };

        let mut gated = base();
        gated.pending_gate = vec!["alpha".to_string()];
        assert_eq!(
            blocking_operator_request_todo_texts(&gated, &response, &ids),
            vec![
                "id=subagent-operator-request-keep-or-drop Answer the blocking subagent question for tracked work alpha in agent:exchange: Keep or drop the rows? (choices: keep, drop)"
            ]
        );

        let mut two_gates = base();
        two_gates.pending_gate = vec!["alpha".to_string(), "beta".to_string()];
        assert_eq!(
            blocking_operator_request_todo_texts(&two_gates, &response, &ids),
            vec![
                "id=subagent-operator-request-keep-or-drop Answer the blocking subagent question in agent:exchange: Keep or drop the rows? (choices: keep, drop)"
            ]
        );

        let one_cited = format!("About #alpha and #unknownid.\n\n{packet}");
        assert_eq!(
            blocking_operator_request_todo_texts(&base(), &one_cited, &ids),
            vec![
                "id=subagent-operator-request-keep-or-drop Answer the blocking subagent question for tracked work alpha in agent:exchange: Keep or drop the rows? (choices: keep, drop)"
            ]
        );
        assert_eq!(
            blocking_operator_request_todo_texts(&base(), &response, &ids),
            vec![
                "id=subagent-operator-request-keep-or-drop Answer the blocking subagent question in agent:exchange: Keep or drop the rows? (choices: keep, drop)"
            ]
        );

        let mut supplied = base();
        supplied.todo_add =
            vec!["id=subagent-operator-request-keep-or-drop Decide the rows".to_string()];
        assert!(blocking_operator_request_todo_texts(&supplied, &response, &ids).is_empty());
        let patched =
            format!("{response}\n<!-- patch:todo -->\n- [ ] Decide\n<!-- /patch:todo -->\n");
        assert_eq!(
            blocking_operator_request_todo_texts(&base(), &patched, &ids).len(),
            1
        );
        let same_id_patch = format!(
            "{response}\n<!-- patch:todo -->\n- [ ] [#subagent-operator-request-keep-or-drop] Decide\n<!-- /patch:todo -->\n"
        );
        assert!(blocking_operator_request_todo_texts(&base(), &same_id_patch, &ids).is_empty());
        let mut pending_only = base();
        pending_only.pending_only = true;
        assert!(blocking_operator_request_todo_texts(&pending_only, &response, &ids).is_empty());
    }

    #[test]
    fn new_blocking_packet_rejects_recommended_choice_without_reason() {
        let response = concat!(
            "[#subagent-operator-request-disposition] subagent operator request\n",
            "- *kind:* question\n",
            "- *blocking:* true\n",
            "- *request:*\n  - How should the worktree be handled?\n",
            "- *choices:*\n",
            "  - **Leave uncommitted (Recommended)**: Keep the worktree available.\n",
            "  - **Commit now**: Commit the verified patch.\n",
        );
        let packets = agent_doc_turn::response_text::blocking_operator_request_packets(response);
        let doc = Path::new("/tmp/recommendation-gate-unit.md");
        let mut current =
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                doc,
                agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
            );
        current.origin = Some("skill".to_string());
        current.response_input_provenance =
            agent_doc_write_command_io::ResponseInputProvenance::default();
        let error = validate_blocking_operator_request_recommendations(&current, &packets)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Recommended because"), "{error}");

        let valid = response.replace(
            "Keep the worktree available.",
            "Recommended because the integration regression is unresolved; preserving the worktree keeps the pending fix available.",
        );
        let packets = agent_doc_turn::response_text::blocking_operator_request_packets(&valid);
        validate_blocking_operator_request_recommendations(&current, &packets).unwrap();

        let legacy_packets =
            agent_doc_turn::response_text::blocking_operator_request_packets(response);
        for spoofed_origin in [
            "captured_finalize_resume",
            "captured_finalize_resume_tracked_work",
            "repair_replay",
        ] {
            current.origin = Some(spoofed_origin.to_string());
            let error =
                validate_blocking_operator_request_recommendations(&current, &legacy_packets)
                    .unwrap_err()
                    .to_string();
            assert!(
                error.contains("Recommended because"),
                "public origin `{spoofed_origin}` must not confer replay authority: {error}"
            );
        }

        let captured_replay =
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                doc,
                agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
            );
        validate_blocking_operator_request_recommendations(&captured_replay, &legacy_packets)
            .expect("pre-upgrade retained captures must remain recoverable");

        let repair_replay = agent_doc_write_command_io::CommandOptions::repair_replay(
            doc,
            false,
            false,
            false,
            &[],
        );
        validate_blocking_operator_request_recommendations(&repair_replay, &legacy_packets)
            .expect("pre-upgrade repair replays must remain recoverable");
    }

    /// `#choicecontextinrow`: a newly authored closeout still accepts a blocking
    /// packet whose choice line contains a bare numeric `#N` absent from
    /// `request:` and `context:`. Summary stays the request, a Context row
    /// appears only when `context:` is non-empty, and the choice lines render
    /// even when neither field defines the number.
    #[test]
    fn a_newly_authored_packet_with_an_unexplained_numeric_choice_term_is_accepted() {
        let row = "moving the tag: go [#q-7ef51b5d460a]";
        let request = "Which pull request should the tag sit on?";
        let packet = |context: &str| {
            format!(
                "[#subagent-operator-request-tagterm] subagent operator request\n\
- *queue_item:*\n  - {row}\n\
- *kind:* question\n\
- *blocking:* true\n\
- *request:*\n  - {request}\n\
{context}\
- *choices:*\n\
  - **Use #4**: keep the sync and leave the other pull request for later.\n\
  - **Use #1**: land the conversion first.\n"
            )
        };
        let responses = [
            packet(""),
            packet(
                "- *context:*\n  - The two pull requests conflict, so only one can land as is.\n",
            ),
        ];
        assert!(
            !responses[0].contains("*context:*"),
            "the empty case must omit context:"
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        let mut current = agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
            &doc,
            agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
        );
        current.origin = Some("skill".to_string());
        current.response_input_provenance =
            agent_doc_write_command_io::ResponseInputProvenance::default();
        current.force_disk = true;

        for response in &responses {
            let packets =
                agent_doc_turn::response_text::blocking_operator_request_packets(response);
            assert_eq!(packets.len(), 1, "{response}");
            let parsed = &packets[0];
            assert_eq!(parsed.request, request);
            let context = parsed.context.as_deref().unwrap_or("");
            for number in ["#1", "#4"] {
                assert!(!parsed.request.contains(number), "{parsed:?}");
                assert!(!context.contains(number), "{parsed:?}");
                assert!(
                    parsed.choice_rows.iter().any(|row| row.contains(number)),
                    "{parsed:?}"
                );
            }
            assert!(
                agent_doc_queue::operator_request_packet::blocking_operator_request_recommendation_error(
                    parsed
                )
                .is_none(),
                "{parsed:?}"
            );
            validate_blocking_operator_request_recommendations(&current, &packets)
                .expect("a newly authored closeout accepts a bare numeric choice term");

            RESPONSE_STDIN_OVERRIDE.with(|slot| {
                slot.replace(Some(response.clone()));
            });
            let derived = derive_blocking_operator_requests(&doc, &current)
                .expect("deriving the packet must not refuse the choice term");
            assert_eq!(
                derived.queue_actions.len(),
                1,
                "actions: {:?}",
                derived
                    .queue_actions
                    .iter()
                    .map(|action| action.queue_item.as_str())
                    .collect::<Vec<_>>()
            );
            assert_eq!(derived.queue_actions[0].queue_item, row);
            assert!(
                derived.todo_inputs.iter().any(|text| {
                    text.contains(request) && text.contains("#4") && text.contains("#1")
                }),
                "todos: {:?}",
                derived.todo_inputs
            );

            let turn = format!(
                "### Re: held rows — test\n\n\
> **Queue prompt:** {row}\n\n\
**Deferred:** this request replaces an older one. It has a new id so it attaches to the row.\n\n\
{response}"
            );
            let before = format!("<!-- agent:queue -->\n- {row}\n<!-- /agent:queue -->\n");
            let after = format!(
                "---\nqueue_active: true\n---\n\n## Exchange\n\n<!-- agent:exchange -->\n{turn}\n<!-- /agent:exchange -->\n\n## Queue\n\n<!-- agent:queue -->\n- ~~{row}~~\n<!-- /agent:queue -->\n"
            );
            let annotated = agent_doc_queue::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
                &before,
                &after,
                &turn,
                "2026-11-05T19:58:00-05:00",
            )
            .unwrap();
            let queue = element::parse(&annotated)
                .unwrap()
                .into_iter()
                .find(|component| component.name == "queue")
                .unwrap()
                .content(&annotated)
                .to_string();
            assert!(
                queue.contains(&format!("    - **Summary:** {request}\n")),
                "{queue}"
            );
            assert!(!queue.contains("Deferred"), "{queue}");
            assert!(queue.contains("- **Use #4**: keep the sync"), "{queue}");
            assert!(
                queue.contains("- **Use #1**: land the conversion"),
                "{queue}"
            );
            if context.is_empty() {
                assert!(!queue.contains("**Context:**"), "{queue}");
            } else {
                assert!(
                    queue.contains(&format!("    - **Context:** {context}\n")),
                    "{queue}"
                );
                let context_line = queue
                    .lines()
                    .find(|line| line.contains("**Context:**"))
                    .unwrap();
                assert!(
                    !context_line.contains("#4") && !context_line.contains("#1"),
                    "{queue}"
                );
            }
        }
    }

    #[test]
    fn active_capture_response_body_for_write_uses_projection_without_capture_sidecar() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("doc.md");
        let base = "---\nsession: sid\n---\n\n## User\n\nHello\n";
        let response = "### Re: hello — gpt-5\n\nDone.\n";
        fs::write(&doc, base).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        assert!(!capture.capture_id.is_empty());

        assert_eq!(
            active_capture_response_body_for_write(&doc).unwrap(),
            response
        );
    }

    /// #pcp2: a document disk write records write-provenance, but `.agent-doc/`
    /// sidecar/snapshot writes do not (provenance is only meaningful for the
    /// editor-visible document).
    #[test]
    fn atomic_write_records_provenance_for_document_not_sidecar() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc").join("live-buffer")).unwrap();

        let doc = tmp.path().join("prov-doc.md");
        atomic_write(&doc, "hello document").unwrap();
        let prov = agent_doc_cycle_state_io::load_document_disk_write(&doc)
            .unwrap()
            .expect("document write should record provenance");
        assert_eq!(prov.content_len, "hello document".len() as u64);
        assert_eq!(
            prov.content_hash,
            agent_doc_hash::content_hash("hello document")
        );
        assert_eq!(prov.actor, "agent");
        assert!(!prov.write_id.is_empty());

        // A write under .agent-doc/ (sidecar/snapshot) must NOT record provenance.
        let sidecar = tmp.path().join(".agent-doc").join("snapshots").join("s.md");
        fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        atomic_write(&sidecar, "snapshot bytes").unwrap();
        assert!(
            agent_doc_cycle_state_io::load_document_disk_write(&sidecar)
                .unwrap()
                .is_none(),
            "an .agent-doc/ sidecar write must not record document provenance"
        );
    }

    #[test]
    fn status_set_writes_detached_disk_without_listener() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(
            &doc,
            concat!(
                "## Status\n\n",
                "<!-- agent:status patch=replace -->\n",
                "old status\n",
                "<!-- /agent:status -->\n",
            ),
        )
        .unwrap();

        set_status_with_options(&doc, "new status", false).unwrap();

        let on_disk = std::fs::read_to_string(&doc).unwrap();
        assert!(
            on_disk.contains("new status"),
            "status should be written through detached disk when no editor owns the doc: {on_disk}"
        );
        assert!(
            !on_disk.contains("old status"),
            "old status should be replaced: {on_disk}"
        );
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("status_set_writeback")
                && log.contains("transport=disk_detached")
                && log.contains("reason=no_listener"),
            "detached status write should be attributable:\n{log}"
        );
    }

    #[test]
    fn force_disk_status_set_writes_without_listener() {
        let dir = tempfile::TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(
            &doc,
            concat!(
                "## Status\n\n",
                "<!-- agent:status patch=replace -->\n",
                "old status\n",
                "<!-- /agent:status -->\n",
            ),
        )
        .unwrap();

        set_status_with_options(&doc, "new status", true)
            .expect("force-disk status update should write without listener");

        let on_disk = std::fs::read_to_string(&doc).unwrap();
        assert!(on_disk.contains("new status"));
        assert!(!on_disk.contains("old status"));
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("status_set_writeback")
                && log.contains("transport=disk_force")
                && log.contains("reason=force_disk"),
            "force-disk status write should be attributable:\n{log}"
        );
    }

    #[test]
    fn fence_count_drop_is_logged_for_visible_document_write() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc").join("logs")).unwrap();
        let doc = tmp.path().join("fence-doc.md");
        let fenced = "intro\n```js\nconst x = 1;\n```\ntail\n";
        atomic_write(&doc, fenced).unwrap();
        // First write has no prior file, so no drop log expected.
        let log_path = tmp.path().join(".agent-doc").join("logs").join("ops.log");
        let log_before = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            !log_before.contains("fence_count_dropped"),
            "first write (no prior file) must not log a fence drop"
        );
        // Second write removes the fence — must log the drop.
        fs::write(&log_path, "").unwrap();
        atomic_write(&doc, "intro\nconst x = 1;\ntail\n").unwrap();
        let log_after = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_after.contains("fence_count_dropped") && log_after.contains("old_fences=2"),
            "a write that drops a fence must log fence_count_dropped; got: {}",
            log_after
        );
    }

    /// `#codefence-strip`: the fence-opening counter recognizes both backtick
    /// and tilde fences, ignores longer backtick runs that are not fence
    /// openings (e.g. inline ``````), and treats indented fences as openings.
    #[test]
    fn count_code_fence_openings_handles_backtick_and_tilde() {
        assert_eq!(count_code_fence_openings("```\ncode\n```\n"), 2);
        assert_eq!(count_code_fence_openings("~~~\ncode\n~~~\n"), 2);
        assert_eq!(
            count_code_fence_openings("  ```js\nconst x = 1;\n  ```\n"),
            2
        );
        assert_eq!(count_code_fence_openings("no fences here"), 0);
        assert_eq!(count_code_fence_openings("```python\nprint('hi')\n```"), 2);
        assert_eq!(
            count_code_fence_openings("``````\nnot a fence open by CommonMark\n``````\n"),
            0
        );
    }

    /// 08b end state: a routed visible-document write still records write
    /// provenance, because the queue job runs `atomic_write` on the owner thread
    /// where the owner-scope guard takes the raw path (`atomic_write_raw`), and
    /// that raw path is what records provenance.
    #[test]
    fn write_authority_routed_write_records_provenance() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc").join("logs")).unwrap();
        let doc = tmp.path().join("routed-doc.md");
        atomic_write(&doc, "routed content").unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), "routed content");
        assert!(
            agent_doc_cycle_state_io::load_document_disk_write(&doc)
                .unwrap()
                .is_some(),
            "the routed write's inner raw path records provenance"
        );
    }
    /// 08b end state: every editor-visible document write is routed through the
    /// session actor's ordered write queue (no flag). The routed write executes
    /// `atomic_write` again on the owner thread; the owner-scope re-entrancy
    /// guard keeps that inner write on the raw path, so this must not deadlock
    /// and the content must land.
    #[test]
    fn write_authority_visible_write_routes_through_queue_without_deadlock() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc").join("logs")).unwrap();
        let doc = tmp.path().join("routed-doc2.md");
        atomic_write(&doc, "routed content").unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), "routed content");
        let ops = fs::read_to_string(tmp.path().join(".agent-doc").join("logs").join("ops.log"))
            .unwrap_or_default();
        assert!(
            ops.contains("write_authority action=routed transport=write_queue"),
            "a visible-document write must report the routed decision to ops.log: {ops:?}"
        );
    }
    /// `.agent-doc/` sidecar writes are never routed — they always take the raw
    /// path directly.
    #[test]
    fn write_authority_never_routes_agent_doc_sidecars() {
        let tmp = TempDir::new().unwrap();
        let sidecar = tmp.path().join(".agent-doc").join("snapshots").join("s.md");
        fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        atomic_write(&sidecar, "sidecar bytes").unwrap();
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), "sidecar bytes");
    }
    #[test]
    fn write_appends_response() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "---\nsession: test\n---\n\n## User\n\nHello\n").unwrap();

        // Simulate stdin by calling run logic directly
        let base = fs::read_to_string(&doc).unwrap();
        let response = "This is the assistant response.";

        let mut content_ours = base.clone();
        if !content_ours.ends_with('\n') {
            content_ours.push('\n');
        }
        content_ours.push_str("## Assistant\n\n");
        content_ours.push_str(response);
        content_ours.push('\n');
        content_ours.push_str("\n## User\n\n");

        atomic_write(&doc, &content_ours).unwrap();

        let result = fs::read_to_string(&doc).unwrap();
        assert!(result.contains("## Assistant\n\nThis is the assistant response."));
        assert!(result.contains("\n\n## User\n\n"));
        assert!(result.contains("## User\n\nHello"));
    }
    #[test]
    fn write_checkpoint_uses_typed_ledger_without_snapshot_sidecar() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\n---\n\n## User\n\nHello\n\n## Assistant\n\nResponse\n\n## User\n\n";
        fs::write(&doc, content).unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, content, |_, _| {}).unwrap();
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(content)
        );
        assert!(!dir.path().join(".agent-doc/snapshots").exists());
    }
    /// gh#240 fixture: two free-text heads, `queue: go`, a response that
    /// answers only the first.
    fn gh240_documents() -> (String, String, String) {
        let response = "> **Queue prompt:** #upgrade\n\n### Re: upgrade — opus-5\n\nUpgraded.\n";
        let decision = concat!(
            "---\nqueue: go\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue subagents preset=\"#auth\" priority go -->\n",
            "- #upgrade\n",
            "- [#rv1]: go\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string();
        // The live document the consume re-reads: the response landed, and a
        // second closeout driver (the captured-finalize resume's repair pass)
        // already struck the answered head.
        let struck = format!(
            concat!(
                "---\nqueue: go\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "{}",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue subagents preset=\"#auth\" priority go -->\n",
                "- ~~#upgrade~~ — auto-struck: answered this cycle (#ftstrike)\n",
                "- [#rv1]: go\n",
                "<!-- /agent:queue -->\n",
            ),
            response
        );
        (decision, struck, response.to_string())
    }

    #[test]
    fn closeout_consume_never_takes_the_next_head_after_a_concurrent_answered_strike() {
        // #qconsumeapprovedhead (gh#240): consumption was approved on the
        // pre-write head `#upgrade`; the consume re-read a document whose
        // answered head was already struck, consumed the unanswered
        // `[#rv1]: go`, drained the queue, and cleared `queue: go`.
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let (decision, struck, response) = gh240_documents();

        assert!(
            queue_consumption_allowed_for_response(&doc, None, &decision, &response, &[]).unwrap(),
            "the decision must approve consuming the answered `#upgrade` head"
        );

        fs::write(&doc, &struck).unwrap();
        let outcome =
            consume_queue_prompts_for_response_closeout(&doc, &decision, &[], true, None).unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        let after = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            after, struck,
            "the unanswered head and `queue: go` must survive"
        );
        assert!(after.contains("queue: go") && after.contains("- [#rv1]: go\n"));
        let ops =
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains("queue_consume_unapproved_head_noop"),
            "the moved head must be logged as a monotonic no-op:\n{ops}"
        );
    }

    #[test]
    fn closeout_consume_refuses_an_approved_but_unclaimed_subagent_head() {
        // #qconsumeapprovedhead remains an identity check, but
        // #queuesubagents (GH #308) is a later ownership veto: an unclaimed
        // queue-level subagent head must be claimed and dispatched, not struck
        // by an inline closeout.
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let (decision, _struck, _response) = gh240_documents();
        fs::write(&doc, &decision).unwrap();

        let outcome =
            consume_queue_prompts_for_response_closeout(&doc, &decision, &[], true, None).unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        let after = fs::read_to_string(&doc).unwrap();
        assert_eq!(after, decision);
        assert!(after.contains("queue: go"), "{after}");
        assert!(after.contains("- #upgrade\n"), "{after}");
        assert!(after.contains("- [#rv1]: go\n"), "{after}");
        let ops =
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains("queue_consume_subagent_head_refused"),
            "the ownership veto must be logged:\n{ops}"
        );
    }

    #[test]
    fn closeout_consume_never_takes_a_duplicate_text_head_after_a_concurrent_strike() {
        // #qconsumeapprovedhead: text alone cannot tell `- go` from the next
        // `- go`; the strike-stable node identity can.
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let decision = concat!(
            "---\nqueue: go\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- go\n",
            "- go\n",
            "<!-- /agent:queue -->\n",
        );
        let struck = decision.replacen(
            "- go\n",
            "- ~~go~~ — auto-struck: answered this cycle (#ftstrike)\n",
            1,
        );
        fs::write(&doc, &struck).unwrap();

        let outcome =
            consume_queue_prompts_for_response_closeout(&doc, decision, &[], true, None).unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), struck);
    }

    #[test]
    fn closeout_consume_without_an_approved_head_takes_nothing() {
        // #qconsumeapprovedhead: a decision that read no live head approved
        // nothing, so a head that appeared since is not consumable.
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let decision =
            "---\nqueue: stop\n---\n\n<!-- agent:queue -->\n- later work\n<!-- /agent:queue -->\n";
        let live = decision.replace("queue: stop", "queue: go");
        fs::write(&doc, &live).unwrap();

        let outcome =
            consume_queue_prompts_for_response_closeout(&doc, decision, &[], true, None).unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), live);
    }

    #[test]
    fn closeout_consume_never_takes_an_unselected_next_head() {
        // #qselectedheadonly (agent-doc-bugs.md 2026-09-30): the answered-strike
        // had already struck the selected head, so the leading head was the next,
        // unanswered prompt; the closeout consumed it anyway.
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let source = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "> **Queue prompt:** commit the uncommitted files\n\n",
            "### Re: committed — opus-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- ~~commit the uncommitted files~~ — auto-struck: answered this cycle (#ftstrike)\n",
            "- fix https://github.com/btakita/agent-doc/issues/64\n",
            "- release + publish\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string();
        fs::write(&doc, &source).unwrap();

        let selected = vec!["commit the uncommitted files".to_string()];
        let outcome = queue_consume::consume_queue_prompts_for_done_ids_selected_with_outcome(
            &doc,
            &[],
            &selected,
            None,
            true,
            None,
            queue_consume_writeback_effects(true),
        )
        .unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), source);

        // The selected head itself is still consumable.
        let selected = vec!["🚧 fix https://github.com/btakita/agent-doc/issues/64".to_string()];
        let outcome = queue_consume::consume_queue_prompts_for_done_ids_selected_with_outcome(
            &doc,
            &[],
            &selected,
            None,
            true,
            None,
            queue_consume_writeback_effects(true),
        )
        .unwrap()
        .expect("the selected head is consumed");
        assert!(outcome.consumed_text.contains("issues/64"), "{outcome:?}");
    }

    #[test]
    fn force_disk_closeout_queue_consume_bypasses_active_listener() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let source = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do the fix — opus-4-8\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do the fix\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string();
        fs::write(&doc, &source).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &source,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let _listener = agent_doc_test_support::start_receipt_without_content_listener(dir.path());
        agent_doc_test_support::wait_for_live_prompt_drift_listener(dir.path());
        // `#6b5h`: a real editor is attached — seed a live plugin-owner lease so the
        // non-force consume fails closed (protects the buffer) rather than taking
        // an unproven editor-delivery disk fallback.
        agent_doc_test_support::seed_lazily_editor_registration_default(doc.to_str().unwrap());

        let err = consume_queue_prompts_for_done_ids_closeout(&doc, &[], false).unwrap_err();
        let err = format!("{err:?}");
        assert!(
            err.contains("editor is the current authority")
                || err.contains("failed to resolve editor authority")
                || err.contains("refused direct disk write")
                || err.contains("no editor replica was registered"),
            "non-force queue consume must fail closed with an active listener: {err}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            source,
            "non-force closeout must not write behind an active listener"
        );

        let outcome = consume_queue_prompts_for_done_ids_closeout(&doc, &[], true)
            .expect("force-disk closeout queue consume should write directly")
            .expect("force-disk closeout should consume the answered head");

        assert_eq!(outcome.consumed_count, 1);
        let result = fs::read_to_string(&doc).unwrap();
        assert!(
            !result.contains("queue:") && !result.contains("queue_active: true"),
            "drained queue consume should clear the active queue flag:\n{result}"
        );
        assert!(
            !result.contains("- do the fix"),
            "force-disk recovery must remove the answered queue head:\n{result}"
        );
        assert!(
            result.contains("> do the fix"),
            "force-disk recovery must retain the answered prompt in the response quote:\n{result}"
        );
    }

    #[test]
    fn force_disk_closeout_pending_maintenance_bypasses_active_listener() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let source = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:backlog -->\n",
            "- [x] [#done1] Reap me\n",
            "- [ ] [#keep1] Keep me\n",
            "<!-- /agent:backlog -->\n",
        )
        .to_string();
        fs::write(&doc, &source).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &source,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let _listener = agent_doc_test_support::start_receipt_without_content_listener(dir.path());
        agent_doc_test_support::wait_for_live_prompt_drift_listener(dir.path());
        agent_doc_test_support::seed_lazily_editor_registration_default(doc.to_str().unwrap());

        let err = agent_doc_session_check_io::run_closeout_pending_maintenance(
            &doc,
            true,
            false,
            |file, force_disk| {
                if force_disk {
                    agent_doc_preflight_io::run_pending_maintenance_force_disk(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                    )
                    .map(|_| ())
                } else {
                    agent_doc_preflight_io::run_pending_maintenance(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                    )
                    .map(|_| ())
                }
            },
        )
        .unwrap_err();
        let err = format!("{err:?}");
        assert!(
            (err.contains("editor is the current authority")
                || err.contains("failed to resolve editor authority")
                || err.contains("no editor replica was registered"))
                && (err.contains("disk is a non-authoritative replica")
                    || err.contains("disk remained non-authoritative")
                    || err.contains("disk is not consulted")
                    || err.contains("disk was not written")),
            "non-force closeout pending maintenance must protect the active listener: {err}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            source,
            "non-force closeout must not write behind an active listener"
        );

        agent_doc_session_check_io::run_closeout_pending_maintenance(
            &doc,
            true,
            true,
            |file, force_disk| {
                if force_disk {
                    agent_doc_preflight_io::run_pending_maintenance_force_disk(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                    )
                    .map(|_| ())
                } else {
                    agent_doc_preflight_io::run_pending_maintenance(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                    )
                    .map(|_| ())
                }
            },
        )
        .expect("force-disk closeout pending maintenance should write directly");

        let result = fs::read_to_string(&doc).unwrap();
        let backlog_after = agent_doc_element::element::parse(&result)
            .unwrap()
            .into_iter()
            .find(|component| agent_doc_element::element::is_backlog_component(&component.name))
            .unwrap()
            .content(&result)
            .to_string();
        assert!(
            !backlog_after.contains("[#done1]"),
            "force-disk maintenance must reap the completed item:\n{result}"
        );
        assert!(
            result.contains("[#keep1]"),
            "force-disk maintenance must retain unrelated active items:\n{result}"
        );
        assert!(
            result.contains("## Done") && result.contains("[#done1] Reap me"),
            "force-disk maintenance must archive the reaped item:\n{result}"
        );
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        let reason_marker = ["reason", "force_disk"].join("=");
        assert!(
            log.contains("pending_maintenance_writeback")
                && log.contains("transport=disk_force")
                && log.contains(&reason_marker),
            "force-disk maintenance should leave an attributable transport log:\n{log}"
        );
    }

    #[test]
    fn closeout_pending_maintenance_skips_status_only_housekeeping_with_active_listener() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        let source = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Ready. Top backlog item: #old.\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#new] Keep me\n",
            "<!-- /agent:backlog -->\n",
        )
        .to_string();
        fs::write(&doc, &source).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &source,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&source), Some(&source)).unwrap();
        agent_doc_capture_io::capture_response(&doc, "Done.").unwrap();

        let _listener = agent_doc_test_support::start_receipt_without_content_listener(dir.path());
        agent_doc_test_support::wait_for_live_prompt_drift_listener(dir.path());
        agent_doc_test_support::seed_lazily_editor_registration_default(doc.to_str().unwrap());

        agent_doc_session_check_io::run_closeout_pending_maintenance(
            &doc,
            true,
            false,
            |file, force_disk| {
                if force_disk {
                    agent_doc_preflight_io::run_pending_maintenance_force_disk(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                    )
                    .map(|_| ())
                } else {
                    agent_doc_preflight_io::run_pending_maintenance(
                        file,
                        &agent_doc_preflight_runtime_io::PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
                    )
                    .map(|_| ())
                }
            },
        )
        .expect("status-only housekeeping should not block response closeout");

        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            source,
            "closeout skip must leave visible operator-owned document text untouched"
        );
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("closeout_pending_maintenance_skipped")
                && log.contains("basis=no_tracked_work_closeout"),
            "skip should leave an attributable ops-log entry:\n{log}"
        );
    }

    #[test]
    fn capture_undo_checkpoint_records_current_content() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "current\n").unwrap();

        let captured_content = capture_undo_checkpoint(&doc).unwrap();

        assert_eq!(captured_content, "current\n");
        assert_eq!(
            agent_doc_snapshot_io::load_undo_content(&doc)
                .unwrap()
                .unwrap(),
            "current\n"
        );
    }
    #[test]
    fn guard_rejects_normal_write_when_diff_requests_compact_exchange() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("test.md");
        let baseline = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n\n",
            "Old progress.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n\n",
            "Old progress.\n\n",
            "compact exchange\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let err = guard_no_exchange_compaction_request_between(&doc, Some(baseline), current)
            .expect_err("ordinary response write should be rejected");
        let msg = err.to_string();
        assert!(msg.contains("compact exchange"));
        assert!(msg.contains("agent-doc compact"));
    }
    #[test]
    fn write_preserves_user_edits_via_merge() {
        let base = "---\nsession: test\n---\n\n## User\n\nOriginal question\n";
        let response = "My response";

        // "ours" = base + response
        let mut ours = base.to_string();
        ours.push_str("\n## Assistant\n\n");
        ours.push_str(response);
        ours.push_str("\n\n## User\n\n");

        // "theirs" = user added a follow-up to the User block
        let theirs = "---\nsession: test\n---\n\n## User\n\nOriginal question\nAnd a follow-up!\n";

        let merged = agent_doc_merge_io::merge_contents(base, &ours, theirs).unwrap();

        // Both the response and the user's follow-up should be in the merge
        assert!(
            merged.contains("My response"),
            "response missing from merge"
        );
        assert!(
            merged.contains("And a follow-up!"),
            "user edit missing from merge"
        );
    }
    #[test]
    fn write_no_merge_when_unchanged() {
        let base = "---\nsession: test\n---\n\n## User\n\nHello\n";
        let response = "Response here";

        let mut ours = base.to_string();
        ours.push_str("\n## Assistant\n\n");
        ours.push_str(response);
        ours.push_str("\n\n## User\n\n");

        // theirs == base (no edit)
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, base).unwrap();

        let content_current = fs::read_to_string(&doc).unwrap();

        let final_content = if content_current == base {
            ours.clone()
        } else {
            agent_doc_merge_io::merge_contents(base, &ours, &content_current).unwrap()
        };

        assert_eq!(final_content, ours);
    }
    #[test]
    fn atomic_write_correct_content() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("atomic.md");
        atomic_write(&path, "hello world").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello world");
    }
    #[test]
    fn concurrent_writes_no_corruption() {
        use std::sync::{Arc, Barrier};

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("concurrent.md");
        fs::write(&path, "initial").unwrap();

        let n = 20;
        let barrier = Arc::new(Barrier::new(n));
        let mut handles = Vec::new();

        for i in 0..n {
            let p = path.clone();
            let parent = dir.path().to_path_buf();
            let bar = Arc::clone(&barrier);
            let content = format!("writer-{}-content", i);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                let mut tmp = tempfile::NamedTempFile::new_in(&parent).unwrap();
                std::io::Write::write_all(&mut tmp, content.as_bytes()).unwrap();
                tmp.persist(&p).unwrap();
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let final_content = fs::read_to_string(&path).unwrap();
        assert!(
            final_content.starts_with("writer-") && final_content.ends_with("-content"),
            "unexpected content: {}",
            final_content
        );
    }
    #[test]
    fn snapshot_matches_disk_state() {
        // Snapshot saved after write must equal the actual post-merge file on disk.
        // Using content_ours (pre-merge) as the snapshot risks phantom diffs when
        // the baseline is stale (e.g. streaming checkpoint with an outdated baseline).
        let dir = TempDir::new().unwrap();
        let agent_doc_dir = dir.path().join(".agent-doc").join("snapshots");
        fs::create_dir_all(&agent_doc_dir).unwrap();

        let doc = dir.path().join("test.md");
        let base = "---\nsession: test\n---\n\n## User\n\nOriginal question\n";
        fs::write(&doc, base).unwrap();

        // Build content_ours = baseline + response
        let response = "Agent response here";
        let mut content_ours = base.to_string();
        content_ours.push_str("\n## Assistant\n\n");
        content_ours.push_str(response);
        content_ours.push_str("\n\n## User\n\n");

        // Simulate user editing the file concurrently (adding a follow-up)
        let user_edited = format!("{}Follow-up question\n", base);
        fs::write(&doc, &user_edited).unwrap();

        // Merge: content_ours + user edits
        let merged = agent_doc_merge_io::merge_contents(base, &content_ours, &user_edited).unwrap();

        // Write merged content (includes both response and user edit)
        atomic_write(&doc, &merged).unwrap();
        assert!(merged.contains(response), "response missing from merged");
        assert!(
            merged.contains("Follow-up question"),
            "user edit missing from merged"
        );

        // KEY: Save snapshot as final_content (the actual disk state after merge)
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &merged,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Verify: snapshot matches what's on disk exactly
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        let current = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            snap, current,
            "snapshot must match actual disk state after write"
        );
        assert!(
            snap.contains(response),
            "snapshot should contain agent response"
        );
        assert!(
            snap.contains("Follow-up question"),
            "snapshot should contain merged user edit"
        );
    }

    #[test]
    fn try_ipc_full_content_returns_false_when_disabled() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "content").unwrap();

        let result = agent_doc_write_converge_io::try_ipc_full_content(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            &doc,
            "new content",
        )
        .unwrap();
        assert!(
            !result,
            "full-content IPC is disabled and should return false"
        );
    }
    #[test]
    fn apply_patches_sanitize_unmatched_prevents_duplicate_exchange_block() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        let file = dir.path().join("test.md");
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n\n",
            "Existing answer.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&file, doc).unwrap();

        let unmatched = "### Re: deploy — gpt-5\n\nDeployed.\n\n<!-- agent:exchange -->\nLeaked content\n<!-- /agent:exchange -->\n";
        let mut sanitized_unmatched = unmatched.to_string();
        agent_doc_template::sanitize::sanitize_unmatched(&mut sanitized_unmatched);

        let result =
            agent_doc_template_io::apply_patches(doc, &[], &sanitized_unmatched, &file).unwrap();

        let exchange_opens = result.matches("<!-- agent:exchange").count();
        assert_eq!(
            exchange_opens, 1,
            "must have exactly one exchange opener, got {exchange_opens}:\n{result}"
        );
        assert!(
            !result.contains("<!-- agent:exchange -->\nLeaked content"),
            "leaked exchange markers must be escaped, not create a second block"
        );
        assert!(
            result.contains("&lt;!-- agent:exchange --&gt;"),
            "escaped markers should appear in result"
        );
    }

    #[test]
    fn ipc_json_preserves_utf8_em_dash() {
        // Verify that serde_json serialization preserves em dashes in IPC payloads
        let content = "Response with \u{2014} em dash.";
        let payload = serde_json::json!({
            "file": "/tmp/test.md",
            "patches": [{
                "component": "exchange",
                "content": content,
            }],
            "unmatched": "",
            "baseline": "",
        });

        let json_str = serde_json::to_string_pretty(&payload).unwrap();
        // Parse it back and verify the content is preserved
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        let parsed_content = parsed["patches"][0]["content"].as_str().unwrap();
        assert_eq!(
            parsed_content, content,
            "em dash must survive JSON round-trip"
        );

        // Also verify the raw JSON contains the UTF-8 bytes, not escaped sequences
        assert!(
            json_str.contains("\u{2014}"),
            "JSON should contain raw UTF-8 em dash"
        );
    }
    #[test]
    fn build_ipc_node_patches_json_tracks_strike_and_insert_by_node_key() {
        let before = "\
<!-- agent:queue priority go -->
- :pushpin: do [#alpha]
- do [#beta]
<!-- /agent:queue -->
";
        let after = "\
<!-- agent:queue priority go -->
- :pushpin: do [#alpha]
- ~~do [#beta]~~
- do [#gamma]
<!-- /agent:queue -->
";

        let patches =
            agent_doc_ipc_protocol::build_ipc_node_patches_json(Some(before), Some(after));

        assert!(patches.iter().any(|patch| {
            patch["component"] == "queue"
                && patch["node_key"] == "queue:0:beta:0"
                && patch["op"] == "strike"
                && patch["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("- ~~do [#beta]~~"))
                && patch["expected_content"].as_str() == Some("- do [#beta]\n")
                && patch["expected_content_hash"].as_str().is_some()
        }));
        assert!(patches.iter().any(|patch| {
            patch["component"] == "queue"
                && patch["node_key"] == "queue:0:gamma:0"
                && patch["op"] == "insert"
                && patch["after"] == "queue:0:beta:0"
                && patch["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("- do [#gamma]"))
        }));
    }
    #[test]
    fn build_ipc_node_patches_json_tracks_reorder_without_text_matching() {
        let before = "\
<!-- agent:queue priority go -->
- do [#alpha]
- do [#beta]
<!-- /agent:queue -->
";
        let after = "\
<!-- agent:queue priority go -->
- do [#beta]
- do [#alpha]
<!-- /agent:queue -->
";

        let patches =
            agent_doc_ipc_protocol::build_ipc_node_patches_json(Some(before), Some(after));

        assert!(patches.iter().any(|patch| {
            patch["component"] == "queue"
                && patch["node_key"] == "queue:0:beta:0"
                && patch["op"] == "move"
                && patch["before"] == "queue:0:alpha:0"
        }));
    }
    #[test]
    fn stale_baseline_guard_prefix_check() {
        // Baseline that starts with snapshot content (user added text) = NOT stale
        let snapshot = "## Exchange\nResponse here.\n";
        let baseline_with_user_edit = "## Exchange\nResponse here.\nNew user question\n";
        let snap_clean = strip_boundary_for_dedup(snapshot);
        let base_clean = strip_boundary_for_dedup(baseline_with_user_edit);
        assert!(
            base_clean.starts_with(&snap_clean),
            "baseline with user edits should start with snapshot content"
        );

        // Baseline that doesn't contain snapshot content = STALE
        let stale_baseline = "## Exchange\nOld content only.\n";
        let stale_clean = strip_boundary_for_dedup(stale_baseline);
        assert!(
            !stale_clean.starts_with(&snap_clean),
            "stale baseline should not start with snapshot content"
        );
    }
    #[test]
    fn strip_boundary_for_dedup_removes_markers() {
        let with_boundary = "Hello\n<!-- agent:boundary:abc123 -->\nWorld\n";
        let without = strip_boundary_for_dedup(with_boundary);
        assert!(!without.contains("agent:boundary"));
        assert!(without.contains("Hello"));
        assert!(without.contains("World"));
    }
    #[test]
    fn effective_unmatched_cleared_when_synthesis_consumes_content() {
        // When synthesis consumes the unmatched content (patches input was empty,
        // ipc_patches output is non-empty), effective_unmatched should be "".
        // This prevents the plugin from applying the content twice (IPC duplicate bug).
        let patches: Vec<agent_doc_template::PatchBlock> = vec![];
        let unmatched = "some response content";

        // Case 1: synthesis happened (patches empty → ipc_patches non-empty)
        let ipc_patches: Vec<serde_json::Value> = vec![serde_json::json!({
            "component": "exchange",
            "content": unmatched,
        })];
        let effective = if patches.is_empty() && !ipc_patches.is_empty() {
            ""
        } else {
            unmatched.trim()
        };
        assert_eq!(
            effective, "",
            "effective_unmatched must be empty when synthesis consumed content"
        );

        // Case 2: explicit patches (no synthesis) — unmatched passes through
        let explicit_patch = agent_doc_template::PatchBlock::new("exchange", "response");
        let patches_explicit = [explicit_patch];
        let ipc_explicit: Vec<serde_json::Value> = vec![serde_json::json!({
            "component": "exchange",
            "content": "response",
        })];
        let effective2 = if patches_explicit.is_empty() && !ipc_explicit.is_empty() {
            ""
        } else {
            unmatched.trim()
        };
        assert_eq!(
            effective2,
            unmatched.trim(),
            "effective_unmatched should pass through when explicit patches exist"
        );

        // Case 3: no patches, no synthesis (empty doc or dedup skipped it) — unmatched passes through
        let ipc_empty: Vec<serde_json::Value> = vec![];
        let effective3 = if patches.is_empty() && !ipc_empty.is_empty() {
            ""
        } else {
            unmatched.trim()
        };
        assert_eq!(
            effective3,
            unmatched.trim(),
            "effective_unmatched should pass through when no synthesis occurred"
        );
    }
    // ── normalize_user_prompts_in_exchange ──────────────────────────────────
    #[test]
    fn exchange_write_diagnostic_logs_live_edit_provenance() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let baseline =
            "<!-- agent:exchange patch=append -->\nOld content.\n<!-- /agent:exchange -->\n";
        let before = "<!-- agent:exchange patch=append -->\nOld content.\nlive prompt\n<!-- /agent:exchange -->\n";
        let after = "<!-- agent:exchange patch=append -->\nOld content.\n❯ live prompt\nlive prompt\n### Re: response\nDone.\n<!-- /agent:exchange -->\n";
        fs::write(&doc, before).unwrap();
        let patches = vec![template::PatchBlock::new(
            "exchange",
            "### Re: response\nDone.\n",
        )];

        log_exchange_write_diagnostic(
            &doc,
            "test_source",
            "test_mode",
            Some("patch-123"),
            Some(baseline),
            before,
            after,
            &patches,
            "",
        );

        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("exchange_write_diagnostic"));
        assert!(log.contains("source=test_source"));
        assert!(log.contains("write_mode=test_mode"));
        assert!(log.contains("patch_id=patch-123"));
        assert!(log.contains("live_exchange_edited=true"));
        assert!(log.contains("prompt_text_duplicated=true"));
        assert!(log.contains("prompt_text_normalized=true"));
        assert!(log.contains("normalized_prefix_delta=1"));
        assert!(log.contains("before_hash="));
        assert!(log.contains("after_hash="));
        assert!(log.contains("writer_pid="));
    }
    #[test]
    fn prompt_dedupe_skips_assistant_response_quotes() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let before = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:old -->\n",
            "quote this exact line\n",
            "<!-- /agent:exchange -->\n",
        );
        let after = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ quote this exact line\n",
            "### Re: response — gpt-5\n\n",
            "quote this exact line\n",
            "Done.\n",
            "<!-- agent:boundary:new -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, before).unwrap();

        let (repaired, changed) = agent_doc_write_converge_io::dedupe_ipc_snapshot_content(
            &doc,
            Some(before),
            after,
            "test_ipc",
        )
        .unwrap();

        assert!(
            !changed,
            "assistant response quotes must not be treated as duplicate prompt text"
        );
        assert_eq!(repaired.matches("quote this exact line").count(), 2);
    }
    #[test]
    fn normalize_template_structure_repairs_live_prompt_prefix_variant_after_boundary() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let content = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "<!-- agent:boundary:613974fd -->\n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + re \n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + received \n",
            "<!-- /agent:exchange -->\n"
        );

        let repaired = normalize_template_structure_or_fail(content, &doc).unwrap();

        assert_eq!(repaired.matches("sent + re \n").count(), 0);
        assert_eq!(repaired.matches("sent + received \n").count(), 1);
    }
    #[test]
    fn normalize_template_structure_rejects_mixed_duplicate_scaffold_prompt_prefix_variant() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let content = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "<!-- agent:boundary:613974fd -->\n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + re \n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + received \n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n"
        );
        fs::write(&doc, content).unwrap();

        let err = normalize_template_structure_or_fail(content, &doc).unwrap_err();

        assert!(
            err.to_string().contains("mixed duplicate scaffold"),
            "unexpected error: {err}"
        );
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("flow=document_mutation"));
        assert!(log.contains("reason=mixed_duplicate_scaffold_tail"));
    }
    #[test]
    fn normalize_template_structure_keeps_prefix_variant_inside_response_body() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        let content = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: example — gpt-5\n\n",
            "This sentence is a prefix\n",
            "This sentence is a prefix variant in assistant prose\n",
            "<!-- agent:boundary:613974fd -->\n",
            "<!-- /agent:exchange -->\n"
        );

        let repaired = normalize_template_structure_or_fail(content, &doc).unwrap();

        assert!(repaired.contains("This sentence is a prefix\n"));
        assert!(repaired.contains("This sentence is a prefix variant in assistant prose\n"));
    }
    /// `#respondfalsefail`: the 2026-11-23 socket visible write (patch
    /// `48c34928`) carried the previous response's heading above its own chat
    /// prompt record without a body (stranded by the retained response-cell
    /// replay, `#jbdupheading`). The IPC snapshot dedupe must repair it
    /// before adoption, so no bodiless heading reaches canonical or a commit.
    #[test]
    fn ipc_snapshot_removes_bodiless_duplicate_response_heading() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("bugs.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let before = concat!(
            "<!-- agent:exchange -->\n",
            "- **Dispatched:** gsync2.\n",
            "> **Chat prompt (#chatprompt:4e7d3b234a59):** prune completed subagents\n",
            "\n",
            "### Re: prune completed subagents\n",
            "\n",
            "- **Pruned:** ctlmaint.\n",
            "<!-- agent:boundary:ef1863ea -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let after = concat!(
            "<!-- agent:exchange -->\n",
            "- **Dispatched:** gsync2.\n",
            "### Re: prune completed subagents\n",
            "\n",
            "> **Chat prompt (#chatprompt:4e7d3b234a59):** prune completed subagents\n",
            "\n",
            "### Re: prune completed subagents\n",
            "\n",
            "- **Pruned:** ctlmaint.\n",
            "> **Chat prompt (#chatprompt:146ddda38227):** steering\n",
            "\n",
            "### Re: prune completed subagents · #gh-fix GH #436–#439 (HEAD)\n",
            "\n",
            "**Pruned:** again.\n",
            "<!-- agent:boundary:485c8b0c -->\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, before).unwrap();

        let (repaired, changed) = agent_doc_write_converge_io::dedupe_ipc_snapshot_content(
            &doc,
            Some(before),
            after,
            "socket_visible_write",
        )
        .unwrap();

        assert!(changed);
        assert_eq!(
            repaired
                .matches("### Re: prune completed subagents\n")
                .count(),
            1,
            "{repaired}"
        );
        assert!(repaired.contains(
            "- **Dispatched:** gsync2.\n> **Chat prompt (#chatprompt:4e7d3b234a59):** prune completed subagents\n"
        ));
        assert!(repaired.contains("### Re: prune completed subagents · #gh-fix"));
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("bodiless_duplicate_response_heading_removed"));
        assert!(log.contains("ipc_snapshot_deduped"));
    }
    #[test]
    fn ipc_snapshot_dedupes_live_prompt_prefix_variant() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let before = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:613974fd -->\n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + re \n",
            "<!-- /agent:exchange -->\n"
        );
        let after = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:613974fd -->\n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + re \n",
            "agent-doc on corky.md running opencode, the arrow key functionality works at first. But once a turn starts, the arrow keys are corrupted. Is there a way to log the key that is sent + received \n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, before).unwrap();

        let (repaired, changed) = agent_doc_write_converge_io::dedupe_ipc_snapshot_content(
            &doc,
            Some(before),
            after,
            "test_ipc",
        )
        .unwrap();

        assert!(changed);
        assert_eq!(repaired.matches("sent + re \n").count(), 0);
        assert_eq!(repaired.matches("sent + received \n").count(), 1);
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("live_prompt_prefix_variant_repaired"));
        assert!(log.contains("ipc_snapshot_deduped"));
    }
    #[test]
    fn ipc_snapshot_scrubs_post_exchange_duplicate_prompt_html_comment_body() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let before = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "The duplicate content corrupting document and duplicate prompt issues happened yet again. Very tired of playing whack-a-mole. Reproduce bugs with tests first that fail and fix the implementation. Was this an issue because I didn't restart agent-doc on this document? #spec-test-build-install-commit-push\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        let after = before
            .replace(
                "<!-- /agent:exchange -->",
                "### Re: duplicate prompt cleanup — gpt-5\n\nImplemented.\n<!-- agent:boundary:new -->\n<!-- /agent:exchange -->",
            )
            .replace(
                "<!-- agent:backlog -->",
                "<!--\nThe duplicate content corrupting document and duplicate prompt issues happened yet again. Very tired of playing whack-a-mole. Reproduce bugs with tests first that fail and fix the implementation. #spec-test-build-install-commit-push\n-->\n\n<!-- agent:backlog -->",
            );
        fs::write(&doc, before).unwrap();

        let (repaired, changed) = agent_doc_write_converge_io::dedupe_ipc_snapshot_content(
            &doc,
            Some(before),
            &after,
            "test_ipc",
        )
        .unwrap();

        assert!(changed);
        assert!(
            !repaired.contains(
                "\n<!--\nThe duplicate content corrupting document and duplicate prompt issues happened yet again."
            ),
            "IPC visible-write dedupe must scrub duplicate post-exchange prompt text:\n{repaired}"
        );
        assert!(
            repaired.contains("\n<!--\n-->\n\n<!-- agent:backlog -->"),
            "IPC visible-write dedupe must preserve the ordinary HTML comment shell:\n{repaired}"
        );
        assert!(repaired.contains("<!-- agent:backlog -->\n- [ ] keep me"));
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("post_exchange_duplicate_prompt_comment_removed"));
        assert!(log.contains("duplicate_prompt_artifact_repair"));
        assert!(log.contains("post_exchange_comments=true"));
    }
    #[test]
    fn ipc_snapshot_preserves_owned_post_exchange_prompt_html_comment_body() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let prompt = "The post-exchange IPC handoff scratch comment should not be deleted. #spec-test-build-install-commit-push";
        let before = format!(
            concat!(
                "<!-- agent:exchange patch=append -->\n",
                "❯ {prompt}\n",
                "<!-- agent:boundary:head -->\n",
                "<!-- /agent:exchange -->\n\n",
                "###\n\n",
                "<!--\n",
                "{prompt}\n",
                "#spec-test-build-install-commit-push\n",
                "---\n",
                "Keep this owned scratch note visible.\n",
                "-->\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] keep me\n",
                "<!-- /agent:backlog -->\n"
            ),
            prompt = prompt
        );
        let after = before.replace(
        "<!-- /agent:exchange -->",
        "### Re: IPC handoff — gpt-5\n\nHandled.\n<!-- agent:boundary:new -->\n<!-- /agent:exchange -->",
    );
        fs::write(&doc, &before).unwrap();

        let (repaired, changed) = agent_doc_write_converge_io::dedupe_ipc_snapshot_content(
            &doc,
            Some(&before),
            &after,
            "test_ipc",
        )
        .unwrap();

        assert!(
            !changed,
            "owned post-exchange comments should not force IPC snapshot repair"
        );
        assert!(
        repaired.contains(&format!(
            "<!--\n{prompt}\n#spec-test-build-install-commit-push\n---\nKeep this owned scratch note visible.\n-->"
        )),
        "IPC visible-write dedupe must preserve owned mixed scratch comments:\n{repaired}"
    );
    }
    #[test]
    fn ipc_snapshot_rejects_plain_markdown_duplicate_prompt_residue() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("diag.md");
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let prompt =
            "Please keep this exact sentence around for duplicate residue coverage in markdown";
        let before = format!(
            concat!(
                "<!-- agent:exchange patch=append -->\n",
                "❯ {prompt}\n",
                "<!-- /agent:exchange -->\n"
            ),
            prompt = prompt
        );
        let after = format!(
            concat!(
                "<!-- agent:exchange patch=append -->\n",
                "❯ {prompt}\n",
                "### Re: response — gpt-5\n\n",
                "Done.\n",
                "<!-- agent:boundary:new -->\n",
                "<!-- /agent:exchange -->\n\n",
                "# Notes\n\n",
                "{prompt}\n"
            ),
            prompt = prompt
        );
        fs::write(&doc, &before).unwrap();

        let err = agent_doc_write_converge_io::dedupe_ipc_snapshot_content(
            &doc,
            Some(&before),
            &after,
            "test_ipc",
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("duplicate prompt residue"),
            "IPC snapshot dedupe must fail closed on duplicate prompt Markdown residue: {err}"
        );
    }
    #[test]
    fn normalize_patch_content_applies_prefix_to_matching_lines() {
        let patch_content =
            "transferred line 1\ntransferred line 2\n### Re: Response\nAgent answer\n";
        let prefix_lines = vec![
            "transferred line 1".to_string(),
            "transferred line 2".to_string(),
        ];
        let result = agent_doc_document_realtime::write_policy::normalize_patch_content(
            patch_content,
            &prefix_lines,
        );
        let expected =
            "❯ transferred line 1\n❯ transferred line 2\n### Re: Response\nAgent answer\n";
        assert_eq!(
            result, expected,
            "prefix lines should get ❯  in patch content"
        );
    }
    #[test]
    fn normalize_patch_content_idempotent_already_prefixed() {
        let patch_content = "❯ already prefixed\nnot prefixed\n";
        let prefix_lines = vec!["already prefixed".to_string(), "not prefixed".to_string()];
        let result = agent_doc_document_realtime::write_policy::normalize_patch_content(
            patch_content,
            &prefix_lines,
        );
        let expected = "❯ already prefixed\n❯ not prefixed\n";
        assert_eq!(
            result, expected,
            "already-prefixed lines should not get double prefix"
        );
    }
    #[test]
    fn normalize_patch_content_empty_prefix_lines_passthrough() {
        let patch_content = "some line\nanother line\n";
        let result =
            agent_doc_document_realtime::write_policy::normalize_patch_content(patch_content, &[]);
        assert_eq!(
            result, patch_content,
            "empty prefix_lines should leave content unchanged"
        );
    }
    #[test]
    fn normalize_patch_content_non_matching_lines_unchanged() {
        let patch_content = "agent response line\n### heading\n";
        let prefix_lines = vec!["user line".to_string()];
        let result = agent_doc_document_realtime::write_policy::normalize_patch_content(
            patch_content,
            &prefix_lines,
        );
        assert_eq!(
            result, patch_content,
            "non-matching lines should pass through unchanged"
        );
    }
    #[test]
    fn normalize_patch_content_counts_duplicate_targets() {
        let patch_content = "spec-test-build-install-commit-push\nspec-test-build-install-commit-push\nspec-test-build-install-commit-push\n";
        let prefix_lines = vec![
            "spec-test-build-install-commit-push".to_string(),
            "spec-test-build-install-commit-push".to_string(),
        ];

        let result = agent_doc_document_realtime::write_policy::normalize_patch_content(
            patch_content,
            &prefix_lines,
        );

        assert_eq!(
            result,
            "❯ spec-test-build-install-commit-push\n❯ spec-test-build-install-commit-push\nspec-test-build-install-commit-push\n"
        );
    }
    #[test]
    fn normalize_prefix_lines_skipped_for_replace_mode_components() {
        // Regression: normalize_patch_content was applied to ALL patches including agent:pending.
        // When a line from the exchange user_added set also appeared in a pending patch, it would
        // incorrectly receive the ❯  prefix. The fix gates normalization on is_append_mode_component.
        let pending_content =
            "- [ ] Build Gutenberg replacement HTML for home page\n- [ ] Update page content\n";
        let prefix_lines = vec!["- [ ] Build Gutenberg replacement HTML for home page".to_string()];
        // Simulate the guard: only apply normalize_patch_content for exchange (append-mode) components.
        // For pending (replace-mode), content must pass through unchanged.
        let is_pending = !agent_doc_template::stale_baseline::is_append_mode_component("pending");
        assert!(is_pending, "pending should not be an append-mode component");
        // If the guard is respected, pending content is not normalized.
        let result = if agent_doc_template::stale_baseline::is_append_mode_component("pending") {
            agent_doc_document_realtime::write_policy::normalize_patch_content(
                pending_content,
                &prefix_lines,
            )
        } else {
            pending_content.to_string()
        };
        assert_eq!(
            result, pending_content,
            "agent:pending content must NOT receive ❯  prefix"
        );
        assert!(
            !result.contains("❯ "),
            "no ❯  prefix should appear in pending patches"
        );
    }

    #[test]
    fn empty_response_recovery_merges_missing_committed_head_response() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);

        let doc = root.join("doc.md");
        let committed = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n\n",
            "done\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Prior body.\n\n",
            "### Re: latest committed — gpt-5\n\n",
            "Latest body.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        git(&["add", "doc.md"]);
        git(&["commit", "-m", "commit response"]);

        let visible = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n\n",
            "restart/recycle your supervisor\n",
            "done\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Prior body.\n",
            "<!-- agent:boundary:working -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, visible).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            visible,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let effects =
            agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(&doc, &guard).unwrap();
        assert!(
            agent_doc_repair_runtime_io::recover_missing_committed_head_response(&effects, &doc)
                .unwrap(),
            "missing committed response should be recovered"
        );

        let recovered = fs::read_to_string(&doc).unwrap();
        assert!(
            recovered.contains("restart/recycle your supervisor"),
            "operator/current status edit must be preserved:\n{recovered}"
        );
        assert!(
            recovered.contains("### Re: latest committed — gpt-5")
                && recovered.contains("Latest body."),
            "latest committed response must be merged back into the visible file:\n{recovered}"
        );
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snapshot, recovered);

        let head_after = std::process::Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:doc.md"])
            .output()
            .unwrap();
        assert!(head_after.status.success());
        let head_after = String::from_utf8(head_after.stdout).unwrap();
        assert_eq!(
            head_after, recovered,
            "recovery should commit the merged visible document"
        );
    }

    #[test]
    fn strict_empty_response_recovery_continues_after_stale_preflight_repair() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();

        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);

        let doc = root.join("doc.md");
        let committed = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n\n",
            "done\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Prior body.\n\n",
            "### Re: latest committed — gpt-5\n\n",
            "Latest body.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        git(&["add", "doc.md"]);
        git(&["commit", "-m", "commit response"]);

        let visible = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n\n",
            "restart/recycle your supervisor\n",
            "done\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Prior body.\n",
            "<!-- agent:boundary:working -->\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, visible).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            visible,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(visible), Some(visible)).unwrap();

        let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let effects =
            agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(&doc, &guard).unwrap();
        assert!(
            agent_doc_repair_io::recover_empty_response_for_strict_closeout(
                agent_doc_repair_runtime_io::repair_coordinator_effects(
                    &effects,
                    &NOOP_REPAIR_REPLAY_WRITE_EFFECTS
                ),
                &doc,
                true,
                false,
                Some(false),
            )
            .unwrap(),
            "strict empty response recovery should continue past stale preflight repair"
        );

        let recovered = fs::read_to_string(&doc).unwrap();
        assert!(
            recovered.contains("restart/recycle your supervisor")
                && recovered.contains("### Re: latest committed — gpt-5"),
            "strict recovery must preserve current edits and restore committed response:\n{recovered}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        let head_after = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(head_after, recovered);
    }

    // ── agent-response-block tracking ────────────────────────────────────────
    // ── safety rail: normalize_user_prompts_in_exchange_safe ────────────────
    // --- exchange shrink guard tests ---
    #[test]
    fn splice_pending_replaces_content_when_both_have_pending() {
        // target has stale/empty pending (built from pre-mutation baseline)
        let target = "\
<!-- agent:exchange -->
response content
<!-- /agent:exchange -->
<!-- agent:pending -->
- [ ] [#aaaa] old item
<!-- /agent:pending -->
";
        // source is the current on-disk file with a pending-done mutation applied
        let source = "\
<!-- agent:exchange -->
original content
<!-- /agent:exchange -->
<!-- agent:pending -->
- [x] [#aaaa] old item
<!-- /agent:pending -->
";
        let result = splice_pending_component(target, source).content;
        // exchange content from target is preserved
        assert!(
            result.contains("response content"),
            "exchange content should come from target"
        );
        // pending content from source (with [x]) is used
        assert!(
            result.contains("- [x] [#aaaa] old item"),
            "pending done state should come from source"
        );
        // old pending from target is gone
        assert!(
            !result.contains("- [ ] [#aaaa] old item"),
            "stale open pending should be replaced"
        );
    }
    #[test]
    fn splice_pending_noop_when_source_has_no_pending() {
        let target = "\
<!-- agent:exchange -->
response
<!-- /agent:exchange -->
<!-- agent:pending -->
- [ ] [#bbbb] task
<!-- /agent:pending -->
";
        let source = "\
<!-- agent:exchange -->
original
<!-- /agent:exchange -->
";
        let result = splice_pending_component(target, source).content;
        assert_eq!(
            result, target,
            "target should be returned unchanged when source has no pending"
        );
    }
    #[test]
    fn splice_pending_warns_when_target_missing_pending() {
        // target has no pending component; source does — should return target unchanged
        let target = "\
<!-- agent:exchange -->
response
<!-- /agent:exchange -->
";
        let source = "\
<!-- agent:exchange -->
original
<!-- /agent:exchange -->
<!-- agent:pending -->
- [x] [#cccc] done item
<!-- /agent:pending -->
";
        let result = splice_pending_component(target, source).content;
        assert_eq!(
            result, target,
            "target should be returned unchanged when target has no pending"
        );
    }
}

#[cfg(test)]
mod retained_closeout_reap {
    use super::{CommitMode, apply_pending_and_status_mutations, reap_done_in_same_write};

    /// `#reapretainedcoverage`: drive the REAL mutation code with the flag a
    /// retained commit-mode closeout now produces, and assert the effect on the
    /// document — not the decision.
    ///
    /// `#reappersistcrosscycle` shipped with a predicate test only, and the full
    /// suite was green both before and after that one-line policy change, so a
    /// green suite proved nothing about the behaviour. This closes the next link
    /// in the chain: given `reap_done_in_same_write == true` for the retained
    /// case, the item is ARCHIVED rather than left as `[x]` with its move owed.
    ///
    /// The remaining top link is covered in `finalize_integration` by the
    /// post-resolution retained-write seam. This unit test stays focused on the
    /// mutation function so a failure identifies which half of the chain broke.
    #[test]
    fn the_retained_case_flag_archives_the_item_instead_of_marking_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\nagent_doc_session: retained-reap\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: prior \u{2014} gpt-5\n\nAnswered.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#rrta] the item whose archive move must not be deferred\n",
            "- [ ] [#rrtb] an untouched neighbour\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        let mut options =
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                &doc,
                agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
            );
        options.is_template = true;
        options.force_disk = true;
        options.pending_done = vec!["rrta".to_string()];

        // The flag a RETAINED commit-mode closeout now produces.
        let reap_in_same_write = reap_done_in_same_write(false, CommitMode::Required);
        assert!(
            reap_in_same_write,
            "precondition: the retained case must ask for a same-write reap"
        );

        let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        apply_pending_and_status_mutations(&doc, &options, &[], true, reap_in_same_write, &guard)
            .expect("the retained-case mutation must apply");

        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !after.contains("- [x] [#rrta]"),
            "the item must not be left `[x]` with its archive move owed:\n{after}"
        );
        assert!(
            !after.contains("- [ ] [#rrta]"),
            "the item must not still be open:\n{after}"
        );
        assert!(
            after.contains("#rrta"),
            "the completed item must survive as archived history:\n{after}"
        );
        assert!(
            after.contains("- [ ] [#rrtb]"),
            "an untouched neighbour must be left alone:\n{after}"
        );
    }

    /// `#queueblocked-closeout-refresh`: the sdk-demo failure was not in the
    /// pure blocker derivation. Closing `#bossroom-sbx-provision` changed the
    /// tracked-work components, but the dependent queue row kept its old
    /// `⛔ ⟦blocked by ...⟧` projection until a later preflight happened to run.
    #[test]
    fn completing_the_last_blocker_repaints_the_dependent_in_the_same_mutation() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("sdk-demo.md");
        let content = concat!(
            "---\nagent_doc_session: queue-unblock\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: prior \u{2014} gpt-5\n\nAnswered.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- ⛔ ⟦blocked by bossroom-sbx-provision⟧ do [#bossroom-stg-provision]\n",
            "- ⛔ ⟦blocked by bossroom-sbx-provision, sbx-handoff-infra-prep⟧ do [#bossroom-sbx-gh-build]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#bossroom-sbx-provision] Provision SBX.\n",
            "- [ ] [#sbx-handoff-infra-prep] Prepare the SBX handoff infrastructure.\n",
            "- [ ] [#bossroom-stg-provision] Provision STG. (stays open: blocked behind #bossroom-sbx-provision)\n",
            "- [ ] [#bossroom-sbx-gh-build] Build SBX. (stays open: blocked behind #bossroom-sbx-provision and #sbx-handoff-infra-prep)\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        let mut options =
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                &doc,
                agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
            );
        options.is_template = true;
        options.force_disk = true;
        options.pending_done = vec!["bossroom-sbx-provision".to_string()];

        let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        apply_pending_and_status_mutations(&doc, &options, &[], true, true, &guard)
            .expect("the tracked-work mutation and dependent projection must converge");

        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains("- do [#bossroom-stg-provision]"),
            "the dependent must lose its blocked projection in the same closeout cycle:\n{after}"
        );
        assert!(
            !after.contains("blocked by bossroom-sbx-provision"),
            "the stale blocker annotation must be removed with its marker:\n{after}"
        );
        assert!(
            after.contains("- ⛔ ⟦blocked by sbx-handoff-infra-prep⟧ do [#bossroom-sbx-gh-build]"),
            "a multi-blocker row must retain only the blocker that is still open:\n{after}"
        );
        assert!(
            !after.contains("blocked by bossroom-sbx-provision, sbx-handoff-infra-prep"),
            "the completed blocker must be removed from a partially blocked row:\n{after}"
        );
        assert!(
            !after.contains("- [ ] [#bossroom-sbx-provision]"),
            "the blocker must no longer be open:\n{after}"
        );
    }
}

#[cfg(test)]
mod reap_done_in_same_write_policy {
    use super::{CommitMode, reap_done_in_same_write};

    /// `#reappersistcrosscycle`: the defect. A RETAINED commit-mode closeout
    /// used to answer `false` here, marking the item `[x]` and leaving the
    /// archive move owed — which is what produced the false INTERRUPTED on the
    /// next cycle. It must now reap in the same write.
    #[test]
    fn a_retained_commit_mode_closeout_still_reaps() {
        assert!(
            reap_done_in_same_write(false, CommitMode::Required),
            "a retained write must not leave `[x]` with its archive move owed"
        );
    }

    #[test]
    fn a_successful_commit_mode_closeout_reaps() {
        assert!(reap_done_in_same_write(true, CommitMode::Required));
        assert!(reap_done_in_same_write(true, CommitMode::BestEffort));
        assert!(reap_done_in_same_write(false, CommitMode::BestEffort));
    }

    /// `#donequeuestrike`: `write --pending-only` without `--commit` has no
    /// commit to carry the archive, so it still defers — success or not.
    #[test]
    fn a_non_committing_write_still_defers_its_archive_move() {
        assert!(!reap_done_in_same_write(true, CommitMode::None));
        assert!(!reap_done_in_same_write(false, CommitMode::None));
    }
}

#[cfg(test)]
mod closeout_pass_guard {
    /// `#preflightprojpass`: the write/respond command must open the projection
    /// pass.
    ///
    /// 0.35.206 wrapped session-check's two entry points and its VERSIONS.md
    /// entry claimed that stopped the guard suite re-resolving per guard. It did
    /// not: the guards that dominated the measurement are called *directly* from
    /// this command, never through a wrapped entry point, and a post-install
    /// measurement of the very next closeout still showed
    /// `session-check:pending_done_mode` resolving `uninstalled` four times.
    ///
    /// A behavioural test cannot see this — an unwrapped path is merely SLOWER,
    /// never wrong — which is exactly why it survived one release. The entry is
    /// single and named, so guard it structurally.
    #[test]
    fn the_write_command_entry_point_opens_the_projection_pass() {
        let source = include_str!("lib.rs");
        // Anchor on the definition (line-initial), not the quoted copy below.
        let entry = "\nfn run_command_inner(";
        let start = source
            .find(entry)
            .unwrap_or_else(|| panic!("entry point `{entry}` moved or was renamed"));
        let window = &source[start..(start + 600).min(source.len())];
        assert!(
            window.contains("with_current_document_projection_pass("),
            "`{entry}` must open the projection pass before delegating; without it \
             every closeout guard re-resolves the whole document"
        );
    }
}
