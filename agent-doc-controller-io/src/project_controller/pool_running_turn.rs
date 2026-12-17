//! `#subagentworkpool`: paste a pool refill into a turn that is already running.
//!
//! The pure decision is [`agent_doc_controller::pool_running_turn`]. This module
//! is the controller tick: one capture when dispatch debt exists, and a paste
//! only while the pane proves a live turn. An idle composer is left untouched.
//! A Grok status line that says Enter would interrupt a blocked wait is left
//! untouched too (`#blockedwaitentercancels`): that Enter cancels the turn the
//! worker is bound to. The refill stays owed until the wait ends. Steering
//! that is already queued is not this paste (`#waitforcesteer`): one Enter
//! sends that queue when the pane is waiting and the composer is empty.
//!
//! `#poolturnrevisiongate`: an idle project must not rebuild every attached
//! document's text on this tick. A hook-injecting owner (Claude, Codex) never
//! owes this paste, so its document is not read at all. A hookless owner's
//! text is memoized by the relay's compact [`CurrentRevision`]: an unchanged
//! revision reuses the text, and the refill itself is still recomputed every
//! tick from the current claims and clock, so nothing time- or claim-driven
//! is cached.
//!
//! [`CurrentRevision`]: agent_doc_crdt_relay_io::CurrentRevision

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::live_turn_follow_up::{
    current_steering_cycle_id, mark_live_turn_follow_up_queued,
    refresh_outstanding_live_turn_follow_up, reopen_pasted_live_turn_follow_up,
    stage_live_turn_follow_up,
};
use agent_doc_controller::actor::ActorState;
use agent_doc_controller::live_turn_follow_up::LiveTurnFollowUpSlot;
use agent_doc_controller::pool_running_turn::{
    PoolRunningTurnFollowUpDecision, PoolRunningTurnFollowUpObservation,
    PoolRunningTurnFollowUpSkip, pool_running_turn_follow_up_decision,
};
use agent_doc_harness::HarnessConfig;
use agent_doc_harness::queued_steering_wait::queued_steering_force;
use agent_doc_harness::steering_delivery::{BusyDelivery, steering_delivery_adapter};
use agent_doc_queue::subagent_pool::PoolRunningTurnRefill;
use agent_doc_sqlite::state_store;
use anyhow::Result;

use super::pool_heartbeat::pool_heartbeat_document_text;
use super::*;

const POOL_RUNNING_TURN_TICK_INTERVAL: Duration = Duration::from_secs(15);
/// One Enter per distinct queue line. The tick is 15 s, so a shorter window
/// would press again while the same queue is still on screen.
const QUEUED_STEERING_FORCE_RETRY: Duration = Duration::from_secs(45);
const POOL_RUNNING_TURN_RECEIPT_KEY_PREFIX: &str = "subagent_pool_running_turn_refill";
const POOL_RUNNING_TURN_HEADS_KEY_PREFIX: &str = "subagent_pool_running_turn_heads";
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const SUBMIT_SETTLE: Duration = Duration::from_millis(80);
const SUBMIT_POLLS: usize = 4;

fn hook_injects(harness: &str) -> bool {
    steering_delivery_adapter(harness).busy == BusyDelivery::PostToolUseHook
}

fn receipt_key(document_hash: &str) -> String {
    format!("{POOL_RUNNING_TURN_RECEIPT_KEY_PREFIX}:{document_hash}")
}

fn heads_key(document_hash: &str) -> String {
    format!("{POOL_RUNNING_TURN_HEADS_KEY_PREFIX}:{document_hash}")
}

fn queue_paused(conn: &state_store::Connection, project_root: &Path, file: &Path) -> Result<bool> {
    let document_id = file
        .canonicalize()
        .unwrap_or_else(|_| file.to_path_buf())
        .to_string_lossy()
        .into_owned();
    Ok(state_store::load_effective_queue_control_from_db(
        conn,
        &document_id,
        &project_root.to_string_lossy(),
    )?
    .is_some_and(|control| control.state == "paused"))
}

struct StoredDelivery {
    fingerprint: String,
    at_secs: Option<u64>,
}

fn parse_delivery(record: &str) -> StoredDelivery {
    match record.rsplit_once('@') {
        Some((fingerprint, at)) => match at.parse::<u64>() {
            Ok(at) => StoredDelivery {
                fingerprint: fingerprint.to_string(),
                at_secs: Some(at),
            },
            Err(_) => StoredDelivery {
                fingerprint: record.to_string(),
                at_secs: None,
            },
        },
        None => StoredDelivery {
            fingerprint: record.to_string(),
            at_secs: None,
        },
    }
}

fn load_delivery(conn: &state_store::Connection, file: &Path) -> Result<Option<StoredDelivery>> {
    let key = receipt_key(&agent_doc_fs::document_state_hash(file)?);
    Ok(
        state_store::load_project_runtime_state_from_db(conn, &key)?
            .map(|raw| parse_delivery(&raw)),
    )
}

/// `(fingerprint matches, seconds since that paste)`.
///
/// A receipt written before the 90-second clock has no timestamp. It reads as
/// already elapsed so a head that has been sitting unclaimed is nudged on the
/// next tick instead of waiting out another silent turn.
fn delivery_age(
    conn: &state_store::Connection,
    file: &Path,
    fingerprint: &str,
    now_secs: u64,
) -> Result<(bool, Option<u64>)> {
    let Some(stored) = load_delivery(conn, file)? else {
        return Ok((false, None));
    };
    if stored.fingerprint != fingerprint {
        return Ok((false, None));
    }
    let age = match stored.at_secs {
        Some(at) => now_secs.saturating_sub(at),
        None => u64::MAX,
    };
    Ok((true, Some(age)))
}

