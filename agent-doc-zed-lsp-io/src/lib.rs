//! The binary-hosted agent-doc editor bridge: a supplemental Markdown
//! language server over stdio (`editors/EDITOR-API.md` section 3).
//!
//! `agent-doc editor-lsp --editor <kind>` serves any LSP client (Neovim, Vim,
//! Emacs); `agent-doc zed-lsp` is the Zed alias. The server is registered
//! beside the editor's own Markdown support rather than defining a competing
//! `.md` language. A buffer enters agent-doc mode only while its current text
//! has parseable frontmatter with a non-empty `agent_doc_session`. Every other
//! Markdown buffer is a strict no-op.

mod extensions;
mod handoff;
mod input;
mod liveness;
mod queue_tree_view;
mod session;
mod surface;
mod text_sync;
mod tree_status_action;

pub use session::{BridgeCommand, BridgeOptions};

use agent_doc_document_realtime::crdt_relay::delivery_history_lineage_mismatch;
use agent_doc_document_realtime::editor_contract::{
    BridgeEditorKind, DOCUMENT_ONLY_LAYOUT_AUTHORITY, PEER_REPLICA_PULL_CAPABILITY,
};
use agent_doc_merge::captured_splice::CapturedSpliceBatch;
use agent_doc_merge::captured_splice_request::{
    registration_contained, registration_rebase, single_splice,
};
use agent_doc_merge::crdt_sync::{DivergentHistory, ReplicaState};
use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use extensions::{
    Attachment, Caret, CaretParams, Delivery, DocumentState, DocumentStateIdentifier,
    PersistCurrentRequest, PersistCurrentResult, PersistDecision, QueueViewError, QueueViewParams,
};
use handoff::{BinaryObservation, BinaryWatch, HandoffDocument, HandoffState};
use input::{LspInput, ReadOutcome, take_frame};
use serde::Deserialize;
use serde_json::{Value, json};
use session::{
    ApplyWorkspaceEditResult, DidChangeParams, DidOpenParams, InitializeParams, NegotiatedSession,
};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(test)]
use text_sync::TextDelta;
use text_sync::{
    BufferStep, ChangeRole, PositionEncoding, apply_range_change, classify_did_change,
    lsp_position_at, minimal_text_delta,
};

const PULL_INTERVAL: Duration = Duration::from_millis(250);

/// How often a peer-pull-capable bridge asks which of its registrations lack
/// a replica. The first ask is immediate. The capability token stays out of
/// this file: Zed's adapter scan treats a literal here as an advertisement,
/// and Zed's column is still staged.
const PEER_REPLICA_PULL_INTERVAL: Duration = Duration::from_secs(2);

/// Code points strictly before a UTF-8 byte offset. Token offsets are on
/// character boundaries; a mid-character offset floors to the previous one.
fn code_points_before(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    let byte = if text.is_char_boundary(byte) {
        byte
    } else {
        text.char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index < byte)
            .last()
            .unwrap_or(0)
    };
    text[..byte].chars().count()
}

/// How long a `didClose` keeps its registration in case the client reopens
/// the buffer (`editors/EDITOR-API.md` section 3.8). Neovim, Vim and eglot
/// report a reload from disk as a reopen, `didClose` and then `didOpen`,
/// back to back. Leaving the relay at the `didClose` would leave a document
/// with nothing uncommitted with no editor: the controller drops its copy,
/// and the `didOpen` registers again from the disk and adopts another
/// program's write. A close the client does not follow with an open within
/// this window deregisters as before, so a document a program writes while
/// no editor holds it is loaded from the disk at its next open.
const REOPEN_GRACE: Duration = Duration::from_secs(2);

/// How long a `workspace/applyEdit` may go unanswered before the bridge
/// stops waiting for it and projects the replica again.
const APPLY_EDIT_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Consecutive `applied: false` answers after which the bridge stops
/// re-projecting until the editor buffer changes again.
const MAX_APPLY_REJECTIONS: u32 = 8;

/// `#divergentapplyreregister`: minimum gap between immediate re-registers of
/// one document after its replica refused a delivery as a divergent CRDT
/// history (FFI -4). One re-register installs a full bootstrap in the
/// controller's current history, so a second refusal inside the window means
/// the controller keeps encoding against another one. Inside the window the
/// refusal falls back to the controller's redelivery budget and lineage
/// retirement. Mirrors the JetBrains and VS Code constant.
const DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS: u64 = 30_000;

/// Whether a divergent-history re-register is allowed now.
///
/// A clock rollback (`now_ms < last`) permits the re-register instead of
/// suppressing it until the wall clock catches the stamp.
fn divergent_history_reregister_due(now_ms: u64, last_attempt_ms: Option<u64>) -> bool {
    match last_attempt_ms {
        None => true,
        Some(last) => {
            now_ms < last
                || now_ms.saturating_sub(last) >= DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS
        }
    }
}

fn unix_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// What one pulled delivery did to the open replica.
enum PulledUpdateEffect {
    /// `#deliverylineagestamp`: another history, refused before decode.
    /// Re-register immediately; this is not the -4 window.
    LineageMismatch,
    /// FFI -4. The document is marked. The caller runs the guarded re-register
    /// and does not project this batch.
    DivergentHistory,
    /// Already marked. Nothing in this pull was applied.
    AlreadyDivergent,
    /// Same-history updates. `changed` is false when the pull had nothing to apply.
    Applied { changed: bool },
}

/// Apply one `replica_pull` body, or refuse it.
///
/// A replica already marked divergent is not touched, even when this pull is
/// empty: the mark outlives the refused delivery.
fn apply_pulled_updates(document: &mut OpenDocument, data: &Value) -> PulledUpdateEffect {
    if document.history_divergent {
        return PulledUpdateEffect::AlreadyDivergent;
    }
    let Some(updates) = data.get("updates").and_then(Value::as_array) else {
        return PulledUpdateEffect::Applied { changed: false };
    };
    let pull_history_lineage = data.get("history_lineage").and_then(Value::as_str);
    let mut changed = false;
    for update in updates {
        // `#deliverylineagestamp`: an update stamped with another CRDT history
        // than this replica's registration is refused before it is decoded,
        // even when every op id is new here.
        let stamped = update
            .get("history_lineage")
            .and_then(Value::as_str)
            .or(pull_history_lineage);
        if delivery_history_lineage_mismatch(document.history_lineage.as_deref(), stamped) {
            return PulledUpdateEffect::LineageMismatch;
        }
        let Some(origin) = update.get("origin").and_then(Value::as_u64) else {
            continue;
        };
        if origin == document.client_id {
            continue;
        }
        let Some(bytes) = update
            .get("update_b64")
            .and_then(Value::as_str)
            .and_then(|encoded| BASE64_STANDARD.decode(encoded).ok())
        else {
            continue;
        };
        match document.replica.apply_update_verified(&bytes) {
            Ok(()) => changed = true,
            // `#replicapositiondrift`: encoded against another CRDT history.
            // Leave the buffer alone. The caller re-registers, inside the
            // one-per-document window.
            Err(error) if error.is::<DivergentHistory>() => {
                document.history_divergent = true;
                return PulledUpdateEffect::DivergentHistory;
            }
            Err(_) => continue,
        }
    }
    PulledUpdateEffect::Applied { changed }
}

enum DivergentReregisterDecision {
    NotDivergent,
    /// An in-flight editor edit. Do not stamp the window.
    Deferred,
    /// Inside the window. Leave the member for controller lineage retirement.
    Suppressed {
        since_last_ms: u64,
    },
    /// Stamp `now_ms` and re-register from the visible buffer.
    Attempt {
        visible: String,
    },
}

fn divergent_reregister_decision(
    document: &OpenDocument,
    now_ms: u64,
    last_attempt_ms: Option<u64>,
) -> DivergentReregisterDecision {
    if !document.history_divergent {
        return DivergentReregisterDecision::NotDivergent;
    }
    // The shadow is the visible buffer. An in-flight `workspace/applyEdit`
    // means that buffer has not echoed yet, so the swap is not stable.
    if document.pending_apply_target.is_some() {
        return DivergentReregisterDecision::Deferred;
    }
    if !divergent_history_reregister_due(now_ms, last_attempt_ms) {
        return DivergentReregisterDecision::Suppressed {
            since_last_ms: now_ms.saturating_sub(last_attempt_ms.unwrap_or(now_ms)),
        };
    }
    DivergentReregisterDecision::Attempt {
        visible: document.shadow.clone(),
    }
}

/// Minimum gap between re-registers of one document after a pull says the
/// controller lost its membership. A successful re-register makes the next
/// pull succeed, and a refused one drops the document until the buffer
/// changes, so this only bounds a controller that keeps losing it.
const MEMBERSHIP_REREGISTER_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// The first and the longest gap between registration attempts
/// of an open buffer the controller did not answer. The gap doubles after each
/// failure, so a controller that is down for good costs one request per
/// [`ATTACH_RETRY_MAX`].
const ATTACH_RETRY_MIN: Duration = Duration::from_millis(500);
const ATTACH_RETRY_MAX: Duration = Duration::from_secs(30);

/// Why [`Server::register`] left a buffer unregistered.
enum AttachFailure {
    /// The controller did not answer, or did not take the buffer's edits.
    /// The buffer is still open, so the idle poll registers it again.
    Retry(String),
    /// Asking again with the same buffer cannot succeed.
    Final(String),
}

/// An open session buffer whose registration is owed ([`ATTACH_RETRY_MIN`]).
struct AttachRetry {
    base: AttachBase,
    due: Instant,
    wait: Duration,
}

impl AttachRetry {
    /// The retry after a failed attempt at `now`; `previous` is the one that
    /// attempt was made for.
    fn after(previous: Option<&Self>, base: AttachBase, now: Instant) -> Self {
        let wait = previous.map_or(ATTACH_RETRY_MIN, |previous| {
            previous.wait.saturating_mul(2).min(ATTACH_RETRY_MAX)
        });
        Self {
            base,
            due: now + wait,
            wait,
        }
    }
}

/// How long one `replica_update` may take: the first attempt, and the longest
/// one after failures. A slow controller still applies an update the bridge
/// gave up on, so each retry allows it more time instead of piling up.
const PUBLISH_BUDGET_MIN: Duration =
    agent_doc_controller_io::project_controller::CRDT_REPLICA_RPC_TIMEOUT;
const PUBLISH_BUDGET_MAX: Duration = Duration::from_secs(10);
/// The first and the longest gap before unacknowledged edits are sent again.
const PUBLISH_RETRY_MIN: Duration = Duration::from_millis(250);
const PUBLISH_RETRY_MAX: Duration = Duration::from_secs(4);

/// `#q-a1916b38ef89`: local edits of a replica that no `replica_update` answer
/// has acknowledged.
///
/// A timed-out request does not say whether the controller applied it. The
/// edits are in the replica under their own op ids and applying them again
/// changes nothing, so the retry sends everything since `frontier` as one
/// update. Until that is acknowledged the bridge does not pull: a `replace`
/// answer would project a canonical that lacks these edits over the buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnpublishedEdits {
    /// The replica's state vector before the oldest unacknowledged edit.
    frontier: Vec<u8>,
    due: Instant,
    failures: u32,
}

impl UnpublishedEdits {
    /// Edits a previous image left unacknowledged: due at once.
    fn carried(frontier: Vec<u8>) -> Self {
        Self {
            frontier,
            due: Instant::now(),
            failures: 0,
        }
    }

    fn after_failure(frontier: Vec<u8>, failures: u32, now: Instant) -> Self {
        let wait = PUBLISH_RETRY_MIN
            .saturating_mul(1 << failures.saturating_sub(1).min(8))
            .min(PUBLISH_RETRY_MAX);
        Self {
            frontier,
            due: now + wait,
            failures,
        }
    }

    fn budget(failures: u32) -> Duration {
        PUBLISH_BUDGET_MIN
            .saturating_mul(1 << failures.min(8))
            .min(PUBLISH_BUDGET_MAX)
    }
}

/// What became of the edits [`publish_edits`] was asked to publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishOutcome {
    /// The controller holds every local edit of the replica.
    Acknowledged,
    /// The controller answered that it did not take them.
    Refused(ReplicaRefusalReason),
    /// Not known to be applied; [`OpenDocument::unpublished`] holds them.
    Owed,
}

/// Publish the replica's local edits since `before`, together with every
/// earlier one still unacknowledged. `send` performs one `replica_update`
/// within the given time; it is not called while a retry is not due, unless
/// `force`.
fn publish_edits(
    document: &mut OpenDocument,
    before: Vec<u8>,
    now: Instant,
    force: bool,
    send: impl FnOnce(&OpenDocument, Vec<u8>, Duration) -> Result<Value>,
) -> PublishOutcome {
    let (frontier, failures) = match document.unpublished.take() {
        Some(owed) if !force && now < owed.due => {
            document.unpublished = Some(owed);
            return PublishOutcome::Owed;
        }
        Some(owed) => (owed.frontier, owed.failures),
        None => (before, 0),
    };
    let sent = match document.replica.diff(&frontier) {
        Ok(update) if update.is_empty() => return PublishOutcome::Acknowledged,
        Ok(update) => send(document, update, UnpublishedEdits::budget(failures)),
        Err(error) => Err(error),
    };
    match sent.map(|reply| PullReply::parse(&reply)) {
        Ok(PullReply::Refused(reason)) => PublishOutcome::Refused(reason),
        Ok(PullReply::Replace | PullReply::Delta) => PublishOutcome::Acknowledged,
        Err(error) => {
            let failures = failures.saturating_add(1);
            eprintln!(
                "[editor-lsp] {} edits not acknowledged; failures={failures} \
                 action=send_again reason={error:#} (#q-a1916b38ef89)",
                document.uri
            );
            // The attempt itself may have taken seconds.
            document.unpublished = Some(UnpublishedEdits::after_failure(
                frontier,
                failures,
                now.max(Instant::now()),
            ));
            PublishOutcome::Owed
        }
    }
}

/// [`publish_edits`]' transport.
fn send_replica_update(
    document: &OpenDocument,
    update: Vec<u8>,
    budget: Duration,
) -> Result<Value> {
    controller_replica_request_within(
        &document.project_root,
        &document.file,
        "replica_update",
        &document.identity,
        &document.source,
        json!({ "update_b64": BASE64_STANDARD.encode(update) }),
        budget,
    )
}

/// `replica_pull`'s answer (`editors/CRDT-REPLICA-WIRE.md` sections 3 and 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullReply {
    /// `kind: replace`: the controller asks for a re-bootstrap from canonical.
    Replace,
    /// `refused: true`.
    Refused(ReplicaRefusalReason),
    /// `kind: delta` (or an older body without `kind`): updates to apply.
    Delta,
}

/// The `reason` of a refused replica request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReplicaRefusalReason {
    /// No editor authority is attached: only a register may start one.
    DetachedAuthority,
    /// The identity belongs to an earlier controller generation.
    MissingReplica,
    /// Any other reason: terminal for this document (wire section 4).
    #[serde(other)]
    Terminal,
}

impl ReplicaRefusalReason {
    /// The controller no longer holds this replica's membership, as after a
    /// relaunch. The client action is to re-register (wire section 4).
    const fn membership_lost(self) -> bool {
        matches!(self, Self::DetachedAuthority | Self::MissingReplica)
    }
}

#[derive(Deserialize)]
struct PullReplyShape {
    #[serde(default)]
    refused: bool,
    #[serde(default)]
    reason: Option<ReplicaRefusalReason>,
    #[serde(default)]
    kind: Option<PullReplyKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PullReplyKind {
    Replace,
    Delta,
    #[serde(other)]
    Other,
}

impl PullReply {
    fn parse(data: &Value) -> Self {
        let Ok(shape) = PullReplyShape::deserialize(data) else {
            return Self::Delta;
        };
        if shape.refused {
            return Self::Refused(shape.reason.unwrap_or(ReplicaRefusalReason::Terminal));
        }
        match shape.kind {
            Some(PullReplyKind::Replace) => Self::Replace,
            _ => Self::Delta,
        }
    }
}

/// What a registration measures the visible buffer against
/// (`editors/EDITOR-API.md` section 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachBase {
    /// The disk revision. What the buffer changed since it is operator text
    /// the controller may not hold (typed while the bridge or the controller
    /// was down); it rolls forward onto canonical instead of being rolled
    /// back. A buffer that shows the disk revision is only a delivery target.
    Disk,
    /// Canonical itself: the controller asked for this re-bootstrap
    /// (`kind: replace`), so the buffer is only a delivery target.
    Canonical,
}

/// How a registration reconciles the visible buffer with the canonical text
/// it bootstrapped. The editor text is the base: canonical changes the
/// buffer lacks roll forward onto it, and the buffer is never rolled back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpeningReconcile {
    /// The buffer holds no operator edit canonical lacks: project canonical
    /// downstream (`attach_bootstrap_from_canonical`).
    ProjectCanonical,
    /// The operator edits rebased onto canonical: forward these
    /// canonical-relative splices, then project the merge downstream.
    RollForward(CapturedSpliceBatch),
    /// The operator edits overlap canonical's own changes, so no clean merge
    /// exists. The visible buffer wins: forward the splice from canonical to
    /// it.
    KeepVisible(CapturedSpliceBatch),
}

impl OpeningReconcile {
    fn label(&self) -> &'static str {
        match self {
            Self::ProjectCanonical => "project_canonical",
            Self::RollForward(_) => "roll_forward",
            Self::KeepVisible(_) => "keep_visible",
        }
    }

    /// The canonical-relative splices to publish upstream, if any.
    fn forwarded(&self) -> Option<&CapturedSpliceBatch> {
        match self {
            Self::ProjectCanonical => None,
            Self::RollForward(batch) | Self::KeepVisible(batch) => Some(batch),
        }
    }
}

/// `#editortruthrollforward`: reconcile a registration. `base` is what the
/// buffer was opened from (the disk revision), or `None` when the buffer is
/// only a delivery target.
fn opening_reconcile(base: Option<&str>, visible: &str, canonical: &str) -> OpeningReconcile {
    let Some(base) = base else {
        return OpeningReconcile::ProjectCanonical;
    };
    if visible == canonical
        || visible == base
        || registration_contained(base, visible, canonical, false).unwrap_or(false)
    {
        return OpeningReconcile::ProjectCanonical;
    }
    match registration_rebase(base, visible, canonical) {
        Ok(batch) if batch.resulting_text == canonical => OpeningReconcile::ProjectCanonical,
        Ok(batch) => OpeningReconcile::RollForward(batch),
        Err(_) => OpeningReconcile::KeepVisible(single_splice(canonical, visible)),
    }
}

/// What a `didChange` is with respect to the disk ([`disk_reload`],
/// `editors/EDITOR-API.md` section 3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskReload {
    /// Not a reload: an operator edit, an echo, or any change of a buffer
    /// that was already modified.
    No,
    /// The client reloaded another program's write into an unmodified
    /// buffer, and the replica does not hold that text.
    Foreign,
    /// A reload whose text the replica already holds (the controller wrote
    /// the disk itself): nothing to adopt and nothing to reopen.
    AlreadyHeld,
}

