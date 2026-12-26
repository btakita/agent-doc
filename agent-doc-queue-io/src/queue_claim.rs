//! Durable queue-item claims (`#queueclaim`).
//!
//! Storage for [`agent_doc_queue::queue_claim`]: one `queue_document_state` row
//! per document (`state_kind = "queue_claims"`) in the project `state.db`,
//! holding the document's [`QueueClaimLedger`] as JSON. Claims are
//! document-scoped rather than cycle-scoped on purpose: a subagent outlives the
//! cycle that dispatched it, and the parent turn may close several cycles while
//! the worker is still running.
//!
//! The readers here are consulted by actorless one-shot boundaries (the Stop
//! hooks, `session-check`, preflight's queue projection), the same seams that
//! already read the continuation request and marker from `state.db`. Nothing
//! here arbitrates a live actor transition; a claim only removes a head from
//! the in-session loop's drainable set.
//!
//! Read-modify-write runs inside `BEGIN IMMEDIATE`, so two subagents claiming
//! different heads at once cannot lose either claim.

use agent_doc_fs::project_document_state_identity;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_doc_queue::queue_claim::{
    ClaimFollowOutcome, ClaimHeadSource, ClaimOutcome, ClaimOwnerLiveness, ClaimOwnerSession,
    ClaimQueueView, ClaimedQueueItems, QueueClaim, QueueClaimCancellationReceipt, QueueClaimLedger,
    QueueClaimMiss, QueueClaimRefreshRefused, QueueClaimState, claim_identity, claim_row_key,
    nest_leaf_matches, resolve_claim_target_in_views, same_claim_row,
};
use agent_doc_queue::queue_continuation::{
    all_executable_row_keys, all_queue_head_texts, live_queue_head_identities,
    live_queue_head_texts,
};
use anyhow::{Context, Result, bail};

use agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND;

/// Debug-build test seam (`#finalgrace`): an `agent-doc` process built with
/// debug assertions reads the claim-ledger clock from this variable when it is
/// set to whole epoch seconds. An integration test pins it on every CLI command
/// it spawns, so claim timestamps, TTL expiry, and the
/// [`DISPATCH_EVIDENCE_GRACE_SECS`](agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS)
/// age of an unacknowledged claim do not depend on how fast the test ran.
/// Optimized (release) builds ignore it.
pub const TEST_CLAIM_CLOCK_ENV: &str = "AGENT_DOC_TEST_QUEUE_CLAIM_NOW_SECS";

thread_local! {
    static PINNED_CLAIM_CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Restores the previous thread pin when dropped; see
/// [`pin_claim_clock_for_current_thread`].
#[must_use = "the claim clock is pinned only while the guard is alive"]
pub struct PinnedClaimClock {
    previous: Option<u64>,
}

impl Drop for PinnedClaimClock {
    fn drop(&mut self) {
        PINNED_CLAIM_CLOCK.with(|pinned| pinned.set(self.previous));
    }
}

/// In-process form of [`TEST_CLAIM_CLOCK_ENV`] for unit tests (`#finalgrace`).
/// Process environment is shared by every test thread, so an in-process test
/// pins the claim clock for its own thread instead. Debug builds only.
#[doc(hidden)]
pub fn pin_claim_clock_for_current_thread(now_secs: u64) -> PinnedClaimClock {
    PinnedClaimClock {
        previous: PINNED_CLAIM_CLOCK.with(|pinned| pinned.replace(Some(now_secs))),
    }
}

/// The clock every claim-ledger timestamp and dispatch-acknowledgement age is
/// measured on. Production reads the system clock; a debug build honours a
/// thread pin, then [`TEST_CLAIM_CLOCK_ENV`].
pub fn claim_clock_now_secs() -> u64 {
    if cfg!(debug_assertions) {
        if let Some(pinned) = PINNED_CLAIM_CLOCK.with(std::cell::Cell::get) {
            return pinned;
        }
        if let Some(pinned) = std::env::var(TEST_CLAIM_CLOCK_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            return pinned;
        }
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn now_secs() -> u64 {
    claim_clock_now_secs()
}

/// The harness session the current process runs in (`#claimownerliveness`),
/// from its environment. A subagent inherits its coordinator's variables, so a
/// claim a subagent makes binds to the coordinator session. `None` outside any
/// harness.
pub fn current_owner_session() -> Option<ClaimOwnerSession> {
    owner_session_from_env(|key| std::env::var(key).ok())
}

fn owner_session_from_env(var: impl Fn(&str) -> Option<String>) -> Option<ClaimOwnerSession> {
    // Grok wins when both are set, matching `detect_harness`. The conversation
    // id names the owner harness. It is not a resume key (`#crossagenthandoff`).
    ClaimOwnerSession::from_env_lookup(var)
}

pub use agent_doc_turn_status_io::claim_owner_liveness;

/// One read-consistent view of the queue-claim authority.
///
/// The idle supervisor pairs this with the document CRDT revision. Claims live
/// in `state.db`, so a stable document revision alone is not enough to memoize a
/// drainability decision. Equality intentionally compares only the claims that
/// are active at the snapshot's observation time: the wall clock may advance
/// without changing drainability, while crossing a claim expiry changes the
/// snapshot and invalidates the memo.
#[derive(Debug, Clone)]
pub struct QueueClaimSnapshot {
    ledger: QueueClaimLedger,
    observed_at_secs: u64,
    active_claims: Vec<QueueClaim>,
}

impl PartialEq for QueueClaimSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.active_claims == other.active_claims
    }
}

impl Eq for QueueClaimSnapshot {}

impl QueueClaimSnapshot {
    /// Resolve claimed and queue-held heads against `content` without another
    /// state-db read. This keeps the claim snapshot and the resulting queue-head
    /// observation from straddling a claim mutation.
    pub fn claimed_items_for_content(&self, file: &Path, content: &str) -> ClaimedQueueItems {
        let mut ledger = self.ledger.clone();
        if !ledger.claims.is_empty()
            && let Some(view) = ClaimQueueView::from_content(content)
        {
            let outcome = ledger.follow_edits_in_view(self.observed_at_secs, &view);
            log_followed(file, &outcome);
        }
        let _guard = steer_guard(snapshots_from_ledger(&ledger));
        let live = live_queue_head_identities(content);
        let claimed = ledger.claimed_items(self.observed_at_secs, live.as_ref());
        claimed_items_with_non_ledger_holds(file, content, claimed)
            .with_user_prompt_backlog_same_work(content)
    }
}

fn load_from_conn(
    conn: &agent_doc_sqlite::state_store::Connection,
    document_hash: &str,
) -> Result<QueueClaimLedger> {
    let Some(record) = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        conn,
        document_hash,
        QUEUE_CLAIMS_STATE_KIND,
    )?
    else {
        return Ok(QueueClaimLedger::default());
    };
    // `#claimdispatchidentity`: the decode re-keys claims stored under an older
    // identity rule; the next mutation persists the re-key.
    QueueClaimLedger::from_state_payload(&record.payload_json)
}

/// Store `ledger` verbatim, bypassing claim transitions, so tests can stage
/// an exact claim (followed texts, reported state) for IO that reads it.
#[cfg(test)]
pub(crate) fn store_ledger_for_test(file: &Path, ledger: &QueueClaimLedger) -> Result<()> {
    let (root, document_hash, canonical_path) = project_document_state_identity(file)?
        .context("test document is not inside an agent-doc project")?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
        &conn,
        &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
            document_hash,
            state_kind: QUEUE_CLAIMS_STATE_KIND.to_string(),
            canonical_path,
            payload_json: serde_json::to_string(ledger)?,
            updated_at_secs: now_secs(),
        },
    )?;
    Ok(())
}

/// Apply `mutate` to the document's ledger in one immediate transaction.
pub(crate) fn mutate_ledger<T>(
    file: &Path,
    mutate: impl FnOnce(&mut QueueClaimLedger) -> Result<T>,
) -> Result<T> {
    mutate_ledger_in_view(file, None, mutate)
}

fn mutate_ledger_in_view<T>(
    file: &Path,
    view: Option<&ClaimQueueView>,
    mutate: impl FnOnce(&mut QueueClaimLedger) -> Result<T>,
) -> Result<T> {
    let Some((root, document_hash, canonical_path)) = project_document_state_identity(file)? else {
        bail!(
            "{} is not inside an agent-doc project (no .agent-doc root); queue claims need state.db",
            file.display()
        );
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .context("begin queue claim transaction")?;
    let result = (|| {
        let mut ledger = load_from_conn(&conn, &document_hash)?;
        // `#claimfollowsedit`: persist claims that followed an operator
        // annotation of their head before the mutation looks them up.
        if !ledger.claims.is_empty() {
            let disk_view = view
                .is_none()
                .then(|| std::fs::read_to_string(file).ok())
                .flatten()
                .as_deref()
                .and_then(ClaimQueueView::from_content);
            if let Some(view) = view.or(disk_view.as_ref()) {
                log_followed(file, &ledger.follow_edits_in_view(now_secs(), view));
            }
        }
        let value = mutate(&mut ledger)?;
        if ledger.claims.is_empty() && ledger.cancellations.is_empty() {
            agent_doc_sqlite::state_store::clear_queue_document_state_in_db(
                &conn,
                &document_hash,
                QUEUE_CLAIMS_STATE_KIND,
            )?;
        } else {
            agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
                &conn,
                &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                    document_hash: document_hash.clone(),
                    state_kind: QUEUE_CLAIMS_STATE_KIND.to_string(),
                    canonical_path: canonical_path.clone(),
                    payload_json: serde_json::to_string(&ledger)
                        .context("serialize queue claim ledger")?,
                    updated_at_secs: now_secs(),
                },
            )?;
        }
        // `#restartjournal`: the compact restart projection is a durable sink
        // written in the same transaction as its authoritative claim cut. It
        // never arbitrates the live claim transition and cannot expose a newer
        // claim paired with an older recovery checkpoint after a crash.
        crate::restart_journal::sync_claims_with_conn(
            &conn,
            &document_hash,
            &canonical_path,
            &ledger,
            now_secs(),
        )?;
        Ok(value)
    })();
    match result {
        Ok(value) => {
            conn.execute_batch("COMMIT")
                .context("commit queue claim transaction")?;
            Ok(value)
        }
        Err(err) => {
            if let Err(rollback) = conn.execute_batch("ROLLBACK") {
                eprintln!("[queue-claim] WARNING: rollback failed after {err:#}: {rollback}");
            }
            Err(err)
        }
    }
}

fn log_followed(file: &Path, outcome: &ClaimFollowOutcome) {
    for (previous, current) in &outcome.followed {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_followed_edit previous_bytes={} current_bytes={} (#claimfollowsedit)",
                previous.len(),
                current.len()
            ),
        );
    }
    // `#claimfollowstruck`: a claim that had followed off a struck row onto
    // unrelated live work is restored onto its struck row, where the strike
    // policy judges it (retire a finished attempt, `❔` for a running one).
    for (held, restored) in &outcome.unfollowed_struck {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_unfollowed_struck held_bytes={} restored_bytes={} (#claimfollowstruck)",
                held.len(),
                restored.len()
            ),
        );
    }
}

/// The ledger as of `content`: claims carried across operator annotations
/// of their heads (`#claimfollowsedit`). Read-only; the next mutation
/// persists the follow.
pub fn load_ledger_following(file: &Path, content: &str) -> Result<QueueClaimLedger> {
    let mut ledger = load_ledger(file)?;
    if !ledger.claims.is_empty()
        && let Some(view) = ClaimQueueView::from_content(content)
    {
        ledger.follow_edits_in_view(now_secs(), &view);
    }
    Ok(ledger)
}

/// Status-only counterpart that never initializes, migrates, repairs, or
/// retention-prunes the project state database.
pub fn load_ledger_following_read_only(file: &Path, content: &str) -> Result<QueueClaimLedger> {
    let mut ledger = load_ledger_read_only(file)?;
    if !ledger.claims.is_empty()
        && let Some(view) = ClaimQueueView::from_content(content)
    {
        ledger.follow_edits_in_view(now_secs(), &view);
    }
    Ok(ledger)
}

/// Compatibility baselines for an older folded `#nestedclaimsteer` entry.
/// Canonical parsed trees are already leaf-only.
pub fn nested_claim_steer_snapshots(
    file: &Path,
    content: &str,
) -> Vec<agent_doc_queue::nested_claim_steer::ClaimTimeSnapshot> {
    let Ok(ledger) = load_ledger_following(file, content) else {
        return Vec::new();
    };
    snapshots_from_ledger(&ledger)
}

fn snapshots_from_ledger(
    ledger: &QueueClaimLedger,
) -> Vec<agent_doc_queue::nested_claim_steer::ClaimTimeSnapshot> {
    let now = now_secs();
    ledger
        .claims
        .iter()
        .filter(|claim| claim.blocks_dispatch(now))
        .map(agent_doc_queue::nested_claim_steer::ClaimTimeSnapshot::from_claim)
        .collect()
}

/// Marker-stripped text of the expanded row whose lineage key is `target`.
///
/// `None` when that row is already `target` (a top-level head, or a tracked
/// directive). A nested leaf's key is the nest vector, so the returned text is
/// the authored row (`#nestlistlineage`).
fn nested_claim_row_at_claim(file: &Path, target: &str) -> Option<String> {
    let content = std::fs::read_to_string(file).ok()?;
    let _guard = steer_guard(nested_claim_steer_snapshots(file, &content));
    all_executable_row_keys(&content)?
        .into_iter()
        .find_map(|(display, lineage)| (lineage == target && display != target).then_some(display))
}

fn steer_guard(
    snapshots: Vec<agent_doc_queue::nested_claim_steer::ClaimTimeSnapshot>,
) -> Option<agent_doc_queue::nested_claim_steer::NestedClaimSteerGuard> {
    agent_doc_queue::nested_claim_steer::NestedClaimSteerGuard::install_if_nonempty(snapshots)
}

pub fn steer_guard_for(
    file: &Path,
    content: &str,
) -> Option<agent_doc_queue::nested_claim_steer::NestedClaimSteerGuard> {
    steer_guard(nested_claim_steer_snapshots(file, content))
}

/// [`steer_guard_for`] under a name the preflight hot path can call.
///
/// `agent-doc-preflight-io` budgets the `guard_` token. This alias keeps that
/// source free of it.
pub fn nested_claim_steer_for(
    file: &Path,
    content: &str,
) -> Option<agent_doc_queue::nested_claim_steer::NestedClaimSteerGuard> {
    steer_guard_for(file, content)
}

/// Owner of every active claim on a live head of `content`, by identity
/// (`#claimedsteerwake`). An unreadable ledger is reported and empty.
pub fn claim_owners_for_content(
    file: &Path,
    content: &str,
) -> std::collections::HashMap<agent_doc_element_queue::QueueItemIdentity, String> {
    match load_ledger_following(file, content) {
        Ok(ledger) if ledger.claims.is_empty() => Default::default(),
        Ok(ledger) => {
            let _guard = steer_guard(snapshots_from_ledger(&ledger));
            let live = live_queue_head_identities(content);
            ledger.owners(now_secs(), live.as_ref())
        }
        Err(err) => {
            eprintln!(
                "[queue-claim] WARNING: could not read queue claims for {}: {err:#}",
                file.display()
            );
            Default::default()
        }
    }
}

/// The document's stored claim ledger, including expired/closed rows.
///
/// Inside a [`PlannedClaimLedgerOverlay`] for the same document the ledger
/// also carries that overlay's staged writes, so a queue-maintenance pass
/// reads the successor it is computing before the writes are applied.
pub fn load_ledger(file: &Path) -> Result<QueueClaimLedger> {
    let Some((root, document_hash, _)) = project_document_state_identity(file)? else {
        return Ok(QueueClaimLedger::default());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let mut ledger = load_from_conn(&conn, &document_hash)?;
    apply_planned_claim_overlay(&document_hash, &mut ledger)?;
    Ok(ledger)
}

pub fn load_ledger_read_only(file: &Path) -> Result<QueueClaimLedger> {
    let Some((root, document_hash, _)) = project_document_state_identity(file)? else {
        return Ok(QueueClaimLedger::default());
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(QueueClaimLedger::default());
    }
    let conn = agent_doc_sqlite::state_store::open_state_db_read_only(&root)?;
    if !agent_doc_sqlite::state_store::state_table_exists(&conn, "queue_document_state")? {
        let mut ledger = QueueClaimLedger::default();
        apply_planned_claim_overlay(&document_hash, &mut ledger)?;
        return Ok(ledger);
    }
    let mut ledger = load_from_conn(&conn, &document_hash)?;
    apply_planned_claim_overlay(&document_hash, &mut ledger)?;
    Ok(ledger)
}

/// Work texts of projection-bearing queue-head rows.
fn row_head_texts(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|row| agent_doc_document::queue_projection::strip_in_progress_marker(row))
        .collect()
}

/// Capture the claim authority once for a memoized queue-head decision.
///
/// Expired claims are omitted from the equality token, so a cache remains hot
/// while the wall clock advances but invalidates exactly when a live claim
/// expires (or is created, refreshed, reassigned, or released).
pub fn snapshot(file: &Path) -> Result<QueueClaimSnapshot> {
    let observed_at_secs = now_secs();
    let ledger = load_ledger(file)?;
    let active_claims = ledger
        .active(observed_at_secs, None)
        .into_iter()
        .cloned()
        .collect();
    Ok(QueueClaimSnapshot {
        ledger,
        observed_at_secs,
        active_claims,
    })
}

/// Live queue heads of the editor/CRDT authority's current text, the view
/// preflight computes `queue_subagent_dispatch` from. `None` when no editor
/// owns the document (disk is the authority) or no current cut is available.
pub(crate) fn editor_authority_text(file: &Path, source: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(text) = tests::unsaved_editor_text(file) {
        return Some(text);
    }
    match agent_doc_controller_io::project_controller::current_text_via_controller_model_read_for_doc(
        file, source,
    ) {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. })) => Some(text),
        _ => None,
    }
}

/// Compatibility fallback for an older folded `#nestedclaimsteer` view.
fn resolve_expanded_claim_target(
    file: &Path,
    item: &str,
    content: &str,
    authority_text: Option<&str>,
) -> Option<(String, agent_doc_queue::queue_claim::ClaimHeadSource)> {
    let _guard = steer_guard(nested_claim_steer_snapshots(file, content))?;
    let disk_heads = all_queue_head_texts(content).unwrap_or_default();
    let authority_heads = authority_text.and_then(all_queue_head_texts);
    agent_doc_queue::queue_claim::resolve_claim_target_in_views(
        item,
        &disk_heads,
        authority_heads.as_deref(),
    )
    .ok()
}

/// Resolve a generated prompt selector against the same pure identity
/// projection preflight exposes before comprehensive maintenance persists it.
/// Return the authored row text so the durable claim remains valid both before
/// and after the background reconciler annotates the document.
fn resolve_projected_claim_target(
    file: &Path,
    item: &str,
    disk_content: &str,
    authority_content: Option<&str>,
) -> Option<(String, ClaimHeadSource)> {
    let (content, source) = authority_content
        .map(|content| (content, ClaimHeadSource::EditorAuthority))
        .unwrap_or((disk_content, ClaimHeadSource::Disk));
    let authored_heads = all_queue_head_texts(content)?;
    let projection = agent_doc_queue::prompt_identity::project(
        content,
        &agent_doc_hash::document_id_for_path(file),
    );
    if projection.assignments.is_empty() {
        return None;
    }
    let projected_heads = all_queue_head_texts(&projection.content)?;
    let projected_target =
        agent_doc_queue::queue_claim::resolve_claim_target(item, &projected_heads).ok()?;
    let target_identity = claim_identity(&projected_target);
    let index = projected_heads
        .iter()
        .position(|head| claim_identity(head) == target_identity)?;
    authored_heads
        .get(index)
        .cloned()
        .map(|target| (target, source))
}

/// Resolve a claim `--item` against the live editor authority when available,
/// otherwise against the on-disk document (GH #124 ask 5, GH #296): dispatch
/// and claim must agree on what a live head is even while an editor save to
/// disk is deferred. Returns the resolved head and every queue of the view it
/// resolved in (a new claim's anchor, `#claimfollowedit`; per queue, so a
/// claim never aligns with a sibling queue, `#claimfollowstruck`), with their
/// lifecycle projection retained as row evidence (`#claimrowmigrate`).
///
/// An item that names no live head but names a claim that has since followed
/// an operator edit of its line resolves to the line it became
/// (`#claimfollowedit`), so a worker's `--refresh` / `release` by the text it
/// was handed still reaches its claim.
fn resolve_live_claim_target(
    file: &Path,
    item: &str,
    source: &str,
) -> Result<(String, ClaimQueueView)> {
    resolve_claim_target(file, item, source, false).map(|(target, view, _)| (target, view))
}

fn resolve_claim_target(
    file: &Path,
    item: &str,
    source: &str,
    allow_structural_report: bool,
) -> Result<(String, ClaimQueueView, bool)> {
    let content = std::fs::read_to_string(file)
        .with_context(|| format!("read {} to resolve queue item {item:?}", file.display()))?;
    let disk_view = ClaimQueueView::from_content(&content).unwrap_or_default();
    // Claim keys are nest vectors for a nested non-tracked leaf
    // (`#nestlistlineage`), from every queue. Display rows stay on the anchor
    // via `disk_view`.
    let disk_heads = all_queue_head_texts(&content).unwrap_or_default();
    // The editor/CRDT authority's current text, the view preflight computes
    // `queue_subagent_dispatch` from. `None` when no editor owns the document
    // (disk is the authority) or no current cut is available.
    let authority_text = editor_authority_text(file, source);
    let authority_heads = authority_text.as_deref().and_then(all_queue_head_texts);
    let authority_view = authority_heads.as_ref().map(|_| {
        authority_text
            .as_deref()
            .and_then(ClaimQueueView::from_content)
            .unwrap_or_default()
    });
    let view = authority_view.as_ref().unwrap_or(&disk_view);
    // Match the structural identity before ordinary selector resolution can
    // interpret a stale parent offer as the prefix of a new leaf vector.
    if view.is_context_only(&claim_identity(item)) {
        if allow_structural_report {
            return Ok((item.to_string(), view.clone(), true));
        }
        return Err(QueueClaimMiss {
            item: item.to_string(),
            live_heads: authority_heads.unwrap_or(disk_heads),
            ambiguous: Vec::new(),
        }
        .into());
    }
    let resolved = resolve_claim_target_in_views(item, &disk_heads, authority_heads.as_deref());
    let (target, view) = match resolved {
        Ok(resolved) => resolved,
        Err(miss) if miss.ambiguous.is_empty() => {
            let projected =
                resolve_projected_claim_target(file, item, &content, authority_text.as_deref());
            let expanded = projected.or_else(|| {
                resolve_expanded_claim_target(file, item, &content, authority_text.as_deref())
            });
            if let Some(resolved) = expanded {
                resolved
            } else {
                let authority = authority_heads.as_deref().zip(authority_view.as_ref());
                match followed_claim_target(file, item, (&disk_heads, &disk_view), authority) {
                    Some(resolved) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "{source}_resolved_followed_edit source={} item_bytes={} target_bytes={} (#claimfollowedit)",
                                resolved.1.as_str(),
                                item.trim().len(),
                                resolved.0.trim().len()
                            ),
                        );
                        resolved
                    }
                    None => return Err(miss.into()),
                }
            }
        }
        Err(miss) => return Err(miss.into()),
    };
    if view == ClaimHeadSource::EditorAuthority
        && agent_doc_queue::queue_claim::resolve_claim_target(item, &disk_heads).is_err()
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_resolved source={} reason=head_not_yet_saved_to_disk item_bytes={}",
                view.as_str(),
                item.trim().len()
            ),
        );
    }
    let queues = match view {
        ClaimHeadSource::Disk => disk_view,
        ClaimHeadSource::EditorAuthority => authority_view.unwrap_or_default(),
    };
    Ok((target, queues, false))
}

/// The live head a claim that followed an operator edit away from `item`
/// now holds (`#claimfollowedit`), in the authoritative view. The editor cut
/// is authoritative when present; disk is used only while detached. `None`
/// when no single claim followed away from `item`. Rows may carry their
/// lifecycle projection (`#claimrowmigrate`).
fn followed_claim_target(
    file: &Path,
    item: &str,
    disk: (&[String], &ClaimQueueView),
    authority: Option<(&[String], &ClaimQueueView)>,
) -> Option<(String, ClaimHeadSource)> {
    let stored = load_ledger(file).ok()?;
    if stored.claims.is_empty() {
        return None;
    }
    let ((rows, queues), view) = authority
        .map(|authority| (authority, ClaimHeadSource::EditorAuthority))
        .unwrap_or((disk, ClaimHeadSource::Disk));
    let mut ledger = stored;
    ledger.follow_edits_in_view(now_secs(), queues);
    let heads = row_head_texts(rows);
    if let Some(text) = ledger.followed_item_text(item)
        && let Ok(target) = agent_doc_queue::queue_claim::resolve_claim_target(text, &heads)
    {
        return Some((target, view));
    }
    None
}

/// Parents of a short leaf that names more than one live row, in queue order.
///
/// `None` when the item is an exact head or names fewer than two nest vectors.
/// The authoritative text is the editor cut when one exists, otherwise disk.
fn shared_leaf_claim_candidates(
    file: &Path,
    item: &str,
) -> Result<Option<(Vec<String>, ClaimQueueView)>> {
    let content = std::fs::read_to_string(file)
        .with_context(|| format!("read {} to resolve queue item {item:?}", file.display()))?;
    let authority = editor_authority_text(file, "queue_claim");
    let text = authority.as_deref().unwrap_or(content.as_str());
    let heads = all_queue_head_texts(text).unwrap_or_default();
    let matches = nest_leaf_matches(item, &heads);
    if matches.len() < 2 {
        return Ok(None);
    }
    let view = ClaimQueueView::from_content(text).unwrap_or_default();
    if view.is_context_only(&claim_identity(item)) {
        return Ok(None);
    }
    Ok(Some((matches, view)))
}

struct PreparedSharedLeaf {
    target: String,
    identity: agent_doc_element_queue::QueueItemIdentity,
    claim_time_row: Option<String>,
    tracked_item_aliases: Vec<String>,
    dispatch_policy: Option<agent_doc_queue::queue_claim::SubagentDispatchPolicy>,
    /// `--harness`, or the harness the stage names (`#stageagentharness`).
    worker_harness: Option<String>,
    lineage_generation_floor: u64,
}

/// Bind the first unclaimed parent of a shared leaf. A later claim of the same
/// leaf takes the next parent. Every row stays in the document.
fn claim_next_shared_leaf(
    file: &Path,
    candidates: Vec<String>,
    queues: ClaimQueueView,
    owner: &str,
    ttl_secs: u64,
    owner_session: Option<ClaimOwnerSession>,
    worker_harness: Option<&str>,
) -> Result<(ClaimOutcome, QueueClaim)> {
    // `#orderedsteps`: a shared leaf that is a held numbered step under one
    // parent is not that parent's turn yet. Bind an unheld parent; refuse when
    // every candidate waits on an earlier step.
    let view_text = claim_view_text(file)?;
    let held = agent_doc_queue::queue_continuation::ordered_step_held_lineages(&view_text)
        .into_keys()
        .map(|lineage| claim_identity(&lineage))
        .collect::<std::collections::HashSet<_>>();
    let candidates = match candidates
        .iter()
        .filter(|target| !held.contains(&claim_identity(target)))
        .cloned()
        .collect::<Vec<_>>()
    {
        unheld if !unheld.is_empty() => unheld,
        _ => {
            refuse_ordered_step_wait(&view_text, &candidates[0])?;
            candidates
        }
    };
    let mut prepared = Vec::with_capacity(candidates.len());
    for target in &candidates {
        let identity = claim_identity(target);
        let authorization =
            crate::subagent_dispatch::subagent_authorization_for_item(file, target)?;
        let candidate_harness = stage_agent_worker_harness(target, &authorization, worker_harness)?;
        let tracked_item_aliases = if identity.is_id_backed() {
            authorization
                .tracked_items
                .iter()
                .map(|item| item.text.trim().to_string())
                .filter(|text| !text.is_empty())
                .collect()
        } else {
            Vec::new()
        };
        let dispatch_policy = (authorization.model.is_some() || authorization.effort.is_some())
            .then_some(agent_doc_queue::queue_claim::SubagentDispatchPolicy {
                model: authorization.model,
                effort: authorization.effort,
                harness: None,
            });
        prepared.push(PreparedSharedLeaf {
            target: target.clone(),
            identity,
            claim_time_row: nested_claim_row_at_claim(file, target),
            tracked_item_aliases,
            dispatch_policy,
            worker_harness: candidate_harness,
            lineage_generation_floor: crate::queue_lineage::max_generation(file, target)?,
        });
    }
    let claim_keys = queues.claim_keys();
    let now = now_secs();
    let owner_session_for_claim = owner_session.clone();
    let review_text = claim_view_text(file)?;
    let same_work =
        agent_doc_queue::queue_claim::user_prompt_backlog_identity_classes(&review_text);
    let result = mutate_ledger(file, |ledger| {
        let chosen = prepared
            .iter()
            .find(|item| {
                !ledger
                    .claims
                    .iter()
                    .any(|claim| claim.identity == item.identity && claim.blocks_dispatch(now))
                    && agent_doc_queue::queue_claim::user_prompt_backlog_dispatch_holder(
                        &ledger.claims,
                        &item.identity,
                        &same_work,
                        now,
                    )
                    .is_none()
            })
            .unwrap_or(&prepared[0]);
        if let Some(blocker) = agent_doc_queue::prompt_pressure::open_review_blocking_prompt(
            &review_text,
            &chosen.target,
        ) {
            refuse_open_prompt_review(&chosen.target, &blocker)?;
        }
        refuse_operator_owned_row(file, &chosen.target)?;
        refuse_claim_on_exhausted_harness(
            file,
            ledger,
            &chosen.identity,
            owner,
            owner_session_for_claim.as_ref(),
            chosen.worker_harness.as_deref(),
        )?;
        if let Some(holder) = agent_doc_queue::queue_claim::user_prompt_backlog_dispatch_holder(
            &ledger.claims,
            &chosen.identity,
            &same_work,
            now,
        ) {
            return Ok((ClaimOutcome::HeldByOther, holder.clone()));
        }
        let outcome = ledger.claim_in_session_with_generation_floor(
            &chosen.target,
            owner,
            now,
            ttl_secs,
            owner_session_for_claim.clone(),
            chosen.lineage_generation_floor,
        );
        log_followed(file, &ledger.follow_edits_in_view(now, &queues));
        let stored = ledger
            .claims
            .iter_mut()
            .find(|claim| claim.identity == chosen.identity)
            .context("claimed item missing from the ledger after claim")?;
        if matches!(outcome, ClaimOutcome::Created | ClaimOutcome::Reassigned)
            && stored.claim_time_row.is_none()
        {
            stored.claim_time_row = chosen.claim_time_row.clone();
        }
        assign_dispatch_policy(
            stored,
            &outcome,
            chosen.dispatch_policy.clone(),
            chosen.worker_harness.as_deref(),
        );
        stored.tracked_item_aliases = chosen.tracked_item_aliases.clone();
        Ok((outcome, stored.clone()))
    })?;
    let occurrences = claim_keys
        .iter()
        .filter(|head| claim_identity(head) == result.1.identity)
        .count();
    persist_claim_result(file, result, occurrences)
}

/// The claim view: the editor cut when one is attached, otherwise disk.
fn claim_view_text(file: &Path) -> Result<String> {
    if let Some(text) = editor_authority_text(file, "queue_claim") {
        return Ok(text);
    }
    std::fs::read_to_string(file)
        .with_context(|| format!("read {} to check an open prompt review", file.display()))
}

/// `#promptpressure`: an open review item whose `**Prompt:**` line is `target`
/// is incomplete work. Claiming it would dispatch the row the review is holding.
fn refuse_open_prompt_review(
    target: &str,
    blocker: &agent_doc_queue::prompt_pressure::PromptBlocker,
) -> Result<()> {
    if let Some(evidence) = &blocker.evidence {
        bail!(
            "queue worker dispatch refused: {target:?} is held by external blocker #{}. Current evidence: {evidence}. Complete by: {}. This attempt stays blocked until that evidence changes.",
            blocker.id,
            blocker.complete_by,
        );
    }
    let complete_by = if blocker.complete_by.trim().is_empty() {
        format!("resolve review #{} and finish the prompt", blocker.id)
    } else {
        blocker.complete_by.clone()
    };
    bail!(
        "queue claim refused: {target:?} is blocked by open review #{}: {}. Complete by: {complete_by}. Do not dispatch this row until that review is resolved (#promptpressure).",
        blocker.id,
        blocker.incomplete
    )
}

fn refuse_external_blocker(file: &Path, target: &str) -> Result<()> {
    if let Some(blocker) = agent_doc_queue::prompt_pressure::open_review_blocking_prompt(
        &claim_view_text(file)?,
        target,
    ) && blocker.evidence.is_some()
    {
        refuse_open_prompt_review(target, &blocker)?;
    }
    Ok(())
}

