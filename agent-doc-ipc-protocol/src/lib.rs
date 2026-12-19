//! Pure IPC protocol classification policy for agent-doc.
//!
//! This crate owns reusable decisions about plugin IPC payloads. It does not
//! create sockets, read or write files, spawn listener threads, or mutate
//! documents.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fmt;

/// Cross-language names for intents sent to a registered editor endpoint.
/// Rust, JetBrains, and VS Code use the same semantic names and wire tokens so
/// transport code cannot silently reinterpret an operation at a seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditorIntent {
    ApplyCanonical,
    /// Apply a batch of node-keyed structural ops (strike / mark_done) WITHOUT a
    /// whole-buffer canonical replace. Carries `node_patches` only; the editor
    /// applies them to its live buffer via the existing node-patch machinery
    /// (`agent_doc_apply_node_patches`) and publishes the same receipt. This is
    /// the CRDT structural-op channel (`#crdtstructops` Phase C) that retires the
    /// flock-serialized full-text rewrite for the queue consume sites.
    ApplyStructuralOp,
    Reposition,
    RefreshContent,
    ObserveLazilyCurrent,
    /// Persist the exact, already-visible editor revision through the host
    /// editor's native save lifecycle. The payload carries an expected hash and
    /// byte length; adapters must reject rather than replace a newer buffer.
    PersistCurrent,
    DeliverCrdtRemote,
    /// Temporarily make one live editor document immutable and detach its CRDT
    /// replica so a coordinated cross-document operation can own disk authority.
    FreezeForExtract,
    /// Reload a document changed by a coordinated extract, restore editability,
    /// and re-register its CRDT replica.
    ResumeAfterExtract,
    RefreshVcs,
    /// Ask a live editor host to put an actionable restart prompt in front of
    /// the operator after an on-disk plugin generation replacement.
    PromptRestart,
    ReloadLibrary,
}

impl EditorIntent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApplyCanonical => "apply_canonical",
            Self::ApplyStructuralOp => "apply_structural_op",
            Self::Reposition => "reposition",
            Self::RefreshContent => "refresh_content",
            Self::ObserveLazilyCurrent => "observe_lazily_current",
            Self::PersistCurrent => "persist_current",
            Self::DeliverCrdtRemote => "deliver_crdt_remote",
            Self::FreezeForExtract => "freeze_for_extract",
            Self::ResumeAfterExtract => "resume_after_extract",
            Self::RefreshVcs => "refresh_vcs",
            Self::PromptRestart => "prompt_restart",
            Self::ReloadLibrary => "reload_library",
        }
    }
}

/// Version of the connection-level IPC negotiation contract.
///
/// Every connection must negotiate this protocol before an editor intent can
/// reach the plugin callback. Bump this only for an incompatible wire change.
pub const IPC_PROTOCOL_VERSION: u32 = 1;

/// Build and protocol identity for one IPC peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcPeerIdentity {
    pub protocol_version: u32,
    pub build_id: String,
}

impl IpcPeerIdentity {
    pub fn new(protocol_version: u32, build_id: impl Into<String>) -> Self {
        Self {
            protocol_version,
            build_id: build_id.into(),
        }
    }
}

/// A connection-level compatibility failure detected before an editor intent
/// is admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcHandshakeError {
    Malformed {
        expected_type: &'static str,
    },
    UnexpectedType {
        expected_type: &'static str,
        received_type: Option<String>,
    },
    ProtocolMismatch {
        expected: u32,
        received: u32,
    },
    /// `#ipcmismatchlabels`: named by ROLE, not by which side detected it. The
    /// fields used to be `expected`/`received` (the validator's own build, then
    /// the peer's), and `Display` printed them as `listener=`/`client=`. That is
    /// only true on the listener side: on the client side it swapped them, so a
    /// stale editor listener read as a stale controller and the reload dedup
    /// keyed on the sender's own build.
    BuildMismatch {
        listener: String,
        client: String,
    },
}

impl IpcHandshakeError {
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Malformed { .. } | Self::UnexpectedType { .. } => "ipc_handshake_required",
            Self::ProtocolMismatch { .. } => "ipc_protocol_mismatch",
            Self::BuildMismatch { .. } => "ipc_build_mismatch",
        }
    }
}

impl fmt::Display for IpcHandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { expected_type } => {
                write!(f, "malformed IPC handshake; expected {expected_type}")
            }
            Self::UnexpectedType {
                expected_type,
                received_type,
            } => write!(
                f,
                "IPC handshake required {expected_type}, received {}",
                received_type.as_deref().unwrap_or("<missing type>")
            ),
            Self::ProtocolMismatch { expected, received } => write!(
                f,
                "IPC protocol mismatch: listener={expected}, client={received}"
            ),
            Self::BuildMismatch { listener, client } => {
                write!(
                    f,
                    "IPC build mismatch: listener={listener}, client={client}"
                )
            }
        }
    }
}

impl std::error::Error for IpcHandshakeError {}

/// Build the first line sent by an IPC client.
pub fn ipc_hello_message(identity: &IpcPeerIdentity) -> serde_json::Value {
    serde_json::json!({
        "type": "ipc_hello",
        "protocol_version": identity.protocol_version,
        "build_id": identity.build_id,
    })
}

/// Build the listener's successful response to [`ipc_hello_message`].
pub fn ipc_hello_ack_message(identity: &IpcPeerIdentity) -> serde_json::Value {
    serde_json::json!({
        "type": "ipc_hello_ack",
        "protocol_version": identity.protocol_version,
        "build_id": identity.build_id,
    })
}

/// Validate the client identity before admitting an editor intent.
pub fn validate_ipc_hello(
    line: &str,
    listener_identity: &IpcPeerIdentity,
) -> Result<(), IpcHandshakeError> {
    validate_ipc_identity_message(line, "ipc_hello", listener_identity)
}

