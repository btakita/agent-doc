//! Goal-loop redispatch (`#goalpresetterminal`).
//!
//! A queue row whose resolved `/goal` preset declares final states
//! (`REVIEW-CLEAN ...`, `BLOCKED ...`) owns a whole review → fix → fresh-review
//! loop. When its worker hands back without a completing final state, the
//! hand-back is an interrupted loop, not a completion. An already-answered
//! human-review `BLOCKED` does not complete (`#operatororderclosed`). `queue
//! report-complete` then:
//!
//! 1. records the hand-back (the worker's delivery worktree and remaining
//!    findings, verbatim) in the per-document `queue_goal_loop_handoffs` state
//!    row,
//! 2. requeues the exact attempt (`queue release --requeue` semantics), so the
//!    SAME row stays open and becomes dispatchable again, with no duplicate
//!    row, and
//! 3. leaves the row for the coordinator to claim and dispatch again; the next
//!    `queue brief` / dispatch authorization for the row carries the recorded
//!    hand-back.
//!
//! A hand-back that opens on a final state takes the ordinary report path and
//! retires the row's recorded hand-off. Closeout of the row is still gated by
//! the coordinator response carrying a final-state line
//! ([`agent_doc_queue::goal_preset_terminal`]).
//!
//! `#mergedprgoal`: a merged or closed subject pull request also takes that
//! report path. A pipe that nested `#adversarial-pr` under a finished address
//! stage is still that pull request, so it does not gain another generation.

use agent_doc_fs::project_document_state_identity;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_doc_queue::goal_preset_terminal::{
    GOAL_LOOP_HANDOFFS_STATE_KIND, GoalLoopHandoff, GoalLoopHandoffLedger,
};
use agent_doc_queue::queue_claim::QueueClaim;
use anyhow::{Context, Result};

/// `#mergedprgoal`: GitHub says the row's one subject pull request is merged
/// or closed. `None` when the row names no single pull request or GitHub was
/// not read.
pub fn settled_subject_state(
    content: &str,
    item_text: &str,
    observe: &mut impl FnMut(
        &agent_doc_queue::attempt_lineage_effect::CitedPullRequest,
    ) -> Option<agent_doc_queue::attempt_lineage_effect::PullRequestFacts>,
) -> Option<agent_doc_queue::attempt_lineage_effect::PullRequestLifecycle> {
    let ancestor =
        agent_doc_queue::document_queue::sole_ancestor_pull_request_url(content, item_text);
    let subject = agent_doc_queue::attempt_lineage_effect::goal_subject_pull_request(
        item_text,
        ancestor.as_deref(),
    )?;
    let facts = observe(&subject)?;
    facts.state.ends_goal_loop().then_some(facts.state)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn load_from_conn(
    conn: &agent_doc_sqlite::state_store::Connection,
    document_hash: &str,
) -> Result<GoalLoopHandoffLedger> {
    let Some(record) = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        conn,
        document_hash,
        GOAL_LOOP_HANDOFFS_STATE_KIND,
    )?
    else {
        return Ok(GoalLoopHandoffLedger::default());
    };
    serde_json::from_str(&record.payload_json).context("parse queue goal-loop hand-offs")
}

/// The document's recorded goal-loop hand-offs.
pub fn load(file: &Path) -> Result<GoalLoopHandoffLedger> {
    let Some((root, document_hash, _)) = project_document_state_identity(file)? else {
        return Ok(GoalLoopHandoffLedger::default());
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(GoalLoopHandoffLedger::default());
    }
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    load_from_conn(&conn, &document_hash)
}