/// `#humanfollowupowner`: a row whose own text carries `[operator-verify]`
/// and no inline operator verdict is the operator's:
/// no drain runs it and no dispatch list offers it, so a claim on it can only
/// be a worker started on work no agent can finish. Its `🚧` then outlives the
/// worker and holds `#transientcloseout` open. Refuse before the ledger write.
/// `#orderedsteps`: a numbered step after an earlier open step waits on it.
/// Steps never run in parallel, so the claim is refused before the ledger
/// write, naming the step it waits on.
/// `#untilcondition`: refuse a head still `⛔` behind a typed `until=`
/// condition (`#untilcondition`). The drain gates already defer such a row,
/// but a direct `queue claim` bypassed them and started the work before the
/// pull request merged. The controller's scheduled upstream refresh releases
/// the row once it observes the condition true; an operator disregard of the
/// label (`#blockerdisregard`) releases it now. Other blocker kinds keep their
/// existing claim behavior.
fn refuse_until_condition_gate(file: &Path, content: &str, target: &str) -> Result<()> {
    let blockers = agent_doc_queue::queue_blocked::QueueBlockers::from_content(content);
    let Some(labels) = blockers.blockers_for_row(target) else {
        return Ok(());
    };
    let until: Vec<&str> = labels
        .iter()
        .map(String::as_str)
        .filter(|label| label.starts_with("until-"))
        .collect();
    if until.is_empty() {
        return Ok(());
    }
    bail!(
        "queue claim refused: {target:?} is ⛔ blocked by {} (#untilcondition). The controller's scheduled upstream refresh releases it once the condition is observed true (a pull request or issue is re-polled every {}s); `agent-doc queue disregard {} --item <id>` releases it now if the gate is wrong.",
        until.join(", "),
        agent_doc_queue::until_condition::GATING_OBSERVE_TTL_SECS,
        file.display(),
    );
}

fn refuse_ordered_step_wait(content: &str, target: &str) -> Result<()> {
    if let Some(wait) =
        agent_doc_queue::queue_continuation::ordered_step_wait_for_item(content, target)
    {
        bail!(
            "queue claim refused: {target:?} {}. {}.",
            wait.reason(),
            wait.release_condition()
        );
    }
    Ok(())
}

/// `#stageagentharness`: the worker harness of a claim on `target`. A
/// refused stage harness (unknown, not yet supported, or not installed)
/// refuses the claim before the ledger write; a `--harness` that names another
/// harness than the stage's `agent=` is refused too. Otherwise the stage's
/// harness is the claim's worker harness, so `dispatch_policy.harness` and the
/// quota gate see it even without `--harness`. A dispatch without `agent`
/// keeps `--harness` as given.
fn stage_agent_worker_harness(
    target: &str,
    authorization: &agent_doc_queue::subagent_brief::SubagentAuthorization,
    worker_harness: Option<&str>,
) -> Result<Option<String>> {
    if let Some(refusal) = &authorization.agent_refusal {
        bail!(
            "queue claim refused: {target:?}: {refusal}. The row stays unclaimed until the stage's harness is available."
        );
    }
    let Some(agent) = authorization.agent.as_deref() else {
        return Ok(worker_harness.map(str::to_string));
    };
    if let Some(named) = worker_harness
        && agent_doc_queue::worker_quota::quota_harness_key(named)
            != agent_doc_queue::worker_quota::quota_harness_key(agent)
    {
        bail!(
            "queue claim refused: {target:?} runs on `agent={agent}`, but `--harness {named}` names another harness. Launch the worker on `{agent}` and claim with `--harness {agent}`; a stage never falls back to another harness (#stageagentharness)."
        );
    }
    Ok(Some(agent.to_string()))
}

fn refuse_operator_owned_row(file: &Path, target: &str) -> Result<()> {
    if agent_doc_queue::queue_continuation::head_awaits_operator_inline(target) {
        bail!(
            "queue claim refused: {target:?} carries `[operator-verify]` with no operator verdict, so it waits on a person, not a worker. Do not dispatch it (preflight shows it `⏳`); once the operator answers inline after the tag (`[operator-verify] [#q-…]: <answer>`), the row is agent work again (#humanfollowupowner). {}",
            agent_doc_queue::followup_owner::operator_verify_strike_guidance(
                &file.display().to_string()
            ),
        );
    }
    Ok(())
}

/// `#harnessquotaexhausted`: every subagent dispatch passes through a claim,
/// so this is the gate that keeps a new worker off a harness a sibling worker
/// just ran out of, however the dispatch was decided. `worker_harness` is the
/// harness named by `queue claim --harness` (`#claimworkerharness`); without
/// it the worker is assumed to run on the coordinator's session harness. Only
/// proven-equal harnesses refuse here (`quota_harness_key`, so `claude`
/// matches a block stored as `claude-code`); a coordinator session of unknown
/// harness, and no `--harness`, may be dispatching anything. The row's own
/// blocked attempt is refused by [`ClaimOutcome::QuotaBlocked`] instead, with
/// its own next step.
fn refuse_claim_on_exhausted_harness(
    file: &Path,
    ledger: &QueueClaimLedger,
    identity: &agent_doc_element_queue::QueueItemIdentity,
    owner: &str,
    owner_session: Option<&ClaimOwnerSession>,
    worker_harness: Option<&str>,
) -> Result<()> {
    if !owner.trim().starts_with("subagent:") {
        return Ok(());
    }
    let Some(harness) =
        worker_harness.or_else(|| owner_session.and_then(|session| session.harness.as_deref()))
    else {
        return Ok(());
    };
    let blocked = ledger
        .claims
        .iter()
        .filter(|claim| claim.identity != *identity)
        .filter(|claim| {
            claim
                .quota_block
                .as_ref()
                .is_some_and(|block| block.harness.is_some())
        });
    if let Some(claim) =
        agent_doc_queue::worker_quota::pool_refill_quota_block(blocked, Some(harness))
    {
        let shown = agent_doc_queue::worker_quota::quota_harness_key(harness);
        bail!(
            "refusing to start a new worker on {shown} ({}): {} To claim this row for a worker on a different harness, pass `--harness <{}>`.",
            agent_doc_queue::worker_quota::WORKER_QUOTA_EXHAUSTED_REASON,
            agent_doc_queue::worker_quota::quota_blocked_next_step(
                &file.display().to_string(),
                claim,
            ),
            agent_doc_queue::worker_quota::WORKER_HARNESS_NAMES.join("|"),
        );
    }
    Ok(())
}

/// Record `--harness` on a claim that was actually admitted. A refused
/// outcome must not stamp the holder or the blocked attempt, and must not
/// drop a harness an earlier admission already recorded. The policy
/// assignment itself stays unconditional: model and effort were already
/// rewritten on every outcome.
fn assign_dispatch_policy(
    claim: &mut agent_doc_queue::queue_claim::QueueClaim,
    outcome: &ClaimOutcome,
    policy: Option<agent_doc_queue::queue_claim::SubagentDispatchPolicy>,
    worker_harness: Option<&str>,
) {
    let previous_harness = claim
        .dispatch_policy
        .as_ref()
        .and_then(|policy| policy.harness.clone());
    claim.dispatch_policy = policy;
    let admitted = matches!(
        outcome,
        ClaimOutcome::Created | ClaimOutcome::Reassigned | ClaimOutcome::Refreshed
    );
    if admitted {
        if let Some(harness) = worker_harness {
            let stored = claim.dispatch_policy.get_or_insert(
                agent_doc_queue::queue_claim::SubagentDispatchPolicy {
                    model: None,
                    effort: None,
                    harness: None,
                },
            );
            stored.harness = Some(harness.to_string());
            return;
        }
        // A new attempt with no `--harness` inherits the coordinator harness.
        // An idempotent same-owner claim (`Refreshed`) keeps the harness the
        // original admission recorded.
        if !matches!(outcome, ClaimOutcome::Refreshed) {
            return;
        }
    }
    let Some(harness) = previous_harness else {
        return;
    };
    let stored =
        claim
            .dispatch_policy
            .get_or_insert(agent_doc_queue::queue_claim::SubagentDispatchPolicy {
                model: None,
                effort: None,
                harness: None,
            });
    if stored.harness.is_none() {
        stored.harness = Some(harness);
    }
}

fn persist_claim_result(
    file: &Path,
    result: (ClaimOutcome, QueueClaim),
    occurrences: usize,
) -> Result<(ClaimOutcome, QueueClaim)> {
    if result.0 == ClaimOutcome::QuotaBlocked {
        bail!(
            "queue head {:?} is not available for redispatch ({}): {}",
            result.1.item_text,
            agent_doc_queue::worker_quota::WORKER_QUOTA_EXHAUSTED_REASON,
            agent_doc_queue::worker_quota::quota_blocked_next_step(
                &file.display().to_string(),
                &result.1,
            ),
        );
    }
    if result.0 == ClaimOutcome::HeldByOther {
        bail!(
            "queue head {:?} is already held by {} generation {}; release/expire that attempt before redispatch",
            result.1.item_text,
            result.1.owner,
            result.1.generation
        );
    }
    crate::queue_lineage::record_claim(file, &result.1)
        .context("persist durable queue worktree lineage claim receipt")?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim outcome={:?} owner={} generation={} state={:?} expires_at={} item_bytes={} occurrences={occurrences} owner_session={} model={} effort={} worker_harness={}",
            result.0,
            result.1.owner,
            result.1.generation,
            result.1.state,
            result.1.expires_at_secs,
            result.1.item_text.len(),
            owner_session_log_token(result.1.owner_session.as_ref()),
            result
                .1
                .dispatch_policy
                .as_ref()
                .and_then(|policy| policy.model.as_deref())
                .unwrap_or("-"),
            result
                .1
                .dispatch_policy
                .as_ref()
                .and_then(|policy| policy.effort.as_deref())
                .unwrap_or("-"),
            result
                .1
                .dispatch_policy
                .as_ref()
                .and_then(|policy| policy.harness.as_deref())
                .unwrap_or("-"),
        ),
    );
    Ok(result)
}

/// Claim the live queue head `item` for `owner` for `ttl_secs`.
///
/// Refuses an item that is not a live head of the document's queue: a claim on
/// nothing would silently do nothing, and a typo would leave the real head
/// drainable while the caller believes it is protected.
pub fn claim(
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
) -> Result<(ClaimOutcome, QueueClaim)> {
    claim_for_worker_harness(file, item, owner, ttl_secs, None)
}

/// [`claim`] for a worker on `worker_harness` (`queue claim --harness`,
/// `#claimworkerharness`). `None` keeps the coordinator's own harness.
pub fn claim_for_worker_harness(
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    worker_harness: Option<&str>,
) -> Result<(ClaimOutcome, QueueClaim)> {
    claim_with_session_for_worker_harness(
        file,
        item,
        owner,
        ttl_secs,
        current_owner_session(),
        worker_harness,
    )
}

/// [`claim`] bound to an explicit owner session (`#claimownerliveness`);
/// [`claim`] passes [`current_owner_session`].
pub fn claim_with_session(
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    owner_session: Option<ClaimOwnerSession>,
) -> Result<(ClaimOutcome, QueueClaim)> {
    claim_with_session_for_worker_harness(file, item, owner, ttl_secs, owner_session, None)
}

/// A visible `☑️` row whose work identity is `target`.
fn visible_kept_reported_row(file: &Path, target: &str) -> Result<bool> {
    let content = claim_view_text(file)?;
    let identity = claim_identity(target);
    let Some(rows) = agent_doc_queue::queue_continuation::live_queue_head_rows(&content) else {
        return Ok(false);
    };
    Ok(rows.iter().any(|row| {
        agent_doc_document::queue_projection::lifecycle_marker(row)
            == Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Reported)
            && claim_identity(row) == identity
    }))
}

fn restored_reported_claim(
    target: &str,
    attempt: &crate::queue_lineage::QueueLineageAttempt,
    now: u64,
    ttl_secs: u64,
    owner_session: Option<ClaimOwnerSession>,
) -> QueueClaim {
    let worker = attempt.events.iter().rev().find_map(|event| {
        let id = event.worker_id.as_ref()?.trim();
        if id.is_empty() {
            None
        } else {
            Some(agent_doc_queue::queue_claim::QueueWorkerBinding {
                worker_id: id.to_string(),
                started_at_secs: event.at_secs,
            })
        }
    });
    let item_text = target.trim().to_string();
    let mut followed_from = Vec::new();
    if attempt.item_text != item_text {
        followed_from.push(attempt.item_text.clone());
    }
    for text in &attempt.item_text_history {
        if text != &item_text && !followed_from.contains(text) {
            followed_from.push(text.clone());
        }
    }
    QueueClaim {
        identity: claim_identity(&item_text),
        item_text,
        owner: attempt.owner.clone(),
        generation: attempt.generation,
        state: agent_doc_queue::queue_claim::QueueClaimState::Reported,
        lost_from: None,
        completion_recovered_after_loss: false,
        publication_state: None,
        native_spawn_pending: Some(false),
        worker,
        dispatch_policy: None,
        tracked_item_aliases: Vec::new(),
        claimed_at_secs: now,
        expires_at_secs: now.saturating_add(ttl_secs.max(1)),
        owner_session,
        anchor: None,
        followed_from,
        followed_generation: attempt.generation,
        claim_time_row: None,
        stage: None,
        reported_at_secs: Some(now),
        heartbeat_at_secs: None,
        frozen: None,
        parked: None,
        quota_block: None,
        lost_continue: None,
    }
}

/// Join a kept `☑️` row to its one receipt as `Reported` (`#keptlineage`).
///
/// `Ok(None)` is a stale `☑️` with no lineage attempt. That row is not a kept
/// completion, so the caller admits a fresh claim. A settled prose-only
/// receipt that no ledger claim and no open reported-release receipt still
/// holds is not a kept completion either (gh#433):
/// its closeout facts are complete and nothing is left to consume, so a
/// repeatable directive row such as `#upgrade` dispatches again. That
/// receipt is closed first so the new generation is the row's only open
/// receipt. Several attempts that do
/// not name one receipt are an error: claim must not start a dispatch it
/// cannot join. The caller's owner is not a new attempt. `queue release
/// --requeue` is the explicit redispatch; this path never inserts `Claimed`.
fn reattach_kept_completion(
    file: &Path,
    target: &str,
    heads: &ClaimQueueView,
    ttl_secs: u64,
    owner_session: Option<ClaimOwnerSession>,
) -> Result<Option<(ClaimOutcome, QueueClaim)>> {
    let Some(attempt) = crate::queue_lineage::kept_completion_attempt(file, target)? else {
        return Ok(None);
    };
    if attempt.generation == 0 {
        bail!(
            "queue head {target:?} is a kept completion whose lineage generation is unset; queue claim will not start a dispatch"
        );
    }
    if crate::queue_lineage::attempt_is_settled_prose_only(&attempt)
        && !settled_prose_report_still_held(file, target)?
    {
        crate::queue_lineage::close_settled_prose_only(file, &attempt)?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_kept_prose_superseded owner={} generation={} item_bytes={} (gh#433)",
                attempt.owner,
                attempt.generation,
                target.trim().len()
            ),
        );
        return Ok(None);
    }
    let now = now_secs();
    let restored = restored_reported_claim(target, &attempt, now, ttl_secs, owner_session);
    let identity = restored.identity.clone();
    let result = mutate_ledger(file, |ledger| {
        if let Some(existing) = ledger
            .claims
            .iter()
            .find(|claim| claim.identity == identity)
        {
            if existing.blocks_dispatch(now)
                && existing.state != agent_doc_queue::queue_claim::QueueClaimState::Reported
            {
                return Ok((ClaimOutcome::HeldByOther, existing.clone()));
            }
            if existing.state == agent_doc_queue::queue_claim::QueueClaimState::Reported
                && existing.generation == restored.generation
                && existing.owner == restored.owner
            {
                return Ok((ClaimOutcome::Kept, existing.clone()));
            }
        }
        if let Some(index) = ledger
            .claims
            .iter()
            .position(|claim| claim.identity == identity)
        {
            ledger.claims[index] = restored.clone();
        } else {
            ledger.claims.push(restored.clone());
        }
        log_followed(file, &ledger.follow_edits_in_view(now, heads));
        let stored = ledger
            .claims
            .iter()
            .find(|claim| claim.identity == identity)
            .cloned()
            .context("kept completion claim missing after restore")?;
        Ok((ClaimOutcome::Kept, stored))
    })?;
    let occurrences = heads
        .claim_keys()
        .iter()
        .filter(|head| claim_identity(head) == identity)
        .count();
    persist_claim_result(file, result, occurrences).map(Some)
}

/// Whether a reported completion for `target` is still unconsumed outside its
/// lineage: a ledger claim for the row, or an open reported-release receipt
/// governing it (gh#433).
fn settled_prose_report_still_held(file: &Path, target: &str) -> Result<bool> {
    let identity = claim_identity(target);
    if load_ledger(file)?
        .claims
        .iter()
        .any(|claim| claim.identity == identity)
    {
        return Ok(true);
    }
    let content = claim_view_text(file)?;
    // Checked read: an unreadable receipt ledger refuses the claim instead of
    // reading as "no receipt" and cancelling a report still owed writeback.
    Ok(crate::claim_release_receipt::governing_receipt_checked(file, &content, target)?.is_some())
}

/// [`claim_with_session`] that names the worker harness (`#claimworkerharness`).
pub fn claim_with_session_for_worker_harness(
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    owner_session: Option<ClaimOwnerSession>,
    worker_harness: Option<&str>,
) -> Result<(ClaimOutcome, QueueClaim)> {
    let worker_harness = match worker_harness {
        Some(raw) => Some(
            agent_doc_queue::worker_quota::parse_worker_harness(raw).map_err(anyhow::Error::msg)?,
        ),
        None => None,
    };
    if item.trim().is_empty() {
        bail!("queue claim needs a non-empty --item (`#id` or the queue line's text)");
    }
    if owner.trim().is_empty() {
        bail!("queue claim needs a non-empty --owner (e.g. `subagent:<label>`)");
    }
    let _dispatch_step = agent_doc_controller_io::dispatch_step::enter_dispatch_step(
        file,
        agent_doc_controller_io::dispatch_step::DispatchStep::Claim,
    );
    // A short leaf under several parents is not a miss (`#nestlistlineage`).
    // Bind the first of those rows that no live claim holds. The others stay
    // live and are claimed by their own nest vector.
    if let Some((candidates, queues)) = shared_leaf_claim_candidates(file, item)? {
        return claim_next_shared_leaf(
            file,
            candidates,
            queues,
            owner,
            ttl_secs,
            owner_session,
            worker_harness.as_deref(),
        );
    }
    // A miss is a typed usage error (`QueueClaimMiss`) naming the live heads,
    // never a bare string: the CLI reports it as-is instead of wrapping it in
    // the generic turn-failure notice.
    let (target, heads) = resolve_live_claim_target(file, item, "queue_claim")?;
    // `#promptpressure`: refuse before the ledger write. An open review item
    // naming this head is the operator-facing blocker, so the row stays
    // unclaimed until that review is resolved.
    let review_text = claim_view_text(file)?;
    if let Some(blocker) =
        agent_doc_queue::prompt_pressure::open_review_blocking_prompt(&review_text, &target)
    {
        refuse_open_prompt_review(&target, &blocker)?;
    }
    refuse_operator_owned_row(file, &target)?;
    refuse_ordered_step_wait(&review_text, &target)?;
    refuse_until_condition_gate(file, &review_text, &target)?;
    if visible_kept_reported_row(file, &target)?
        && let Some(restored) =
            reattach_kept_completion(file, &target, &heads, ttl_secs, owner_session.clone())?
    {
        return Ok(restored);
    }
    let same_work =
        agent_doc_queue::queue_claim::user_prompt_backlog_identity_classes(&review_text);
    // The nest vector stored as `item_text` has no sub-prompt block. Keep the
    // expanded row, children included, so later siblings still split
    // (`#nestedclaimsteer`, `#nestlistlineage`).
    let claim_time_row = nested_claim_row_at_claim(file, &target);
    let identity = claim_identity(&target);
    let authorization = crate::subagent_dispatch::subagent_authorization_for_item(file, &target)?;
    // `#stageagentharness`: a stage that names its harness runs only there.
    let worker_harness =
        stage_agent_worker_harness(&target, &authorization, worker_harness.as_deref())?;
    let tracked_item_aliases: Vec<String> = if identity.is_id_backed() {
        authorization
            .tracked_items
            .iter()
            .map(|item| item.text.trim().to_string())
            .filter(|text| !text.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    let dispatch_policy = (authorization.model.is_some() || authorization.effort.is_some())
        .then_some(agent_doc_queue::queue_claim::SubagentDispatchPolicy {
            model: authorization.model,
            effort: authorization.effort,
            harness: None,
        });
    // `#queueeffectidentity`: preflight annotates intentional repeated effects,
    // so an exact identity normally names one occurrence. Keep the count in the
    // log as a rolling-upgrade diagnostic: a legacy unannotated claim still
    // anchors every identical copy until preflight projects effect identities.
    let occurrences = heads
        .claim_keys()
        .iter()
        .filter(|head| claim_identity(head) == identity)
        .count();
    // Live claims are pruned when their rows close, but lineage is retained.
    // Its generation floor prevents a later identical row from inheriting a
    // stale completion/integration receipt.
    let lineage_generation_floor = crate::queue_lineage::max_generation(file, &target)?;
    let now = now_secs();
    let result = mutate_ledger(file, |ledger| {
        refuse_claim_on_exhausted_harness(
            file,
            ledger,
            &identity,
            owner,
            owner_session.as_ref(),
            worker_harness.as_deref(),
        )?;
        if let Some(holder) = agent_doc_queue::queue_claim::user_prompt_backlog_dispatch_holder(
            &ledger.claims,
            &identity,
            &same_work,
            now,
        ) {
            return Ok((ClaimOutcome::HeldByOther, holder.clone()));
        }
        let outcome = ledger.claim_in_session_with_generation_floor(
            &target,
            owner,
            now,
            ttl_secs,
            owner_session,
            lineage_generation_floor,
        );
        // Anchor the claim to its line(s) in the view it resolved in.
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        let stored = ledger
            .claims
            .iter_mut()
            .find(|claim| claim.identity == identity)
            .context("claimed item missing from the ledger after claim")?;
        if matches!(outcome, ClaimOutcome::Created | ClaimOutcome::Reassigned)
            && stored.claim_time_row.is_none()
            && let Some(row) = claim_time_row
        {
            stored.claim_time_row = Some(row);
        }
        assign_dispatch_policy(
            stored,
            &outcome,
            dispatch_policy.clone(),
            worker_harness.as_deref(),
        );
        stored.tracked_item_aliases = tracked_item_aliases.clone();
        Ok((outcome, stored.clone()))
    })?;
    persist_claim_result(file, result, occurrences)
}

/// Positively acknowledge that the harness successfully dispatched one
/// concrete worker for one exact claim generation (`#queueclaimworker`).
/// This is the only transition from `Claimed`/🟡 to `Running`/🚧.
pub fn start_attempt(
    file: &Path,
    item: &str,
    owner: &str,
    worker_id: &str,
    ttl_secs: u64,
    generation: u64,
) -> Result<QueueClaim> {
    start_attempt_with_owner_session(
        file,
        item,
        owner,
        worker_id,
        ttl_secs,
        generation,
        current_owner_session(),
    )
}

/// Reserve the one outward spawn for an exact live claim. The existing
/// claim transaction also sinks this checkpoint into the restart journal.
pub fn reserve_native_spawn(file: &Path, claim: &QueueClaim) -> Result<bool> {
    if claim.native_spawn_result_required() {
        return Ok(false);
    }
    let _dispatch_step = agent_doc_controller_io::dispatch_step::enter_dispatch_step(
        file,
        agent_doc_controller_io::dispatch_step::DispatchStep::Brief,
    );
    let (target, view) = resolve_live_claim_target(file, &claim.item_text, "queue_spawn_reserve")?;
    // `#spawnreservetext`: the live head may differ in raw text from the claim
    // the caller read and still be its attempt. The ledger row decides that
    // inside the transaction, so text alone never refuses here.
    reserve_native_spawn_in_view(file, claim, &target, &view)
}

/// Whether ledger row `stored` is the attempt `claim` names, now on the live
/// head `target` (`#spawnreservetext`).
///
/// The ledger must hold this exact owner and generation on `target`, and the
/// row must be `claim`'s: the same row across a case, whitespace, or generated
/// `[#q-…]` change ([`same_claim_row`]), or the line the ledger itself followed
/// `claim` onto. `target` alone is not proof, because selector resolution can
/// name a different row once the claimed one is gone. A claim that names one
/// generated id never reserves a row carrying another: that is a new occurrence
/// of the same words.
fn is_reservable_attempt(stored: &QueueClaim, claim: &QueueClaim, target: &str) -> bool {
    let other_occurrence = matches!(
        (
            claim_row_key(&claim.item_text).generated_id,
            claim_row_key(target).generated_id,
        ),
        (Some(claimed), Some(live)) if claimed != live
    );
    stored.owner == claim.owner
        && stored.generation == claim.generation
        && !other_occurrence
        && claim_identity(&stored.item_text) == claim_identity(target)
        && (same_claim_row(&stored.item_text, &claim.item_text)
            || stored.followed_from.contains(&claim.item_text))
}

fn reserve_native_spawn_in_view(
    file: &Path,
    claim: &QueueClaim,
    target: &str,
    view: &ClaimQueueView,
) -> Result<bool> {
    crate::address_effect::require_worker_observation(file, claim)?;
    // Claim resolution and reservation must agree during an editor save. A disk
    // view that lacks a newly assigned row ID can otherwise rekey the claim back
    // to its original text inside this transaction. A disk-based mutation may
    // already have done that before the caller read the claim; following the
    // editor view here moves the stored row onto the live head again.
    mutate_ledger_in_view(file, Some(view), |ledger| {
        let stored = ledger
            .claims
            .iter_mut()
            .find(|stored| is_reservable_attempt(stored, claim, target))
            .context("native spawn claim changed before reservation")?;
        anyhow::ensure!(
            stored.state == QueueClaimState::Claimed
                && stored.worker.is_none()
                && !stored.unbound_reservation_expired(now_secs()),
            "native spawn requires an unexpired, unbound claim"
        );
        if stored.native_spawn_result_required() {
            return Ok(false);
        }
        stored.native_spawn_pending = Some(true);
        Ok(true)
    })
}

/// Settle an unbound native handoff only when the harness confirms the
/// launch did not happen. Transport failure or timeout alone cannot settle it.
pub fn confirm_native_spawn_failed(
    file: &Path,
    item: &str,
    generation: u64,
    reason: &str,
) -> Result<QueueClaim> {
    let (target, heads) = resolve_live_claim_target(file, item, "queue_spawn_failed")?;
    let now = now_secs();
    mutate_ledger(file, |ledger| {
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        ledger.confirm_native_spawn_failed(&target, generation, now, reason)
    })
}

/// Apply takeover evidence to exact unbound generations in the same ledger
/// transaction the dispatcher uses to reserve the spawn.
pub(crate) fn apply_dispatch_takeover(
    file: &Path,
    content: &str,
    evidence: &[(QueueClaim, crate::dispatch_takeover::NoLaunch)],
) -> Result<()> {
    use crate::dispatch_takeover::{NoLaunch, dispatch_is_unbound};

    if evidence.is_empty() {
        return Ok(());
    }
    let Some(view) = ClaimQueueView::from_content(content) else {
        return Ok(());
    };
    let now = now_secs();
    let requeued = mutate_ledger_in_view(file, Some(&view), |ledger| {
        let mut requeued = Vec::new();
        for (prior, proof) in evidence {
            let current = ledger.claims.iter().find(|current| {
                current.identity == prior.identity
                    && current.owner == prior.owner
                    && current.generation == prior.generation
                    && current.claimed_at_secs == prior.claimed_at_secs
                    && current.owner_session == prior.owner_session
                    && current.native_spawn_pending == prior.native_spawn_pending
                    && current.dispatch_policy == prior.dispatch_policy
                    && dispatch_is_unbound(current)
            });
            let Some(current) = current else {
                continue;
            };
            let item = current.item_text.clone();
            match proof {
                NoLaunch::ReservationNotIssued => {
                    ledger.release_fenced(&item, Some(prior.generation))?;
                }
                NoLaunch::ClosedClaudeTranscript => {
                    ledger.confirm_native_spawn_failed(
                        &item,
                        prior.generation,
                        now,
                        proof.evidence(),
                    )?;
                }
            }
            requeued.push((prior.generation, prior.owner.as_str(), proof));
        }
        Ok(requeued)
    })?;
    for (generation, owner, proof) in requeued {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_dispatch_takeover generation={generation} owner={owner} action=requeue evidence={proof:?}"
            ),
        );
    }
    Ok(())
}

/// [`start_attempt`] with an explicit caller session.
///
/// This is a deterministic in-process test seam for cross-harness handoffs;
/// production command paths always use [`start_attempt`] and the process
/// environment. Process environment is shared by parallel Rust tests, so a
/// test must not mutate the harness session variables around a ledger write.
#[doc(hidden)]
pub fn start_attempt_with_owner_session(
    file: &Path,
    item: &str,
    owner: &str,
    worker_id: &str,
    ttl_secs: u64,
    generation: u64,
    owner_session: Option<ClaimOwnerSession>,
) -> Result<QueueClaim> {
    if item.trim().is_empty() {
        bail!("queue start needs a non-empty --item (`#id` or the queue line's text)");
    }
    if owner.trim().is_empty() {
        bail!("queue start needs a non-empty --owner (the claim's holder)");
    }
    if worker_id.trim().is_empty() {
        bail!("queue start needs a non-empty --worker-id from the successful harness dispatch");
    }
    let _dispatch_step = agent_doc_controller_io::dispatch_step::enter_dispatch_step(
        file,
        agent_doc_controller_io::dispatch_step::DispatchStep::Start,
    );
    let (target, heads) = resolve_live_claim_target(file, item, "queue_claim_start")?;
    refuse_external_blocker(file, &target)?;
    let now = now_secs();
    let outcome = mutate_ledger(file, |ledger| {
        // Resolution follows edits on a read-only ledger copy. Persist that
        // same authoritative rekey in the transaction before addressing the
        // attempt by its current text; otherwise `claims` can show the edited
        // item while `start` still reports the attempt missing.
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        let mut claim = ledger
            .start(&target, owner, worker_id, now, ttl_secs, Some(generation))
            .map_err(anyhow::Error::from)?;
        if owner_session.is_some()
            && let Some(stored) = ledger
                .claims
                .iter_mut()
                .find(|stored| stored.identity == claim.identity)
        {
            stored.owner_session = owner_session.clone();
            claim.owner_session = owner_session.clone();
        }
        Ok(claim)
    });
    if let Ok(claim) = &outcome {
        crate::queue_lineage::record_started(file, claim)
            .context("persist durable queue worktree lineage start receipt")?;
    }
    match &outcome {
        Ok(claim) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_start outcome=running owner={} worker_id={} generation={} expires_at={} item_bytes={}",
                claim.owner,
                worker_id.trim(),
                claim.generation,
                claim.expires_at_secs,
                item.trim().len(),
            ),
        ),
        Err(error) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_start outcome=refused owner={} worker_id={} generation={} item_bytes={} error={error:#}",
                owner.trim(),
                worker_id.trim(),
                generation,
                item.trim().len(),
            ),
        ),
    }
    outcome
}

/// Record the statement stage `claim`'s worker reports running
/// (`queue claim --refresh --stage N`, `#pipeprompt`). Fenced to the exact
/// identity, owner and generation the refresh returned; claim projection
/// then paints the stage glyphs.
pub fn record_stage(file: &Path, claim: &QueueClaim, stage: u32) -> Result<QueueClaim> {
    if stage == 0 {
        bail!("queue claim --stage is 1-based: stage 1 is the statement's top row");
    }
    mutate_ledger(file, |ledger| {
        let Some(held) = ledger.claims.iter_mut().find(|held| {
            held.identity == claim.identity
                && held.owner == claim.owner
                && held.generation == claim.generation
        }) else {
            bail!(
                "queue claim --stage: {} generation {} no longer holds {:?}",
                claim.owner,
                claim.generation,
                claim.item_text
            );
        };
        held.stage = Some(stage);
        Ok(held.clone())
    })
}

/// Extend `owner`'s live claim on `item` to `now + ttl_secs`
/// (`queue claim --refresh`). Refuses, with a typed
/// [`QueueClaimRefreshRefused`], when the item is unclaimed, has not been
/// started, already expired, or another owner holds it; it never creates or
/// promotes a claim.
pub fn refresh(file: &Path, item: &str, owner: &str, ttl_secs: u64) -> Result<QueueClaim> {
    refresh_at(file, item, owner, ttl_secs, now_secs())
}

pub fn refresh_attempt(
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    generation: Option<u64>,
) -> Result<QueueClaim> {
    refresh_attempt_at(file, item, owner, ttl_secs, now_secs(), generation, true)
}

fn refresh_at(file: &Path, item: &str, owner: &str, ttl_secs: u64, now: u64) -> Result<QueueClaim> {
    // Compatibility helper for internal callers/tests. Command boundaries use
    // `refresh_attempt` and enforce a generation fence.
    let generation = load_ledger(file)?
        .claims
        .into_iter()
        .find(|claim| claim.identity == claim_identity(item))
        .map(|claim| claim.generation);
    refresh_attempt_at(file, item, owner, ttl_secs, now, generation, false)
}