/// Validate the listener identity before sending an editor intent.
pub fn validate_ipc_hello_ack(
    line: &str,
    client_identity: &IpcPeerIdentity,
) -> Result<(), IpcHandshakeError> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(line)
        && value.get("type").and_then(serde_json::Value::as_str) == Some("receipt")
        && value.get("status").and_then(serde_json::Value::as_str) == Some("rejected")
    {
        match value.get("reason").and_then(serde_json::Value::as_str) {
            Some("ipc_protocol_mismatch") => {
                if let Some(listener_protocol) = value
                    .get("protocol_version")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|version| u32::try_from(version).ok())
                {
                    return Err(IpcHandshakeError::ProtocolMismatch {
                        expected: client_identity.protocol_version,
                        received: listener_protocol,
                    });
                }
            }
            Some("ipc_build_mismatch") => {
                if let Some(listener_build) =
                    value.get("build_id").and_then(serde_json::Value::as_str)
                {
                    return Err(IpcHandshakeError::BuildMismatch {
                        listener: listener_build.to_string(),
                        client: client_identity.build_id.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    validate_ipc_identity_message(line, "ipc_hello_ack", client_identity)
        .map_err(swap_build_mismatch_roles)
}

/// [`validate_ipc_identity_message`] reports a build mismatch from the
/// validator's point of view (own build as `listener`). On the client side the
/// validator IS the client, so the roles swap (`#ipcmismatchlabels`).
fn swap_build_mismatch_roles(error: IpcHandshakeError) -> IpcHandshakeError {
    match error {
        IpcHandshakeError::BuildMismatch { listener, client } => IpcHandshakeError::BuildMismatch {
            listener: client,
            client: listener,
        },
        other => other,
    }
}

fn validate_ipc_identity_message(
    line: &str,
    expected_type: &'static str,
    expected_identity: &IpcPeerIdentity,
) -> Result<(), IpcHandshakeError> {
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|_| IpcHandshakeError::Malformed { expected_type })?;
    let received_type = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if received_type.as_deref() != Some(expected_type) {
        return Err(IpcHandshakeError::UnexpectedType {
            expected_type,
            received_type,
        });
    }
    let protocol_version = value
        .get("protocol_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .ok_or(IpcHandshakeError::Malformed { expected_type })?;
    if protocol_version != expected_identity.protocol_version {
        return Err(IpcHandshakeError::ProtocolMismatch {
            expected: expected_identity.protocol_version,
            received: protocol_version,
        });
    }
    let build_id = value
        .get("build_id")
        .and_then(serde_json::Value::as_str)
        .filter(|build_id| !build_id.is_empty())
        .ok_or(IpcHandshakeError::Malformed { expected_type })?;
    if build_id != expected_identity.build_id {
        // Validator's own build in `listener`; the client path swaps the roles.
        return Err(IpcHandshakeError::BuildMismatch {
            listener: expected_identity.build_id.clone(),
            client: build_id.to_string(),
        });
    }
    Ok(())
}

/// Build a terminal rejection that old clients already understand while
/// preserving exact compatibility evidence for newer clients and diagnostics.
pub fn ipc_handshake_rejection(
    error: &IpcHandshakeError,
    listener_identity: &IpcPeerIdentity,
) -> String {
    serde_json::json!({
        "type": "receipt",
        "status": "rejected",
        "reason": error.reason(),
        "detail": error.to_string(),
        "protocol_version": listener_identity.protocol_version,
        "build_id": listener_identity.build_id,
    })
    .to_string()
}

/// Reload is the only pre-handshake control intent. It never mutates document
/// state and must remain available to replace an old native listener that
/// cannot negotiate the new protocol.
pub fn message_is_reload_library(message: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(message)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .as_deref()
        == Some(EditorIntent::ReloadLibrary.as_str())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallbackRequest {
    pub doc_path: String,
    pub doc_hash: String,
    pub operations: Vec<String>,
    pub context: Option<String>,
    pub created_at: u64,
    pub ttl_secs: u64,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallbackPatch {
    pub component: String,
    pub mode: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallbackResponse {
    pub request_id: String,
    pub status: String,
    pub summary: String,
    pub details: Option<String>,
    pub patches: Option<Vec<CallbackPatch>>,
    pub completed_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCallback {
    pub doc_path: String,
    pub operations: Vec<String>,
    pub urgency: String,
}

pub fn callback_request(
    doc_path: impl Into<String>,
    doc_hash: impl Into<String>,
    operations: impl IntoIterator<Item = impl Into<String>>,
    context: Option<impl Into<String>>,
    created_at: u64,
    ttl_secs: u64,
    request_id: impl Into<String>,
) -> CallbackRequest {
    CallbackRequest {
        doc_path: doc_path.into(),
        doc_hash: doc_hash.into(),
        operations: operations.into_iter().map(Into::into).collect(),
        context: context.map(Into::into),
        created_at,
        ttl_secs,
        request_id: request_id.into(),
    }
}

pub fn callback_response(
    request_id: impl Into<String>,
    status: impl Into<String>,
    summary: impl Into<String>,
    details: Option<impl Into<String>>,
    patches: Option<Vec<CallbackPatch>>,
    completed_at: u64,
) -> CallbackResponse {
    CallbackResponse {
        request_id: request_id.into(),
        status: status.into(),
        summary: summary.into(),
        details: details.map(Into::into),
        patches,
        completed_at,
    }
}

pub fn callback_request_is_expired(request: &CallbackRequest, now: u64) -> bool {
    now.saturating_sub(request.created_at) > request.ttl_secs
}

pub fn callback_urgency_for_elapsed(elapsed_secs: u64) -> &'static str {
    if elapsed_secs < 10 {
        "high"
    } else if elapsed_secs < 60 {
        "normal"
    } else {
        "low"
    }
}

pub fn pending_callback_from_request(request: CallbackRequest, now: u64) -> PendingCallback {
    PendingCallback {
        doc_path: request.doc_path,
        operations: request.operations,
        urgency: callback_urgency_for_elapsed(now.saturating_sub(request.created_at)).to_string(),
    }
}

pub fn callback_response_matches_request(
    response: &CallbackResponse,
    request: Option<&CallbackRequest>,
) -> bool {
    request
        .map(|request| response.request_id == request.request_id)
        .unwrap_or(true)
}

/// Classification of a plugin-sent IPC receipt line.
///
/// Maintained plugins return a JSON receipt after applying a patch. `Applied`
/// means the patch reached the editor buffer. `AlreadyApplied` means the plugin
/// detected the response body is already present and chose not to re-apply it.
/// `Deferred` means either that the endpoint's bounded wait elapsed while work
/// remains live, or that the request's projection precondition changed; both
/// outcomes are retryable from current authority rather than endpoint refusals.
/// `Rejected` covers explicit terminal apply rejection. `Unsupported` covers
/// legacy ACK lines and malformed/unknown responses so old plugins fail closed
/// with an update/reinstall error instead of seeding compatibility proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketReceiptClassification {
    Applied,
    AlreadyApplied,
    Rejected,
    /// Early `accepted`/`observed` receipt: the listener received the patch but has
    /// not applied it yet. Liveness only; the sender must keep waiting for a
    /// terminal receipt.
    Pending,
    /// `#netadv5` R2: terminal "slow, still trying" receipt. The endpoint
    /// answered, but its own bounded wait (replica attach, document lane)
    /// elapsed before the action finished. It is **not** a refusal: the
    /// submitted work may still land, so the sender retries later and must
    /// never count this toward a definitive-refusal verdict.
    Deferred,
    Unsupported,
}

/// The receipt line for [`SocketReceiptClassification::Deferred`].
pub const DEFERRED_RECEIPT_LINE: &str = r#"{"type":"receipt","status":"deferred"}"#;

/// A terminal retryable receipt for a conditional operation whose expected
/// editor projection is no longer current.
pub const PROJECTION_CHANGED_RECEIPT_LINE: &str =
    r#"{"type":"receipt","status":"deferred","reason":"projection_changed"}"#;

/// Classify a plugin-sent IPC receipt line.
pub fn classify_socket_receipt(receipt: &str) -> SocketReceiptClassification {
    let Some(value) = serde_json::from_str::<serde_json::Value>(receipt).ok() else {
        return SocketReceiptClassification::Unsupported;
    };
    let Some(receipt_type) = value.get("type").and_then(|t| t.as_str()) else {
        return SocketReceiptClassification::Unsupported;
    };
    if !receipt_type.eq_ignore_ascii_case("receipt") {
        return SocketReceiptClassification::Unsupported;
    }
    let status = value.get("status").and_then(|s| s.as_str());
    let reason = value
        .get("reason")
        .and_then(|r| r.as_str())
        .map(|r| r.to_ascii_lowercase());
    if reason.as_deref() == Some("already_applied") {
        return SocketReceiptClassification::AlreadyApplied;
    }
    if let Some(s) = status
        && (s.eq_ignore_ascii_case("pending")
            || s.eq_ignore_ascii_case("observed")
            || s.eq_ignore_ascii_case("accepted"))
    {
        return SocketReceiptClassification::Pending;
    }
    match status {
        Some(s) if s.eq_ignore_ascii_case("applied") => SocketReceiptClassification::Applied,
        Some(s) if s.eq_ignore_ascii_case("rejected") => SocketReceiptClassification::Rejected,
        Some(s) if s.eq_ignore_ascii_case("deferred") => SocketReceiptClassification::Deferred,
        _ => SocketReceiptClassification::Unsupported,
    }
}

/// True when a socket-send error message reports an `already_applied` receipt.
pub fn is_already_applied_receipt_error_message(message: &str) -> bool {
    message.starts_with("IPC receipt already_applied")
}

pub fn is_socket_receipt_timeout_error(message: impl AsRef<str>) -> bool {
    // Duration-agnostic: the sender's receipt timeout budget is configurable, so
    // match the stable prefix rather than a hard-coded "(2s)".
    message.as_ref().contains("IPC receipt timeout")
}

pub fn is_socket_status_error(message: impl AsRef<str>) -> bool {
    message.as_ref().contains("IPC receipt deferred")
        || message.as_ref().contains("IPC receipt rejected")
        || message.as_ref().contains("IPC receipt unsupported")
}

/// Why an editor delivery failed to prove itself (GH #131,
/// `#idlerevisionreactive`).
///
/// The outcomes are kept DISTINCT on purpose. "I looked and got no answer"
/// (`Timeout`) and "the endpoint answered NO" (`Rejected`) used to collapse into
/// the same "delivery projection has not converged yet" state downstream, so a
/// rejecting endpoint — strictly MORE informative than a silent one — produced
/// strictly LESS recovery: the write retained forever waiting for a convergence
/// the editor was refusing to grant.
///
/// `#gh131nonipc`: two of the failure shapes in GH #131 never reached the socket
/// send's error branch, so they recorded nothing against editor transport
/// health and could not drive degraded/recycle. They are typed here too, so
/// every site feeds the same recorder:
///
/// - [`Self::VisibleWriteDiverged`] — the endpoint acknowledged the socket
///   patch, but its visible-write receipt contradicted controller canonical and
///   the authority refused it (`socket_visible_write`).
/// - [`Self::ProjectionUnconverged`] — a write that never used the socket
///   (`serialized_atomic_write`) was retained because the editor never
///   projected the canonical target within its budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketDeliveryFailure {
    /// No terminal receipt arrived within the budget.
    Timeout,
    /// The endpoint returned an explicit `{"type":"receipt","status":"rejected"}`.
    /// A definitive negative answer: no convergence is coming from this endpoint.
    Rejected,
    /// The endpoint answered with a legacy/unknown receipt shape.
    Unsupported,
    /// The endpoint answered with a visible-write receipt that diverges from
    /// controller canonical, and the authority refused to adopt it. Like
    /// [`Self::Rejected`], the endpoint answered and the answer cannot converge.
    VisibleWriteDiverged,
    /// A non-socket write was retained because the editor never projected the
    /// canonical target. No answer either way: it accrues a failure but says
    /// nothing about whether the endpoint is refusing.
    ProjectionUnconverged,
}

/// How one delivery failure moves the trailing run of endpoint refusals
/// (`editor_transport_health.consecutive_rejections`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalRunEffect {
    /// The endpoint answered and refused: the run grows by one.
    Extend,
    /// No new evidence about refusal: the run is carried unchanged.
    Preserve,
    /// Evidence the endpoint is merely slow or speaks another shape: the run
    /// ends, because only an unbroken run proves the endpoint is refusing.
    Reset,
}

impl SocketDeliveryFailure {
    /// The `kind=` label recorded against editor transport health.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Rejected => "rejection",
            Self::Unsupported => "unsupported",
            Self::VisibleWriteDiverged => "visible_write_divergence",
            Self::ProjectionUnconverged => "projection_unconverged",
        }
    }

    /// The endpoint answered, and the answer was a refusal.
    pub const fn is_definitive_rejection(self) -> bool {
        matches!(self.refusal_run_effect(), RefusalRunEffect::Extend)
    }

    /// How this outcome moves the trailing refusal run.
    pub const fn refusal_run_effect(self) -> RefusalRunEffect {
        match self {
            Self::Rejected | Self::VisibleWriteDiverged => RefusalRunEffect::Extend,
            Self::ProjectionUnconverged => RefusalRunEffect::Preserve,
            Self::Timeout | Self::Unsupported => RefusalRunEffect::Reset,
        }
    }

    /// The refusal run after this outcome, given the run before it.
    pub const fn next_refusal_run(self, prior: u64) -> u64 {
        match self.refusal_run_effect() {
            RefusalRunEffect::Extend => prior.saturating_add(1),
            RefusalRunEffect::Preserve => prior,
            RefusalRunEffect::Reset => 0,
        }
    }
}

/// `#gh131nonipc` — how many CONSECUTIVE endpoint refusals (receipt rejections
/// and refused visible-write receipts, unbroken by a timeout and not cleared by
/// a proven delivery) make the editor endpoint count as unregistered for this
/// document's writes.
///
/// Bounded and above the degradation bar (two failures): degradation arms the
/// one-shot supervisor recycle, while unregistering stops sending to the
/// endpoint at all and routes writes through document authority, as if the
/// document were detached. Three unbroken refusals is the point at which
/// another send is a known waste rather than a retry.
pub const EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD: u64 = 3;

/// Number of consecutive unproven deliveries that marks a nominally-active
/// editor transport degraded and arms its one-shot recycle. Kept below the
/// unregister threshold so recovery is attempted before sends are skipped.
pub const EDITOR_TRANSPORT_DEGRADE_FAILURE_THRESHOLD: u64 = 2;

/// `#gh131nonipc` — how long an unregistered endpoint stays skipped after the
/// most recent failure recorded against it before one probe delivery is
/// attempted again.
///
/// The health record does not carry the endpoint's pid, so a restarted editor
/// (the observed recovery in GH #131) is indistinguishable from the refusing
/// one by identity. A bounded probe window keeps the skip from becoming
/// permanent: the probe either proves delivery (clearing the run) or refuses
/// once more (extending it and restarting the window).
pub const EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS: u64 = 60;

/// Maximum silence between failures that still belongs to one transport-health
/// episode. Once the endpoint is eligible for a probe again, an unrelated later
/// failure starts fresh instead of inheriting degradation, recycle and refusal
/// votes from an idle document's previous episode.
///
/// This deliberately shares the endpoint probe horizon: durable health is an
/// account of a current delivery episode, not a lifetime counter across editor
/// or controller upgrades (GH #284).
pub const EDITOR_TRANSPORT_HEALTH_EPISODE_MAX_GAP_SECS: u64 =
    EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS;

/// Pure verdict: is the editor endpoint unregistered for delivery, given its
/// trailing refusal run and the seconds since the most recent recorded failure?
pub const fn editor_endpoint_unregistered(
    consecutive_refusals: u64,
    secs_since_last_failure: u64,
) -> bool {
    consecutive_refusals >= EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD
        && secs_since_last_failure < EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS
}

/// The stable phrase the document authority uses when it refuses an editor
/// visible-write receipt that diverges from controller canonical. Owned here so
/// the refusing site and [`classify_socket_delivery_failure`] cannot drift.
pub const EDITOR_RECEIPT_DIVERGENCE_REFUSAL: &str =
    "refusing editor receipt that diverges from controller canonical";

/// Classify a rendered delivery error into a typed delivery failure.
///
/// `None` means the error is not a delivery outcome at all (connect failure,
/// handshake mismatch, ...), which is not evidence about the endpoint's answer.
pub fn classify_socket_delivery_failure(message: impl AsRef<str>) -> Option<SocketDeliveryFailure> {
    let message = message.as_ref();
    if message.contains("IPC receipt deferred")
        && message.contains(r#""reason":"projection_changed""#)
    {
        Some(SocketDeliveryFailure::ProjectionUnconverged)
    } else if message.contains("IPC receipt rejected") {
        Some(SocketDeliveryFailure::Rejected)
    } else if message.contains(EDITOR_RECEIPT_DIVERGENCE_REFUSAL) {
        Some(SocketDeliveryFailure::VisibleWriteDiverged)
    } else if is_socket_receipt_timeout_error(message) {
        Some(SocketDeliveryFailure::Timeout)
    } else if message.contains("IPC receipt unsupported") {
        Some(SocketDeliveryFailure::Unsupported)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Provenance of the candidate used for CP write reconciliation.
pub enum IpcSnapshotSource {
    LazilyVisibleWriteEvent,
    ContentOurs,
    FileRead,
}

impl IpcSnapshotSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::LazilyVisibleWriteEvent => "lazily_visible_write_event",
            Self::ContentOurs => "content_ours",
            Self::FileRead => "file_read",
        }
    }

    pub const fn is_visible_write_proven(self) -> bool {
        matches!(self, Self::LazilyVisibleWriteEvent)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpcDiskRepairReason {
    PrefixDivergence,
    IpcDedupe,
    PrefixDivergenceThenIpcDedupe,
    LivePromptDrift,
}

/// Typed state for the live-prompt drift guard. This replaces the ambiguous
/// boolean/free-text combination that could report "response present" and then
/// run missing-response materialization in the same decision.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IpcLivePromptDriftState {
    #[default]
    NotDetected,
    Detected,
    VisibleResponsePreserved,
    SnapshotReconciled,
}

impl IpcDiskRepairReason {
    pub const fn label(self) -> &'static str {
        match self {
            Self::PrefixDivergence => "prefix_divergence",
            Self::IpcDedupe => "ipc_dedupe",
            Self::PrefixDivergenceThenIpcDedupe => "prefix_divergence_then_ipc_dedupe",
            Self::LivePromptDrift => "live_prompt_drift",
        }
    }

    pub const fn redelivery_kind(self) -> FullContentRepairRedelivery {
        match self {
            Self::PrefixDivergence => FullContentRepairRedelivery::NormalizationFallback,
            Self::IpcDedupe | Self::PrefixDivergenceThenIpcDedupe => {
                FullContentRepairRedelivery::IpcDedupe
            }
            Self::LivePromptDrift => FullContentRepairRedelivery::LivePromptDrift,
        }
    }

    pub const fn merge_with_ipc_dedupe(self) -> Self {
        match self {
            Self::PrefixDivergence => Self::PrefixDivergenceThenIpcDedupe,
            Self::IpcDedupe | Self::PrefixDivergenceThenIpcDedupe | Self::LivePromptDrift => self,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorBadStateFingerprint {
    pub content: String,
    pub len: usize,
    pub hash: String,
}

impl EditorBadStateFingerprint {
    pub fn new(content: String) -> Self {
        let len = content.len();
        let hash = agent_doc_hash::content_hash(&content);
        Self { content, len, hash }
    }

    pub fn content(&self) -> &str {
        &self.content
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IpcRepairDecision {
    pub snapshot_content: String,
    pub snap_source: IpcSnapshotSource,
    pub disk_repair_reason: Option<IpcDiskRepairReason>,
    pub editor_bad_state: Option<EditorBadStateFingerprint>,
    pub normalize_prefix_lines: Vec<String>,
    pub redeliver_editor: bool,
    pub live_prompt_drift_state: IpcLivePromptDriftState,
}

impl IpcRepairDecision {
    pub fn lazily_visible_write(snapshot_content: String) -> Self {
        Self {
            snapshot_content,
            snap_source: IpcSnapshotSource::LazilyVisibleWriteEvent,
            disk_repair_reason: None,
            editor_bad_state: None,
            normalize_prefix_lines: Vec::new(),
            redeliver_editor: false,
            live_prompt_drift_state: IpcLivePromptDriftState::NotDetected,
        }
    }

    pub fn content_ours(snapshot_content: String) -> Self {
        Self {
            snapshot_content,
            snap_source: IpcSnapshotSource::ContentOurs,
            disk_repair_reason: None,
            editor_bad_state: None,
            normalize_prefix_lines: Vec::new(),
            redeliver_editor: false,
            live_prompt_drift_state: IpcLivePromptDriftState::NotDetected,
        }
    }

    fn prefix_repair(
        snapshot_content: String,
        bad_state: String,
        normalize_prefix_lines: &[String],
        snap_source: IpcSnapshotSource,
    ) -> Self {
        Self {
            snapshot_content,
            snap_source,
            disk_repair_reason: Some(IpcDiskRepairReason::PrefixDivergence),
            editor_bad_state: Some(EditorBadStateFingerprint::new(bad_state)),
            normalize_prefix_lines: normalize_prefix_lines.to_vec(),
            redeliver_editor: true,
            live_prompt_drift_state: IpcLivePromptDriftState::NotDetected,
        }
    }

    pub fn lazily_visible_write_prefix_repair(
        snapshot_content: String,
        bad_state: String,
        normalize_prefix_lines: &[String],
    ) -> Self {
        Self::prefix_repair(
            snapshot_content,
            bad_state,
            normalize_prefix_lines,
            IpcSnapshotSource::LazilyVisibleWriteEvent,
        )
    }

    pub fn file_read_prefix_repair(
        snapshot_content: String,
        bad_state: String,
        normalize_prefix_lines: &[String],
    ) -> Self {
        Self::prefix_repair(
            snapshot_content,
            bad_state,
            normalize_prefix_lines,
            IpcSnapshotSource::FileRead,
        )
    }

    pub fn file_read(snapshot_content: String) -> Self {
        Self {
            snapshot_content,
            snap_source: IpcSnapshotSource::FileRead,
            disk_repair_reason: None,
            editor_bad_state: None,
            normalize_prefix_lines: Vec::new(),
            redeliver_editor: false,
            live_prompt_drift_state: IpcLivePromptDriftState::NotDetected,
        }
    }

    pub fn apply_ipc_dedupe(
        mut self,
        snapshot_content: String,
        bad_state_before_dedupe: String,
    ) -> Self {
        self.snapshot_content = snapshot_content;
        self.disk_repair_reason = Some(match self.disk_repair_reason {
            Some(reason) => reason.merge_with_ipc_dedupe(),
            None => IpcDiskRepairReason::IpcDedupe,
        });
        if self.editor_bad_state.is_none() {
            self.editor_bad_state = Some(EditorBadStateFingerprint::new(bad_state_before_dedupe));
        }
        self.redeliver_editor = self.editor_bad_state.is_some();
        self
    }

    pub fn visible_write_proven(&self) -> bool {
        self.snap_source.is_visible_write_proven()
    }

    pub fn replace_snapshot_with_content_ours_for_live_prompt_drift(
        &mut self,
        content_ours: &str,
        visible_repair_required: bool,
    ) {
        let bad_state = self.snapshot_content.clone();
        self.snapshot_content = content_ours.to_string();
        self.snap_source = IpcSnapshotSource::ContentOurs;
        self.live_prompt_drift_state = IpcLivePromptDriftState::SnapshotReconciled;
        self.normalize_prefix_lines.clear();
        if visible_repair_required {
            self.disk_repair_reason = Some(IpcDiskRepairReason::LivePromptDrift);
            self.editor_bad_state = Some(EditorBadStateFingerprint::new(bad_state));
            self.redeliver_editor = true;
        } else {
            self.disk_repair_reason = None;
            self.editor_bad_state = None;
            self.redeliver_editor = false;
        }
    }

    pub fn replace_snapshot_with_content_ours_for_ipc_contamination(
        &mut self,
        content_ours: &str,
        bad_state: String,
    ) {
        self.snapshot_content = content_ours.to_string();
        self.snap_source = IpcSnapshotSource::ContentOurs;
        self.disk_repair_reason = Some(IpcDiskRepairReason::IpcDedupe);
        self.editor_bad_state = Some(EditorBadStateFingerprint::new(bad_state));
        self.normalize_prefix_lines.clear();
        self.redeliver_editor = true;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlreadyAppliedSnapshotOutcome {
    Persisted,
    NeedsAuthoritativeRetry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FullContentRepairRedelivery {
    NormalizationFallback,
    IpcDedupe,
    LivePromptDrift,
}

impl FullContentRepairRedelivery {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NormalizationFallback => "canonical_normalization_recovery",
            Self::IpcDedupe => "ipc_dedupe",
            Self::LivePromptDrift => "live_prompt_drift",
        }
    }

    pub const fn success_message(self) -> &'static str {
        match self {
            Self::NormalizationFallback => {
                "[write] canonical normalization recovery delivered to the editor endpoint"
            }
            Self::IpcDedupe => "[write] IPC duplicate-response repair re-delivered to editor",
            Self::LivePromptDrift => "[write] live prompt drift repair re-delivered to editor",
        }
    }

    pub const fn not_consumed_message(self) -> &'static str {
        match self {
            Self::NormalizationFallback => {
                "[write] recovery-projection normalization editor repair was not consumed; refusing direct document write"
            }
            Self::IpcDedupe => {
                "[write] IPC duplicate-response repair was not consumed; refusing direct document write"
            }
            Self::LivePromptDrift => {
                "[write] live prompt drift visible repair was not consumed; refusing direct document write"
            }
        }
    }

    pub fn failed_message(self, error: impl fmt::Display) -> String {
        match self {
            Self::NormalizationFallback => format!(
                "[write] recovery-projection normalization editor repair failed: {}; refusing direct document write",
                error
            ),
            Self::IpcDedupe => format!(
                "[write] IPC duplicate-response repair failed: {}; refusing direct document write",
                error
            ),
            Self::LivePromptDrift => format!(
                "[write] live prompt drift visible repair failed: {}; refusing direct document write",
                error
            ),
        }
    }
}

/// Return the `unmatched` field that should be carried in a patch payload.
///
/// When unmatched content was synthesized into one or more IPC patches, the
/// payload must not also carry the original unmatched body or the plugin will
/// apply the same text twice.
pub fn effective_unmatched_for_patch_payload(
    unmatched: &str,
    explicit_patch_count: usize,
    ipc_patch_count: usize,
) -> &str {
    if explicit_patch_count == 0 && ipc_patch_count > 0 {
        ""
    } else {
        unmatched.trim()
    }
}

/// Tag an `apply_canonical` message with the `early_receipt` opt-in when enabled.
///
/// Non-patch traffic is returned unchanged; non-mutating operations that can
/// tolerate accepted-before-terminal semantics should opt in through their own
/// message builder.
pub fn early_receipt_tagged_message(
    message: &serde_json::Value,
    enabled: bool,
) -> serde_json::Value {
    if !enabled {
        return message.clone();
    }
    let is_apply = message
        .get("type")
        .and_then(|t| t.as_str())
        .map(|t| t == EditorIntent::ApplyCanonical.as_str())
        .unwrap_or(false);
    if !is_apply {
        return message.clone();
    }
    let mut tagged = message.clone();
    if let Some(obj) = tagged.as_object_mut() {
        obj.insert("early_receipt".to_string(), serde_json::Value::Bool(true));
    }
    tagged
}

/// True when an incoming listener message opts into early receipt.
pub fn message_requests_early_receipt(message: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(message)
        .ok()
        .and_then(|v| v.get("early_receipt").and_then(|e| e.as_bool()))
        .unwrap_or(false)
}

/// The early `accepted` receipt line emitted by an early-receipt-aware listener on patch
/// receipt before the patch is applied.
pub fn early_receipt_line() -> &'static str {
    r#"{"type":"receipt","status":"accepted"}"#
}

/// Ops-log marker recorded when an early `accepted` receipt is emitted before the
/// blocking apply handler runs.
pub fn early_receipt_ops_marker() -> &'static str {
    "[ipc-socket] early_receipt_accepted emitted before apply"
}

/// Ops-log marker emitted when a listener connection is accepted and handed to
/// a fresh handler thread.
pub fn ipc_accept_thread_ops_marker(inflight: u64) -> String {
    format!("[ipc-socket] ipc_accept_thread_spawned inflight={inflight}")
}

/// Build a patch IPC payload for editor-owned document mutation.
pub fn patch_message(
    file: &str,
    patches: serde_json::Value,
    frontmatter_yaml: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::ApplyCanonical.as_str(),
        "file": file,
        "patches": patches,
        "frontmatter": frontmatter_yaml,
    })
}

/// Build a queue convergence patch payload.
pub fn queue_convergence_message(
    file: &str,
    queue_auto: bool,
    frontmatter_yaml: Option<&str>,
    queue_body: Option<&str>,
) -> serde_json::Value {
    let patches = queue_body
        .map(|content| {
            serde_json::json!([{
                "component": "queue",
                "content": content,
            }])
        })
        .unwrap_or_else(|| serde_json::json!([]));
    serde_json::json!({
        "type": EditorIntent::ApplyCanonical.as_str(),
        "file": file,
        "patches": patches,
        "unmatched": "",
        "frontmatter": frontmatter_yaml,
        "queue_auto": queue_auto,
    })
}

/// Build a boundary reposition IPC payload.
pub fn reposition_message(
    file: &str,
    boundary_id: Option<&str>,
    preserve_head: bool,
) -> serde_json::Value {
    let mut message = serde_json::json!({
        "type": EditorIntent::Reposition.as_str(),
        "file": file,
    });
    if let Some(boundary_id) = boundary_id {
        message["boundary_id"] = serde_json::Value::String(boundary_id.to_string());
    }
    if preserve_head {
        message["preserve_head"] = serde_json::Value::Bool(true);
    }
    message
}

/// Build a full content refresh payload.
pub fn refresh_content_message(
    file: &str,
    content: &str,
    expected_content_hash: &str,
    expected_content_len: usize,
) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::RefreshContent.as_str(),
        "file": file,
        "content": content,
        "expected_content_hash": expected_content_hash,
        "expected_content_len": expected_content_len,
    })
}