/// Whether a `didChange` is the client reloading
/// another program's disk write into an unmodified buffer, as Zed does
/// silently. `baseline` is the disk revision the buffer last matched (read at
/// registration, named by `didSave`), `shadow` the buffer before the change,
/// `visible` after it. `disk` reads the file now; it runs only for a change of
/// an unmodified buffer, so typing into a modified buffer never reads the disk.
///
/// The rule needs all three: the buffer was unmodified (`shadow` equals the
/// baseline, the only state Zed reloads without asking), the change lands on
/// exactly the bytes the disk holds at that moment, and those bytes differ from
/// the baseline (another program wrote since). An operator who types after a
/// save never matches: the disk still equals the baseline, so no edit of that
/// buffer can both change it and equal the disk. Retyping a deleted line back
/// to the saved text does not match either, because the buffer before that
/// keystroke was already modified.
fn disk_reload(
    baseline: Option<&str>,
    shadow: &str,
    replica: &str,
    visible: &str,
    disk: impl FnOnce() -> Option<String>,
) -> DiskReload {
    if baseline != Some(shadow) || visible == shadow {
        return DiskReload::No;
    }
    if disk().as_deref() != Some(visible) {
        return DiskReload::No;
    }
    if visible == replica {
        DiskReload::AlreadyHeld
    } else {
        DiskReload::Foreign
    }
}

/// The disk revision a registering buffer is measured against, whichever base
/// reconciles it, and the answer of `register`.
///
/// The order is the contract. Once the controller holds the registration,
/// another program's write is a foreign one. A baseline read after that could
/// already hold such a write: [`disk_reload`] would then see a modified buffer,
/// and the client's reload of the write would be published as operator text.
fn baseline_then_register<T>(
    file: &Path,
    register: impl FnOnce() -> Result<T>,
) -> (Option<String>, Result<T>) {
    let baseline = std::fs::read_to_string(file).ok();
    (baseline, register())
}

/// Set by the Zed extension: the version in `editors/zed/extension.toml` of
/// the extension that launched this server.
pub const ZED_EXTENSION_VERSION_ENV: &str = "AGENT_DOC_ZED_EXTENSION_VERSION";

struct OpenDocument {
    uri: String,
    /// The controller request `source`: `<kind>_lsp`.
    source: String,
    /// The editor's last `textDocument` version: what a versioned
    /// `workspace/applyEdit` names, so a buffer that moved on refuses it.
    version: Option<i64>,
    file: PathBuf,
    project_root: PathBuf,
    identity: String,
    client_id: u64,
    /// `#deliverylineagestamp`: the CRDT history the registration bootstrapped
    /// [`Self::replica`] from; `None` from a controller that predates the stamp.
    history_lineage: Option<String>,
    replica: ReplicaState,
    shadow: String,
    pending_apply_target: Option<String>,
    /// `#divergentapplyreregister`: a delivery was refused as another CRDT
    /// history (FFI -4). Later polls must not apply to this replica; they
    /// retry a guarded re-register instead. Outlives the refused delivery.
    history_divergent: bool,
    /// The `workspace/applyEdit` request awaiting its answer. Only one is
    /// in flight per document: a second edit computed against the same
    /// buffer would be refused or, by an unversioned client, applied twice.
    pending_apply_request: Option<u64>,
    pending_apply_sent_at: Option<Instant>,
    /// Consecutive `applied: false` answers; reset by the next editor change.
    apply_rejections: u32,
    /// The replica holds text the editor has not been sent yet.
    projection_owed: bool,
    /// The add tag of this document's `Open` on the reliable-sync liveness
    /// plane (`liveness.rs`), once published; `None` while the kind does not
    /// join the plane or the publish has not reached the controller yet.
    liveness_tag: Option<String>,
    /// [`disk_reload`]: the disk revision the buffer last matched,
    /// read at registration and named by each `didSave`. A buffer whose
    /// shadow equals it is unmodified, the only state a client reloads from
    /// disk without asking ([`disk_reload`]).
    disk_baseline: Option<String>,
    /// Local edits no answer has acknowledged yet.
    unpublished: Option<UnpublishedEdits>,
    /// The last `replica_pull` got no answer, and that was logged.
    pull_failing: bool,
}

/// One open editor buffer, as the editor last reported it. Incremental
/// changes apply to this text.
struct EditorBuffer {
    text: String,
    version: Option<i64>,
}

impl OpenDocument {
    /// The `workspace/applyEdit` request id awaiting its answer, unless it
    /// has waited longer than [`APPLY_EDIT_ANSWER_TIMEOUT`].
    fn apply_in_flight(&self, now: Instant) -> bool {
        self.pending_apply_request.is_some()
            && self
                .pending_apply_sent_at
                .is_some_and(|sent| now.saturating_duration_since(sent) < APPLY_EDIT_ANSWER_TIMEOUT)
    }
}

pub fn run(options: BridgeOptions) -> Result<()> {
    // The probe child of a binary handoff: validate the exact file the
    // running server wrote, answer, and never touch stdin or the controller.
    if let Some(path) = std::env::var_os(handoff::HANDOFF_CHECK_ENV) {
        let verdict = handoff::check_handoff_file(Path::new(&path))?;
        println!("{verdict}");
        return Ok(());
    }
    let resumed = take_resumed_session();
    let binary_watch = BinaryWatch::for_current_exe(Instant::now());
    #[cfg(unix)]
    let input = input::StdinFd;
    #[cfg(not(unix))]
    let input = input::ChunkInput::spawn_reader(std::io::stdin());
    let mut server = Server::with_options(std::io::stdout(), input, options);
    server.binary_watch = binary_watch;
    if let Some(session) = resumed {
        server.resume(session);
    }
    server.serve()
}

/// Adopt the session a previous image of this process handed over, if any.
///
/// Losing it is recoverable, not fatal: Zed re-sends each open buffer on its
/// next change, and `did_change` attaches a buffer this server does not know.
fn take_resumed_session() -> Option<handoff::ResumedSession> {
    let path = std::env::var_os(handoff::HANDOFF_ENV)?;
    // SAFETY: still single-threaded; nothing else reads the environment yet.
    unsafe { std::env::remove_var(handoff::HANDOFF_ENV) };
    let path = PathBuf::from(path);
    let state = handoff::read_handoff_file(&path);
    let _ = std::fs::remove_file(&path);
    match state.and_then(|state| {
        let from_version = state.from_version.clone();
        state
            .restore(Some(std::process::id()))
            .map(|session| (from_version, session))
    }) {
        Ok((from_version, session)) => {
            eprintln!(
                "zed_lsp_binary_handoff status=resumed pid={} from_version={} to_version={} documents={} pending_input_bytes={}",
                std::process::id(),
                from_version,
                env!("CARGO_PKG_VERSION"),
                session.documents.len(),
                session.pending_input.len(),
            );
            Some(session)
        }
        Err(error) => {
            eprintln!(
                "zed_lsp_binary_handoff status=resume_failed pid={} error={error:#} action=serve_fresh_and_reattach_on_next_change",
                std::process::id(),
            );
            None
        }
    }
}

struct Server<W, I> {
    writer: W,
    input: I,
    options: BridgeOptions,
    /// What `initialize` negotiated.
    session: NegotiatedSession,
    /// Bytes read from Zed that do not yet form a complete frame.
    pending_input: Vec<u8>,
    documents: HashMap<String, OpenDocument>,
    /// Documents the client closed less than [`REOPEN_GRACE`] ago, still
    /// registered, by URI, with the instant of their `didClose`. A `didOpen`
    /// of one resumes it ([`Self::resume_reopened`]); the serve loop retires
    /// the rest once the window passes.
    closing: HashMap<String, (OpenDocument, Instant)>,
    /// Every open buffer's text, which incremental changes apply to.
    /// `#queuetreegutter`: queue tree folding ranges and inlay hints read the
    /// agent-doc-mode buffers here, so the view never depends on controller
    /// registration.
    buffers: HashMap<String, EditorBuffer>,
    next_request_id: u64,
    shutdown_requested: bool,
    binary_watch: Option<BinaryWatch>,
    /// `#divergentapplyreregister`: last divergent-history re-register attempt
    /// per document URI. Survives the detach and attach that replace the
    /// document, and is carried through binary handoff.
    divergent_history_reregister_at_ms: HashMap<String, u64>,
    /// Last membership-loss re-register per document URI. Process-local: a
    /// replacement image may re-register at once.
    membership_reregister_at: HashMap<String, Instant>,
    /// `agent-doc/caret`: the caret last published as each attached
    /// document's presence.
    carets: HashMap<String, Caret>,
    /// `agent-doc/persistCurrent` requests awaiting their answer, by request
    /// id: the document each names and the revision it asked to save.
    persist_requests: HashMap<u64, (String, PersistCurrentRequest)>,
    /// `agent-doc/documentState`: the state last sent per session buffer.
    document_states: HashMap<String, DocumentState>,
    /// Last `peer_replicas_missing` ask. Process-local: a replacement image
    /// may ask at once.
    peer_replica_pull_at: Option<Instant>,
    /// Editor URI -> registration that still owns it. A `:file` onto a path
    /// the controller cannot read keeps the old registration and serves the
    /// editor's new URI from it, so the next incremental splice is not
    /// dropped. Process-local, like the pull stamp: a replacement image
    /// loses it. Neovim's `:w` then `didClose`s this owner; that close
    /// registers the new path and retires the old one.
    pending_renames: HashMap<String, String>,
    /// Open session buffers whose registration failed, by
    /// URI. Process-local, like the pull stamp.
    attach_retries: HashMap<String, AttachRetry>,
    /// A complete Neovim `nvim_winlayout` snapshot has been derived. Fresh
    /// registrations stay document-only until then.
    measured_layout: bool,
    /// Last pull of deferred-clear and `input_required` notices.
    turn_notice_at: Option<Instant>,
    /// The generation the last registration's identity named: Unix
    /// milliseconds, so it also grows across a binary handoff.
    registration_generation: u64,
}

impl<W: Write, I: LspInput> Server<W, I> {
    #[cfg(test)]
    fn new(writer: W, input: I) -> Self {
        Self::with_options(writer, input, BridgeOptions::zed())
    }

    fn with_options(writer: W, input: I, options: BridgeOptions) -> Self {
        Self {
            writer,
            input,
            options,
            session: NegotiatedSession::default(),
            pending_input: Vec::new(),
            documents: HashMap::new(),
            closing: HashMap::new(),
            buffers: HashMap::new(),
            next_request_id: 1,
            shutdown_requested: false,
            binary_watch: None,
            divergent_history_reregister_at_ms: HashMap::new(),
            membership_reregister_at: HashMap::new(),
            carets: HashMap::new(),
            persist_requests: HashMap::new(),
            document_states: HashMap::new(),
            peer_replica_pull_at: None,
            pending_renames: HashMap::new(),
            attach_retries: HashMap::new(),
            measured_layout: false,
            turn_notice_at: None,
            registration_generation: 0,
        }
    }

    fn resume(&mut self, session: handoff::ResumedSession) {
        self.next_request_id = session.next_request_id;
        self.shutdown_requested = session.shutdown_requested;
        // Carried bytes precede anything Zed writes after the handoff.
        let mut pending = session.pending_input;
        pending.append(&mut self.pending_input);
        self.pending_input = pending;
        for document in session.documents {
            self.documents.insert(document.uri.clone(), document);
        }
        for stamp in session.divergent_history_reregister_at_ms {
            self.divergent_history_reregister_at_ms
                .insert(stamp.uri, stamp.at_ms);
        }
        self.session = session.session;
        for buffer in session.buffers {
            self.buffers.insert(
                buffer.uri,
                EditorBuffer {
                    text: buffer.text,
                    version: buffer.version,
                },
            );
        }
        // A v1 image carried no buffer list; its attached documents' shadows
        // are the buffers they show.
        for document in self.documents.values() {
            self.buffers
                .entry(document.uri.clone())
                .or_insert_with(|| EditorBuffer {
                    text: document.shadow.clone(),
                    version: document.version,
                });
        }
    }

    /// The editor kind this session serves, once `initialize` resolved it.
    fn editor_kind(&self) -> Option<BridgeEditorKind> {
        self.session.editor_kind(self.options)
    }