fn refresh_attempt_at(
    file: &Path,
    item: &str,
    owner: &str,
    ttl_secs: u64,
    now: u64,
    generation: Option<u64>,
    revive_expired_bound: bool,
) -> Result<QueueClaim> {
    if item.trim().is_empty() {
        bail!("queue claim --refresh needs a non-empty --item (`#id` or the queue line's text)");
    }
    if owner.trim().is_empty() {
        bail!("queue claim --refresh needs a non-empty --owner (the claim's holder)");
    }
    // Same resolution as `claim`, so `--item #id` refreshes a
    // `#subagents do [#id]` head and a closed head is a typed miss.
    let (target, heads) = resolve_live_claim_target(file, item, "queue_claim_refresh")?;
    refuse_external_blocker(file, &target)?;
    // `#claimownerliveness`: a refresh also adopts the claim into the
    // caller's session, so a post-`/clear` coordinator that still hears from
    // the subagent makes the claim live again.
    let owner_session = current_owner_session();
    let outcome = mutate_ledger(file, |ledger| {
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        Ok(if revive_expired_bound {
            ledger.refresh_or_revive_attempt_in_session(
                &target,
                owner,
                now,
                ttl_secs,
                owner_session,
                generation,
            )
        } else {
            ledger.refresh_attempt_in_session(
                &target,
                owner,
                now,
                ttl_secs,
                owner_session,
                generation,
            )
        })
    })?;
    match &outcome {
        Ok(claim) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_refresh outcome=refreshed owner={} generation={} state={:?} expires_at={} item_bytes={} owner_session={}",
                claim.owner,
                claim.generation,
                claim.state,
                claim.expires_at_secs,
                item.trim().len(),
                owner_session_log_token(claim.owner_session.as_ref()),
            ),
        ),
        Err(refused) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_refresh outcome=refused reason={} owner={} item_bytes={}",
                refused.reason.kind(),
                refused.owner,
                item.trim().len()
            ),
        ),
    }
    outcome.map_err(|refused: QueueClaimRefreshRefused| refused.into())
}

/// Record the low-level ledger mutation that this exact worker stopped.
///
/// The binding is retained only as transient recovery evidence. The public
/// `queue freeze` command immediately runs failed-continue recovery and emits
/// the fresh claim / brief / start refill; coordinators must not rebind or
/// refresh this stopped generation (`#subagentworkpool`).
pub fn freeze_attempt(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    reason: &str,
) -> Result<QueueClaim> {
    let (target, heads) = resolve_live_claim_target(file, item, "queue_claim_freeze")?;
    let now = now_secs();
    let claim = mutate_ledger(file, |ledger| {
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        ledger
            .freeze_attempt(&target, generation, now, reason)
            .map_err(anyhow::Error::from)
    })?;
    log_frozen(file, &claim);
    Ok(claim)
}

/// Freeze an attempt already resolved from the durable worker binding.
///
/// Harness end hooks can arrive after the queue line left the live document,
/// so they must not re-resolve the item through the current queue projection.
pub(crate) fn freeze_bound_attempt(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    reason: &str,
) -> Result<QueueClaim> {
    let now = now_secs();
    let claim = mutate_ledger(file, |ledger| {
        ledger
            .freeze_attempt(item, generation, now, reason)
            .map_err(anyhow::Error::from)
    })?;
    log_frozen(file, &claim);
    Ok(claim)
}

/// Record harness proof of life on an attempt already resolved from the
/// durable worker binding (`#waitingfreezelive`): the worker stopped its turn
/// while its own background work is still running. Clears a freeze an earlier
/// stop recorded on this generation. Like [`freeze_bound_attempt`], it does
/// not re-resolve the item through the live queue projection.
/// `child_agent_ids` are the in-flight ids that are nested agents the worker
/// started: a stop on one is not a park (`#childagentlive`).
pub(crate) fn record_bound_worker_proof_of_life(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    worker_id: &str,
    task_ids: &[String],
    child_agent_ids: &[String],
) -> Result<(QueueClaim, bool)> {
    let now = now_secs();
    let (claim, cleared_freeze) = mutate_ledger(file, |ledger| {
        let cleared_freeze = ledger.claims.iter().any(|claim| {
            claim
                .worker
                .as_ref()
                .is_some_and(|worker| worker.worker_id == worker_id.trim())
                && generation.is_none_or(|generation| generation == claim.generation)
                && (claim.frozen.is_some()
                    || claim
                        .lost_continue
                        .as_ref()
                        .is_some_and(|record| record.failed))
        });
        let claim = ledger
            .record_worker_proof_of_life(
                item,
                generation,
                worker_id,
                agent_doc_queue::queue_claim::WorkerBackgroundWait {
                    task_ids,
                    child_agent_ids,
                },
                now,
                agent_doc_queue::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS,
            )
            .map_err(anyhow::Error::from)?;
        Ok((claim, cleared_freeze))
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_state state=running_waiting_on_own_background_work owner={} worker={} generation={} cleared_freeze={} parked={} background_tasks={} child_agents={} item_bytes={} (#waitingfreezelive, #parkedworkerstop, #childagentlive)",
            claim.owner,
            worker_id,
            claim.generation,
            cleared_freeze,
            claim.parked.is_some(),
            task_ids.len(),
            child_agent_ids.len(),
            claim.item_text.len()
        ),
    );
    Ok((claim, cleared_freeze))
}

fn log_frozen(file: &Path, claim: &QueueClaim) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_state state=frozen owner={} generation={} item_bytes={} (#subagentworkpool)",
            claim.owner,
            claim.generation,
            claim.item_text.len()
        ),
    );
}

/// Mark one exact worker attempt as reported/awaiting integration.
pub fn report_attempt(file: &Path, item: &str, generation: Option<u64>) -> Result<QueueClaim> {
    report_attempt_with_publication_state(file, item, generation, None)
}

pub fn report_attempt_with_publication_state(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    publication_state: Option<agent_doc_element_queue::QueueReportState>,
) -> Result<QueueClaim> {
    let (target, heads) = resolve_live_claim_target(file, item, "queue_claim_report")?;
    let now = now_secs();
    let claim = mutate_ledger(file, |ledger| {
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        let reported = ledger
            .report_with_publication_state(&target, generation, publication_state)
            .map_err(anyhow::Error::from)?;
        Ok(ledger
            .stamp_reported_at(&reported.identity, reported.generation, now)
            .unwrap_or(reported))
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_state state=reported owner={} generation={} item_bytes={}",
            claim.owner,
            claim.generation,
            claim.item_text.len()
        ),
    );
    Ok(claim)
}

/// Reopen one exact `Lost` attempt for its report (`#inlinegatefalsereject`,
/// `#lostrowreportreopen`), so a hand-back from that same generation and
/// worker can be reported. `gate_requeued` says a goal-loop gate requeued the
/// attempt; otherwise the harness end-freeze must have recorded `response`.
/// See
/// [`agent_doc_queue::queue_claim::QueueClaimLedger::reopen_lost_attempt_for_report`].
pub fn reopen_lost_attempt_for_report(
    file: &Path,
    item: &str,
    generation: u64,
    worker_id: &str,
    gate_requeued: bool,
    response: &str,
) -> Result<Option<QueueClaim>> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_reopen_lost_report").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    let ttl = agent_doc_queue::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS;
    let reopened = mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        Ok(ledger
            .reopen_lost_attempt_for_report(
                &target,
                generation,
                worker_id,
                gate_requeued,
                response,
                now,
                ttl,
            )
            .or_else(|| {
                ledger.reopen_lost_attempt_for_report(
                    item,
                    generation,
                    worker_id,
                    gate_requeued,
                    response,
                    now,
                    ttl,
                )
            }))
    })?;
    if let Some(claim) = reopened.as_ref() {
        let (reason, tag) = if gate_requeued {
            ("gate_requeue", "#inlinegatefalsereject")
        } else {
            ("recorded_end_handback", "#lostrowreportreopen")
        };
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_state state=running owner={} worker={} generation={} item_bytes={} reopened={reason} ({tag})",
                claim.owner,
                worker_id,
                claim.generation,
                claim.item_text.len(),
            ),
        );
    }
    Ok(reopened)
}

/// Generation-and-worker fenced report transition used after the response
/// receipt has already been captured durably.
pub fn report_exact_worker_attempt_with_publication_state(
    file: &Path,
    item: &str,
    generation: u64,
    worker_id: &str,
    publication_state: Option<agent_doc_element_queue::QueueReportState>,
) -> Result<QueueClaim> {
    let (target, heads, structural_context) =
        resolve_claim_target(file, item, "queue_claim_report", true)?;
    let now = now_secs();
    let claim = mutate_ledger(file, |ledger| {
        log_followed(file, &ledger.follow_edits_in_view(now, &heads));
        // A structural parent has no claimable head. Only the already
        // recorded exact attempt can report there, with the same worker and
        // generation checks as an executable head below.
        if structural_context {
            let identity = claim_identity(&target);
            anyhow::ensure!(
                ledger.claims.iter().any(|claim| claim.identity == identity),
                "no exact worker attempt for the structural parent {target:?}",
            );
        }
        let reported = ledger
            .report_exact_worker_with_publication_state(
                &target,
                generation,
                worker_id,
                publication_state,
            )
            .map_err(anyhow::Error::from)?;
        Ok(ledger
            .stamp_reported_at(&reported.identity, reported.generation, now)
            .unwrap_or(reported))
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_state state=reported owner={} worker={} generation={} item_bytes={} fence=generation_worker",
            claim.owner,
            worker_id,
            claim.generation,
            claim.item_text.len(),
        ),
    );
    Ok(claim)
}

/// First phase of a reported release. Persist `Reported` on the attempt before
/// its claim can be removed, so a crash between the claim and receipt writes
/// cannot expose the live row as bare. `None` preserves release's historical
/// no-op behavior when no claim exists; every other transition refusal remains
/// generation-fenced.
pub fn prepare_reported_release(file: &Path, item: &str) -> Result<Option<QueueClaim>> {
    prepare_reported_release_inner(file, item, None, false)
}

/// Generation-fenced [`prepare_reported_release`].
pub fn prepare_reported_release_attempt(
    file: &Path,
    item: &str,
    generation: Option<u64>,
) -> Result<Option<QueueClaim>> {
    prepare_reported_release_inner(file, item, generation, true)
}

fn prepare_reported_release_inner(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    enforce_generation: bool,
) -> Result<Option<QueueClaim>> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_reported_release").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        let report = |ledger: &mut QueueClaimLedger, candidate: &str| {
            let expected = if enforce_generation {
                generation
            } else {
                ledger
                    .claims
                    .iter()
                    .find(|claim| claim.identity == claim_identity(candidate))
                    .map(|claim| claim.generation)
            };
            ledger.report(candidate, expected)
        };
        match report(ledger, &target) {
            Ok(claim) => Ok(Some(claim)),
            Err(agent_doc_queue::queue_claim::QueueClaimTransitionRefused::Missing)
                if target != item =>
            {
                match report(ledger, item) {
                    Ok(claim) => Ok(Some(claim)),
                    Err(agent_doc_queue::queue_claim::QueueClaimTransitionRefused::Missing) => {
                        Ok(None)
                    }
                    Err(refused) => Err(refused.into()),
                }
            }
            Err(agent_doc_queue::queue_claim::QueueClaimTransitionRefused::Missing) => Ok(None),
            Err(refused) => Err(refused.into()),
        }
    })
}

/// Stable binary attestation key for one exact worker attempt. Generation and
/// the concrete `queue start` worker binding are part of every new key, so a
/// completion from an older or foreign worker cannot attest to a replacement
/// attempt even when queue text and owner label match.
pub fn completion_feedback_key(claim: &QueueClaim) -> Result<String> {
    let identity = serde_json::to_string(&claim.identity).context("serialize claim identity")?;
    let material = if claim.generation == 0 {
        format!("{identity}\n{}\n{}", claim.owner, claim.claimed_at_secs)
    } else {
        let worker_id = claim
            .worker
            .as_ref()
            .map(|worker| worker.worker_id.as_str())
            .context("generated claim completion requires a bound worker")?;
        return agent_doc_queue::queue_claim::completion_attestation_key(
            &claim.identity,
            &claim.owner,
            claim.generation,
            claim.claimed_at_secs,
            worker_id,
        )
        .context("serialize generated claim completion identity");
    };
    Ok(agent_doc_hash::content_hash(&material))
}

/// Every `(identity, completion key)` the cell and response receipt of
/// `claim`'s attempt can carry, the current one first (`#childanswertree`).
///
/// `report-complete` keys the cell and the receipt by the claim's identity at
/// report time, then admits an id-less origin its `[#q-…]` in the same write
/// (`#followupshorttitle`); preflight admits that id too. The claim follows
/// its row onto the new text (`#claimidsurvives`), so its identity, and the
/// key [`completion_feedback_key`] derives from it, change although the
/// attempt did not. Each earlier text in `followed_from` that differs from
/// the next only by that generated id is the same row, so its key still
/// names this attempt. An operator edit of the work ends the chain: its
/// cell names other work.
pub fn completion_feedback_key_candidates(
    claim: &QueueClaim,
) -> Vec<(agent_doc_element_queue::QueueItemIdentity, String)> {
    let mut candidates = Vec::new();
    let mut current = claim.clone();
    loop {
        if let Ok(key) = completion_feedback_key(&current)
            && !candidates.iter().any(|(_, have)| have == &key)
        {
            candidates.push((current.identity.clone(), key));
        }
        let Some(previous) = claim
            .followed_from
            .iter()
            .rev()
            .find(|previous| previous.as_str() != current.item_text)
            .filter(|previous| {
                !candidates
                    .iter()
                    .any(|(identity, _)| *identity == claim_identity(previous))
            })
            .filter(|previous| {
                agent_doc_queue::queue_claim::claim_row_key(previous).same_row(
                    &agent_doc_queue::queue_claim::claim_row_key(&current.item_text),
                )
            })
        else {
            return candidates;
        };
        current.item_text = previous.clone();
        current.identity = claim_identity(previous);
    }
}

/// Recover a reported state from a durable binary completion cell for the
/// exact current attempt. This is deliberately bounded: feedback whose keyed
/// attempt no longer exists in the ledger is left quarantined and cannot
/// manufacture ownership for a newly claimed generation.
pub fn reconcile_completion_evidence(file: &Path, content: &str) -> Result<usize> {
    let recovered = mutate_ledger(file, |ledger| {
        let mut recovered = 0;
        for claim in &mut ledger.claims {
            let was_lost = claim.state == agent_doc_queue::queue_claim::QueueClaimState::Lost
                || agent_doc_queue::lost_running_recovery::authorized_running_requeue(claim);
            if !matches!(
                claim.state,
                agent_doc_queue::queue_claim::QueueClaimState::Running
                    | agent_doc_queue::queue_claim::QueueClaimState::Lost
            ) || claim.worker.is_none()
            {
                continue;
            }
            completion_feedback_key(claim)?;
            // Generation-zero claims compute the historical key above. New
            // claims never accept that unfenced form. `#childanswertree`: the
            // cell may carry the key of the row's text before its `[#q-…]`.
            if completion_feedback_key_candidates(claim)
                .iter()
                .any(|(_, key)| {
                    content.contains(&agent_doc_document::subagent_completion::marker(key))
                })
            {
                claim.state = agent_doc_queue::queue_claim::QueueClaimState::Reported;
                claim.completion_recovered_after_loss = was_lost;
                recovered += 1;
            }
        }
        Ok(recovered)
    })?;
    if recovered > 0 {
        agent_doc_ops_log_io::log_op(
            file,
            &format!("queue_claim_recovered_reported count={recovered}"),
        );
    }
    Ok(recovered)
}

/// Log-safe summary of a claim's owner session: harness, pane and pid, never
/// the session id itself.
fn owner_session_log_token(session: Option<&ClaimOwnerSession>) -> String {
    match session {
        None => "none".to_string(),
        Some(session) => format!(
            "{}@{}:{}",
            session.harness.as_deref().unwrap_or("-"),
            session.pane.as_deref().unwrap_or("-"),
            session
                .pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "-".to_string())
        ),
    }
}

/// Release the claim on `item`. Returns the released claim, if there was one.
pub fn release(file: &Path, item: &str) -> Result<Option<QueueClaim>> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_release").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    let released = mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        Ok(ledger.release(&target).or_else(|| ledger.release(item)))
    })?;
    Ok(released)
}

pub fn release_attempt(
    file: &Path,
    item: &str,
    generation: Option<u64>,
) -> Result<Option<QueueClaim>> {
    // Release by the same resolution `claim` used, so `--item #id` releases a
    // `#subagents do [#id]` head; fall back to the literal item (a closed head
    // can still hold a stale claim worth releasing).
    let (target, heads) = match resolve_live_claim_target(file, item, "queue_claim_release") {
        Ok((target, heads)) => (target, Some(heads)),
        Err(err) => {
            if err.downcast_ref::<QueueClaimMiss>().is_none() {
                eprintln!(
                    "[queue-claim] WARNING: could not resolve {item:?} in {}; releasing it literally: {err:#}",
                    file.display()
                );
            }
            (item.to_string(), None)
        }
    };
    let now = now_secs();
    let released = mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        match ledger.release_fenced(&target, generation)? {
            Some(claim) => Ok(Some(claim)),
            None => ledger
                .release_fenced(item, generation)
                .map_err(anyhow::Error::from),
        }
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_release released={} item_bytes={}",
            released.is_some(),
            item.trim().len()
        ),
    );
    Ok(released)
}

/// End dispatch ownership. A claim that never bound a worker is removed
/// cleanly: its lineage `Created` receipt still fences the generation, but
/// there is no uncertain execution to retain. A `Running` attempt that had
/// started stays `Running` and abandoned, so the row stays `🚧` and one
/// replacement can be claimed. Any other started attempt is retained as
/// `Lost`.
pub fn abandon(file: &Path, item: &str) -> Result<Option<QueueClaim>> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_abandon").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        let released = ledger.release(&target).or_else(|| ledger.release(item));
        Ok(released.map(|mut claim| {
            if retain_requeued_attempt(&mut claim, now) {
                ledger.claims.push(claim.clone());
            }
            claim
        }))
    })
}

/// `release --requeue` is explicit evidence the worker no longer owns the
/// attempt, so a bound attempt frees its pool slot (`#subagentworkpool`).
///
/// `#lostrowreportreopen`: a requeue of an attempt the harness already froze
/// when its worker ended is still an abandon. It keeps that freeze's time and
/// recorded hand-back as evidence and marks it abandoned, so the attempt no
/// longer reads as a hand-back the coordinator has yet to report.
fn record_abandoned_worker(claim: &mut QueueClaim, now: u64) {
    if claim.worker.is_none() {
        return;
    }
    match claim.frozen.as_mut() {
        Some(freeze) => freeze.abandoned = true,
        None => {
            claim.frozen = Some(agent_doc_queue::queue_claim::QueueWorkerFreeze {
                frozen_at_secs: now,
                reason: agent_doc_queue::queue_claim::ABANDONED_REQUEUE_REASON.to_string(),
                abandoned: true,
            });
        }
    }
}

/// Generation-fenced [`abandon`].
pub fn abandon_attempt(
    file: &Path,
    item: &str,
    generation: Option<u64>,
) -> Result<Option<QueueClaim>> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_abandon").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        let released = match ledger.release_fenced(&target, generation)? {
            Some(claim) => Some(claim),
            None => ledger.release_fenced(item, generation)?,
        };
        Ok(released.map(|mut claim| {
            if retain_requeued_attempt(&mut claim, now) {
                ledger.claims.push(claim.clone());
            }
            claim
        }))
    })
}

/// `#blockerreportterminal`: end the exact attempt whose worker hand-back was
/// only a prompt-blocker review, and keep nothing live for it.
///
/// A `release --requeue` retains a started `Running` attempt abandoned, so one
/// replacement can be claimed at once. A review-held row owes no replacement:
/// the review holds it out of drain, dispatch, and claim until the operator
/// resolves it. Retaining the attempt read as `replacement_pending` forever,
/// painted the row `📥 [#subagent:…]` instead of `⛔`, and refused every
/// closeout. The attempt is removed instead. Its lineage `Created` receipt
/// still fences the generation, so the claim after the review resolves is a
/// new generation, and the recorded hand-off still briefs that worker.
pub fn close_attempt_for_prompt_blocker(
    file: &Path,
    item: &str,
    generation: u64,
) -> Result<Option<QueueClaim>> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_prompt_blocker_close").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    let closed = mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        Ok(match ledger.release_fenced(&target, Some(generation))? {
            Some(claim) => Some(claim),
            None => ledger.release_fenced(item, Some(generation))?,
        })
    })?;
    if let Some(claim) = closed.as_ref() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_prompt_blocker_closed owner={} generation={} item_bytes={} (#blockerreportterminal)",
                claim.owner,
                claim.generation,
                claim.item_text.trim().len()
            ),
        );
    }
    Ok(closed)
}

/// `#attemptlineage`: end the exact attempt whose worker is proven gone and
/// owes no hand-back
/// ([`agent_doc_queue::lost_running_recovery::worker_absent_and_settleable`])
/// once the coordinator settled the row it held. Nothing is left live for the
/// attempt, so the struck row reads no stale claim. The predicate is checked
/// again under the ledger lock: a worker that came back meanwhile is kept.
/// `#finishedackclose`: a worker that ended with its final hand-back
/// ([`agent_doc_queue::lost_running_recovery::worker_finished_and_settleable`])
/// is settled the same way once the coordinator acknowledged its row.
pub fn settle_absent_worker_attempt(
    file: &Path,
    item: &str,
    generation: u64,
    source: &str,
) -> Result<Option<QueueClaim>> {
    let now = now_secs();
    let settled = mutate_ledger(file, |ledger| {
        let Some(index) = ledger.claims.iter().position(|claim| {
            claim.generation == generation
                && (claim.identity == claim_identity(item) || claim.item_text == item)
        }) else {
            return Ok(None);
        };
        let mut claim = ledger.claims[index].clone();
        claim.project_expiry(now);
        if !agent_doc_queue::lost_running_recovery::worker_absent_and_settleable(&claim)
            && !agent_doc_queue::lost_running_recovery::worker_finished_and_settleable(&claim)
        {
            return Ok(None);
        }
        Ok(Some(ledger.claims.remove(index)))
    })?;
    if let Some(claim) = settled.as_ref() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_absent_worker_settled owner={} generation={} state={:?} source={source} item_bytes={} (#attemptlineage)",
                claim.owner,
                claim.generation,
                claim.state,
                claim.item_text.trim().len()
            ),
        );
    }
    Ok(settled)
}

/// `#blockerreportterminal`: close every retained, abandoned `Running`
/// attempt (`release --requeue`, including one whose continue already failed
/// and so reads `replacement_pending`) whose live row an open prompt-blocker
/// review holds. Such an attempt has no worker, owes no replacement while the
/// review is open, and only leaves a stale `📥 [#subagent:…]` tag that
/// refuses closeout. A ledger an older binary wrote heals here. Returns the
/// closed attempts.
pub fn close_review_blocked_orphan_attempts(file: &Path, content: &str) -> Result<Vec<QueueClaim>> {
    let review = agent_doc_queue::prompt_pressure::review_blocked_prompts(content);
    if review.is_empty() {
        return Ok(Vec::new());
    }
    let Some(live) = live_queue_head_identities(content) else {
        return Ok(Vec::new());
    };
    let orphan = |claim: &QueueClaim, live_rows: &[String]| {
        live.contains(&claim.identity)
            && agent_doc_queue::lost_running_recovery::authorized_running_requeue(claim)
            && (review.contains(&claim.item_text)
                || live_rows.iter().any(|row| {
                    agent_doc_queue::queue_claim::claim_identity(row) == claim.identity
                        && review.contains(row)
                }))
    };
    let live_rows =
        agent_doc_queue::queue_continuation::all_queue_head_texts(content).unwrap_or_default();
    let ledger = load_ledger_read_only(file)?;
    if !ledger.claims.iter().any(|claim| orphan(claim, &live_rows)) {
        return Ok(Vec::new());
    }
    let closed = mutate_ledger(file, |ledger| {
        let mut closed = Vec::new();
        ledger.claims.retain(|claim| {
            if orphan(claim, &live_rows) {
                closed.push(claim.clone());
                false
            } else {
                true
            }
        });
        Ok(closed)
    })?;
    for claim in &closed {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_review_blocked_orphan_closed owner={} generation={} item_bytes={} (#blockerreportterminal)",
                claim.owner,
                claim.generation,
                claim.item_text.trim().len()
            ),
        );
    }
    Ok(closed)
}

/// Keep a started attempt after `release --requeue`.
///
/// A worker that had reached `Running` stays `Running` with the abandon
/// freeze. Its projection stays `🚧`. Continue cannot resume it, and that
/// failure authorizes one replacement. Every other started attempt is still
/// retained as `Lost`. A claim that never started is not retained.
fn retain_requeued_attempt(claim: &mut QueueClaim, now: u64) -> bool {
    let started = claim.worker.is_some()
        || claim.state != agent_doc_queue::queue_claim::QueueClaimState::Claimed;
    if !started {
        return false;
    }
    let keep_running = claim.state == agent_doc_queue::queue_claim::QueueClaimState::Running
        && claim.worker.is_some();
    if !keep_running {
        claim.mark_lost();
    }
    record_abandoned_worker(claim, now);
    true
}

/// Record that this attempt's worker stopped on a harness usage limit
/// (`#harnessquotaexhausted`). The claim, its worker binding, and the named
/// worktree and branch are kept as evidence; see
/// [`agent_doc_queue::queue_claim::QueueClaimState::QuotaBlocked`].
pub fn block_attempt_on_quota(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    block: agent_doc_queue::worker_quota::WorkerQuotaBlock,
) -> Result<QueueClaim> {
    let resolved = resolve_live_claim_target(file, item, "queue_claim_quota_block").ok();
    let target = resolved
        .as_ref()
        .map(|(target, _)| target.clone())
        .unwrap_or_else(|| item.to_string());
    let heads = resolved.map(|(_, heads)| heads);
    let now = now_secs();
    let claim = mutate_ledger(file, |ledger| {
        if let Some(heads) = heads.as_ref() {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        ledger
            .block_on_quota(&target, generation, block)
            .map_err(anyhow::Error::from)
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_worker_quota_blocked owner={} generation={} worker_id={} harness={} limit={:?} branch={} item_bytes={} (#harnessquotaexhausted)",
            claim.owner,
            claim.generation,
            claim
                .worker
                .as_ref()
                .map_or("none", |worker| worker.worker_id.as_str()),
            claim
                .quota_block
                .as_ref()
                .and_then(|block| block.harness.as_deref())
                .unwrap_or("unknown"),
            claim
                .quota_block
                .as_ref()
                .map_or("", |block| block.limit.as_str()),
            claim
                .quota_block
                .as_ref()
                .and_then(|block| block.branch.as_deref())
                .unwrap_or("none"),
            claim.item_text.trim().len(),
        ),
    );
    Ok(claim)
}

/// Compensate a claim admission whose visible runtime projection failed before
/// the harness received permission to spawn (`#claimbeforespawn`). The exact
/// generation may be restored only while it is still unstarted; a concurrent
/// `queue start` makes the compensation fail closed instead of erasing a real
/// worker. `previous` restores a refreshed/reassigned attempt exactly, while a
/// newly created claim is simply removed. Durable lineage keeps the consumed
/// generation fenced in either case.
pub fn rollback_unstarted_admission(
    file: &Path,
    admitted: &QueueClaim,
    previous: Option<&QueueClaim>,
) -> Result<()> {
    mutate_ledger(file, |ledger| {
        let index = ledger
            .claims
            .iter()
            .position(|claim| claim.identity == admitted.identity)
            .context("admitted queue claim disappeared before projection rollback")?;
        let current = &ledger.claims[index];
        anyhow::ensure!(
            current.generation == admitted.generation,
            "refusing projection rollback for stale queue claim generation {}; current generation is {}",
            admitted.generation,
            current.generation,
        );
        anyhow::ensure!(
            current.state == agent_doc_queue::queue_claim::QueueClaimState::Claimed
                && current.worker.is_none()
                && !current.native_spawn_result_required(),
            "refusing projection rollback for generation {} after worker dispatch acknowledgement",
            admitted.generation,
        );
        match previous {
            Some(previous) => ledger.claims[index] = previous.clone(),
            None => {
                ledger.claims.remove(index);
            }
        }
        Ok(())
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_admission_rolled_back owner={} generation={} restored_previous={} reason=projection_unacknowledged (#claimbeforespawn)",
            admitted.owner,
            admitted.generation,
            previous.is_some(),
        ),
    );
    Ok(())
}

/// Move one exact attempt into the durable operator-cancellation audit ledger.
/// The generation fence makes delayed cancellation harmless after a same-text
/// re-add has already created a replacement attempt.
pub fn cancel_removed_attempt(
    file: &Path,
    item: &str,
    generation: Option<u64>,
) -> Result<QueueClaimCancellationReceipt> {
    let cancelled_at_secs = now_secs();
    let receipt = mutate_ledger(file, |ledger| {
        ledger
            .cancel_attempt(item, generation, cancelled_at_secs)
            .map_err(anyhow::Error::from)
    })?;
    crate::queue_lineage::record_cancelled_claim(
        file,
        &receipt.claim,
        receipt.cancelled_at_secs,
        Some("operator removed active row".to_string()),
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_cancelled owner={} worker={} generation={} item_bytes={} completion_key={} reason=operator_removed (#queue-removal-cancels)",
            receipt.claim.owner,
            receipt
                .claim
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str())
                .unwrap_or("-"),
            receipt.claim.generation,
            receipt.claim.item_text.trim().len(),
            receipt.completion_key.as_deref().unwrap_or("-"),
        ),
    );
    Ok(receipt)
}

/// Preserve a cancellation tombstone when the worker's reported claim was
/// already converted into a durable release receipt.
pub fn record_released_cancellation(
    file: &Path,
    reported: &agent_doc_queue::claim_release_receipt::ClaimReleaseReceipt,
) -> Result<QueueClaimCancellationReceipt> {
    let claim = reported.as_reported_claim();
    let cancelled_at_secs = now_secs();
    let receipt = mutate_ledger(file, |ledger| {
        Ok(ledger.record_cancellation(claim, cancelled_at_secs, reported.completion_key.clone()))
    })?;
    crate::queue_lineage::record_cancelled_claim(
        file,
        &receipt.claim,
        receipt.cancelled_at_secs,
        Some("operator removed row after reported release".to_string()),
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_cancelled owner={} worker={} generation={} item_bytes={} completion_key={} reason=operator_removed_after_reported_release (#queue-removal-cancels)",
            receipt.claim.owner,
            receipt
                .claim
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str())
                .unwrap_or("-"),
            receipt.claim.generation,
            receipt.claim.item_text.trim().len(),
            receipt.completion_key.as_deref().unwrap_or("-"),
        ),
    );
    Ok(receipt)
}

/// Cross-process lock shared by `queue report-complete` and operator removal.
/// Whichever wins publishes a monotonic successor; report replay can never
/// slip a completion cell behind the cancellation tombstone.
pub fn completion_feedback_lock_path(file: &Path) -> Result<PathBuf> {
    let root = agent_doc_fs::find_project_root(file)
        .with_context(|| format!("no project root found for {}", file.display()))?;
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    Ok(root
        .join(".agent-doc/locks")
        .join(format!("subagent-completion-{document_hash}.lock")))
}

/// Release the claim on a head the binary itself just closed (`#claimstrike`:
/// a finalize strike of an answered free-text head). Unlike [`release`] this
/// never resolves `head` against the live queue: the head is no longer live,
/// so resolution would only miss (and could cross the controller socket for
/// an editor-authority lookup inside closeout). The ledger matches by the
/// shared claim identity, which is marker-invariant.
pub fn release_closed_head(file: &Path, head: &str) -> Result<Option<QueueClaim>> {
    match apply_planned_claim_write(file, &plan_release_closed_head(head))? {
        PlannedClaimWriteOutcome::Released(released) => Ok(released.map(|claim| *claim)),
        other => bail!("release_closed_head applied a non-release write: {other:?}"),
    }
}

/// Carry live claims from promoted free-text heads to their minted `do [#id]`
/// heads (`#freetextqueue`). `promotions` are exact `(source_head, id)`
/// receipts from free-text admission. A no-op (and no state.db access) when
/// nothing was promoted or the ledger holds no claims.
pub fn transfer_promoted_claims(
    file: &Path,
    promotions: &[(String, String)],
) -> Result<Vec<(String, String, String)>> {
    let Some(write) = plan_transfer_promoted_claims(file, promotions)? else {
        return Ok(Vec::new());
    };
    match apply_planned_claim_write(file, &write)? {
        PlannedClaimWriteOutcome::Transferred(transferred) => Ok(transferred),
        other => bail!("transfer_promoted_claims applied a non-transfer write: {other:?}"),
    }
}

/// Carry live claims across exact binary-owned prompt-id admission receipts.
pub fn transfer_prompt_identity_admissions(
    file: &Path,
    admissions: &[(String, String)],
) -> Result<Vec<(String, String, String)>> {
    let Some(write) = plan_transfer_prompt_identity_admissions(file, admissions)? else {
        return Ok(Vec::new());
    };
    match apply_planned_claim_write(file, &write)? {
        PlannedClaimWriteOutcome::Transferred(transferred) => Ok(transferred),
        other => {
            bail!("transfer_prompt_identity_admissions applied a non-transfer write: {other:?}")
        }
    }
}

/// One claim-ledger write computed without writing (`#implementlazilyowned`
/// plan step 9a).
///
/// Queue maintenance derives its successor document before it writes anything:
/// each `plan_*` function below returns the write its eponymous effect would
/// perform, [`PlannedClaimLedgerOverlay`] lets the rest of the pass read the
/// ledger as if the staged writes had landed, and
/// [`apply_planned_claim_write`] performs one after the document cut is
/// receipted. A write is a pure ledger transition, so it is re-evaluated
/// against the ledger current when it is applied, exactly as the immediate
/// effect evaluated it when it ran. It serializes into the maintenance plan's
/// durable image, so a worker that crashed after the cut applies it on resume.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "write", rename_all = "snake_case")]
pub enum PlannedClaimWrite {
    /// [`transfer_promoted_claims`].
    TransferPromoted {
        now_secs: u64,
        promotions: Vec<(String, String)>,
    },
    /// [`transfer_prompt_identity_admissions`].
    TransferPromptIdentityAdmissions {
        now_secs: u64,
        admissions: Vec<(String, String)>,
    },
    /// [`release_closed_head`].
    ReleaseClosedHead { head: String },
    /// [`reconcile_completion_evidence`]: the completion-cell keys present in
    /// the planned content. An attempt whose key is listed is restored to
    /// `Reported`, the same predicate the immediate reconcile evaluates.
    RecoverReportedCompletions { completion_keys: Vec<String> },
}

/// What applying one [`PlannedClaimWrite`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedClaimWriteOutcome {
    /// `(source_head, target, owner)` per transferred claim.
    Transferred(Vec<(String, String, String)>),
    Released(Option<Box<QueueClaim>>),
    /// Attempts restored to `Reported`.
    Recovered(usize),
}