/// Build a narrow patch payload that asks the editor to repair only exchange
/// prompt-prefix normalization against an expected source buffer.
pub fn normalization_repair_patch_message(
    file: &str,
    patch_id: &str,
    normalize_prefix_lines: &[String],
    expected_content_hash: &str,
    expected_content_len: usize,
    include_type: bool,
) -> serde_json::Value {
    let mut message = serde_json::json!({
        "file": file,
        "patches": [],
        "unmatched": "",
        "baseline": "",
        "patch_id": patch_id,
        "reposition_boundary": true,
        "preserve_head": true,
        "normalize_prefix_lines": normalize_prefix_lines,
        "expected_content_hash": expected_content_hash,
        "expected_content_len": expected_content_len,
    });
    if include_type {
        message["type"] =
            serde_json::Value::String(EditorIntent::ApplyCanonical.as_str().to_string());
    }
    message
}

/// Build a read-only request for the editor to observe Lazily's current value.
pub fn observe_lazily_current_message(file: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::ObserveLazilyCurrent.as_str(),
        "file": file,
        "early_receipt": true,
        "issued_at_ms": now_millis(),
    })
}

/// Build a generation-fenced request for the editor to save its current
/// authoritative buffer without changing it.
pub fn persist_current_message(
    file: &str,
    expected_content_hash: &str,
    expected_content_len: usize,
) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::PersistCurrent.as_str(),
        "file": file,
        "expected_content_hash": expected_content_hash,
        "expected_content_len": expected_content_len,
        "issued_at_ms": now_millis(),
    })
}