fn mutate<T: Default>(
    file: &Path,
    mutate: impl FnOnce(&mut GoalLoopHandoffLedger) -> T,
) -> Result<T> {
    let Some((root, document_hash, canonical_path)) = project_document_state_identity(file)? else {
        return Ok(T::default());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .context("begin queue goal-loop hand-off transaction")?;
    let result = (|| {
        let mut ledger = load_from_conn(&conn, &document_hash)?;
        let value = mutate(&mut ledger);
        if ledger.handoffs.is_empty() {
            agent_doc_sqlite::state_store::clear_queue_document_state_in_db(
                &conn,
                &document_hash,
                GOAL_LOOP_HANDOFFS_STATE_KIND,
            )?;
        } else {
            agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
                &conn,
                &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                    document_hash: document_hash.clone(),
                    state_kind: GOAL_LOOP_HANDOFFS_STATE_KIND.to_string(),
                    canonical_path,
                    payload_json: serde_json::to_string(&ledger)
                        .context("serialize queue goal-loop hand-offs")?,
                    updated_at_secs: now_secs(),
                },
            )?;
        }
        Ok(value)
    })();
    match result {
        Ok(value) => {
            conn.execute_batch("COMMIT")
                .context("commit queue goal-loop hand-off transaction")?;
            Ok(value)
        }
        Err(err) => {
            if let Err(rollback) = conn.execute_batch("ROLLBACK") {
                eprintln!(
                    "[queue-claim] WARNING: goal-loop hand-off rollback failed after {err:#}: {rollback}"
                );
            }
            Err(err)
        }
    }
}

/// A hand-back `queue report-complete` requeued instead of reporting.
#[derive(Debug, Clone)]
pub struct GoalLoopRequeue {
    /// The requeued attempt.
    pub claim: QueueClaim,
    /// The final states the row's preset declares.
    pub final_states: Vec<String>,
    /// `#operatororderclosed`: skip the immediate pool refill. True only when
    /// the hand-back is an already-answered human-review `BLOCKED` and the
    /// pull-request response that says why is already written for this head.
    pub suppress_immediate_refill: bool,
    /// `#operatororderclosed`: the hand-back is `BLOCKED` on a human review the
    /// preset already refuses to approve or dismiss.
    pub answered_blocked_review: bool,
    /// `#reviewfixonhead`: the hand-back did not land the review's written fix
    /// on the current head.
    pub address_fix_pending: bool,
    /// `#addressinline`: an `#address` or `#adversarial-pr` hand-back whose
    /// root inline discussion threads are not shown on the current head.
    pub inline_threads_pending: bool,
    /// `#addressproof`: a claimed address completion had no observed head
    /// change and no observed review reply.
    pub address_effect_unproven: bool,
    /// `#presetorder`: the first later preset in the item's temporal order
    /// that this hand-back did not settle.
    pub next_ordered_preset: Option<String>,
}

/// `#goalpresetterminal`: decide `queue report-complete` for a goal-loop row.
///
/// Returns `Ok(None)` when the ordinary report path applies: `item` has no
/// live subagent claim, its preset declares no final states, or `response`
/// opens on a declared final state that completes the order (which also
/// retires the row's recorded hand-off). An already-answered human-review
/// `BLOCKED` does not complete (`#operatororderclosed`). A row that names
/// presets in temporal order stays open until each later preset is settled
/// (`#presetorder`); `NO-WRITTEN-FIX` settles only the address half. Otherwise the
/// hand-back is an interrupted loop: it is recorded,
/// the exact attempt is requeued so the same row is dispatchable again, and
/// the requeued claim is returned. The caller reprojects the claim marker.
pub fn requeue_nonterminal_hand_back(
    file: &Path,
    content: &str,
    item: &str,
    generation: Option<u64>,
    response: &str,
) -> Result<Option<GoalLoopRequeue>> {
    requeue_nonterminal_hand_back_reporting(file, content, item, generation, response, None)
}

/// The push a `queue report-complete` names in its own repository provenance
/// (`--source-repo`, `--source-sha`, `--pushed-ref`), before it is recorded
/// (`#presetorder`).
#[derive(Debug, Clone)]
pub struct ReportedPush {
    pub source_repo: std::path::PathBuf,
    pub source_sha: String,
    pub pushed_ref: String,
}