impl PlannedClaimWrite {
    /// Apply this write to `ledger` in memory. This is the whole transition:
    /// the durable apply runs exactly this inside one ledger transaction.
    pub fn apply_to(&self, ledger: &mut QueueClaimLedger) -> Result<PlannedClaimWriteOutcome> {
        Ok(match self {
            Self::TransferPromoted {
                now_secs,
                promotions,
            } => PlannedClaimWriteOutcome::Transferred(
                ledger.transfer_promoted(*now_secs, promotions),
            ),
            Self::TransferPromptIdentityAdmissions {
                now_secs,
                admissions,
            } => PlannedClaimWriteOutcome::Transferred(
                ledger.transfer_prompt_identity_admissions(*now_secs, admissions),
            ),
            Self::ReleaseClosedHead { head } => {
                PlannedClaimWriteOutcome::Released(ledger.release(head).map(Box::new))
            }
            Self::RecoverReportedCompletions { completion_keys } => {
                let mut recovered = 0;
                for claim in &mut ledger.claims {
                    if !completion_evidence_recoverable(claim) {
                        continue;
                    }
                    let was_lost =
                        claim.state == agent_doc_queue::queue_claim::QueueClaimState::Lost;
                    completion_feedback_key(claim)?;
                    if completion_feedback_key_candidates(claim)
                        .iter()
                        .any(|(_, key)| completion_keys.contains(key))
                    {
                        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Reported;
                        claim.completion_recovered_after_loss = was_lost;
                        recovered += 1;
                    }
                }
                PlannedClaimWriteOutcome::Recovered(recovered)
            }
        })
    }
}

/// A Running/Lost attempt with a bound worker may be restored from its durable
/// completion cell.
fn completion_evidence_recoverable(claim: &QueueClaim) -> bool {
    matches!(
        claim.state,
        agent_doc_queue::queue_claim::QueueClaimState::Running
            | agent_doc_queue::queue_claim::QueueClaimState::Lost
    ) && claim.worker.is_some()
}

/// The write [`transfer_promoted_claims`] would perform, or `None` when it
/// would not touch the ledger (nothing promoted, or no claims).
pub fn plan_transfer_promoted_claims(
    file: &Path,
    promotions: &[(String, String)],
) -> Result<Option<PlannedClaimWrite>> {
    if promotions.is_empty() || load_ledger(file)?.claims.is_empty() {
        return Ok(None);
    }
    Ok(Some(PlannedClaimWrite::TransferPromoted {
        now_secs: now_secs(),
        promotions: promotions.to_vec(),
    }))
}

/// The write [`transfer_prompt_identity_admissions`] would perform, or `None`
/// when it would not touch the ledger.
pub fn plan_transfer_prompt_identity_admissions(
    file: &Path,
    admissions: &[(String, String)],
) -> Result<Option<PlannedClaimWrite>> {
    if admissions.is_empty() || load_ledger(file)?.claims.is_empty() {
        return Ok(None);
    }
    Ok(Some(PlannedClaimWrite::TransferPromptIdentityAdmissions {
        now_secs: now_secs(),
        admissions: admissions.to_vec(),
    }))
}

/// Every dispatch-blocking claim in the ledger, as the evidence preflight's
/// duplicate-id reconciliation uses to tell which copy of a shared queue id a
/// worker holds ([`agent_doc_queue::duplicate_id_reconcile::reconcile`]).
pub fn duplicate_id_claim_evidence(
    file: &Path,
) -> Result<Vec<agent_doc_queue::duplicate_id_reconcile::HeldClaimEvidence>> {
    let ledger = load_ledger(file)?;
    let now = now_secs();
    Ok(ledger
        .claims
        .iter()
        .filter(|claim| claim.blocks_dispatch(now))
        .map(
            |claim| agent_doc_queue::duplicate_id_reconcile::HeldClaimEvidence {
                item_text: claim.item_text.clone(),
                owner: claim.owner.clone(),
                generation: claim.generation,
            },
        )
        .collect())
}

/// The write [`release_closed_head`] performs.
pub fn plan_release_closed_head(head: &str) -> PlannedClaimWrite {
    PlannedClaimWrite::ReleaseClosedHead {
        head: head.to_string(),
    }
}

/// The write [`reconcile_completion_evidence`] would perform against
/// `content`: the completion-cell keys of recoverable attempts that `content`
/// carries.
pub fn plan_reconcile_completion_evidence(file: &Path, content: &str) -> Result<PlannedClaimWrite> {
    let ledger = load_ledger(file)?;
    let mut completion_keys = Vec::new();
    for claim in ledger
        .claims
        .iter()
        .filter(|claim| completion_evidence_recoverable(claim))
    {
        completion_feedback_key(claim)?;
        // `#childanswertree`: any key of the row's generated-id chain.
        for (_, key) in completion_feedback_key_candidates(claim) {
            if content.contains(&agent_doc_document::subagent_completion::marker(&key))
                && !completion_keys.contains(&key)
            {
                completion_keys.push(key);
            }
        }
    }
    Ok(PlannedClaimWrite::RecoverReportedCompletions { completion_keys })
}

/// Apply one planned write to the durable ledger in one transaction, with the
/// same evidence lines the immediate effect writes.
pub fn apply_planned_claim_write(
    file: &Path,
    write: &PlannedClaimWrite,
) -> Result<PlannedClaimWriteOutcome> {
    let outcome = mutate_ledger(file, |ledger| write.apply_to(ledger))?;
    match (write, &outcome) {
        (
            PlannedClaimWrite::TransferPromoted { .. },
            PlannedClaimWriteOutcome::Transferred(transferred),
        ) => {
            for (source, id, owner) in transferred {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_claim_transferred_on_promotion owner={owner} id={id} source_bytes={} (#freetextqueue)",
                        source.trim().len()
                    ),
                );
            }
        }
        (
            PlannedClaimWrite::TransferPromptIdentityAdmissions { .. },
            PlannedClaimWriteOutcome::Transferred(transferred),
        ) => {
            for (source, target, owner) in transferred {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_claim_transferred_on_prompt_identity_admission owner={owner} source_bytes={} target_bytes={}",
                        source.trim().len(),
                        target.trim().len()
                    ),
                );
            }
        }
        (
            PlannedClaimWrite::ReleaseClosedHead { head },
            PlannedClaimWriteOutcome::Released(released),
        ) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_claim_release released={} item_bytes={} reason=closed_by_strike",
                    released.is_some(),
                    head.trim().len()
                ),
            );
        }
        (
            PlannedClaimWrite::RecoverReportedCompletions { .. },
            PlannedClaimWriteOutcome::Recovered(recovered),
        ) if *recovered > 0 => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!("queue_claim_recovered_reported count={recovered}"),
            );
        }
        _ => {}
    }
    Ok(outcome)
}

struct StagedClaimOverlay {
    document_hash: String,
    writes: Vec<PlannedClaimWrite>,
}

thread_local! {
    /// Overlays installed on this thread, innermost last.
    static PLANNED_CLAIM_OVERLAYS: std::cell::RefCell<Vec<StagedClaimOverlay>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Read overlay for claim writes a queue-maintenance pass has planned but not
/// yet applied (`#implementlazilyowned` plan step 9a).
///
/// While the guard is alive, [`load_ledger`] and [`load_ledger_read_only`] for
/// the same document on this thread return the stored ledger with every staged
/// write applied in order, so every reader the pass calls (dispatch holds,
/// lifecycle projection, `agent:active`) sees the successor's ledger without
/// the ledger being written. The stored ledger is re-read on every load, so a
/// concurrent claim by another process stays visible. Dropping the guard
/// discards the staged writes; the caller applies them with
/// [`apply_planned_claim_write`] after its document cut.
#[must_use = "staged claim writes are visible only while the overlay is alive"]
pub struct PlannedClaimLedgerOverlay {
    installed: bool,
}

impl PlannedClaimLedgerOverlay {
    /// Install an empty overlay for `file`. A file outside any agent-doc
    /// project, or one whose path cannot be resolved, has no readable ledger
    /// (every load already fails or is empty), so its overlay is inert.
    pub fn install(file: &Path) -> Self {
        let Ok(Some((_, document_hash, _))) = project_document_state_identity(file) else {
            return Self { installed: false };
        };
        PLANNED_CLAIM_OVERLAYS.with(|overlays| {
            overlays.borrow_mut().push(StagedClaimOverlay {
                document_hash,
                writes: Vec::new(),
            })
        });
        Self { installed: true }
    }

    /// Stage `write`: later loads of this document's ledger on this thread
    /// include it.
    pub fn stage(&self, write: &PlannedClaimWrite) {
        if !self.installed {
            return;
        }
        PLANNED_CLAIM_OVERLAYS.with(|overlays| {
            if let Some(overlay) = overlays.borrow_mut().last_mut() {
                overlay.writes.push(write.clone());
            }
        });
    }
}

impl Drop for PlannedClaimLedgerOverlay {
    fn drop(&mut self) {
        if self.installed {
            PLANNED_CLAIM_OVERLAYS.with(|overlays| {
                overlays.borrow_mut().pop();
            });
        }
    }
}

/// True while a [`PlannedClaimLedgerOverlay`] is installed on this thread: its
/// staged writes change every ledger read, so no read-scope memo is used
/// (`#claudestopbudget`).
pub(crate) fn planned_claim_overlay_installed() -> bool {
    PLANNED_CLAIM_OVERLAYS.with(|overlays| !overlays.borrow().is_empty())
}

fn apply_planned_claim_overlay(document_hash: &str, ledger: &mut QueueClaimLedger) -> Result<()> {
    let writes = PLANNED_CLAIM_OVERLAYS.with(|overlays| {
        overlays
            .borrow()
            .iter()
            .filter(|overlay| overlay.document_hash == document_hash)
            .flat_map(|overlay| overlay.writes.iter().cloned())
            .collect::<Vec<_>>()
    });
    for write in &writes {
        write.apply_to(ledger)?;
    }
    Ok(())
}

/// Active claims for `file` judged against `content`: expired claims and claims
/// on items no longer in the queue are excluded.
pub fn active_claims_for_content(file: &Path, content: &str) -> Result<Vec<QueueClaim>> {
    let ledger = load_ledger_following(file, content)?;
    if ledger.claims.is_empty() {
        return Ok(Vec::new());
    }
    let _guard = steer_guard(snapshots_from_ledger(&ledger));
    let live = live_queue_head_identities(content);
    Ok(ledger
        .active(now_secs(), live.as_ref())
        .into_iter()
        .cloned()
        .collect())
}

/// A claimed queue attempt whose harness spawn was never acknowledged with
/// `queue start`. This is an actionable coordinator obligation, not evidence
/// that a worker is running (`#queueclaimworker`, GH #301).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DispatchAcknowledgementObligation {
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub start_command: String,
    pub release_command: String,
    /// The preamble for the spawn this claim still owes (`#subagentworkpool`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brief_command: String,
    /// `#stageagentharness`: the claim runs on a harness this coordinator
    /// cannot spawn natively; this `queue launch` replaces the native spawn
    /// and the `queue start` acknowledgement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_command: Option<String>,
    /// `#agentownagent`: the `queue watch` that follows the launched worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_command: Option<String>,
}

impl DispatchAcknowledgementObligation {
    pub fn message(&self) -> String {
        if let Some(launch) = &self.launch_command {
            return format!(
                "URGENT, before any reported-result integration (#subagentworkpool): queue item {:?} \
                 is still claimed/dispatching by {} at generation {} but no worker acknowledgement \
                 was recorded. It runs on another harness in its own agent (#agentownagent): launch it \
                 NOW: {}. The launch reserves the spawn, starts the headless worker, binds it, and \
                 reports its result; never spawn it natively. Only if it cannot be launched, abandon \
                 this attempt for redispatch: `{}`.",
                self.item,
                self.owner,
                self.generation,
                agent_doc_queue::stage_launch::launch_and_watch_guidance(
                    launch,
                    self.watch_command.as_deref()
                ),
                self.release_command,
            );
        }
        format!(
            "URGENT, before any reported-result integration (#subagentworkpool): queue item {:?} \
             is still claimed/dispatching by {} at generation {} but no worker acknowledgement \
             was recorded. If the harness spawn succeeded, bind its worker now: `{}`. If no \
             worker was spawned yet, spawn it NOW with the preamble from `{}`, then run that \
             start command with the returned worker id. Only if it cannot be spawned, abandon \
             this attempt for redispatch: `{}`.",
            self.item,
            self.owner,
            self.generation,
            self.start_command,
            self.brief_command,
            self.release_command,
        )
    }
}

pub(crate) fn shell_single_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn dispatch_acknowledgement_obligation(
    file: &Path,
    claim: &QueueClaim,
) -> DispatchAcknowledgementObligation {
    let item_handle = agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text);
    let document = shell_single_quote(&file.display().to_string());
    let item = shell_single_quote(&item_handle);
    let owner = shell_single_quote(&claim.owner);
    DispatchAcknowledgementObligation {
        item: claim.item_text.clone(),
        owner: claim.owner.clone(),
        generation: claim.generation,
        start_command: format!(
            "agent-doc queue start {document} --item {item} --owner {owner} --generation {} --worker-id <worker-id>",
            claim.generation,
        ),
        release_command: format!(
            "agent-doc queue release {document} --item {item} --generation {} --requeue",
            claim.generation,
        ),
        brief_command: crate::subagent_dispatch::brief_command(
            &file.display().to_string(),
            &claim.item_text,
        )
        .strip_suffix("<generation>")
        .map(|prefix| format!("{prefix}{}", claim.generation))
        .expect("dispatch brief command ends with a generation placeholder"),
        launch_command: claim_launch_command(file, claim),
        watch_command: claim_launch_command(file, claim).map(|_| {
            crate::subagent_dispatch::watch_command(&file.display().to_string(), &claim.item_text)
        }),
    }
}

/// `#stageagentharness`: the generation-filled `queue launch` for a claim
/// whose recorded worker harness this coordinator cannot spawn natively.
pub fn claim_launch_command(file: &Path, claim: &QueueClaim) -> Option<String> {
    claim_launch_argv(file, claim).map(|argv| {
        format!(
            "agent-doc queue launch {} --item {} --owner {} --generation {}",
            shell_single_quote(&argv[3]),
            shell_single_quote(&argv[5]),
            shell_single_quote(&argv[7]),
            argv[9],
        )
    })
}

/// The launch argv shared by the CLI guidance and connected action projection.
pub fn claim_launch_argv(file: &Path, claim: &QueueClaim) -> Option<Vec<String>> {
    let harness = claim
        .dispatch_policy
        .as_ref()
        .and_then(|policy| policy.harness.as_deref())?;
    agent_doc_queue::stage_harness::resolve_stage_agent(harness).ok()?;
    agent_doc_queue::stage_launch::launch_required(
        &crate::subagent_dispatch::coordinator_harness(),
        harness,
    )
    .then(|| {
        vec![
            "agent-doc".into(),
            "queue".into(),
            "launch".into(),
            file.display().to_string(),
            "--item".into(),
            agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text),
            "--owner".into(),
            claim.owner.clone(),
            "--generation".into(),
            claim.generation.to_string(),
        ]
    })
}

/// Derive every overdue dispatch acknowledgement from the current queue and
/// durable claim ledger. Callers supply time/grace so boundary tests stay
/// deterministic without sleeping.
pub fn dispatch_acknowledgement_obligations_for_content_at(
    file: &Path,
    content: &str,
    now_secs: u64,
    grace_secs: u64,
) -> Result<Vec<DispatchAcknowledgementObligation>> {
    Ok(active_claims_for_content(file, content)?
        .into_iter()
        .filter(|claim| {
            agent_doc_queue::queue_claim::dispatch_evidence_missing(claim, now_secs, grace_secs)
        })
        .map(|claim| dispatch_acknowledgement_obligation(file, &claim))
        .collect())
}

/// Production projection of overdue dispatch acknowledgements.
pub fn dispatch_acknowledgement_obligations_for_content(
    file: &Path,
    content: &str,
) -> Result<Vec<DispatchAcknowledgementObligation>> {
    dispatch_acknowledgement_obligations_for_content_at(
        file,
        content,
        now_secs(),
        agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
    )
}

/// Every live queue-head claim record, including lost and reported states, for
/// the visible runtime projection. Expired active attempts are presented as
/// lost even before the next durable prune pass.
pub fn claim_states_for_content(file: &Path, content: &str) -> Result<Vec<QueueClaim>> {
    let ledger = load_ledger_following(file, content)?;
    let live = live_queue_head_identities(content);
    let now = now_secs();
    Ok(ledger
        .claims
        .into_iter()
        .filter(|claim| {
            live.as_ref()
                .is_some_and(|live| live.contains(&claim.identity))
        })
        .map(|mut claim| {
            claim.project_expiry(now);
            claim
        })
        .collect())
}

/// An already-bound attempt whose row became context. Its result still
/// belongs to the old generation while each executable leaf gets its own.
pub fn bound_attempt_is_structural_context(content: &str, claim: &QueueClaim) -> bool {
    claim.worker.is_some()
        && ClaimQueueView::from_content(content)
            .is_some_and(|view| view.is_context_only(&claim.identity))
}

/// Actionable recovery for a lost/expired claim shown by `queue claims`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LostClaimRecovery {
    /// Why the attempt no longer owns the queue head.
    pub reason: &'static str,
    /// What to do when the bound worker may have completed after expiry.
    pub recover_completed_worker_result: String,
    /// Exact closeout command to run after the recovered result has been
    /// integrated into the current agent-doc response.
    pub closeout_command: String,
    /// Exact command that creates the next fenced generation when no usable
    /// worker result exists and durable state proves no worker started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reclaim_command: Option<String>,
}

/// One live queue-head claim attempt with its owner-session verdict, for
/// `queue claims` (`#claimownerliveness`). This includes retained `Lost`
/// attempts: hiding an expired attempt leaves the visible `⚠️` marker without
/// either its cause or an actionable recovery.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ClaimReport {
    #[serde(flatten)]
    pub claim: QueueClaim,
    /// `live`, `unrecorded`, or `ended`.
    pub owner_session_state: &'static str,
    /// Why the owner session ended, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_session_end_reason: Option<&'static str>,
    /// Binary assessment of the durable attempt evidence. This is deliberately
    /// narrower than "the worker is making progress": agent-doc can prove a
    /// worker binding and coordinator-session liveness, but cannot observe the
    /// worker's current activity or an external job it is waiting on.
    pub assessment: &'static str,
    /// Operator-facing interpretation of `assessment`.
    pub assessment_detail: String,
    /// Age of the attempt from its original claim boundary.
    pub claim_age_secs: u64,
    /// Time until the attempt expires. Zero for an expired/lost attempt.
    pub ttl_remaining_secs: u64,
    /// Age of the positive worker-dispatch acknowledgement, when one exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_started_age_secs: Option<u64>,
    /// Present for a retained lost attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost_recovery: Option<LostClaimRecovery>,
    /// Whether operator-visible queue markers agree with durable claim state.
    pub visible_projection_state: &'static str,
    pub expected_visible_marker: String,
    pub observed_visible_markers: Vec<String>,
    /// Exact argv of the next coordinator action: state-preserving repair when
    /// projection is out of sync, else the first closeout step of a
    /// `Reported` attempt (`#reportedcloseout`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action_argv: Option<Vec<String>>,
    /// Every command that closes a `Reported` attempt, in order, derived from
    /// its durable report and lineage facts (`#reportedcloseout`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_closeout: Option<agent_doc_queue::reported_closeout::ReportedClaimCloseout>,
    /// Historical worker response for an original row that became context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_response: Option<agent_doc_queue::claim_release_receipt::CapturedQueueResponse>,
}

/// The closeout for one `Reported` attempt (`#reportedcloseout`): lineage
/// facts are classified here, the command sequence is pure policy. A lineage
/// ledger that cannot be read names that as the missing fact instead of
/// guessing prose-only.
pub fn reported_claim_closeout(
    file: &Path,
    claim: &QueueClaim,
) -> Option<agent_doc_queue::reported_closeout::ReportedClaimCloseout> {
    if claim.state != agent_doc_queue::queue_claim::QueueClaimState::Reported {
        return None;
    }
    let content = std::fs::read_to_string(file).ok();
    reported_claim_closeout_in(
        file,
        content.as_deref(),
        claim,
        load_lineage_for_closeout(file).as_ref(),
    )
}

/// The lineage ledger for closeout classification. An unreadable ledger is
/// reported and classified as missing lineage, never guessed prose-only.
fn load_lineage_for_closeout(file: &Path) -> Option<crate::queue_lineage::QueueLineageLedger> {
    match crate::queue_lineage::load(file) {
        Ok(ledger) => Some(ledger),
        Err(err) => {
            eprintln!(
                "[queue-claims] WARNING: could not read queue lineage for {}; reported closeouts treat it as missing lineage: {err:#}",
                file.display()
            );
            None
        }
    }
}

/// [`reported_claim_closeout`] over a lineage ledger the caller loaded once;
/// `None` means the ledger was unreadable.
fn reported_claim_closeout_in(
    file: &Path,
    content: Option<&str>,
    claim: &QueueClaim,
    lineage: Option<&crate::queue_lineage::QueueLineageLedger>,
) -> Option<agent_doc_queue::reported_closeout::ReportedClaimCloseout> {
    use agent_doc_queue::reported_closeout::ReportedRepoEvidence;
    if claim.state != agent_doc_queue::queue_claim::QueueClaimState::Reported {
        return None;
    }
    let evidence = lineage
        .map(|ledger| crate::queue_lineage::reported_claim_evidence_in(ledger, claim))
        .unwrap_or(ReportedRepoEvidence::LineageMissing);
    agent_doc_queue::reported_closeout::reported_claim_closeout_for(
        content,
        &file.display().to_string(),
        claim,
        &evidence,
    )
}

/// The lineage ledger, read only when some attempt is `Reported`.
fn lineage_for_reported(
    file: &Path,
    claims: &[QueueClaim],
) -> Option<crate::queue_lineage::QueueLineageLedger> {
    claims
        .iter()
        .any(|claim| claim.state == agent_doc_queue::queue_claim::QueueClaimState::Reported)
        .then(|| load_lineage_for_closeout(file))
        .flatten()
}

/// Reported-closeout requests that still need an operator answer (`#mootdecision`).
///
/// A request stays live only while some stored `Reported` claim's closeout
/// [`requires_operator`](agent_doc_queue::reported_closeout::ReportedClaimCloseout::requires_operator).
/// An unreadable claim ledger, or an unreadable lineage ledger while any
/// attempt is still `Reported`, is an error: the caller prunes nothing.
/// An empty claim set means every reported-closeout request in the document
/// is moot.
pub fn live_reported_closeout_operator_request_ids(file: &Path) -> Result<HashSet<String>> {
    let ledger = load_ledger(file)?;
    let reported: Vec<&QueueClaim> = ledger
        .claims
        .iter()
        .filter(|claim| claim.state == agent_doc_queue::queue_claim::QueueClaimState::Reported)
        .collect();
    if reported.is_empty() {
        return Ok(HashSet::new());
    }
    let lineage = crate::queue_lineage::load(file)
        .context("queue lineage unreadable; moot reported-closeout decisions were not pruned")?;
    let mut live = HashSet::new();
    for claim in reported {
        let evidence = crate::queue_lineage::reported_claim_evidence_in(&lineage, claim);
        let content = std::fs::read_to_string(file).ok();
        let Some(closeout) = agent_doc_queue::reported_closeout::reported_claim_closeout_for(
            content.as_deref(),
            &file.display().to_string(),
            claim,
            &evidence,
        ) else {
            continue;
        };
        if closeout.requires_operator() {
            live.insert(closeout.operator_request_id.to_ascii_lowercase());
        }
    }
    Ok(live)
}

/// Every live `Reported` attempt with its closeout, in ledger order.
pub fn reported_claim_closeouts_for_content(
    file: &Path,
    content: &str,
) -> Result<
    Vec<(
        QueueClaim,
        agent_doc_queue::reported_closeout::ReportedClaimCloseout,
    )>,
> {
    let claims = claim_states_for_content(file, content)?;
    let lineage = lineage_for_reported(file, &claims);
    Ok(claims
        .into_iter()
        .filter_map(|claim| {
            let closeout =
                reported_claim_closeout_in(file, Some(content), &claim, lineage.as_ref())?;
            Some((claim, closeout))
        })
        .collect())
}

/// `#reportedcloseoutstall`: the reported closeout that keeps a closeout
/// report's continuation required, or `None` when every reported attempt is
/// closed or already waiting on its open operator request (`agent:todo`).
pub fn pending_reported_closeout_for_content(
    file: &Path,
    content: &str,
) -> Result<Option<agent_doc_queue::reported_closeout::PendingReportedCloseout>> {
    let obligations = reported_closeout_obligations_for_content(file, content)?;
    if obligations.is_empty() {
        return Ok(None);
    }
    Ok(
        agent_doc_queue::reported_closeout::pending_reported_closeout(
            &obligations,
            &agent_doc_element::todo::open_todo_ids(content),
        ),
    )
}

/// Every live `Reported` attempt as a plan obligation, classified against the
/// document's open `agent:todo` operator requests (`#questionsneverblock`).
pub fn reported_closeout_obligations_for_content(
    file: &Path,
    content: &str,
) -> Result<Vec<agent_doc_queue::reported_closeout::ReportedCloseoutObligation>> {
    let open_todo_ids = agent_doc_element::todo::open_todo_ids(content);
    Ok(reported_claim_closeouts_for_content(file, content)?
        .into_iter()
        .map(|(claim, closeout)| {
            agent_doc_queue::reported_closeout::ReportedCloseoutObligation::new(
                &claim,
                closeout,
                &open_todo_ids,
            )
        })
        .collect())
}

fn claim_assessment(claim: &QueueClaim, owner_session_state: &str) -> (&'static str, String) {
    use agent_doc_queue::queue_claim::QueueClaimState;

    if claim.replacement_pending() {
        return (
            "replacement_pending",
            "This generation was requeued and cannot be continued. Its hand-back, when recorded, remains in the queue brief.".to_string(),
        );
    }
    if claim.native_spawn_result_required() {
        return (
            if claim.native_spawn_pending == Some(true) {
                "native_spawn_pending"
            } else {
                "legacy_spawn_result_required"
            },
            if claim.native_spawn_pending == Some(true) {
                "The native spawn handoff was issued. Recover the exact worker ID from the harness and bind it with queue start."
            } else {
                "This legacy attempt predates durable reservation evidence. Recover the original harness spawn result and bind its exact worker ID with queue start."
            }
            .to_string()
                + " Use queue release --requeue --spawn-failed only with a harness receipt proving the launch did not occur.",
        );
    }
    match claim.state {
        QueueClaimState::Lost => (
            "lost",
            "The attempt expired or was abandoned; it is recovery-eligible and does not prove current work.".to_string(),
        ),
        QueueClaimState::QuotaBlocked => (
            agent_doc_queue::worker_quota::WORKER_QUOTA_EXHAUSTED_REASON,
            agent_doc_queue::worker_quota::quota_blocked_next_step("<FILE>", claim),
        ),
        QueueClaimState::Reported => (
            "reported_pending_integration",
            "The worker reported completion; coordinator integration, verification, and queue closeout are still pending. `reported_closeout` lists the exact commands, and `next_action_argv` is the first. When it is absent, settle `reported_closeout.decision` first (present `reported_closeout.operator_request_packet` when only the operator can).".to_string(),
        ),
        QueueClaimState::Claimed => (
            if owner_session_state == "ended" {
                "stale_owner_session_ended"
            } else {
                "dispatching_no_worker"
            },
            if owner_session_state == "ended" {
                "The claiming coordinator session ended and no worker is bound; nothing proves this attempt is running.".to_string()
            } else {
                "The head is reserved for dispatch, but no worker is bound; this is not evidence that a worker is running.".to_string()
            },
        ),
        QueueClaimState::Running if owner_session_state == "ended" => (
            "stale_owner_session_ended",
            "A worker was bound, but the claiming coordinator session ended; current progress is unverifiable until the claim is adopted or released.".to_string(),
        ),
        QueueClaimState::Running if owner_session_state == "unrecorded" => (
            "worker_bound_owner_unrecorded",
            "A worker dispatch is acknowledged, but coordinator-session liveness was not recorded. Agent-doc cannot observe worker progress or external jobs; use the expiry and inspect the worker before deciding whether the claim is stale.".to_string(),
        ),
        QueueClaimState::Running => (
            "worker_bound_owner_live",
            "A worker dispatch is acknowledged and the coordinator session is live. Agent-doc cannot observe worker progress or external jobs; an old claim timestamp alone does not make the claim stale.".to_string(),
        ),
    }
}

fn lost_claim_recovery(file: &Path, claim: &QueueClaim, now: u64) -> LostClaimRecovery {
    let document = shell_single_quote(&file.display().to_string());
    let item = shell_single_quote(&agent_doc_queue::queue_claim::claim_item_handle(
        &claim.item_text,
    ));
    let owner = shell_single_quote(&claim.owner);
    let closeout_command = match &claim.identity {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => format!(
            "agent-doc finalize {document} --done {}",
            shell_single_quote(id)
        ),
        agent_doc_element_queue::QueueItemIdentity::FreeText(_) => {
            format!("agent-doc finalize {document}")
        }
    };
    let worker = claim
        .worker
        .as_ref()
        .map(|binding| binding.worker_id.as_str())
        .unwrap_or("the prior worker");
    LostClaimRecovery {
        reason: if claim.is_expired(now) {
            "claim_ttl_expired"
        } else {
            "attempt_abandoned_for_requeue"
        },
        recover_completed_worker_result: format!(
            "Check {worker} for a completed result. If it completed, integrate that exact result into the current agent-doc response. For free text, include the exact `> **Queue prompt:** {}` echo. Then run `{closeout_command}`.",
            claim.item_text.trim(),
        ),
        closeout_command,
        reclaim_command: crate::queue_lineage::load(file)
            .ok()
            .is_some_and(|lineage| crate::queue_lineage::attempt_never_started(&lineage, claim))
            .then(|| format!("agent-doc queue claim {document} --item {item} --owner {owner}")),
    }
}

