//! Mid-turn operator steering delivery (`#midturn-steering`).
//!
//! The deterministic core lives in
//! [`agent_doc_document_realtime::midturn_steering`]; this module owns the
//! durable watermark, the cheap observation gate, and the harness hook
//! envelope.
//!
//! **Why a stateless compare and not a Lazily actor edge.** The delivery
//! surface is a harness `PostToolUse` event: a one-shot process spawned after
//! every tool call, with no long-lived scope of its own. That makes it the
//! narrow actorless trigger `#lazily-reactive-first` allows, but not a second
//! document authority: an attached editor's current text still comes from the
//! controller-owned CRDT projection. Detached documents retain the cheap file-
//! stat gate; attached documents resolve the live projection on every event so
//! an unsaved operator edit invalidates the comparison even while disk metadata
//! is unchanged. The hook compares that observation against durable,
//! cycle-scoped state (the watermark preflight seeds in `state.db`) and writes
//! the advanced watermark back. The cycle itself is consulted only on the rare
//! path where something is ready to surface, which is also where a closed or
//! superseded cycle silences the watermark for good.
//!
//! Storage: `state.db` `project_runtime_state`, one base record per document
//! (seeded by preflight) plus one progress record per consumer (`hook`, `cli`,
//! `follow`), so a polling CLI never steals steering from the in-turn hook.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::Serialize;

use agent_doc_document_realtime::midturn_steering::{
    self as core, DEFAULT_STEERING_DEBOUNCE_MS, ObserveContext, SteeringItem, SteeringWatermark,
};

/// The in-turn harness hook consumer.
pub const CONSUMER_HOOK: &str = "hook";
/// `agent-doc steering <FILE>` polling consumer.
pub const CONSUMER_CLI: &str = "cli";
/// `agent-doc steering --follow <FILE>` stream consumer.
pub const CONSUMER_FOLLOW: &str = "follow";
/// stderr of a queue trigger (`report-complete`, `release`, `freeze`).
pub const CONSUMER_COMMAND: &str = "command";

/// Stable prefix so agents and tests can distinguish the reminder from
/// operator-authored mid-turn steering.
pub const STATUS_SYNC_CHECKPOINT_MARKER: &str = "[agent-doc] status-sync checkpoint";

/// Stable prefix for a ready `☑️` closeout during an open owner turn
/// (`#reportedmidturn`). Stop remains the backstop; this is the in-turn cue.
pub const REPORTED_CLOSEOUT_MIDTURN_MARKER: &str =
    "[agent-doc] reported queue rows are ready to close now (#reportedmidturn)";

/// A compact steering reference is intentionally short-lived. The active
/// cycle check normally expires it first; this wall-clock ceiling also bounds
/// abandoned records when a composer paste never reaches the agent.
pub use agent_doc_controller_io::live_turn_follow_up::STEERING_SURROGATE_TTL_MS;

const STEERING_SURROGATE_KEY_PREFIX: &str = "steering-surrogate:";

/// Stable prefix for steering delivered from a compact token whose session
/// cycle was superseded before it was consumed (`#steeringstale`). The text is
/// still operator intent, so it is delivered once with this framing instead
/// of being rejected and lost.
pub const STALE_CYCLE_STEERING_MARKER: &str =
    "[agent-doc] steering from a superseded session cycle (#steeringstale)";

#[cfg(test)]
struct ClaimCancellationLockOrderHook {
    file: PathBuf,
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static CLAIM_CANCELLATION_LOCK_ORDER_HOOK: std::sync::OnceLock<
    std::sync::Mutex<Option<ClaimCancellationLockOrderHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn pause_claim_cancellation_after_completion_lock(file: &Path) {
    let hook_slot = CLAIM_CANCELLATION_LOCK_ORDER_HOOK.get_or_init(Default::default);
    let mut slot = hook_slot.lock().unwrap();
    let Some(hook) = slot.take() else {
        return;
    };
    if hook.file != file {
        *slot = Some(hook);
        return;
    }
    drop(slot);
    hook.reached.send(()).unwrap();
    hook.release.recv().unwrap();
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
struct SteeringSurrogate {
    document: String,
    cycle_id: String,
    payload: String,
    expires_at_ms: u64,
}

/// What one observation produced for a consumer.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SteeringReport {
    pub document: String,
    pub cycle_id: String,
    pub items: Vec<SteeringItem>,
    pub pending: usize,
    /// Observed at/after the turn boundary (the cycle no longer accepts
    /// mid-turn steering): items are framed for the next cycle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after_close: bool,
    /// When a held item's settle decision can next change (ms from now).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck_after_ms: Option<u64>,
    /// Session harness the action text is rendered for (frontmatter `agent:`).
    /// Empty or `unknown` falls back to `detect_harness`. Not part of the JSON
    /// item contract.
    #[serde(skip)]
    pub harness: String,
    /// Struck rows deleted with no owning attempt, delivered after the pool
    /// (`#struckdeletelowpri`). Not a steering token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_priority_notice: Option<String>,
}

impl SteeringReport {
    /// Agent-facing context, `None` when nothing is ready.
    pub fn render(&self) -> Option<String> {
        let loaded = steering_document_content(&self.document);
        let content = loaded.as_deref();
        if self.after_close {
            core::render_closeout_steering_context_for_harness_in(
                content,
                &self.document,
                &self.items,
                self.pending,
                &self.harness,
            )
        } else {
            core::render_steering_context_for_harness_in(
                content,
                &self.document,
                &self.items,
                self.pending,
                &self.harness,
            )
        }
    }
}

/// Document text for a closeout strike (`#freetextackid`). A relative test
/// path is not read: production reports store the absolute session file.
fn steering_document_content(document: &str) -> Option<String> {
    let path = Path::new(document);
    path.is_absolute()
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

fn steering_surrogate_key(token: &str) -> String {
    format!("{STEERING_SURROGATE_KEY_PREFIX}{token}")
}

fn canonical_document(file: &Path) -> Result<String> {
    Ok(file
        .canonicalize()
        .with_context(|| format!("canonicalize steering document {}", file.display()))?
        .display()
        .to_string())
}

fn issue_steering_surrogate_at(
    file: &Path,
    cycle_id: &str,
    payload: &str,
    issued_at_ms: u64,
) -> Result<String> {
    // The hook reads this notice. It does not mark the reference queued:
    // only a proven composer paste does, so a hookless harness still gets
    // one Enter for the same token.
    agent_doc_controller_io::live_turn_follow_up::stage_live_turn_follow_up(
        file,
        cycle_id,
        agent_doc_controller::live_turn_follow_up::LiveTurnFollowUpSlot::Steering,
        payload,
        issued_at_ms,
    )
    .map(|staged| staged.notice)
}

fn take_steering_surrogate_at(file: &Path, token: &str, observed_at_ms: u64) -> Result<String> {
    anyhow::ensure!(
        !token.is_empty()
            && token.len() <= 64
            && token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-'),
        "invalid steering token"
    );
    let root = project_root(file).context("steering document is outside a project")?;
    let document = canonical_document(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let key = steering_surrogate_key(token);
    let raw = agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?
        .context("steering token is unknown, expired, or already consumed")?;
    let record: SteeringSurrogate = serde_json::from_str(&raw).context("invalid steering token")?;
    if record.expires_at_ms <= observed_at_ms {
        agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        anyhow::bail!("steering token expired");
    }
    anyhow::ensure!(
        record.document == document,
        "steering token belongs to a different document"
    );
    let current_cycle =
        load_watermark(&conn, &state_key("base", file))?.map(|watermark| watermark.cycle_id);
    anyhow::ensure!(
        agent_doc_sqlite::state_store::clear_project_runtime_state_if_payload_in_db(
            &conn, &key, &raw,
        )?,
        "steering token was already consumed"
    );
    if current_cycle.as_deref() == Some(record.cycle_id.as_str()) {
        return Ok(record.payload);
    }
    // `#steeringstale`: the hook advanced its watermark when it issued this
    // token, so the payload is the only remaining copy of that operator
    // steering. Rejecting it would drop it for good; deliver it once, framed
    // so the agent re-checks it against the current document.
    let current = current_cycle.as_deref().unwrap_or("none");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "steering_token_superseded_cycle_delivered file={} token={token} token_cycle={} current_cycle={current} bytes={} (#steeringstale)",
            file.display(),
            record.cycle_id,
            record.payload.len(),
        ),
    );
    Ok(format!(
        "{STALE_CYCLE_STEERING_MARKER}: token `{token}` was issued for session cycle `{}`, \
         and the current cycle is `{current}`. The operator steering it carried is delivered \
         below instead of being dropped. Re-check each item against the current document \
         before acting on it: work a later cycle already handled needs no second pass.\n\n{}",
        record.cycle_id, record.payload,
    ))
}

/// Resolve and consume a compact steering reference. Tokens are one-shot,
/// document-bound, and wall-clock bounded. A token bound to a superseded
/// session cycle is still delivered once, framed as such (`#steeringstale`).
pub fn take_steering_surrogate(file: &Path, token: &str) -> Result<String> {
    take_steering_surrogate_at(file, token, now_ms())
}

fn state_key(kind: &str, file: &Path) -> String {
    agent_doc_queue_io::subagent_dispatch::midturn_steering_state_key(kind, file)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn project_root(file: &Path) -> Option<PathBuf> {
    agent_doc_fs::find_project_root(file)
}

/// Seed the cycle watermark from preflight's admitted document.
///
/// `current_item` is the queue prompt this cycle selected (if any) and
/// `session_presets` the preset names this cycle's prompt requested; both
/// scope later classification. Re-seeding the same cycle (re-entrant
/// preflight) replaces the base, and consumers re-initialize because their
/// recorded baseline hash no longer matches.
pub fn seed_for_cycle(
    file: &Path,
    cycle_id: &str,
    baseline: &str,
    current_item: Option<&str>,
    session_presets: Vec<String>,
) -> Result<()> {
    let Some(root) = project_root(file) else {
        return Ok(());
    };
    let _nested_claim_steer = agent_doc_queue_io::queue_claim::steer_guard_for(file, baseline);
    let mut watermark = SteeringWatermark::seed(cycle_id, baseline, current_item, session_presets);
    // `#queueeditselfsteer`: the admitted baseline already holds every agent
    // queue write recorded so far; only later ones are replayed.
    watermark.agent_queue_writes_through = agent_doc_snapshot_io::agent_queue_writes_head(file)
        .unwrap_or_else(|err| {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_agent_writes_head_unreadable file={} error={} (#queueeditselfsteer)",
                    file.display(),
                    format!("{err:#}").replace('\n', " | ")
                ),
            );
            0
        });
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    // Keep the previous cycle's seed queue for `queue_subagent_dispatch`: a
    // re-entrant preflight of the same cycle inherits it, a new cycle takes
    // the outgoing base's queue.
    let outgoing_base = load_watermark(&conn, &state_key("base", file))?;
    // `#claimedsteerwake`: what the agent channel last surfaced. The hook
    // consumer advances past the base as it surfaces; fall back to the base.
    // A committed-baseline fallback the hook kept for this same base
    // (`fallback_of`) is that progress too (`#steerpairurl`): reading the
    // base instead compared the new seed with the queue admitted hours
    // earlier, plus any row an earlier carry wrote into it.
    let prior_acknowledged = match (
        &outgoing_base,
        load_watermark(&conn, &state_key(CONSUMER_HOOK, file))?,
    ) {
        (Some(base), _) if base.cycle_id == cycle_id => None,
        (Some(base), Some(hook))
            if hook.cycle_id == base.cycle_id
                || hook.fallback_of.as_deref() == Some(base.identity().as_str()) =>
        {
            Some(hook.acknowledged_queue)
        }
        (Some(base), _) => Some(base.acknowledged_queue.clone()),
        (None, _) => None,
    };
    watermark.prior_cycle_queue = match outgoing_base {
        Some(existing) if existing.cycle_id == cycle_id => existing.prior_cycle_queue,
        Some(existing) => Some(existing.acknowledged_queue),
        None => None,
    };
    if let Some(prior) = prior_acknowledged {
        let owners = agent_doc_queue_io::queue_claim::claim_owners_for_content(file, baseline);
        if !owners.is_empty() {
            let carried = core::carry_unsurfaced_claimed_edits(&mut watermark, &prior, |text| {
                owners.contains_key(&agent_doc_queue::queue_claim::claim_identity(text))
            });
            if carried > 0 {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "midturn_steering_seed_carried_claimed_edits file={} cycle={cycle_id} count={carried} (#claimedsteerwake)",
                        file.display()
                    ),
                );
            }
        }
    }
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &state_key("base", file),
        &serde_json::to_string(&watermark)?,
        now_ms(),
    )?;
    // The new baseline already holds every row earlier cycles materialized,
    // so their inherited binary-owned ids no longer apply to this watermark.
    agent_doc_cycle_state_io::clear_inherited_queue_owned_ids(file, cycle_id)
}

/// Admit a realtime cycle (`agent-doc admit`, MCP `agent_doc_admit`,
/// `agent-doc run`) and seed its mid-turn steering watermark from the same
/// admitted text preflight would have seeded it from.
///
/// Admission opens a new cycle without running preflight. Before this, the
/// steering base kept the last *preflighted* cycle's id and baseline, so a
/// realtime-admitted turn (Grok's admit path) compared operator edits with a
/// baseline hours old, the route-sync baseline carried a stale cycle id, and
/// every boundary-policy consumer treated the live turn as closed and framed
/// its steering as next-cycle work. A seed failure is reported, never fatal:
/// the admitted cycle stands and the next preflight re-seeds.
pub fn admit_with_steering_seed(
    file: &Path,
    mut resolve_current: impl FnMut(&Path) -> Result<String>,
) -> Result<agent_doc_cycle_state_io::AdmitOutput> {
    let mut admitted_text = None;
    let output = agent_doc_cycle_state_io::admit_with_current_resolver(
        file,
        |file| {
            let content = resolve_current(file)?;
            admitted_text = Some(content.clone());
            Ok(content)
        },
        agent_doc_snapshot_io::load_document_baseline,
        agent_doc_ops_log_io::log_op,
    )?;
    if let Some(baseline) = admitted_text.as_deref() {
        if let Err(err) = seed_for_cycle(file, &output.cycle_id, baseline, None, Vec::new()) {
            eprintln!(
                "[admit] warning: could not seed mid-turn steering for {} cycle {}: {err:#}",
                file.display(),
                output.cycle_id
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_admit_seed_failed file={} cycle={} error={} (#routesyncsteer)",
                    file.display(),
                    output.cycle_id,
                    first_error_line(&format!("{err:#}"))
                ),
            );
        }
        // Seed first, from the admitted text. The recap projection is
        // informational and must not move that steering baseline.
        if let Err(err) = publish_in_progress_recap_status(
            file,
            baseline,
            agent_doc_element::recap::IN_PROGRESS_TURN_STATUS,
        ) {
            eprintln!(
                "[admit] warning: could not show in-progress recap status for {}: {err:#}",
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "in_progress_recap_status_skipped file={} cycle={} error={} (#recappair)",
                    file.display(),
                    output.cycle_id,
                    first_error_line(&format!("{err:#}"))
                ),
            );
        }
    }
    Ok(output)
}

/// Show `status` beside the previous recap until this turn's recap replaces it.
///
/// A document with no settled recap is left unchanged. The write goes through
/// the same convergence path as other derived projections.
pub fn publish_in_progress_recap_status(file: &Path, current: &str, status: &str) -> Result<()> {
    let projected = agent_doc_element::recap::project_in_progress_turn_status(current, status)?;
    if projected == current {
        return Ok(());
    }
    agent_doc_document_realtime_io::converge_derived_projection(
        file,
        current,
        &projected,
        "in_progress_recap_status",
    )
}

/// How long after an explicit send a document save still counts as part of
/// it: the editor may flush its buffer to disk just after the action fires.
pub const EXPLICIT_SEND_SAVE_GRACE_MS: u64 = 5_000;

/// Send-time document and the editor-op ledger already attested then.
///
/// The route process records the send and later refreshes it. The ledger is
/// copied here, not into `state.db`, so a keystroke that arrives after the
/// click is a new frontier and cannot authorize the enqueue. The text stays
/// in process for the same reason: the proof is a replay, not a stored copy
/// of the document.
#[derive(Clone)]
struct ExplicitSendAuthoritySnapshot {
    content_hash: String,
    content: String,
    editor_ops: Vec<agent_doc_merge::crdt::EditorOp>,
}

fn explicit_send_authority_cache() -> &'static Mutex<HashMap<String, ExplicitSendAuthoritySnapshot>>
{
    static CACHE: OnceLock<Mutex<HashMap<String, ExplicitSendAuthoritySnapshot>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_explicit_send_authority_cache<T>(
    body: impl FnOnce(&mut HashMap<String, ExplicitSendAuthoritySnapshot>) -> T,
) -> T {
    let mut guard = explicit_send_authority_cache()
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    body(&mut guard)
}

/// The operator's explicit send (`#claimedsteerwake`): `Run Agent Doc` /
/// `agent-doc route` fired at `sent_at_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ExplicitSend {
    pub sent_at_ms: u64,
    /// Authoritative document bytes at send time. Attached-editor sends must
    /// match this hash: disk mtime cannot distinguish a later unsaved edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

impl ExplicitSend {
    /// Whether the current authoritative document is covered by this send.
    ///
    /// New records carry a content identity and therefore remain correct when
    /// an editor is ahead of disk. Detached documents retain the native-save
    /// grace because disk mtime identifies their current replica; attached
    /// documents require an exact content match.
    pub fn covers(
        &self,
        document_changed_ms: Option<u64>,
        content_hash: &str,
        editor_attached: bool,
    ) -> bool {
        if self.content_hash.as_deref() == Some(content_hash) {
            return true;
        }
        if editor_attached {
            return false;
        }
        document_changed_ms.is_none_or(|changed| {
            changed <= self.sent_at_ms.saturating_add(EXPLICIT_SEND_SAVE_GRACE_MS)
        })
    }
}

fn explicit_send_key(file: &Path) -> String {
    state_key("explicit_send", file)
}

/// Record an explicit operator send for `file` (`#claimedsteerwake`). Every
/// steering consumer (the PostToolUse hook, the turn-boundary report, the idle
/// wake) then flushes the pending steering at once, bypassing the typing gate,
/// and marks it `sent=explicit`.
pub fn record_explicit_send(file: &Path) -> Result<()> {
    let Some(root) = project_root(file) else {
        return Ok(());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let content_hash = match crate::resolve_current_document_content(file, "steering_explicit_send")
    {
        Ok(content) => {
            let content_hash = core::content_hash(&content);
            let editor_ops = agent_doc_op_capture_io::load_op_capture(file)
                .ok()
                .flatten()
                .map(|capture| capture.ops)
                .unwrap_or_default();
            remember_explicit_send_authority(file, content_hash.clone(), content, editor_ops);
            Some(content_hash)
        }
        Err(error) => {
            forget_explicit_send_authority(file);
            eprintln!(
                "[steering] warning: could not capture authoritative content for explicit send {}: {error:#}",
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "steering_explicit_send_content_unavailable file={} error={}",
                    file.display(),
                    format!("{error:#}").replace('\n', "\\n")
                ),
            );
            None
        }
    };
    let send = ExplicitSend {
        sent_at_ms: now_ms(),
        content_hash,
    };
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &explicit_send_key(file),
        &serde_json::to_string(&send)?,
        send.sent_at_ms,
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "steering_explicit_send file={} sent_at_ms={} (#claimedsteerwake)",
            file.display(),
            send.sent_at_ms
        ),
    );
    Ok(())
}

/// Whether `previous` is the explicit-send authority named by `recorded`.
///
/// Exact text is that authority. Otherwise `previous` must be a replay state
/// of a suffix of `editor_ops_at_send` applied to `recorded`: editor ops
/// already in the ledger when the send was recorded, which canonical delivery
/// had not applied yet. A suffix is required because an earlier burst of the
/// same epoch may already be inside `recorded`. Ops that do not replay onto
/// `recorded`, an empty ledger, and a `previous` those ops do not produce are
/// a different authority.
pub fn explicit_send_enqueue_authority_matches(
    recorded: &str,
    previous: &str,
    editor_ops_at_send: &[agent_doc_merge::crdt::EditorOp],
) -> bool {
    if recorded == previous {
        return true;
    }
    if editor_ops_at_send.is_empty() {
        return false;
    }
    let mut spent = 0usize;
    for start in (0..editor_ops_at_send.len()).rev() {
        let suffix = &editor_ops_at_send[start..];
        spent = spent.saturating_add(recorded.len().saturating_mul(suffix.len() + 1));
        if spent > agent_doc_merge::crdt::EDITOR_OPS_IN_FLIGHT_SCAN_BUDGET_BYTES {
            return false;
        }
        let mut matched = false;
        let _replayed =
            agent_doc_merge::crdt::for_each_editor_replay_state(recorded, suffix, &mut |state| {
                if state != recorded && state == previous {
                    matched = true;
                    return false;
                }
                true
            });
        if matched {
            return true;
        }
    }
    false
}

fn remember_explicit_send_authority(
    file: &Path,
    content_hash: String,
    content: String,
    editor_ops: Vec<agent_doc_merge::crdt::EditorOp>,
) {
    with_explicit_send_authority_cache(|cache| {
        cache.insert(
            explicit_send_key(file),
            ExplicitSendAuthoritySnapshot {
                content_hash,
                content,
                editor_ops,
            },
        );
    });
}

fn forget_explicit_send_authority(file: &Path) {
    with_explicit_send_authority_cache(|cache| {
        cache.remove(&explicit_send_key(file));
    });
}

fn inflight_explicit_send_authority_matches(
    file: &Path,
    recorded_hash: Option<&str>,
    previous_content: &str,
) -> bool {
    let Some(recorded_hash) = recorded_hash else {
        return false;
    };
    let Some(snapshot) = with_explicit_send_authority_cache(|cache| {
        cache
            .get(&explicit_send_key(file))
            .filter(|snapshot| snapshot.content_hash == recorded_hash)
            .cloned()
    }) else {
        return false;
    };
    explicit_send_enqueue_authority_matches(
        &snapshot.content,
        previous_content,
        &snapshot.editor_ops,
    )
}

/// Move the current explicit-send proof across one route-owned queue write.
///
/// `Run Agent Doc` records its send before authoritative routing. Canonical
/// delivery may still be applying editor ops that were already in the ledger
/// at that click, so the enqueue pre-image can be that replay without hashing
/// to the snapshot. The converged authority must still equal `next_content`.
/// A missing content hash, a ledger that does not replay to `previous_content`,
/// or a write that did not land fails closed. Queue writes with no
/// explicit-send record need no refresh.
pub fn refresh_explicit_send_after_route_enqueue(
    file: &Path,
    previous_content: &str,
    next_content: &str,
) -> Result<()> {
    let Some(root) = project_root(file) else {
        return Ok(());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let Some(send) = load_explicit_send(&conn, file) else {
        return Ok(());
    };
    let previous_hash = core::content_hash(previous_content);
    if send.content_hash.as_deref() != Some(previous_hash.as_str()) {
        if !inflight_explicit_send_authority_matches(
            file,
            send.content_hash.as_deref(),
            previous_content,
        ) {
            anyhow::bail!(
                "route queue enqueue for {} does not match the recorded explicit-send authority",
                file.display()
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "steering_explicit_send_inflight_authority file={} recorded_hash={} enqueue_authority={} (#runsteer)",
                file.display(),
                send.content_hash.as_deref().unwrap_or(""),
                previous_hash,
            ),
        );
    }

    let authoritative =
        crate::resolve_current_document_content(file, "steering_route_enqueue_refresh")?;
    let next_hash = core::content_hash(next_content);
    if core::content_hash(&authoritative) != next_hash {
        anyhow::bail!(
            "route queue enqueue for {} did not converge to the authority whose send would be refreshed",
            file.display()
        );
    }

    let refreshed = ExplicitSend {
        sent_at_ms: now_ms(),
        content_hash: Some(next_hash),
    };
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &explicit_send_key(file),
        &serde_json::to_string(&refreshed)?,
        refreshed.sent_at_ms,
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "steering_explicit_send_refreshed_after_route_enqueue file={} sent_at_ms={} (#runsteer)",
            file.display(),
            refreshed.sent_at_ms
        ),
    );
    forget_explicit_send_authority(file);
    Ok(())
}

fn load_explicit_send(
    conn: &agent_doc_sqlite::state_store::Connection,
    file: &Path,
) -> Option<ExplicitSend> {
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
        conn,
        &explicit_send_key(file),
    )
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str(&raw).ok())
}

#[cfg(test)]
thread_local! {
    /// Test seam: make the claim-routing read fail the way a timed-out Lazily
    /// editor-op provenance read does in production (`#routesyncsteer`).
    static PROVENANCE_READ_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Read one authority cut for both tracked-text forwarding and queue routing.
struct ClaimedSteeringCut {
    ledger: agent_doc_queue::queue_claim::QueueClaimLedger,
    editor_attached: bool,
    operator_cut: Option<String>,
}

fn read_claimed_steering_cut(
    file: &Path,
    content: &str,
    watermark: &SteeringWatermark,
) -> Result<ClaimedSteeringCut> {
    #[cfg(test)]
    if PROVENANCE_READ_FAULT.with(std::cell::Cell::get) {
        anyhow::bail!(
            "read operator edit provenance while routing claimed removals for {}: read Lazily editor-op projection: timed out waiting for Lazily actor",
            file.display()
        );
    }
    let status_only = crate::status_only_pass_active();
    let ledger = if status_only {
        agent_doc_queue_io::queue_claim::load_ledger_following_read_only(file, content)
    } else {
        agent_doc_queue_io::queue_claim::load_ledger_following(file, content)
    }
    .with_context(|| format!("read queue claims while routing {}", file.display()))?;
    // Attached document text includes both editor and binary projection
    // changes. Only captured operator edits can authorize tracked forwarding
    // or prove that the operator removed a claimed row.
    let editor_attached =
        agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(file);
    let operator_cut = if editor_attached {
        agent_doc_op_capture_io::operator_text_for_base(file, &watermark.baseline).with_context(
            || {
                format!(
                    "read operator edit provenance while routing claimed removals for {}",
                    file.display()
                )
            },
        )?
    } else {
        None
    };
    Ok(ClaimedSteeringCut {
        ledger,
        editor_attached,
        operator_cut,
    })
}

impl ClaimedSteeringCut {
    fn tracked_edits(&self, watermark: &SteeringWatermark, content: &str) -> core::TrackedEdits {
        let authored = if self.editor_attached {
            self.operator_cut.as_deref()
        } else {
            Some(content)
        };
        core::claimed_tracked_edits(watermark, content, authored, &self.ledger.claims)
    }
}

/// Route queue items a worker claimed to their owner (`#claimedsteerwake`) and
/// synthesize authoritative cancellation for claimed rows the operator removed
/// (`#queue-removal-cancels`).
fn route_claimed_items(
    file: &Path,
    content: &str,
    watermark: &SteeringWatermark,
    cut: &ClaimedSteeringCut,
    items: &mut Vec<SteeringItem>,
) -> Result<StruckRemovalRouting> {
    let status_only = crate::status_only_pass_active();
    let ledger = &cut.ledger;
    let now = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
    let mut attempts = ledger
        .active(now, None)
        .into_iter()
        .map(|claim| (claim.identity.clone(), claim.clone()))
        .collect::<std::collections::HashMap<_, _>>();
    // A live attempt owns the row. Typed routing distinguishes worker
    // forwarding from coordinator closeout once the attempt has reported.
    // Released attempts are routed separately from their receipts below.
    if !attempts.is_empty() {
        // The steering line is the authored row. A nested leaf's claim key is
        // its nest vector, so the row text alone does not find the attempt
        // (`#nestlistlineage`).
        let _steer = agent_doc_queue_io::queue_claim::steer_guard_for(file, content);
        let row_keys = agent_doc_queue::queue_continuation::live_executable_row_keys(content)
            .unwrap_or_default();
        let claim_for = |text: &str| {
            let identity = agent_doc_queue::queue_claim::claim_identity(text);
            if let Some(claim) = attempts.get(&identity) {
                return Some(claim.clone());
            }
            let head = agent_doc_element_queue::subprompts::head_without_subprompts(text);
            let head = head.trim();
            let exact: Vec<_> = row_keys
                .iter()
                .filter(|(display, _)| display.trim() == text.trim())
                .collect();
            let candidates: Vec<_> = if !exact.is_empty() {
                exact
            } else if head.is_empty() {
                Vec::new()
            } else {
                row_keys
                    .iter()
                    .filter(|(display, _)| {
                        agent_doc_element_queue::subprompts::head_without_subprompts(display).trim()
                            == head
                    })
                    .collect()
            };
            let mut lineage_identity = None;
            for (_, lineage) in candidates {
                let id = agent_doc_queue::queue_claim::claim_identity(lineage);
                match &lineage_identity {
                    None => lineage_identity = Some(id),
                    Some(existing) if existing == &id => {}
                    Some(_) => return None,
                }
            }
            lineage_identity.and_then(|id| attempts.get(&id).cloned())
        };
        core::apply_claim_attempts(items, claim_for);
        // `#selfsteer` / `#selfsteer2`: a claimed row's addition, and a
        // binary repaint of it (start, heartbeat refresh, brief, prompt-id
        // admission), is the claimer's own bookkeeping unless the operator
        // edited it since the claim.
        let retired = core::retire_claimed_bookkeeping(items, claim_for);
        if retired.additions > 0 && !status_only {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_claimed_additions_retired file={} count={} (#selfsteer)",
                    file.display(),
                    retired.additions
                ),
            );
        }
        if retired.repaints > 0 && !status_only {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_claimed_repaints_retired file={} count={} (#selfsteer2)",
                    file.display(),
                    retired.repaints
                ),
            );
        }
    }
    let mut cancellations = std::collections::HashMap::new();
    for receipt in &ledger.cancellations {
        cancellations
            .entry(receipt.claim.identity.clone())
            .and_modify(|claim: &mut agent_doc_queue::queue_claim::QueueClaim| {
                if receipt.claim.generation > claim.generation {
                    *claim = receipt.claim.clone();
                }
            })
            .or_insert_with(|| receipt.claim.clone());
    }
    // Identities a live ledger claim owns, before reported receipts join the
    // attempt map as cancellation/mismatch evidence (`#consumedclaimmismatch`).
    let live_claimed = attempts
        .keys()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let released = if status_only {
        agent_doc_queue_io::claim_release_receipt::load_read_only(file)
    } else {
        agent_doc_queue_io::claim_release_receipt::load(file)
    }
    .with_context(|| format!("read reported receipts while routing {}", file.display()))?;
    for receipt in &released.receipts {
        // `#consumedclaimmismatch`: a receipt whose row a binary strike closed
        // is a retained response capture, not a reported attempt that owns work.
        if receipt.attempt_closed() {
            continue;
        }
        if ledger.cancellations.iter().any(|cancelled| {
            cancelled.claim.identity == receipt.identity
                && cancelled.claim.generation == receipt.generation
        }) {
            continue;
        }
        attempts.entry(receipt.identity.clone()).or_insert_with(|| {
            agent_doc_queue::queue_claim::QueueClaim {
                identity: receipt.identity.clone(),
                item_text: receipt.item_text.clone(),
                owner: receipt.owner.clone(),
                generation: receipt.generation,
                state: agent_doc_queue::queue_claim::QueueClaimState::Reported,
                lost_from: None,
                completion_recovered_after_loss: false,
                publication_state: receipt.publication_state,
                native_spawn_pending: Some(false),
                worker: receipt.worker_id.as_ref().map(|worker_id| {
                    agent_doc_queue::queue_claim::QueueWorkerBinding {
                        worker_id: worker_id.clone(),
                        started_at_secs: receipt.claimed_at_secs,
                    }
                }),
                dispatch_policy: None,
                tracked_item_aliases: Vec::new(),
                claimed_at_secs: receipt.claimed_at_secs,
                expires_at_secs: receipt.expires_at_secs,
                owner_session: None,
                anchor: None,
                followed_from: Vec::new(),
                followed_generation: 0,
                claim_time_row: None,
                stage: None,
                reported_at_secs: None,
                heartbeat_at_secs: None,
                frozen: None,
                parked: None,
                quota_block: None,
                lost_continue: None,
            }
        });
    }
    // Require captured removal evidence when editor projection could have
    // removed a row independently of the operator's edits.
    let operator_removed = cut.editor_attached.then(|| {
        cut.operator_cut
            .as_deref()
            .map(|text| removed_queue_claim_identities(&watermark.baseline, text))
            .unwrap_or_default()
    });
    core::append_claimed_queue_removals(items, watermark, content, |text| {
        let identity = agent_doc_queue::queue_claim::claim_identity(text);
        if operator_removed
            .as_ref()
            .is_some_and(|removed| !removed.contains(&identity))
        {
            return None;
        }
        attempts
            .get(&identity)
            .or_else(|| cancellations.get(&identity))
            .cloned()
    });
    let mut struck_removals = append_struck_removal_mismatches(
        file,
        content,
        watermark,
        &attempts,
        &live_claimed,
        items,
    )?;
    // After claimed and struck routing, so a Deleted item already emitted for
    // this identity is not repeated (`#transientdeletenotice`).
    struck_removals.transient_rows = core::append_deleted_transient_rows(
        items,
        watermark.observed_transient_rows.as_ref(),
        &watermark.baseline,
        content,
        watermark.current_item.as_deref(),
        operator_removed.as_ref(),
    );
    // Classification is intrinsically pure. Applying consumers run the
    // generation-fenced cancellation in an explicit completion-lock -> queue-
    // apply transaction; status/Stop/idle callers never acquire either lock.
    if status_only
        && items
            .iter()
            .any(|item| item.dispatch == core::SteeringDispatch::CancelClaimedPending)
    {
        crate::note_status_only_deferred_write();
    }
    // `#reportedrelease`: a line whose worker reported (released with a
    // receipt) is the coordinator's to persist now, never new dispatch work.
    let reported = if status_only {
        agent_doc_queue_io::claim_release_receipt::reported_owners_for_content_read_only(
            file, content,
        )
    } else {
        agent_doc_queue_io::claim_release_receipt::reported_owners_for_content(file, content)
    };
    if !reported.is_empty() {
        core::apply_release_receipts(items, |text| {
            reported
                .get(&agent_doc_queue::queue_claim::claim_identity(text))
                .cloned()
        });
    }
    Ok(struck_removals)
}

fn queue_claim_identities(
    content: &str,
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let body = agent_doc_queue::queue_prompt_drift::queue_component_text(content);
    let entries = agent_doc_queue::document_queue::parse(&body).unwrap_or_default();
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            agent_doc_queue::document_queue::QueueEntry::Prompt(_) => {
                agent_doc_queue::queue_claim::claim_identity_at(&entries, index)
            }
            _ => None,
        })
        .collect()
}

fn removed_queue_claim_identities(
    before: &str,
    after: &str,
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let after = queue_claim_identities(after);
    queue_claim_identities(before)
        .into_iter()
        .filter(|identity| !after.contains(identity))
        .collect()
}

fn all_queue_item_identities(
    content: &str,
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let body = agent_doc_queue::queue_prompt_drift::queue_component_text(content);
    let entries = agent_doc_queue::document_queue::parse(&body).unwrap_or_default();
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            agent_doc_queue::document_queue::QueueEntry::Prompt(_)
            | agent_doc_queue::document_queue::QueueEntry::Completed(_) => {
                agent_doc_queue::queue_claim::claim_identity_at(&entries, index)
            }
            _ => None,
        })
        .collect()
}

/// A struck-row deletion is presentation cleanup only when durable state also
/// proves terminality. Conflicting claim or reported-receipt evidence is
/// surfaced as degraded and is never converted into cancellation authority.
///
/// `#deletedstruckmismatch`: a binary completion cell is a transient projection
/// of a claim attempt, never ownership on its own. Once the struck row's claim
/// closed and no reported receipt remains, a leftover cell (in the document
/// history or a retained outbox target) is stale residue that
/// `queue repair-stale-completion` retires; the binary-owned prune of that row
/// is cleanup, not an operator deletion of owned work. A mismatch is reported
/// once per owning attempt per consumer: the returned keys join the consumer's
/// watermark, and a key already there is never re-reported.
///
/// `#consumedclaimmismatch`: a struck row whose attempt was integrated and
/// consumed (`queue lineage-record --event integrated`, then `queue consume
/// --ack-id` / `--done`) has no live claim; only the reported receipt that
/// retains its full response capture survives. That receipt is closed at the
/// strike boundary, and a receipt from before that boundary (or a deferred
/// strike) is terminal when lineage records the exact attempt as integrated.
/// Either way it owns nothing, so deleting the struck row is plain cleanup.
/// `live_claimed` holds the identities a live ledger claim owns, which always
/// stay degraded evidence.
///
/// `#struckdeletelowpri`: when neither the deleted row nor a nested child still
/// owns a live claim or an unclosed non-integrated receipt, the deletion is not
/// a steering item. Those row texts become one low-priority notice, keyed once
/// in `surfaced_struck_removals` with a `low|` prefix so a later real attempt
/// can still report. A child that still owns makes the parent
/// `degraded_claim_mismatch` under that child's owner and generation, and that
/// item reaches the agent before spawn-first.
fn append_struck_removal_mismatches(
    file: &Path,
    content: &str,
    watermark: &SteeringWatermark,
    attempts: &std::collections::HashMap<
        agent_doc_element_queue::QueueItemIdentity,
        agent_doc_queue::queue_claim::QueueClaim,
    >,
    live_claimed: &std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity>,
    items: &mut Vec<SteeringItem>,
) -> Result<StruckRemovalRouting> {
    let mut reported = BTreeSet::new();
    let mut low_priority_rows = Vec::new();
    let current = all_queue_item_identities(content);
    let baseline_body =
        agent_doc_queue::queue_prompt_drift::queue_component_text(&watermark.baseline);
    let entries = agent_doc_queue::document_queue::parse(&baseline_body).unwrap_or_default();
    let deleted = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let agent_doc_queue::document_queue::QueueEntry::Completed(prompt) = entry else {
                return None;
            };
            let identity = agent_doc_queue::queue_claim::claim_identity_at(&entries, index)?;
            if current.contains(&identity) {
                return None;
            }
            Some((index, identity, prompt.text.clone(), prompt.indent))
        })
        .collect::<Vec<_>>();
    if deleted.is_empty() {
        return Ok(StruckRemovalRouting {
            reported,
            low_priority_notice: None,
            transient_rows: BTreeMap::new(),
        });
    }
    let receipts = agent_doc_queue_io::claim_release_receipt::load(file)
        .with_context(|| format!("read reported receipts while routing {}", file.display()))?;

    let mut lineage = None;
    let mut owning_attempt = |identity: &agent_doc_element_queue::QueueItemIdentity| {
        let receipt = receipts
            .receipts
            .iter()
            .find(|receipt| receipt.identity == *identity && !receipt.attempt_closed());
        let claim = attempts.get(identity);
        if claim.is_none() && receipt.is_none() {
            return None;
        }
        if !live_claimed.contains(identity)
            && let Some(receipt) = receipt
        {
            // An unreadable lineage proves nothing: the deletion stays degraded.
            let lineage = lineage.get_or_insert_with(|| {
                agent_doc_queue_io::queue_lineage::load(file)
                    .inspect_err(|err| {
                        eprintln!(
                            "[steering] could not read queue lineage for {}: {err:#}",
                            file.display()
                        )
                    })
                    .ok()
            });
            if lineage.as_ref().is_some_and(|lineage| {
                agent_doc_queue_io::queue_lineage::attempt_recorded_integrated(
                    lineage,
                    identity,
                    &receipt.owner,
                    receipt.generation,
                )
            }) {
                return None;
            }
        }
        Some(OwningAttempt {
            owner: claim
                .map(|claim| claim.owner.clone())
                .or_else(|| receipt.map(|receipt| receipt.owner.clone())),
            generation: claim
                .map(|claim| claim.generation)
                .or_else(|| receipt.map(|receipt| receipt.generation)),
            worker_id: claim
                .and_then(|claim| claim.worker.as_ref().map(|worker| worker.worker_id.clone()))
                .or_else(|| receipt.and_then(|receipt| receipt.worker_id.clone())),
        })
    };
    for (index, identity, text, indent) in deleted {
        let mut owned = owning_attempt(&identity);
        if owned.is_none() {
            for (child_index, child) in entries.iter().enumerate().skip(index + 1) {
                if !entry_remains_in_struck_subtree(child, indent) {
                    break;
                }
                if !matches!(
                    child,
                    agent_doc_queue::document_queue::QueueEntry::Prompt(_)
                        | agent_doc_queue::document_queue::QueueEntry::Completed(_)
                ) {
                    continue;
                }
                let Some(child_identity) =
                    agent_doc_queue::queue_claim::claim_identity_at(&entries, child_index)
                else {
                    continue;
                };
                if let Some(child_owned) = owning_attempt(&child_identity) {
                    owned = Some(child_owned);
                    break;
                }
            }
        }
        let Some(owned) = owned else {
            let key = core::low_priority_struck_removal_key(&identity);
            if watermark.surfaced_struck_removals.contains(&key) || !reported.insert(key) {
                continue;
            }
            low_priority_rows.push(text);
            continue;
        };
        let key =
            core::struck_removal_report_key(&identity, owned.owner.as_deref(), owned.generation);
        if watermark.surfaced_struck_removals.contains(&key) || !reported.insert(key) {
            continue;
        }
        // The claim stays. This item is the high-priority steering for an
        // owning attempt (`#struckdeletenosteer`).
        items.push(SteeringItem {
            source: core::SteeringSource::Queue,
            change: core::SteeringChange::Deleted,
            dispatch: core::SteeringDispatch::DegradedClaimMismatch,
            current_item: false,
            verbatim: text,
            previous: None,
            presets: Vec::new(),
            possibly_partial: false,
            owner: owned.owner,
            generation: owned.generation,
            worker_id: owned.worker_id,
            explicit: false,
            vector: None,
            prompt_tree: None,
            queue_mode: None,
        });
    }
    Ok(StruckRemovalRouting {
        reported,
        low_priority_notice: struck_deletion_notice(
            &low_priority_rows,
            &watermark.baseline,
            content,
        ),
        transient_rows: BTreeMap::new(),
    })
}

struct OwningAttempt {
    owner: Option<String>,
    generation: Option<u64>,
    worker_id: Option<String>,
}

struct StruckRemovalRouting {
    reported: BTreeSet<String>,
    low_priority_notice: Option<String>,
    transient_rows: BTreeMap<String, String>,
}

/// `#deletetreeaffects`: an unclaimed struck deletion keeps the low-priority
/// notice, then prompts the agent when the deleted rows are a queue tree.
fn struck_deletion_notice(rows: &[String], baseline: &str, current: &str) -> Option<String> {
    let mut notice = core::render_low_priority_struck_deletion_notice(rows)?;
    if let Some(prompt) = agent_doc_queue::deleted_tree_affects::render_prompt(baseline, current) {
        if !notice.ends_with('\n') {
            notice.push('\n');
        }
        notice.push('\n');
        notice.push_str(&prompt);
    }
    Some(notice)
}

fn entry_remains_in_struck_subtree(
    entry: &agent_doc_queue::document_queue::QueueEntry,
    parent_indent: usize,
) -> bool {
    queue_list_indent(entry).is_some_and(|indent| indent > parent_indent)
}

fn queue_list_indent(entry: &agent_doc_queue::document_queue::QueueEntry) -> Option<usize> {
    match entry {
        agent_doc_queue::document_queue::QueueEntry::Prompt(prompt)
        | agent_doc_queue::document_queue::QueueEntry::Completed(prompt) => Some(prompt.indent),
        agent_doc_queue::document_queue::QueueEntry::Freeform(raw) => freeform_list_indent(raw),
        _ => None,
    }
}

fn freeform_list_indent(raw: &str) -> Option<usize> {
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.bytes().take_while(|byte| *byte == b' ').count();
        let rest = line.get(indent..).unwrap_or("");
        if rest.starts_with("- ") || rest.starts_with("* ") || rest.starts_with("+ ") {
            return Some(indent);
        }
        let marker = rest.split_whitespace().next().unwrap_or("");
        if marker.len() > 1
            && marker.ends_with('.')
            && marker[..marker.len() - 1]
                .chars()
                .all(|ch| ch.is_ascii_digit())
        {
            return Some(indent);
        }
        return None;
    }
    None
}

/// Serialize removal against `queue report-complete`, tombstone the exact
/// claim generation, and publish a completion-cell retirement successor. The
/// shared lock closes the report-marked/cell-not-yet-retained race; the
/// retained `queue_consume` composition closes the delayed-outbox replay race.
fn cancel_removed_claim_attempt_under_locks(
    file: &Path,
    content: &str,
    item: &SteeringItem,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<agent_doc_queue::queue_claim::QueueClaimCancellationReceipt> {
    apply_guard.ensure_protects(file)?;
    let claim_text = item.claim_text();
    let receipt = match agent_doc_queue_io::queue_claim::cancel_removed_attempt(
        file,
        claim_text,
        item.generation,
    ) {
        Ok(receipt) => receipt,
        Err(err)
            if matches!(
                err.downcast_ref::<agent_doc_queue::queue_claim::QueueClaimTransitionRefused>(),
                Some(agent_doc_queue::queue_claim::QueueClaimTransitionRefused::Missing)
            ) =>
        {
            let identity = agent_doc_queue::queue_claim::claim_identity(claim_text);
            let reported = agent_doc_queue_io::claim_release_receipt::load(file)?
                .receipts
                .into_iter()
                .find(|receipt| {
                    receipt.identity == identity
                        && item.generation == Some(receipt.generation)
                        && item.owner.as_deref() == Some(receipt.owner.as_str())
                        && item.worker_id == receipt.worker_id
                })
                .with_context(|| {
                format!(
                    "removed queue item {:?} no longer has its generation-fenced claim or reported receipt",
                    item.verbatim
                )
            })?;
            let cancellation =
                agent_doc_queue_io::queue_claim::record_released_cancellation(file, &reported)?;
            agent_doc_queue_io::claim_release_receipt::cancel_reported_attempt(
                file,
                claim_text,
                item.generation,
            )?;
            cancellation
        }
        Err(err) => return Err(err),
    };
    let Some(completion_key) = receipt.completion_key.as_deref() else {
        return Ok(receipt);
    };
    let retired = agent_doc_document::subagent_completion::strip_completion_cells_matching(
        content,
        |evidence| evidence.key == completion_key,
    );
    let pending = agent_doc_document_realtime_io::pending_document_write(file).is_some();
    if !pending && retired == content {
        return Ok(receipt);
    }
    agent_doc_document_realtime_io::retain_deferred_document_write_target(
        file,
        content,
        &retired,
        "queue_consume",
        agent_doc_document_realtime_io::DocumentWriteDeferredReason::EditorProjectionPending,
    )?;
    let editor_attached = agent_doc_crdt_relay_io::crdt_authority_for_file(file).editor_attached();
    if !editor_attached {
        agent_doc_document_realtime_io::materialize_last_editor_close_through_authority(
            file,
            "queue_cancel_completion_tombstone",
        )?;
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_cancel_completion_tombstone owner={} worker={} generation={} completion_key={} pending_outbox={} delivery=retired_successor (#queue-removal-cancels)",
            receipt.claim.owner,
            receipt
                .claim
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str())
                .unwrap_or("-"),
            receipt.claim.generation,
            completion_key,
            pending,
        ),
    );
    Ok(receipt)
}

/// Apply removed-claim cancellations as one explicit top-level transaction.
/// The lock order matches completion feedback: completion lock first, then the
/// document apply capability. Promote only the exact durable receipt to an
/// actionable dispatch. Pure status/Stop/idle inspection never calls this.
fn apply_claim_cancellations(file: &Path, candidates: &mut [SteeringItem]) -> Result<usize> {
    if !candidates
        .iter()
        .any(|item| item.dispatch == core::SteeringDispatch::CancelClaimedPending)
    {
        return Ok(0);
    }
    let _completion =
        agent_doc_queue_io::completion_feedback_lock::acquire_completion_feedback_lock(
            file,
            "tombstone removed queue claim",
            |_| {},
        )?;
    #[cfg(test)]
    pause_claim_cancellation_after_completion_lock(file);
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    // Fence the destructive transaction against the authority observed under
    // these locks, even when the surrounding hook already read this revision.
    crate::invalidate_current_document_pass(file);
    let current = crate::resolve_current_document_content(file, "claim_cancellation_apply")?;
    let current_identities = all_queue_item_identities(&current);
    let mut applied = 0;
    for item in candidates
        .iter_mut()
        .filter(|item| item.dispatch == core::SteeringDispatch::CancelClaimedPending)
    {
        if current_identities.contains(&agent_doc_queue::queue_claim::claim_identity(
            item.claim_text(),
        )) {
            continue;
        }
        let receipt = cancel_removed_claim_attempt_under_locks(file, &current, item, &apply_guard)?;
        item.dispatch = core::SteeringDispatch::CancelClaimed;
        item.owner = Some(receipt.claim.owner);
        item.generation = Some(receipt.claim.generation);
        item.worker_id = receipt.claim.worker.map(|worker| worker.worker_id);
        applied += 1;
    }
    if applied > 0 {
        crate::invalidate_current_document_pass(file);
    }
    Ok(applied)
}

pub fn apply_pending_claim_cancellations(file: &Path) -> Result<usize> {
    let current = crate::resolve_current_document_content(file, "claim_cancellation_probe")?;
    let mut candidates = pending_steering_items(file, &current);
    apply_claim_cancellations(file, &mut candidates)
}

/// The recorded agent queue writes this watermark has not replayed yet
/// (`#queueeditselfsteer`). An unreadable record replays nothing: the writes
/// then read as steering, the pre-provenance behavior, never as a lost edit.
fn load_recorded_agent_queue_writes(
    file: &Path,
    watermark: &SteeringWatermark,
) -> Vec<core::AgentQueueWrite> {
    match agent_doc_snapshot_io::load_agent_queue_writes(file) {
        Ok(writes) => writes
            .into_iter()
            .filter(|write| write.seq > watermark.agent_queue_writes_through)
            .collect(),
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_agent_writes_unreadable file={} error={} (#queueeditselfsteer)",
                    file.display(),
                    format!("{err:#}").replace('\n', " | ")
                ),
            );
            Vec::new()
        }
    }
}

/// Replay `writes` onto the consumer's acknowledged queue so the binary's own
/// queue edits, follow-up insertions, and lifecycle repaints are known to the
/// agent before the live document is compared (`#queueeditselfsteer`).
fn replay_agent_queue_writes(
    file: &Path,
    consumer: &str,
    watermark: &mut SteeringWatermark,
    writes: &[core::AgentQueueWrite],
    content: &str,
) {
    if writes.is_empty() {
        return;
    }
    let through = watermark.agent_queue_writes_through;
    let applied = core::rebase_through_agent_queue_writes(watermark, writes, content);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "midturn_steering_agent_writes_replayed file={} consumer={consumer} from_seq={through} through_seq={} transitions_applied={applied} (#queueeditselfsteer)",
            file.display(),
            watermark.agent_queue_writes_through,
        ),
    );
}

fn load_watermark(
    conn: &agent_doc_sqlite::state_store::Connection,
    key: &str,
) -> Result<Option<SteeringWatermark>> {
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(conn, key)?
        .map(|raw| serde_json::from_str(&raw).context("parse mid-turn steering watermark"))
        .transpose()
}

fn stat_fingerprint(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{mtime}:{}", meta.len())
}

fn mtime_ms(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

/// Resolve the debounce window: frontmatter, then project config, then default.
pub fn debounce_ms_for(file: &Path, content: &str) -> u64 {
    let frontmatter = agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .and_then(|(fm, _)| fm.steering_debounce_ms);
    resolve_debounce_ms(
        frontmatter,
        agent_doc_project_config_io::load_project_for_doc(file).agent_doc_steering_debounce_ms,
    )
}

/// The steering max-hold (`#steeringtypinggate`): project config, else the
/// shared default.
pub fn max_hold_ms_for(file: &Path) -> u64 {
    agent_doc_project_config_io::load_project_for_doc(file)
        .agent_doc_steering_max_hold_ms
        .unwrap_or(agent_doc_debounce::edit_settle::DEFAULT_MAX_HOLD_MS)
}

/// Pure precedence for [`debounce_ms_for`].
pub fn resolve_debounce_ms(frontmatter: Option<u64>, project: Option<u64>) -> u64 {
    frontmatter
        .or(project)
        .unwrap_or(DEFAULT_STEERING_DEBOUNCE_MS)
}

/// Whether the cycle still accepts mid-turn steering: the same cycle, open,
/// and no response captured yet. After capture, closeout `session-check` owns
/// steering (`realtime_steering_closeout_guidance`).
fn cycle_accepts_steering(cycle: &agent_doc_cycle_state_io::CycleState, cycle_id: &str) -> bool {
    cycle.cycle_id == cycle_id
        && matches!(cycle.phase, agent_doc_turn::CyclePhase::PreflightStarted)
        && cycle.capture_id.is_none()
        && cycle.response_sha256.is_none()
}

/// Queue ids this cycle's own bookkeeping put in the queue: tracked-work adds
/// and ungates (the closeout mirror's input) and every row a backlog-to-queue
/// mirror materialized (`#mirrorbinaryownedids`).
fn binary_owned_ids(cycle: &agent_doc_cycle_state_io::CycleState) -> BTreeSet<String> {
    cycle.queue_owned_ids_through().into_iter().collect()
}

/// A computed, not-yet-persisted observation for one consumer.
///
/// Splitting compute from persist is what lets the turn-boundary report
/// advance the watermark only after the report actually carried the items.
#[derive(Debug, Clone)]
pub struct PreparedObservation {
    consumer: String,
    consumer_key: String,
    root: PathBuf,
    next: Option<SteeringWatermark>,
    /// The report, `None` when there is nothing to say.
    pub report: Option<SteeringReport>,
    /// The seeded base's cycle id, which `--token` consumption compares with
    /// (`#steeringstale`). A consumer watermark can carry a committed-baseline
    /// fallback id (`committed:<hash>`) instead; a compact token bound to that
    /// id was stale the moment it was printed.
    token_cycle_id: Option<String>,
    /// The observation happened at/after the turn boundary.
    pub boundary: bool,
    /// Authoritative cut used to derive this observation. The PostToolUse
    /// checkpoint fan-out reuses it instead of asking the controller for the
    /// same large document again.
    observed_content: Option<String>,
    /// The settle decisions behind the report, for the completion-gate
    /// decision log (`#steergatelog`); recorded only when acknowledged.
    gate: Option<crate::steering_gate_log::GateObservation>,
    max_hold_ms: u64,
}

impl PreparedObservation {
    fn apply_claim_cancellations(&mut self, file: &Path) -> Result<usize> {
        if let Some(report) = &mut self.report {
            return apply_claim_cancellations(file, &mut report.items);
        }
        Ok(0)
    }

    /// Persist the advanced watermark (and log what surfaced).
    pub fn acknowledge(&self, file: &Path) -> Result<()> {
        let Some(next) = &self.next else {
            return Ok(());
        };
        let conn = agent_doc_sqlite::state_store::open_state_db(&self.root)?;
        agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
            &conn,
            &self.consumer_key,
            &serde_json::to_string(next)?,
            now_ms(),
        )?;
        if let Some(report) = self
            .report
            .as_ref()
            .filter(|report| !report.items.is_empty())
        {
            // `#steerbaselineabsorb`: a turn-boundary report frames each
            // exchange item as the NEXT cycle's prompt. When the closeout commit
            // already absorbed its text, the next preflight diffs clean, so
            // persist it for that contract to carry.
            if self.boundary {
                crate::absorbed_steering::record_reported_logged(
                    file,
                    &report.items,
                    &next.cycle_id,
                );
            }
            let dispatches = report
                .items
                .iter()
                .map(|item| item.dispatch.as_str())
                .collect::<Vec<_>>()
                .join(",");
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_surfaced file={} consumer={} cycle={} count={} pending={} dispatch={dispatches} boundary={}",
                    file.display(),
                    self.consumer,
                    next.cycle_id,
                    report.items.len(),
                    report.pending,
                    self.boundary,
                ),
            );
        }
        // `#steergatelog`: the decisions this consumer just acted on feed the
        // decision log's graph; its Effect persists them. A log failure never
        // fails steering delivery.
        if let Some(gate) = &self.gate
            && let Err(err) =
                crate::steering_gate_log::record(&self.root, file, gate.clone(), self.max_hold_ms)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "steering_gate_log_failed file={} consumer={} error={err:#} (#steergatelog)",
                    file.display(),
                    self.consumer,
                ),
            );
        }
        Ok(())
    }
}

/// How an observation treats a cycle that no longer accepts mid-turn steering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosedCyclePolicy {
    /// The in-turn hook. While the cycle is open it reports in-turn
    /// steering; once the cycle closes it keeps reporting unsurfaced changes in
    /// boundary mode (`#steeringafterclose`). An agent that keeps working in
    /// the same harness turn after closeout (dispatching subagents, waiting on
    /// them) used to go deaf here: the 2026-10-03 `#subagent` additions to
    /// agent-doc-bugs.md landed while tool calls were still running and the
    /// silenced hook dropped them.
    Hook,
    /// Polls (`agent-doc steering`): after close, keep reporting unsurfaced
    /// queue/exchange changes in boundary mode until the next preflight.
    Boundary,
    /// The turn-boundary report itself: always boundary mode, no debounce.
    ForceBoundary,
}

/// Fallback base when no seeded watermark describes the latest cycle: the
/// last committed baseline, so a poll after close still reports items added
/// since the last commit.
fn committed_baseline_watermark(file: &Path) -> Result<Option<SteeringWatermark>> {
    Ok(
        agent_doc_snapshot_io::load_document_baseline(file)?.map(|baseline| {
            let _nested_claim_steer =
                agent_doc_queue_io::queue_claim::steer_guard_for(file, &baseline);
            SteeringWatermark::seed(
                &format!("committed:{}", core::content_hash(&baseline)),
                &baseline,
                None,
                Vec::new(),
            )
        }),
    )
}

fn prepare(
    file: &Path,
    consumer: &str,
    policy: ClosedCyclePolicy,
) -> Result<Option<PreparedObservation>> {
    prepare_with_gate(file, consumer, policy, true, None)
}

/// [`prepare`] with the unchanged-document gate optional. The gate is a pure
/// optimization for advancing consumers; a non-advancing reader that needs the
/// full unsurfaced set relative to a watermark (the idle wake) turns it off.
fn prepare_with_gate(
    file: &Path,
    consumer: &str,
    policy: ClosedCyclePolicy,
    unchanged_gate: bool,
    carried: Option<&WakeSettleCarry>,
) -> Result<Option<PreparedObservation>> {
    prepare_with_gate_at(file, consumer, policy, unchanged_gate, carried, None)
}

/// [`prepare_with_gate`] against `delivered` instead of the current
/// authoritative text when it is given. A consumer acknowledged after an
/// explicit send must advance only past the document that was actually handed
/// to the turn: an edit typed after the paste stays unsurfaced
/// (`#routesyncsteer`).
fn prepare_with_gate_at(
    file: &Path,
    consumer: &str,
    policy: ClosedCyclePolicy,
    unchanged_gate: bool,
    carried: Option<&WakeSettleCarry>,
    delivered: Option<&str>,
) -> Result<Option<PreparedObservation>> {
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(None);
    }
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let stored_base = load_watermark(&conn, &state_key("base", file))?;
    // Boundary-capable consumers need the cycle up front to pick the base;
    // the hook keeps its rare-path cycle lookup.
    let cycle = if policy == ClosedCyclePolicy::Hook {
        None
    } else {
        agent_doc_cycle_state_io::load_with_closeout_projection(file)?
    };
    // `#lostrunningcontinue`: a lost running claim is continued on every
    // observation, including this in-progress turn. Hook policy does not load
    // the cycle; the hook itself is the during-turn path. The flag is recorded
    // and does not suppress recovery.
    let turn_in_progress =
        policy == ClosedCyclePolicy::Hook || cycle.as_ref().is_some_and(|cycle| cycle.is_open());
    if !crate::status_only_pass_active()
        && let Err(error) = agent_doc_queue_io::lost_running::recover_lost_running_automatically(
            file,
            turn_in_progress,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!("lost_running_recovery_skipped error={error:#} (#lostrunningcontinue)"),
        );
    }
    // The boundary report speaks for a committed turn; a closeout that
    // deferred (cycle still open) reports at the later session-check.
    if policy == ClosedCyclePolicy::ForceBoundary && cycle.as_ref().is_some_and(|c| c.is_open()) {
        return Ok(None);
    }
    let base_describes_cycle = |base: &SteeringWatermark| {
        cycle
            .as_ref()
            .is_none_or(|cycle| cycle.cycle_id == base.cycle_id)
    };
    let stored_identity = stored_base.as_ref().map(SteeringWatermark::identity);
    let token_cycle_id = stored_base.as_ref().map(|base| base.cycle_id.clone());
    let base = match stored_base {
        Some(base) if policy == ClosedCyclePolicy::Hook || base_describes_cycle(&base) => base,
        // No seed for the latest cycle (or none at all): compare with the
        // last committed baseline.
        _ if policy != ClosedCyclePolicy::Hook => match committed_baseline_watermark(file)? {
            Some(mut base) => {
                base.fallback_of = stored_identity.clone();
                base
            }
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let consumer_key = state_key(consumer, file);
    let mut watermark = match load_watermark(&conn, &consumer_key)? {
        Some(existing)
            if existing.cycle_id == base.cycle_id && existing.baseline == base.baseline =>
        {
            existing
        }
        // `#mirrorbinaryownedids`: a committed-baseline fallback a boundary
        // consumer (the closeout report) wrote while the seeded base was stale
        // stands for that same base. The hook resolving the stale base must
        // keep its progress, or it re-initializes and re-delivers everything
        // the fallback already surfaced (agent-doc-bugs.md 2026-11-04: the
        // same 7 rows under two tokens). A re-seeded base has a new identity
        // and re-initializes as before.
        Some(existing)
            if existing.fallback_of.is_some()
                && existing.fallback_of == stored_identity
                && base.fallback_of.is_none() =>
        {
            existing
        }
        _ => base,
    };
    // `#fixthrashingbackground`: a non-advancing reader (the idle wake) never
    // writes its watermark, so the settle gate would see every held candidate
    // for the first time on every observation. Its in-process carry supplies the
    // `first_seen_ms` the durable watermark cannot.
    if let Some(carried) = carried {
        carried.merge_into(&mut watermark);
    }
    let cycle_open = cycle
        .as_ref()
        .is_some_and(|cycle| cycle_accepts_steering(cycle, &watermark.cycle_id));
    let mut boundary = match policy {
        // A watermark a pre-`#steeringafterclose` hook silenced already knows
        // its cycle closed.
        ClosedCyclePolicy::Hook => watermark.closed,
        ClosedCyclePolicy::Boundary => !cycle_open,
        ClosedCyclePolicy::ForceBoundary => true,
    };
    // A silenced watermark still owes the boundary report.
    watermark.closed = false;
    let max_hold_ms = max_hold_ms_for(file);
    let prepared = |next: Option<SteeringWatermark>,
                    report: Option<SteeringReport>,
                    boundary: bool,
                    gate: Option<crate::steering_gate_log::GateObservation>,
                    observed_content: Option<String>| {
        Ok(Some(PreparedObservation {
            consumer: consumer.to_string(),
            consumer_key: consumer_key.clone(),
            root: root.clone(),
            next,
            report,
            token_cycle_id: token_cycle_id.clone(),
            boundary,
            observed_content,
            gate,
            max_hold_ms,
        }))
    };

    // Hot-path gate for detached documents: unchanged file stat and nothing
    // settling → no read. An attached editor can change authoritative text
    // without changing disk metadata, so it must resolve the CRDT projection
    // before applying the content-hash gate below (`#gh173`).
    let meta = std::fs::metadata(file).with_context(|| format!("stat {}", file.display()))?;
    let fingerprint = stat_fingerprint(&meta);
    let editor_attached = agent_doc_crdt_relay_io::crdt_authority_for_file(file).editor_attached();
    if unchanged_gate
        && watermark.pending.is_empty()
        && watermark.last_observed_stat.as_deref() == Some(fingerprint.as_str())
        && !editor_attached
    {
        return prepared(None, None, boundary, None, None);
    }
    // `#queueeditselfsteer`: read the agent queue writes BEFORE the document,
    // so every write this observation replays has already landed in the text it
    // reads. A write recorded after the read is replayed by a later observation.
    let agent_writes = load_recorded_agent_queue_writes(file, &watermark);
    let content = match delivered {
        Some(delivered) => delivered.to_string(),
        None => crate::resolve_current_document_content(file, "midturn_steering")?,
    };
    replay_agent_queue_writes(file, consumer, &mut watermark, &agent_writes, &content);
    // The stat names the file as it is NOW. Against a delivered cut it may
    // already hold a later edit, so recording it would let the detached-document
    // stat gate skip that edit forever; leave it unset to force a content read.
    let observed_stat = delivered.is_none().then(|| fingerprint.clone());
    let _nested_claim_steer = agent_doc_queue_io::queue_claim::steer_guard_for(file, &content);
    let content_hash = core::content_hash(&content);
    let selected_head_open = core::current_item_is_present(&watermark, &content);
    // `#openheadsteering`: stale-lock repair can terminalize the cycle record
    // while the selected queue head and its owning harness turn are still live.
    // Queue lifecycle evidence wins over that stale terminal projection. A
    // terminal report must stay silent; ordinary consumers keep in-turn wording.
    if selected_head_open && boundary {
        if policy == ClosedCyclePolicy::ForceBoundary {
            return Ok(None);
        }
        boundary = false;
    }
    if unchanged_gate
        && watermark.pending.is_empty()
        && watermark.last_observed_content_hash.as_deref() == Some(content_hash.as_str())
    {
        watermark.last_observed_stat = observed_stat;
        return prepared(Some(watermark), None, boundary, None, Some(content));
    }

    let disk_changed_ms = mtime_ms(&meta);
    let explicit_send = load_explicit_send(&conn, file)
        .is_some_and(|send| send.covers(disk_changed_ms, &content_hash, editor_attached));
    // The turn boundary is the last chance before the loop re-enters: an
    // item that is complete surfaces now rather than waiting out the window.
    let debounce_ms = if policy == ClosedCyclePolicy::ForceBoundary || explicit_send {
        0
    } else {
        debounce_ms_for(file, &content)
    };
    let mode = if boundary {
        core::ObserveMode::Boundary
    } else {
        core::ObserveMode::InTurn
    };
    let empty = BTreeSet::new();
    let owned = cycle.as_ref().map(binary_owned_ids).unwrap_or_default();
    let observed_at_ms = now_ms();
    // The relay currently exposes content identity, not an editor edit
    // timestamp. `None` makes the settle gate use per-item stability instead of
    // pretending the stale disk mtime is the live edit time (`#gh173`).
    let document_changed_ms = if editor_attached {
        None
    } else {
        disk_changed_ms
    };
    let document = crate::steering_gate_log::document_key(&root, file);
    // `#steergateperceptron`: the online-learned gate answers first when
    // enabled; the deterministic floors stay inside the settle decision, and
    // the gate lives in the binary, so every harness gets the same answer.
    let learned = crate::steering_gate_log::learned_classifier(
        &root,
        file,
        &document,
        observed_at_ms,
        max_hold_ms,
    );
    let deterministic = agent_doc_debounce::edit_settle::DeterministicOnly;
    let classifier: &dyn agent_doc_debounce::edit_settle::CompletionClassifier = match &learned {
        Some(gate) => gate,
        None => &deterministic,
    };
    let ctx = ObserveContext {
        now_ms: observed_at_ms,
        document_changed_ms,
        debounce_ms,
        binary_owned_queue_ids: if boundary { &owned } else { &empty },
        explicit_send,
        max_hold_ms,
        classifier,
        median_pause_ms: crate::steering_gate_log::median_pause_ms(
            &root,
            file,
            &document,
            observed_at_ms,
            max_hold_ms,
        ),
    };
    let prompt_presets = prompt_presets_for_observation(file, &content)?;
    let cut = read_claimed_steering_cut(file, &content, &watermark)?;
    let tracked = cut.tracked_edits(&watermark, &content);
    let mut observation = core::observe_with_claimed_tracked_edits(
        &watermark,
        &content,
        &ctx,
        mode,
        &prompt_presets,
        &tracked,
    );
    if !boundary && !observation.ready.is_empty() {
        // Rare path: confirm the cycle is still open before handing anything
        // to the agent, and exclude this cycle's own queue bookkeeping.
        let cycle = match cycle {
            Some(cycle) => Some(cycle),
            None => agent_doc_cycle_state_io::load_with_closeout_projection(file)?,
        };
        match cycle {
            Some(cycle) if cycle_accepts_steering(&cycle, &watermark.cycle_id) => {
                let owned = binary_owned_ids(&cycle);
                if !owned.is_empty() {
                    observation = core::observe_with_claimed_tracked_edits(
                        &watermark,
                        &content,
                        &ObserveContext {
                            binary_owned_queue_ids: &owned,
                            ..ctx
                        },
                        core::ObserveMode::InTurn,
                        &prompt_presets,
                        &tracked,
                    );
                }
            }
            closed if !core::current_item_is_present(&watermark, &content) => {
                // The cycle closed while this harness turn kept running:
                // report the same edits in boundary terms (queue work for the
                // next cycle), excluding the closed cycle's own bookkeeping.
                boundary = true;
                let owned = closed.as_ref().map(binary_owned_ids).unwrap_or_default();
                observation = core::observe_with_claimed_tracked_edits(
                    &watermark,
                    &content,
                    &ObserveContext {
                        binary_owned_queue_ids: &owned,
                        ..ctx
                    },
                    core::ObserveMode::Boundary,
                    &prompt_presets,
                    &tracked,
                );
            }
            Some(_) => {
                // A stale terminal cycle record does not close a queue head
                // that is visibly still selected in the authoritative text.
            }
            None => {
                // A seed without any surviving cycle record has no live turn
                // whose head can outrank the boundary. Preserve the legacy
                // committed-baseline fallback for polling-only consumers.
                boundary = true;
                observation = core::observe_with_claimed_tracked_edits(
                    &watermark,
                    &content,
                    &ctx,
                    core::ObserveMode::Boundary,
                    &prompt_presets,
                    &tracked,
                );
            }
        }
    }
    if boundary {
        // `#assistantsteeringlineage`: the boundary diff starts at preflight so
        // operator edits absorbed by closeout survive. Subtract only the exact
        // response body attested by this cycle's capture lineage. If that
        // lineage is incomplete, fail without advancing the watermark; agent
        // prose must never be dispatched as operator intent.
        crate::absorbed_steering::retain_operator_lineage(
            file,
            &watermark.cycle_id,
            &mut observation.ready,
        )?;
    }
    let harness = document_harness(&content);
    let gate = crate::steering_gate_log::GateObservation {
        document,
        consumer: consumer.to_string(),
        harness: harness.clone(),
        operator: crate::steering_gate_log::operator_id(),
        now_ms: ctx.now_ms,
        document_changed_ms: ctx.document_changed_ms,
        boundary,
        learned_gate: learned.is_some(),
        explicit: explicit_send,
        decisions: std::mem::take(&mut observation.decisions),
    };
    let struck_removals =
        route_claimed_items(file, &content, &watermark, &cut, &mut observation.ready)?;
    // `#steerbaselineabsorb`: a prompt a cycle already carried or answered is
    // never re-surfaced (the watermark still advances past it).
    if crate::status_only_pass_active() {
        crate::absorbed_steering::drop_consumed_read_only(file, &mut observation.ready);
    } else {
        crate::absorbed_steering::drop_consumed(file, &mut observation.ready);
    }
    let mut next = observation.next;
    // `#deletedstruckmismatch`: a degraded struck-row deletion is delivered
    // once; acknowledging this observation records it. Unclaimed deletions
    // share that set under a `low|` key (`#struckdeletelowpri`).
    next.surfaced_struck_removals
        .extend(struck_removals.reported);
    next.observed_transient_rows = Some(struck_removals.transient_rows);
    next.last_observed_stat = observed_stat;
    let report = SteeringReport {
        document: file.display().to_string(),
        cycle_id: next.cycle_id.clone(),
        items: observation.ready,
        pending: observation.pending,
        after_close: boundary,
        recheck_after_ms: observation.recheck_after_ms,
        harness,
        low_priority_notice: struck_removals.low_priority_notice,
    };
    prepared(
        Some(next),
        Some(report),
        boundary,
        Some(gate),
        Some(content),
    )
}

/// The document's configured harness (frontmatter `agent:`), for the
/// decision log. The gate itself never reads it: decisions are identical
/// across harnesses.
/// Presets steering observation may classify against.
///
/// Nested interpolation is used when it succeeds. A reference cycle, an unset
/// nested value, or an unknown explicit `{{#name}}` is not an unreadable
/// document: the harness-selected authored bodies stay, and the latest diff
/// since the last send is still handed to the running turn (`#routesyncsteer`,
/// sdk-dev 2026-12-03, `#adversarial` -> `#adversarial`). A missing or
/// malformed project file still fails closed.
fn prompt_presets_for_observation(
    file: &Path,
    content: &str,
) -> Result<agent_doc_frontmatter::frontmatter::PromptPresets> {
    match agent_doc_frontmatter_io::session::effective_prompt_presets_for_file(content, file) {
        Ok(presets) => Ok(presets),
        Err(err) if is_nested_preset_resolution_error(&err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "steering_preset_resolution_uninterpolated file={} outcome=retained error={} (#routesyncsteer)",
                    file.display(),
                    first_error_line(&format!("{err:#}"))
                ),
            );
            agent_doc_frontmatter_io::session::effective_prompt_presets_uninterpolated_for_file(
                content, file,
            )
        }
        Err(err) => Err(err),
    }
}

fn is_nested_preset_resolution_error(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains("failed to resolve effective macros")
}

fn document_harness(content: &str) -> String {
    agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .and_then(|(fm, _)| fm.agent)
        .map(|agent| agent.trim().to_ascii_lowercase())
        .filter(|agent| !agent.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Observe `file` for `consumer`. Returns `Ok(None)` when there is no active
/// cycle watermark, the cycle closed (hook only), or the document is
/// unchanged; otherwise a report (possibly with zero ready items while edits
/// are still settling).
///
/// Every consumer keeps reporting unsurfaced changes after the cycle closes,
/// in boundary mode, until the next preflight re-seeds (`#closeout-steering`,
/// `#steeringafterclose`).
///
/// When `advance` is false the watermark is not written (a peek).
pub fn observe(file: &Path, consumer: &str, advance: bool) -> Result<Option<SteeringReport>> {
    let policy = if consumer == CONSUMER_HOOK {
        ClosedCyclePolicy::Hook
    } else {
        ClosedCyclePolicy::Boundary
    };
    let Some(mut prepared) = prepare(file, consumer, policy)? else {
        return Ok(None);
    };
    if advance {
        if !crate::status_only_pass_active() {
            prepared.apply_claim_cancellations(file)?;
        }
        prepared.acknowledge(file)?;
    }
    Ok(prepared.report)
}

/// The turn-boundary observation for the in-turn agent channel: unsurfaced
/// steering relative to the hook consumer's watermark (so nothing the hook
/// already delivered repeats), in boundary mode, with no debounce. The caller
/// renders it, emits it, and only then calls
/// [`PreparedObservation::acknowledge`].
pub fn prepare_closeout(file: &Path) -> Result<Option<PreparedObservation>> {
    prepare(file, CONSUMER_HOOK, ClosedCyclePolicy::ForceBoundary)
}

/// What the idle supervisor's steering wake sees (`#steeringwake`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WakeObservation {
    /// Settled steering no agent-facing consumer has surfaced and no worker
    /// has claimed, in document order.
    pub items: Vec<SteeringItem>,
    /// Identity of the whole set: the steering base's cycle plus every item.
    /// Empty when `items` is empty.
    pub fingerprint: String,
    /// Candidates still held by the settle gate.
    pub pending: usize,
    /// When a held candidate can next settle, in ms from now. The supervisor
    /// schedules exactly one re-observation for it instead of polling.
    pub recheck_after_ms: Option<u64>,
}

fn steering_item_identity(item: &SteeringItem) -> String {
    let mut identity = format!(
        "{}:{}:{}",
        item.source.as_str(),
        match item.change {
            core::SteeringChange::Added => "added",
            core::SteeringChange::Edited => "edited",
            core::SteeringChange::Deleted => "deleted",
        },
        core::normalize_queue_text(&item.verbatim)
    );
    if matches!(
        item.source,
        core::SteeringSource::Backlog | core::SteeringSource::Todo
    ) {
        // A replacement attempt may need the same textual edit. Its wake
        // must not reuse the old worker's observation fingerprint.
        identity.push_str(&format!(
            ":{}:{}:{}",
            item.claim_text(),
            item.generation.unwrap_or_default(),
            item.worker_id.as_deref().unwrap_or_default(),
        ));
    }
    identity
}

/// Non-consuming observation for the idle steering wake (`#steeringwake`).
///
/// The same derivation every steering consumer uses ([`prepare`]), read
/// against the agent channel's watermark (the hook consumer, which the
/// turn-boundary report also advances) without advancing it. The `steering`
/// poll watermark is deliberately NOT consulted: a consuming diagnostic read
/// (`agent-doc steering` run by an operator or another agent) must never
/// suppress the wake. The cost is at most one duplicate for a hookless
/// harness that polled an item after closeout; the alternative is loss.
/// Queue items a worker has
/// claimed (`agent-doc queue claim`) are in flight elsewhere and never wake
/// the session. The woken turn receives the items through its normal
/// channels (preflight, the hook, or the boundary report), so the wake itself
/// never consumes steering.
pub fn observe_for_wake(file: &Path) -> Result<WakeObservation> {
    observe_for_wake_with(file, &mut WakeSettleCarry::default())
}

/// Settle evidence the idle steering wake carries between its own observations
/// (`#fixthrashingbackground`).
///
/// The wake reads the hook consumer's watermark without advancing it (it must
/// never consume steering), so the durable watermark never learns when the
/// wake first saw a held candidate. With a live editor attached the document
/// has no edit timestamp either (`document_changed_ms = None`), so the settle
/// gate had no evidence that time had passed at all: every candidate was
/// "first seen now", stayed `Held`, and asked for another re-observation —
/// forever. Each one re-read the full document text through the controller.
/// Observed live 2026-10-12 (haiven-dev): ~30 idle supervisors re-reading
/// every open document roughly every 17 seconds, 6897 of the last 9577
/// `controller_crdt_current_text` reads.
///
/// The carry is plain in-process data the supervisor owns for its lifetime; it
/// is keyed by the watermark's cycle and baseline so a re-seed starts fresh. A
/// supervisor restart forgets it, which costs at most one settle window.
/// Upper bound on the candidates one [`WakeSettleCarry`] remembers.
const WAKE_SETTLE_CARRY_MAX: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WakeSettleCarry {
    identity: Option<(String, String)>,
    pending: BTreeMap<String, core::PendingObservation>,
}

impl WakeSettleCarry {
    /// Candidates the carry holds settle evidence for.
    pub fn tracked(&self) -> usize {
        self.pending.len()
    }

    fn identity_of(watermark: &SteeringWatermark) -> (String, String) {
        (
            watermark.cycle_id.clone(),
            core::content_hash(&watermark.baseline),
        )
    }

    fn merge_into(&self, watermark: &mut SteeringWatermark) {
        if self.identity.as_ref() != Some(&Self::identity_of(watermark)) {
            return;
        }
        for (key, carried) in &self.pending {
            watermark
                .pending
                .entry(key.clone())
                .and_modify(|durable| {
                    // The same version seen earlier by the wake is older
                    // evidence than a later hook observation of it.
                    if durable.content_hash == carried.content_hash
                        && carried.first_seen_ms < durable.first_seen_ms
                    {
                        *durable = carried.clone();
                    }
                })
                .or_insert_with(|| carried.clone());
        }
    }

    fn remember(&mut self, next: Option<&SteeringWatermark>) {
        let Some(next) = next else {
            *self = Self::default();
            return;
        };
        let identity = Self::identity_of(next);
        if self.identity.as_ref() != Some(&identity) {
            *self = Self {
                identity: Some(identity),
                pending: BTreeMap::new(),
            };
        }
        // A candidate that settled leaves `next.pending`, but the wake never
        // advances the durable watermark, so the next observation meets it
        // again. Keep its evidence, or it would be "first seen" — and held —
        // all over again. Bounded by the candidates of one watermark.
        for (key, observation) in &next.pending {
            self.pending
                .entry(key.clone())
                .and_modify(|kept| {
                    if kept.content_hash != observation.content_hash {
                        *kept = observation.clone();
                    }
                })
                .or_insert_with(|| observation.clone());
        }
        if self.pending.len() > WAKE_SETTLE_CARRY_MAX {
            let mut by_age: Vec<(u64, String)> = self
                .pending
                .iter()
                .map(|(key, observation)| (observation.first_seen_ms, key.clone()))
                .collect();
            by_age.sort();
            for (_, key) in by_age
                .into_iter()
                .take(self.pending.len() - WAKE_SETTLE_CARRY_MAX)
            {
                self.pending.remove(&key);
            }
        }
    }
}

/// [`observe_for_wake`] with the supervisor's [`WakeSettleCarry`], so a held
/// candidate settles (or reaches max hold) instead of being re-observed forever.
pub fn observe_for_wake_with(file: &Path, carry: &mut WakeSettleCarry) -> Result<WakeObservation> {
    let hook = prepare_with_gate(
        file,
        CONSUMER_HOOK,
        ClosedCyclePolicy::Boundary,
        false,
        Some(carry),
    )?;
    carry.remember(hook.as_ref().and_then(|prepared| prepared.next.as_ref()));
    let Some(hook_report) = hook.as_ref().and_then(|prepared| prepared.report.clone()) else {
        return Ok(WakeObservation::default());
    };
    let content = std::fs::read_to_string(file).unwrap_or_default();
    let claimed = agent_doc_queue_io::queue_claim::claimed_items_for_content(file, &content);
    // A claimed item is in flight elsewhere, so its ADDITION never wakes the
    // session, nor does a tag/marker-only re-tag (same work identity,
    // `#claimdispatchidentity`). An edit of its substance wakes the
    // coordinator, which forwards it to the owner (`#claimedsteerwake`).
    // For nested work, only an edit of the claimed leaf itself qualifies;
    // edits that turn it into context or add descendants do not transfer the
    // claim to those descendants (`#nestedclaimsteer`).
    let forwards_substance = |item: &SteeringItem| {
        if item.dispatch != core::SteeringDispatch::ForwardToOwner
            || item.change != core::SteeringChange::Edited
        {
            return false;
        }
        let Some(previous) = item.previous.as_deref() else {
            return false;
        };
        if agent_doc_queue::queue_claim::claim_identity(previous)
            != agent_doc_queue::queue_claim::claim_identity(&item.verbatim)
        {
            return true;
        }
        let previous_norm = core::normalize_queue_text(previous);
        let verbatim_norm = core::normalize_queue_text(&item.verbatim);
        previous_norm != verbatim_norm
            && agent_doc_element_queue::subprompts::head_without_subprompts(&previous_norm)
                == agent_doc_element_queue::subprompts::head_without_subprompts(&verbatim_norm)
    };
    let items: Vec<SteeringItem> = hook_report
        .items
        .iter()
        .filter(|item| core::steering_item_reaches_agent(item))
        .filter(|item| {
            // A claimed struck deletion is the wake. The in-flight claim filter
            // would otherwise drop it (`#struckdeletenosteer`).
            item.dispatch == core::SteeringDispatch::DegradedClaimMismatch
                || item.source != core::SteeringSource::Queue
                || forwards_substance(item)
                || !claimed.claims(&item.verbatim)
        })
        .cloned()
        .collect();
    let fingerprint = if items.is_empty() {
        String::new()
    } else {
        let mut basis = hook_report.cycle_id.clone();
        for item in &items {
            basis.push('\n');
            basis.push_str(&steering_item_identity(item));
        }
        core::content_hash(&basis)
    };
    // `#claimsteeringwake`: a claim projection of a row the committed baseline
    // has not absorbed yet is a held queue addition (`pending: 1`, no settled
    // items) until the typing gate's quiet window elapses. The agent channel
    // still sends the settled addition, labelled already claimed. The idle wake
    // must not schedule a recheck for that hold: the recheck is itself a
    // drain edge, so every claim would cost the coordinator a turn even
    // though the settled addition is filtered above. An operator addition
    // held beside it keeps the recheck.
    let claimed_holds = claimed_addition_hold_count(
        hook.as_ref().and_then(|prepared| prepared.next.as_ref()),
        &content,
        &claimed,
    );
    let pending = hook_report.pending.saturating_sub(claimed_holds);
    let recheck_after_ms = if pending == 0 {
        None
    } else {
        hook_report.recheck_after_ms
    };
    Ok(WakeObservation {
        items,
        fingerprint,
        pending,
        recheck_after_ms,
    })
}

/// How many candidates the settle gate is still holding are queue additions
/// a worker has already claimed (`#claimsteeringwake`).
fn claimed_addition_hold_count(
    watermark: Option<&SteeringWatermark>,
    content: &str,
    claimed: &agent_doc_queue::queue_claim::ClaimedQueueItems,
) -> usize {
    let Some(watermark) = watermark else {
        return 0;
    };
    if watermark.pending.is_empty() || claimed.is_empty() {
        return 0;
    }
    let Some(rows) = agent_doc_queue::queue_continuation::live_executable_rows(content) else {
        return 0;
    };
    let mut claimed_add_keys = BTreeSet::new();
    for (raw, lineage) in rows {
        if !claimed.claims(&raw) && !claimed.claims(&lineage) {
            continue;
        }
        let norm = core::normalize_queue_text(&lineage);
        claimed_add_keys.insert(format!("queue:add:{}", core::content_hash(&norm)));
    }
    watermark
        .pending
        .keys()
        .filter(|key| claimed_add_keys.contains(key.as_str()))
        .count()
}

/// Steering an explicit send (`#claimedsteerwake`) handed to the owning
/// turn: the settled-or-not items the agent channel has not surfaced yet,
/// read without consuming (the owning turn's hook, its boundary report, or
/// the idle wake delivers them, `sent=explicit`).
pub fn explicit_send_pending_items(file: &Path) -> Result<Vec<SteeringItem>> {
    Ok(prepare_with_gate(
        file,
        CONSUMER_HOOK,
        ClosedCyclePolicy::Boundary,
        false,
        None,
    )?
    .and_then(|prepared| prepared.report)
    .map(|report| report.items)
    .unwrap_or_default())
}

/// Whether this cycle has steering that the operator explicitly sent and no
/// consumer has accepted yet (`#runsteer`).
///
/// The explicit-send record alone is insufficient: it intentionally persists
/// for the exact document bytes it covered. Pair it with this cycle's pending
/// steering watermark so an interrupt from a later generation cannot reuse an
/// older send to rearm queue dispatch.
pub fn current_cycle_has_pending_explicit_send(file: &Path) -> Result<bool> {
    let Some(root) = project_root(file) else {
        return Ok(false);
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let content = crate::resolve_current_document_content(file, "pending_explicit_send")?;
    let content_hash = core::content_hash(&content);
    let meta = std::fs::metadata(file).with_context(|| format!("stat {}", file.display()))?;
    let editor_attached = agent_doc_crdt_relay_io::crdt_authority_for_file(file).editor_attached();
    let explicit_send_covers_current = load_explicit_send(&conn, file)
        .is_some_and(|send| send.covers(mtime_ms(&meta), &content_hash, editor_attached));
    if !explicit_send_covers_current {
        return Ok(false);
    }
    Ok(!explicit_send_pending_items(file)?.is_empty())
}

/// Document text last handed to a running owner as an explicit-send diff
/// (`#routesyncsteer`). Keyed by the cycle so a new turn does not diff
/// against the previous turn's delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct RouteSyncBaseline {
    cycle_id: String,
    content: String,
}

/// Steering instructions for one explicit send into a running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSyncSteering {
    pub instructions: String,
    /// Classified explicit-send items. Zero when the payload is only the diff.
    pub pending_items: usize,
    pub cycle_id: String,
    /// Authoritative document to record after the pane accepts the paste.
    pub content: String,
    /// False when this diff was folded into a reference already queued for
    /// the running turn. The caller records the baseline and does not Enter.
    pub needs_queue_paste: bool,
}

fn route_sync_baseline_key(file: &Path) -> String {
    state_key("route_sync_baseline", file)
}

fn load_route_sync_baseline(
    conn: &agent_doc_sqlite::state_store::Connection,
    file: &Path,
) -> Option<RouteSyncBaseline> {
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
        conn,
        &route_sync_baseline_key(file),
    )
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str(&raw).ok())
}

/// The latest diff since the last successful explicit send, rendered as
/// harness-neutral steering instructions (`#routesyncsteer`).
///
/// The previous text is the document recorded after the last delivery in this
/// cycle, or the cycle's steering baseline when this is the first send. `None`
/// when that diff is empty and no explicit-send item is waiting.
pub fn prepare_route_sync_steering(file: &Path) -> Result<Option<RouteSyncSteering>> {
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(None);
    }
    let content = crate::resolve_current_document_content(file, "route_sync_steering")?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let watermark = load_watermark(&conn, &state_key("base", file))?;
    let stored = load_route_sync_baseline(&conn, file);
    // Fail closed: an unreadable item set (a timed-out Lazily editor-op
    // provenance read, an unreadable claim ledger) is NOT an empty one. Handing
    // the turn a diff-only payload and then recording it as delivered would
    // advance the baseline past items the agent never saw. Nothing is pasted
    // or recorded; the next send (or the hook's next settle edge) retries.
    let mut items = match explicit_send_pending_items(file) {
        Ok(items) => items,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_sync_steering_items_unreadable file={} outcome=retained error={} (#routesyncsteer)",
                    file.display(),
                    first_error_line(&format!("{err:#}"))
                ),
            );
            return Err(err.context("read the explicit-send steering items"));
        }
    };
    apply_claim_cancellations(file, &mut items)?;
    let (previous, cycle_id) = if let Some(watermark) = watermark {
        let previous = match &stored {
            Some(stored) if stored.cycle_id == watermark.cycle_id => stored.content.clone(),
            _ => watermark.baseline.clone(),
        };
        (Some(previous), watermark.cycle_id)
    } else {
        (None, String::new())
    };
    let diff = previous
        .as_deref()
        .and_then(|previous| agent_doc_diff::unified_diff_from_contents(previous, &content));
    let full_instructions = core::render_route_sync_steering_for_harness(
        &file.display().to_string(),
        diff.as_deref(),
        &items,
        &document_harness(&content),
    );
    let Some(full_instructions) = full_instructions else {
        return Ok(None);
    };
    let staged = agent_doc_controller_io::live_turn_follow_up::stage_live_turn_follow_up(
        file,
        &cycle_id,
        agent_doc_controller::live_turn_follow_up::LiveTurnFollowUpSlot::Steering,
        &full_instructions,
        now_ms(),
    )?;
    Ok(Some(RouteSyncSteering {
        instructions: staged.notice,
        needs_queue_paste: staged.needs_queue_paste,
        pending_items: items.len(),
        cycle_id,
        content,
    }))
}

fn first_error_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or(text)
        .replace('\n', " ")
        .chars()
        .take(240)
        .collect()
}

/// Acknowledge `consumer` past exactly the `delivered` document.
fn acknowledge_delivered(file: &Path, consumer: &str, delivered: &str) -> Result<()> {
    let policy = if consumer == CONSUMER_HOOK {
        ClosedCyclePolicy::Hook
    } else {
        ClosedCyclePolicy::Boundary
    };
    if let Some(prepared) =
        prepare_with_gate_at(file, consumer, policy, true, None, Some(delivered))?
    {
        prepared.acknowledge(file)?;
    }
    Ok(())
}

/// Remember `content` as the last document handed to the running owner, and
/// acknowledge every steering consumer so the same diff is not sent again.
///
/// Every consumer is acknowledged against the delivered `content`, never a
/// later read, so an edit typed after the paste is not absorbed. The baseline
/// advances only after every acknowledgement succeeded: when one fails (for
/// example a timed-out Lazily editor-op provenance read), the baseline and
/// that consumer stay where they were, so the next send re-carries the diff
/// and the consumer re-surfaces its items. Retained, never absorbed.
pub fn record_route_sync_steering_delivered(
    file: &Path,
    cycle_id: &str,
    content: &str,
) -> Result<()> {
    let Some(root) = project_root(file) else {
        return Ok(());
    };
    let mut failed = Vec::new();
    for consumer in [CONSUMER_HOOK, CONSUMER_CLI, CONSUMER_FOLLOW] {
        if let Err(err) = acknowledge_delivered(file, consumer, content) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_sync_steering_ack_failed file={} consumer={consumer} outcome=retained error={} (#routesyncsteer)",
                    file.display(),
                    first_error_line(&format!("{err:#}"))
                ),
            );
            failed.push(format!(
                "{consumer}: {}",
                first_error_line(&format!("{err:#}"))
            ));
        }
    }
    if !failed.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_sync_steering_baseline_retained file={} cycle={cycle_id} failed_consumers={} (#routesyncsteer)",
                file.display(),
                failed.len()
            ),
        );
        anyhow::bail!(
            "steering consumers could not be acknowledged after the send ({}); the baseline was not advanced, so the next send re-carries this diff",
            failed.join("; ")
        );
    }
    let baseline = RouteSyncBaseline {
        cycle_id: cycle_id.to_string(),
        content: content.to_string(),
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &route_sync_baseline_key(file),
        &serde_json::to_string(&baseline)?,
        now_ms(),
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_sync_steering_baseline_recorded file={} cycle={cycle_id} bytes={} (#routesyncsteer)",
            file.display(),
            content.len()
        ),
    );
    Ok(())
}

fn wake_receipt_key(file: &Path) -> String {
    state_key("wake", file)
}

/// The durable receipt of the last steering set a wake was delivered for.
pub fn load_wake_receipt(file: &Path) -> Result<Option<String>> {
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(None);
    }
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
        &conn,
        &wake_receipt_key(file),
    )
}

/// Record that a wake for `fingerprint` was submitted to the owning pane.
pub fn record_wake_receipt(file: &Path, fingerprint: &str, items: usize) -> Result<()> {
    let Some(root) = project_root(file) else {
        return Ok(());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &wake_receipt_key(file),
        fingerprint,
        now_ms(),
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "steering_wake_delivered file={} fingerprint={} items={items} (#steeringwake)",
            file.display(),
            fingerprint.get(..12).unwrap_or(fingerprint),
        ),
    );
    Ok(())
}

/// `#steerinterruptexit`: every settled steering item a committed cycle left
/// unanswered, each with its typed `dispatch`, for the `session-check`
/// `steering pending` status.
///
/// Stateless on purpose: it reads no consumer watermark and writes none, so a
/// repeated `session-check` keeps reporting the same pending steering until a
/// cycle answers it, and the hook / boundary report still deliver each item
/// exactly once through their own watermarks. The base is the committed turn
/// baseline (HEAD when there is no snapshot), observed in boundary mode with no
/// debounce, excluding the closed cycle's own queue bookkeeping. Items the
/// typing gate still holds are omitted; the status line's marker carries them
/// verbatim regardless.
pub fn pending_steering_items(file: &Path, current: &str) -> Vec<SteeringItem> {
    let baseline = agent_doc_snapshot_io::load_document_baseline(file)
        .ok()
        .flatten()
        .or_else(|| agent_doc_git_io::revision::show_head(file).ok().flatten());
    let Some(baseline) = baseline else {
        return Vec::new();
    };
    let base = SteeringWatermark::seed(
        &format!("committed:{}", core::content_hash(&baseline)),
        &baseline,
        None,
        Vec::new(),
    );
    let cycle = agent_doc_cycle_state_io::load_with_closeout_projection(file)
        .ok()
        .flatten();
    let owned = cycle.as_ref().map(binary_owned_ids).unwrap_or_default();
    let deterministic = agent_doc_debounce::edit_settle::DeterministicOnly;
    let ctx = ObserveContext {
        now_ms: now_ms(),
        document_changed_ms: None,
        debounce_ms: 0,
        binary_owned_queue_ids: &owned,
        explicit_send: false,
        max_hold_ms: max_hold_ms_for(file),
        classifier: &deterministic,
        median_pause_ms: None,
    };
    let prompt_presets = prompt_presets_for_observation(file, current).unwrap_or_else(|_| {
        agent_doc_frontmatter::frontmatter::parse(current)
            .map(|(fm, _)| fm.prompt_presets)
            .unwrap_or_default()
    });
    let Ok(cut) = read_claimed_steering_cut(file, current, &base) else {
        return Vec::new();
    };
    let tracked = cut.tracked_edits(&base, current);
    let mut ready = core::observe_with_claimed_tracked_edits(
        &base,
        current,
        &ctx,
        core::ObserveMode::Boundary,
        &prompt_presets,
        &tracked,
    )
    .ready;
    if let Some(cycle) = cycle
        && let Err(err) =
            crate::absorbed_steering::retain_operator_lineage(file, &cycle.cycle_id, &mut ready)
    {
        // This compatibility wrapper cannot return a diagnostic result. Keep
        // the contract fail-closed: surface nothing and leave a durable reason
        // for the next repair/session-check path. Stateless callers do not
        // advance a watermark, so later observations can retry.
        let _ = err;
        ready.clear();
    }
    if let Err(err) = route_claimed_items(file, current, &base, &cut, &mut ready) {
        let _ = err;
        ready.clear();
    }
    crate::absorbed_steering::drop_consumed_read_only(file, &mut ready);
    ready
}

/// Whether `item` came from the exchange (a prompt only an agent cycle can
/// answer), as opposed to queue work the queue drain owns.
pub fn is_exchange_item(item: &SteeringItem) -> bool {
    item.source == core::SteeringSource::Exchange
}

/// Render [`pending_steering_items`] for the `steering pending` status: one
/// block per item, its dispatch and source first, then the work line.
/// A nested leaf's work is `prompt` (the full parent vector, `#promptvector`);
/// `row` is the visible line. `None` when there is nothing settled to list.
pub fn render_pending_steering_items(items: &[SteeringItem]) -> Option<String> {
    let visible: Vec<&SteeringItem> = items
        .iter()
        .filter(|item| core::steering_item_reaches_agent(item))
        .collect();
    if visible.is_empty() {
        return None;
    }
    let mut out = String::new();
    if visible.iter().any(|item| item.vector.is_some()) {
        out.push_str(core::PROMPT_VECTOR_WORK_RULE);
        out.push_str("\n\n");
    }
    for (idx, item) in visible.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "[steering {}/{}] dispatch={} source={} change={}{}{}",
            idx + 1,
            visible.len(),
            item.dispatch.as_str(),
            item.source.as_str(),
            match item.change {
                core::SteeringChange::Added => "added",
                core::SteeringChange::Edited => "edited",
                core::SteeringChange::Deleted => "deleted",
            },
            if item.possibly_partial {
                " possibly_partial=true"
            } else {
                ""
            },
            item.owner
                .as_deref()
                .map(|owner| format!(" owner={owner}"))
                .unwrap_or_default(),
        ));
        out.push_str(&item.render_work_line());
        if let Some(previous) = &item.previous {
            out.push_str(&format!("\nprevious: {previous}"));
        }
        if let Some(tree) = &item.prompt_tree {
            out.push_str(&format!("\n{tree}"));
        }
    }
    Some(out)
}

/// Render a report for the turn-boundary surface.
pub fn render_closeout(report: &SteeringReport) -> Option<String> {
    let loaded = steering_document_content(&report.document);
    core::render_closeout_steering_context_for_harness_in(
        loaded.as_deref(),
        &report.document,
        &report.items,
        report.pending,
        &report.harness,
    )
}

/// Emit unsurfaced steering into the terminal report of `respond` /
/// `write --commit` / post-commit `session-check` (`#closeout-steering`).
///
/// The watermark advances only after `writer` accepted the rendered report.
/// Failures are reported (stderr + ops.log) and never fail the already-
/// committed closeout.
pub fn emit_closeout_steering(file: &Path, writer: &mut impl std::io::Write) {
    emit_closeout_steering_inner(file, writer, false);
}

/// `#sessioncheckread`: the closeout steering block for a status-only
/// `session-check`. Identical report, but a claimed queue-removal
/// cancellation is not applied; when one is pending the watermark is NOT
/// advanced, so the next applying consumer still cancels the claim and
/// delivers the item.
pub fn emit_closeout_steering_status_only(file: &Path, writer: &mut impl std::io::Write) {
    // This is a complete public status transaction, not merely a different
    // acknowledgement policy. Keep every legacy state-store reader and every
    // error diagnostic behind the same intrinsic purity boundary as the main
    // session-check pass.
    crate::with_status_only_transaction(|| {
        emit_closeout_steering_inner(file, writer, true);
    });
}

fn emit_closeout_steering_inner(file: &Path, writer: &mut impl std::io::Write, status_only: bool) {
    let outcome = (|| -> Result<bool> {
        let prepared = if status_only {
            crate::take_status_only_deferred_write();
            crate::with_status_only_pass(|| prepare_closeout(file))?
        } else {
            prepare_closeout(file)?
        };
        let Some(mut prepared) = prepared else {
            return Ok(false);
        };
        if !status_only {
            prepared.apply_claim_cancellations(file)?;
        }
        let rendered = prepared.report.as_ref().and_then(render_closeout);
        if let Some(text) = &rendered {
            writeln!(writer, "{text}").context("write closeout steering report")?;
            writer.flush().context("flush closeout steering report")?;
        }
        if status_only {
            if crate::take_status_only_deferred_write() {
                eprintln!(
                    "[session-check] warn: a claimed queue row was removed; its claim cancellation is pending and `session-check` is read-only, so the steering watermark was not advanced. Run `{}` to apply it.",
                    crate::session_check_heal_command(file),
                );
            }
            return Ok(rendered.is_some());
        }
        prepared.acknowledge(file)?;
        Ok(rendered.is_some())
    })();
    if let Err(err) = outcome {
        eprintln!(
            "[agent-doc] WARNING: closeout steering report failed for {}; run `agent-doc steering {}` to read operator edits made during the turn: {err:#}",
            file.display(),
            file.display()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "midturn_steering_closeout_error file={} error={err:#}",
                file.display()
            ),
        );
    }
}

/// Harness `PostToolUse` payload fields this hook reads. Claude Code and Codex
/// both send `session_id` and `cwd`. Grok loads this hook from the project's
/// Claude-format `.claude/settings.json`; its envelope is camelCase
/// (`sessionId`, `toolName`, ...) and also carries Claude's snake_case
/// `session_id` alias and the same `cwd`, so the same fields parse. No serde
/// alias is declared for `sessionId`: Grok sends both spellings, and an alias
/// would reject that envelope as a duplicate field.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PostToolUseInput {
    pub session_id: String,
    pub cwd: String,
    /// Claude Code sets `agent_id` (and `agent_type`) only when the tool call
    /// ran inside a subagent; the parent's calls carry neither. Subagents
    /// share the parent's `session_id`, so without this the coordinator's
    /// steering leaked into (and was consumed by) its subagents' tool calls.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Grok's subagent identity: present on events fired inside a subagent's
    /// session, absent in the main session (it sends no `agent_id`).
    #[serde(default, rename = "subagentType")]
    pub subagent_type: Option<String>,
    /// Structured focus id, when the caller already has one.
    ///
    /// Absent on today's harness envelopes. A `#` token in `tool_input` is
    /// not this field and is not read.
    #[serde(default)]
    pub focus_task_id: Option<String>,
}

impl PostToolUseInput {
    /// The tool call ran inside a subagent, not the turn that owns the
    /// document (`#steerowneronly`).
    pub fn is_subagent(&self) -> bool {
        [self.agent_id.as_deref(), self.subagent_type.as_deref()]
            .into_iter()
            .flatten()
            .any(|id| !id.trim().is_empty())
    }

    /// Structured focus id already on the payload. Tool-command text is not
    /// evidence, so a `#` token there is not returned.
    pub fn structured_focus_id(&self) -> Option<&str> {
        self.focus_task_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }
}

/// Resolve the document this harness session is driving, from the binding
/// the `UserPromptSubmit` hook recorded.
pub fn session_document(input: &PostToolUseInput) -> Result<Option<PathBuf>> {
    let roots = agent_doc_codex_hook_io::project_roots_for(Path::new(&input.cwd));
    if roots.is_empty() {
        return Ok(None);
    }
    if !roots
        .iter()
        .any(|root| agent_doc_sqlite::state_store::state_db_path(root).exists())
    {
        return Ok(None);
    }
    let Some((_, state)) = agent_doc_codex_hook_io::load_state_any(&roots, &input.session_id)?
    else {
        return Ok(None);
    };
    if state.preflight_admitted == Some(false) {
        return Ok(None);
    }
    let doc = PathBuf::from(&state.doc_path);
    Ok(doc.is_file().then_some(doc))
}

/// The hook envelope Claude Code, Codex, and Grok inject into the running
/// turn: `hookSpecificOutput.hookEventName = "PostToolUse"` plus
/// `additionalContext`, which each delivers next to the tool result.
pub fn post_tool_use_output(context: &str) -> serde_json::Value {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": context,
        }
    })
}

fn render_status_sync_checkpoint(
    file: &Path,
    content: &str,
    directive: &agent_doc_document::status_projection::StatusSyncDirective,
) -> String {
    let mode = match directive.mode {
        agent_doc_document::status_projection::StatusSyncMode::Additive => "additive",
        agent_doc_document::status_projection::StatusSyncMode::Replace => "replace",
    };
    format!(
        "{STATUS_SYNC_CHECKPOINT_MARKER}\n\
         Re-evaluate the persistent `agent:status` instruction now: {}\n\
         Mode: `{mode}`. If its answer changed, run `agent-doc status set '{}' --text \
         \"<current result>\"` during this turn, passing only the result: agent-doc owns \
         the `<!-- status:sync -->` markers. That focused command does not capture, \
         seal, or commit the active response cycle. If the answer did not change, \
         continue without writing. This reminder is additive to any steering context \
         above.{}",
        directive.instruction,
        file.display(),
        status_sync_evidence_suffix(file, content),
    )
}

/// `#statuspatchdrop` (c): the current managed payload, so the checkpoint is
/// answered by comparing against the document, never from memory.
///
/// `#statussyncrevert`: when the block no longer holds the latest synced value
/// (an editor undo or hand edit), the suffix also demands the re-sync.
fn status_sync_evidence_suffix(file: &Path, content: &str) -> String {
    let synced = agent_doc_snapshot_io::load_status_sync_synced_payload(file)
        .ok()
        .flatten();
    if let Some(revert) =
        agent_doc_document::status_projection::status_sync_revert(content, synced.as_deref())
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "status_sync_operator_revert_detected file={} source=midturn_checkpoint document_payload_hash={} synced_payload_hash={} action=demand_resync (#statussyncrevert)",
                file.display(),
                revert.document_payload_hash,
                revert.synced_payload_hash,
            ),
        );
    }
    agent_doc_document::status_projection::render_status_sync_checkpoint_evidence_with_synced(
        content,
        synced.as_deref(),
    )
    .map(|evidence| format!("\n{evidence}"))
    .unwrap_or_default()
}

/// Return the periodic status-sync reminder for an open owner turn.
///
/// The hook is intentionally an observation/checkpoint surface, never a second
/// document writer: resolving an arbitrary synchronization instruction requires
/// the active agent. It publishes the completed tool boundary into the live
/// controller's Lazily graph; the controller-owned Computed derives and consumes
/// the due edge. The one-shot hook neither polls nor arbitrates through SQLite.
fn status_sync_checkpoint_with_content(
    file: &Path,
    cycle: &agent_doc_cycle_state_io::CycleState,
    content: &str,
    observed_at_ms: u64,
    observe_boundary: impl FnOnce(
        &Path,
        &Path,
        &agent_doc_controller_io::project_controller::StatusSyncCheckpointObservation,
    ) -> Result<bool>,
) -> Result<Option<String>> {
    if !cycle_accepts_steering(cycle, &cycle.cycle_id) {
        return Ok(None);
    }
    let directive = agent_doc_document::status_projection::status_sync_directive(content)?;
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    let cycle_started_at_ms = cycle
        .cycle_id
        .strip_prefix("cycle-")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| cycle.started_at.saturating_mul(1_000));
    let interval_ms = directive
        .as_ref()
        .and_then(|directive| directive.interval_ms);
    let due = observe_boundary(
        &root,
        file,
        &agent_doc_controller_io::project_controller::StatusSyncCheckpointObservation {
            cycle_id: cycle.cycle_id.clone(),
            cycle_started_at_ms,
            interval_ms,
            observed_at_ms,
        },
    )?;
    if !due {
        return Ok(None);
    }
    let directive =
        directive.context("controller returned a due edge for a disarmed status sync")?;
    let interval_ms = directive
        .interval_ms
        .context("controller returned a due edge without a status-sync interval")?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "status_sync_checkpoint_surfaced file={} cycle={} observed_at_ms={} interval_ms={}",
            file.display(),
            cycle.cycle_id,
            observed_at_ms,
            interval_ms,
        ),
    );
    Ok(Some(render_status_sync_checkpoint(
        file, content, &directive,
    )))
}

/// `project_runtime_state` key prefix of the last surfaced pool refill.
const SUBAGENT_POOL_REFILL_KEY_PREFIX: &str = "subagent_pool_refill";
/// Per-head surface clocks for that refill, plus the report identities last
/// shown with them. A document edit that does not add a dispatch head must
/// not replace the clocks with "now". A new report-owed worker still surfaces.
const SUBAGENT_POOL_REFILL_HEADS_PREFIX: &str = "subagent_pool_refill_heads";

/// `#offeredheadnudge`: an unchanged refill that still owes dispatch (an
/// unstarted claim or a free-slot head) is surfaced again after 90 seconds
/// of no claim progress. Not 5 minutes, and not the 5-second idle-watch
/// maintenance tick: that tick interrupts a coordinator that is still
/// finishing the task. haiven-dev `tasks/sdk/sdk-dev.md`, 2026-11-23: the
/// coordinator saw five free-slot heads once at 08:35Z, then spent 30 minutes
/// in ten-minute foreground waits; each wait's PostToolUse found the same
/// fingerprint and stayed silent. 2026-12-14: a Grok coordinator deliberated
/// for two hours after the offer. The same window is the hookless paste.
/// A refill with only heartbeats or owed reports stays once-per-change.
/// A claim, brief, or start that is still in progress is not re-prompted.
/// Compaction pauses the same window: the nudge is not sent while it runs,
/// and when it finishes the 90 seconds start from zero.
const SUBAGENT_POOL_REFILL_RESURFACE_MS: u64 =
    agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS * 1_000;

/// The surfaced-refill record: the fingerprint and when it was surfaced.
fn subagent_pool_refill_record(fingerprint: &str, surfaced_at_ms: u64) -> String {
    format!("{fingerprint}@{surfaced_at_ms}")
}

/// `(fingerprint, surfaced_at_ms)` of a stored record. A record written
/// before `#subagentworkpool` has no time and reads as surfaced at 0.
fn parse_subagent_pool_refill_record(record: &str) -> (&str, u64) {
    match record.rsplit_once('@') {
        Some((fingerprint, at)) => match at.parse::<u64>() {
            Ok(at) => (fingerprint, at),
            Err(_) => (record, 0),
        },
        None => (record, 0),
    }
}

/// Stable fingerprint of what a refill asks the coordinator to do, so the
/// PostToolUse hook surfaces each distinct refill once instead of after every
/// tool call.
fn subagent_pool_refill_fingerprint(refill: &agent_doc_queue::subagent_pool::PoolRefill) -> String {
    let mut parts = Vec::new();
    for entry in &refill.unstarted {
        parts.push(format!("u:{}:{}", entry.generation, entry.item));
    }
    for entry in &refill.refresh_due {
        parts.push(format!(
            "r:{}:{}:{}:{}",
            entry.generation, entry.last_heartbeat_secs, entry.expired, entry.item
        ));
    }
    for head in &refill.next_heads {
        parts.push(format!("n:{}", head.item));
    }
    // `#finishedheadrefill`: each finished worker owed a report is surfaced once.
    for entry in &refill.report_owed {
        parts.push(format!("o:{}:{}", entry.generation, entry.item));
    }
    // `#interimhandback`: a worker that resumed and ended on a new interim
    // note owes a new continue, so the note is part of the identity.
    for entry in refill.continue_owed() {
        parts.push(format!(
            "c:{}:{}:{}",
            entry.generation,
            entry.item,
            agent_doc_hash::content_hash(&entry.hand_back_excerpt)
        ));
    }
    if let Some(block) = &refill.quota_refill_block {
        parts.push(format!(
            "q:{}:{}",
            block.harness.as_deref().unwrap_or("-"),
            block.reason
        ));
    }
    agent_doc_hash::content_hash(&parts.join("\n"))
}

/// Identities of workers that owe `queue report-complete`. A continue is also
/// a dispatch head; this set is what `#finishedheadrefill` must show even
/// when the claim-and-dispatch heads did not change.
fn report_surface_ids(
    refill: &agent_doc_queue::subagent_pool::PoolRefill,
) -> std::collections::BTreeSet<String> {
    refill
        .report_owed
        .iter()
        .map(|entry| format!("o:{}:{}", entry.generation, entry.item))
        .collect()
}

/// Dispatch-head clocks and the report identities stored with them.
///
/// A bare clock map (the first cut of this key) has no `clocks` field. Those
/// clocks still count; the report set starts empty so the next report surfaces.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SurfacedDispatchHeads {
    #[serde(default)]
    clocks: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    reports: std::collections::BTreeSet<String>,
}

fn load_surfaced_dispatch_heads(raw: &str) -> SurfacedDispatchHeads {
    serde_json::from_str::<SurfacedDispatchHeads>(raw)
        .ok()
        .filter(|_| raw.contains("\"clocks\"") || raw.contains("\"reports\""))
        .or_else(|| {
            serde_json::from_str::<std::collections::BTreeMap<String, u64>>(raw)
                .ok()
                .map(|clocks| SurfacedDispatchHeads {
                    clocks,
                    reports: std::collections::BTreeSet::new(),
                })
        })
        .unwrap_or_default()
}

/// Earliest clock that covers every current dispatch head.
///
/// `None` when a head has no clock yet. The caller then uses the aggregate
/// fingerprint time, which is the record written before per-head clocks.
fn oldest_dispatch_clock(
    debt_ids: &[String],
    clocks: &std::collections::BTreeMap<String, u64>,
) -> Option<u64> {
    if debt_ids.is_empty() || debt_ids.iter().any(|id| !clocks.contains_key(id)) {
        return None;
    }
    debt_ids
        .iter()
        .filter_map(|id| clocks.get(id).copied())
        .min()
}

/// Mid-turn work-pool refill (`#subagentworkpool`): while the owner turn is
/// open, a slot freed by a worker report, release, loss, or freeze (or a
/// claimed head still owed its spawn, or a worker heartbeat coming due before
/// its claim expires) is surfaced in the PostToolUse context with the exact
/// commands, once per distinct refill.
fn subagent_pool_checkpoint_with_content(
    file: &Path,
    cycle: &agent_doc_cycle_state_io::CycleState,
    content: &str,
    observed_at_ms: u64,
) -> Result<Option<String>> {
    // A captured cycle no longer accepts steering, but the harness turn can
    // still be waiting on workers. New heads added then used to stay silent
    // until the next report-complete (infra.md, 2026-11-10). Dispatch debt is
    // surfaced anyway. Heartbeat-only refills stay on the idle wake.
    let accepts = cycle_accepts_steering(cycle, &cycle.cycle_id);
    if !agent_doc_queue_io::subagent_dispatch::queue_subagent_dispatch_enabled_for_content(
        file, content,
    )? {
        return Ok(None);
    }
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    let trigger = if accepts {
        agent_doc_queue::subagent_pool::PoolRefillTrigger::Plan
    } else {
        agent_doc_queue::subagent_pool::PoolRefillTrigger::RunningTurn
    };
    let refill =
        agent_doc_queue_io::subagent_pool::pool_refill_for_content(file, content, trigger)?;
    // `#interimhandback`: a worker that ended on an interim note is continued
    // during the turn, so its continue is surfaced like dispatch debt.
    let dispatch_now = !refill.unstarted.is_empty()
        || !refill.next_heads.is_empty()
        || refill.continue_owed().next().is_some();
    if !accepts && !dispatch_now {
        return Ok(None);
    }
    let key = format!(
        "{SUBAGENT_POOL_REFILL_KEY_PREFIX}:{}",
        agent_doc_hash::content_hash(&canonical_document(file)?)
    );
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    if !refill.is_actionable() {
        agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        return Ok(None);
    }
    let fingerprint = subagent_pool_refill_fingerprint(&refill);
    let debt_ids = refill.dispatch_debt_ids();
    let compaction =
        agent_doc_controller_io::compaction_pause::observe(file, observed_at_ms / 1_000);
    // A compacting harness is not stalled. Do not record a surface during
    // the pause: the clock starts when compaction finishes.
    if compaction.in_progress {
        return Ok(None);
    }
    let heads_key = format!(
        "{SUBAGENT_POOL_REFILL_HEADS_PREFIX}:{}",
        agent_doc_hash::content_hash(&canonical_document(file)?)
    );
    let stored_heads =
        agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &heads_key)?
            .map(|raw| load_surfaced_dispatch_heads(&raw))
            .unwrap_or_default();
    let head_clocks = &stored_heads.clocks;
    let report_ids = report_surface_ids(&refill);
    let mut resurfaced = false;
    // A new head set, or the 90-second nudge, starts the claim clocks over.
    // A report that arrives inside the window does not.
    let mut reset_clocks = true;
    if let Some(record) =
        agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?
    {
        let (previous, surfaced_at_ms) = parse_subagent_pool_refill_record(&record);
        let step_in_progress = agent_doc_controller_io::dispatch_step::dispatch_step_in_progress(
            file,
            observed_at_ms / 1_000,
        );
        let reports_changed = report_ids != stored_heads.reports;
        let unseen = !debt_ids.is_empty()
            && agent_doc_controller::pool_running_turn::dispatch_head_set_changed(
                &debt_ids,
                head_clocks,
            );
        let window_anchor = oldest_dispatch_clock(&debt_ids, head_clocks).unwrap_or(surfaced_at_ms);
        if previous == fingerprint {
            // `#offeredheadnudge`: unclaimed free-slot heads are not a refill
            // the coordinator has handled. Surface them again after 90 seconds
            // of no claim progress, not on the 5-second idle-watch tick, and
            // not while claim, brief, or start is still in progress. Time
            // spent compacting does not count; the window restarts at the end.
            // The anchor is the dispatch-head clocks, not this record's
            // timestamp: a report surfaced inside the window must not move it.
            let quiet = agent_doc_controller::pool_running_turn::offered_head_resurface_is_quiet(
                dispatch_now,
                observed_at_ms,
                window_anchor,
                false,
                compaction.finished_at_secs,
                SUBAGENT_POOL_REFILL_RESURFACE_MS,
            );
            if quiet || step_in_progress {
                return Ok(None);
            }
            resurfaced = true;
        } else if dispatch_now && !debt_ids.is_empty() && !unseen && !reports_changed {
            // The fingerprint moved without a new dispatch head or a new
            // report. A document edit, heartbeat, or quota note must not reset
            // the claim clocks or surface again inside the window. A head that
            // was added or removed is not this branch: it surfaces below.
            if agent_doc_controller::pool_running_turn::unchanged_dispatch_heads_are_quiet(
                false,
                window_anchor,
                observed_at_ms,
                compaction.finished_at_secs,
                step_in_progress,
                SUBAGENT_POOL_REFILL_RESURFACE_MS,
            ) {
                return Ok(None);
            }
            resurfaced = true;
        } else if dispatch_now && !debt_ids.is_empty() && !unseen && reports_changed {
            // `#finishedheadrefill`: the report is not a dispatch head. Show it
            // now. Keep the claim clocks unless the 90-second nudge is also
            // due, so the report does not restart that retry.
            let nudge_due =
                !agent_doc_controller::pool_running_turn::unchanged_dispatch_heads_are_quiet(
                    false,
                    window_anchor,
                    observed_at_ms,
                    compaction.finished_at_secs,
                    step_in_progress,
                    SUBAGENT_POOL_REFILL_RESURFACE_MS,
                );
            if nudge_due {
                resurfaced = true;
            } else {
                reset_clocks = false;
            }
        }
    }
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &key,
        &subagent_pool_refill_record(&fingerprint, observed_at_ms),
        observed_at_ms,
    )?;
    let mut next_clocks = std::collections::BTreeMap::new();
    for id in &debt_ids {
        let at = if reset_clocks {
            observed_at_ms
        } else {
            head_clocks.get(id).copied().unwrap_or(observed_at_ms)
        };
        next_clocks.insert(id.clone(), at);
    }
    let stored = SurfacedDispatchHeads {
        clocks: next_clocks,
        reports: report_ids,
    };
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &heads_key,
        &serde_json::to_string(&stored)?,
        observed_at_ms,
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "subagent_pool_refill_surfaced file={} cycle={} unstarted={} refresh_due={} next_heads={} report_owed={} resurfaced={} (#subagentworkpool)",
            file.display(),
            cycle.cycle_id,
            refill.unstarted.len(),
            refill.refresh_due.len(),
            refill.next_heads.len(),
            refill.report_owed.len(),
            u8::from(resurfaced),
        ),
    );
    Ok(refill.render())
}

#[cfg(test)]
fn subagent_pool_checkpoint(file: &Path, observed_at_ms: u64) -> Result<Option<String>> {
    let Some(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    let content = crate::resolve_current_document_content(file, "subagent_pool_checkpoint")?;
    subagent_pool_checkpoint_with_content(file, &cycle, &content, observed_at_ms)
}

/// `project_runtime_state` key prefix of the last surfaced reported closeout.
const REPORTED_CLOSEOUT_MIDTURN_KEY_PREFIX: &str = "reported_closeout_midturn";

fn render_reported_closeout_midturn(commands: &[String]) -> String {
    let mut out = format!(
        "{REPORTED_CLOSEOUT_MIDTURN_MARKER}\n\
         Complete every listed reported (`☑️`) row in this step, before other long work and before this turn ends. \
         Do not batch them for Stop. A claimed head that still has no worker is still spawned first; \
         that spawn does not postpone these closeouts until the turn ends. \
         Independent heads stay dispatchable. Stop remains the backstop while any listed row is still open.\n"
    );
    for (index, command) in commands.iter().enumerate() {
        out.push_str(&format!("\n{}. {command}", index + 1));
    }
    out
}

/// Mid-turn reported closeout (`#reportedmidturn`).
///
/// While the document cycle is open, every live reported obligation whose
/// `required_commands` is non-empty is rendered once per consumer per distinct
/// set. A committed or abandoned cycle, or no cycle, stays silent: the idle
/// supervisor and Stop own that debt. `record` is false for `--peek`.
/// `AwaitingOperator` obligations contribute no commands and stay quiet.
pub fn reported_closeout_midturn_checkpoint(
    file: &Path,
    consumer: &str,
    record: bool,
) -> Result<Option<String>> {
    let Some(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    let content = crate::resolve_current_document_content(file, "reported_closeout_midturn")?;
    reported_closeout_midturn_checkpoint_with_content(file, &cycle, &content, consumer, record)
}

fn reported_closeout_midturn_checkpoint_with_content(
    file: &Path,
    cycle: &agent_doc_cycle_state_io::CycleState,
    content: &str,
    consumer: &str,
    record: bool,
) -> Result<Option<String>> {
    if !cycle.phase.is_open() {
        return Ok(None);
    }
    let obligations =
        agent_doc_queue_io::queue_claim::reported_closeout_obligations_for_content(file, content)?;
    let commands: Vec<String> = obligations
        .iter()
        .flat_map(|obligation| obligation.required_commands())
        .collect();
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    let key = format!(
        "{REPORTED_CLOSEOUT_MIDTURN_KEY_PREFIX}:{consumer}:{}",
        agent_doc_hash::content_hash(&canonical_document(file)?)
    );
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    if commands.is_empty() {
        if record {
            agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        }
        return Ok(None);
    }
    let fingerprint = format!(
        "{}\n{}",
        cycle.cycle_id,
        agent_doc_hash::content_hash(&commands.join("\n"))
    );
    if record
        && agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)?
            .as_deref()
            == Some(fingerprint.as_str())
    {
        return Ok(None);
    }
    if record {
        agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
            &conn,
            &key,
            &fingerprint,
            now_ms(),
        )?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "reported_closeout_midturn_surfaced file={} cycle={} consumer={} rows={} (#reportedmidturn)",
                file.display(),
                cycle.cycle_id,
                consumer,
                commands.len(),
            ),
        );
    }
    Ok(Some(render_reported_closeout_midturn(&commands)))
}

/// Surface a due `agent:place` during an open owner turn.
///
/// A changed needs-write fingerprint, a sync revert, or an elapsed `interval`
/// publishes one checkpoint. `mode=sync` without `interval` stays on preflight
/// and Stop. The hook never writes the answer.
fn place_checkpoint_with_content(
    file: &Path,
    cycle: &agent_doc_cycle_state_io::CycleState,
    content: &str,
    observed_at_ms: u64,
) -> Result<Option<String>> {
    if !cycle_accepts_steering(cycle, &cycle.cycle_id) {
        return Ok(None);
    }
    let answers = match agent_doc_snapshot_io::load_place_answers(file) {
        Ok(answers) => answers,
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "place_answers_read_failed file={} source=midturn error={error:#}",
                    file.display()
                ),
            );
            BTreeMap::new()
        }
    };
    let assessment = match agent_doc_document::place::assess(content, &answers) {
        Ok(assessment) => assessment,
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "place_checkpoint_skipped file={} error={error}",
                    file.display()
                ),
            );
            return Ok(None);
        }
    };
    if !assessment.seed.is_empty() {
        let updates = assessment
            .seed
            .iter()
            .map(|seed| {
                (
                    seed.id.clone(),
                    agent_doc_document::place::PlaceAnswer {
                        prompt_hash: seed.prompt_hash.clone(),
                        output: seed.output.clone(),
                    },
                )
            })
            .collect();
        if let Err(error) = agent_doc_snapshot_io::record_place_answers(file, &updates) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "place_seed_record_failed file={} source=midturn error={error:#}",
                    file.display()
                ),
            );
        }
    }
    let fingerprint = assessment.needs_write_fingerprint();
    let last = agent_doc_snapshot_io::load_place_checkpoint(file)
        .ok()
        .flatten();
    let unseen_write = assessment.needs_turn()
        && last.as_ref().map(|(seen, _)| seen.as_str()) != Some(fingerprint.as_str());
    let nonempty_sync = assessment.contracts.iter().any(|contract| {
        contract.mode == agent_doc_document::place::PlaceMode::Sync
            && !contract.prompt.trim().is_empty()
    });
    let interval_due = nonempty_sync
        && assessment.sync_interval_ms().is_some_and(|interval_ms| {
            let interval_ms = interval_ms.max(agent_doc_document::place::MIN_INTERVAL_MS);
            let cycle_started_at_ms = cycle
                .cycle_id
                .strip_prefix("cycle-")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or_else(|| cycle.started_at.saturating_mul(1_000));
            let anchor = last
                .as_ref()
                .map(|(_, at_ms)| *at_ms)
                .unwrap_or(cycle_started_at_ms);
            observed_at_ms.saturating_sub(anchor) >= interval_ms
        });
    if !unseen_write && !interval_due {
        return Ok(None);
    }
    let contracts: Vec<_> = assessment
        .visible()
        .into_iter()
        .filter(|contract| !contract.prompt.trim().is_empty())
        .collect();
    if contracts.is_empty() {
        return Ok(None);
    }
    let mark = if fingerprint.is_empty() {
        format!("sync:{}", assessment.sync_interval_ms().unwrap_or(0))
    } else {
        fingerprint
    };
    if let Err(error) = agent_doc_snapshot_io::record_place_checkpoint(file, &mark, observed_at_ms)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "place_checkpoint_record_failed file={} error={error:#}",
                file.display()
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "place_checkpoint_surfaced file={} cycle={} observed_at_ms={}",
            file.display(),
            cycle.cycle_id,
            observed_at_ms,
        ),
    );
    Ok(Some(agent_doc_document::place::render_checkpoint(
        &file.display().to_string(),
        &contracts,
        "[agent-doc] inline place checkpoint",
    )))
}

fn post_tool_use_response_at_with_checkpoint(
    payload: &str,
    observed_at_ms: u64,
    checkpoint: impl FnOnce(
        &Path,
        &agent_doc_cycle_state_io::CycleState,
        &str,
        u64,
    ) -> Result<Option<String>>,
) -> Result<Option<serde_json::Value>> {
    post_tool_use_response_at_with_checkpoint_and_budget(
        payload,
        observed_at_ms,
        checkpoint,
        || false,
    )
}

fn post_tool_use_response_at_with_checkpoint_and_budget(
    payload: &str,
    observed_at_ms: u64,
    checkpoint: impl FnOnce(
        &Path,
        &agent_doc_cycle_state_io::CycleState,
        &str,
        u64,
    ) -> Result<Option<String>>,
    mut budget_exhausted: impl FnMut() -> bool,
) -> Result<Option<serde_json::Value>> {
    let input: PostToolUseInput =
        serde_json::from_str(payload).context("parse PostToolUse payload")?;
    // `#steerowneronly`: steering and persistent status checkpoints belong to
    // the turn that owns the document. A subagent's tool call advances neither.
    if input.is_subagent() {
        return Ok(None);
    }
    let Some(file) = session_document(&input)? else {
        return Ok(None);
    };
    // All owner checkpoints observe the same document. Reuse the existing
    // revision-aware projection for this tool boundary; a new editor revision
    // or a locked claim-cancellation write still forces a fresh authority read.
    let focus_task_id = input.structured_focus_id().map(str::to_string);
    crate::with_current_document_pass(|| {
        post_tool_use_document_response(
            &file,
            observed_at_ms,
            checkpoint,
            &mut budget_exhausted,
            focus_task_id.as_deref(),
        )
    })
}

const POST_TOOL_USE_IN_PROGRESS_MARKER: &str = "#posttooluseinprogress";

fn post_tool_use_in_progress_context(file: &Path) -> String {
    format!(
        "[agent-doc] mid-turn checkpoint is in progress ({POST_TOOL_USE_IN_PROGRESS_MARKER}) for {}. \
         The route-owned supervisor retains the authoritative work and will wake or re-enter this \
         session when it settles; its supervisor diagnostic will surface a failed or stalled \
         continuation. Do not start a duplicate checkpoint.",
        file.display(),
    )
}

fn finish_post_tool_use_contexts(contexts: &[String]) -> Option<serde_json::Value> {
    (!contexts.is_empty()).then(|| post_tool_use_output(&contexts.join("\n\n")))
}

fn finish_post_tool_use_with_notice(
    mut contexts: Vec<String>,
    low_priority_notice: Option<&str>,
) -> Option<serde_json::Value> {
    if let Some(notice) = low_priority_notice {
        contexts.push(notice.to_string());
    }
    finish_post_tool_use_contexts(&contexts)
}

fn post_tool_use_document_response(
    file: &Path,
    observed_at_ms: u64,
    checkpoint: impl FnOnce(
        &Path,
        &agent_doc_cycle_state_io::CycleState,
        &str,
        u64,
    ) -> Result<Option<String>>,
    budget_exhausted: &mut impl FnMut() -> bool,
    focus_task_id: Option<&str>,
) -> Result<Option<serde_json::Value>> {
    let mut contexts = Vec::new();
    let mut low_priority_notice = None;
    if budget_exhausted() {
        contexts.push(post_tool_use_in_progress_context(file));
        return Ok(finish_post_tool_use_with_notice(
            contexts,
            low_priority_notice.as_deref(),
        ));
    }
    let prepared = match prepare(file, CONSUMER_HOOK, ClosedCyclePolicy::Hook) {
        Ok(prepared) => prepared,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_hook_error file={} error={err:#}",
                    file.display()
                ),
            );
            if budget_exhausted() {
                contexts.push(post_tool_use_in_progress_context(file));
                return Ok(finish_post_tool_use_with_notice(
                    contexts,
                    low_priority_notice.as_deref(),
                ));
            }
            return Err(err);
        }
    };
    let mut shared_content = None;
    if let Some(mut prepared) = prepared {
        let cancellations = prepared.apply_claim_cancellations(file)?;
        if cancellations == 0 {
            shared_content.clone_from(&prepared.observed_content);
        }
        low_priority_notice = prepared
            .report
            .as_ref()
            .and_then(|report| report.low_priority_notice.clone());
        // `#steeringstale`: bind the token to the cycle `--token`
        // checks, never to a fallback watermark's `committed:` id.
        let cycle_id = prepared
            .token_cycle_id
            .clone()
            .or_else(|| {
                prepared
                    .report
                    .as_ref()
                    .map(|report| report.cycle_id.clone())
            })
            .unwrap_or_default();
        let context = prepared
            .report
            .as_ref()
            .and_then(SteeringReport::render)
            .map(|payload| issue_steering_surrogate_at(file, &cycle_id, &payload, observed_at_ms))
            .transpose()?;
        if let Some(notice) = low_priority_notice.as_deref() {
            // Fold failure must not acknowledge: the watermark would drop a
            // notice the unpasted token never stored (`#struckdeletelowpri`).
            agent_doc_controller_io::live_turn_follow_up::fold_unpasted_live_turn_notice(
                file,
                &cycle_id,
                notice,
                observed_at_ms,
            )?;
        }
        // Persist only after the full payload is durably retrievable. A failed
        // issue leaves the hook watermark untouched, so the next tool event
        // can retry without losing operator intent.
        prepared.acknowledge(file)?;
        if let Some(context) = context {
            contexts.push(context);
        }
    }
    if budget_exhausted() {
        contexts.push(post_tool_use_in_progress_context(file));
        return Ok(finish_post_tool_use_with_notice(
            contexts,
            low_priority_notice.as_deref(),
        ));
    }
    // All remaining owner checkpoints consume one cycle snapshot and one
    // authoritative document cut. Before this shared cut, a 600KB live
    // document paid four extra controller revision RPCs and four full-text
    // clones at every tool boundary.
    let Some(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(finish_post_tool_use_with_notice(
            contexts,
            low_priority_notice.as_deref(),
        ));
    };
    let content = match shared_content {
        Some(content) => content,
        None => match crate::resolve_current_document_content(file, "post_tool_use_checkpoints") {
            Ok(content) => content,
            Err(err) if budget_exhausted() => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "post_tool_use_checkpoint_in_progress file={} error={err:#} ({POST_TOOL_USE_IN_PROGRESS_MARKER})",
                        file.display(),
                    ),
                );
                contexts.push(post_tool_use_in_progress_context(file));
                return Ok(finish_post_tool_use_with_notice(
                    contexts,
                    low_priority_notice.as_deref(),
                ));
            }
            Err(err) => return Err(err),
        },
    };
    match checkpoint(file, &cycle, &content, observed_at_ms) {
        Ok(Some(context)) => contexts.push(context),
        Ok(None) => {}
        Err(err) => {
            // A checkpoint reminder must never steal already-derived steering
            // or fail the parent tool call. Leave a durable diagnostic and keep
            // the existing PostToolUse output intact.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "status_sync_checkpoint_error file={} error={err:#}",
                    file.display()
                ),
            );
            eprintln!(
                "[agent-doc] status-sync checkpoint skipped for {}: {err:#}",
                file.display()
            );
        }
    }
    if budget_exhausted() {
        contexts.push(post_tool_use_in_progress_context(file));
        return Ok(finish_post_tool_use_with_notice(
            contexts,
            low_priority_notice.as_deref(),
        ));
    }
    match place_checkpoint_with_content(file, &cycle, &content, observed_at_ms) {
        Ok(Some(context)) => contexts.push(context),
        Ok(None) => {}
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "place_checkpoint_error file={} error={err:#}",
                    file.display()
                ),
            );
            eprintln!(
                "[agent-doc] place checkpoint skipped for {}: {err:#}",
                file.display()
            );
        }
    }
    if budget_exhausted() {
        contexts.push(post_tool_use_in_progress_context(file));
        return Ok(finish_post_tool_use_with_notice(
            contexts,
            low_priority_notice.as_deref(),
        ));
    }
    match subagent_pool_checkpoint_with_content(file, &cycle, &content, observed_at_ms) {
        Ok(Some(context)) => contexts.push(context),
        Ok(None) => {}
        Err(err) => {
            // A pool reminder must never steal steering or fail the tool call.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "subagent_pool_checkpoint_error file={} error={err:#}",
                    file.display()
                ),
            );
        }
    }
    // `#agentbehaviorcontract`: a tool call is progress. Enforcement is extra
    // context only when a check failed, and it must not fail the tool call.
    if let Some(context) =
        crate::behavior_contract::tool_boundary_notice(file, &cycle, focus_task_id, None, None)
    {
        contexts.push(context);
    }
    if budget_exhausted() {
        contexts.push(post_tool_use_in_progress_context(file));
        return Ok(finish_post_tool_use_with_notice(
            contexts,
            low_priority_notice.as_deref(),
        ));
    }
    match reported_closeout_midturn_checkpoint_with_content(
        file,
        &cycle,
        &content,
        CONSUMER_HOOK,
        true,
    ) {
        Ok(Some(context)) => contexts.push(context),
        Ok(None) => {}
        Err(err) => {
            // A closeout reminder must never steal steering or fail the tool call.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "reported_closeout_midturn_error file={} error={err:#}",
                    file.display()
                ),
            );
        }
    }
    if budget_exhausted() {
        contexts.push(post_tool_use_in_progress_context(file));
    }
    Ok(finish_post_tool_use_with_notice(
        contexts,
        low_priority_notice.as_deref(),
    ))
}

fn post_tool_use_response_at(
    payload: &str,
    observed_at_ms: u64,
) -> Result<Option<serde_json::Value>> {
    post_tool_use_response_at_with_checkpoint(
        payload,
        observed_at_ms,
        |file, cycle, content, observed_at_ms| {
            status_sync_checkpoint_with_content(
                file,
                cycle,
                content,
                observed_at_ms,
                agent_doc_controller_io::project_controller::observe_status_sync_checkpoint,
            )
        },
    )
}

/// Claude/Grok configure this hook with a ten-second harness timeout. Leave a
/// three-second process/output margin after all nested controller waits have
/// been clamped by the shared admission-deadline mechanism.
const POST_TOOL_USE_HARNESS_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
const POST_TOOL_USE_WORK_BUDGET: std::time::Duration = std::time::Duration::from_secs(7);

fn post_tool_use_response_bounded(payload: &str) -> Result<Option<serde_json::Value>> {
    // Steering and the pool checkpoint read queue rows from the run/loop
    // component. A megabyte exchange is not a tree-sitter overlay and not a
    // character diff of every free-text row (`#incrementalreconcile`).
    agent_doc_queue::derived_memo::with_component_scope(|| {
        let _deadline = agent_doc_debounce::admission_deadline::install(
            agent_doc_debounce::admission_deadline::AdmissionDeadline {
                at: std::time::Instant::now() + POST_TOOL_USE_WORK_BUDGET,
                budget: POST_TOOL_USE_HARNESS_BUDGET,
            },
        );
        post_tool_use_response_at_with_checkpoint_and_budget(
            payload,
            now_ms(),
            |file, cycle, content, observed_at_ms| {
                status_sync_checkpoint_with_content(
                    file,
                    cycle,
                    content,
                    observed_at_ms,
                    agent_doc_controller_io::project_controller::observe_status_sync_checkpoint,
                )
            },
            agent_doc_debounce::admission_deadline::exhausted,
        )
    })
}

/// Pure hook decision: the JSON to print, or `None` for silence.
pub fn post_tool_use_response(payload: &str) -> Result<Option<serde_json::Value>> {
    post_tool_use_response_at(payload, now_ms())
}

/// `agent-doc hook steering-post-tool-use` entry point. Never fails the tool
/// call: every error is reported on stderr (and ops.log when the document is
/// known) and the hook prints nothing.
pub fn handle_post_tool_use() -> Result<()> {
    use std::io::Read;
    let mut payload = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut payload) {
        eprintln!("[agent-doc] steering hook payload read failed: {err}");
        return Ok(());
    }
    handle_post_tool_use_payload(&payload)
}

/// [`handle_post_tool_use`] for a payload the caller already read from stdin,
/// so another `PostToolUse` observer can share the one hook invocation.
pub fn handle_post_tool_use_payload(payload: &str) -> Result<()> {
    match post_tool_use_response_bounded(payload) {
        Ok(Some(output)) => println!("{output}"),
        Ok(None) => {}
        Err(err) => eprintln!("[agent-doc] steering hook skipped: {err:#}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compact_token(context: &str) -> &str {
        context
            .split("--token '")
            .nth(1)
            .and_then(|tail| tail.split('\'').next())
            .expect("compact steering command carries a quoted token")
    }

    struct LiveEditorFixture {
        file: PathBuf,
        identity: String,
        replica: agent_doc_merge::crdt_sync::ReplicaState,
    }

    impl LiveEditorFixture {
        fn new(file: &Path, editor_id: &str, content: &str) -> Self {
            let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
            agent_doc_test_support::seed_reliable_sync_editor_registration(
                &file,
                editor_id,
                &["operator_text_authority_v1", "lazily_transport_receipts_v1"],
            );
            let identity = format!("{editor_id}:{}", file.display());
            let (client_id, bootstrap) =
                agent_doc_crdt_relay_io::register_replica_for_file(&file, &identity)
                    .expect("test editor should register through the CRDT relay")
                    .expect("test editor should remain attached");
            let replica =
                agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap)
                    .expect("test editor should decode the relay bootstrap");
            let fixture = Self {
                file,
                identity,
                replica,
            };
            fixture.publish(content);
            fixture
        }

        fn publish(&self, content: &str) {
            let current = self.replica.text();
            self.replica
                .apply_local_edit(0, current.len() as u32, content);
            agent_doc_crdt_relay_io::relay_replica_update_for_file(
                &self.file,
                &self.identity,
                &self.replica.encode_state(),
            )
            .expect("test editor should publish through the CRDT relay")
            .expect("test editor update should be accepted");
        }
    }

    impl Drop for LiveEditorFixture {
        fn drop(&mut self) {
            agent_doc_crdt_relay_io::deregister_editor_replica_for_file(
                &self.file,
                &self.identity,
                std::process::id(),
            )
            .expect("test editor should deregister from the CRDT relay");
        }
    }

    /// `#subagentworkpool`: an open owner turn sees the refill once per
    /// distinct change, with the unstarted claim's spawn first, so a refill
    /// never needs another operator prompt and never repeats per tool call.
    #[test]
    fn pool_checkpoint_surfaces_each_distinct_refill_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=2 go -->\n- do [#a]\n- do [#b]\n- do [#c]\n- do [#d]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        agent_doc_queue_io::queue_claim::claim(&file, "do [#a]", "subagent:a", 7200).unwrap();
        let _later =
            agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock + 60);

        let first = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("refill");
        assert!(first.contains("URGENT"), "{first}");
        assert!(first.contains("do [#a]"), "{first}");
        assert!(first.contains("Refill a free pool slot"), "{first}");
        assert!(first.contains("do [#b]"), "{first}");
        assert_eq!(
            subagent_pool_checkpoint(&file, 2_000).unwrap(),
            None,
            "the same refill is surfaced once"
        );

        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a",
            "worker:a",
            7200,
            1,
        )
        .unwrap();
        let second = subagent_pool_checkpoint(&file, 3_000)
            .unwrap()
            .expect("changed refill");
        assert!(!second.contains("URGENT"), "{second}");
        assert!(second.contains("do [#b]"), "{second}");
    }

    /// `#subagentworkpool`: a free-slot head the coordinator left unclaimed is
    /// not a handled refill. The same refill comes back once the resurface
    /// interval has passed, so a coordinator returning from a long foreground
    /// wait sees it again; inside the interval it stays quiet.
    #[test]
    fn pool_checkpoint_resurfaces_unclaimed_free_slot_heads_after_the_interval() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=2 go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();

        let first = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("the free-slot heads are surfaced");
        assert!(first.contains("Refill a free pool slot"), "{first}");
        assert!(
            first.contains("do [#a]") && first.contains("do [#b]"),
            "{first}"
        );
        assert_eq!(
            subagent_pool_checkpoint(&file, 1_000 + SUBAGENT_POOL_REFILL_RESURFACE_MS - 1).unwrap(),
            None,
            "inside the interval the unchanged refill stays quiet"
        );
        let again = subagent_pool_checkpoint(&file, 1_000 + SUBAGENT_POOL_REFILL_RESURFACE_MS)
            .unwrap()
            .expect("unclaimed heads come back after the interval");
        assert_eq!(again, first);
        assert_eq!(
            subagent_pool_checkpoint(&file, 1_001 + SUBAGENT_POOL_REFILL_RESURFACE_MS).unwrap(),
            None,
            "the interval restarts at each surfacing"
        );
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("next_heads=2 report_owed=0 resurfaced=0"),
            "{log}"
        );
        assert!(
            log.contains("next_heads=2 report_owed=0 resurfaced=1"),
            "{log}"
        );

        assert_eq!(
            parse_subagent_pool_refill_record("abc"),
            ("abc", 0),
            "a record from before the interval reads as surfaced at 0"
        );
        assert_eq!(
            parse_subagent_pool_refill_record(&subagent_pool_refill_record("abc", 42)),
            ("abc", 42)
        );
    }

    /// `#offeredheadnudge`: the 90-second resurface waits while claim is running.
    #[test]
    fn pool_checkpoint_does_not_resurface_while_claim_is_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=2 go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("the free-slot heads are surfaced");
        let _guard = agent_doc_controller_io::dispatch_step::enter_dispatch_step(
            &file,
            agent_doc_controller_io::dispatch_step::DispatchStep::Claim,
        );
        assert_eq!(
            subagent_pool_checkpoint(&file, 1_000 + SUBAGENT_POOL_REFILL_RESURFACE_MS).unwrap(),
            None,
            "a live claim is not interrupted by the resurface"
        );
    }

    fn report_running(file: &Path, item: &str, owner: &str) -> u64 {
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        let (_, claim) = agent_doc_queue_io::queue_claim::claim(file, item, owner, 7200).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            file,
            item,
            owner,
            &format!("worker:{owner}"),
            7200,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(file, item, Some(claim.generation))
            .unwrap();
        claim.generation
    }

    /// `#reportedmidturn`: an open owner turn sees each distinct ready `☑️`
    /// set once, including after capture, and a committed cycle stays silent.
    #[test]
    fn reported_closeout_midturn_surfaces_each_ready_set_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=2 go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        report_running(&file, "do [#a]", "subagent:a");

        let first = reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("ready closeout");
        assert!(first.contains(REPORTED_CLOSEOUT_MIDTURN_MARKER), "{first}");
        assert!(first.contains("#reportedmidturn"), "{first}");
        assert!(first.contains("queue item \"#a\""), "{first}");
        assert!(first.contains("before this turn ends"), "{first}");
        assert_eq!(
            reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, true).unwrap(),
            None,
            "the same set is surfaced once"
        );
        let peeked = reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, false)
            .unwrap()
            .expect("peek does not consult the watermark");
        assert!(peeked.contains("#a"), "{peeked}");
        let other_consumer = reported_closeout_midturn_checkpoint(&file, CONSUMER_CLI, true)
            .unwrap()
            .expect("each consumer delivers once");
        assert!(other_consumer.contains("#a"), "{other_consumer}");

        report_running(&file, "do [#b]", "subagent:b");
        let second = reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("a new report changes the set");
        assert!(second.contains("#b"), "{second}");

        agent_doc_cycle_state_io::mark_write_applied(&file, "write", Some(content), Some(content))
            .unwrap();
        assert_eq!(
            reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, true).unwrap(),
            None,
            "capture does not by itself change the set"
        );
        agent_doc_cycle_state_io::mark_committed(&file, "commit", Some(content), Some(content))
            .unwrap();
        assert_eq!(
            reported_closeout_midturn_checkpoint(&file, "fresh-consumer", true).unwrap(),
            None,
            "a committed cycle stays silent"
        );
    }

    #[test]
    fn reported_closeout_midturn_is_silent_without_a_ready_row_or_an_open_cycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=1 go -->\n- do [#a]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        assert_eq!(
            reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, true).unwrap(),
            None,
            "no cycle"
        );
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, "do [#a]", "subagent:a", 7200).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a",
            "worker:a",
            7200,
            claim.generation,
        )
        .unwrap();
        assert_eq!(
            reported_closeout_midturn_checkpoint(&file, CONSUMER_HOOK, true).unwrap(),
            None,
            "a running claim is not a closeout"
        );
    }

    #[test]
    fn post_tool_use_surfaces_a_reported_closeout_once_for_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\nagent_doc_steering_debounce_ms: 0\n---\n\n<!-- agent:queue subagents=1 go -->\n- do [#a]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, content, Some("do [#a]"), Vec::new()).unwrap();
        bind_session(root, &file, "coord");
        report_running(&file, "do [#a]", "subagent:a");

        assert_eq!(
            post_tool_use_response(&hook_payload(root, Some("worker-1"))).unwrap(),
            None,
            "a subagent tool call does not consume the owner closeout"
        );
        let first = post_tool_use_response(&hook_payload(root, None))
            .unwrap()
            .expect("owner hook");
        let context = first["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.contains(REPORTED_CLOSEOUT_MIDTURN_MARKER),
            "{context}"
        );
        assert_eq!(
            post_tool_use_response(&hook_payload(root, None)).unwrap(),
            None,
            "the same set is not repeated on the next tool call"
        );
    }

    /// `#finishedheadrefill`, the live PostToolUse sequence (agent-doc-bugs.md,
    /// 2026-11-15): a worker finished and the `SubagentStop` hook froze its
    /// generation with the hand-back before the coordinator reported it. The
    /// steering refill offered `Refill a free pool slot with queue item
    /// "do [#a]"` for that finished row. It now says to report generation 1,
    /// once, and offers no new claim.
    #[test]
    fn pool_checkpoint_asks_for_the_report_of_a_finished_worker_not_a_new_claim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=2 go -->\n- do [#a]\n- do [#b]\n- do [#c]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        for (item, owner) in [("do [#a]", "subagent:a"), ("do [#b]", "subagent:b")] {
            let (_, claim) =
                agent_doc_queue_io::queue_claim::claim(&file, item, owner, 7200).unwrap();
            agent_doc_queue_io::queue_claim::start_attempt(
                &file,
                item,
                owner,
                &format!("worker:{owner}"),
                7200,
                claim.generation,
            )
            .unwrap();
        }
        agent_doc_queue_io::queue_claim::freeze_attempt(
            &file,
            "do [#a]",
            Some(1),
            &agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
                "**Summary** done. **What changed** commit abc123 on fix/a.",
            )),
        )
        .unwrap();

        let surfaced = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("the owed report is surfaced");
        assert!(!surfaced.contains("Refill a free pool slot"), "{surfaced}");
        assert!(
            surfaced.contains("Report the finished worker"),
            "{surfaced}"
        );
        assert!(surfaced.contains("queue report-complete"), "{surfaced}");
        assert!(surfaced.contains("--generation 1"), "{surfaced}");
        assert!(surfaced.contains("report-owed 1"), "{surfaced}");
        assert_eq!(
            subagent_pool_checkpoint(&file, 2_000).unwrap(),
            None,
            "the same owed report is surfaced once"
        );
        assert_eq!(
            subagent_pool_checkpoint(&file, 1_000 + SUBAGENT_POOL_REFILL_RESURFACE_MS).unwrap(),
            None,
            "a refill with no dispatch debt stays once-per-change (#subagentworkpool)"
        );
    }

    /// `#finishedheadrefill`: a report-owed worker holds its slot, so the
    /// unclaimed head beside it does not change. The report still surfaces
    /// inside that head's 90 seconds, and the claim retry stays on the
    /// original clock.
    #[test]
    fn pool_checkpoint_surfaces_a_finished_workers_report_without_resetting_the_claim_clock() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=2 go -->\n- do [#a]\n- do [#b]\n- do [#c]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, "do [#a]", "subagent:a", 7200).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a",
            "worker:subagent:a",
            7200,
            claim.generation,
        )
        .unwrap();

        // The dispatch-step grace is wall time. A toy epoch makes that
        // grace look open and holds the 90-second retry.
        let offered_at = clock.saturating_mul(1_000);
        let first = subagent_pool_checkpoint(&file, offered_at)
            .unwrap()
            .expect("the free slot is offered");
        assert!(first.contains("Refill a free pool slot"), "{first}");
        assert!(first.contains("do [#b]"), "{first}");
        assert!(!first.contains("do [#c]"), "{first}");
        assert!(!first.contains("Report the finished worker"), "{first}");

        agent_doc_queue_io::queue_claim::freeze_attempt(
            &file,
            "do [#a]",
            Some(claim.generation),
            &agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
                "**Summary** done. **What changed** commit abc123 on fix/a.",
            )),
        )
        .unwrap();

        let reported_at = offered_at + SUBAGENT_POOL_REFILL_RESURFACE_MS - 2_000;
        let reported = subagent_pool_checkpoint(&file, reported_at)
            .unwrap()
            .expect("the owed report surfaces inside the claim window");
        assert!(
            reported.contains("Report the finished worker"),
            "{reported}"
        );
        assert!(reported.contains("do [#b]"), "{reported}");
        assert!(
            !reported.contains("do [#c]"),
            "the report must not look like a new dispatch head: {reported}"
        );
        assert_eq!(
            subagent_pool_checkpoint(&file, reported_at + 1).unwrap(),
            None,
            "the same report is surfaced once"
        );

        let again = subagent_pool_checkpoint(&file, offered_at + SUBAGENT_POOL_REFILL_RESURFACE_MS)
            .unwrap()
            .expect("the claim retry stays on the original offer");
        assert!(again.contains("do [#b]"), "{again}");
        assert!(again.contains("Report the finished worker"), "{again}");
        assert_eq!(
            subagent_pool_checkpoint(&file, offered_at + SUBAGENT_POOL_REFILL_RESURFACE_MS + 1)
                .unwrap(),
            None,
            "the retry restarts at the nudge, not at the report"
        );
    }

    /// `#interimhandback`, the live PostToolUse sequence (haiven-dev
    /// `sdk-dev.md`, 2026-11-23, `subagent:adv929#1`): a worker ended with
    /// "... I'm waiting for that." after the cycle captured its response. The
    /// captured cycle surfaced only dispatch debt, so the continue never
    /// reached the running turn. It is now surfaced as the continue of that
    /// exact worker, once per interim note, and a new note surfaces again.
    #[test]
    fn pool_checkpoint_continues_a_worker_that_ended_on_an_interim_note_in_a_captured_cycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=1 go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, "do [#a]", "subagent:a", 7200).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            "do [#a]",
            "subagent:a",
            "worker:subagent:a",
            7200,
            claim.generation,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &file,
            "response_captured",
            Some(content),
            Some(content),
            "abc123",
            None,
        )
        .unwrap();
        let freeze = |note: &str| {
            agent_doc_queue_io::queue_claim::freeze_attempt(
                &file,
                "do [#a]",
                Some(1),
                &agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(note)),
            )
            .unwrap();
        };
        freeze(
            "After they land it will finish the fix and return its full result. I'm waiting for that.",
        );

        let surfaced = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("the continue reaches the running turn");
        assert!(
            surfaced.contains("`SendMessage` to `worker:subagent:a`"),
            "{surfaced}"
        );
        assert!(surfaced.contains("--refresh --generation 1"), "{surfaced}");
        assert!(
            !surfaced.contains("Report the finished worker"),
            "{surfaced}"
        );
        assert!(!surfaced.contains("Refill a free pool slot"), "{surfaced}");
        assert_eq!(
            subagent_pool_checkpoint(&file, 2_000).unwrap(),
            None,
            "the same interim note is surfaced once"
        );

        // The coordinator continued it: the named refresh clears the freeze,
        // and the worker later ends on a different interim note.
        agent_doc_queue_io::queue_claim::refresh_attempt(
            &file,
            "do [#a]",
            "subagent:a",
            7200,
            Some(1),
        )
        .unwrap();
        assert_eq!(subagent_pool_checkpoint(&file, 2_500).unwrap(), None);
        freeze("The rebuild is still queued behind other builds. I'll report back after it lands.");
        let again = subagent_pool_checkpoint(&file, 3_000)
            .unwrap()
            .expect("a new interim note is a new continue");
        assert!(again.contains("I'll report back"), "{again}");
    }

    /// The owner turn is still the harness turn after the cycle captured its
    /// response. Two heads added beside one running worker must be claim/start
    /// now, not silence until the next report-complete (`#subagentworkpool`).
    #[test]
    fn pool_checkpoint_dispatches_heads_added_after_the_cycle_stops_accepting_steering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let running = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=4 go -->\n- do [#running]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, running).unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some(running), Some(running)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        let (_, claim) = agent_doc_queue_io::queue_claim::claim(
            &file,
            "do [#running]",
            "subagent:running",
            7200,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            "do [#running]",
            "subagent:running",
            "worker:running",
            7200,
            claim.generation,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &file,
            "response_captured",
            Some(running),
            Some(running),
            "abc123",
            None,
        )
        .unwrap();
        let closed = agent_doc_cycle_state_io::load_with_closeout_projection(&file)
            .unwrap()
            .expect("cycle");
        assert!(
            closed.capture_id.is_some() && closed.response_sha256.is_some(),
            "the cycle must have stopped accepting steering: {closed:?}"
        );

        let added = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=4 go -->\n- do [#running]\n- do [#added-1]\n- do [#added-2]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, added).unwrap();
        let surfaced = subagent_pool_checkpoint(&file, 4_000)
            .unwrap()
            .expect("the two new heads are dispatched into the live turn");
        assert!(surfaced.contains("do [#added-1]"), "{surfaced}");
        assert!(surfaced.contains("do [#added-2]"), "{surfaced}");
        assert!(surfaced.contains("Refill a free pool slot"), "{surfaced}");
        assert!(
            !surfaced.contains("do [#running]"),
            "the running worker is not a new head: {surfaced}"
        );
    }

    #[test]
    fn pool_checkpoint_offers_new_live_leaves_before_the_parent_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let parent = "https://example.test/changes/7";
        let first = "Review the proposed change.";
        let second = "Verify the rollout notes.";
        let baseline = format!(
            "---\nsession: sid\nagent_doc_format: template\nagent_doc_steering_debounce_ms: 600000\n---\n\n<!-- agent:run id=\"main\" subagents=2 go -->\n- 👀 {parent}\n<!-- /agent:run -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "nested-queue-editor", &baseline);
        agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline)).unwrap();
        // Preflight admitted the baseline after its own quiescence wait.
        agent_doc_queue_io::subagent_pool::pool_refill_for_admitted_content(
            &file,
            &baseline,
            agent_doc_queue::subagent_pool::PoolRefillTrigger::Plan,
        )
        .unwrap();
        let original = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("the original top-level prompt was offered");
        assert!(
            original.contains(&format!("--item '{parent}'")),
            "{original}"
        );

        let nested = baseline.replace(
            &format!("- 👀 {parent}\n"),
            &format!("- 👀 {parent}\n  - %% operator note %%\n  - {first}\n  - {second}\n"),
        );
        editor.publish(&nested);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), baseline);

        // The first checkpoint sees the new executable frontier even if the
        // edit has not been saved and the steering debounce has not elapsed.
        // `#typingrow`: free-text leaves wait out the dispatch settle window
        // (a live editor may still be typing them), never the far longer
        // steering debounce, and never a save.
        assert!(
            subagent_pool_checkpoint(&file, 1_001)
                .unwrap()
                .is_none_or(|held| !held.contains(first)),
            "a just-typed leaf is held"
        );
        let _settled = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(
            agent_doc_queue_io::queue_claim::claim_clock_now_secs()
                + agent_doc_debounce::edit_settle::DISPATCH_SETTLE_MS / 1_000,
        );
        let offered = subagent_pool_checkpoint(&file, 1_001)
            .unwrap()
            .expect("the checkpoint after the settle window offers the new leaf prompts");
        assert!(offered.contains(first), "{offered}");
        assert!(offered.contains(second), "{offered}");
        assert!(
            !offered.contains(&format!("--item '{parent}'")),
            "{offered}"
        );
        assert!(!offered.contains("operator note"), "{offered}");
        assert_eq!(subagent_pool_checkpoint(&file, 1_002).unwrap(), None);
    }

    /// `#typingrow` (agent-doc-bugs.md, 2026-11-24): the PostToolUse pool
    /// refill offered `I want to have a way to express structured prompts. W`,
    /// then a longer partial after every typing batch (6+ refills, each with
    /// claim / brief / start commands), until the operator submitted. A
    /// free-text row in a live editor is offered only once it has stayed
    /// unchanged for the dispatch settle window, and then exactly as settled.
    /// A row with a generated id is offered at once.
    #[test]
    fn pool_checkpoint_holds_a_free_text_row_the_operator_is_still_typing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=3 go -->\n- do [#a]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "typingrow-editor", baseline);
        agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let at = |offset_secs: u64| {
            agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock + offset_secs)
        };

        let _pin = at(0);
        let first = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .expect("the id row is offered");
        assert!(first.contains("queue item \"do [#a]\""), "{first}");

        let typed = |row: &str| baseline.replace("- do [#a]\n", &format!("- do [#a]\n- {row}\n"));
        let batches = [
            (1, "I want to have a way to express structured prompts. W"),
            (
                3,
                "I want to have a way to express structured prompts. We currently only",
            ),
            (
                5,
                "I want to have a way to express structured prompts. We currently only have free text.",
            ),
        ];
        for (offset, row) in batches {
            editor.publish(&typed(row));
            let _pin = at(offset);
            let surfaced = subagent_pool_checkpoint(&file, 1_000 + offset * 1_000)
                .unwrap()
                .unwrap_or_default();
            assert!(
                !surfaced.contains("structured prompts"),
                "a row the operator is still typing is never offered: {surfaced}"
            );
        }
        let settled = batches[2].1;
        {
            let _pin = at(8);
            let quiet = subagent_pool_checkpoint(&file, 8_000)
                .unwrap()
                .unwrap_or_default();
            assert!(
                !quiet.contains("structured prompts"),
                "three quiet seconds are inside the settle window: {quiet}"
            );
        }
        let _pin = at(11);
        let offered = subagent_pool_checkpoint(&file, 11_000)
            .unwrap()
            .expect("the settled row is re-offered once it settles");
        assert!(
            offered.contains(&format!("--item '{settled}'")),
            "{offered}"
        );
        assert!(
            !offered.contains("prompts. W'") && !offered.contains("currently only'"),
            "only the settled text is offered: {offered}"
        );
    }

    /// `#typingrow`: an explicit send is the operator saying "this is final",
    /// so the settle window does not apply to the row it covers.
    #[test]
    fn pool_checkpoint_offers_a_free_text_row_at_once_after_an_explicit_send() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nsession: sid\nagent_doc_format: template\n---\n\n<!-- agent:queue subagents=3 go -->\n- do [#a]\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "typingrow-send-editor", baseline);
        agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        let row = "Summarize the open review threads";
        editor.publish(&baseline.replace("- do [#a]\n", &format!("- do [#a]\n- {row}\n")));
        let held = subagent_pool_checkpoint(&file, 1_000)
            .unwrap()
            .unwrap_or_default();
        assert!(!held.contains(row), "{held}");

        record_explicit_send(&file).unwrap();
        let sent = subagent_pool_checkpoint(&file, 1_001)
            .unwrap()
            .expect("the sent row is offered");
        assert!(sent.contains(row), "{sent}");
    }

    /// `#poolidleheartbeat` (a live session document, 2026-12-04): the operator typed
    /// `#address | #push` under a pull-request row while the coordinator's
    /// turn was closing. The closeout refill held it as still being typed, the
    /// turn ended, and nothing reached the idle coordinator until the operator
    /// pressed Run 13 minutes later. Once the row settles, the controller's
    /// idle wake must find it; once it is claimed, the wake and its cheap
    /// gate go quiet.
    #[test]
    fn idle_pool_wake_reaches_a_nested_row_the_closeout_refill_held() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nsession: sid\nagent_doc_format: template\npresets:\n  '#address': 'Address the review threads'\n  '#push': 'Push the branch'\n---\n\n<!-- agent:queue subagents=3 go -->\n- ### https://github.com/example/repo/pull/2\n  - %% done %%\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "pool-idle-dispatch-editor", baseline);
        agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline)).unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let at = |offset_secs: u64| {
            agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock + offset_secs)
        };
        let wake_for = || {
            let content = crate::resolve_current_document_content(&file, "test").unwrap();
            agent_doc_queue_io::subagent_pool::pool_heartbeat_wake_for_content(&file, &content)
                .unwrap()
        };
        {
            let _pin = at(0);
            assert_eq!(wake_for(), None, "nothing to dispatch, nothing to wake");
        }
        assert!(!agent_doc_queue_io::subagent_pool::dispatch_settle_pending(
            &file
        ));

        let typed = baseline.replace(
            "<!-- /agent:queue -->",
            "- https://github.com/example/repo/pull/1\n  - %% %%\n  - #address | #push\n<!-- /agent:queue -->",
        );
        editor.publish(&typed);
        {
            let _pin = at(1);
            let closeout = subagent_pool_checkpoint(&file, 1_000)
                .unwrap()
                .unwrap_or_default();
            assert!(
                !closeout.contains("#address | #push"),
                "the closing turn's refill holds the row: {closeout}"
            );
        }
        assert!(
            agent_doc_queue_io::subagent_pool::dispatch_settle_pending(&file),
            "the held row is the controller's cheap evidence to read the text"
        );
        {
            let _pin = at(2);
            assert_eq!(wake_for(), None, "still inside the settle window");
        }
        let wake = {
            let _pin = at(1 + 7);
            wake_for().expect("the settled row wakes the idle coordinator")
        };
        assert_eq!(
            (wake.due, wake.expired, wake.stalled, wake.dispatchable),
            (0, 0, 0, 1),
            "{wake:?}"
        );
        {
            let _pin = at(1 + 8);
            assert_eq!(
                wake_for().map(|again| again.fingerprint),
                Some(wake.fingerprint.clone()),
                "an unchanged head set is the same wake, delivered once"
            );
        }

        let item = {
            let _pin = at(1 + 9);
            let content = crate::resolve_current_document_content(&file, "test").unwrap();
            let refill = agent_doc_queue_io::subagent_pool::pool_refill_for_content(
                &file,
                &content,
                agent_doc_queue::subagent_pool::PoolRefillTrigger::Plan,
            )
            .unwrap();
            assert_eq!(refill.next_heads.len(), 1, "{refill:?}");
            refill.next_heads[0].item.clone()
        };
        assert!(item.ends_with("#address | #push"), "{item}");
        {
            let _pin = at(1 + 10);
            agent_doc_queue_io::queue_claim::claim(&file, &item, "subagent:pr1-address", 3600)
                .unwrap();
            assert_eq!(wake_for(), None, "a claimed row wakes nobody");
        }
        assert!(
            !agent_doc_queue_io::subagent_pool::dispatch_settle_pending(&file),
            "the refill that found nothing left clears the gate"
        );
    }

    #[test]
    fn hook_envelope_matches_the_harness_contract() {
        let value = post_tool_use_output("steer");
        assert_eq!(value["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        assert_eq!(value["hookSpecificOutput"]["additionalContext"], "steer");
    }

    #[test]
    fn debounce_precedence_is_frontmatter_then_project_then_default() {
        assert_eq!(resolve_debounce_ms(Some(10), Some(20)), 10);
        assert_eq!(resolve_debounce_ms(None, Some(20)), 20);
        assert_eq!(
            resolve_debounce_ms(None, None),
            DEFAULT_STEERING_DEBOUNCE_MS
        );
    }

    #[test]
    fn hook_is_silent_outside_an_agent_doc_project() {
        let dir = tempfile::tempdir().unwrap();
        let payload = serde_json::json!({
            "session_id": "s1",
            "cwd": dir.path(),
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
        })
        .to_string();
        assert_eq!(post_tool_use_response(&payload).unwrap(), None);
    }

    #[test]
    fn seeded_watermark_without_an_open_cycle_reports_once_per_consumer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();

        // Unchanged document: silent.
        assert_eq!(observe(&file, CONSUMER_CLI, true).unwrap(), None);

        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- new work\n"),
        )
        .unwrap();
        // `#steeringafterclose`: with no open cycle the hook still reports the
        // unsurfaced addition, in boundary terms, exactly once.
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("hook report");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        assert!(hook.after_close);
        assert!(
            observe(&file, CONSUMER_HOOK, true)
                .unwrap()
                .is_none_or(|report| report.items.is_empty())
        );
        // A poll reports the unsurfaced addition after close, once.
        let report = observe(&file, CONSUMER_CLI, true).unwrap().expect("report");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert!(report.after_close);
        assert_eq!(report.items[0].verbatim, "new work");
        let rerun = observe(&file, CONSUMER_CLI, true).unwrap();
        assert!(
            rerun.as_ref().is_none_or(|report| report.items.is_empty()),
            "{rerun:?}"
        );
    }

    /// `#routesyncsteer`: Run Agent Doc on a running turn sends the diff since
    /// the last send, then the next send contains only what changed after that.
    #[test]
    fn route_sync_steering_is_the_diff_since_the_last_send() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();
        record_explicit_send(&file).unwrap();

        let edited = baseline.replace("- current task\n", "- current task\n- ship the diff\n");
        std::fs::write(&file, &edited).unwrap();
        let first = prepare_route_sync_steering(&file)
            .unwrap()
            .expect("first send has a diff");
        assert_eq!(
            first.instructions.lines().count(),
            1,
            "{}",
            first.instructions
        );
        assert!(first.instructions.contains("agent-doc steering"));
        let first_payload = take_steering_surrogate(&file, compact_token(&first.instructions))
            .expect("compact route steering resolves once");
        assert!(
            first_payload.contains("+ship the diff") || first_payload.contains("ship the diff"),
            "{}",
            first_payload
        );
        assert!(
            first_payload.contains("diff since the last send")
                || first_payload.contains(core::STEERING_MARKER),
            "{}",
            first_payload
        );
        assert!(take_steering_surrogate(&file, compact_token(&first.instructions)).is_err());
        record_route_sync_steering_delivered(&file, &first.cycle_id, &first.content).unwrap();
        assert!(
            prepare_route_sync_steering(&file).unwrap().is_none(),
            "the same document is not sent twice"
        );

        let later = edited.replace(
            "- ship the diff\n",
            "- ship the diff\n- and the follow-up\n",
        );
        std::fs::write(&file, &later).unwrap();
        record_explicit_send(&file).unwrap();
        let second = prepare_route_sync_steering(&file)
            .unwrap()
            .expect("second send is only the newer diff");
        let second_payload = take_steering_surrogate(&file, compact_token(&second.instructions))
            .expect("second compact route steering resolves");
        assert!(
            second_payload.contains("and the follow-up"),
            "{}",
            second_payload
        );
        let latest_diff = second_payload
            .rsplit("Here is the diff since the last send.")
            .next()
            .expect("the latest steering payload carries its diff");
        assert!(
            !latest_diff
                .lines()
                .any(|line| line.starts_with('+') && line.contains("ship the diff")),
            "the previous send is the baseline, not the cycle admission text: {}",
            second_payload
        );
    }

    fn route_sync_baseline_content(file: &Path) -> Option<String> {
        let root = project_root(file).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        load_route_sync_baseline(&conn, file).map(|baseline| baseline.content)
    }

    fn with_provenance_fault<T>(f: impl FnOnce() -> T) -> T {
        PROVENANCE_READ_FAULT.with(|fault| fault.set(true));
        let out = f();
        PROVENANCE_READ_FAULT.with(|fault| fault.set(false));
        out
    }

    /// `#routesyncsteer` (sdk-dev 2026-11-04): a timed-out Lazily editor-op
    /// provenance read must never be treated as an empty item set, and must
    /// never advance the route-sync baseline or any consumer. The item stays
    /// durable and the first send after the read recovers carries it.
    #[test]
    fn provenance_read_timeout_retains_route_sync_steering_until_retry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();
        let edited = baseline.replace("- current task\n", "- current task\n- ship the fix\n");
        std::fs::write(&file, &edited).unwrap();
        record_explicit_send(&file).unwrap();

        // 1. Read fails while preparing: nothing is handed over or recorded.
        let refused = with_provenance_fault(|| prepare_route_sync_steering(&file));
        let err = refused.expect_err("an unreadable item set is not an empty one");
        assert!(
            format!("{err:#}").contains("timed out waiting for Lazily actor"),
            "{err:#}"
        );
        assert_eq!(route_sync_baseline_content(&file), None);

        // 2. Prepared fine, but the acknowledgement read fails after the
        // paste: the baseline and every consumer stay put.
        let first = prepare_route_sync_steering(&file).unwrap().expect("send");
        assert_eq!(first.pending_items, 1, "{first:?}");
        let ack = with_provenance_fault(|| {
            record_route_sync_steering_delivered(&file, &first.cycle_id, &first.content)
        });
        assert!(
            ack.is_err(),
            "a failed acknowledgement is reported, not swallowed"
        );
        assert_eq!(
            route_sync_baseline_content(&file),
            None,
            "the baseline must not advance past a failed provenance read"
        );
        let retained = observe(&file, CONSUMER_CLI, false)
            .unwrap()
            .expect("retained");
        assert_eq!(retained.items.len(), 1, "{retained:?}");
        assert_eq!(retained.items[0].verbatim, "ship the fix");

        // 3. Retry once the read recovers: the same item is delivered again.
        let retry = prepare_route_sync_steering(&file).unwrap().expect("retry");
        assert_eq!(retry.pending_items, 1, "{retry:?}");
        let payload = take_steering_surrogate(&file, compact_token(&retry.instructions)).unwrap();
        assert!(payload.contains("ship the fix"), "{payload}");
        record_route_sync_steering_delivered(&file, &retry.cycle_id, &retry.content).unwrap();
        assert_eq!(
            route_sync_baseline_content(&file).as_deref(),
            Some(edited.as_str())
        );
        assert!(prepare_route_sync_steering(&file).unwrap().is_none());
    }

    /// `#routesyncsteer` (sdk-dev 2026-12-03): `#adversarial` mentioning itself
    /// fails nested preset expansion, and that failure must not hide the diff
    /// since the last send from the running turn.
    #[test]
    fn self_referential_preset_still_hands_the_diff_since_the_last_send() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            "---\npresets:\n  '#adversarial': 'an example row is #adversarial | #push'\n  '#push': publish\n---\n",
        )
        .unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent: grok\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();
        record_explicit_send(&file).unwrap();

        let strict =
            agent_doc_frontmatter_io::session::effective_prompt_presets_for_file(baseline, &file);
        let err = strict.expect_err("expansion still fails closed on the self-cycle");
        assert!(
            format!("{err:#}").contains("#adversarial -> #adversarial"),
            "{err:#}"
        );

        let edited = baseline.replace("- current task\n", "- current task\n- ship the diff\n");
        std::fs::write(&file, &edited).unwrap();
        let prepared = prepare_route_sync_steering(&file)
            .expect("a preset cycle is not an unreadable diff")
            .expect("the latest diff is handed to the running turn");
        assert!(prepared.pending_items >= 1, "{prepared:?}");
        let payload = take_steering_surrogate(&file, compact_token(&prepared.instructions))
            .expect("compact route steering resolves");
        assert!(
            payload.contains("ship the diff"),
            "the running turn receives the diff: {payload}"
        );
        assert!(
            payload.contains("diff since the last send") || payload.contains(core::STEERING_MARKER),
            "{payload}"
        );
        assert_eq!(
            route_sync_baseline_content(&file),
            None,
            "preparing the send does not advance the baseline"
        );
    }

    /// An edit typed after the paste is not absorbed by the acknowledgement:
    /// consumers advance only past the document that was actually sent.
    #[test]
    fn route_sync_acknowledgement_does_not_absorb_an_edit_typed_after_the_send() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();
        let sent = baseline.replace("- current task\n", "- current task\n- first ask\n");
        std::fs::write(&file, &sent).unwrap();
        record_explicit_send(&file).unwrap();
        let prepared = prepare_route_sync_steering(&file).unwrap().expect("send");

        // The operator keeps typing while tmux submits the paste.
        let later = sent.replace("- first ask\n", "- first ask\n- second ask\n");
        std::fs::write(&file, &later).unwrap();
        record_route_sync_steering_delivered(&file, &prepared.cycle_id, &prepared.content).unwrap();

        for consumer in [CONSUMER_HOOK, CONSUMER_CLI, CONSUMER_FOLLOW] {
            let report = observe(&file, consumer, false).unwrap().expect(consumer);
            let texts: Vec<_> = report
                .items
                .iter()
                .map(|item| item.verbatim.as_str())
                .collect();
            assert_eq!(texts, ["second ask"], "{consumer}: {report:?}");
        }
    }

    /// sdk-dev 2026-11-04: the operator added `#review` under PR 207 while a
    /// worker held the identical `#review` leaf under PR 212. The new child
    /// must surface as its own item, unclaimed, named by its full vector, and
    /// its claim command must name the vector, never the ambiguous leaf.
    #[test]
    fn nested_child_beside_a_claimed_identical_leaf_surfaces_with_its_full_vector() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- https://example.test/pull/212\n  - #subagent #review\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        agent_doc_queue_io::queue_claim::claim(
            &file,
            "https://example.test/pull/212: #subagent #review",
            "subagent:c206review",
            3600,
        )
        .unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, None, Vec::new()).unwrap();
        let edited = baseline.replace(
            "- https://example.test/pull/212\n",
            "- https://example.test/pull/207\n  - #subagent #review\n- https://example.test/pull/212\n",
        );
        std::fs::write(&file, &edited).unwrap();

        let followed =
            agent_doc_queue_io::queue_claim::load_ledger_following(&file, &edited).unwrap();
        assert_eq!(
            followed
                .claims
                .iter()
                .map(|claim| claim.item_text.as_str())
                .collect::<Vec<_>>(),
            ["https://example.test/pull/212: #subagent #review"],
            "the 212 worker's claim must stay on its own row"
        );
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("report");
        assert_eq!(report.items.len(), 1, "{report:?}");
        let item = &report.items[0];
        assert_eq!(item.verbatim, "#subagent #review");
        assert_eq!(
            item.vector.as_deref(),
            Some("https://example.test/pull/207: #subagent #review"),
            "{item:?}"
        );
        assert_eq!(
            item.claim_text(),
            "https://example.test/pull/207: #subagent #review"
        );
        assert_ne!(
            item.dispatch,
            core::SteeringDispatch::ForwardToOwner,
            "{item:?}"
        );
        assert_eq!(
            item.owner, None,
            "the 212 worker does not own the 207 child: {item:?}"
        );
        let rendered = report.render().expect("rendered");
        assert!(
            rendered.contains("prompt: https://example.test/pull/207: #subagent #review"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("--item '#subagent #review'"),
            "a queue command must not name the ambiguous leaf: {rendered}"
        );
    }

    /// `#routesyncsteer`: `agent-doc admit` (Grok's realtime path) opens a cycle
    /// without preflight. It must seed steering for THAT cycle, or every
    /// consumer keeps comparing against the last preflighted cycle.
    #[test]
    fn realtime_admit_seeds_steering_for_the_admitted_cycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let old = "# S\n\n<!-- agent:queue -->\n- old work\n<!-- /agent:queue -->\n";
        std::fs::write(&file, old).unwrap();
        seed_for_cycle(&file, "cycle-stale", old, None, Vec::new()).unwrap();
        let current = old.replace("- old work\n", "- old work\n- admitted work\n");
        std::fs::write(&file, &current).unwrap();

        let admitted =
            admit_with_steering_seed(&file, |file| Ok(std::fs::read_to_string(file)?)).unwrap();
        let root = project_root(&file).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        let base = load_watermark(&conn, &state_key("base", &file))
            .unwrap()
            .unwrap();
        assert_eq!(base.cycle_id, admitted.cycle_id);
        assert_ne!(base.cycle_id, "cycle-stale");
        assert_eq!(base.baseline, current);
    }

    #[test]
    fn compact_steering_tokens_bind_document_and_ttl_and_frame_stale_cycles() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let other = dir.path().join("other.md");
        let baseline = "# S\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        std::fs::write(&other, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, None, Vec::new()).unwrap();

        let reference = issue_steering_surrogate_at(&file, "cycle-1", "secret payload", 100)
            .expect("issue document-bound token");
        let token = compact_token(&reference);
        assert!(
            take_steering_surrogate_at(&other, token, 101)
                .unwrap_err()
                .to_string()
                .contains("different document")
        );
        assert_eq!(
            take_steering_surrogate_at(&file, token, 101).unwrap(),
            "secret payload",
            "a wrong-document probe must not consume the token"
        );

        let expired = issue_steering_surrogate_at(&file, "cycle-1", "too late", 200).unwrap();
        assert!(
            take_steering_surrogate_at(
                &file,
                compact_token(&expired),
                200 + STEERING_SURROGATE_TTL_MS,
            )
            .unwrap_err()
            .to_string()
            .contains("expired")
        );

        // `#steeringstale`: a token whose cycle was superseded still carries
        // operator intent. It is delivered once, framed as superseded-cycle
        // steering, instead of being rejected and silently dropped.
        let stale = issue_steering_surrogate_at(&file, "cycle-1", "old cycle", 300).unwrap();
        seed_for_cycle(&file, "cycle-2", baseline, None, Vec::new()).unwrap();
        let delivered = take_steering_surrogate_at(&file, compact_token(&stale), 301)
            .expect("superseded-cycle steering must still be deliverable");
        assert!(
            delivered.contains(STALE_CYCLE_STEERING_MARKER),
            "{delivered}"
        );
        assert!(delivered.contains("cycle-1"), "{delivered}");
        assert!(delivered.contains("cycle-2"), "{delivered}");
        assert!(delivered.ends_with("old cycle"), "{delivered}");
        assert!(
            take_steering_surrogate_at(&file, compact_token(&stale), 302)
                .unwrap_err()
                .to_string()
                .contains("already consumed"),
            "a superseded-cycle token is still one use"
        );
    }

    #[derive(Clone, Copy)]
    enum HandoffCandidate {
        Immediate,
        Buffered,
    }

    /// Run each candidate in its own project through the production
    /// staging and consumption paths, with the same six steering messages.
    fn replay_steering_handoff(
        candidate: HandoffCandidate,
        delay_outgoing_reference: bool,
    ) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "# Steering handoff fixture\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "outgoing", baseline, None, Vec::new()).unwrap();

        let mut delivered_payload_ids = Vec::new();
        let mut consume = |reference: &str, expected_origin: &str, superseded: bool| {
            let token = compact_token(reference);
            let payload = take_steering_surrogate_at(&file, token, 200).unwrap();
            assert_eq!(
                payload.starts_with(STALE_CYCLE_STEERING_MARKER),
                superseded,
                "{payload}"
            );
            if superseded {
                assert!(payload.contains(&format!("session cycle `{expected_origin}`")));
                assert!(payload.contains("current cycle is `incoming`"));
                assert!(payload.contains("Re-check each item against the current document"));
            }
            delivered_payload_ids.extend(payload.lines().filter_map(|line| {
                line.strip_prefix("steering-")
                    .map(|id| id.parse::<u8>().unwrap())
            }));
            assert!(
                take_steering_surrogate_at(&file, token, 201)
                    .unwrap_err()
                    .to_string()
                    .contains("already consumed")
            );
        };

        let mut outgoing_reference: Option<String> = None;
        for id in 1..=3 {
            let reference =
                issue_steering_surrogate_at(&file, "outgoing", &format!("steering-{id}"), id)
                    .unwrap();
            if matches!(candidate, HandoffCandidate::Immediate)
                && !(delay_outgoing_reference && id == 3)
            {
                consume(&reference, "outgoing", false);
            } else {
                if let Some(prior) = outgoing_reference.as_ref() {
                    assert_eq!(compact_token(prior), compact_token(&reference));
                }
                outgoing_reference = Some(reference);
            }
        }
        if !delay_outgoing_reference && let Some(reference) = outgoing_reference.take() {
            consume(&reference, "outgoing", false);
        }

        seed_for_cycle(&file, "incoming", baseline, None, Vec::new()).unwrap();
        let mut incoming_reference: Option<String> = None;
        for id in 4..=6 {
            let reference =
                issue_steering_surrogate_at(&file, "incoming", &format!("steering-{id}"), id)
                    .unwrap();
            if matches!(candidate, HandoffCandidate::Immediate) {
                consume(&reference, "incoming", false);
            } else {
                if let Some(prior) = incoming_reference.as_ref() {
                    assert_eq!(compact_token(prior), compact_token(&reference));
                }
                incoming_reference = Some(reference);
            }
        }
        if let Some(reference) = incoming_reference {
            consume(&reference, "incoming", false);
        }
        if let Some(reference) = outgoing_reference {
            consume(&reference, "outgoing", true);
        }
        delivered_payload_ids
    }

    #[test]
    fn compact_steering_handoff_pilot_replays_both_delivery_policies() {
        for candidate in [HandoffCandidate::Immediate, HandoffCandidate::Buffered] {
            assert_eq!(
                replay_steering_handoff(candidate, false),
                [1, 2, 3, 4, 5, 6]
            );
        }

        // A new owner may receive a fresh reference first. The delayed payload
        // survives with its superseded-cycle guidance and neither token can
        // be consumed twice. Transport order is not global application order.
        assert_eq!(
            replay_steering_handoff(HandoffCandidate::Immediate, true),
            [1, 2, 4, 5, 6, 3],
        );
        assert_eq!(
            replay_steering_handoff(HandoffCandidate::Buffered, true),
            [4, 5, 6, 1, 2, 3],
        );
    }

    /// `#steeringstale` (agent-doc-bugs.md 2026-11-23): once a turn-boundary
    /// report wrote a committed-baseline fallback into the hook consumer, the
    /// hook bound every compact token to that fallback's `committed:<hash>`
    /// id while `--token` compared it with the seeded base's cycle id. Every
    /// token was rejected as "stale session cycle" seconds after it was
    /// printed, and the hook kept re-offering the same unusable token.
    #[test]
    fn hook_token_after_a_closeout_fallback_is_consumable_in_the_same_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n{rows}<!-- /agent:queue -->\n"
            )
        };
        let baseline = doc("");
        std::fs::write(&file, &baseline).unwrap();
        let cycle_a =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle_a.cycle_id, &baseline, None, Vec::new()).unwrap();
        close_cycle(&file, &baseline);
        // A cycle that opened without re-seeding the steering base (the
        // auto-reopen / captured-finalize paths): the base stays on cycle A.
        agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline)).unwrap();
        let with_x = doc("- fix the flaky test\n");
        std::fs::write(&file, &with_x).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &with_x,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &with_x);
        let closeout = prepare_closeout(&file).unwrap().expect("closeout report");
        closeout.acknowledge(&file).unwrap();
        let root = project_root(&file).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        let hook = load_watermark(&conn, &state_key(CONSUMER_HOOK, &file))
            .unwrap()
            .unwrap();
        assert!(
            hook.cycle_id.starts_with("committed:"),
            "fixture must reproduce the fallback hook watermark: {hook:?}"
        );

        std::fs::write(&file, doc("- fix the flaky test\n- and bump the version\n")).unwrap();
        let output = post_tool_use_document_response(
            &file,
            10_000,
            |_, _, _, _| Ok(None),
            &mut || false,
            None,
        )
        .unwrap()
        .expect("the hook offers the new steering");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let token = compact_token(context).to_string();
        let payload = take_steering_surrogate_at(&file, &token, 10_001)
            .expect("a token the hook just printed must be usable in the same turn");
        assert!(payload.contains("and bump the version"), "{payload}");
        assert!(
            !payload.contains(STALE_CYCLE_STEERING_MARKER),
            "a same-turn token is not superseded: {payload}"
        );
    }

    /// Pool refill pastes and a steering diff are one queued reference.
    #[test]
    fn one_running_turn_coalesces_pool_refill_and_steering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "# S\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, None, Vec::new()).unwrap();
        assert_eq!(
            agent_doc_controller_io::live_turn_follow_up::current_steering_cycle_id(&file)
                .unwrap()
                .as_deref(),
            Some("cycle-1")
        );

        let first = issue_steering_surrogate_at(&file, "cycle-1", "steer body", 1_000).unwrap();
        let token = compact_token(&first).to_string();
        let pooled = agent_doc_controller_io::live_turn_follow_up::stage_live_turn_follow_up(
            &file,
            "cycle-1",
            agent_doc_controller::live_turn_follow_up::LiveTurnFollowUpSlot::Pool,
            "pool body",
            2_000,
        )
        .unwrap();
        assert_eq!(compact_token(&pooled.notice), token);
        assert!(
            pooled.needs_queue_paste,
            "the first reference still has to be queued"
        );
        agent_doc_controller_io::live_turn_follow_up::mark_live_turn_follow_up_queued(
            &file, "cycle-1",
        )
        .unwrap();

        let second = issue_steering_surrogate_at(&file, "cycle-1", "steer delta", 3_000).unwrap();
        assert_eq!(compact_token(&second), token);
        let payload = take_steering_surrogate_at(&file, &token, 3_100).unwrap();
        assert!(
            payload.contains(agent_doc_controller::live_turn_follow_up::LIVE_TURN_FOLLOW_UP_MARKER),
            "{payload}"
        );
        assert!(payload.contains("steer body"), "{payload}");
        assert!(payload.contains("steer delta"), "{payload}");
        assert!(payload.contains("pool body"), "{payload}");
        assert!(
            payload.find("steer body").unwrap() < payload.find("pool body").unwrap(),
            "{payload}"
        );
    }

    /// GH #173: preflight seeded the watermark from the live editor, but the
    /// PostToolUse hook compared it with stale disk. That fabricated a removal;
    /// after native save caught up, the same queue head appeared newly added.
    /// The live CRDT revision must also bypass the disk-stat gate so later
    /// unsaved edits remain observable while the file metadata is unchanged.
    #[test]
    fn live_editor_text_drives_steering_while_disk_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let stale_disk = "---\nagent_doc_steering_debounce_ms: 2500\n---\n# S\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        let live = stale_disk.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:queue priority go -->\n- 🚧 #actionable-review\n",
        );
        std::fs::write(&file, stale_disk).unwrap();
        let editor = LiveEditorFixture::new(&file, "jetbrains-gh173", &live);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&live), Some(&live)).unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &live,
            Some("#actionable-review"),
            Vec::new(),
        )
        .unwrap();

        let first = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            first.as_ref().is_none_or(|report| report.items.is_empty()),
            "the stale disk copy must not fabricate removal of the live head: {first:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), stale_disk);

        let live_with_addition = live.replace(
            "- 🚧 #actionable-review\n",
            "- 🚧 #actionable-review\n- follow-up task\n",
        );
        editor.publish(&live_with_addition);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            stale_disk,
            "the regression requires an unchanged disk stat and stale disk text"
        );

        let held = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("the unsaved live-editor addition should be observed");
        assert!(
            held.items.is_empty(),
            "a fresh live edit must debounce: {held:?}"
        );
        assert_eq!(held.pending, 1, "{held:?}");
        assert!(held.recheck_after_ms.is_some_and(|ms| ms <= 2500));

        record_explicit_send(&file).unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("explicit send should flush the same authoritative bytes");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(report.items[0].verbatim, "follow-up task");
        assert!(report.items[0].explicit, "{report:?}");

        let after_send = live_with_addition.replace(
            "- follow-up task\n",
            "- follow-up task\n- later unfinished\n",
        );
        editor.publish(&after_send);
        let passive = observe(&file, CONSUMER_HOOK, false)
            .unwrap()
            .expect("the post-send live edit should be observed");
        assert!(
            passive.items.is_empty(),
            "an older explicit send must not cover later unsaved bytes: {passive:?}"
        );
        assert_eq!(passive.pending, 1, "{passive:?}");
    }

    fn close_cycle(file: &Path, content: &str) {
        agent_doc_cycle_state_io::mark_committed(file, "test_commit", Some(content), Some(content))
            .unwrap();
    }

    fn capture_response_body(file: &Path, response_body: &str, baseline: &str) {
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)
            .unwrap()
            .expect("fixture should have a live cycle");
        let response_sha256 = agent_doc_hash::content_hash(response_body);
        let capture_id = state
            .capture_id
            .as_deref()
            .unwrap_or("assistant-lineage-test-capture");
        agent_doc_cycle_state_io::append_response_captured_body(
            file,
            agent_doc_cycle_state_io::CapturedResponseFactInput {
                cycle_id: &state.cycle_id,
                capture_id,
                response_sha256: &response_sha256,
                response_body,
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: Some(baseline),
            },
        )
        .unwrap();
    }

    fn assistant_lineage_fixture() -> (&'static str, &'static str, String) {
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange -->\nOperator request.\n<!-- /agent:exchange -->\n";
        let response = concat!(
            "<!-- patch:exchange mode=\"append\" -->\n",
            "Implemented, dogfooded, and released.\n\n",
            "The resolved policy reports enabled=true.\n\n",
            "> **Queue prompt:** release + publish\n\n",
            "Released and publicly verified.\n",
            "<!-- /patch:exchange -->\n",
        );
        let applied = baseline.replace(
            "<!-- /agent:exchange -->",
            concat!(
                "\nImplemented, dogfooded, and released.\n\n",
                "The resolved policy reports enabled=true.\n\n",
                "> **Queue prompt:** release + publish\n\n",
                "Released and publicly verified.\n",
                "<!-- /agent:exchange -->",
            ),
        );
        (baseline, response, applied)
    }

    /// Live v0.35.518 dogfood failure: finalize committed the response, then
    /// the boundary diff classified each response paragraph as a fresh exchange
    /// addition and persisted it for the next admission. Exact capture lineage
    /// must remove every assistant-authored item before report/ledger effects.
    #[test]
    fn committed_captured_response_is_not_replayed_as_operator_steering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let (baseline, response, applied) = assistant_lineage_fixture();
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, baseline, None, Vec::new()).unwrap();
        std::fs::write(&file, &applied).unwrap();
        capture_response_body(&file, response, baseline);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &applied,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &applied);

        let mut out = Vec::new();
        emit_closeout_steering(&file, &mut out);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        assert!(
            crate::absorbed_steering::unanswered_prompts(&file)
                .unwrap()
                .is_empty(),
            "assistant response must not enter the absorbed-steering ledger"
        );
        assert!(pending_steering_items(&file, &applied).is_empty());

        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("midturn_steering_binary_response_suppressed"),
            "{ops}"
        );
    }

    /// v0.35.527 dogfood failure: a closeout's committed response opened with
    /// `> **Queue prompt:** <line>` strike echoes above its `### Re:` heading.
    /// A second `respond` then auto-reopened a fresh out-of-band cycle from
    /// HEAD, which never re-seeds the steering watermark, and committed a
    /// second response. The hook's watermark still described the first cycle,
    /// but the lineage filter subtracted only the LATEST cycle's captured
    /// response, so every first-response echo surfaced as a new operator
    /// exchange prompt. Every response the binary captured since the
    /// watermark's cycle is agent-authored and must be subtracted.
    #[test]
    fn earlier_cycle_response_echoes_are_not_operator_steering_after_auto_reopen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange -->\nOperator request.\n<!-- /agent:exchange -->\n";
        let first_body = concat!(
            "> **Chat prompt (#chatprompt):** check the open issues\n\n",
            "> **Queue prompt:** fix https://github.com/example/repo/issues/317\n\n",
            "> **Queue prompt:** fix https://github.com/example/repo/issues/318\n\n",
            "> **Queue prompt:** release + publish\n\n",
            "### Re: closeout\n\n",
            "Fixed and pushed.\n",
        );
        let first_response = format!(
            "<!-- patch:exchange mode=\"append\" -->\n{first_body}<!-- /patch:exchange -->\n"
        );
        let first_applied = baseline.replace(
            "<!-- /agent:exchange -->",
            &format!("\n{first_body}<!-- /agent:exchange -->"),
        );
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, baseline, None, Vec::new()).unwrap();
        std::fs::write(&file, &first_applied).unwrap();
        capture_response_body(&file, &first_response, baseline);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &first_applied,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &first_applied);

        // The second `respond` auto-reopens from HEAD without a preflight seed.
        let reopened = agent_doc_cycle_state_io::start_out_of_band_closeout_preflight(
            &file,
            Some(&first_applied),
            Some(&first_applied),
        )
        .unwrap();
        assert_ne!(reopened.cycle_id, cycle.cycle_id);
        let second_body = "### Re: follow-up closeout\n\nSecond closeout recorded.\n";
        let second_response = format!(
            "<!-- patch:exchange mode=\"append\" -->\n{second_body}<!-- /patch:exchange -->\n"
        );
        let second_applied = first_applied.replace(
            "<!-- /agent:exchange -->",
            &format!("\n{second_body}<!-- /agent:exchange -->"),
        );
        std::fs::write(&file, &second_applied).unwrap();
        capture_response_body(&file, &second_response, &first_applied);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &second_applied,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &second_applied);

        let hook = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            hook.as_ref().is_none_or(|report| report.items.is_empty()),
            "agent-authored echoes surfaced as operator steering: {hook:?}"
        );
        assert!(
            crate::absorbed_steering::unanswered_prompts(&file)
                .unwrap()
                .is_empty(),
            "agent-authored echoes must not enter the absorbed-steering ledger"
        );

        // An operator prompt typed below the re-anchored boundary after both
        // closeouts still surfaces.
        let operator_prompt = "Also check the release notes.";
        std::fs::write(
            &file,
            second_applied.replace(
                "<!-- /agent:exchange -->",
                &format!(
                    "<!-- agent:boundary:echosteer -->\n{operator_prompt}\n<!-- /agent:exchange -->"
                ),
            ),
        )
        .unwrap();
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("operator prompt should produce a report");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        assert_eq!(hook.items[0].verbatim, operator_prompt);
    }

    /// `#committedresponseown` (2026-11-04, tasks/agent-doc/agent-doc-bugs.md):
    /// after every closeout the hook delivered
    /// `[steering 1/1] source=exchange change=added verbatim: > **Queue
    /// prompt:** Waiting on you — …`, the committed response's own echo of the
    /// Waiting group. That echo is byte-identical in every response reporting
    /// the group, so an earlier response already holds it. Neither the hook,
    /// the closeout report, nor the stateless pending view may surface it; an
    /// operator prompt typed after the closeout still surfaces.
    #[test]
    fn committed_response_repeated_waiting_echo_is_not_operator_steering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let echo = "> **Queue prompt:** Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange subagents -->\nOperator request.\n\n{echo}\n**Deferred:** waits on the operator answers.\n\n### Re: Queue status — first\n\nNothing new.\n<!-- /agent:exchange -->\n"
        );
        let body = format!(
            "{echo}\n**Deferred:** still waits on the operator answers.\n\n### Re: Queue status — second\n\nStill nothing new.\n"
        );
        let response =
            format!("<!-- patch:exchange mode=\"append\" -->\n{body}<!-- /patch:exchange -->\n");
        let applied = baseline.replace(
            "<!-- /agent:exchange -->",
            &format!("\n{body}<!-- /agent:exchange -->"),
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, &baseline, None, Vec::new()).unwrap();
        std::fs::write(&file, &applied).unwrap();
        // In turn: the response text is in the document while the cycle is
        // still open and uncaptured. Only the new-response strip stands
        // between the echo and the hook here; the boundary-only
        // capture-lineage subtraction does not run.
        let in_turn = observe(&file, CONSUMER_HOOK, false)
            .unwrap()
            .expect("an open cycle reports in turn");
        assert!(!in_turn.after_close, "{in_turn:?}");
        assert!(
            in_turn.items.is_empty(),
            "in turn, the response's own Waiting echo surfaced as operator steering: {in_turn:?}"
        );
        capture_response_body(&file, &response, &baseline);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &applied,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &applied);

        assert!(pending_steering_items(&file, &applied).is_empty());
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            hook.as_ref().is_none_or(|report| report.items.is_empty()),
            "the response's own Waiting echo surfaced as operator steering: {hook:?}"
        );
        let mut out = Vec::new();
        emit_closeout_steering(&file, &mut out);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        assert!(
            crate::absorbed_steering::unanswered_prompts(&file)
                .unwrap()
                .is_empty(),
            "the response's own echo must not enter the absorbed-steering ledger"
        );

        let operator_prompt = "Also check the release notes.";
        std::fs::write(
            &file,
            applied.replace(
                "<!-- /agent:exchange -->",
                &format!(
                    "<!-- agent:boundary:waitecho -->\n{operator_prompt}\n<!-- /agent:exchange -->"
                ),
            ),
        )
        .unwrap();
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("operator prompt should produce a report");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        assert_eq!(hook.items[0].verbatim, operator_prompt);
    }

    /// `#mirrorbinaryownedids` (2026-11-04, tasks/agent-doc/agent-doc-bugs.md):
    /// preflight queue maintenance mirrors backlog ids into the queue BEFORE the
    /// cycle opens, and the steering seed is the pre-maintenance cut, so the
    /// mirrored row is absent from the watermark. Unless the opening cycle
    /// records it, the hook later delivers it (already claimed or reported) as
    /// `source=queue change=added`. A recorded mirror is silent in every marker
    /// state; an operator's real edit of that row still surfaces.
    #[test]
    fn recorded_queue_mirror_rows_are_not_operator_steering_in_any_marker_state() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let doc = |row: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- ### 🚧 do [#current]\n{row}<!-- /agent:queue -->\n\n<!-- agent:exchange -->\nwork on the current item\n<!-- /agent:exchange -->\n"
            )
        };
        let baseline = doc("");
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("do [#current]"),
            Vec::new(),
        )
        .unwrap();

        let mirrored = doc("- ### 📥 do [#mirrored]\n");
        std::fs::write(&file, &mirrored).unwrap();
        let unrecorded = observe(&file, CONSUMER_HOOK, false)
            .unwrap()
            .expect("an open cycle reports in turn");
        assert_eq!(
            unrecorded.items.len(),
            1,
            "control: an unrecorded mirror is indistinguishable from an operator add: {unrecorded:?}"
        );

        agent_doc_cycle_state_io::record_queue_mirrored_ids(&file, &["mirrored".to_string()])
            .unwrap();
        for row in [
            "- ### 📥 do [#mirrored]\n",
            "- ### 🚧 [#subagent:pick#1] do [#mirrored]\n",
            "- ### ☑️ [#subagent:pick#1] do [#mirrored] ⟦local⟧\n",
        ] {
            std::fs::write(&file, doc(row)).unwrap();
            let report = observe(&file, CONSUMER_HOOK, true).unwrap();
            assert!(
                report.as_ref().is_none_or(|report| report.items.is_empty()),
                "{row:?}: a recorded mirror row surfaced as operator steering: {report:?}"
            );
        }

        let edit = "- ### ☑️ [#subagent:pick#1] do [#mirrored] and also cover the reply marker\n";
        std::fs::write(&file, doc(edit)).unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("an operator edit produces a report");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert!(
            report.items[0]
                .verbatim
                .contains("also cover the reply marker"),
            "{report:?}"
        );
    }

    /// `#mirrorbinaryownedids` across cycles (agent-doc-bugs.md 2026-11-04):
    /// preflight seeded cycle A and its mirror materialized rows recorded on
    /// A; the coordinator's response write then opened cycle B without
    /// preflight. Steering kept A's baseline but read binary-owned ids from B,
    /// so A's mirrored rows (and the claim-marker states they reached) came
    /// back as `source=queue change=added`. B inherits A's owned ids; an
    /// operator's real edit of such a row, and a real operator row, surface.
    #[test]
    fn mirrored_rows_stay_binary_owned_after_a_write_opens_the_next_cycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n{rows}<!-- /agent:queue -->\n\n<!-- agent:exchange -->\nwork\n<!-- /agent:exchange -->\n"
            )
        };
        let baseline = doc("");
        std::fs::write(&file, &baseline).unwrap();
        let cycle_a =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        // Preflight maintenance mirrors backlog rows, records them on A, then
        // seeds from the pre-maintenance cut.
        agent_doc_cycle_state_io::record_queue_mirrored_ids(
            &file,
            &["queuetreegutter".to_string(), "nestedhookdrift".to_string()],
        )
        .unwrap();
        seed_for_cycle(&file, &cycle_a.cycle_id, &baseline, None, Vec::new()).unwrap();
        let mirrored = doc(
            "- 📥 do [#queuetreegutter]\n- 🚧 [#subagent:ensurehooks#1] do [#nestedhookdrift]\n",
        );
        std::fs::write(&file, &mirrored).unwrap();
        close_cycle(&file, &mirrored);
        // The response write opens cycle B; no preflight re-seeds steering.
        let cycle_b =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&mirrored), Some(&mirrored))
                .unwrap();
        assert_ne!(cycle_b.cycle_id, cycle_a.cycle_id);

        let report = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            report.as_ref().is_none_or(|report| report.items.is_empty()),
            "cycle A's mirrored rows surfaced as operator steering under cycle B: {report:?}"
        );

        let edited = doc(
            "- 📥 do [#queuetreegutter]\n- 🚧 [#subagent:ensurehooks#1] do [#nestedhookdrift] and also the gutter\n- review the release notes\n",
        );
        std::fs::write(&file, &edited).unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("operator edits produce a report");
        let texts: Vec<_> = report
            .items
            .iter()
            .map(|item| item.verbatim.as_str())
            .collect();
        assert_eq!(texts.len(), 2, "{report:?}");
        assert!(
            texts
                .iter()
                .any(|text| text.contains("and also the gutter")),
            "{texts:?}"
        );
        assert!(texts.contains(&"review the release notes"), "{texts:?}");

        // A re-seed absorbs the inherited ownership into its own baseline.
        seed_for_cycle(&file, &cycle_b.cycle_id, &edited, None, Vec::new()).unwrap();
        let state = agent_doc_cycle_state_io::load(&file).unwrap().unwrap();
        assert!(state.inherited_queue_owned_ids.is_empty(), "{state:?}");
    }

    /// agent-doc-bugs.md 2026-11-04: the hook delivered the same items twice
    /// under two tokens. The closeout report (a boundary consumer) found the
    /// seeded base stale, fell back to the committed baseline, and wrote that
    /// fallback into the hook consumer; the next hook call resolved the stale
    /// base again, re-initialized, and re-delivered everything.
    #[test]
    fn closeout_fallback_does_not_make_the_hook_redeliver_what_it_surfaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n{rows}<!-- /agent:queue -->\n"
            )
        };
        let baseline = doc("");
        std::fs::write(&file, &baseline).unwrap();
        let cycle_a =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle_a.cycle_id, &baseline, None, Vec::new()).unwrap();
        close_cycle(&file, &baseline);
        agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline)).unwrap();

        let with_x = doc("- fix the flaky test\n");
        std::fs::write(&file, &with_x).unwrap();
        let first = observe(&file, CONSUMER_HOOK, true).unwrap().expect("first");
        assert_eq!(first.items.len(), 1, "{first:?}");

        // Cycle B commits the document as it stands; its closeout report runs.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &with_x,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &with_x);
        if let Some(prepared) = prepare_closeout(&file).unwrap() {
            prepared.acknowledge(&file).unwrap();
        }

        let again = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            again.as_ref().is_none_or(|report| report.items.is_empty()),
            "the hook re-delivered an item it already surfaced: {again:?}"
        );
        std::fs::write(&file, doc("- fix the flaky test\n- and bump the version\n")).unwrap();
        let next = observe(&file, CONSUMER_HOOK, true).unwrap().expect("next");
        let texts: Vec<_> = next
            .items
            .iter()
            .map(|item| item.verbatim.as_str())
            .collect();
        assert_eq!(texts, ["and bump the version"], "{next:?}");
    }

    /// `#steerpairurl` (agent-doc-bugs.md 2026-12-03): when the hook's
    /// watermark is a committed-baseline fallback for the outgoing base, the
    /// next seed's `#claimedsteerwake` carry reads the hook's progress. It
    /// used to read the outgoing base's static admitted queue instead, so an
    /// edit the hook had already forwarded to the owner was carried and
    /// forwarded again (and the 07:41Z seed carried a stale row from it).
    #[test]
    fn seed_carry_reads_the_hooks_fallback_progress_not_the_admitted_base() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n{rows}<!-- /agent:queue -->\n"
            )
        };
        let url = "https://github.com/btakita/agent-doc/issues/126";
        let admitted = doc(&format!("- #gh-fix {url}\n- other work\n"));
        let edited_row = format!("#gh-fix {url}: note this is in a Coder environment");
        let edited = doc(&format!("- {edited_row}\n- other work\n"));
        std::fs::write(&file, &edited).unwrap();

        // The outgoing base is the admitted queue; the hook surfaced the edit
        // under a committed-baseline fallback that stands for that base.
        let base = SteeringWatermark::seed("cycle-a", &admitted, None, Vec::new());
        let mut hook = SteeringWatermark::seed(
            &format!("committed:{}", core::content_hash(&edited)),
            &edited,
            None,
            Vec::new(),
        );
        hook.fallback_of = Some(base.identity());
        let root = project_root(&file).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        for (kind, watermark) in [("base", &base), (CONSUMER_HOOK, &hook)] {
            agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
                &conn,
                &state_key(kind, &file),
                &serde_json::to_string(watermark).unwrap(),
                now_ms(),
            )
            .unwrap();
        }
        agent_doc_queue_io::queue_claim::claim(&file, &edited_row, "subagent:gh126", 7200).unwrap();

        seed_for_cycle(&file, "cycle-b", &edited, None, Vec::new()).unwrap();
        let seeded = load_watermark(&conn, &state_key("base", &file))
            .unwrap()
            .unwrap();
        assert_eq!(
            seeded.acknowledged_queue,
            vec![edited_row.clone(), "other work".to_string()],
            "the hook already forwarded this edit; the seed must not carry it again"
        );
    }

    #[test]
    fn captured_response_filter_preserves_adjacent_operator_edit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let (baseline, response, applied) = assistant_lineage_fixture();
        let operator_prompt = "Also verify that the queue stayed synchronized.";
        let applied = applied.replace(
            "<!-- /agent:exchange -->",
            &format!("\n{operator_prompt}\n<!-- /agent:exchange -->"),
        );
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, baseline, None, Vec::new()).unwrap();
        std::fs::write(&file, &applied).unwrap();
        capture_response_body(&file, response, baseline);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &applied,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &applied);

        let prepared = prepare_closeout(&file)
            .unwrap()
            .expect("operator edit should produce a boundary observation");
        let report = prepared.report.as_ref().expect("operator report");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(report.items[0].verbatim, operator_prompt);
        prepared.acknowledge(&file).unwrap();
        assert_eq!(
            crate::absorbed_steering::unanswered_prompts(&file).unwrap(),
            vec![operator_prompt.to_string()]
        );
    }

    /// A terminal recovery can supersede the response cycle with a synthetic
    /// committed cycle. The active projection then has no capture id, but the
    /// append-only capture remains authoritative and its landed queue echoes
    /// must not become post-closeout exchange steering.
    #[test]
    fn materialized_capture_survives_synthetic_terminal_cycle_for_steering_lineage() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange -->\nOperator request.\n<!-- agent:boundary:base -->\n<!-- /agent:exchange -->\n";
        let response_body = concat!(
            "> **Queue prompt:** ☑️ [#reported] closeout effect\n",
            "  copied explanatory detail\n\n",
            "> **Queue prompt:** ☑️ [#format] print the response child\n\n",
            "### Re: reported results\n\n",
            "Both reported results were integrated.\n",
        );
        let response = format!(
            "<!-- patch:exchange mode=\"append\" -->\n{response_body}<!-- /patch:exchange -->\n"
        );
        let operator_prompt = "❯ Preserve this operator-authored prompt child.";
        let applied = baseline.replace(
            "<!-- agent:boundary:base -->",
            &format!("{response_body}\n<!-- agent:boundary:landed -->\n{operator_prompt}"),
        );
        std::fs::write(&file, baseline).unwrap();
        let response_cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &response_cycle.cycle_id, baseline, None, Vec::new()).unwrap();
        std::fs::write(&file, &applied).unwrap();
        capture_response_body(&file, &response, baseline);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &applied,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_cycle_state_io::mark_abandoned(
            &file,
            "terminal_recovery",
            Some(&applied),
            Some(&applied),
        )
        .unwrap();
        close_cycle(&file, &applied);
        let terminal = agent_doc_cycle_state_io::load_with_closeout_projection(&file)
            .unwrap()
            .unwrap();
        assert!(terminal.cycle_id.starts_with("synthetic-"), "{terminal:?}");
        assert!(terminal.capture_id.is_none(), "{terminal:?}");

        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("the operator prompt child should still surface");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(report.items[0].verbatim, operator_prompt);
        assert_eq!(
            crate::absorbed_steering::unanswered_prompts(&file).unwrap(),
            vec![operator_prompt.to_string()],
            "the committed operator prompt child must remain carried forward"
        );
    }

    #[test]
    fn missing_captured_response_body_fails_closed_without_advancing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let (baseline, response, applied) = assistant_lineage_fixture();
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, baseline, None, Vec::new()).unwrap();
        std::fs::write(&file, &applied).unwrap();
        let response_sha256 = agent_doc_hash::content_hash(response);
        agent_doc_cycle_state_io::mark_response_captured(
            &file,
            "assistant-lineage-test-capture",
            Some(&applied),
            Some(&applied),
            &response_sha256,
            Some(&cycle.cycle_id),
        )
        .unwrap();
        close_cycle(&file, &applied);

        let err = prepare_closeout(&file).unwrap_err();
        assert!(
            format!("{err:#}").contains("missing captured-response body"),
            "{err:#}"
        );

        // Repairing the exact lineage lets the same unadvanced observation be
        // retried and then suppressed normally.
        capture_response_body(&file, response, baseline);
        let prepared = prepare_closeout(&file)
            .unwrap()
            .expect("watermark must remain retryable");
        assert!(
            prepared
                .report
                .as_ref()
                .is_none_or(|report| report.items.is_empty()),
            "{:?}",
            prepared.report
        );
    }

    /// The operator report: a `#subagents` queue addition made after the seed,
    /// with no PostToolUse hook ever running, must reach the agent in the
    /// `respond` terminal report exactly once, as a dispatch directive; a
    /// `steering` poll after close must still show it.
    #[test]
    fn closeout_report_carries_a_hookless_subagent_addition_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 600000\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        // The closeout consumed the current head; the operator's line stays.
        let closed = baseline.replace("- current task\n", "- #subagents do [#preflightdeadline]\n");
        std::fs::write(&file, &closed).unwrap();
        // A closeout that deferred (cycle still open) does not report yet and
        // does not advance the watermark.
        let mut deferred = Vec::new();
        emit_closeout_steering(&file, &mut deferred);
        assert!(
            deferred.is_empty(),
            "{}",
            String::from_utf8_lossy(&deferred)
        );
        close_cycle(&file, &closed);

        let mut out = Vec::new();
        emit_closeout_steering(&file, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with(core::CLOSEOUT_STEERING_MARKER), "{text}");
        assert!(text.contains("dispatch=subagent"), "{text}");
        assert!(
            text.contains("verbatim: #subagents do [#preflightdeadline]"),
            "{text}"
        );
        assert!(text.contains("DISPATCH NOW"), "{text}");
        assert!(
            text.contains("agent-doc queue claim") && text.contains("--item '#preflightdeadline'"),
            "{text}"
        );
        assert!(
            !text.contains("REMOVED the queue item"),
            "consuming the finished head is not steering: {text}"
        );
        assert_eq!(text.matches("[steering ").count(), 1, "{text}");

        // Exactly once on the agent channel: a second closeout (e.g. the
        // post-commit session-check) is silent.
        let mut again = Vec::new();
        emit_closeout_steering(&file, &mut again);
        assert!(again.is_empty(), "{}", String::from_utf8_lossy(&again));

        // A steering poll after close still shows it (its own consumer) once
        // the operator's edit is quiet for the debounce window.
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        let peek = observe(&file, CONSUMER_CLI, false).unwrap().expect("peek");
        assert_eq!(peek.items.len(), 1, "{peek:?}");
        assert!(peek.after_close);
        assert_eq!(peek.items[0].dispatch, core::SteeringDispatch::Subagent);
        assert!(peek.render().unwrap().contains("DISPATCH NOW"));
        // Peek never advances.
        assert_eq!(
            observe(&file, CONSUMER_CLI, true)
                .unwrap()
                .unwrap()
                .items
                .len(),
            1
        );
    }

    /// GH #162: stale-lock repair marked the cycle committed while the selected
    /// head and owning harness turn were still open. Explicit steering must use
    /// in-turn wording, and the closeout renderer must remain silent.
    #[test]
    fn explicit_send_to_terminalized_cycle_with_live_head_addresses_now() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 600000\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let sent = baseline.replace(
            "- current task\n",
            "- 🚧 current task\n- publish the release\n",
        );
        std::fs::write(&file, &sent).unwrap();
        record_explicit_send(&file).unwrap();
        // Models repair_preflight_stale_lock committing marker bookkeeping
        // without consuming/responding to the selected head.
        close_cycle(&file, &sent);

        let mut closeout = Vec::new();
        emit_closeout_steering(&file, &mut closeout);
        assert!(
            closeout.is_empty(),
            "{}",
            String::from_utf8_lossy(&closeout)
        );

        let report = observe(&file, CONSUMER_HOOK, false)
            .unwrap()
            .expect("in-turn steering report");
        assert!(!report.after_close, "{report:?}");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert!(report.items[0].explicit);
        assert_eq!(report.items[0].dispatch, core::SteeringDispatch::AddressNow);
        let rendered = report.render().unwrap();
        assert!(rendered.starts_with(core::STEERING_MARKER), "{rendered}");
        assert!(
            !rendered.contains("Your response is already committed"),
            "{rendered}"
        );
        assert!(rendered.contains("Address it in THIS turn"), "{rendered}");
    }

    #[test]
    fn closeout_report_skips_what_the_hook_already_surfaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let mid = baseline.replace("- current task\n", "- current task\n- first addition\n");
        std::fs::write(&file, &mid).unwrap();
        assert_eq!(
            observe(&file, CONSUMER_HOOK, true)
                .unwrap()
                .unwrap()
                .items
                .len(),
            1
        );
        let late = mid
            .replace("- current task\n", "")
            .replace("- first addition\n", "- first addition\n- late addition\n");
        std::fs::write(&file, &late).unwrap();
        close_cycle(&file, &late);
        let mut out = Vec::new();
        emit_closeout_steering(&file, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("verbatim: late addition"), "{text}");
        assert!(!text.contains("first addition"), "{text}");
        assert!(text.contains("dispatch=drain_after_current"), "{text}");
    }

    #[test]
    fn open_cycle_surfaces_steering_once_through_the_hook_consumer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- new work\n"),
        )
        .unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("report");
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].verbatim, "new work");
        let context = report.render().unwrap();
        assert!(
            context.contains("dispatch=drain_after_current"),
            "{context}"
        );
        // Exactly once: the same document never re-injects.
        assert_eq!(observe(&file, CONSUMER_HOOK, true).unwrap(), None);
        // Consumers are independent: the CLI still sees it once.
        assert_eq!(
            observe(&file, CONSUMER_CLI, true)
                .unwrap()
                .unwrap()
                .items
                .len(),
            1
        );
    }

    /// `#queueeditselfsteer`: the coordinator's own `queue edit` of the row its
    /// turn is executing, and the binary's lifecycle repaint of another row, are
    /// recorded agent writes. Neither comes back to the turn as operator
    /// steering; an operator edit made afterwards still does, once.
    #[test]
    fn recorded_agent_queue_writes_never_return_as_operator_steering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let doc = |queue: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue subagents -->\n{queue}<!-- /agent:queue -->\n"
            )
        };
        // A write recorded before the cycle was admitted is already part of
        // the admitted baseline; the seed starts past it.
        let earlier = doc("- fix the alpha parser\n- update the beta table\n");
        std::fs::write(&file, &earlier).unwrap();
        agent_doc_snapshot_io::record_agent_queue_write(
            &file,
            &doc("- fix alpha\n- update the beta table\n"),
            &earlier,
            "queue_row_edit",
        )
        .unwrap();
        let baseline = earlier;
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        )
        .unwrap();

        // The coordinator edits its own running row, then a report repaints
        // the other row `🔄` with a stays-open note.
        let edited =
            doc("- fix the alpha parser and add the gamma test\n- update the beta table\n");
        let repainted = doc(
            "- fix the alpha parser and add the gamma test\n- 🔄 update the beta table (stays open: integration pending)\n",
        );
        for (before, after, source) in [
            (&baseline, &edited, "queue_row_edit"),
            (&edited, &repainted, "queue_claim_runtime_projection"),
        ] {
            std::fs::write(&file, after).unwrap();
            assert!(
                agent_doc_snapshot_io::record_agent_queue_write(&file, before, after, source)
                    .unwrap()
                    .is_some()
            );
        }
        for consumer in [CONSUMER_HOOK, CONSUMER_CLI] {
            let report = observe(&file, consumer, true).unwrap();
            assert!(
                report.as_ref().is_none_or(|report| report.items.is_empty()),
                "{consumer}: the agent's own queue writes are not operator steering: {report:?}"
            );
        }

        // A genuine operator edit of the running row still steers, once,
        // against the agent's text.
        std::fs::write(
            &file,
            doc("- fix the alpha parser only\n- 🔄 update the beta table (stays open: integration pending)\n"),
        )
        .unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("operator edit steers");
        assert_eq!(report.items.len(), 1, "{:?}", report.items);
        assert!(report.items[0].current_item);
        assert_eq!(
            report.items[0].previous.as_deref(),
            Some("fix the alpha parser and add the gamma test")
        );
        let context = report.render().unwrap();
        assert!(!context.contains("change=deleted"), "{context}");
        assert!(!context.contains("dispatch=subagent"), "{context}");
        assert!(
            observe(&file, CONSUMER_HOOK, true)
                .unwrap()
                .is_none_or(|report| report.items.is_empty())
        );
    }

    /// The structured `focus_task_id` field is the focus. A `#` token in the
    /// tool command is not, and a missing or blank field stays unknown.
    #[test]
    fn post_tool_use_focus_is_the_structured_field_not_a_hash_token_in_the_command() {
        let command = serde_json::json!({"command": "echo #gamma #delta"});
        let with_focus = serde_json::json!({
            "session_id": "sess",
            "cwd": "/tmp",
            "focus_task_id": "beta",
            "tool_input": command,
            "tool_name": "run_terminal_command",
        });
        let input: PostToolUseInput = serde_json::from_value(with_focus).unwrap();
        assert_eq!(input.structured_focus_id(), Some("beta"));

        let hashed = serde_json::json!({
            "session_id": "sess",
            "cwd": "/tmp",
            "focus_task_id": "#BETA",
            "tool_input": command,
        });
        let input: PostToolUseInput = serde_json::from_value(hashed).unwrap();
        assert_eq!(input.structured_focus_id(), Some("#BETA"));
        assert_ne!(input.structured_focus_id(), Some("gamma"));
        assert_ne!(input.structured_focus_id(), Some("delta"));

        let absent = serde_json::json!({
            "session_id": "sess",
            "cwd": "/tmp",
            "tool_input": command,
        });
        let input: PostToolUseInput = serde_json::from_value(absent).unwrap();
        assert_eq!(input.structured_focus_id(), None);

        let blank = serde_json::json!({
            "session_id": "sess",
            "cwd": "/tmp",
            "focus_task_id": "  ",
            "tool_input": {"command": "echo #gamma"},
        });
        let input: PostToolUseInput = serde_json::from_value(blank).unwrap();
        assert_eq!(input.structured_focus_id(), None);
    }

    /// A `PostToolUse` envelope as Grok 1.0.70 sends it to a hook loaded from
    /// the project's Claude-format `.claude/settings.json`: camelCase keys plus
    /// Claude's snake_case aliases of the top-level keys.
    fn grok_post_tool_use_payload(session: &str, cwd: &Path, subagent: Option<&str>) -> String {
        let mut payload = serde_json::json!({
            "hookEventName": "post_tool_use",
            "hook_event_name": "PostToolUse",
            "sessionId": session,
            "session_id": session,
            "cwd": cwd,
            "workspaceRoot": cwd,
            "timestamp": "2026-11-04T19:59:20Z",
            "permissionMode": "default",
            "permission_mode": "default",
            "toolName": "run_terminal_command",
            "tool_name": "run_terminal_command",
            "toolInput": {"command": "gh pr view 207"},
            "tool_input": {"command": "gh pr view 207"},
            "toolInputTruncated": false,
            "toolUseId": "tool-1",
            "tool_use_id": "tool-1",
            "toolResult": {"type": "Bash", "command": "gh pr view 207", "exit_code": 0, "output_for_prompt": "ok"},
            "tool_response": {"type": "Bash", "command": "gh pr view 207", "exit_code": 0, "output_for_prompt": "ok"},
            "toolResultTruncated": false,
        });
        if let Some(kind) = subagent {
            payload["subagentType"] = serde_json::json!(kind);
        }
        payload.to_string()
    }

    /// Grok runs `agent-doc hook steering-post-tool-use` from the Claude-format
    /// settings file. Its envelope must parse, a subagent's tool call must not
    /// consume the owner's steering, and the owner gets the PostToolUse
    /// `additionalContext` envelope Grok injects next to the tool result.
    #[test]
    fn grok_shaped_post_tool_use_payload_delivers_steering_to_the_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        agent_doc_codex_hook_io::save_state(
            &root,
            &agent_doc_codex_hook_io::SessionState {
                session_id: "grok-sess".into(),
                identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: file.display().to_string(),
                last_turn_id: String::new(),
                last_prompt: "agent-doc plan.md".into(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 1,
            },
        )
        .unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let owner = grok_post_tool_use_payload("grok-sess", &root, None);
        let input: PostToolUseInput = serde_json::from_str(&owner).unwrap();
        assert_eq!(input.session_id, "grok-sess");
        assert!(!input.is_subagent());
        assert_eq!(post_tool_use_response(&owner).unwrap(), None);

        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- also review PR 207\n"),
        )
        .unwrap();
        // A Grok subagent's tool call is silent and consumes nothing.
        let subagent = grok_post_tool_use_payload("grok-sess", &root, Some("explore"));
        assert_eq!(post_tool_use_response(&subagent).unwrap(), None);

        // The first owner tool call after the edit settles delivers it.
        let output = post_tool_use_response(&owner)
            .unwrap()
            .expect("owner receives steering");
        assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let expanded = take_steering_surrogate(&file, compact_token(context)).unwrap();
        assert!(expanded.contains("also review PR 207"), "{expanded}");
        assert_eq!(post_tool_use_response(&owner).unwrap(), None);
    }

    /// Latency is bounded by the settle window, not by a later explicit send:
    /// a row typed during the turn is held while it is still being typed, and
    /// the first owner tool call after the document goes quiet delivers it.
    #[test]
    fn grok_hook_delivers_a_new_nested_row_on_the_first_tool_call_after_it_settles() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 1500\n---\n# S\n\n<!-- agent:queue -->\n- current task\n- https://example.test/pull/207\n  - ~~#review~~\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        agent_doc_codex_hook_io::save_state(
            &root,
            &agent_doc_codex_hook_io::SessionState {
                session_id: "grok-sess".into(),
                identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: file.display().to_string(),
                last_turn_id: String::new(),
                last_prompt: "agent-doc plan.md".into(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 1,
            },
        )
        .unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let owner = grok_post_tool_use_payload("grok-sess", &root, None);

        std::fs::write(
            &file,
            baseline.replace("  - ~~#review~~\n", "  - ~~#review~~\n  - #review\n"),
        )
        .unwrap();
        no_quiet_evidence(&file);
        assert_eq!(
            post_tool_use_response(&owner).unwrap(),
            None,
            "still inside the settle window: held, not delivered"
        );
        backdate(&file);
        let output = post_tool_use_response(&owner)
            .unwrap()
            .expect("the first tool call after the edit settles delivers it");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let expanded = take_steering_surrogate(&file, compact_token(context)).unwrap();
        assert!(
            expanded.contains("prompt: https://example.test/pull/207: #review"),
            "{expanded}"
        );
        assert_eq!(post_tool_use_response(&owner).unwrap(), None);
    }

    /// `agent-doc-bugs.md` is about 1.2MB, almost all of it one exchange of
    /// repeated `### Re:` headings, plus a run of short free-text rows that
    /// share a prefix. The Grok `post_tool_use` hook has a 10s budget. This
    /// is that shape: the hook reads the run component's rows and must not
    /// character-diff the hunk or tree-sitter the exchange.
    #[test]
    fn post_tool_use_on_a_bugs_sized_exchange_stays_inside_the_hook_budget() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("plan.md");
        let rows = |token: &str| -> String {
            (0..90)
                .map(|index| {
                    format!(
                        "- followup shared prefix row {index:04} {}\n",
                        format!("{token} ").repeat(40)
                    )
                })
                .collect()
        };
        let mut exchange = String::new();
        let paragraph = "Noted `inline code` in the tool result and left the run rows alone.\n\n";
        while exchange.len() < 1_100_000 {
            exchange.push_str("### Re: topic\n\n");
            exchange.push_str(paragraph);
        }
        let document = |queue: &str, exchange_body: &str| -> String {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# Bugs\n\n\
                 ## Run <!-- agent:run id=\"main\" subagents -->\n\
                 {queue}<!-- /agent:run -->\n\n\
                 ## Loop <!-- agent:loop interval=\"1h\" priority keep stop -->\n\
                 <!-- /agent:loop -->\n\n\
                 ## Exchange <!-- agent:exchange -->\n\
                 {exchange_body}<!-- /agent:exchange -->\n"
            )
        };
        let baseline = document(&rows("alpha"), &exchange);
        assert!(
            baseline.len() > 1_100_000,
            "fixture is smaller than agent-doc-bugs.md: {} bytes",
            baseline.len()
        );
        std::fs::write(&file, &baseline).unwrap();
        agent_doc_codex_hook_io::save_state(
            &root,
            &agent_doc_codex_hook_io::SessionState {
                session_id: "grok-sess".into(),
                identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: file.display().to_string(),
                last_turn_id: String::new(),
                last_prompt: "agent-doc plan.md".into(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 1,
            },
        )
        .unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, &baseline, None, Vec::new()).unwrap();
        let owner = grok_post_tool_use_payload("grok-sess", &root, None);
        let edited = document(
            &rows("omega"),
            &format!("{exchange}A later tool result mentioned `code` and <span>.\n"),
        );
        std::fs::write(&file, &edited).unwrap();
        let parses_before = agent_doc_queue::derived_memo::derived_stats().document_parses;
        let large_before = agent_doc_element::element::large_parse_evaluations();
        let started = std::time::Instant::now();
        let output = post_tool_use_response_bounded(&owner);
        let elapsed = started.elapsed();
        let parses = agent_doc_queue::derived_memo::derived_stats().document_parses - parses_before;
        let large = agent_doc_element::element::large_parse_evaluations() - large_before;
        eprintln!(
            "bugs-sized post_tool_use elapsed={elapsed:?} document_parses={parses} large_parses={large} bytes={}",
            edited.len()
        );
        assert!(
            output.is_ok(),
            "hook failed after {:?}: {output:?} (document_parses={parses}, large_parses={large})",
            elapsed
        );
        // The release hook's harness budget is 10s (`POST_TOOL_USE_HARNESS_BUDGET`).
        // This binary is unoptimized and the batched CI suite runs it beside
        // other test threads. That measured 8.7s on ubuntu-latest while the
        // parse counters stayed bounded (one-thread local debug is about 4s).
        // The ceiling is that CI sample plus headroom. Line-diffing the
        // exchange again exceeds the 10s release budget on a fast machine, so
        // it cannot pass here.
        assert!(
            elapsed < std::time::Duration::from_secs(15),
            "bugs-sized post_tool_use took {elapsed:?} (document_parses={parses}, large_parses={large})"
        );
        assert_eq!(
            parses, 0,
            "the hook tree-sitter parsed the whole document, exchange included"
        );
        assert!(large <= 4, "the hook reparsed the whole body {large} times");
    }

    #[test]
    fn post_tool_use_hook_emits_the_harness_envelope_then_stays_silent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        agent_doc_codex_hook_io::save_state(
            &root,
            &agent_doc_codex_hook_io::SessionState {
                session_id: "sess-1".into(),
                identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: file.display().to_string(),
                last_turn_id: String::new(),
                last_prompt: "agent-doc plan.md".into(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 1,
            },
        )
        .unwrap();
        let payload = serde_json::json!({
            "session_id": "sess-1",
            "cwd": root,
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "cargo build"},
            "tool_response": {"stdout": "ok"},
        })
        .to_string();
        // No seeded cycle yet: silent.
        assert_eq!(post_tool_use_response(&payload).unwrap(), None);

        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        // Seeded, nothing new: silent.
        assert_eq!(post_tool_use_response(&payload).unwrap(), None);

        std::fs::write(
            &file,
            baseline.replace(
                "- current task\n",
                "- current task\n- #subagents fix issue 111\n",
            ),
        )
        .unwrap();
        let output = post_tool_use_response(&payload)
            .unwrap()
            .expect("steering output");
        assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(context.lines().count(), 1, "{context}");
        assert!(context.contains("agent-doc steering"), "{context}");
        assert!(!context.contains("#subagents fix issue 111"), "{context}");
        let expanded = take_steering_surrogate(&file, compact_token(context)).unwrap();
        assert!(expanded.starts_with(core::STEERING_MARKER), "{expanded}");
        assert!(expanded.contains("dispatch=subagent"), "{expanded}");
        assert!(expanded.contains("#subagents fix issue 111"), "{expanded}");
        assert!(take_steering_surrogate(&file, compact_token(context)).is_err());
        // Exactly once.
        assert_eq!(post_tool_use_response(&payload).unwrap(), None);
    }

    fn backdate(file: &Path) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
    }

    /// The 2026-10-03 incident (`#steeringwake`): the cycle closed, the agent
    /// went idle, and the operator queued `#subagent: <issue>` items. The idle
    /// wake must see them, must not consume them (the woken turn's hook or
    /// boundary report still delivers them exactly once), and must skip items
    /// a worker already claimed.
    #[test]
    fn idle_wake_sees_post_close_additions_without_consuming_and_skips_claims() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 600000\nprompt_presets:\n  '#subagents': 'run the remaining items in subagents'\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- release + publish\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let closed = baseline.replace("- current task\n", "");
        std::fs::write(&file, &closed).unwrap();
        close_cycle(&file, &closed);
        let mut report = Vec::new();
        emit_closeout_steering(&file, &mut report);

        // Nothing new since the boundary report: no wake.
        assert!(observe_for_wake(&file).unwrap().items.is_empty());

        let added = closed.replace(
            "- release + publish\n",
            "- #subagent: https://github.com/btakita/agent-doc/issues/116\n\
             - #subagent: https://github.com/btakita/agent-doc/issues/117\n\
             - release + publish\n",
        );
        std::fs::write(&file, &added).unwrap();
        // Still being typed (inside the debounce window): held, with exactly
        // one scheduled re-observation instead of a poll.
        let typing = observe_for_wake(&file).unwrap();
        assert!(typing.items.is_empty(), "{typing:?}");
        assert_eq!(typing.pending, 2);
        assert!(typing.recheck_after_ms.is_some_and(|ms| ms <= 600_000));

        backdate(&file);
        let wake = observe_for_wake(&file).unwrap();
        assert_eq!(wake.items.len(), 2, "{wake:?}");
        assert!(
            wake.items
                .iter()
                .all(|item| item.dispatch == core::SteeringDispatch::Subagent)
        );
        assert!(!wake.fingerprint.is_empty());
        // Non-consuming: the same set, the same fingerprint.
        assert_eq!(observe_for_wake(&file).unwrap(), wake);

        // A worker claims one: it is in flight elsewhere and never wakes.
        agent_doc_queue_io::queue_claim::claim(
            &file,
            "#subagent: https://github.com/btakita/agent-doc/issues/116",
            "subagent:gh-116",
            3600,
        )
        .unwrap();
        let after_claim = observe_for_wake(&file).unwrap();
        assert_eq!(after_claim.items.len(), 1, "{after_claim:?}");
        assert!(after_claim.items[0].verbatim.ends_with("/117"));
        assert_ne!(after_claim.fingerprint, wake.fingerprint);

        // The agent channel still delivers the unclaimed one: the wake ate
        // nothing. The claimed addition is the claimer's own bookkeeping
        // (`#selfsteer`): the coordinator claimed it with exactly that text.
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        assert!(hook.items[0].verbatim.ends_with("/117"), "{hook:?}");
        assert!(hook.after_close);
        // ...and once surfaced there, nothing is left to wake for.
        assert!(observe_for_wake(&file).unwrap().items.is_empty());

        // `#claimdispatchidentity`: the operator re-tags the CLAIMED line
        // while its subagent works. The edit is the same work, still claimed,
        // so it never wakes the session as new steering.
        let retagged = added.replace(
            "- #subagent: https://github.com/btakita/agent-doc/issues/116\n",
            "- #subagents: #gh-fix https://github.com/btakita/agent-doc/issues/116\n",
        );
        assert_ne!(retagged, added);
        std::fs::write(&file, &retagged).unwrap();
        backdate(&file);
        let after_edit = observe_for_wake(&file).unwrap();
        assert!(after_edit.items.is_empty(), "{after_edit:?}");

        // Changing the claimed line's issue in place wakes the coordinator,
        // routed to the claim's owner (`#claimfollowedit`): the claim follows
        // its line, so the owner decides, and no second worker is offered.
        let retargeted = retagged.replace("issues/116", "issues/118");
        std::fs::write(&file, &retargeted).unwrap();
        backdate(&file);
        let after_retarget = observe_for_wake(&file).unwrap();
        assert_eq!(after_retarget.items.len(), 1, "{after_retarget:?}");
        assert!(after_retarget.items[0].verbatim.ends_with("/118"));
        assert_eq!(
            after_retarget.items[0].dispatch,
            core::SteeringDispatch::ForwardToOwner,
            "{after_retarget:?}"
        );
        assert_eq!(
            after_retarget.items[0].owner.as_deref(),
            Some("subagent:gh-116")
        );
    }

    /// Pin a document's mtime in the future: the settle gate then has no
    /// document-quiet evidence (quiet = 0), exactly like a live editor-attached
    /// document whose edit timestamp is unknown (`document_changed_ms = None`).
    fn no_quiet_evidence(file: &Path) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
    }

    /// `#fixthrashingbackground`: the idle wake must not poll a held steering
    /// candidate forever.
    ///
    /// Live 2026-10-12 (haiven-dev): with an editor attached the settle gate has
    /// no edit timestamp, and the wake never advances its watermark, so every
    /// observation saw the candidate for the first time, held it, and asked for
    /// another re-observation — a full-document controller read each time, on
    /// every idle supervisor, indefinitely. The wake's in-process carry is the
    /// settle evidence: the candidate settles after one window and the
    /// re-observation requests stop.
    #[test]
    fn idle_wake_settles_a_held_candidate_instead_of_rechecking_forever() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        // A short max hold: whichever gate answers (the learned one is on by
        // default and may call the item still-being-typed), a candidate with
        // settle evidence is delivered within it.
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_steering_max_hold_ms = 300\n",
        )
        .unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 200\n---\n# S\n\n<!-- agent:queue -->\n- current task\n- release\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let closed = baseline.replace("- current task\n", "");
        std::fs::write(&file, &closed).unwrap();
        close_cycle(&file, &closed);
        emit_closeout_steering(&file, &mut Vec::new());
        let added = closed.replace("- release\n", "- fix the flaky login test.\n- release\n");
        std::fs::write(&file, &added).unwrap();
        no_quiet_evidence(&file);
        let window = std::time::Duration::from_millis(350);

        // Without settle evidence (the pre-fix wake): held on every
        // observation, each one asking to be re-observed. This is the poll.
        for _ in 0..3 {
            let observation = observe_for_wake(&file).unwrap();
            assert!(observation.items.is_empty(), "{observation:?}");
            assert_eq!(observation.pending, 1, "{observation:?}");
            assert!(observation.recheck_after_ms.is_some(), "{observation:?}");
            std::thread::sleep(window);
        }

        // With the supervisor's carry: held once, then settled, then silent.
        let mut carry = WakeSettleCarry::default();
        let first = observe_for_wake_with(&file, &mut carry).unwrap();
        assert!(first.items.is_empty(), "{first:?}");
        assert!(first.recheck_after_ms.is_some(), "{first:?}");
        assert_eq!(carry.tracked(), 1);
        std::thread::sleep(window);
        let settled = observe_for_wake_with(&file, &mut carry).unwrap();
        assert_eq!(settled.items.len(), 1, "{settled:?}");
        assert_eq!(settled.recheck_after_ms, None, "{settled:?}");
        // Idle and unchanged: no further re-observation is ever requested, and
        // the wake still does not consume the item.
        for _ in 0..3 {
            let again = observe_for_wake_with(&file, &mut carry).unwrap();
            assert_eq!(again.recheck_after_ms, None, "{again:?}");
            assert_eq!(again.fingerprint, settled.fingerprint);
        }
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(hook.items.len() + hook.pending, 1, "{hook:?}");
    }

    /// The carry belongs to one watermark: a re-seeded cycle starts fresh.
    #[test]
    fn wake_settle_carry_never_crosses_a_reseed() {
        let mut carry = WakeSettleCarry::default();
        let mut first = SteeringWatermark::seed("cycle-1", "base", None, Vec::new());
        first.pending.insert(
            "k".to_string(),
            core::PendingObservation {
                content_hash: "h".to_string(),
                first_seen_ms: 1,
                item_started_ms: None,
                item_started_chars: None,
            },
        );
        carry.remember(Some(&first));
        let mut same = SteeringWatermark::seed("cycle-1", "base", None, Vec::new());
        carry.merge_into(&mut same);
        assert_eq!(same.pending.len(), 1);
        let mut reseeded = SteeringWatermark::seed("cycle-2", "base", None, Vec::new());
        carry.merge_into(&mut reseeded);
        assert!(reseeded.pending.is_empty());
        carry.remember(None);
        assert_eq!(carry.tracked(), 0);
    }

    /// The operator's complaint: a diagnostic `agent-doc steering` read
    /// consumed steering. A consuming poll must never suppress the idle wake.
    #[test]
    fn a_consuming_steering_poll_never_suppresses_the_idle_wake() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();
        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- new work\n"),
        )
        .unwrap();
        backdate(&file);
        assert_eq!(observe_for_wake(&file).unwrap().items.len(), 1);
        assert_eq!(
            observe(&file, CONSUMER_CLI, true)
                .unwrap()
                .unwrap()
                .items
                .len(),
            1
        );
        assert_eq!(observe_for_wake(&file).unwrap().items.len(), 1);
    }

    /// `#steergatelog`: every consuming observation records its settle
    /// decisions with features, and the outcome labels attach from what the
    /// operator does next: the held fragment was right to hold (on time), the
    /// delivered line the operator immediately re-edited was premature.
    #[test]
    fn consuming_observations_log_each_settle_decision_with_its_outcome() {
        use crate::steering_gate_log::{GateLabel, GatePhase, export_dataset};
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent: codex\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        seed_for_cycle(&file, "cycle-1", baseline, Some("current task"), Vec::new()).unwrap();
        let with = |line: &str| {
            baseline.replace("- current task\n", &format!("- current task\n- {line}\n"))
        };

        std::fs::write(&file, with("Should we release + publish the")).unwrap();
        let held = observe(&file, CONSUMER_CLI, true).unwrap().unwrap();
        assert!(held.items.is_empty(), "{:?}", held.items);
        std::fs::write(&file, with("Should we release + publish the C++ bindings?")).unwrap();
        let delivered = observe(&file, CONSUMER_CLI, true).unwrap().unwrap();
        assert_eq!(delivered.items.len(), 1, "{:?}", delivered.items);
        std::fs::write(
            &file,
            with("Should we release + publish the C++ bindings? Tag it too."),
        )
        .unwrap();
        observe(&file, CONSUMER_CLI, true).unwrap().unwrap();

        let rows = export_dataset(dir.path(), None, now_ms(), 45_000).unwrap();
        let fragment = rows
            .iter()
            .find(|r| r.row.phase != GatePhase::Delivered)
            .expect("the held fragment is logged");
        assert_eq!(fragment.row.document, "plan.md");
        assert_eq!(fragment.row.consumer, CONSUMER_CLI);
        assert_eq!(fragment.row.harness, "codex");
        assert_eq!(
            fragment.row.features.trailing_token,
            agent_doc_debounce::edit_settle::TrailingToken::Article
        );
        assert_eq!(
            fragment.row.tier,
            agent_doc_debounce::edit_settle::SettleTier::HeldUnfinished
        );
        assert!(fragment.row.superseded_at_ms.is_some());
        assert_eq!(fragment.row.label, Some(GateLabel::OnTime));
        let first_delivery = rows
            .iter()
            .find(|r| {
                r.row.phase == GatePhase::Delivered
                    && r.row.text_hash
                        == core::gate_text_hash("Should we release + publish the C++ bindings?")
            })
            .expect("the delivery is logged");
        assert!(first_delivery.row.re_edited_at_ms.is_some());
        assert_eq!(first_delivery.row.label, Some(GateLabel::Premature));
    }

    #[test]
    fn wake_receipt_round_trips_through_state_db() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "# S\n").unwrap();
        assert_eq!(load_wake_receipt(&file).unwrap(), None);
        record_wake_receipt(&file, "abc123", 2).unwrap();
        assert_eq!(load_wake_receipt(&file).unwrap().as_deref(), Some("abc123"));
    }

    fn bind_session(root: &Path, file: &Path, session_id: &str) {
        agent_doc_codex_hook_io::save_state(
            root,
            &agent_doc_codex_hook_io::SessionState {
                session_id: session_id.to_string(),
                identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: file.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: format!("/agent-doc {}", file.display()),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: Some(true),
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 1,
            },
        )
        .unwrap();
    }

    fn hook_payload(root: &Path, agent_id: Option<&str>) -> String {
        let mut payload = serde_json::json!({
            "session_id": "coord",
            "cwd": root,
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
        });
        if let Some(agent_id) = agent_id {
            payload["agent_id"] = serde_json::json!(agent_id);
            payload["agent_type"] = serde_json::json!("general-purpose");
        }
        payload.to_string()
    }

    /// The external harness kills this hook at ten seconds. A spent internal
    /// budget must produce a useful, successful hook response without sleeping,
    /// starting a second checkpoint, or telling the agent to retry. The
    /// route-owned supervisor continues observing the unacknowledged document.
    #[test]
    fn spent_post_tool_budget_reports_route_owned_in_progress_without_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# Session\n\n<!-- agent:queue -->\n- task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, baseline, Some("task"), Vec::new()).unwrap();
        let edited = baseline.replace("- task\n", "- task\n- inspect issue 42\n");
        std::fs::write(&file, &edited).unwrap();
        bind_session(root, &file, "coord");
        let payload = hook_payload(root, None);

        let output = post_tool_use_response_at_with_checkpoint_and_budget(
            &payload,
            10_000,
            |_, _, _, _| panic!("an exhausted hook must not begin checkpoint work"),
            || true,
        )
        .unwrap()
        .expect("an in-progress hook response");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.contains(POST_TOOL_USE_IN_PROGRESS_MARKER),
            "{context}"
        );
        assert!(context.contains("route-owned supervisor"), "{context}");
        assert!(context.contains("Do not start a duplicate"), "{context}");
        assert!(!context.to_ascii_lowercase().contains("retry"), "{context}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
        let wake = observe_for_wake(&file).unwrap();
        assert_eq!(wake.items.len(), 1, "the supervisor must retain the edit");
        assert_eq!(wake.items[0].verbatim, "inspect issue 42");
    }

    #[test]
    fn owner_post_tool_use_shares_one_unchanged_document_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        let content = "---\nagent_doc_format: template\n---\n\n<!-- agent:queue go -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, content).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, content, None, Vec::new()).unwrap();
        bind_session(root, &file, "coord");

        post_tool_use_response(&hook_payload(root, None)).unwrap();

        let ops = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        let hook_resolutions: Vec<_> = ops
            .lines()
            .filter(|line| line.contains("realtime_doc_resolve "))
            .filter(|line| {
                [
                    "midturn_steering",
                    "status_sync_checkpoint",
                    "place_checkpoint",
                    "subagent_pool_checkpoint",
                    "reported_closeout_midturn",
                ]
                .iter()
                .any(|source| line.contains(&format!("source=session-check:{source} ")))
            })
            .collect();
        assert_eq!(
            hook_resolutions.len(),
            1,
            "unchanged hook checkpoints repeated authority resolution: {hook_resolutions:#?}"
        );
        assert!(hook_resolutions[0].contains("pass=miss"));
    }

    #[test]
    fn status_sync_checkpoint_is_owner_only_periodic_and_additive_to_steering() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        let baseline = concat!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n",
            "<!-- agent:status sync=\"Keep the published release current\" interval=5m -->\n",
            "operator note\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n",
        );
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        bind_session(root, &file, "coord");
        let owner_payload = hook_payload(root, None);
        let started_at_ms = cycle
            .cycle_id
            .strip_prefix("cycle-")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let configured_interval_ms = 5 * 60_000;
        let first_due = started_at_ms + configured_interval_ms;
        let decisions = RefCell::new(VecDeque::from([false, true, false, true, false]));
        let observations = RefCell::new(Vec::new());
        let checkpoint = |file: &Path,
                          cycle: &agent_doc_cycle_state_io::CycleState,
                          content: &str,
                          observed_at_ms: u64| {
            status_sync_checkpoint_with_content(
                file,
                cycle,
                content,
                observed_at_ms,
                |_, _, observation| {
                    observations.borrow_mut().push(observation.clone());
                    Ok(decisions
                        .borrow_mut()
                        .pop_front()
                        .expect("one mocked controller decision per owner boundary"))
                },
            )
        };

        // Preflight already supplied the contract; an immediate first tool call
        // must not duplicate it.
        assert_eq!(
            post_tool_use_response_at_with_checkpoint(&owner_payload, first_due - 1, checkpoint,)
                .unwrap(),
            None
        );

        // A subagent cannot receive or consume the coordinator's status edge.
        assert_eq!(
            post_tool_use_response_at_with_checkpoint(
                &hook_payload(root, Some("agent-a1b2")),
                first_due,
                checkpoint,
            )
            .unwrap(),
            None
        );
        // Hooks cannot interrupt a continuously running tool. Once overdue,
        // the next completed owner tool call surfaces the reminder immediately.
        let first_observed = first_due + 42_000;
        let first =
            post_tool_use_response_at_with_checkpoint(&owner_payload, first_observed, checkpoint)
                .unwrap()
                .expect("first status checkpoint");
        let first_context = first["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(first_context.contains(STATUS_SYNC_CHECKPOINT_MARKER));
        assert!(first_context.contains("Keep the published release current"));
        assert!(first_context.contains("agent-doc status set"));
        assert!(first_context.contains("does not capture, seal, or commit"));
        // `#statuspatchdrop` (c): the reminder quotes the document's current
        // status state instead of leaving the agent to answer from memory.
        assert!(
            first_context.contains("has no `status:sync` payload yet"),
            "{first_context}"
        );
        assert!(
            first_context.contains("1 line(s) of ordinary prose"),
            "{first_context}"
        );

        // Multiple tool calls within one full interval produce one reminder.
        assert_eq!(
            post_tool_use_response_at_with_checkpoint(&owner_payload, first_due + 1, checkpoint,)
                .unwrap(),
            None
        );

        // At the next checkpoint, ordinary operator steering remains present;
        // status sync is additive rather than replacing the steering context.
        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- inspect issue 42\n"),
        )
        .unwrap();
        let second_due = first_observed + configured_interval_ms;
        let combined =
            post_tool_use_response_at_with_checkpoint(&owner_payload, second_due, checkpoint)
                .unwrap()
                .expect("combined steering and status checkpoint");
        let combined_context = combined["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(combined_context.contains("agent-doc steering"));
        assert!(!combined_context.contains("inspect issue 42"));
        let expanded = take_steering_surrogate(&file, compact_token(combined_context)).unwrap();
        assert!(expanded.contains(core::STEERING_MARKER));
        assert!(expanded.contains("inspect issue 42"));
        assert!(combined_context.contains(STATUS_SYNC_CHECKPOINT_MARKER));

        // Removing the opt-in interval leaves sync active for the next
        // preflight but disables all periodic PostToolUse checkpoints.
        std::fs::write(&file, baseline.replace(" interval=5m", "")).unwrap();
        let current_cycle = agent_doc_cycle_state_io::load_with_closeout_projection(&file)
            .unwrap()
            .unwrap();
        let current_content = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            checkpoint(
                &file,
                &current_cycle,
                &current_content,
                second_due + configured_interval_ms,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            observations.borrow().last().unwrap().interval_ms,
            None,
            "default-off sync must publish an explicit disarm fact"
        );

        // Captured/closed cycles no longer accept mid-turn status reminders.
        close_cycle(&file, &std::fs::read_to_string(&file).unwrap());
        let observed_boundaries = observations.borrow().len();
        assert_eq!(
            post_tool_use_response_at_with_checkpoint(
                &owner_payload,
                second_due + configured_interval_ms,
                checkpoint,
            )
            .unwrap(),
            None
        );
        assert_eq!(observations.borrow().len(), observed_boundaries);
    }

    /// `#steerowneronly` (#steerworks): a subagent's tool calls share the
    /// coordinator's `session_id`. They must neither receive the coordinator's
    /// steering nor consume it; the coordinator's own next tool call gets it.
    #[test]
    fn subagent_tool_calls_never_receive_or_consume_coordinator_steering() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\nprompt_presets:\n  '#subagents': 'run the remaining items in subagents'\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        bind_session(root, &file, "coord");
        std::fs::write(
            &file,
            baseline.replace(
                "- current task\n",
                "- current task\n- #subagents: https://github.com/btakita/agent-doc/issues/127\n",
            ),
        )
        .unwrap();
        backdate(&file);

        for _ in 0..2 {
            assert_eq!(
                post_tool_use_response(&hook_payload(root, Some("agent-a1b2"))).unwrap(),
                None,
                "a subagent tool call must stay silent"
            );
        }
        let delivered = post_tool_use_response(&hook_payload(root, None))
            .unwrap()
            .expect("the coordinator's own tool call delivers the item");
        let context = delivered["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(!context.contains("issues/127"), "{context}");
        let expanded = take_steering_surrogate(&file, compact_token(context)).unwrap();
        assert!(expanded.contains("issues/127"), "{expanded}");
        assert_eq!(
            post_tool_use_response(&hook_payload(root, None)).unwrap(),
            None
        );
    }

    /// `#claimedsteerwake`: `Run Agent Doc` / `agent-doc route` is an explicit
    /// send. A line the typing gate would hold (unfinished shape, edited a
    /// moment ago) is delivered at once, final, marked `sent=explicit`.
    #[test]
    fn explicit_send_flushes_pending_steering_past_the_typing_gate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 600000\n---\n# S\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- also publish the\n"),
        )
        .unwrap();
        let held = observe(&file, CONSUMER_HOOK, false).unwrap().unwrap();
        assert!(held.items.is_empty(), "passive delivery holds it: {held:?}");
        assert_eq!(held.pending, 1);

        record_explicit_send(&file).unwrap();
        let sent = observe(&file, CONSUMER_HOOK, true).unwrap().unwrap();
        assert_eq!(sent.items.len(), 1, "{sent:?}");
        assert!(sent.items[0].explicit && !sent.items[0].possibly_partial);
        assert!(sent.render().unwrap().contains("sent=explicit"));
        assert!(
            observe(&file, CONSUMER_HOOK, true)
                .unwrap()
                .is_none_or(|report| report.items.is_empty()),
            "exactly once"
        );

        // An edit typed after the send (past the save grace) is passive again.
        let later = std::fs::read_to_string(&file).unwrap().replace(
            "- also publish the\n",
            "- also publish the\n- and then the\n",
        );
        std::fs::write(&file, later).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now()
                    + std::time::Duration::from_millis(EXPLICIT_SEND_SAVE_GRACE_MS + 60_000),
            )
            .unwrap();
        let passive = observe(&file, CONSUMER_HOOK, false).unwrap().unwrap();
        assert!(passive.items.is_empty(), "{passive:?}");
        assert_eq!(passive.pending, 1);
    }

    #[test]
    fn tracked_edits_forward_to_the_existing_worker_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = concat!(
            "# Plan\n\n",
            "<!-- agent:queue subagents go -->\n",
            "- do [#impl]\n- [#verify]\n- do [#ended]\n- do [#unclaimed]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#impl] Implement the search.\n  - Use the public endpoint.\n",
            "- [ ] [#ended] Already reported.\n",
            "- [ ] [#unclaimed] Still pending.\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:todo -->\n",
            "- [ ] [#verify] Check the new results.\n  - Check the default page.\n",
            "<!-- /agent:todo -->\n",
        );
        // The Todo is added to this turn after admission. The worker's
        // claim-time brief still gives it a previous text for steering.
        let admitted = baseline.replace(
            "- [ ] [#verify] Check the new results.\n  - Check the default page.\n",
            "",
        );
        std::fs::write(&file, &admitted).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&admitted), Some(&admitted))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, &admitted, None, Vec::new()).unwrap();
        std::fs::write(&file, baseline).unwrap();
        let runs = [
            ("do [#impl]", "subagent:impl", "worker:impl"),
            ("[#verify]", "subagent:verify", "worker:verify"),
        ]
        .map(|(head, owner, worker)| {
            let (_, claim) =
                agent_doc_queue_io::queue_claim::claim(&file, head, owner, 3600).unwrap();
            agent_doc_queue_io::queue_claim::start_attempt(
                &file,
                head,
                owner,
                worker,
                3600,
                claim.generation,
            )
            .unwrap();
            (head, owner, worker, claim.generation)
        });
        report_running(&file, "do [#ended]", "subagent:ended");

        // Numbering, child backfill, and a Todo source locator change the
        // projection but do not edit the claimed instructions.
        let formatted = baseline
            .replace("- [ ] [#impl]", "1. [ ] [#impl]")
            .replace("  - Use the public", "  - [ ] [#impl-abcd] Use the public")
            .replace(
                "Check the new results.",
                "Check the new results. (source: agent:backlog [#impl])",
            );
        std::fs::write(&file, &formatted).unwrap();
        backdate(&file);
        let format_report = observe(&file, CONSUMER_HOOK, true).unwrap().unwrap();
        assert!(format_report.items.is_empty(), "{format_report:?}");

        let edited = formatted
            .replace("Implement the search.", "Implement the paginated search.")
            .replace("Check the default page.", "Check the last page.")
            .replace("Already reported.", "Reported update.")
            .replace("Still pending.", "Unclaimed update.");

        let watermark = SteeringWatermark::seed("test", baseline, None, Vec::new());
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        let unproven =
            core::claimed_tracked_edits(&watermark, &edited, Some(&formatted), &ledger.claims);
        let deterministic = agent_doc_debounce::edit_settle::DeterministicOnly;
        let ctx = ObserveContext {
            max_hold_ms: 10_000,
            classifier: &deterministic,
            median_pause_ms: None,
            now_ms: 10_000,
            document_changed_ms: None,
            debounce_ms: 0,
            binary_owned_queue_ids: &BTreeSet::new(),
            explicit_send: true,
        };
        let rejected = core::observe_with_claimed_tracked_edits(
            &watermark,
            &edited,
            &ctx,
            core::ObserveMode::InTurn,
            &Default::default(),
            &unproven,
        );
        assert!(rejected.ready.is_empty(), "{rejected:?}");
        assert!(rejected.next.last_observed_content_hash.is_none());

        std::fs::write(&file, &edited).unwrap();
        backdate(&file);
        let report = observe(&file, CONSUMER_HOOK, true).unwrap().unwrap();
        assert_eq!(report.items.len(), 2, "{report:?}");
        for ((head, owner, worker, generation), source) in runs
            .into_iter()
            .zip([core::SteeringSource::Backlog, core::SteeringSource::Todo])
        {
            let item = report
                .items
                .iter()
                .find(|item| item.source == source)
                .unwrap();
            assert_eq!(item.dispatch, core::SteeringDispatch::ForwardToOwner);
            assert_eq!(item.change, core::SteeringChange::Edited);
            assert_eq!(item.claim_text(), head);
            assert_eq!(item.owner.as_deref(), Some(owner));
            assert_eq!(item.worker_id.as_deref(), Some(worker));
            assert_eq!(item.generation, Some(generation));
        }
        let todo = report
            .items
            .iter()
            .find(|item| item.source == core::SteeringSource::Todo)
            .unwrap();
        assert!(
            todo.previous
                .as_deref()
                .unwrap()
                .contains("Check the default page.")
        );
        assert!(todo.verbatim.contains("Check the last page."));
        let rendered = report.render().unwrap();
        assert!(
            rendered.contains("source=backlog change=edited"),
            "{rendered}"
        );
        assert!(rendered.contains("source=todo change=edited"), "{rendered}");
        assert!(rendered.contains("--item 'do [#impl]'"), "{rendered}");
        assert!(observe(&file, CONSUMER_HOOK, true).unwrap().is_none());

        let revised = edited.replace("Check the last page.", "Check every page.");
        std::fs::write(&file, revised).unwrap();
        backdate(&file);
        let again = observe(&file, CONSUMER_HOOK, true).unwrap().unwrap();
        assert_eq!(again.items.len(), 1, "{again:?}");
        assert!(
            again.items[0]
                .previous
                .as_deref()
                .unwrap()
                .contains("Check the last page.")
        );
        assert!(again.items[0].verbatim.contains("Check every page."));
    }

    #[test]
    fn explicit_send_enqueue_authority_matches_inflight_replay_only() {
        let recorded = "hello";
        let ops = vec![
            agent_doc_merge::crdt::EditorOp::Delete { offset: 0, len: 1 },
            editor_insert(0, "H"),
        ];
        let previous = agent_doc_merge::crdt::replay_editor_ops(recorded, &ops).unwrap();
        assert_eq!(previous, "Hello");
        assert!(explicit_send_enqueue_authority_matches(
            recorded, &previous, &ops
        ));
        assert!(!explicit_send_enqueue_authority_matches(
            recorded, "world", &ops
        ));
        assert!(!explicit_send_enqueue_authority_matches(
            recorded,
            &previous,
            &[]
        ));
    }

    fn project_file(body: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("tasks/agent-doc/agent-doc-bugs.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, body).unwrap();
        (dir, file)
    }

    fn editor_insert(offset: usize, inserted: &str) -> agent_doc_merge::crdt::EditorOp {
        agent_doc_merge::crdt::EditorOp::Insert {
            offset,
            text: inserted.to_string(),
        }
    }

    /// `tasks/agent-doc/agent-doc-bugs.md` (2026-11-17): the click hashed the
    /// canonical text while editor ops already in the ledger had not landed.
    /// Replaying that ledger suffix onto the recorded text is the enqueue base.
    #[test]
    fn explicit_send_enqueue_accepts_inflight_editor_ops_recorded_before_the_send() {
        let recorded = "alpha beta";
        let ops = vec![
            editor_insert(recorded.len(), " one"),
            editor_insert(recorded.len() + " one".len(), " two"),
        ];
        let converged = agent_doc_merge::crdt::replay_editor_ops(recorded, &ops).unwrap();
        assert_ne!(converged, recorded);
        let (_dir, file) = project_file(recorded);
        agent_doc_op_capture_io::record_editor_ops(
            &file,
            &core::content_hash(recorded),
            ops.clone(),
        )
        .unwrap();
        record_explicit_send(&file).unwrap();
        std::fs::write(&file, &converged).unwrap();

        refresh_explicit_send_after_route_enqueue(&file, &converged, &converged)
            .expect("in-flight ledger suffix is the same explicit-send authority");

        let partial = agent_doc_merge::crdt::replay_editor_ops(recorded, &ops[..1]).unwrap();
        let (_dir, file) = project_file(recorded);
        agent_doc_op_capture_io::record_editor_ops(&file, &core::content_hash(recorded), ops)
            .unwrap();
        record_explicit_send(&file).unwrap();
        std::fs::write(&file, &partial).unwrap();
        refresh_explicit_send_after_route_enqueue(&file, &partial, &partial)
            .expect("a prefix of the in-flight burst is still that authority");
    }

    #[test]
    fn explicit_send_enqueue_rejects_a_different_authority() {
        let recorded = "alpha beta";
        let (_dir, file) = project_file(recorded);
        record_explicit_send(&file).unwrap();
        let foreign = "unrelated authority";
        std::fs::write(&file, foreign).unwrap();
        let err = refresh_explicit_send_after_route_enqueue(&file, foreign, foreign)
            .expect_err("a document the send ledger does not replay to must fail");
        assert!(
            err.to_string()
                .contains("does not match the recorded explicit-send authority"),
            "{err:#}"
        );

        let ops = vec![editor_insert(recorded.len(), " later")];
        let later = agent_doc_merge::crdt::replay_editor_ops(recorded, &ops).unwrap();
        let (_dir, file) = project_file(recorded);
        record_explicit_send(&file).unwrap();
        agent_doc_op_capture_io::record_editor_ops(&file, &core::content_hash(recorded), ops)
            .unwrap();
        std::fs::write(&file, &later).unwrap();
        let err = refresh_explicit_send_after_route_enqueue(&file, &later, &later)
            .expect_err("editor ops recorded after the click are a new frontier");
        assert!(
            err.to_string()
                .contains("does not match the recorded explicit-send authority"),
            "{err:#}"
        );
    }

    #[test]
    fn explicit_send_enqueue_keeps_exact_match_and_convergence_failures() {
        let recorded = "alpha beta";
        let (_dir, file) = project_file(recorded);
        record_explicit_send(&file).unwrap();
        refresh_explicit_send_after_route_enqueue(&file, recorded, recorded)
            .expect("exact authority still refreshes");

        let (_dir, file) = project_file(recorded);
        record_explicit_send(&file).unwrap();
        let err =
            refresh_explicit_send_after_route_enqueue(&file, recorded, "queue wrote elsewhere")
                .expect_err("next content must be the converged document");
        assert!(
            err.to_string()
                .contains("did not converge to the authority whose send would be refreshed"),
            "{err:#}"
        );

        let (_dir, file) = project_file(recorded);
        let root = project_root(&file).unwrap();
        record_explicit_send(&file).unwrap();
        {
            let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
            let key = explicit_send_key(&file);
            let mut send: serde_json::Value = serde_json::from_str(
                &agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            send["content_hash"] = serde_json::Value::Null;
            agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
                &conn,
                &key,
                &send.to_string(),
                now_ms(),
            )
            .unwrap();
        }
        std::fs::write(&file, "other").unwrap();
        let err = refresh_explicit_send_after_route_enqueue(&file, "other", "other")
            .expect_err("a send with no content hash is not a match");
        assert!(
            err.to_string()
                .contains("does not match the recorded explicit-send authority"),
            "{err:#}"
        );
    }

    /// `#claimfollowedit` (agent-doc-bugs.md, 2026-10-15): a claimed queue line
    /// whose URL the operator corrects in place stays claimed by its owner, and
    /// steering forwards the edit to that owner instead of offering a second
    /// subagent. The claimed text was on two identical lines: editing one copy
    /// forwards to the owner, deleting the other copy keeps the claim on the
    /// edited line, and only deleting the line itself releases the claim.
    #[test]
    fn in_place_edit_of_a_claimed_duplicate_line_keeps_its_claim_and_forwards_to_owner() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let foc = "#subagents: #gh-fix https://github.com/btakita/agent-foc/issues/272";
        let fixed = "#subagents: #gh-fix https://github.com/btakita/agent-doc/issues/272";
        let doc = |lines: &[&str]| {
            let queue: String = lines.iter().map(|line| format!("- {line}\n")).collect();
            format!(
                "---\nagent_doc_steering_debounce_ms: 2500\nprompt_presets:\n  '#subagents': 'run the remaining items in subagents'\n---\n# S\n\n<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n"
            )
        };
        let baseline = doc(&["current task", foc, "release + publish", foc]);
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, foc, "subagent:gh272", 3600).unwrap();
        assert_eq!(
            claim.anchor.as_ref().map(|anchor| anchor.slots.len()),
            Some(2),
            "one claim binds both identical lines"
        );
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            foc,
            "subagent:gh272",
            "worker:gh272",
            3600,
            claim.generation,
        )
        .unwrap();

        // The operator corrects the first copy in place.
        let one_fixed = doc(&["current task", fixed, "release + publish", foc]);
        std::fs::write(&file, &one_fixed).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        assert_eq!(
            hook.items[0].dispatch,
            core::SteeringDispatch::ForwardToOwner,
            "{hook:?}"
        );
        assert_eq!(hook.items[0].owner.as_deref(), Some("subagent:gh272"));
        assert_eq!(hook.items[0].previous.as_deref(), Some(foc));

        // ...and deletes the stale copy: the claim moves to the edited line.
        let cleaned = doc(&["current task", fixed, "release + publish"]);
        std::fs::write(&file, &cleaned).unwrap();
        backdate(&file);
        let claimed = agent_doc_queue_io::queue_claim::claimed_items_for_content(&file, &cleaned);
        assert!(claimed.claims(fixed), "the claim followed the edited line");
        assert_eq!(
            agent_doc_queue_io::queue_claim::prune_closed_claims(&file, &cleaned).unwrap(),
            0,
            "closeout must not prune the edited line's claim"
        );
        let stored = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert_eq!(stored.claims.len(), 1, "{stored:?}");
        assert_eq!(stored.claims[0].owner, "subagent:gh272");
        assert_eq!(stored.claims[0].item_text, fixed);

        // A further in-place edit still routes to the owner, with no re-claim.
        let annotated_line = format!("{fixed} (Coder env)");
        let annotated = doc(&["current task", &annotated_line, "release + publish"]);
        std::fs::write(&file, &annotated).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert!(
            hook.items
                .iter()
                .all(|item| item.dispatch == core::SteeringDispatch::ForwardToOwner),
            "{hook:?}"
        );

        // The worker refreshes by the text it was handed.
        agent_doc_queue_io::queue_claim::refresh_attempt(
            &file,
            foc,
            "subagent:gh272",
            3600,
            Some(claim.generation),
        )
        .unwrap();

        // Deleting the line releases the claim.
        let deleted = doc(&["current task", "release + publish"]);
        std::fs::write(&file, &deleted).unwrap();
        assert_eq!(
            agent_doc_queue_io::queue_claim::prune_closed_claims(&file, &deleted).unwrap(),
            1
        );
        assert!(
            agent_doc_queue_io::queue_claim::load_ledger(&file)
                .unwrap()
                .claims
                .is_empty()
        );
    }

    /// `#queue-removal-cancels`: deleting a claimed non-current row is not
    /// silent queue cleanup. It identifies the exact bound worker attempt and
    /// gives the harness an authoritative, generation-fenced cancellation.
    #[test]
    fn removing_claimed_head_cancels_the_exact_worker_attempt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "release + publish: include issue 348";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:release-348", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            head,
            "subagent:release-348",
            "/root/release_348",
            3600,
            claim.generation,
        )
        .unwrap();

        // A clean committed boundary makes the stateless Stop/idle projection
        // eligible to classify the post-close removal.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &baseline);

        let deleted = baseline.replace(&format!("- {head}\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);

        // Stateless inspection is used by Codex Stop, idle watch, route, MCP,
        // and read-only session-check. It must classify the cancellation while
        // leaving every durable plane byte-for-byte untouched; only an
        // applying top-level transaction may tombstone the attempt.
        let state_db = agent_doc_sqlite::state_store::state_db_path(dir.path());
        let state_before = std::fs::read(&state_db).unwrap();
        let wal_path = state_db.with_file_name("state.db-wal");
        let wal_before = std::fs::read(&wal_path).ok();
        let ops_path = dir.path().join(".agent-doc/logs/ops.log");
        let ops_before = std::fs::read(&ops_path).ok();
        let doc_before = std::fs::read(&file).unwrap();
        let ledger_before = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        let pending = pending_steering_items(&file, &deleted);
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(
            pending[0].dispatch,
            core::SteeringDispatch::CancelClaimedPending
        );
        assert_eq!(std::fs::read(&state_db).unwrap(), state_before);
        assert_eq!(std::fs::read(&wal_path).ok(), wal_before);
        assert_eq!(std::fs::read(&ops_path).ok(), ops_before);
        assert_eq!(std::fs::read(&file).unwrap(), doc_before);
        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap(),
            ledger_before
        );

        let peek = observe(&file, CONSUMER_CLI, false).unwrap().expect("peek");
        let preview = peek.render().expect("preview");
        assert!(
            preview.contains("dispatch=cancel_claimed_pending "),
            "{preview}"
        );
        assert!(
            !preview.contains("cancellation=operator_removed"),
            "{preview}"
        );
        assert!(!preview.contains("interrupt it now"), "{preview}");
        let mut stale = peek.items;
        std::fs::write(&file, &baseline).unwrap();
        assert_eq!(apply_claim_cancellations(&file, &mut stale).unwrap(), 0);
        assert_eq!(
            stale[0].dispatch,
            core::SteeringDispatch::CancelClaimedPending
        );
        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap(),
            ledger_before
        );
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);

        // The applying transaction must queue behind completion feedback
        // before it can own the queue apply capability. This exact barrier
        // makes the completion -> QueueEditGuard order observable and rules
        // out the historical queue -> completion ABBA path.
        let completion =
            agent_doc_queue_io::completion_feedback_lock::acquire_completion_feedback_lock(
                &file,
                "lock-order regression owner",
                |_| {},
            )
            .unwrap();
        let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *CLAIM_CANCELLATION_LOCK_ORDER_HOOK
            .get_or_init(Default::default)
            .lock()
            .unwrap() = Some(ClaimCancellationLockOrderHook {
            file: file.clone(),
            reached: reached_tx,
            release: release_rx,
        });
        let worker_file = file.clone();
        let worker = std::thread::spawn(move || apply_pending_claim_cancellations(&worker_file));
        assert!(
            reached_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "cancellation passed the after-completion barrier while completion lock was held",
        );
        drop(completion);
        reached_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("cancellation acquired completion lock");
        let apply_probe = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::try_acquire(&file)
            .unwrap()
            .expect("cancellation must not own queue guard before its completion lock");
        drop(apply_probe);
        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), 1);

        let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(report.items.len(), 1, "{report:?}");
        let item = &report.items[0];
        assert_eq!(item.change, core::SteeringChange::Deleted);
        assert_eq!(item.dispatch, core::SteeringDispatch::CancelClaimed);
        assert_eq!(item.owner.as_deref(), Some("subagent:release-348"));
        assert_eq!(item.worker_id.as_deref(), Some("/root/release_348"));
        assert_eq!(item.generation, Some(claim.generation));

        let rendered = report.render().expect("render");
        assert!(rendered.contains("dispatch=cancel_claimed "), "{rendered}");
        assert!(
            rendered.contains("cancellation=operator_removed"),
            "{rendered}"
        );
        assert!(rendered.contains("worker=/root/release_348"), "{rendered}");
        assert!(
            rendered.contains("authoritative cancellation"),
            "{rendered}"
        );
        assert!(
            rendered.contains("authoritative cancellation for that attempt"),
            "{rendered}"
        );
        assert!(
            rendered.contains("nearest safe consistency boundary"),
            "{rendered}"
        );
        assert!(
            rendered.contains("stop further implementation, tests, integration"),
            "{rendered}"
        );
        assert!(
            rendered.contains("cannot directly kill a harness subagent"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("--generation {}", claim.generation)),
            "{rendered}"
        );

        // The binary owns the durable state transition but cannot kill the
        // harness worker: the live claim is replaced by an audit tombstone.
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert!(ledger.claims.is_empty(), "{ledger:?}");
        assert_eq!(ledger.cancellations.len(), 1, "{ledger:?}");
        assert_eq!(ledger.cancellations[0].claim.generation, claim.generation);
        let cli = observe(&file, CONSUMER_CLI, true).unwrap().expect("cli");
        assert_eq!(cli.items.len(), 1, "{cli:?}");
        assert_eq!(cli.items[0].dispatch, core::SteeringDispatch::CancelClaimed);
        agent_doc_queue_io::queue_claim::release_attempt(&file, head, Some(claim.generation))
            .unwrap();
        assert!(
            agent_doc_queue_io::queue_claim::load_ledger(&file)
                .unwrap()
                .claims
                .is_empty()
        );
    }

    #[test]
    fn external_review_status_cannot_cancel_a_bound_reviewer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("plan.md");
        let head = "Review sample-app PR 7 [#a]";
        let other = "Independently review sample-app PR 7 [#b]";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- {head}\n- {other}\n<!-- /agent:queue -->\n\n<!-- agent:status -->\nReview pending.\n<!-- /agent:status -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        agent_doc_codex_hook_io::save_state(
            &root,
            &agent_doc_codex_hook_io::SessionState {
                session_id: "grok-review".into(),
                identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: file.display().to_string(),
                last_turn_id: String::new(),
                last_prompt: "agent-doc plan.md".into(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 1,
            },
        )
        .unwrap();
        let hook = grok_post_tool_use_payload("grok-review", &root, None);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, &baseline, Some(head), Vec::new()).unwrap();
        let before: Vec<_> = [(head, "first"), (other, "second")]
            .into_iter()
            .map(|(item, label)| {
                let owner = format!("subagent:{label}");
                let (_, claim) =
                    agent_doc_queue_io::queue_claim::claim(&file, item, &owner, 3600).unwrap();
                agent_doc_queue_io::queue_claim::start_attempt(
                    &file,
                    item,
                    &owner,
                    &format!("/root/{label}"),
                    3600,
                    claim.generation,
                )
                .unwrap()
            })
            .collect();

        let approved =
            baseline.replace("Review pending.", "PR 7 approved by an external reviewer.");
        std::fs::write(&file, &approved).unwrap();
        assert_eq!(post_tool_use_response(&hook).unwrap(), None);
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert_eq!(ledger.claims, before);
        assert!(ledger.cancellations.is_empty());

        let removed = approved.replace(&format!("- {head}\n"), "");
        std::fs::write(&file, &removed).unwrap();
        let output = post_tool_use_response(&hook)
            .unwrap()
            .expect("owner receives cancellation");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let rendered = take_steering_surrogate(&file, compact_token(context)).unwrap();
        assert!(rendered.contains("dispatch=cancel_claimed "), "{rendered}");
        assert!(
            rendered.contains("worker=/root/first cancellation=operator_removed"),
            "{rendered}"
        );
        assert!(!rendered.contains("worker=/root/second"), "{rendered}");
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        let [other_reviewer] = ledger.claims.as_slice() else {
            panic!("expected the independent reviewer to remain active: {ledger:?}");
        };
        assert_eq!(other_reviewer.identity, before[1].identity);
        assert_eq!(other_reviewer.owner, before[1].owner);
        assert_eq!(other_reviewer.generation, before[1].generation);
        assert_eq!(other_reviewer.worker, before[1].worker);
        assert_eq!(other_reviewer.state, before[1].state);
        assert_eq!(ledger.cancellations.len(), 1);
        assert_eq!(ledger.cancellations[0].claim, before[0]);
    }

    /// `#queue-removal-cancels`: one removed occurrence cannot authorize
    /// cancellation while an indistinguishable claimed occurrence remains.
    #[test]
    fn removing_one_claimed_duplicate_fails_closed_without_cancelling_worker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "release + publish: include issue 348";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:release-348", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            head,
            "subagent:release-348",
            "/root/release_348",
            3600,
            claim.generation,
        )
        .unwrap();

        let one_left = baseline.replacen(&format!("- {head}\n"), "", 1);
        std::fs::write(&file, &one_left).unwrap();
        backdate(&file);
        let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert!(
            report
                .items
                .iter()
                .all(|item| item.dispatch != core::SteeringDispatch::CancelClaimed),
            "{report:?}"
        );
        let stored = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert_eq!(stored.claims.len(), 1, "{stored:?}");
        assert_eq!(stored.claims[0].generation, claim.generation);
        assert_eq!(
            stored.claims[0]
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str()),
            Some("/root/release_348")
        );
    }

    #[test]
    fn removal_tombstones_reported_generation_and_retires_hidden_completion_outbox() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finish sdk-demo.md queue fix";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange patch=append -->\n<!-- agent:boundary:keep -->\n<!-- /agent:exchange -->\n\n<!-- agent:queue go subagents -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "cancel-outbox-editor", &baseline);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:sdk-demo", 3600).unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            head,
            "subagent:sdk-demo",
            "/root/sdk-demo",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &file,
            head,
            claim.generation,
            "sdk-demo worker completed the queue fix",
        )
        .unwrap();
        let reported = agent_doc_queue_io::claim_release_receipt::release_attempt(
            &file,
            head,
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
            Some(claim.generation),
        )
        .unwrap()
        .unwrap();
        assert!(
            agent_doc_queue_io::queue_claim::load_ledger(&file)
                .unwrap()
                .claims
                .is_empty()
        );
        assert_eq!(
            agent_doc_queue_io::claim_release_receipt::load(&file)
                .unwrap()
                .receipts
                .len(),
            1
        );
        let key = agent_doc_queue_io::queue_claim::completion_feedback_key(&reported).unwrap();
        let cell = agent_doc_document::subagent_completion::cell(
            &reported.owner,
            &reported.item_text,
            &key,
        );
        let completion_target =
            agent_doc_element_exchange::insert_prompt_line_before_boundary(&baseline, &cell)
                .unwrap();
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &file,
            &baseline,
            &completion_target,
            "queue_subagent_completion_feedback",
            agent_doc_document_realtime_io::DocumentWriteDeferredReason::EditorProjectionPending,
        )
        .unwrap();
        assert!(
            agent_doc_document_realtime_io::pending_document_write(&file)
                .unwrap()
                .target_content
                .contains(&key)
        );

        let deleted = baseline.replace(&format!("- {head}\n"), "");
        let removed_line = format!("- {head}\n");
        agent_doc_op_capture_io::record_editor_op(
            &file,
            &agent_doc_hash::content_hash(&baseline),
            agent_doc_merge::crdt::EditorOp::Delete {
                offset: baseline.find(&removed_line).expect("reported queue row"),
                len: removed_line.len(),
            },
        )
        .unwrap();
        editor.publish(&deleted);
        let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(
            report.items[0].dispatch,
            core::SteeringDispatch::CancelClaimed
        );
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert!(ledger.claims.is_empty(), "{ledger:?}");
        assert_eq!(ledger.cancellations.len(), 1, "{ledger:?}");
        let tombstone = &ledger.cancellations[0];
        assert_eq!(tombstone.claim.generation, running.generation);
        assert_eq!(tombstone.completion_key.as_deref(), Some(key.as_str()));
        assert!(
            agent_doc_queue_io::claim_release_receipt::load(&file)
                .unwrap()
                .receipts
                .is_empty(),
            "reported receipt must not authorize later integration"
        );
        let successor = agent_doc_document_realtime_io::pending_document_write(&file)
            .expect("cancellation successor");
        assert!(!successor.target_content.contains(&key), "{successor:?}");
        assert!(!successor.target_content.contains(head), "{successor:?}");

        editor.publish(&baseline);
        let (_, replacement) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:sdk-demo-retry", 3600)
                .unwrap();
        assert_eq!(replacement.generation, running.generation + 1);
        let stale =
            agent_doc_queue_io::queue_claim::report_attempt(&file, head, Some(running.generation))
                .unwrap_err();
        assert!(stale.to_string().contains("stale queue claim generation"));
    }

    /// A live editor's whole-buffer projection can temporarily omit unrelated
    /// reported rows even though its captured operator operations edited only
    /// another part of the document. The projection must not become destructive
    /// cancellation evidence and regress those rows from `☑️` to `📥`.
    #[test]
    fn unrelated_live_editor_op_does_not_cancel_a_reported_queue_row_missing_from_projection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finish already reported queue work";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go subagents -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "reported-state-editor", &baseline);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:reported", 3600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            head,
            "subagent:reported",
            "/root/reported",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &file,
            head,
            claim.generation,
            "reported worker completed the queue work",
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::release_attempt(
            &file,
            head,
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
            Some(claim.generation),
        )
        .unwrap()
        .expect("reported receipt");

        // The actual operator lineage only appends a note. A stale full-buffer
        // projection loses the reported row at the same time.
        let note = "\noperator is editing another queue row\n";
        agent_doc_op_capture_io::record_editor_op(
            &file,
            &agent_doc_hash::content_hash(&baseline),
            agent_doc_merge::crdt::EditorOp::Insert {
                offset: baseline.len(),
                text: note.to_string(),
            },
        )
        .unwrap();
        let stale_projection = format!("{}{}", baseline.replace(&format!("- {head}\n"), ""), note);
        editor.publish(&stale_projection);
        backdate(&file);
        let report = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            report.as_ref().is_none_or(|report| report
                .items
                .iter()
                .all(|item| item.dispatch != core::SteeringDispatch::CancelClaimed)),
            "{report:?}"
        );
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert!(ledger.cancellations.is_empty(), "{ledger:?}");
        let receipts = agent_doc_queue_io::claim_release_receipt::load(&file).unwrap();
        assert_eq!(receipts.receipts.len(), 1, "{receipts:?}");
        assert_eq!(receipts.receipts[0].generation, claim.generation);
    }

    #[test]
    fn deleting_terminal_struck_row_is_cleanup_but_live_claim_conflict_is_degraded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finish worker result";
        let live = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &live).unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:worker", 3600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            head,
            "subagent:worker",
            "/root/worker",
            3600,
            claim.generation,
        )
        .unwrap();
        let struck = live.replace(&format!("- {head}\n"), &format!("- ~{head}~\n"));
        std::fs::write(&file, &struck).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&struck), Some(&struck)).unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let deleted = struck.replace(&format!("- ~{head}~\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);
        let wake = observe_for_wake(&file).unwrap();
        assert!(
            wake.items.iter().any(|item| {
                item.dispatch == core::SteeringDispatch::DegradedClaimMismatch
                    && item.verbatim.contains(head)
            }),
            "a live claim on a deleted struck row must wake the agent: {wake:?}"
        );
        let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(
            report.items[0].dispatch,
            core::SteeringDispatch::DegradedClaimMismatch
        );
        let rendered = report.render().expect("owning struck deletion steers");
        assert!(rendered.contains("degraded_claim_mismatch"), "{rendered}");
        assert!(report.low_priority_notice.is_none(), "{report:?}");
        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file)
                .unwrap()
                .claims
                .len(),
            1,
            "strikethrough cannot cancel durable live work"
        );

        let clean_file = dir.path().join("clean.md");
        std::fs::write(&clean_file, &struck).unwrap();
        let clean_cycle =
            agent_doc_cycle_state_io::start_preflight(&clean_file, Some(&struck), Some(&struck))
                .unwrap();
        seed_for_cycle(
            &clean_file,
            &clean_cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        std::fs::write(&clean_file, &deleted).unwrap();
        backdate(&clean_file);
        let clean_wake = observe_for_wake(&clean_file).unwrap();
        assert!(
            clean_wake.items.is_empty(),
            "an unclaimed struck deletion must not wake ahead of spawn-first: {clean_wake:?}"
        );
        let cleanup = observe(&clean_file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("observation");
        assert!(cleanup.items.is_empty(), "{cleanup:?}");
        assert!(cleanup.render().is_none(), "{cleanup:?}");
        let notice = cleanup
            .low_priority_notice
            .as_deref()
            .expect("unclaimed struck deletion is a low-priority notice");
        assert!(notice.contains("#struckdeletelowpri"), "{notice}");
        assert!(notice.contains(head), "{notice}");
        assert!(notice.contains("No worker action is required"), "{notice}");
        assert!(
            notice.contains("#deletetreeaffects"),
            "deleting the struck tree must prompt the affects check: {notice}"
        );
        let again = observe(&clean_file, CONSUMER_HOOK, true).unwrap();
        assert!(
            again
                .as_ref()
                .is_none_or(|report| report.low_priority_notice.is_none()),
            "the same unclaimed deletion must be noticed once: {again:?}"
        );
    }

    /// `#transientdeletenotice`: an unclaimed `☑️` row is still live. Deleting
    /// it wakes the agent once. A stale editor projection does not.
    #[test]
    fn deleting_unclaimed_transient_row_notifies_the_agent_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finish the worker result";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- ☑️ {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let deleted = baseline.replace(&format!("- ☑️ {head}\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);
        let wake = observe_for_wake(&file).unwrap();
        assert!(
            wake.items.iter().any(|item| {
                item.dispatch == core::SteeringDispatch::TransientRemoved
                    && item.verbatim.contains(head)
                    && item.verbatim.contains("☑️")
            }),
            "deleting a live ☑️ row must wake the agent: {wake:?}"
        );
        let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert!(
            report.items.iter().any(|item| {
                item.dispatch == core::SteeringDispatch::TransientRemoved
                    && item.verbatim.contains(head)
            }),
            "{report:?}"
        );
        assert!(report.low_priority_notice.is_none(), "{report:?}");
        let rendered = report.render().expect("transient deletion steers");
        assert!(rendered.contains("transient_removed"), "{rendered}");
        assert!(rendered.contains("#transientdeletenotice"), "{rendered}");
        assert!(rendered.contains("not struck-row cleanup"), "{rendered}");
        let again = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            again.as_ref().is_none_or(|report| {
                report
                    .items
                    .iter()
                    .all(|item| item.dispatch != core::SteeringDispatch::TransientRemoved)
            }),
            "the same transient deletion must notify once: {again:?}"
        );

        let painted = dir.path().join("painted.md");
        let unmarked = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&painted, &unmarked).unwrap();
        let painted_cycle =
            agent_doc_cycle_state_io::start_preflight(&painted, Some(&unmarked), Some(&unmarked))
                .unwrap();
        seed_for_cycle(
            &painted,
            &painted_cycle.cycle_id,
            &unmarked,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let checked = unmarked.replace(&format!("- {head}\n"), &format!("- ☑️ {head}\n"));
        std::fs::write(&painted, &checked).unwrap();
        backdate(&painted);
        let paint = observe(&painted, CONSUMER_HOOK, true).unwrap();
        assert!(
            paint.as_ref().is_none_or(|report| {
                report
                    .items
                    .iter()
                    .all(|item| item.dispatch != core::SteeringDispatch::TransientRemoved)
            }),
            "painting ☑️ is not a deletion: {paint:?}"
        );
        let painted_deleted = checked.replace(&format!("- ☑️ {head}\n"), "");
        std::fs::write(&painted, &painted_deleted).unwrap();
        backdate(&painted);
        let after_paint = observe(&painted, CONSUMER_HOOK, true)
            .unwrap()
            .expect("deletion after a mid-cycle ☑️");
        assert!(
            after_paint.items.iter().any(|item| {
                item.dispatch == core::SteeringDispatch::TransientRemoved
                    && item.verbatim.contains("☑️")
            }),
            "a ☑️ painted after admission must still notify: {after_paint:?}"
        );
    }

    #[test]
    fn stale_editor_projection_does_not_notify_a_transient_row_deletion() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finish the worker result";
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- ☑️ {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let editor = LiveEditorFixture::new(&file, "transient-stale-editor", &baseline);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let note = "\noperator is editing another section\n";
        agent_doc_op_capture_io::record_editor_op(
            &file,
            &agent_doc_hash::content_hash(&baseline),
            agent_doc_merge::crdt::EditorOp::Insert {
                offset: baseline.len(),
                text: note.to_string(),
            },
        )
        .unwrap();
        let stale = format!(
            "{}{}",
            baseline.replace(&format!("- ☑️ {head}\n"), ""),
            note
        );
        editor.publish(&stale);
        backdate(&file);
        let report = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            report.as_ref().is_none_or(|report| {
                report
                    .items
                    .iter()
                    .all(|item| item.dispatch != core::SteeringDispatch::TransientRemoved)
            }),
            "a stale projection must not notify: {report:?}"
        );

        let row = format!("- ☑️ {head}\n");
        agent_doc_op_capture_io::record_editor_op(
            &file,
            &agent_doc_hash::content_hash(&baseline),
            agent_doc_merge::crdt::EditorOp::Delete {
                offset: baseline.find(&row).expect("transient row"),
                len: row.len(),
            },
        )
        .unwrap();
        editor.publish(baseline.replace(&row, "").as_str());
        backdate(&file);
        let deleted = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert!(
            deleted.items.iter().any(|item| {
                item.dispatch == core::SteeringDispatch::TransientRemoved
                    && item.verbatim.contains(head)
            }),
            "the captured deletion of the same ☑️ row must notify: {deleted:?}"
        );
    }

    /// A struck parent with no claim of its own still steers when a nested
    /// child owns the attempt (`#struckdeletenosteer`).
    #[test]
    fn deleting_struck_parent_of_a_claimed_child_is_degraded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let parent = "parent struck head";
        let child = "child still claimed";
        let live = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {parent}\n  - {child}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &live).unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, child, "subagent:child", 3600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            child,
            "subagent:child",
            "/root/child",
            3600,
            claim.generation,
        )
        .unwrap();
        let struck = live
            .replace(&format!("- {parent}\n"), &format!("- ~{parent}~\n"))
            .replace(&format!("  - {child}\n"), &format!("  - ~{child}~\n"));
        std::fs::write(&file, &struck).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&struck), Some(&struck)).unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let deleted = struck
            .replace(&format!("- ~{parent}~\n"), "")
            .replace(&format!("  - ~{child}~\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);
        let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        let parent_item = report
            .items
            .iter()
            .find(|item| item.verbatim.contains(parent))
            .expect("parent deletion reaches the agent");
        assert_eq!(
            parent_item.dispatch,
            core::SteeringDispatch::DegradedClaimMismatch
        );
        assert_eq!(parent_item.owner.as_deref(), Some("subagent:child"));
        assert_eq!(parent_item.generation, Some(claim.generation));
        assert!(
            report.items.iter().any(|item| {
                item.verbatim.contains(child)
                    && item.dispatch == core::SteeringDispatch::DegradedClaimMismatch
            }),
            "the claimed child is its own mismatch: {report:?}"
        );
        assert!(report.low_priority_notice.is_none(), "{report:?}");
        let rendered = report.render().expect("child ownership steers");
        assert!(rendered.contains("degraded_claim_mismatch"), "{rendered}");
        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file)
                .unwrap()
                .claims
                .len(),
            1,
            "a struck parent does not cancel the child claim"
        );
    }

    /// An unclaimed struck deletion is appended after the pool and does not
    /// mint an operator-steering Enter (`#struckdeletelowpri`).
    #[test]
    fn unclaimed_struck_deletion_is_a_hook_notice_without_a_steering_paste() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finished side quest";
        let struck = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go subagents -->\n- current task\n- ~{head}~\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &struck).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&struck), Some(&struck)).unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let deleted = struck.replace(&format!("- ~{head}~\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);
        let output = post_tool_use_document_response(
            &file,
            10_000,
            |_, _, _, _| Ok(None),
            &mut || false,
            None,
        )
        .unwrap()
        .expect("the hook tells the agent about the deletion");
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("#struckdeletelowpri"), "{context}");
        assert!(context.contains(head), "{context}");
        assert!(
            context.contains("#deletetreeaffects"),
            "deleting the struck tree must prompt the affects check: {context}"
        );
        assert!(
            !context.contains("[agent-doc] operator steering:"),
            "an unclaimed deletion must not mint a steering paste: {context}"
        );
        if let Some(pool_at) = context.find("#subagentworkpool") {
            let notice_at = context.find("#struckdeletelowpri").unwrap();
            assert!(
                pool_at < notice_at,
                "the notice follows the pool snapshot: {context}"
            );
        }
        let again = post_tool_use_document_response(
            &file,
            11_000,
            |_, _, _, _| Ok(None),
            &mut || false,
            None,
        )
        .unwrap();
        let repeated = again
            .as_ref()
            .and_then(|value| value["hookSpecificOutput"]["additionalContext"].as_str())
            .unwrap_or("");
        assert!(
            !repeated.contains("#struckdeletelowpri"),
            "the notice is once per deletion: {repeated}"
        );
    }

    /// `#deletedstruckmismatch` (agent-doc-bugs.md, 2026-10-28): a closeout
    /// struck the `subagent:todosync` row, the claim was pruned closed, and no
    /// reported receipt existed, but the completion cell the worker's
    /// `report-complete` wrote stayed in the committed exchange. Queue
    /// maintenance then pruned the struck row, and mid-turn steering read that
    /// binary-owned prune as an operator deletion of owned work on every tool
    /// call. A completion cell with no claim attempt or receipt behind it is
    /// stale residue, never ownership.
    #[test]
    fn pruned_struck_row_with_only_a_stale_completion_cell_is_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head =
            "`agent:todo` should always be in sync, like how `agent:backlog` is always in sync.";
        let cell =
            agent_doc_document::subagent_completion::cell("subagent:todosync", head, "k-todosync");
        let struck = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange -->\nEarlier answer.\n\n{cell}\n<!-- /agent:exchange -->\n\n<!-- agent:queue go -->\n- current task\n- ~~{head}~~\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &struck).unwrap();
        assert_eq!(
            agent_doc_document::subagent_completion::completion_evidence(&struck).len(),
            1,
            "fixture carries the leftover completion cell"
        );
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&struck), Some(&struck)).unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let pruned = struck.replace(&format!("- ~~{head}~~\n"), "");
        std::fs::write(&file, &pruned).unwrap();
        backdate(&file);
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("observation");
        assert!(
            report
                .items
                .iter()
                .all(|item| item.dispatch != core::SteeringDispatch::DegradedClaimMismatch),
            "a closed claim's leftover completion cell must not own the pruned row: {report:?}"
        );
        let notice = report
            .low_priority_notice
            .as_deref()
            .expect("pruning a stale struck row is a low-priority notice");
        assert!(notice.contains("#struckdeletelowpri"), "{notice}");
        assert!(notice.contains("agent:todo"), "{notice}");
    }

    /// Detached-disk queue write effects for the `queue consume --ack-id`
    /// step of the `#consumedclaimmismatch` sequence.
    struct DiskQueueConsumeEffects;

    impl agent_doc_queue_io::queue_consume::QueueConsumeWriteEffects for DiskQueueConsumeEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(std::fs::read_to_string(file)?)
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            agent_doc_fs::write_atomic(file, target_content.as_bytes())
        }
    }

    fn consumed_claim_git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// One dispatched `do [#id]` row whose tracked Todo stays open, in a git
    /// repository so lineage can verify the worker's integration.
    fn consumed_claim_doc(root: &Path, id: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("plan.md");
        let content = format!(
            concat!(
                "---\nagent_doc_steering_debounce_ms: 0\nsession: sid\nagent_doc_format: template\n---\n# S\n\n",
                "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue subagents priority go -->\n",
                "- do [#{id}]\n",
                "- current task\n",
                "<!-- /agent:queue -->\n\n",
                "## Todo <!-- agent:todo priority -->\n",
                "- [ ] [#{id}] Track the worker result (stays open: the worker result is still tracked)\n",
                "<!-- /agent:todo -->\n",
            ),
            id = id,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        consumed_claim_git(root, &["init", "-q"]);
        consumed_claim_git(root, &["config", "user.email", "queue-test@example.com"]);
        consumed_claim_git(root, &["config", "user.name", "Queue Test"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        consumed_claim_git(root, &["add", "base.txt"]);
        consumed_claim_git(root, &["commit", "-qm", "base"]);
        doc
    }

    /// The coordinator's per-item sequence up to the ack: claim + `queue
    /// start`, a worker commit, `queue report-complete` (full response capture,
    /// lineage, `Reported`), then optionally `queue lineage-record --event
    /// integrated --method fast-forward`. Returns the claim generation.
    fn reported_attempt_with_response(
        root: &Path,
        doc: &Path,
        item: &str,
        owner: &str,
        integrate: bool,
    ) -> u64 {
        let (_, claimed) = agent_doc_queue_io::queue_claim::claim(doc, item, owner, 3600).unwrap();
        let worker = format!("worker:{owner}");
        agent_doc_queue_io::queue_claim::start_attempt(
            doc,
            item,
            owner,
            &worker,
            3600,
            claimed.generation,
        )
        .unwrap();
        let base = consumed_claim_git(root, &["rev-parse", "HEAD"]);
        let branch = consumed_claim_git(root, &["branch", "--show-current"]);
        std::fs::write(root.join("work.txt"), format!("{item}\n")).unwrap();
        consumed_claim_git(root, &["add", "work.txt"]);
        consumed_claim_git(root, &["commit", "-qm", "worker work"]);
        let source = consumed_claim_git(root, &["rev-parse", "HEAD"]);

        let claim = agent_doc_queue_io::queue_claim::load_ledger(doc)
            .unwrap()
            .claims
            .into_iter()
            .find(|claim| claim.owner == owner)
            .expect("started claim");
        agent_doc_queue_io::claim_release_receipt::capture_response(
            doc,
            &claim,
            "Fixed and verified; branch pushed.",
        )
        .unwrap();
        agent_doc_queue_io::queue_lineage::record_claim(doc, &claim).unwrap();
        agent_doc_queue_io::queue_lineage::record(
            doc,
            &claim.item_text,
            claim.generation,
            agent_doc_queue_io::queue_lineage::RecordRequest {
                kind: agent_doc_queue_io::queue_lineage::QueueLineageEventKind::Committed,
                worker_id: Some(worker.clone()),
                source_repo_path: Some(root.to_path_buf()),
                sink_repo_path: Some(root.to_path_buf()),
                worktree_path: Some(root.to_path_buf()),
                branch: Some(branch.clone()),
                base_sha: Some(base),
                source_sha: Some(source.clone()),
                sink_ref: Some(branch.clone()),
                ..agent_doc_queue_io::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_exact_worker_attempt_with_publication_state(
            doc,
            &claim.item_text,
            claim.generation,
            &worker,
            None,
        )
        .unwrap();
        if integrate {
            agent_doc_queue_io::queue_lineage::record(
                doc,
                &claim.item_text,
                claim.generation,
                agent_doc_queue_io::queue_lineage::RecordRequest {
                    kind: agent_doc_queue_io::queue_lineage::QueueLineageEventKind::Integrated,
                    source_sha: Some(source.clone()),
                    integration_sha: Some(source),
                    sink_ref: Some(branch),
                    integration_method: Some(
                        agent_doc_queue_io::queue_lineage::IntegrationMethod::FastForward,
                    ),
                    ..agent_doc_queue_io::queue_lineage::RecordRequest::default()
                },
            )
            .unwrap();
        }
        claim.generation
    }

    /// Seed the steering cycle on the struck document, then delete the struck
    /// row the way the operator did, and observe.
    fn observe_struck_row_deletion(file: &Path, struck_row: &str) -> Option<SteeringReport> {
        let struck = std::fs::read_to_string(file).unwrap();
        assert!(struck.contains(struck_row), "{struck}");
        let cycle =
            agent_doc_cycle_state_io::start_preflight(file, Some(&struck), Some(&struck)).unwrap();
        seed_for_cycle(
            file,
            &cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let deleted = struck.replace(&format!("{struck_row}\n"), "");
        assert_ne!(deleted, struck);
        std::fs::write(file, &deleted).unwrap();
        backdate(file);
        observe(file, CONSUMER_HOOK, true).unwrap()
    }

    fn degraded_claim_mismatches(report: &Option<SteeringReport>) -> usize {
        report.as_ref().map_or(0, |report| {
            report
                .items
                .iter()
                .filter(|item| item.dispatch == core::SteeringDispatch::DegradedClaimMismatch)
                .count()
        })
    }

    /// `#consumedclaimmismatch` (agent-doc-bugs.md, 2026-11-04): eight
    /// dispatched `do [#id]` rows went `report-complete` -> `lineage-record
    /// --event integrated` -> `queue consume --ack-id` (`reported_attempt_closed`)
    /// -> closeout `--done`. The strike retired each claim, but the reported
    /// receipt carrying the full response capture is retained as recovery
    /// authority, and steering read it as live ownership: the operator
    /// deleting the eight struck rows reported `degraded_claim_mismatch` for
    /// each. The strike now closes the retained receipt's attempt, keeping its
    /// response, so the deletion is plain cleanup.
    #[test]
    fn deleting_struck_row_of_integrated_consumed_attempt_is_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let id = "integratedwork";
        let item = format!("#{id}");
        let owner = "subagent:integratedwork";
        let doc = consumed_claim_doc(dir.path(), id);
        let generation = reported_attempt_with_response(dir.path(), &doc, &item, owner, true);

        assert!(
            agent_doc_queue_io::queue_consume::acknowledge_open_id_backed_queue_head(
                &doc,
                id,
                &DiskQueueConsumeEffects,
            )
            .unwrap()
        );
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains(&format!(
                "claim_outcome=reported_attempt_closed owner={owner} generation={generation}"
            )),
            "{ops_log}"
        );
        // Closeout `--done` after the ack is a no-op on the already-struck row.
        agent_doc_queue_io::queue_consume::mark_completed_queue_prompts_for_done_ids(
            &doc,
            &[id.to_string()],
            false,
            &DiskQueueConsumeEffects,
        )
        .unwrap();
        assert!(
            agent_doc_queue_io::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .iter()
                .all(|claim| claim.owner != owner),
            "the consumed attempt's claim ended"
        );
        let receipts = agent_doc_queue_io::claim_release_receipt::load(&doc).unwrap();
        let retained = receipts
            .receipts
            .iter()
            .find(|receipt| receipt.owner == owner)
            .expect("the full response capture stays as recovery authority");
        assert!(retained.response.is_some(), "{retained:?}");
        assert!(
            retained.attempt_closed(),
            "the strike must close the retained receipt's attempt: {retained:?}"
        );

        let struck = std::fs::read_to_string(&doc).unwrap();
        let struck_row = struck
            .lines()
            .find(|line| line.contains(&format!("~~do [#{id}]")))
            .unwrap_or_else(|| panic!("struck row: {struck}"))
            .to_string();
        let report = observe_struck_row_deletion(&doc, &struck_row);
        assert_eq!(
            degraded_claim_mismatches(&report),
            0,
            "deleting the struck row of integrated, consumed work is cleanup: {report:?}"
        );
        let notice = report
            .as_ref()
            .and_then(|report| report.low_priority_notice.as_deref())
            .expect("integrated struck deletion is still told to the agent");
        assert!(notice.contains("#struckdeletelowpri"), "{notice}");
        assert!(notice.contains(&format!("do [#{id}]")), "{notice}");
        assert!(
            report
                .as_ref()
                .is_none_or(|report| report.render().is_none())
        );
        assert!(
            agent_doc_queue_io::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .iter()
                .any(|receipt| receipt.owner == owner && receipt.response.is_some()),
            "cleanup never discards the retained response capture"
        );
    }

    /// `#consumedclaimmismatch`: a receipt retained before the strike boundary
    /// closed attempts (or by a deferred strike) carries no close mark. With
    /// no live claim, lineage that records the exact attempt as integrated is
    /// the terminality proof; without it the same deletion stays degraded.
    #[test]
    fn unclosed_receipt_is_cleanup_only_when_lineage_records_the_attempt_integrated() {
        for integrate in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let id = "legacyreceipt";
            let item = format!("#{id}");
            let owner = "subagent:legacyreceipt";
            let doc = consumed_claim_doc(dir.path(), id);
            let generation =
                reported_attempt_with_response(dir.path(), &doc, &item, owner, integrate);
            // `queue release` (reported): the claim ends, the receipt stays.
            agent_doc_queue_io::claim_release_receipt::release_attempt(
                &doc,
                &item,
                agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
                Some(generation),
            )
            .unwrap()
            .expect("released claim");
            // A hand strike: no binary strike boundary closes the receipt.
            let content = std::fs::read_to_string(&doc).unwrap();
            let struck_row = format!("- ~~do [#{id}]~~");
            std::fs::write(&doc, content.replace(&format!("- do [#{id}]"), &struck_row)).unwrap();
            let receipts = agent_doc_queue_io::claim_release_receipt::load(&doc).unwrap();
            assert!(
                receipts
                    .receipts
                    .iter()
                    .any(|receipt| receipt.owner == owner && !receipt.attempt_closed()),
                "{receipts:?}"
            );

            let report = observe_struck_row_deletion(&doc, &struck_row);
            assert_eq!(
                degraded_claim_mismatches(&report),
                usize::from(!integrate),
                "integrate={integrate}: {report:?}"
            );
            if integrate {
                let notice = report
                    .as_ref()
                    .and_then(|report| report.low_priority_notice.as_deref())
                    .expect("integrated receipt deletion is a low-priority notice");
                assert!(notice.contains("#struckdeletelowpri"), "{notice}");
                assert!(
                    report
                        .as_ref()
                        .is_none_or(|report| report.render().is_none())
                );
            } else {
                let report = report.expect("unintegrated receipt stays degraded");
                let rendered = report.render().expect("high-priority mismatch");
                assert!(rendered.contains("degraded_claim_mismatch"), "{rendered}");
                assert!(report.low_priority_notice.is_none(), "{report:?}");
            }
        }
    }

    /// `#deletedstruckmismatch`: the struck row is diffed against the cycle
    /// baseline, which never advances, so every later document change used to
    /// re-derive and re-report the same degraded deletion. A real mismatch is
    /// delivered once per owning attempt; a new attempt reports again.
    #[test]
    fn degraded_struck_row_deletion_is_reported_once_per_attempt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let head = "finish worker result";
        let live = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &live).unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:worker", 3600).unwrap();
        let struck = live.replace(&format!("- {head}\n"), &format!("- ~{head}~\n"));
        std::fs::write(&file, &struck).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&struck), Some(&struck)).unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &struck,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let degraded = |report: &SteeringReport| {
            report
                .items
                .iter()
                .filter(|item| item.dispatch == core::SteeringDispatch::DegradedClaimMismatch)
                .count()
        };

        let deleted = struck.replace(&format!("- ~{head}~\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        backdate(&file);
        let first = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(degraded(&first), 1, "{first:?}");
        assert_eq!(first.items[0].generation, Some(claim.generation));
        let rendered = first.render().expect("the mismatch reaches the agent once");
        assert!(rendered.contains("degraded_claim_mismatch"), "{rendered}");
        assert!(first.low_priority_notice.is_none(), "{first:?}");

        // Unrelated later document changes (the coordinator's own writes, other
        // queue traffic) must not resurface the same mismatch.
        for (round, heading) in ["# S2", "# S3"].into_iter().enumerate() {
            let changed = deleted.replace("# S\n", &format!("{heading}\n"));
            std::fs::write(&file, &changed).unwrap();
            backdate(&file);
            let later = observe(&file, CONSUMER_HOOK, true).unwrap();
            assert!(
                later.as_ref().is_none_or(|report| degraded(report) == 0),
                "round {round}: the same mismatch re-reported: {later:?}"
            );
        }
        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file)
                .unwrap()
                .claims
                .len(),
            1,
            "reporting once never fences or cancels the durable claim"
        );

        // A different owning attempt on the same text is a new mismatch.
        let key_a = core::struck_removal_report_key(
            &agent_doc_queue::queue_claim::claim_identity(head),
            Some("subagent:worker"),
            Some(claim.generation),
        );
        let key_b = core::struck_removal_report_key(
            &agent_doc_queue::queue_claim::claim_identity(head),
            Some("subagent:worker"),
            Some(claim.generation + 1),
        );
        assert_ne!(key_a, key_b);
    }

    /// `#nestedsubprompts`: leaf rows are the claim and steering units. An edit
    /// to a claimed leaf follows its owner, while a new sibling is independent
    /// dispatch work carrying the shared parent only as context.
    #[test]
    fn nested_leaf_edit_forwards_to_owner_and_new_sibling_dispatches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let parent = "Sync PR and Jira state into this document.";
        let first = "So this is the first subtask.";
        let second = "This is the second subtask.";
        let third = "A brand new third subtask.";
        let head = format!("{parent}\n  - {first}\n  - {second}");
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 2500\n---\n# S\n\n<!-- agent:run subagents go -->\n- current task\n- {head}\n<!-- /agent:run -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::claim(&file, second, "subagent:pmsync", 3600).unwrap();

        let steered_text = "This is the second subtask, now steered.";
        let edited = baseline.replace(second, steered_text);
        std::fs::write(&file, &edited).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("claimed leaf edit");
        assert_eq!(hook.items.len(), 1, "one leaf edit: {hook:?}");
        let item = &hook.items[0];
        assert_eq!(item.change, core::SteeringChange::Edited, "{hook:?}");
        assert_eq!(
            item.dispatch,
            core::SteeringDispatch::ForwardToOwner,
            "{hook:?}"
        );
        assert_eq!(item.owner.as_deref(), Some("subagent:pmsync"));
        assert!(item.verbatim.contains(steered_text), "{}", item.verbatim);

        let with_sibling = edited.replace(
            &format!("  - {steered_text}\n"),
            &format!("  - {steered_text}\n  - {third}\n"),
        );
        std::fs::write(&file, &with_sibling).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("new sibling leaf");
        assert_eq!(hook.items.len(), 1, "one new leaf: {hook:?}");
        let item = &hook.items[0];
        assert_eq!(item.change, core::SteeringChange::Added, "{hook:?}");
        assert_eq!(item.dispatch, core::SteeringDispatch::Subagent, "{hook:?}");
        assert_eq!(
            item.owner, None,
            "the new leaf is not owned by the edited leaf's claim"
        );
        assert_eq!(item.verbatim, third);
    }

    /// `#nestedclaimsteer`: adding children turns the formerly executable row
    /// into context. Its existing claim owns neither child; every leaf routes
    /// independently with its full lineage, at every nesting depth.
    #[test]
    fn nested_children_route_independently_with_lineage_at_every_depth() {
        let parent = "Sync PR and Jira state into this document.";
        let first = "First steer child stays with the parent.";
        let second = "Second route child gets its own worker.";
        for marker in ["run", "queue", "loop"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("plan.md");
            let baseline = format!(
                "---\nagent_doc_steering_debounce_ms: 2500\n---\n# S\n\n<!-- agent:{marker} subagents go -->\n- current task\n- {parent}\n<!-- /agent:{marker} -->\n"
            );
            std::fs::write(&file, &baseline).unwrap();
            let cycle =
                agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                    .unwrap();
            seed_for_cycle(
                &file,
                &cycle.cycle_id,
                &baseline,
                Some("current task"),
                Vec::new(),
            )
            .unwrap();
            agent_doc_queue_io::queue_claim::claim(&file, parent, "subagent:pmsync", 3600).unwrap();
            let edited = baseline.replace(
                &format!("- {parent}\n"),
                &format!("- {parent}\n  - {first}\n  - {second}\n"),
            );
            std::fs::write(&file, &edited).unwrap();
            backdate(&file);
            let hook = observe(&file, CONSUMER_HOOK, true)
                .unwrap()
                .unwrap_or_else(|| panic!("{marker}: no steering observation"));
            assert_eq!(hook.items.len(), 2, "{marker}: {hook:?}");
            for leaf in [first, second] {
                let routed = hook
                    .items
                    .iter()
                    .find(|item| item.verbatim == leaf)
                    .unwrap_or_else(|| panic!("{marker}: {leaf} missing: {hook:?}"));
                assert_eq!(routed.change, core::SteeringChange::Added, "{marker}");
                assert_eq!(
                    routed.dispatch,
                    core::SteeringDispatch::Subagent,
                    "{marker}: {hook:?}"
                );
                assert_eq!(routed.owner, None, "{marker}");
            }
            assert!(edited.contains(&format!("\n  - {second}\n")), "{marker}");
            assert!(!edited.contains(&format!("\n- {second}\n")), "{marker}");
            let dispatch =
                agent_doc_queue_io::subagent_dispatch::pending_subagent_dispatch_for_content(
                    &file, &edited,
                )
                .unwrap();
            // `#poolhintparent`: each leaf is listed with its parent.
            assert!(
                dispatch
                    .iter()
                    .any(|head| *head == format!("{parent}: {first}")),
                "{marker}: {dispatch:?}"
            );
            assert!(
                dispatch
                    .iter()
                    .any(|head| *head == format!("{parent}: {second}")),
                "{marker}: {dispatch:?}"
            );
            assert!(
                dispatch.iter().all(|head| head != parent),
                "{marker}: {dispatch:?}"
            );
            let auth = agent_doc_queue_io::subagent_dispatch::subagent_authorization_for_content(
                &file, &edited, second,
            )
            .unwrap();
            let preamble = &auth.subagent_prompt_preamble;
            assert!(
                preamble.contains(&format!("> {parent}: {second}")),
                "{marker}: {preamble}"
            );
            assert!(
                preamble.contains("Prompt tree (`#nestsubmit`"),
                "{marker}: {preamble}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 2500\n---\n# S\n\n<!-- agent:run subagents go -->\n- current task\n- {parent}\n  - {first}\n  - {second}\n<!-- /agent:run -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        let with_children = baseline.clone();
        agent_doc_queue_io::queue_claim::claim(&file, second, "subagent:route", 3600)
            .expect("routed sibling is its own claim target");
        let first_gc = "First grandchild steers the routed child.";
        let second_gc = "Second grandchild routes one level deeper.";
        let with_grandchildren = with_children.replace(
            &format!("  - {second}\n"),
            &format!("  - {second}\n    - {first_gc}\n    - {second_gc}\n"),
        );
        std::fs::write(&file, &with_grandchildren).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("grandchild steering");
        assert_eq!(hook.items.len(), 2, "{hook:?}");
        for leaf in [first_gc, second_gc] {
            let routed = hook
                .items
                .iter()
                .find(|item| item.verbatim == leaf)
                .unwrap_or_else(|| panic!("deeper leaf missing: {leaf}: {hook:?}"));
            assert_eq!(routed.change, core::SteeringChange::Added);
            assert_eq!(
                routed.dispatch,
                core::SteeringDispatch::Subagent,
                "{hook:?}"
            );
            assert_eq!(routed.owner, None);
        }
        assert!(with_grandchildren.contains(&format!("\n    - {second_gc}\n")));
        assert!(!with_grandchildren.contains(&format!("\n- {second_gc}\n")));
        let auth = agent_doc_queue_io::subagent_dispatch::subagent_authorization_for_content(
            &file,
            &with_grandchildren,
            second_gc,
        )
        .unwrap();
        let preamble = &auth.subagent_prompt_preamble;
        assert!(
            preamble.contains(&format!("> {parent}: {second}: {second_gc}")),
            "{preamble}"
        );
        assert!(
            preamble.contains("Prompt tree (`#nestsubmit`"),
            "{preamble}"
        );
        let claims =
            agent_doc_queue_io::queue_claim::active_claims_for_content(&file, &with_grandchildren)
                .unwrap();
        assert!(
            claims.iter().all(|claim| claim.owner != "subagent:route"),
            "the former leaf claim cannot own descendants: {claims:?}"
        );
        agent_doc_queue_io::queue_claim::prune_closed_claims(&file, &with_grandchildren).unwrap();
        let stored = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert!(
            stored
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:route"),
            "prune removes the claim after its row becomes context: {stored:?}"
        );
    }

    /// A reported leaf worker cannot receive more steering. A later sibling or
    /// descendant remains independent at every depth and dispatches while the
    /// coordinator keeps the Reported attempt open for integration
    /// (`#nestedclaimsteer`, `#reportedwritebackdebt`).
    #[test]
    fn reported_nested_claim_routes_the_first_later_child_at_every_depth() {
        let parent = "https://github.com/haiven-dev/haiven-contracts/pull/169";
        let original = "Review the pull request.";
        let follow_up = "Add backlog items into fpe.md.";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("api.md");
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 2500\n---\n# API\n\n<!-- agent:run subagents go -->\n- {parent}\n  - {original}\n  - ~~{parent} #review~~\n<!-- /agent:run -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some(original),
            Vec::new(),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, original, "subagent:pr169", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            original,
            "subagent:pr169",
            "worker-pr169",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(&file, original, Some(claim.generation))
            .unwrap();
        let edited = baseline.replace(
            &format!("  - ~~{parent} #review~~\n"),
            &format!("  - ~~{parent} #review~~\n  - {follow_up}\n"),
        );
        std::fs::write(&file, &edited).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("reported leaf follow-up steering");
        let routed = hook
            .items
            .iter()
            .find(|item| item.verbatim.contains(follow_up))
            .unwrap_or_else(|| panic!("reported leaf follow-up missing: {hook:?}"));
        assert_eq!(routed.change, core::SteeringChange::Added);
        assert_eq!(routed.dispatch, core::SteeringDispatch::Subagent);
        assert_eq!(routed.owner, None);
        let context = hook.render().expect("dispatch steering context");
        assert!(context.contains("dispatch this item NOW"), "{context}");
        let dispatch =
            agent_doc_queue_io::subagent_dispatch::pending_subagent_dispatch_for_content(
                &file, &edited,
            )
            .unwrap();
        assert!(
            dispatch
                .iter()
                .any(|head| *head == format!("{parent}: {follow_up}")),
            "{dispatch:?}"
        );

        let parent = "https://github.com/haiven-dev/haiven-contracts/pull/174";
        let first = "Review the pull request.";
        let addressed = "#address";
        let response = "respond to the review in the PR";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("api.md");
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 2500\n---\n# API\n\n<!-- agent:run subagents go -->\n- {parent}\n  - {first}\n  - {addressed}\n<!-- /agent:run -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, &baseline, Some(first), Vec::new()).unwrap();
        let with_children = baseline.clone();
        let (_, address_claim) = agent_doc_queue_io::queue_claim::claim(
            &file,
            addressed,
            "subagent:pr174-address",
            3600,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            addressed,
            "subagent:pr174-address",
            "worker-pr174-address",
            3600,
            address_claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(
            &file,
            addressed,
            Some(address_claim.generation),
        )
        .unwrap();
        let with_grandchild = with_children.replace(
            &format!("  - {addressed}\n"),
            &format!("  - {addressed}\n    - {response}\n"),
        );
        std::fs::write(&file, &with_grandchild).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("reported nested follow-up steering");
        let routed = hook
            .items
            .iter()
            .find(|item| item.verbatim.contains(response))
            .unwrap_or_else(|| panic!("reported nested follow-up missing: {hook:?}"));
        assert_eq!(routed.change, core::SteeringChange::Added);
        assert_eq!(routed.dispatch, core::SteeringDispatch::Subagent);
        assert_eq!(routed.owner, None);
        let dispatch =
            agent_doc_queue_io::subagent_dispatch::pending_subagent_dispatch_for_content(
                &file,
                &with_grandchild,
            )
            .unwrap();
        assert!(
            dispatch
                .iter()
                .any(|head| *head == format!("{parent}: {addressed}: {response}")),
            "{dispatch:?}"
        );
    }

    /// `#claimsteeringwake`: a claim projection of a row the committed
    /// baseline has not absorbed is one held queue addition. Peek reports
    /// `pending: 1` and no items (`committed:` with no cycle, the closed
    /// cycle id after one). The idle wake does not count that hold or
    /// schedule its recheck. An unclaimed row beside it still rechecks, and
    /// the agent channel still delivers the claimed addition once it settles.
    #[test]
    fn claim_projection_does_not_schedule_a_steering_wake() {
        struct DiskEffects;
        impl agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionEffects for DiskEffects {
            fn current_document_content(
                &self,
                file: &std::path::Path,
                _source: &str,
            ) -> anyhow::Result<String> {
                Ok(std::fs::read_to_string(file)?)
            }

            fn converge_document_or_disk(
                &self,
                file: &std::path::Path,
                target_content: &str,
                source_content: &str,
                _reason: &str,
            ) -> anyhow::Result<()> {
                anyhow::ensure!(
                    std::fs::read_to_string(file)? == source_content,
                    "projection must converge from the authoritative current cut"
                );
                std::fs::write(file, target_content)?;
                Ok(())
            }
        }

        fn project_one(file: &std::path::Path) {
            let effects = DiskEffects;
            let (_, claim) = agent_doc_queue_io::queue_cmd::claim_with_runtime_projection(
                &effects,
                file,
                "#one",
                "subagent:one",
                3600,
            )
            .unwrap();
            let running = agent_doc_queue_io::queue_claim::start_attempt(
                file,
                &claim.item_text,
                "subagent:one",
                "worker:one",
                3600,
                claim.generation,
            )
            .unwrap();
            agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
                &effects,
                file,
                &running.item_text,
                false,
            )
            .unwrap();
        }

        /// The idle supervisor can read the projected document before the
        /// claim checkpoint copies the queue body into the baseline. Restore
        /// that baseline so the observation is that window.
        fn window(
            run_cycle: bool,
            with_unclaimed: bool,
        ) -> (
            Option<SteeringReport>,
            WakeObservation,
            Option<SteeringReport>,
            WakeObservation,
        ) {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("plan.md");
            let committed =
                "<!-- agent:queue subagents go -->\n- do [#other]\n<!-- /agent:queue -->\n";
            let mut live = "<!-- agent:queue subagents go -->\n- do [#one]\n".to_string();
            if with_unclaimed {
                live.push_str("- do [#two]\n");
            }
            live.push_str("<!-- /agent:queue -->\n");
            std::fs::write(&file, &live).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &file,
                committed,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            if run_cycle {
                let cycle = agent_doc_cycle_state_io::start_preflight(
                    &file,
                    Some(committed),
                    Some(committed),
                )
                .unwrap();
                seed_for_cycle(
                    &file,
                    &cycle.cycle_id,
                    committed,
                    Some("do [#other]"),
                    Vec::new(),
                )
                .unwrap();
                close_cycle(&file, committed);
            }
            project_one(&file);
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &file,
                committed,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            // Keep the first observation deterministically inside the settle
            // window even when the parallel suite spends several seconds in
            // claim projection before reaching this assertion.
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
                .unwrap();
            let fresh = observe(&file, CONSUMER_CLI, false).unwrap();
            let fresh_wake = observe_for_wake(&file).unwrap();
            backdate(&file);
            let settled = observe(&file, CONSUMER_CLI, false).unwrap();
            let settled_wake = observe_for_wake(&file).unwrap();
            (fresh, fresh_wake, settled, settled_wake)
        }

        for run_cycle in [false, true] {
            let (fresh, wake, settled, settled_wake) = window(run_cycle, false);
            let fresh = fresh.expect("peek");
            let prefix = if run_cycle { "cycle-" } else { "committed:" };
            assert!(
                fresh.cycle_id.starts_with(prefix),
                "run_cycle={run_cycle} cycle_id={}",
                fresh.cycle_id
            );
            assert!(fresh.items.is_empty(), "{fresh:?}");
            assert_eq!(fresh.pending, 1, "{fresh:?}");
            assert!(fresh.recheck_after_ms.is_some(), "{fresh:?}");
            assert!(wake.items.is_empty(), "{wake:?}");
            assert_eq!(wake.pending, 0, "{wake:?}");
            assert!(wake.recheck_after_ms.is_none(), "{wake:?}");
            // Once settled, the projected `🚧 [#subagent:one#1] do [#one]`
            // addition is the claimer's own bookkeeping (`#selfsteer`): the
            // claim was made with exactly that text, so nothing surfaces.
            let settled = settled.expect("settled peek");
            assert_eq!(settled.pending, 0, "{settled:?}");
            assert!(settled.items.is_empty(), "{settled:?}");
            assert!(settled_wake.items.is_empty(), "{settled_wake:?}");
            assert_eq!(settled_wake.pending, 0, "{settled_wake:?}");
        }

        let (fresh, wake, _settled, settled_wake) = window(false, true);
        let fresh = fresh.expect("peek");
        assert_eq!(fresh.pending, 2, "{fresh:?}");
        assert_eq!(wake.pending, 1, "{wake:?}");
        assert!(wake.recheck_after_ms.is_some(), "{wake:?}");
        assert!(wake.items.is_empty(), "{wake:?}");
        assert_eq!(settled_wake.items.len(), 1, "{settled_wake:?}");
        assert!(
            settled_wake.items[0].verbatim.contains("do [#two]"),
            "{settled_wake:?}"
        );
        assert!(
            !settled_wake.items[0].verbatim.contains("[#one]"),
            "{settled_wake:?}"
        );
    }

    /// Disk-backed claim projection effects for detached-document fixtures.
    struct SelfSteerDiskEffects;

    impl agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionEffects for SelfSteerDiskEffects {
        fn current_document_content(
            &self,
            file: &std::path::Path,
            _source: &str,
        ) -> anyhow::Result<String> {
            Ok(std::fs::read_to_string(file)?)
        }

        fn converge_document_or_disk(
            &self,
            file: &std::path::Path,
            target_content: &str,
            _source_content: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            std::fs::write(file, target_content)?;
            Ok(())
        }
    }

    /// The coordinator's own `queue claim` + `queue start` + projection of
    /// `item`, exactly as the CLI runs them inside one tool call.
    fn coordinator_claims_and_starts(file: &Path, item: &str, owner: &str) {
        let effects = SelfSteerDiskEffects;
        let (_, claim) = agent_doc_queue_io::queue_cmd::claim_with_runtime_projection(
            &effects, file, item, owner, 3600,
        )
        .unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            file,
            &claim.item_text,
            owner,
            &format!("worker:{owner}"),
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
            &effects,
            file,
            &running.item_text,
            false,
        )
        .unwrap();
    }

    /// `#selfsteer` (agent-doc-bugs.md, 2026-11-24): the coordinator added a
    /// `[from:coordinator key=…]` row (or preflight carried an operator row
    /// the hook watermark never acknowledged), then ran `queue claim` and
    /// `queue start` for it. The next PostToolUse hook minted a steering token
    /// whose only item was that row's own claim repaint, `dispatch=
    /// forward_to_owner source=queue change=added owner=subagent:<label>`,
    /// framed as an operator edit. The claimer handed the worker exactly that
    /// text, so a claimed addition unchanged since its claim is the binary's
    /// bookkeeping, in-turn and on the committed-fallback hook watermark alike.
    /// Real operator edits in the same window still surface: a new row, and an
    /// edit of the claimed row (forwarded as an edit, with the claimed text as
    /// `previous`).
    #[test]
    fn coordinator_claim_of_an_unacknowledged_row_is_not_operator_steering() {
        let row = "[from:coordinator key=selfsteer] agent: fix the steering echo #selfsteer";
        let earlier_row = "- fix the flaky test\n";
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n{rows}<!-- /agent:queue -->\n"
            )
        };
        for fallback in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("plan.md");
            let baseline = doc("");
            std::fs::write(&file, &baseline).unwrap();
            let cycle =
                agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                    .unwrap();
            seed_for_cycle(
                &file,
                &cycle.cycle_id,
                &baseline,
                Some("current task"),
                Vec::new(),
            )
            .unwrap();
            if fallback {
                // The live shape: a turn-boundary report left the hook on a
                // committed-baseline fallback watermark (`#steeringstale`).
                close_cycle(&file, &baseline);
                agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                    .unwrap();
                let earlier = doc(earlier_row);
                std::fs::write(&file, &earlier).unwrap();
                agent_doc_snapshot_io::checkpoint_document_baseline(
                    &file,
                    &earlier,
                    agent_doc_ops_log_io::log_op,
                )
                .unwrap();
                close_cycle(&file, &earlier);
                prepare_closeout(&file)
                    .unwrap()
                    .expect("closeout report")
                    .acknowledge(&file)
                    .unwrap();
                let root = project_root(&file).unwrap();
                let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
                let hook = load_watermark(&conn, &state_key(CONSUMER_HOOK, &file))
                    .unwrap()
                    .unwrap();
                assert!(
                    hook.cycle_id.starts_with("committed:"),
                    "fixture must reproduce the fallback hook watermark: {hook:?}"
                );
            }

            // One tool call: the coordinator adds its row and claims + starts
            // it; no hook ran in between.
            let prior = if fallback { earlier_row } else { "" };
            std::fs::write(&file, doc(&format!("{prior}- {row}\n"))).unwrap();
            coordinator_claims_and_starts(&file, row, "subagent:selfsteer");
            let projected = std::fs::read_to_string(&file).unwrap();
            assert!(
                projected.contains("[#subagent:selfsteer#1]"),
                "fixture must carry the claim repaint: {projected}"
            );
            let output = post_tool_use_document_response(
                &file,
                now_ms(),
                |_, _, _, _| Ok(None),
                &mut || false,
                None,
            )
            .unwrap();
            assert!(
                output.is_none(),
                "fallback={fallback}: the coordinator's own claim repaint minted operator steering: {output:?}"
            );

            // A real operator addition in the same window still surfaces, and
            // the claimed row stays silent.
            let with_operator_row = projected.replace(
                "<!-- /agent:queue -->",
                "- operator: also check the wake path\n<!-- /agent:queue -->",
            );
            std::fs::write(&file, &with_operator_row).unwrap();
            let report = observe(&file, CONSUMER_HOOK, true)
                .unwrap()
                .expect("the operator's addition surfaces");
            assert_eq!(report.items.len(), 1, "fallback={fallback}: {report:?}");
            assert!(
                report.items[0]
                    .verbatim
                    .contains("also check the wake path"),
                "fallback={fallback}: {report:?}"
            );
            assert_eq!(report.items[0].change, core::SteeringChange::Added);
            assert_ne!(
                report.items[0].dispatch,
                core::SteeringDispatch::ForwardToOwner
            );
        }
    }

    /// `#selfsteer`: when the operator edits a row the coordinator claimed
    /// before any hook acknowledged it, the first hook still forwards that
    /// edit to the owner, as an edit of the claimed text.
    #[test]
    fn operator_edit_of_an_unacknowledged_claimed_row_still_forwards_to_owner() {
        let row = "[from:coordinator key=selfsteer] agent: fix the steering echo #selfsteer";
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n{rows}<!-- /agent:queue -->\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = doc("");
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        std::fs::write(&file, doc(&format!("- {row}\n"))).unwrap();
        coordinator_claims_and_starts(&file, row, "subagent:selfsteer");
        let projected = std::fs::read_to_string(&file).unwrap();
        let edited = projected.replace(row, &format!("{row}: also cover the wake path"));
        assert_ne!(edited, projected, "fixture must edit the claimed row");
        std::fs::write(&file, &edited).unwrap();
        let claimed = agent_doc_queue_io::queue_claim::claimed_items_for_content(&file, &edited);
        assert!(
            claimed.claims(&format!("{row}: also cover the wake path")),
            "the claim followed the operator edit"
        );
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("the operator's edit surfaces");
        assert_eq!(report.items.len(), 1, "{report:?}");
        let item = &report.items[0];
        assert_eq!(item.dispatch, core::SteeringDispatch::ForwardToOwner);
        assert_eq!(item.owner.as_deref(), Some("subagent:selfsteer"));
        assert!(
            item.verbatim.contains("also cover the wake path"),
            "{item:?}"
        );
        assert_eq!(item.change, core::SteeringChange::Edited, "{item:?}");
        assert!(
            item.previous
                .as_deref()
                .is_some_and(|previous| previous.contains(row)
                    && !previous.contains("also cover the wake path")),
            "{item:?}"
        );
    }

    /// `#selfsteer2` (agent-doc-bugs.md, 2026-11-24, the rel590 row): a running
    /// claimed row the hook already acknowledged is repainted by the binary,
    /// never by the operator: preflight admits its generated `[#q-…]` id (the
    /// claim follows it) and the coordinator's heartbeat `queue claim
    /// --refresh --generation N` re-projects its `🚧 [#owner#N]` prefix. The
    /// next hook minted `dispatch=forward_to_owner change=edited` whose
    /// verbatim was only that repaint, framed as an operator edit, both in the
    /// running turn and on the next cycle's first hook (the seed carried the
    /// pre-id text as an "unsurfaced claimed edit"). A claimed row whose
    /// authored text is unchanged is the binary's bookkeeping; a real operator
    /// edit of the same row still forwards to its owner as an edit.
    #[test]
    fn heartbeat_refresh_repaint_of_a_claimed_row_is_not_operator_steering() {
        let row =
            "[from:chat key=rel590] agent: release + publish agent-doc v0.35.590 from main #rel590";
        let qid = " [#q-e9a6c8313871]";
        let owner = "subagent:rel590";
        let doc = |rows: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n{rows}<!-- /agent:queue -->\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = doc(&format!("- {row}\n"));
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        coordinator_claims_and_starts(&file, row, owner);
        let hook = |label: &str| {
            let output = post_tool_use_document_response(
                &file,
                now_ms(),
                |_, _, _, _| Ok(None),
                &mut || false,
                None,
            )
            .unwrap();
            assert!(
                output.is_none(),
                "{label}: the binary's own repaint of a claimed row minted operator steering: {output:?}"
            );
        };
        hook("claim + start");

        // Preflight queue maintenance admits the row's generated prompt id;
        // the coordinator's heartbeat then refreshes + re-projects the claim.
        let projected = std::fs::read_to_string(&file).unwrap();
        let admitted = projected.replace(row, &format!("{row}{qid}"));
        assert_ne!(admitted, projected, "fixture must admit the prompt id");
        std::fs::write(&file, &admitted).unwrap();
        let refreshed = agent_doc_queue_io::queue_claim::refresh_attempt(
            &file,
            &format!("{row}{qid}"),
            owner,
            3600,
            Some(1),
        )
        .unwrap();
        agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
            &SelfSteerDiskEffects,
            &file,
            &refreshed.item_text,
            false,
        )
        .unwrap();
        let repainted = std::fs::read_to_string(&file).unwrap();
        assert!(
            repainted.contains(&format!("[#{owner}#1]")) && repainted.contains(qid.trim()),
            "fixture must carry the refresh repaint: {repainted}"
        );
        hook("in-turn heartbeat refresh");

        // The same repaint seen from the next cycle: the seed's agent-channel
        // history predates the admitted id.
        let fixture = |content: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("plan.md");
            std::fs::write(&file, content).unwrap();
            (dir, file)
        };
        let (_next_dir, next) = fixture(&baseline);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&next, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &next,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        coordinator_claims_and_starts(&next, row, owner);
        assert!(
            post_tool_use_document_response(
                &next,
                now_ms(),
                |_, _, _, _| Ok(None),
                &mut || false,
                None
            )
            .unwrap()
            .is_none()
        );
        let projected = std::fs::read_to_string(&next).unwrap();
        close_cycle(&next, &projected);
        let admitted = projected.replace(row, &format!("{row}{qid}"));
        std::fs::write(&next, &admitted).unwrap();
        let refreshed = agent_doc_queue_io::queue_claim::refresh_attempt(
            &next,
            &format!("{row}{qid}"),
            owner,
            3600,
            Some(1),
        )
        .unwrap();
        agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
            &SelfSteerDiskEffects,
            &next,
            &refreshed.item_text,
            false,
        )
        .unwrap();
        let woken = std::fs::read_to_string(&next).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&next, Some(&woken), Some(&woken)).unwrap();
        seed_for_cycle(&next, &cycle.cycle_id, &woken, None, Vec::new()).unwrap();
        let output = post_tool_use_document_response(
            &next,
            now_ms(),
            |_, _, _, _| Ok(None),
            &mut || false,
            None,
        )
        .unwrap();
        assert!(
            output.is_none(),
            "next cycle: the seed carried the binary's repaint as operator steering: {output:?}"
        );

        // A real operator edit of the claimed row still forwards to its owner.
        let edited = repainted.replace(
            &format!("{row}{qid}"),
            &format!("{row}: also post on GH #435{qid}"),
        );
        assert_ne!(edited, repainted, "fixture must edit the claimed row");
        std::fs::write(&file, &edited).unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("the operator's edit surfaces");
        assert_eq!(report.items.len(), 1, "{report:?}");
        let item = &report.items[0];
        assert_eq!(item.dispatch, core::SteeringDispatch::ForwardToOwner);
        assert_eq!(item.owner.as_deref(), Some(owner));
        assert_eq!(item.change, core::SteeringChange::Edited, "{item:?}");
        assert!(item.verbatim.contains("also post on GH #435"), "{item:?}");
    }

    /// `#selfsteer3` (agent-doc-bugs.md, 2026-11-24 ~16:40Z, the adv441 row,
    /// build 0.35.590+f7720f3eadf2330b): a claimed NESTED leaf's binary
    /// repaint still minted `dispatch=forward_to_owner change=edited`, with
    /// `previous: https://github.com/btakita/agent-doc/issues/441:
    /// #adversarial-pr` (the claim key's parent-to-leaf nest vector) and
    /// `verbatim: 🚧 [#subagent:adv441#1] #adversarial-pr [#q-55efbe13f8ad]`
    /// (the visible leaf row). `#selfsteer2` compared raw `previous` against
    /// the leaf row, so the same row in nest-vector vs leaf form always read as
    /// an operator edit. A claimed row compares by claim identity (the nest
    /// vector) modulo binary decorations; a real operator edit of the leaf
    /// still forwards to its owner.
    #[test]
    fn heartbeat_refresh_repaint_of_a_claimed_nested_leaf_is_not_operator_steering() {
        let parent = "https://github.com/btakita/agent-doc/issues/441";
        let leaf = "#adversarial-pr";
        let vector = format!("{parent}: {leaf}");
        let qid = " [#q-55efbe13f8ad]";
        let owner = "subagent:adv441";
        let doc = |leaf_row: &str| {
            format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue -->\n- current task\n- ### {parent}\n  - %% Provisional schema 1 shows the reinstall warning %%\n  - {leaf_row}\n<!-- /agent:queue -->\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let baseline = doc(leaf);
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        coordinator_claims_and_starts(&file, &vector, owner);
        let hook = |label: &str| {
            let output = post_tool_use_document_response(
                &file,
                now_ms(),
                |_, _, _, _| Ok(None),
                &mut || false,
                None,
            )
            .unwrap();
            assert!(
                output.is_none(),
                "{label}: the binary's own repaint of a claimed nested leaf minted operator steering: {output:?}"
            );
        };
        hook("claim + start");

        // Preflight admits the leaf's generated prompt id; the coordinator's
        // heartbeat then refreshes + re-projects the claim by its nest vector.
        let projected = std::fs::read_to_string(&file).unwrap();
        let leaf_line = format!("{leaf}\n<!-- /agent:queue -->");
        let admitted =
            projected.replace(&leaf_line, &format!("{leaf}{qid}\n<!-- /agent:queue -->"));
        assert_ne!(admitted, projected, "fixture must admit the prompt id");
        std::fs::write(&file, &admitted).unwrap();
        let refreshed = agent_doc_queue_io::queue_claim::refresh_attempt(
            &file,
            &format!("{vector}{qid}"),
            owner,
            3600,
            Some(1),
        )
        .unwrap();
        agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
            &SelfSteerDiskEffects,
            &file,
            &refreshed.item_text,
            false,
        )
        .unwrap();
        let repainted = std::fs::read_to_string(&file).unwrap();
        assert!(
            repainted.contains(&format!("🚧 [#{owner}#1] {leaf}{qid}")),
            "fixture must carry the refresh repaint: {repainted}"
        );
        hook("in-turn heartbeat refresh");

        // A real operator edit of the claimed leaf still forwards to its owner.
        let edited = repainted.replace(
            &format!("{leaf}{qid}"),
            &format!("{leaf} also cover the Windows thin client{qid}"),
        );
        assert_ne!(edited, repainted, "fixture must edit the claimed leaf");
        std::fs::write(&file, &edited).unwrap();
        let report = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("the operator's edit surfaces");
        assert_eq!(report.items.len(), 1, "{report:?}");
        let item = &report.items[0];
        assert_eq!(item.dispatch, core::SteeringDispatch::ForwardToOwner);
        assert_eq!(item.owner.as_deref(), Some(owner));
        assert_eq!(item.change, core::SteeringChange::Edited, "{item:?}");
        assert!(
            item.verbatim.contains("also cover the Windows thin client"),
            "{item:?}"
        );
    }

    /// `#steerworks` items 1 + 3 (agent-doc-bugs.md, 2026-10-04): the operator
    /// annotates a CLAIMED `#gh-fix` head while the coordinator is idle. The
    /// claim follows the edit, the idle wake fires for it, the woken cycle's
    /// seed keeps it pending, and its first hook says "forward to owner", not
    /// "dispatch a new subagent". Further edits route the same way with no
    /// re-claim; a complete rewrite into a different request is a replacement
    /// that cancels the owner instead (`#krwr`).
    #[test]
    fn claimed_head_edit_wakes_the_idle_coordinator_and_forwards_to_owner() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let url = "https://github.com/btakita/agent-doc/issues/126";
        let head = format!("#subagents: #gh-fix {url}");
        let baseline = format!(
            "---\nagent_doc_steering_debounce_ms: 2500\nprompt_presets:\n  '#subagents': 'run the remaining items in subagents'\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &baseline).unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        seed_for_cycle(&file, &cycle.cycle_id, &baseline, Some(&head), Vec::new()).unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&file, &head, "subagent:ghfix126", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &file,
            &head,
            "subagent:ghfix126",
            "worker:ghfix126",
            3600,
            claim.generation,
        )
        .unwrap();
        let closed = baseline.replace("- current task\n", "");
        std::fs::write(&file, &closed).unwrap();
        close_cycle(&file, &closed);
        let mut report = Vec::new();
        emit_closeout_steering(&file, &mut report);
        assert!(observe_for_wake(&file).unwrap().items.is_empty());

        // Idle: the operator annotates the claimed head.
        let annotated_head =
            format!("🚧 [#subagent:ghfix126#1] {head}: note this is in a Coder environment");
        let annotated = closed.replace(&format!("- {head}\n"), &format!("- {annotated_head}\n"));
        std::fs::write(&file, &annotated).unwrap();
        backdate(&file);
        let claimed = agent_doc_queue_io::queue_claim::claimed_items_for_content(&file, &annotated);
        assert!(
            claimed.claims(&annotated_head),
            "the claim followed the edit"
        );
        let wake = observe_for_wake(&file).unwrap();
        assert_eq!(
            wake.items.len(),
            1,
            "the idle coordinator is woken: {wake:?}"
        );
        assert_eq!(
            wake.items[0].dispatch,
            core::SteeringDispatch::ForwardToOwner
        );
        assert_eq!(wake.items[0].owner.as_deref(), Some("subagent:ghfix126"));

        // The woken cycle: preflight seeds a NEW cycle from the annotated text.
        let woken =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&annotated), Some(&annotated))
                .unwrap();
        seed_for_cycle(&file, &woken.cycle_id, &annotated, None, Vec::new()).unwrap();
        let hook = observe(&file, CONSUMER_HOOK, true)
            .unwrap()
            .expect("first hook");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        let text = hook.render().unwrap();
        assert!(
            text.contains(
                "dispatch=forward_to_owner source=queue change=edited owner=subagent:ghfix126"
            ),
            "{text}"
        );
        assert!(text.contains(&format!("previous: {head}")), "{text}");
        assert!(!text.contains("dispatch=subagent"), "{text}");

        // A trailing period: still the owner's work, no re-claim needed.
        let period = annotated.replace(&annotated_head, &format!("{annotated_head}."));
        std::fs::write(&file, &period).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_eq!(hook.items.len(), 1, "{hook:?}");
        assert_eq!(
            hook.items[0].dispatch,
            core::SteeringDispatch::ForwardToOwner
        );
        let ledger =
            agent_doc_queue_io::queue_claim::load_ledger_following(&file, &period).unwrap();
        assert_eq!(ledger.claims.len(), 1, "{ledger:?}");
        assert_eq!(ledger.claims[0].owner, "subagent:ghfix126");
        // Closeout pruning keeps (and persists) the followed claim.
        agent_doc_queue_io::queue_claim::prune_closed_claims(&file, &period).unwrap();
        let stored = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        assert_eq!(stored.claims.len(), 1, "{stored:?}");
        assert_eq!(
            stored.claims[0].item_text,
            agent_doc_element_queue::strip_attempt_projection_prefix(&format!("{annotated_head}."))
        );

        // `#krwr`: replacing the row with a different request in its slot is
        // a deletion plus new work, not an edit: the owner is cancelled and
        // the new row is unclaimed, ordinary queue work.
        let replacement = "replace this claimed work with a wholly different request";
        let rewritten = period.replace(&format!("{annotated_head}."), replacement);
        std::fs::write(&file, &rewritten).unwrap();
        backdate(&file);
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
        assert_replacement_cancels(&file, &hook, &rewritten, replacement, "subagent:ghfix126");
    }

    /// `#krwr` assertions shared by the replacement tests: the replaced row's
    /// owner gets `cancel_claimed`, the new row is unowned queue work, and the
    /// ledger tombstones the attempt instead of following it.
    fn assert_replacement_cancels(
        file: &Path,
        report: &SteeringReport,
        content: &str,
        replacement: &str,
        owner: &str,
    ) {
        assert!(
            report
                .items
                .iter()
                .all(|item| item.dispatch != core::SteeringDispatch::ForwardToOwner),
            "{report:?}"
        );
        let cancelled: Vec<_> = report
            .items
            .iter()
            .filter(|item| item.dispatch == core::SteeringDispatch::CancelClaimed)
            .collect();
        assert_eq!(cancelled.len(), 1, "{report:?}");
        assert_eq!(cancelled[0].change, core::SteeringChange::Deleted);
        assert_eq!(cancelled[0].owner.as_deref(), Some(owner));
        assert_ne!(cancelled[0].verbatim, replacement);
        let added: Vec<_> = report
            .items
            .iter()
            .filter(|item| item.verbatim == replacement)
            .collect();
        assert_eq!(added.len(), 1, "{report:?}");
        assert_eq!(added[0].change, core::SteeringChange::Added);
        assert_eq!(added[0].owner, None, "{report:?}");
        assert_eq!(added[0].previous, None, "{report:?}");
        let rendered = report.render().expect("render");
        assert!(rendered.contains("dispatch=cancel_claimed"), "{rendered}");
        assert!(
            !rendered.contains("dispatch=forward_to_owner"),
            "{rendered}"
        );

        let claimed = agent_doc_queue_io::queue_claim::claimed_items_for_content(file, content);
        assert!(
            !claimed.claims(replacement),
            "the new row is unclaimed and dispatchable"
        );
        let stored = agent_doc_queue_io::queue_claim::load_ledger(file).unwrap();
        assert!(stored.claims.is_empty(), "{stored:?}");
        assert_eq!(stored.cancellations.len(), 1, "{stored:?}");
        assert_eq!(stored.cancellations[0].claim.owner, owner);
    }

    /// `#krwr`: deleting a claimed `do [#a]` row while adding `do [#b]` in
    /// the same slot cancels `#a`'s worker; `do [#b]` is new work. Rewriting
    /// the prose of a row that keeps its tracked id still steers the owner.
    #[test]
    fn replacing_a_claimed_id_row_in_its_slot_cancels_but_a_same_id_rewrite_forwards() {
        for (after, replaced) in [
            ("do [#b]", true),
            ("do [#a]: actually ship it as a migration instead", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("plan.md");
            let head = "do [#a]";
            let baseline = format!(
                "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:queue go -->\n- current task\n- {head}\n- later work\n<!-- /agent:queue -->\n"
            );
            std::fs::write(&file, &baseline).unwrap();
            let cycle =
                agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                    .unwrap();
            seed_for_cycle(
                &file,
                &cycle.cycle_id,
                &baseline,
                Some("current task"),
                Vec::new(),
            )
            .unwrap();
            let (_, claim) =
                agent_doc_queue_io::queue_claim::claim(&file, head, "subagent:a", 3600).unwrap();
            agent_doc_queue_io::queue_claim::start_attempt(
                &file,
                head,
                "subagent:a",
                "/root/a",
                3600,
                claim.generation,
            )
            .unwrap();

            let edited = baseline.replace(&format!("- {head}\n"), &format!("- {after}\n"));
            std::fs::write(&file, &edited).unwrap();
            backdate(&file);
            let report = observe(&file, CONSUMER_HOOK, true).unwrap().expect("hook");
            if replaced {
                assert_replacement_cancels(&file, &report, &edited, after, "subagent:a");
                let cancelled = report
                    .items
                    .iter()
                    .find(|item| item.dispatch == core::SteeringDispatch::CancelClaimed)
                    .unwrap();
                assert_eq!(cancelled.verbatim, head);
                assert_eq!(cancelled.worker_id.as_deref(), Some("/root/a"));
                assert_eq!(cancelled.generation, Some(claim.generation));
            } else {
                assert_eq!(report.items.len(), 1, "{report:?}");
                let item = &report.items[0];
                assert_eq!(item.change, core::SteeringChange::Edited);
                assert_eq!(item.dispatch, core::SteeringDispatch::ForwardToOwner);
                assert_eq!(item.owner.as_deref(), Some("subagent:a"));
                assert_eq!(item.generation, Some(claim.generation));
                assert_eq!(item.previous.as_deref(), Some(head));
                assert_eq!(item.verbatim, after);
                let stored =
                    agent_doc_queue_io::queue_claim::load_ledger_following(&file, &edited).unwrap();
                assert_eq!(stored.claims.len(), 1, "{stored:?}");
                assert!(stored.cancellations.is_empty(), "{stored:?}");
                assert!(
                    agent_doc_queue_io::queue_claim::claimed_items_for_content(&file, &edited)
                        .claims(after)
                );
            }
        }
    }

    /// `#steerbaselineabsorb` (agent-doc-bugs.md, 2026-10-04): the operator
    /// finished a prompt line while `respond` was committing, the commit
    /// absorbed it, and the steering hook kept re-surfacing the same item after
    /// a later cycle had answered and committed it. Once the absorbed prompt is
    /// answered, no steering consumer lists it again.
    #[test]
    fn answered_absorbed_steering_is_never_resurfaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        let prompt = "testing to see if you pick this up.";
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# S\n\n<!-- agent:exchange -->\nEarlier prompt.\n\n### Re: Earlier prompt\n\nAnswer.\n<!-- /agent:exchange -->\n";
        std::fs::write(&file, baseline).unwrap();
        let first =
            agent_doc_cycle_state_io::start_preflight(&file, Some(baseline), Some(baseline))
                .unwrap();
        seed_for_cycle(&file, &first.cycle_id, baseline, None, Vec::new()).unwrap();

        // The closeout commit absorbs the operator's line into its baseline.
        let absorbed = baseline.replace("Answer.\n", &format!("Answer.\n\n{prompt}\n"));
        std::fs::write(&file, &absorbed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &absorbed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        close_cycle(&file, &absorbed);
        backdate(&file);

        // Control: the hook's stale cycle base still derives the item.
        let peek = observe(&file, CONSUMER_HOOK, false)
            .unwrap()
            .expect("hook peek");
        assert_eq!(peek.items.len(), 1, "{peek:?}");
        assert_eq!(peek.items[0].verbatim, prompt);
        assert_eq!(peek.items[0].dispatch, core::SteeringDispatch::AddressNow);
        // The `steering pending` report persists it: the committed baseline
        // carries the text, so the next preflight would otherwise diff clean.
        assert_eq!(
            crate::absorbed_steering::record_reported(&file, &peek.items, &first.cycle_id).unwrap(),
            vec![prompt.to_string()]
        );
        assert_eq!(
            crate::absorbed_steering::unanswered_prompts(&file).unwrap(),
            vec![prompt.to_string()]
        );

        // A later response cycle answers it and commits without a preflight
        // re-seed (a `respond` that reopens a committed cycle from HEAD).
        let second =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&absorbed), Some(&absorbed))
                .unwrap();
        assert_ne!(second.cycle_id, first.cycle_id);
        let answered = absorbed.replace(
            "<!-- /agent:exchange -->",
            "### Re: testing to see — opus\n\nYes, picked up.\n<!-- /agent:exchange -->",
        );
        std::fs::write(&file, &answered).unwrap();
        capture_response_body(
            &file,
            "<!-- patch:exchange -->\n### Re: testing to see — opus\n\nYes, picked up.\n<!-- /patch:exchange -->\n",
            &absorbed,
        );
        close_cycle(&file, &answered);
        backdate(&file);

        assert!(
            crate::absorbed_steering::unanswered_prompts(&file)
                .unwrap()
                .is_empty()
        );
        let hook = observe(&file, CONSUMER_HOOK, true).unwrap();
        assert!(
            hook.as_ref().is_none_or(|report| report.items.is_empty()),
            "{hook:?}"
        );
        assert!(observe_for_wake(&file).unwrap().items.is_empty());
        assert!(pending_steering_items(&file, &answered).is_empty());
    }
}