/// [`requeue_nonterminal_hand_back`] with the push the report itself names.
/// A verified push of this exact owner and generation, made inside its claim
/// window, settles a later push stage (`#presetorder`).
pub fn requeue_nonterminal_hand_back_reporting(
    file: &Path,
    content: &str,
    item: &str,
    generation: Option<u64>,
    response: &str,
    reported_push: Option<&ReportedPush>,
) -> Result<Option<GoalLoopRequeue>> {
    requeue_nonterminal_hand_back_inner(
        file,
        content,
        item,
        generation,
        response,
        reported_push,
        crate::attempt_lineage_effect::github_pull_request_facts,
    )
}

/// [`requeue_nonterminal_hand_back`] reading the subject pull request with
/// `observe` (`#mergedprgoal`).
pub fn requeue_nonterminal_hand_back_with(
    file: &Path,
    content: &str,
    item: &str,
    generation: Option<u64>,
    response: &str,
    observe: impl FnMut(
        &agent_doc_queue::attempt_lineage_effect::CitedPullRequest,
    ) -> Option<agent_doc_queue::attempt_lineage_effect::PullRequestFacts>,
) -> Result<Option<GoalLoopRequeue>> {
    requeue_nonterminal_hand_back_inner(file, content, item, generation, response, None, observe)
}