/// Ask one editor to hold a document read-only and relinquish its CRDT
/// registration for the named coordinated extraction operation.
pub fn freeze_for_extract_message(file: &str, operation_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::FreezeForExtract.as_str(),
        "file": file,
        "operation_id": operation_id,
        "issued_at_ms": now_millis(),
    })
}

/// Ask the editor frozen by [`freeze_for_extract_message`] to reload the
/// authoritative disk result, restore editability, and re-register its replica.
pub fn resume_after_extract_message(file: &str, operation_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::ResumeAfterExtract.as_str(),
        "file": file,
        "operation_id": operation_id,
        "issued_at_ms": now_millis(),
    })
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Build a path-scoped VCS refresh payload.
pub fn vcs_refresh_message(file: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::RefreshVcs.as_str(),
        "file": file,
    })
}

/// Build a read-only cdylib reload announcement payload.
///
/// Sent to editor plugins to tell them a freshly-installed `libagent_doc` cdylib
/// is available so they force the existing native-reload path immediately instead
/// of lazily reloading on the next FFI call. Read-only: carries no `patch_id`,
/// `patches`, or `content` — the plugin reacts by reloading the shared library it
/// already resolves, never by mutating a document.
pub fn reload_lib_message(lib_version: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::ReloadLibrary.as_str(),
        "lib_version": lib_version,
    })
}

/// Build a process-scoped request for an editor-owned restart dialog.
pub fn prompt_restart_message(pending_version: &str, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::PromptRestart.as_str(),
        "pending_version": pending_version,
        "reason": reason,
    })
}

/// Build a VCS refresh probe payload.
pub fn vcs_refresh_probe_message(file: &str, probe: &str) -> serde_json::Value {
    serde_json::json!({
        "type": EditorIntent::RefreshVcs.as_str(),
        "file": file,
        "probe": probe,
    })
}