    fn serve(mut self) -> Result<()> {
        'serve: loop {
            while let Some(message) = take_frame(&mut self.pending_input)? {
                if self.handle_message(message)? {
                    break 'serve;
                }
            }
            self.retire_closed(Some(Instant::now()));
            self.publish_document_states();
            match self
                .input
                .read_available(&mut self.pending_input, PULL_INTERVAL)?
            {
                ReadOutcome::Data => {}
                ReadOutcome::Timeout => {
                    self.retry_attaches(Instant::now());
                    self.ensure_liveness_registrations();
                    self.poll_remote_updates();
                    self.peer_replica_pull(Instant::now());
                    self.publish_document_states();
                    self.poll_turn_notices();
                    self.pick_up_replaced_binary(Instant::now());
                }
                ReadOutcome::Eof => break,
            }
        }
        self.detach_all();
        Ok(())
    }

    /// Hand the session to a replaced launch binary (`editors/SPEC.md`
    /// section 13). Runs only between handled messages, so every byte Zed has
    /// written is in the pipe or in `pending_input`.
    fn pick_up_replaced_binary(&mut self, now: Instant) {
        if self.shutdown_requested || !self.input.handoff_safe() {
            return;
        }
        let Some(watch) = self.binary_watch.as_mut() else {
            return;
        };
        let BinaryObservation::Replaced(identity) = watch.observe(now) else {
            return;
        };
        let candidate = watch.path().to_path_buf();
        // The handoff carries attached documents only; a close still in its
        // reopen window leaves the relay now.
        self.retire_closed(None);
        let state = self.handoff_state();
        let refusal = match handoff::write_handoff_file(&state) {
            Err(error) => error,
            Ok(path) => match handoff::probe_replacement(&candidate, &path) {
                Err(error) => {
                    let _ = std::fs::remove_file(&path);
                    error
                }
                Ok(()) => {
                    eprintln!(
                        "zed_lsp_binary_handoff status=exec pid={} binary={} documents={} pending_input_bytes={}",
                        std::process::id(),
                        candidate.display(),
                        state.documents.len(),
                        self.pending_input.len(),
                    );
                    let error = handoff::exec_replacement(&candidate, &path);
                    let _ = std::fs::remove_file(&path);
                    error
                }
            },
        };
        if let Some(watch) = self.binary_watch.as_mut() {
            watch.refuse(identity);
        }
        eprintln!(
            "zed_lsp_binary_handoff status=refused pid={} binary={} error={refusal:#} action=restart_prompt",
            std::process::id(),
            candidate.display(),
        );
        let _ = self.send(restart_prompt(&candidate, &refusal));
    }

    fn handoff_state(&self) -> HandoffState {
        HandoffState {
            schema: handoff::HANDOFF_SCHEMA.to_string(),
            from_pid: std::process::id(),
            from_version: env!("CARGO_PKG_VERSION").to_string(),
            next_request_id: self.next_request_id,
            shutdown_requested: self.shutdown_requested,
            pending_input_b64: BASE64_STANDARD.encode(&self.pending_input),
            documents: self
                .documents
                .values()
                .map(HandoffDocument::capture)
                .collect(),
            divergent_history_reregister_at_ms: self
                .divergent_history_reregister_at_ms
                .iter()
                .map(|(uri, at_ms)| handoff::DivergentReregisterStamp {
                    uri: uri.clone(),
                    at_ms: *at_ms,
                })
                .collect(),
            session: Some(handoff::HandoffSession::capture(&self.session)),
            buffers: self
                .buffers
                .iter()
                .map(|(uri, buffer)| handoff::HandoffBuffer {
                    uri: uri.clone(),
                    text: buffer.text.clone(),
                    version: buffer.version,
                })
                .collect(),
        }
    }

    fn handle_message(&mut self, message: Value) -> Result<bool> {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").cloned();
        match method {
            Some("initialize") => {
                let params = message
                    .get("params")
                    .cloned()
                    .and_then(|params| serde_json::from_value::<InitializeParams>(params).ok())
                    .unwrap_or_default();
                self.session = NegotiatedSession::from_initialize(&params);
                if let Some(id) = id {
                    if self.editor_kind().is_none() {
                        self.error(
                            id,
                            -32602,
                            "agent-doc editor-lsp needs --editor <zed|nvim|vim|emacs> or a clientInfo.name naming one",
                        )?;
                    } else {
                        let result = self.initialize_result();
                        self.respond(id, result)?;
                    }
                }
            }
            Some("shutdown") => {
                self.shutdown_requested = true;
                if let Some(id) = id {
                    self.respond(id, Value::Null)?;
                }
            }
            Some("exit") => return Ok(true),
            Some("textDocument/didOpen") => {
                if let Some(params) = message
                    .get("params")
                    .cloned()
                    .and_then(|params| serde_json::from_value::<DidOpenParams>(params).ok())
                {
                    self.did_open(params);
                }
            }
            Some("textDocument/didChange") => {
                if let Some(params) = message
                    .get("params")
                    .cloned()
                    .and_then(|params| serde_json::from_value::<DidChangeParams>(params).ok())
                {
                    self.did_change(params);
                }
            }
            Some("textDocument/didSave") => {
                if let Some(params) = message.get("params") {
                    self.did_save(params);
                }
            }
            Some("textDocument/didClose") => {
                if let Some(uri) = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    // A missing-path :file kept the registration on the old
                    // URI. A buffer wipe names the editor's current URI, so
                    // that close parks the owner. Neovim's :w names the
                    // original URI and then didOpen of the new path, after
                    // the write has created the file. Register that path and
                    // retire the old one. Parking the owner cannot be resumed
                    // by an open of a different URI, and the grace would drop
                    // the controller's copy.
                    if let Some(owner) = self.pending_renames.get(&uri).cloned() {
                        self.buffers.remove(&uri);
                        self.buffers.remove(&owner);
                        self.park_closed(&owner, Instant::now());
                    } else {
                        let editor = self.editor_uri(&uri).to_string();
                        if editor != uri {
                            // The buffer left at the owner is the rename-time
                            // snapshot. Drop it so the move carries the shadow,
                            // which the splices since :file updated.
                            self.buffers.remove(&uri);
                            self.rename_document(&uri, &editor);
                        } else {
                            self.buffers.remove(&uri);
                            self.park_closed(&uri, Instant::now());
                        }
                    }
                }
            }
            Some("workspace/didRenameFiles") => {
                if let Some(files) = message.pointer("/params/files").and_then(Value::as_array) {
                    for file in files {
                        if let (Some(old_uri), Some(new_uri)) = (
                            file.get("oldUri").and_then(Value::as_str),
                            file.get("newUri").and_then(Value::as_str),
                        ) {
                            self.rename_document(old_uri, new_uri);
                        }
                    }
                }
            }
            Some("textDocument/foldingRange") => {
                if let Some(id) = id {
                    let result = self
                        .queue_view_text(&message)
                        .map(queue_tree_view::folding_ranges)
                        .unwrap_or(Value::Null);
                    self.respond(id, result)?;
                }
            }
            Some("textDocument/inlayHint") => {
                if let Some(id) = id {
                    let line = |pointer: &str| {
                        message
                            .pointer(pointer)
                            .and_then(Value::as_u64)
                            .map(|line| line as usize)
                    };
                    let start = line("/params/range/start/line").unwrap_or(0);
                    let end = line("/params/range/end/line").unwrap_or(usize::MAX);
                    let result = self
                        .queue_view_text(&message)
                        .map(|text| queue_tree_view::inlay_hints(text, start, end))
                        .unwrap_or(Value::Null);
                    self.respond(id, result)?;
                }
            }
            Some("textDocument/codeAction") => {
                if let Some(id) = id {
                    let caret = message
                        .pointer("/params/range/start/line")
                        .and_then(Value::as_u64)
                        .map(|line| line as usize);
                    let only = message
                        .pointer("/params/context/only")
                        .and_then(Value::as_array)
                        .map(|kinds| {
                            kinds
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect::<Vec<_>>()
                        });
                    let trigger_kind = message
                        .pointer("/params/context/triggerKind")
                        .and_then(Value::as_u64);
                    let uri = message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let result = match (self.queue_view_text(&message), caret) {
                        (Some(text), Some(caret)) => tree_status_action::code_actions(
                            uri,
                            text,
                            caret,
                            only.as_deref(),
                            trigger_kind,
                        ),
                        _ => Value::Null,
                    };
                    self.respond(id, result)?;
                }
            }
            Some(extensions::CARET) => {
                if let Some(params) = message
                    .get("params")
                    .cloned()
                    .and_then(|params| serde_json::from_value::<CaretParams>(params).ok())
                {
                    self.caret(&params);
                }
            }
            Some(extensions::VISUAL_TOKENS) => {
                if let Some(id) = id {
                    let uri = message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.respond(id, self.visual_tokens(uri))?;
                }
            }
            Some(extensions::SURFACE) => {
                let evidence = message.get("params").cloned().unwrap_or(json!({}));
                let project = evidence
                    .get("projectRoot")
                    .and_then(Value::as_str)
                    .map(std::path::PathBuf::from);
                let derived = project
                    .as_deref()
                    .and_then(|root| surface::publish_nvim_surface(root, &evidence).ok());
                if derived
                    .as_ref()
                    .and_then(|value| value.get("complete"))
                    .and_then(Value::as_bool)
                    == Some(true)
                    && derived
                        .as_ref()
                        .and_then(|value| value.get("published"))
                        .and_then(Value::as_bool)
                        == Some(true)
                {
                    self.measured_layout = true;
                }
                if let Some(id) = id {
                    self.respond(
                        id,
                        derived.unwrap_or(json!({"complete": false, "published": false})),
                    )?;
                }
            }
            Some(extensions::SESSION_COMMAND) => {
                if let Some(id) = id {
                    self.session_command(id, message.get("params").cloned().unwrap_or(json!({})))?;
                }
            }
            Some(extensions::DOCUMENT_OUTLINE) => {
                if let Some(id) = id {
                    let uri = message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let source = message
                        .pointer("/params/source")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            self.buffers
                                .get(uri)
                                .map(|buffer| buffer.text.clone())
                                .unwrap_or_default()
                        });
                    self.respond(id, surface::document_outline(&source))?;
                }
            }
            Some(extensions::SYNC_LAYOUT) => {
                if let Some(id) = id {
                    let params = message.get("params").cloned().unwrap_or(json!({}));
                    let project = params
                        .get("projectRoot")
                        .and_then(Value::as_str)
                        .map(std::path::PathBuf::from);
                    match project.as_deref() {
                        Some(root) => match surface::sync_measured(root, &params) {
                            Ok(result) => {
                                self.measured_layout = true;
                                self.respond(id, result)?;
                            }
                            Err(error) => self.error(id, -32803, &error.to_string())?,
                        },
                        None => self.error(id, -32602, "agent-doc/syncLayout needs projectRoot")?,
                    }
                }
            }
            Some(extensions::QUEUE_VIEW) => {
                if let Some(id) = id {
                    match message
                        .get("params")
                        .cloned()
                        .map(serde_json::from_value::<QueueViewParams>)
                    {
                        Some(Ok(params)) => self.queue_view(id, &params)?,
                        _ => self.error(id, -32602, "agent-doc/queueView needs textDocument")?,
                    }
                }
            }
            Some("workspace/executeCommand") => {
                let command = message.pointer("/params/command").and_then(Value::as_str);
                if command == Some(tree_status_action::SHOW_TREE_STATUS_COMMAND)
                    && let Some(notification) =
                        tree_status_action::show_message(message.pointer("/params/arguments"))
                {
                    self.send(notification)?;
                    if let Some(id) = id {
                        self.respond(id, Value::Null)?;
                    }
                } else if let Some(id) = id {
                    self.error(id, -32602, "unknown agent-doc command")?;
                }
            }
            Some(_) if id.is_some() => {
                self.error(id.unwrap_or(Value::Null), -32601, "method not found")?;
            }
            // The answer to a request this server sent.
            None if id.is_some() => self.handle_response(&message),
            _ => {}
        }
        Ok(self.shutdown_requested && method == Some("exit"))
    }

    /// The `initialize` result: incremental sync, the negotiated position
    /// encoding, and the agent-doc view providers.
    fn initialize_result(&self) -> Value {
        json!({
            "capabilities": {
                "positionEncoding": self.session.position_encoding.as_str(),
                "textDocumentSync": {
                    "openClose": true,
                    // Incremental: each content change is one bounded splice.
                    "change": 2,
                    "save": { "includeText": true }
                },
                "foldingRangeProvider": true,
                "inlayHintProvider": true,
                "codeActionProvider": {
                    "codeActionKinds": ["source", "quickfix"]
                },
                "executeCommandProvider": {
                    "commands": [tree_status_action::SHOW_TREE_STATUS_COMMAND]
                },
                // The `agent-doc/*` extensions (EDITOR-API.md section 3).
                "experimental": { "agentDoc": extensions::server_capabilities() }
            },
            "serverInfo": {
                "name": self.options.server_name(),
                "version": env!("CARGO_PKG_VERSION")
            }
        })
    }

    /// The agent-doc-mode text a queue view request names, or None (a strict
    /// no-op answer) for any other Markdown buffer.
    fn queue_view_text(&self, message: &Value) -> Option<&str> {
        let uri = message
            .pointer("/params/textDocument/uri")
            .and_then(Value::as_str)?;
        self.agent_doc_text(uri)
    }

    /// The live text of a buffer in agent-doc mode.
    fn agent_doc_text(&self, uri: &str) -> Option<&str> {
        self.buffers
            .get(uri)
            .map(|buffer| buffer.text.as_str())
            .filter(|text| is_agent_doc_markdown(text))
            .or_else(|| {
                self.documents
                    .get(uri)
                    .map(|document| document.shadow.as_str())
            })
    }

    #[cfg(test)]
    fn track_queue_view(&mut self, uri: &str, text: &str) {
        self.buffers.insert(
            uri.to_string(),
            EditorBuffer {
                text: text.to_string(),
                version: None,
            },
        );
    }

    fn did_open(&mut self, params: DidOpenParams) {
        let item = params.text_document;
        self.buffers.insert(
            item.uri.clone(),
            EditorBuffer {
                text: item.text.clone(),
                version: item.version,
            },
        );
        if let Some((document, _)) = self.closing.remove(&item.uri) {
            if !is_agent_doc_markdown(&item.text) {
                self.retire(document);
            } else if self.resume_reopened(&item.uri, document, &item.text, item.version) {
                return;
            }
        }
        // A didOpen of a URI that is already registered is the client's
        // current buffer version. Neovim's :w after :file sends that open
        // with version 0 (`_send_did_save`) after this bridge has moved the
        // registration, and its applyEdit handler refuses any other version.
        // Leaving the pre-save changedtick makes the next remote edit fail,
        // and MAX_APPLY_REJECTIONS then stops delivery until a local keystroke.
        if let Some(document) = self.documents.get_mut(&item.uri)
            && document.version != item.version
        {
            document.version = item.version;
            document.pending_apply_target = None;
            document.pending_apply_request = None;
            document.pending_apply_sent_at = None;
            document.apply_rejections = 0;
        }
        self.reconcile_mode(&item.uri, &item.text, item.version);
    }

    fn did_change(&mut self, params: DidChangeParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;
        let encoding = self.session.position_encoding;
        let known = self.buffers.get(&uri).map(|buffer| buffer.text.clone());
        let mut text = known.clone().unwrap_or_default();
        let mut steps = Vec::with_capacity(params.content_changes.len());
        for change in params.content_changes {
            match change.range {
                None => {
                    text = change.text;
                    steps.push(BufferStep::Whole(text.clone()));
                }
                Some(range) => {
                    if known.is_none() && steps.is_empty() {
                        // A splice of a buffer this server never saw opened
                        // (lost across a v1 handoff) cannot be placed. The
                        // editor's next full open re-attaches it.
                        eprintln!(
                            "[editor-lsp] dropped an incremental change to unopened {uri}; reason=no_base_text"
                        );
                        return;
                    }
                    let applied = apply_range_change(&text, encoding, range, &change.text);
                    text = applied.text.clone();
                    steps.push(BufferStep::Splice(applied));
                }
            }
        }
        self.buffers.insert(
            uri.clone(),
            EditorBuffer {
                text: text.clone(),
                version,
            },
        );

        if !is_agent_doc_markdown(&text) {
            self.detach(&uri);
            return;
        }
        let Some(publish_uri) = self.registration_for_edit(&uri) else {
            self.attach(&uri, &text, version, AttachBase::Disk);
            if self.documents.contains_key(&uri) {
                self.pending_renames.remove(&uri);
            }
            return;
        };

        let Some(document) = self.documents.get_mut(&publish_uri) else {
            return;
        };
        let file = document.file.clone();
        let reload = disk_reload(
            document.disk_baseline.as_deref(),
            &document.shadow,
            &document.replica.text(),
            &text,
            || std::fs::read_to_string(&file).ok(),
        );
        match reload {
            DiskReload::No => {}
            DiskReload::AlreadyHeld => document.disk_baseline = Some(text.clone()),
            DiskReload::Foreign => {
                // Handled as a reopen of the disk revision is: the reloaded
                // text is not operator text, so no splice of it is published,
                // and canonical is projected back over it. The disk write
                // stays in the editor's own conflict flow. The registration
                // is kept: a deregistration would leave the document with no
                // editor, and the controller's next registration would then
                // bootstrap from the disk and adopt the write.
                eprintln!(
                    "[editor-lsp] {uri} reloaded another program's disk write into an unmodified \
                     buffer; action=project_canonical adopted=none (disk_reload)"
                );
                document.version = version;
                document.apply_rejections = 0;
                document.disk_baseline = Some(text.clone());
                document.shadow = text;
                // A delivery in flight was computed against the buffer before
                // the reload; the projection below replaces it.
                document.pending_apply_target = None;
                document.projection_owed = true;
                self.project_replica(&publish_uri, "agent-doc canonical projection");
                return;
            }
        }
        document.version = version;
        document.apply_rejections = 0;
        if document.history_divergent {
            // The replica's op ids belong to a retired history. Publishing a
            // local edit from it would encode the operator's text there.
            // Keep the visible buffer; the guarded re-register bootstraps it.
            document.pending_apply_target = None;
            document.shadow = text;
            return;
        }
        let before = document.replica.state_vector();
        // The echo of an applied delivery is judged by the result of the
        // whole batch, not per content change (EDITOR-API.md section 3.2):
        // it publishes nothing, and each operator change around it is
        // published as its own bounded splice.
        let roles = classify_did_change(
            &document.shadow,
            &document.replica.text(),
            document.pending_apply_target.as_deref(),
            &steps,
        );
        for role in roles {
            let ChangeRole::Operator { replica_splices } = role else {
                continue;
            };
            for splice in replica_splices {
                document
                    .replica
                    .apply_local_edit(splice.offset, splice.delete_len, &splice.insert);
            }
        }
        if !steps.is_empty() {
            document.shadow = text;
        }
        document.pending_apply_target = None;
        let outcome = publish_edits(document, before, Instant::now(), false, send_replica_update);
        if let PublishOutcome::Refused(reason) = outcome
            && reason.membership_lost()
        {
            // The controller generation that received the edit does not hold
            // this replica (a relaunch): re-register from the visible buffer
            // now, so the edit rolls forward instead of waiting for a pull.
            // A pending rename keeps that buffer under the editor URI.
            if publish_uri != uri
                && let Some(buffer) = self.buffers.get(&uri)
            {
                let carried = EditorBuffer {
                    text: buffer.text.clone(),
                    version: buffer.version,
                };
                self.buffers.insert(publish_uri.clone(), carried);
            }
            self.reregister_after_membership_loss(&publish_uri, reason, Instant::now());
            return;
        }
        if outcome != PublishOutcome::Owed {
            publish_replica_projection(document, false);
        }
        document.projection_owed = true;
        self.project_replica(&publish_uri, "agent-doc realtime update");
    }

    /// The answer to a `workspace/applyEdit` this server sent.
    fn handle_response(&mut self, message: &Value) {
        if self.handle_persist_answer(message) {
            return;
        }
        let Some(request_id) = message.get("id").and_then(Value::as_u64) else {
            return;
        };
        let applied = message
            .get("result")
            .cloned()
            .and_then(|result| serde_json::from_value::<ApplyWorkspaceEditResult>(result).ok())
            .is_some_and(|result| result.applied);
        let Some(uri) = self
            .documents
            .iter()
            .find(|(_, document)| document.pending_apply_request == Some(request_id))
            .map(|(uri, _)| uri.clone())
        else {
            return;
        };
        let Some(document) = self.documents.get_mut(&uri) else {
            return;
        };
        document.pending_apply_request = None;
        document.pending_apply_sent_at = None;
        if applied {
            // The echo `didChange` settles the target.
            return;
        }
        // The buffer moved past the version the edit named. Rebase on the
        // buffer the editor shows now at the next idle pull.
        document.pending_apply_target = None;
        document.apply_rejections = document.apply_rejections.saturating_add(1);
        document.projection_owed = true;
    }

    /// Send the editor the replica text it does not show yet, as one minimal
    /// versioned `workspace/applyEdit`, unless an edit is still in flight.
    fn project_replica(&mut self, uri: &str, label: &str) {
        let now = Instant::now();
        let encoding = self.session.position_encoding;
        let document_changes = self.session.document_changes;
        let edit_uri = self.editor_uri(uri).to_string();
        let Some(document) = self.documents.get_mut(uri) else {
            return;
        };
        if !document.projection_owed || document.history_divergent {
            return;
        }
        if document.apply_rejections >= MAX_APPLY_REJECTIONS {
            return;
        }
        let target = document.replica.text();
        if target == document.shadow || document.pending_apply_target.as_deref() == Some(&target) {
            document.projection_owed = false;
            return;
        }
        if document.apply_in_flight(now) {
            return;
        }
        let Some(change) = minimal_lsp_text_edit(&document.shadow, &target, encoding) else {
            document.projection_owed = false;
            return;
        };
        let edit = workspace_edit(&edit_uri, document.version, change, document_changes);
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        document.pending_apply_target = Some(target);
        document.pending_apply_request = Some(request_id);
        document.pending_apply_sent_at = Some(now);
        document.projection_owed = false;
        let _ = self.send(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "workspace/applyEdit",
            "params": { "edit": edit, "label": label }
        }));
    }

    fn did_save(&mut self, params: &Value) {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let Some(document) = self.documents.get_mut(uri) else {
            return;
        };
        let saved = params.get("text").and_then(Value::as_str);
        // [`disk_reload`]: the client just wrote this text, so the
        // buffer is unmodified again whatever the projection checks decide.
        document.disk_baseline = Some(saved.unwrap_or(&document.shadow).to_string());
        if let Some(text) = saved
            && text != document.shadow
        {
            return;
        }
        if document.replica.text() != document.shadow {
            return;
        }
        let Ok(disk_text) = std::fs::read_to_string(&document.file) else {
            return;
        };
        if disk_text != document.shadow {
            return;
        }
        // The controller matches the saved revision against its canonical, so
        // the edits come first. Owed ones report the save when they arrive.
        let before = document.replica.state_vector();
        if document.unpublished.is_some()
            && publish_edits(document, before, Instant::now(), true, send_replica_update)
                != PublishOutcome::Acknowledged
        {
            return;
        }
        publish_replica_projection(document, true);
    }

    /// Send a document's unacknowledged edits again when they are due.
    /// Returns whether its replica may be pulled now.
    fn settle_unpublished_edits(&mut self, uri: &str) -> bool {
        let Some(document) = self.documents.get_mut(uri) else {
            return false;
        };
        if document.unpublished.is_none() {
            return true;
        }
        let before = document.replica.state_vector();
        match publish_edits(document, before, Instant::now(), false, send_replica_update) {
            PublishOutcome::Owed => false,
            PublishOutcome::Refused(reason) if reason.membership_lost() => {
                self.reregister_after_membership_loss(uri, reason, Instant::now());
                false
            }
            PublishOutcome::Refused(_) => true,
            PublishOutcome::Acknowledged => {
                eprintln!("[editor-lsp] {uri} edits acknowledged after a retry (#q-a1916b38ef89)");
                // A `didSave` meanwhile could not report the revision.
                let saved = document.disk_baseline.as_ref() == Some(&document.shadow)
                    && std::fs::read_to_string(&document.file)
                        .is_ok_and(|disk| disk == document.shadow);
                publish_replica_projection(document, saved);
                document.projection_owed = true;
                true
            }
        }
    }

    fn reconcile_mode(&mut self, uri: &str, text: &str, version: Option<i64>) {
        if is_agent_doc_markdown(text) {
            if !self.documents.contains_key(uri) {
                self.attach(uri, text, version, AttachBase::Disk);
            }
        } else {
            self.detach(uri);
        }
    }

    /// Register a buffer and reconcile it with the canonical text the
    /// registration bootstraps ([`opening_reconcile`]).
    ///
    /// A registration the controller did not answer is owed,
    /// not dropped. Without the retry, a buffer opened while the controller was
    /// busy stayed out of the relay until its next keystroke: it showed no
    /// canonical update, and the liveness plane did not name the editor.
    fn attach(&mut self, uri: &str, editor_text: &str, version: Option<i64>, base: AttachBase) {
        let previous = self.attach_retries.remove(uri);
        let (reason, action) = match self.register(uri, editor_text, version, base) {
            Ok(()) => return,
            Err(AttachFailure::Final(reason)) => (reason, "wait_for_change".to_string()),
            Err(AttachFailure::Retry(reason)) => {
                let retry = AttachRetry::after(previous.as_ref(), base, Instant::now());
                let action = format!("retry_in_ms={}", retry.wait.as_millis());
                self.attach_retries.insert(uri.to_string(), retry);
                (reason, action)
            }
        };
        eprintln!(
            "[editor-lsp] {uri} did not register; action={action} reason={reason} (attach_retry)"
        );
    }

    /// Register again every open session buffer whose retry is due at `now`.
    /// A buffer that closed, left agent-doc mode, registered meanwhile, or is
    /// served from a pending rename's registration owes nothing.
    fn retry_attaches(&mut self, now: Instant) {
        let Self {
            attach_retries,
            buffers,
            documents,
            pending_renames,
            ..
        } = self;
        attach_retries.retain(|uri, _| {
            !documents.contains_key(uri)
                && !pending_renames.contains_key(uri)
                && buffers
                    .get(uri)
                    .is_some_and(|buffer| is_agent_doc_markdown(&buffer.text))
        });
        let due: Vec<(String, AttachBase)> = attach_retries
            .iter()
            .filter(|(_, retry)| retry.due <= now)
            .map(|(uri, retry)| (uri.clone(), retry.base))
            .collect();
        for (uri, base) in due {
            let Some(buffer) = self.buffers.get(&uri) else {
                continue;
            };
            let (text, version) = (buffer.text.clone(), buffer.version);
            self.attach(&uri, &text, version, base);
        }
    }

    /// One registration attempt of [`Self::attach`].
    fn register(
        &mut self,
        uri: &str,
        editor_text: &str,
        version: Option<i64>,
        base: AttachBase,
    ) -> Result<(), AttachFailure> {
        let last = |reason: &str| AttachFailure::Final(reason.to_string());
        // A registration of the same identity replaces a parked close.
        if let Some((document, _)) = self.closing.remove(uri) {
            self.retire(document);
        }
        let Some(kind) = self.editor_kind() else {
            return Err(last("no_editor_kind"));
        };
        let source = kind.request_source();
        let Ok(file) = file_uri_to_path(uri) else {
            return Err(last("not_a_file_uri"));
        };
        let file = file.canonicalize().unwrap_or(file);
        let Ok(project_root) =
            agent_doc_project_root_io::project_root_for_target_or_cwd(None, Some(&file))
        else {
            return Err(last("no_project_root"));
        };
        // One identity per registration, as the native editors' `:refresh-N`
        // (`#q-a1916b38ef89`). The controller may still be working on a request
        // of the registration this one replaces. Its op ids belong to that
        // replica: under a shared identity they would land in this one.
        self.registration_generation = unix_epoch_ms().max(self.registration_generation + 1);
        let identity = format!(
            "{}:{}:{}:refresh-{}",
            kind.identity_prefix(),
            std::process::id(),
            agent_doc_hash::short_content_hash(uri),
            self.registration_generation
        );
        let (disk_text, registered) = baseline_then_register(&file, || {
            controller_replica_request(
                &project_root,
                &file,
                "replica_register",
                &identity,
                &source,
                self.registration_payload(kind),
            )
        });
        let data = registered.map_err(|error| AttachFailure::Retry(format!("{error:#}")))?;
        let Some(client_id) = data.get("client_id").and_then(Value::as_u64) else {
            return Err(last("registration_names_no_client_id"));
        };
        let Some(bootstrap) = data
            .get("bootstrap_b64")
            .and_then(Value::as_str)
            .and_then(|encoded| BASE64_STANDARD.decode(encoded).ok())
        else {
            return Err(last("registration_names_no_bootstrap"));
        };
        let replica = ReplicaState::new(client_id);
        if replica.apply_update(&bootstrap).is_err() {
            return Err(last("bootstrap_did_not_apply"));
        }
        let history_lineage = data
            .get("history_lineage")
            .and_then(Value::as_str)
            .map(str::to_string);
        let base_text = match base {
            AttachBase::Disk => disk_text.clone(),
            AttachBase::Canonical => None,
        };
        let canonical = replica.text();
        let reconcile = opening_reconcile(base_text.as_deref(), editor_text, &canonical);
        let mut document = OpenDocument {
            uri: uri.to_string(),
            source,
            version,
            file,
            project_root,
            identity,
            client_id,
            history_lineage,
            replica,
            shadow: editor_text.to_string(),
            pending_apply_target: None,
            history_divergent: false,
            pending_apply_request: None,
            pending_apply_sent_at: None,
            apply_rejections: 0,
            projection_owed: true,
            liveness_tag: None,
            disk_baseline: disk_text,
            unpublished: None,
            pull_failing: false,
        };
        if let Some(batch) = reconcile.forwarded() {
            // `#editortruthrollforward`: the buffer's operator edits since the
            // base are published as local edits on the fresh replica, so the
            // controller converges on the editor instead of the editor being
            // rolled back to canonical. Edits it does not acknowledge in time
            // stay owed; the registration is good.
            let registered = document.replica.state_vector();
            for edit in &batch.edits {
                document.replica.apply_local_edit(
                    u32::try_from(edit.offset_code_points).unwrap_or(u32::MAX),
                    u32::try_from(edit.delete_code_points).unwrap_or(u32::MAX),
                    &edit.insert,
                );
            }
            let kept = document.replica.text() == batch.resulting_text
                && !matches!(
                    publish_edits(
                        &mut document,
                        registered,
                        Instant::now(),
                        false,
                        send_replica_update,
                    ),
                    PublishOutcome::Refused(_)
                );
            if !kept {
                // Never leave a registration whose replica holds edits the
                // controller refused: the retry registers again.
                eprintln!(
                    "[editor-lsp] attach did not publish the buffer's operator edits for {uri}; \
                     reconcile={} action=deregister (#editortruthrollforward)",
                    reconcile.label()
                );
                self.retire(document);
                return Err(AttachFailure::Retry(
                    "operator_edits_not_published".to_string(),
                ));
            }
            eprintln!(
                "[editor-lsp] attach rolled the buffer's operator edits forward for {uri}; \
                 reconcile={} edits={} (#editortruthrollforward)",
                reconcile.label(),
                batch.edits.len()
            );
        }
        if document.unpublished.is_none() {
            publish_replica_projection(&document, false);
        }
        self.documents.insert(uri.to_string(), document);
        self.join_liveness_plane(uri);

        // Registration bootstraps from the controller-owned canonical revision.
        // A buffer that shows its base (a stale disk revision) is a downstream
        // delivery target, never an upstream whole-document replacement; the
        // operator edits of a dirty one were forwarded above, so this projects
        // only canonical changes the buffer lacks.
        self.project_replica(uri, "agent-doc canonical projection");
        Ok(())
    }

    fn detach(&mut self, uri: &str) {
        // A re-registration expires the presence; the next caret republishes.
        self.carets.remove(uri);
        self.clear_pending_rename(uri);
        if let Some((document, _)) = self.closing.remove(uri) {
            self.retire(document);
        }
        let Some(document) = self.documents.remove(uri) else {
            return;
        };
        self.retire(document);
    }

    /// The registration a `didChange` for `uri` publishes on. A pending
    /// rename keeps the old registration and serves the editor's new URI.
    fn registration_for_edit(&mut self, uri: &str) -> Option<String> {
        if self.documents.contains_key(uri) {
            return Some(uri.to_string());
        }
        let owner = self.pending_renames.get(uri).cloned()?;
        if self.documents.contains_key(&owner) {
            Some(owner)
        } else {
            self.pending_renames.remove(uri);
            None
        }
    }

    /// The buffer the editor is showing for this registration. A pending
    /// rename moved it; `workspace/applyEdit` has to name that buffer.
    fn editor_uri<'a>(&'a self, document_key: &'a str) -> &'a str {
        self.pending_renames
            .iter()
            .find(|(_, owner)| owner.as_str() == document_key)
            .map(|(editor, _)| editor.as_str())
            .unwrap_or(document_key)
    }

    fn clear_pending_rename(&mut self, uri: &str) {
        self.pending_renames
            .retain(|editor, owner| editor != uri && owner != uri);
    }

    /// Editor URIs whose splices still publish on `owner`.
    fn pending_rename_aliases(&self, owner: &str) -> Vec<(String, String)> {
        self.pending_renames
            .iter()
            .filter(|(_, registered)| registered.as_str() == owner)
            .map(|(editor, registered)| (editor.clone(), registered.clone()))
            .collect()
    }

    /// `detach` drops aliases because a real close must. A rebuild of the
    /// same registration is not a close: the editor is still on the new URI.
    fn restore_pending_renames(&mut self, aliases: Vec<(String, String)>) {
        for (editor, owner) in aliases {
            if !self.documents.contains_key(&owner) {
                // The buffer kept at `owner` is the rename-time text, not
                // what the editor shows: not one to register again later.
                self.attach_retries.remove(&owner);
            } else if editor != owner {
                self.pending_renames.insert(editor, owner);
            }
        }
    }

    /// The buffer the editor is showing for this registration. A pending
    /// rename moved it; `buffers` at the registration URI stays at the
    /// rename-time text, which is not what a relaunch may reseed.
    fn editor_buffer(&self, document_uri: &str) -> Option<EditorBuffer> {
        let editor = self.editor_uri(document_uri).to_string();
        if let Some(buffer) = self.buffers.get(&editor) {
            return Some(EditorBuffer {
                text: buffer.text.clone(),
                version: buffer.version,
            });
        }
        self.documents
            .get(document_uri)
            .map(|document| EditorBuffer {
                text: document.shadow.clone(),
                version: document.version,
            })
    }

    /// Move the controller's live CRDT hub onto `new_uri` before a new
    /// registration bootstraps from that path (`editors/SPEC.md` section 4a).
    ///
    /// `Some(true)` when the hub now lives at `new_uri`. `Some(false)` when
    /// the destination exists and the controller did not converge the move:
    /// the caller keeps the old registration. `None` when there is no live
    /// hub to move or the destination does not exist yet, and the caller
    /// registers as before.
    ///
    /// A fresh `replica_register` of a path whose hub did not move would
    /// bootstrap from the destination bytes and drop canonical text the
    /// editor has not applied.
    fn observe_rename_transition(&self, old_uri: &str, new_uri: &str) -> Option<bool> {
        let document = self.documents.get(old_uri).or_else(|| {
            let owner = self.pending_renames.get(old_uri)?;
            self.documents.get(owner)
        })?;
        let old_path = document.file.clone();
        let project_root = document.project_root.clone();
        let identity = document.identity.clone();
        let Ok(new_path) = file_uri_to_path(new_uri) else {
            return None;
        };
        if !new_path.exists() {
            return None;
        }
        let new_path = new_path.canonicalize().unwrap_or(new_path);
        if new_path == old_path {
            return Some(true);
        }
        let observation =
            agent_doc_controller_io::project_controller::new_document_path_transition_observation(
                &old_path, &new_path, &identity,
            );
        match agent_doc_controller_io::project_controller::observe_document_path_transition_existing(
            &project_root,
            &observation,
        ) {
            Ok(receipt) if receipt.converged => {
                eprintln!(
                    "[editor-lsp] rename moved the hub {} -> {}",
                    old_path.display(),
                    new_path.display()
                );
                Some(true)
            }
            Ok(receipt) => {
                eprintln!(
                    "[editor-lsp] rename kept {old_uri}; hub move {} -> {} did not converge; phase={:?} error={}",
                    old_path.display(),
                    new_path.display(),
                    receipt.phase,
                    receipt.error.as_deref().unwrap_or("none")
                );
                Some(false)
            }
            Err(error) => {
                eprintln!(
                    "[editor-lsp] rename kept {old_uri}; hub move {} -> {} failed: {error:#}",
                    old_path.display(),
                    new_path.display()
                );
                Some(false)
            }
        }
    }

    /// `workspace/didRenameFiles`: the buffer moved. Register and seed the
    /// new path before retiring the old one (`editors/SPEC.md` section 4a).
    /// The next splice is against the new URI, so the buffer map moves with
    /// it once that registration exists. A path the controller will not
    /// register (nothing on disk to read, which is what `:file` does before
    /// the first write) keeps the old buffer and membership. This never
    /// syncs tmux layout.
    fn rename_document(&mut self, old_uri: &str, new_uri: &str) {
        if old_uri == new_uri {
            return;
        }
        let carried = if let Some(buffer) = self.buffers.get(old_uri) {
            Some(EditorBuffer {
                text: buffer.text.clone(),
                version: buffer.version,
            })
        } else if let Some(document) = self.documents.get(old_uri) {
            Some(EditorBuffer {
                text: document.shadow.clone(),
                version: document.version,
            })
        } else if let Some((document, _)) = self.closing.get(old_uri) {
            Some(EditorBuffer {
                text: document.shadow.clone(),
                version: document.version,
            })
        } else {
            None
        };
        let Some(buffer) = carried else {
            return;
        };
        let text = buffer.text.clone();
        let version = buffer.version;
        if is_agent_doc_markdown(&text) && !self.documents.contains_key(new_uri) {
            // The new URI needs a buffer so registration measures this text.
            // The old buffer stays until that registration lands.
            // A destination that exists but whose hub did not move must not
            // be registered: that bootstrap is the destination's bytes, and
            // retiring the old replica drops canonical text still in flight.
            let moved = self.observe_rename_transition(old_uri, new_uri);
            if moved != Some(false) {
                self.buffers.insert(
                    new_uri.to_string(),
                    EditorBuffer {
                        text: text.clone(),
                        version,
                    },
                );
                self.attach(new_uri, &text, version, AttachBase::Disk);
            }
            if !self.documents.contains_key(new_uri) {
                self.buffers.remove(new_uri);
                let owner = if self.documents.contains_key(old_uri) {
                    Some(old_uri.to_string())
                } else {
                    self.pending_renames
                        .get(old_uri)
                        .cloned()
                        .filter(|owner| self.documents.contains_key(owner))
                };
                if let Some(owner) = owner {
                    // Neovim already names the buffer `new_uri`. An incremental
                    // splice for an unbuffered URI is dropped, so keep the text
                    // there and publish it on the registration that is still open.
                    self.buffers.insert(
                        new_uri.to_string(),
                        EditorBuffer {
                            text: text.clone(),
                            version,
                        },
                    );
                    self.pending_renames
                        .retain(|editor, registered| editor != old_uri && registered != &owner);
                    self.pending_renames
                        .insert(new_uri.to_string(), owner.clone());
                    eprintln!(
                        "[editor-lsp] rename kept {owner} for {new_uri}; {new_uri} did not register"
                    );
                    return;
                }
                eprintln!("[editor-lsp] rename kept {old_uri}; {new_uri} did not register");
                return;
            }
        }
        self.buffers.insert(
            new_uri.to_string(),
            EditorBuffer {
                text: text.clone(),
                version,
            },
        );
        self.buffers.remove(old_uri);
        if let Some(at) = self.membership_reregister_at.remove(old_uri) {
            self.membership_reregister_at
                .insert(new_uri.to_string(), at);
        }
        if let Some(at) = self.divergent_history_reregister_at_ms.remove(old_uri) {
            self.divergent_history_reregister_at_ms
                .insert(new_uri.to_string(), at);
        }
        if let Some(caret) = self.carets.remove(old_uri) {
            self.carets.insert(new_uri.to_string(), caret);
        }
        if let Some(state) = self.document_states.remove(old_uri) {
            self.document_states.insert(new_uri.to_string(), state);
        }
        let superseded = self
            .pending_renames
            .get(old_uri)
            .cloned()
            .filter(|owner| owner != new_uri && self.documents.contains_key(owner));
        self.detach(old_uri);
        if let Some(owner) = superseded {
            self.detach(&owner);
        }
        eprintln!(
            "[editor-lsp] renamed {old_uri} -> {new_uri}; attached={}",
            self.documents.contains_key(new_uri)
        );
    }

    /// `agent-doc/visualTokens`: the native visual tokens of a session buffer,
    /// as LSP ranges in the negotiated position encoding. A component close
    /// carries the shared `opening_context`. Any other Markdown buffer is
    /// `null`.
    fn visual_tokens(&self, uri: &str) -> Value {
        let Some(text) = self.buffers.get(uri).map(|buffer| buffer.text.as_str()) else {
            return Value::Null;
        };
        if !is_agent_doc_markdown(text) {
            return Value::Null;
        }
        let encoding = self.session.position_encoding;
        let contexts = agent_doc_syntax::component_close_contexts(text);
        let tokens = agent_doc_syntax::collect_visual_tokens(text)
            .into_iter()
            .map(|token| {
                let mut value = json!({
                    "kind": token.kind,
                    "range": {
                        "start": lsp_position_at(text, encoding, code_points_before(text, token.start)),
                        "end": lsp_position_at(text, encoding, code_points_before(text, token.end)),
                    }
                });
                if token.kind == agent_doc_syntax::VisualTokenKind::ComponentClose
                    && let Some(context) = contexts.get(&token.start)
                {
                    value["opening_context"] = context.as_str().into();
                }
                value
            })
            .collect();
        Value::Array(tokens)
    }

    /// `didClose`: stop serving the buffer, but keep its registration for
    /// [`REOPEN_GRACE`], in case the close is the first half of a reopen.
    fn park_closed(&mut self, uri: &str, now: Instant) {
        self.carets.remove(uri);
        self.clear_pending_rename(uri);
        let Some(document) = self.documents.remove(uri) else {
            return;
        };
        if let Some((earlier, _)) = self.closing.insert(uri.to_string(), (document, now)) {
            self.retire(earlier);
        }
    }

    /// Retire every parked close whose [`REOPEN_GRACE`] has passed at `now`,
    /// or all of them when `now` is `None`.
    fn retire_closed(&mut self, now: Option<Instant>) {
        let due: Vec<String> = self
            .closing
            .iter()
            .filter(|(_, (_, closed_at))| {
                now.is_none_or(|now| now.saturating_duration_since(*closed_at) >= REOPEN_GRACE)
            })
            .map(|(uri, _)| uri.clone())
            .collect();
        for uri in due {
            if let Some((document, _)) = self.closing.remove(&uri) {
                self.retire(document);
            }
        }
    }

    /// `didOpen` of a document parked at its `didClose`: the client reopened
    /// the buffer within [`REOPEN_GRACE`], as Neovim, Vim and eglot report a
    /// reload from disk. The registration never left the relay, so the
    /// controller still holds its copy; the reopened text reconciles with the
    /// replica as a registration's opening does ([`opening_reconcile`]
    /// against the disk revision). A reload of another program's write
    /// therefore shows the disk revision, publishes nothing and gets canonical
    /// back. Returns `false` after retiring the document when the replica
    /// cannot be kept, so the caller registers the buffer afresh.
    fn resume_reopened(
        &mut self,
        uri: &str,
        mut document: OpenDocument,
        editor_text: &str,
        version: Option<i64>,
    ) -> bool {
        if document.history_divergent {
            self.retire(document);
            return false;
        }
        let disk_text = std::fs::read_to_string(&document.file).ok();
        let reconcile =
            opening_reconcile(disk_text.as_deref(), editor_text, &document.replica.text());
        if let Some(batch) = reconcile.forwarded() {
            // `#editortruthrollforward`, as at registration: the reopened
            // buffer's operator edits since the disk revision are published
            // onto the kept replica.
            let before = document.replica.state_vector();
            for edit in &batch.edits {
                document.replica.apply_local_edit(
                    u32::try_from(edit.offset_code_points).unwrap_or(u32::MAX),
                    u32::try_from(edit.delete_code_points).unwrap_or(u32::MAX),
                    &edit.insert,
                );
            }
            let published = document.replica.text() == batch.resulting_text
                && !matches!(
                    publish_edits(
                        &mut document,
                        before,
                        Instant::now(),
                        false,
                        send_replica_update,
                    ),
                    PublishOutcome::Refused(_)
                );
            if !published {
                eprintln!(
                    "[editor-lsp] reopen of {uri} did not publish the buffer's operator edits; \
                     reconcile={} action=reregister (#editortruthrollforward)",
                    reconcile.label()
                );
                self.retire(document);
                return false;
            }
        }
        eprintln!(
            "[editor-lsp] {uri} reopened within the close grace; registration kept, \
             reconcile={} (reopen)",
            reconcile.label()
        );
        document.version = version;
        document.shadow = editor_text.to_string();
        document.disk_baseline = disk_text;
        // An edit in flight named the closed buffer; the projection below
        // replaces it.
        document.pending_apply_target = None;
        document.pending_apply_request = None;
        document.pending_apply_sent_at = None;
        document.apply_rejections = 0;
        document.projection_owed = true;
        if document.unpublished.is_none() {
            publish_replica_projection(&document, false);
        }
        self.documents.insert(uri.to_string(), document);
        self.project_replica(uri, "agent-doc canonical projection");
        true
    }

    /// Leave the relay: deregister the replica and close its liveness
    /// membership.
    fn retire(&self, mut document: OpenDocument) {
        if document.unpublished.is_some() {
            // The last chance for edits the controller has not acknowledged.
            let before = document.replica.state_vector();
            publish_edits(
                &mut document,
                before,
                Instant::now(),
                true,
                send_replica_update,
            );
        }
        let uri = &document.uri;
        let _ = controller_replica_request(
            &document.project_root,
            &document.file,
            "replica_deregister",
            &document.identity,
            &document.source,
            json!({ "editor_pid": std::process::id() }),
        );
        if let Some(tag) = &document.liveness_tag
            && let Err(error) = liveness::publish(
                &document.project_root,
                &document.file,
                &liveness::close_ops(&document.file, u64::from(std::process::id()), tag),
            )
        {
            // The process-exit watcher still retires the membership when
            // this bridge exits.
            eprintln!(
                "[editor-lsp] liveness close for {uri} did not reach the controller: {error:#}"
            );
        }
    }

    /// `editors/EDITOR-API.md` section 3.8: publish this attached document's
    /// `Open` and `Register` on the reliable-sync liveness plane, once, for a
    /// kind that joins it. A publish that does not reach the controller is
    /// retried from the poll loop.
    fn join_liveness_plane(&mut self, uri: &str) {
        let Some(kind) = self.editor_kind() else {
            return;
        };
        if !liveness::joins_plane(kind) {
            return;
        }
        let editor_version = registration_editor_version(kind, &self.session);
        let Some(document) = self.documents.get_mut(uri) else {
            return;
        };
        let now_ms = unix_epoch_ms();
        let tag = document
            .liveness_tag
            .clone()
            .unwrap_or_else(|| liveness::fresh_tag(&document.identity, now_ms));
        let ops = liveness::open_ops(
            &document.file,
            u64::from(std::process::id()),
            &tag,
            &liveness::RegistrationFacts {
                kind,
                editor_id: &document.identity,
                editor_version: &editor_version,
                persist_current: self.session.agent_doc.persist_current,
            },
            now_ms,
        );
        match liveness::publish(&document.project_root, &document.file, &ops) {
            Ok(()) => document.liveness_tag = Some(tag),
            Err(error) => eprintln!(
                "[editor-lsp] liveness registration for {uri} did not reach the controller; \
                 retrying: {error:#}"
            ),
        }
    }

    /// Retry every attached document whose liveness registration has not
    /// reached the controller (and, after a handoff from an image that did
    /// not join the plane, publish it for the first time).
    fn ensure_liveness_registrations(&mut self) {
        let pending: Vec<String> = self
            .documents
            .iter()
            .filter(|(_, document)| document.liveness_tag.is_none())
            .map(|(uri, _)| uri.clone())
            .collect();
        for uri in pending {
            self.join_liveness_plane(&uri);
        }
    }

    fn detach_all(&mut self) {
        let uris: Vec<String> = self.documents.keys().cloned().collect();
        for uri in uris {
            self.detach(&uri);
        }
        self.retire_closed(None);
    }

    fn poll_remote_updates(&mut self) {
        let uris: Vec<String> = self.documents.keys().cloned().collect();
        for uri in uris {
            if !self.settle_unpublished_edits(&uri) {
                continue;
            }
            let data = {
                let Some(document) = self.documents.get_mut(&uri) else {
                    continue;
                };
                match controller_replica_request(
                    &document.project_root,
                    &document.file,
                    "replica_pull",
                    &document.identity,
                    &document.source,
                    Value::Null,
                ) {
                    Ok(data) => {
                        document.pull_failing = false;
                        data
                    }
                    Err(error) => {
                        // Asked again at the next idle poll; one line per outage.
                        if !document.pull_failing {
                            eprintln!(
                                "[editor-lsp] {uri} could not pull; action=pull_again reason={error:#}"
                            );
                        }
                        document.pull_failing = true;
                        continue;
                    }
                }
            };
            match PullReply::parse(&data) {
                PullReply::Replace => {
                    // A replace-capable recovery is fenced through a fresh registration
                    // so the local node receives the controller's current CRDT lineage.
                    // This is not the -4 window: the controller asked for the replace.
                    let Some(visible) = self
                        .documents
                        .get(&uri)
                        .map(|document| document.shadow.clone())
                    else {
                        continue;
                    };
                    self.reattach(&uri, &visible, AttachBase::Canonical);
                    continue;
                }
                PullReply::Refused(reason) if reason.membership_lost() => {
                    // `controller_restart_self_heal`: a relaunched controller has
                    // no membership for this replica. Re-register from the visible
                    // buffer; it is never rolled back.
                    self.reregister_after_membership_loss(&uri, reason, Instant::now());
                    continue;
                }
                // A terminal refusal carries no updates; any owed projection
                // still goes out below, as before.
                PullReply::Refused(_) | PullReply::Delta => {}
            }
            if let Some(request) = PersistCurrentRequest::from_pull(&data) {
                self.persist_current(&uri, &request);
            }
            let effect = {
                let Some(document) = self.documents.get_mut(&uri) else {
                    continue;
                };
                apply_pulled_updates(document, &data)
            };
            match effect {
                PulledUpdateEffect::LineageMismatch => {
                    let Some(visible) = self
                        .documents
                        .get(&uri)
                        .map(|document| document.shadow.clone())
                    else {
                        continue;
                    };
                    self.reattach(&uri, &visible, AttachBase::Disk);
                }
                PulledUpdateEffect::DivergentHistory | PulledUpdateEffect::AlreadyDivergent => {
                    // Never project a divergent replica, including updates applied
                    // earlier in this batch. The mark outlives an empty pull.
                    self.reregister_after_divergent_history(&uri);
                }
                PulledUpdateEffect::Applied { changed } => {
                    let Some(document) = self.documents.get_mut(&uri) else {
                        continue;
                    };
                    if changed {
                        if document.replica.text() == document.shadow {
                            publish_replica_projection(document, false);
                        }
                        document.projection_owed = true;
                    }
                    self.project_replica(&uri, "agent-doc realtime update");
                }
            }
        }
    }

    /// Re-register a document from the text its buffer shows.
    fn reattach(&mut self, uri: &str, visible: &str, base: AttachBase) {
        let version = self
            .documents
            .get(uri)
            .and_then(|document| document.version);
        let aliases = self.pending_rename_aliases(uri);
        self.detach(uri);
        self.attach(uri, visible, version, base);
        self.restore_pending_renames(aliases);
    }

    /// A pull refused because the controller holds no membership for this
    /// replica (`detached_authority` or `missing_replica`, as after a
    /// controller relaunch): re-register from the visible buffer, at most once
    /// per [`MEMBERSHIP_REREGISTER_MIN_INTERVAL`]. A pending `applyEdit` is
    /// dropped: the controller that asked for it is gone.
    fn reregister_after_membership_loss(
        &mut self,
        uri: &str,
        reason: ReplicaRefusalReason,
        now: Instant,
    ) {
        if self.membership_reregister_at.get(uri).is_some_and(|last| {
            now.saturating_duration_since(*last) < MEMBERSHIP_REREGISTER_MIN_INTERVAL
        }) {
            return;
        }
        let Some(visible) = self.editor_buffer(uri) else {
            return;
        };
        self.membership_reregister_at.insert(uri.to_string(), now);
        self.reattach(uri, &visible.text, AttachBase::Disk);
        eprintln!(
            "[crdt-replica] re-registered {uri} from the visible buffer after the controller \
             lost its membership; reason={reason:?} attached={} (#controllerrestartselfheal)",
            self.documents.contains_key(uri)
        );
    }

    /// `#peerreplicapull`: ask which of this bridge's registrations have no
    /// replica in the controller that is up now, and re-seed those from the
    /// visible buffer. Only a kind whose column advertises the peer-replica
    /// pull capability asks. `held` is empty: the controller subtracts the
    /// replicas this process can still serve, so a healthy document is not
    /// rebuilt. The ask is logged even when the controller is down, because
    /// that is the case the pull exists for; it does not relaunch the
    /// controller (the replica pull does).
    fn peer_replica_pull(&mut self, now: Instant) {
        let Some(kind) = self.editor_kind() else {
            return;
        };
        if !kind.capabilities().contains(&PEER_REPLICA_PULL_CAPABILITY) {
            return;
        }
        if self
            .peer_replica_pull_at
            .is_some_and(|last| now.saturating_duration_since(last) < PEER_REPLICA_PULL_INTERVAL)
        {
            return;
        }
        let Some(project_root) = self
            .documents
            .values()
            .next()
            .map(|document| document.project_root.clone())
        else {
            return;
        };
        self.peer_replica_pull_at = Some(now);
        let pid = u64::from(std::process::id());
        let missing = match agent_doc_controller_io::project_controller::peer_replicas_missing(
            &project_root,
            pid,
            &[],
        ) {
            Ok(missing) => missing,
            Err(error) => {
                eprintln!(
                    "[editor-lsp] peer replica pull asked pid={pid} missing=unavailable error={error:#}"
                );
                return;
            }
        };
        eprintln!(
            "[editor-lsp] peer replica pull asked pid={pid} missing={}",
            missing.len()
        );
        let uris: Vec<(String, String)> = missing
            .iter()
            .filter_map(|registration| {
                let path = Path::new(&registration.path);
                self.documents.iter().find_map(|(uri, document)| {
                    (document.file == path)
                        .then(|| (uri.clone(), document.file.display().to_string()))
                })
            })
            .collect();
        for (uri, _) in uris {
            let Some(visible) = self.editor_buffer(&uri) else {
                continue;
            };
            self.reattach(&uri, &visible.text, AttachBase::Disk);
            eprintln!("[editor-lsp] peer replica pull rebuilt {uri} (#peerreplicapull)");
        }
    }

    /// `#divergentapplyreregister`: re-register from the visible buffer after
    /// FFI -4, at most once per document per 30 s. The window is stamped only
    /// when a registration is attempted.
    fn reregister_after_divergent_history(&mut self, uri: &str) -> bool {
        self.reregister_after_divergent_history_at(uri, unix_epoch_ms())
    }

    fn reregister_after_divergent_history_at(&mut self, uri: &str, now_ms: u64) -> bool {
        let Some(document) = self.documents.get(uri) else {
            return false;
        };
        let file_name = document
            .file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(uri)
            .to_string();
        let decision = divergent_reregister_decision(
            document,
            now_ms,
            self.divergent_history_reregister_at_ms.get(uri).copied(),
        );
        match decision {
            DivergentReregisterDecision::NotDivergent => false,
            DivergentReregisterDecision::Deferred => {
                eprintln!(
                    "[crdt-replica] divergent-history re-register deferred for {file_name}; \
                     reason=editor_not_stable (#divergentapplyreregister)"
                );
                false
            }
            DivergentReregisterDecision::Suppressed { since_last_ms } => {
                eprintln!(
                    "[crdt-replica] divergent-history re-register suppressed for {file_name}; \
                     since_last_ms={since_last_ms} \
                     min_interval_ms={DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS} \
                     fallback=controller_lineage_retirement (#divergentapplyreregister)"
                );
                false
            }
            DivergentReregisterDecision::Attempt { visible } => {
                self.divergent_history_reregister_at_ms
                    .insert(uri.to_string(), now_ms);
                let aliases = self.pending_rename_aliases(uri);
                self.detach(uri);
                let version = self.buffers.get(uri).and_then(|buffer| buffer.version);
                self.attach(uri, &visible, version, AttachBase::Disk);
                self.restore_pending_renames(aliases);
                if self.documents.contains_key(uri) {
                    eprintln!(
                        "[crdt-replica] re-registered {file_name} from the buffer after a \
                         divergent-history delivery (#divergentapplyreregister)"
                    );
                    true
                } else {
                    eprintln!(
                        "[crdt-replica] divergent-history re-register did not commit for {file_name}; \
                         reason=swap_refused (#divergentapplyreregister)"
                    );
                    false
                }
            }
        }
    }

    /// `agent-doc/caret`: publish the caret as the attached document's
    /// presence (`replica_awareness`), in code points of the buffer, when it
    /// moved. A buffer outside agent-doc mode is a strict no-op.
    fn caret(&mut self, params: &CaretParams) {
        let uri = &params.text_document.uri;
        let Some(document) = self.documents.get(uri) else {
            return;
        };
        let Some(buffer) = self.buffers.get(uri) else {
            return;
        };
        let caret = Caret::resolve(&buffer.text, self.session.position_encoding, params);
        if self.carets.get(uri) == Some(&caret) {
            return;
        }
        let user = self.editor_kind().map_or("editor", |kind| kind.as_str());
        let published = controller_replica_request(
            &document.project_root,
            &document.file,
            "replica_awareness",
            &document.identity,
            &document.source,
            caret.awareness_fields(user),
        )
        .is_ok_and(|reply| !matches!(PullReply::parse(&reply), PullReply::Refused(_)));
        if published {
            self.carets.insert(uri.clone(), caret);
        }
    }

    /// `agent-doc/queueView`: the condensed queue view of the live buffer,
    /// the JSON `agent_doc_queue_view_json` answers; `null` for a buffer
    /// outside agent-doc mode.
    fn queue_view(&mut self, id: Value, params: &QueueViewParams) -> Result<()> {
        let Some(text) = self
            .agent_doc_text(&params.text_document.uri)
            .map(str::to_string)
        else {
            return self.respond(id, Value::Null);
        };
        match extensions::queue_view_result(&text, params.options.as_ref()) {
            Ok(view) => self.respond(id, view),
            Err(QueueViewError::InvalidOptions(reason)) => self.error(id, -32602, &reason),
            Err(QueueViewError::Unparseable(reason)) => {
                self.error(id, extensions::REQUEST_FAILED, &reason)
            }
        }
    }

    /// A native save the controller staged for this replica: ask the client
    /// to save only while its buffer shows exactly that revision. The exact
    /// disk is the proof the controller reads; nothing is acknowledged here.
    fn persist_current(&mut self, uri: &str, request: &PersistCurrentRequest) {
        let Some(buffer) = self.buffers.get(uri) else {
            return;
        };
        let in_flight = self
            .persist_requests
            .values()
            .any(|(pending, _)| pending == uri);
        let decision = PersistDecision::decide(
            self.session.agent_doc.persist_current,
            in_flight,
            &buffer.text,
            request,
        );
        if decision != PersistDecision::Ask {
            eprintln!(
                "[editor-lsp] persistCurrent for {uri} not asked; reason={} content_hash={}",
                decision.label(),
                request.content_hash
            );
            return;
        }
        let params = request.params(uri, buffer.version);
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        self.persist_requests
            .insert(request_id, (uri.to_string(), request.clone()));
        let _ = self.send(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": extensions::PERSIST_CURRENT,
            "params": params
        }));
    }

    /// The client's answer to `agent-doc/persistCurrent`, if `message` is
    /// one.
    fn handle_persist_answer(&mut self, message: &Value) -> bool {
        let Some((uri, request)) = message
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|id| self.persist_requests.remove(&id))
        else {
            return false;
        };
        match message
            .get("result")
            .cloned()
            .map(serde_json::from_value::<PersistCurrentResult>)
        {
            Some(Ok(answer)) => {
                eprintln!(
                    "[editor-lsp] persistCurrent for {uri} outcome={} reason={}",
                    answer.outcome.label(),
                    answer.reason.as_deref().unwrap_or("none")
                );
                self.publish_persist_receipt(&uri, &request, answer.outcome);
            }
            _ => eprintln!(
                "[editor-lsp] persistCurrent for {uri} outcome=invalid answer={}",
                message
            ),
        }
        true
    }

    /// `editors/EDITOR-API.md` section 3.8: a kind that advertises
    /// the transport-receipts capability forwards its client's answer as the
    /// typed receipt of the controller's save request (`replica_persist_receipt`),
    /// so the controller's save names what the editor answered. The exact disk
    /// stays the proof of a save; the receipt is what lets the controller tell
    /// a save in flight from a refused or failed one.
    fn publish_persist_receipt(
        &self,
        uri: &str,
        request: &PersistCurrentRequest,
        outcome: extensions::PersistOutcome,
    ) {
        let Some(kind) = self.editor_kind() else {
            return;
        };
        if !liveness::joins_plane(kind)
            || !kind.capabilities().contains(
                &agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
            )
        {
            return;
        }
        let Some(document) = self.documents.get(uri) else {
            return;
        };
        if let Err(error) = controller_replica_request(
            &document.project_root,
            &document.file,
            "replica_persist_receipt",
            &document.identity,
            &document.source,
            json!({
                "content_hash": request.content_hash,
                "content_len": request.content_len,
                "persist_outcome": outcome.label(),
            }),
        ) {
            eprintln!(
                "[editor-lsp] persistCurrent receipt for {uri} did not reach the controller: {error:#}"
            );
        }
    }

    /// The `agent-doc/documentState` of every session buffer.
    fn document_state(&self, uri: &str) -> Option<DocumentState> {
        let editor_kind = self.editor_kind()?.as_str();
        let state = |attachment, delivery| DocumentState {
            text_document: DocumentStateIdentifier {
                uri: uri.to_string(),
            },
            attachment,
            delivery,
            editor_kind,
        };
        let Some(document) = self.documents.get(uri) else {
            return Some(state(Attachment::Detached, Delivery::Idle));
        };
        let attachment = if document.history_divergent {
            Attachment::Divergent
        } else {
            Attachment::Attached
        };
        let delivery = if document.apply_rejections >= MAX_APPLY_REJECTIONS {
            Delivery::Stalled
        } else if document.pending_apply_request.is_some()
            || document.pending_apply_target.is_some()
            || document.replica.text() != document.shadow
        {
            Delivery::Pending
        } else {
            Delivery::Idle
        };
        Some(state(attachment, delivery))
    }

    /// Send `agent-doc/documentState` for each session buffer whose state
    /// changed, to a client that handles it. A buffer that was never in
    /// agent-doc mode gets none; one that leaves it gets `detached` once.
    fn publish_document_states(&mut self) {
        if !self.session.agent_doc.document_state {
            return;
        }
        let mut uris = self.documents.keys().cloned().collect::<Vec<_>>();
        uris.extend(
            self.document_states
                .keys()
                .filter(|uri| !self.documents.contains_key(*uri))
                .cloned(),
        );
        for uri in uris {
            if !self.buffers.contains_key(&uri) {
                // Closed: the editor no longer shows it.
                self.document_states.remove(&uri);
                continue;
            }
            let Some(state) = self.document_state(&uri) else {
                continue;
            };
            if self.document_states.get(&uri) == Some(&state) {
                continue;
            }
            let detached = state.attachment == Attachment::Detached;
            let _ = self.send(state.notification());
            if detached {
                self.document_states.remove(&uri);
            } else {
                self.document_states.insert(uri, state);
            }
        }
    }

    /// `registration_fields`, with `frontend_measured` only after a complete
    /// Neovim snapshot has been published. The document-only literal stays in
    /// `registration_fields` for a client that has sent no surface.
    fn registration_payload(&self, kind: BridgeEditorKind) -> Value {
        let mut fields = registration_fields(kind, &self.session);
        if self.measured_layout && kind == BridgeEditorKind::Nvim {
            fields["layout_authority"] = json!("frontend_measured");
        }
        fields
    }

    /// Pull deferred-clear and `input_required` for open Neovim documents.
    /// Throttled to about one second, and only when the client offered
    /// `operatorNotice`. A projection error skips that document.
    fn poll_turn_notices(&mut self) {
        if self.editor_kind() != Some(BridgeEditorKind::Nvim)
            || !self.session.agent_doc.operator_notice
        {
            return;
        }
        let now = Instant::now();
        if self
            .turn_notice_at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        self.turn_notice_at = Some(now);
        let documents = self
            .documents
            .values()
            .map(|document| (document.file.clone(), document.project_root.clone()))
            .collect::<Vec<_>>();
        for (file, project_root) in documents {
            let Ok(Some(projection)) =
                agent_doc_controller_io::project_controller::read_document_turn_projection(
                    &project_root,
                    &file,
                )
            else {
                continue;
            };
            let key = file.display().to_string();
            let epoch = projection
                .deferred_clear_superseded
                .as_ref()
                .map(|item| item.clear_epoch);
            if surface::deferred_clear_should_notify(&project_root, &key, epoch) {
                let pane = projection
                    .deferred_clear_superseded
                    .as_ref()
                    .map(|item| item.pane.as_str())
                    .unwrap_or("");
                let _ = self.send(json!({
                    "jsonrpc": "2.0",
                    "method": extensions::OPERATOR_NOTICE,
                    "params": surface::superseded_notice(&key, pane),
                }));
            }
            if surface::input_required_should_notify(&project_root, &key, projection.input_required)
            {
                let _ = self.send(json!({
                    "jsonrpc": "2.0",
                    "method": extensions::OPERATOR_NOTICE,
                    "params": surface::input_required_notice(&key),
                }));
            }
        }
    }

    /// Derive `session_command_outcome` and notify once. A generic outcome
    /// answers `{generic:true}` and sends no notice, so the client keeps its
    /// own wording.
    fn session_command(&mut self, id: Value, params: Value) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Params {
            #[serde(default)]
            command: String,
            #[serde(default)]
            succeeded: bool,
            #[serde(default)]
            force: bool,
            #[serde(default)]
            output: String,
            #[serde(default)]
            relative_path: String,
        }
        let Ok(params) = serde_json::from_value::<Params>(params) else {
            return self.respond(id, json!({ "generic": true }));
        };
        match surface::session_command_notice(
            &params.command,
            params.succeeded,
            params.force,
            &params.output,
            &params.relative_path,
        ) {
            Ok(Some(notice)) => {
                let _ = self.send(json!({
                    "jsonrpc": "2.0",
                    "method": extensions::OPERATOR_NOTICE,
                    "params": notice,
                }));
                self.respond(id, json!({ "notified": true }))
            }
            _ => self.respond(id, json!({ "generic": true })),
        }
    }

    fn respond(&mut self, id: Value, result: Value) -> Result<()> {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn error(&mut self, id: Value, code: i64, message: &str) -> Result<()> {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }))
    }

    fn send(&mut self, message: Value) -> Result<()> {
        write_lsp_message(&mut self.writer, &message)
    }
}

