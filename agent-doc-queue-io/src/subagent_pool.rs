//! Machine probe and refill projection for the subagent work pool
//! (`#subagentworkpool`). Policy lives in `agent_doc_queue::subagent_pool`.
//!
//! Every refill trigger (`queue report-complete`, `queue release`, a lost
//! attempt, `queue freeze`, and the planning boundaries: preflight, `plan`,
//! mid-turn steering, `queue pool`) renders the same [`PoolRefill`], so the
//! coordinator gets the next head's exact claim / brief / start commands at
//! the moment a slot frees, in the same turn.

use std::num::NonZeroUsize;
use std::path::Path;

use anyhow::Result;

use agent_doc_queue::subagent_pool::{
    FrozenWorker, PoolRefill, PoolRefillTrigger, PoolSize, PoolSizeInputs, RefillHead, RefreshDue,
    ReportOwedWorker, UnstartedDispatch,
};

/// Operator override of the default pool size for a bare `subagents` queue.
pub const POOL_SIZE_ENV: &str = "AGENT_DOC_SUBAGENT_POOL_SIZE";
/// Concurrent heavy-verification slots. This is the seam the build-slot gate
/// (`#buildconcurrencygate`) plugs into: when the gate knows its slot count
/// it exports (or this function reads) it, and the pool default follows.
pub const BUILD_SLOTS_ENV: &str = "AGENT_DOC_BUILD_SLOTS";
/// Legacy stale-heartbeat setting retained for compatibility. Heartbeat age
/// no longer freezes a running worker.
pub const FROZEN_SECS_ENV: &str = "AGENT_DOC_SUBAGENT_FROZEN_SECS";

fn env_nonzero(name: &str) -> Option<NonZeroUsize> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<NonZeroUsize>().ok())
}

/// Build-slot count from the build gate, when one is configured.
pub fn build_slots_hint() -> Option<NonZeroUsize> {
    env_nonzero(BUILD_SLOTS_ENV)
}

/// The machine inputs the default pool size is derived from.
pub fn pool_size_inputs() -> PoolSizeInputs {
    PoolSizeInputs {
        override_size: env_nonzero(POOL_SIZE_ENV),
        build_slots: build_slots_hint(),
        cores: std::thread::available_parallelism().ok(),
    }
}

/// The default pool size for a bare `subagents` queue on this machine.
pub fn default_pool_size() -> PoolSize {
    agent_doc_queue::subagent_pool::default_pool_size(pool_size_inputs())
}

/// Read the legacy stale-heartbeat setting for API compatibility. Pool
/// classification ignores it; only authoritative stop evidence freezes work.
pub fn frozen_secs() -> u64 {
    std::env::var(FROZEN_SECS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(agent_doc_queue::subagent_pool::DEFAULT_WORKER_FROZEN_SECS)
}

/// The pool refill for `content` at `trigger`, using the claim clock.
pub fn pool_refill_for_content(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
) -> Result<PoolRefill> {
    pool_refill_for_content_at(
        file,
        content,
        trigger,
        crate::queue_claim::claim_clock_now_secs(),
    )
}

/// [`pool_refill_for_content`] at an explicit clock, for deterministic tests.
pub fn pool_refill_for_content_at(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
    now_secs: u64,
) -> Result<PoolRefill> {
    let harness = pool_refill_session_harness();
    pool_refill_for_content_at_for_harness(
        file,
        content,
        trigger,
        now_secs,
        harness.as_deref(),
        TypingEvidence::Observe,
    )
}

/// [`pool_refill_for_content`] for the text preflight just admitted
/// (`#typingrow`). Preflight's own operator-edit quiescence wait
/// (`#qheadcomposing`) already decided the operator finished these rows, so
/// every free-text head is recorded as settled instead of starting the
/// dispatch settle window over.
pub fn pool_refill_for_admitted_content(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
) -> Result<PoolRefill> {
    let harness = pool_refill_session_harness();
    pool_refill_for_content_at_for_harness(
        file,
        content,
        trigger,
        crate::queue_claim::claim_clock_now_secs(),
        harness.as_deref(),
        TypingEvidence::Admitted,
    )
}

/// Refill to paste into a turn that is already running on `harness`.
///
/// `None` when nothing is unstarted and no free slot has a head. `harness` is
/// the owner pane's harness, so the quota gate does not guess from this process.
pub fn pool_running_turn_refill_for_content(
    file: &Path,
    content: &str,
    harness: Option<&str>,
) -> Result<Option<agent_doc_queue::subagent_pool::PoolRunningTurnRefill>> {
    let refill = pool_refill_for_content_at_for_harness(
        file,
        content,
        PoolRefillTrigger::RunningTurn,
        crate::queue_claim::claim_clock_now_secs(),
        harness,
        TypingEvidence::Observe,
    )?;
    Ok(refill.running_turn_refill())
}

/// Harness a new worker would run on: this process's coordinator session.
/// `None` outside a known harness, which the refill gate refuses.
fn pool_refill_session_harness() -> Option<String> {
    crate::queue_claim::current_owner_session().and_then(|session| session.harness)
}

/// [`pool_refill_for_content_at`] for an explicit target harness.
fn pool_refill_for_content_at_for_harness(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
    now_secs: u64,
    harness: Option<&str>,
    typing: TypingEvidence,
) -> Result<PoolRefill> {
    if let Err(error) =
        crate::sync_payload::grok_worker_completion::reconcile_quota_failures(file, content)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!("grok_retained_quota_failure_recovery_deferred error={error:#}"),
        );
    }
    // `#lostrunningcontinue`: continue before this refill classifies the slot.
    // A failed continue is what frees the row for retry. The flag records a
    // running-turn refill and does not suppress the attempt.
    let turn_in_progress = trigger == PoolRefillTrigger::RunningTurn;
    if let Err(error) =
        crate::lost_running::recover_lost_running_automatically(file, turn_in_progress)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!("lost_running_recovery_skipped error={error:#} (#lostrunningcontinue)"),
        );
    }
    observe_pool_refill(file, content, trigger, now_secs, harness, typing)
}

/// A connected client can inspect and revalidate action IDs without triggering
/// lost-worker recovery. Recovery remains with the owning queue scheduler.
pub fn observe_pool_refill_for_content(file: &Path, content: &str) -> Result<PoolRefill> {
    let harness = pool_refill_session_harness();
    observe_pool_refill(
        file,
        content,
        PoolRefillTrigger::Plan,
        crate::queue_claim::claim_clock_now_secs(),
        harness.as_deref(),
        TypingEvidence::Observe,
    )
}

fn observe_pool_refill(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
    now_secs: u64,
    harness: Option<&str>,
    typing: TypingEvidence,
) -> Result<PoolRefill> {
    // Queue items come from the run/loop component slices. The exchange body
    // is not a queue overlay (`#incrementalreconcile`).
    agent_doc_queue::derived_memo::with_component_scope(|| {
        observe_pool_refill_in_component_scope(file, content, trigger, now_secs, harness, typing)
    })
}