/// Every live queue row's work identity with the lifecycle marker an operator
/// sees on it (`"bare"` when it carries none). This is the one observer both
/// `queue claims` and claim admission read, so admission can never report a
/// projection that `queue claims` then calls `out_of_sync`
/// (`#waitingitemclaimmarker`).
pub fn visible_lifecycle_markers_for_content(
    content: &str,
) -> Result<Vec<(agent_doc_element_queue::QueueItemIdentity, String)>> {
    let components = agent_doc_element::element::parse(content)?;
    Ok(components
        .iter()
        .filter(|component| component.name == "queue")
        .flat_map(|component| {
            // An unparseable queue shows no rows, so every claim on it reads
            // `out_of_sync` (and admission fails closed); say why.
            let entries = agent_doc_queue::document_queue::parse(component.content(content))
                .unwrap_or_else(|err| {
                    eprintln!(
                        "[queue-claims] WARNING: could not parse a queue component; its rows are not observed: {err:#}"
                    );
                    Vec::new()
                });
            entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| match entry {
                    agent_doc_queue::document_queue::QueueEntry::Prompt(prompt)
                    | agent_doc_queue::document_queue::QueueEntry::Completed(prompt) => {
                        let identity =
                            agent_doc_queue::queue_claim::claim_identity_at(&entries, index)
                                .unwrap_or_else(|| {
                                    agent_doc_queue::queue_claim::claim_identity(&prompt.text)
                                });
                        Some((
                            identity,
                            agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                                .map(|marker| marker.prefix().to_string())
                                .unwrap_or_else(|| "bare".to_string()),
                        ))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect())
}

/// Whether every visible display of `claim`'s work identity carries the
/// marker its durable state projects to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleClaimProjection {
    pub expected_visible_marker: String,
    pub observed_visible_markers: Vec<String>,
    pub synchronized: bool,
}

pub fn visible_claim_projection(
    observed: &[(agent_doc_element_queue::QueueItemIdentity, String)],
    claim: &QueueClaim,
) -> VisibleClaimProjection {
    // No session probe: a freeze still counts, an unrecorded owner does not.
    visible_claim_projection_for_liveness(
        observed,
        claim,
        agent_doc_queue::queue_claim::ClaimOwnerLiveness::Unrecorded,
    )
}

/// [`visible_claim_projection`] against a known owner-session verdict
/// (`#markdrift`). A `Running` attempt whose worker is not running expects
/// `⚠️`. A `Lost` attempt still expects the composite glyph its `lost_from`
/// records (`⚠️🚧` when that was Running). Comparing `Lost` alone (`⚠️`)
/// with that composite reported a drift repair could not clear
/// (`#transientcloseout`).
pub fn visible_claim_projection_for_liveness(
    observed: &[(agent_doc_element_queue::QueueItemIdentity, String)],
    claim: &QueueClaim,
    owner: agent_doc_queue::queue_claim::ClaimOwnerLiveness,
) -> VisibleClaimProjection {
    visible_claim_projection_with_expected_marker(
        observed,
        claim,
        claim.visible_projection_for_owner(owner).prefix(),
    )
}

fn visible_claim_projection_with_expected_marker(
    observed: &[(agent_doc_element_queue::QueueItemIdentity, String)],
    claim: &QueueClaim,
    expected_marker: &str,
) -> VisibleClaimProjection {
    let observed_visible_markers = observed
        .iter()
        .filter(|(identity, _)| identity == &claim.identity)
        .map(|(_, marker)| marker.clone())
        .collect::<Vec<_>>();
    let synchronized = !observed_visible_markers.is_empty()
        && observed_visible_markers
            .iter()
            .all(|marker| marker == expected_marker);
    VisibleClaimProjection {
        expected_visible_marker: expected_marker.to_string(),
        observed_visible_markers,
        synchronized,
    }
}

/// Every live queue-head attempt, including retained lost attempts, with its
/// owner-session verdict and actionable expiry recovery.
pub fn claim_reports_for_content(file: &Path, content: &str) -> Result<Vec<ClaimReport>> {
    let observed = visible_lifecycle_markers_for_content(content)?;
    let now = claim_clock_now_secs();
    let live = live_queue_head_identities(content).unwrap_or_default();
    let context = ClaimQueueView::from_content(content);
    let claims = load_ledger_following(file, content)?
        .claims
        .into_iter()
        .filter(|claim| {
            live.contains(&claim.identity)
                || (claim.worker.is_some()
                    && context
                        .as_ref()
                        .is_some_and(|view| view.contains_context_identity(&claim.identity)))
        })
        .map(|mut claim| {
            claim.project_expiry(now);
            claim
        })
        .collect::<Vec<_>>();
    let lineage = lineage_for_reported(file, &claims);
    Ok(claims
        .into_iter()
        .map(|claim| {
            let liveness = claim_owner_liveness(file, &claim);
            let (state, reason) = match liveness {
                ClaimOwnerLiveness::Live => ("live", None),
                ClaimOwnerLiveness::Unrecorded => ("unrecorded", None),
                ClaimOwnerLiveness::Ended(reason) => ("ended", Some(reason.as_str())),
            };
            let is_context = !live.contains(&claim.identity);
            let VisibleClaimProjection {
                expected_visible_marker,
                observed_visible_markers,
                synchronized,
            } = visible_claim_projection_with_expected_marker(
                &observed,
                &claim,
                if is_context {
                    "bare"
                } else {
                    claim.visible_projection_for_owner(liveness).prefix()
                },
            );
            let (assessment, assessment_detail) = if is_context {
                (
                    "structural_context",
                    "The original prompt became queue context. Its exact worker history is retained apart from its independently executable leaves.".to_string(),
                )
            } else {
                claim_assessment(&claim, state)
            };
            let reported_closeout = if is_context {
                None
            } else {
                reported_claim_closeout_in(file, Some(content), &claim, lineage.as_ref())
            };
            let next_action_argv = if is_context {
                Some(vec![
                    "agent-doc".to_string(),
                    "queue".to_string(),
                    "lineage".to_string(),
                    file.to_string_lossy().into_owned(),
                    "--item".to_string(),
                    claim.item_text.clone(),
                    "--generation".to_string(),
                    claim.generation.to_string(),
                    "--verbose".to_string(),
                ])
            } else if synchronized {
                reported_closeout
                    .as_ref()
                    .and_then(|closeout| closeout.next_action_argv())
                    .map(<[String]>::to_vec)
            } else {
                Some(vec![
                    "agent-doc".to_string(),
                    "queue".to_string(),
                    "repair-projection".to_string(),
                    file.to_string_lossy().into_owned(),
                ])
            };
            ClaimReport {
                assessment,
                assessment_detail,
                claim_age_secs: now.saturating_sub(claim.claimed_at_secs),
                ttl_remaining_secs: claim.expires_at_secs.saturating_sub(now),
                worker_started_age_secs: claim
                    .worker
                    .as_ref()
                    .map(|worker| now.saturating_sub(worker.started_at_secs)),
                lost_recovery: (!is_context
                    && claim.state == agent_doc_queue::queue_claim::QueueClaimState::Lost)
                    .then(|| lost_claim_recovery(file, &claim, now)),
                claim,
                owner_session_state: state,
                owner_session_end_reason: reason,
                visible_projection_state: if synchronized {
                    "synchronized"
                } else {
                    "out_of_sync"
                },
                expected_visible_marker,
                observed_visible_markers,
                next_action_argv,
                reported_closeout,
                context_response: None,
            }
        })
        .collect())
}

/// The claimed heads the in-session drainability filter must skip.
///
/// A ledger that cannot be read is reported and treated as "no claims": the
/// failure direction is the pre-claim behaviour (the head stays drainable),
/// never a stranded queue.
pub fn claimed_items_for_content(file: &Path, content: &str) -> ClaimedQueueItems {
    let Ok(items) =
        crate::state_read_scope::memoized_self_steered("claimed_items", file, content, "", || {
            Ok::<_, std::convert::Infallible>(claimed_items_for_content_uncached(file, content))
        });
    items
}

fn claimed_items_for_content_uncached(file: &Path, content: &str) -> ClaimedQueueItems {
    let _guard = steer_guard(nested_claim_steer_snapshots(file, content));
    claimed_items_with_non_ledger_holds(
        file,
        content,
        ledger_claimed_items_for_content(file, content),
    )
}

/// The claimed heads an in-session writeback computation must skip.
///
/// A `Reported` claim still fences redispatch, but its worker result is now the
/// coordinator's writeback debt. Therefore only `Claimed` and `Running`
/// attempts are excluded here. Durable completion evidence and queue-level
/// holds remain excluded exactly as they are in [`claimed_items_for_content`].
/// An unreadable ledger contributes no attempt claims (the queue head remains
/// visible instead of becoming stranded).
pub fn in_flight_claimed_items_for_content(file: &Path, content: &str) -> ClaimedQueueItems {
    let Ok(items) = crate::state_read_scope::memoized_self_steered(
        "in_flight_claimed_items",
        file,
        content,
        "",
        || {
            Ok::<_, std::convert::Infallible>(in_flight_claimed_items_for_content_uncached(
                file, content,
            ))
        },
    );
    items
}

fn in_flight_claimed_items_for_content_uncached(file: &Path, content: &str) -> ClaimedQueueItems {
    use agent_doc_queue::queue_claim::QueueClaimState;

    let _guard = steer_guard(nested_claim_steer_snapshots(file, content));
    let in_flight = match active_claims_for_content(file, content) {
        Ok(claims) => ClaimedQueueItems::from_identities(
            claims
                .into_iter()
                .filter(|claim| {
                    matches!(
                        claim.state,
                        QueueClaimState::Claimed | QueueClaimState::Running
                    ) || claim.native_spawn_result_required()
                })
                .map(|claim| claim.identity),
        ),
        Err(err) => {
            eprintln!(
                "[queue-claim] WARNING: could not read queue claims for {}; treating every head as unclaimed: {err:#}",
                file.display()
            );
            ClaimedQueueItems::none()
        }
    };
    claimed_items_with_queue_holds(file, content, in_flight)
        .with_user_prompt_backlog_same_work(content)
}

fn claimed_items_with_non_ledger_holds(
    file: &Path,
    content: &str,
    claimed: ClaimedQueueItems,
) -> ClaimedQueueItems {
    let claimed = claimed.with_heads(&open_attempt_completion_holds(file, content));
    claimed_items_with_queue_holds(file, content, claimed)
}

/// Add structural queue holds that remain out of the in-session loop regardless
/// of worker lifecycle. Completion evidence is intentionally not added here:
/// it proves a worker reported and therefore creates coordinator writeback debt,
/// not in-flight worker ownership (`#reportedwritebackdebt`).
fn claimed_items_with_queue_holds(
    file: &Path,
    content: &str,
    claimed: ClaimedQueueItems,
) -> ClaimedQueueItems {
    // The queue-level subagents attribute holds heads back (cap full, or an
    // `after=` predecessor still queued). A held head is out of the in-session
    // loop exactly like a claimed one: never drained inline, never counted.
    let claimed = match crate::subagent_dispatch::queue_attr_subagent_plan(file, content) {
        Ok(Some(plan)) if !plan.held.is_empty() => claimed.with_heads(&plan.held),
        Ok(_) => claimed,
        Err(error) => {
            eprintln!(
                "[queue-claim] ERROR: subagent ownership planning failed for {}; holding every queue head: {error:#}",
                file.display()
            );
            claimed.with_heads(
                &agent_doc_queue::queue_continuation::all_executable_row_keys(content)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(_, lineage)| lineage)
                    .collect::<Vec<_>>(),
            )
        }
    };
    // `#waitingitemclaimmarker`: a refused claim admission holds its row the
    // same way until an explicit newer claim succeeds.
    // `#concatdraftinject`: a bare `agent-doc <file>` is supervisor transport,
    // not a subagent claim. A prior `admission_refused` on that identity must
    // not hide it from the supervisor drain. Subagent dispatch, the inline
    // answer path, and the Stop hook still read the unfiltered hold.
    let refused = crate::subagent_dispatch::admission_refused_heads_for_content(file, content)
        .into_iter()
        .filter(|head| !agent_doc_queue::session_trigger::is_session_trigger_prompt(head))
        .collect::<Vec<_>>();
    let claimed = if refused.is_empty() {
        claimed
    } else {
        claimed.with_heads(&refused)
    };
    // `#stageagentharness`: a row whose stage harness is refused is parked `⛔`
    // the same way until the refusal clears.
    let stage_held = crate::subagent_dispatch::stage_agent_held_heads_for_content(file, content);
    let claimed = if stage_held.is_empty() {
        claimed
    } else {
        claimed.with_heads(&stage_held)
    };
    // `#queueschedule`: a scheduled queue's closed window holds every head the
    // same way — out of the in-session loop, the supervisor drain, preflight
    // selection, and the Stop-hook continuation until a tick opens a pass.
    let schedule_held = crate::queue_schedule::schedule_held_heads(file, content);
    if schedule_held.is_empty() {
        claimed
    } else {
        claimed.with_heads(&schedule_held)
    }
}

/// `#capturegatedispatched`: the live heads of `content` a worker owns — an
/// unexpired claim whose worker started (`Running`) or reported (`Reported`,
/// awaiting integration), or a head with a binary-attested completion cell.
/// A dispatch claim no worker acknowledged (`Claimed`), a lost or expired
/// attempt, and a subagents-attribute hold are not worker ownership. An
/// unreadable ledger contributes no claims (the gate this feeds stays armed).
pub fn worker_owned_items_for_content(file: &Path, content: &str) -> ClaimedQueueItems {
    crate::state_read_scope::memoized("worker_owned_items", file, content, "", || {
        worker_owned_items_for_content_uncached(file, content)
    })
}

fn worker_owned_items_for_content_uncached(file: &Path, content: &str) -> ClaimedQueueItems {
    use agent_doc_queue::queue_claim::QueueClaimState;
    // Preflight can hand a deterministic `[#q-…]` selector to a worker before
    // the background reconciler persists that annotation. Follow the claim on
    // the same pure identity projection so the closeout capture gate observes
    // one identity on both sides of that short persistence window.
    let projected = agent_doc_queue::prompt_identity::project(
        content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let claims_for_cut = |cut: &str| {
        claim_states_for_content(file, cut).unwrap_or_else(|err| {
        eprintln!(
            "[queue-claim] WARNING: could not read queue claims for {}; treating every head as unowned: {err:#}",
            file.display()
        );
        Vec::new()
    })
    };
    // Keep both identity cuts. Pure prompt-id projection can mint a stable q-id
    // before the background reconciler persists it, but an already-running or
    // Reported plain-text claim is still authoritative during that window. If
    // we classify only the projected cut, the newly minted id hides that claim
    // and incorrectly admits its coordinator debt into the inline drain.
    let mut claims = claims_for_cut(content);
    if projected.content != content {
        claims.extend(claims_for_cut(&projected.content));
    }
    ClaimedQueueItems::from_identities(
        claims
            .into_iter()
            .filter(|claim| {
                matches!(
                    claim.state,
                    QueueClaimState::Running | QueueClaimState::Reported
                )
            })
            .map(|claim| claim.identity),
    )
    .with_heads(&open_attempt_completion_holds(file, content))
}

/// Rows whose own work has a structurally binary-attested completion cell.
///
/// The first string is the marker-stripped row (what a completion heading
/// quotes). The second is the claim key: the nest vector for a nested
/// non-tracked leaf, otherwise the same text (`#nestlistlineage`). Matching
/// the vector alone dropped `unblock the sample` under `do [#alpha]` because
/// the cell quotes the child, not `#alpha: unblock the sample`.
fn completion_evidence_rows(content: &str) -> Vec<(String, String)> {
    // A pure function of the document, read several times per admission
    // (dispatch candidates, claim holds, continuation): once per revision
    // (`#incrementalreconcile`).
    type Rows = std::sync::Arc<Vec<(String, String)>>;
    thread_local! {
        static MEMO: std::cell::RefCell<agent_doc_element::content_memo::ContentMemo<Rows>> =
            const {
                std::cell::RefCell::new(agent_doc_element::content_memo::ContentMemo::new(
                    4 * 1024,
                    4,
                    8 * 1024 * 1024,
                ))
            };
    }
    // The rows' lineages expand under an installed nested-claim steer guard,
    // so the guard's snapshots are part of the key.
    let steer = agent_doc_queue::nested_claim_steer::installed_fingerprint();
    let key = if steer.is_empty() {
        std::borrow::Cow::Borrowed(content)
    } else {
        std::borrow::Cow::Owned(format!("{steer}\u{0}{content}"))
    };
    let Ok(rows) = agent_doc_element::content_memo::memoized(&MEMO, &key, |_| {
        Ok::<_, std::convert::Infallible>(std::sync::Arc::new(completion_evidence_rows_uncached(
            content,
        )))
    });
    rows.as_ref().clone()
}

fn completion_evidence_rows_uncached(content: &str) -> Vec<(String, String)> {
    let items = agent_doc_document::subagent_completion::completion_evidence(content)
        .into_iter()
        .map(|evidence| evidence.item)
        .collect::<Vec<_>>();
    if items.is_empty() {
        return Vec::new();
    }
    let index = agent_doc_queue::queue_claim::CompletionEvidenceIndex::new(
        items.iter().map(String::as_str),
    );
    agent_doc_queue::queue_continuation::live_executable_row_keys(content)
        .unwrap_or_default()
        .into_iter()
        .filter(|(display, lineage)| {
            index.matches_row(display) || (lineage != display && index.matches_row(lineage))
        })
        .collect()
}

/// Live queue rows for which the document contains a structurally
/// binary-attested subagent completion cell. This is durable work evidence even
/// when an older claim was pruned and its generation can no longer be proven.
/// Such a row is held out of fresh dispatch/drain and projected as reconciling.
///
/// Each string is the row's own marker-stripped work, not its nest vector, so
/// a child cell still names the child.
pub fn completion_evidence_head_texts(content: &str) -> Vec<String> {
    completion_evidence_rows(content)
        .into_iter()
        .map(|(display, _)| display)
        .collect()
}

/// Claim keys for [`completion_evidence_head_texts`].
///
/// A nested non-tracked leaf is held as its nest vector, so the hold stays on
/// that row and does not cover the same leaf under another parent.
pub(crate) fn completion_evidence_hold_texts(content: &str) -> Vec<String> {
    completion_evidence_rows(content)
        .into_iter()
        .map(|(_, lineage)| lineage)
        .collect()
}

/// Completion-cell holds that still own a live attempt.
///
/// `#inboxafterclose`: a cell is the record of the attempt that wrote it.
/// Once that attempt's release receipt is closed (or cancelled), the cell
/// does not own a later live row with the same text. haiven-docs pull 122
/// re-queued `📥 #address |> #adversarial | #push` after the published
/// attempt. The cell matched the nest vector, so dispatch held the row,
/// while projection matched only the visible leaf and left `📥`. The row
/// was never claimed. A cell with no receipt yet, or an open receipt, still
/// holds: that attempt is unintegrated. A receipt ledger that cannot be
/// read keeps every cell hold.
pub(crate) fn open_attempt_completion_holds(file: &Path, content: &str) -> Vec<String> {
    retain_open_attempt_completion_holds(file, completion_evidence_hold_texts(content))
}

/// Drop holds whose only receipts are closed or cancelled (`#inboxafterclose`).
///
/// A hold with no receipt stays. An unreadable receipt ledger stays whole.
/// A generated `[#q-…]` or `⟦effect:N⟧` stamped after the receipt was stored
/// is still that attempt: the cell match ignores those annotations.
pub(crate) fn retain_open_attempt_completion_holds(file: &Path, holds: Vec<String>) -> Vec<String> {
    if holds.is_empty() {
        return holds;
    }
    let Ok(receipts) = crate::claim_release_receipt::load(file) else {
        return holds;
    };
    if receipts.receipts.is_empty() {
        return holds;
    }
    let claims = load_ledger(file).unwrap_or_default();
    holds
        .into_iter()
        .filter(|head| {
            let related = receipts
                .receipts
                .iter()
                .filter(|receipt| receipt_matches_completion_hold(receipt, head));
            let mut saw = false;
            let mut open = false;
            for receipt in related {
                saw = true;
                let cancelled = claims.cancellations.iter().any(|cancelled| {
                    cancelled.cancels_attempt(&receipt.identity, receipt.generation)
                });
                if !receipt.attempt_closed() && !cancelled {
                    open = true;
                    break;
                }
            }
            !saw || open
        })
        .collect()
}

/// Whether `receipt` is the attempt that wrote a completion hold for `head`.
///
/// Exact claim identity still matches. So does the occurrence-stripped work
/// `completion_evidence_matches_row` uses, so a stamp after release does not
/// hide a closed receipt.
fn receipt_matches_completion_hold(
    receipt: &agent_doc_queue::claim_release_receipt::ClaimReleaseReceipt,
    head: &str,
) -> bool {
    let identity = agent_doc_queue::queue_claim::claim_identity(head);
    if receipt.identity == identity
        || agent_doc_queue::queue_claim::claim_identity(&receipt.item_text) == identity
    {
        return true;
    }
    let head_work = agent_doc_queue::queue_claim::claim_identity(
        &agent_doc_queue::queue_claim::completion_row_without_occurrence_annotations(head),
    );
    head_work == receipt.identity
        || head_work
            == agent_doc_queue::queue_claim::claim_identity(
                &agent_doc_queue::queue_claim::completion_row_without_occurrence_annotations(
                    &receipt.item_text,
                ),
            )
}

/// Live queue-head texts of `content` held by an active worker claim
/// (`#deferstrike`). A claimed head is owned by its worker, not by the cycle
/// that happens to see it: the selected-free-text evidence gate must not demand
/// an answer for it, and `#ftstrike` must not strike it. An unreadable ledger
/// is reported and treated as "no claims" (the pre-claim behaviour).
pub fn claimed_live_head_texts_for_content(file: &Path, content: &str) -> Vec<String> {
    match load_ledger(file) {
        Ok(ledger) => ledger.claimed_live_head_texts(now_secs(), content),
        Err(err) => {
            eprintln!(
                "[queue-claim] WARNING: could not read queue claims for {}; treating every head as unclaimed: {err:#}",
                file.display()
            );
            Vec::new()
        }
    }
}

/// Live queue-head texts that still match a durable claim attempt, including
/// attempts whose ownership TTL has expired. This is completion authority, not
/// dispatch ownership: closeout uses it only together with an exact,
/// materialized queue-prompt echo so a long-running coordinator can retire the
/// work its worker completed without keeping an expired claim live.
pub fn claim_attempt_head_texts_for_content(file: &Path, content: &str) -> Vec<String> {
    match load_ledger_following(file, content) {
        Ok(ledger) if ledger.claims.is_empty() => Vec::new(),
        Ok(ledger) => {
            let _guard = steer_guard(snapshots_from_ledger(&ledger));
            let attempts = ClaimedQueueItems::from_identities(
                ledger.claims.iter().map(|claim| claim.identity.clone()),
            );
            live_queue_head_texts(content)
                .unwrap_or_default()
                .into_iter()
                .filter(|head| attempts.claims(head))
                .collect()
        }
        Err(err) => {
            eprintln!(
                "[queue-claim] WARNING: could not read queue claim attempts for {}; treating every head as without attempt authority: {err:#}",
                file.display()
            );
            Vec::new()
        }
    }
}

/// Only the worker claims recorded in the ledger, without heads the queue
/// subagents attribute holds back.
pub fn ledger_claimed_items_for_content(file: &Path, content: &str) -> ClaimedQueueItems {
    let Ok(items) = crate::state_read_scope::memoized_self_steered(
        "ledger_claimed_items",
        file,
        content,
        "",
        || {
            Ok::<_, std::convert::Infallible>(ledger_claimed_items_for_content_uncached(
                file, content,
            ))
        },
    );
    items
}

fn ledger_claimed_items_for_content_uncached(file: &Path, content: &str) -> ClaimedQueueItems {
    match load_ledger_following(file, content) {
        Ok(ledger) if ledger.claims.is_empty() => ClaimedQueueItems::none(),
        Ok(ledger) => {
            let _guard = steer_guard(snapshots_from_ledger(&ledger));
            let live = live_queue_head_identities(content);
            ledger
                .claimed_items(now_secs(), live.as_ref())
                .with_user_prompt_backlog_same_work(content)
                .with_reconcile_children(content)
        }
        Err(err) => {
            eprintln!(
                "[queue-claim] WARNING: could not read queue claims for {}; treating every head as unclaimed: {err:#}",
                file.display()
            );
            ClaimedQueueItems::none()
        }
    }
}

/// Where `prune_closed_claims` may judge that a claimed row closed
/// (`#claimpruneauthority`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimClosureAuthority {
    /// No editor owns the document: the caller's closeout content is the
    /// authority (it may be ahead of disk, never behind it).
    CallerContent,
    /// An editor owns the document and this is its current, unquarantined
    /// CRDT text. A row closed only if it is absent here too.
    Current(String),
    /// No proof is available now (a retained projection is still pending,
    /// the editor's replica is missing or mid-sync, a live replica is
    /// quarantined, or the read failed). Closure waits for the next prune;
    /// expiry still applies.
    Deferred(&'static str),
}

/// Resolve [`ClaimClosureAuthority`] for `file` now.
pub fn claim_closure_authority(file: &Path) -> ClaimClosureAuthority {
    match crate::claim_release_receipt::terminal_projection_pending(file) {
        Ok(false) => {}
        Ok(true) => return ClaimClosureAuthority::Deferred("retained_projection_pending"),
        Err(_) => return ClaimClosureAuthority::Deferred("projection_unreadable"),
    }
    match agent_doc_controller_io::project_controller::current_text_via_controller_model_read_for_doc(
        file,
        "queue_claim_prune",
    ) {
        Ok(None) | Ok(Some(agent_doc_crdt_relay_io::CurrentText::Detached)) => {
            ClaimClosureAuthority::CallerContent
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current {
            text,
            quarantined_replicas: 0,
            ..
        })) => ClaimClosureAuthority::Current(text),
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { .. })) => {
            ClaimClosureAuthority::Deferred("quarantined_replica")
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica)) => {
            ClaimClosureAuthority::Deferred("editor_replica_missing")
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::EditorSyncPending)) => {
            ClaimClosureAuthority::Deferred("editor_sync_pending")
        }
        Err(_) => ClaimClosureAuthority::Deferred("current_text_unavailable"),
    }
}

/// Durably drop expired claims and claims whose item has closed. Called at
/// closeout reconciliation, where a consumed head ends its claim.
///
/// `#claimpruneauthority`: closure is proven against the authoritative
/// current text, never a stale cut. A caller's content (or the raw disk read
/// closeout reconciliation does) can lag the editor's CRDT text while
/// retained status/recap writes await delivery; on 2026-11-24 that pruned a
/// live worker's claim (`subagent:pflag`, cause=closed) whose row was still
/// running. The authority is consulted only when some claim would close.
pub fn prune_closed_claims(file: &Path, content: &str) -> Result<usize> {
    let ledger = load_ledger(file)?;
    if ledger.claims.is_empty() {
        return Ok(0);
    }
    let live = live_queue_head_identities(content);
    let closes_some = live.as_ref().is_some_and(|live| {
        ledger
            .claims
            .iter()
            .any(|claim| !live.contains(&claim.identity))
    });
    let authority = if closes_some {
        claim_closure_authority(file)
    } else {
        ClaimClosureAuthority::CallerContent
    };
    prune_closed_claims_under(file, content, &authority)
}

/// [`prune_closed_claims`] with an already-resolved closure authority.
pub fn prune_closed_claims_under(
    file: &Path,
    content: &str,
    authority: &ClaimClosureAuthority,
) -> Result<usize> {
    if load_ledger(file)?.claims.is_empty() {
        return Ok(0);
    }
    let _guard = steer_guard(nested_claim_steer_snapshots(file, content));
    let mut live = live_queue_head_identities(content);
    match authority {
        ClaimClosureAuthority::CallerContent => {}
        ClaimClosureAuthority::Current(text) => match live_queue_head_identities(text) {
            Some(current) => {
                if let Some(live) = &mut live {
                    live.extend(current);
                }
            }
            None => live = None,
        },
        ClaimClosureAuthority::Deferred(reason) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_claim_prune_closure_deferred reason={reason} (#claimpruneauthority)"
                ),
            );
            live = None;
        }
    }
    let heads = ClaimQueueView::from_content(content);
    let now = now_secs();
    let pruned = mutate_ledger(file, |ledger| {
        // Follow against the closeout's content (the disk read inside
        // `mutate_ledger` may lag it) before closure is judged.
        if let Some(heads) = &heads {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
            if let Some(live) = &mut live {
                // Gaining children ends dispatch ownership. The original
                // worker can still report against its retained attempt.
                live.extend(
                    ledger
                        .claims
                        .iter()
                        .filter(|claim| {
                            claim.worker.is_some()
                                && heads.contains_context_identity(&claim.identity)
                        })
                        .map(|claim| claim.identity.clone()),
                );
            }
        }
        Ok(ledger.prune_detailed(now, live.as_ref()))
    })?;
    // `#claimfollowedit`: name every closure and every active->lost transition,
    // so expiry is visible without pretending the attempt record disappeared.
    for (claim, cause) in &pruned {
        let event = match cause {
            agent_doc_queue::queue_claim::ClaimPruneCause::Expired => {
                "queue_claim_state state=lost"
            }
            agent_doc_queue::queue_claim::ClaimPruneCause::Closed => "queue_claim_pruned",
        };
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{event} owner={} generation={} cause={} item_bytes={} followed_edits={}",
                claim.owner,
                claim.generation,
                cause.as_str(),
                claim.item_text.trim().len(),
                claim.followed_from.len()
            ),
        );
    }
    if !pruned.is_empty() {
        agent_doc_ops_log_io::log_op(file, &format!("queue_claim_prune pruned={}", pruned.len()));
    }
    Ok(pruned.len())
}

/// Durably end the finished attempts of the rows a strike closed
/// (`#strikeretires`), at the strike's own mutation boundary rather than at
/// the next closeout prune. `struck_heads` are the rows the strike successor
/// `after` struck ([`heads_struck_by_successor`]); each is keyed by its work
/// identity, the row text after its attempt projection prefix
/// ([`strip_attempt_projection_prefix`]). A `Reported` or `Lost` attempt
/// ends; a dispatching or running attempt, or one whose identity still has a
/// live row in `after` (a mirror copy, a duplicate), stays. Lineage keeps the
/// generation floor, so a re-added identical row still claims a fresh
/// generation. Call this only after the strike successor was accepted, so a
/// failed write never ends the claim of a still-live row.
///
/// [`heads_struck_by_successor`]: agent_doc_queue::queue_consume::heads_struck_by_successor
/// [`strip_attempt_projection_prefix`]: agent_doc_element_queue::strip_attempt_projection_prefix
pub fn retire_struck_claims(
    file: &Path,
    struck_heads: &[String],
    after: &str,
    source: &str,
) -> Result<Vec<QueueClaim>> {
    if struck_heads.is_empty() || load_ledger(file)?.claims.is_empty() {
        return Ok(Vec::new());
    }
    let struck = struck_heads
        .iter()
        .map(|head| {
            claim_identity(agent_doc_element_queue::strip_attempt_projection_prefix(
                head,
            ))
        })
        .collect::<std::collections::HashSet<_>>();
    let live = agent_doc_queue::queue_consume::live_work_identities(after);
    let heads = ClaimQueueView::from_content(after);
    let now = now_secs();
    let retired = mutate_ledger(file, |ledger| {
        // Follow against the strike successor (the disk read inside
        // `mutate_ledger` may lag it) before the struck rows are judged.
        if let Some(heads) = &heads {
            log_followed(file, &ledger.follow_edits_in_view(now, heads));
        }
        Ok(ledger.retire_struck(now, &struck, &live))
    })?;
    for claim in &retired {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_claim_retired_on_strike owner={} generation={} state={:?} source={source} item_bytes={} (#strikeretires)",
                claim.owner,
                claim.generation,
                claim.state,
                claim.item_text.trim().len(),
            ),
        );
    }
    Ok(retired)
}

/// End one exact Reported attempt after its generated lifecycle projection was
/// reaped while the tracked parent remains open (`#nestedechostrike`).
///
/// Ordinary row strikes retire by work identity. A waiting-tree projection has
/// its own subagent identity, so striking only that child cannot match the
/// parent claim. The acknowledgement guard has already proved this exact
/// owner/generation is Reported; retire it directly and keep all other attempts.
pub fn retire_exact_reported_attempt(
    file: &Path,
    target_id: &str,
    owner: &str,
    generation: u64,
    source: &str,
) -> Result<bool> {
    let identity = agent_doc_queue::queue_claim::claim_identity(&format!("do [#{target_id}]"));
    retire_exact_reported_attempt_for_identity(file, &identity, owner, generation, source)
}