/// The `replica_register` payload: process identity plus the editor kind,
/// generation, capabilities, and layout authority (`editors/SPEC.md`
/// section 13, `editors/EDITOR-API.md` section 3.7).
///
/// `editor_version` is the client package generation: for Zed, the extension
/// version the controller compares with `editors/zed/extension.toml`; for
/// every other client, `clientInfo.version`, which the controller reports as
/// informational. `editor_binary_version` is this image. The capability list
/// is the kind's `editors/plugin-parity.tsv` column (`BridgeEditorKind::capabilities`;
/// a kind graduates a cell only while its L1 conformance scenarios pass). No
/// bridge client exposes a layout, so each declares document-only routing.
fn registration_fields(kind: BridgeEditorKind, session: &NegotiatedSession) -> Value {
    let editor_version = registration_editor_version(kind, session);
    json!({
        "editor_pid": std::process::id(),
        "editor_kind": kind.as_str(),
        "editor_version": editor_version,
        "editor_binary_version": env!("CARGO_PKG_VERSION"),
        "capabilities": kind.capabilities(),
        "layout_authority": DOCUMENT_ONLY_LAYOUT_AUTHORITY,
        // `agent-doc/persistCurrent`: the controller stages native saves for
        // this replica only when its client answers them.
        "persist_current": session.agent_doc.persist_current,
    })
}