fn observe_pool_refill_in_component_scope(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
    now_secs: u64,
    harness: Option<&str>,
    typing: TypingEvidence,
) -> Result<PoolRefill> {
    let document = file.display().to_string();
    let (plan, pools) =
        crate::subagent_dispatch::queue_attr_subagent_plan_and_pools(file, content)?;
    let frozen_bound = frozen_secs();
    let review_blockers = agent_doc_queue::prompt_pressure::review_blocked_prompts(content);
    let unstarted = crate::queue_claim::active_claims_for_content(file, content)?
        .into_iter()
        .filter(|claim| !review_blockers.holds_external(&claim.item_text))
        .filter(|claim| {
            agent_doc_queue::queue_claim::dispatch_evidence_missing(
                claim,
                now_secs,
                agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
            )
        })
        .map(|claim| {
            let obligation = crate::queue_claim::dispatch_acknowledgement_obligation(file, &claim);
            UnstartedDispatch {
                item: claim.item_text.clone(),
                owner: claim.owner.clone(),
                generation: claim.generation,
                claimed_for_secs: now_secs.saturating_sub(claim.claimed_at_secs),
                brief_command: obligation.brief_command,
                start_command: obligation.start_command,
                release_command: obligation.release_command,
                launch_command: obligation.launch_command,
                watch_command: obligation.watch_command,
            }
        })
        .collect::<Vec<_>>();
    let claim_states = crate::queue_claim::claim_states_for_content(file, content)?;
    // `#subagentstallwatch`: running workers whose evidence shows them
    // stalled or dead, each with its one next step. Such a worker's step
    // supersedes its heartbeat reminder.
    let stalled = {
        let watched = claim_states
            .iter()
            .filter(|claim| !review_blockers.holds_external(&claim.item_text))
            .cloned()
            .collect::<Vec<_>>();
        crate::worker_stall::stalled_workers(file, &document, &watched, now_secs)
    };
    let stalled_attempts = stalled
        .iter()
        .map(|entry| (entry.item.clone(), entry.generation))
        .collect::<std::collections::HashSet<_>>();
    let refresh_due = claim_states
        .iter()
        .filter(|claim| !review_blockers.holds_external(&claim.item_text))
        .filter(|claim| !stalled_attempts.contains(&(claim.item_text.clone(), claim.generation)))
        .filter(|claim| {
            agent_doc_queue::subagent_pool::heartbeat_due(claim, now_secs, frozen_bound)
        })
        .filter_map(|claim| {
            let last = agent_doc_queue::subagent_pool::last_heartbeat_secs(claim)?;
            let document = crate::queue_claim::shell_single_quote(&document);
            let item = crate::queue_claim::shell_single_quote(
                &agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text),
            );
            Some(RefreshDue {
                item: claim.item_text.clone(),
                owner: claim.owner.clone(),
                generation: claim.generation,
                worker_id: claim
                    .worker
                    .as_ref()
                    .map(|worker| worker.worker_id.clone())
                    .unwrap_or_default(),
                last_heartbeat_secs: last,
                heartbeat_age_secs: now_secs.saturating_sub(last),
                overdue_secs: agent_doc_queue::subagent_pool::heartbeat_overdue_secs(
                    claim, now_secs,
                ),
                expired: matches!(
                    agent_doc_queue::subagent_pool::classify_attempt(
                        claim,
                        now_secs,
                        frozen_bound
                    ),
                    agent_doc_queue::subagent_pool::AttemptSlot::Unconfirmed
                ),
                refresh_command: format!(
                    "agent-doc queue claim {document} --item {item} --owner {} --refresh --generation {}",
                    crate::queue_claim::shell_single_quote(&claim.owner),
                    claim.generation,
                ),
                freeze_command: format!(
                    "agent-doc queue freeze {document} --item {item} --generation {} --reason '<what the harness reported>'",
                    claim.generation,
                ),
            })
        })
        .collect::<Vec<_>>();
    // `#poolquotarefillgate`: `queue claim` refuses a new worker on this
    // harness. Withhold the heads that refusal would reject and keep the reason.
    let quota_refill_block =
        agent_doc_queue::worker_quota::pool_refill_quota_block(&claim_states, harness).map(
            |claim| agent_doc_queue::subagent_pool::QuotaRefillBlock {
                harness: harness.map(agent_doc_queue::worker_quota::canonical_harness_name),
                reason: agent_doc_queue::worker_quota::quota_blocked_next_step(&document, claim),
            },
        );
    // `#finishedheadrefill`: a finished worker's unreported result owes a
    // report for its exact generation, never a new claim.
    let report_owed = claim_states
        .iter()
        .filter(|claim| {
            matches!(
                agent_doc_queue::subagent_pool::classify_attempt(claim, now_secs, frozen_bound),
                agent_doc_queue::subagent_pool::AttemptSlot::ReportOwed
            )
        })
        .map(|claim| {
            let quoted_document = crate::queue_claim::shell_single_quote(&document);
            let item = crate::queue_claim::shell_single_quote(
                &agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text),
            );
            ReportOwedWorker {
                item: claim.item_text.clone(),
                owner: claim.owner.clone(),
                generation: claim.generation,
                worker_id: claim
                    .worker
                    .as_ref()
                    .map(|worker| worker.worker_id.clone())
                    .unwrap_or_default(),
                hand_back_excerpt: claim
                    .ended_hand_back_owed()
                    .unwrap_or_default()
                    .to_string(),
                report_command: format!(
                    "agent-doc queue report-complete {quoted_document} --item {item} --generation {} --response '<complete worker hand-back>'",
                    claim.generation,
                ),
                release_command: format!(
                    "agent-doc queue release {quoted_document} --item {item} --generation {} --requeue",
                    claim.generation,
                ),
                // `#interimhandback`: an interim note owes a continue of this
                // worker, reachable only while its coordinator session lives.
                continue_owed: claim.interim_end_hand_back().map(|_| {
                    agent_doc_queue::subagent_pool::ContinueOwed {
                        worker_reachable: !matches!(
                            agent_doc_turn_status_io::claim_owner_liveness(file, claim),
                            agent_doc_queue::queue_claim::ClaimOwnerLiveness::Ended(_)
                        ),
                        refresh_command: format!(
                            "agent-doc queue claim {quoted_document} --item {item} --owner {} --refresh --generation {}",
                            crate::queue_claim::shell_single_quote(&claim.owner),
                            claim.generation,
                        ),
                        lineage_command: format!(
                            "agent-doc queue lineage {quoted_document} --item {item} --generation {} --verbose",
                            claim.generation,
                        ),
                    }
                }),
            }
        })
        .collect::<Vec<_>>();
    // `#agentownagent`: launched cross-vendor workers, listed like native
    // subagents from their launcher pid and progress journal.
    let launched = crate::launch_journal_io::launched_workers(file, &claim_states, now_secs);
    let frozen = claim_states
        .into_iter()
        .filter(|claim| !review_blockers.holds_external(&claim.item_text))
        .filter_map(|claim| {
            let frozen =
                agent_doc_queue::subagent_pool::worker_frozen(&claim, now_secs, frozen_bound)?;
            Some(FrozenWorker {
                worker_id: claim
                    .worker
                    .as_ref()
                    .map(|worker| worker.worker_id.clone())
                    .unwrap_or_default(),
                item: claim.item_text,
                owner: claim.owner,
                generation: claim.generation,
                frozen,
            })
        })
        .collect::<Vec<_>>();
    let next_heads = if quota_refill_block.is_some() {
        Vec::new()
    } else {
        let candidates =
            crate::subagent_dispatch::observe_subagent_dispatch_candidates_for_content(
                file, content,
            )?;
        // `#typingrow`: a free-text row the operator is still typing is held,
        // never dropped; the refill after it settles offers it.
        settled_dispatch_heads(file, content, candidates, now_secs, typing)
            .into_iter()
            .map(|item| {
                // `#stageagentharness`: name the harness a stage must run on,
                // and launch it when this coordinator cannot spawn it.
                let authorization = crate::subagent_dispatch::subagent_authorization_for_content(
                    file, content, &item,
                )
                .ok();
                let launchable = authorization
                    .as_ref()
                    .filter(|authorization| authorization.agent_refusal.is_none())
                    .and_then(|authorization| authorization.agent.as_deref());
                RefillHead {
                    claim_command: crate::subagent_dispatch::claim_command(&document, &item),
                    brief_command: crate::subagent_dispatch::brief_command(&document, &item),
                    start_command: crate::subagent_dispatch::start_command(&document, &item),
                    launch_command: crate::subagent_dispatch::launch_command_if_required(
                        &document, &item, launchable,
                    ),
                    watch_command: crate::subagent_dispatch::watch_command_if_required(
                        &document, &item, launchable,
                    ),
                    agent: authorization.and_then(|authorization| authorization.agent),
                    item,
                }
            })
            .collect::<Vec<_>>()
    };
    let waiting_for_slot = plan.map(|plan| plan.held.len()).unwrap_or_default();
    Ok(PoolRefill {
        launched,
        trigger,
        pools,
        unstarted,
        refresh_due,
        stalled,
        frozen,
        report_owed,
        next_heads,
        quota_refill_block,
        waiting_for_slot,
    })
}

/// What a refill may assume about free-text heads the operator could still be
/// typing (`#typingrow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypingEvidence {
    /// Observe the live text: a free-text head is offered once it settles.
    Observe,
    /// Preflight admitted this text after its own quiescence wait.
    Admitted,
}

/// `project_runtime_state` key prefix of the free-text settle record.
const TYPING_SETTLE_KEY_PREFIX: &str = "subagent_pool_typing";

/// Recorded first-observed time meaning "admitted": settled for good.
const ADMITTED_AT_MS: u64 = 0;

/// The durable settle evidence for one document's free-text heads: each exact
/// head text (by hash) and when the gate first observed it in that form.
/// `texts` is that exact text, so a later tick can keep the clock when the
/// candidate list omits a row that is still in the document.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TypingSettleRecord {
    #[serde(default)]
    first_seen_ms: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    texts: std::collections::BTreeMap<String, String>,
}

fn typing_settle_key(file: &Path) -> String {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    format!(
        "{TYPING_SETTLE_KEY_PREFIX}:{}",
        agent_doc_hash::content_hash(&canonical.display().to_string())
    )
}

/// `project_runtime_state` key prefix of the blocker-settled wake record
/// (`#prblockerautoclear`).
const BLOCKER_SETTLED_WAKE_KEY_PREFIX: &str = "subagent_pool_blocker_settled";

fn blocker_settled_wake_key(file: &Path) -> String {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    format!(
        "{BLOCKER_SETTLED_WAKE_KEY_PREFIX}:{}",
        agent_doc_hash::content_hash(&canonical.display().to_string())
    )
}

/// `#prblockerautoclear`: record that a settlement outside any turn (the
/// project controller's scheduled upstream refresh) released `ids` in `file`.
///
/// A row that was `⛔` behind an external blocker is a dispatchable head once
/// its blocker settles, and no coordinator turn is running to dispatch it. The
/// record is the cheap evidence [`dispatch_settle_pending`] reads, so the
/// controller's idle wake (`#poolidleheartbeat`) reads the document and
/// delivers the trigger once to an idle owner pane. The record is dropped
/// once a refill offers no head ([`pool_heartbeat_wake_for_content`]).
pub fn note_blocker_settled_wake(file: &Path, ids: &[String]) -> Result<()> {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return Ok(());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &blocker_settled_wake_key(file),
        &serde_json::to_string(ids)?,
        agent_doc_log_time::current_epoch_secs().saturating_mul(1_000),
    )
}

