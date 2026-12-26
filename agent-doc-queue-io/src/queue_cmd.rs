//! # Module: queue_cmd
//!
//! CLI subcommands for managing the `agent:queue` component.
//!
//! - `agent-doc queue sync <FILE>` — declaratively reconcile queue lifecycle,
//!   captured answered free-text residue, and configured backlog mirrors.
//! - `agent-doc queue consume <FILE> [--count N]` — explicitly strike the
//!   leading N free-text queue head(s) the agent has already answered.
//! - `agent-doc queue consume <FILE> --id <id>` — escape hatch (#orphanqhead)
//!   that strikes an orphaned id-backed head whose backing backlog item was
//!   already reaped (or is gone), so it stops re-firing the auto-loop.
//! - `agent-doc queue consume <FILE> --ack-id <id> [--ack-owner <OWNER#GENERATION>]`
//!   — explicit acknowledgement (#freshqueueauth) for one top-level bare
//!   id-backed correction head, or report-proven closeout of runnable work,
//!   while leaving the tracked item unresolved. Supplying the flag is never
//!   acknowledgement provenance. `--ack-owner` fences the strike to one visible
//!   reported attempt when several reported rows share the id (#ackidattemptfence).
//! - `agent-doc queue consume <FILE> --ack-text <text>` — exact acknowledgement
//!   for a completed free-text head, including a unique active nested lineage.
//! - `queue claim` is an admission transaction: the harness receives spawn
//!   permission only after the durable claim and visible `Claimed` projection
//!   agree. Projection refusal compensates the exact unstarted generation.
//!   Admission/start/release project only that work identity across its queue
//!   displays; global lifecycle/Active reconciliation belongs to explicit sync.

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use crate::one_shot_sync::OneShotQueueSyncResult;
use agent_doc_element_backlog::backlog;
use agent_doc_queue::document_queue::QueueEntry;
use agent_doc_queue::queue_heads::active_queue_head_text;
use agent_doc_queue::queue_heads::{ActiveQueueHeadKind, classify_active_queue_head};
use agent_doc_queue::queue_sync_payload::{
    QUEUE_SYNC_GUIDANCE, QueueSyncPayload, QueueSyncRecoveryResponse,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct ConsumeOptions {
    pub force_disk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueCommandConsumeOutcome {
    pub consumed_text: String,
    pub consumed_count: usize,
    pub remaining: usize,
    pub drained: bool,
}

fn queue_sync_reconciliation_payload(
    file: &Path,
    content: &str,
    previous_content: Option<&str>,
) -> Result<QueueSyncPayload> {
    crate::sync_payload::build_project_queue_sync_payload(file, content, previous_content)
}

/// Document-generic declarative sync inventory. Project scanners can call this
/// same engine with the authoritative document cut they discovered.
#[derive(Debug, Clone, Serialize)]
pub struct QueueSyncReconciliationPlan {
    pub document_path: String,
    pub editor_authority: &'static str,
    pub retained_projection_pending: bool,
    pub payload: QueueSyncPayload,
    pub recovery_responses: Vec<QueueSyncRecoveryResponse>,
}

pub fn build_queue_sync_reconciliation_plan(
    file: &Path,
    content: &str,
    previous_content: Option<&str>,
) -> Result<QueueSyncReconciliationPlan> {
    let payload = queue_sync_reconciliation_payload(file, content, previous_content)?;
    let retained_projection_pending = agent_doc_cycle_state_io::load_document_projection(file)?
        .is_some_and(|projection| {
            projection.document.pending_write.is_some()
                || !projection.document.pending_write_journal.is_empty()
        });
    let recovery_responses = payload.recovery_responses();
    Ok(QueueSyncReconciliationPlan {
        document_path: file.display().to_string(),
        editor_authority: "current_editor_or_disk_authority_cut",
        retained_projection_pending,
        payload,
        recovery_responses,
    })
}

fn print_queue_sync_plan(plan: &QueueSyncReconciliationPlan) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(plan)?);
    for recovery in &plan.recovery_responses {
        println!("\n{}", recovery.render_markdown());
    }
    if !plan.payload.is_empty() {
        println!("{QUEUE_SYNC_GUIDANCE}");
    }
    Ok(())
}

pub trait QueueCommandEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String>;

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()>;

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

    fn consume_free_text_queue_prompts_force_disk(
        &self,
        file: &Path,
        count: usize,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<QueueCommandConsumeOutcome>>;
    fn consume_free_text_queue_prompts_with_outcome(
        &self,
        file: &Path,
        count: usize,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<QueueCommandConsumeOutcome>>;
    fn strike_orphan_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<bool>;
    fn acknowledge_open_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<bool>;
    fn acknowledge_open_id_backed_queue_head_for_attempt(
        &self,
        file: &Path,
        id: &str,
        attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<bool> {
        if attempt.is_some() {
            anyhow::bail!("this queue command effect does not support --ack-id --ack-owner");
        }
        self.acknowledge_open_id_backed_queue_head(file, id, apply_guard)
    }
    fn acknowledge_paused_free_text_queue_head(
        &self,
        file: &Path,
        expected_head: &str,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<QueueCommandConsumeOutcome>>;
    fn acknowledge_paused_free_text_queue_head_with_selector(
        &self,
        file: &Path,
        expected_head: &str,
        selector: Option<&crate::queue_consume::AckTextSelector>,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<QueueCommandConsumeOutcome>> {
        if selector.is_some() {
            anyhow::bail!("this queue command effect does not support --ack-text selectors");
        }
        self.acknowledge_paused_free_text_queue_head(file, expected_head, apply_guard)
    }
    /// [`Self::acknowledge_paused_free_text_queue_head_with_selector`] with
    /// the struck row's response policy (`#ackresponse`). An effect that
    /// cannot attach a response refuses `--summary` and strikes as before.
    fn acknowledge_paused_free_text_queue_head_with_response(
        &self,
        file: &Path,
        expected_head: &str,
        selector: Option<&crate::queue_consume::AckTextSelector>,
        response: crate::queue_consume::AckTextResponse<'_>,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<QueueCommandConsumeOutcome>> {
        if matches!(response, crate::queue_consume::AckTextResponse::Summary(_)) {
            anyhow::bail!("this queue command effect does not support --ack-text --summary");
        }
        if matches!(
            response,
            crate::queue_consume::AckTextResponse::Failed { .. }
        ) {
            anyhow::bail!("this queue command effect does not support queue fail");
        }
        self.acknowledge_paused_free_text_queue_head_with_selector(
            file,
            expected_head,
            selector,
            apply_guard,
        )
    }
    fn prune_noise_queue_heads(
        &self,
        file: &Path,
        apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<usize>;
    fn converge_captured_answered_free_text_projection(
        &self,
        _file: &Path,
        _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
    ) -> Result<usize> {
        Ok(0)
    }

    /// See [`QueueRuntimeProjectionEffects::settle_before_projection_retry`].
    fn settle_before_projection_retry(&self, _file: &Path) {}
}

/// The narrow effect boundary for re-projecting derived queue runtime state.
///
/// Tracked-work mutations need this without also gaining authority to consume,
/// acknowledge, or prune queue heads. Keeping the projection effect separate
/// lets closeout repaint blockers from the newly authoritative document cut
/// while the queue command surface retains its stronger capabilities.
pub trait QueueRuntimeProjectionEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String>;

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()>;

    fn converge_document_or_disk_for_generation(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
        _generation: u64,
    ) -> Result<bool> {
        self.converge_document_or_disk(file, target_content, source_content, reason)?;
        Ok(true)
    }

    /// Let an in-flight CRDT delivery settle before a projection retries a
    /// `retry_crdt_merge` CAS refusal (`#claimprojectionretry`). The default is
    /// actorless: the retry's fresh authority read is the only observation.
    fn settle_before_projection_retry(&self, _file: &Path) {}
}

impl<T: QueueCommandEffects + ?Sized> QueueRuntimeProjectionEffects for T {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String> {
        QueueCommandEffects::current_document_content(self, file, source)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()> {
        QueueCommandEffects::converge_document_or_disk(
            self,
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
        QueueCommandEffects::converge_document_or_disk_for_generation(
            self,
            file,
            target_content,
            source_content,
            reason,
            generation,
        )
    }

    fn settle_before_projection_retry(&self, file: &Path) {
        QueueCommandEffects::settle_before_projection_retry(self, file)
    }
}

/// Pure document successor derived from the durable claim-state ledger.
/// Callers that also publish another binary-owned document effect can compose
/// that effect onto `target_content` and land one CAS successor instead of
/// racing two retained editor writes.
#[derive(Debug, Clone)]
pub struct ClaimRuntimeProjection {
    pub target_content: String,
    pub persisted_heads: Vec<String>,
    pub changed: bool,
    lifecycle: Option<agent_doc_work_projection::active_lifecycle::ActiveLifecycle>,
    existing_summary_components_only: bool,
}

const CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS: usize = 8;

static QUEUE_INVARIANT_LOG_DEDUPE: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn log_queue_invariant_once(
    file: &Path,
    claim: &agent_doc_queue::queue_claim::QueueClaim,
    diagnosis: agent_doc_queue::queue_claim::QueueLifecycleDiagnosis,
) {
    let signature = format!(
        "{}:{:?}:{}:{:?}",
        agent_doc_hash::document_id_for_path(file),
        claim.identity,
        claim.generation,
        diagnosis.invariant,
    );
    if !QUEUE_INVARIANT_LOG_DEDUPE.lock().insert(signature.clone()) {
        return;
    }
    let key = format!("qinv{}", agent_doc_hash::short_content_hash(&signature));
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{} key={} invariant={:?} owner={} generation={} expected={} observed={} worker_liveness={:?} correction={:?}",
            agent_doc_turn::op_log::OpsLogEvent::QueueLifecycleInvariant,
            key,
            diagnosis.invariant,
            claim.owner,
            claim.generation,
            diagnosis.expected.prefix(),
            diagnosis
                .observed
                .map(|marker| marker.prefix())
                .unwrap_or("bare"),
            diagnosis.worker_liveness,
            diagnosis.correction,
        ),
    );
}

/// Which queues a claim runtime projection rewrites (`#queuemirrormarkers`).
#[derive(Debug, Clone, Copy)]
pub enum ClaimProjectionScope<'a> {
    /// Every queue in the document. In-session `🚧` selection comes from the
    /// persisted preflight cycle state. This is the claim command path.
    Document,
    /// Every queue except `projected_queue_id`, which the caller (preflight
    /// maintenance) already projected with pass-local evidence.
    /// `selected_heads` are that pass's in-session selected head texts, so a
    /// sibling copy of a selected head shows the same `🚧` instead of
    /// flip-flopping against the caller's own projection.
    SiblingsOf {
        projected_queue_id: &'a str,
        selected_heads: &'a [String],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeProjectionRows {
    All,
    /// Background self-heal (`#inboxdup`). Same document repair as [`Self::All`],
    /// except a new cosmetic `📥` is introduced only when the row is
    /// structurally complete. A short pause mid-sentence must not rewrite the
    /// line: the glyph stays in the prose and the next paint prefixes a second
    /// one. Rows that already carry a lifecycle marker, and rows with durable
    /// evidence, still repaint.
    BackgroundComplete,
    /// A claim-ledger transition must not take ownership of a newly typed,
    /// unrelated bare row merely to add the cosmetic pending marker. The
    /// transition still repaints rows with durable/runtime evidence and stale
    /// lifecycle markers, without admitting a seen prompt.
    LifecycleEvidence,
    BlockedOrPreviouslyBlocked,
    /// Report and response cell share a component-body-only successor.
    Report,
}

/// Document sync and background self-heal both own every queue row's repair
/// (completion evidence, terminal todos). They differ only in whether a bare
/// row may gain a new cosmetic `📥`.
fn runtime_projection_repairs_every_row(rows: RuntimeProjectionRows) -> bool {
    matches!(
        rows,
        RuntimeProjectionRows::All | RuntimeProjectionRows::BackgroundComplete
    )
}

/// `#inboxdup`: a background repair may prefix `📥` onto a bare row only when
/// that row's head is structurally finished. An inconclusive or unfinished
/// head is still being typed; explicit sync ([`RuntimeProjectionRows::All`])
/// and a later preflight paint the settled row.
fn background_cosmetic_pending_admitted(rows: RuntimeProjectionRows, text: &str) -> bool {
    if rows != RuntimeProjectionRows::BackgroundComplete {
        return true;
    }
    let head = text.lines().next().unwrap_or(text);
    agent_doc_debounce::edit_settle::completion_signal(head)
        == agent_doc_debounce::edit_settle::CompletionSignal::Complete
}

pub fn derive_claim_runtime_projection(
    file: &Path,
    current: &str,
    cleared_item: Option<&str>,
) -> Result<ClaimRuntimeProjection> {
    derive_claim_runtime_projection_scoped(
        file,
        current,
        cleared_item,
        ClaimProjectionScope::Document,
    )
}

/// Reconcile durable queue lifecycle evidence without admitting new prompts.
/// The read-only audit and its repair preview use the same projection as the
/// repair effect, leaving prepare to advance a healthy seen row.
pub fn derive_claim_lifecycle_projection(
    file: &Path,
    current: &str,
) -> Result<ClaimRuntimeProjection> {
    derive_runtime_projection_scoped(
        file,
        current,
        None,
        ClaimProjectionScope::Document,
        RuntimeProjectionRows::LifecycleEvidence,
        None,
    )
}

/// Derive the visible lifecycle projection of the durable claim, report, and
/// completion state for every queue row in `scope`.
///
/// Claims are keyed by work identity, not by queue id, so every queue that
/// displays an identity shows the same authoritative state
/// (`#queuemirrormarkers`). Only the scheduler-selected queue may reopen a
/// struck row on durable live evidence; a sibling's struck row is its own
/// terminal or pass-owned evidence and is never resurrected by another
/// queue's claim.
pub fn derive_claim_runtime_projection_scoped(
    file: &Path,
    current: &str,
    cleared_item: Option<&str>,
    scope: ClaimProjectionScope<'_>,
) -> Result<ClaimRuntimeProjection> {
    derive_runtime_projection_scoped(
        file,
        current,
        cleared_item,
        scope,
        RuntimeProjectionRows::All,
        None,
    )
}

/// Compose the report's queue markers and existing summary components with
/// the retained response-cell write. A legacy document without an Active
/// component gets its scaffold from ordinary document projection.
pub fn derive_reported_claim_runtime_projection(
    file: &Path,
    current: &str,
) -> Result<ClaimRuntimeProjection> {
    derive_runtime_projection_scoped(
        file,
        current,
        None,
        ClaimProjectionScope::Document,
        RuntimeProjectionRows::Report,
        None,
    )
}

/// Whether any row of one queue's `entries` is the work `identity` names,
/// under the same identity rule the runtime target builder keys rows by.
fn queue_holds_identity(
    entries: &[QueueEntry],
    identity: &agent_doc_element_queue::QueueItemIdentity,
) -> bool {
    entries
        .iter()
        .enumerate()
        .any(|(index, entry)| match entry {
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                agent_doc_queue::queue_claim::claim_identity_at(entries, index)
                    .unwrap_or_else(|| agent_doc_queue::queue_claim::claim_identity(&prompt.text))
                    == *identity
            }
            _ => false,
        })
}

fn reconcile_runtime_summaries(
    content: String,
    lifecycle: &agent_doc_work_projection::active_lifecycle::ActiveLifecycle,
    existing_summary_components_only: bool,
) -> Result<String> {
    let Some(summaries) =
        agent_doc_work_projection::reconcile_queue_lifecycle_summaries(&content, lifecycle)?
    else {
        return Ok(content);
    };
    if !existing_summary_components_only
        || agent_doc_element::component_scope::changed_component_scope(&content, &summaries)
            .is_some()
    {
        return Ok(summaries);
    }
    let count = agent_doc_work_projection::reported_queue_count(&content, lifecycle)?;
    Ok(
        agent_doc_document::status_projection::reconcile_reported_queue_status_content(
            &content, count,
        )?
        .unwrap_or(content),
    )
}

fn derive_runtime_projection_scoped(
    file: &Path,
    current: &str,
    cleared_item: Option<&str>,
    scope: ClaimProjectionScope<'_>,
    rows: RuntimeProjectionRows,
    only_identity: Option<&agent_doc_element_queue::QueueItemIdentity>,
) -> Result<ClaimRuntimeProjection> {
    let input_current = current;
    let mut claim_ledger = crate::queue_claim::load_ledger(file);
    let repair_claims = claim_ledger
        .as_ref()
        .map(|ledger| {
            ledger
                .claims
                .iter()
                .filter(|claim| {
                    !ledger.cancellations.iter().any(|cancelled| {
                        cancelled.cancels_attempt(&claim.identity, claim.generation)
                    })
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let repaired_current =
        agent_doc_queue::queue_mirror_projection::restore_missing_nested_claim_rows_across_queues(
            current,
            &repair_claims,
        )?;
    let current = repaired_current.as_deref().unwrap_or(current);
    // `#pipeprompt`: an edit cannot drop a claimed block's ` |` / ` >`.
    let restored_edges = agent_doc_queue::queue_mirror_projection::restore_claimed_edge_markers(
        current,
        &repair_claims,
    )?;
    let current = restored_edges.as_deref().unwrap_or(current);
    let staged = agent_doc_queue::queue_mirror_projection::project_statement_stages(
        current,
        &repair_claims,
    )?;
    let current = staged.as_deref().unwrap_or(current);
    if let Ok(ledger) = &mut claim_ledger
        && !ledger.claims.is_empty()
        && let Some(view) = agent_doc_queue::queue_claim::ClaimQueueView::from_content(current)
    {
        ledger.follow_edits_in_view(crate::queue_claim::claim_clock_now_secs(), &view);
    }
    let receipt_ledger = crate::claim_release_receipt::load(file);
    let state_degraded = claim_ledger.is_err() || receipt_ledger.is_err();
    if let Err(err) = &claim_ledger {
        eprintln!(
            "[queue] lifecycle projection degraded: cannot read claims for {}: {err:#}",
            file.display()
        );
    }
    if let Err(err) = &receipt_ledger {
        eprintln!(
            "[queue] lifecycle projection degraded: cannot read report outbox for {}: {err:#}",
            file.display()
        );
    }
    let now = crate::queue_claim::claim_clock_now_secs();
    let lifecycle = claim_ledger
        .as_ref()
        .ok()
        .zip(receipt_ledger.as_ref().ok())
        .map(|(claims, receipts)| {
            crate::active_lifecycle::from_ledgers(file, claims, receipts, now)
        });
    let claim_ledger = claim_ledger.unwrap_or_default();
    let cancellations = &claim_ledger.cancellations;
    let claim_states = claim_ledger
        .claims
        .iter()
        .map(|claim| (&claim.identity, claim))
        .collect::<std::collections::HashMap<_, _>>();
    let completion_evidence = agent_doc_document::subagent_completion::completion_evidence(current)
        .into_iter()
        .filter(|evidence| {
            !cancellations
                .iter()
                .any(|cancelled| cancelled.cancels_completion_key(&evidence.key))
        })
        .map(|evidence| evidence.item)
        .collect::<Vec<_>>();
    let cleared_identity = cleared_item.map(agent_doc_queue::queue_claim::claim_identity);
    // `#queueblocked`: a row whose tracked item waits on open blockers paints
    // `⛔ ⟦blocked by ...⟧`, outranking a stale `⏭️`/`⏳` it may still carry.
    // `#gatedheadpending`: an archived (closed) blocker never reads as an
    // external one.
    let blockers =
        agent_doc_element_backlog_io::done_archive::queue_blockers_for_document(file, current);
    let review_blockers = agent_doc_queue::prompt_pressure::review_blocked_prompts(current);
    // `#stageagentharness`: a row whose stage harness is refused rests
    // `⛔ ⟦agent=<name> unavailable⟧`; it returns to `📥` once it clears.
    let stage_agent_holds = crate::subagent_dispatch::stage_agent_holds_for_content(file, current);
    let (skip_queue_id, selected) = match scope {
        ClaimProjectionScope::Document => (
            None,
            agent_doc_cycle_state_io::load(file)
                .ok()
                .flatten()
                // `#orphanrunningmarker`: a selection backs the bare `🚧` only
                // while its cycle is open. A committed cycle whose turn left
                // the head open (a `**Deferred:**` answer) has no worker on
                // it, and no claim backs the glyph, so the row repaints.
                .filter(|state| {
                    state.is_open()
                        && state.queue_selection_authority
                            == agent_doc_cycle_state_io::QueueSelectionAuthority::Preflight
                        && !state.queue_selection_preempted
                })
                .map(|state| {
                    agent_doc_queue::queue_claim::ClaimedQueueItems::none()
                        .with_heads(&state.selected_free_text_queue_heads)
                })
                .unwrap_or_else(agent_doc_queue::queue_claim::ClaimedQueueItems::none),
        ),
        ClaimProjectionScope::SiblingsOf {
            projected_queue_id,
            selected_heads,
        } => (
            Some(projected_queue_id),
            agent_doc_queue::queue_claim::ClaimedQueueItems::none().with_heads(selected_heads),
        ),
    };

    // Build one target per queue occurrence. This retains marker cardinality
    // for duplicate heads while avoiding a union that could mark an unrelated
    // duplicate twice.
    let mut persisted_heads = Vec::new();
    let targets_for = |block: agent_doc_queue::queue_mirror_projection::QueueProjectionBlock<
        '_,
    >| {
        // `#orderedsteps`: a numbered step after an open earlier step rests
        // `⛔ ⟦blocked by step-N⟧` until that step is struck.
        let step_waits = agent_doc_queue::document_queue::ordered_step_waits(block.entries);
        // `#strikeisterminal`, per queue: a struck row whose identity is also live in this
        // queue is an earlier attempt's record, never the claim's row.
        let targets = block
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                    if prompt.text.contains(
                        agent_doc_queue::queue_consume::WAITING_ON_YOU_ROOT_MARKER,
                    ) || agent_doc_queue::waiting_packet::is_agent_doc_reply_entry(
                        block.entries,
                        index,
                    ) {
                        return None;
                    }
                    // `#waitingitemclaimmarker`: a waiting-item head is never
                    // painted pending, selected, or blocked (`#waitingpacketowner`),
                    // but a real attempt on it (claim, reported receipt,
                    // completion evidence) still projects. Dropping the head
                    // here left a claimed answered item bare forever while
                    // `queue claims` expected `🟡`, so every dispatch was
                    // released and requeued (sdk-dev, 2026-11-04).
                    let waiting_item_head =
                        agent_doc_queue::waiting_packet::is_waiting_item_head(entry);
                    let struck = matches!(entry, QueueEntry::Completed(_));
                    // `#queuemirrormarkers`: a sibling queue's struck row is its
                    // own terminal (or `agent:loop` pass-owned) evidence.
                    // Another queue's live claim never reopens it.
                    if struck && !block.scheduler_selected {
                        return None;
                    }
                    let identity = agent_doc_queue::queue_claim::claim_identity_at(block.entries, index)
                        .unwrap_or_else(|| {
                            agent_doc_queue::queue_claim::claim_identity(&prompt.text)
                        });
                    let observed =
                        agent_doc_document::queue_projection::lifecycle_marker(&prompt.text);
                    // `#blockedlabelflip`: every writer derives the row's `⛔`
                    // and its label from this one observation.
                    let hold = agent_doc_queue::row_hold::RowHold::observe(
                        &prompt.text,
                        &identity,
                        &blockers,
                        &review_blockers,
                        step_waits[index].as_ref(),
                        stage_agent_holds.citation_for_identity(&identity),
                    );
                    if only_identity.is_some_and(|target| target != &identity) {
                        // The document projector owns every visible lifecycle prefix it
                        // encounters. Preserve unrelated projections explicitly so a
                        // target-scoped admission neither normalizes them away nor asks
                        // their historical durable state to converge first.
                        let marker = observed?;
                        return Some(agent_doc_queue::document_queue::QueueRowProjection {
                            identity: agent_doc_queue::document_queue::lineage_claim_text(
                                block.entries,
                                index,
                            ),
                            text: agent_doc_document::queue_projection::strip_in_progress_marker(
                                &prompt.text,
                            ),
                            blockers: hold.citations_for_kept_row(marker, &prompt.text),
                            marker,
                            owner: agent_doc_document::queue_projection::owner_projection(
                                &prompt.text,
                            ),
                        });
                    }
                    // `#reportowedmarker`: diagnose against the owner verdict
                    // the lifecycle painter uses, so the expected marker is
                    // the one this pass paints and the drift converges.
                    if let Some(claim) = claim_states.get(&identity)
                        && let Some(diagnosis) =
                            agent_doc_queue::queue_claim::diagnose_lifecycle_for_owner(
                                claim,
                                observed,
                                now,
                                agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
                                |claim| crate::queue_claim::claim_owner_liveness(file, claim),
                            )
                    {
                        log_queue_invariant_once(file, claim, diagnosis);
                    }
                    // `#terminalitemstability`: runtime evidence never reopens
                    // a struck row. The operator removes the strike to reopen it.
                    if struck {
                        return None;
                    }
                    // `#blockerreportterminal`: an open review holds the row,
                    // so a requeued attempt waiting on a replacement owes
                    // nothing until the review is resolved.
                    let attempt = lifecycle.as_ref().and_then(|lifecycle| {
                        (cleared_identity.as_ref() != Some(&identity))
                            .then(|| lifecycle.attempts.get(&identity))
                            .flatten()
                    }).filter(|attempt| {
                        !(hold.review_held()
                            && attempt.marker
                                == agent_doc_document::queue_projection::QueueLifecycleMarker::Pending)
                    });
                    let has_completion_evidence = completion_evidence.iter().any(|item| {
                        agent_doc_queue::queue_claim::completion_evidence_matches_row(
                            item,
                            &prompt.text,
                        )
                    });
                    if waiting_item_head
                        && attempt.is_none()
                        && !has_completion_evidence
                    {
                        return None;
                    }
                    let is_selected = selected.claims_at(block.entries, index);
                    let lineage = agent_doc_queue::document_queue::lineage_claim_text(
                        block.entries, index,
                    );
                    let externally_blocked = hold.externally_blocked();
                    let is_blocked = hold.is_blocked();
                    if rows == RuntimeProjectionRows::LifecycleEvidence
                        && observed.is_none()
                        && !state_degraded
                        && attempt.is_none()
                        && !has_completion_evidence
                        && !is_selected
                        && !is_blocked
                    {
                        return None;
                    }
                    let marker = if state_degraded {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Unknown
                    } else if externally_blocked {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                    } else if let Some(attempt) = attempt {
                        attempt.marker
                    } else if has_completion_evidence {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Reconciling
                    } else if is_selected {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Running
                    } else if is_blocked {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                    } else if matches!(
                        observed,
                        Some(
                            agent_doc_document::queue_projection::QueueLifecycleMarker::Skipped
                                | agent_doc_document::queue_projection::QueueLifecycleMarker::AwaitingOperator
                        )
                    ) {
                        observed.expect("matched Some lifecycle marker")
                    } else if rows == RuntimeProjectionRows::LifecycleEvidence
                        && observed == Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Seen)
                    {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                    } else if rows == RuntimeProjectionRows::BackgroundComplete
                        && matches!(
                            observed,
                            None | Some(
                                agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                            )
                        )
                        && background_cosmetic_pending_admitted(rows, &prompt.text)
                    {
                        // `#promptseen`: a finished prompt the background pass
                        // has seen, before prepare emits it. The prefix is `👀`.
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                    } else if observed.is_none()
                        && !background_cosmetic_pending_admitted(rows, &prompt.text)
                    {
                        // `#inboxdup`: leave the bare, still-typing row unmarked.
                        return None;
                    } else {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                    };
                    if rows == RuntimeProjectionRows::BlockedOrPreviouslyBlocked
                        && observed
                            != Some(
                                agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked,
                            )
                        && marker
                            != agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                    {
                        return None;
                    }
                    let visible_attempt = attempt.filter(|attempt| {
                        !externally_blocked
                            && attempt.marker != agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                    });
                    let owner = visible_attempt
                        .map(|attempt| agent_doc_document::queue_projection::QueueOwnerProjection {
                            owner: attempt.owner.clone(),
                            generation: attempt.generation,
                        });
                    Some(agent_doc_queue::document_queue::QueueRowProjection {
                        identity: lineage,
                        text: agent_doc_element_queue::render_queue_report_state_annotation(
                            &agent_doc_document::queue_projection::strip_in_progress_marker(
                                &prompt.text,
                            ),
                            visible_attempt.and_then(|attempt| attempt.publication_state),
                        ),
                        blockers: hold.citations_for(marker),
                        marker,
                        owner,
                    })
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        persisted_heads.extend(
            targets
                .iter()
                .filter(|target| {
                    !matches!(
                        target.marker,
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                            | agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                            | agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                            | agent_doc_document::queue_projection::QueueLifecycleMarker::Unknown
                    )
                })
                .map(|target| {
                    agent_doc_document::queue_projection::strip_priority_markers(&target.text)
                }),
        );
        targets
    };
    // `#multieditlineage`: the lineage guard is per queue. Only the queue that
    // holds this transition's own row (the identity being claimed or cleared)
    // fails the call closed. Another queue whose repaint the guard refuses is
    // left byte-identical and named in the ops log, so one broken sibling
    // never blocks a claim, report, or sync of unrelated work.
    let subject_identity = only_identity.cloned().or_else(|| cleared_identity.clone());
    let required = |block: agent_doc_queue::queue_mirror_projection::QueueProjectionBlock<'_>| {
        subject_identity
            .as_ref()
            .is_some_and(|subject| queue_holds_identity(block.entries, subject))
    };
    let across =
        agent_doc_queue::queue_mirror_projection::project_runtime_projections_across_queues(
            current,
            skip_queue_id,
            required,
            targets_for,
        )?;
    for refused in &across.refused {
        eprintln!(
            "[queue] runtime projection skipped queue {:?}: {}",
            refused.queue_id, refused.error
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_runtime_projection_queue_refused queue={:?} error={} (#multieditlineage)",
                refused.queue_id, refused.error
            ),
        );
    }
    let target_content = across.content.unwrap_or_else(|| current.to_string());
    // Companion summaries and the queue marker overlay land as a single CAS
    // successor from one durable read. Preflight owns these summaries when
    // it is only asking us to repaint its sibling queues.
    let existing_summary_components_only = rows == RuntimeProjectionRows::Report;
    let target_content = match (&lifecycle, scope) {
        (Some(lifecycle), ClaimProjectionScope::Document) => reconcile_runtime_summaries(
            target_content,
            lifecycle,
            existing_summary_components_only,
        )?,
        _ => target_content,
    };
    Ok(ClaimRuntimeProjection {
        changed: target_content != input_current,
        target_content,
        persisted_heads,
        lifecycle,
        existing_summary_components_only,
    })
}

/// Record the non-document projections paired with a successfully accepted
/// claim-marker document successor.
pub fn record_claim_runtime_projection(
    file: &Path,
    projection: &ClaimRuntimeProjection,
    cleared_item: Option<&str>,
) -> Result<()> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    record_claim_runtime_projection_under_apply_guard(file, projection, cleared_item, &apply_guard)
}

#[doc(hidden)]
pub fn record_claim_runtime_projection_under_apply_guard(
    file: &Path,
    projection: &ClaimRuntimeProjection,
    cleared_item: Option<&str>,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    record_claim_runtime_projection_scoped(file, projection, cleared_item, None, apply_guard)
}

fn record_claim_runtime_projection_scoped(
    file: &Path,
    projection: &ClaimRuntimeProjection,
    cleared_item: Option<&str>,
    only_identity: Option<&agent_doc_element_queue::QueueItemIdentity>,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    apply_guard.ensure_protects(file)?;
    if projection.changed {
        // Keep the recovery baseline aligned with this binary-owned cosmetic
        // mutation. Otherwise a later exchange update can make the unrelated
        // queue diff block the document-only auto-commit boundary.
        if let Ok(Some(snapshot)) = agent_doc_snapshot_io::load_document_baseline(file) {
            let queue_synced =
                agent_doc_document::queue_projection::sync_in_progress_marker_regions(
                    &snapshot,
                    &projection.target_content,
                );
            let synced = match &projection.lifecycle {
                Some(lifecycle) => reconcile_runtime_summaries(
                    queue_synced,
                    lifecycle,
                    projection.existing_summary_components_only,
                )?,
                None => queue_synced,
            };
            if synced != snapshot
                && let Err(err) = agent_doc_snapshot_io::checkpoint_document_baseline(
                    file,
                    &synced,
                    agent_doc_ops_log_io::log_op,
                )
            {
                eprintln!("[queue] claim marker snapshot sync warning: {err:#}");
            }
        }
    }
    let projected_heads = if let Some(identity) = only_identity {
        let mut heads = agent_doc_cycle_state_io::load(file)?
            .map(|state| state.projected_in_progress_queue_heads)
            .unwrap_or_default();
        heads.retain(|head| agent_doc_queue::queue_claim::claim_identity(head) != *identity);
        heads.extend(projection.persisted_heads.iter().cloned());
        heads
    } else {
        projection.persisted_heads.clone()
    };
    agent_doc_cycle_state_io::set_projected_in_progress_queue_heads(file, &projected_heads)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_runtime_projection markers={} cleared={} (#claimmarker)",
            projection.persisted_heads.len(),
            cleared_item.is_some()
        ),
    );
    Ok(())
}

/// Reconcile the visible typed queue projection immediately after a claim
/// lifecycle mutation (`#claimmarker`).
///
/// Claims live in `state.db`, but the queue marker is operator-facing runtime
/// state. Waiting for the next preflight left every just-dispatched worker
/// invisible for the duration of its run. This command-path projection reads
/// the editor/CRDT authority, updates each queue that displays the identity
/// (`#queuemirrormarkers`) together with status and Active, and converges that
/// exact authoritative cut. Existing non-claim `🚧` markers are
/// preserved; `cleared_item` identifies an abandoned/requeued claim whose
/// marker must be removed. A reported release keeps its durable receipt visible
/// as `☑️`, so callers must not clear it.
pub fn project_claim_runtime_state_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    cleared_item: Option<&str>,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    project_claim_runtime_state_under_apply_guard(effects, file, cleared_item, &apply_guard)
}

/// Repaint queue rows whose visible marker disagrees with durable lifecycle
/// state (`#markdrift`).
///
/// A reported attempt paints `☑️`. A `Running` attempt whose worker is not
/// running paints `⚠️` and stays `Running`, so the head is not redispatched.
/// A claimed projection whose owner/generation has already left the claim
/// ledger is repainted pending and becomes drainable again. This latter case
/// matters for Grok's passive lifecycle: steering can resume after an unstarted
/// attempt has been released, and the next plan must not trust the orphan
/// projection.
/// An abandoned attempt whose row an open prompt-blocker review holds is closed
/// first (`#blockerreportterminal`), so its stale owner tag repaints `⛔`.
/// Already-matching rows are left untouched. The write is the lifecycle-owner
/// generation converge: it CAS-rebases onto current authority and returns
/// without waiting for an editor native-save receipt and without forcing disk.
pub fn reconcile_drifted_claim_markers(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
) -> Result<bool> {
    let current = effects.current_document_content(file, "queue_claim_marker_drift")?;
    // `#blockerreportterminal`: an abandoned attempt an open review holds
    // owes no replacement. Close it before reading the reports, so its stale
    // `📥 [#subagent:…]` tag repaints `⛔` below.
    // A failure here only leaves the orphan for the next reconcile.
    match crate::queue_claim::close_review_blocked_orphan_attempts(file, &current) {
        Ok(closed) if !closed.is_empty() => {
            return project_claim_runtime_state_with_effects(effects, file, None);
        }
        Ok(_) => {}
        Err(err) => eprintln!(
            "[queue] could not close review-held orphan attempts in {}: {err:#} (#blockerreportterminal)",
            file.display()
        ),
    }
    let reports = crate::queue_claim::claim_reports_for_content(file, &current)?;
    let orphaned_claim = has_orphaned_claimed_projection(file, &current)?;
    if reports
        .iter()
        .all(|report| report.visible_projection_state == "synchronized")
        && !orphaned_claim
        && crate::active_lifecycle::reconcile_summaries(file, &current)?.is_none()
    {
        return Ok(false);
    }
    project_claim_runtime_state_with_effects(effects, file, None)
}

fn has_orphaned_claimed_projection(file: &Path, current: &str) -> Result<bool> {
    let ledger = crate::queue_claim::load_ledger(file)?;
    let components = agent_doc_element::element::parse(current)?;
    for component in components
        .iter()
        .filter(|component| component.name == "queue")
    {
        let entries = agent_doc_queue::document_queue::parse(component.content(current))?;
        for (index, entry) in entries.iter().enumerate() {
            let QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                != Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Claimed)
            {
                continue;
            }
            let Some(owner) = agent_doc_document::queue_projection::owner_projection(&prompt.text)
            else {
                continue;
            };
            let Some(identity) = agent_doc_queue::queue_claim::claim_identity_at(&entries, index)
            else {
                continue;
            };
            let has_attempt = ledger.claims.iter().any(|claim| {
                claim.identity == identity
                    && claim.owner == owner.owner
                    && claim.generation == owner.generation
                    && !ledger.cancellations.iter().any(|cancellation| {
                        cancellation.cancels_attempt(&claim.identity, claim.generation)
                    })
            });
            if !has_attempt {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn project_claim_runtime_state_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    cleared_item: Option<&str>,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    let repair_generation = queue_repair_generation(file)?;
    project_runtime_state_with_effects(
        effects,
        file,
        cleared_item,
        RuntimeProjectionRows::LifecycleEvidence,
        None,
        CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS,
        repair_generation,
        apply_guard,
    )
}

/// Reconcile only the exact attempt identity (across every duplicate display)
/// after a claim/start/release transition. Unrelated queue-lifecycle drift
/// remains for declarative sync and cannot veto this transition. The managed
/// Active index is re-derived on the same boundary because it is a binary-owned
/// view of those queue lifecycles, not independent operator state.
pub fn project_claim_item_runtime_state_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    item: &str,
    cleared: bool,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    project_claim_item_runtime_state_under_apply_guard(effects, file, item, cleared, &apply_guard)
}

/// `#q-9f8f5f60c2c3`: [`project_claim_item_runtime_state_with_effects`] for each
/// of `items` under one apply guard the caller already holds (the controller's
/// lifecycle-projection worker). Returns how many items changed the document.
pub(crate) fn project_claim_items_runtime_state_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    items: &[String],
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    let mut changed = 0;
    for item in items {
        if project_claim_item_runtime_state_under_apply_guard(
            effects,
            file,
            item,
            false,
            apply_guard,
        )? {
            changed += 1;
        }
    }
    Ok(changed)
}

fn project_claim_item_runtime_state_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    item: &str,
    cleared: bool,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    let identity = agent_doc_queue::queue_claim::claim_identity(item);
    let repair_generation = queue_repair_generation(file)?;
    project_runtime_state_with_effects(
        effects,
        file,
        cleared.then_some(item),
        RuntimeProjectionRows::LifecycleEvidence,
        Some(&identity),
        CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS,
        repair_generation,
        apply_guard,
    )
}

/// Named blocker for a claim admission the projector cannot make visible.
pub const CLAIM_PROJECTION_UNREPRESENTABLE: &str = "claim_projection_unrepresentable";

/// A claim admission refused for a deterministic reason: retrying the same
/// claim against the same binary and row would fail the same way.
#[derive(Debug)]
pub struct ClaimAdmissionRefused {
    pub blocker: &'static str,
    pub detail: String,
}

impl std::fmt::Display for ClaimAdmissionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "claim admission refused (blocker: {}): {}",
            self.blocker, self.detail
        )
    }
}