/// The `editor_version` a registration names: the Zed extension version, or a
/// bridge client's `clientInfo.version`; `unknown` when the client sent none.
fn registration_editor_version(kind: BridgeEditorKind, session: &NegotiatedSession) -> String {
    match kind {
        BridgeEditorKind::Zed => std::env::var(ZED_EXTENSION_VERSION_ENV).ok(),
        BridgeEditorKind::Nvim | BridgeEditorKind::Vim | BridgeEditorKind::Emacs => session
            .client
            .as_ref()
            .and_then(|client| client.version.clone()),
    }
    .map(|version| version.trim().to_string())
    .filter(|version| !version.is_empty())
    .unwrap_or_else(|| "unknown".to_string())
}

/// A `WorkspaceEdit` of one text edit. A client that applies
/// `documentChanges` gets the `VersionedTextDocumentIdentifier` the bridge
/// last saw, so a buffer that moved on answers `applied: false`.
fn workspace_edit(uri: &str, version: Option<i64>, edit: Value, document_changes: bool) -> Value {
    if document_changes {
        json!({
            "documentChanges": [{
                "textDocument": { "uri": uri, "version": version },
                "edits": [edit]
            }]
        })
    } else {
        json!({ "changes": { uri: [edit] } })
    }
}

/// `window/showMessage` asking the operator to restart the language server
/// when the replaced binary could not take the session over in place.
fn restart_prompt(binary: &Path, refusal: &anyhow::Error) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "window/showMessage",
        "params": {
            "type": 2,
            "message": format!(
                "agent-doc: {} was replaced, but this language server could not hand its session to the new binary ({refusal:#}). Run `editor: restart language server` to load it.",
                binary.display()
            )
        }
    })
}