/// Drop the blocker-settled wake record (`#prblockerautoclear`). Best-effort:
/// a record that cannot be cleared only costs the idle wake one more document
/// read per tick.
fn clear_blocker_settled_wake(file: &Path) {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return;
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return;
    }
    let cleared = (|| -> Result<()> {
        let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
        let key = blocker_settled_wake_key(file);
        if agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?.is_some()
        {
            agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        }
        Ok(())
    })();
    if let Err(error) = cleared {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "subagent_pool_blocker_settled_clear_failed file={} error={error:#} (#prblockerautoclear)",
                file.display()
            ),
        );
    }
}

/// Whether the operator's explicit send (`Run Agent Doc`, `agent-doc route`)
/// covers exactly `content`. The record is the one mid-turn steering writes
/// (`#claimedsteerwake`); with a live editor only an exact content match
/// counts, since an edit after the send is new typing.
fn explicit_send_covers(
    conn: &agent_doc_sqlite::state_store::Connection,
    file: &Path,
    content: &str,
) -> bool {
    #[derive(serde::Deserialize)]
    struct ExplicitSend {
        #[serde(default)]
        content_hash: Option<String>,
    }
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
        conn,
        &crate::subagent_dispatch::midturn_steering_state_key("explicit_send", file),
    )
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str::<ExplicitSend>(&raw).ok())
    .and_then(|send| send.content_hash)
    .is_some_and(|hash| {
        hash == agent_doc_document_realtime::midturn_steering::content_hash(content)
    })
}

/// `#typingrow`: the dispatch heads a refill may offer now.
///
/// A free-text row in a document with a live editor can be a row the operator
/// is still typing: the editor delivers it one burst at a time, and each burst
/// used to come back as a new refill head (`… structured prompts. W`, then
/// `… We currently only`, …). Such a head is offered only once it has settled:
/// - preflight admitted it (its quiescence wait already ran), or the
///   current cycle's steering seed holds it;
/// - the operator explicitly sent exactly this text; or
/// - its exact text has been observed unchanged for
///   [`agent_doc_debounce::edit_settle::DISPATCH_SETTLE_MS`] (an unfinished
///   text waits for max-hold).
///
/// Rows naming a `[#id]` and documents without a live editor are not gated:
/// there is no keystroke stream to be in the middle of. A held head is kept
/// out of this refill only; it stays out of the inline drain and the next
/// refill after it settles offers it. When the turn that held it ends first,
/// the project controller's idle wake runs that refill (`#poolidleheartbeat`). Evidence that cannot be read or
/// recorded fails open, so the gate can delay a row but never lose one.
fn settled_dispatch_heads(
    file: &Path,
    content: &str,
    candidates: Vec<String>,
    now_secs: u64,
    typing: TypingEvidence,
) -> Vec<String> {
    let free_text = |head: &String| !agent_doc_debounce::edit_settle::contains_id_reference(head);
    if !candidates.iter().any(free_text)
        || !agent_doc_crdt_relay_io::crdt_authority_for_file(file).editor_attached()
    {
        // This tick is not gating. Keep the settle clock of an unchanged
        // pending row whose text is still in the document. A document edit
        // that omits the row from this candidate list, or a detached editor,
        // must not restart that clock. Drop the record only when nothing
        // pending remains (`#poolidleheartbeat`).
        preserve_pending_typing_clocks(file, content, now_secs);
        return candidates;
    }
    match gate_free_text_heads(file, content, &candidates, now_secs, typing) {
        Ok(offered) => offered,
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "subagent_pool_typing_gate_unavailable error={error:#} action=offer (#typingrow)"
                ),
            );
            candidates
        }
    }
}

fn gate_free_text_heads(
    file: &Path,
    content: &str,
    candidates: &[String],
    now_secs: u64,
    typing: TypingEvidence,
) -> Result<Vec<String>> {
    use agent_doc_debounce::edit_settle::{
        DEFAULT_MAX_HOLD_MS, contains_id_reference, dispatch_settle_decision,
    };
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return Ok(candidates.to_vec());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let key = typing_settle_key(file);
    let previous: TypingSettleRecord =
        agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
    let admitted = typing == TypingEvidence::Admitted || explicit_send_covers(&conn, file, content);
    let seeded: std::collections::BTreeSet<String> =
        crate::subagent_dispatch::load_midturn_base(file)
            .ok()
            .flatten()
            .map(|base| base.acknowledged_queue.into_iter().collect())
            .unwrap_or_default();
    let lineages = crate::subagent_dispatch::dispatch_head_lineages(content, candidates);
    let now_ms = now_secs.saturating_mul(1_000);
    let mut next = TypingSettleRecord::default();
    let mut offered = Vec::with_capacity(candidates.len());
    let mut held = 0usize;
    for (head, lineage) in candidates.iter().zip(&lineages) {
        if contains_id_reference(head) {
            offered.push(head.clone());
            continue;
        }
        let text_key = agent_doc_hash::content_hash(head);
        let in_seed = seeded.contains(
            &agent_doc_document_realtime::midturn_steering::normalize_queue_text(lineage),
        );
        let first_seen_ms = if admitted || in_seed {
            ADMITTED_AT_MS
        } else {
            previous
                .first_seen_ms
                .get(&text_key)
                .copied()
                .unwrap_or(now_ms)
        };
        next.first_seen_ms.insert(text_key.clone(), first_seen_ms);
        next.texts.insert(text_key, head.clone());
        let settled = first_seen_ms == ADMITTED_AT_MS
            || dispatch_settle_decision(
                head,
                now_ms.saturating_sub(first_seen_ms),
                DEFAULT_MAX_HOLD_MS,
            )
            .deliver();
        if settled {
            offered.push(head.clone());
        } else {
            held += 1;
        }
    }
    // A head this tick omitted keeps its clock when its exact text is still
    // an unclaimed row. The next tick that lists it does not start the
    // settle window over.
    retain_pending_clocks(file, content, &previous, &mut next);
    // Only the current free-text heads, plus those retained rows, are kept.
    // A superseded burst is gone from the document, and its record would only grow.
    if next != previous {
        agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
            &conn,
            &key,
            &serde_json::to_string(&next)?,
            now_ms,
        )?;
        if held > 0 {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "subagent_pool_typing_held file={} held={held} offered={} window_ms={} (#typingrow)",
                    file.display(),
                    offered.len(),
                    agent_doc_debounce::edit_settle::DISPATCH_SETTLE_MS,
                ),
            );
        }
    }
    Ok(offered)
}

fn text_still_pending(
    content: &str,
    text: &str,
    claimed: &agent_doc_queue::queue_claim::ClaimedQueueItems,
) -> bool {
    !text.is_empty()
        && !agent_doc_debounce::edit_settle::contains_id_reference(text)
        && content.contains(text)
        && !claimed.claims(text)
}

/// Copy clocks for rows this tick did not list, when the row is still an
/// unclaimed free-text prompt. A hash recorded before its text was stored is
/// not copied: the gating tick rewrites current rows with their text, and a
/// row that is gone must not stay forever.
fn retain_pending_clocks(
    file: &Path,
    content: &str,
    previous: &TypingSettleRecord,
    next: &mut TypingSettleRecord,
) {
    let omitted = previous
        .first_seen_ms
        .keys()
        .any(|hash| !next.first_seen_ms.contains_key(hash) && previous.texts.contains_key(hash));
    if !omitted {
        return;
    }
    let claimed = crate::queue_claim::claimed_items_for_content(file, content);
    for (hash, seen) in &previous.first_seen_ms {
        if next.first_seen_ms.contains_key(hash) {
            continue;
        }
        let Some(text) = previous.texts.get(hash) else {
            continue;
        };
        if text_still_pending(content, text, &claimed) {
            next.first_seen_ms.insert(hash.clone(), *seen);
            next.texts.insert(hash.clone(), text.clone());
        }
    }
}

/// Keep settle clocks across a tick that is not gating.
///
/// Text-backed rows stay while they are still unclaimed in `content`. A
/// legacy clock with no stored text stays only while the document still has
/// an unclaimed free-text prompt, so one omit cannot restart a row admitted
/// before texts were recorded. An empty result clears the record and the
/// idle wake stops.
fn preserve_pending_typing_clocks(file: &Path, content: &str, now_secs: u64) {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return;
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return;
    }
    let saved = (|| -> Result<()> {
        let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
        let key = typing_settle_key(file);
        let Some(raw) =
            agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?
        else {
            return Ok(());
        };
        let previous: TypingSettleRecord = serde_json::from_str(&raw).unwrap_or_default();
        let mut next = TypingSettleRecord::default();
        retain_pending_clocks(file, content, &previous, &mut next);
        let claimed = crate::queue_claim::claimed_items_for_content(file, content);
        let prompts_remain = unclaimed_free_text_prompt_remains(content, &claimed);
        if prompts_remain {
            for (hash, seen) in &previous.first_seen_ms {
                if next.first_seen_ms.contains_key(hash) || previous.texts.contains_key(hash) {
                    continue;
                }
                next.first_seen_ms.insert(hash.clone(), *seen);
            }
        }
        if next.first_seen_ms.is_empty() {
            agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        } else if next != previous {
            agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
                &conn,
                &key,
                &serde_json::to_string(&next)?,
                now_secs.saturating_mul(1_000),
            )?;
        }
        Ok(())
    })();
    if let Err(error) = saved {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "subagent_pool_typing_preserve_failed file={} error={error:#} (#typingrow)",
                file.display()
            ),
        );
    }
}