fn requeue_nonterminal_hand_back_inner(
    file: &Path,
    content: &str,
    item: &str,
    generation: Option<u64>,
    response: &str,
    reported_push: Option<&ReportedPush>,
    mut observe: impl FnMut(
        &agent_doc_queue::attempt_lineage_effect::CitedPullRequest,
    ) -> Option<agent_doc_queue::attempt_lineage_effect::PullRequestFacts>,
) -> Result<Option<GoalLoopRequeue>> {
    let ledger = crate::queue_claim::load_ledger_following(file, content)?;
    // `#reportcompleteselector`: the same selector resolution as the report.
    let Some(claim) = ledger.resolve_selector(item)?.cloned() else {
        return Ok(None);
    };
    if !claim.owner.starts_with("subagent:")
        || crate::queue_claim::bound_attempt_is_structural_context(content, &claim)
    {
        return Ok(None);
    }
    // `#mergedprgoal`: the subject pull request already merged or closed.
    // Report this hand-back instead of requeuing another generation. A stale
    // generation still falls through to the existing generation guard.
    if generation.is_none_or(|generation| generation == claim.generation)
        && let Some(state) = settled_subject_state(content, &claim.item_text, &mut observe)
    {
        let reportable = reopen_if_reportable_lost(file, &claim, generation, response)?;
        if reportable {
            let identity = claim.identity.clone();
            let live = agent_doc_queue::queue_continuation::live_queue_head_identities(content);
            mutate(file, |ledger| {
                ledger.forget(&identity);
                if let Some(live) = live.as_ref() {
                    ledger.retain_live(live);
                }
            })?;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_goal_loop_settled_pull_request owner={} generation={} state={state:?} item_bytes={} (#mergedprgoal)",
                claim.owner,
                claim.generation,
                claim.item_text.trim().len(),
            ),
        );
        return Ok(None);
    }
    let presets =
        agent_doc_frontmatter_io::session::effective_prompt_presets_for_drain(content, file);
    let preset_pairs = agent_doc_queue::goal_preset_terminal::resolved_presets(&presets);
    // `#compositepreset`: a composite preset (`#address-adversarial-push`
    // authored as `#address |> #adversarial | #push`) carries its callees'
    // final states, address receipt, inline threads and order. Every
    // preset-derived decision below reads the head as that chain.
    let composites = agent_doc_queue::composite_preset::composites(&presets);
    let gate_item =
        agent_doc_queue::composite_preset::expand_composite_presets(&claim.item_text, &composites);
    // `#multiharnessreview`: preset rosters and the row's `reviewers=` token
    // gate REVIEW-CLEAN for every completion check below. This does not
    // replace the inherited preset map.
    let _review_rosters =
        agent_doc_queue::goal_preset_terminal::ReviewRosterGuard::install(&presets);
    let _stage_reviewers =
        agent_doc_queue::goal_preset_terminal::StageReviewersGuard::install_from_rows([
            claim.item_text.as_str(),
            gate_item.as_str(),
        ]);
    let bodies = agent_doc_queue::goal_preset_terminal::head_goal_preset_bodies_in(
        &gate_item,
        &preset_pairs,
    );
    let answered_blocked_review =
        agent_doc_queue::goal_preset_terminal::blocked_review_order_already_answered(
            response, &bodies,
        );
    // External evidence normally goes to prompt pressure. The resolved goal
    // order can supersede the requested decision on this exact claim.
    if let Some(blocker) = agent_doc_queue::prompt_pressure::parse_prompt_blocker(response)
        .filter(|blocker| blocker.evidence.is_some())
    {
        if !answered_blocked_review || !blocker.matches_prompt(&claim.item_text) {
            return Ok(None);
        }
        anyhow::ensure!(
            generation.is_some() || claim.generation == 0,
            "external blocker requires --generation for the exact started worker attempt"
        );
        anyhow::ensure!(
            claim.worker_binding_holds_attempt()
                && matches!(
                    claim.state,
                    agent_doc_queue::queue_claim::QueueClaimState::Running
                        | agent_doc_queue::queue_claim::QueueClaimState::Lost
                ),
            "external blocker requires the exact started, unfinished worker attempt"
        );
    }
    let final_states =
        agent_doc_queue::goal_preset_terminal::head_final_states_in(&gate_item, &preset_pairs);
    let address_run =
        agent_doc_queue::address_fix_on_head::head_is_address_run(&gate_item, &preset_pairs);
    let current_address_lands = address_run
        && agent_doc_queue::address_fix_on_head::address_run_lands_written_fix(response);
    // Reject a stale hand-back before it can publish an observation on the
    // current generation.
    if address_run && let Some(generation) = generation {
        anyhow::ensure!(
            generation == claim.generation,
            "stale queue claim generation {generation}; current generation is {}",
            claim.generation,
        );
    }
    let effect_observation = if address_run && claim.worker_binding_holds_attempt() {
        // `#pushedaddresseffect`: a verified push of this exact generation
        // proves the effect a missing before receipt cannot.
        crate::address_effect::observation_with_verified_push(
            file,
            &claim,
            crate::address_effect::observation_for_claim(file, &claim),
        )
    } else {
        agent_doc_queue::address_completion_proof::AddressObservation::Unseen
    };
    let effect_unknown = address_run
        && crate::address_effect::worker_observation_requires_reconciliation(
            file,
            &claim,
            &effect_observation,
        );
    if effect_unknown {
        anyhow::ensure!(
            generation == Some(claim.generation) && claim.worker_binding_holds_attempt(),
            "unknown address effect requires the exact started worker generation"
        );
    }
    let _effect_guard = agent_doc_queue::address_completion_proof::AddressEffectGuard::install_item(
        &claim.item_text,
        effect_observation,
    );
    let effect_unproven = address_run
        && agent_doc_queue::address_completion_proof::address_effect_unproven(
            &claim.item_text,
            &composites,
        );
    // `#addressinline`: `#address` declares no final states, so the empty-state
    // return must not skip a row whose inline discussion threads are unsettled.
    let inline_goal = agent_doc_queue::inline_discussion::head_requires_inline_discussions(
        &gate_item,
        &preset_pairs,
    );
    let inline_pending =
        inline_goal && !agent_doc_queue::inline_discussion::inline_threads_settled(response);
    // `#operatororderclosed`: an already-answered human-review BLOCKED does not
    // complete. `#adversarialselfreview`: a REVIEW-CLEAN that admits no posted
    // COMMENTED review does not complete. `#reviewfixonhead`: an address run
    // stays open until the written fix is on the current head.
    // `#addressinline`: an inline goal stays open until every root thread's
    // written fix is on that head.
    // `#presetorder`: a settled address half, including `NO-WRITTEN-FIX`, does
    // not finish a row that still has a later preset. The first preset keeps
    // its own receipt, so `#rebase then #adversarial-pr` still completes on
    // REVIEW-CLEAN.
    //
    // `#pipestagereceipt`: the two briefs each demand one receipt, so a pipe
    // `#address |> #adversarial-pr` alternates `FIX-ON-HEAD` and `REVIEW-CLEAN`.
    // The immediately previous hand-back of this row supplies the missing half
    // when both name the same head. A withheld review, a contradicted address
    // receipt, or a different head does not carry.
    let order = agent_doc_queue::preset_order::temporal_preset_order(&gate_item, &preset_pairs);
    let prior_record = load(file).ok().and_then(|ledger| {
        ledger.latest_for(&claim.identity).and_then(|prior| {
            if prior.generation >= claim.generation
                || prior.quota_block.is_some()
                || prior.prompt_pressure.is_some()
                || prior.address_effect_unknown
                || prior.item_text != claim.item_text
            {
                return None;
            }
            Some(prior.clone())
        })
    });
    let prior_view = prior_record
        .as_ref()
        .filter(|_| order.len() >= 2)
        .map(|prior| agent_doc_queue::preset_order::PriorOrderedHandoff {
            response: prior.response.as_str(),
            address_fix_pending: prior.address_fix_pending,
            address_effect_unproven: prior.address_effect_unproven,
            address_effect_unknown: prior.address_effect_unknown,
        });
    let carried_address = order.len() >= 2
        && !current_address_lands
        && prior_view.as_ref().is_some_and(|prior| {
            agent_doc_queue::preset_order::preset_phase_settled_with_prior(
                "#address",
                response,
                Some(prior),
                &preset_pairs,
            )
        });
    let address_lands = current_address_lands || carried_address;
    let address_pending = address_run && !address_lands;
    // `#presetorder`: a push verified to have happened inside this exact
    // owner's and generation's claim window settles the push stage, from the
    // report's own provenance or a recorded lineage receipt. Read only when
    // the hand-back's text leaves `#push` unmet.
    let mut push_proof: Option<Option<String>> = None;
    let next_ordered_preset = agent_doc_queue::preset_order::first_unmet_later_preset_settling(
        &order,
        response,
        prior_view.as_ref(),
        &preset_pairs,
        |name| {
            agent_doc_queue::preset_order::is_push_stage(name)
                && push_proof
                    .get_or_insert_with(|| {
                        crate::queue_lineage::claim_window_push_sha(
                            file,
                            &claim,
                            reported_push.map(|push| {
                                (
                                    push.source_repo.as_path(),
                                    push.source_sha.as_str(),
                                    push.pushed_ref.as_str(),
                                )
                            }),
                        )
                    })
                    .is_some()
        },
    );
    if let Some(Some(sha)) = push_proof.as_ref() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_ordered_push_verified owner={} generation={} sha={sha} (#presetorder)",
                claim.owner, claim.generation,
            ),
        );
    }
    let later_unmet = next_ordered_preset.is_some();
    let current_goal_completes = !final_states.is_empty()
        && agent_doc_queue::goal_preset_terminal::hand_back_completes_goal_loop(
            response,
            &final_states,
            &bodies,
        );
    let carried_goal = prior_record.as_ref().is_some_and(|prior| {
        order.len() >= 2
            && agent_doc_queue::preset_order::prior_goal_completion_carries(
                response,
                &prior.response,
                &final_states,
                &bodies,
                current_address_lands,
            )
    });
    let completes_order = !answered_blocked_review
        && !address_pending
        && !effect_unproven
        && !inline_pending
        && (current_goal_completes || carried_goal);
    let ordinary_empty = !address_run && !inline_goal && final_states.is_empty();
    let settled_inline_without_states = inline_goal
        && !inline_pending
        && !address_pending
        && !effect_unproven
        && final_states.is_empty();
    // A landed `#address` receipt completes only a pure address run. A row
    // that also declares goal final states stays open until REVIEW-CLEAN or
    // BLOCKED is settled on this hand-back or the previous one
    // (`#crossagenthandoff`, `#pipestagereceipt`).
    let address_completes =
        address_lands && !effect_unproven && final_states.is_empty() && !later_unmet;
    if !address_pending
        && !effect_unproven
        && !inline_pending
        && !later_unmet
        && (ordinary_empty || settled_inline_without_states || completes_order || address_completes)
    {
        let reportable = reopen_if_reportable_lost(file, &claim, generation, response)?;
        // `#lostrowreportreopen`: the recorded hand-off is the gate-requeue
        // proof a reopen needs. Retire it only once this report can land; a
        // refused report keeps it for the next attempt.
        if reportable && (completes_order || address_completes || settled_inline_without_states) {
            let identity = claim.identity.clone();
            let live = agent_doc_queue::queue_continuation::live_queue_head_identities(content);
            mutate(file, |ledger| {
                ledger.forget(&identity);
                if let Some(live) = live.as_ref() {
                    ledger.retain_live(live);
                }
            })?;
        }
        return Ok(None);
    }
    let live = agent_doc_queue::queue_continuation::live_queue_head_identities(content);
    let generation = generation.unwrap_or(claim.generation);
    if generation != claim.generation {
        anyhow::bail!(
            "stale queue claim generation {generation}; current generation is {}",
            claim.generation
        );
    }
    let handoff = GoalLoopHandoff {
        identity: claim.identity.clone(),
        item_text: claim.item_text.clone(),
        owner: claim.owner.clone(),
        worker_id: claim.worker.as_ref().map(|worker| worker.worker_id.clone()),
        generation: claim.generation,
        final_states: final_states.clone(),
        response: response.trim().to_string(),
        recorded_at_secs: now_secs(),
        quota_block: None,
        prompt_pressure: None,
        address_fix_pending: address_pending,
        inline_threads_pending: inline_pending,
        address_effect_unproven: effect_unproven,
        address_effect_unknown: effect_unknown,
    };
    mutate(file, |ledger| {
        if let Some(live) = live.as_ref() {
            ledger.retain_live(live);
        }
        ledger.record(handoff);
    })?;
    if effect_unknown {
        // This is a retained nonterminal hand-back, not a completion
        // receipt. Recovery must not promote it or release work for replay.
        anyhow::bail!(
            "{}",
            crate::address_effect::unknown_effect_refusal(file, &claim)
        );
    }
    crate::cross_harness_handoff::record_goal_requeue(file, content, &claim, response)?;
    let requeued = crate::claim_release_receipt::release_attempt(
        file,
        &claim.item_text,
        crate::claim_release_receipt::ReleaseKind::Requeue,
        Some(claim.generation),
    )?
    .context("the goal hand-back no longer owns the queue attempt")?;
    crate::lost_running::settle_requeued_attempt(file, &requeued)?;
    let tag = if address_pending {
        "#reviewfixonhead"
    } else if effect_unproven {
        "#addressproof"
    } else if inline_pending {
        "#addressinline"
    } else if later_unmet {
        "#presetorder"
    } else {
        "#goalpresetterminal"
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_goal_loop_hand_back_requeued owner={} generation={} final_states={} response_bytes={} item_bytes={} ({tag})",
            requeued.owner,
            requeued.generation,
            final_states.join(","),
            response.trim().len(),
            requeued.item_text.trim().len(),
        ),
    );
    let suppress_immediate_refill = answered_blocked_review
        && agent_doc_queue::goal_preset_terminal::response_published_pull_request_explanation(
            response,
        );
    Ok(Some(GoalLoopRequeue {
        claim: requeued,
        final_states,
        suppress_immediate_refill,
        answered_blocked_review,
        address_fix_pending: address_pending,
        inline_threads_pending: inline_pending,
        address_effect_unproven: effect_unproven,
        next_ordered_preset,
    }))
}