fn publish_replica_projection(document: &OpenDocument, disk_persisted: bool) {
    let _ = controller_replica_request(
        &document.project_root,
        &document.file,
        "replica_projection",
        &document.identity,
        &document.source,
        json!({
            "content_hash": agent_doc_hash::content_hash(&document.shadow),
            "disk_persisted": disk_persisted
        }),
    );
}

fn controller_replica_request(
    project_root: &Path,
    file: &Path,
    method: &str,
    identity: &str,
    source: &str,
    fields: Value,
) -> Result<Value> {
    controller_replica_request_within(
        project_root,
        file,
        method,
        identity,
        source,
        fields,
        agent_doc_controller_io::project_controller::CRDT_REPLICA_RPC_TIMEOUT,
    )
}

fn controller_replica_request_within(
    project_root: &Path,
    file: &Path,
    method: &str,
    identity: &str,
    source: &str,
    fields: Value,
    budget: Duration,
) -> Result<Value> {
    let mut payload = fields.as_object().cloned().unwrap_or_default();
    payload.insert("method".to_string(), Value::String(method.to_string()));
    payload.insert("identity".to_string(), Value::String(identity.to_string()));
    payload.insert("source".to_string(), Value::String(source.to_string()));
    agent_doc_controller_io::project_controller::request_crdt_replica_within(
        project_root,
        file,
        Value::Object(payload),
        budget,
    )
}

pub fn is_agent_doc_markdown(content: &str) -> bool {
    agent_doc_frontmatter::parse(content)
        .ok()
        .and_then(|(frontmatter, _)| frontmatter.session)
        .is_some_and(|session| !session.trim().is_empty())
}

fn file_uri_to_path(uri: &str) -> Result<PathBuf> {
    let encoded = uri
        .strip_prefix("file://")
        .ok_or_else(|| anyhow!("only file:// URIs are supported"))?;
    let decoded = percent_decode(encoded)?;
    #[cfg(windows)]
    let decoded = decoded.strip_prefix('/').unwrap_or(&decoded).to_string();
    Ok(PathBuf::from(decoded))
}

fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let pair = bytes
                .get(index + 1..index + 3)
                .ok_or_else(|| anyhow!("truncated percent escape"))?;
            let pair = std::str::from_utf8(pair)?;
            decoded.push(u8::from_str_radix(pair, 16).context("invalid percent escape")?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).context("file URI is not UTF-8")
}

/// LSP range of only the changed span. A full-document `workspace/applyEdit`
/// moves the caret to the replacement and scrolls the buffer; a span that
/// does not cover the caret leaves that caret and the viewport alone.
fn minimal_lsp_text_edit(before: &str, after: &str, encoding: PositionEncoding) -> Option<Value> {
    let delta = minimal_text_delta(before, after)?;
    let start = delta.offset as usize;
    let end = start + delta.delete_len as usize;
    Some(json!({
        "range": {
            "start": lsp_position_at(before, encoding, start),
            "end": lsp_position_at(before, encoding, end),
        },
        "newText": delta.insert,
    }))
}

/// Caret outside the delta stays on the same character. A caret inside the
/// deleted span stays at the span start, not at the end of the agent write.
#[cfg(test)]
fn map_char_offset_through_delta(offset: usize, delta: &TextDelta) -> usize {
    let start = delta.offset as usize;
    let end = start + delta.delete_len as usize;
    let inserted = delta.insert.chars().count();
    if offset < start {
        offset
    } else if offset >= end {
        offset + inserted - delta.delete_len as usize
    } else {
        start
    }
}

#[cfg(test)]
fn full_document_range(text: &str) -> Value {
    let mut lines = text.split('\n');
    let mut line = 0u64;
    let mut last = lines.next().unwrap_or_default();
    for value in lines {
        line += 1;
        last = value;
    }
    let character = last.encode_utf16().count() as u64;
    json!({
        "start": { "line": 0, "character": 0 },
        "end": { "line": line, "character": character }
    })
}