fn unclaimed_free_text_prompt_remains(
    content: &str,
    claimed: &agent_doc_queue::queue_claim::ClaimedQueueItems,
) -> bool {
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return true;
    };
    let Ok(Some(queue)) = agent_doc_queue::queue_set::selected_component(content, &components)
    else {
        return false;
    };
    let Ok(entries) = agent_doc_queue::document_queue::parse(queue.content(content)) else {
        return true;
    };
    agent_doc_queue::document_queue::prompts(&entries)
        .into_iter()
        .any(|prompt| {
            let text = prompt.text.trim();
            !text.is_empty()
                && !agent_doc_debounce::edit_settle::contains_id_reference(text)
                && !claimed.claims(text)
        })
}

/// Drop the free-text settle record once no head is left in it, so the
/// controller's idle wake stops reading the document (`#poolidleheartbeat`).
/// Best-effort: a record that cannot be cleared only costs that wake one more
/// document read per tick.
fn clear_typing_settle_record(file: &Path) {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return;
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return;
    }
    let cleared = (|| -> Result<()> {
        let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
        let key = typing_settle_key(file);
        if agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?.is_some()
        {
            agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        }
        Ok(())
    })();
    if let Err(error) = cleared {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "subagent_pool_typing_clear_failed file={} error={error:#} (#poolidleheartbeat)",
                file.display()
            ),
        );
    }
}

/// `#poolidleheartbeat`: whether the last pool refill for `file` left a
/// free-text dispatch head undispatched, from its settle record alone.
///
/// The project controller asks this before it reads a document whose claims
/// owe no heartbeat. A head the closeout refill held as still being typed is
/// offered by the next refill, and once the coordinator has ended its turn no
/// refill runs until something wakes it. An unreadable record answers `true`:
/// the cost is one document read, never a stranded row.
pub fn dispatch_settle_pending(file: &Path) -> bool {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return false;
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return false;
    }
    let recorded = (|| -> Result<(Option<String>, bool)> {
        let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
        let typing = agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
            &conn,
            &typing_settle_key(file),
        )?;
        // `#prblockerautoclear`: a blocker settled outside any turn left a
        // head no running turn will dispatch.
        let settled = agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
            &conn,
            &blocker_settled_wake_key(file),
        )?
        .is_some();
        Ok((typing, settled))
    })();
    match recorded {
        Ok((_, true)) => true,
        Ok((None, false)) => false,
        Ok((Some(raw), false)) => serde_json::from_str::<TypingSettleRecord>(&raw)
            .map_or(true, |record| !record.first_seen_ms.is_empty()),
        Err(_) => true,
    }
}

/// The heartbeat wake `content` calls for (`#poolidleheartbeat`), by the same
/// projection preflight hands the woken coordinator, so a wake never fires for
/// a due set the coordinator would not see. `None` for a document whose queue
/// dispatches no subagents, which is preflight's own gate on that field.
pub fn pool_heartbeat_wake_for_content(
    file: &Path,
    content: &str,
) -> Result<Option<agent_doc_queue::subagent_pool::PoolHeartbeatWake>> {
    if !crate::subagent_dispatch::queue_subagent_dispatch_enabled_for_content(file, content)? {
        clear_typing_settle_record(file);
        clear_blocker_settled_wake(file);
        return Ok(None);
    }
    let refill = pool_refill_for_content(file, content, PoolRefillTrigger::Plan)?;
    if refill.next_heads.is_empty() {
        // `#prblockerautoclear`: the released head was dispatched (or a full
        // pool holds it for a slot a returning worker frees), so the wake
        // has nothing left to deliver.
        clear_blocker_settled_wake(file);
    }
    // `#subagentstallwatch`: a stalled or dead worker wakes an idle
    // coordinator too, so it is checked before the operator asks.
    // `#poolidleheartbeat`: so does a settled head the refill offers, which
    // only a coordinator turn dispatches.
    Ok(agent_doc_queue::subagent_pool::pool_idle_wake(
        &refill.refresh_due,
        &refill.stalled,
        &refill.next_heads,
    ))
}