/// [`retire_exact_reported_attempt`] for a row addressed by its claim
/// identity rather than a directive id: the exact-text strike `queue consume
/// --ack-text <row> --ack-owner <owner#gen>` (`#acktextreceiptclose`).
pub fn retire_exact_reported_attempt_for_identity(
    file: &Path,
    identity: &agent_doc_element_queue::QueueItemIdentity,
    owner: &str,
    generation: u64,
    source: &str,
) -> Result<bool> {
    let retired = mutate_ledger(file, |ledger| {
        let Some(index) = ledger.claims.iter().position(|claim| {
            claim.identity == *identity && claim.owner == owner && claim.generation == generation
        }) else {
            return Ok(None);
        };
        if ledger.claims[index].state != agent_doc_queue::queue_claim::QueueClaimState::Reported {
            bail!(
                "refusing to retire non-reported attempt owner={owner} generation={generation} state={:?}",
                ledger.claims[index].state
            );
        }
        Ok(Some(ledger.claims.remove(index)))
    })?;
    let Some(claim) = retired else {
        return Ok(false);
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_claim_exact_reported_retired owner={} generation={} source={source} item_bytes={} (#nestedechostrike #strikeretires)",
            claim.owner,
            claim.generation,
            claim.item_text.trim().len(),
        ),
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_queue::queue_continuation::live_queue_head_rows;

    /// `#ftquotedid`: a row quoting the `[operator-verify]` tag inside inline
    /// code is not refused as an operator-owned row; one carrying it is.
    #[test]
    fn a_row_quoting_the_operator_verify_tag_in_code_is_claimable() {
        let quoting = "fix: a row that quotes a `[operator-verify]` token inside a code span is misread. #spec-test-build-install-commit-push";
        let file = Path::new("tasks/bugs.md");
        refuse_operator_owned_row(file, quoting).expect("a quoted tag is not the row's own");
        let tagged = format!("{quoting} [operator-verify]");
        let refused = refuse_operator_owned_row(file, &tagged)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("no operator verdict"), "{refused}");
        // GH #529 (`#operatorverifystrike`): the refusal keeps the row off a
        // worker, but names the agent's own strike once the action is done.
        assert!(
            refused.contains(
                "strike the row yourself with `agent-doc queue consume tasks/bugs.md --ack-text"
            ),
            "{refused}"
        );
        assert!(!refused.contains("Leave it for the operator"), "{refused}");
    }

    #[test]
    fn an_abandoned_lost_running_claim_expects_the_lost_running_glyph() {
        use agent_doc_queue::queue_claim::{
            ABANDONED_REQUEUE_REASON, QueueClaimLedger, QueueClaimState, QueueWorkerBinding,
            QueueWorkerFreeze,
        };
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("adversarial review", "subagent:lostretry", 1_000, 3_600);
        let claim = &mut ledger.claims[0];
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "01a1c758".to_string(),
            started_at_secs: 1_000,
        });
        claim.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 1_100,
            reason: ABANDONED_REQUEUE_REASON.to_string(),
            abandoned: true,
        });
        claim.mark_lost();
        let observed = vec![(claim.identity.clone(), "⚠️🚧".to_string())];
        let visible = visible_claim_projection(&observed, claim);
        assert_eq!(visible.expected_visible_marker, "⚠️🚧");
        assert!(visible.synchronized);
        assert_ne!(
            claim.state.projection_marker().prefix(),
            visible.expected_visible_marker
        );
    }

    fn write_doc(root: &Path, prompts: &[&str]) -> PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("task.md");
        let queue: String = prompts.iter().map(|p| format!("- {p}\n")).collect();
        std::fs::write(
            &doc,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        doc
    }

    /// `#waitingitemclaimmarker` `#concatdraftinject`: a bare session trigger
    /// whose newest lineage generation ended `admission_refused` stays the
    /// supervisor drain head. Ordinary refused work stays held, and subagent
    /// dispatch still holds the trigger.
    #[test]
    fn admission_refused_session_trigger_stays_supervisor_visible() {
        let dir = tempfile::tempdir().unwrap();
        let trigger = "📌 agent-doc /tmp/sdk-dev.md";
        let work = "fix the parser";
        let file = write_doc(dir.path(), &[trigger, work]);
        let content = std::fs::read_to_string(&file).unwrap();
        for (item, owner) in [(trigger, "subagent:trigger"), (work, "subagent:work")] {
            let (_, claim) = claim(&file, item, owner, 600).unwrap();
            rollback_unstarted_admission(&file, &claim, None).unwrap();
            crate::queue_lineage::record_admission_refused(
                &file,
                &claim,
                crate::queue_cmd::CLAIM_PROJECTION_UNREPRESENTABLE,
            )
            .unwrap();
        }
        assert!(load_ledger(&file).unwrap().claims.is_empty());
        let refused =
            crate::subagent_dispatch::admission_refused_heads_for_content(&file, &content);
        assert!(
            refused
                .iter()
                .any(|head| agent_doc_queue::session_trigger::is_session_trigger_prompt(head)),
            "{refused:?}"
        );
        assert!(
            refused.iter().any(|head| head.contains(work)),
            "{refused:?}"
        );
        let claimed = claimed_items_for_content(&file, &content);
        assert!(
            !claimed.claims(trigger),
            "a refused session trigger stays on the supervisor head"
        );
        assert!(claimed.claims(work), "ordinary refused work stays held");
        let head =
            agent_doc_queue::queue_continuation::live_drainable_continuation_head_excluding_claimed(
                &content,
                agent_doc_queue::queue_continuation::DrainScope::Supervisor,
                &claimed,
            );
        assert_eq!(head.as_deref(), Some(trigger));
        let loop_head =
            agent_doc_queue::queue_continuation::live_drainable_continuation_head_excluding_claimed(
                &content,
                agent_doc_queue::queue_continuation::DrainScope::InSessionLoop,
                &claimed,
            );
        assert_eq!(loop_head, None);
        let out_of_loop = crate::subagent_dispatch::out_of_loop_items_for_content(&file, &content);
        assert!(out_of_loop.claims(trigger));
        assert!(out_of_loop.claims(work));
    }

    /// `#pipeprompt` stage heartbeat: a ` |` statement head is claimed by
    /// its row text, `--stage` records on the exact attempt, a stale
    /// generation is refused, and projection paints from the ledger.
    #[test]
    fn a_statement_stage_heartbeat_records_on_the_exact_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_doc(
            dir.path(),
            &["Collect the issues |\n  - group them |\n    - draft"],
        );
        let (_, claim) = claim(&file, "Collect the issues |", "subagent:pipe", 7200).unwrap();
        start_attempt(
            &file,
            "Collect the issues |",
            "subagent:pipe",
            "worker:pipe",
            7200,
            claim.generation,
        )
        .unwrap();
        let refreshed = refresh_attempt(
            &file,
            "Collect the issues",
            "subagent:pipe",
            7200,
            Some(claim.generation),
        )
        .unwrap();
        assert_eq!(refreshed.stage, None);
        let staged = record_stage(&file, &refreshed, 3).unwrap();
        assert_eq!(staged.stage, Some(3));
        let ledger = load_ledger(&file).unwrap();
        assert_eq!(ledger.claims[0].stage, Some(3));
        assert!(record_stage(&file, &refreshed, 0).is_err());
        let mut stale = refreshed.clone();
        stale.generation += 1;
        assert!(record_stage(&file, &stale, 2).is_err());

        let painted_head = format!(
            "- 🚧 [#subagent:pipe#{}] Collect the issues |\n  - group them |\n    - draft\n",
            claim.generation
        );
        let content = format!("<!-- agent:queue go -->\n{painted_head}<!-- /agent:queue -->\n");
        let projected = agent_doc_queue::queue_mirror_projection::project_statement_stages(
            &content,
            &ledger.claims,
        )
        .unwrap()
        .expect("stage 3 paints");
        assert!(
            projected.contains("  - ✅ group them |\n    - ▶️ draft\n"),
            "{projected}"
        );
    }

    fn subagents_doc(root: &Path, prompts: &[&str]) -> PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("task.md");
        let queue: String = prompts
            .iter()
            .map(|prompt| format!("- {prompt}\n"))
            .collect();
        std::fs::write(
            &doc,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n<!-- agent:queue subagents go -->\n{queue}<!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        doc
    }

    #[test]
    fn native_spawn_uses_live_claim_identity_before_editor_save() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let item = "Describe the sample";
        let annotated = "Describe the sample [#q-aaaaaaaaaaaa]";
        let doc = subagents_doc(dir.path(), &[item]);
        let disk_text = std::fs::read_to_string(&doc)?;
        let live_text = disk_text.replace(item, annotated);
        let view = ClaimQueueView::from_content(&live_text).unwrap();
        let (_, original) = claim(&doc, item, "subagent:sample", 60)?;
        let live = load_ledger_following(&doc, &live_text)?;
        let current = live.resolve_selector(annotated)?.unwrap();

        assert_ne!(current.identity, original.identity);
        assert_eq!(current.generation, original.generation);
        // `#spawnreservetext`: the pre-id claim object names the same row,
        // owner and generation, so it reserves, and the attempt reserves once.
        assert!(reserve_native_spawn_in_view(
            &doc, &original, annotated, &view
        )?);
        assert!(!reserve_native_spawn_in_view(
            &doc, current, annotated, &view
        )?);

        let durable = load_ledger(&doc)?;
        let reserved = durable.resolve_selector(annotated)?.unwrap();
        assert_eq!(reserved.native_spawn_pending, Some(true));
        assert_eq!(reserved.identity, current.identity);
        assert_eq!(std::fs::read_to_string(&doc)?, disk_text);
        Ok(())
    }

    fn nested_subagents_doc(root: &Path, child: &str) -> PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("task.md");
        std::fs::write(
            &doc,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n<!-- agent:queue subagents go -->\n\
- Publish the commit policy\n  - {child}\n\
<!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        doc
    }

    /// `#spawnreservetext`: a claim taken seconds earlier still reserves when
    /// re-resolution returns a different raw string for that same attempt.
    /// `queue start` already accepts the head. A different row still refuses
    /// with `native spawn claim changed before reservation`.
    #[test]
    fn reserve_native_spawn_accepts_a_reresolved_same_attempt() -> Result<()> {
        let leaf = "If we switch to partial commits, keep both commits [#q-b0e6af2545da]";
        let cased = "If we Switch to partial commits, keep both commits [#q-b0e6af2545da]";
        let owner = "subagent:commit-policy";

        let dir = tempfile::tempdir()?;
        let file = nested_subagents_doc(dir.path(), leaf);
        let (_, taken) = claim(&file, "[#q-b0e6af2545da]", owner, 60)?;
        assert!(
            taken.item_text.contains("If we switch"),
            "claim stores the nest vector, got {}",
            taken.item_text
        );
        let rewritten = std::fs::read_to_string(&file)?.replace(leaf, cased);
        std::fs::write(&file, rewritten)?;
        let (target, _) =
            resolve_live_claim_target(&file, &taken.item_text, "queue_spawn_reserve")?;
        assert_ne!(
            target, taken.item_text,
            "re-resolution must return a different raw head"
        );
        assert_eq!(claim_identity(&target), taken.identity);
        assert!(
            reserve_native_spawn(&file, &taken)?,
            "the claim just created must reserve"
        );
        let reserved = load_ledger(&file)?
            .claims
            .into_iter()
            .find(|stored| stored.generation == taken.generation)
            .expect("reserved claim");
        assert_eq!(reserved.native_spawn_pending, Some(true));
        assert_eq!(reserved.owner, owner);
        assert_eq!(reserved.state, QueueClaimState::Claimed);
        assert!(reserved.worker.is_none());

        let start_dir = tempfile::tempdir()?;
        let start_file = nested_subagents_doc(start_dir.path(), leaf);
        let (_, start_claim) = claim(&start_file, "[#q-b0e6af2545da]", owner, 60)?;
        std::fs::write(
            &start_file,
            std::fs::read_to_string(&start_file)?.replace(leaf, cased),
        )?;
        let started = start_attempt(
            &start_file,
            &start_claim.item_text,
            owner,
            "worker:commit-policy",
            60,
            start_claim.generation,
        )?;
        assert_eq!(started.generation, start_claim.generation);
        assert_eq!(started.owner, owner);

        let edited_dir = tempfile::tempdir()?;
        let original_row = "describe the sample widget carefully";
        let edited_row = "describe the sample widget carefully today";
        let edited_file = subagents_doc(edited_dir.path(), &[original_row]);
        let (_, edited_claim) = claim(&edited_file, original_row, "subagent:sample", 60)?;
        std::fs::write(
            &edited_file,
            std::fs::read_to_string(&edited_file)?.replace(original_row, edited_row),
        )?;
        let (edited_target, _) = resolve_live_claim_target(
            &edited_file,
            &edited_claim.item_text,
            "queue_spawn_reserve",
        )?;
        assert_ne!(edited_target, edited_claim.item_text);
        assert_eq!(edited_target, edited_row);
        let started_edit = start_attempt(
            &edited_file,
            &edited_claim.item_text,
            "subagent:sample",
            "worker:edited",
            60,
            edited_claim.generation,
        )?;
        assert_eq!(started_edit.generation, edited_claim.generation);
        // A second document: reserve must accept the same anchored edit start just bound.
        let reserve_edit_dir = tempfile::tempdir()?;
        let reserve_edit = subagents_doc(reserve_edit_dir.path(), &[original_row]);
        let (_, reserve_edit_claim) = claim(&reserve_edit, original_row, "subagent:sample", 60)?;
        std::fs::write(
            &reserve_edit,
            std::fs::read_to_string(&reserve_edit)?.replace(original_row, edited_row),
        )?;
        assert!(
            reserve_native_spawn(&reserve_edit, &reserve_edit_claim)?,
            "an anchored in-place edit is the same attempt queue start accepts"
        );

        let other_dir = tempfile::tempdir()?;
        let other_file = other_dir.path().join("task.md");
        std::fs::create_dir_all(other_dir.path().join(".agent-doc"))?;
        let claimed_queue = format!(
            "<!-- agent:queue id=claimed subagents go -->\n- {original_row}\n<!-- /agent:queue -->\n"
        );
        let other_queue = "<!-- agent:queue id=other subagents go -->\n- keep this other queue row stable\n<!-- /agent:queue -->\n";
        std::fs::write(
            &other_file,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n{claimed_queue}{other_queue}"
            ),
        )?;
        let (_, other_claim) = claim(&other_file, original_row, "subagent:sample", 60)?;
        let moved = format!(
            "<!-- agent:queue id=claimed subagents go -->\n- ship the unrelated release notes\n<!-- /agent:queue -->\n\
<!-- agent:queue id=other subagents go -->\n- {edited_row}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(
            &other_file,
            format!("---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n{moved}"),
        )?;
        let (other_target, _) =
            resolve_live_claim_target(&other_file, &other_claim.item_text, "queue_spawn_reserve")?;
        assert_ne!(other_target, other_claim.item_text);
        assert_ne!(claim_identity(&other_target), other_claim.identity);
        assert!(!same_claim_row(&other_target, &other_claim.item_text));
        let refused = reserve_native_spawn(&other_file, &other_claim)
            .expect_err("a different row must not reserve")
            .to_string();
        assert!(
            refused.contains("native spawn claim changed before reservation"),
            "{refused}"
        );
        let start_refused = start_attempt(
            &other_file,
            &other_claim.item_text,
            "subagent:sample",
            "worker:other",
            60,
            other_claim.generation,
        );
        assert!(
            start_refused.is_err(),
            "queue start also refuses the different row: {start_refused:?}"
        );

        let id_dir = tempfile::tempdir()?;
        let bare = "Describe the sample widget carefully";
        let admitted = "Describe the sample widget carefully [#q-bbbbbbbbbbbb]";
        let id_file = subagents_doc(id_dir.path(), &[bare]);
        let (_, id_claim) = claim(&id_file, bare, "subagent:sample", 60)?;
        std::fs::write(
            &id_file,
            std::fs::read_to_string(&id_file)?.replace(bare, admitted),
        )?;
        let (id_target, _) =
            resolve_live_claim_target(&id_file, &id_claim.item_text, "queue_spawn_reserve")?;
        assert_ne!(id_target, id_claim.item_text);
        assert!(same_claim_row(&id_target, &id_claim.item_text));
        assert!(
            reserve_native_spawn(&id_file, &id_claim)?,
            "a row that gained its generated id is the same attempt"
        );
        let id_reserved = load_ledger(&id_file)?
            .claims
            .into_iter()
            .find(|stored| stored.generation == id_claim.generation)
            .expect("id-gain claim");
        assert_eq!(id_reserved.native_spawn_pending, Some(true));
        assert_eq!(id_reserved.owner, "subagent:sample");
        Ok(())
    }

    thread_local! {
        /// The live editor text [`editor_authority_text`] answers with on this
        /// thread, standing in for the controller read of an unsaved buffer.
        static UNSAVED_EDITOR: std::cell::RefCell<Option<(PathBuf, String)>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn unsaved_editor_text(file: &Path) -> Option<String> {
        UNSAVED_EDITOR.with_borrow(|editor| {
            editor
                .as_ref()
                .filter(|(open, _)| open == file)
                .map(|(_, text)| text.clone())
        })
    }

    /// An editor holding `file` with unsaved text; detaches on drop.
    struct UnsavedEditor(PathBuf);

    impl UnsavedEditor {
        fn open(file: &Path, text: String) -> Self {
            let editor = Self(file.to_path_buf());
            editor.edit(text);
            editor
        }

        fn edit(&self, text: String) {
            UNSAVED_EDITOR.set(Some((self.0.clone(), text)));
        }
    }

    impl Drop for UnsavedEditor {
        fn drop(&mut self) {
            UNSAVED_EDITOR.set(None);
        }
    }

    const UNSAVED_ROW: &str = "Describe the sample widget";
    const UNSAVED_ROW_WITH_ID: &str = "Describe the sample widget [#q-aaaaaaaaaaaa]";

    /// A nested row whose generated id is in the editor but not on disk,
    /// claimed from the editor text, then re-keyed by a ledger write that read
    /// disk. Returns the claim as `queue claim` printed it and as stored now.
    fn claim_nested_row_with_unsaved_id(
        root: &Path,
    ) -> Result<(PathBuf, UnsavedEditor, QueueClaim, QueueClaim)> {
        let file = nested_subagents_doc(root, UNSAVED_ROW);
        let disk = std::fs::read_to_string(&file)?;
        let editor = UnsavedEditor::open(&file, disk.replace(UNSAVED_ROW, UNSAVED_ROW_WITH_ID));
        let (_, taken) = claim(&file, "[#q-aaaaaaaaaaaa]", "subagent:sample", 60)?;
        assert_eq!(
            taken.item_text,
            format!("Publish the commit policy: {UNSAVED_ROW_WITH_ID}")
        );
        // Any maintenance write follows the older file on disk.
        reconcile_completion_evidence(&file, &disk)?;
        let stored = only_claim(&file)?;
        assert_eq!(
            stored.item_text,
            format!("Publish the commit policy: {UNSAVED_ROW}"),
            "the regression requires the stored claim to have lost the id"
        );
        assert_eq!(std::fs::read_to_string(&file)?, disk);
        Ok((file, editor, taken, stored))
    }

    fn only_claim(file: &Path) -> Result<QueueClaim> {
        let mut claims = load_ledger(file)?.claims;
        assert_eq!(claims.len(), 1, "{claims:?}");
        Ok(claims.remove(0))
    }

    /// `#spawnreservetext` (agent-doc-bugs.md, 2026-12-26 07:14Z): right after
    /// a claim, a ledger write that read disk re-keyed it to the row's id-less
    /// text (`queue_claim_followed_edit previous_bytes=138 current_bytes=120`)
    /// while the editor already held the id. The coordinator's reservation then
    /// refused its own claim and no worker could launch.
    #[test]
    fn reserve_native_spawn_accepts_a_nested_id_in_the_editor_but_not_on_disk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (file, _editor, taken, stored) = claim_nested_row_with_unsaved_id(dir.path())?;

        // The same lookup `queue brief --reserve-spawn` makes.
        let authorization =
            crate::subagent_dispatch::subagent_authorization_for_item(&file, "[#q-aaaaaaaaaaaa]")?;
        let ledger = load_ledger(&file)?;
        let current = ledger
            .resolve_selector(&authorization.item)?
            .expect("the brief's row names the claim");
        assert!(reserve_native_spawn(&file, current)?);

        let reserved = only_claim(&file)?;
        assert_eq!(reserved.item_text, taken.item_text);
        assert_eq!(reserved.owner, taken.owner);
        assert_eq!(reserved.generation, taken.generation);
        assert_eq!(reserved.native_spawn_pending, Some(true));
        // One attempt still gets one spawn, whichever text form asks.
        assert!(!reserve_native_spawn(&file, &stored)?);
        assert!(!reserve_native_spawn(&file, &taken)?);
        Ok(())
    }

    /// `#spawnreservetext`: accepting a text difference never accepts another
    /// owner, another generation, or a row that became different work.
    #[test]
    fn reserve_native_spawn_refuses_different_work_or_a_different_attempt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (file, editor, taken, stored) = claim_nested_row_with_unsaved_id(dir.path())?;

        for claim in [&taken, &stored] {
            let mut other_owner = claim.clone();
            other_owner.owner = "subagent:other".to_string();
            let mut other_generation = claim.clone();
            other_generation.generation += 1;
            for stale in [other_owner, other_generation] {
                let error = reserve_native_spawn(&file, &stale).unwrap_err().to_string();
                assert!(
                    error.contains("native spawn claim changed before reservation"),
                    "{error}"
                );
            }
        }

        let disk = std::fs::read_to_string(&file)?;
        for replacement in [
            "Rotate the staging certificates",
            "Rotate the staging certificates [#q-bbbbbbbbbbbb]",
        ] {
            editor.edit(disk.replace(UNSAVED_ROW, replacement));
            for claim in [&taken, &stored] {
                assert!(
                    reserve_native_spawn(&file, claim).is_err(),
                    "{replacement:?} is not the claimed row {:?}",
                    claim.item_text
                );
            }
            assert_ne!(only_claim(&file)?.native_spawn_pending, Some(true));
        }

        // The same words under another id are another occurrence.
        editor.edit(disk.replace(UNSAVED_ROW, "Describe the sample widget [#q-bbbbbbbbbbbb]"));
        assert!(reserve_native_spawn(&file, &taken).is_err());
        assert_ne!(only_claim(&file)?.native_spawn_pending, Some(true));
        Ok(())
    }

    /// `#spawnreserverowreuse`: the operator deletes a finished row and types
    /// the same text again. The new attempt reserves whether the claim or the
    /// reservation is the one that sees the row's generated id.
    #[test]
    fn a_deleted_and_retyped_row_reserves_its_new_attempt() -> Result<()> {
        for claim_sees_id in [false, true] {
            let dir = tempfile::tempdir()?;
            let text = "Describe the sample release";
            let file = subagents_doc(dir.path(), &[text]);
            let bare = std::fs::read_to_string(&file)?;
            let admitted = agent_doc_queue::prompt_identity::project(
                &bare,
                &agent_doc_hash::document_id_for_path(&file),
            );
            let row = admitted.assignments[0].target_text.clone();
            let with_id = admitted.content;

            std::fs::write(&file, &with_id)?;
            let (_, first) = claim(&file, &row, "subagent:first", 60)?;
            assert!(reserve_native_spawn(&file, &first)?);
            start_attempt(
                &file,
                &row,
                "subagent:first",
                "worker:first",
                60,
                first.generation,
            )?;
            report_attempt(&file, &row, Some(first.generation))?;
            let struck = with_id.replace(&row, &format!("~~{row}~~"));
            std::fs::write(&file, &struck)?;
            retire_struck_claims(&file, std::slice::from_ref(&row), &struck, "test")?;
            std::fs::write(&file, with_id.replace(&format!("- {row}\n"), ""))?;

            let (at_claim, at_reserve) = if claim_sees_id {
                (&with_id, &bare)
            } else {
                (&bare, &with_id)
            };
            std::fs::write(&file, at_claim)?;
            let (_, second) = claim(&file, text, "subagent:second", 60)?;
            assert_eq!(second.item_text == row, claim_sees_id);
            std::fs::write(&file, at_reserve)?;
            assert!(reserve_native_spawn(&file, &second)?, "{claim_sees_id}");
        }
        Ok(())
    }

    #[test]
    fn legacy_unbound_spawn_uses_exact_harness_evidence_for_recovery() -> Result<()> {
        use agent_doc_queue::queue_sync_payload::{
            QueueSyncDocumentScope, QueueSyncOperation, project_document_queue_sync,
        };

        let dir = tempfile::tempdir()?;
        let item = "Describe the sample";
        for recovery in ["bind", "confirmed no launch", "operator cancellation"] {
            let fixture = dir.path().join(recovery);
            let doc = subagents_doc(&fixture, &[item]);
            let owner = "subagent:sample";
            let clock = claim_clock_now_secs();
            let legacy = mutate_ledger(&doc, |ledger| {
                ledger.claim(item, owner, clock - 100, 1);
                let claim = &mut ledger.claims[0];
                claim.mark_lost(); // A prior executable had already projected expiry.
                claim.native_spawn_pending = None;
                Ok(claim.clone())
            })?;
            crate::queue_lineage::record_claim(&doc, &legacy)?;
            let content = std::fs::read_to_string(&doc)?;
            let claims = load_ledger(&doc)?.claims;
            let stored = &claims[0];
            assert_eq!(stored.native_spawn_pending, None);
            assert!(stored.native_spawn_result_required());
            let lineage = crate::queue_lineage::load(&doc)?;
            assert!(!crate::queue_lineage::attempt_never_started(
                &lineage, stored
            ));
            assert!(crate::queue_lineage::latest_unstarted_identities(&lineage).is_empty());
            let sync = project_document_queue_sync(
                doc.display().to_string(),
                QueueSyncDocumentScope::Current,
                &content,
                None,
                &claims,
            )?;
            assert_eq!(
                sync.reconcile_unknown[0].operation,
                QueueSyncOperation::Reconcile
            );
            assert!(!sync.reconcile_unknown[0].retry_safe);
            assert!(
                crate::subagent_dispatch::observe_subagent_dispatch_candidates_for_content(
                    &doc, &content
                )?
                .is_empty()
            );
            assert!(!reserve_native_spawn(&doc, stored)?);
            assert!(abandon_attempt(&doc, item, Some(stored.generation)).is_err());
            assert!(claim(&doc, item, "subagent:replacement", 60).is_err());

            match recovery {
                "bind" => {
                    let bound =
                        start_attempt(&doc, item, owner, "worker:original", 60, stored.generation)?;
                    assert_eq!(bound.generation, stored.generation);
                    assert_eq!(bound.worker.unwrap().worker_id, "worker:original");
                    continue;
                }
                "confirmed no launch" => {
                    assert!(
                        confirm_native_spawn_failed(&doc, item, stored.generation + 1, recovery)
                            .is_err()
                    );
                    let closed =
                        confirm_native_spawn_failed(&doc, item, stored.generation, recovery)?;
                    assert!(closed.native_spawn_confirmed_failed());
                }
                "operator cancellation" => {
                    let removed = content.replace(&format!("- {item}\n"), "");
                    std::fs::write(&doc, &removed)?;
                    assert_eq!(prune_closed_claims(&doc, &removed)?, 0);
                    let tombstone = cancel_removed_attempt(&doc, item, Some(stored.generation))?;
                    assert_eq!(tombstone.claim.generation, stored.generation);
                    assert!(tombstone.claim.native_spawn_result_required());
                    assert!(tombstone.response_free_proof.is_some());
                    std::fs::write(&doc, &content)?;
                }
                _ => unreachable!(),
            }
            assert!(
                start_attempt(&doc, item, owner, "worker:stale", 60, stored.generation).is_err()
            );
            let (_, replacement) = claim(&doc, item, "subagent:replacement", 60)?;
            assert_eq!(replacement.generation, stored.generation + 1);
            assert!(reserve_native_spawn(&doc, &replacement)?);
            if recovery == "confirmed no launch" {
                use agent_doc_queue::queue_claim::QueueResponseFreeTerminalProof;

                let ledger = load_ledger(&doc)?;
                let receipt = ledger.cancellations.last().unwrap();
                assert_eq!(receipt.claim.generation, stored.generation);
                assert_eq!(
                    receipt.response_free_proof,
                    Some(QueueResponseFreeTerminalProof::NativeSpawnNotLaunched)
                );
                assert!(
                    receipt
                        .claim
                        .frozen
                        .as_ref()
                        .unwrap()
                        .reason
                        .ends_with(recovery)
                );
            }
        }
        Ok(())
    }

    /// `#keptlineage`: claiming a kept `☑️` row restores the existing receipt
    /// as Reported and does not offer a new dispatch.
    #[test]
    fn claim_on_kept_reported_row_restores_receipt_without_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let live = "do [#q-aaaaaaaaaaaa]";
        let prose = "deploy without exposing the sdk [#q-aaaaaaaaaaaa]";
        let doc = subagents_doc(dir.path(), &["☑️ [#subagent:stg#1] do [#q-aaaaaaaaaaaa]"]);
        let before = std::fs::read_to_string(&doc).unwrap();
        let seeded = {
            let floor = crate::queue_lineage::max_generation(&doc, prose).unwrap();
            let mut claims = agent_doc_queue::queue_claim::QueueClaimLedger::default();
            claims.claim_in_session_with_generation_floor(
                prose,
                "subagent:stg",
                10,
                100,
                None,
                floor,
            );
            let mut claim = claims.claims.remove(0);
            claim.state = agent_doc_queue::queue_claim::QueueClaimState::Running;
            claim.worker = Some(agent_doc_queue::queue_claim::QueueWorkerBinding {
                worker_id: "worker-stg".to_string(),
                started_at_secs: 11,
            });
            claim
        };
        crate::queue_lineage::record_started(&doc, &seeded).unwrap();
        let offered_before =
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &before).unwrap();
        assert!(
            offered_before
                .iter()
                .any(|head| head.contains("q-aaaaaaaaaaaa")),
            "an unclaimed kept row is still a dispatch head: {offered_before:?}"
        );

        let (outcome, restored) = claim(&doc, live, "subagent:other", 600).unwrap();
        assert_eq!(outcome, ClaimOutcome::Kept);
        assert_eq!(
            restored.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert_eq!(restored.generation, 1);
        assert_eq!(restored.owner, "subagent:stg");
        assert_eq!(
            restored
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str()),
            Some("worker-stg")
        );
        assert!(!agent_doc_queue::queue_claim::dispatch_evidence_missing(
            &restored,
            claim_clock_now_secs(),
            0
        ));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
        assert_eq!(crate::queue_lineage::load(&doc).unwrap().attempts.len(), 1);
        let content = std::fs::read_to_string(&doc).unwrap();
        assert!(!in_flight_claimed_items_for_content(&doc, &content).claims(live));
        let offered =
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&doc, &content)
                .unwrap();
        assert!(
            offered.iter().all(|head| !head.contains("q-aaaaaaaaaaaa")),
            "{offered:?}"
        );
        let started = start_attempt(&doc, live, "subagent:stg", "worker-new", 600, 1);
        assert!(started.is_err(), "{started:?}");

        let (again, again_claim) = claim(&doc, "#q-aaaaaaaaaaaa", "subagent:other", 600).unwrap();
        assert_eq!(again, ClaimOutcome::Kept);
        assert_eq!(again_claim.generation, 1);
        assert_eq!(
            again_claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert_eq!(crate::queue_lineage::load(&doc).unwrap().attempts.len(), 1);
    }

    /// Seed one lineage attempt for `item` as `owner` with no ledger claim
    /// left behind, the way a pruned claim leaves its receipt.
    fn seed_unclaimed_attempt(doc: &Path, item: &str, owner: &str, worker: &str) -> QueueClaim {
        let floor = crate::queue_lineage::max_generation(doc, item).unwrap();
        let mut claims = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        claims.claim_in_session_with_generation_floor(item, owner, 10, 100, None, floor);
        let mut claim = claims.claims.remove(0);
        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Running;
        claim.worker = Some(agent_doc_queue::queue_claim::QueueWorkerBinding {
            worker_id: worker.to_string(),
            started_at_secs: 11,
        });
        crate::queue_lineage::record_started(doc, &claim).unwrap();
        claim
    }

    /// gh#433: a `☑️` repeatable directive row whose
    /// only open receipt is a verified prose-only generation, with no claim in
    /// the ledger, is not a kept completion. `queue claim` starts a new
    /// dispatch at the next generation instead of restoring the old report,
    /// and the settled generation is closed so it never reads as a second
    /// open receipt for the row.
    #[test]
    fn claim_on_reported_row_with_a_settled_prose_only_receipt_dispatches() {
        let dir = tempfile::tempdir().unwrap();
        let item = "#upgrade [#q-3e8a589b1dd1]";
        let doc = subagents_doc(
            dir.path(),
            &["☑️ [#subagent:upgrade-1115#2] #upgrade [#q-3e8a589b1dd1]"],
        );
        let cancelled = seed_unclaimed_attempt(&doc, item, "subagent:upgrade-1115", "w1");
        crate::queue_lineage::record(
            &doc,
            item,
            cancelled.generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Cancelled,
                detail: Some("cancelled".to_string()),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        let prose = seed_unclaimed_attempt(&doc, item, "subagent:upgrade-1115", "w2");
        assert_eq!(prose.generation, 2);
        crate::queue_lineage::record_prose_only(&doc, &prose, "upgraded").unwrap();
        let report = crate::queue_lineage::query(&doc, None, None).unwrap();
        assert_eq!(report.attempts[1].state, "prose_only");
        assert_eq!(report.attempts[1].verification, "verified");
        assert!(load_ledger(&doc).unwrap().claims.is_empty());

        let (outcome, admitted) = claim(&doc, item, "subagent:upgrade-1122", 600).unwrap();
        assert_ne!(outcome, ClaimOutcome::Kept, "{admitted:?}");
        assert_eq!(
            admitted.state,
            agent_doc_queue::queue_claim::QueueClaimState::Claimed
        );
        assert_eq!(admitted.generation, 3);
        assert_eq!(admitted.owner, "subagent:upgrade-1122");
        assert!(admitted.worker.is_none());
        assert!(
            crate::queue_lineage::kept_completion_attempt(&doc, item)
                .unwrap()
                .is_none_or(|attempt| attempt.generation == 3),
            "the settled generation 2 is no longer an open receipt"
        );
        start_attempt(&doc, item, "subagent:upgrade-1122", "w3", 600, 3).unwrap();
    }

    /// gh#433 boundary: a `☑️` row whose open receipt is still unsettled (a
    /// started worker that recorded no prose-only declaration and no
    /// repository facts) stays a kept completion with no ledger claim, and a
    /// settled prose-only receipt that the ledger still holds as `Reported`
    /// also stays kept until it is consumed.
    #[test]
    fn claim_still_keeps_an_unconsumed_reported_completion() {
        let dir = tempfile::tempdir().unwrap();
        let item = "#upgrade [#q-3e8a589b1dd1]";
        let doc = subagents_doc(
            dir.path(),
            &["☑️ [#subagent:upgrade-1115#1] #upgrade [#q-3e8a589b1dd1]"],
        );
        let open = seed_unclaimed_attempt(&doc, item, "subagent:upgrade-1115", "w1");
        let (outcome, kept) = claim(&doc, item, "subagent:other", 600).unwrap();
        assert_eq!(outcome, ClaimOutcome::Kept);
        assert_eq!(kept.generation, open.generation);
        assert_eq!(
            kept.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );

        // The restored Reported claim now sits in the ledger. Settling its
        // receipt as prose-only does not consume it: claim still keeps it.
        crate::queue_lineage::record_prose_only(&doc, &kept, "upgraded").unwrap();
        let (again, again_claim) = claim(&doc, item, "subagent:other", 600).unwrap();
        assert_eq!(again, ClaimOutcome::Kept);
        assert_eq!(again_claim.generation, open.generation);
        assert_eq!(crate::queue_lineage::load(&doc).unwrap().attempts.len(), 1);
    }

    /// gh#433 boundary: a settled prose-only report that was released as
    /// reported still has an open reported-release receipt. That report is
    /// unconsumed writeback debt, so claim keeps it instead of dispatching.
    #[test]
    fn claim_keeps_a_settled_prose_report_with_an_open_release_receipt() {
        use crate::claim_release_receipt::{ReleaseKind, release};
        let dir = tempfile::tempdir().unwrap();
        let item = "#upgrade [#q-3e8a589b1dd1]";
        let doc = subagents_doc(
            dir.path(),
            &["☑️ [#subagent:upgrade-1115#1] #upgrade [#q-3e8a589b1dd1]"],
        );
        let (_, claimed) = claim(&doc, item, "subagent:upgrade-1115", 3600).unwrap();
        let started = start_attempt(
            &doc,
            item,
            "subagent:upgrade-1115",
            "w1",
            3600,
            claimed.generation,
        )
        .unwrap();
        crate::queue_lineage::record_prose_only(&doc, &started, "upgraded").unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            item,
            started.generation,
            "upgraded response",
        )
        .unwrap();
        release(&doc, item, ReleaseKind::Reported).unwrap();
        assert!(load_ledger(&doc).unwrap().claims.is_empty());

        let (outcome, kept) = claim(&doc, item, "subagent:other", 600).unwrap();
        assert_eq!(outcome, ClaimOutcome::Kept, "{kept:?}");
        assert_eq!(kept.generation, started.generation);
        assert_eq!(crate::queue_lineage::load(&doc).unwrap().attempts.len(), 1);
    }

    /// gh#433 review: the release-receipt guard reads fail-closed. When the
    /// receipt ledger cannot be parsed, claim refuses instead of reading it as
    /// "no receipt", so the settled prose-only generation is never cancelled
    /// over a report that may still be owed writeback.
    #[test]
    fn claim_refuses_a_settled_prose_report_when_release_receipts_are_unreadable() {
        use crate::claim_release_receipt::{ReleaseKind, release};
        let dir = tempfile::tempdir().unwrap();
        let item = "#upgrade [#q-3e8a589b1dd1]";
        let doc = subagents_doc(
            dir.path(),
            &["☑️ [#subagent:upgrade-1115#1] #upgrade [#q-3e8a589b1dd1]"],
        );
        let (_, claimed) = claim(&doc, item, "subagent:upgrade-1115", 3600).unwrap();
        let started = start_attempt(
            &doc,
            item,
            "subagent:upgrade-1115",
            "w1",
            3600,
            claimed.generation,
        )
        .unwrap();
        crate::queue_lineage::record_prose_only(&doc, &started, "upgraded").unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            item,
            started.generation,
            "upgraded response",
        )
        .unwrap();
        release(&doc, item, ReleaseKind::Reported).unwrap();
        assert!(load_ledger(&doc).unwrap().claims.is_empty());

        let root = agent_doc_fs::find_project_root(&doc).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        let corrupted = conn
            .execute(
                "UPDATE queue_document_state SET payload_json = 'not json' WHERE state_kind = ?1",
                [agent_doc_queue::claim_release_receipt::CLAIM_RELEASE_RECEIPTS_STATE_KIND],
            )
            .unwrap();
        assert_eq!(corrupted, 1);
        drop(conn);

        let err = claim(&doc, item, "subagent:other", 600).unwrap_err();
        assert!(format!("{err:#}").contains("release receipts"), "{err:#}");
        let attempts = crate::queue_lineage::load(&doc).unwrap().attempts;
        assert_eq!(attempts.len(), 1);
        assert!(
            crate::queue_lineage::kept_completion_attempt(&doc, item)
                .unwrap()
                .is_some_and(|attempt| attempt.generation == started.generation),
            "the settled generation stays the row's open receipt"
        );
    }

    /// A stale `☑️` with no lineage attempt is not a kept completion. Claim
    /// admits a fresh dispatch. Only a row that already has a receipt is
    /// restored instead of spawned (`#keptlineage`).
    #[test]
    fn claim_on_reported_row_without_a_receipt_admits_a_fresh_claim() {
        let dir = tempfile::tempdir().unwrap();
        let doc = subagents_doc(dir.path(), &["☑️ [#subagent:stg#1] do [#q-aaaaaaaaaaaa]"]);
        let (outcome, admitted) =
            claim(&doc, "do [#q-aaaaaaaaaaaa]", "subagent:other", 600).unwrap();
        assert_eq!(outcome, ClaimOutcome::Created);
        assert_eq!(
            admitted.state,
            agent_doc_queue::queue_claim::QueueClaimState::Claimed
        );
        assert_eq!(admitted.generation, 1);
        assert_eq!(admitted.owner, "subagent:other");
        assert!(admitted.worker.is_none());
    }

    /// `#claimworkerharness`: a coordinator session on an exhausted harness can
    /// still claim a different row for a worker on another harness. The stored
    /// block may say `claude-code`; that is the same harness as `claude`.
    #[test]
    fn a_claim_for_another_harness_is_admitted_when_the_coordinator_is_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(
            dir.path(),
            &["do [#blocked]", "do [#next]", "do [#also]", "do [#free]"],
        );
        let session = ClaimOwnerSession {
            harness: Some("claude".to_string()),
            session_id: Some("coord".to_string()),
            pane: None,
            pid: None,
        };
        let (_, blocked) = claim_with_session(
            &doc,
            "#blocked",
            "subagent:blocked",
            600,
            Some(session.clone()),
        )
        .unwrap();
        start_attempt(
            &doc,
            "#blocked",
            "subagent:blocked",
            "worker-1",
            600,
            blocked.generation,
        )
        .unwrap();
        block_attempt_on_quota(
            &doc,
            "#blocked",
            Some(blocked.generation),
            agent_doc_queue::worker_quota::WorkerQuotaBlock {
                harness: Some("claude-code".to_string()),
                limit: "session limit".to_string(),
                evidence: "You've hit your session limit".to_string(),
                reset_hint: None,
                worktree: None,
                branch: None,
                blocked_at_secs: 1,
            },
        )
        .unwrap();

        let refused =
            claim_with_session(&doc, "#next", "subagent:next", 600, Some(session.clone()))
                .unwrap_err()
                .to_string();
        assert!(refused.contains("worker_quota_exhausted"), "{refused}");
        assert!(refused.contains("--harness"), "{refused}");

        let alias = claim_with_session_for_worker_harness(
            &doc,
            "#next",
            "subagent:next",
            600,
            Some(session.clone()),
            Some("claude-code"),
        )
        .unwrap_err()
        .to_string();
        assert!(alias.contains("worker_quota_exhausted"), "{alias}");

        let unknown = claim_with_session_for_worker_harness(
            &doc,
            "#next",
            "subagent:next",
            600,
            Some(session.clone()),
            Some("not-a-harness"),
        )
        .unwrap_err()
        .to_string();
        assert!(unknown.contains("not a worker harness"), "{unknown}");
        assert!(
            load_ledger(&doc)
                .unwrap()
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:next")
        );

        claim_with_session(&doc, "#also", "coordinator", 600, Some(session.clone())).unwrap();

        let explicit = claim_with_session_for_worker_harness(
            &doc,
            "#free",
            "subagent:free",
            600,
            None,
            Some("claude"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            explicit.contains("on claude (worker_quota_exhausted)"),
            "{explicit}"
        );

        let (_, claimed) = claim_with_session_for_worker_harness(
            &doc,
            "#next",
            "subagent:next",
            600,
            Some(session),
            Some("codex"),
        )
        .unwrap();
        assert_eq!(
            claimed
                .dispatch_policy
                .as_ref()
                .and_then(|policy| policy.harness.as_deref()),
            Some("codex")
        );
        let (_, idempotent) =
            claim_with_session_for_worker_harness(&doc, "#next", "subagent:next", 600, None, None)
                .unwrap();
        assert_eq!(idempotent.generation, claimed.generation);
        assert_eq!(
            idempotent
                .dispatch_policy
                .as_ref()
                .and_then(|policy| policy.harness.as_deref()),
            Some("codex"),
            "an idempotent claim keeps the harness already recorded"
        );
        start_attempt(
            &doc,
            "#next",
            "subagent:next",
            "worker-2",
            600,
            claimed.generation,
        )
        .unwrap();
        block_attempt_on_quota(
            &doc,
            "#next",
            Some(claimed.generation),
            agent_doc_queue::worker_quota::WorkerQuotaBlock {
                harness: Some("codex".to_string()),
                limit: "session limit".to_string(),
                evidence: "codex limit".to_string(),
                reset_hint: None,
                worktree: None,
                branch: None,
                blocked_at_secs: 2,
            },
        )
        .unwrap();
        let again = claim_with_session_for_worker_harness(
            &doc,
            "#next",
            "subagent:next",
            600,
            None,
            Some("grok"),
        )
        .unwrap_err()
        .to_string();
        assert!(again.contains("worker_quota_exhausted"), "{again}");
        let kept = load_ledger(&doc)
            .unwrap()
            .claims
            .into_iter()
            .find(|claim| claim.owner == "subagent:next")
            .unwrap();
        assert_eq!(
            kept.dispatch_policy
                .as_ref()
                .and_then(|policy| policy.harness.as_deref()),
            Some("codex"),
            "a refused reclaim keeps the harness the admitted attempt recorded"
        );
    }

    /// `#finalgrace`: a pinned claim clock stamps the claim and measures its
    /// dispatch-acknowledgement age, so an unacknowledged claim stays inside
    /// the grace however long the test takes; advancing the pin past the grace
    /// raises the obligation, and dropping the guard restores the prior pin.
    #[test]
    fn pinned_claim_clock_makes_the_dispatch_grace_independent_of_run_speed() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#pinned]"]);
        let content = std::fs::read_to_string(&doc).unwrap();
        let pinned = 1_000_000;
        let _outer = pin_claim_clock_for_current_thread(pinned);
        let (_, claim) = claim(&doc, "#pinned", "subagent:pinned", 3600).unwrap();
        assert_eq!(claim.claimed_at_secs, pinned);
        assert!(
            dispatch_acknowledgement_obligations_for_content(&doc, &content)
                .unwrap()
                .is_empty(),
            "an unacknowledged claim inside the grace is not yet an obligation"
        );
        {
            let _later = pin_claim_clock_for_current_thread(
                pinned + agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
            );
            assert_eq!(
                dispatch_acknowledgement_obligations_for_content(&doc, &content)
                    .unwrap()
                    .len(),
                1,
                "the same claim past the grace is a coordinator obligation"
            );
        }
        assert_eq!(
            claim_clock_now_secs(),
            pinned,
            "the inner pin restores the outer one"
        );
    }

    /// `#queueclaim`: a visible lost row remains diagnosable after its TTL.
    /// The read-only claims command must not hide the attempt or leave the
    /// operator with only an unexplained `⚠️` marker.
    #[test]
    fn claim_reports_include_expired_reason_and_actionable_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#lostdiag]"]);
        let content = std::fs::read_to_string(&doc).unwrap();
        let pinned = 1_000_000;
        let _outer = pin_claim_clock_for_current_thread(pinned);
        claim(&doc, "#lostdiag", "subagent:lostdiag", 10).unwrap();

        let _expired = pin_claim_clock_for_current_thread(pinned + 10);
        let reports = claim_reports_for_content(&doc, &content).unwrap();
        assert_eq!(reports.len(), 1, "{reports:#?}");
        let report = &reports[0];
        assert_eq!(
            report.claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Lost
        );
        assert_eq!(report.assessment, "lost");
        assert_eq!(report.claim_age_secs, 10);
        assert_eq!(report.ttl_remaining_secs, 0);
        assert_eq!(report.worker_started_age_secs, None);
        let recovery = report.lost_recovery.as_ref().unwrap();
        assert_eq!(recovery.reason, "claim_ttl_expired");
        assert_eq!(
            recovery.closeout_command,
            format!("agent-doc finalize '{}' --done 'lostdiag'", doc.display())
        );
        assert!(
            recovery
                .recover_completed_worker_result
                .contains(&format!("Then run `{}`", recovery.closeout_command)),
            "{}",
            recovery.recover_completed_worker_result
        );
        assert!(recovery.reclaim_command.is_some());
    }

    #[test]
    fn free_text_lost_recovery_names_exact_echo_and_executable_closeout() {
        let dir = tempfile::tempdir().unwrap();
        let item = "release + publish ⟦effect:2⟧";
        let doc = write_doc(dir.path(), &[item]);
        let content = std::fs::read_to_string(&doc).unwrap();
        let pinned = 1_000_000;
        let _outer = pin_claim_clock_for_current_thread(pinned);
        claim(&doc, item, "subagent:publish", 10).unwrap();

        let _expired = pin_claim_clock_for_current_thread(pinned + 10);
        let reports = claim_reports_for_content(&doc, &content).unwrap();
        let recovery = reports[0].lost_recovery.as_ref().unwrap();

        assert_eq!(
            recovery.closeout_command,
            format!("agent-doc finalize '{}'", doc.display())
        );
        assert!(
            recovery
                .recover_completed_worker_result
                .contains(&format!("> **Queue prompt:** {item}")),
            "{}",
            recovery.recover_completed_worker_result
        );
    }

    /// A coordinator keeps using the exact key printed by `queue claim`, even
    /// when a later queue projection renumbers that row's effect suffix. Every
    /// lifecycle command resolves the anchored successor instead of requiring
    /// the coordinator to rediscover a mutable display spelling.
    #[test]
    fn lifecycle_commands_accept_printed_claim_key_after_effect_renumber() {
        let dir = tempfile::tempdir().unwrap();
        let parent = "https://example.test/pull/17";
        let original = format!("{parent}: #address ⟦effect:2⟧");
        let renumbered = format!("{parent}: #address ⟦effect:4⟧");
        let doc = write_doc(dir.path(), &[parent, "  - #address ⟦effect:2⟧"]);
        // `write_doc` adds the list marker; replace the deliberately nested
        // fixture's doubled marker before parsing it.
        let content = std::fs::read_to_string(&doc)
            .unwrap()
            .replace("-   - #address", "  - #address");
        std::fs::write(&doc, content).unwrap();

        let owner = "subagent:address";
        let (_, claim) = claim(&doc, &original, owner, 600).unwrap();
        assert_eq!(claim.item_text, original);

        let renumbered_content = std::fs::read_to_string(&doc)
            .unwrap()
            .replace("#address ⟦effect:2⟧", "#address ⟦effect:4⟧");
        std::fs::write(&doc, renumbered_content).unwrap();

        let started = start_attempt(
            &doc,
            &claim.item_text,
            owner,
            "/root/address",
            600,
            claim.generation,
        )
        .unwrap();
        assert_eq!(started.item_text, renumbered);
        let reported = report_attempt(&doc, &claim.item_text, Some(claim.generation)).unwrap();
        assert_eq!(reported.item_text, renumbered);
        let released = release_attempt(&doc, &claim.item_text, Some(claim.generation))
            .unwrap()
            .expect("the printed claim key releases its renumbered successor");
        assert_eq!(released.item_text, renumbered);
    }

    /// Issue 394: report-complete still names the nest the worker was given,
    /// or the q-id the projection admitted, after the visible row gains
    /// `⟦effect:N⟧` and `[#q-…]` and loses `[#owner#gen]`.
    #[test]
    fn report_follows_address_projection_by_old_nest_and_by_q_id() {
        fn exercise(after_leaf: &str, report_item: &str, expected_fragment: &str) {
            let dir = tempfile::tempdir().unwrap();
            let parent = "https://example.test/merge/1";
            let doc = write_doc(dir.path(), &[parent, "  - 🚧 [#subagent:w5#2] #address"]);
            let content = std::fs::read_to_string(&doc)
                .unwrap()
                .replace("-   - ", "  - ");
            std::fs::write(&doc, &content).unwrap();
            let nest = format!("{parent}: #address");
            let (_, claimed) = claim(&doc, &nest, "subagent:w5", 600).unwrap();
            start_attempt(
                &doc,
                &nest,
                "subagent:w5",
                "/root/address",
                600,
                claimed.generation,
            )
            .unwrap();
            let rewritten = std::fs::read_to_string(&doc)
                .unwrap()
                .replace("🚧 [#subagent:w5#2] #address", after_leaf);
            std::fs::write(&doc, rewritten).unwrap();
            let reported = report_attempt(&doc, report_item, Some(claimed.generation)).unwrap();
            assert!(
                reported.item_text.contains(expected_fragment),
                "report item {report_item:?} stayed on {:?}, want {expected_fragment}",
                reported.item_text
            );
            assert_eq!(
                reported.state,
                agent_doc_queue::queue_claim::QueueClaimState::Reported
            );
        }

        let qid = "q-3e3d37140e5a";
        exercise(
            &format!("📥 #address ⟦effect:2⟧ [#{qid}]"),
            "https://example.test/merge/1: #address",
            qid,
        );
        exercise(&format!("📥 #address ⟦effect:2⟧ [#{qid}]"), qid, qid);
        exercise(
            &format!("📥 #address [#{qid}]"),
            "https://example.test/merge/1: #address",
            qid,
        );
    }

    #[test]
    fn claim_reports_distinguish_expiry_from_explicit_requeue_abandonment() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#lostdiag]"]);
        let content = std::fs::read_to_string(&doc).unwrap();
        let pinned = 1_000_000;
        let _clock = pin_claim_clock_for_current_thread(pinned);
        let (_, claim) = claim(&doc, "#lostdiag", "subagent:lostdiag", 600).unwrap();
        start_attempt(
            &doc,
            "#lostdiag",
            "subagent:lostdiag",
            "/root/lostdiag",
            600,
            claim.generation,
        )
        .unwrap();
        abandon_attempt(&doc, "#lostdiag", Some(claim.generation)).unwrap();

        let reports = claim_reports_for_content(&doc, &content).unwrap();
        assert_eq!(reports.len(), 1, "{reports:#?}");
        assert_ne!(reports[0].assessment, "lost");
        assert!(reports[0].lost_recovery.is_none(), "{reports:#?}");
        assert_eq!(
            reports[0].claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert!(reports[0].claim.lost_from.is_none());
        assert_ne!(
            reports[0].claim.projection_marker(),
            agent_doc_document::queue_projection::QueueLifecycleMarker::LostRunning
        );
        assert!(
            reports[0]
                .claim
                .frozen
                .as_ref()
                .is_some_and(|freeze| freeze.is_abandon())
        );
    }

    #[test]
    fn explicit_requeue_of_never_started_claim_removes_it_without_lost_debt() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#unstarted]"]);
        let (_, first) = claim(&doc, "#unstarted", "subagent:unstarted", 600).unwrap();

        let released = abandon_attempt(&doc, "#unstarted", Some(first.generation))
            .unwrap()
            .expect("the exact generation is released");
        assert_eq!(
            released.state,
            agent_doc_queue::queue_claim::QueueClaimState::Claimed
        );
        assert!(released.worker.is_none());
        assert!(
            load_ledger(&doc).unwrap().claims.is_empty(),
            "a claim with no spawn acknowledgement is not lost execution debt"
        );

        let (outcome, replacement) = claim(&doc, "#unstarted", "subagent:unstarted", 600).unwrap();
        assert_eq!(outcome, agent_doc_queue::queue_claim::ClaimOutcome::Created);
        assert_eq!(replacement.generation, first.generation + 1);
    }

    #[test]
    fn projection_rollback_refuses_to_erase_a_started_worker() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#started]"]);
        let (_, admitted) = claim(&doc, "#started", "subagent:started", 600).unwrap();
        start_attempt(
            &doc,
            "#started",
            "subagent:started",
            "worker:started",
            600,
            admitted.generation,
        )
        .unwrap();

        let error = rollback_unstarted_admission(&doc, &admitted, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("after worker dispatch acknowledgement"),
            "{error:#}"
        );
        let stored = load_ledger(&doc).unwrap().claims.remove(0);
        assert_eq!(
            stored.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert_eq!(stored.worker.unwrap().worker_id, "worker:started");
    }

    /// `#reportedcloseout`: a reported attempt is coordinator debt with an
    /// exact closeout. `queue claims` used to give it an empty
    /// `next_action_argv`, so nothing ever told the coordinator to close it.
    #[test]
    fn reported_claim_report_carries_its_closeout_as_next_action() {
        let dir = tempfile::tempdir().unwrap();
        let items = ["review the pull request", "do [#reportedid]"];
        let doc = write_doc(dir.path(), &items);
        let pinned = 3_000_000;
        let _claimed_at = pin_claim_clock_for_current_thread(pinned);
        for (item, owner, worker) in [
            (
                "review the pull request",
                "subagent:review",
                "worker:review",
            ),
            ("#reportedid", "subagent:id", "worker:id"),
        ] {
            let (_, claimed) = claim(&doc, item, owner, 600).unwrap();
            start_attempt(&doc, item, owner, worker, 600, claimed.generation).unwrap();
        }
        let _reported_at = pin_claim_clock_for_current_thread(pinned + 30);
        let reported = report_attempt(&doc, "review the pull request", Some(1)).unwrap();
        assert_eq!(reported.reported_at_secs, Some(pinned + 30));
        let reported_id = report_attempt(&doc, "#reportedid", Some(1)).unwrap();
        // `#reportedcloseoutfacts`: both workers declared a prose-only result
        // (what `queue report-complete --prose-only` records).
        for claim in [&reported, &reported_id] {
            crate::queue_lineage::record_prose_only(&doc, claim, "test prose result").unwrap();
        }
        {
            // A repeated report keeps the first report time.
            let _later = pin_claim_clock_for_current_thread(pinned + 90);
            let again = report_attempt(&doc, "review the pull request", Some(1)).unwrap();
            assert_eq!(again.reported_at_secs, Some(pinned + 30));
        }

        // Render the binary-owned `☑️` projection the report produces.
        let content = std::fs::read_to_string(&doc)
            .unwrap()
            .replace("- review the pull request", "- ☑️ review the pull request")
            .replace("- do [#reportedid]", "- ☑️ do [#reportedid]");
        let reports = claim_reports_for_content(&doc, &content).unwrap();
        assert_eq!(reports.len(), 2, "{reports:#?}");
        let document = doc.display().to_string();
        for report in &reports {
            assert_eq!(report.assessment, "reported_pending_integration");
            assert_eq!(
                report.visible_projection_state, "synchronized",
                "{report:#?}"
            );
            let closeout = report.reported_closeout.as_ref().expect("closeout");
            assert_eq!(
                closeout.shape,
                agent_doc_queue::reported_closeout::ReportedCloseoutShape::ProseConsume,
                "{closeout:#?}"
            );
            let expected = if report.claim.owner == "subagent:review" {
                vec![
                    "agent-doc",
                    "queue",
                    "consume",
                    &document,
                    "--ack-text",
                    "review the pull request",
                    "--ack-owner",
                    "subagent:review#1",
                ]
            } else {
                vec![
                    "agent-doc",
                    "queue",
                    "consume",
                    &document,
                    "--ack-id",
                    "reportedid",
                    "--ack-owner",
                    "subagent:id#1",
                ]
            };
            assert_eq!(
                report.next_action_argv.as_deref().unwrap(),
                expected.as_slice()
            );
        }

        // An out-of-sync row still repairs its projection first, keeping the
        // closeout listed for after.
        let raw = std::fs::read_to_string(&doc).unwrap();
        let reports = claim_reports_for_content(&doc, &raw).unwrap();
        assert!(reports.iter().all(|report| {
            report.next_action_argv.as_ref().unwrap()[2] == "repair-projection"
                && report.reported_closeout.is_some()
        }));
    }

    /// `#claimfreshnessdiagnostics`: `Running` proves that dispatch bound a
    /// concrete worker, not that the worker or an external job is progressing.
    /// The claims projection exposes both the durable evidence and its limits.
    #[test]
    fn running_claim_report_distinguishes_worker_binding_from_current_progress() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#runningdiag]"]);
        let content = std::fs::read_to_string(&doc).unwrap();
        let pinned = 2_000_000;
        let _claimed_at = pin_claim_clock_for_current_thread(pinned);
        let (_, claim) = claim_with_session(
            &doc,
            "#runningdiag",
            "subagent:runningdiag",
            120,
            Some(ClaimOwnerSession {
                harness: Some("codex".to_string()),
                session_id: Some("runningdiag-session".to_string()),
                pane: None,
                pid: Some(std::process::id()),
            }),
        )
        .unwrap();
        start_attempt(
            &doc,
            "#runningdiag",
            "subagent:runningdiag",
            "/root/runningdiag",
            120,
            claim.generation,
        )
        .unwrap();

        let _observed_at = pin_claim_clock_for_current_thread(pinned + 40);
        let reports = claim_reports_for_content(&doc, &content).unwrap();
        assert_eq!(reports.len(), 1, "{reports:#?}");
        let report = &reports[0];
        assert_eq!(report.assessment, "worker_bound_owner_live");
        assert_eq!(report.claim_age_secs, 40);
        assert_eq!(report.ttl_remaining_secs, 80);
        assert_eq!(report.worker_started_age_secs, Some(40));
        assert!(
            report
                .assessment_detail
                .contains("cannot observe worker progress or external jobs"),
            "{}",
            report.assessment_detail
        );
        assert!(
            report
                .assessment_detail
                .contains("old claim timestamp alone does not make the claim stale"),
            "{}",
            report.assessment_detail
        );
    }

    #[test]
    fn claim_records_resolved_subagent_dispatch_policy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nsession: sid\nagent_doc_format: template\n",
                "subagent_model: default-model\nsubagent_effort: medium\n---\n\n",
                "## Queue\n\n<!-- agent:queue subagents model=queue-model effort=high go -->\n",
                "- fix policy\n<!-- /agent:queue -->\n",
            ),
        )
        .unwrap();
        let (_, claimed) = claim(&doc, "fix policy", "subagent:policy", 3600).unwrap();
        let policy = claimed.dispatch_policy.as_ref().unwrap();
        assert_eq!(policy.model.as_deref(), Some("queue-model"));
        assert_eq!(policy.effort.as_deref(), Some("high"));
        let started = start_attempt(
            &doc,
            "fix policy",
            "subagent:policy",
            "worker:policy",
            3600,
            claimed.generation,
        )
        .unwrap();
        assert_eq!(started.dispatch_policy, claimed.dispatch_policy);
    }

    /// `#untilcondition`: a head still `⛔` behind a typed `until=` condition
    /// is refused before the ledger write; once the met marker is recorded
    /// the same claim is admitted. Observed 2026-12-19: `queue claim` admitted
    /// `[#wait-pr534-3]` while it was still `⛔ until-pr-merged`.
    #[test]
    fn claim_refuses_a_head_still_gated_by_an_until_condition() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        let gated = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Queue\n\n<!-- agent:queue subagents go -->\n",
            "- do [#wait-a]\n",
            "- [#wait-b] [#q-0123456789ab] follow-up: agent: rebase once it lands.\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n<!-- agent:backlog -->\n",
            "- [ ] [#wait-a] Rebase once it lands. ",
            "until=pr:merged:https://github.com/o/r/pull/534\n",
            "- [ ] [#wait-b] Run queue row `[#q-0123456789ab] follow-up: rebase` once it resolves. ",
            "(stays open: until pr:merged:https://github.com/o/r/pull/534; waiting on it to merge)\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, gated).unwrap();
        let err = claim(&doc, "#wait-a", "subagent:wait", 3600)
            .unwrap_err()
            .to_string();
        assert!(err.contains("queue claim refused"), "{err}");
        assert!(err.contains("until-pr-merged"), "{err}");
        assert!(err.contains("#untilcondition"), "{err}");
        // The `#prompteventlistener` shape the 2026-12-19 rows had.
        let err = claim(
            &doc,
            "[#wait-b] [#q-0123456789ab] follow-up: agent: rebase once it lands.",
            "subagent:wait",
            3600,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("until-pr-merged"), "{err}");
        assert!(load_ledger(&doc).unwrap().claims.is_empty());

        let met = gated.replacen(
            "## Queue",
            "<!-- agent-doc:until-met wait-a pr:merged:https://github.com/o/r/pull/534 merged@2026-12-19T11:39:00Z -->\n\n## Queue",
            1,
        );
        std::fs::write(&doc, met).unwrap();
        let (_, claimed) = claim(&doc, "#wait-a", "subagent:wait", 3600).unwrap();
        assert_eq!(claimed.owner, "subagent:wait");
    }

    /// `#untilcondition`: a row held only by its OWN `until=` token (a
    /// hand-back follow-up minted under an already-closed `[#wait-…]` link,
    /// before admission parks it on a fresh `wait-…` item) is refused too, and
    /// the met marker under its gate id (its trailing `[#q-…]`) admits it.
    /// Observed 2026-12-19: `[#q-8825029964d8]` was offered while PR 534 was
    /// still open.
    #[test]
    fn claim_refuses_a_head_gated_only_by_its_own_until_token() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        let row = "[#wait-c] follow-up: agent: merge PR 538 once PR 534 has landed. until=pr:merged:https://github.com/o/r/pull/534 [#q-8825029964d8]";
        let gated = format!(
            concat!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n",
                "<!-- agent-doc:until-met wait-c pr:merged:https://github.com/o/r/pull/536 merged@2026-12-19T07:42:25Z -->\n\n",
                "## Queue\n\n<!-- agent:queue subagents go -->\n",
                "- {row}\n",
                "<!-- /agent:queue -->\n\n",
                "## Backlog\n\n<!-- agent:backlog -->\n",
                "- [x] [#wait-c] Run queue row `[#q-0123456789ab] follow-up: rebase` once it resolves. ",
                "(stays open: until pr:merged:https://github.com/o/r/pull/536; waiting on it to merge)\n",
                "<!-- /agent:backlog -->\n",
            ),
            row = row
        );
        std::fs::write(&doc, &gated).unwrap();
        let err = claim(&doc, row, "subagent:wait", 3600)
            .unwrap_err()
            .to_string();
        assert!(err.contains("queue claim refused"), "{err}");
        assert!(err.contains("until-pr-merged"), "{err}");
        assert!(load_ledger(&doc).unwrap().claims.is_empty());

        let met = gated.replacen(
            "## Queue",
            "<!-- agent-doc:until-met q-8825029964d8 pr:merged:https://github.com/o/r/pull/534 merged@2026-12-19T11:39:00Z -->\n\n## Queue",
            1,
        );
        std::fs::write(&doc, met).unwrap();
        let (_, claimed) = claim(&doc, row, "subagent:wait", 3600).unwrap();
        assert_eq!(claimed.owner, "subagent:wait");
    }

    fn stage_agent_doc(dir: &Path, stage: &str) -> PathBuf {
        std::fs::create_dir_all(dir.join(".agent-doc")).unwrap();
        let doc = dir.join("task.md");
        std::fs::write(
            &doc,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
                 ## Queue\n\n<!-- agent:queue subagents go -->\n\
                 - ✅ #address |>\n  - {stage}\n<!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        doc
    }

    /// `#stageagentharness`: a stage naming a harness no stage can run on is
    /// refused before the ledger write and never falls back to Claude.
    #[test]
    fn claim_refuses_a_stage_whose_harness_is_unknown_or_unsupported() {
        for name in ["junie", "cursor"] {
            let expected = "names no harness";
            let dir = tempfile::tempdir().unwrap();
            let stage = format!("#adversarial agent={name}");
            let doc = stage_agent_doc(dir.path(), &stage);
            let err = claim(&doc, &stage, "subagent:stage", 3600)
                .unwrap_err()
                .to_string();
            assert!(err.contains("queue claim refused"), "{err}");
            assert!(err.contains(expected), "{name}: {err}");
            let ledger = load_ledger(&doc).unwrap();
            assert!(ledger.claims.is_empty(), "{ledger:#?}");
        }
    }

    /// `#stageagentharness`: the stage's harness is the claim's worker
    /// harness, and a `--harness` naming another one is refused.
    #[test]
    fn a_stage_harness_is_the_worker_harness_and_refuses_another() {
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Queue\n\n<!-- agent:queue subagents go -->\n",
            "- ✅ #address |>\n  - #adversarial agent=codex\n<!-- /agent:queue -->\n",
        );
        let authorization = agent_doc_queue::subagent_brief::subagent_authorization(
            "task.md",
            content,
            "#adversarial agent=codex",
        );
        let target = "#adversarial agent=codex";
        assert_eq!(
            stage_agent_worker_harness(target, &authorization, None).unwrap(),
            Some("codex".to_string())
        );
        assert_eq!(
            stage_agent_worker_harness(target, &authorization, Some("codex")).unwrap(),
            Some("codex".to_string())
        );
        let err = stage_agent_worker_harness(target, &authorization, Some("claude"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("names another harness"), "{err}");
        let mut missing = authorization.clone();
        missing.check_agent_available(|_| Err("not found".to_string()));
        let err = stage_agent_worker_harness(target, &missing, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`agent=codex` is unavailable"), "{err}");
        // No stage harness: `--harness` is kept as given.
        let plain = agent_doc_queue::subagent_brief::subagent_authorization(
            "task.md",
            &content.replace(" agent=codex", ""),
            "#adversarial",
        );
        assert_eq!(
            stage_agent_worker_harness("#adversarial", &plain, Some("claude")).unwrap(),
            Some("claude".to_string())
        );
    }

    /// A session id in the inherited pane environment identifies the caller.
    /// The pane's generic turn-status hook alone carries no replacement proof.
    #[test]
    fn claim_owner_session_is_bound_from_env_without_treating_generic_hooks_as_replacements() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };
        let claude = owner_session_from_env(env(&[
            ("CLAUDE_CODE_SESSION_ID", "pre-clear"),
            ("TMUX_PANE", "%claimliveness"),
            ("CLAUDE_PID", "4242"),
        ]))
        .unwrap();
        assert_eq!(claude.harness.as_deref(), Some("claude"));
        assert_eq!(claude.session_id.as_deref(), Some("pre-clear"));
        assert_eq!(claude.pid, Some(4242));
        let codex = owner_session_from_env(env(&[("CODEX_THREAD_ID", "t1")])).unwrap();
        assert_eq!(codex.harness.as_deref(), Some("codex"));
        let grok = owner_session_from_env(env(&[(
            "GROK_SESSION_ID",
            "01a1e0e1-6a34-7a12-bd15-5fa98f34c9e5",
        )]))
        .unwrap();
        assert_eq!(grok.harness.as_deref(), Some("grok"));
        assert_eq!(
            grok.session_id.as_deref(),
            Some("01a1e0e1-6a34-7a12-bd15-5fa98f34c9e5")
        );
        let grok_over_claude = owner_session_from_env(env(&[
            ("GROK_SESSION_ID", "grok-session"),
            ("CLAUDE_CODE_SESSION_ID", "claude-session"),
        ]))
        .unwrap();
        assert_eq!(grok_over_claude.harness.as_deref(), Some("grok"));
        assert_eq!(grok_over_claude.session_id.as_deref(), Some("grok-session"));
        assert_eq!(owner_session_from_env(env(&[])), None);

        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#a]"]);
        let claude = ClaimOwnerSession {
            pid: Some(std::process::id()),
            ..claude
        };
        let now = now_secs();
        mutate_ledger(&doc, |ledger| {
            ledger.claim_in_session("do [#a]", "subagent:a", now, 7200, Some(claude.clone()));
            Ok(())
        })
        .unwrap();
        let claim = load_ledger(&doc).unwrap().claims[0].clone();
        assert_eq!(claim.owner_session.as_ref(), Some(&claude));

        for payload in [
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"worker-session"}"#,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"worker-session"}"#,
            r#"{"hook_event_name":"SessionStart","source":"clear","session_id":"unbound-session"}"#,
        ] {
            agent_doc_turn_status_io::apply_turn_status_hook_at(
                dir.path(),
                "%claimliveness",
                true,
                Some(payload),
                now + 1,
            )
            .unwrap();
            assert_eq!(claim_owner_liveness(&doc, &claim), ClaimOwnerLiveness::Live);
        }
    }

    #[test]
    fn structural_context_keeps_its_bound_worker_through_prune_and_late_report() {
        let dir = tempfile::tempdir().unwrap();
        let parent = "Review the rollout.";
        let first = "Check rollout notes.";
        let second = "Check rollback steps.";
        let doc = write_doc(dir.path(), &[parent]);
        let baseline = std::fs::read_to_string(&doc).unwrap();
        let owner = "subagent:original";
        let worker = "worker:original";
        let (_, attempt) = claim(&doc, parent, owner, 600).unwrap();
        let generation = attempt.generation;
        start_attempt(&doc, parent, owner, worker, 600, generation).unwrap();

        let nested = baseline.replace(
            &format!("- {parent}\n"),
            &format!("- ### {parent}\n  - {first}\n  - {second}\n"),
        );
        std::fs::write(&doc, &nested).unwrap();
        assert!(claim(&doc, parent, "subagent:duplicate", 600).is_err());
        assert_eq!(prune_closed_claims(&doc, &nested).unwrap(), 0);

        let first_vector = format!("{parent}: {first}");
        let second_vector = format!("{parent}: {second}");
        let (_, leaf) = claim(&doc, &first_vector, "subagent:leaf", 600).unwrap();
        assert_eq!(leaf.item_text, first_vector);
        assert!(!claimed_items_for_content(&doc, &nested).claims(&second_vector));

        // Both leaves finish before the original parent's substantive result
        // comes back. Neither the derived parent strike nor another turn's
        // claim pruning may discard that still-bound attempt.
        let settled = nested
            .replace(&format!("- ### {parent}"), &format!("- ### ~~{parent}~~"))
            .replace(&format!("  - {first}"), &format!("  - ~~{first}~~"))
            .replace(&format!("  - {second}"), &format!("  - ~~{second}~~"));
        std::fs::write(&doc, &settled).unwrap();
        assert_eq!(prune_closed_claims(&doc, &settled).unwrap(), 1);
        let history = claim_reports_for_content(&doc, &settled).unwrap();
        assert_eq!(history.len(), 1, "{history:?}");
        assert_eq!(history[0].assessment, "structural_context");
        assert_eq!(history[0].claim.generation, generation);
        assert_eq!(history[0].claim.identity, attempt.identity);
        assert!(history[0].reported_closeout.is_none());

        assert!(
            report_exact_worker_attempt_with_publication_state(
                &doc,
                parent,
                generation,
                "worker:other",
                None,
            )
            .is_err()
        );
        assert!(
            report_exact_worker_attempt_with_publication_state(
                &doc,
                parent,
                generation + 1,
                worker,
                None,
            )
            .is_err()
        );
        let reported = report_exact_worker_attempt_with_publication_state(
            &doc, parent, generation, worker, None,
        )
        .unwrap();
        assert_eq!(
            reported.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert_eq!(reported.identity, attempt.identity);
        assert!(
            reported_closeout_obligations_for_content(&doc, &settled)
                .unwrap()
                .is_empty()
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), settled);
    }

    /// `#idlessqueueidentity`: once the operator deletes `id=` from the
    /// document's one `agent:run` and one `agent:loop`, `queue claim` must
    /// still find the run's unclaimed free-text rows (it used to report
    /// "live heads: (none)"), and a claim taken while the ids were present is
    /// still found afterwards: claims are keyed by work identity, never by
    /// queue id.
    #[test]
    fn claims_resolve_after_the_run_and_loop_ids_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        let render = |run_id: &str, loop_id: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\nqueue: go\n---\n\n\