/// Reopen a `Lost` attempt whose hand-back now passes its gate, so the
/// ordinary report can land (`#inlinegatefalsereject`, `#lostrowreportreopen`).
/// Returns whether the claim is reportable: it was not `Lost`, or it reopened.
///
/// Two proofs reopen exactly this generation and worker:
///
/// - A gate (`#goalpresetterminal`, `#reviewfixonhead`, `#addressinline`)
///   requeued it, recording a hand-off for that generation and worker. The
///   gate's verdict is what lost the attempt, and this hand-back now
///   satisfies the gate. A later plain `queue release --requeue` does not
///   remove that hand-off, and the gate may have landed on an attempt the
///   harness had already frozen when its worker ended.
/// - The harness end-freeze recorded this hand-back as the worker's last
///   message, and nothing abandoned the attempt since: the coordinator is
///   reporting the hand-back the freeze said it may report.
///
/// A quota or prompt-pressure requeue is not a gate verdict, a plain
/// `queue release --requeue` with neither proof is a deliberate abandon, and a
/// reclaim moved the generation; none of them reopens.
fn reopen_if_reportable_lost(
    file: &Path,
    claim: &QueueClaim,
    generation: Option<u64>,
    response: &str,
) -> Result<bool> {
    let lost = claim.state == agent_doc_queue::queue_claim::QueueClaimState::Lost;
    let requeued_running =
        agent_doc_queue::lost_running_recovery::authorized_running_requeue(claim);
    if !lost && !requeued_running {
        return Ok(true);
    }
    let Some(worker_id) = claim
        .worker
        .as_ref()
        .map(|worker| worker.worker_id.as_str())
    else {
        return Ok(false);
    };
    let generation = generation.unwrap_or(claim.generation);
    if generation != claim.generation {
        return Ok(false);
    }
    let ledger = load(file)?;
    let gate_requeued = ledger.handoffs.iter().any(|handoff| {
        handoff.identity == claim.identity
            && handoff.generation == claim.generation
            && handoff.worker_id.as_deref() == Some(worker_id)
            && handoff.quota_block.is_none()
            && handoff.prompt_pressure.is_none()
    });
    Ok(crate::queue_claim::reopen_lost_attempt_for_report(
        file,
        &claim.item_text,
        claim.generation,
        worker_id,
        gate_requeued,
        response,
    )?
    .is_some())
}