/// The rendered refill for a command's output; a failure is reported as a
/// warning and never fails the command that triggered it.
pub fn render_pool_refill_or_warn(
    file: &Path,
    content: &str,
    trigger: PoolRefillTrigger,
) -> Option<String> {
    match pool_refill_for_content(file, content, trigger) {
        Ok(refill) => {
            if refill.is_actionable() {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "subagent_pool_refill trigger={} unstarted={} refresh_due={} stalled={} next_heads={} frozen={} report_owed={} waiting={} quota_withheld={} (#subagentworkpool)",
                        trigger.as_str(),
                        refill.unstarted.len(),
                        refill.refresh_due.len(),
                        refill.stalled.len(),
                        refill.next_heads.len(),
                        refill.frozen.len(),
                        refill.report_owed.len(),
                        refill.waiting_for_slot,
                        u8::from(refill.quota_refill_block.is_some()),
                    ),
                );
            }
            refill.render()
        }
        Err(err) => Some(format!(
            "[queue] WARNING: could not compute the subagent work-pool refill for {}: {err:#}. Run `agent-doc queue pool {}` before dispatching more work.",
            file.display(),
            crate::queue_claim::shell_single_quote(&file.display().to_string()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool_doc(attr: &str, prompts: &[&str]) -> String {
        let queue: String = prompts.iter().map(|p| format!("- {p}\n")).collect();
        format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue {attr} go -->\n{queue}<!-- /agent:queue -->\n"
        )
    }

    fn start(file: &Path, item: &str, owner: &str) {
        let (_, claim) = crate::queue_claim::claim(file, item, owner, 7200).unwrap();
        crate::queue_claim::start_attempt(
            file,
            item,
            owner,
            &format!("worker:{owner}"),
            7200,
            claim.generation,
        )
        .unwrap();
    }

    /// A document edit can make one refill tick omit an unchanged free-text
    /// row. That tick must not restart the row's settle clock, and the next
    /// tick that lists the same text offers it once the original window has
    /// elapsed. Removing the text drops the clock.
    #[test]
    fn a_document_edit_does_not_restart_an_unchanged_pending_rows_settle_clock() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let row = "Place the tickets under the epic.";
        let content = pool_doc("subagents=2", &[row, "do [#other]"]);
        std::fs::write(&file, &content).unwrap();

        let held = gate_free_text_heads(
            &file,
            &content,
            &[row.to_string()],
            1_000,
            TypingEvidence::Observe,
        )
        .unwrap();
        assert!(
            held.is_empty(),
            "a just-seen row waits out the settle window"
        );

        let omitted = settled_dispatch_heads(
            &file,
            &content,
            vec!["do [#other]".to_string()],
            1_001,
            TypingEvidence::Observe,
        );
        assert_eq!(omitted, vec!["do [#other]".to_string()]);

        let offered = gate_free_text_heads(
            &file,
            &content,
            &[row.to_string()],
            1_007,
            TypingEvidence::Observe,
        )
        .unwrap();
        assert_eq!(
            offered,
            vec![row.to_string()],
            "the omit tick must not start the six-second window over"
        );

        let gone = pool_doc("subagents=2", &["do [#other]"]);
        std::fs::write(&file, &gone).unwrap();
        let _ = settled_dispatch_heads(
            &file,
            &gone,
            vec!["do [#other]".to_string()],
            1_008,
            TypingEvidence::Observe,
        );
        let restarted = gate_free_text_heads(
            &file,
            &content,
            &[row.to_string()],
            1_009,
            TypingEvidence::Observe,
        )
        .unwrap();
        assert!(
            restarted.is_empty(),
            "a row that left the document starts its window when it returns"
        );
    }

    const CLAIMID_ROW: &str =
        "The 🗑️ glyph is good; also add it to the top-most deletable item of the tree";

    fn offered(file: &Path, content: &str) -> Vec<String> {
        refill_for(file, content, Some("claude"))
            .next_heads
            .into_iter()
            .map(|head| head.item)
            .collect()
    }

    /// `#claimidsurvives`: shared body for a row whose generated id changes
    /// while its worker runs. A pool refill must not offer the row, and claim,
    /// start and report keep working on the one generation.
    fn assert_claim_survives_id_change(claimed: &str, after: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let before_doc = pool_doc("subagents=4", &[claimed, "do [#other]"]);
        std::fs::write(&file, &before_doc).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
        start(&file, claimed, "subagent:claimid");
        assert_eq!(offered(&file, &before_doc), ["do [#other]"]);

        let after_doc = pool_doc("subagents=4", &["do [#added]", "do [#other]", after]);
        std::fs::write(&file, &after_doc).unwrap();
        assert_eq!(
            offered(&file, &after_doc),
            ["do [#added]", "do [#other]"],
            "the running row is never re-offered"
        );
        let (outcome, claim) =
            crate::queue_claim::claim(&file, after, "subagent:claimid", 7200).unwrap();
        assert_eq!(
            outcome,
            agent_doc_queue::queue_claim::ClaimOutcome::Refreshed,
            "{claim:?}"
        );
        assert_eq!(claim.generation, 1);
        crate::queue_claim::start_attempt(
            &file,
            after,
            "subagent:claimid",
            "worker:subagent:claimid",
            7200,
            1,
        )
        .unwrap();
        let reported = crate::queue_claim::report_attempt(&file, claimed, Some(1)).unwrap();
        assert_eq!(reported.generation, 1);
        assert_eq!(
            reported.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert_eq!(
            crate::queue_claim::load_ledger(&file).unwrap().claims.len(),
            1,
            "no parallel generation"
        );
    }

    #[test]
    fn claimidsurvives_a_row_that_loses_its_id_mid_run_is_not_reoffered() {
        let with_id = format!("{CLAIMID_ROW} [#q-ab1838a13369]");
        assert_claim_survives_id_change(&with_id, CLAIMID_ROW);
    }

    #[test]
    fn claimidsurvives_a_row_that_gains_its_id_mid_run_is_not_reoffered() {
        let with_id = format!("{CLAIMID_ROW} [#q-3eb912c80663]");
        assert_claim_survives_id_change(CLAIMID_ROW, &with_id);
    }

    /// One worker is running and the operator adds two heads. Free slots must
    /// name both as claim/start now (`#subagentworkpool`, infra.md 2026-11-10).
    #[test]
    fn heads_added_while_a_worker_is_running_fill_the_free_slots() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc(
            "subagents=4",
            &["do [#running]", "do [#added-1]", "do [#added-2]"],
        );
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
        start(&file, "do [#running]", "subagent:running");

        let refill = pool_running_turn_refill_for_content(&file, &content, Some("grok"))
            .unwrap()
            .expect("free slots take the two new heads");
        assert_eq!(refill.next_heads, 2, "{refill:?}");
        assert_eq!(refill.unstarted, 0);
        assert!(refill.text.contains("do [#added-1]"), "{}", refill.text);
        assert!(refill.text.contains("do [#added-2]"), "{}", refill.text);
        assert!(refill.text.contains("queue claim"), "{}", refill.text);
        assert!(
            refill.text.contains("trigger=running_turn"),
            "{}",
            refill.text
        );
        assert!(
            !refill.text.contains("do [#running]"),
            "the running worker is not offered again: {}",
            refill.text
        );
    }

    /// `#waitingdispatchgate`: the work pool never offers an operator-owned
    /// waiting item (the live `#ghrecvpolicypark` packet: stale `⟦you: 1⟧`
    /// token, a generic Question, a garbage Timestamp). An operator line in
    /// the packet answers it, and only then does the pool offer it.
    #[test]
    fn the_pool_offers_a_waiting_item_only_after_the_operator_answers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let packet = concat!(
            "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
            "  - ⟦you: 1 · agent: 0 · done: 0⟧ [#ghrecvpolicypark] Decide whether backlog #ghrecvpolicy stays open. <!-- agent-doc:waiting-item -->\n",
            "    - **Next:** you — reply under this item with the decision or result it asks for (evidence: no answer or attempt in its packet yet) ▫️\n",
            "    - **Response:** Decide whether backlog #ghrecvpolicy stays open. ▫️\n",
            "      - **Timestamp:** concise response trees ▫️\n",
            "      - **Question:** What decision or completion result should be recorded? ▫️\n",
            "      - **Next actions:** ▫️\n",
            "        - **Action:** Decide whether backlog #ghrecvpolicy stays open. ▫️\n",
        );
        let doc = |answer: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue subagents=4 go -->\n{packet}{answer}- do [#other]\n<!-- /agent:queue -->\n\n## Todo\n\n<!-- agent:todo -->\n- [ ] [#ghrecvpolicypark] Decide whether backlog #ghrecvpolicy stays open.\n<!-- /agent:todo -->\n"
            )
        };
        let clock = crate::queue_claim::claim_clock_now_secs();
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);

        let unanswered = doc("");
        std::fs::write(&file, &unanswered).unwrap();
        let refill = pool_running_turn_refill_for_content(&file, &unanswered, Some("grok"))
            .unwrap()
            .expect("the other head fills a slot");
        assert!(refill.text.contains("do [#other]"), "{}", refill.text);
        assert!(
            !refill.text.contains("ghrecvpolicypark"),
            "an unanswered waiting item is the operator's: {}",
            refill.text
        );

        let answered = doc("        - Complete multi-user access control for agent-doc.\n");
        std::fs::write(&file, &answered).unwrap();
        let refill = pool_running_turn_refill_for_content(&file, &answered, Some("grok"))
            .unwrap()
            .expect("the answered item and the other head fill slots");
        assert!(refill.text.contains("ghrecvpolicypark"), "{}", refill.text);
    }

    /// `#interimhandback` with a real claim ledger (haiven-dev
    /// `subagent:adv929#1`, 2026-11-23): the subagent-end hook froze a worker
    /// whose last message was "... I'm waiting for that." The refill said
    /// "Report the finished worker" for an unfinished worker, and only on the
    /// owner's next tool call; the hookless running-turn paste carried
    /// nothing. Now the refill names the continue of that exact worker first,
    /// the running turn receives it, the head is never offered for a new
    /// claim, and the generation-fenced refresh after the continue clears it.
    #[test]
    fn interimhandback_a_worker_that_ended_on_an_interim_note_is_continued_during_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=2", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        start(&file, "do [#a]", "subagent:a");
        crate::queue_claim::freeze_attempt(
            &file,
            "do [#a]",
            Some(1),
            &agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
                "The fixer is re-running the sqlc steps. After they land it will finish the fix and return its full result. I'm waiting for that.",
            )),
        )
        .unwrap();

        let refill = pool_refill_for_content(&file, &content, PoolRefillTrigger::Frozen).unwrap();
        assert!(
            refill.next_heads.iter().all(|head| head.item != "do [#a]"),
            "an unfinished worker's head is never offered for a new claim: {refill:#?}"
        );
        let owed = refill.continue_owed().collect::<Vec<_>>();
        assert_eq!(owed.len(), 1, "{refill:#?}");
        let continue_owed = owed[0].continue_owed.as_ref().unwrap();
        assert!(continue_owed.worker_reachable, "{refill:#?}");
        let steps = refill.ordered_steps();
        assert!(
            steps[0].contains("`SendMessage` to `worker:subagent:a`"),
            "the continue comes first: {steps:#?}"
        );
        assert!(
            steps[0].contains("--owner 'subagent:a' --refresh --generation 1"),
            "{steps:#?}"
        );
        assert!(
            steps
                .iter()
                .all(|step| !step.starts_with("Report the finished worker")),
            "{steps:#?}"
        );
        let paste = pool_running_turn_refill_for_content(&file, &content, Some("claude"))
            .unwrap()
            .expect("the running turn receives the continue");
        assert!(
            paste.text.contains("SendMessage` to `worker:subagent:a`"),
            "{}",
            paste.text
        );

        crate::queue_claim::refresh_attempt(&file, "do [#a]", "subagent:a", 7200, Some(1)).unwrap();
        let resumed = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
        assert_eq!(resumed.continue_owed().count(), 0, "{resumed:#?}");
        assert!(resumed.report_owed.is_empty(), "{resumed:#?}");
        assert_eq!(resumed.pools[0].occupancy.running, 1, "{resumed:#?}");
    }

    /// A frozen worker frees its slot: failed-continue recovery offers that
    /// same head first, and its fresh replacement attempt consumes the slot
    /// (`#subagentworkpool`).
    #[test]
    fn freezing_a_worker_requeues_its_head_and_frees_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=2", &["do [#a]", "do [#b]", "do [#c]", "do [#d]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
        start(&file, "do [#a]", "subagent:a");
        start(&file, "do [#b]", "subagent:b");

        let full = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
        assert!(full.next_heads.is_empty(), "{full:#?}");
        assert_eq!(full.waiting_for_slot, 2, "{full:#?}");
        assert_eq!(full.pools[0].occupancy.free, 0);

        let frozen =
            crate::queue_claim::freeze_attempt(&file, "do [#a]", Some(1), "ended without a result")
                .unwrap();
        assert_eq!(
            frozen.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        let refill = pool_refill_for_content(&file, &content, PoolRefillTrigger::Frozen).unwrap();
        assert_eq!(
            refill
                .next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            ["do [#a]"],
            "{refill:#?}"
        );
        assert!(
            refill.frozen.is_empty(),
            "failed-continue recovery exposes the same head as retry work: {refill:#?}"
        );
        assert!(
            !crate::queue_claim::claimed_items_for_content(&file, &content).claims("do [#a]"),
            "failed-continue recovery releases the frozen claim before retry"
        );
        let text = refill.render().unwrap();
        assert!(text.contains("trigger=frozen"), "{text}");
        assert!(text.contains("queue claim"), "{text}");
        assert!(text.contains("queue brief"), "{text}");
        assert!(text.contains("queue start"), "{text}");

        start(&file, "do [#a]", "subagent:a-retry");
        let resumed = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
        assert!(resumed.frozen.is_empty(), "{resumed:#?}");
        assert!(
            resumed.next_heads.is_empty(),
            "the heartbeat re-occupies the slot"
        );
    }

    /// `#finishedheadrefill`, the live sequence (agent-doc-bugs.md,
    /// 2026-11-15, three times): a worker finishes, the harness's
    /// `SubagentStop` freezes its generation with the hand-back before the
    /// coordinator runs `queue report-complete`, and the next refill (the
    /// PostToolUse steering one) offered `Refill a free pool slot with queue
    /// item "do [#a]"` for that finished row. The head is report-owed: it
    /// keeps its slot, it is never a refill head, and its guidance is
    /// `queue report-complete` for generation 1. That report still succeeds,
    /// and only then is the slot handed to the next head.
    #[test]
    fn a_finished_worker_awaiting_its_report_is_not_offered_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=2", &["do [#a]", "do [#b]", "do [#c]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
        start(&file, "do [#a]", "subagent:a");
        start(&file, "do [#b]", "subagent:b");

        let reason = agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
            "**Summary** fixed the refill. **What changed** branch fix/a, commit 1234abc.",
        ));
        match crate::worker_quota_autodetect::apply_subagent_freeze_autodetect(
            std::slice::from_ref(&file),
            Some(&file),
            "worker:subagent:a",
            &reason,
        )
        .unwrap()
        {
            crate::worker_quota_autodetect::SubagentFreezeAutodetect::Applied(applied) => {
                assert_eq!(applied.claim.generation, 1);
            }
            other => panic!("the subagent-end hook freezes the finished worker: {other:?}"),
        }

        for trigger in [
            PoolRefillTrigger::Plan,
            PoolRefillTrigger::Frozen,
            PoolRefillTrigger::RunningTurn,
        ] {
            let refill = pool_refill_for_content(&file, &content, trigger).unwrap();
            assert!(
                refill.next_heads.iter().all(|head| head.item != "do [#a]"),
                "a finished row is never a refill head: {refill:#?}"
            );
            assert!(refill.next_heads.is_empty(), "{refill:#?}");
            assert_eq!(refill.pools[0].occupancy.report_owed, 1, "{refill:#?}");
            assert_eq!(refill.pools[0].occupancy.running, 1, "{refill:#?}");
            assert_eq!(refill.pools[0].occupancy.free, 0, "{refill:#?}");
            assert!(refill.frozen.is_empty(), "{refill:#?}");
            assert_eq!(refill.waiting_for_slot, 1, "{refill:#?}");
            let owed = refill
                .report_owed
                .iter()
                .map(|entry| (entry.item.as_str(), entry.generation))
                .collect::<Vec<_>>();
            assert_eq!(owed, [("do [#a]", 1)], "{refill:#?}");
            let text = refill.render().unwrap();
            assert!(!text.contains("Refill a free pool slot"), "{text}");
            assert!(text.contains("queue report-complete"), "{text}");
            assert!(text.contains("--generation 1"), "{text}");
            assert!(text.contains("report-owed 1"), "{text}");
        }
        assert!(
            crate::queue_claim::claimed_items_for_content(&file, &content).claims("do [#a]"),
            "the finished attempt keeps its claim for the report"
        );
        let held = crate::queue_claim::claim_states_for_content(&file, &content)
            .unwrap()
            .into_iter()
            .find(|claim| claim.item_text == "do [#a]")
            .unwrap();
        assert_eq!(held.generation, 1);
        assert!(held.lost_continue.is_none(), "{held:#?}");

        let reported = crate::queue_claim::report_attempt(&file, "do [#a]", Some(1)).unwrap();
        assert_eq!(
            reported.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert_eq!(reported.generation, 1);
        let after =
            pool_refill_for_content(&file, &content, PoolRefillTrigger::ReportComplete).unwrap();
        assert!(after.report_owed.is_empty(), "{after:#?}");
        assert_eq!(
            after
                .next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            ["do [#c]"],
            "the report frees the slot for the next head, not the finished one: {after:#?}"
        );
    }

    /// A bound worker keeps its slot indefinitely. Heartbeat age alone cannot
    /// authorize a duplicate dispatch or lose the original tracking.
    #[test]
    fn a_long_running_worker_keeps_its_slot_without_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=1", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
            start(&file, "do [#a]", "subagent:a");
            let fresh = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
            assert!(fresh.next_heads.is_empty(), "{fresh:#?}");
        }
        let stale = clock + agent_doc_queue::subagent_pool::DEFAULT_WORKER_FROZEN_SECS * 10;
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(stale);
        let refill = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
        assert!(
            refill.frozen.is_empty(),
            "elapsed time is not stop evidence: {refill:#?}"
        );
        assert_eq!(
            refill
                .next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            Vec::<&str>::new(),
            "a long turn must not offer either the running row or its sibling: {refill:#?}"
        );
        let claim = crate::queue_claim::claim_states_for_content(&file, &content)
            .unwrap()
            .into_iter()
            .find(|claim| claim.item_text == "do [#a]")
            .expect("retried attempt");
        assert_eq!(
            claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert!(claim.lost_continue.is_none(), "{claim:#?}");
        assert_eq!(refill.pools[0].occupancy.running, 1, "{refill:#?}");
        assert_eq!(refill.pools[0].occupancy.free, 0, "{refill:#?}");
    }

    /// `#subagentworkpool`, the Claude Code miss (2026-11-05): a working
    /// worker's reservation window elapses because nothing refreshed it. A
    /// heartbeat is due well before then. The bound attempt remains Running,
    /// holds its slot, is never re-offered, and a later refresh keeps that
    /// generation.
    #[test]
    fn an_expired_bound_attempt_is_refreshed_not_redispatched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=1", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
            start(&file, "do [#a]", "subagent:a");
        }
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock + 3_600);
            let due = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
            assert_eq!(due.refresh_due.len(), 1, "{due:#?}");
            assert!(
                !due.refresh_due[0].expired,
                "due well before expiry: {due:#?}"
            );
            assert!(due.is_actionable(), "a due heartbeat reaches steering");
        }
        let expired = clock + 7_300;
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(expired);
        let refill = pool_refill_for_content(&file, &content, PoolRefillTrigger::Lost).unwrap();
        assert!(
            refill.next_heads.is_empty(),
            "a long-running worker is tracked, not offered: {refill:#?}"
        );
        assert!(
            refill.frozen.is_empty(),
            "expiry alone is not frozen: {refill:#?}"
        );
        assert_eq!(refill.pools[0].occupancy.running, 1, "{refill:#?}");
        assert_eq!(refill.pools[0].occupancy.unconfirmed, 0, "{refill:#?}");
        assert_eq!(refill.pools[0].occupancy.free, 0, "{refill:#?}");
        let continued = crate::queue_claim::claim_states_for_content(&file, &content)
            .unwrap()
            .into_iter()
            .find(|claim| claim.item_text == "do [#a]")
            .expect("continued attempt");
        assert_eq!(
            continued.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert_eq!(continued.generation, 1);
        assert!(continued.lost_continue.is_none(), "{continued:#?}");
        assert!(
            refill
                .refresh_due
                .iter()
                .any(|due| due.item == "do [#a]" && !due.expired),
            "an elapsed reminder stays visible without changing lifecycle: {refill:#?}"
        );
        assert!(
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&file, &content)
                .unwrap()
                .is_empty()
        );

        let revived =
            crate::queue_claim::refresh_attempt(&file, "do [#a]", "subagent:a", 7200, Some(1))
                .unwrap();
        assert_eq!(
            revived.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert_eq!(
            revived.generation, 1,
            "the same attempt, not a new generation"
        );
        assert_eq!(
            revived
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str()),
            Some("worker:subagent:a")
        );
        let live = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
        assert_eq!(live.pools[0].occupancy.running, 1, "{live:#?}");
        assert!(!live.is_actionable(), "{live:#?}");
    }

    /// A stopped harness freeze with no handback initially stays `Running`.
    /// The refill immediately records failed continue, frees the slot, and
    /// offers the row for a fresh generation (`#lostrunningcontinue`).
    #[test]
    fn a_stopped_harness_freeze_is_offered_as_a_fresh_generation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=1", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
            start(&file, "do [#a]", "subagent:a");
            crate::queue_claim::freeze_attempt(&file, "do [#a]", Some(1), "session restarted")
                .unwrap();
        }
        let expired = clock + 7_300;
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(expired);
        let states = crate::queue_claim::claim_states_for_content(&file, &content).unwrap();
        let frozen_claim = states
            .iter()
            .find(|claim| claim.item_text == "do [#a]")
            .expect("frozen attempt");
        assert_eq!(
            frozen_claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running,
            "expiry must not turn a harness freeze into lost"
        );
        assert!(frozen_claim.frozen.is_some());
        assert!(frozen_claim.blocks_dispatch(expired));
        let refill = pool_refill_for_content(&file, &content, PoolRefillTrigger::Frozen).unwrap();
        assert_eq!(
            refill
                .next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            ["do [#a]"],
            "a stopped freeze is offered for a new generation: {refill:#?}"
        );
        assert!(
            refill.frozen.is_empty(),
            "retry frees the slot: {refill:#?}"
        );
        assert_eq!(refill.pools[0].occupancy.free, 1, "{refill:#?}");
        let offered = crate::queue_claim::claim_states_for_content(&file, &content)
            .unwrap()
            .into_iter()
            .find(|claim| claim.item_text == "do [#a]")
            .expect("stopped freeze");
        assert_eq!(
            offered.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running,
            "continue failure must not mark the freeze Lost"
        );
        assert!(offered.lost_from.is_none());
        assert_eq!(offered.generation, 1);
        assert!(agent_doc_queue::lost_running_recovery::retry_authorized(
            &offered
        ));
        assert!(!offered.blocks_dispatch(expired));
        let text = refill.render().unwrap();
        assert!(text.contains("queue claim"), "{text}");
        assert!(text.contains("queue brief"), "{text}");
        assert!(text.contains("queue start"), "{text}");

        let (_, replacement) =
            crate::queue_claim::claim(&file, "do [#a]", "subagent:a-retry", 7200).unwrap();
        assert_eq!(
            replacement.generation, 2,
            "fresh refill claim: {replacement:#?}"
        );
        assert_eq!(replacement.owner, "subagent:a-retry");
        crate::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a-retry",
            "worker:subagent:a-retry",
            7200,
            replacement.generation,
        )
        .unwrap();
        let held = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
        assert!(
            held.next_heads.iter().all(|head| head.item != "do [#a]"),
            "the fresh retry occupies the slot: {held:#?}"
        );
        assert_eq!(held.pools[0].occupancy.running, 1, "{held:#?}");
    }

    /// `#waitingfreezelive` (2026-11-13): the hook froze a worker that was
    /// only waiting on its own background `make tmux-ci`, and the pool offered
    /// its row for a duplicate dispatch (since `#finishedheadrefill` the
    /// recorded hand-back makes that head report-owed instead). Proof of life, whether the
    /// coordinator's generation-fenced `queue claim --refresh` or the hook's
    /// next waiting stop, clears that freeze and its failed continue, puts the
    /// worker back in its slot, and withdraws the offer.
    #[test]
    fn proof_of_life_after_a_waiting_freeze_withdraws_the_duplicate_offer() {
        for via_coordinator_refresh in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("task.md");
            let content = pool_doc("subagents=1", &["do [#a]", "do [#b]"]);
            std::fs::write(&file, &content).unwrap();
            start(&file, "do [#a]", "subagent:a");
            crate::queue_claim::freeze_attempt(
                &file,
                "do [#a]",
                Some(1),
                "subagent ended before coordinator integration: The commit is in. Waiting on `make tmux-ci` before I push.",
            )
            .unwrap();
            // `#finishedheadrefill`: the stop recorded a hand-back, so the
            // head is report-owed and no longer offered for a duplicate
            // dispatch even before proof of life arrives.
            let owed = pool_refill_for_content(&file, &content, PoolRefillTrigger::Frozen).unwrap();
            assert!(
                owed.next_heads.iter().all(|head| head.item != "do [#a]"),
                "{owed:#?}"
            );
            assert_eq!(owed.report_owed.len(), 1, "{owed:#?}");

            let claim = if via_coordinator_refresh {
                crate::queue_claim::refresh_attempt(&file, "do [#a]", "subagent:a", 7200, Some(1))
                    .unwrap()
            } else {
                let (claim, cleared) = crate::queue_claim::record_bound_worker_proof_of_life(
                    &file,
                    "do [#a]",
                    Some(1),
                    "worker:subagent:a",
                    &["bash-1".to_string()],
                    &[],
                )
                .unwrap();
                assert!(cleared);
                claim
            };
            assert!(claim.frozen.is_none(), "{claim:#?}");
            assert!(claim.lost_continue.is_none(), "{claim:#?}");
            assert_eq!(claim.generation, 1);
            assert_eq!(
                claim
                    .worker
                    .as_ref()
                    .map(|worker| worker.worker_id.as_str()),
                Some("worker:subagent:a")
            );

            let held = pool_refill_for_content(&file, &content, PoolRefillTrigger::Plan).unwrap();
            assert!(
                held.next_heads.iter().all(|head| head.item != "do [#a]"),
                "via_coordinator_refresh={via_coordinator_refresh}: {held:#?}"
            );
            assert!(held.frozen.is_empty(), "{held:#?}");
            assert_eq!(held.pools[0].occupancy.running, 1, "{held:#?}");
        }
    }

    /// `#poolidleheartbeat`, through the real ledger: nothing before the batch
    /// has had its coalesce window, one wake identity while the due set stands,
    /// and nothing once the coordinator refreshed. Elapsed time leaves the
    /// same due set and never changes worker lifecycle.
    #[test]
    fn a_heartbeat_wake_follows_the_real_due_set() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=2", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        let wake_at = |at: u64| {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(at);
            pool_heartbeat_wake_for_content(&file, &content).unwrap()
        };
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
            start(&file, "do [#a]", "subagent:a");
            start(&file, "do [#b]", "subagent:b");
        }
        let coalesce = agent_doc_queue::subagent_pool::POOL_HEARTBEAT_WAKE_COALESCE_SECS;
        assert_eq!(wake_at(clock), None, "a fresh worker");
        assert_eq!(wake_at(clock + 3_600), None, "due, holding for siblings");

        let due = wake_at(clock + 3_600 + coalesce).expect("the batch wakes");
        assert_eq!((due.due, due.expired), (2, 0));
        assert_eq!(
            wake_at(clock + 3_600 + coalesce + 60).map(|wake| wake.fingerprint),
            Some(due.fingerprint.clone()),
            "a later tick over the same set is the same wake"
        );

        assert_eq!(
            wake_at(clock + 7_300).map(|wake| wake.fingerprint),
            Some(due.fingerprint),
            "elapsed time keeps the same due set"
        );
        let continued = crate::queue_claim::claim_states_for_content(&file, &content).unwrap();
        assert_eq!(continued.len(), 2, "{continued:#?}");
        assert!(continued.iter().all(|claim| {
            claim.state == agent_doc_queue::queue_claim::QueueClaimState::Running
                && claim.generation == 1
                && claim.lost_continue.is_none()
        }));

        let refreshed = clock + 7_300;
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(refreshed);
            for (item, owner) in [("do [#a]", "subagent:a"), ("do [#b]", "subagent:b")] {
                crate::queue_claim::refresh_attempt(&file, item, owner, 7200, Some(1)).unwrap();
            }
        }
        assert_eq!(wake_at(refreshed + 60), None, "a refresh answers the wake");
    }

    /// A queue that dispatches no subagents has no preflight pool field, so
    /// waking its coordinator could hand it nothing.
    #[test]
    fn a_queue_without_subagents_never_wakes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("auto", &["do [#a]"]);
        std::fs::write(&file, &content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
            start(&file, "do [#a]", "subagent:a");
        }
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock + 7_300);
        assert_eq!(
            pool_heartbeat_wake_for_content(&file, &content).unwrap(),
            None
        );
    }

    /// An attempt abandoned with `release --requeue` is evidence the worker no
    /// longer owns it: the slot frees and a late heartbeat cannot revive it.
    #[test]
    fn an_abandoned_attempt_frees_its_slot_and_stays_lost() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=1", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        start(&file, "do [#a]", "subagent:a");
        crate::queue_claim::abandon_attempt(&file, "do [#a]", Some(1)).unwrap();

        let refill = pool_refill_for_content(&file, &content, PoolRefillTrigger::Release).unwrap();
        assert_eq!(refill.pools[0].occupancy.free, 1, "{refill:#?}");
        assert!(refill.frozen.is_empty(), "{refill:#?}");
        assert!(
            crate::queue_claim::refresh_attempt(&file, "do [#a]", "subagent:a", 7200, Some(1))
                .is_err(),
            "an abandoned attempt is never revived"
        );
    }

    /// `release --requeue` of a started worker stays `🚧`. The head can be
    /// claimed once. After that replacement is running, a refill and another
    /// claim do not bind a second generation. `subagents=2` and a sibling head
    /// keep capacity from hiding the duplicate.
    #[test]
    fn authorized_running_requeue_is_not_painted_lost() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=2", &["do [#a]", "do [#b]"]);
        std::fs::write(&file, &content).unwrap();
        start(&file, "do [#a]", "subagent:a");
        crate::queue_claim::abandon_attempt(&file, "do [#a]", Some(1)).unwrap();

        let abandoned = crate::queue_claim::load_ledger(&file)
            .unwrap()
            .claims
            .into_iter()
            .find(|claim| claim.item_text.contains("#a"))
            .expect("the started attempt stays on the ledger");
        assert_eq!(
            abandoned.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert!(abandoned.lost_from.is_none());
        assert_ne!(
            abandoned.projection_marker(),
            agent_doc_document::queue_projection::QueueLifecycleMarker::LostRunning
        );
        assert!(
            abandoned
                .frozen
                .as_ref()
                .is_some_and(|freeze| freeze.is_abandon())
        );
        assert_eq!(
            abandoned
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str()),
            Some("worker:subagent:a")
        );

        let offered =
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&file, &content)
                .unwrap();
        assert!(
            offered.iter().any(|head| head.contains("#a")),
            "the requeued head is recoverable, got {offered:?}"
        );
        let continued = crate::queue_claim::load_ledger(&file)
            .unwrap()
            .claims
            .into_iter()
            .find(|claim| claim.item_text.contains("#a"))
            .expect("continue records the abandon on the same attempt");
        assert_eq!(
            continued.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert!(continued.lost_continue.as_ref().is_some_and(|record| {
            record.failed && record.reason.contains("abandoned for requeue")
        }));

        let (outcome, next) =
            crate::queue_claim::claim(&file, "do [#a]", "subagent:a2", 7200).unwrap();
        assert_eq!(
            outcome,
            agent_doc_queue::queue_claim::ClaimOutcome::Reassigned
        );
        assert_eq!(next.generation, 2);
        assert_eq!(
            next.state,
            agent_doc_queue::queue_claim::QueueClaimState::Claimed
        );
        assert!(next.worker.is_none());
        crate::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a2",
            "worker:a2",
            7200,
            next.generation,
        )
        .unwrap();

        let offered =
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&file, &content)
                .unwrap();
        assert!(
            !offered.iter().any(|head| head.contains("#a")),
            "a live replacement is not offered again, got {offered:?}"
        );
        let again = crate::queue_claim::claim(&file, "do [#a]", "subagent:a3", 7200);
        let err = again.expect_err("a live replacement is not claimed again");
        assert!(
            err.to_string()
                .contains("already held by subagent:a2 generation 2"),
            "{err:#}"
        );
        let held = crate::queue_claim::load_ledger(&file)
            .unwrap()
            .claims
            .into_iter()
            .find(|claim| claim.item_text.contains("#a"))
            .expect("the replacement generation is the only live attempt");
        assert_eq!(held.generation, 2);
        assert_eq!(
            held.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
    }

    fn block_on_quota(file: &Path, harness: &str) {
        crate::queue_claim::block_attempt_on_quota(
            file,
            "do [#a]",
            Some(1),
            agent_doc_queue::worker_quota::WorkerQuotaBlock {
                harness: Some(harness.to_string()),
                limit: "session limit".to_string(),
                evidence: "You've hit your session limit · resets 9pm".to_string(),
                reset_hint: Some("resets 9pm".to_string()),
                worktree: Some("/work/tree".to_string()),
                branch: Some("fix/partial".to_string()),
                blocked_at_secs: 10,
            },
        )
        .unwrap();
    }

    fn refill_for(file: &Path, content: &str, harness: Option<&str>) -> PoolRefill {
        pool_refill_for_content_at_for_harness(
            file,
            content,
            PoolRefillTrigger::ReportComplete,
            crate::queue_claim::claim_clock_now_secs(),
            harness,
            TypingEvidence::Observe,
        )
        .unwrap()
    }

    /// `#poolquotarefillgate`: a freed slot is not refilled onto the harness
    /// that just ran out. Claim refuses that harness; the pool must not list
    /// the head, and it must say why.
    #[test]
    fn a_quota_block_withholds_next_heads_and_reports_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = pool_doc("subagents=2", &["do [#a]", "do [#b]", "do [#c]"]);
        std::fs::write(&file, &content).unwrap();
        start(&file, "do [#a]", "subagent:a");
        block_on_quota(&file, "claude-code");

        let refused = refill_for(&file, &content, Some("claude"));
        assert!(refused.next_heads.is_empty(), "{refused:#?}");
        let block = refused.quota_refill_block.as_ref().expect("reason");
        assert_eq!(block.harness.as_deref(), Some("claude-code"));
        assert!(
            block.reason.contains("session limit of claude-code"),
            "{block:?}"
        );
        assert!(
            block
                .reason
                .contains("do not start another worker on claude-code"),
            "{block:?}"
        );
        let text = refused.render().unwrap();
        assert!(
            text.contains("next heads withheld (worker_quota_exhausted on claude-code)"),
            "{text}"
        );
        assert!(text.contains("no refill head is offered"), "{text}");
        assert!(!text.contains("do [#b]"), "{text}");
        assert!(refused.is_actionable(), "the reason has to reach steering");

        let other = refill_for(&file, &content, Some("codex"));
        assert_eq!(
            other
                .next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            ["do [#b]", "do [#c]"],
            "{other:#?}"
        );
        assert!(other.quota_refill_block.is_none(), "{other:#?}");

        let unknown = refill_for(&file, &content, None);
        assert!(
            unknown.next_heads.is_empty(),
            "unknown harness fails closed: {unknown:#?}"
        );
        assert_eq!(
            unknown
                .quota_refill_block
                .as_ref()
                .map(|block| block.harness.as_deref()),
            Some(None),
        );

        let claude_claim = crate::queue_claim::claim_with_session(
            &file,
            "do [#b]",
            "subagent:b",
            7200,
            Some(agent_doc_queue::queue_claim::ClaimOwnerSession {
                harness: Some("claude".to_string()),
                session_id: Some("coordinator".to_string()),
                pane: None,
                pid: None,
            }),
        );
        let err = claude_claim.unwrap_err().to_string();
        assert!(err.contains("worker_quota_exhausted"), "{err}");
        assert!(
            err.contains("refusing to start a new worker on claude"),
            "{err}"
        );

        crate::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a",
            "worker:subagent:a",
            7200,
            1,
        )
        .unwrap();
        let resumed = refill_for(&file, &content, Some("claude"));
        assert!(resumed.quota_refill_block.is_none(), "{resumed:#?}");
        assert_eq!(
            resumed
                .next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            ["do [#b]"],
            "the resumed worker holds one slot: {resumed:#?}"
        );
    }

    /// `#poolhintparent`: a nested queue row is offered with its parent
    /// heading chain. Two PR headings each carry a `#rebase` child; after the
    /// first PR's child starts running, the refill offers the second child as
    /// `<parent>: <leaf>`, and every emitted `--item` selector names that
    /// exact row even though the other row has the same leaf text.
    #[test]
    fn a_nested_refill_head_names_its_parent_and_selects_that_exact_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue subagents=4 go -->\n- ### https://example.com/org/repo/pull/1\n  - #rebase\n- ### https://example.com/org/repo/pull/2\n  - #rebase\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        let clock = crate::queue_claim::claim_clock_now_secs();
        let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(clock);
        const FIRST: &str = "https://example.com/org/repo/pull/1: #rebase";
        const SECOND: &str = "https://example.com/org/repo/pull/2: #rebase";

        let both = refill_for(&file, content, Some("claude"));
        assert_eq!(
            both.next_heads
                .iter()
                .map(|head| head.item.as_str())
                .collect::<Vec<_>>(),
            [FIRST, SECOND],
            "{both:#?}"
        );

        start(&file, FIRST, "subagent:first");
        let refill = refill_for(&file, content, Some("claude"));
        let [head] = refill.next_heads.as_slice() else {
            panic!("one free nested head: {refill:#?}");
        };
        assert_eq!(head.item, SECOND, "{refill:#?}");
        for command in [
            &head.claim_command,
            &head.brief_command,
            &head.start_command,
        ] {
            assert!(command.contains(&format!("--item '{SECOND}'")), "{command}");
        }
        let text = refill.render().unwrap();
        assert!(
            text.contains(&format!(
                "Refill a free pool slot with queue item {SECOND:?}"
            )),
            "{text}"
        );

        // The emitted selector claims the second PR's child, not the first's.
        let (_, claim) =
            crate::queue_claim::claim(&file, &head.item, "subagent:second", 7200).unwrap();
        assert_eq!(
            claim.identity,
            agent_doc_queue::queue_claim::claim_identity(SECOND),
            "{claim:#?}"
        );
    }

    /// `#poolhintparent`: one live nested `#rebase` (the other PR's child is
    /// done) is still offered with its parent, so a unique leaf no longer
    /// drops the heading the coordinator needs to know which PR it is.
    #[test]
    fn a_unique_nested_leaf_still_carries_its_parent_heading() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue subagents=4 go -->\n- ### https://example.com/org/repo/pull/1\n  - ~~#rebase~~\n- ### https://example.com/org/repo/pull/2\n  - %% operator note %%\n  - #rebase\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        let refill = refill_for(&file, content, Some("claude"));
        let items = refill
            .next_heads
            .iter()
            .map(|head| head.item.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            items,
            ["https://example.com/org/repo/pull/2: #rebase"],
            "{refill:#?}"
        );
        assert!(
            refill.next_heads[0]
                .claim_command
                .contains("--item 'https://example.com/org/repo/pull/2: #rebase'"),
            "{refill:#?}"
        );
    }
}