fn record_receipt(
    file: &Path,
    project_root: &Path,
    fingerprint: &str,
    heads: &[String],
) -> Result<()> {
    record_receipt_at(
        file,
        project_root,
        fingerprint,
        heads,
        controller_model_pressure_now_secs(),
    )
}

fn record_receipt_at(
    file: &Path,
    project_root: &Path,
    fingerprint: &str,
    heads: &[String],
    at_secs: u64,
) -> Result<()> {
    let conn = open_state_db(project_root)?;
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    state_store::upsert_project_runtime_state_in_db(
        &conn,
        &receipt_key(&document_hash),
        &format!("{fingerprint}@{at_secs}"),
        at_secs.saturating_mul(1_000),
    )?;
    let mut clocks = std::collections::BTreeMap::new();
    for head in heads {
        clocks.insert(head.clone(), at_secs);
    }
    state_store::upsert_project_runtime_state_in_db(
        &conn,
        &heads_key(&document_hash),
        &serde_json::to_string(&clocks)?,
        at_secs.saturating_mul(1_000),
    )
}

fn load_head_clocks(
    conn: &state_store::Connection,
    file: &Path,
) -> Result<std::collections::BTreeMap<String, u64>> {
    let key = heads_key(&agent_doc_fs::document_state_hash(file)?);
    let Some(raw) = state_store::load_project_runtime_state_from_db(conn, &key)? else {
        return Ok(std::collections::BTreeMap::new());
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

/// What one document owes the running turn, before the pane is captured.
pub(super) fn pool_running_turn_obligation(
    conn: &state_store::Connection,
    project_root: &Path,
    file: &Path,
    harness: &str,
    refill: Option<&PoolRunningTurnRefill>,
) -> Result<PoolRunningTurnObligation> {
    let Some(refill) = refill else {
        return Ok(PoolRunningTurnObligation::Skip(
            PoolRunningTurnFollowUpSkip::NothingToDispatch,
        ));
    };
    let now_secs = controller_model_pressure_now_secs();
    let (delivered, mut secs_since_last_nudge) =
        delivery_age(conn, file, &refill.fingerprint, now_secs)?;
    let head_clocks = load_head_clocks(conn, file)?;
    // A different head set is new debt, including a head that left. An empty
    // head list keeps the fingerprint receipt: older callers recorded no
    // per-head clocks.
    let unseen_head = !refill.heads.is_empty()
        && agent_doc_controller::pool_running_turn::dispatch_head_set_changed(
            &refill.heads,
            &head_clocks,
        );
    if !delivered
        && !unseen_head
        && !refill.heads.is_empty()
        && let Some(oldest) = refill
            .heads
            .iter()
            .filter_map(|head| head_clocks.get(head).copied())
            .min()
    {
        // The aggregate fingerprint moved. The heads did not, so their own
        // paste time stands. A document edit must not start the 90 seconds over.
        secs_since_last_nudge = Some(now_secs.saturating_sub(oldest));
    }
    let compaction = crate::compaction_pause::observe(file, now_secs);
    let secs_since_last_nudge = secs_since_last_nudge.map(|secs| {
        agent_doc_controller::pool_running_turn::nudge_age_after_compaction(
            secs,
            now_secs,
            compaction.finished_at_secs,
        )
    });
    let observation = PoolRunningTurnFollowUpObservation {
        next_heads: refill.next_heads,
        unstarted: refill.unstarted,
        delivered,
        queue_paused: queue_paused(conn, project_root, file)?,
        hook_injects: hook_injects(harness),
        // Capture is the caller's next step. Asking with the turn live reports
        // whether a paste is still owed; `TurnNotLive` and `EnterWouldCancel`
        // are decided after capture.
        turn_live: true,
        enter_would_cancel: false,
        secs_since_last_nudge,
        claim_brief_or_start_in_progress: crate::dispatch_step::dispatch_step_in_progress(
            file, now_secs,
        ),
        compaction_in_progress: compaction.in_progress,
        unseen_head,
    };
    Ok(match pool_running_turn_follow_up_decision(observation) {
        PoolRunningTurnFollowUpDecision::FollowUp => {
            PoolRunningTurnObligation::Capture(refill.clone())
        }
        PoolRunningTurnFollowUpDecision::Skip(skip) => PoolRunningTurnObligation::Skip(skip),
    })
}

/// `#poolturnrevisiongate`: one document's text and the revision it was read at.
///
/// Before this memo, the 15 s tick materialized every attached document's
/// canonical text per actor, SHA-256'd it under the relay-hub lock, and wrote a
/// `crdt_current_text` `ops.log` line, whether or not any turn was live or any
/// head had been added. haiven-dev, 2026-11-22: 11 documents (one 233 KB),
/// 3-4% idle CPU with 13-18% bursts and ~1.3 KB/s of `ops.log`.
///
/// Same contract as `#idlewatchrevisiongate`: the revision is read *before* the
/// text on a miss, so a document that changes between the two reads stores the
/// older revision and misses again next tick. Only a `Current` revision is a
/// key. `Detached`, a missing replica, or a failed probe falls through to the
/// existing read and drops the entry.
///
/// A hit while the relay's commit barrier is not ready serves the canonical
/// text at that same revision instead of skipping the tick. That is the text
/// the previous tick already acted on, and the delivery receipt keeps the same
/// fingerprint from being pasted twice.
struct MemoizedRunningTurnText {
    revision: agent_doc_crdt_relay_io::CurrentRevision,
    text: std::sync::Arc<str>,
}

/// The document text this tick decides from, read only when its revision moved.
fn running_turn_document_text(
    texts: &mut HashMap<PathBuf, MemoizedRunningTurnText>,
    file: &Path,
    read_revision: impl FnOnce(&Path) -> Result<agent_doc_crdt_relay_io::CurrentRevision>,
    read_text: impl FnOnce(&Path) -> Result<Option<String>>,
) -> Result<Option<std::sync::Arc<str>>> {
    let revision = match read_revision(file) {
        Ok(revision @ agent_doc_crdt_relay_io::CurrentRevision::Current { .. }) => {
            if let Some(cached) = texts.get(file).filter(|cached| cached.revision == revision) {
                return Ok(Some(cached.text.clone()));
            }
            Some(revision)
        }
        _ => None,
    };
    let text = match read_text(file) {
        Ok(Some(text)) => std::sync::Arc::<str>::from(text),
        other => {
            texts.remove(file);
            return other.map(|_| None);
        }
    };
    match revision {
        Some(revision) => {
            texts.insert(
                file.to_path_buf(),
                MemoizedRunningTurnText {
                    revision,
                    text: text.clone(),
                },
            );
        }
        None => {
            texts.remove(file);
        }
    }
    Ok(Some(text))
}

/// One document's obligation this tick, from the cheapest sufficient read.
///
/// A hook-injecting owner returns `HookInjects` before any read: the decision
/// skips it for every observation, so the text cannot change the answer.
#[allow(clippy::too_many_arguments)]
fn running_turn_document_obligation(
    texts: &mut HashMap<PathBuf, MemoizedRunningTurnText>,
    conn: &state_store::Connection,
    project_root: &Path,
    file: &Path,
    harness: &str,
    read_revision: impl FnOnce(&Path) -> Result<agent_doc_crdt_relay_io::CurrentRevision>,
    read_text: impl FnOnce(&Path) -> Result<Option<String>>,
    refill_for: impl FnOnce(&str) -> Result<Option<PoolRunningTurnRefill>>,
) -> Result<PoolRunningTurnObligation> {
    if hook_injects(harness) {
        texts.remove(file);
        return Ok(PoolRunningTurnObligation::Skip(
            PoolRunningTurnFollowUpSkip::HookInjects,
        ));
    }
    let Some(content) = running_turn_document_text(texts, file, read_revision, read_text)? else {
        return Ok(PoolRunningTurnObligation::Skip(
            PoolRunningTurnFollowUpSkip::NothingToDispatch,
        ));
    };
    let refill = refill_for(&content)?;
    pool_running_turn_obligation(conn, project_root, file, harness, refill.as_ref())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PoolRunningTurnObligation {
    Skip(PoolRunningTurnFollowUpSkip),
    Capture(PoolRunningTurnRefill),
}

enum PasteOutcome {
    Delivered,
    TurnNotLive,
    /// Grok would cancel the blocked wait on Enter. The worker stays bound.
    BlockedWait,
    NotProven(String),
}

/// Why a capture-proven live turn must not receive Enter.
///
/// `None` means the paste may proceed. Only Grok's blocked-wait hint is a
/// hold: other harnesses queue or hook-inject, and a Grok turn that is merely
/// busy queues the follow-up.
fn running_turn_refill_enter_hold(harness_name: &str, capture: &str) -> Option<&'static str> {
    if steering_delivery_adapter(harness_name).harness != "grok" {
        return None;
    }
    agent_doc_harness::grok_enter_cancels_blocked_wait(capture)
        .then_some("blocked_wait_enter_cancels")
}

fn paste_into_live_turn(pane: &str, harness_name: &str, text: &str) -> PasteOutcome {
    let tmux = tmux_router::Tmux::default_server();
    let harness = HarnessConfig::from_agent_name(harness_name);
    let capture =
        match agent_doc_tmux_io::capture_pane_with_ansi_bounded(&tmux, pane, CAPTURE_TIMEOUT) {
            Ok(capture) => capture,
            Err(err) => {
                return PasteOutcome::NotProven(format!("the pane could not be read ({err:#})"));
            }
        };
    if !harness.has_busy_cue(&capture) {
        return PasteOutcome::TurnNotLive;
    }
    if running_turn_refill_enter_hold(harness_name, &capture).is_some() {
        return PasteOutcome::BlockedWait;
    }
    let cursor_y = agent_doc_tmux_io::pane_cursor_y(&tmux, pane);
    match agent_doc_harness::steering_delivery::running_turn_follow_up_composer_at_cursor(
        harness_name,
        &capture,
        cursor_y,
    ) {
        agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Empty => {}
        // A blind paste would clobber the draft. An explicit route send stashes
        // that draft and restores it (`running_turn_steering_claim`); this refill does not.
        agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Draft { preview } => {
            return PasteOutcome::NotProven(format!(
                "the composer holds an unsent draft (redacted draft preview: {preview:?})"
            ));
        }
        agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Blocked { reason } => {
            return PasteOutcome::NotProven(reason);
        }
        agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Unreadable => {
            return PasteOutcome::NotProven("the composer could not be read".to_string());
        }
    }
    if let Err(err) =
        agent_doc_tmux_io::paste_bracketed_text_and_submit(&tmux, pane, text, SUBMIT_SETTLE)
    {
        return PasteOutcome::NotProven(format!("tmux did not accept the follow-up ({err:#})"));
    }
    match prove_follow_up_left_the_composer(&tmux, pane, harness_name) {
        Ok(()) => PasteOutcome::Delivered,
        Err(reason) => PasteOutcome::NotProven(reason),
    }
}

fn prove_follow_up_left_the_composer(
    tmux: &tmux_router::Tmux,
    pane: &str,
    harness_name: &str,
) -> Result<(), String> {
    let mut last = String::from("the submitted refill could not be proven in the busy composer");
    for attempt in 0..2 {
        for _ in 0..SUBMIT_POLLS {
            std::thread::sleep(SUBMIT_SETTLE);
            let capture =
                agent_doc_tmux_io::capture_pane_with_ansi_bounded(tmux, pane, CAPTURE_TIMEOUT)
                    .map_err(|err| format!("the pane could not be read ({err:#})"))?;
            match agent_doc_harness::steering_delivery::running_turn_follow_up_composer_at_cursor(
                harness_name,
                &capture,
                agent_doc_tmux_io::pane_cursor_y(tmux, pane),
            ) {
                agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Empty => {
                    return Ok(());
                }
                agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Draft {
                    ..
                } => {
                    last = "the composer still holds the refill draft".to_string();
                }
                agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Blocked {
                    reason,
                } => return Err(reason),
                agent_doc_harness::steering_delivery::RunningTurnFollowUpComposer::Unreadable => {
                    last = "the composer could not be read after the paste".to_string();
                }
            }
        }
        if attempt == 0 && last.contains("draft") {
            agent_doc_tmux_io::send_key(tmux, pane, "Enter")
                .map_err(|err| format!("tmux did not accept a follow-up submit retry ({err:#})"))?;
        }
    }
    Err(last)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefillHold {
    TurnNotLive,
    BlockedWaitEnterCancels,
}

struct ForcedQueuedSteering {
    fingerprint: String,
    sent_at: Instant,
}

/// Same queue line inside the retry window is not pressed again. A changed
/// line, or a window that has elapsed, is not cooling down.
pub(super) fn queued_steering_force_cooling_down(
    previous: Option<(&str, Instant)>,
    fingerprint: &str,
    now: Instant,
) -> bool {
    let Some((previous_fingerprint, sent_at)) = previous else {
        return false;
    };
    previous_fingerprint == fingerprint
        && now.saturating_duration_since(sent_at) < QUEUED_STEERING_FORCE_RETRY
}

fn actor_state_can_force_queued_steering(state: ActorState) -> bool {
    matches!(
        state,
        ActorState::Busy | ActorState::WaitingInput | ActorState::Blocked
    )
}

#[derive(Default)]
pub(super) struct PoolRunningTurnTick {
    last_run: Option<Instant>,
    held: HashMap<PathBuf, RefillHold>,
    /// `#poolturnrevisiongate`: hookless documents' text by revision.
    texts: HashMap<PathBuf, MemoizedRunningTurnText>,
    /// `#waitforcesteer`: last forced queue line for this document.
    forced: HashMap<PathBuf, ForcedQueuedSteering>,
}

impl PoolRunningTurnTick {
    fn hold(&mut self, file: &Path, hold: RefillHold, reason: &str, next_heads: usize) {
        if self.held.insert(file.to_path_buf(), hold) == Some(hold) {
            return;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "subagent_pool_running_turn_refill_held file={} reason={reason} next_heads={next_heads} (#subagentworkpool)",
                file.display(),
            ),
        );
    }

    pub(super) fn run_if_due(&mut self, runtime: &Arc<ControllerRuntime>, now: Instant) {
        if self.last_run.is_some_and(|last| {
            now.saturating_duration_since(last) < POOL_RUNNING_TURN_TICK_INTERVAL
        }) {
            return;
        }
        self.last_run = Some(now);
        if runtime.successor_promoted() {
            return;
        }
        if let Err(err) = self.sweep(runtime) {
            eprintln!("[controller] subagent pool running-turn refill tick failed: {err:#}");
        }
    }

    fn sweep(&mut self, runtime: &Arc<ControllerRuntime>) -> Result<()> {
        let project_root = runtime.bootstrap_snapshot()?.project_root;
        let conn = open_state_db(&project_root)?;
        let store = load_actor_store_from_db(&conn)?;
        let registry = agent_doc_session_registry_io::load_in(&project_root)?;
        let effects = runtime_effects()?;
        let mut visited = std::collections::HashSet::new();
        for record in store.values() {
            if record.pane_id.is_empty()
                || record.state == agent_doc_controller::actor::ActorState::Closed
            {
                continue;
            }
            let Some(file) = registry
                .get(&record.document_id)
                .map(|entry| PathBuf::from(&entry.file))
                .filter(|file| !file.as_os_str().is_empty())
            else {
                continue;
            };
            // A quiet gap longer than the compact-token ceiling must not mint
            // a second queue row for the cycle that is still running.
            let now_ms = controller_model_pressure_now_secs().saturating_mul(1000);
            if let Err(err) = refresh_outstanding_live_turn_follow_up(&file, now_ms) {
                agent_doc_ops_log_io::log_op(
                    &file,
                    &format!(
                        "live_turn_follow_up_refresh_failed file={} error={err:#} (#steercoalesce)",
                        file.display(),
                    ),
                );
            }
            visited.insert(file.clone());
            if self.maybe_force_queued_steering(
                &file,
                &record.harness,
                &record.pane_id,
                record.state,
                Instant::now(),
            ) {
                continue;
            }
            let step = running_turn_document_obligation(
                &mut self.texts,
                &conn,
                &project_root,
                &file,
                &record.harness,
                agent_doc_crdt_relay_io::current_revision_for_file,
                pool_heartbeat_document_text,
                |content| {
                    effects.subagent_pool_running_turn_refill(&file, content, &record.harness)
                },
            );
            let obligation = match step {
                Ok(obligation) => obligation,
                Err(err) => {
                    agent_doc_ops_log_io::log_op(
                        &file,
                        &format!(
                            "subagent_pool_running_turn_refill_failed file={} error={err:#} (#subagentworkpool)",
                            file.display(),
                        ),
                    );
                    continue;
                }
            };
            let PoolRunningTurnObligation::Capture(refill) = obligation else {
                if let PoolRunningTurnObligation::Skip(skip) = obligation {
                    if skip == PoolRunningTurnFollowUpSkip::CompactionInProgress {
                        agent_doc_ops_log_io::log_op(
                            &file,
                            &format!(
                                "subagent_pool_running_turn_refill_held file={} reason=compaction_in_progress (#offeredheadnudge)",
                                file.display(),
                            ),
                        );
                    }
                    self.held.remove(&file);
                }
                continue;
            };
            let cycle = match current_steering_cycle_id(&file) {
                Ok(cycle) => cycle.filter(|cycle| !cycle.trim().is_empty()),
                Err(err) => {
                    agent_doc_ops_log_io::log_op(
                        &file,
                        &format!(
                            "subagent_pool_running_turn_refill_not_delivered file={} reason=cycle_unreadable error={err:#} (#steercoalesce)",
                            file.display(),
                        ),
                    );
                    continue;
                }
            };
            // No steering cycle: paste the refill itself, as before this
            // follow-up existed. With a cycle, the first Enter is the compact
            // reference and every later snapshot updates that payload.
            let queued_notice = if let Some(cycle) = cycle.as_deref() {
                match stage_live_turn_follow_up(
                    &file,
                    cycle,
                    LiveTurnFollowUpSlot::Pool,
                    &refill.text,
                    now_ms,
                ) {
                    Ok(staged) if staged.needs_queue_paste => Some(staged.notice),
                    Ok(_) => {
                        self.held.remove(&file);
                        // The outstanding token was already pasted. Capture
                        // reached here for a new fingerprint, or for the same
                        // fingerprint after 90 seconds of no claim progress
                        // (`#offeredheadnudge`). Reopen that token. Recording
                        // the fingerprint here would start those 90 seconds
                        // over without a paste, which is how a deliberation
                        // loop stayed silent (`#steercoalesce`).
                        match reopen_pasted_live_turn_follow_up(&file, cycle, now_ms) {
                            Ok(reopened) => Some(reopened.notice),
                            Err(err) => {
                                agent_doc_ops_log_io::log_op(
                                    &file,
                                    &format!(
                                        "subagent_pool_running_turn_refill_not_delivered file={} reason=reopen_failed error={err:#} (#steercoalesce)",
                                        file.display(),
                                    ),
                                );
                                continue;
                            }
                        }
                    }
                    Err(err) => {
                        agent_doc_ops_log_io::log_op(
                            &file,
                            &format!(
                                "subagent_pool_running_turn_refill_not_delivered file={} reason=stage_failed error={err:#} (#steercoalesce)",
                                file.display(),
                            ),
                        );
                        continue;
                    }
                }
            } else {
                Some(refill.text.clone())
            };
            let Some(text) = queued_notice else {
                continue;
            };
            match paste_into_live_turn(&record.pane_id, &record.harness, &text) {
                PasteOutcome::Delivered => {
                    self.held.remove(&file);
                    if let Some(cycle) = cycle.as_deref()
                        && let Err(err) = mark_live_turn_follow_up_queued(&file, cycle)
                    {
                        agent_doc_ops_log_io::log_op(
                            &file,
                            &format!(
                                "live_turn_follow_up_mark_failed file={} cycle={cycle} error={err:#} (#steercoalesce)",
                                file.display(),
                            ),
                        );
                    }
                    let recorded =
                        record_receipt(&file, &project_root, &refill.fingerprint, &refill.heads);
                    let fingerprint = refill.fingerprint.get(..12).unwrap_or(&refill.fingerprint);
                    let outcome = match recorded {
                        Ok(()) => format!(
                            "subagent_pool_running_turn_refill_delivered file={} pane={} fingerprint={fingerprint} next_heads={} unstarted={} (#subagentworkpool)",
                            file.display(),
                            record.pane_id,
                            refill.next_heads,
                            refill.unstarted,
                        ),
                        Err(err) => format!(
                            "subagent_pool_running_turn_refill_receipt_failed file={} fingerprint={fingerprint} error={err:#} (#subagentworkpool)",
                            file.display(),
                        ),
                    };
                    agent_doc_ops_log_io::log_op(&file, &outcome);
                }
                PasteOutcome::TurnNotLive => {
                    self.hold(
                        &file,
                        RefillHold::TurnNotLive,
                        "turn_not_live",
                        refill.next_heads,
                    );
                }
                PasteOutcome::BlockedWait => {
                    self.hold(
                        &file,
                        RefillHold::BlockedWaitEnterCancels,
                        "blocked_wait_enter_cancels",
                        refill.next_heads,
                    );
                }
                PasteOutcome::NotProven(reason) => {
                    agent_doc_ops_log_io::log_op(
                        &file,
                        &format!(
                            "subagent_pool_running_turn_refill_not_delivered file={} pane={} reason={} (#subagentworkpool)",
                            file.display(),
                            record.pane_id,
                            reason.replace('\n', " "),
                        ),
                    );
                }
            }
        }
        self.texts.retain(|file, _| visited.contains(file));
        self.forced.retain(|file, _| visited.contains(file));
        Ok(())
    }

    /// One Enter when this pane is waiting on steering it already queued.
    /// `true` means that Enter was sent, so this tick must not also paste a refill.
    fn maybe_force_queued_steering(
        &mut self,
        file: &Path,
        harness: &str,
        pane: &str,
        state: ActorState,
        now: Instant,
    ) -> bool {
        if !actor_state_can_force_queued_steering(state) {
            self.forced.remove(file);
            return false;
        }
        let tmux = tmux_router::Tmux::default_server();
        let capture = match agent_doc_tmux_io::capture_pane_with_ansi_bounded(
            &tmux,
            pane,
            CAPTURE_TIMEOUT,
        ) {
            Ok(capture) => capture,
            Err(err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queued_steering_force_failed file={} pane={pane} error=the pane could not be read ({err:#}) (#waitforcesteer)",
                        file.display(),
                    ),
                );
                return false;
            }
        };
        let Some(force) = queued_steering_force(harness, &capture) else {
            self.forced.remove(file);
            return false;
        };
        let fingerprint = format!("{}|{}|{}", force.waiting, force.queued, force.queue_line);
        if queued_steering_force_cooling_down(
            self.forced
                .get(file)
                .map(|previous| (previous.fingerprint.as_str(), previous.sent_at)),
            &fingerprint,
            now,
        ) {
            return false;
        }
        if let Err(err) = agent_doc_tmux_io::send_key(&tmux, pane, force.key) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queued_steering_force_failed file={} pane={pane} waiting={} queued={} error={err:#} (#waitforcesteer)",
                    file.display(),
                    force.waiting,
                    force.queued,
                ),
            );
            return false;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queued_steering_forced file={} pane={pane} waiting={} queued={} key={} (#waitforcesteer)",
                file.display(),
                force.waiting,
                force.queued,
                force.key,
            ),
        );
        self.forced.insert(
            file.to_path_buf(),
            ForcedQueuedSteering {
                fingerprint,
                sent_at: now,
            },
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refill(next_heads: usize) -> PoolRunningTurnRefill {
        PoolRunningTurnRefill {
            fingerprint: format!("heads-{next_heads}"),
            text: format!("claim the {next_heads} new heads"),
            next_heads,
            unstarted: 0,
            heads: vec![format!("n:head-{next_heads}")],
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        file: PathBuf,
        conn: state_store::Connection,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        std::fs::write(&file, "---\nsession: sid\n---\n\n# Plan\n").unwrap();
        let conn = open_state_db(&root).unwrap();
        Fixture {
            _dir: dir,
            root,
            file,
            conn,
        }
    }

    /// Restoring a stashed Grok pane must not press Enter while the turn is
    /// blocked on its worker. The hint is the status line Grok prints for that
    /// wait; a still-running count without it still queues.
    #[test]
    fn a_blocked_wait_holds_the_grok_refill_and_a_busy_turn_does_not() {
        let busy = "╭──╮\n│ ❯ │\n╰──╯\nCtrl+c:cancel │ Ctrl+x:shortcuts\n";
        assert_eq!(
            running_turn_refill_enter_hold("grok", busy),
            None,
            "a generating turn queues the refill"
        );
        assert_eq!(
            running_turn_refill_enter_hold("grok", &format!("◎  1 subagent still running\n{busy}"),),
            None
        );
        assert_eq!(
            running_turn_refill_enter_hold(
                "grok",
                &format!("◎  1 subagent still running · send a message to interrupt\n{busy}"),
            ),
            Some("blocked_wait_enter_cancels")
        );
        assert_eq!(
            running_turn_refill_enter_hold(
                "claude",
                "◎  waiting · send a message to interrupt\nesc to interrupt\n",
            ),
            None,
            "claude injects through its hook and never takes this paste"
        );
    }

    #[test]
    fn the_same_queued_steering_line_is_not_forced_again_inside_the_retry_window() {
        let now = Instant::now();
        let line = "agent_doc_queue_action|enter_to_send_now|queued, enter to send now";
        assert!(!queued_steering_force_cooling_down(None, line, now));
        assert!(queued_steering_force_cooling_down(
            Some((line, now)),
            line,
            now + Duration::from_secs(44),
        ));
        assert!(!queued_steering_force_cooling_down(
            Some((line, now)),
            line,
            now + QUEUED_STEERING_FORCE_RETRY,
        ));
        assert!(!queued_steering_force_cooling_down(
            Some((line, now)),
            "agent_doc_queue_action|queued_count|1 queued",
            now,
        ));
    }

    /// The stuck pool: Grok, two new heads, nothing delivered yet. The tick
    /// must still owe a capture of the live turn.
    #[test]
    fn two_new_heads_on_a_hookless_harness_owe_a_live_turn_paste() {
        let fixture = fixture();
        let owed = refill(2);
        let obligation = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "grok",
            Some(&owed),
        )
        .unwrap();
        assert_eq!(obligation, PoolRunningTurnObligation::Capture(owed));
    }

    #[test]
    fn a_delivered_fingerprint_does_not_paste_again_inside_ninety_seconds() {
        let fixture = fixture();
        let owed = refill(2);
        let now = controller_model_pressure_now_secs();
        record_receipt_at(
            &fixture.file,
            &fixture.root,
            &owed.fingerprint,
            &owed.heads,
            now,
        )
        .unwrap();
        let obligation = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "grok",
            Some(&owed),
        )
        .unwrap();
        assert_eq!(
            obligation,
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered)
        );
    }

    /// `#offeredheadnudge`: the same unclaimed heads are pasted again after 90
    /// seconds, including on OpenCode and Cursor, and not while claim is running.
    #[test]
    fn an_unclaimed_offer_is_pasted_again_after_ninety_seconds_unless_claim_is_running() {
        let fixture = fixture();
        let owed = refill(2);
        let now = controller_model_pressure_now_secs();
        let nudge = agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS;
        record_receipt_at(
            &fixture.file,
            &fixture.root,
            &owed.fingerprint,
            &owed.heads,
            now.saturating_sub(nudge),
        )
        .unwrap();
        for harness in ["grok", "opencode", "cursor"] {
            let obligation = pool_running_turn_obligation(
                &fixture.conn,
                &fixture.root,
                &fixture.file,
                harness,
                Some(&owed),
            )
            .unwrap();
            assert_eq!(
                obligation,
                PoolRunningTurnObligation::Capture(owed.clone()),
                "{harness}"
            );
        }
        let _guard = crate::dispatch_step::enter_dispatch_step(
            &fixture.file,
            crate::dispatch_step::DispatchStep::Claim,
        );
        let held = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "grok",
            Some(&owed),
        )
        .unwrap();
        assert_eq!(
            held,
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "a live claim is not interrupted"
        );
    }

    /// A document edit can change the aggregate fingerprint while the same
    /// head is still unclaimed and has no worker. The edit does not paste
    /// again inside that head's 90 seconds, and it does not move the clock.
    /// Ninety seconds from the original paste still retries. A new head is
    /// still pasted immediately.
    #[test]
    fn a_document_edit_does_not_reset_the_same_unclaimed_heads_clock() {
        let fixture = fixture();
        let owed = refill(1);
        let now = controller_model_pressure_now_secs();
        let nudge = agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS;
        record_receipt_at(
            &fixture.file,
            &fixture.root,
            &owed.fingerprint,
            &owed.heads,
            now.saturating_sub(nudge - 1),
        )
        .unwrap();
        let mut edited = owed.clone();
        edited.fingerprint = "document-edit".to_string();
        let held = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "grok",
            Some(&edited),
        )
        .unwrap();
        assert_eq!(
            held,
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "the edit must not restart claim-and-dispatch"
        );
        record_receipt_at(
            &fixture.file,
            &fixture.root,
            &owed.fingerprint,
            &owed.heads,
            now.saturating_sub(nudge),
        )
        .unwrap();
        let due = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "grok",
            Some(&edited),
        )
        .unwrap();
        assert_eq!(
            due,
            PoolRunningTurnObligation::Capture(edited.clone()),
            "90 seconds without claim and worker start still retries"
        );
        let mut added = edited.clone();
        added.heads.push("n:new-head".to_string());
        added.next_heads = 2;
        let immediate = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "grok",
            Some(&added),
        )
        .unwrap();
        assert_eq!(
            immediate,
            PoolRunningTurnObligation::Capture(added),
            "a new head is still dispatched now"
        );
    }

    /// Compaction is not the 90-second stall. The paste waits, and when the
    /// transcript says the compact finished the clock starts there.
    #[test]
    fn compaction_pauses_the_paste_and_restarts_the_clock_on_every_hookless_harness() {
        let fixture = fixture();
        let owed = refill(2);
        let now = controller_model_pressure_now_secs();
        let nudge = agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS;
        record_receipt_at(
            &fixture.file,
            &fixture.root,
            &owed.fingerprint,
            &owed.heads,
            now.saturating_sub(nudge + 30),
        )
        .unwrap();
        crate::compaction_pause::note_started(&fixture.file, None, now.saturating_sub(20)).unwrap();
        for harness in ["grok", "opencode", "cursor"] {
            let held = pool_running_turn_obligation(
                &fixture.conn,
                &fixture.root,
                &fixture.file,
                harness,
                Some(&owed),
            )
            .unwrap();
            assert_eq!(
                held,
                PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::CompactionInProgress),
                "{harness} must not be nudged while compacting"
            );
        }
        crate::compaction_pause::note_finished(&fixture.file, now).unwrap();
        let restarted = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "cursor",
            Some(&owed),
        )
        .unwrap();
        assert_eq!(
            restarted,
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "the 90 seconds start when compaction finishes"
        );
    }

    #[test]
    fn claude_keeps_the_hook_and_does_not_owe_a_paste() {
        let fixture = fixture();
        let obligation = pool_running_turn_obligation(
            &fixture.conn,
            &fixture.root,
            &fixture.file,
            "claude",
            Some(&refill(2)),
        )
        .unwrap();
        assert_eq!(
            obligation,
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::HookInjects)
        );
    }

    fn revision(state_vector: &[u8]) -> agent_doc_crdt_relay_io::CurrentRevision {
        agent_doc_crdt_relay_io::CurrentRevision::Current {
            lineage: "lineage-a".to_string(),
            state_vector: state_vector.to_vec(),
            text_revision: 0,
            live_editors: 1,
            delivery_converged: true,
        }
    }

    /// Heads in a toy queue: one per `- ` line. Stands in for the binary's
    /// refill effect, which this crate reaches only through the effects port.
    fn refill_from_text(content: &str) -> Option<PoolRunningTurnRefill> {
        let heads = content
            .lines()
            .filter(|line| line.starts_with("- "))
            .count();
        (heads > 0).then(|| refill(heads))
    }

    /// `#poolturnrevisiongate`: an idle hookless document whose revision does
    /// not move is materialized once, not once per tick.
    #[test]
    fn repeated_ticks_over_an_unchanged_revision_materialize_the_text_once() {
        let fixture = fixture();
        let mut texts = HashMap::new();
        let reads = std::cell::Cell::new(0usize);
        let refills = std::cell::Cell::new(0usize);
        for _ in 0..20 {
            let obligation = running_turn_document_obligation(
                &mut texts,
                &fixture.conn,
                &fixture.root,
                &fixture.file,
                "grok",
                |_| Ok(revision(b"sv-1")),
                |_| {
                    reads.set(reads.get() + 1);
                    Ok(Some("# Plan\n\nno queue heads\n".to_string()))
                },
                |content| {
                    refills.set(refills.get() + 1);
                    Ok(refill_from_text(content))
                },
            )
            .unwrap();
            assert_eq!(
                obligation,
                PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::NothingToDispatch)
            );
        }
        assert_eq!(reads.get(), 1, "only the first tick materializes the text");
        assert_eq!(
            refills.get(),
            20,
            "the refill is still recomputed every tick, so claims and the clock stay live"
        );
    }

    /// A head added while a hookless turn runs moves the revision: the next
    /// tick re-reads the text and still owes the paste.
    #[test]
    fn a_changed_revision_re_reads_the_text_and_still_owes_the_refill() {
        let fixture = fixture();
        let mut texts = HashMap::new();
        let reads = std::cell::Cell::new(0usize);
        let mut tick = |state_vector: &'static [u8], text: &'static str| {
            running_turn_document_obligation(
                &mut texts,
                &fixture.conn,
                &fixture.root,
                &fixture.file,
                "grok",
                |_| Ok(revision(state_vector)),
                |_| {
                    reads.set(reads.get() + 1);
                    Ok(Some(text.to_string()))
                },
                |content| Ok(refill_from_text(content)),
            )
            .unwrap()
        };
        assert_eq!(
            tick(b"sv-1", "# Plan\n"),
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::NothingToDispatch)
        );
        assert_eq!(
            tick(b"sv-2", "# Plan\n- do [#alpha]\n- do [#beta]\n"),
            PoolRunningTurnObligation::Capture(refill(2))
        );
        assert_eq!(
            tick(b"sv-2", "stale text the memo must serve instead"),
            PoolRunningTurnObligation::Capture(refill(2)),
            "the unchanged revision serves the text it was read at"
        );
        assert_eq!(reads.get(), 2);
    }

    /// Claims live in the ledger, not the document, so a claim change never
    /// moves the revision. The memo holds text only; the refill sees the claim.
    #[test]
    fn a_claim_change_at_the_same_revision_still_produces_the_refill() {
        let fixture = fixture();
        let mut texts = HashMap::new();
        let reads = std::cell::Cell::new(0usize);
        let mut tick = |unstarted: usize| {
            running_turn_document_obligation(
                &mut texts,
                &fixture.conn,
                &fixture.root,
                &fixture.file,
                "grok",
                |_| Ok(revision(b"sv-1")),
                |_| {
                    reads.set(reads.get() + 1);
                    Ok(Some("# Plan\n".to_string()))
                },
                |_| {
                    Ok((unstarted > 0).then(|| PoolRunningTurnRefill {
                        unstarted,
                        ..refill(0)
                    }))
                },
            )
            .unwrap()
        };
        assert_eq!(
            tick(0),
            PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::NothingToDispatch)
        );
        assert!(matches!(tick(1), PoolRunningTurnObligation::Capture(_)));
        assert_eq!(reads.get(), 1);
    }

    /// Only a `Current` revision is a memo key. Detached (disk authority), a
    /// missing replica, or a failed probe reads every tick and drops the entry.
    #[test]
    fn a_non_current_revision_is_never_a_memo_key() {
        let fixture = fixture();
        let mut texts = HashMap::new();
        let reads = std::cell::Cell::new(0usize);
        let read = |_: &Path| {
            reads.set(reads.get() + 1);
            Ok(Some("# Plan\n".to_string()))
        };
        running_turn_document_text(&mut texts, &fixture.file, |_| Ok(revision(b"sv-1")), read)
            .unwrap();
        assert!(texts.contains_key(&fixture.file));
        for probe in [
            Ok(agent_doc_crdt_relay_io::CurrentRevision::Detached),
            Ok(agent_doc_crdt_relay_io::CurrentRevision::EditorAttachedMissingReplica),
            Err(anyhow::anyhow!("relay unavailable")),
        ] {
            running_turn_document_text(&mut texts, &fixture.file, |_| probe, read).unwrap();
            assert!(!texts.contains_key(&fixture.file));
        }
        assert_eq!(reads.get(), 4);
        let unreadable = running_turn_document_text(
            &mut texts,
            &fixture.file,
            |_| Ok(revision(b"sv-1")),
            |_| Ok(None),
        )
        .unwrap();
        assert_eq!(
            unreadable, None,
            "an unreadable replica still skips the tick"
        );
        assert!(!texts.contains_key(&fixture.file));
    }

    /// A hook-injecting owner is skipped before any read, and the skip is exact:
    /// the decision returns no paste for any observation once the hook injects.
    #[test]
    fn a_hook_injecting_owner_is_skipped_without_reading_the_document() {
        let fixture = fixture();
        let mut texts = HashMap::new();
        for harness in ["claude", "codex", ""] {
            let obligation = running_turn_document_obligation(
                &mut texts,
                &fixture.conn,
                &fixture.root,
                &fixture.file,
                harness,
                |_| panic!("{harness:?}: no revision probe"),
                |_| panic!("{harness:?}: no text read"),
                |_| panic!("{harness:?}: no refill"),
            )
            .unwrap();
            assert_eq!(
                obligation,
                PoolRunningTurnObligation::Skip(PoolRunningTurnFollowUpSkip::HookInjects)
            );
        }
        for harness in ["grok", "opencode", "cursor"] {
            assert!(!hook_injects(harness), "{harness} must still be read");
        }
        for bits in 0u8..64 {
            let bit = |n: u8| bits & (1 << n) != 0;
            let decision =
                pool_running_turn_follow_up_decision(PoolRunningTurnFollowUpObservation {
                    next_heads: usize::from(bit(0)),
                    unstarted: usize::from(bit(1)),
                    delivered: bit(2),
                    queue_paused: bit(3),
                    hook_injects: true,
                    turn_live: bit(4),
                    enter_would_cancel: bit(5),
                    secs_since_last_nudge: None,
                    claim_brief_or_start_in_progress: false,
                    compaction_in_progress: false,
                    unseen_head: false,
                });
            assert_ne!(decision, PoolRunningTurnFollowUpDecision::FollowUp);
        }
    }
}