/// Build node-keyed IPC patches that transform tracked markdown items from
/// `before` to `after`.
pub fn build_ipc_node_patches_json(
    before: Option<&str>,
    after: Option<&str>,
) -> Vec<serde_json::Value> {
    let (Some(before), Some(after)) = (before, after) else {
        return Vec::new();
    };
    if before == after {
        return Vec::new();
    }

    let mut component_names = BTreeSet::new();
    for component in agent_doc_markdown_ast::overlay::components(before)
        .into_iter()
        .chain(agent_doc_markdown_ast::overlay::components(after))
    {
        if !component.items.is_empty() {
            component_names.insert(component.name);
        }
    }

    let mut node_patches = Vec::new();
    for component in component_names {
        if !item_nodes_express_component_change(before, after, &component) {
            continue;
        }
        let before_nodes =
            agent_doc_markdown_ast::mutations::item_nodes(before, &component).unwrap_or_default();
        let after_nodes =
            agent_doc_markdown_ast::mutations::item_nodes(after, &component).unwrap_or_default();
        if before_nodes.is_empty() && after_nodes.is_empty() {
            continue;
        }

        let before_by_key: HashMap<&str, _> = before_nodes
            .iter()
            .map(|node| (node.node_key.as_str(), node))
            .collect();
        let after_by_key: HashMap<&str, _> = after_nodes
            .iter()
            .map(|node| (node.node_key.as_str(), node))
            .collect();

        for node in &before_nodes {
            if !after_by_key.contains_key(node.node_key.as_str()) {
                let before_source = ipc_node_source(before, node);
                node_patches.push(serde_json::json!({
                    "component": component.as_str(),
                    "node_key": node.node_key.as_str(),
                    "op": "remove",
                    "content": before_source,
                    "expected_content": before_source,
                    "expected_content_hash": agent_doc_hash::content_hash(&before_source),
                }));
            }
        }

        for (index, node) in after_nodes.iter().enumerate() {
            if before_by_key.contains_key(node.node_key.as_str()) {
                continue;
            }
            let mut patch = serde_json::json!({
                "component": component.as_str(),
                "node_key": node.node_key.as_str(),
                "op": "insert",
                "content": ipc_node_source(after, node),
            });
            // Inserts are applied in payload order. Anchor each new node to its
            // immediate predecessor in the target, including a predecessor
            // introduced by an earlier patch in this batch. Reusing only the
            // last baseline node here makes every insert target one fixed byte
            // offset, which reverses consecutive inserted runs.
            if let Some(anchor) = after_nodes[..index].last() {
                patch["after"] = serde_json::Value::String(anchor.node_key.clone());
            } else if let Some(anchor) =
                next_existing_node_key(&after_nodes[index + 1..], &before_by_key)
            {
                patch["before"] = serde_json::Value::String(anchor);
            }
            node_patches.push(patch);
        }

        for node in &before_nodes {
            let Some(after_node) = after_by_key.get(node.node_key.as_str()) else {
                continue;
            };
            let before_source = ipc_node_source(before, node);
            let after_source = ipc_node_source(after, after_node);
            if before_source == after_source {
                continue;
            }
            let op = if !node.item.struck && after_node.item.struck {
                "strike"
            } else if node.item.struck && !after_node.item.struck {
                "unstrike"
            } else {
                "replace"
            };
            node_patches.push(serde_json::json!({
                "component": component.as_str(),
                "node_key": node.node_key.as_str(),
                "op": op,
                "content": after_source,
                "expected_content": before_source,
                "expected_content_hash": agent_doc_hash::content_hash(&before_source),
            }));
        }

        let before_shared = before_nodes
            .iter()
            .filter(|node| after_by_key.contains_key(node.node_key.as_str()))
            .map(|node| node.node_key.as_str())
            .collect::<Vec<_>>();
        let after_shared = after_nodes
            .iter()
            .filter(|node| before_by_key.contains_key(node.node_key.as_str()))
            .map(|node| node.node_key.as_str())
            .collect::<Vec<_>>();
        if before_shared != after_shared {
            for (index, node_key) in after_shared.iter().enumerate() {
                if before_shared.get(index).copied() == Some(*node_key) {
                    continue;
                }
                let mut patch = serde_json::json!({
                    "component": component.as_str(),
                    "node_key": *node_key,
                    "op": "move",
                });
                if let Some(node) = before_by_key.get(*node_key) {
                    let before_source = ipc_node_source(before, node);
                    patch["expected_content"] = serde_json::Value::String(before_source.clone());
                    patch["expected_content_hash"] =
                        serde_json::Value::String(agent_doc_hash::content_hash(&before_source));
                }
                if let Some(anchor) = after_shared[..index].last() {
                    patch["after"] = serde_json::Value::String((*anchor).to_string());
                } else if let Some(anchor) = after_shared.get(index + 1) {
                    patch["before"] = serde_json::Value::String((*anchor).to_string());
                }
                node_patches.push(patch);
            }
        }
    }

    node_patches
}

/// Whether item-node patches alone can carry `component`'s change from `before`
/// to `after` (`#editorlistonlyproj`).
///
/// The editor skips a component's legacy patch once it carries node patches, so
/// a node-patched component must lose nothing that lives outside its list items.
/// `exchange` never qualifies: a response is headings and prose appended at the
/// boundary, and a node insert would only carry its bullets, anchored after the
/// previous response's last bullet. Any other component qualifies only when its
/// text outside the item nodes is unchanged; the component markers themselves are
/// excluded so an opening-tag attribute flip (queue `go`) stays node-patchable.
fn item_nodes_express_component_change(before: &str, after: &str, component: &str) -> bool {
    if component == "exchange" {
        return false;
    }
    match (
        component_non_item_text(before, component),
        component_non_item_text(after, component),
    ) {
        (Some(before_rest), Some(after_rest)) => before_rest == after_rest,
        _ => false,
    }
}

/// The inner text of the first `component` occurrence with its item nodes cut out.
fn component_non_item_text(source: &str, component: &str) -> Option<String> {
    let comp = agent_doc_markdown_ast::overlay::components(source)
        .into_iter()
        .find(|comp| comp.name == component)?;
    let inner_start = source
        .get(comp.start_byte..comp.end_byte)?
        .find('\n')
        .map(|newline| comp.start_byte + newline + 1)
        .unwrap_or(comp.end_byte);
    let mut rest = String::new();
    let mut cursor = inner_start;
    for item in &comp.items {
        if item.start_byte < cursor || item.end_byte > comp.end_byte {
            return None;
        }
        rest.push_str(source.get(cursor..item.start_byte)?);
        cursor = item.end_byte;
    }
    rest.push_str(source.get(cursor..comp.end_byte)?);
    Some(rest)
}

fn ipc_node_source(
    source: &str,
    node: &agent_doc_markdown_ast::mutations::MutationItemNode,
) -> String {
    source
        .get(node.item.start_byte..node.item.end_byte)
        .unwrap_or(&node.item.raw)
        .to_string()
}