fn write_lsp_message(writer: &mut impl Write, message: &Value) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_document(uri: &str, text: &str) -> OpenDocument {
        OpenDocument {
            uri: uri.to_string(),
            source: "zed_lsp".to_string(),
            version: None,
            file: PathBuf::from("/tmp/session.md"),
            project_root: PathBuf::from("/tmp"),
            identity: format!("zed-lsp:{}:test", std::process::id()),
            client_id: 7,
            history_lineage: Some("history-a".into()),
            replica: ReplicaState::from_text(7, text),
            shadow: text.to_string(),
            pending_apply_target: None,
            history_divergent: false,
            pending_apply_request: None,
            pending_apply_sent_at: None,
            apply_rejections: 0,
            projection_owed: false,
            liveness_tag: None,
            disk_baseline: None,
            unpublished: None,
            pull_failing: false,
        }
    }

    fn type_at_end(document: &OpenDocument, text: &str) -> Vec<u8> {
        let before = document.replica.state_vector();
        let end = u32::try_from(document.replica.text().chars().count()).unwrap();
        document.replica.apply_local_edit(end, 0, text);
        before
    }

    /// `#q-a1916b38ef89`: a publish that timed out may or may not have been
    /// applied. The next one that is due carries every edit since the first
    /// unacknowledged one, and applying any of them twice changes nothing.
    #[test]
    fn unacknowledged_edits_are_sent_again_with_the_later_ones() {
        let mut document = sample_document("file:///tmp/session.md", "- row\n");
        let controller = ReplicaState::from_encoded(1, &document.replica.encode_state()).unwrap();
        let ok = || Ok(json!({ "origin": 7, "canonical_len": 1, "targets": [] }));
        let start = Instant::now();

        let mut late = None;
        let before = type_at_end(&document, "- one\n");
        let outcome = publish_edits(&mut document, before, start, false, |_, update, budget| {
            assert_eq!(budget, PUBLISH_BUDGET_MIN);
            late = Some(update);
            Err(anyhow!("timed out"))
        });
        assert_eq!(outcome, PublishOutcome::Owed);

        // Not due yet: the edit joins the owed ones without a request.
        let before = type_at_end(&document, "- two\n");
        let outcome = publish_edits(&mut document, before, start, false, |_, _, _| {
            panic!("the retry is not due")
        });
        assert_eq!(outcome, PublishOutcome::Owed);

        let due = document.unpublished.as_ref().unwrap().due;
        let before = document.replica.state_vector();
        let outcome = publish_edits(&mut document, before, due, false, |_, update, budget| {
            assert!(budget >= PUBLISH_BUDGET_MIN);
            controller.apply_update(&update).unwrap();
            ok()
        });
        assert_eq!(outcome, PublishOutcome::Acknowledged);
        assert!(document.unpublished.is_none());
        assert_eq!(controller.text(), "- row\n- one\n- two\n");
        // The abandoned request runs last.
        controller.apply_update(&late.unwrap()).unwrap();
        assert_eq!(controller.text(), "- row\n- one\n- two\n");
    }

    /// A pull may answer `replace`, which projects canonical over the buffer.
    /// While the controller may lack the operator's last edits, none is made.
    #[test]
    fn a_replica_with_unacknowledged_edits_is_not_pulled() {
        let (mut server, _input) = scripted_server();
        let uri = "file:///tmp/session.md";
        let mut document = sample_document(uri, "- row\n");
        let frontier = type_at_end(&document, "- one\n");
        let owed = UnpublishedEdits {
            frontier,
            due: Instant::now() + Duration::from_secs(3600),
            failures: 1,
        };
        document.unpublished = Some(owed.clone());
        server.documents.insert(uri.to_string(), document);
        assert!(!server.settle_unpublished_edits(uri));
        assert_eq!(server.documents[uri].unpublished.as_ref(), Some(&owed));
        server.documents.get_mut(uri).unwrap().unpublished = None;
        assert!(server.settle_unpublished_edits(uri));
    }

    #[test]
    fn a_refused_publish_is_not_owed() {
        let mut document = sample_document("file:///tmp/session.md", "- row\n");
        let before = type_at_end(&document, "- one\n");
        let outcome = publish_edits(&mut document, before, Instant::now(), false, |_, _, _| {
            Ok(json!({ "refused": true, "reason": "detached_authority" }))
        });
        assert_eq!(
            outcome,
            PublishOutcome::Refused(ReplicaRefusalReason::DetachedAuthority)
        );
        assert!(document.unpublished.is_none());
    }

    #[test]
    fn publish_retries_back_off_and_allow_more_time() {
        let now = Instant::now();
        let mut wait = Duration::ZERO;
        let mut budget = PUBLISH_BUDGET_MIN;
        for failures in 1..40 {
            let owed = UnpublishedEdits::after_failure(Vec::new(), failures, now);
            assert!(owed.due - now >= wait);
            wait = owed.due - now;
            assert!(UnpublishedEdits::budget(failures) >= budget);
            budget = UnpublishedEdits::budget(failures);
        }
        assert_eq!(wait, PUBLISH_RETRY_MAX);
        assert_eq!(budget, PUBLISH_BUDGET_MAX);
    }

    /// A controller rebuilt from different text under the same canonical client
    /// id, so its snapshot restates stored op ids with other characters.
    fn fresh_epoch_snapshot(editor_text: &str) -> (ReplicaState, String) {
        let epoch_a = ReplicaState::new(1);
        epoch_a.apply_local_edit(0, 0, editor_text);
        let editor = ReplicaState::from_encoded(7, &epoch_a.encode_state()).unwrap();
        let epoch_b = ReplicaState::new(1);
        epoch_b.apply_local_edit(0, 0, &format!("other {editor_text}"));
        let encoded = BASE64_STANDARD.encode(epoch_b.encode_state());
        (editor, encoded)
    }

    fn same_history_peer_update(editor: &ReplicaState) -> String {
        let peer = ReplicaState::from_encoded(1, &editor.encode_state()).unwrap();
        let before = peer.state_vector();
        peer.apply_local_edit(0, 0, "Z");
        BASE64_STANDARD.encode(peer.diff(&before).unwrap())
    }

    fn reconciled_text(reconcile: &OpeningReconcile, canonical: &str) -> String {
        let mut text = canonical.to_string();
        for edit in reconcile
            .forwarded()
            .map(|batch| batch.edits.as_slice())
            .unwrap_or(&[])
        {
            text = TextDelta {
                offset: edit.offset_code_points as u32,
                delete_len: edit.delete_code_points as u32,
                insert: edit.insert.clone(),
            }
            .apply(&text);
        }
        text
    }

    /// [`disk_reload`]: Zed reloads another program's write into an
    /// unmodified buffer as a `didChange`; that change is foreign text.
    #[test]
    fn a_reload_of_an_unmodified_buffer_is_foreign_text() {
        let saved = "---\nagent_doc_session: z\n---\n# Doc\nsaved\n";
        let foreign = "---\nagent_doc_session: z\n---\n# Doc\nanother tool\n";
        let disk = || Some(foreign.to_string());
        assert_eq!(
            disk_reload(Some(saved), saved, saved, foreign, disk),
            DiskReload::Foreign
        );
        // The controller wrote that disk itself and the replica already holds
        // it: nothing to adopt and nothing to reopen.
        assert_eq!(
            disk_reload(Some(saved), saved, foreign, foreign, disk),
            DiskReload::AlreadyHeld
        );
    }

    /// The reload rule never claims an operator edit.
    /// A write that lands while the registration is being answered is a
    /// foreign one: the client's reload of it must not pass for operator text.
    #[test]
    fn a_write_during_registration_is_not_the_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "opened\n").unwrap();
        let (baseline, registered) = baseline_then_register(&file, || {
            std::fs::write(&file, "foreign\n")?;
            Ok(())
        });
        registered.unwrap();
        assert_eq!(baseline.as_deref(), Some("opened\n"));
        assert_eq!(
            disk_reload(
                baseline.as_deref(),
                "opened\n",
                "opened\n",
                "foreign\n",
                || std::fs::read_to_string(&file).ok(),
            ),
            DiskReload::Foreign
        );
    }

    #[test]
    fn a_failing_registration_backs_off_to_the_longest_gap() {
        let now = Instant::now();
        let mut retry = AttachRetry::after(None, AttachBase::Disk, now);
        assert_eq!(retry.wait, ATTACH_RETRY_MIN);
        assert_eq!(retry.due, now + ATTACH_RETRY_MIN);
        for _ in 0..10 {
            let next = AttachRetry::after(Some(&retry), AttachBase::Disk, now);
            assert!(next.wait >= retry.wait);
            retry = next;
        }
        assert_eq!(retry.wait, ATTACH_RETRY_MAX);
    }

    #[test]
    fn an_operator_edit_is_never_a_reload() {
        let saved = "---\nagent_doc_session: z\n---\n# Doc\nsaved\n";
        let typed = "---\nagent_doc_session: z\n---\n# Doc\nsaved\ntyped\n";
        let unread = || -> Option<String> { panic!("a modified buffer must not read the disk") };
        // Typing after a save: the disk still holds the baseline, so no edit
        // of the unmodified buffer equals it.
        assert_eq!(
            disk_reload(Some(saved), saved, saved, typed, || Some(saved.to_string())),
            DiskReload::No
        );
        // Retyping deleted text back to the saved bytes: the buffer before the
        // keystroke was already modified.
        let deleted = saved.replace("saved\n", "");
        assert_eq!(
            disk_reload(Some(saved), &deleted, &deleted, saved, unread),
            DiskReload::No
        );
        // Typing into a buffer the bridge has no disk revision for.
        assert_eq!(
            disk_reload(None, saved, saved, typed, unread),
            DiskReload::No
        );
        // An unmodified buffer whose change lands anywhere but the disk bytes.
        let foreign = saved.replace("saved", "another tool");
        assert_eq!(
            disk_reload(Some(saved), saved, saved, typed, || Some(foreign.clone())),
            DiskReload::No
        );
        // A file that cannot be read is never a reload.
        assert_eq!(
            disk_reload(Some(saved), saved, saved, &foreign, || None),
            DiskReload::No
        );
    }

    /// `attach_bootstrap_from_canonical`: a buffer that shows its disk
    /// revision (or canonical) holds no operator edit, so canonical is
    /// projected downstream and nothing is published upstream.
    #[test]
    fn a_clean_opening_buffer_projects_canonical() {
        let disk = "---\nagent_doc_session: s\n---\n# A\nfrom disk\n";
        let canonical = format!("{disk}agent wrote\n");
        assert_eq!(
            opening_reconcile(Some(disk), disk, &canonical),
            OpeningReconcile::ProjectCanonical
        );
        assert_eq!(
            opening_reconcile(Some(disk), &canonical, &canonical),
            OpeningReconcile::ProjectCanonical
        );
        // A controller-asked re-bootstrap has no base: canonical wins.
        assert_eq!(
            opening_reconcile(None, "edited\n", &canonical),
            OpeningReconcile::ProjectCanonical
        );
    }

    /// `operator_edit_survives_client_reload`: text typed while the bridge
    /// was down, beside text canonical already holds from before the reload,
    /// is kept; the buffer is never rolled back.
    #[test]
    fn a_dirty_opening_buffer_keeps_text_typed_while_the_bridge_was_down() {
        let disk = "---\nagent_doc_session: r\n---\n# Reload\none\n";
        let canonical = format!("{disk}before reload\n");
        let visible = format!("{disk}before reload\nduring reload\n");
        let reconcile = opening_reconcile(Some(disk), &visible, &canonical);
        assert_ne!(reconcile, OpeningReconcile::ProjectCanonical);
        assert_eq!(reconciled_text(&reconcile, &canonical), visible);
    }

    /// `controller_restart_self_heal`: a relaunched controller bootstraps from
    /// disk, so every unsaved edit the buffer shows is forwarded.
    #[test]
    fn a_relaunched_controller_receives_every_unsaved_edit() {
        let disk = "---\nagent_doc_session: k\n---\n# Reboot\none\n";
        let visible = format!("{disk}before kill\nafter kill\n");
        let reconcile = opening_reconcile(Some(disk), &visible, disk);
        assert!(matches!(reconcile, OpeningReconcile::RollForward(_)));
        assert_eq!(reconciled_text(&reconcile, disk), visible);
    }

    /// Unapplied canonical changes roll forward onto the operator's text.
    #[test]
    fn independent_canonical_changes_roll_forward_onto_the_buffer() {
        let disk = "---\nagent_doc_session: m\n---\n# Doc\nalpha\nbeta\ngamma\n";
        let visible = disk.replace("alpha\n", "alpha\noperator line\n");
        let canonical = format!("{disk}agent line\n");
        let reconcile = opening_reconcile(Some(disk), &visible, &canonical);
        assert!(matches!(reconcile, OpeningReconcile::RollForward(_)));
        assert_eq!(
            reconciled_text(&reconcile, &canonical),
            format!("{visible}agent line\n")
        );
    }

    /// Overlapping edits have no clean merge: the visible buffer wins.
    #[test]
    fn overlapping_edits_keep_the_visible_buffer() {
        let disk = "---\nagent_doc_session: o\n---\n# Doc\nshared line\n";
        let visible = disk.replace("shared line", "operator rewrote it");
        let canonical = disk.replace("shared line", "agent rewrote it");
        let reconcile = opening_reconcile(Some(disk), &visible, &canonical);
        assert!(matches!(reconcile, OpeningReconcile::KeepVisible(_)));
        assert_eq!(reconciled_text(&reconcile, &canonical), visible);
    }

    #[test]
    fn pull_replies_are_typed() {
        assert_eq!(
            PullReply::parse(&json!({ "refused": true, "reason": "detached_authority" })),
            PullReply::Refused(ReplicaRefusalReason::DetachedAuthority)
        );
        assert_eq!(
            PullReply::parse(&json!({ "refused": true, "reason": "missing_replica" })),
            PullReply::Refused(ReplicaRefusalReason::MissingReplica)
        );
        let terminal =
            PullReply::parse(&json!({ "refused": true, "reason": "not_agent_doc_document" }));
        assert_eq!(terminal, PullReply::Refused(ReplicaRefusalReason::Terminal));
        assert!(!ReplicaRefusalReason::Terminal.membership_lost());
        assert!(ReplicaRefusalReason::DetachedAuthority.membership_lost());
        assert!(ReplicaRefusalReason::MissingReplica.membership_lost());
        assert_eq!(
            PullReply::parse(&json!({ "kind": "replace", "replace": "x" })),
            PullReply::Replace
        );
        assert_eq!(
            PullReply::parse(&json!({ "kind": "delta", "updates": [] })),
            PullReply::Delta
        );
        assert_eq!(
            PullReply::parse(&json!({ "updates": [] })),
            PullReply::Delta
        );
        assert_eq!(PullReply::parse(&Value::Null), PullReply::Delta);
    }

    #[test]
    fn the_re_register_loop_guard_allows_one_attempt_per_window() {
        assert!(divergent_history_reregister_due(100_000, None));
        assert!(!divergent_history_reregister_due(100_000, Some(100_000)));
        assert!(!divergent_history_reregister_due(
            100_000 + DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS - 1,
            Some(100_000),
        ));
        assert!(divergent_history_reregister_due(
            100_000 + DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS,
            Some(100_000),
        ));
    }

    #[test]
    fn a_clock_rollback_permits_the_re_register_instead_of_suppressing_it() {
        assert!(divergent_history_reregister_due(90_000, Some(100_000)));
    }

    #[test]
    fn the_decision_attempts_once_per_window_from_the_visible_buffer() {
        let mut document = sample_document("file:///a.md", "alpha\n");
        document.history_divergent = true;
        document.shadow = "visible\n".into();
        assert!(matches!(
            divergent_reregister_decision(&document, 1_000, None),
            DivergentReregisterDecision::Attempt { visible } if visible == "visible\n"
        ));

        document.pending_apply_target = Some("pending".into());
        assert!(matches!(
            divergent_reregister_decision(&document, 1_000, None),
            DivergentReregisterDecision::Deferred
        ));

        document.pending_apply_target = None;
        assert!(matches!(
            divergent_reregister_decision(
                &document,
                1_000 + DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS - 1,
                Some(1_000),
            ),
            DivergentReregisterDecision::Suppressed { .. }
        ));
        assert!(matches!(
            divergent_reregister_decision(
                &document,
                1_000 + DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS,
                Some(1_000),
            ),
            DivergentReregisterDecision::Attempt { .. }
        ));
        assert!(matches!(
            divergent_reregister_decision(&document, 500, Some(1_000)),
            DivergentReregisterDecision::Attempt { .. }
        ));
    }

    #[test]
    fn a_divergent_delivery_is_refused_whole_and_later_pulls_are_not_applied() {
        let (editor, bad) = fresh_epoch_snapshot("alpha\n");
        let before = editor.text();
        let mut document = sample_document("file:///a.md", "alpha\n");
        document.replica = editor;
        let effect = apply_pulled_updates(
            &mut document,
            &json!({ "updates": [{ "origin": 1_u64, "update_b64": bad }] }),
        );
        assert!(matches!(effect, PulledUpdateEffect::DivergentHistory));
        assert!(document.history_divergent);
        assert_eq!(document.replica.text(), before);

        let peer = same_history_peer_update(&document.replica);
        let effect = apply_pulled_updates(
            &mut document,
            &json!({ "updates": [{ "origin": 1_u64, "update_b64": peer }] }),
        );
        assert!(matches!(effect, PulledUpdateEffect::AlreadyDivergent));
        assert_eq!(
            document.replica.text(),
            before,
            "a replica known to hold another history must not take a later delivery"
        );

        let effect = apply_pulled_updates(&mut document, &json!({ "updates": [] }));
        assert!(
            matches!(effect, PulledUpdateEffect::AlreadyDivergent),
            "the mark outlives the refused delivery"
        );
    }

    #[test]
    fn an_ordinary_apply_failure_is_not_a_divergent_history() {
        let mut document = sample_document("file:///a.md", "alpha\n");
        let before = document.replica.text();
        let garbage = BASE64_STANDARD.encode(b"not-a-crdt-update");
        let effect = apply_pulled_updates(
            &mut document,
            &json!({ "updates": [{ "origin": 1_u64, "update_b64": garbage }] }),
        );
        assert!(matches!(
            effect,
            PulledUpdateEffect::Applied { changed: false }
        ));
        assert!(!document.history_divergent);
        assert_eq!(document.replica.text(), before);
    }

    #[test]
    fn a_same_history_peer_update_still_applies() {
        let mut document = sample_document("file:///a.md", "alpha\n");
        let before = document.replica.text();
        let peer = same_history_peer_update(&document.replica);
        let effect = apply_pulled_updates(
            &mut document,
            &json!({ "updates": [{ "origin": 1_u64, "update_b64": peer }] }),
        );
        assert!(matches!(
            effect,
            PulledUpdateEffect::Applied { changed: true }
        ));
        assert!(!document.history_divergent);
        assert_ne!(document.replica.text(), before);
    }

    #[test]
    fn a_history_lineage_mismatch_is_not_the_divergent_window() {
        let mut document = sample_document("file:///a.md", "alpha\n");
        let before = document.replica.text();
        let peer = same_history_peer_update(&document.replica);
        let effect = apply_pulled_updates(
            &mut document,
            &json!({
                "history_lineage": "history-b",
                "updates": [{
                    "origin": 1_u64,
                    "history_lineage": "history-b",
                    "update_b64": peer
                }]
            }),
        );
        assert!(matches!(effect, PulledUpdateEffect::LineageMismatch));
        assert!(!document.history_divergent);
        assert_eq!(document.replica.text(), before);
    }

    #[test]
    fn a_second_refusal_inside_the_window_does_not_reregister() {
        let (mut server, _sender) = scripted_server();
        let mut kept = sample_document("file:///kept.md", "alpha\n");
        kept.history_divergent = true;
        let mut other = sample_document("file:///other.md", "beta\n");
        other.history_divergent = true;
        let kept_uri = kept.uri.clone();
        let other_uri = other.uri.clone();
        server.documents.insert(kept_uri.clone(), kept);
        server.documents.insert(other_uri.clone(), other);
        let now_ms = 1_000_000_u64;
        server
            .divergent_history_reregister_at_ms
            .insert(kept_uri.clone(), now_ms);

        let attempted = server.reregister_after_divergent_history_at(
            &kept_uri,
            now_ms + DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS - 1,
        );
        assert!(!attempted);
        assert!(
            server.documents.contains_key(&kept_uri),
            "inside the window the member stays attached"
        );
        assert_eq!(
            server.divergent_history_reregister_at_ms[&kept_uri], now_ms,
            "a suppressed refusal must not refresh the stamp"
        );
        let other_decision = divergent_reregister_decision(
            server.documents.get(&other_uri).unwrap(),
            now_ms,
            server
                .divergent_history_reregister_at_ms
                .get(&other_uri)
                .copied(),
        );
        assert!(
            matches!(other_decision, DivergentReregisterDecision::Attempt { .. }),
            "the window is one document, not the whole sidecar"
        );
    }

    #[test]
    fn an_inflight_apply_edit_defers_without_spending_the_window() {
        let (mut server, _sender) = scripted_server();
        let mut document = sample_document("file:///s.md", "alpha\n");
        document.history_divergent = true;
        document.pending_apply_target = Some("alpha\nremote\n".into());
        let uri = document.uri.clone();
        server.documents.insert(uri.clone(), document);

        let attempted = server.reregister_after_divergent_history_at(&uri, 1_000_000);
        assert!(!attempted);
        assert!(
            !server.divergent_history_reregister_at_ms.contains_key(&uri),
            "a buffer that moved must not spend the window"
        );
        assert!(server.documents.contains_key(&uri));
    }

    #[test]
    fn a_local_edit_on_a_divergent_replica_updates_the_buffer_and_does_not_publish() {
        let (mut server, _sender) = scripted_server();
        let mut document =
            sample_document("file:///s.md", "---\nagent_doc_session: s\n---\nbody\n");
        document.history_divergent = true;
        let before = document.replica.text();
        server.documents.insert(document.uri.clone(), document);
        server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": "file:///s.md" },
                    "contentChanges": [{
                        "text": "---\nagent_doc_session: s\n---\nbody\ntyped\n"
                    }]
                }
            }))
            .unwrap();
        let document = server.documents.get("file:///s.md").unwrap();
        assert!(document.history_divergent);
        assert_eq!(document.replica.text(), before);
        assert!(document.shadow.ends_with("typed\n"));
        assert!(document.pending_apply_target.is_none());
        assert!(
            server.writer.is_empty(),
            "a retired history must not emit an editor edit"
        );
    }

    #[test]
    fn resume_restores_the_divergent_reregister_stamp() {
        let (mut server, _sender) = scripted_server();
        let mut document = sample_document("file:///s.md", "alpha\n");
        document.history_divergent = true;
        server.resume(handoff::ResumedSession {
            next_request_id: 4,
            shutdown_requested: false,
            pending_input: Vec::new(),
            documents: vec![document],
            divergent_history_reregister_at_ms: vec![handoff::DivergentReregisterStamp {
                uri: "file:///s.md".into(),
                at_ms: 42,
            }],
            session: NegotiatedSession::default(),
            buffers: Vec::new(),
        });
        assert!(server.documents["file:///s.md"].history_divergent);
        assert_eq!(
            server
                .divergent_history_reregister_at_ms
                .get("file:///s.md"),
            Some(&42)
        );
        let state = server.handoff_state();
        assert_eq!(state.divergent_history_reregister_at_ms.len(), 1);
        assert_eq!(state.divergent_history_reregister_at_ms[0].at_ms, 42);
        assert!(state.documents[0].history_divergent);
    }

    #[test]
    fn the_poll_routes_divergent_history_through_the_guard() {
        let source = include_str!("lib.rs");
        let poll = source
            .split("fn poll_remote_updates(&mut self) {")
            .nth(1)
            .and_then(|tail| tail.split("fn reregister_after_divergent_history(").next())
            .expect("poll body");
        assert!(
            poll.contains(
                "PulledUpdateEffect::DivergentHistory | PulledUpdateEffect::AlreadyDivergent"
            ),
            "a -4 mark must reach the guarded re-register"
        );
        assert!(poll.contains("self.reregister_after_divergent_history(&uri)"));
        assert!(
            poll.contains("PulledUpdateEffect::LineageMismatch"),
            "a history-lineage mismatch stays on its own immediate path"
        );
        let mismatch = poll
            .split("PulledUpdateEffect::LineageMismatch =>")
            .nth(1)
            .and_then(|tail| tail.split("PulledUpdateEffect::DivergentHistory").next())
            .expect("lineage arm");
        assert!(
            !mismatch.contains("reregister_after_divergent_history"),
            "the lineage mismatch must not spend the -4 window"
        );
        let reregister = source
            .split("fn reregister_after_divergent_history_at(")
            .nth(1)
            .and_then(|tail| tail.split("fn respond(&mut self").next())
            .expect("reregister body");
        let decision = reregister
            .find("divergent_reregister_decision(")
            .expect("decision");
        let stamp = reregister
            .find(".insert(uri.to_string(), now_ms)")
            .expect("stamp");
        let detach = reregister.find("self.detach(uri)").expect("detach");
        assert!(decision < stamp, "decide before stamping");
        assert!(
            stamp < detach,
            "the window is stamped when the registration is attempted"
        );
        let guard = source
            .split("fn divergent_reregister_decision(")
            .nth(1)
            .and_then(|tail| tail.split("pub fn is_agent_doc_markdown").next())
            .expect("decision body");
        let fence = guard.find("pending_apply_target.is_some()").expect("fence");
        let due = guard
            .find("divergent_history_reregister_due(")
            .expect("due");
        assert!(
            fence < due,
            "an in-flight edit must not reach the window check"
        );
    }

    #[test]
    fn agent_doc_mode_requires_a_nonempty_session_marker() {
        assert!(is_agent_doc_markdown(
            "---\nagent_doc_session: session-1\n---\n# Task\n"
        ));
        assert!(!is_agent_doc_markdown("# ordinary markdown\n"));
        assert!(!is_agent_doc_markdown(
            "---\ntitle: Notes\ntags: [work]\n---\n# Notes\n"
        ));
        assert!(!is_agent_doc_markdown(
            "---\nagent_doc_session: ''\n---\n# Not active\n"
        ));
        assert!(!is_agent_doc_markdown(
            "---\nagent_doc_session: [invalid\n---\n# Broken\n"
        ));
    }

    #[test]
    fn file_uri_decoding_preserves_spaces_and_unicode() {
        assert_eq!(
            file_uri_to_path("file:///tmp/agent%20doc/%E6%97%A5%E6%9C%AC.md").unwrap(),
            PathBuf::from("/tmp/agent doc/日本.md")
        );
    }

    #[test]
    fn a_realtime_write_keeps_a_caret_outside_the_edit_on_the_same_character() {
        let before = "<!-- agent:status -->\nok\n<!-- /agent:status -->\n\n<!-- agent:queue -->\noperator is reading this\n<!-- /agent:queue -->\n";
        let after = before.replacen("ok", "ok\nupdated", 1);
        let edit = minimal_lsp_text_edit(before, &after, PositionEncoding::Utf16)
            .expect("status write is a span");
        assert_ne!(
            edit["range"],
            full_document_range(before),
            "a full-document applyEdit moves the caret and scrolls"
        );
        let delta = minimal_text_delta(before, &after).expect("delta");
        let caret = before.find("operator is reading this").unwrap();
        let mapped = map_char_offset_through_delta(caret, &delta);
        assert_eq!(
            &after[mapped..mapped + "operator is reading this".len()],
            "operator is reading this"
        );
        let edit_end_line = edit["range"]["end"]["line"].as_u64().unwrap();
        let caret_line = before[..caret].chars().filter(|ch| *ch == '\n').count() as u64;
        assert!(
            edit_end_line < caret_line,
            "the applied range must end above the operator caret"
        );
    }

    #[test]
    fn minimal_lsp_text_edit_counts_utf16_columns() {
        let before = "first\n😀x";
        let after = "first\n😀YZ";
        let edit = minimal_lsp_text_edit(before, after, PositionEncoding::Utf16)
            .expect("emoji tail changes");
        assert_eq!(
            edit["range"],
            json!({
                "start": { "line": 1, "character": 2 },
                "end": { "line": 1, "character": 3 }
            })
        );
        assert_eq!(edit["newText"], "YZ");
    }

    #[test]
    fn full_document_range_uses_utf16_positions() {
        assert_eq!(
            full_document_range("first\n😀x"),
            json!({
                "start": { "line": 0, "character": 0 },
                "end": { "line": 1, "character": 3 }
            })
        );
    }

    #[test]
    fn full_sync_queue_additions_project_as_incremental_operator_deltas() {
        let before = "header\n<!-- agent:queue go -->\n- existing\n<!-- /agent:queue -->\n";
        let after =
            "header\n<!-- agent:queue go -->\n- existing\n- newly added\n<!-- /agent:queue -->\n";
        let delta =
            minimal_text_delta(before, after).expect("queue addition should produce a delta");
        assert_eq!(delta.delete_len, 0);
        assert_eq!(delta.insert, "- newly added\n");
        assert_eq!(
            before
                .chars()
                .take(delta.offset as usize)
                .collect::<String>()
                + &delta.insert
                + &before
                    .chars()
                    .skip(delta.offset as usize)
                    .collect::<String>(),
            after
        );
    }

    #[test]
    fn full_sync_projection_never_replaces_an_unchanged_buffer() {
        assert_eq!(minimal_text_delta("same\n", "same\n"), None);
    }

    /// EDITOR-API.md section 3.1: with `utf-8` negotiated, an edit column
    /// counts bytes, so a multi-byte line lands where the client expects.
    #[test]
    fn minimal_lsp_text_edit_counts_the_negotiated_encoding() {
        let before = "first\n😀x";
        let after = "first\n😀YZ";
        let edit = minimal_lsp_text_edit(before, after, PositionEncoding::Utf8).unwrap();
        assert_eq!(
            edit["range"],
            json!({
                "start": { "line": 1, "character": 4 },
                "end": { "line": 1, "character": 5 }
            })
        );
    }

    #[test]
    fn workspace_edits_are_versioned_only_for_a_client_that_applies_them() {
        let edit = json!({ "range": full_document_range(""), "newText": "x" });
        let versioned = workspace_edit("file:///s.md", Some(7), edit.clone(), true);
        assert_eq!(
            versioned["documentChanges"][0]["textDocument"],
            json!({ "uri": "file:///s.md", "version": 7 })
        );
        assert_eq!(versioned["documentChanges"][0]["edits"][0], edit);
        let plain = workspace_edit("file:///s.md", Some(7), edit.clone(), false);
        assert_eq!(plain, json!({ "changes": { "file:///s.md": [edit] } }));
    }

    #[test]
    fn did_save_requires_replica_shadow_and_disk_exactness() {
        let source = include_str!("lib.rs");
        let body = source
            .split("fn did_save(&mut self, params: &Value) {")
            .nth(1)
            .and_then(|tail| tail.split("fn reconcile_mode").next())
            .expect("did_save body");
        assert!(body.contains("document.replica.text() != document.shadow"));
        assert!(body.contains("std::fs::read_to_string(&document.file)"));
        assert!(body.contains("disk_text != document.shadow"));
        assert!(body.contains("publish_replica_projection(document, true)"));
    }

    #[test]
    fn lsp_framing_round_trips() {
        let message = json!({"jsonrpc": "2.0", "method": "initialized", "params": {}});
        let mut bytes = Vec::new();
        write_lsp_message(&mut bytes, &message).unwrap();
        let decoded = take_frame(&mut bytes).unwrap().unwrap();
        assert_eq!(decoded, message);
        assert!(bytes.is_empty());
    }

    #[test]
    fn registration_names_kind_generation_capabilities_and_layout_authority() {
        use agent_doc_document_realtime::editor_contract::ZED_LSP_CAPABILITIES;
        let fields = registration_fields(BridgeEditorKind::Zed, &NegotiatedSession::default());
        assert_eq!(fields["editor_pid"], json!(std::process::id()));
        assert_eq!(fields["editor_kind"], json!("zed"));
        assert_eq!(
            fields["editor_binary_version"],
            json!(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(fields["capabilities"], json!(ZED_LSP_CAPABILITIES));
        assert_eq!(fields["layout_authority"], json!("document_only"));
        assert!(fields["editor_version"].is_string());

        // Any other client registers its own kind, and `clientInfo.version`
        // as the informational package generation.
        let session = NegotiatedSession {
            client: Some(session::ClientInfo {
                name: "Neovim".into(),
                version: Some("0.12.7".into()),
            }),
            ..NegotiatedSession::default()
        };
        let fields = registration_fields(BridgeEditorKind::Nvim, &session);
        assert_eq!(fields["editor_kind"], json!("nvim"));
        assert_eq!(fields["editor_version"], json!("0.12.7"));
        assert_eq!(
            fields["capabilities"],
            json!(agent_doc_document_realtime::editor_contract::NVIM_LSP_CAPABILITIES)
        );
        assert_eq!(fields["layout_authority"], json!("document_only"));
    }

    /// `editor-lsp` without `--editor` takes the kind from `clientInfo`, and
    /// refuses to initialize when neither names one.
    #[test]
    fn editor_lsp_initialize_resolves_the_kind_and_negotiates() {
        let (sender_server, _sender) = scripted_server();
        let mut server =
            Server::with_options(Vec::new(), sender_server.input, BridgeOptions::editor(None));
        server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "clientInfo": { "name": "Unknown" } }
            }))
            .unwrap();
        server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 2, "method": "initialize",
                "params": {
                    "clientInfo": { "name": "Neovim", "version": "0.12.7" },
                    "capabilities": { "general": { "positionEncodings": ["utf-8"] } }
                }
            }))
            .unwrap();
        let output = decode_output(std::mem::take(&mut server.writer));
        assert_eq!(output[0]["error"]["code"], -32602, "{output:?}");
        let result = &output[1]["result"];
        assert_eq!(result["capabilities"]["positionEncoding"], "utf-8");
        assert_eq!(result["capabilities"]["textDocumentSync"]["change"], 2);
        assert_eq!(result["serverInfo"]["name"], "agent-doc-editor-lsp");
        assert_eq!(server.editor_kind(), Some(BridgeEditorKind::Nvim));
    }

    /// `#queuetreegutter`: an agent-doc buffer answers queue folds and glyph
    /// hints from its tracked text; any other Markdown buffer answers null.
    #[test]
    fn queue_view_requests_answer_only_agent_doc_buffers() {
        let (mut server, _sender) = scripted_server();
        let doc = concat!(
            "---\nagent_doc_session: s\n---\n",
            "<!-- agent:queue id=\"main\" -->\n",
            "- ### ~~Ship alpha [#q-alpha]~~\n",
            "  - ~~step one~~\n",
            "<!-- /agent:queue -->\n",
        );
        server.track_queue_view("file:///s.md", doc);
        server.track_queue_view("file:///plain.md", "# notes\n<!-- agent:queue -->\n");
        let request = |id: u64, method: &str, uri: &str| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": {
                    "textDocument": { "uri": uri },
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 9, "character": 0 } }
                }
            })
        };
        for message in [
            request(1, "textDocument/foldingRange", "file:///s.md"),
            request(2, "textDocument/inlayHint", "file:///s.md"),
            request(3, "textDocument/foldingRange", "file:///plain.md"),
        ] {
            server.handle_message(message).unwrap();
        }
        let output = decode_output(std::mem::take(&mut server.writer));
        assert_eq!(output[0]["result"][0]["startLine"], 4, "{output:?}");
        assert_eq!(output[0]["result"][0]["endLine"], 5);
        assert_eq!(output[1]["result"][0]["label"], "✓");
        assert_eq!(output[1]["result"][0]["tooltip"], "agent-doc queue: done");
        assert_eq!(output[2]["result"], Value::Null);
    }

    /// `#treestatuszed`: the code action menu on an agent-doc buffer's queue
    /// offers the tree-status answer and one deletion per deletable subtree;
    /// running the answer's command shows its text; any other Markdown buffer
    /// answers null.
    #[test]
    fn tree_status_code_actions_answer_only_agent_doc_buffers() {
        let (mut server, _sender) = scripted_server();
        let doc = concat!(
            "---\nagent_doc_session: s\n---\n",
            "<!-- agent:queue id=\"main\" -->\n",
            "- ~~do [#alpha]~~\n",
            "  - ~~step one~~\n",
            "- 🚧 [#subagent:beta#1] do [#beta]\n",
            "<!-- /agent:queue -->\n",
        );
        server.track_queue_view("file:///s.md", doc);
        server.track_queue_view("file:///plain.md", "# notes\n<!-- agent:queue -->\n");
        let code_action = |id: u64, uri: &str| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "textDocument/codeAction",
                "params": {
                    "textDocument": { "uri": uri },
                    "range": { "start": { "line": 4, "character": 0 }, "end": { "line": 4, "character": 0 } },
                    "context": { "diagnostics": [], "triggerKind": 1 }
                }
            })
        };
        server
            .handle_message(code_action(1, "file:///s.md"))
            .unwrap();
        server
            .handle_message(code_action(2, "file:///plain.md"))
            .unwrap();
        let output = decode_output(std::mem::take(&mut server.writer));
        let actions = output[0]["result"].as_array().expect("actions");
        assert_eq!(actions.len(), 2, "{output:?}");
        assert_eq!(
            actions[1]["edit"]["changes"]["file:///s.md"][0]["range"],
            json!({ "start": { "line": 4, "character": 0 }, "end": { "line": 6, "character": 0 } })
        );
        assert_eq!(output[1]["result"], Value::Null);

        let command = actions[0]["command"].clone();
        server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "workspace/executeCommand",
                "params": { "command": command["command"], "arguments": command["arguments"] }
            }))
            .unwrap();
        let output = decode_output(std::mem::take(&mut server.writer));
        assert_eq!(output[0]["method"], "window/showMessage", "{output:?}");
        assert_eq!(output[0]["params"]["message"], command["arguments"][0]);
        assert!(
            output[0]["params"]["message"]
                .as_str()
                .unwrap()
                .contains("Deletable:")
        );
        assert_eq!(output[1]["id"], 3);
        assert_eq!(output[1]["result"], Value::Null);
    }

    #[test]
    fn initialize_advertises_tree_status_code_actions_and_command() {
        let (mut server, _sender) = scripted_server();
        server
            .handle_message(
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            )
            .unwrap();
        let output = decode_output(std::mem::take(&mut server.writer));
        let capabilities = &output[0]["result"]["capabilities"];
        assert_eq!(
            capabilities["codeActionProvider"]["codeActionKinds"],
            json!(["source", "quickfix"])
        );
        assert_eq!(
            capabilities["executeCommandProvider"]["commands"],
            json!(["agent-doc.treeStatus"])
        );
    }

    type ScriptedInput = std::sync::mpsc::Sender<std::io::Result<Vec<u8>>>;

    fn scripted_server() -> (Server<Vec<u8>, input::ChunkInput>, ScriptedInput) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (
            Server::new(Vec::new(), input::ChunkInput::from_receiver(receiver)),
            sender,
        )
    }

    fn decode_output(mut bytes: Vec<u8>) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Some(message) = take_frame(&mut bytes).unwrap() {
            messages.push(message);
        }
        assert!(bytes.is_empty(), "output must be whole frames");
        messages
    }

    /// A resumed image parses the bytes the old image had read but not yet
    /// framed before anything Zed writes afterwards, and continues the
    /// server request ids.
    #[test]
    fn a_resumed_session_serves_carried_partial_input_first() {
        let request = json!({"jsonrpc": "2.0", "id": 9, "method": "shutdown"});
        let mut framed = Vec::new();
        write_lsp_message(&mut framed, &request).unwrap();
        let (head, tail) = framed.split_at(framed.len() / 2);

        let (mut server, sender) = scripted_server();
        server.resume(handoff::ResumedSession {
            next_request_id: 12,
            shutdown_requested: false,
            pending_input: head.to_vec(),
            documents: Vec::new(),
            divergent_history_reregister_at_ms: Vec::new(),
            session: NegotiatedSession::default(),
            buffers: Vec::new(),
        });
        let exit = json!({"jsonrpc": "2.0", "method": "exit"});
        let mut rest = tail.to_vec();
        write_lsp_message(&mut rest, &exit).unwrap();
        sender.send(Ok(rest)).unwrap();
        drop(sender);

        assert_eq!(server.next_request_id, 12);
        let output = run_to_completion(server);
        assert_eq!(
            output,
            vec![json!({"jsonrpc": "2.0", "id": 9, "result": null})]
        );
    }

    fn run_to_completion(mut server: Server<Vec<u8>, input::ChunkInput>) -> Vec<Value> {
        // `serve` consumes the server; drive the same loop to keep the writer.
        loop {
            let mut done = false;
            while let Some(message) = take_frame(&mut server.pending_input).unwrap() {
                if server.handle_message(message).unwrap() {
                    done = true;
                    break;
                }
            }
            if done {
                break;
            }
            match server
                .input
                .read_available(&mut server.pending_input, PULL_INTERVAL)
                .unwrap()
            {
                ReadOutcome::Data | ReadOutcome::Timeout => {}
                ReadOutcome::Eof => break,
            }
        }
        decode_output(std::mem::take(&mut server.writer))
    }

    #[test]
    fn handoff_state_captures_unframed_input_and_request_ids() {
        let (mut server, _sender) = scripted_server();
        server.pending_input = b"Content-Length: 99\r\n".to_vec();
        server.next_request_id = 5;
        let state = server.handoff_state();
        assert_eq!(state.schema, handoff::HANDOFF_SCHEMA);
        assert_eq!(state.from_pid, std::process::id());
        assert_eq!(state.next_request_id, 5);
        let session = state.restore(Some(std::process::id())).unwrap();
        assert_eq!(session.pending_input, b"Content-Length: 99\r\n");
    }

    /// Replace an executable launch path with a file that cannot validate a
    /// handoff, then tick the server's binary pickup three times.
    #[cfg(unix)]
    fn pick_up_unloadable_replacement<I: LspInput>(server: &mut Server<Vec<u8>, I>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let launch = dir.path().join("agent-doc");
        let write = |path: &Path, bytes: &[u8]| {
            std::fs::write(path, bytes).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write(&launch, b"#!/bin/sh\nexit 0\n");
        let start = Instant::now();
        server.binary_watch = Some(BinaryWatch::for_test(launch.clone(), start));
        let next = dir.path().join("agent-doc.next");
        // Exits 0 but never prints the handoff acceptance token.
        write(&next, b"#!/bin/sh\nexit 0\n# replaced\n");
        std::fs::rename(&next, &launch).unwrap();
        for n in 0..3u32 {
            server.pick_up_replaced_binary(start + handoff::BINARY_CHECK_INTERVAL * n);
        }
    }

    /// A replacement that cannot prove it accepts the session is refused
    /// once, the running image keeps serving, and the operator is told to
    /// restart the language server.
    #[cfg(unix)]
    #[test]
    fn a_refused_replacement_keeps_serving_and_prompts_a_restart_once() {
        let (mut server, _sender) = scripted_server();
        server.pending_input = b"Content-Length: 3".to_vec();
        pick_up_unloadable_replacement(&mut server);
        let output = decode_output(std::mem::take(&mut server.writer));
        assert_eq!(output.len(), 1, "exactly one prompt: {output:?}");
        assert_eq!(output[0]["method"], json!("window/showMessage"));
        let message = output[0]["params"]["message"].as_str().unwrap();
        assert!(message.contains("restart language server"), "{message}");
        assert_eq!(server.pending_input, b"Content-Length: 3");
    }

    /// A reader thread may hold bytes the serving thread has not seen, so a
    /// server reading through one never replaces its image.
    #[cfg(unix)]
    #[test]
    fn a_threaded_reader_never_hands_over() {
        let mut server = Server::new(
            Vec::new(),
            input::ChunkInput::spawn_reader(std::io::empty()),
        );
        pick_up_unloadable_replacement(&mut server);
        assert!(server.writer.is_empty(), "no probe, no prompt");
    }

    #[test]
    fn the_restart_prompt_names_the_binary_and_the_refusal() {
        let prompt = restart_prompt(Path::new("/opt/agent-doc"), &anyhow!("probe refused"));
        assert_eq!(prompt["method"], json!("window/showMessage"));
        let message = prompt["params"]["message"].as_str().unwrap();
        assert!(message.contains("/opt/agent-doc"));
        assert!(message.contains("probe refused"));
        assert!(message.contains("restart language server"));
    }
}