impl std::error::Error for ClaimAdmissionRefused {}

/// Verify the admitted attempt through the SAME observer `queue claims` reads
/// (`#waitingitemclaimmarker`). The projector's own settle check derives its
/// targets with its own row filter; when that filter skipped a row, the
/// projector "settled" with nothing written and admission returned spawn
/// permission while `queue claims` reported `out_of_sync`. The coordinator
/// then released and requeued, and the next cycle claimed again.
fn verify_claim_admission_visible(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    claim: &agent_doc_queue::queue_claim::QueueClaim,
) -> Result<()> {
    let current = effects.current_document_content(file, "queue_claim_admission_verify")?;
    let observed = crate::queue_claim::visible_lifecycle_markers_for_content(&current)?;
    let visible = crate::queue_claim::visible_claim_projection_for_liveness(
        &observed,
        claim,
        crate::queue_claim::claim_owner_liveness(file, claim),
    );
    if visible.synchronized {
        return Ok(());
    }
    let detail = format!(
        "the claim projection settled but the visible row for {:?} shows {:?}, not the expected {}; no worker may be spawned. Subagent dispatch holds this item until the projection is fixed and an explicit `agent-doc queue claim {} --item {} --owner <owner>` succeeds",
        agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text),
        visible.observed_visible_markers,
        visible.expected_visible_marker,
        crate::queue_claim::shell_single_quote(&file.display().to_string()),
        crate::queue_claim::shell_single_quote(&agent_doc_queue::queue_claim::claim_item_handle(
            &claim.item_text
        )),
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_admission_refused blocker={CLAIM_PROJECTION_UNREPRESENTABLE} owner={} generation={} expected={} observed={:?} (#waitingitemclaimmarker)",
            claim.owner,
            claim.generation,
            visible.expected_visible_marker,
            visible.observed_visible_markers,
        ),
    );
    Err(ClaimAdmissionRefused {
        blocker: CLAIM_PROJECTION_UNREPRESENTABLE,
        detail,
    }
    .into())
}

/// Admit one dispatch claim only when its operator-visible `Claimed` projection
/// converges. The returned claim is the harness's permission to spawn. If the
/// projection fails, compensate the exact still-unstarted ledger transition
/// and make a best-effort projection repair so callers never receive a spawn
/// acknowledgement for an invisible reservation (`#claimbeforespawn`).
pub fn claim_with_runtime_projection(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
) -> Result<(
    agent_doc_queue::queue_claim::ClaimOutcome,
    agent_doc_queue::queue_claim::QueueClaim,
)> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    claim_with_runtime_projection_under_apply_guard(
        effects,
        file,
        item,
        owner,
        ttl_secs,
        None,
        &apply_guard,
    )
}

/// [`claim_with_runtime_projection`] for a worker on `worker_harness`
/// (`queue claim --harness`, `#claimworkerharness`).
pub fn claim_with_runtime_projection_for_harness(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    worker_harness: Option<&str>,
) -> Result<(
    agent_doc_queue::queue_claim::ClaimOutcome,
    agent_doc_queue::queue_claim::QueueClaim,
)> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    claim_with_runtime_projection_under_apply_guard(
        effects,
        file,
        item,
        owner,
        ttl_secs,
        worker_harness,
        &apply_guard,
    )
}

fn claim_with_runtime_projection_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    worker_harness: Option<&str>,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<(
    agent_doc_queue::queue_claim::ClaimOutcome,
    agent_doc_queue::queue_claim::QueueClaim,
)> {
    apply_guard.ensure_protects(file)?;
    let before = crate::queue_claim::load_ledger(file)?;
    let (outcome, claim) =
        crate::queue_claim::claim_for_worker_harness(file, item, owner, ttl_secs, worker_harness)?;
    let previous = before
        .claims
        .iter()
        .find(|previous| previous.identity == claim.identity);
    let dispatch_baseline = if claim.worker.is_none()
        && claim.state == agent_doc_queue::queue_claim::QueueClaimState::Claimed
        && claim.owner.starts_with("subagent:")
    {
        crate::address_effect::capture_before_worker(file, &claim)
    } else {
        Ok(())
    };
    let projection = dispatch_baseline.and_then(|()| {
        project_claim_item_runtime_state_under_apply_guard(
            effects,
            file,
            &claim.item_text,
            false,
            apply_guard,
        )
        .and_then(|_| verify_claim_admission_visible(effects, file, &claim))
    });
    if let Err(projection_error) = projection {
        let rollback = crate::queue_claim::rollback_unstarted_admission(file, &claim, previous);
        // `#waitingitemclaimmarker`: a deterministic blocker terminalizes this
        // exact generation so subagent dispatch stops re-offering the row; a
        // transient convergence failure stays retryable.
        let rollback = rollback.and_then(|()| {
            let Some(refused) = projection_error.downcast_ref::<ClaimAdmissionRefused>() else {
                return Ok(());
            };
            crate::queue_lineage::record_admission_refused(file, &claim, refused.blocker)
                .map(|_| ())
                .context("record the refused claim admission in queue lineage")
        });
        let repair = rollback.as_ref().ok().and_then(|_| {
            project_claim_item_runtime_state_under_apply_guard(
                effects,
                file,
                &claim.item_text,
                true,
                apply_guard,
            )
            .err()
        });
        return match (rollback, repair) {
            (Ok(()), None) => Err(projection_error).context(
                "queue claim admission was rolled back; no worker may be spawned",
            ),
            (Ok(()), Some(repair_error)) => Err(projection_error).context(format!(
                "queue claim admission was rolled back because its Claimed projection was not acknowledged; marker repair also failed: {repair_error:#}; no worker may be spawned"
            )),
            (Err(rollback_error), _) => Err(projection_error).context(format!(
                "queue claim projection failed and admission rollback was refused: {rollback_error:#}; inspect the exact generation before dispatching any worker"
            )),
        };
    }
    Ok((outcome, claim))
}

/// Reconcile the complete queue lifecycle projection for an explicit
/// declarative sync.
///
/// Unlike a single claim transition, document sync owns every queue row and
/// therefore paints pending rows as well as rows carrying durable attempt,
/// report, completion, or blocker evidence. It also reconciles completion
/// evidence into the durable ledger before deriving the projection.
pub fn project_all_queue_runtime_state_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    project_all_queue_runtime_state_under_apply_guard(effects, file, &apply_guard)
}

fn project_all_queue_runtime_state_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    let repair_generation = queue_repair_generation(file)?;
    project_runtime_state_with_effects(
        effects,
        file,
        None,
        RuntimeProjectionRows::All,
        None,
        CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS,
        repair_generation,
        apply_guard,
    )
}

/// One CAS attempt for a projection repair that paints every unmarked row.
///
/// Foreground claim admission may retry because its caller owns a concrete
/// lifecycle transition and waits for the corresponding marker. A one-shot
/// repair has no such right to contend with operator edits: a changed editor
/// revision supersedes its snapshot and schedules a later repair edge. One
/// attempt keeps operator typing authoritative and prevents eight full-document
/// retries from multiplying controller pressure. The idle watch calls
/// [`project_background_self_heal_runtime_state_once_for_generation_with_effects`]
/// instead, so a row still being typed does not gain a cosmetic `📥`.
pub fn project_all_queue_runtime_state_once_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
) -> Result<QueueRuntimeProjectionOnceOutcome> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    Ok(
        project_all_queue_runtime_state_once_run_under_apply_guard(effects, file, &apply_guard)?
            .outcome,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueRuntimeProjectionRun {
    pub outcome: QueueRuntimeProjectionOnceOutcome,
    pub generation: u64,
}

pub fn project_all_queue_runtime_state_once_run_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
) -> Result<QueueRuntimeProjectionRun> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    project_all_queue_runtime_state_once_run_under_apply_guard(effects, file, &apply_guard)
}

fn project_all_queue_runtime_state_once_run_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<QueueRuntimeProjectionRun> {
    let generation = queue_repair_generation(file)?;
    let outcome = project_all_queue_runtime_state_once_for_generation_under_apply_guard(
        effects,
        file,
        generation,
        apply_guard,
    )?;
    Ok(QueueRuntimeProjectionRun {
        outcome,
        generation,
    })
}

pub fn project_all_queue_runtime_state_once_for_generation_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    generation: u64,
) -> Result<QueueRuntimeProjectionOnceOutcome> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    project_all_queue_runtime_state_once_for_generation_under_apply_guard(
        effects,
        file,
        generation,
        &apply_guard,
    )
}

fn project_all_queue_runtime_state_once_for_generation_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    generation: u64,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<QueueRuntimeProjectionOnceOutcome> {
    project_queue_runtime_state_once_for_generation_with_effects(
        effects,
        file,
        generation,
        RuntimeProjectionRows::All,
        apply_guard,
    )
}

/// `#inboxdup`: the idle self-heal's one CAS. A new cosmetic `📥` is admitted
/// only on a structurally complete head, so a pause mid-sentence does not
/// rewrite the row. Rows that already carry a marker, and rows with durable
/// evidence, still repaint. Explicit sync and clean-slate stay on
/// [`project_all_queue_runtime_state_once_for_generation_with_effects`].
pub fn project_background_self_heal_runtime_state_once_for_generation_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    generation: u64,
) -> Result<QueueRuntimeProjectionOnceOutcome> {
    let slot = background_self_heal_slot(file);
    let file = file.to_path_buf();
    slot.run_or_join(|| {
        let apply_guard =
            crate::queue_edit_owner::QueueEditGuard::acquire_reconcile_while_holder_fresh(
                &file,
                crate::queue_edit_owner::ReconcileApply::Foreground,
            )
            .map_err(|error| format!("{error:#}"))?;
        project_queue_runtime_state_once_for_generation_with_effects(
            effects,
            &file,
            generation,
            RuntimeProjectionRows::BackgroundComplete,
            &apply_guard,
        )
        .map_err(|error| format!("{error:#}"))
    })
    .map_err(anyhow::Error::msg)
}

fn background_self_heal_slot(
    file: &Path,
) -> std::sync::Arc<
    agent_doc_controller_io::reconcile_tight_loop::ReconcileSlot<QueueRuntimeProjectionOnceOutcome>,
> {
    static SLOTS: std::sync::LazyLock<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                std::sync::Arc<
                    agent_doc_controller_io::reconcile_tight_loop::ReconcileSlot<
                        QueueRuntimeProjectionOnceOutcome,
                    >,
                >,
            >,
        >,
    > = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
    let mut slots = SLOTS.lock();
    std::sync::Arc::clone(
        slots
            .entry(file.to_path_buf())
            .or_insert_with(agent_doc_controller_io::reconcile_tight_loop::ReconcileSlot::new),
    )
}

fn project_queue_runtime_state_once_for_generation_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    generation: u64,
    rows: RuntimeProjectionRows,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<QueueRuntimeProjectionOnceOutcome> {
    match project_runtime_state_with_effects(
        effects,
        file,
        None,
        rows,
        None,
        1,
        generation,
        apply_guard,
    ) {
        Ok(changed) => Ok(QueueRuntimeProjectionOnceOutcome::Settled { changed }),
        Err(error)
            if error
                .downcast_ref::<QueueRuntimeProjectionSuperseded>()
                .is_some() =>
        {
            Ok(QueueRuntimeProjectionOnceOutcome::Superseded)
        }
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueRuntimeProjectionOnceOutcome {
    Settled { changed: bool },
    Superseded,
}

/// Result of an explicit document-local queue clean-slate repair.
///
/// Historical lineage, operator-delete tombstones, queue schedules, and every
/// document byte are outside the two cleared state families and remain intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QueueCleanSlateOutcome {
    pub cleared_claims: usize,
    pub cleared_release_receipts: usize,
    pub projection: QueueRuntimeProjectionOnceOutcome,
}

fn queue_projection_repair_state_identity(file: &Path) -> Result<(std::path::PathBuf, String)> {
    let project_root = agent_doc_fs::find_project_root(file).with_context(|| {
        format!(
            "queue projection repair request: project root not found for {}",
            file.display()
        )
    })?;
    let document_hash = agent_doc_hash::path_hash(file)
        .with_context(|| format!("canonicalize queue repair document: {}", file.display()))?;
    Ok((project_root, document_hash))
}

pub fn queue_repair_generation(file: &Path) -> Result<u64> {
    let (project_root, document_hash) = queue_projection_repair_state_identity(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&project_root)?;
    let record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        &conn,
        &document_hash,
        agent_doc_queue::queue_repair_generation::QUEUE_REPAIR_GENERATION_STATE_KIND,
    )?;
    Ok(record
        .as_ref()
        .map(|record| {
            serde_json::from_str::<agent_doc_queue::queue_repair_generation::QueueRepairGeneration>(
                &record.payload_json,
            )
            .context("parse queue repair generation")
        })
        .transpose()?
        .unwrap_or_default()
        .generation)
}

pub fn ensure_queue_projection_repair_request(
    file: &Path,
    generation: u64,
    reason: &str,
) -> Result<agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest> {
    ensure_queue_projection_repair_request_with_wake(file, generation, reason, true, |file| {
        agent_doc_controller_io::project_controller::wake_queue_projection_repair_for_file(file)
    })
}

/// Persist or reuse the exact repair request without publishing a wake.
///
/// The idle supervisor uses this after consuming the document-delivery edge
/// that made repair due. Publishing another delivery wake from inside that
/// consumer would re-arm its own successful `changed=false` repair forever.
pub fn ensure_queue_projection_repair_request_without_wake(
    file: &Path,
    generation: u64,
    reason: &str,
) -> Result<agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest> {
    ensure_queue_projection_repair_request_with_wake(file, generation, reason, false, |_| Ok(()))
}

fn ensure_queue_projection_repair_request_with_wake(
    file: &Path,
    generation: u64,
    reason: &str,
    publish_wake: bool,
    wake: impl FnOnce(&Path) -> Result<()>,
) -> Result<agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest> {
    let (project_root, document_hash) = queue_projection_repair_state_identity(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&project_root)?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .context("begin queue projection repair request transaction")?;
    let recorded = (|| {
        let generation_record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
            &conn,
            &document_hash,
            agent_doc_queue::queue_repair_generation::QUEUE_REPAIR_GENERATION_STATE_KIND,
        )?;
        let current_generation = generation_record
            .as_ref()
            .map(|record| {
                serde_json::from_str::<
                    agent_doc_queue::queue_repair_generation::QueueRepairGeneration,
                >(&record.payload_json)
                .context("parse queue repair generation while recording request")
            })
            .transpose()?
            .unwrap_or_default()
            .generation;
        if current_generation != generation {
            anyhow::bail!(
                "queue projection repair request superseded: expected generation {generation}, current generation {current_generation}"
            );
        }

        let existing = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
            &conn,
            &document_hash,
            agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_REQUEST_STATE_KIND,
        )?
        .map(|record| {
            serde_json::from_str::<
                agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest,
            >(&record.payload_json)
            .context("parse existing queue projection repair request")
        })
        .transpose()?;
        if let Some(existing) = existing
            .filter(|request| request.generation == generation && request.request_generation > 0)
        {
            return Ok::<_, anyhow::Error>((existing, false));
        }

        let sequence_record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
            &conn,
            &document_hash,
            agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_SEQUENCE_STATE_KIND,
        )?;
        let sequence = sequence_record
            .as_ref()
            .map(|record| {
                serde_json::from_str::<
                    agent_doc_queue::queue_repair_generation::QueueProjectionRepairSequence,
                >(&record.payload_json)
                .context("parse queue projection repair sequence")
            })
            .transpose()?
            .unwrap_or_default()
            .generation
            .saturating_add(1);
        let request = agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest {
            generation,
            request_generation: sequence,
            reason: reason.to_string(),
            requested_at_secs: crate::queue_claim::claim_clock_now_secs(),
        };
        agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                document_hash: document_hash.clone(),
                state_kind: agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_SEQUENCE_STATE_KIND.to_string(),
                canonical_path: file
                    .canonicalize()
                    .unwrap_or_else(|_| file.to_path_buf())
                    .display()
                    .to_string(),
                payload_json: serde_json::to_string(
                    &agent_doc_queue::queue_repair_generation::QueueProjectionRepairSequence {
                        generation: sequence,
                    },
                )?,
                updated_at_secs: request.requested_at_secs,
            },
        )?;
        agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                document_hash: document_hash.clone(),
                state_kind: agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_REQUEST_STATE_KIND.to_string(),
                canonical_path: file
                    .canonicalize()
                    .unwrap_or_else(|_| file.to_path_buf())
                    .display()
                    .to_string(),
                payload_json: serde_json::to_string(&request)?,
                updated_at_secs: request.requested_at_secs,
            },
        )?;
        Ok((request, true))
    })();
    let recorded = match recorded {
        Ok(recorded) => {
            conn.execute_batch("COMMIT")?;
            recorded
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
    };
    let (request, created) = recorded;
    if !created || !publish_wake {
        return Ok(request);
    }
    if let Err(error) = wake(file) {
        // The request is already durable. An inactive document consumes it on
        // supervisor startup; an attached supervisor also has its periodic
        // repair cadence, so a transient wake failure must not erase the typed
        // deferred result.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_projection_repair_wake_deferred file={} durable_request=true error={}",
                file.display(),
                format!("{error:#}").replace('\n', "\\n"),
            ),
        );
    }
    Ok(request)
}

pub fn clear_queue_projection_repair_request(
    file: &Path,
    expected: &agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest,
) -> Result<bool> {
    let (project_root, document_hash) = queue_projection_repair_state_identity(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&project_root)?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let cleared = (|| {
        let record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
            &conn,
            &document_hash,
            agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_REQUEST_STATE_KIND,
        )?;
        let Some(request) = record
            .as_ref()
            .map(|record| {
                serde_json::from_str::<
                    agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest,
                >(&record.payload_json)
                .context("parse queue projection repair request while clearing")
            })
            .transpose()?
        else {
            return Ok::<_, anyhow::Error>(false);
        };
        if request.generation != expected.generation
            || request.request_generation != expected.request_generation
        {
            return Ok(false);
        }
        agent_doc_sqlite::state_store::clear_queue_document_state_in_db(
            &conn,
            &document_hash,
            agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_REQUEST_STATE_KIND,
        )?;
        Ok(true)
    })();
    match cleared {
        Ok(cleared) => {
            conn.execute_batch("COMMIT")?;
            Ok(cleared)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

pub fn load_queue_projection_repair_request(
    file: &Path,
) -> Result<Option<agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest>> {
    let (project_root, document_hash) = queue_projection_repair_state_identity(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&project_root)?;
    agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        &conn,
        &document_hash,
        agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_REQUEST_STATE_KIND,
    )?
    .map(|record| serde_json::from_str(&record.payload_json).map_err(Into::into))
    .transpose()
}

impl Serialize for QueueRuntimeProjectionOnceOutcome {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Settled { changed } => serializer.serialize_str(if *changed {
                "settled_changed"
            } else {
                "settled_unchanged"
            }),
            Self::Superseded => serializer.serialize_str("superseded_deferred"),
        }
    }
}

/// Explicit, document-local recovery for queue/runtime projection drift.
///
/// The destructive reset is one controller-owned exclusive maintenance
/// operation, not an actorless preflight followed by a write. It is never a
/// hot-path claim transition and never participates in closeout. Durable
/// lineage, delete tombstones, schedules, continuation state, and document
/// text are separate families and remain untouched.
pub fn clean_slate_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
) -> Result<QueueCleanSlateOutcome> {
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let reset =
        agent_doc_controller_io::project_controller::queue_clean_slate_reset_for_file(file)?;
    let projection = match project_all_queue_runtime_state_once_for_generation_under_apply_guard(
        effects,
        file,
        reset.generation,
        &queue_edit_guard,
    ) {
        Ok(outcome @ QueueRuntimeProjectionOnceOutcome::Settled { .. }) => {
            if let Some(request) = load_queue_projection_repair_request(file)?
                && request.generation == reset.generation
            {
                clear_queue_projection_repair_request(file, &request)?;
            }
            outcome
        }
        Ok(QueueRuntimeProjectionOnceOutcome::Superseded) => {
            ensure_queue_projection_repair_request(
                file,
                reset.generation,
                "clean_slate_projection_superseded",
            )?;
            QueueRuntimeProjectionOnceOutcome::Superseded
        }
        Err(error) => {
            ensure_queue_projection_repair_request(
                file,
                reset.generation,
                "clean_slate_projection_error",
            )?;
            return Err(error).context(
                "queue clean-slate reset committed; projection repair was durably deferred",
            );
        }
    };
    Ok(QueueCleanSlateOutcome {
        cleared_claims: reset.cleared_claims,
        cleared_release_receipts: reset.cleared_release_receipts,
        projection,
    })
}

/// A projection CAS refusal from the owning CRDT actor: the relay current
/// advanced past the cut the successor was derived from
/// (`recovery=retry_crdt_merge`). Retrying from a fresh authority cut is safe
/// because the projection is a pure function of that cut and the ledger.
fn is_retryable_projection_cas_refusal(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("recovery=retry_crdt_merge")
}

#[derive(Debug)]
struct QueueRuntimeProjectionSuperseded;

impl std::fmt::Display for QueueRuntimeProjectionSuperseded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("queue runtime projection was superseded by a newer authority cut")
    }
}

impl std::error::Error for QueueRuntimeProjectionSuperseded {}

/// Repaint only rows that are blocked now or still carry a stale blocked
/// projection. Tracked-work closeout uses this narrower effect so blocker-list
/// changes converge immediately without painting unrelated pending rows.
pub fn project_blocker_runtime_state_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    project_blocker_runtime_state_under_apply_guard(effects, file, &apply_guard)
}

#[doc(hidden)]
pub fn project_blocker_runtime_state_under_apply_guard(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    let repair_generation = queue_repair_generation(file)?;
    project_runtime_state_with_effects(
        effects,
        file,
        None,
        RuntimeProjectionRows::BlockedOrPreviouslyBlocked,
        None,
        CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS,
        repair_generation,
        apply_guard,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_runtime_state_with_effects(
    effects: &(impl QueueRuntimeProjectionEffects + ?Sized),
    file: &Path,
    cleared_item: Option<&str>,
    rows: RuntimeProjectionRows,
    only_identity: Option<&agent_doc_element_queue::QueueItemIdentity>,
    max_attempts: usize,
    repair_generation: u64,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    apply_guard.ensure_protects(file)?;
    let mut wrote_successor = false;
    // `#implementlazilyowned`: Lazily owns the projection epochs. Every
    // attempt starts from the live authority; a `retry_crdt_merge` refusal or
    // an unsettled verification is `Superseded` and the same lifecycle
    // projection is re-desired from a fresh cut within the attempt budget.
    let max_epochs = u32::try_from(max_attempts).unwrap_or(u32::MAX);
    let drive = agent_doc_effect_cas::drive_effect_epochs(
        &format!("queue-claim-runtime-projection:{}", file.display()),
        format!("queue-repair-generation:{repair_generation}"),
        max_epochs,
        &mut |epoch| {
            let attempt = epoch.attempt;
            if queue_repair_generation(file)? != repair_generation {
                return Err(QueueRuntimeProjectionSuperseded.into());
            }
            // Start every attempt from the live authority. This first absorbs any
            // operator/editor normalization that raced the ledger transition; the
            // marker overlay below is then rederived by stable work identity.
            let current =
                effects.current_document_content(file, "queue_claim_runtime_projection")?;
            // A completion cell is durable attempt-scoped evidence. Reconcile it
            // into the ledger before deriving claim markers, including after
            // restart. Blocker-only refresh is a document projection and must not
            // acquire that ledger side effect.
            if runtime_projection_repairs_every_row(rows) {
                crate::queue_claim::reconcile_completion_evidence(file, &current)?;
            }
            // `#nestedreplyfollowup`: the background self-heal runs only after
            // `QUEUE_PROJECTION_SELF_HEAL_QUIET` with no newer document edge,
            // and its one CAS loses to any newer operator cut. That is where a
            // stable nested reply moves to its own top-level follow-up row.
            let nested_moves = (rows == RuntimeProjectionRows::BackgroundComplete
                && only_identity.is_none()
                && cleared_item.is_none())
            .then(|| {
                crate::nested_reply_followup::move_nested_replies_for(
                    file,
                    &current,
                    crate::nested_reply_followup::stable_baseline(file).as_deref(),
                )
            })
            .flatten();
            let projection = derive_runtime_projection_scoped(
                file,
                nested_moves
                    .as_ref()
                    .map_or(current.as_str(), |(moved, _)| moved.as_str()),
                cleared_item,
                ClaimProjectionScope::Document,
                rows,
                only_identity,
            )?;
            let target_content = projection.target_content;
            // `#sdkdocumentselfheal`: exact operator-request rows and their Todo
            // receipts are one lifecycle. Older/interrupted closeouts could strike
            // the queue row but leave its same-id Todo open until another foreground
            // preflight happened to repair it. A full runtime projection already
            // owns every queue row, so fold the same proof-complete reconciliation
            // into its CAS successor. The pure helper refuses cited ids and refuses
            // when any duplicate row is still live.
            let target_content =
                if runtime_projection_repairs_every_row(rows) && only_identity.is_none() {
                    agent_doc_queue::queue_consume::reconcile_terminal_operator_request_todos(
                        &target_content,
                        &[],
                    )?
                    .content
                } else {
                    target_content
                };
            if target_content != current {
                if queue_repair_generation(file)? != repair_generation {
                    return Err(QueueRuntimeProjectionSuperseded.into());
                }
                match effects.converge_document_or_disk_for_generation(
                    file,
                    &target_content,
                    &current,
                    "queue_claim_runtime_projection",
                    repair_generation,
                ) {
                    Ok(true) => wrote_successor = true,
                    Ok(false) => return Err(QueueRuntimeProjectionSuperseded.into()),
                    // `#claimprojectionretry`: a CAS refusal means a concurrent
                    // CRDT write moved the relay current past the cut this attempt
                    // derived its successor from. The marker overlay is rederived
                    // by stable work identity, so the same lifecycle transition
                    // (and the same claim generation) retries its projection from
                    // a fresh authority cut instead of surfacing a
                    // `projection_failure` the caller can only clear by claiming
                    // again. Every retry is earned by an explicit refusal and
                    // shares the bounded attempt budget.
                    // Lazily records the refusal as `Superseded` and re-desires
                    // the projection from a fresh cut; `between` logs it and lets
                    // the in-flight delivery settle. A single-attempt projection
                    // reports the refusal itself.
                    Err(error)
                        if max_attempts > 1 && is_retryable_projection_cas_refusal(&error) =>
                    {
                        return Ok(agent_doc_effect_cas::EpochStep::Superseded {
                            observed: format!("refused:{}", agent_doc_hash::content_hash(&current)),
                            reason: RuntimeProjectionRetry::CasRefused {
                                expected_hash: agent_doc_hash::content_hash(&current),
                                attempted_hash: agent_doc_hash::content_hash(&target_content),
                                error,
                            },
                        });
                    }
                    Err(error) => return Err(error),
                }
            }

            // Convergence may legitimately preserve a concurrent editor cell over
            // this cosmetic successor. Success is therefore a property of a fresh
            // authoritative cut, not of the write call returning `Ok(())`.
            let authoritative =
                effects.current_document_content(file, "queue_claim_runtime_projection_verify")?;
            if let Some((_, moves)) = &nested_moves {
                crate::nested_reply_followup::record_moved_nested_replies(
                    file,
                    &authoritative,
                    moves,
                );
            }
            let settled = derive_runtime_projection_scoped(
                file,
                &authoritative,
                cleared_item,
                ClaimProjectionScope::Document,
                rows,
                only_identity,
            )?;
            let terminal_todos_settled = !runtime_projection_repairs_every_row(rows)
                || only_identity.is_some()
                || agent_doc_queue::queue_consume::reconcile_terminal_operator_request_todos(
                    &authoritative,
                    &[],
                )?
                .completed_ids
                .is_empty();
            if !settled.changed && terminal_todos_settled {
                if queue_repair_generation(file)? != repair_generation {
                    return Err(QueueRuntimeProjectionSuperseded.into());
                }
                let accepted = ClaimRuntimeProjection {
                    target_content: authoritative,
                    persisted_heads: settled.persisted_heads,
                    changed: wrote_successor,
                    lifecycle: settled.lifecycle,
                    existing_summary_components_only: settled.existing_summary_components_only,
                };
                record_claim_runtime_projection_scoped(
                    file,
                    &accepted,
                    cleared_item,
                    only_identity,
                    apply_guard,
                )?;
                return Ok(agent_doc_effect_cas::EpochStep::Applied {
                    receipt: wrote_successor,
                    authority: agent_doc_hash::content_hash(&accepted.target_content),
                });
            }
            let authority_superseded = authoritative != current;
            if max_attempts == 1 && authority_superseded {
                return Err(QueueRuntimeProjectionSuperseded.into());
            }

            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_claim_runtime_projection_retry attempt={attempt} max={} (#queueclaimprojectionrace)",
                    max_attempts
                ),
            );
            Ok(agent_doc_effect_cas::EpochStep::Superseded {
                observed: agent_doc_hash::content_hash(&authoritative),
                reason: RuntimeProjectionRetry::Unsettled,
            })
        },
        &mut |attempt, retry: &RuntimeProjectionRetry| {
            if let RuntimeProjectionRetry::CasRefused {
                expected_hash,
                attempted_hash,
                ..
            } = retry
            {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_claim_runtime_projection_cas_retry attempt={attempt} max={max_attempts} expected_hash={expected_hash} attempted_hash={attempted_hash} recovery=retry_crdt_merge (#claimprojectionretry)",
                    ),
                );
                effects.settle_before_projection_retry(file);
            }
            Ok(agent_doc_effect_cas::Pace::Continue)
        },
    )?;
    match drive {
        agent_doc_effect_cas::EpochDrive::Applied(wrote) => Ok(wrote),
        agent_doc_effect_cas::EpochDrive::Exhausted {
            reason: RuntimeProjectionRetry::CasRefused { error, .. },
            ..
        }
        | agent_doc_effect_cas::EpochDrive::Stopped {
            reason: RuntimeProjectionRetry::CasRefused { error, .. },
            ..
        } => Err(error).context(format!(
            "queue claim runtime projection CAS was refused on all {max_attempts} attempts; concurrent CRDT writes kept advancing the document (#claimprojectionretry)"
        )),
        agent_doc_effect_cas::EpochDrive::Exhausted { .. }
        | agent_doc_effect_cas::EpochDrive::Stopped { .. } => bail!(
            "queue claim runtime projection did not converge after {} authoritative retries; the claim ledger transition is durable but its live queue marker is not yet verified",
            max_attempts
        ),
    }
}

/// Why one runtime-projection epoch was superseded: the reason Lazily records
/// and `between` renders.
enum RuntimeProjectionRetry {
    /// The owning CRDT actor refused the successor (`recovery=retry_crdt_merge`).
    CasRefused {
        expected_hash: String,
        attempted_hash: String,
        error: anyhow::Error,
    },
    /// The write returned but a fresh authoritative cut is not yet settled.
    Unsettled,
}

/// Read claim reports from the same live document authority used by claim
/// mutation and marker projection. Disk is only the detached-document fallback
/// supplied by the effect adapter.
pub fn claim_reports_with_effects(
    effects: &impl QueueCommandEffects,
    file: &Path,
) -> Result<Vec<crate::queue_claim::ClaimReport>> {
    let current = effects.current_document_content(file, "queue_claims")?;
    crate::queue_claim::claim_reports_for_content(file, &current)
}