fn next_existing_node_key(
    nodes: &[agent_doc_markdown_ast::mutations::MutationItemNode],
    existing: &HashMap<&str, &agent_doc_markdown_ast::mutations::MutationItemNode>,
) -> Option<String> {
    nodes
        .iter()
        .find(|node| existing.contains_key(node.node_key.as_str()))
        .map(|node| node.node_key.clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FullContentIpcMode {
    /// Late fallback repair for an agent response. Must not dirty an already
    /// committed cycle.
    ResponseFallback,
    /// Operator-owned replacement such as Compact Exchange. This is a new
    /// document mutation even when the previous response cycle is committed.
    OperatorMutation,
}

impl FullContentIpcMode {
    pub const fn source_label(self) -> &'static str {
        match self {
            Self::ResponseFallback => "response_fallback",
            Self::OperatorMutation => "compact_exchange",
        }
    }
}

#[cfg(test)]
mod tests {
    /// `editors/PLUGIN-SPEC.md` § 3 is the documented intent vocabulary for
    /// editor adapters (`editors/EDITOR-API.md` § 1, gap 3). It once listed 8 of
    /// the 12 intents; this keeps the table equal to the wire tokens.
    #[test]
    fn plugin_spec_intent_table_lists_every_editor_intent() {
        use super::EditorIntent;
        // Exhaustive: a new variant fails to compile here until it is listed.
        fn listed(intent: EditorIntent) -> bool {
            match intent {
                EditorIntent::ApplyCanonical
                | EditorIntent::ApplyStructuralOp
                | EditorIntent::Reposition
                | EditorIntent::RefreshContent
                | EditorIntent::ObserveLazilyCurrent
                | EditorIntent::PersistCurrent
                | EditorIntent::DeliverCrdtRemote
                | EditorIntent::FreezeForExtract
                | EditorIntent::ResumeAfterExtract
                | EditorIntent::RefreshVcs
                | EditorIntent::PromptRestart
                | EditorIntent::ReloadLibrary => true,
            }
        }
        const ALL: [EditorIntent; 12] = [
            EditorIntent::ApplyCanonical,
            EditorIntent::ApplyStructuralOp,
            EditorIntent::Reposition,
            EditorIntent::RefreshContent,
            EditorIntent::ObserveLazilyCurrent,
            EditorIntent::PersistCurrent,
            EditorIntent::DeliverCrdtRemote,
            EditorIntent::FreezeForExtract,
            EditorIntent::ResumeAfterExtract,
            EditorIntent::RefreshVcs,
            EditorIntent::PromptRestart,
            EditorIntent::ReloadLibrary,
        ];
        const PLUGIN_SPEC: &str = include_str!("../../editors/PLUGIN-SPEC.md");
        let table: Vec<&str> = PLUGIN_SPEC
            .lines()
            .skip_while(|line| !line.starts_with("## 3. Shared intent vocabulary"))
            .skip(1)
            .take_while(|line| !line.starts_with("## "))
            .filter_map(|line| line.strip_prefix("| `"))
            .filter_map(|line| line.split_once('`').map(|(token, _)| token))
            .collect();
        let tokens: Vec<&str> = ALL
            .iter()
            .copied()
            .filter(|intent| listed(*intent))
            .map(EditorIntent::as_str)
            .collect();
        let mut sorted_table = table.clone();
        sorted_table.sort_unstable();
        sorted_table.dedup();
        assert_eq!(
            sorted_table.len(),
            table.len(),
            "PLUGIN-SPEC.md § 3 lists an intent twice: {table:?}",
        );
        let mut sorted_tokens = tokens.clone();
        sorted_tokens.sort_unstable();
        assert_eq!(
            sorted_table, sorted_tokens,
            "PLUGIN-SPEC.md § 3 must list exactly the EditorIntent wire tokens",
        );
    }

    /// GH #131: a rejection is a DISTINCT typed outcome, never folded into a
    /// timeout or into "not yet converged".
    #[test]
    fn a_rejected_receipt_is_its_own_typed_delivery_failure() {
        use super::{SocketDeliveryFailure, classify_socket_delivery_failure};
        let rejected = r#"IPC receipt rejected: {"type":"receipt","status":"rejected"}"#;
        assert_eq!(
            classify_socket_delivery_failure(rejected),
            Some(SocketDeliveryFailure::Rejected)
        );
        assert!(SocketDeliveryFailure::Rejected.is_definitive_rejection());
        assert_eq!(
            classify_socket_delivery_failure("IPC receipt timeout (2000ms)"),
            Some(SocketDeliveryFailure::Timeout)
        );
        assert!(!SocketDeliveryFailure::Timeout.is_definitive_rejection());
        assert_eq!(
            classify_socket_delivery_failure("IPC receipt unsupported legacy response: ACK"),
            Some(SocketDeliveryFailure::Unsupported)
        );
        assert_eq!(classify_socket_delivery_failure("connection refused"), None);
        assert_eq!(SocketDeliveryFailure::Rejected.as_str(), "rejection");
    }

    #[test]
    fn a_projection_changed_receipt_preserves_endpoint_ownership() {
        use super::{
            PROJECTION_CHANGED_RECEIPT_LINE, RefusalRunEffect, SocketDeliveryFailure,
            SocketReceiptClassification, classify_socket_delivery_failure, classify_socket_receipt,
        };
        assert_eq!(
            classify_socket_receipt(PROJECTION_CHANGED_RECEIPT_LINE),
            SocketReceiptClassification::Deferred
        );
        assert_eq!(
            classify_socket_delivery_failure(format!(
                "IPC receipt deferred: {PROJECTION_CHANGED_RECEIPT_LINE}"
            )),
            Some(SocketDeliveryFailure::ProjectionUnconverged)
        );
        assert_eq!(
            classify_socket_delivery_failure(format!(
                "IPC receipt deferred: {}",
                super::DEFERRED_RECEIPT_LINE
            )),
            None,
            "bounded work still running is not projection failure evidence"
        );
        assert_eq!(
            SocketDeliveryFailure::ProjectionUnconverged.refusal_run_effect(),
            RefusalRunEffect::Preserve
        );
    }

    /// `#gh131nonipc`: the two non-socket shapes from GH #131 are typed
    /// outcomes with a defined effect on the refusal run — a refused
    /// visible-write receipt extends it, a non-socket retention carries it.
    #[test]
    fn non_socket_retention_outcomes_are_typed_and_move_the_refusal_run() {
        use super::{
            EDITOR_RECEIPT_DIVERGENCE_REFUSAL, RefusalRunEffect, SocketDeliveryFailure,
            classify_socket_delivery_failure,
        };
        let refused = format!(
            "socket_visible_write: {EDITOR_RECEIPT_DIVERGENCE_REFUSAL} for /p/doc.md (canonical_hash=a, editor_hash=b)"
        );
        assert_eq!(
            classify_socket_delivery_failure(&refused),
            Some(SocketDeliveryFailure::VisibleWriteDiverged)
        );
        assert!(SocketDeliveryFailure::VisibleWriteDiverged.is_definitive_rejection());
        assert!(!SocketDeliveryFailure::ProjectionUnconverged.is_definitive_rejection());
        assert_eq!(
            SocketDeliveryFailure::ProjectionUnconverged.refusal_run_effect(),
            RefusalRunEffect::Preserve
        );
        assert_eq!(SocketDeliveryFailure::Rejected.next_refusal_run(2), 3);
        assert_eq!(
            SocketDeliveryFailure::VisibleWriteDiverged.next_refusal_run(1),
            2
        );
        assert_eq!(
            SocketDeliveryFailure::ProjectionUnconverged.next_refusal_run(2),
            2
        );
        assert_eq!(SocketDeliveryFailure::Timeout.next_refusal_run(2), 0);
        assert_eq!(SocketDeliveryFailure::Unsupported.next_refusal_run(2), 0);
    }

    /// `#gh131nonipc`: the unregister verdict needs N unbroken refusals and
    /// expires into a probe after a bounded window.
    #[test]
    fn an_endpoint_is_unregistered_only_after_n_consecutive_refusals() {
        use super::{
            EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS,
            EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD, editor_endpoint_unregistered,
        };
        const _: () = assert!(EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD >= 2);
        let n = EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD;
        assert!(!editor_endpoint_unregistered(0, 0));
        assert!(!editor_endpoint_unregistered(n - 1, 0));
        assert!(editor_endpoint_unregistered(n, 0));
        assert!(editor_endpoint_unregistered(n + 5, 0));
        assert!(editor_endpoint_unregistered(
            n,
            EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS - 1
        ));
        assert!(
            !editor_endpoint_unregistered(n, EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS),
            "the skip must expire into a probe, never become permanent"
        );
    }

    use super::{
        AlreadyAppliedSnapshotOutcome, EditorBadStateFingerprint, FullContentIpcMode,
        FullContentRepairRedelivery, IPC_PROTOCOL_VERSION, IpcDiskRepairReason, IpcHandshakeError,
        IpcPeerIdentity, IpcRepairDecision, IpcSnapshotSource, SocketReceiptClassification,
        build_ipc_node_patches_json, callback_request, callback_request_is_expired,
        callback_response, callback_response_matches_request, callback_urgency_for_elapsed,
        classify_socket_receipt, early_receipt_line, early_receipt_ops_marker,
        early_receipt_tagged_message, effective_unmatched_for_patch_payload,
        freeze_for_extract_message, ipc_accept_thread_ops_marker, ipc_handshake_rejection,
        ipc_hello_ack_message, ipc_hello_message, is_already_applied_receipt_error_message,
        is_socket_receipt_timeout_error, is_socket_status_error, message_is_reload_library,
        message_requests_early_receipt, normalization_repair_patch_message,
        observe_lazily_current_message, patch_message, pending_callback_from_request,
        persist_current_message, prompt_restart_message, queue_convergence_message,
        refresh_content_message, reload_lib_message, reposition_message,
        resume_after_extract_message, validate_ipc_hello, validate_ipc_hello_ack,
        vcs_refresh_message, vcs_refresh_probe_message,
    };

    #[test]
    fn ipc_handshake_accepts_exact_protocol_and_build_identity() {
        let identity = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION, "0.35.58+build-a");
        let hello = ipc_hello_message(&identity).to_string();
        let ack = ipc_hello_ack_message(&identity).to_string();

        assert_eq!(validate_ipc_hello(&hello, &identity), Ok(()));
        assert_eq!(validate_ipc_hello_ack(&ack, &identity), Ok(()));
    }

    #[test]
    fn ipc_handshake_rejects_protocol_and_build_skew() {
        let listener = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION, "0.35.58+build-b");
        let old_protocol = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION - 1, "0.35.58+build-b");
        let old_build = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION, "0.35.57+build-a");

        assert_eq!(
            validate_ipc_hello(&ipc_hello_message(&old_protocol).to_string(), &listener),
            Err(IpcHandshakeError::ProtocolMismatch {
                expected: IPC_PROTOCOL_VERSION,
                received: IPC_PROTOCOL_VERSION - 1,
            })
        );
        assert_eq!(
            validate_ipc_hello(&ipc_hello_message(&old_build).to_string(), &listener),
            Err(IpcHandshakeError::BuildMismatch {
                listener: "0.35.58+build-b".to_string(),
                client: "0.35.57+build-a".to_string(),
            })
        );
    }

    /// `#ipcmismatchlabels`: the client side must name the LISTENER's build as
    /// `listener`. It used to print its own build there, which on 2026-10-01 made
    /// a stale editor listener read as a stale controller for 50 minutes.
    #[test]
    fn client_side_build_mismatch_names_the_listener_build_as_listener() {
        let client = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION, "0.35.429+new-client");
        let listener = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION, "0.35.429+old-listener");
        let expected_error = IpcHandshakeError::BuildMismatch {
            listener: "0.35.429+old-listener".to_string(),
            client: "0.35.429+new-client".to_string(),
        };
        let ack = ipc_hello_ack_message(&listener).to_string();
        assert_eq!(
            validate_ipc_hello_ack(&ack, &client),
            Err(expected_error.clone())
        );
        let rejection = serde_json::json!({
            "type": "receipt",
            "status": "rejected",
            "reason": "ipc_build_mismatch",
            "build_id": "0.35.429+old-listener",
        })
        .to_string();
        assert_eq!(
            validate_ipc_hello_ack(&rejection, &client),
            Err(expected_error.clone())
        );
        assert_eq!(
            expected_error.to_string(),
            "IPC build mismatch: listener=0.35.429+old-listener, client=0.35.429+new-client"
        );
    }

    #[test]
    fn ipc_handshake_rejects_legacy_mutation_before_admission() {
        let identity = IpcPeerIdentity::new(IPC_PROTOCOL_VERSION, "0.35.58+build-b");
        let legacy_mutation = r#"{"type":"apply_canonical","file":"/tmp/plan.md","patches":[]}"#;
        let error = validate_ipc_hello(legacy_mutation, &identity)
            .expect_err("a mutation cannot substitute for the connection handshake");

        assert_eq!(error.reason(), "ipc_handshake_required");
        let rejection: serde_json::Value =
            serde_json::from_str(&ipc_handshake_rejection(&error, &identity)).unwrap();
        assert_eq!(rejection["status"], "rejected");
        assert_eq!(rejection["reason"], "ipc_handshake_required");
        assert_eq!(rejection["protocol_version"], IPC_PROTOCOL_VERSION);
        assert_eq!(rejection["build_id"], "0.35.58+build-b");
    }

    #[test]
    fn reload_library_is_the_only_pre_handshake_control_intent() {
        assert!(message_is_reload_library(
            r#"{"type":"reload_library","lib_version":"0.35.58"}"#
        ));
        assert!(!message_is_reload_library(
            r#"{"type":"apply_canonical","file":"/tmp/plan.md"}"#
        ));
        assert!(!message_is_reload_library("not json"));
    }

    #[test]
    fn classify_socket_receipt_treats_pending_status_as_pending() {
        assert_eq!(
            classify_socket_receipt(r#"{"type":"receipt","status":"pending"}"#),
            SocketReceiptClassification::Pending
        );
        assert_eq!(
            classify_socket_receipt(r#"{"type":"receipt","status":"accepted"}"#),
            SocketReceiptClassification::Pending
        );
        assert_eq!(
            classify_socket_receipt(early_receipt_line()),
            SocketReceiptClassification::Pending
        );
    }

    #[test]
    fn classify_socket_receipt_separates_deferred_from_rejected() {
        assert_eq!(
            classify_socket_receipt(super::DEFERRED_RECEIPT_LINE),
            SocketReceiptClassification::Deferred
        );
        assert_eq!(
            classify_socket_receipt(r#"{"type":"receipt","status":"rejected"}"#),
            SocketReceiptClassification::Rejected
        );
    }

    #[test]
    fn classify_socket_receipt_treats_applied_status_as_applied() {
        let receipt = r#"{"type":"receipt","status":"applied","id":"patch-123"}"#;
        assert_eq!(
            classify_socket_receipt(receipt),
            SocketReceiptClassification::Applied
        );
    }

    #[test]
    fn classify_socket_receipt_treats_legacy_ack_as_unsupported() {
        let legacy_ack = r#"{"type":"ack","status":"applied","id":"patch-123"}"#;
        assert_eq!(
            classify_socket_receipt(legacy_ack),
            SocketReceiptClassification::Unsupported
        );
    }

    #[test]
    fn classify_socket_receipt_treats_already_applied_reason_as_already_applied() {
        let receipt = r#"{"type":"receipt","status":"applied","reason":"already_applied"}"#;
        assert_eq!(
            classify_socket_receipt(receipt),
            SocketReceiptClassification::AlreadyApplied
        );
    }

    #[test]
    fn classify_socket_receipt_treats_already_applied_reason_uppercase_as_already_applied() {
        let receipt = r#"{"type":"receipt","status":"APPLIED","reason":"Already_Applied"}"#;
        assert_eq!(
            classify_socket_receipt(receipt),
            SocketReceiptClassification::AlreadyApplied
        );
    }

    #[test]
    fn classify_socket_receipt_treats_rejected_status_as_rejected() {
        let receipt = r#"{"type":"receipt","status":"rejected","reason":"apply_failed"}"#;
        assert_eq!(
            classify_socket_receipt(receipt),
            SocketReceiptClassification::Rejected
        );
    }

    #[test]
    fn classify_socket_receipt_treats_unknown_receipt_status_as_unsupported() {
        let receipt = r#"{"type":"receipt","status":"error"}"#;
        assert_eq!(
            classify_socket_receipt(receipt),
            SocketReceiptClassification::Unsupported
        );
    }

    #[test]
    fn classify_socket_receipt_treats_malformed_json_as_unsupported() {
        let receipt = "not json at all";
        assert_eq!(
            classify_socket_receipt(receipt),
            SocketReceiptClassification::Unsupported
        );
    }

    #[test]
    fn already_applied_receipt_error_message_matches_socket_send_error_shape() {
        assert!(is_already_applied_receipt_error_message(concat!(
            "IPC receipt already_applied: ",
            r#"{"type":"receipt","status":"applied","reason":"already_applied"}"#
        )));
    }

    #[test]
    fn already_applied_receipt_error_message_rejects_other_socket_errors() {
        assert!(!is_already_applied_receipt_error_message(
            "IPC receipt rejected: something else"
        ));
        assert!(!is_already_applied_receipt_error_message(
            "IPC receipt timeout (2s)"
        ));
        assert!(!is_already_applied_receipt_error_message(
            r#"{"type":"receipt","status":"applied","reason":"already_applied"}"#
        ));
    }

    #[test]
    fn is_socket_receipt_timeout_error_is_duration_agnostic() {
        assert!(is_socket_receipt_timeout_error("IPC receipt timeout (2s)"));
        assert!(is_socket_receipt_timeout_error("IPC receipt timeout (6s)"));
        assert!(!is_socket_receipt_timeout_error(
            "IPC receipt rejected: something else"
        ));
    }

    #[test]
    fn is_socket_status_error_matches_terminal_apply_rejection() {
        assert!(is_socket_status_error(
            r#"IPC receipt rejected: {"type":"receipt","status":"rejected"}"#
        ));
        assert!(!is_socket_status_error("IPC receipt timeout (6s)"));
        assert!(!is_socket_status_error(
            r#"IPC receipt already_applied: {"type":"receipt","status":"applied","reason":"already_applied"}"#
        ));
        assert!(is_socket_status_error(
            r#"IPC receipt deferred: {"type":"receipt","status":"deferred","reason":"projection_changed"}"#
        ));
    }

    #[test]
    fn message_requests_early_receipt_reads_flag() {
        assert!(message_requests_early_receipt(
            r#"{"type":"apply_canonical","early_receipt":true}"#
        ));
        assert!(!message_requests_early_receipt(
            r#"{"type":"apply_canonical"}"#
        ));
        assert!(!message_requests_early_receipt(
            r#"{"type":"apply_canonical","early_receipt":false}"#
        ));
        assert!(!message_requests_early_receipt("not json"));
    }

    #[test]
    fn early_receipt_tagging_marks_only_enabled_patch_messages() {
        let patch = serde_json::json!({"type": "apply_canonical", "file": "x.md"});
        let tagged = early_receipt_tagged_message(&patch, true);
        assert_eq!(tagged["early_receipt"], serde_json::Value::Bool(true));
        assert_eq!(tagged["type"], "apply_canonical");
        assert_eq!(tagged["file"], "x.md");
        assert!(message_requests_early_receipt(&tagged.to_string()));

        assert_eq!(early_receipt_tagged_message(&patch, false), patch);

        let other = serde_json::json!({"type": "refresh_vcs"});
        assert_eq!(early_receipt_tagged_message(&other, true), other);
    }

    #[test]
    fn early_receipt_ops_marker_carries_predicate_token() {
        let marker = early_receipt_ops_marker();
        assert!(
            marker.contains("early_receipt_accepted"),
            "ops marker must carry the predicate token: {marker}"
        );
        assert!(!early_receipt_line().contains("early_receipt_accepted"));
    }

    #[test]
    fn build_ipc_node_patches_json_never_node_patches_an_exchange_response() {
        // #editorlistonlyproj: a response with a quote, heading, prose and bullets,
        // plus a concurrent queue strike. The exchange must travel only as its
        // component patch; node-patching it made the editor skip that patch and
        // land just the bullets after the previous response's last bullet.
        let before = "\
<!-- agent:exchange -->
### Re: prior — m · t

- prior bullet one
- prior bullet two
<!-- agent:boundary:7f0514e2:doc -->
<!-- /agent:exchange -->

<!-- agent:queue priority go -->
- release + publish
<!-- /agent:queue -->
";
        let after = "\
<!-- agent:exchange -->
### Re: prior — m · t

- prior bullet one
- prior bullet two
> **Queue prompt:** release + publish

### Re: release — m · t

Released the thing.
- **Cause:** new bullet one
- **Test:** new bullet two

More prose after the list.
<!-- agent:boundary:4dd420b8:doc -->
<!-- /agent:exchange -->

<!-- agent:queue priority -->
- ~~release + publish~~
<!-- /agent:queue -->
";

        let patches = build_ipc_node_patches_json(Some(before), Some(after));

        assert!(
            patches.iter().all(|patch| patch["component"] != "exchange"),
            "exchange must not be node-patched: {patches:?}"
        );
        assert!(
            patches
                .iter()
                .any(|patch| patch["component"] == "queue" && patch["op"] == "strike"),
            "the queue strike (with an opening-tag attribute flip) stays node-patched: {patches:?}"
        );
    }

    #[test]
    fn build_ipc_node_patches_json_skips_a_component_whose_prose_changed() {
        let before = "\
<!-- agent:status -->
Summary line.

- [#alpha] one
<!-- /agent:status -->
";
        let after = "\
<!-- agent:status -->
Summary line, rewritten.

- [#alpha] one
- [#beta] two
<!-- /agent:status -->
";
        assert!(
            build_ipc_node_patches_json(Some(before), Some(after)).is_empty(),
            "a node insert would drop the rewritten summary line"
        );

        let items_only = after.replace("Summary line, rewritten.", "Summary line.");
        let patches = build_ipc_node_patches_json(Some(before), Some(&items_only));
        assert!(
            patches
                .iter()
                .any(|patch| patch["component"] == "status" && patch["op"] == "insert"),
            "an items-only change is still node-patched: {patches:?}"
        );
    }

    #[test]
    fn build_ipc_node_patches_json_emits_stale_guarded_item_ops() {
        let before = "\
<!-- agent:queue -->
- do [#alpha]
- do [#beta]
<!-- /agent:queue -->
";
        let after = "\
<!-- agent:queue -->
- do [#alpha] updated
- do [#gamma]
<!-- /agent:queue -->
";

        let patches = build_ipc_node_patches_json(Some(before), Some(after));

        assert!(patches.iter().any(|patch| {
            let expected = patch["expected_content"].as_str().unwrap_or_default();
            patch["component"] == "queue"
                && patch["op"] == "remove"
                && patch["content"]
                    .as_str()
                    .is_some_and(|text| text.trim_end() == "- do [#beta]")
                && expected.trim_end() == "- do [#beta]"
                && patch["expected_content_hash"] == agent_doc_hash::content_hash(expected)
        }));
        assert!(patches.iter().any(|patch| {
            let expected = patch["expected_content"].as_str().unwrap_or_default();
            patch["component"] == "queue"
                && patch["op"] == "replace"
                && patch["content"]
                    .as_str()
                    .is_some_and(|text| text.trim_end() == "- do [#alpha] updated")
                && expected.trim_end() == "- do [#alpha]"
                && patch["expected_content_hash"] == agent_doc_hash::content_hash(expected)
        }));
        assert!(patches.iter().any(|patch| {
            patch["component"] == "queue"
                && patch["op"] == "insert"
                && patch["content"]
                    .as_str()
                    .is_some_and(|text| text.trim_end() == "- do [#gamma]")
                && patch["after"]
                    .as_str()
                    .is_some_and(|anchor| anchor.contains("alpha"))
        }));
    }

    #[test]
    fn build_ipc_node_patches_json_preserves_consecutive_insert_order() {
        let before = "\
<!-- agent:backlog -->
- anchor response
- following response
<!-- /agent:backlog -->
";
        let after = "\
<!-- agent:backlog -->
- anchor response
- Shape chosen
- All nine findings
- Handoff routes
- Launch
- Ripple
- pending review question
1. pending review
2. Sanat
- following response
<!-- /agent:backlog -->
";

        let payload = serde_json::json!({
            "node_patches": build_ipc_node_patches_json(Some(before), Some(after)),
        });
        let patches = agent_doc_markdown_ast::mutations::parse_node_patches_payload(&payload)
            .expect("generated patches should parse");
        let landed = agent_doc_markdown_ast::mutations::apply_node_patches(before, &patches)
            .expect("generated patches should apply");

        assert_eq!(landed, after);
    }

    #[test]
    fn ipc_accept_thread_ops_marker_carries_predicate_and_count() {
        let marker = ipc_accept_thread_ops_marker(7);
        assert!(marker.contains("ipc_accept_thread_spawned"));
        assert!(marker.contains("inflight=7"));
    }

    #[test]
    fn patch_message_carries_patch_payload_and_frontmatter() {
        let message = patch_message(
            "/tmp/plan.md",
            serde_json::json!([{"component": "exchange", "content": "done"}]),
            Some("queue: []"),
        );

        assert_eq!(message["type"], "apply_canonical");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert_eq!(message["frontmatter"], "queue: []");
        assert_eq!(message["patches"][0]["component"], "exchange");
    }

    #[test]
    fn queue_convergence_message_uses_patch_shape() {
        let message = queue_convergence_message("/tmp/plan.md", false, None, Some("- item"));

        assert_eq!(message["type"], "apply_canonical");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert_eq!(message["unmatched"], "");
        assert_eq!(message["queue_auto"], false);
        assert_eq!(message["frontmatter"], serde_json::Value::Null);
        assert_eq!(message["patches"][0]["component"], "queue");
        assert_eq!(message["patches"][0]["content"], "- item");
    }

    #[test]
    fn reposition_message_adds_only_requested_options() {
        let bare = reposition_message("/tmp/plan.md", None, false);
        assert_eq!(bare["type"], "reposition");
        assert_eq!(bare["file"], "/tmp/plan.md");
        assert!(bare.get("boundary_id").is_none());
        assert!(bare.get("preserve_head").is_none());

        let full = reposition_message("/tmp/plan.md", Some("boundary-1"), true);
        assert_eq!(full["boundary_id"], "boundary-1");
        assert_eq!(full["preserve_head"], true);
    }

    #[test]
    fn effective_unmatched_for_patch_payload_clears_synthesized_unmatched() {
        assert_eq!(effective_unmatched_for_patch_payload(" body ", 0, 1), "");
    }

    #[test]
    fn effective_unmatched_for_patch_payload_keeps_explicit_patch_unmatched() {
        assert_eq!(
            effective_unmatched_for_patch_payload(" body ", 1, 1),
            "body"
        );
    }

    #[test]
    fn effective_unmatched_for_patch_payload_keeps_unsynthesized_unmatched() {
        assert_eq!(
            effective_unmatched_for_patch_payload(" body ", 0, 0),
            "body"
        );
    }

    #[test]
    fn refresh_content_message_carries_expected_source_proof() {
        let message = refresh_content_message("/tmp/plan.md", "content", "hash-1", 7);

        assert_eq!(message["type"], "refresh_content");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert_eq!(message["content"], "content");
        assert_eq!(message["expected_content_hash"], "hash-1");
        assert_eq!(message["expected_content_len"], 7);
    }

    #[test]
    fn normalization_repair_patch_message_is_narrow_and_source_proven() {
        let message = normalization_repair_patch_message(
            "/tmp/plan.md",
            "repair-1",
            &["do #norm".to_string()],
            "hash-1",
            42,
            true,
        );

        assert_eq!(message["type"], "apply_canonical");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert_eq!(message["patch_id"], "repair-1");
        assert_eq!(message["patches"], serde_json::json!([]));
        assert_eq!(message["unmatched"], "");
        assert_eq!(message["baseline"], "");
        assert_eq!(message["reposition_boundary"], true);
        assert_eq!(message["preserve_head"], true);
        assert_eq!(message["normalize_prefix_lines"][0], "do #norm");
        assert_eq!(message["expected_content_hash"], "hash-1");
        assert_eq!(message["expected_content_len"], 42);
        assert!(message.get("fullContent").is_none());

        let file_ipc_message = normalization_repair_patch_message(
            "/tmp/plan.md",
            "repair-1",
            &["do #norm".to_string()],
            "hash-1",
            42,
            false,
        );
        assert!(file_ipc_message.get("type").is_none());
    }

    #[test]
    fn observe_lazily_current_message_is_readonly_and_requests_early_receipt() {
        let message = observe_lazily_current_message("/tmp/plan.md");

        assert_eq!(message["type"], "observe_lazily_current");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert_eq!(message["early_receipt"], true);
        assert!(message["issued_at_ms"].as_u64().unwrap() > 0);
        assert!(message_requests_early_receipt(&message.to_string()));
        assert!(message.get("content").is_none());
        assert!(message.get("patches").is_none());
    }

    #[test]
    fn persist_current_message_fences_the_native_save_to_one_visible_revision() {
        let message = persist_current_message("/tmp/plan.md", "abc123", 42);
        assert_eq!(message["type"], "persist_current");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert_eq!(message["expected_content_hash"], "abc123");
        assert_eq!(message["expected_content_len"], 42);
        assert!(message.get("content").is_none());
        assert!(message.get("early_receipt").is_none());
    }

    #[test]
    fn coordinated_extract_messages_are_operation_scoped() {
        let freeze = freeze_for_extract_message("/tmp/source.md", "extract-123");
        assert_eq!(freeze["type"], "freeze_for_extract");
        assert_eq!(freeze["file"], "/tmp/source.md");
        assert_eq!(freeze["operation_id"], "extract-123");
        assert!(freeze["issued_at_ms"].as_u64().unwrap() > 0);

        let resume = resume_after_extract_message("/tmp/source.md", "extract-123");
        assert_eq!(resume["type"], "resume_after_extract");
        assert_eq!(resume["file"], "/tmp/source.md");
        assert_eq!(resume["operation_id"], "extract-123");
        assert!(resume["issued_at_ms"].as_u64().unwrap() > 0);
    }

    #[test]
    fn reload_lib_message_is_typed_and_readonly() {
        let message = reload_lib_message("0.34.68");

        assert_eq!(message["type"], "reload_library");
        assert_eq!(message["lib_version"], "0.34.68");
        assert!(message.get("patch_id").is_none());
        assert!(message.get("patches").is_none());
        assert!(message.get("content").is_none());
        assert!(message.get("file").is_none());
    }

    #[test]
    fn prompt_restart_message_is_typed_and_contains_only_ui_request_fields() {
        let message = prompt_restart_message("0.2.963", "modular package is not dynamic");

        assert_eq!(message["type"], "prompt_restart");
        assert_eq!(message["pending_version"], "0.2.963");
        assert_eq!(message["reason"], "modular package is not dynamic");
        assert!(message.get("patch_id").is_none());
        assert!(message.get("content").is_none());
        assert!(message.get("file").is_none());
    }

    #[test]
    fn vcs_refresh_messages_have_stable_type_and_probe_field() {
        let message = vcs_refresh_message("/tmp/plan.md");
        assert_eq!(message["type"], "refresh_vcs");
        assert_eq!(message["file"], "/tmp/plan.md");
        assert!(message.get("probe").is_none());

        let probe = vcs_refresh_probe_message("/tmp/plan.md", "ipc_degraded_self_heal");
        assert_eq!(probe["type"], "refresh_vcs");
        assert_eq!(probe["file"], "/tmp/plan.md");
        assert_eq!(probe["probe"], "ipc_degraded_self_heal");
    }

    #[test]
    fn callback_request_expiry_uses_request_ttl() {
        let request = callback_request(
            "/tmp/plan.md",
            "doc-hash",
            ["compact"],
            None::<String>,
            100,
            60,
            "request-1",
        );

        assert!(!callback_request_is_expired(&request, 160));
        assert!(callback_request_is_expired(&request, 161));
    }

    #[test]
    fn callback_pending_urgency_is_elapsed_time_bucket() {
        assert_eq!(callback_urgency_for_elapsed(0), "high");
        assert_eq!(callback_urgency_for_elapsed(9), "high");
        assert_eq!(callback_urgency_for_elapsed(10), "normal");
        assert_eq!(callback_urgency_for_elapsed(59), "normal");
        assert_eq!(callback_urgency_for_elapsed(60), "low");
    }

    #[test]
    fn callback_pending_projection_keeps_doc_and_operations() {
        let request = callback_request(
            "/tmp/plan.md",
            "doc-hash",
            ["compact", "summary"],
            Some("operator context"),
            100,
            300,
            "request-1",
        );

        let pending = pending_callback_from_request(request, 115);

        assert_eq!(pending.doc_path, "/tmp/plan.md");
        assert_eq!(pending.operations, vec!["compact", "summary"]);
        assert_eq!(pending.urgency, "normal");
    }

    #[test]
    fn callback_response_match_rejects_stale_request_id() {
        let request = callback_request(
            "/tmp/plan.md",
            "doc-hash",
            ["compact"],
            None::<String>,
            100,
            300,
            "request-1",
        );
        let matching = callback_response("request-1", "success", "done", None::<String>, None, 150);
        let stale = callback_response("request-2", "success", "done", None::<String>, None, 150);

        assert!(callback_response_matches_request(&matching, Some(&request)));
        assert!(!callback_response_matches_request(&stale, Some(&request)));
        assert!(callback_response_matches_request(&stale, None));
    }

    #[test]
    fn full_content_ipc_mode_source_labels_are_stable() {
        assert_eq!(
            FullContentIpcMode::ResponseFallback.source_label(),
            "response_fallback"
        );
        assert_eq!(
            FullContentIpcMode::OperatorMutation.source_label(),
            "compact_exchange"
        );
    }

    #[test]
    fn ipc_repair_vocabulary_labels_and_messages_are_stable() {
        assert!(IpcSnapshotSource::LazilyVisibleWriteEvent.is_visible_write_proven());
        assert!(!IpcSnapshotSource::FileRead.is_visible_write_proven());

        assert_eq!(
            IpcDiskRepairReason::PrefixDivergence.label(),
            "prefix_divergence"
        );
        assert_eq!(
            IpcDiskRepairReason::PrefixDivergence.merge_with_ipc_dedupe(),
            IpcDiskRepairReason::PrefixDivergenceThenIpcDedupe
        );
        assert_eq!(
            IpcDiskRepairReason::LivePromptDrift.redelivery_kind(),
            FullContentRepairRedelivery::LivePromptDrift
        );

        assert_eq!(
            AlreadyAppliedSnapshotOutcome::Persisted,
            AlreadyAppliedSnapshotOutcome::Persisted
        );
        assert_ne!(
            AlreadyAppliedSnapshotOutcome::Persisted,
            AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry
        );

        assert_eq!(FullContentRepairRedelivery::IpcDedupe.label(), "ipc_dedupe");
        assert!(
            FullContentRepairRedelivery::IpcDedupe
                .success_message()
                .contains("re-delivered")
        );
        assert!(
            FullContentRepairRedelivery::LivePromptDrift
                .not_consumed_message()
                .contains("refusing direct document write")
        );
        assert!(
            FullContentRepairRedelivery::NormalizationFallback
                .failed_message("boom")
                .contains("boom")
        );
    }

    #[test]
    fn editor_bad_state_fingerprint_records_content_len_and_hash() {
        let fingerprint = EditorBadStateFingerprint::new("bad editor state\n".to_string());

        assert_eq!(fingerprint.content(), "bad editor state\n");
        assert_eq!(fingerprint.len, "bad editor state\n".len());
        assert_eq!(
            fingerprint.hash,
            agent_doc_hash::content_hash("bad editor state\n")
        );
    }

    #[test]
    fn ipc_repair_decision_dedupe_merges_prefix_repair_state() {
        let decision = IpcRepairDecision::lazily_visible_write_prefix_repair(
            "prefix repaired\n".to_string(),
            "bad prefix\n".to_string(),
            &["normalize me".to_string()],
        )
        .apply_ipc_dedupe(
            "deduped\n".to_string(),
            "ignored later bad state\n".to_string(),
        );

        assert_eq!(decision.snapshot_content, "deduped\n");
        assert_eq!(
            decision.disk_repair_reason,
            Some(IpcDiskRepairReason::PrefixDivergenceThenIpcDedupe)
        );
        assert_eq!(
            decision.snap_source,
            IpcSnapshotSource::LazilyVisibleWriteEvent
        );
        assert!(decision.redeliver_editor);
        assert_eq!(
            decision
                .editor_bad_state
                .as_ref()
                .map(|state| state.content()),
            Some("bad prefix\n")
        );
        assert_eq!(
            decision.normalize_prefix_lines,
            ["normalize me".to_string()]
        );
    }
}