## Run <!-- agent:run {run_id}subagents priority go -->\n\
- `/agent-doc` without arguments matches `/agent-doc <document-path>`\n\
- Why have the ☑️ run items not completed?\n\
<!-- /agent:run -->\n\n\
## Loop <!-- agent:loop {loop_id}interval=\"1h\" priority -->\n\
- 📥 Watch https://github.com/btakita/agent-doc/issues for new issues.\n\
<!-- /agent:loop -->\n"
            )
        };
        std::fs::write(&doc, render("id=\"main\" ", "id=\"issues\" ")).unwrap();
        let earlier = "`/agent-doc` without arguments matches `/agent-doc <document-path>`";
        let (outcome, _) = claim(&doc, earlier, "subagent:noargparity", 600).unwrap();
        assert_eq!(outcome, ClaimOutcome::Created);

        let idless = render("", "");
        std::fs::write(&doc, &idless).unwrap();
        assert!(
            claimed_items_for_content(&doc, &idless).claims(earlier),
            "a claim taken under `id=main` must survive the id deletion"
        );
        let free_text = "Why have the ☑️ run items not completed?";
        let (outcome, stored) = claim(&doc, free_text, "subagent:whyrun", 600)
            .unwrap_or_else(|err| panic!("id-less run head must be claimable: {err:#}"));
        assert_eq!(outcome, ClaimOutcome::Created);
        assert_eq!(stored.owner, "subagent:whyrun");
        assert!(claimed_items_for_content(&doc, &idless).claims(free_text));
    }

    /// `#claimpruneauthority`: the `subagent:pflag` prune. A running worker's
    /// row was still live in the editor's current CRDT text, but closeout
    /// judged closure from a stale cut that lacked it (retained status/recap
    /// writes awaiting delivery, an editor replica re-registering) and pruned
    /// the claim `cause=closed`. Closure is proven against the authority.
    #[test]
    fn claimpruneauthority_a_stale_cut_never_prunes_a_live_workers_claim() {
        let dir = tempfile::tempdir().unwrap();
        let row = "[from:chat key=preflightlag] perf: sdk-dev.md preflight admission takes 70-81s";
        let doc = write_doc(dir.path(), &[row, "another row"]);
        let current = std::fs::read_to_string(&doc).unwrap();
        let (_, claim) = super::claim(&doc, row, "subagent:pflag", 600).unwrap();
        start_attempt(
            &doc,
            row,
            "subagent:pflag",
            "a3aa3a27018a02bbf",
            600,
            claim.generation,
        )
        .unwrap();
        let stale = current.replace(&format!("- {row}\n"), "");
        assert!(!stale.contains(row));

        // The editor's current text still has the row: nothing closed.
        assert_eq!(
            prune_closed_claims_under(
                &doc,
                &stale,
                &ClaimClosureAuthority::Current(current.clone())
            )
            .unwrap(),
            0
        );
        // No proof available yet: closure waits.
        assert_eq!(
            prune_closed_claims_under(
                &doc,
                &stale,
                &ClaimClosureAuthority::Deferred("retained_projection_pending")
            )
            .unwrap(),
            0
        );
        let kept = load_ledger(&doc).unwrap().claims;
        assert_eq!(kept.len(), 1, "{kept:#?}");
        assert_eq!(
            kept[0].state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );

        // The authority agrees the row is gone: the claim closes.
        assert_eq!(
            prune_closed_claims_under(&doc, &stale, &ClaimClosureAuthority::Current(stale.clone()))
                .unwrap(),
            1
        );
        assert!(load_ledger(&doc).unwrap().claims.is_empty());
    }

    #[test]
    fn claim_release_and_closure_round_trip_through_state_db() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["fix issue 109 now", "fix issue 110 now"]);
        let content = std::fs::read_to_string(&doc).unwrap();

        let miss = claim(&doc, "not in the queue", "subagent:x", 60).unwrap_err();
        assert!(
            miss.downcast_ref::<agent_doc_queue::queue_claim::QueueClaimMiss>()
                .is_some(),
            "claiming a non-head must fail loudly with a typed miss: {miss:#}"
        );
        assert!(
            format!("{miss}").starts_with(
                "no live queue head matches \"not in the queue\"; live heads: \"fix issue 109 now\""
            ),
            "{miss}"
        );
        let (outcome, stored) = claim(&doc, "🚧 fix issue 109 now", "subagent:gh109", 60).unwrap();
        assert_eq!(outcome, ClaimOutcome::Created);
        assert_eq!(stored.owner, "subagent:gh109");
        assert!(claimed_items_for_content(&doc, &content).claims("fix issue 109 now"));
        assert!(!claimed_items_for_content(&doc, &content).claims("fix issue 110 now"));

        // The item closes: it leaves the queue, so its claim no longer applies
        // and closeout reconciliation prunes it.
        let closed = content.replace("- fix issue 109 now\n", "");
        assert!(active_claims_for_content(&doc, &closed).unwrap().is_empty());
        assert_eq!(prune_closed_claims(&doc, &closed).unwrap(), 1);
        assert!(load_ledger(&doc).unwrap().claims.is_empty());

        claim(&doc, "fix issue 110 now", "subagent:gh110", 60).unwrap();
        assert!(release(&doc, "fix issue 110 now").unwrap().is_some());
        assert!(!claimed_items_for_content(&doc, &content).claims("fix issue 110 now"));
        assert!(release(&doc, "fix issue 110 now").unwrap().is_none());
    }

    /// `#claimfollowstruck`: strike-then-next-head through the durable
    /// ledger. A claim on the only `agent:run` row is struck, the strike
    /// drains `agent:run` (the loop becomes the selected queue), then a new
    /// `agent:run` head arrives. No ledger read or mutation carries the claim
    /// onto the loop row or the new head.
    #[test]
    fn a_struck_claim_stays_off_the_loop_row_and_the_next_run_head() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        let write = |run: &str, loop_rows: &str| {
            std::fs::write(
                &doc,
                format!(
                    "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Run <!-- agent:run go -->\n{run}<!-- /agent:run -->\n\n\
## Loop <!-- agent:loop interval=\"1h\" -->\n{loop_rows}<!-- /agent:loop -->\n"
                ),
            )
            .unwrap();
            std::fs::read_to_string(&doc).unwrap()
        };
        let work = "port the windowed flush-prepare step";
        let watch = "- Watch https://x.test/issues for new issues\n";
        let next = "#gh-fix https://x.test/issues/380";
        write(&format!("- {work}\n"), watch);
        claim(&doc, work, "subagent:kotlinflush", 3600).unwrap();

        let drained = write(&format!("- ~~{work}~~\n"), watch);
        assert!(
            !ledger_claimed_items_for_content(&doc, &drained)
                .claims("Watch https://x.test/issues for new issues")
        );
        let arrived = write(&format!("- ~~{work}~~\n- {next}\n"), watch);
        assert!(
            !ledger_claimed_items_for_content(&doc, &arrived).claims(next),
            "the next head is dispatchable"
        );
        let following = load_ledger_following(&doc, &arrived).unwrap();
        assert_eq!(
            following.claims[0].item_text, work,
            "{:?}",
            following.claims
        );
        // A mutation persists the follow pass; the claim never moved.
        assert_eq!(prune_closed_claims(&doc, &arrived).unwrap(), 1);
        let ledger = load_ledger(&doc).unwrap();
        assert!(ledger.claims.is_empty(), "{:?}", ledger.claims);
    }

    /// `#claimclosureallqueues`: a claim's closure is judged against its own
    /// queue, never the selected one. A loop row is claimed while
    /// `agent:loop` is the selected queue; then `agent:run` gains work and
    /// becomes the selection. The loop row is still live, so every durable
    /// reader keeps its claim and closeout prune leaves it. Striking the loop
    /// row still closes it.
    #[test]
    fn a_live_loop_row_claim_survives_while_agent_run_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        let write = |run: &str, loop_rows: &str| {
            std::fs::write(
                &doc,
                format!(
                    "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Run <!-- agent:run go -->\n{run}<!-- /agent:run -->\n\n\
## Loop <!-- agent:loop interval=\"1h\" -->\n{loop_rows}<!-- /agent:loop -->\n"
                ),
            )
            .unwrap();
            std::fs::read_to_string(&doc).unwrap()
        };
        let watch = "Watch https://x.test/issues for new issues";
        let next = "#gh-fix https://x.test/issues/380";
        write("", &format!("- {watch}\n"));
        claim(&doc, watch, "subagent:loopwatch", 3600).unwrap();

        let arrived = write(&format!("- {next}\n"), &format!("- {watch}\n"));
        assert_eq!(
            live_queue_head_texts(&arrived).unwrap(),
            vec![next.to_string()],
            "precondition: agent:run is the selected queue"
        );
        assert!(
            ledger_claimed_items_for_content(&doc, &arrived).claims(watch),
            "the claimed loop row is never re-offered"
        );
        assert!(!ledger_claimed_items_for_content(&doc, &arrived).claims(next));
        let active = active_claims_for_content(&doc, &arrived).unwrap();
        assert_eq!(active.len(), 1, "{active:?}");
        assert_eq!(active[0].item_text, watch);
        assert_eq!(claim_states_for_content(&doc, &arrived).unwrap().len(), 1);
        assert_eq!(prune_closed_claims(&doc, &arrived).unwrap(), 0);
        assert_eq!(load_ledger(&doc).unwrap().claims.len(), 1);

        // The inverse: a struck loop row closes its claim, run still selected.
        let struck = write(&format!("- {next}\n"), &format!("- ~~{watch}~~\n"));
        assert!(active_claims_for_content(&doc, &struck).unwrap().is_empty());
        assert_eq!(prune_closed_claims(&doc, &struck).unwrap(), 1);
        assert!(load_ledger(&doc).unwrap().claims.is_empty());
    }

    #[test]
    fn followed_claim_target_does_not_fall_back_to_stale_disk_when_authority_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["rename this queue item"]);
        claim(&doc, "rename this queue item", "subagent:worker", 600).unwrap();
        let content = std::fs::read_to_string(&doc).unwrap();
        let disk_text = content.replace(
            "rename this queue item",
            "rename this queue item with context",
        );
        let disk_heads = live_queue_head_rows(&disk_text).unwrap();
        let disk_view = ClaimQueueView::from_content(&disk_text).unwrap();
        let authority_text = content.replace("- rename this queue item\n", "");
        let authority_heads = live_queue_head_rows(&authority_text).unwrap_or_default();
        let authority_view = ClaimQueueView::from_content(&authority_text).unwrap();
        assert_eq!(
            followed_claim_target(
                &doc,
                "rename this queue item",
                (&disk_heads, &disk_view),
                None,
            )
            .map(|(target, _)| target),
            Some("rename this queue item with context".to_string()),
            "the disk view alone does resolve the followed edit"
        );

        assert_eq!(
            followed_claim_target(
                &doc,
                "rename this queue item",
                (&disk_heads, &disk_view),
                Some((&authority_heads, &authority_view)),
            ),
            None
        );
    }

    #[test]
    fn start_persists_followed_edit_before_addressing_current_claim_identity() {
        let dir = tempfile::tempdir().unwrap();
        let original = "Run Agent Doc on sdk-demo.md (Grok)";
        let edited = "Run Agent Doc on sdk-demo.md (Grok): line 229 is not correct";
        let doc = write_doc(dir.path(), &[original]);
        let (_, claimed) = claim(&doc, original, "subagent:run-sdk-demo-grok", 600).unwrap();
        let current = std::fs::read_to_string(&doc)
            .unwrap()
            .replace(original, edited);
        std::fs::write(&doc, current).unwrap();

        let started = start_attempt(
            &doc,
            original,
            "subagent:run-sdk-demo-grok",
            "worker:run-sdk-demo-grok",
            600,
            claimed.generation,
        )
        .expect("the original dispatch text must resolve through the followed edit");

        assert_eq!(started.item_text, edited);
        assert_eq!(started.followed_from, [original]);
        assert_eq!(
            started.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert_eq!(
            start_attempt(
                &doc,
                edited,
                "subagent:run-sdk-demo-grok",
                "worker:run-sdk-demo-grok",
                600,
                claimed.generation,
            )
            .expect("the current exact item text must replay idempotently")
            .worker
            .unwrap()
            .worker_id,
            "worker:run-sdk-demo-grok",
        );
        let durable = load_ledger(&doc).unwrap().claims.remove(0);
        assert_eq!(durable.item_text, edited);
        assert_eq!(durable.followed_from, [original]);
    }

    /// `#childanswertree`: a claim that followed its nested row onto a
    /// generated `[#q-…]` still accepts the key its cell was written with;
    /// an operator edit of the work ends the chain.
    #[test]
    fn completion_key_candidates_follow_only_generated_id_changes() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["finish worker task"]);
        let item = "parent work: finish worker task";
        let (_, claimed) = claim(&doc, "finish worker task", "subagent:worker", 600).unwrap();
        let mut reported = start_attempt(
            &doc,
            "finish worker task",
            "subagent:worker",
            "worker:exact",
            600,
            claimed.generation,
        )
        .unwrap();
        reported.item_text = item.to_string();
        reported.identity = claim_identity(item);
        let written = completion_feedback_key(&reported).unwrap();

        let mut followed = reported.clone();
        followed.item_text = format!("{item} [#q-0123456789ab]");
        followed.identity = claim_identity(&followed.item_text);
        followed.followed_from = vec![item.to_string()];
        assert_ne!(completion_feedback_key(&followed).unwrap(), written);
        let candidates = completion_feedback_key_candidates(&followed);
        assert_eq!(candidates[0].1, completion_feedback_key(&followed).unwrap());
        assert!(
            candidates
                .iter()
                .any(|(identity, key)| *identity == reported.identity && *key == written),
            "{candidates:?}"
        );

        let mut edited = followed.clone();
        edited.item_text = "parent work: finish other task [#q-0123456789ab]".to_string();
        edited.identity = claim_identity(&edited.item_text);
        edited.followed_from = vec![item.to_string(), followed.item_text.clone()];
        assert!(
            completion_feedback_key_candidates(&edited)
                .iter()
                .all(|(_, key)| *key != written),
            "an operator edit of the work names other work"
        );
    }

    #[test]
    fn durable_completion_evidence_recovers_only_the_exact_generation() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["finish worker task"]);
        let (_, claimed) = claim(&doc, "finish worker task", "subagent:worker", 600).unwrap();
        let claim = start_attempt(
            &doc,
            "finish worker task",
            "subagent:worker",
            "worker:exact",
            600,
            claimed.generation,
        )
        .unwrap();

        let mut stale = claim.clone();
        stale.generation = 0;
        let stale_marker = agent_doc_document::subagent_completion::marker(
            &completion_feedback_key(&stale).unwrap(),
        );
        assert_eq!(
            reconcile_completion_evidence(&doc, &stale_marker).unwrap(),
            0,
            "an unfenced historical result must not attest generation one"
        );

        let mut foreign = claim.clone();
        foreign.worker.as_mut().unwrap().worker_id = "worker:foreign".to_string();
        let foreign_marker = agent_doc_document::subagent_completion::marker(
            &completion_feedback_key(&foreign).unwrap(),
        );
        assert_ne!(
            completion_feedback_key(&claim).unwrap(),
            completion_feedback_key(&foreign).unwrap(),
            "the worker identity is part of exact-attempt attestation"
        );
        assert_eq!(
            reconcile_completion_evidence(&doc, &foreign_marker).unwrap(),
            0,
            "a foreign worker bound to the same owner and generation cannot report"
        );

        let mut unstarted = claim.clone();
        unstarted.worker = None;
        assert!(
            completion_feedback_key(&unstarted).is_err(),
            "an unstarted generated claim cannot manufacture completion evidence"
        );

        let exact = agent_doc_document::subagent_completion::cell(
            &claim.owner,
            &claim.item_text,
            &completion_feedback_key(&claim).unwrap(),
        );
        assert_eq!(reconcile_completion_evidence(&doc, &exact).unwrap(), 1);
        let stored = load_ledger(&doc).unwrap().claims.remove(0);
        assert_eq!(stored.generation, 1);
        assert_eq!(
            stored.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert!(stored.blocks_dispatch(u64::MAX));
    }

    /// `#implementlazilyowned` plan step 9a: every planned claim write is the
    /// immediate effect's own transition, and staging it writes nothing while
    /// the overlay makes the pass read the successor ledger.
    #[test]
    fn planned_claim_writes_match_the_immediate_effects_and_stage_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["finish worker task", "promote me"]);
        let (_, claimed) = claim(&doc, "finish worker task", "subagent:worker", 600).unwrap();
        let running = start_attempt(
            &doc,
            "finish worker task",
            "subagent:worker",
            "worker:exact",
            600,
            claimed.generation,
        )
        .unwrap();
        claim(&doc, "promote me", "subagent:promoter", 600).unwrap();
        let stored = load_ledger(&doc).unwrap();
        let cell = agent_doc_document::subagent_completion::cell(
            &running.owner,
            &running.item_text,
            &completion_feedback_key(&running).unwrap(),
        );
        let promotions = vec![("promote me".to_string(), "promoted".to_string())];

        let overlay = PlannedClaimLedgerOverlay::install(&doc);
        let transfer = plan_transfer_promoted_claims(&doc, &promotions)
            .unwrap()
            .expect("a live claim on a promoted head plans a transfer");
        overlay.stage(&transfer);
        let recover = plan_reconcile_completion_evidence(&doc, &cell).unwrap();
        assert_eq!(
            recover,
            PlannedClaimWrite::RecoverReportedCompletions {
                completion_keys: vec![completion_feedback_key(&running).unwrap()],
            }
        );
        overlay.stage(&recover);
        let release = plan_release_closed_head("finish worker task");
        overlay.stage(&release);

        // The overlay reads the successor; the store is untouched.
        let mut expected = stored.clone();
        transfer.apply_to(&mut expected).unwrap();
        recover.apply_to(&mut expected).unwrap();
        release.apply_to(&mut expected).unwrap();
        assert_ne!(expected, stored, "the fixture must plan a real transition");
        assert_eq!(load_ledger(&doc).unwrap(), expected);
        assert_eq!(load_ledger_read_only(&doc).unwrap(), expected);
        drop(overlay);
        assert_eq!(
            load_ledger(&doc).unwrap(),
            stored,
            "staging wrote the ledger"
        );

        // Applying the planned writes is the same transition as running the
        // immediate effects on an identical ledger.
        for write in [&transfer, &recover, &release] {
            apply_planned_claim_write(&doc, write).unwrap();
        }
        let planned = load_ledger(&doc).unwrap();
        assert_eq!(planned, expected);

        let other_dir = tempfile::tempdir().unwrap();
        let other = write_doc(other_dir.path(), &["finish worker task", "promote me"]);
        store_ledger_for_test(&other, &stored).unwrap();
        transfer_promoted_claims(&other, &promotions).unwrap();
        assert_eq!(reconcile_completion_evidence(&other, &cell).unwrap(), 1);
        release_closed_head(&other, "finish worker task").unwrap();
        assert_eq!(load_ledger(&other).unwrap(), planned);

        // Nothing promoted, or no claims: no write is planned.
        assert_eq!(plan_transfer_promoted_claims(&doc, &[]).unwrap(), None);
        let empty_dir = tempfile::tempdir().unwrap();
        let empty = write_doc(empty_dir.path(), &["unclaimed"]);
        assert_eq!(
            plan_transfer_prompt_identity_admissions(
                &empty,
                &[("unclaimed".to_string(), "unclaimed q-1".to_string())]
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn exact_completion_after_loss_preserves_loss_and_outbox_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["finish lost worker task"]);
        let (_, claimed) =
            claim(&doc, "finish lost worker task", "subagent:lost-worker", 600).unwrap();
        let running = start_attempt(
            &doc,
            "finish lost worker task",
            "subagent:lost-worker",
            "worker:lost-exact",
            600,
            claimed.generation,
        )
        .unwrap();
        mutate_ledger(&doc, |ledger| {
            ledger.claims[0].state = agent_doc_queue::queue_claim::QueueClaimState::Lost;
            Ok(())
        })
        .unwrap();
        let exact = agent_doc_document::subagent_completion::cell(
            &running.owner,
            &running.item_text,
            &completion_feedback_key(&running).unwrap(),
        );

        assert_eq!(reconcile_completion_evidence(&doc, &exact).unwrap(), 1);
        let stored = load_ledger(&doc).unwrap().claims.remove(0);
        assert_eq!(
            stored.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert!(stored.completion_recovered_after_loss);
        assert_eq!(
            stored.projection_marker(),
            agent_doc_document::queue_projection::QueueLifecycleMarker::LostReported
        );
        assert!(stored.blocks_dispatch(u64::MAX));
    }

    fn refusal(err: &anyhow::Error) -> &agent_doc_queue::queue_claim::RefreshRefusal {
        &err.downcast_ref::<QueueClaimRefreshRefused>()
            .unwrap_or_else(|| panic!("expected a typed refresh refusal: {err:#}"))
            .reason
    }

    /// `queue claim --refresh` (qsubattr3): the owner's live claim is
    /// extended in state.db; an unclaimed, expired, or foreign claim is refused
    /// without creating or moving a claim.
    #[test]
    fn refresh_extends_the_owners_live_claim_and_refuses_otherwise() {
        use agent_doc_queue::queue_claim::RefreshRefusal;
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#a]", "do [#b]"]);

        let unclaimed = refresh(&doc, "#a", "subagent:a", 600).unwrap_err();
        assert_eq!(refusal(&unclaimed), &RefreshRefusal::Unclaimed);
        assert!(
            load_ledger(&doc).unwrap().claims.is_empty(),
            "a refused refresh must not create a claim"
        );

        let (_, claimed) = claim(&doc, "#a", "subagent:a", 60).unwrap();
        start_attempt(&doc, "#a", "subagent:a", "worker:a", 60, claimed.generation).unwrap();
        let refreshed = refresh(&doc, "#a", "subagent:a", 7200).unwrap();
        assert!(
            refreshed.expires_at_secs >= claimed.expires_at_secs + 7000,
            "{claimed:?} -> {refreshed:?}"
        );
        assert_eq!(refreshed.claimed_at_secs, claimed.claimed_at_secs);
        assert_eq!(load_ledger(&doc).unwrap().claims[0], refreshed);

        let foreign = refresh(&doc, "do [#a]", "subagent:b", 600).unwrap_err();
        assert_eq!(
            refusal(&foreign),
            &RefreshRefusal::OtherOwner {
                holder: "subagent:a".to_string()
            }
        );
        assert_eq!(load_ledger(&doc).unwrap().claims[0], refreshed);

        // Judged past its reminder window, the same bound owner may refresh;
        // elapsed time is not a lifecycle transition.
        let late = refresh_at(&doc, "#a", "subagent:a", 600, refreshed.expires_at_secs).unwrap();
        assert!(late.expires_at_secs > refreshed.expires_at_secs);

        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains("queue_claim_refresh outcome=refreshed owner=subagent:a"),
            "{ops}"
        );
        assert!(
            ops.contains("queue_claim_refresh outcome=refused reason=other_owner"),
            "{ops}"
        );
    }

    #[test]
    fn start_binds_exactly_one_worker_to_the_exact_generation() {
        use agent_doc_queue::queue_claim::QueueClaimStartRefused;

        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["do [#a]", "do [#b]"]);
        let (_, a) = claim(&doc, "#a", "subagent:a", 60).unwrap();
        let (_, b) = claim(&doc, "#b", "subagent:b", 60).unwrap();

        let stale = start_attempt(
            &doc,
            "#a",
            "subagent:a",
            "worker:one",
            600,
            a.generation + 1,
        )
        .unwrap_err();
        assert!(
            matches!(
                stale.downcast_ref::<QueueClaimStartRefused>(),
                Some(QueueClaimStartRefused::StaleAttempt { .. })
            ),
            "{stale:#}"
        );

        let running =
            start_attempt(&doc, "#a", "subagent:a", "worker:one", 600, a.generation).unwrap();
        assert_eq!(
            running.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert_eq!(
            running
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str()),
            Some("worker:one")
        );
        assert_eq!(
            start_attempt(&doc, "#a", "subagent:a", "worker:one", 600, a.generation,).unwrap(),
            running
        );

        let rebound =
            start_attempt(&doc, "#a", "subagent:a", "worker:two", 600, a.generation).unwrap_err();
        assert!(matches!(
            rebound.downcast_ref::<QueueClaimStartRefused>(),
            Some(QueueClaimStartRefused::AttemptAlreadyBound { .. })
        ));
        let reused =
            start_attempt(&doc, "#b", "subagent:b", "worker:one", 600, b.generation).unwrap_err();
        assert!(matches!(
            reused.downcast_ref::<QueueClaimStartRefused>(),
            Some(QueueClaimStartRefused::WorkerAlreadyBound { .. })
        ));

        let stored = load_ledger(&doc).unwrap();
        assert_eq!(
            stored
                .claims
                .iter()
                .filter(|claim| claim.worker.is_some())
                .count(),
            1
        );
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(ops.contains("queue_claim_start outcome=running"), "{ops}");
        assert!(ops.contains("queue_claim_start outcome=refused"), "{ops}");
    }

    #[test]
    fn overdue_unstarted_claim_is_an_actionable_dispatch_obligation() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &["#subagents do [#gh301]"]);
        let content = std::fs::read_to_string(&doc).unwrap();
        let (_, claim) = claim(&doc, "#gh301", "subagent:gh301", 600).unwrap();

        assert!(
            dispatch_acknowledgement_obligations_for_content_at(
                &doc,
                &content,
                claim.claimed_at_secs + 9,
                10,
            )
            .unwrap()
            .is_empty()
        );
        let obligations = dispatch_acknowledgement_obligations_for_content_at(
            &doc,
            &content,
            claim.claimed_at_secs + 10,
            10,
        )
        .unwrap();
        assert_eq!(obligations.len(), 1);
        let obligation = &obligations[0];
        assert_eq!(obligation.item, "#subagents do [#gh301]");
        assert!(
            obligation.start_command.contains(
                "--item '#gh301' --owner 'subagent:gh301' --generation 1 --worker-id <worker-id>"
            ),
            "{}",
            obligation.start_command,
        );
        assert!(
            obligation
                .release_command
                .contains("--item '#gh301' --generation 1 --requeue"),
            "{}",
            obligation.release_command,
        );

        start_attempt(
            &doc,
            "#gh301",
            "subagent:gh301",
            "worker:gh301",
            600,
            claim.generation,
        )
        .unwrap();
        assert!(
            dispatch_acknowledgement_obligations_for_content_at(
                &doc,
                &content,
                claim.claimed_at_secs + 100,
                10,
            )
            .unwrap()
            .is_empty(),
            "a worker-bound Running attempt is genuinely in flight"
        );
    }

    #[test]
    fn claim_by_hash_id_targets_a_preset_prefixed_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(
            dir.path(),
            &[
                "#gh-fix https://x/issues/110",
                "#subagents do [#preflightdeadline]",
            ],
        );
        let content = std::fs::read_to_string(&doc).unwrap();
        let (_, stored) = claim(&doc, "#preflightdeadline", "subagent:pd", 60).unwrap();
        assert_eq!(stored.item_text, "#subagents do [#preflightdeadline]");
        assert!(
            claimed_items_for_content(&doc, &content).claims("#subagents do [#preflightdeadline]"),
            "the drainability filter must see the claim on the full head"
        );
        assert!(release(&doc, "#preflightdeadline").unwrap().is_some());
        assert!(load_ledger(&doc).unwrap().claims.is_empty());
    }

    /// `#humanfollowupowner`: a human-owned follow-up row (`[operator-verify]`,
    /// no verdict) is refused before any ledger write, by text or by its
    /// generated id; the operator's inline answer makes it claimable again.
    #[test]
    fn claim_refuses_an_unanswered_operator_verify_row() {
        let human = "follow up on an action item from `q-1`: human (reviewer): approve PR #280. [operator-verify] [#q-4837c3f0fb56]";
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(dir.path(), &[human, "agent: rebase PR #280"]);
        for item in [human, "#q-4837c3f0fb56"] {
            let error = claim(&doc, item, "subagent:approve", 60).unwrap_err();
            assert!(
                format!("{error:#}").contains("#humanfollowupowner"),
                "{item}: {error:#}"
            );
        }
        assert!(load_ledger(&doc).unwrap().claims.is_empty());
        claim(&doc, "agent: rebase PR #280", "subagent:rebase", 60).unwrap();

        let answered_dir = tempfile::tempdir().unwrap();
        let answered = format!("{human}: approved, merge it");
        let answered_doc = write_doc(answered_dir.path(), &[answered.as_str()]);
        claim(&answered_doc, &answered, "subagent:merge", 60).unwrap();
    }

    /// GH #304: a lifecycle marker projected onto a requeued head is runtime
    /// state, not operator-authored claim text. Both id-backed and free-text
    /// claims must store and return the marker-free head.
    #[test]
    fn claim_strips_projected_lifecycle_marker_from_stored_text() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_doc(
            dir.path(),
            &["⚠️ do [#upgrade]", "🚧 finish the free-text task"],
        );

        let (_, id_claim) = claim(&doc, "#upgrade", "subagent:upgrade", 60).unwrap();
        assert_eq!(id_claim.item_text, "do [#upgrade]");

        let (_, text_claim) =
            claim(&doc, "finish the free-text task", "subagent:free-text", 60).unwrap();
        assert_eq!(text_claim.item_text, "finish the free-text task");

        let ledger = load_ledger(&doc).unwrap();
        assert_eq!(
            ledger
                .claims
                .iter()
                .map(|claim| claim.item_text.as_str())
                .collect::<Vec<_>>(),
            vec!["do [#upgrade]", "finish the free-text task"]
        );

        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.lines()
                .any(|line| line.contains("queue_claim") && line.contains("item_bytes=13")),
            "the claim log measures canonical stored text, not the shorter #id argument: {ops}"
        );
    }
}