/// `#promptpressure`: record an unfinished prompt hand-back and requeue the
/// exact attempt. `stored_response` is what the next brief quotes: the prose
/// hand-back, or the one-line review pointer. No completion cell is written.
/// A review hand-back closes the attempt instead (`#blockerreportterminal`).
pub fn requeue_with_prompt_pressure(
    file: &Path,
    content: &str,
    claim: &QueueClaim,
    generation: Option<u64>,
    stored_response: &str,
    kind: agent_doc_queue::goal_preset_terminal::PromptPressureKind,
) -> Result<QueueClaim> {
    let generation = generation.unwrap_or(claim.generation);
    if generation != claim.generation {
        anyhow::bail!(
            "stale queue claim generation {generation}; current generation is {}",
            claim.generation
        );
    }
    let live = agent_doc_queue::queue_continuation::live_queue_head_identities(content);
    let handoff = GoalLoopHandoff {
        identity: claim.identity.clone(),
        item_text: claim.item_text.clone(),
        owner: claim.owner.clone(),
        worker_id: claim.worker.as_ref().map(|worker| worker.worker_id.clone()),
        generation: claim.generation,
        final_states: Vec::new(),
        response: stored_response.trim().to_string(),
        recorded_at_secs: now_secs(),
        quota_block: None,
        prompt_pressure: Some(kind.clone()),
        address_fix_pending: false,
        inline_threads_pending: false,
        address_effect_unproven: false,
        address_effect_unknown: false,
    };
    mutate(file, |ledger| {
        if let Some(live) = live.as_ref() {
            ledger.retain_live(live);
        }
        ledger.record(handoff);
    })?;
    // `#blockerreportterminal`: a review hand-back closes the attempt. The
    // review holds the row until the operator resolves it, so no replacement
    // is owed and nothing is left live to read as `replacement_pending`.
    // A prose hand-back keeps the ordinary requeue: its row is redispatched.
    let closed = kind == agent_doc_queue::goal_preset_terminal::PromptPressureKind::Review;
    let requeued = if closed {
        crate::queue_claim::close_attempt_for_prompt_blocker(
            file,
            &claim.item_text,
            claim.generation,
        )?
    } else {
        crate::claim_release_receipt::release_attempt(
            file,
            &claim.item_text,
            crate::claim_release_receipt::ReleaseKind::Requeue,
            Some(claim.generation),
        )?
    }
    .unwrap_or_else(|| claim.clone());
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_prompt_pressure_requeued owner={} generation={} kind={kind:?} attempt={} response_bytes={} item_bytes={} (#promptpressure)",
            requeued.owner,
            requeued.generation,
            if closed { "closed" } else { "requeued" },
            stored_response.trim().len(),
            requeued.item_text.trim().len(),
        ),
    );
    Ok(requeued)
}