/// Explicitly strike the leading `count` free-text queue head(s) — the agent
/// asserting it has already answered them, the same contract `--done <id>` gives
/// an id-backed head (`#multi-head-consume-one-per-finalize`).
///
/// The free-text strike heuristic only consumes ONE head per finalize (the head
/// current at that cycle's preflight), so when several free-text heads are
/// answered across a single cycle the trailing ones stay queued and re-serve on
/// the next auto-loop, producing duplicate-response churn. This gives a
/// deterministic, non-heuristic way to drain those answered stragglers without a
/// fuzzy head↔response matcher that could delete a genuinely unanswered prompt.
/// Session-check still requires committed exchange proof for the struck
/// free-text head, normally through the queue-prompt echo.
///
/// Scoped to free-text heads: if a head in range is id-backed it bails with
/// guidance to use `--done`, so it can never silently desync a head from its
/// still-open backlog item. Writes document + snapshot like `sync`; the caller
/// closes out through the normal commit path.
pub fn consume_with_options(
    effects: &impl QueueCommandEffects,
    file: &Path,
    count: usize,
    options: ConsumeOptions,
) -> Result<()> {
    // #sqedit-race Phase 2: hold the queue-edit lease for the whole strike loop so
    // preflight queue maintenance and the supervisor idle-watch defer instead of
    // round-tripping a torn intermediate queue. Released on drop (incl. early
    // return / `bail!`).
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let target = count.max(1);
    let content = effects.current_document_content(file, "queue_consume_classify")?;
    match classify_active_queue_head(&content)? {
        ActiveQueueHeadKind::None => {}
        ActiveQueueHeadKind::Inactive => {
            let struck =
                effects.converge_captured_answered_free_text_projection(file, &queue_edit_guard)?;
            if struck > 0 {
                println!(
                    "{}: recovered torn inactive queue projection and consumed {} captured-response-proven head(s)",
                    file.display(),
                    struck
                );
                return Ok(());
            }
            bail!(
                "{}: queue rows exist but queue_active is false, and no durable captured response proves an answered head. Preserve the rows and repair the activation projection before consuming work.",
                file.display()
            );
        }
        ActiveQueueHeadKind::IdBacked => {
            let queue_active = agent_doc_frontmatter::frontmatter::parse(&content)?
                .0
                .queue_active;
            let classified_head = active_queue_head_text(&content)?;
            bail!(
                "{}: queue head is an id-backed directive, not a free-text prompt. \
                 classification evidence: queue_active={queue_active:?} active_head={classified_head:?}. \
                 If it represents completed or gated work, reap it through the normal closeout with \
                 `--done <id>` / `--pending-gate <id>` so the backlog item stays in sync. \
                 If it is only an acknowledgement/correction for still-open work, or a reported \
                 (☑️) dispatch row whose backlog/Todo item must stay open, use \
                 `agent-doc queue consume <FILE> --ack-id <id>` to strike the head without closing \
                 the tracked item. The open item must already carry a `(stays open: <reason>)` \
                 clause (`#acknoreason`). Otherwise leave it queued.",
                file.display()
            );
        }
        ActiveQueueHeadKind::FreeText => {}
    }
    let outcome = if matches!(
        classify_active_queue_head(&content)?,
        ActiveQueueHeadKind::FreeText
    ) {
        if options.force_disk {
            effects.consume_free_text_queue_prompts_force_disk(file, target, &queue_edit_guard)?
        } else {
            effects.consume_free_text_queue_prompts_with_outcome(file, target, &queue_edit_guard)?
        }
    } else {
        None
    };

    match outcome {
        None => println!(
            "{}: no free-text queue head to consume (queue inactive, empty, or id-backed head).",
            file.display()
        ),
        Some(outcome) => {
            println!(
                "{}: consumed {} free-text queue head(s) (remaining: {}){}",
                file.display(),
                outcome.consumed_count,
                outcome.remaining,
                if outcome.drained {
                    ", drained — cleared queue_active"
                } else {
                    ""
                }
            );
        }
    }
    Ok(())
}

/// Escape hatch (#orphanqhead): strike an orphaned id-backed queue head by id.
/// Delegates to the write-layer striker, which guards against desyncing live
/// open backlog work and keeps the document and snapshot in sync.
pub fn consume_orphan_id(effects: &impl QueueCommandEffects, file: &Path, id: &str) -> Result<()> {
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let normalized = backlog::normalize_pending_id(id);
    if effects.strike_orphan_id_backed_queue_head(file, id, &queue_edit_guard)? {
        println!(
            "{}: struck orphaned id-backed queue head [#{}] (#orphanqhead).",
            file.display(),
            normalized
        );
    } else {
        println!(
            "{}: no change — orphaned id-backed head [#{}] was already struck or drained.",
            file.display(),
            normalized
        );
    }
    Ok(())
}

pub fn acknowledge_open_id(
    effects: &impl QueueCommandEffects,
    file: &Path,
    id: &str,
    attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
) -> Result<()> {
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let normalized = backlog::normalize_pending_id(id);
    let acknowledged = if attempt.is_some() {
        effects.acknowledge_open_id_backed_queue_head_for_attempt(
            file,
            id,
            attempt,
            &queue_edit_guard,
        )?
    } else {
        effects.acknowledge_open_id_backed_queue_head(file, id, &queue_edit_guard)?
    };
    if acknowledged && normalized.to_ascii_lowercase().starts_with("q-") {
        // Issue 394 / `#orphanreportedrow`: a generated id names one reported
        // row occurrence, never a backlog or Todo item.
        println!(
            "{}: struck the reported queue row carrying generated id [#{}]; no tracked item changed.",
            file.display(),
            normalized
        );
    } else if acknowledged {
        println!(
            "{}: acknowledged id-backed correction head [#{}] while preserving the open backlog item (#freshqueueauth).",
            file.display(),
            normalized
        );
    } else {
        println!(
            "{}: no change — id-backed correction head [#{}] was already acknowledged or drained.",
            file.display(),
            normalized
        );
    }
    Ok(())
}

/// `agent-doc queue consume <FILE> --ack-text <ROW> [--summary <TEXT>]`.
///
/// `#ackresponse`: the struck row carries a response tree. A worker's
/// completion cell supplies it when there is one; otherwise `summary`
/// becomes a short one (Summary, State, Guidance), and without a summary the
/// strike is refused with no change.
pub fn acknowledge_paused_free_text(
    effects: &impl QueueCommandEffects,
    file: &Path,
    expected_head: &str,
    selector: Option<&crate::queue_consume::AckTextSelector>,
    summary: Option<&str>,
) -> Result<()> {
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let response = match summary.map(str::trim).filter(|summary| !summary.is_empty()) {
        Some(summary) => crate::queue_consume::AckTextResponse::Summary(summary),
        None => crate::queue_consume::AckTextResponse::Required,
    };
    match effects.acknowledge_paused_free_text_queue_head_with_response(
        file,
        expected_head,
        selector,
        response,
        &queue_edit_guard,
    )? {
        Some(outcome) => println!(
            "{}: acknowledged exact free-text queue head (remaining: {}); \
             queue activation unchanged (#acktextlineage).",
            file.display(),
            outcome.remaining
        ),
        None => println!(
            "{}: no exact free-text queue head to acknowledge.",
            file.display()
        ),
    }
    Ok(())
}

/// `agent-doc queue fail <FILE> --item <ROW> --reason <TEXT> [--attempted <TEXT>]...`
/// (`#queuefail`).
///
/// The last-resort terminal state, after the agent tried to resolve the row
/// and could not. The row is struck with the failure glyph (`~~❌ …~~`) and a
/// Response that names the reason and each attempted resolution. A struck row
/// is never drained, dispatched, requeued, or owed at closeout or Stop, and it
/// needs no operator action. The operator runs it again by removing the strike
/// and the ❌.
pub fn fail_row(
    effects: &impl QueueCommandEffects,
    file: &Path,
    item: &str,
    reason: &str,
    attempted: &[String],
) -> Result<()> {
    anyhow::ensure!(
        !reason.trim().is_empty(),
        "queue fail needs --reason: why the agent could not resolve the row (#queuefail)"
    );
    anyhow::ensure!(
        attempted.iter().any(|attempt| !attempt.trim().is_empty()),
        "queue fail needs at least one --attempted resolution: a failed row is a last resort \
         after the agent tried to resolve it (#queuefail)"
    );
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let response = crate::queue_consume::AckTextResponse::Failed {
        reason: reason.trim(),
        attempted,
    };
    match effects.acknowledge_paused_free_text_queue_head_with_response(
        file,
        item,
        None,
        response,
        &queue_edit_guard,
    )? {
        Some(outcome) => println!(
            "{}: failed queue row {:?} as terminal ❌ (remaining: {}) (#queuefail).",
            file.display(),
            outcome.consumed_text,
            outcome.remaining
        ),
        None => anyhow::bail!(
            "{}: no exact queue row {:?} to fail; no change was applied (#queuefail).",
            file.display(),
            item
        ),
    }
    Ok(())
}

pub fn consume(effects: &impl QueueCommandEffects, file: &Path, count: usize) -> Result<()> {
    consume_with_options(effects, file, count, ConsumeOptions::default())
}

/// `agent-doc queue prune-duplicates <FILE> [--apply]` — collapse live rows
/// that are already duplicated inside one queue (`#pruneduplicates`).
///
/// Identical work text (binary-owned lifecycle prefixes and `[#owner#generation]`
/// markers stripped) keeps one row, preferring the row that carries the live
/// claim marker. Conflicting non-bare projections fail closed because this pure
/// repair has no durable claim authority. Text-prefix shape alone never
/// authorizes deletion; `truncated_prefix_line` must explicitly select the
/// exact live document row before a strict semantic prefix can be removed.
/// Struck history stays. The default is a dry report; `--apply` writes. The
/// keeper's claim is not released.
///
/// `#dupwrite2`: generated `[#q-…]` ids and `⟦effect:N⟧` ordinals are
/// binary-owned too, so copies that differ only by them are identical.
/// `keep_rows` names rows by generated id; every other live copy of a named
/// row (same work text, or a strict prefix of it, at the same place) is
/// removed. The operator's naming is the authority for those removals. A
/// named row may be struck (`#dupwrite3`).
pub fn prune_duplicates(
    effects: &impl QueueCommandEffects,
    file: &Path,
    apply: bool,
    truncated_prefix_line: Option<usize>,
    keep_rows: &[String],
    keep_copies: &[String],
) -> Result<()> {
    // Same single-writer lease as `prune-noise`: idle-watch and preflight
    // defer across the authoritative read, plan, and converged write. A failed
    // acquire fails the command: `--apply` never writes without the lock.
    let _queue_edit_guard = apply
        .then(|| crate::queue_edit_owner::QueueEditGuard::acquire(file))
        .transpose()?;
    let content = effects.current_document_content(file, "queue_prune_duplicates")?;
    let plan = agent_doc_queue::prune_duplicates::plan_selection_with_copies(
        &content,
        truncated_prefix_line,
        keep_rows,
        keep_copies,
    )
    .with_context(|| format!("{}: queue duplicate prune refused to plan", file.display()))?;
    if plan.drops.is_empty() || !apply {
        print!("{}", plan.report(&file.display().to_string(), false));
        return Ok(());
    }
    effects
        .converge_document_or_disk(file, &plan.document, &content, "queue_prune_duplicates")
        .context("duplicate prune: failed to write document")?;
    let base_hash = agent_doc_hash::content_hash(&content);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_prune_duplicates file={} removed={} base_hash={} source_component=queue operation=prune_duplicates proof={} truncated_prefix_line={} keep_rows={} keep_copies={} removed_rows={:?}",
            file.display(),
            plan.drops.len(),
            base_hash,
            match (truncated_prefix_line.is_some(), keep_rows.is_empty()) {
                (false, true) => "identical_live_head",
                (true, true) => "identical_live_head_or_explicit_truncated_prefix",
                (false, false) => "identical_live_head_or_operator_named_keeper",
                (true, false) =>
                    "identical_live_head_or_explicit_truncated_prefix_or_operator_named_keeper",
            },
            truncated_prefix_line
                .map(|line| line.to_string())
                .unwrap_or_else(|| "none".to_string()),
            if keep_rows.is_empty() {
                "none".to_string()
            } else {
                keep_rows.join(",")
            },
            if keep_copies.is_empty() {
                "none".to_string()
            } else {
                keep_copies.join(",")
            },
            plan.drops
                .iter()
                .map(|drop| drop.work_text.as_str())
                .collect::<Vec<_>>()
        ),
    );
    print!("{}", plan.report(&file.display().to_string(), true));
    Ok(())
}

/// `agent-doc queue delete-tree <FILE> --line <N> [--apply]`
/// (`#inerttreestrike`): delete the subtrees `queue tree-status --line N`
/// lists as Deletable.
///
/// The plan is recomputed from the current authority text under the same
/// single-writer queue-edit lease `prune-duplicates` holds, so only rows the
/// binary proves deletable at write time are removed; a dry run is the
/// default. The write converges through the editor authority like every other
/// queue command.
pub fn delete_tree(
    effects: &impl QueueCommandEffects,
    file: &Path,
    line: usize,
    apply: bool,
    json: bool,
) -> Result<()> {
    let _queue_edit_guard = apply
        .then(|| crate::queue_edit_owner::QueueEditGuard::acquire(file))
        .transpose()?;
    let content = effects.current_document_content(file, "queue_delete_tree")?;
    let plan = agent_doc_queue::tree_status::plan_delete_deletable(&content, line)
        .with_context(|| format!("{}: queue delete-tree refused to plan", file.display()))?;
    let applied = apply && !plan.removed.is_empty();
    let affects = applied
        .then(|| agent_doc_queue::deleted_tree_affects::render_prompt(&content, &plan.document))
        .flatten();
    if applied {
        effects
            .converge_document_or_disk(file, &plan.document, &content, "queue_delete_tree")
            .context("queue delete-tree: failed to write document")?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_delete_tree file={} line={} queue={} removed={} removed_lines={} base_hash={} proof=tree_status_deletable ranges={:?}",
                file.display(),
                line,
                plan.queue,
                plan.removed.len(),
                plan.removed_lines,
                agent_doc_hash::content_hash(&content),
                plan.removed
                    .iter()
                    .map(|row| format!("L{}-L{} {}", row.line, row.end_line, row.text))
                    .collect::<Vec<_>>(),
            ),
        );
    }
    if json {
        let mut value = serde_json::to_value(&plan)?;
        value["applied"] = serde_json::Value::Bool(applied);
        if let Some(prompt) = &affects {
            value["deleted_tree_affects"] = serde_json::Value::String(prompt.clone());
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print!(
            "{}",
            agent_doc_queue::tree_status::render_delete_report(
                &file.display().to_string(),
                &plan,
                applied
            )
        );
        if let Some(prompt) = &affects {
            println!("{prompt}");
        }
    }
    Ok(())
}

/// `agent-doc queue prune-noise <FILE>` — strike every non-drainable noise queue
/// head at any position (`#goqstall2`), clearing pasted console output / agent
/// response fragments that session-check surfaces as
/// `queue_stale_noise_lines=N`. Also strikes **orphan id-backed heads**
/// (`#orphanqhead`): a `do [#id]` / `[#id]` head whose id names no open
/// `agent:backlog` item, which is non-drainable yet blocks the leading-run
/// `queue consume` from reaching answered free-text heads behind it. Preserves
/// id-backed directives whose id is still open backlog work (including deferred
/// `[operator-verify]` / `[focused-cycle]` items) and drainable free-text/prose
/// heads. The prune set is predicate-proven; fresh operator prompts that remain
/// drainable are never removed by this command.
/// Supervisor-safe: routes through the same editor-IPC-converged write path the
/// closeout strikes use.
pub fn prune_noise(effects: &impl QueueCommandEffects, file: &Path) -> Result<()> {
    // #sqedit-race Phase 2: hold the queue-edit lease across the prune so the
    // supervisor idle-watch + preflight maintenance defer (single queue writer).
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let struck = effects.prune_noise_queue_heads(file, &queue_edit_guard)?;
    if struck == 0 {
        println!(
            "{}: no predicate-proven queue heads to prune (queue inactive, empty, or all heads are drainable/live).",
            file.display()
        );
    } else {
        println!(
            "{}: pruned {} predicate-proven queue head(s) (noise/orphan only).",
            file.display(),
            struck
        );
    }
    Ok(())
}

/// Read-only declarative sync. It performs no queue/document convergence and
/// emits the same inventory engine apply mode uses after its proof-complete
/// repairs.
pub fn plan_with_effects(effects: &impl QueueCommandEffects, file: &Path) -> Result<()> {
    let previous_content = agent_doc_snapshot_io::load_document_baseline(file)?;
    let content = effects.current_document_content(file, "queue_sync_plan")?;
    let plan = build_queue_sync_reconciliation_plan(file, &content, previous_content.as_deref())?;
    print_queue_sync_plan(&plan)
}