/// Record an explicitly requeued quota-blocked attempt, so the next worker's
/// brief names its partial branch and worktree (`#harnessquotaexhausted`).
pub fn record_quota_requeue(file: &Path, claim: &QueueClaim) -> Result<()> {
    let Some(block) = claim.quota_block.clone() else {
        return Ok(());
    };
    let handoff = GoalLoopHandoff {
        identity: claim.identity.clone(),
        item_text: claim.item_text.clone(),
        owner: claim.owner.clone(),
        worker_id: claim.worker.as_ref().map(|worker| worker.worker_id.clone()),
        generation: claim.generation,
        final_states: Vec::new(),
        response: block.evidence.clone(),
        recorded_at_secs: now_secs(),
        quota_block: Some(block),
        prompt_pressure: None,
        address_fix_pending: false,
        inline_threads_pending: false,
        address_effect_unproven: false,
        address_effect_unknown: false,
    };
    mutate(file, |ledger| ledger.record(handoff))
}

/// Attach the row's recorded interrupted hand-back, if any, to a dispatch
/// authorization for `item`, so the next worker continues the same loop. An
/// unreadable ledger is reported and treated as "no hand-off".
pub fn attach_prior_attempt(
    file: &Path,
    item: &str,
    authorization: &mut agent_doc_queue::subagent_brief::SubagentAuthorization,
) {
    let ledger = match load(file) {
        Ok(ledger) => ledger,
        Err(err) => {
            eprintln!(
                "[queue-claim] WARNING: could not read goal-loop hand-offs for {}: {err:#}",
                file.display()
            );
            return;
        }
    };
    let identity = agent_doc_queue::queue_claim::claim_identity(item);
    let normalized = agent_doc_document::queue_projection::strip_priority_markers(item)
        .trim()
        .to_string();
    let handoff = ledger.latest_for(&identity).or_else(|| {
        ledger.handoffs.iter().rev().find(|handoff| {
            agent_doc_document::queue_projection::strip_priority_markers(&handoff.item_text).trim()
                == normalized
        })
    });
    if let Some(handoff) = handoff {
        authorization.attach_prior_goal_attempt(handoff.clone());
    }
}