pub fn sync_with_effects(effects: &impl QueueCommandEffects, file: &Path) -> Result<()> {
    let queue_edit_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let previous_content = agent_doc_snapshot_io::load_document_baseline(file)?;
    let mut content = effects.current_document_content(file, "queue_sync")?;
    let normalized_completion_responses =
        agent_doc_document::subagent_completion::normalize_completion_response_transport(&content)?;
    let completion_transport_repaired = normalized_completion_responses != content;
    if completion_transport_repaired {
        effects.converge_document_or_disk(
            file,
            &normalized_completion_responses,
            &content,
            "queue_sync_completion_response_transport_repair",
        )?;
        content = effects.current_document_content(
            file,
            "queue_sync_after_completion_response_transport_repair",
        )?;
        if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &content,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[queue sync] warning: failed to update snapshot after completion-response transport repair: {warning}"
            );
        }
    }
    // A torn realtime merge can place the binary completion cell underneath
    // the queue row it reports instead of in `agent:exchange`. That corrupts
    // the queue grammar and makes every later strike fail the conversation
    // integrity gate, which in turn strands the reported row. Recover the
    // hash-attested (or keyed rolling-upgrade) cell losslessly into exchange
    // before any queue parsing or lifecycle projection.
    let completion_cell_repaired = if let Some(repaired) =
        agent_doc_template::repair_subagent_completion_cells_inside_queue(&content)?
    {
        effects.converge_document_or_disk(
            file,
            &repaired,
            &content,
            "queue_sync_completion_cell_repair",
        )?;
        content = effects.current_document_content(file, "queue_sync_after_completion_repair")?;
        if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &content,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[queue sync] warning: failed to update snapshot after completion-cell repair: {warning}"
            );
        }
        true
    } else {
        completion_transport_repaired
    };
    // Captured-answer convergence may strike a response-proven free-text head,
    // and that write is guarded against conversation scaffolding in queue. Run
    // it only after the repair above has restored the completion cell to
    // exchange; otherwise the recovery path itself is blocked by the corruption
    // it is meant to make recoverable.
    let answered_count =
        effects.converge_captured_answered_free_text_projection(file, &queue_edit_guard)?;
    if answered_count > 0 {
        content = effects.current_document_content(file, "queue_sync_after_captured_answers")?;
    }
    // `#nestedreplyfollowup`: an operator reply under a struck row's response
    // moves to its own top-level `[#<origin>] follow-up:` row, leaving a link.
    // Stability is judged against the baseline this sync started from, never
    // one a repair here just checkpointed. It runs before the response-tree
    // passes, so the tree's Guidance is re-derived without the moved reply.
    if let Some((moved, moves)) = crate::nested_reply_followup::move_nested_replies_for(
        file,
        &content,
        previous_content.as_deref(),
    ) {
        effects.converge_document_or_disk(
            file,
            &moved,
            &content,
            "queue_sync_nested_reply_followup",
        )?;
        content =
            effects.current_document_content(file, "queue_sync_after_nested_reply_followup")?;
        crate::nested_reply_followup::record_moved_nested_replies(file, &content, &moves);
        if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &content,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[queue sync] warning: failed to update snapshot after nested reply follow-up: {warning}"
            );
        }
    }
    // Older binaries could project `📥` onto a retained generated Response child
    // whose id differed from the terminal parent's latest response backlink.
    // Repair that binary-owned cosmetic corruption before parsing queue work so
    // the child cannot reopen its parent or enter the sync payload. The shared
    // normalizer recognizes only canonical response metadata and leaves ordinary
    // operator rows, including lookalikes with malformed ids, byte-for-byte.
    // `#guidancescope` / `#handbackrowstructure`: struck rows' response trees
    // follow the current queue tree (re-rendered deletion guidance, copied
    // hand-back sections behind a `**Details:**` row).
    // `#selfrepaircleanup`: agent-doc's own queue artifacts are repaired
    // here, not handed to the operator as `🙋` cleanup rows.
    // `#treefinish`: finished trees are struck from the root down.
    // `#queuemarkerlegend`: upgrade a stale generated `Queue markers:` line.
    // One pure chain (`#answeredentry`), so tests drive these exact passes.
    let chain = crate::self_repair::queue_sync_response_chain_for(file, &content);
    for repair in &chain.repairs {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_self_repair file={} source=queue_sync {} (#selfrepaircleanup)",
                file.display(),
                repair.log_fields()
            ),
        );
    }
    if chain.struck_trees > 0 {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_finished_trees_struck file={} source=queue_sync trees={} (#treefinish)",
                file.display(),
                chain.struck_trees
            ),
        );
    }
    if !chain.exchange_linked.is_empty() || chain.exchange_details > 0 {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_exchange_response_ids_linked file={} source=queue_sync ids={} details={} (#exchangeresponseid)",
                file.display(),
                chain.exchange_linked.join(","),
                chain.exchange_details
            ),
        );
    }
    if chain.legend_refreshed {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_marker_legend_refreshed file={} source=queue_sync (#queuemarkerlegend)",
                file.display()
            ),
        );
    }
    let normalized_responses = chain.document;
    let response_metadata_repaired = normalized_responses != content;
    if response_metadata_repaired {
        effects.converge_document_or_disk(
            file,
            &normalized_responses,
            &content,
            "queue_sync_response_metadata_repair",
        )?;
        content = effects.current_document_content(file, "queue_sync_after_response_repair")?;
        if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &content,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[queue sync] warning: failed to update snapshot after response metadata repair: {warning}"
            );
        }
    }
    // `#adwaitingrepair`: declarative sync owns binary-authored queue
    // projections even when there is no response-bearing closeout. Older
    // versions struck the Waiting-on-you owner rows themselves, making live
    // Todo-backed operator work look complete until another response happened
    // to refresh the tree. Re-derive the tree from the current authoritative
    // Todo state here; the empty response only means there is no new packet
    // context to add.
    let waiting_tree_repaired = if let Some(repaired) =
        agent_doc_queue::queue_consume::project_waiting_on_you_tree(&content, "")?
    {
        effects.converge_document_or_disk(
            file,
            &repaired,
            &content,
            "queue_sync_waiting_tree_repair",
        )?;
        content = effects.current_document_content(file, "queue_sync_after_waiting_tree_repair")?;
        if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &content,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[queue sync] warning: failed to update snapshot after Waiting-on-you repair: {warning}"
            );
        }
        true
    } else {
        false
    };
    // `#reportedrowresponse`: a live `☑️` row gains the response child a
    // strike would add, including rows an older report left bare.
    let reported_responses = agent_doc_queue::queue_consume::attach_reported_row_responses(
        &content,
        &crate::queue_consume::response_addressed_at(file),
    )?;
    if reported_responses != content {
        effects.converge_document_or_disk(
            file,
            &reported_responses,
            &content,
            "queue_sync_reported_row_responses",
        )?;
        content =
            effects.current_document_content(file, "queue_sync_after_reported_row_responses")?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_reported_row_responses file={} source=queue_sync (#reportedrowresponse)",
                file.display()
            ),
        );
        if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &content,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[queue sync] warning: failed to update snapshot after reported-row responses: {warning}"
            );
        }
    }
    let explicit_routing = crate::one_shot_sync::sync_explicit_backlog_queue_routes_with_snapshot(
        file,
        &content,
        |path, current, target| {
            effects.converge_document_or_disk(path, target, current, "queue_sync_explicit_routes")
        },
        |path, content| {
            agent_doc_snapshot_io::checkpoint_document_baseline(
                path,
                content,
                agent_doc_ops_log_io::log_op,
            )
        },
    )?;
    if explicit_routing.changed {
        // Re-read the accepted authority cut before the legacy mirror pass.
        // The editor convergence boundary may normalize unrelated bytes.
        content = effects.current_document_content(file, "queue_sync_after_explicit_routes")?;
    }
    let routed_ids = explicit_routing.newly_materialized;
    let placement_debt = explicit_routing.placement_debt;
    let routing_snapshot_warning = explicit_routing.snapshot_warning;
    let backlog_sync = crate::one_shot_sync::sync_configured_backlog_queue_with_snapshot(
        file,
        &content,
        |path, current, target| {
            effects.converge_document_or_disk(path, target, current, "queue_sync")
        },
        |path, content| {
            agent_doc_snapshot_io::checkpoint_document_baseline(
                path,
                content,
                agent_doc_ops_log_io::log_op,
            )
        },
    )?;

    // `#dupdone`: a `🙋` glyph the row's current classification no longer
    // gives it (one a since-fixed misclassification painted) is removed, as
    // preflight's projection removes it; only removals, so sync stays narrow.
    // And a live row whose work is already
    // finished is resolved: an operator-verify row the operator answered
    // `done` beneath, and a re-queued duplicate of finished work. Stability
    // is judged against the baseline this sync started from.
    let finished_rows_changed = {
        let current = effects.current_document_content(file, "queue_sync_finished_rows")?;
        let glyphs = agent_doc_queue::finished_duplicate::clear_stale_operator_glyphs(&current)?;
        let base = glyphs.clone().unwrap_or_else(|| current.clone());
        let in_flight = crate::queue_claim::in_flight_claimed_items_for_content(file, &base);
        let resolved = agent_doc_queue::finished_duplicate::reconcile_finished_rows(
            &base,
            previous_content.as_deref(),
            &|text: &str| in_flight.claims(text),
        )?;
        match resolved.or(glyphs) {
            Some(target) => {
                effects.converge_document_or_disk(
                    file,
                    &target,
                    &current,
                    "queue_sync_finished_rows",
                )?;
                let written =
                    effects.current_document_content(file, "queue_sync_after_finished_rows")?;
                if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
                    file,
                    &written,
                    agent_doc_ops_log_io::log_op,
                ) {
                    eprintln!(
                        "[queue sync] warning: failed to update snapshot after resolving finished rows: {warning}"
                    );
                }
                true
            }
            None => false,
        }
    };
    let lifecycle_changed =
        project_all_queue_runtime_state_under_apply_guard(effects, file, &queue_edit_guard)?;
    // `#looseends`: re-render the digest of every unresolved row after the
    // lifecycle paint, so its Running group agrees with `agent:active`.
    // `#looseends`: the retired open-work count token earlier binaries
    // rendered on queue headings is removed in the same write.
    let loose_ends_changed = {
        let content = effects.current_document_content(file, "queue_sync_loose_ends")?;
        let cleared = agent_doc_queue::open_count::clear_open_counts(&content)?;
        let base = cleared.as_deref().unwrap_or(&content);
        match agent_doc_queue::loose_ends::reconcile_loose_ends(base)?.or(cleared) {
            Some(digest) => {
                effects.converge_document_or_disk(
                    file,
                    &digest,
                    &content,
                    "queue_sync_loose_ends",
                )?;
                let written =
                    effects.current_document_content(file, "queue_sync_after_loose_ends")?;
                if let Err(warning) = agent_doc_snapshot_io::checkpoint_document_baseline(
                    file,
                    &written,
                    agent_doc_ops_log_io::log_op,
                ) {
                    eprintln!(
                        "[queue sync] warning: failed to update snapshot after loose-ends digest: {warning}"
                    );
                }
                true
            }
            None => false,
        }
    };
    let reconciled = effects.current_document_content(file, "queue_sync_debt")?;
    let plan =
        build_queue_sync_reconciliation_plan(file, &reconciled, previous_content.as_deref())?;
    let payload = &plan.payload;
    let action_debt_remains = !payload.is_empty() || !placement_debt.is_empty();

    if !routed_ids.is_empty() {
        println!(
            "{}: routed explicit backlog id(s) into their named queues: {}",
            file.display(),
            crate::one_shot_sync::format_queue_ids(&routed_ids),
        );
    }
    if let Some(warning) = routing_snapshot_warning {
        eprintln!("[queue sync] warning: failed to update explicit-route snapshot: {warning}");
    }
    for debt in &placement_debt {
        println!(
            "{}: nonterminal queue placement debt: item_id={} requested_queue_id={} eligible_queue_ids={}; operation=reconcile",
            file.display(),
            debt.item_id,
            debt.requested_queue_id
                .as_deref()
                .unwrap_or("<unspecified>"),
            debt.eligible_queue_ids.join(","),
        );
    }

    match backlog_sync {
        Some(OneShotQueueSyncResult::AlreadyInSync {
            requested_count,
            mode,
        }) => {
            if action_debt_remains {
                println!(
                    "{}: backlog mirror synchronized ({} active backlog id(s), {:?} mode); unresolved queue action debt remains.",
                    file.display(),
                    requested_count,
                    mode
                );
            } else {
                println!(
                    "{}: backlog mirror already synchronized ({} active backlog id(s), {:?} mode). No changes.",
                    file.display(),
                    requested_count,
                    mode
                );
            }
        }
        Some(OneShotQueueSyncResult::Synced(applied)) => {
            println!(
                "{}: synced {} backlog id(s) → {} queue prompt(s) ({:?} mode)",
                file.display(),
                applied.requested_count,
                applied.prompt_count,
                applied.mode
            );
            if !applied.already_present.is_empty() {
                println!(
                    "{}: skipped already represented backlog id(s): {} (reason: already_in_queue)",
                    file.display(),
                    crate::one_shot_sync::format_queue_ids(&applied.already_present)
                );
            }
            if !applied.newly_materialized.is_empty() {
                println!(
                    "{}: materialized backlog id(s): {}",
                    file.display(),
                    crate::one_shot_sync::format_queue_ids(&applied.newly_materialized)
                );
            }
            if let Some(warning) = applied.snapshot_warning {
                eprintln!("[queue sync] warning: failed to update snapshot: {warning}");
            }
        }
        None if completion_cell_repaired
            || response_metadata_repaired
            || waiting_tree_repaired
            || lifecycle_changed
            || loose_ends_changed
            || finished_rows_changed
            || answered_count > 0
            || action_debt_remains =>
        {
            println!(
                "{}: reconciled queue state (completion_cell_repaired={}, response_metadata_repaired={}, waiting_tree_repaired={}, lifecycle_projection_changed={}, captured_answered_free_text={}); no configured backlog mirror{}.",
                file.display(),
                completion_cell_repaired,
                response_metadata_repaired,
                waiting_tree_repaired,
                lifecycle_changed,
                answered_count,
                if action_debt_remains {
                    "; unresolved queue action debt remains"
                } else {
                    ""
                }
            );
        }
        None => {
            println!(
                "{}: queue projections already synchronized; no durable lifecycle change, captured answered free-text residue, or configured backlog mirror.",
                file.display()
            );
        }
    }

    if !payload.is_empty() {
        println!(
            "{}: nonterminal queue sync payload ({} unresolved item(s) or scan error(s)):",
            file.display(),
            payload.len(),
        );
        println!("{}", serde_json::to_string(&payload)?);
        println!("{QUEUE_SYNC_GUIDANCE}");
        for recovery in &plan.recovery_responses {
            println!("\n{}", recovery.render_markdown());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    #[test]
    fn only_the_queue_holding_the_subject_row_is_required() {
        let entries = agent_doc_queue::document_queue::parse(concat!(
            "- ### https://example.test/org/repo/pull/7\n",
            "  - 🚧 [#subagent:fix#1] #fix-ci |>\n",
            "- 📥 do the readme push [#readmepush]\n",
        ))
        .unwrap();
        let nested = agent_doc_queue::queue_claim::claim_identity(
            "https://example.test/org/repo/pull/7: #fix-ci |>",
        );
        let top = agent_doc_queue::queue_claim::claim_identity("do the readme push [#readmepush]");
        let elsewhere = agent_doc_queue::queue_claim::claim_identity("work in another queue");
        assert!(queue_holds_identity(&entries, &nested));
        assert!(queue_holds_identity(&entries, &top));
        assert!(!queue_holds_identity(&entries, &elsewhere));
    }

    /// Minimized from a live `keep priority` PR queue (`#multieditlineage`).
    /// The runtime target builder paints the follow-up rows, and the `keep`
    /// policy reopens the struck top-level ` |>` container as `✅ row |>`.
    /// The lineage guard read that binary-owned glyph as an authored edit, so
    /// every claim, report, and sync of the document failed.
    #[test]
    fn keep_queue_finished_hand_off_container_does_not_block_document_projection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "<!-- agent:run id=\"prs\" subagents keep priority -->\n",
            "- ### 📥 do the readme push [#readmepush]\n",
            "- ### https://example.test/org/repo/pull/7\n",
            "  - %% chore: release 0.1.0 %%\n",
            "  - [#q-aaaaaaaaaaaa] follow-up: human: approve the release. [operator-verify] [#q-bbbbbbbbbbbb]\n",
            "- ### ~~#address https://chat.example.test/thread/1 |>~~\n",
            "  - ~~#adversarial | #pr-ready [#q-cccccccccccc]~~\n",
            "    - **Response [#r-dddddddddddd]**\n",
            "      - **Summary:** REVIEW-CLEAN\n",
            "      - **State:** Complete.\n",
            "- follow up on an action item from queue item “#address https://chat.example.test/thread/1 |>”: agent: re-point the anchor. [#q-eeeeeeeeeeee]\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        for projection in [
            derive_claim_runtime_projection(&doc, content, None),
            derive_claim_lifecycle_projection(&doc, content),
            derive_reported_claim_runtime_projection(&doc, content),
        ] {
            let projection = projection.expect("no queue lineage refusal");
            assert!(
                projection
                    .target_content
                    .contains("- ### ✅ #address https://chat.example.test/thread/1 |>\n"),
                "{}",
                projection.target_content
            );
        }
    }

    /// `#stageagentharness`: a stage whose harness is refused paints
    /// `⛔ ⟦agent=<name> unavailable⟧`, keeps it across repaints, and returns
    /// to `📥` once the refusal clears, with no attempt recorded.
    #[test]
    fn a_refused_stage_harness_paints_parked_and_clears_to_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:queue subagents go -->\n",
            "- ✅ #address |>\n",
            "  - 📥 #adversarial agent=junie\n",
            "- 📥 write the release notes\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        let painted = derive_claim_runtime_projection(&doc, content, None)
            .unwrap()
            .target_content;
        assert!(
            painted.contains("  - ⛔ ⟦agent=junie unavailable⟧ #adversarial agent=junie\n"),
            "{painted}"
        );
        assert!(
            painted.contains("- 📥 write the release notes\n"),
            "{painted}"
        );

        // A repaint of the parked row is stable.
        std::fs::write(&doc, &painted).unwrap();
        let again = derive_claim_runtime_projection(&doc, &painted, None)
            .unwrap()
            .target_content;
        assert_eq!(again, painted);

        // The operator changes the stage's harness away from the refused one:
        // the next pass returns the row to pending.
        let cleared = painted.replace(" agent=junie", "");
        std::fs::write(&doc, &cleared).unwrap();
        let repainted = derive_claim_runtime_projection(&doc, &cleared, None)
            .unwrap()
            .target_content;
        assert!(repainted.contains("  - 📥 #adversarial\n"), "{repainted}");
        assert!(!repainted.contains("unavailable"), "{repainted}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
    }

    #[test]
    fn orphaned_completion_never_regresses_to_bare() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let item = "#gh-fix https://github.com/example/project/issues/284";
        let completion =
            agent_doc_document::subagent_completion::cell("subagent:gh284", item, "orphan-key");
        let content = format!(
            "<!-- agent:exchange -->\n{completion}\n<!-- /agent:exchange -->\n\n<!-- agent:queue subagents -->\n- {item}\n- 🚧 worked but ledger lost\n- never started\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &content).unwrap();

        let projection = derive_claim_runtime_projection(&doc, &content, None).unwrap();
        assert!(
            projection
                .target_content
                .contains(&format!("- 🔄 {item}\n"))
        );
        assert!(
            projection
                .target_content
                .contains("- 📥 worked but ledger lost\n")
        );
        assert!(projection.target_content.contains("- 📥 never started\n"));
        assert!(!projection.target_content.contains("- 🔄 never started\n"));
        let unavailable = crate::queue_claim::claimed_items_for_content(&doc, &content);
        assert!(unavailable.claims(item));
        assert!(!unavailable.claims("worked but ledger lost"));
        assert!(!unavailable.claims("never started"));

        let closed = content.replace(&format!("- {item}\n"), &format!("- ~~{item}~~\n"));
        assert!(crate::queue_claim::completion_evidence_head_texts(&closed).is_empty());
    }

    /// A completion cell recorded as `do [#id] - <child>` shares the parent's
    /// tracked id and must not paint `🔄` on `do [#id]`, or retire when only
    /// the parent is struck. That parent is a nesting label, so projection
    /// leaves it unmarked rather than painting `📥`. The one-line row whose
    /// work is the cell item, and a child row with its own cell, still
    /// reconcile. Projecting the markers does not change the row count.
    #[test]
    fn completion_cell_for_a_longer_tracked_line_does_not_reconcile_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let parent = "do [#alpha]";
        let child = "unblock the sample";
        let composite = "do [#alpha] - unblock the sample";
        let cells = format!(
            "{}\n\n{}",
            agent_doc_document::subagent_completion::cell(
                "subagent:sample",
                composite,
                "composite-key"
            ),
            agent_doc_document::subagent_completion::cell("subagent:sample", child, "child-key"),
        );
        // The child already has independent lifecycle evidence from an
        // earlier attempt, so it stays a separate row during migration.
        let content = format!(
            "<!-- agent:exchange -->\n{cells}\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- {parent}\n  - 🔄 {child}\n- {composite}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &content).unwrap();
        assert!(
            agent_doc_queue::queue_claim::completion_evidence_matches_row(
                parent,
                &format!("📥 {parent}\n  - {child}"),
            )
        );
        assert!(
            agent_doc_queue::queue_claim::completion_evidence_matches_row(
                "parent - child",
                "parent\n  - child",
            )
        );
        assert!(!agent_doc_queue::queue_claim::completion_evidence_matches_row(composite, parent,));

        let queue_len = |document: &str| {
            let components = agent_doc_element::element::parse(document).unwrap();
            let body = components
                .iter()
                .find(|component| component.name == "queue")
                .unwrap()
                .content(document);
            agent_doc_queue::document_queue::parse(body).unwrap().len()
        };
        assert_eq!(queue_len(&content), 3, "tracked parent keeps its child");

        let projection = derive_claim_runtime_projection(&doc, &content, None).unwrap();
        assert_eq!(queue_len(&projection.target_content), 3);
        assert!(
            projection
                .target_content
                .contains(&format!("- ### {parent}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            !projection
                .target_content
                .contains(&format!("- ### 📥 {parent}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            !projection
                .target_content
                .contains(&format!("- ### 🔄 {parent}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains(&format!("  - 🔄 {child}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains(&format!("- 🔄 {composite}\n")),
            "{}",
            projection.target_content
        );

        let held = crate::queue_claim::completion_evidence_head_texts(&content);
        let work = |head: &str| {
            agent_doc_element_queue::subprompts::head_without_subprompts(
                agent_doc_element_queue::strip_attempt_projection_prefix(head),
            )
            .trim()
            .to_string()
        };
        let held_work = held.iter().map(|head| work(head)).collect::<Vec<_>>();
        assert!(held_work.iter().any(|head| head == composite));
        assert!(held_work.iter().any(|head| head == child));
        assert!(!held_work.iter().any(|head| head == parent));

        let (parent_struck, parent_keys) =
            agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
                &content,
                &[parent.to_string()],
            );
        assert!(parent_keys.is_empty(), "{parent_keys:?}");
        assert_eq!(
            agent_doc_document::subagent_completion::completion_evidence(&parent_struck).len(),
            2
        );
        let (line_struck, line_keys) =
            agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
                &content,
                &[composite.to_string()],
            );
        assert!(line_keys.contains("composite-key"));
        assert!(!line_keys.contains("child-key"));
        let remaining = agent_doc_document::subagent_completion::completion_evidence(&line_struck);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].item, child);
    }

    #[derive(Default)]
    struct FakeEffects {
        current: RefCell<Option<String>>,
        captured_answered: Cell<usize>,
        reject_scaffold_during_capture: Cell<bool>,
        reject_convergence: Cell<bool>,
        required_preserved_line: RefCell<Option<String>>,
    }

    impl FakeEffects {
        fn with_current(content: impl Into<String>) -> Self {
            Self {
                current: RefCell::new(Some(content.into())),
                captured_answered: Cell::new(0),
                reject_scaffold_during_capture: Cell::new(false),
                reject_convergence: Cell::new(false),
                required_preserved_line: RefCell::new(None),
            }
        }

        fn strike_free_text_heads(
            file: &Path,
            count: usize,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            let mut updated = std::fs::read_to_string(file)?;
            let mut consumed = Vec::new();
            for _ in 0..count.max(1) {
                let Some(head) = active_queue_head_text(&updated)? else {
                    break;
                };
                if !matches!(
                    classify_active_queue_head(&updated)?,
                    ActiveQueueHeadKind::FreeText
                ) {
                    break;
                }
                let needle = format!("- {head}");
                let replacement = format!("- ~{head}~");
                updated = updated.replacen(&needle, &replacement, 1);
                consumed.push(head);
            }
            let Some(first) = consumed.first().cloned() else {
                return Ok(None);
            };
            // One write proves the batch is planned from one authoritative cut.
            std::fs::write(file, &updated)?;
            Ok(Some(QueueCommandConsumeOutcome {
                consumed_text: first,
                consumed_count: consumed.len(),
                remaining: usize::from(active_queue_head_text(&updated)?.is_some()),
                drained: false,
            }))
        }
    }

    impl QueueCommandEffects for FakeEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            match self.current.borrow().as_ref() {
                Some(content) => Ok(content.clone()),
                None => Ok(std::fs::read_to_string(file)?),
            }
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            if self.reject_convergence.get() {
                bail!("synthetic projection delivery refusal");
            }
            if let Some(line) = self.required_preserved_line.borrow().as_deref() {
                anyhow::ensure!(
                    target_content.lines().any(|candidate| candidate == line),
                    "target projection rewrote unrelated lifecycle drift: {target_content:?}"
                );
            }
            if let Some(current) = self.current.borrow().as_ref() {
                anyhow::ensure!(
                    current == source_content,
                    "projection must converge from the authoritative current cut"
                );
            }
            std::fs::write(file, target_content)?;
            if self.current.borrow().is_some() {
                *self.current.borrow_mut() = Some(target_content.to_string());
            }
            Ok(())
        }

        fn converge_document_or_disk_for_generation(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            reason: &str,
            _generation: u64,
        ) -> Result<bool> {
            QueueCommandEffects::converge_document_or_disk(
                self,
                file,
                target_content,
                source_content,
                reason,
            )?;
            Ok(true)
        }

        fn consume_free_text_queue_prompts_force_disk(
            &self,
            file: &Path,
            count: usize,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Self::strike_free_text_heads(file, count)
        }

        fn consume_free_text_queue_prompts_with_outcome(
            &self,
            file: &Path,
            count: usize,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Self::strike_free_text_heads(file, count)
        }

        fn strike_orphan_id_backed_queue_head(
            &self,
            _file: &Path,
            _id: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<bool> {
            Ok(true)
        }

        fn acknowledge_open_id_backed_queue_head(
            &self,
            _file: &Path,
            _id: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<bool> {
            Ok(true)
        }

        fn acknowledge_paused_free_text_queue_head(
            &self,
            file: &Path,
            expected_head: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            let mut content = std::fs::read_to_string(file)?;
            let needle = format!("- {}", expected_head.trim());
            if !content.lines().any(|line| line == needle) {
                bail!("exact queue head mismatch");
            }
            let replacement = format!("- ~~{}~~", expected_head.trim());
            content = content.replacen(&needle, &replacement, 1);
            std::fs::write(file, content)?;
            Ok(Some(QueueCommandConsumeOutcome {
                consumed_text: expected_head.trim().to_string(),
                consumed_count: 1,
                remaining: 0,
                drained: true,
            }))
        }

        fn prune_noise_queue_heads(
            &self,
            _file: &Path,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<usize> {
            Ok(0)
        }

        fn converge_captured_answered_free_text_projection(
            &self,
            file: &Path,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<usize> {
            if self.reject_scaffold_during_capture.get() {
                let content = self
                    .current
                    .borrow()
                    .clone()
                    .map_or_else(|| std::fs::read_to_string(file), Ok)?;
                agent_doc_template::guard_no_conversation_content_inside_tracked_components(
                    &content,
                )?;
            }
            Ok(self.captured_answered.get())
        }
    }

    #[test]
    fn direct_queue_mutations_defer_while_an_apply_guard_is_active() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- do [#alpha]\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#alpha] alpha\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let effects = FakeEffects::with_current(content);
        let active = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();

        for error in [
            sync_with_effects(&effects, &doc).unwrap_err(),
            clean_slate_with_effects(&effects, &doc).unwrap_err(),
            consume_orphan_id(&effects, &doc, "alpha").unwrap_err(),
            acknowledge_open_id(&effects, &doc, "alpha", None).unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("queue mutation deferred"),
                "{error:#}"
            );
        }
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);

        drop(active);
        sync_with_effects(&effects, &doc).unwrap();
    }

    struct RacingClaimEffects {
        current: Mutex<String>,
        discarded_convergences: AtomicUsize,
    }

    impl RacingClaimEffects {
        fn new(current: String) -> Self {
            Self {
                current: Mutex::new(current),
                discarded_convergences: AtomicUsize::new(0),
            }
        }

        fn current(&self) -> String {
            self.current.lock().unwrap().clone()
        }
    }

    impl QueueCommandEffects for RacingClaimEffects {
        fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
            Ok(self.current())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            let ordinal = self.discarded_convergences.fetch_add(1, Ordering::SeqCst);
            if ordinal < 2 {
                // Model two editor-normalization merges choosing the live
                // normalized text instead of either marker successor. Apply
                // exclusion serializes the two public projector calls, while
                // each still has to re-observe the normalized authority cut.
                return Ok(());
            }
            *self.current.lock().unwrap() = target_content.to_string();
            std::fs::write(file, target_content)?;
            Ok(())
        }

        fn converge_document_or_disk_for_generation(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            reason: &str,
            _generation: u64,
        ) -> Result<bool> {
            QueueCommandEffects::converge_document_or_disk(
                self,
                file,
                target_content,
                source_content,
                reason,
            )?;
            Ok(true)
        }

        fn consume_free_text_queue_prompts_force_disk(
            &self,
            _file: &Path,
            _count: usize,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Ok(None)
        }

        fn consume_free_text_queue_prompts_with_outcome(
            &self,
            _file: &Path,
            _count: usize,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Ok(None)
        }

        fn strike_orphan_id_backed_queue_head(
            &self,
            _file: &Path,
            _id: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<bool> {
            Ok(false)
        }

        fn acknowledge_open_id_backed_queue_head(
            &self,
            _file: &Path,
            _id: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<bool> {
            Ok(false)
        }

        fn acknowledge_paused_free_text_queue_head(
            &self,
            _file: &Path,
            _expected_head: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Ok(None)
        }

        fn prune_noise_queue_heads(
            &self,
            _file: &Path,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<usize> {
            Ok(0)
        }
    }

    /// `#nestedreplyfollowup`: a reply typed under a struck row's response
    /// stays nested until a sync starts from a baseline that already holds
    /// it, then moves to a top-level follow-up row with its bytes unchanged.
    #[test]
    fn sync_moves_a_stable_nested_reply_to_a_top_level_followup_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let reply = "Also check  the `gizmo` \u{2014} caf\u{e9}?";
        let tree = |reply_line: &str| {
            format!(
                concat!(
                    "<!-- agent:run id=\"main\" -->\n",
                    "- ### ~~Fix the widget. [#q-aaaaaaaaaaaa]~~\n",
                    "  - **Response [#r-56cf9a1ad146]**\n",
                    "    - **Summary:** I fixed the widget.\n",
                    "    - **State:** Complete.\n",
                    "{reply_line}",
                    "<!-- /agent:run -->\n",
                ),
                reply_line = reply_line
            )
        };
        let before = tree("");
        std::fs::write(&doc, &before).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &before, |_, _| {}).unwrap();
        std::fs::write(&doc, tree(&format!("    - {reply}\n"))).unwrap();
        let effects = FakeEffects::default();

        sync_with_effects(&effects, &doc).unwrap();
        let first = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !first.contains("follow-up:") && first.contains(reply),
            "typed after the baseline: still nested: {first}"
        );

        sync_with_effects(&effects, &doc).unwrap();
        let moved = std::fs::read_to_string(&doc).unwrap();
        let link = moved
            .lines()
            .find(|line| line.contains("<!-- agent-doc:followup-link -->"))
            .unwrap_or_else(|| panic!("a link row: {moved}"));
        let id = link
            .split("[#")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .unwrap();
        assert_eq!(
            link,
            format!("    - \u{21aa} [#{id}] <!-- agent-doc:followup-link -->")
        );
        let row = moved
            .lines()
            .find(|line| line.contains("follow-up:"))
            .unwrap_or_else(|| panic!("a follow-up row: {moved}"));
        assert!(
            row.starts_with("- ")
                && row.ends_with(&format!("[#q-aaaaaaaaaaaa] follow-up: {reply} [#{id}]")),
            "{row}"
        );
        assert_eq!(
            moved.matches(reply).count(),
            1,
            "moved, not copied: {moved}"
        );

        sync_with_effects(&effects, &doc).unwrap();
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            moved,
            "re-sync is a no-op"
        );
    }

    #[test]
    fn sync_reconciles_captured_answers_without_requiring_a_backlog_mirror() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- unanswered manual prompt\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        // Exercise the production generation-fenced detached write path. A
        // synthetic retained editor cut would not observe the controller-owned
        // disk successor on the next authoritative retry.
        let effects = FakeEffects::default();
        effects.captured_answered.set(2);

        sync_with_effects(&effects, &doc)
            .expect("declarative sync must not require a backlog mirror directive");

        let reconciled = std::fs::read_to_string(&doc).unwrap();
        assert!(
            reconciled.contains("- 📥 unanswered manual prompt"),
            "sync should paint the pending lifecycle projection: {reconciled}"
        );
    }

    #[test]
    fn sync_unstrikes_legacy_waiting_owner_without_a_new_response() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "<!-- agent:queue id=\"main\" -->\n",
            "- ### Waiting on you — answer by adding a child line under an item: <!-- agent-doc:waiting-on-you -->\n",
            "  - ~~[#approve-pr] Approve and merge PR #42. <!-- agent-doc:waiting-item -->~~\n",
            "    - ~~**Response:** Approve and merge PR #42. <!-- agent-doc:waiting-metadata -->~~\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:todo -->\n",
            "- [ ] [#approve-pr] Approve and merge PR #42.\n",
            "<!-- /agent:todo -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let effects = FakeEffects::with_current(content);

        sync_with_effects(&effects, &doc)
            .expect("declarative sync should repair a struck live waiting owner");

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains(
                "  - ⟦you: 1 · agent: 0 · done: 0⟧ [#approve-pr] Approve and merge PR #42. <!-- agent-doc:waiting-item -->\n"
            ),
            "{repaired}"
        );
        assert!(
            !repaired.contains(
                "~~[#approve-pr] Approve and merge PR #42. <!-- agent-doc:waiting-item -->~~"
            ),
            "{repaired}"
        );
        assert!(
            repaired.contains("- **Response:** Approve and merge PR #42. ▫️")
                && !repaired.contains("~~**Response:** Approve and merge PR #42."),
            "agent-doc reply rows remain inert without being struck: {repaired}"
        );
        assert!(
            !repaired.contains("agent-doc:waiting-metadata"),
            "{repaired}"
        );

        sync_with_effects(&effects, &doc).expect("the waiting repair should be idempotent");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), repaired);
    }

    #[test]
    fn sync_reconciles_a_historical_blocker_after_its_prompt_tree_completes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let blocked = "BLOCKED independent review of the opened pull request base=fbdb13a5352c56e182f3e01789370591ad30e64a head=f4488e840f6fb51a3c585eda5effc80b9eec111c cycles=0";
        let content = format!(
            concat!(
                "<!-- agent:queue keep -->\n",
                "- ~~Review PR405 and keep the prompt tree live until complete.~~\n",
                "  - **Response [#r-d5d5a6a6b7b7]**\n",
                "    - **Timestamp:** 2026-11-12T04:00:00.000Z\n",
                "    - **Summary:** {blocked}\n",
                "    - **State:** Waiting on operator input.\n",
                "    - **Guidance:** The row stopped. Keep this tree until the blocker in the summary is cleared.\n",
                "  - ~~complete the independent review~~\n",
                "    - **Response [#r-e6e6b7b7c8c8]**\n",
                "      - **Timestamp:** 2026-11-12T05:00:00.000Z\n",
                "      - **Summary:** REVIEW-CLEAN merged at 24bb90b into c11668a\n",
                "      - **State:** Complete.\n",
                "      - **Guidance:** This row is complete.\n",
                "<!-- /agent:queue -->\n",
            ),
            blocked = blocked,
        );
        std::fs::write(&doc, &content).unwrap();
        let effects = FakeEffects::with_current(&content);

        sync_with_effects(&effects, &doc)
            .expect("queue sync should reconcile stale binary-owned response metadata");

        let reconciled = std::fs::read_to_string(&doc).unwrap();
        assert!(
            reconciled.contains(&format!("**Summary:** {blocked}")),
            "historical receipt must remain verbatim:\n{reconciled}"
        );
        assert_eq!(reconciled.matches("**State:** Complete.").count(), 2);
        assert!(
            reconciled.contains(
                "Historical blocker resolved by the owning prompt tree is durably complete"
            ),
            "{reconciled}"
        );

        sync_with_effects(&effects, &doc).expect("response reconciliation must be idempotent");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), reconciled);
    }

    #[test]
    fn sync_rebuilds_legacy_attested_completion_response_without_transport() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let legacy_response = concat!(
            "**Summary**\n\n",
            "<!-- patch:exchange -->\n",
            "implemented the fix\n\n",
            "**Verification**\n\n",
            "focused tests passed\n",
            "<!-- /patch:exchange -->\n",
            "<!-- patch:recap -->\n",
            "Parent-session recap only.\n",
            "<!-- /patch:recap -->",
        );
        let mut body = String::from("> **Subagent response:**\n>");
        for line in legacy_response.lines() {
            body.push('\n');
            body.push('>');
            if !line.is_empty() {
                body.push(' ');
                body.push_str(line);
            }
        }
        let digest = agent_doc_hash::content_hash(&body);
        let cell = format!(
            "{}\n{}{digest} -->\n{body}\n{}",
            agent_doc_document::subagent_completion::heading("subagent:a", "finish a"),
            agent_doc_document::subagent_completion::RESPONSE_DIGEST_PREFIX,
            agent_doc_document::subagent_completion::marker("k1"),
        );
        let content = format!("<!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n");
        std::fs::write(&doc, &content).unwrap();
        let effects = FakeEffects::with_current(&content);

        sync_with_effects(&effects, &doc)
            .expect("queue sync should re-attest the normalized completion response");

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(!repaired.contains("patch:exchange"), "{repaired}");
        assert!(!repaired.contains("patch:recap"), "{repaired}");
        assert!(!repaired.contains("Parent-session recap"), "{repaired}");
        assert_eq!(
            agent_doc_document::subagent_completion::completion_evidence(&repaired)[0].key,
            "k1"
        );
        assert!(
            agent_doc_document::subagent_completion::completion_response(&repaired, "k1").is_some()
        );

        sync_with_effects(&effects, &doc).expect("the attested repair should be idempotent");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), repaired);
    }

    #[test]
    fn sync_recovers_completion_cell_welded_under_queue_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue subagents -->\n",
            "- reported recovery\n",
            "  ### Re: Subagent completed: `subagent:old` returned work for queue item “old task” — agent-doc\n",
            "  > **Subagent response:**\n",
            "  >\n",
            "  > Complete.\n",
            "  > **Queue prompt:** old task\n",
            "  <!-- agent-doc-subagent-completion key=legacy-key -->\n",
            "- next task\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let effects = FakeEffects::with_current(content);
        effects.reject_scaffold_during_capture.set(true);

        sync_with_effects(&effects, &doc)
            .expect("queue sync should recover the cell before lifecycle parsing");

        let reconciled = std::fs::read_to_string(&doc).unwrap();
        let components = agent_doc_element::element::parse(&reconciled).unwrap();
        let queue = components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap()
            .content(&reconciled);
        let exchange = components
            .iter()
            .find(|component| component.name == "exchange")
            .unwrap()
            .content(&reconciled);
        assert!(
            !queue.contains("### Re: Subagent completed"),
            "{reconciled}"
        );
        assert!(
            !queue.contains("> **Queue prompt:** old task"),
            "{reconciled}"
        );
        assert!(
            exchange.contains("### Re: Subagent completed"),
            "{reconciled}"
        );
        assert!(
            exchange.contains(agent_doc_document::subagent_completion::RESPONSE_DIGEST_PREFIX),
            "{reconciled}"
        );
        agent_doc_template::guard_no_conversation_content_inside_tracked_components(&reconciled)
            .unwrap();

        sync_with_effects(&effects, &doc).expect("the recovery must be idempotent");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), reconciled);
    }

    /// `#queuesyncterminalresponse`: an explicit full queue sync is a derived-state
    /// repaint, not an instruction to reopen an answered row.  In particular, the
    /// canonical visible response child is context for the terminal parent; it
    /// must not cause the parent to be treated as a live group and projected back
    /// to `Pending`.
    #[test]
    fn sync_preserves_terminal_row_with_current_and_retained_response_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "<!-- agent:queue id=\"prelude\" -->\n",
            "<!-- /agent:queue -->\n",
            "## Run <!-- agent:run id=\"main\" subagents preset=\"#spec-test-build-install-commit-push: approve all worktree removals\" priority go -->\n",
            "- ~~The response id belongs in every related response header. [#q-f07f85cbaefd] ⟦local⟧~~ — auto-struck: answered this cycle (#ftstrike); response: [#r-0648593c3bc4] ⟦addressed-at:2026-11-01T12:08:38.000Z⟧\n",
            "  - **Response [#r-0648593c3bc4]:** Added the response id to each related header.\n",
            "  - 📥 **Response [#r-fedcba987654]:** Older retained response context.\n",
            "- another live row\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let effects = FakeEffects::with_current(content);

        sync_with_effects(&effects, &doc).expect("terminal response evidence must be sync-safe");

        let expected = content
            .replace(
                "  - 📥 **Response [#r-fedcba987654]:**",
                "  - **Response [#r-fedcba987654]:**",
            )
            .replace("- another live row\n", "- 📥 another live row\n");
        // `#treetopglyph`: the finished row's 🗑️ glyph is the only byte a
        // sync may add to it.
        let synced = std::fs::read_to_string(&doc).unwrap();
        assert!(
            synced.contains("- ~~🗑\u{fe0f} The response id belongs"),
            "{synced}"
        );
        assert_eq!(
            synced.replace("🗑\u{fe0f} ", ""),
            expected,
            "queue sync may paint live siblings but must not reopen or canonicalize a terminal row"
        );

        sync_with_effects(&effects, &doc).expect("response metadata repair must be idempotent");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), synced);
    }

    #[test]
    fn sync_plan_is_read_only_and_uses_shared_document_generic_inventory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("generic.md");
        let content =
            "<!-- agent:run id=recovery subagents -->\n- ⚠️ orphan attempt\n<!-- /agent:run -->\n";
        std::fs::write(&doc, content).unwrap();
        let effects = FakeEffects::with_current(content);

        plan_with_effects(&effects, &doc).unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        let plan = build_queue_sync_reconciliation_plan(&doc, content, None).unwrap();
        assert_eq!(plan.payload.reconcile_unknown.len(), 1);
        assert_eq!(plan.recovery_responses.len(), 1);
        assert!(
            plan.recovery_responses[0]
                .render_markdown()
                .starts_with("**Response [#r-")
        );
        assert!(plan.recovery_responses[0].choices.is_empty());
    }

    #[test]
    fn sync_payload_keeps_other_ready_dispatches_visible_while_one_worker_runs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:run subagents go -->\n",
            "- do [#a]\n",
            "- do [#b]\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let (_, claim) = crate::queue_claim::claim(&doc, "do [#a]", "subagent:a", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            "do [#a]",
            "subagent:a",
            "/root/a",
            600,
            claim.generation,
        )
        .unwrap();
        let current = std::fs::read_to_string(&doc).unwrap();

        let payload = queue_sync_reconciliation_payload(&doc, &current, None).unwrap();

        assert_eq!(payload.running.len(), 1);
        assert_eq!(payload.pending.len(), 1);
        assert_eq!(
            payload.running[0].operation,
            agent_doc_queue::queue_sync_payload::QueueSyncOperation::Wait
        );
        assert_eq!(
            payload.pending[0].operation,
            agent_doc_queue::queue_sync_payload::QueueSyncOperation::Dispatch
        );
        assert_eq!(
            payload.pending[0].execution_mode,
            agent_doc_queue::queue_sync_payload::QueueExecutionMode::SubagentDispatch
        );
    }

    #[test]
    fn sync_routes_named_backlog_before_applying_legacy_mirror() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:run id=triage -->\n<!-- /agent:run -->\n",
            "<!-- agent:run id=build -->\n<!-- /agent:run -->\n",
            "<!-- agent:backlog queue=build -->\n",
            "- [ ] [#compile] compile release\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:backlog queue=append -->\n",
            "- [ ] [#classify] classify incident\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        sync_with_effects(&FakeEffects::default(), &doc)
            .expect("explicit routing and the legacy mirror should compose");

        let synced = std::fs::read_to_string(&doc).unwrap();
        let components = agent_doc_element::element::parse(&synced).unwrap();
        let queues = agent_doc_queue::queue_set::QueueSet::parse(&synced, &components).unwrap();
        let triage = queues.block("triage").unwrap().component.content(&synced);
        let build = queues.block("build").unwrap().component.content(&synced);
        assert!(triage.contains("do [#classify]"), "{synced}");
        assert!(!triage.contains("do [#compile]"), "{synced}");
        assert!(build.contains("do [#compile]"), "{synced}");
        assert!(!build.contains("do [#classify]"), "{synced}");
    }

    #[test]
    fn sync_accepts_enqueue_marker_without_queue_attr() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: false\n---\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#alpha] :inbox_tray: add me\n",
            "- [ ] [#beta] leave me alone\n",
            "- [/] [#gated] /enqueue blocked\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        sync_with_effects(&effects, &doc).expect("enqueue marker should append to queue");
        let result = std::fs::read_to_string(&doc).unwrap();

        assert!(
            result.contains("- ### 📥 do [#alpha]"),
            "marked item should be queued with pending lifecycle state:\n{result}"
        );
        assert!(
            !result.contains("- do [#beta]"),
            "unmarked item must not be queued:\n{result}"
        );
        assert!(
            !result.contains("- do [#gated]"),
            "gated marker must not be queued:\n{result}"
        );
    }

    #[test]
    fn consume_strikes_multiple_answered_free_text_heads() {
        // #multi-head-consume-one-per-finalize: a single turn answered two
        // free-text heads; `queue consume --count 2` drains both stragglers
        // deterministically while leaving the trailing id-backed head intact.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: head one\n\nDone.\n",
            "### Re: head two\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- head one free text\n",
            "- head two free text\n",
            "- do [#keepme]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        consume_with_options(&effects, &doc, 2, ConsumeOptions { force_disk: true })
            .expect("consume two answered free-text heads");
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("~head one free text~"),
            "head one must be struck:\n{result}"
        );
        assert!(
            result.contains("~head two free text~"),
            "head two must be struck:\n{result}"
        );
        assert!(
            result.contains("- do [#keepme]"),
            "trailing id-backed head must be preserved:\n{result}"
        );
    }

    #[test]
    fn consume_stops_at_id_backed_head_after_striking_free_text() {
        // count overruns the free-text run: strike the one free-text head, then
        // stop cleanly at the id-backed head instead of desyncing it.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: only free\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- only free head\n",
            "- do [#keepme]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        consume_with_options(&effects, &doc, 5, ConsumeOptions { force_disk: true })
            .expect("consume should stop at the id-backed head");
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("~only free head~"),
            "free head struck:\n{result}"
        );
        assert!(
            result.contains("- do [#keepme]"),
            "id-backed head preserved:\n{result}"
        );
    }

    #[test]
    fn consume_treats_bare_bracket_id_head_as_id_backed() {
        // Regression: a bare `[#id]` head (no `do` prefix) must be classified
        // id-backed via topic_resolves_to_exact_id, not struck as free text.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- [#admin-recover]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        let err = consume(&effects, &doc, 1).unwrap_err();
        assert!(
            err.to_string().contains("id-backed"),
            "a bare [#id] head must be refused, not struck: {err}"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- [#admin-recover]") && !result.contains("~[#admin-recover]~"),
            "the id-backed head must be left intact:\n{result}"
        );
    }

    #[test]
    fn consume_treats_bare_hash_id_without_open_work_as_free_text() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- #unknown-preset\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#different-work] still open\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        consume(&effects, &doc, 1).expect("an unowned bare #id is a consumable free-text head");
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- ~#unknown-preset~"),
            "the bare hash head must be struck instead of refused as id-backed:\n{result}"
        );
    }

    #[test]
    fn consume_bails_on_leading_id_backed_head() {
        // An id-backed head must be reaped via --done, never struck blind here.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#someid]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        let err = consume(&effects, &doc, 1).unwrap_err();
        assert!(
            err.to_string().contains("id-backed"),
            "should refuse a leading id-backed head: {err}"
        );
    }

    fn write_claim_projection_doc(root: &Path, body: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("claim-runtime.md");
        let content = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:queue go -->\n{body}<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn write_named_claim_projection_doc(root: &Path, body: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("claim-runtime.md");
        let content = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:run id=\"main\" subagents go -->\n{body}<!-- /agent:run -->\n"
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// The 2026-10-26 `tasks/agent-doc/agent-doc-bugs.md` shape: an immediate
    /// `main` run queue followed by an hourly `issues` loop that displays
    /// copies of the same work.
    fn two_queue_doc(main: &str, issues: &str) -> String {
        format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             ## Queue: Main\n<!-- agent:run id=\"main\" subagents priority go -->\n{main}<!-- /agent:run -->\n\n\
             ## Run: Issues\n<!-- agent:loop id=issues interval=1h priority -->\n{issues}<!-- /agent:loop -->\n"
        )
    }

    fn write_two_queue_doc(root: &Path, main: &str, issues: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("mirror-markers.md");
        let content = two_queue_doc(main, issues);
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// `#queuemirrormarkers` cases 1-3. A claim is keyed by work identity, so
    /// every queue that displays the identity shows the ledger's authoritative
    /// attempt; a copy with no claim, receipt, or completion cell is pending.
    #[test]
    fn claim_projection_reaches_every_queue_displaying_the_identity() {
        let dir = tempfile::tempdir().unwrap();
        let onboarding = "We need to work on making agent-doc easy to onboard.";
        let doc = write_two_queue_doc(
            dir.path(),
            "- 📥 do [#layoutunprovenliveverify]\n\
             - ~~release + publish ⟦effect:1⟧~~\n\
             - 📥 release + publish ⟦effect:2⟧\n",
            &format!(
                "- 🚧 [#subagent:layout_liveverify#1] do [#layoutunprovenliveverify]\n\
                 - ☑️ [#subagent:release_publish_patch#3] release + publish\n\
                 - 🚧 {onboarding}\n"
            ),
        );
        // Generation 1 expires; the coordinator re-dispatches generation 2 from
        // the main queue.
        {
            let _clock = crate::queue_claim::pin_claim_clock_for_current_thread(1_000);
            crate::queue_claim::claim(
                &doc,
                "do [#layoutunprovenliveverify]",
                "subagent:layout_liveverify",
                60,
            )
            .unwrap();
        }
        let _clock = crate::queue_claim::pin_claim_clock_for_current_thread(2_000);
        let (outcome, claim) = crate::queue_claim::claim(
            &doc,
            "do [#layoutunprovenliveverify]",
            "subagent:layout_liveverify",
            3_600,
        )
        .unwrap();
        assert_eq!(
            outcome,
            agent_doc_queue::queue_claim::ClaimOutcome::Reassigned
        );
        assert_eq!(claim.generation, 2);

        let current = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert!(projection.changed);
        assert_eq!(
            projection.target_content,
            two_queue_doc(
                "- 🟡 [#subagent:layout_liveverify#2] do [#layoutunprovenliveverify]\n\
                 - ~~release + publish ⟦effect:1⟧~~\n\
                 - 📥 release + publish ⟦effect:2⟧\n",
                &format!(
                    // Case 1: the loop copy shows the live generation, not the
                    // expired #1. Case 2: the reported row is terminal document
                    // authority even after its attempt is gone. Case 3: a `🚧`
                    // with no worker binding and no in-session selection is not
                    // a lifecycle state.
                    "- 🟡 [#subagent:layout_liveverify#2] do [#layoutunprovenliveverify]\n\
                     - ☑️ [#subagent:release_publish_patch#3] release + publish\n\
                     - 📥 {onboarding}\n"
                ),
            ),
        );
        let settled =
            derive_claim_runtime_projection(&doc, &projection.target_content, None).unwrap();
        assert!(!settled.changed, "the projection is idempotent");
    }

    /// `#queuemirrormarkers`: releasing or ending an attempt clears it from
    /// every queue, and a sibling queue's struck row (an `agent:loop` keeps its
    /// pass-owned struck rows for restore) is never reopened by another
    /// queue's live claim.
    #[test]
    fn claim_release_clears_every_queue_and_never_reopens_a_sibling_struck_row() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_two_queue_doc(
            dir.path(),
            "- do [#jb263]\n",
            "- do [#jb263]\n- ~~do [#jb263]~~\n",
        );
        crate::queue_claim::claim(&doc, "#jb263", "subagent:jb263_feed_verify", 3_600).unwrap();
        let current = std::fs::read_to_string(&doc).unwrap();
        let claimed = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert_eq!(
            claimed.target_content,
            two_queue_doc(
                "- 🟡 [#subagent:jb263_feed_verify#1] do [#jb263]\n",
                "- 🟡 [#subagent:jb263_feed_verify#1] do [#jb263]\n- ~~do [#jb263]~~\n",
            ),
        );

        crate::queue_claim::release(&doc, "#jb263").unwrap();
        let released =
            derive_claim_runtime_projection(&doc, &claimed.target_content, None).unwrap();
        assert_eq!(
            released.target_content,
            two_queue_doc(
                "- 📥 do [#jb263]\n",
                "- 📥 do [#jb263]\n- ~~do [#jb263]~~\n"
            ),
        );
    }

    /// Preflight projects its selected queue with pass-local evidence and asks
    /// for the siblings only; the selected queue's bytes stay its own.
    #[test]
    fn sibling_scope_leaves_the_projected_queue_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_two_queue_doc(dir.path(), "- 🚧 do [#a]\n", "- 🚧 do [#a]\n");
        let current = std::fs::read_to_string(&doc).unwrap();
        let selected = vec!["do [#a]".to_string()];
        let projection = derive_claim_runtime_projection_scoped(
            &doc,
            &current,
            None,
            ClaimProjectionScope::SiblingsOf {
                projected_queue_id: "main",
                selected_heads: &selected,
            },
        )
        .unwrap();
        assert!(
            !projection.changed,
            "a sibling copy of the pass's selected head keeps the same 🚧"
        );
        let projection = derive_claim_runtime_projection_scoped(
            &doc,
            &current,
            None,
            ClaimProjectionScope::SiblingsOf {
                projected_queue_id: "main",
                selected_heads: &[],
            },
        )
        .unwrap();
        assert_eq!(
            projection.target_content,
            two_queue_doc("- 🚧 do [#a]\n", "- 📥 do [#a]\n")
        );
    }

    #[test]
    fn claim_controller_repairs_torn_duplicate_owner_before_projection_guard() {
        let dir = tempfile::tempdir().unwrap();
        let torn_item = "Several of this queue's items were in a ❔ state. Now the incorrect 📥 state. They should be in the ☑️ state. Fix agent-doc causes.";
        let next_item = "sdk demo follow-up";
        let body = format!(
            "- 🟡 [#subagent:queue-state-fix#3] [#subagent:queue-state-fix#3📥 {torn_item}\n- 📥 {next_item}\n"
        );
        let doc = write_claim_projection_doc(dir.path(), &body);
        crate::queue_claim::claim(&doc, next_item, "subagent:sdk-demo", 600).unwrap();

        let current = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &current, None)
            .expect("controller projection must repair the proven torn duplicate owner");

        assert!(projection.changed);
        assert!(
            projection
                .target_content
                .contains(&format!("- 📥 {torn_item}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains(&format!("- 🟡 [#subagent:sdk-demo#1] {next_item}\n")),
            "{}",
            projection.target_content
        );
    }

    #[test]
    fn claim_start_report_and_release_project_the_complete_visible_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            "- 🚧 inline coordinator work\n- dispatched worker work\n",
        );
        crate::queue_claim::claim(&doc, "dispatched worker work", "subagent:worker", 600).unwrap();

        let effects = FakeEffects::default();
        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let claimed = std::fs::read_to_string(&doc).unwrap();
        assert!(
            claimed.contains("- 📥 inline coordinator work"),
            "{claimed}"
        );
        assert!(
            claimed.contains("- 🟡 [#subagent:worker#1] dispatched worker work"),
            "{claimed}"
        );
        let claimed_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            claimed_snapshot.contains("- 🟡 [#subagent:worker#1] dispatched worker work"),
            "{claimed_snapshot}"
        );

        crate::queue_claim::start_attempt(
            &doc,
            "dispatched worker work",
            "subagent:worker",
            "worker:runtime-projection",
            600,
            1,
        )
        .unwrap();
        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let running = std::fs::read_to_string(&doc).unwrap();
        assert!(
            running.contains("- 🚧 [#subagent:worker#1] dispatched worker work"),
            "{running}"
        );

        let reported =
            crate::queue_claim::report_attempt(&doc, "dispatched worker work", Some(1)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported, "test prose result").unwrap();
        let drift = claim_reports_with_effects(&effects, &doc).unwrap();
        assert_eq!(drift.len(), 1);
        assert_eq!(drift[0].visible_projection_state, "out_of_sync");
        assert_eq!(drift[0].expected_visible_marker, "☑️");
        assert_eq!(drift[0].observed_visible_markers, ["🚧"]);
        assert_eq!(
            drift[0].next_action_argv,
            Some(vec![
                "agent-doc".to_string(),
                "queue".to_string(),
                "repair-projection".to_string(),
                doc.to_string_lossy().into_owned(),
            ]),
        );
        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let reported = std::fs::read_to_string(&doc).unwrap();
        assert!(
            reported.contains("- ☑️ [#subagent:worker#1] dispatched worker work"),
            "{reported}"
        );
        let synchronized = claim_reports_with_effects(&effects, &doc).unwrap();
        assert_eq!(synchronized[0].visible_projection_state, "synchronized");
        // `#reportedcloseout`: a synchronized reported attempt is closeout
        // debt, so its next action is the first closeout step, never empty.
        let closeout = synchronized[0]
            .reported_closeout
            .as_ref()
            .expect("reported attempt carries its closeout");
        assert_eq!(
            synchronized[0].next_action_argv.as_deref(),
            closeout.next_action_argv(),
        );
        assert_eq!(
            &synchronized[0].next_action_argv.as_ref().unwrap()[..3],
            ["agent-doc", "queue", "consume"],
            "{closeout:#?}"
        );

        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            "dispatched worker work",
            1,
            "worker response",
        )
        .unwrap();
        let released = crate::claim_release_receipt::release_attempt(
            &doc,
            "dispatched worker work",
            crate::claim_release_receipt::ReleaseKind::Reported,
            Some(1),
        )
        .unwrap()
        .unwrap();
        project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap();
        let released_projection = std::fs::read_to_string(&doc).unwrap();
        assert!(
            released_projection.contains("- 📥 inline coordinator work"),
            "{released_projection}"
        );
        assert!(
            released_projection.contains("- ☑️ [#subagent:worker#1] dispatched worker work")
                && !released_projection.contains("- 🟡 dispatched worker work"),
            "{released_projection}"
        );
        let released_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            released_snapshot.contains("- 📥 inline coordinator work")
                && released_snapshot.contains("- ☑️ [#subagent:worker#1] dispatched worker work")
                && !released_snapshot.contains("- 🟡 dispatched worker work"),
            "{released_snapshot}"
        );
        assert_eq!(released.item_text, "dispatched worker work");
    }

    /// `#markdrift`: the turn reconciles a drifted marker without
    /// `repair-projection` and without `--force-disk`. A reported attempt
    /// paints `☑️`. A running attempt whose owner session ended, or whose
    /// harness reported the worker stopped, paints `⚠️` and stays `Running`.
    /// A live owner keeps `🚧` even when its heartbeat is old.
    #[test]
    fn reconcile_paints_reported_and_stopped_workers_without_leaving_running() {
        use agent_doc_queue::queue_claim::{
            ClaimOwnerLiveness, ClaimOwnerSession, QueueClaimState, QueueWorkerFreeze,
        };

        let effects = FakeEffects::default();
        let now = crate::queue_claim::claim_clock_now_secs();

        let reported_dir = tempfile::tempdir().unwrap();
        let reported = write_claim_projection_doc(reported_dir.path(), "- 🚧 finish the report\n");
        crate::queue_claim::claim(&reported, "finish the report", "subagent:worker", 3_600)
            .unwrap();
        crate::queue_claim::start_attempt(
            &reported,
            "finish the report",
            "subagent:worker",
            "worker-reported",
            3_600,
            1,
        )
        .unwrap();
        crate::queue_claim::report_attempt(&reported, "finish the report", Some(1)).unwrap();
        let before = crate::queue_claim::claim_reports_for_content(
            &reported,
            &std::fs::read_to_string(&reported).unwrap(),
        )
        .unwrap();
        assert_eq!(before[0].visible_projection_state, "out_of_sync");
        assert_eq!(before[0].expected_visible_marker, "☑️");
        assert_eq!(before[0].observed_visible_markers, ["🚧"]);
        assert!(reconcile_drifted_claim_markers(&effects, &reported).unwrap());
        let reported_text = std::fs::read_to_string(&reported).unwrap();
        assert!(
            reported_text.contains("- ☑️ [#subagent:worker#1] finish the report"),
            "{reported_text}"
        );
        assert!(!reported_text.contains('🚧'), "{reported_text}");
        let reported_claim = crate::queue_claim::load_ledger(&reported).unwrap().claims;
        assert_eq!(reported_claim[0].state, QueueClaimState::Reported);
        assert!(!reconcile_drifted_claim_markers(&effects, &reported).unwrap());

        let ended_dir = tempfile::tempdir().unwrap();
        let ended = write_claim_projection_doc(ended_dir.path(), "- 🚧 keep the head\n");
        crate::queue_claim::claim(&ended, "keep the head", "subagent:worker", 3_600).unwrap();
        crate::queue_claim::start_attempt(
            &ended,
            "keep the head",
            "subagent:worker",
            "worker-ended",
            3_600,
            1,
        )
        .unwrap();
        let mut ledger = crate::queue_claim::load_ledger(&ended).unwrap();
        ledger.claims[0].expires_at_secs = now.saturating_add(86_400);
        ledger.claims[0].owner_session = Some(ClaimOwnerSession {
            harness: Some("grok".to_string()),
            session_id: Some("ended-session".to_string()),
            pane: Some("%markdrift".to_string()),
            pid: Some(0),
        });
        crate::queue_claim::store_ledger_for_test(&ended, &ledger).unwrap();
        let ended_before = crate::queue_claim::claim_reports_for_content(
            &ended,
            &std::fs::read_to_string(&ended).unwrap(),
        )
        .unwrap();
        assert_eq!(ended_before[0].owner_session_state, "ended");
        assert_eq!(ended_before[0].expected_visible_marker, "⚠️");
        assert_eq!(ended_before[0].observed_visible_markers, ["🚧"]);
        assert_ne!(ended_before[0].expected_visible_marker, "⚠️🚧");
        assert!(reconcile_drifted_claim_markers(&effects, &ended).unwrap());
        let ended_text = std::fs::read_to_string(&ended).unwrap();
        assert!(
            ended_text.contains("- ⚠️ [#subagent:worker#1] keep the head"),
            "{ended_text}"
        );
        assert!(!ended_text.contains('🚧'), "{ended_text}");
        let ended_claim = crate::queue_claim::load_ledger(&ended)
            .unwrap()
            .claims
            .remove(0);
        assert_eq!(ended_claim.state, QueueClaimState::Running);
        assert!(ended_claim.blocks_dispatch(now));
        assert_eq!(
            crate::queue_claim::claim_owner_liveness(&ended, &ended_claim),
            ClaimOwnerLiveness::Ended(
                agent_doc_queue::queue_claim::OwnerSessionEndReason::OwnerProcessExited
            )
        );

        let frozen_dir = tempfile::tempdir().unwrap();
        let frozen = write_claim_projection_doc(frozen_dir.path(), "- 🚧 harness stopped\n");
        crate::queue_claim::claim(&frozen, "harness stopped", "subagent:worker", 3_600).unwrap();
        crate::queue_claim::start_attempt(
            &frozen,
            "harness stopped",
            "subagent:worker",
            "worker-frozen",
            3_600,
            1,
        )
        .unwrap();
        let mut ledger = crate::queue_claim::load_ledger(&frozen).unwrap();
        ledger.claims[0].expires_at_secs = now.saturating_add(86_400);
        let mut owner = crate::queue_claim::current_owner_session().unwrap_or_default();
        owner.pid = Some(std::process::id());
        ledger.claims[0].owner_session = Some(owner);
        ledger.claims[0].frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: now,
            reason: "harness reported stopped".to_string(),
            abandoned: false,
        });
        crate::queue_claim::store_ledger_for_test(&frozen, &ledger).unwrap();
        assert!(reconcile_drifted_claim_markers(&effects, &frozen).unwrap());
        let frozen_text = std::fs::read_to_string(&frozen).unwrap();
        assert!(
            frozen_text.contains("- ⚠️ [#subagent:worker#1] harness stopped"),
            "{frozen_text}"
        );
        assert!(!frozen_text.contains('🚧'), "{frozen_text}");
        assert_eq!(
            crate::queue_claim::load_ledger(&frozen).unwrap().claims[0].state,
            QueueClaimState::Running
        );

        let live_dir = tempfile::tempdir().unwrap();
        let live = write_claim_projection_doc(live_dir.path(), "- 🚧 still working\n");
        crate::queue_claim::claim(&live, "still working", "subagent:worker", 3_600).unwrap();
        crate::queue_claim::start_attempt(
            &live,
            "still working",
            "subagent:worker",
            "worker-live",
            3_600,
            1,
        )
        .unwrap();
        let mut ledger = crate::queue_claim::load_ledger(&live).unwrap();
        ledger.claims[0].expires_at_secs = now.saturating_add(86_400);
        ledger.claims[0].heartbeat_at_secs = Some(1);
        let mut owner = crate::queue_claim::current_owner_session().unwrap_or_default();
        owner.pid = Some(std::process::id());
        ledger.claims[0].owner_session = Some(owner);
        crate::queue_claim::store_ledger_for_test(&live, &ledger).unwrap();
        let live_before = crate::queue_claim::claim_reports_for_content(
            &live,
            &std::fs::read_to_string(&live).unwrap(),
        )
        .unwrap();
        assert_eq!(live_before[0].owner_session_state, "live");
        assert_eq!(live_before[0].expected_visible_marker, "🚧");
        assert_eq!(live_before[0].observed_visible_markers, ["🚧"]);
        assert!(!reconcile_drifted_claim_markers(&effects, &live).unwrap());
        let live_text = std::fs::read_to_string(&live).unwrap();
        assert!(live_text.contains("- 🚧 still working"), "{live_text}");
    }

    /// `#reportowedmarker`: haiven-dev `sdk-dev.md` (2026-12-02) painted `🚧`
    /// on workers whose end-freeze had already recorded a hand-back, so the
    /// queue showed more running markers than live subagents. An earlier
    /// `subagent:jwtq#1` (2026-11-24) was painted `⚠️` for the same debt.
    /// The claim stays `Running`. The row must expect and paint `☑️`, and
    /// one reconcile must converge.
    #[test]
    fn reportowedmarker_ended_hand_back_row_repaints_report_owed_and_converges() {
        use agent_doc_queue::queue_claim::QueueClaimState;

        const ROW: &str = "Why do we store the credentials? I thought we were using JWT.";
        let effects = FakeEffects::default();
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(dir.path(), &format!("- {ROW}\n"));
        crate::queue_claim::claim(&doc, ROW, "subagent:jwtq", 3_600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            ROW,
            "subagent:jwtq",
            "a1fc83b2b11ed7537",
            3_600,
            1,
        )
        .unwrap();
        let mut ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        let mut owner = crate::queue_claim::current_owner_session().unwrap_or_default();
        owner.pid = Some(std::process::id());
        ledger.claims[0].owner_session = Some(owner);
        crate::queue_claim::store_ledger_for_test(&doc, &ledger).unwrap();
        let reason = agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
            "I answered #930's question from the code and the ADRs. Short version: game credentials are JWTs, and we do not store the token itself. **Summary**: answered.",
        ));
        let frozen = crate::queue_claim::freeze_attempt(&doc, ROW, Some(1), &reason).unwrap();
        assert_eq!(frozen.state, QueueClaimState::Running);
        assert!(frozen.ended_hand_back_owed().is_some(), "{frozen:#?}");

        // The live sdk-dev row: painted lost.
        let content = std::fs::read_to_string(&doc).unwrap();
        let lost_row = content.replace(
            &format!("- {ROW}"),
            &format!("- ⚠️ [#subagent:jwtq#1] {ROW}"),
        );
        assert_ne!(lost_row, content);
        std::fs::write(&doc, &lost_row).unwrap();

        let before = crate::queue_claim::claim_reports_for_content(&doc, &lost_row).unwrap();
        assert_eq!(before[0].owner_session_state, "live");
        assert_eq!(before[0].expected_visible_marker, "☑️");
        assert_eq!(before[0].observed_visible_markers, ["⚠️"]);
        assert_eq!(before[0].visible_projection_state, "out_of_sync");

        assert!(reconcile_drifted_claim_markers(&effects, &doc).unwrap());
        let text = std::fs::read_to_string(&doc).unwrap();
        assert!(
            text.contains(&format!("- ☑️ [#subagent:jwtq#1] {ROW}")),
            "{text}"
        );
        assert!(!text.contains("🚧"), "{text}");
        assert!(!text.contains("⚠️"), "{text}");
        let after = crate::queue_claim::claim_reports_for_content(&doc, &text).unwrap();
        assert_eq!(after[0].visible_projection_state, "synchronized");
        assert_eq!(after[0].expected_visible_marker, "☑️");

        // Converged: the invariant's expected marker is the painted one, and
        // a second reconcile has nothing to repaint. A leftover `🚧` is drift.
        let claim = crate::queue_claim::load_ledger(&doc)
            .unwrap()
            .claims
            .remove(0);
        assert_eq!(claim.state, QueueClaimState::Running);
        assert!(claim.blocks_dispatch(crate::queue_claim::claim_clock_now_secs()));
        assert!(
            agent_doc_queue::queue_claim::diagnose_lifecycle_for_owner(
                &claim,
                Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Reported),
                crate::queue_claim::claim_clock_now_secs(),
                agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
                |claim| crate::queue_claim::claim_owner_liveness(&doc, claim),
            )
            .is_none()
        );
        assert!(
            agent_doc_queue::queue_claim::diagnose_lifecycle_for_owner(
                &claim,
                Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Running),
                crate::queue_claim::claim_clock_now_secs(),
                agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
                |claim| crate::queue_claim::claim_owner_liveness(&doc, claim),
            )
            .is_some()
        );
        assert!(!reconcile_drifted_claim_markers(&effects, &doc).unwrap());
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), text);
    }

    /// Grok consumes tokenized steering inside the same passive turn. If that
    /// turn releases a never-started claim, the ledger and pool are already
    /// free before the next plan. Reconciliation must therefore remove the
    /// orphan exact-attempt projection while preserving unrelated blockers.
    #[test]
    fn grok_steering_reconciles_released_unstarted_claim_without_touching_blockers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("grok-claim-runtime.md");
        let content = concat!(
            "---\n",
            "session: sid\n",
            "agent: grok\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "<!-- agent:queue go -->\n",
            "- 🟡 [#subagent:sample-release-cleanup#6] do [#sample-release-cleanup]\n",
            "- ⛔ ⟦blocked by gate-a⟧ do [#blocked-a]\n",
            "- ⛔ ⟦blocked by gate-b⟧ do [#blocked-b]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:todo -->\n",
            "- [ ] [#gate-a] prerequisite a\n",
            "- [ ] [#gate-b] prerequisite b\n",
            "<!-- /agent:todo -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#blocked-a] after=#gate-a blocked a\n",
            "- [ ] [#blocked-b] after=#gate-b blocked b\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let effects = FakeEffects::default();

        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        assert!(reconcile_drifted_claim_markers(&effects, &doc).unwrap());

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains("- 📥 do [#sample-release-cleanup]\n"),
            "{repaired}"
        );
        assert!(!repaired.contains("sample-release-cleanup#6"), "{repaired}");
        assert!(
            repaired.contains("⛔ ⟦blocked by gate-a⟧ do [#blocked-a]"),
            "{repaired}"
        );
        assert!(
            repaired.contains("⛔ ⟦blocked by gate-b⟧ do [#blocked-b]"),
            "{repaired}"
        );
        assert_eq!(repaired.matches("⛔").count(), 2, "{repaired}");
        assert!(
            !reconcile_drifted_claim_markers(&effects, &doc).unwrap(),
            "the repaired Grok lifecycle projection is idempotent"
        );
    }

    #[test]
    fn failed_claim_projection_rolls_back_admission_before_spawn_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(dir.path(), "- dispatch me\n");
        let effects = FakeEffects::default();
        effects.reject_convergence.set(true);

        let error = claim_with_runtime_projection(
            &effects,
            &doc,
            "dispatch me",
            "subagent:projection-refused",
            600,
        )
        .unwrap_err();

        assert!(
            format!("{error:#}").contains("no worker may be spawned"),
            "{error:#}"
        );
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "a failed visible projection must not strand a durable claim"
        );
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("- dispatch me\n"),
            "the row remains visibly unclaimed"
        );
    }

    #[test]
    fn claim_and_clean_requeue_ignore_unrelated_lifecycle_projection_drift() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            "- dispatch me\n- 🚧 unrelated historical drift\n",
        );
        let effects = FakeEffects::default();
        *effects.required_preserved_line.borrow_mut() =
            Some("- 🚧 unrelated historical drift".to_string());

        let (_, claim) = claim_with_runtime_projection(
            &effects,
            &doc,
            "dispatch me",
            "subagent:target-scoped",
            600,
        )
        .expect("unrelated drift cannot veto target admission");
        let claimed = std::fs::read_to_string(&doc).unwrap();
        assert!(
            claimed.contains("- 🟡 [#subagent:target-scoped#1] dispatch me\n"),
            "{claimed}"
        );
        assert!(
            claimed.contains("- 🚧 unrelated historical drift\n"),
            "{claimed}"
        );

        crate::claim_release_receipt::release_attempt(
            &doc,
            &claim.item_text,
            crate::claim_release_receipt::ReleaseKind::Requeue,
            Some(claim.generation),
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, &claim.item_text, true)
            .expect("unrelated drift cannot veto clean requeue projection");
        let released = std::fs::read_to_string(&doc).unwrap();
        assert!(released.contains("- 📥 dispatch me\n"), "{released}");
        assert!(
            released.contains("- 🚧 unrelated historical drift\n"),
            "{released}"
        );
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
    }

    /// `#compositepreset`: sdk-dev 2026-12-19, haiven-sdk PR 533. A leaf
    /// `#address-adversarial-push` (authored `#address |> #adversarial |
    /// #push`) was struck `🗑️` on a prose hand-back that did no work, named no
    /// final state and carried no address receipt, while an AXES review
    /// comment on that head was still unaddressed. Read by name, the
    /// composite declared no final states and no address run, so the gate
    /// reported it. It must hold the row exactly as the written chain does.
    #[test]
    fn a_composite_address_preset_leaf_does_not_complete_on_a_no_work_hand_back() {
        let presets = concat!(
            "---\npresets:\n",
            "  '#address': 'Address every actionable review item on the current head.'\n",
            "  '#adversarial': |-\n",
            "    /goal Make the local work review-clean. Your final message must begin with exactly one of these lines:\n",
            "    - `REVIEW-CLEAN worktree=<path>`\n",
            "    - `BLOCKED <reason>`\n",
            "  '#push': 'Commit and push.'\n",
            "  '#address-adversarial-push': '#address |> #adversarial | #push'\n",
            "---\n",
        );
        let hand_back = "**Summary**\n\nRechecked the pull request and the retained fix. \
             The existing gate row remains the single resume gate. There are zero review threads.\n\n\
             **Action items**\n\nNone new.";
        for leaf in [
            "#address-adversarial-push",
            "#address |> #adversarial | #push",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let url = "https://github.com/sample-org/sample-repo/pull/533";
            let item = format!("{url}: {leaf}");
            let doc =
                write_named_claim_projection_doc(dir.path(), &format!("- ### {url}\n  - {leaf}\n"));
            std::fs::write(dir.path().join(".agent-doc/project.md"), presets).unwrap();
            let effects = FakeEffects::default();
            let (_, claim) =
                claim_with_runtime_projection(&effects, &doc, &item, "subagent:revisit", 600)
                    .unwrap();
            crate::queue_claim::start_attempt(
                &doc,
                &item,
                "subagent:revisit",
                "worker:revisit",
                600,
                claim.generation,
            )
            .unwrap();
            project_claim_item_runtime_state_with_effects(&effects, &doc, &item, false).unwrap();
            let running = std::fs::read_to_string(&doc).unwrap();
            let requeued = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
                &doc,
                &running,
                &item,
                Some(claim.generation),
                hand_back,
            )
            .unwrap()
            .unwrap_or_else(|| panic!("{leaf}: a no-work hand-back must not complete the row"));
            assert_eq!(requeued.final_states, ["REVIEW-CLEAN", "BLOCKED"], "{leaf}");
            assert!(requeued.address_fix_pending, "{leaf}");
            let retained = crate::goal_loop_handoff::load(&doc).unwrap();
            assert_eq!(
                retained.latest_for(&claim.identity).unwrap().response,
                hand_back,
                "{leaf}"
            );
            let offered =
                crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &running)
                    .unwrap();
            assert_eq!(
                offered.len(),
                1,
                "{leaf}: the same row stays dispatchable: {offered:?}"
            );
        }
    }

    /// `#compositepreset` + `#addressproof`: a composite leaf such as
    /// `#address-adversarial-push` (authored `#address |> #adversarial |
    /// #push`) got the address receipt and final-state checks, but the remote
    /// before/after proof still looked for a literal `#address` token. A
    /// hand-back with a receipt and a final state, and no observed effect on
    /// the pull request, completed the composite row while the written chain
    /// stayed open. Both must stay open with the effect unproven.
    #[test]
    fn a_composite_address_leaf_with_no_remote_effect_stays_unproven() {
        let presets = concat!(
            "---\npresets:\n",
            "  '#address': 'Address every actionable review item on the current head.'\n",
            "  '#adversarial': |-\n",
            "    /goal Make the local work review-clean. Your final message must begin with exactly one of these lines:\n",
            "    - `REVIEW-CLEAN worktree=<path>`\n",
            "    - `BLOCKED <reason>`\n",
            "  '#push': 'Commit and push.'\n",
            "  '#address-adversarial-push': '#address |> #adversarial | #push'\n",
            "---\n",
        );
        let hand_back = "REVIEW-CLEAN worktree=/tmp/agent-doc-worktrees/sample/agent-doc\n\
             NO-WRITTEN-FIX head=fa3a3f449986d565f21aeb6e0f792323bc8d1d58\n\
             INLINE-THREADS-LOADED 0 head=fa3a3f449986d565f21aeb6e0f792323bc8d1d58";
        for leaf in [
            "#address |> #adversarial | #push",
            "#address-adversarial-push",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let url = "https://github.com/sample-org/sample-repo/pull/533";
            let item = format!("{url}: {leaf}");
            let doc =
                write_named_claim_projection_doc(dir.path(), &format!("- ### {url}\n  - {leaf}\n"));
            std::fs::write(dir.path().join(".agent-doc/project.md"), presets).unwrap();
            let effects = FakeEffects::default();
            let (_, claim) =
                claim_with_runtime_projection(&effects, &doc, &item, "subagent:effect", 600)
                    .unwrap();
            crate::queue_claim::start_attempt(
                &doc,
                &item,
                "subagent:effect",
                "worker:effect",
                600,
                claim.generation,
            )
            .unwrap();
            project_claim_item_runtime_state_with_effects(&effects, &doc, &item, false).unwrap();
            let running = std::fs::read_to_string(&doc).unwrap();
            let requeued = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
                &doc,
                &running,
                &item,
                Some(claim.generation),
                hand_back,
            )
            .unwrap()
            .unwrap_or_else(|| {
                panic!("{leaf}: a hand-back with no observed remote effect must not complete")
            });
            assert!(
                requeued.address_effect_unproven,
                "{leaf}: the address effect on the pull request is unproven"
            );
            assert!(!requeued.address_fix_pending, "{leaf}: the receipt landed");
        }
    }

    #[test]
    fn missing_address_receipt_keeps_the_exact_attempt_and_retains_handback() {
        use agent_doc_queue::address_completion_proof::{AddressObservation, ForcedObservation};

        let dir = tempfile::tempdir().unwrap();
        let url = "https://github.com/sample-org/sample-repo/pull/11";
        let item = format!("{url}: #address");
        let doc =
            write_named_claim_projection_doc(dir.path(), &format!("- ### {url}\n  - #address\n"));
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            "---\npresets:\n  '#address': 'Address every actionable review item on the current head.'\n---\n",
        )
        .unwrap();
        let effects = FakeEffects::default();
        let (_, claim) =
            claim_with_runtime_projection(&effects, &doc, &item, "subagent:first", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            &item,
            "subagent:first",
            "worker:first",
            600,
            claim.generation,
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, &item, false).unwrap();
        let running = std::fs::read_to_string(&doc).unwrap();
        let _observation = ForcedObservation::install(AddressObservation::MissingBaseline);
        let handback = "NO-WRITTEN-FIX head=abc123";
        let error = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
            &doc,
            &running,
            &item,
            Some(claim.generation),
            handback,
        )
        .unwrap_err();
        assert!(error.to_string().contains("address effect is unknown"));
        let retained = crate::goal_loop_handoff::load(&doc).unwrap();
        let retained = retained.latest_for(&claim.identity).unwrap();
        assert_eq!(retained.response, handback);
        assert_eq!(retained.generation, claim.generation);
        assert!(retained.address_effect_unknown);
        assert!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .is_empty()
        );
        assert!(
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &running)
                .unwrap()
                .is_empty()
        );
    }

    fn git_repo_with_pushed_ref(dir: &Path) -> (std::path::PathBuf, String) {
        let repo = dir.join("pushed-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "fix review"]);
        git(&["branch", "pushed"]);
        let sha = git(&["rev-parse", "HEAD"]);
        (repo, sha)
    }

    /// sdk-dev 2026-12-03, frontend #908 `[#q-2075d94eb69b]`: the worker of a
    /// later generation pushed the pull request, the coordinator verified the
    /// push, yet every report read "address effect is unknown" and the only
    /// close left was `queue fail` (`#pushedaddresseffect`). A verified
    /// `pushed` receipt of this exact generation now proves the effect, and a
    /// report without one names the evidence and the command that records it.
    #[test]
    fn a_verified_push_of_this_generation_proves_an_unknown_address_effect() {
        use agent_doc_queue::address_completion_proof::{AddressObservation, ForcedObservation};

        let dir = tempfile::tempdir().unwrap();
        let url = "https://github.com/sample-org/sample-repo/pull/908";
        let item = format!("{url}: #address");
        let doc =
            write_named_claim_projection_doc(dir.path(), &format!("- ### {url}\n  - #address\n"));
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            "---\npresets:\n  '#address': 'Address every actionable review item on the current head.'\n---\n",
        )
        .unwrap();
        let effects = FakeEffects::default();
        let (_, claim) =
            claim_with_runtime_projection(&effects, &doc, &item, "subagent:fe908-finish", 600)
                .unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            &item,
            "subagent:fe908-finish",
            "worker:five",
            600,
            claim.generation,
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, &item, false).unwrap();
        let running = std::fs::read_to_string(&doc).unwrap();
        let _observation = ForcedObservation::install(AddressObservation::MissingBaseline);
        let (repo, sha) = git_repo_with_pushed_ref(dir.path());
        let handback = format!(
            "FIX-ON-HEAD {url}#pullrequestreview-1 head={sha}\nINLINE-THREADS-LOADED 0 head={sha}"
        );

        let refused = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
            &doc,
            &running,
            &item,
            Some(claim.generation),
            &handback,
        )
        .unwrap_err()
        .to_string();
        for needed in [
            "address effect is unknown for worker generation",
            "Missing evidence:",
            "--event pushed",
            "--pushed-ref",
            "not a `queue fail`",
        ] {
            assert!(
                refused.contains(needed),
                "{needed:?} missing from {refused}"
            );
        }

        crate::queue_lineage::record_following_live_claim(
            &doc,
            &item,
            claim.generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Pushed,
                source_repo_path: Some(repo),
                source_sha: Some(sha.clone()),
                pushed_ref: Some("refs/heads/pushed".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let landed = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
            &doc,
            &running,
            &item,
            Some(claim.generation),
            &handback,
        )
        .unwrap();
        assert!(
            landed.is_none(),
            "the verified push completes the address report"
        );
    }

    #[test]
    fn rejected_nested_address_stays_pending_through_repair_and_fences_the_old_worker() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://github.com/sample-org/sample-repo/pull/11";
        let item = format!("{url}: #address");
        let doc =
            write_named_claim_projection_doc(dir.path(), &format!("- ### {url}\n  - #address\n"));
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            "---\npresets:\n  '#address': 'Address every actionable review item on the current head.'\n---\n",
        )
        .unwrap();
        let effects = FakeEffects::default();
        let (_, first) =
            claim_with_runtime_projection(&effects, &doc, &item, "subagent:first", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            &item,
            "subagent:first",
            "worker:first",
            600,
            first.generation,
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, &item, false).unwrap();
        let running = std::fs::read_to_string(&doc).unwrap();
        assert!(
            running.contains("  - 🚧 [#subagent:first#1] #address"),
            "{running}"
        );

        let hand_back = "NO-WRITTEN-FIX head=fa3a3f449986d565f21aeb6e0f792323bc8d1d58\n\
             INLINE-THREADS-LOADED 0 head=fa3a3f449986d565f21aeb6e0f792323bc8d1d58";
        let requeued = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
            &doc,
            &running,
            &item,
            Some(first.generation),
            hand_back,
        )
        .unwrap()
        .expect("the remote effect is unproven");
        assert!(requeued.address_effect_unproven);
        let offered =
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &running)
                .unwrap();
        assert_eq!(offered.len(), 1, "{offered:?}");
        assert!(
            offered[0] == item || offered[0] == "#address",
            "{offered:?}"
        );

        let repair = derive_claim_runtime_projection(&doc, &running, None).unwrap();
        assert!(
            repair.target_content.contains("  - 📥 #address"),
            "{}",
            repair.target_content
        );
        assert!(!repair.target_content.contains("[#subagent:first#1]"));
        let reports =
            crate::queue_claim::claim_reports_for_content(&doc, &repair.target_content).unwrap();
        assert_eq!(reports[0].assessment, "replacement_pending");
        assert_eq!(reports[0].visible_projection_state, "synchronized");
        let brief = crate::subagent_dispatch::subagent_authorization_for_item(&doc, &item).unwrap();
        assert!(brief.subagent_prompt_preamble.contains("NO-WRITTEN-FIX"));
        assert!(
            brief
                .subagent_prompt_preamble
                .contains("Prior address attempt")
        );

        let (_, next) =
            claim_with_runtime_projection(&effects, &doc, &item, "subagent:second", 600).unwrap();
        assert_eq!(next.generation, first.generation + 1);
        let current = std::fs::read_to_string(&doc).unwrap();
        let late = crate::goal_loop_handoff::requeue_nonterminal_hand_back(
            &doc,
            &current,
            &item,
            Some(first.generation),
            "late hand-back",
        )
        .unwrap_err();
        assert!(late.to_string().contains("stale queue claim generation"));
        let stored = crate::queue_claim::load_ledger(&doc)
            .unwrap()
            .claims
            .remove(0);
        assert_eq!(stored.owner, next.owner);
        assert_eq!(stored.generation, next.generation);
    }

    #[test]
    fn claim_and_start_project_an_active_counterpart_with_a_dedicated_status() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("claim-active.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Status <!-- agent:status -->\n<!-- /agent:status -->\n\n",
            "## Active <!-- agent:active priority -->\n<!-- /agent:active -->\n\n",
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- dispatched worker work\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        crate::queue_claim::claim(&doc, "dispatched worker work", "subagent:worker", 600).unwrap();
        let effects = FakeEffects::default();
        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let claimed = std::fs::read_to_string(&doc).unwrap();
        assert!(claimed.contains("- **Running** (1)"), "{claimed}");
        assert!(claimed.contains("- **Status:** claimed"), "{claimed}");
        assert!(!claimed.contains("**Sources:** queue"), "{claimed}");

        crate::queue_claim::start_attempt(
            &doc,
            "dispatched worker work",
            "subagent:worker",
            "worker:active-projection",
            600,
            1,
        )
        .unwrap();
        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let running = std::fs::read_to_string(&doc).unwrap();
        assert!(running.contains("- **Status:** running"), "{running}");
        assert!(!running.contains("- **Status:** claimed"), "{running}");
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(snapshot.contains("- **Status:** running"), "{snapshot}");
    }

    #[test]
    fn lifecycle_transition_checkpoints_queue_active_and_status_together() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("lifecycle.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Status <!-- agent:status -->\nOperator status.\n<!-- /agent:status -->\n\n",
            "## Active <!-- agent:active priority -->\n<!-- /agent:active -->\n\n",
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- do [#sample-work]\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let effects = FakeEffects::default();
        let item = "#sample-work";
        let owner = "subagent:sample";
        let (_, claim) = claim_with_runtime_projection(&effects, &doc, item, owner, 600).unwrap();
        let generation = claim.generation;
        let assert_checkpoint = |marker: &str, state: &str, reports: bool| {
            let live = std::fs::read_to_string(&doc).unwrap();
            let baseline = agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap();
            for text in [live, baseline] {
                assert!(
                    text.contains(&format!(
                        "{marker} [#{owner}#{generation}] do [#sample-work]"
                    )),
                    "{text}"
                );
                assert!(text.contains(&format!("- **Status:** {state}")), "{text}");
                assert_eq!(
                    text.contains("📤 Queue handoff: 1 reported item"),
                    reports,
                    "{text}"
                );
                assert!(text.contains("Operator status."), "{text}");
            }
        };
        assert_checkpoint("🟡", "claimed", false);

        crate::queue_claim::start_attempt(&doc, item, owner, "worker:sample", 600, generation)
            .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, item, false).unwrap();
        assert_checkpoint("🚧", "running", false);

        crate::queue_claim::block_attempt_on_quota(
            &doc,
            item,
            Some(generation),
            agent_doc_queue::worker_quota::WorkerQuotaBlock {
                harness: None,
                limit: "daily test limit".into(),
                evidence: "limit reached".into(),
                reset_hint: None,
                worktree: None,
                branch: None,
                blocked_at_secs: crate::queue_claim::claim_clock_now_secs(),
            },
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, item, false).unwrap();
        assert_checkpoint("⛔", "blocked", false);

        let running = crate::queue_claim::load_ledger(&doc)
            .unwrap()
            .claims
            .into_iter()
            .next()
            .unwrap();
        crate::claim_release_receipt::capture_response(&doc, &running, "Work completed.").unwrap();
        crate::queue_claim::report_attempt(&doc, item, Some(generation)).unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, item, false).unwrap();
        assert_checkpoint("☑️", "reported", true);

        crate::claim_release_receipt::release_attempt(
            &doc,
            item,
            crate::claim_release_receipt::ReleaseKind::Reported,
            Some(generation),
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, item, false).unwrap();
        assert_checkpoint("☑️", "reported", true);
    }

    /// `#lifecyclewordowner`: agent-loop agent-doc-bugs.md (2026-11-21 08:04Z).
    /// While `queue start` repainted the nested leaf `amend core-v1` from
    /// `🟡` to `🚧`, an IDE-buffer publication merged in and the row read
    /// `🟡 running [#subagent:lzeffectvoid#1] amend core-v1`. The word and the
    /// claim's own owner tag parsed as work text: the claim followed that
    /// "edit" (`queue_claim_followed_edit previous_bytes=822
    /// current_bytes=857`), and a projection that still held the authored
    /// claim restored a second `🚧` row beside a `📥 running [#…#1] amend
    /// core-v1` copy. The ledger, `agent:active`, struck copies and derived
    /// follow-up titles all quoted the label. The torn token is projection:
    /// the claim keeps its authored text and the next projection heals the
    /// row in place.
    #[test]
    fn state_word_before_owner_annotation_is_healed_and_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("lifecycle-word-owner.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Active <!-- agent:active priority -->\n<!-- /agent:active -->\n\n",
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- decide on #lzeffectvoid: amend core-v1, or defer it?\n",
            "  - amend core-v1\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let effects = FakeEffects::default();
        let item = "amend core-v1";
        let owner = "subagent:lzeffectvoid";
        let (_, claim) = claim_with_runtime_projection(&effects, &doc, item, owner, 600).unwrap();
        let generation = claim.generation;
        let claimed_row = format!("  - 🟡 [#{owner}#{generation}] amend core-v1\n");
        let claimed = std::fs::read_to_string(&doc).unwrap();
        assert!(claimed.contains(&claimed_row), "{claimed}");
        let claimed_item = crate::queue_claim::load_ledger(&doc).unwrap().claims[0]
            .item_text
            .clone();

        crate::queue_claim::start_attempt(
            &doc,
            item,
            owner,
            "worker:lzeffectvoid",
            600,
            generation,
        )
        .unwrap();
        // The torn merge result lands before the start projection is applied.
        let leaked_row = format!("  - 🟡 running [#{owner}#{generation}] amend core-v1\n");
        std::fs::write(&doc, claimed.replace(&claimed_row, &leaked_row)).unwrap();
        project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap();

        let healed = std::fs::read_to_string(&doc).unwrap();
        assert!(
            healed.contains(&format!("  - 🚧 [#{owner}#{generation}] amend core-v1\n")),
            "{healed}"
        );
        assert!(!healed.contains("running ["), "{healed}");
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert_eq!(ledger.claims.len(), 1, "{:?}", ledger.claims);
        assert_eq!(ledger.claims[0].item_text, claimed_item);
        assert!(
            !ledger.claims[0].item_text.contains("running"),
            "{}",
            ledger.claims[0].item_text
        );
    }

    /// `#managedlistnodrift`: through the real state.db loader, `agent:active`
    /// follows the durable claim lifecycle (claimed and running under Running,
    /// reported under Needs integration with an age), whatever marker the row
    /// shows, and a second render is a no-op.
    #[test]
    fn durable_active_follows_claim_start_report_regardless_of_row_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("durable-active.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Active <!-- agent:active priority -->\n<!-- /agent:active -->\n\n",
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- ☑️ dispatched worker work\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let render = |content: &str| {
            let lifecycle = crate::active_lifecycle::load(&doc, content).unwrap();
            let rendered =
                agent_doc_work_projection::reconcile_managed_active_items_with(content, &lifecycle)
                    .unwrap()
                    .unwrap_or_else(|| content.to_string());
            assert!(
                agent_doc_work_projection::reconcile_managed_active_items_with(
                    &rendered, &lifecycle
                )
                .unwrap()
                .is_none(),
                "a second render is a no-op"
            );
            rendered
        };
        // A stale `☑️` with no durable record is not active work.
        let unbacked = render(content);
        assert!(
            !unbacked.contains("dispatched worker work\n    - **Status"),
            "{unbacked}"
        );

        crate::queue_claim::claim(&doc, "dispatched worker work", "subagent:worker", 600).unwrap();
        let claimed = render(content);
        assert!(claimed.contains("- **Running** (1)\n"), "{claimed}");
        assert!(claimed.contains("- **Status:** claimed"), "{claimed}");

        let running = crate::queue_claim::start_attempt(
            &doc,
            "dispatched worker work",
            "subagent:worker",
            "worker:durable-active",
            600,
            1,
        )
        .unwrap();
        assert!(render(content).contains("- **Status:** running"));

        crate::queue_claim::report_attempt(&doc, &running.item_text, Some(running.generation))
            .unwrap();
        let reported = render(content);
        assert!(
            reported.contains("- **Needs integration** (1)\n"),
            "{reported}"
        );
        assert!(
            reported.contains("- **Status:** reported\n    - **Age:** since attached "),
            "{reported}"
        );
        assert!(!reported.contains("- **Running**"), "{reported}");
    }

    /// A completed occurrence may be removed and later reintroduced with the
    /// same stable prompt id. The id names the work across attempts; the
    /// generation names the attempt. A focused claim/start projection must
    /// therefore replace the stale terminal `agent:active` status immediately
    /// while leaving the same leaf under another parent untouched.
    #[test]
    fn reintroduced_stable_id_projects_fresh_generation_into_queue_and_active() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("claim-active-reintroduced.md");
        let source = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Active <!-- agent:active priority -->\n<!-- /agent:active -->\n\n",
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- https://example.test/pull/1\n",
            "  - #address\n",
            "- https://example.test/pull/2\n",
            "  - #address\n",
            "<!-- /agent:run -->\n",
        );
        let admitted = agent_doc_queue::prompt_identity::project(source, "session:claim-reopen");
        assert_eq!(admitted.assignments.len(), 2);
        let first_id = admitted.assignments[0].id.clone();
        let second_id = admitted.assignments[1].id.clone();
        assert_ne!(
            first_id, second_id,
            "different parent vectors need distinct ids"
        );
        std::fs::write(&doc, &admitted.content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &admitted.content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let effects = FakeEffects::default();
        let first_handle = format!("#{first_id}");
        let first_claim = {
            let _clock = crate::queue_claim::pin_claim_clock_for_current_thread(1_000);
            let (_, claim) =
                claim_with_runtime_projection(&effects, &doc, &first_handle, "subagent:first", 60)
                    .unwrap();
            let running = crate::queue_claim::start_attempt(
                &doc,
                &claim.item_text,
                "subagent:first",
                "worker:first",
                60,
                claim.generation,
            )
            .unwrap();
            crate::queue_claim::report_attempt(&doc, &running.item_text, Some(running.generation))
                .unwrap()
        };
        project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap();
        let reported = std::fs::read_to_string(&doc).unwrap();
        assert!(reported.contains("- **Status:** reported"), "{reported}");

        crate::queue_claim::cancel_removed_attempt(
            &doc,
            &first_claim.item_text,
            Some(first_claim.generation),
        )
        .unwrap();

        // Recreate the exact first parent vector without copying its id. Stable
        // identity admission must recover its old id, while pull/2 keeps its
        // unrelated identity.
        let old_first = reported
            .lines()
            .find(|line| line.contains('☑') && line.contains(&format!("[#{}]", first_id)))
            .expect("reported first row");
        let reintroduced_raw = reported.replacen(old_first, "  - #address", 1);
        let reintroduced =
            agent_doc_queue::prompt_identity::project(&reintroduced_raw, "session:claim-reopen");
        assert_eq!(reintroduced.assignments.len(), 1);
        assert_eq!(reintroduced.assignments[0].id, first_id);
        assert!(
            reintroduced.content.contains(&format!("[#{}]", second_id)),
            "unrelated parent identity was lost: {}",
            reintroduced.content
        );
        std::fs::write(&doc, &reintroduced.content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &reintroduced.content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let _clock = crate::queue_claim::pin_claim_clock_for_current_thread(2_000);
        let (_, second_claim) =
            claim_with_runtime_projection(&effects, &doc, &first_handle, "subagent:second", 600)
                .unwrap();
        assert_eq!(second_claim.generation, 2);
        let running = crate::queue_claim::start_attempt(
            &doc,
            &second_claim.item_text,
            "subagent:second",
            "worker:second",
            600,
            second_claim.generation,
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, &running.item_text, false)
            .unwrap();

        let projected = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            projected
                .matches(&format!("🚧 [#subagent:second#2] #address [#{}]", first_id))
                .count(),
            1,
            "one fresh generation must own the reintroduced occurrence: {projected}"
        );
        assert!(!projected.contains("[#subagent:first#1]"), "{projected}");
        assert!(projected.contains("- **Status:** running"), "{projected}");
        assert!(!projected.contains("- **Status:** reported"), "{projected}");
        assert_eq!(
            crate::queue_claim::load_ledger(&doc).unwrap().claims.len(),
            1,
            "the retry must replace, not duplicate, worker ownership"
        );
    }

    /// `#queueprojectiondrift`: text-identical review leaves under different
    /// pull-request parents retain their own worker bindings. Projection must
    /// never show pull 11 with pull 10's owner merely because their leaf text
    /// is shared.
    #[test]
    fn repeated_nested_leaf_projects_the_owner_of_its_exact_parent_vector() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            concat!(
                "- https://github.com/haiven-dev/haiven-cli/pull/10\n",
                "  - #adversarial-pr\n",
                "- https://github.com/haiven-dev/haiven-cli/pull/11\n",
                "  - #adversarial-pr\n",
            ),
        );
        let pull10 = "https://github.com/haiven-dev/haiven-cli/pull/10: #adversarial-pr";
        let pull11 = "https://github.com/haiven-dev/haiven-cli/pull/11: #adversarial-pr";
        let owner10 = "subagent:adversarial-pr-cli10";
        let owner11 = "subagent:adversarial-pr-cli11";
        crate::queue_claim::claim(&doc, pull10, owner10, 600).unwrap();
        crate::queue_claim::claim(&doc, pull11, owner11, 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            pull10,
            owner10,
            "/root/adversarial-pr-cli10",
            600,
            1,
        )
        .unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            pull11,
            owner11,
            "/root/adversarial-pr-cli11",
            600,
            1,
        )
        .unwrap();

        let current = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert!(projection.target_content.contains(&format!(
            "- ### https://github.com/haiven-dev/haiven-cli/pull/10\n  - 🚧 [#{owner10}#1] #adversarial-pr\n"
        )));
        assert!(projection.target_content.contains(&format!(
            "- ### https://github.com/haiven-dev/haiven-cli/pull/11\n  - 🚧 [#{owner11}#1] #adversarial-pr\n"
        )));
        assert!(
            !projection
                .target_content
                .contains(&format!("pull/11\n  - 🚧 [#{owner10}#1]"))
        );
    }

    #[test]
    fn nested_external_review_projects_its_citation_only_under_the_matching_parent() {
        use agent_doc_queue::prompt_pressure::{PromptBlocker, hoist_prompt_blocker};

        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            concat!(
                "- ### https://github.com/example/project/pull/10\n",
                "  - 📥 #address |> #adversarial | #push\n",
                "- ### https://github.com/example/project/pull/11\n",
                "  - 📥 #address |> #adversarial | #push\n",
            ),
        );
        let mut blocker = PromptBlocker {
            id: String::new(),
            incomplete: "Confirm the disposition of the finding.".into(),
            complete_by: "A maintainer records the disposition on the current head.".into(),
            prompt: String::new(),
            evidence: Some("The finding has no recorded disposition.".into()),
        };
        blocker.bind_external_hold(
            "https://github.com/example/project/pull/11: #address |> #adversarial | #push",
        );
        let text = std::fs::read_to_string(&doc).unwrap();
        let current = hoist_prompt_blocker(&text, &blocker);

        let projected = derive_claim_runtime_projection(&doc, &current, None)
            .unwrap()
            .target_content;
        assert!(
            projected.contains(concat!(
                "- ### https://github.com/example/project/pull/10\n",
                "  - 📥 #address |> #adversarial | #push\n",
            )),
            "{projected}"
        );
        assert!(
            projected.contains(&format!(
                "- ### https://github.com/example/project/pull/11\n  - ⛔ ⟦blocked by {}⟧ #address |> #adversarial | #push\n",
                blocker.id,
            )),
            "{projected}"
        );

        let resolved = projected.replace(
            &format!("- [/] [#{}]", blocker.id),
            &format!("- [x] [#{}]", blocker.id),
        );
        let reopened = derive_claim_runtime_projection(&doc, &resolved, None)
            .unwrap()
            .target_content;
        assert!(
            reopened.contains(concat!(
                "- ### https://github.com/example/project/pull/11\n",
                "  - 📥 #address |> #adversarial | #push\n",
            )),
            "{reopened}"
        );
    }

    /// The editor's copy is the relay canonical once an editor is registered.
    /// A command writes it there and the editor saves it to disk.
    struct RelayAndDiskEffects;

    impl QueueRuntimeProjectionEffects for RelayAndDiskEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            match agent_doc_crdt_relay_io::existing_hub_canonical_text_for_file(file) {
                Some(text) => Ok(text),
                None => Ok(std::fs::read_to_string(file)?),
            }
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            reason: &str,
        ) -> Result<()> {
            if agent_doc_crdt_relay_io::existing_hub_canonical_text_for_file(file).is_some() {
                agent_doc_crdt_relay_io::apply_cp_write_for_file(
                    file,
                    source_content,
                    target_content,
                    reason,
                )?;
            }
            std::fs::write(file, target_content)?;
            Ok(())
        }
    }

    const REVIEW_HELD_ROW: &str = "- ### ⛔ ⟦blocked by prompt-blocker-widget⟧ #ship https://github.com/example/project/issues/62 [#q-0123456789ab]\n";

    fn write_review_held_doc(root: &Path) -> std::path::PathBuf {
        let doc = write_claim_projection_doc(
            root,
            &format!("{REVIEW_HELD_ROW}- ### 📥 first task\n- ### 📥 second task\n"),
        );
        let content = std::fs::read_to_string(&doc).unwrap()
            + concat!(
                "\n<!-- agent:review -->\n",
                "- [/] [#prompt-blocker-widget] The widget waits on a recorded choice.\n",
                "  - **Complete by:** record the choice\n",
                "  - **Prompt:** #ship https://github.com/example/project/issues/62 [#q-0123456789ab]\n",
                "<!-- /agent:review -->\n",
            );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// `#blockedlabelflip`: a claim on one row repainted a different row's
    /// `⛔ ⟦blocked by prompt-blocker-…⟧` as a bare `⛔`, because the kept-row
    /// path did not read the open review. The next full projection, or the
    /// controller-restart overlay, put the label back, so the editor copy and
    /// the disk file differed with no operator edit. Two claims with a
    /// controller start between them leave both copies equal and the row
    /// byte-identical.
    #[test]
    fn two_claims_across_a_controller_restart_keep_a_review_held_rows_label() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_review_held_doc(dir.path());
        let editor = || {
            agent_doc_crdt_relay_io::existing_hub_canonical_text_for_file(&doc)
                .expect("the replacement controller hosts the document")
        };
        let disk = || std::fs::read_to_string(&doc).unwrap();
        let claim = |item: &str, owner: &str| {
            crate::queue_claim::claim(&doc, item, owner, 600).unwrap();
            assert!(
                project_claim_item_runtime_state_with_effects(
                    &RelayAndDiskEffects,
                    &doc,
                    item,
                    false,
                )
                .unwrap()
            );
        };

        claim("first task", "subagent:first");
        let after_first = disk();

        // A replacement controller starts with no relay state: it reads the
        // saved file and overlays the durable queue state.
        agent_doc_crdt_relay_io::seed_embedded_relay_for_file(&doc).unwrap();
        agent_doc_crdt_relay_io::register_replica_for_file(&doc, "test-editor")
            .unwrap()
            .expect("the editor registers with the replacement controller");
        assert_eq!(editor(), disk(), "a restart alone changes nothing");
        assert!(after_first.contains(REVIEW_HELD_ROW), "{after_first}");

        claim("second task", "subagent:second");
        assert_eq!(editor(), disk());
        assert!(disk().contains(REVIEW_HELD_ROW), "{}", disk());
        assert!(
            disk().contains("🟡 [#subagent:first#1] first task"),
            "{}",
            disk()
        );
        assert!(
            disk().contains("🟡 [#subagent:second#1] second task"),
            "{}",
            disk()
        );

        // The whole-document projection agrees, so no later command flips it.
        let full = derive_claim_runtime_projection(&doc, &disk(), None).unwrap();
        assert!(
            full.target_content.contains(REVIEW_HELD_ROW),
            "{}",
            full.target_content
        );
    }

    /// `#blockedlabelflip`: once the review is resolved, or its item leaves
    /// the document, a claim on another row keeps the held row as it is, and
    /// the whole-document projection returns it to `📥`. Neither paints a bare
    /// `⛔`.
    #[test]
    fn a_claim_never_strips_the_label_of_a_row_whose_review_is_gone() {
        for archived in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let doc = write_review_held_doc(dir.path());
            let open = std::fs::read_to_string(&doc).unwrap();
            let gone = if archived {
                let review = open.find("- [/] [#prompt-blocker-widget]").unwrap();
                let close = open.find("<!-- /agent:review -->").unwrap();
                format!("{}{}", &open[..review], &open[close..])
            } else {
                open.replace("- [/] [#prompt", "- [x] [#prompt")
            };
            std::fs::write(&doc, &gone).unwrap();
            crate::queue_claim::claim(&doc, "first task", "subagent:first", 600).unwrap();
            project_claim_item_runtime_state_with_effects(
                &RelayAndDiskEffects,
                &doc,
                "first task",
                false,
            )
            .unwrap();
            let claimed = std::fs::read_to_string(&doc).unwrap();
            assert!(claimed.contains(REVIEW_HELD_ROW), "{claimed}");
            let full = derive_claim_runtime_projection(&doc, &claimed, None)
                .unwrap()
                .target_content;
            assert!(
                full.contains("- ### 📥 #ship https://github.com/example/project/issues/62 [#q-0123456789ab]\n"),
                "{full}"
            );
        }
    }

    /// A bare earlier `#adversarial-pr` is omitted from the lifecycle target
    /// list. Paint must leave it bare and keep each later worker on its own pull.
    #[test]
    fn bare_identical_leaf_does_not_take_a_later_pulls_worker() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            concat!(
                "- https://example.test/pull/10\n",
                "  - #adversarial-pr\n",
                "- https://example.test/pull/11\n",
                "  - #adversarial-pr\n",
                "- https://example.test/pull/12\n",
                "  - #adversarial-pr\n",
            ),
        );
        let pull11 = "https://example.test/pull/11: #adversarial-pr";
        let pull12 = "https://example.test/pull/12: #adversarial-pr";
        let owner11 = "subagent:pull11";
        let owner12 = "subagent:pull12";
        crate::queue_claim::claim(&doc, pull11, owner11, 600).unwrap();
        crate::queue_claim::claim(&doc, pull12, owner12, 600).unwrap();
        crate::queue_claim::start_attempt(&doc, pull11, owner11, "/root/pull11", 600, 1).unwrap();
        crate::queue_claim::start_attempt(&doc, pull12, owner12, "/root/pull12", 600, 1).unwrap();

        assert!(
            project_claim_runtime_state_with_effects(&FakeEffects::default(), &doc, None).unwrap()
        );
        let projected = std::fs::read_to_string(&doc).unwrap();
        assert!(
            projected.contains("- ### https://example.test/pull/10\n  - #adversarial-pr\n"),
            "{projected}"
        );
        assert!(
            projected.contains(&format!(
                "- ### https://example.test/pull/11\n  - 🚧 [#{owner11}#1] #adversarial-pr\n"
            )),
            "{projected}"
        );
        assert!(
            projected.contains(&format!(
                "- ### https://example.test/pull/12\n  - 🚧 [#{owner12}#1] #adversarial-pr\n"
            )),
            "{projected}"
        );
        assert_eq!(projected.matches(owner11).count(), 1, "{projected}");
        assert_eq!(projected.matches(owner12).count(), 1, "{projected}");
        assert!(
            !projected.contains(&format!("pull/10\n  - 🚧 [#{owner11}")),
            "{projected}"
        );
        assert!(
            !projected.contains(&format!("pull/11\n  - 🚧 [#{owner12}")),
            "{projected}"
        );
    }

    /// `#adnestedidenticalchildprojection`: the exact `docs.md` PR 201-205
    /// shape keeps every identical executable child through claim/start
    /// projection. If an older binary already dropped PR 202-205's children,
    /// the durable lineage claims restore those rows and their existing worker
    /// bindings without allocating another attempt.
    #[test]
    fn docs_pr_201_205_nested_children_survive_and_repair_from_claim_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let body = (201..=205)
            .map(|number| {
                format!(
                    "- ### https://github.com/haiven-dev/haiven-sdk/pull/{number}\n  - #adversarial-pr\n"
                )
            })
            .collect::<String>();
        let doc = write_named_claim_projection_doc(dir.path(), &body);

        for number in 202..=205 {
            let item =
                format!("https://github.com/haiven-dev/haiven-sdk/pull/{number}: #adversarial-pr");
            let owner = format!("subagent:pr{number}");
            let worker = format!("/root/pr{number}");
            crate::queue_claim::claim(&doc, &item, &owner, 600).unwrap();
            crate::queue_claim::start_attempt(&doc, &item, &owner, &worker, 600, 1).unwrap();
        }

        let current = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert_eq!(
            projection.target_content.matches("#adversarial-pr").count(),
            5,
            "every PR keeps its distinct child: {}",
            projection.target_content
        );
        for number in 202..=205 {
            assert!(
                projection.target_content.contains(&format!(
                    "- ### https://github.com/haiven-dev/haiven-sdk/pull/{number}\n  - 🚧 [#subagent:pr{number}#1] #adversarial-pr\n"
                )),
                "{}",
                projection.target_content
            );
        }

        let damaged_body = concat!(
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/201\n",
            "  - #adversarial-pr\n",
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/202\n",
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/203\n",
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/204\n",
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/205\n",
        );
        let damaged = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:run id=\"main\" subagents go -->\n{damaged_body}<!-- /agent:run -->\n"
        );
        std::fs::write(&doc, &damaged).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &damaged,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let before = crate::queue_claim::load_ledger(&doc).unwrap();

        assert!(
            project_claim_runtime_state_with_effects(&FakeEffects::default(), &doc, None).unwrap()
        );
        let repaired = std::fs::read_to_string(&doc).unwrap();
        for number in 202..=205 {
            assert!(
                repaired.contains(&format!(
                    "- ### https://github.com/haiven-dev/haiven-sdk/pull/{number}\n  - 🚧 [#subagent:pr{number}#1] #adversarial-pr\n"
                )),
                "{repaired}"
            );
        }
        let after = crate::queue_claim::load_ledger(&doc).unwrap();
        assert_eq!(
            after.claims, before.claims,
            "repair must not redispatch work"
        );
    }

    /// `#syncreaddsclaimrow` (sdk-dev pr448, 2026-12-06): a nested row whose
    /// claim lineage is still in the ledger was re-keyed to a blocked tracked
    /// id. The re-keyed row is that same work, so the runtime projection must
    /// not restore the claim-time spelling as a second, unblocked row the pool
    /// would dispatch.
    #[test]
    fn rekeyed_nested_row_does_not_resurrect_its_claim_time_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/448";
        let row = "#address |> #adversarial | #pr-ready";
        let doc =
            write_named_claim_projection_doc(dir.path(), &format!("- ### {parent}\n  - {row}\n"));
        let item = format!("{parent}: {row}");
        crate::queue_claim::claim(&doc, &item, "subagent:pr448-addr", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            &item,
            "subagent:pr448-addr",
            "/root/pr448",
            600,
            1,
        )
        .unwrap();
        crate::queue_claim::abandon(&doc, &item).unwrap();
        assert!(
            !crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "the started attempt keeps its lineage in the ledger"
        );

        let rekeyed = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:backlog -->\n\
             - [ ] [#pr461] land the sdk-dev promotion\n\
             - [ ] [#pr448promote] promote pr448 (stays open: blocked behind #pr461)\n\
             <!-- /agent:backlog -->\n\n\
             <!-- agent:run id=\"main\" subagents go -->\n\
             - ### {parent}\n  - [#pr448promote] {row}\n<!-- /agent:run -->\n"
        );
        std::fs::write(&doc, &rekeyed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &rekeyed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let projection = derive_claim_runtime_projection(&doc, &rekeyed, None).unwrap();
        assert_eq!(
            projection.target_content.matches(row).count(),
            1,
            "the claim-time spelling came back beside the re-keyed row:\n{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains(&format!("[#pr448promote] {row}")),
            "{}",
            projection.target_content
        );
    }

    /// A parked parent has no executable child and no claim. A stale running
    /// glyph is presentation drift, not worker liveness, and projection clears
    /// it without disturbing the operator's parked comment.
    #[test]
    fn parked_parent_without_a_claim_never_projects_as_running() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            "- 🚧 https://github.com/haiven-dev/haiven-cli/pull/7\n  - %% parked %%\n",
        );
        let current = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert!(projection.changed);
        assert!(!projection.target_content.contains("🚧"));
        assert!(
            projection.target_content.contains(
                "- 📥 https://github.com/haiven-dev/haiven-cli/pull/7\n  - %% parked %%\n"
            ),
            "{}",
            projection.target_content
        );
    }

    /// `#claimprojectiontypingresidue` (api.md, 2026-10-29): repeated claim
    /// refreshes raced an operator typing `- Is this done?`. A refresh painted
    /// the unrelated intermediate row `- IS this ` as pending, and the later
    /// completed row landed beside that captured fragment. Claim transitions
    /// project their own evidence without taking ownership of a bare row that
    /// may still be under construction.
    #[test]
    fn claim_transition_does_not_mark_an_unrelated_partially_typed_row_pending() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(dir.path(), "- dispatched worker work\n- IS this \n");
        crate::queue_claim::claim(&doc, "dispatched worker work", "subagent:worker", 600).unwrap();

        let effects = FakeEffects::default();
        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let projected = std::fs::read_to_string(&doc).unwrap();

        assert!(
            projected.contains("- 🟡 [#subagent:worker#1] dispatched worker work\n"),
            "{projected}"
        );
        assert!(projected.contains("- IS this \n"), "{projected}");
        assert!(!projected.contains("- 📥 IS this \n"), "{projected}");
        assert_eq!(projected.matches("IS this").count(), 1, "{projected}");
    }

    /// `#nestedreplyfollowup`: the background self-heal (which only runs after
    /// the quiet window) moves a stable nested reply in its one CAS, and the
    /// reopened parent closes again. A reply newer than the baseline stays.
    #[test]
    fn background_self_heal_moves_only_a_stable_nested_reply() {
        let reply = "Also check the gizmo?";
        let tree = |reply_line: &str| {
            format!(
                concat!(
                    "- ### Fix the widget. [#q-aaaaaaaaaaaa]\n",
                    "  - **Response [#r-56cf9a1ad146]**\n",
                    "    - **Summary:** I fixed the widget.\n",
                    "    - **State:** Complete.\n",
                    "{reply_line}",
                ),
                reply_line = reply_line
            )
        };
        let reply_line = format!("    - \u{1f440} {reply} [#q-db447a4add9c]\n");

        // Typed after the baseline: the self-heal leaves it nested.
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(dir.path(), &tree(""));
        let typed = std::fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:queue -->",
            &format!("{reply_line}<!-- /agent:queue -->"),
        );
        std::fs::write(&doc, &typed).unwrap();
        let effects = FakeEffects::with_current(typed.clone());
        let generation = queue_repair_generation(&doc).unwrap();
        project_background_self_heal_runtime_state_once_for_generation_with_effects(
            &effects, &doc, generation,
        )
        .unwrap();
        let unmoved = effects.current.borrow().clone().unwrap();
        assert!(!unmoved.contains("follow-up:"), "{unmoved}");
        assert!(unmoved.contains(reply), "{unmoved}");

        // In the baseline, unchanged: the self-heal moves it.
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(dir.path(), &tree(&reply_line));
        let current = std::fs::read_to_string(&doc).unwrap();
        let effects = FakeEffects::with_current(current);
        let generation = queue_repair_generation(&doc).unwrap();
        assert_eq!(
            project_background_self_heal_runtime_state_once_for_generation_with_effects(
                &effects, &doc, generation,
            )
            .unwrap(),
            QueueRuntimeProjectionOnceOutcome::Settled { changed: true }
        );
        let moved = effects.current.borrow().clone().unwrap();
        assert!(
            moved.contains("- ### ~~Fix the widget. [#q-aaaaaaaaaaaa]~~\n"),
            "the reopened parent closes again: {moved}"
        );
        assert!(
            moved.contains("    - \u{21aa} [#q-db447a4add9c] <!-- agent-doc:followup-link -->\n"),
            "{moved}"
        );
        let row = moved
            .lines()
            .find(|line| line.contains("follow-up:"))
            .unwrap_or_else(|| panic!("{moved}"));
        assert!(
            row.ends_with(&format!(
                "[#q-aaaaaaaaaaaa] follow-up: {reply} [#q-db447a4add9c]"
            )),
            "{row}"
        );
        assert_eq!(moved.matches(reply).count(), 1, "{moved}");
    }

    /// `#inboxdup`: self-heal painted `📥` onto a row the operator was still
    /// typing (`subite`, then `The first 📥 subitems … get reordered`). The
    /// glyph stayed in the prose and the next paint prefixed a second one.
    /// A structurally finished row, including one whose prose already contains
    /// `📥`, receives exactly one leading seen glyph `👀` and no leading `📥`.
    /// A stale `🚧` still clears to `📥`, and a claim still projects.
    #[test]
    fn background_self_heal_does_not_prefix_inbox_onto_an_in_progress_row() {
        let dir = tempfile::tempdir().unwrap();
        let composing = "The first 📥 subitems that the operator adds as comments to the parent item get reordered";
        let half_typed = "zzhalf";
        let settled_body =
            "release + publish: Include fixes for Issue 378-379 and the current 📥 items.";
        let settled_plain = "Release the sample.";
        let stale = "fix the login bug";
        let claimed = "dispatched worker work";
        let doc = write_claim_projection_doc(
            dir.path(),
            &format!(
                "- {composing}\n- {half_typed}\n- {settled_body}\n- {settled_plain}\n- 🚧 {stale}\n- {claimed}\n"
            ),
        );
        crate::queue_claim::claim(&doc, claimed, "subagent:worker", 600).unwrap();
        let current = std::fs::read_to_string(&doc).unwrap();
        let effects = FakeEffects::with_current(current);
        let generation = queue_repair_generation(&doc).unwrap();

        assert_eq!(
            project_background_self_heal_runtime_state_once_for_generation_with_effects(
                &effects, &doc, generation,
            )
            .unwrap(),
            QueueRuntimeProjectionOnceOutcome::Settled { changed: true }
        );
        let projected = effects.current.borrow().clone().unwrap();
        let line = |needle: &str| {
            projected
                .lines()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle} in {projected}"))
                .to_string()
        };

        let composing_line = line("The first");
        assert_eq!(
            composing_line.matches('📥').count(),
            1,
            "in-progress row keeps its content inbox and gains no leading one: {composing_line}"
        );
        assert!(
            !composing_line.contains('👀'),
            "an unfinished row stays unmarked, with no seen glyph `👀`: {composing_line}"
        );
        assert!(
            composing_line.contains(&format!("- {composing}"))
                || composing_line.contains(&format!("- ### {composing}")),
            "{composing_line}"
        );
        assert!(
            !composing_line.contains("📥 The first 📥"),
            "{composing_line}"
        );

        let half = line(half_typed);
        assert_eq!(half.matches('📥').count(), 0, "{half}");
        assert!(
            !half.contains('👀'),
            "half-typed row gains no seen glyph `👀`: {half}"
        );

        let body = line("current 📥 items.");
        assert_eq!(body.matches('📥').count(), 1, "{body}");
        assert_eq!(body.matches('👀').count(), 1, "{body}");
        assert!(
            body.contains("👀 release + publish:") && body.contains("current 📥 items."),
            "the seen glyph `👀` marks a finished prompt before prepare emits it: {body}"
        );
        assert!(!body.contains("📥 release"), "{body}");
        assert!(!body.contains("👀 👀"), "{body}");

        let plain = line(settled_plain);
        assert_eq!(plain.matches('📥').count(), 0, "{plain}");
        assert_eq!(plain.matches('👀').count(), 1, "{plain}");
        assert!(
            plain.contains(&format!("👀 {settled_plain}")),
            "the seen glyph `👀` marks a finished prompt before prepare emits it: {plain}"
        );

        let cleared = line(stale);
        assert!(cleared.contains(&format!("📥 {stale}")), "{cleared}");
        assert!(!cleared.contains('🚧'), "{cleared}");

        let claim_line = line(claimed);
        assert!(
            claim_line.contains("🟡") && claim_line.contains("[#subagent:worker#1]"),
            "{claim_line}"
        );

        let synced = derive_claim_runtime_projection(&doc, &projected, None).unwrap();
        let synced_composing = synced
            .target_content
            .lines()
            .find(|line| line.contains("The first"))
            .unwrap()
            .to_string();
        assert_eq!(
            synced_composing.matches('📥').count(),
            2,
            "explicit sync of a saved row still adds one leading inbox: {synced_composing}"
        );
        assert!(
            synced_composing.contains("📥 The first 📥 subitems"),
            "{synced_composing}"
        );
    }

    #[test]
    fn cancelled_generation_never_projects_stale_report_or_completion_onto_readded_row() {
        let dir = tempfile::tempdir().unwrap();
        let item = "finish sdk demo";
        let doc = write_claim_projection_doc(dir.path(), &format!("- {item}\n"));
        let (_, claim) = crate::queue_claim::claim(&doc, item, "subagent:sdk", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            item,
            "subagent:sdk",
            "worker:sdk",
            600,
            claim.generation,
        )
        .unwrap();
        crate::queue_claim::report_attempt(&doc, item, Some(claim.generation)).unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            item,
            claim.generation,
            "sdk response",
        )
        .unwrap();
        crate::claim_release_receipt::release_attempt(
            &doc,
            item,
            crate::claim_release_receipt::ReleaseKind::Reported,
            Some(claim.generation),
        )
        .unwrap()
        .unwrap();
        let stale = crate::claim_release_receipt::load(&doc)
            .unwrap()
            .receipts
            .remove(0);
        crate::queue_claim::record_released_cancellation(&doc, &stale).unwrap();

        // Model the cancellation crash boundary: both the old outbox receipt
        // and its completion cell remain physically present. Their exact
        // generation/key tombstone makes them non-governing.
        let key = stale.completion_key.as_deref().unwrap();
        let cell = agent_doc_document::subagent_completion::cell(&stale.owner, item, key);
        let current = std::fs::read_to_string(&doc).unwrap().replace(
            "<!-- agent:queue go -->",
            &format!(
                "<!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n\n<!-- agent:queue go -->"
            ),
        );
        let cancelled = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert!(cancelled.target_content.contains(&format!("- 📥 {item}\n")));
        assert!(!cancelled.target_content.contains("☑️"));
        assert!(!cancelled.target_content.contains("📫"));
        assert!(!cancelled.target_content.contains("📤"));
        assert!(!cancelled.target_content.contains("🔄"));
        assert!(!cancelled.target_content.contains("[#subagent:sdk#"));

        let (_, replacement) =
            crate::queue_claim::claim(&doc, item, "subagent:sdk-retry", 600).unwrap();
        assert_eq!(replacement.generation, claim.generation + 1);
        let replacement_projection =
            derive_claim_runtime_projection(&doc, &cancelled.target_content, None).unwrap();
        assert!(replacement_projection.target_content.contains(&format!(
            "- 🟡 [#subagent:sdk-retry#{}] {item}\n",
            replacement.generation
        )));
        assert!(!replacement_projection.target_content.contains("☑️"));
        assert!(!replacement_projection.target_content.contains("📫"));
        assert!(!replacement_projection.target_content.contains("📤"));
        assert!(!replacement_projection.target_content.contains("🔄"));
    }

    #[test]
    fn concurrent_claim_start_projection_retries_editor_normalization_and_lists_both_claims() {
        let dir = tempfile::tempdir().unwrap();
        let doc =
            write_claim_projection_doc(dir.path(), "- free text worker\n- [#normalized-worker]\n");
        let disk = std::fs::read_to_string(&doc).unwrap();
        let editor_normalized =
            disk.replace("- [#normalized-worker]\n", "- do [#normalized-worker]\n");
        let effects = Arc::new(RacingClaimEffects::new(editor_normalized));
        let claimed = Arc::new(Barrier::new(2));
        let started = Arc::new(Barrier::new(2));

        let attempts = [
            ("free text worker", "subagent:free", "worker:free"),
            (
                "[#normalized-worker]",
                "subagent:normalized",
                "worker:normalized",
            ),
        ];
        let mut workers = Vec::new();
        for (item, owner, worker_id) in attempts {
            let doc = doc.clone();
            let effects = Arc::clone(&effects);
            let claimed = Arc::clone(&claimed);
            let started = Arc::clone(&started);
            workers.push(std::thread::spawn(move || {
                crate::queue_claim::claim_with_session(&doc, item, owner, 600, None).unwrap();
                claimed.wait();
                crate::queue_claim::start_attempt(&doc, item, owner, worker_id, 600, 1).unwrap();
                started.wait();
                loop {
                    match project_claim_runtime_state_with_effects(effects.as_ref(), &doc, None) {
                        Ok(_) => break,
                        Err(error) if error.to_string().contains("queue mutation deferred") => {
                            std::thread::yield_now();
                        }
                        Err(error) => panic!("runtime projection failed: {error:#}"),
                    }
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }

        let live = effects.current();
        assert!(
            live.contains("- 🚧 [#subagent:free#1] free text worker\n"),
            "{live}"
        );
        assert!(
            live.contains("- 🚧 [#subagent:normalized#1] do [#normalized-worker]\n"),
            "{live}"
        );
        assert_eq!(live.matches("free text worker").count(), 1, "{live}");
        assert_eq!(live.matches("normalized-worker").count(), 1, "{live}");

        let reports = claim_reports_with_effects(effects.as_ref(), &doc).unwrap();
        assert_eq!(reports.len(), 2, "{reports:#?}");
        assert!(reports.iter().all(|report| {
            report.claim.state == agent_doc_queue::queue_claim::QueueClaimState::Running
        }));
    }

    /// `#claimrowmigrate` (agent-doc-bugs.md, 2026-10-26): a reported
    /// `release + publish` handback sat on its row when a text-identical row
    /// was restored beside it and preflight annotated the pair
    /// `⟦effect:1⟧`/`⟦effect:2⟧`. The claim jumped onto the restored row
    /// (`☑️ … ⟦effect:1⟧`) and its own row became `📥 … ⟦effect:2⟧`. The
    /// reported claim stays on the row it was projected onto.
    #[test]
    fn reported_claim_keeps_its_row_through_a_duplicate_effect_annotation() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            "- #gh-fix https://x.test/issues/1\n- release + publish\n",
        );
        let owner = "subagent:release_publish_patch";
        let (_, claim) =
            crate::queue_claim::claim_with_session(&doc, "release + publish", owner, 600, None)
                .unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            "release + publish",
            owner,
            "worker:release",
            600,
            claim.generation,
        )
        .unwrap();
        crate::queue_claim::report_attempt_with_publication_state(
            &doc,
            "release + publish",
            Some(claim.generation),
            Some(agent_doc_element_queue::QueueReportState::Published),
        )
        .unwrap();
        let reported_row = format!(
            "- ☑️ [#{owner}#{}] release + publish ⟦published⟧",
            claim.generation
        );
        let projection =
            derive_claim_runtime_projection(&doc, &std::fs::read_to_string(&doc).unwrap(), None)
                .unwrap();
        assert!(
            projection
                .target_content
                .contains(&format!("{reported_row}\n")),
            "{}",
            projection.target_content
        );
        std::fs::write(&doc, &projection.target_content).unwrap();

        // The operator restores an identical row directly above the claimed
        // one, and preflight annotates both copies in the same queue cut. The
        // historical projection placed effect identity after publication
        // state. A reported row is now preserved byte-for-byte.
        let restored = projection.target_content.replace(
            &format!("{reported_row}\n"),
            &format!("- release + publish ⟦effect:1⟧\n{reported_row} ⟦effect:2⟧\n"),
        );
        std::fs::write(&doc, &restored).unwrap();

        let projection = derive_claim_runtime_projection(&doc, &restored, None).unwrap();
        assert!(
            projection.target_content.contains(&format!(
                "- ☑️ [#{owner}#{}] release + publish ⟦published⟧ ⟦effect:2⟧\n",
                claim.generation
            )),
            "{}",
            projection.target_content
        );
        assert_eq!(
            projection.target_content.matches("⟦published⟧").count(),
            1,
            "report state remains canonical instead of becoming state/effect/state: {}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains("- 📥 release + publish ⟦effect:1⟧\n"),
            "{}",
            projection.target_content
        );
        let reports = crate::queue_claim::claim_reports_for_content(&doc, &restored).unwrap();
        assert_eq!(reports.len(), 1, "{reports:#?}");
        assert_eq!(
            reports[0].claim.item_text,
            "release + publish ⟦published⟧ ⟦effect:2⟧"
        );
        assert_eq!(
            reports[0].claim.identity,
            agent_doc_queue::queue_claim::claim_identity(
                "release + publish ⟦effect:2⟧ ⟦published⟧"
            ),
            "legacy annotation order cannot mint a second claim identity"
        );
        assert_eq!(
            reports[0].claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
    }

    /// `#queueeffectidentity` (api.md, 2026-10-30): claiming a newly-added
    /// bare nested command must not project the attempt onto its older effect
    /// siblings.
    #[test]
    fn claiming_a_new_duplicate_nested_effect_does_not_start_prior_occurrences() {
        let dir = tempfile::tempdir().unwrap();
        let parent = "https://github.com/haiven-dev/haiven-contracts/pull/179";
        let doc = write_claim_projection_doc(
            dir.path(),
            &format!(
                "- {parent}\n  - #address ⟦effect:1⟧\n  - #address ⟦effect:3⟧\n  - #address\n"
            ),
        );
        let owner = "subagent:contracts_pr179_address_latest";
        let (_, claim) =
            crate::queue_claim::claim_with_session(&doc, "#address", owner, 600, None).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            &claim.item_text,
            owner,
            "worker:address-latest",
            600,
            claim.generation,
        )
        .unwrap();

        let current = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert!(
            projection
                .target_content
                .contains("  - 📥 #address ⟦effect:1⟧\n"),
            "the first prior effect stays pending:\n{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains("  - 📥 #address ⟦effect:3⟧\n"),
            "the second prior effect stays pending:\n{}",
            projection.target_content
        );
        assert!(
            projection.target_content.contains(&format!(
                "  - 🚧 [#{owner}#{}] #address\n",
                claim.generation
            )),
            "only the newly-added bare occurrence is running:\n{}",
            projection.target_content
        );
        assert_eq!(
            projection.target_content.matches("🚧 [#").count(),
            1,
            "one claim attempt must project onto one nested effect"
        );
    }

    #[test]
    fn claim_projection_marks_only_the_exact_duplicate_effect() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(
            dir.path(),
            "- release + publish ⟦effect:1⟧\n- release + publish ⟦effect:2⟧\n",
        );
        crate::queue_claim::claim(
            &doc,
            "release + publish ⟦effect:2⟧",
            "subagent:release-2",
            600,
        )
        .unwrap();

        let projection =
            derive_claim_runtime_projection(&doc, &std::fs::read_to_string(&doc).unwrap(), None)
                .unwrap();
        assert!(
            projection
                .target_content
                .contains("- 📥 release + publish ⟦effect:1⟧\n"),
            "{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains("- 🟡 [#subagent:release-2#1] release + publish ⟦effect:2⟧\n"),
            "{}",
            projection.target_content
        );
        assert!(
            !projection
                .target_content
                .contains("- 🟡 release + publish ⟦effect:1⟧\n"),
            "{}",
            projection.target_content
        );
    }

    #[test]
    fn running_binding_projects_only_its_matching_bare_queue_row() {
        let dir = tempfile::tempdir().unwrap();
        let item = "#gh-issue https://github.com/example/project/issues/299";
        let unrelated = "#gh-issue https://github.com/example/project/issues/300";
        let doc = write_claim_projection_doc(dir.path(), &format!("- {item}\n- {unrelated}\n"));
        crate::queue_claim::claim(&doc, item, "subagent:gh299", 600).unwrap();
        crate::queue_claim::start_attempt(&doc, item, "subagent:gh299", "/root/gh299", 600, 1)
            .unwrap();

        // Model a stale visible cut after the durable worker binding survived a
        // controller handoff: the exact running row is bare and its sibling is
        // unrelated. Reprojection must repair only the bound attempt's row.
        let stale = std::fs::read_to_string(&doc).unwrap();
        let projection = derive_claim_runtime_projection(&doc, &stale, None).unwrap();

        assert!(projection.changed);
        assert!(
            projection
                .target_content
                .contains(&format!("- 🚧 [#subagent:gh299#1] {item}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            projection
                .target_content
                .contains(&format!("- 📥 {unrelated}\n")),
            "{}",
            projection.target_content
        );
        assert!(
            !projection
                .target_content
                .contains(&format!("- 🚧 {unrelated}\n")),
            "{}",
            projection.target_content
        );
    }

    #[test]
    fn running_id_claim_projects_onto_exact_tracked_item_alias() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("sdk-demo.md");
        let id_head = "do [#rebaseexistingproject]";
        let question = "Why can't we just rebase the existing Project source code into the aggregate PR branch with the fixes?";
        let initial = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:backlog -->\n- [ ] [#rebaseexistingproject] {question}\n<!-- /agent:backlog -->\n\n\
             <!-- agent:queue subagents go -->\n- {id_head}\n- unrelated\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &initial).unwrap();
        crate::queue_claim::claim(&doc, id_head, "subagent:project_rebase_review", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            id_head,
            "subagent:project_rebase_review",
            "/root/project_rebase_review",
            600,
            1,
        )
        .unwrap();

        // Model the authoritative cut observed in sdk-demo.md: the tracked
        // backlog row and id mirror are gone, but its exact prose remains live.
        let current = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:backlog -->\n<!-- /agent:backlog -->\n\n\
             <!-- agent:queue subagents go -->\n- {question}\n- unrelated\n<!-- /agent:queue -->\n"
        );
        let projection = derive_claim_runtime_projection(&doc, &current, None).unwrap();
        assert!(
            projection.target_content.contains(&format!(
                "- 🚧 [#subagent:project_rebase_review#1] {question}\n"
            )),
            "{}",
            projection.target_content
        );
        assert!(projection.target_content.contains("- 📥 unrelated\n"));
        assert!(!projection.target_content.contains("- 🚧 unrelated\n"));

        let claims = crate::queue_claim::claim_states_for_content(&doc, &current).unwrap();
        assert_eq!(claims.len(), 1, "{claims:#?}");
        assert_eq!(claims[0].item_text, question);
        assert_eq!(
            claims[0].state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
    }

    #[test]
    fn manually_struck_row_with_live_claim_stays_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let item = "#gh-issue https://github.com/example/project/issues/299";
        let doc = write_claim_projection_doc(dir.path(), &format!("- {item}\n"));
        crate::queue_claim::claim(&doc, item, "subagent:gh299", 600).unwrap();
        crate::queue_claim::start_attempt(&doc, item, "subagent:gh299", "/root/gh299", 600, 1)
            .unwrap();

        let live = std::fs::read_to_string(&doc).unwrap();
        let live_projection = derive_claim_runtime_projection(&doc, &live, None).unwrap();
        assert_eq!(
            live_projection
                .target_content
                .matches(&format!("- 🚧 [#subagent:gh299#1] {item}\n"))
                .count(),
            1,
            "a live worked row must project exactly one typed lifecycle marker: {}",
            live_projection.target_content
        );

        // The operator's strike is terminal document authority even while the
        // old exact attempt remains in durable state.
        let terminal = live_projection.target_content.replace(
            &format!("- 🚧 [#subagent:gh299#1] {item}\n"),
            &format!("- ~~{item}~~\n"),
        );
        let terminal_projection = derive_claim_runtime_projection(&doc, &terminal, None).unwrap();
        assert!(
            terminal_projection
                .target_content
                .contains(&format!("- ~~{item}~~\n")),
            "{}",
            terminal_projection.target_content
        );
    }

    /// `#strikeisterminal`: finished-work evidence agrees with a strike. A
    /// struck row whose worker reported (receipt) or whose completion cell is
    /// still in the exchange stays struck; before, the claim projection
    /// reopened it as `❔` and the next pass painted `☑️` / `🔄` (live
    /// `release_promotion_concurrency` / `tmux_auto_sync`, 2026-10-26).
    #[test]
    fn struck_row_with_receipt_or_completion_cell_is_never_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let receipted = "do [#release-promotion-concurrency]";
        let celled = "tmux pane auto sync is not working. Sync Tmux Panes works.";
        let doc =
            write_claim_projection_doc(dir.path(), &format!("- 🚧 {receipted}\n- 🚧 {celled}\n"));
        let mut cells = String::new();
        for (item, owner) in [
            (receipted, "subagent:release_promotion_concurrency"),
            (celled, "subagent:tmux_auto_sync"),
        ] {
            let (_, claimed) = crate::queue_claim::claim(&doc, item, owner, 600).unwrap();
            let running = crate::queue_claim::start_attempt(
                &doc,
                item,
                owner,
                &format!("/root/{owner}"),
                600,
                claimed.generation,
            )
            .unwrap();
            cells.push_str(
                &agent_doc_document::subagent_completion::cell_with_response(
                    &running.owner,
                    &running.item_text,
                    &crate::queue_claim::completion_feedback_key(&running).unwrap(),
                    "Done; tests pass.",
                )
                .unwrap(),
            );
            cells.push_str("\n\n");
            crate::queue_claim::report_attempt(&doc, item, Some(running.generation)).unwrap();
            crate::claim_release_receipt::capture_response_for_attempt(
                &doc,
                item,
                running.generation,
                "Done; tests pass.",
            )
            .unwrap();
            crate::claim_release_receipt::release(
                &doc,
                item,
                crate::claim_release_receipt::ReleaseKind::Reported,
            )
            .unwrap();
        }
        let disk = std::fs::read_to_string(&doc).unwrap();
        let struck = disk
            .replace(
                "<!-- agent:queue go -->\n",
                &format!(
                    "<!-- agent:exchange patch=append -->\n{cells}<!-- /agent:exchange -->\n\n<!-- agent:queue go -->\n"
                ),
            )
            .replace(&format!("- 🚧 {receipted}\n"), &format!("- ~~{receipted}~~\n"))
            .replace(&format!("- 🚧 {celled}\n"), &format!("- ~~{celled}~~\n"));
        assert!(
            agent_doc_document::subagent_completion::completion_evidence(&struck).len() == 2,
            "fixture must carry both completion cells: {struck}"
        );

        let projection = derive_claim_runtime_projection(&doc, &struck, None).unwrap();
        for head in [receipted, celled] {
            assert!(
                projection
                    .target_content
                    .contains(&format!("- ~~{head}~~\n")),
                "{head:?} must stay struck: {}",
                projection.target_content
            );
        }
        assert!(
            !projection.target_content.contains('❔')
                && !projection.target_content.contains("🔄")
                && !projection.target_content.contains("- ☑️"),
            "{}",
            projection.target_content
        );
    }

    /// `#strikeisterminal`, per queue: replay of `haiven-dev/tasks/sdk/game-sessions.md`
    /// (2026-10-28). At 06:01Z `--ack-id` struck four reported heads; at 06:02Z
    /// `backlog requeue` appended a fresh live row per id beside the struck
    /// one. A new claim must mark only the live row. It used to also reopen
    /// the struck row (`❔`, then `🟡`), which left two identical claimed rows
    /// in `agent:run`. The rows then stayed doubled through `☑️`.
    #[test]
    fn claim_on_requeued_row_never_reopens_its_struck_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let heads = [
            "do [#publish-session-contracts]",
            "do [#session-liveness-resume]",
            "do [#session-ws-events]",
            "do [#session-roster-list-update]",
        ];
        let mut body = String::from("- ~~do [#commitpush]~~\n");
        for head in heads {
            body.push_str(&format!("- ~~{head}~~\n"));
        }
        for head in heads {
            body.push_str(&format!("- 📥 {head}\n"));
        }
        let doc = write_claim_projection_doc(dir.path(), &body);
        let effects = FakeEffects::with_current(std::fs::read_to_string(&doc).unwrap());

        for (index, head) in heads.iter().enumerate() {
            let owner = format!("subagent:row-{index}");
            let (_, claimed) = crate::queue_claim::claim(&doc, head, &owner, 600).unwrap();
            project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap();
            let projected = std::fs::read_to_string(&doc).unwrap();
            let claimed_row = format!("- 🟡 [#{owner}#{}] {head}\n", claimed.generation);
            assert_eq!(
                projected.matches(&claimed_row).count(),
                1,
                "exactly one row may carry the claim: {projected}"
            );
            assert!(
                projected.contains(&format!("- ~~{head}~~\n")),
                "the earlier attempt's struck row must stay struck: {projected}"
            );
            assert!(!projected.contains('❔'), "{projected}");
        }

        // Running and Reported keep the single row through the whole cycle.
        for (index, head) in heads.iter().enumerate() {
            let owner = format!("subagent:row-{index}");
            let running = crate::queue_claim::start_attempt(
                &doc,
                head,
                &owner,
                &format!("/root/{owner}"),
                600,
                1,
            )
            .unwrap();
            crate::queue_claim::report_attempt(&doc, head, Some(running.generation)).unwrap();
        }
        project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap();
        let reported = std::fs::read_to_string(&doc).unwrap();
        for (index, head) in heads.iter().enumerate() {
            assert_eq!(
                reported
                    .matches(&format!("- ☑️ [#subagent:row-{index}#1] {head}\n"))
                    .count(),
                1,
                "{reported}"
            );
            assert_eq!(reported.matches(&format!("- ~~{head}~~\n")).count(), 1);
        }
        // The projection is a fixpoint: a fresh pass changes nothing.
        let settled = derive_claim_runtime_projection(&doc, &reported, None).unwrap();
        assert!(!settled.changed, "{}", settled.target_content);
    }

    /// `#nostuckidentity`: the struck `#adversarial-pr` and the new live
    /// `#adversarial-pr` under haiven-api pull 869 shared one claim identity.
    /// Admission observed `bare` and `🟡`, rolled the claim back
    /// (`claim_projection_unrepresentable`), and held dispatch. The live
    /// instruction is claimed. The struck copy stays struck. No second live
    /// row is inserted.
    #[test]
    fn claim_of_a_live_row_beside_its_struck_copy_admits() {
        let dir = tempfile::tempdir().unwrap();
        let parent = "https://github.com/haiven-dev/haiven-api/pull/869";
        let other = "https://github.com/haiven-dev/haiven-api/pull/870";
        let body = format!(
            "- ### {parent}\n  \
             - %% fix(chat): retry a failed fpe evaluation in shadow mode %%\n  \
             - ~~#address [#q-e41a2f57cc1f]~~\n  \
             - ~~#adversarial-pr~~\n  \
             - 📥 #adversarial-pr\n\
             - ### {other}\n  \
             - ~~#adversarial-pr~~\n"
        );
        let doc = write_claim_projection_doc(dir.path(), &body);
        let effects = FakeEffects::default();

        let (outcome, claim) = claim_with_runtime_projection(
            &effects,
            &doc,
            "#adversarial-pr",
            "subagent:nostuck",
            600,
        )
        .expect("the live instruction admits beside its struck copy");
        assert_eq!(outcome, agent_doc_queue::queue_claim::ClaimOutcome::Created);
        assert_eq!(claim.item_text, format!("{parent}: #adversarial-pr"));
        assert_eq!(claim.generation, 1);

        let projected = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            projected.matches("~~#adversarial-pr~~").count(),
            2,
            "both struck copies stay struck and no extra row is inserted: {projected}"
        );
        assert_eq!(
            projected
                .lines()
                .filter(|line| line.contains("🟡") && line.contains("#adversarial-pr"))
                .count(),
            1,
            "{projected}"
        );
        assert!(
            projected.contains(&format!("- ### {parent}\n")),
            "the parent is not painted as the claimed row: {projected}"
        );
        assert!(
            projected.contains("- ~~#address [#q-e41a2f57cc1f]~~"),
            "{projected}"
        );
        assert!(
            !projected.contains("⟦effect:"),
            "admission must not invent an effect row: {projected}"
        );
        assert_eq!(
            crate::queue_claim::load_ledger(&doc).unwrap().claims.len(),
            1
        );
        let lineage = crate::queue_lineage::load(&doc).unwrap();
        assert!(
            crate::queue_lineage::admission_refused_identities(&lineage).is_empty(),
            "a successful admission does not hold dispatch"
        );
        assert!(
            crate::subagent_dispatch::admission_refused_heads_for_content(&doc, &projected)
                .is_empty()
        );
    }

    /// `#nostuckidentity`: the same collision for an id-backed requeue.
    /// `~~do [#id]~~` beside `do [#id]` must not roll the new claim back.
    #[test]
    fn claim_of_a_requeued_id_beside_its_struck_copy_admits() {
        let dir = tempfile::tempdir().unwrap();
        let head = "do [#requeue-me]";
        let doc = write_claim_projection_doc(dir.path(), &format!("- ~~{head}~~\n- 📥 {head}\n"));
        let effects = FakeEffects::default();

        let (_, claim) =
            claim_with_runtime_projection(&effects, &doc, head, "subagent:requeue", 600)
                .expect("the requeued id admits beside its struck copy");
        assert_eq!(claim.item_text, head);

        let projected = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            projected.matches(&format!("- ~~{head}~~\n")).count(),
            1,
            "{projected}"
        );
        assert_eq!(
            projected
                .lines()
                .filter(|line| line.contains("🟡") && line.contains(head))
                .count(),
            1,
            "{projected}"
        );
        assert_eq!(projected.matches(head).count(), 2, "{projected}");
        assert!(
            crate::queue_lineage::admission_refused_identities(
                &crate::queue_lineage::load(&doc).unwrap()
            )
            .is_empty()
        );
    }

    #[test]
    fn claim_projection_rebases_on_editor_authority_cut() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_claim_projection_doc(dir.path(), "- dispatched worker work\n");
        crate::queue_claim::claim(&doc, "dispatched worker work", "subagent:worker", 600).unwrap();
        let disk = std::fs::read_to_string(&doc).unwrap();
        let editor = disk.replace(
            "- dispatched worker work\n",
            "- operator unsaved sibling\n- dispatched worker work\n",
        );
        let effects = FakeEffects::with_current(editor);

        assert!(project_claim_runtime_state_with_effects(&effects, &doc, None).unwrap());
        let projected = std::fs::read_to_string(&doc).unwrap();
        assert!(
            projected.contains("- operator unsaved sibling"),
            "{projected}"
        );
        assert!(
            !projected.contains("📥 operator unsaved sibling"),
            "{projected}"
        );
        assert!(
            projected.contains("- 🟡 [#subagent:worker#1] dispatched worker work"),
            "{projected}"
        );
    }

    /// `#sdkdocumentselfheal`: a terminal operator-request row is durable
    /// proof that its same-id Todo receipt can close. Full background repair
    /// must fold that proof even when no later foreground preflight occurs.
    #[test]
    fn full_runtime_projection_closes_only_terminal_operator_request_todo() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let request_id = "subagent-operator-request-sdk-self-heal";
        let document = format!(
            "<!-- agent:queue -->\n- ~~[#{request_id}]: integrate~~\n<!-- /agent:queue -->\n\
             <!-- agent:todo -->\n\
             - [ ] [#{request_id}] Integrate the completed worker result\n\
             - [ ] [#ordinary-sdk-work] Keep real SDK work open\n\
             <!-- /agent:todo -->\n"
        );
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &document).unwrap();
        let effects = FakeEffects::with_current(document);

        assert_eq!(
            project_all_queue_runtime_state_once_with_effects(&effects, &doc).unwrap(),
            QueueRuntimeProjectionOnceOutcome::Settled { changed: true }
        );
        let projected = std::fs::read_to_string(&doc).unwrap();
        assert!(
            projected.contains(&format!("- [x] [#{request_id}]")),
            "{projected}"
        );
        assert!(
            projected.contains("- [ ] [#ordinary-sdk-work] Keep real SDK work open"),
            "{projected}"
        );
        assert!(
            project_all_queue_runtime_state_once_with_effects(&effects, &doc).unwrap()
                == QueueRuntimeProjectionOnceOutcome::Settled { changed: false },
            "the repaired projection must be a fixpoint"
        );
    }

    /// A successful delivery call is not proof that its successor won the
    /// editor CRDT race. Background self-heal must observe that supersession
    /// and stop after one attempt instead of competing with the operator.
    #[test]
    fn background_runtime_projection_never_retries_a_superseded_editor_cut() {
        struct SupersededEffects {
            current: RefCell<String>,
            convergence_attempts: Cell<usize>,
        }

        impl QueueRuntimeProjectionEffects for SupersededEffects {
            fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
                Ok(self.current.borrow().clone())
            }

            fn converge_document_or_disk(
                &self,
                _file: &Path,
                _target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                self.convergence_attempts
                    .set(self.convergence_attempts.get() + 1);
                // Model an operator edit superseding the repair cut while its
                // delivery is in flight.
                self.current.borrow_mut().push_str("\noperator edit wins\n");
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let request_id = "subagent-operator-request-superseded-self-heal";
        let current = format!(
            "<!-- agent:queue -->\n- ~~[#{request_id}]~~\n<!-- /agent:queue -->\n\
             <!-- agent:todo -->\n- [ ] [#{request_id}] Close only after terminal proof\n<!-- /agent:todo -->\n"
        );
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &current).unwrap();
        let effects = SupersededEffects {
            current: RefCell::new(current),
            convergence_attempts: Cell::new(0),
        };
        let request = ensure_queue_projection_repair_request(
            &doc,
            queue_repair_generation(&doc).unwrap(),
            "ordinary_projection_reconcile",
        )
        .unwrap();

        assert_eq!(
            project_all_queue_runtime_state_once_for_generation_with_effects(
                &effects,
                &doc,
                request.generation,
            )
            .unwrap(),
            QueueRuntimeProjectionOnceOutcome::Superseded,
            "a superseded background CAS must defer"
        );
        assert_eq!(effects.convergence_attempts.get(), 1);
        assert_eq!(
            load_queue_projection_repair_request(&doc).unwrap(),
            Some(request),
            "operator CAS supersession must retain the exact durable request"
        );
    }

    fn upsert_test_state(doc: &Path, state_kind: &str, payload_json: String) {
        let root = agent_doc_fs::find_project_root(doc).unwrap();
        let document_hash = agent_doc_hash::path_hash(doc).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                document_hash,
                state_kind: state_kind.to_string(),
                canonical_path: doc.canonicalize().unwrap().display().to_string(),
                payload_json,
                updated_at_secs: crate::queue_claim::claim_clock_now_secs(),
            },
        )
        .unwrap();
    }

    #[test]
    fn clean_slate_clears_only_attempt_projection_state_and_reprojects_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = "<!-- agent:queue -->\n- repair projection drift\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();

        let (_, mut claim) =
            crate::queue_claim::claim(&doc, "repair projection drift", "subagent:finished", 60)
                .unwrap();
        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Lost;
        claim.expires_at_secs = 0;
        let claims = agent_doc_queue::queue_claim::QueueClaimLedger {
            claims: vec![claim.clone()],
            cancellations: Vec::new(),
        };
        upsert_test_state(
            &doc,
            agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
            serde_json::to_string(&claims).unwrap(),
        );
        upsert_test_state(
            &doc,
            crate::queue_lineage::QUEUE_LINEAGE_STATE_KIND,
            serde_json::to_string(&crate::queue_lineage::QueueLineageLedger::default()).unwrap(),
        );
        upsert_test_state(&doc, "operator_delete_tombstones", "{}".to_string());

        let effects = FakeEffects::with_current(content);
        let outcome = clean_slate_with_effects(&effects, &doc).unwrap();
        assert_eq!(outcome.cleared_claims, 1);
        assert_eq!(outcome.cleared_release_receipts, 0);
        assert_eq!(
            outcome.projection,
            QueueRuntimeProjectionOnceOutcome::Settled { changed: true }
        );
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        assert!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .is_empty()
        );

        let root = agent_doc_fs::find_project_root(&doc).unwrap();
        let document_hash = agent_doc_hash::path_hash(&doc).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        for preserved in [
            crate::queue_lineage::QUEUE_LINEAGE_STATE_KIND,
            "operator_delete_tombstones",
        ] {
            assert!(
                agent_doc_sqlite::state_store::load_queue_document_state_from_db(
                    &conn,
                    &document_hash,
                    preserved,
                )
                .unwrap()
                .is_some(),
                "clean-slate removed preserved state family {preserved}"
            );
        }
        let projected = std::fs::read_to_string(&doc).unwrap();
        assert!(
            projected.contains("- 📥 repair projection drift"),
            "{projected}"
        );
    }

    #[test]
    fn clean_slate_supersession_durably_requests_and_wakes_background_repair() {
        use std::cell::{Cell, RefCell};

        struct SupersededCleanSlateEffects {
            current: RefCell<String>,
            convergence_attempts: Cell<usize>,
        }

        impl QueueRuntimeProjectionEffects for SupersededCleanSlateEffects {
            fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
                Ok(self.current.borrow().clone())
            }

            fn converge_document_or_disk(
                &self,
                _file: &Path,
                _target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                self.convergence_attempts
                    .set(self.convergence_attempts.get() + 1);
                self.current.borrow_mut().push_str("\nnewer operator cut\n");
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = "<!-- agent:queue -->\n- repair after reset\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();
        let (_, mut claim) =
            crate::queue_claim::claim(&doc, "repair after reset", "subagent:lost", 60).unwrap();
        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Lost;
        claim.expires_at_secs = 0;
        upsert_test_state(
            &doc,
            agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
            serde_json::to_string(&agent_doc_queue::queue_claim::QueueClaimLedger {
                claims: vec![claim],
                cancellations: Vec::new(),
            })
            .unwrap(),
        );
        let effects = SupersededCleanSlateEffects {
            current: RefCell::new(content.to_string()),
            convergence_attempts: Cell::new(0),
        };

        let outcome = clean_slate_with_effects(&effects, &doc).unwrap();
        assert_eq!(
            outcome.projection,
            QueueRuntimeProjectionOnceOutcome::Superseded
        );
        assert_eq!(effects.convergence_attempts.get(), 1);
        let request = load_queue_projection_repair_request(&doc)
            .unwrap()
            .expect("superseded projection must enqueue durable repair");
        assert_eq!(request.generation, 1);
        assert_eq!(request.reason, "clean_slate_projection_superseded");
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("queue_clean_slate_reset_committed"), "{ops}");
    }

    #[test]
    fn clean_slate_projection_error_keeps_committed_reset_auditable_and_enqueued() {
        struct ProjectionErrorEffects;

        impl QueueRuntimeProjectionEffects for ProjectionErrorEffects {
            fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
                bail!("injected projection read failure")
            }

            fn converge_document_or_disk(
                &self,
                _file: &Path,
                _target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                unreachable!()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = "<!-- agent:queue -->\n- repair after error\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();
        let (_, mut claim) =
            crate::queue_claim::claim(&doc, "repair after error", "subagent:lost", 60).unwrap();
        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Lost;
        claim.expires_at_secs = 0;
        upsert_test_state(
            &doc,
            agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
            serde_json::to_string(&agent_doc_queue::queue_claim::QueueClaimLedger {
                claims: vec![claim],
                cancellations: Vec::new(),
            })
            .unwrap(),
        );

        let error = clean_slate_with_effects(&ProjectionErrorEffects, &doc).unwrap_err();
        assert!(error.to_string().contains("durably deferred"), "{error:#}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        let request = load_queue_projection_repair_request(&doc)
            .unwrap()
            .expect("projection error must enqueue durable repair");
        assert_eq!(request.generation, 1);
        assert_eq!(request.reason, "clean_slate_projection_error");
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("queue_clean_slate_reset_committed"), "{ops}");
    }

    #[test]
    fn pre_reset_self_heal_generation_cannot_write_after_reset() {
        use std::cell::Cell;

        struct ResetDuringAuthorityRead {
            current: String,
            reset: Cell<bool>,
            writes: Cell<usize>,
        }

        impl QueueRuntimeProjectionEffects for ResetDuringAuthorityRead {
            fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
                if !self.reset.replace(true) {
                    let reset = agent_doc_controller_io::project_controller::queue_clean_slate_reset_for_file(file)?;
                    assert_eq!(reset.generation, 1);
                }
                Ok(self.current.clone())
            }

            fn converge_document_or_disk(
                &self,
                _file: &Path,
                _target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                self.writes.set(self.writes.get() + 1);
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = "<!-- agent:queue -->\n- stale marker candidate\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();
        let effects = ResetDuringAuthorityRead {
            current: content.to_string(),
            reset: Cell::new(false),
            writes: Cell::new(0),
        };

        assert_eq!(
            project_all_queue_runtime_state_once_with_effects(&effects, &doc).unwrap(),
            QueueRuntimeProjectionOnceOutcome::Superseded
        );
        assert_eq!(effects.writes.get(), 0, "old generation must not write");
        assert_eq!(queue_repair_generation(&doc).unwrap(), 1);
    }

    #[test]
    fn old_self_heal_clear_cannot_retire_a_newer_repair_request() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(
            &doc,
            "<!-- agent:queue -->\n- generation fence\n<!-- /agent:queue -->\n",
        )
        .unwrap();

        let first =
            agent_doc_controller_io::project_controller::queue_clean_slate_reset_for_file(&doc)
                .unwrap();
        assert_eq!(first.generation, 1);
        let first_request = ensure_queue_projection_repair_request(&doc, 1, "first").unwrap();
        let second =
            agent_doc_controller_io::project_controller::queue_clean_slate_reset_for_file(&doc)
                .unwrap();
        assert_eq!(second.generation, 2);
        let second_request = ensure_queue_projection_repair_request(&doc, 2, "second").unwrap();
        assert!(second_request.request_generation > first_request.request_generation);

        let source = std::fs::read_to_string(&doc).unwrap();
        let stale_target = source.replace("generation fence", "stale generation marker");
        assert_eq!(
            agent_doc_controller_io::project_controller::converge_queue_projection_for_generation(
                &doc,
                &stale_target,
                &source,
                "stale_generation_test",
                1,
                agent_doc_controller_io::project_controller::QueueProjectionWriter::LifecycleOwner,
            )
            .unwrap(),
            agent_doc_controller_io::project_controller::QueueProjectionGenerationWriteOutcome::Superseded,
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), source);

        assert!(!clear_queue_projection_repair_request(&doc, &first_request).unwrap());
        let request = load_queue_projection_repair_request(&doc)
            .unwrap()
            .expect("new request must survive old worker settlement");
        assert_eq!(request.generation, 2);
        assert_eq!(request.reason, "second");
        assert!(clear_queue_projection_repair_request(&doc, &second_request).unwrap());
        assert!(
            load_queue_projection_repair_request(&doc)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn ordinary_projection_request_is_durable_idempotent_and_exactly_consumed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(
            &doc,
            "<!-- agent:queue -->\n- ordinary drift\n<!-- /agent:queue -->\n",
        )
        .unwrap();

        let generation = queue_repair_generation(&doc).unwrap();
        let first = ensure_queue_projection_repair_request(
            &doc,
            generation,
            "ordinary_projection_reconcile",
        )
        .unwrap();
        // A retry or restarted supervisor reuses the durable token rather than
        // manufacturing a retry storm.
        let restarted =
            ensure_queue_projection_repair_request(&doc, generation, "ordinary_projection_retry")
                .unwrap();
        assert_eq!(restarted, first);
        assert_eq!(
            load_queue_projection_repair_request(&doc).unwrap(),
            Some(first.clone())
        );

        let mut stale = first.clone();
        stale.request_generation = stale.request_generation.saturating_sub(1);
        assert!(!clear_queue_projection_repair_request(&doc, &stale).unwrap());
        assert_eq!(
            load_queue_projection_repair_request(&doc).unwrap(),
            Some(first.clone())
        );
        assert!(clear_queue_projection_repair_request(&doc, &first).unwrap());
        assert!(
            load_queue_projection_repair_request(&doc)
                .unwrap()
                .is_none()
        );

        let next = ensure_queue_projection_repair_request(
            &doc,
            generation,
            "ordinary_projection_reconcile",
        )
        .unwrap();
        assert!(next.request_generation > first.request_generation);
    }

    #[test]
    fn ordinary_projection_error_leaves_its_durable_request_for_restart() {
        struct ReadErrorEffects;

        impl QueueRuntimeProjectionEffects for ReadErrorEffects {
            fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
                bail!("injected ordinary projection read error")
            }

            fn converge_document_or_disk(
                &self,
                _file: &Path,
                _target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                unreachable!()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(
            &doc,
            "<!-- agent:queue -->\n- error recovery\n<!-- /agent:queue -->\n",
        )
        .unwrap();
        let request = ensure_queue_projection_repair_request(
            &doc,
            queue_repair_generation(&doc).unwrap(),
            "ordinary_projection_reconcile",
        )
        .unwrap();

        let error = project_all_queue_runtime_state_once_for_generation_with_effects(
            &ReadErrorEffects,
            &doc,
            request.generation,
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected ordinary"));
        assert_eq!(
            load_queue_projection_repair_request(&doc).unwrap(),
            Some(request),
            "a replacement supervisor must be able to resume the exact request"
        );
    }

    #[test]
    fn production_repair_wake_runs_one_unchanged_worker_then_quiesces() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let initial = "<!-- agent:queue -->\n- already settled\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, initial).unwrap();
        // Normalize the fixture before the measured request/wake/worker cycle.
        let setup_effects = FakeEffects::with_current(initial);
        project_all_queue_runtime_state_once_with_effects(&setup_effects, &doc).unwrap();
        let content = std::fs::read_to_string(&doc).unwrap();
        let wake_count = Cell::new(0usize);
        let generation = queue_repair_generation(&doc).unwrap();

        // External recovery records one durable request and publishes exactly
        // one maintenance wake through the same production helper.
        let requested = ensure_queue_projection_repair_request_with_wake(
            &doc,
            generation,
            "external_recovery",
            true,
            |_| {
                wake_count.set(wake_count.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(wake_count.get(), 1);

        // The idle watcher consumes that edge, reuses the token without
        // publishing a self-wake, and runs one unchanged generation-fenced
        // worker.
        let worker_request = ensure_queue_projection_repair_request_with_wake(
            &doc,
            generation,
            "ordinary_projection_reconcile",
            false,
            |_| panic!("idle consumption must not publish its own delivery wake"),
        )
        .unwrap();
        assert_eq!(worker_request, requested);
        assert_eq!(wake_count.get(), 1);
        let effects = FakeEffects::with_current(content);
        assert_eq!(
            project_all_queue_runtime_state_once_for_generation_with_effects(
                &effects,
                &doc,
                worker_request.generation,
            )
            .unwrap(),
            QueueRuntimeProjectionOnceOutcome::Settled { changed: false }
        );
        assert!(clear_queue_projection_repair_request(&doc, &worker_request).unwrap());
        assert!(
            load_queue_projection_repair_request(&doc)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            wake_count.get(),
            1,
            "settlement must publish no successor wake"
        );

        let root = agent_doc_fs::find_project_root(&doc).unwrap();
        let document_hash = agent_doc_hash::path_hash(&doc).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        let sequence = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
            &conn,
            &document_hash,
            agent_doc_queue::queue_repair_generation::QUEUE_PROJECTION_REPAIR_SEQUENCE_STATE_KIND,
        )
        .unwrap()
        .expect("repair sequence")
        .payload_json;
        let sequence: agent_doc_queue::queue_repair_generation::QueueProjectionRepairSequence =
            serde_json::from_str(&sequence).unwrap();
        assert_eq!(sequence.generation, requested.request_generation);
    }

    #[test]
    fn clean_slate_refuses_a_live_worker_or_completion_handoff_without_clearing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = "<!-- agent:queue -->\n- live worker\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();
        crate::queue_claim::claim(&doc, "live worker", "subagent:live", 3600).unwrap();
        let effects = FakeEffects::with_current(content);
        let error = clean_slate_with_effects(&effects, &doc).unwrap_err();
        assert!(error.to_string().contains("claimed/running/reported"));
        assert_eq!(
            crate::queue_claim::load_ledger(&doc).unwrap().claims.len(),
            1
        );

        let completion = agent_doc_document::subagent_completion::cell(
            "subagent:finished",
            "live worker",
            "completion-key",
        );
        let with_completion =
            format!("<!-- agent:exchange -->\n{completion}\n<!-- /agent:exchange -->\n{content}");
        std::fs::write(&doc, &with_completion).unwrap();
        let effects = FakeEffects::with_current(with_completion);
        let error = clean_slate_with_effects(&effects, &doc).unwrap_err();
        assert!(error.to_string().contains("worker completion handoff"));
        assert_eq!(
            crate::queue_claim::load_ledger(&doc).unwrap().claims.len(),
            1
        );
    }

    #[test]
    fn clean_slate_refuses_reported_recovered_and_release_receipt_authority() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content =
            "<!-- agent:queue -->\n- preserve response authority\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();

        let (_, mut claim) =
            crate::queue_claim::claim(&doc, "preserve response authority", "subagent:reported", 60)
                .unwrap();
        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Reported;
        upsert_test_state(
            &doc,
            agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
            serde_json::to_string(&agent_doc_queue::queue_claim::QueueClaimLedger {
                claims: vec![claim.clone()],
                cancellations: Vec::new(),
            })
            .unwrap(),
        );
        let effects = FakeEffects::with_current(content);
        let error = clean_slate_with_effects(&effects, &doc).unwrap_err();
        assert!(
            error.to_string().contains("reported or recovered"),
            "{error:#}"
        );
        assert_eq!(
            crate::queue_claim::load_ledger(&doc).unwrap().claims,
            vec![claim.clone()]
        );

        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Lost;
        claim.lost_from = Some(agent_doc_queue::queue_claim::QueueClaimState::Running);
        claim.completion_recovered_after_loss = true;
        upsert_test_state(
            &doc,
            agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
            serde_json::to_string(&agent_doc_queue::queue_claim::QueueClaimLedger {
                claims: vec![claim.clone()],
                cancellations: Vec::new(),
            })
            .unwrap(),
        );
        let error = clean_slate_with_effects(&effects, &doc).unwrap_err();
        assert!(
            error.to_string().contains("reported or recovered"),
            "{error:#}"
        );
        assert_eq!(
            crate::queue_claim::load_ledger(&doc).unwrap().claims,
            vec![claim.clone()]
        );

        upsert_test_state(
            &doc,
            agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
            serde_json::to_string(&agent_doc_queue::queue_claim::QueueClaimLedger::default())
                .unwrap(),
        );
        let response = agent_doc_queue::claim_release_receipt::CapturedQueueResponse::new(
            "response-id".to_string(),
            "authoritative worker response",
        )
        .unwrap();
        let receipt = agent_doc_queue::claim_release_receipt::ClaimReleaseReceipt {
            identity: claim.identity.clone(),
            item_text: claim.item_text.clone(),
            owner: claim.owner.clone(),
            generation: claim.generation,
            completion_recovered_after_loss: true,
            owner_session: None,
            publication_state: None,
            claimed_at_secs: claim.claimed_at_secs,
            worker_id: Some("worker-1".to_string()),
            completion_key: Some("completion-key".to_string()),
            response: Some(response.clone()),
            released_at_secs: 1,
            expires_at_secs: 2,
            attempt_closed_at_secs: None,
        };
        upsert_test_state(
            &doc,
            agent_doc_queue::claim_release_receipt::CLAIM_RELEASE_RECEIPTS_STATE_KIND,
            serde_json::to_string(
                &agent_doc_queue::claim_release_receipt::ClaimReleaseReceiptLedger {
                    receipts: vec![receipt.clone()],
                },
            )
            .unwrap(),
        );
        let error = clean_slate_with_effects(&effects, &doc).unwrap_err();
        assert!(
            error.to_string().contains("await integration/strike"),
            "{error:#}"
        );
        let retained = crate::claim_release_receipt::load(&doc).unwrap();
        assert_eq!(retained.receipts, vec![receipt]);
        assert_eq!(retained.receipts[0].response.as_ref(), Some(&response));
    }
}

/// `#waitingitemclaimmarker`: an operator-answered waiting item is agent-owned
/// dispatch work (`#waitingitemnext`), so its claim must project `🟡` onto the
/// visible head. The runtime projector used to skip every waiting-item head,
/// settle with nothing written, and return spawn permission while `queue
/// claims` reported the row bare; the coordinator then released and requeued
/// the claim every cycle (sdk-dev, 2026-11-04: 24+ identical responses).
#[cfg(test)]
mod waiting_item_claim_projection_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const ITEM_MARKER: &str = agent_doc_queue::queue_consume::WAITING_ON_YOU_ITEM_MARKER;
    const REPLY_MARKER: &str = agent_doc_queue::queue_consume::LEGACY_AGENT_DOC_REPLY_MARKER;

    /// The live shape: an answered item nested inside another waiting item's
    /// tree whose own attempt already reported, under a `subagents` queue.
    fn waiting_doc() -> String {
        format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
             <!-- agent:queue subagents go -->\n\
             - ### ☑️ [#subagent:outer#1] ⟦☑️ you: 0 · agent: 1 · done: 0⟧ [#outer] Check the outer result {ITEM_MARKER}\n  \
             - **Next:** agent — integrate the reported result, then close the item or ask what remains (evidence: ☑️ `subagent:outer#1`) ▫️ {REPLY_MARKER}\n  \
             - ⟦📥 you: 0 · agent: 1 · done: 0⟧ [#answered] Decide how downloads are served {ITEM_MARKER}\n    \
             - **Next:** agent — pick up your reply “make it public” and attempt `#answered` (evidence: your reply) ▫️ {REPLY_MARKER}\n    \
             - make it public [#q-0123456789ab]\n\
             <!-- /agent:queue -->\n\n\
             <!-- agent:todo -->\n\
             - [ ] [#outer] Check the outer result\n\
             - [ ] [#answered] Decide how downloads are served\n\
             <!-- /agent:todo -->\n"
        )
    }

    fn write_doc(root: &Path, content: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("waiting.md");
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn answered_row(content: &str) -> String {
        content
            .lines()
            .find(|line| line.contains("[#answered]") && line.contains(ITEM_MARKER))
            .unwrap_or_else(|| panic!("no answered head in\n{content}"))
            .to_string()
    }

    /// Disk-backed effects. With `hide_marker`, the admission verifier's read
    /// models a replica that never shows the projected marker while the
    /// projector's own reads see it.
    #[derive(Default)]
    struct DiskEffects {
        hide_marker: RefCell<Option<String>>,
        verify_reads: Cell<usize>,
    }

    impl QueueRuntimeProjectionEffects for DiskEffects {
        fn current_document_content(&self, file: &Path, source: &str) -> Result<String> {
            let content = std::fs::read_to_string(file)?;
            if source == "queue_claim_admission_verify" {
                self.verify_reads.set(self.verify_reads.get() + 1);
                if let Some(marker) = self.hide_marker.borrow().as_deref() {
                    return Ok(content.replace(marker, ""));
                }
            }
            Ok(content)
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            anyhow::ensure!(
                std::fs::read_to_string(file)? == source_content,
                "projection must converge from the authoritative current cut"
            );
            std::fs::write(file, target_content)?;
            Ok(())
        }
    }

    #[test]
    fn claim_admission_projects_claimed_marker_onto_an_answered_waiting_item() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let effects = DiskEffects::default();

        let (_, claim) =
            claim_with_runtime_projection(&effects, &doc, "#answered", "subagent:worker", 600)
                .expect("an answered waiting item is admitted with a visible 🟡");
        assert_eq!(
            effects.verify_reads.get(),
            1,
            "admission reads the queue-claims observer"
        );

        let claimed = std::fs::read_to_string(&doc).unwrap();
        assert!(
            answered_row(&claimed).starts_with("  - 🟡 [#subagent:worker#1] ⟦"),
            "{}",
            answered_row(&claimed)
        );
        let reports = crate::queue_claim::claim_reports_for_content(&doc, &claimed).unwrap();
        let report = reports
            .iter()
            .find(|report| report.claim.generation == claim.generation)
            .unwrap();
        assert_eq!(
            report.visible_projection_state, "synchronized",
            "{report:#?}"
        );
        assert_eq!(report.observed_visible_markers, ["🟡"]);
        // The reported outer item keeps its own receipt projection.
        assert!(
            claimed.contains("- ### ☑️ [#subagent:outer#1] ⟦☑️"),
            "{claimed}"
        );

        // Closeout's waiting-status pass and the runtime projector agree on
        // one fixed point: neither strips the other's projection.
        let rerendered = agent_doc_queue::queue_consume::project_waiting_on_you_tree(&claimed, "")
            .unwrap()
            .unwrap_or_else(|| claimed.clone());
        assert!(
            answered_row(&rerendered).starts_with("  - 🟡 [#subagent:worker#1] ⟦🟡 "),
            "{}",
            answered_row(&rerendered)
        );
        std::fs::write(&doc, &rerendered).unwrap();
        assert!(
            !project_claim_item_runtime_state_with_effects(&effects, &doc, "#answered", false)
                .unwrap(),
            "the runtime projection is already settled after the waiting pass"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), rerendered);

        crate::queue_claim::start_attempt(
            &doc,
            "#answered",
            "subagent:worker",
            "worker:waiting",
            600,
            claim.generation,
        )
        .unwrap();
        assert!(
            project_claim_item_runtime_state_with_effects(&effects, &doc, "#answered", false)
                .unwrap()
        );
        let running = std::fs::read_to_string(&doc).unwrap();
        assert!(
            answered_row(&running).starts_with("  - 🚧 [#subagent:worker#1] ⟦"),
            "{}",
            answered_row(&running)
        );
    }

    #[test]
    fn requeued_waiting_item_claim_clears_its_marker() {
        use crate::claim_release_receipt::{ReleaseKind, release_attempt};

        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let effects = DiskEffects::default();
        let (_, claim) =
            claim_with_runtime_projection(&effects, &doc, "#answered", "subagent:worker", 600)
                .unwrap();
        release_attempt(
            &doc,
            "#answered",
            ReleaseKind::Requeue,
            Some(claim.generation),
        )
        .unwrap();
        project_claim_item_runtime_state_with_effects(&effects, &doc, &claim.item_text, true)
            .unwrap();
        let released = std::fs::read_to_string(&doc).unwrap();
        let row = answered_row(&released);
        assert!(row.starts_with("  - ⟦"), "{row}");
        assert!(!row.contains("[#subagent:worker#1]"), "{row}");
    }

    #[test]
    fn unrepresentable_claim_projection_refuses_admission_once_and_holds_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let content = std::fs::read_to_string(&doc).unwrap();
        assert!(
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &content)
                .unwrap()
                .iter()
                .any(|head| head.contains("[#answered]")),
            "the answered waiting item is offered for subagent dispatch"
        );

        let effects = DiskEffects::default();
        *effects.hide_marker.borrow_mut() = Some("🟡 [#subagent:worker#1] ".to_string());
        let error =
            claim_with_runtime_projection(&effects, &doc, "#answered", "subagent:worker", 600)
                .expect_err("a settled projection the queue-claims observer cannot see is refused");
        let refused = error
            .downcast_ref::<ClaimAdmissionRefused>()
            .expect("the refusal is typed");
        assert_eq!(refused.blocker, CLAIM_PROJECTION_UNREPRESENTABLE);
        assert!(
            format!("{error:#}").contains("no worker may be spawned"),
            "{error:#}"
        );

        // Compensated: no live claim, no visible marker, a terminal receipt.
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            answered_row(&after).starts_with("  - ⟦"),
            "{}",
            answered_row(&after)
        );
        let lineage = crate::queue_lineage::load(&doc).unwrap();
        assert_eq!(
            crate::queue_lineage::admission_refused_identities(&lineage),
            vec![(
                agent_doc_queue::queue_claim::claim_identity("#answered"),
                CLAIM_PROJECTION_UNREPRESENTABLE.to_string()
            )]
        );

        // One failure, one named blocker: the row is not re-offered, so the
        // coordinator cannot claim/refuse/re-claim it every cycle, and it is
        // out of the inline loop like any other held subagent head.
        assert!(
            !crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &after)
                .unwrap()
                .iter()
                .any(|head| head.contains("[#answered]")),
            "a refused admission is held from dispatch"
        );
        assert!(
            crate::queue_claim::claimed_items_for_content(&doc, &after)
                .claims(answered_row(&after).trim_start().trim_start_matches("- ")),
            "a refused admission is out of the in-session loop"
        );
        assert!(
            crate::subagent_dispatch::out_of_loop_items_for_content(&doc, &after)
                .claims(answered_row(&after).trim_start().trim_start_matches("- "))
        );

        // An explicit newer claim lifts the hold once the projection works.
        let effects = DiskEffects::default();
        let (_, reclaimed) =
            claim_with_runtime_projection(&effects, &doc, "#answered", "subagent:worker", 600)
                .expect("an explicit claim is admitted once the marker is visible");
        assert_eq!(reclaimed.generation, 2);
        let lineage = crate::queue_lineage::load(&doc).unwrap();
        assert!(crate::queue_lineage::admission_refused_identities(&lineage).is_empty());
        assert!(
            answered_row(&std::fs::read_to_string(&doc).unwrap())
                .starts_with("  - 🟡 [#subagent:worker#2] ⟦")
        );
    }

    #[test]
    fn transient_projection_failure_rolls_back_without_holding_dispatch() {
        struct RefusingEffects;
        impl QueueRuntimeProjectionEffects for RefusingEffects {
            fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
                Ok(std::fs::read_to_string(file)?)
            }
            fn converge_document_or_disk(
                &self,
                _file: &Path,
                _target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                bail!("synthetic editor delivery refusal")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let error =
            claim_with_runtime_projection(&RefusingEffects, &doc, "#answered", "subagent:w", 600)
                .unwrap_err();
        assert!(
            error.downcast_ref::<ClaimAdmissionRefused>().is_none(),
            "{error:#}"
        );
        let lineage = crate::queue_lineage::load(&doc).unwrap();
        assert!(crate::queue_lineage::admission_refused_identities(&lineage).is_empty());
    }

    /// A CRDT relay modeled as a compare-and-swap register: a projection write
    /// lands only when its `source_content` still equals the relay current,
    /// otherwise it is refused exactly as `crdt_cp_write` refuses it
    /// (`recovery=retry_crdt_merge`). For the first `race_rounds` writes a
    /// concurrent writer thread lands an unrelated CRDT edit between the
    /// projection's authority read and its CAS, so the refusal is a real
    /// consequence of the interleaving, not a scripted error.
    struct CasRelayEffects {
        current: std::sync::Mutex<String>,
        race_rounds: usize,
        converges: std::sync::atomic::AtomicUsize,
        refusals: std::sync::atomic::AtomicUsize,
        race_open: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        race_landed: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    /// The concurrent CRDT writer's half of the race channels.
    struct ConcurrentWriter {
        race_open: std::sync::mpsc::Receiver<()>,
        race_landed: std::sync::mpsc::Sender<()>,
    }

    const CONCURRENT_EDIT: &str = "concurrent operator note\n";

    impl CasRelayEffects {
        fn new(current: String, race_rounds: usize) -> (Self, ConcurrentWriter) {
            let (open_tx, open_rx) = std::sync::mpsc::channel();
            let (landed_tx, landed_rx) = std::sync::mpsc::channel();
            (
                Self {
                    current: std::sync::Mutex::new(current),
                    race_rounds,
                    converges: Default::default(),
                    refusals: Default::default(),
                    race_open: std::sync::Mutex::new(Some(open_tx)),
                    race_landed: std::sync::Mutex::new(landed_rx),
                },
                ConcurrentWriter {
                    race_open: open_rx,
                    race_landed: landed_tx,
                },
            )
        }

        /// The concurrent CRDT writer: lands one edit each time a raced
        /// projection write is between its authority read and its CAS. It
        /// exits when the claim returns (`close_race`), so a regression fails
        /// the assertions instead of deadlocking the scope.
        fn run_concurrent_writer(&self, writer: ConcurrentWriter, file: &Path) {
            while writer.race_open.recv().is_ok() {
                let mut current = self.current.lock().unwrap();
                current.push_str(CONCURRENT_EDIT);
                std::fs::write(file, current.as_str()).unwrap();
                drop(current);
                writer.race_landed.send(()).unwrap();
            }
        }

        fn close_race(&self) {
            self.race_open.lock().unwrap().take();
        }

        fn claim_racing_writer(
            &self,
            writer: ConcurrentWriter,
            file: &Path,
        ) -> Result<(
            agent_doc_queue::queue_claim::ClaimOutcome,
            agent_doc_queue::queue_claim::QueueClaim,
        )> {
            std::thread::scope(|scope| {
                scope.spawn(|| self.run_concurrent_writer(writer, file));
                let claimed =
                    claim_with_runtime_projection(self, file, "#answered", "subagent:worker", 600);
                self.close_race();
                claimed
            })
        }
    }

    impl QueueRuntimeProjectionEffects for CasRelayEffects {
        fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
            Ok(self.current.lock().unwrap().clone())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            use std::sync::atomic::Ordering;
            if self.converges.fetch_add(1, Ordering::SeqCst) < self.race_rounds
                && let Some(open) = self.race_open.lock().unwrap().as_ref()
            {
                open.send(()).unwrap();
                self.race_landed.lock().unwrap().recv().unwrap();
            }
            let mut current = self.current.lock().unwrap();
            if *current != source_content {
                self.refusals.fetch_add(1, Ordering::SeqCst);
                bail!(
                    "project controller command `crdt_cp_write` failed: CP relay write refused for {}: expected_hash={} current_hash={} recovery=retry_crdt_merge",
                    file.display(),
                    agent_doc_hash::content_hash(source_content),
                    agent_doc_hash::content_hash(&current),
                );
            }
            *current = target_content.to_string();
            std::fs::write(file, target_content)?;
            Ok(())
        }
    }

    #[test]
    fn claim_projection_retries_a_concurrent_crdt_write_without_burning_its_generation() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let (effects, writer) = CasRelayEffects::new(waiting_doc(), 1);

        let (_, claim) = effects
            .claim_racing_writer(writer, &doc)
            .expect("a CAS refusal from a concurrent CRDT write is retried inside the claim");

        // The race really happened: one write was refused, the retry landed.
        assert_eq!(effects.refusals.load(Ordering::SeqCst), 1);
        assert_eq!(effects.converges.load(Ordering::SeqCst), 2);

        // One admission, one generation: the projection retried, the ledger
        // transition was neither rolled back nor re-allocated.
        assert_eq!(claim.generation, 1);
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert_eq!(ledger.claims.len(), 1, "{ledger:#?}");
        assert_eq!(ledger.claims[0].generation, 1);
        let lineage = crate::queue_lineage::load(&doc).unwrap();
        assert!(crate::queue_lineage::admission_refused_identities(&lineage).is_empty());

        // The retry rebased onto the concurrent write instead of clobbering it.
        let landed = std::fs::read_to_string(&doc).unwrap();
        assert!(landed.ends_with(CONCURRENT_EDIT), "{landed}");
        assert!(
            answered_row(&landed).starts_with("  - 🟡 [#subagent:worker#1] ⟦"),
            "{}",
            answered_row(&landed)
        );
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("queue_claim_runtime_projection_cas_retry attempt=1 max=8")
                && ops.contains("recovery=retry_crdt_merge (#claimprojectionretry)"),
            "{ops}"
        );
    }

    #[test]
    fn claim_projection_cas_retry_is_bounded_and_rolls_back_once_exhausted() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        // Every projection write races a concurrent CRDT write.
        let (effects, writer) =
            CasRelayEffects::new(waiting_doc(), CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS);

        let error = effects
            .claim_racing_writer(writer, &doc)
            .expect_err("a document that never stops moving exhausts the bounded retry");

        assert_eq!(
            effects.refusals.load(Ordering::SeqCst),
            CLAIM_RUNTIME_PROJECTION_MAX_ATTEMPTS
        );
        let rendered = format!("{error:#}");
        assert!(rendered.contains("refused on all 8 attempts"), "{rendered}");
        assert!(rendered.contains("no worker may be spawned"), "{rendered}");
        // Still transient: rolled back, not terminalized as a held blocker.
        assert!(
            error.downcast_ref::<ClaimAdmissionRefused>().is_none(),
            "{rendered}"
        );
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        let lineage = crate::queue_lineage::load(&doc).unwrap();
        assert!(crate::queue_lineage::admission_refused_identities(&lineage).is_empty());
    }

    #[test]
    fn non_cas_projection_failure_is_not_retried() {
        struct CountingRefusal(std::cell::Cell<usize>);
        impl QueueRuntimeProjectionEffects for CountingRefusal {
            fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
                Ok(std::fs::read_to_string(file)?)
            }
            fn converge_document_or_disk(
                &self,
                _file: &Path,
                target_content: &str,
                _source_content: &str,
                _reason: &str,
            ) -> Result<()> {
                // The rollback repair writes the cleared projection; only the
                // admission write (which carries the marker) is counted.
                if target_content.contains("[#subagent:w#1]") {
                    self.0.set(self.0.get() + 1);
                }
                bail!("synthetic editor delivery refusal")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let effects = CountingRefusal(std::cell::Cell::new(0));
        claim_with_runtime_projection(&effects, &doc, "#answered", "subagent:w", 600).unwrap_err();
        assert_eq!(
            effects.0.get(),
            1,
            "only `retry_crdt_merge` refusals earn a retry"
        );
    }

    #[test]
    fn public_runtime_projection_and_claim_mutators_defer_under_apply_contention() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &waiting_doc());
        let effects = DiskEffects::default();
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();

        let errors = vec![
            project_claim_runtime_state_with_effects(&effects, &doc, None)
                .unwrap_err()
                .to_string(),
            project_claim_item_runtime_state_with_effects(&effects, &doc, "#answered", false)
                .unwrap_err()
                .to_string(),
            claim_with_runtime_projection(&effects, &doc, "#answered", "subagent:w", 600)
                .unwrap_err()
                .to_string(),
            project_all_queue_runtime_state_with_effects(&effects, &doc)
                .unwrap_err()
                .to_string(),
            project_blocker_runtime_state_with_effects(&effects, &doc)
                .unwrap_err()
                .to_string(),
        ];

        assert!(
            errors
                .iter()
                .all(|error| error.contains("queue mutation deferred")),
            "all public mutation wrappers must fail closed under contention: {errors:?}"
        );
        drop(guard);
    }
}

#[cfg(test)]
mod prune_duplicates_cmd_tests {
    use super::*;
    use std::cell::Cell;
    use std::path::Path;

    struct Mem {
        content: std::cell::RefCell<String>,
        writes: Cell<usize>,
        expect_lease: Cell<bool>,
    }

    impl QueueCommandEffects for Mem {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            if self.expect_lease.get() {
                assert!(
                    crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy())
                        .is_some(),
                    "apply must hold the queue-edit lease during its authority read"
                );
            }
            Ok(self.content.borrow().clone())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            if self.expect_lease.get() {
                assert!(
                    crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy())
                        .is_some(),
                    "apply must hold the queue-edit lease through convergence"
                );
            }
            assert_eq!(source_content, self.content.borrow().as_str());
            *self.content.borrow_mut() = target_content.to_string();
            self.writes.set(self.writes.get() + 1);
            Ok(())
        }

        fn consume_free_text_queue_prompts_force_disk(
            &self,
            _file: &Path,
            _count: usize,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Ok(None)
        }

        fn consume_free_text_queue_prompts_with_outcome(
            &self,
            _file: &Path,
            _count: usize,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Ok(None)
        }

        fn strike_orphan_id_backed_queue_head(
            &self,
            _file: &Path,
            _id: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<bool> {
            Ok(false)
        }

        fn acknowledge_open_id_backed_queue_head(
            &self,
            _file: &Path,
            _id: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<bool> {
            Ok(false)
        }

        fn acknowledge_paused_free_text_queue_head(
            &self,
            _file: &Path,
            _expected_head: &str,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<Option<QueueCommandConsumeOutcome>> {
            Ok(None)
        }

        fn prune_noise_queue_heads(
            &self,
            _file: &Path,
            _apply_guard: &crate::queue_edit_owner::QueueEditGuard,
        ) -> Result<usize> {
            Ok(0)
        }
    }

    /// `#inerttreestrike`: `queue delete-tree` is a dry run by default; with
    /// `--apply` it holds the queue-edit lease through the authority read and
    /// the converged write, removes only the Deletable tree, and a second
    /// apply finds nothing left to delete.
    #[test]
    fn delete_tree_dry_run_writes_nothing_and_apply_removes_only_the_deletable_tree() {
        let source = "\
<!-- agent:run id=\"main\" -->
- ### https://github.com/acme/widget-sdk/pull/403
  - %% ci(shadow) %%
- ### ~~do [#shadowbuilds]~~
  - **Response [#r-7430d279e64b]**
    - **Timestamp:** 2026-11-25T03:46:03.000Z
    - **Summary:** gated, not redispatched.
    - **State:** Complete.
    - **Guidance:** 🗑️ Safe to delete this tree.
- do [#keepme]
<!-- /agent:run -->
";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, source).unwrap();
        let effects = Mem {
            content: std::cell::RefCell::new(source.to_string()),
            writes: Cell::new(0),
            expect_lease: Cell::new(false),
        };
        delete_tree(&effects, &file, 4, false, false).unwrap();
        assert_eq!(effects.writes.get(), 0);
        assert_eq!(effects.content.borrow().as_str(), source);
        effects.expect_lease.set(true);
        delete_tree(&effects, &file, 1, true, false).unwrap();
        assert!(
            crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy()).is_none(),
            "apply must release the queue-edit lease after convergence"
        );
        assert_eq!(effects.writes.get(), 1);
        assert_eq!(
            effects.content.borrow().as_str(),
            "\
<!-- agent:run id=\"main\" -->
- ### https://github.com/acme/widget-sdk/pull/403
  - %% ci(shadow) %%
- do [#keepme]
<!-- /agent:run -->
"
        );
        delete_tree(&effects, &file, 1, true, true).unwrap();
        assert_eq!(effects.writes.get(), 1, "a second apply is a no-op");
    }

    #[test]
    fn prune_duplicates_dry_run_writes_nothing_and_apply_keeps_the_claim() {
        let source = "\
<!-- agent:run id=\"main\" -->
- 🚧 [#subagent:shell#1] If the claiming tmux pane for a document is in shell, start agent-doc.
- If the claiming
- 🚧 [#subagent:shell#1] If the claiming tmux pane for a document is in shell, start agent-doc.
<!-- /agent:run -->
";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, source).unwrap();
        let effects = Mem {
            content: std::cell::RefCell::new(source.to_string()),
            writes: Cell::new(0),
            expect_lease: Cell::new(false),
        };
        prune_duplicates(&effects, &file, false, Some(3), &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 0);
        assert_eq!(effects.content.borrow().as_str(), source);
        effects.expect_lease.set(true);
        prune_duplicates(&effects, &file, true, Some(3), &[], &[]).unwrap();
        assert!(
            crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy()).is_none(),
            "apply must release the queue-edit lease after convergence"
        );
        assert_eq!(effects.writes.get(), 1);
        let written = effects.content.borrow().clone();
        assert!(written.contains("[#subagent:shell#1]"));
        assert!(!written.contains("- If the claiming\n"));
        assert_eq!(written.matches("[#subagent:shell#1]").count(), 1);
        prune_duplicates(&effects, &file, true, Some(3), &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 1, "a second apply is a no-op");
        assert_eq!(effects.content.borrow().as_str(), written);
    }

    #[test]
    fn prune_duplicates_apply_refuses_while_another_owner_holds_the_apply_lock() {
        let source = "\
<!-- agent:run id=\"main\" -->
- 🚧 [#subagent:shell#1] If the claiming tmux pane for a document is in shell, start agent-doc.
- 🚧 [#subagent:shell#1] If the claiming tmux pane for a document is in shell, start agent-doc.
<!-- /agent:run -->
";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, source).unwrap();
        let effects = Mem {
            content: std::cell::RefCell::new(source.to_string()),
            writes: Cell::new(0),
            expect_lease: Cell::new(false),
        };
        let holder = crate::queue_edit_owner::QueueEditGuard::acquire(&file).unwrap();
        let holder_lease =
            crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy())
                .expect("the other owner publishes its lease");

        // The dry run takes no lock, so it still reports under contention.
        prune_duplicates(&effects, &file, false, None, &[], &[]).unwrap();
        let error = prune_duplicates(&effects, &file, true, None, &[], &[]).unwrap_err();
        assert!(
            error.to_string().contains("queue mutation deferred"),
            "{error:#}"
        );
        assert_eq!(effects.writes.get(), 0, "a refused apply must not write");
        assert_eq!(effects.content.borrow().as_str(), source);
        assert_eq!(
            crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy())
                .map(|lease| lease.holder),
            Some(holder_lease.holder),
            "the refused apply leaves the other owner's lease in place"
        );

        drop(holder);
        effects.expect_lease.set(true);
        prune_duplicates(&effects, &file, true, None, &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 1, "apply writes once the lock frees");
    }

    #[test]
    fn prune_duplicates_dry_run_and_apply_fail_closed_on_conflicting_attempts() {
        let source = "\
<!-- agent:run id=\"main\" -->
- 🚧 [#subagent:old#1] Run the independently reviewed queue repair.
- ☑️ [#subagent:current#2] Run the independently reviewed queue repair.
<!-- /agent:run -->
";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, source).unwrap();
        let effects = Mem {
            content: std::cell::RefCell::new(source.to_string()),
            writes: Cell::new(0),
            expect_lease: Cell::new(false),
        };

        prune_duplicates(&effects, &file, false, None, &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 0);
        assert_eq!(effects.content.borrow().as_str(), source);

        effects.expect_lease.set(true);
        prune_duplicates(&effects, &file, true, None, &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 0);
        assert_eq!(effects.content.borrow().as_str(), source);
        assert!(
            crate::queue_edit_owner::read_queue_edit_owner_lease(&file.to_string_lossy()).is_none(),
            "no-op apply must release the queue-edit lease"
        );
    }

    #[test]
    fn prune_duplicates_requires_an_exact_line_before_removing_a_semantic_prefix() {
        let source = "\
<!-- agent:run id=\"main\" -->
- 📥 Run queue tests
- Run queue tests before publishing the release
<!-- /agent:run -->
";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, source).unwrap();
        let effects = Mem {
            content: std::cell::RefCell::new(source.to_string()),
            writes: Cell::new(0),
            expect_lease: Cell::new(false),
        };

        prune_duplicates(&effects, &file, false, None, &[], &[]).unwrap();
        prune_duplicates(&effects, &file, true, None, &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 0);
        assert_eq!(effects.content.borrow().as_str(), source);

        effects.expect_lease.set(true);
        prune_duplicates(&effects, &file, true, Some(2), &[], &[]).unwrap();
        assert_eq!(effects.writes.get(), 1);
        let written = effects.content.borrow();
        assert!(!written.contains("- 📥 Run queue tests\n"));
        assert!(written.contains("- Run queue tests before publishing the release\n"));
    }

    /// `#dupwrite2`: `--keep-row` removes every copy of the named row,
    /// including a `---`-fenced bare copy, in one write; an unknown id
    /// refuses and writes nothing.
    #[test]
    fn prune_duplicates_keep_row_removes_every_copy_of_the_named_row() {
        let source = "\
<!-- agent:run id=\"main\" -->
- ### 📥 Declare lang looks interesting. [#q-0000000000c1]
---
📥 Declare lang looks interesting. [#q-0000000000c2]
---
- ### 📥 Declare lang looks interesting. Is this a way [#q-0000000000c3]
- ### 📥 Declare lang looks interesting. Is this a way to declare guis? [#q-0000000000c4]
<!-- /agent:run -->
";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, source).unwrap();
        let effects = Mem {
            content: std::cell::RefCell::new(source.to_string()),
            writes: Cell::new(0),
            expect_lease: Cell::new(true),
        };
        assert!(
            prune_duplicates(
                &effects,
                &file,
                true,
                None,
                &["q-0000000000ff".to_string()],
                &[]
            )
            .is_err()
        );
        assert_eq!(effects.writes.get(), 0);
        prune_duplicates(
            &effects,
            &file,
            true,
            None,
            &["q-0000000000c4".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(effects.writes.get(), 1);
        assert_eq!(
            effects.content.borrow().as_str(),
            "\
<!-- agent:run id=\"main\" -->
- ### 📥 Declare lang looks interesting. Is this a way to declare guis? [#q-0000000000c4]
<!-- /agent:run -->
"
        );
    }
}

/// `#orphanrunningmarker` (agent-loop `agent-doc-bugs.md`, 2026-12-19): the
/// coordinator's preflight selected an inline head, painted it bare `🚧`, and
/// the turn answered it with a `**Deferred:**` note, so the head stayed open.
/// The cycle committed, but its recorded selection still backed `🚧`: every
/// later projection repainted the same glyph and `queue repair-projection`
/// reported "already synchronized", while the Stop gate (which reads only
/// the claim ledger) kept demanding closeout of a running row no claim
/// backed. A selection backs `🚧` only while its cycle is open.
#[cfg(test)]
mod orphan_running_marker_tests {
    use super::*;

    struct DiskEffects;

    impl QueueRuntimeProjectionEffects for DiskEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(std::fs::read_to_string(file)?)
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            anyhow::ensure!(std::fs::read_to_string(file)? == source_content);
            std::fs::write(file, target_content)?;
            Ok(())
        }
    }

    const HEAD: &str = "follow-up: agent: `make install` after integrating PR 542. This is reserved for the coordinator. [#q-db743a257580]";

    fn queue_doc(marker: &str) -> String {
        format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue -->\n- {marker}{HEAD}\n<!-- /agent:queue -->\n"
        )
    }

    #[test]
    fn repair_projection_repaints_a_bare_running_marker_once_its_selecting_cycle_committed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("bugs.md");
        let running = queue_doc("🚧 ");
        std::fs::write(&doc, &running).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &running,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&running), Some(&running)).unwrap();
        agent_doc_cycle_state_io::record_selected_free_text_queue_heads(&doc, &[HEAD.to_string()])
            .unwrap();

        // While the selecting cycle is open, the coordinator is answering the
        // head inline and the selection backs its `🚧`.
        assert!(
            !project_claim_runtime_state_with_effects(&DiskEffects, &doc, None).unwrap(),
            "an open cycle's selection keeps its 🚧"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), running);

        // The turn answered it with a deferral and committed. No claim exists,
        // so nothing backs `🚧` any more and the repair repaints it pending.
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&running),
            Some(&running),
        )
        .unwrap();
        assert!(
            project_claim_runtime_state_with_effects(&DiskEffects, &doc, None).unwrap(),
            "a committed cycle's selection must not keep an orphan 🚧"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), queue_doc("📥 "));
        assert!(
            !project_claim_runtime_state_with_effects(&DiskEffects, &doc, None).unwrap(),
            "the repaint converges"
        );
    }
}
