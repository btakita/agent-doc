//! Typed state backbone for durable agent-doc projections.
//!
//! The cycle FSM remains the closeout authority for one response turn. This
//! module gives the surrounding state domains a shared event/reducer shape:
//! append-only facts, deterministic projections, generation-aware owner checks,
//! and small local state machines for closed subdomains.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use lazily::{
    CausalReceipt, ReceiptApplyStatus, ReceiptOutcome, ReceiptProjection, ThreadSafeContext,
    ThreadSafeStateMachine,
};
use serde::{Deserialize, Serialize};

use agent_doc_turn::CyclePhase;
use agent_doc_turn::cp_projection::TurnSteeringProjection;
use agent_doc_turn::{CycleEvent, CyclePhaseMachine};

/// Phase E (`#adstatechart`) local-process Harel state chart consolidation.
pub mod adstatechart;
pub mod closeout_gate;
pub mod pane_execution_authority;
pub mod preflight;
pub mod retained_write;
pub mod write_pipeline;
pub mod write_source;

pub use write_source::{CloseoutStage, DocumentWriteSource};

/// Project-scoped supervisor graph document. Most state facts are per session
/// document; supervisor recycle is a project-wide gate shared by every routed
/// document, so the CP folds it under this reserved document id.
pub const PROJECT_SUPERVISOR_DOCUMENT_HASH: &str = "__agent_doc_project_supervisor__";
pub const ROUTE_SUBMIT_IN_FLIGHT_TTL_SECS: u64 = 30;
pub const ROUTE_SUBMIT_READY_PROBE_TTL_SECS: u64 = 150;
pub const ROUTE_SUBMIT_BLOCKED_TTL_SECS: u64 = 120;
pub const ROUTE_DISPATCH_SUBMIT_REASON: &str = "dispatch_submit";
pub const ROUTE_DISPATCH_ONLY_READY_PROBE_REASON: &str = "dispatch_only_ready_probe";
pub const QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS: u64 = 60;
pub const QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED: &str = "operator_deferred_clear";
/// (`#clearqueuedliveturn`) An operator clear requested while a harness turn
/// was live on a document with no auto-queue loop. It is queued behind that
/// turn and delivered by the supervisor at the turn's idle boundary. Distinct
/// from [`QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED`] because its delivery
/// gate also waits out a `running` dispatch receipt (the turn may have been
/// proven live by that receipt alone, before its hook wrote a lease).
pub const QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED: &str =
    "operator_live_turn_deferred_clear";
/// (`#clearsupersedenotice`) Retirement reason: a newer prompt started on the
/// pane before the turn a deferred clear was queued behind ended.
pub const QUEUE_CONTEXT_CLEAR_RETIRED_NEWER_PROMPT: &str = "newer_prompt";
pub const QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_MANUAL_COOLDOWN: &str =
    "operator_manual_clear_cooldown";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateDomain {
    Document,
    Queue,
    Closeout,
    Transport,
    Supervisor,
    Route,
    EditorView,
    Proof,
}

/// Typed causes for a document target remaining in the Lazily write lineage.
///
/// The JSON representation intentionally stays a snake-case string so existing
/// controller databases remain readable. `Legacy` preserves forward/backward
/// compatibility without returning the internal API to free-text state checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentWriteDeferredReason {
    EditorOwnerWithoutRegisteredReplica,
    EditorDeliveryWorkerStale,
    /// Canonical content is retained while the live editor/disk projection
    /// graph derives exact convergence.
    EditorProjectionPending,
    MergeUnsavedEditorCutWithDeferredTarget,
    RetainEditorReconnectLineageBeforeDiskProjection,
    PendingUserDecisionExternalDiskVsEditor,
    ExtendPendingEditorReconnectTarget,
    Legacy(String),
}

impl DocumentWriteDeferredReason {
    pub fn token(&self) -> &str {
        match self {
            Self::EditorOwnerWithoutRegisteredReplica => "editor_owner_without_registered_replica",
            Self::EditorDeliveryWorkerStale => "editor_delivery_worker_stale",
            Self::EditorProjectionPending => "editor_projection_pending",
            Self::MergeUnsavedEditorCutWithDeferredTarget => {
                "merge_unsaved_editor_cut_with_deferred_target"
            }
            Self::RetainEditorReconnectLineageBeforeDiskProjection => {
                "retain_editor_reconnect_lineage_before_disk_projection"
            }
            Self::PendingUserDecisionExternalDiskVsEditor => {
                "pending_user_decision_external_disk_vs_editor"
            }
            Self::ExtendPendingEditorReconnectTarget => "extend_pending_editor_reconnect_target",
            Self::Legacy(token) => token,
        }
    }
}

impl From<&str> for DocumentWriteDeferredReason {
    fn from(value: &str) -> Self {
        match value {
            "editor_owner_without_registered_replica" => Self::EditorOwnerWithoutRegisteredReplica,
            "editor_delivery_worker_stale" => Self::EditorDeliveryWorkerStale,
            // Decode the pre-reactive request/ack name for durable ledgers
            // written before v0.35.140. New events always emit the projection
            // name above.
            "crdt_delivery_ack_pending" | "editor_projection_pending" => {
                Self::EditorProjectionPending
            }
            "merge_unsaved_editor_cut_with_deferred_target" => {
                Self::MergeUnsavedEditorCutWithDeferredTarget
            }
            "retain_editor_reconnect_lineage_before_disk_projection" => {
                Self::RetainEditorReconnectLineageBeforeDiskProjection
            }
            "pending_user_decision_external_disk_vs_editor" => {
                Self::PendingUserDecisionExternalDiskVsEditor
            }
            "extend_pending_editor_reconnect_target" => Self::ExtendPendingEditorReconnectTarget,
            token => Self::Legacy(token.to_string()),
        }
    }
}

impl From<String> for DocumentWriteDeferredReason {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

impl fmt::Display for DocumentWriteDeferredReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.token())
    }
}

impl PartialEq<&str> for DocumentWriteDeferredReason {
    fn eq(&self, other: &&str) -> bool {
        self.token() == *other
    }
}

impl Serialize for DocumentWriteDeferredReason {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.token())
    }
}

impl<'de> Deserialize<'de> for DocumentWriteDeferredReason {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::from)
    }
}

impl StateDomain {
    pub fn label(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Queue => "queue",
            Self::Closeout => "closeout",
            Self::Transport => "transport",
            Self::Supervisor => "supervisor",
            Self::Route => "route",
            Self::EditorView => "editor_view",
            Self::Proof => "proof",
        }
    }
}

/// Stable detached-view identity authenticated by the editor/backend boundary.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EditorViewBindingIdentity {
    pub view_id: String,
    pub client_family: String,
    /// Backend-authenticated Remote Dev connection generation. Kept separate
    /// from the stable client family so a reconnect cannot inherit an older
    /// frame binding.
    #[serde(default)]
    pub connection_generation: u64,
    pub surface_id: String,
    pub surface_generation: u64,
    pub view_session: String,
}

/// Verified pane placement carried by a settled binding or release intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorViewPaneReceipt {
    pub pane_id: String,
    pub actor_generation: u64,
    pub session_name: String,
    pub window_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorViewReleaseReason {
    MainVisible,
    OwnerClosed,
    OwnerChangedDocument,
    ClientRetired,
    RecoveryCompensation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorViewReleaseDestination {
    MainStash,
}

/// Complete superseding state for one document's detached-view binding.
///
/// Pending bind/release phases remain main-layout exclusions. `Released` is a
/// durable receipt rather than absence so an older effect receipt cannot
/// resurrect the binding after restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum EditorViewBindingState {
    BindPending {
        binding: EditorViewBindingIdentity,
    },
    Bound {
        binding: EditorViewBindingIdentity,
        pane: EditorViewPaneReceipt,
    },
    ReleasePending {
        binding: EditorViewBindingIdentity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<EditorViewPaneReceipt>,
        reason: EditorViewReleaseReason,
        destination: EditorViewReleaseDestination,
    },
    Released {
        binding: EditorViewBindingIdentity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<EditorViewPaneReceipt>,
        reason: EditorViewReleaseReason,
        destination: EditorViewReleaseDestination,
    },
}

impl EditorViewBindingState {
    pub fn binding(&self) -> &EditorViewBindingIdentity {
        match self {
            Self::BindPending { binding }
            | Self::Bound { binding, .. }
            | Self::ReleasePending { binding, .. }
            | Self::Released { binding, .. } => binding,
        }
    }

    pub fn excludes_from_main(&self) -> bool {
        !matches!(self, Self::Released { .. })
    }

    fn phase_rank(&self) -> u8 {
        match self {
            Self::BindPending { .. } => 0,
            Self::Bound { .. } => 1,
            Self::ReleasePending { .. } => 2,
            Self::Released { .. } => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorViewBindingProjection {
    pub canonical_path: String,
    pub binding_epoch: u64,
    pub state: EditorViewBindingState,
}

impl EditorViewBindingProjection {
    pub fn excludes_from_main(&self) -> bool {
        self.state.excludes_from_main()
    }

    /// Whether a later durable observation may supersede this projection.
    ///
    /// Epoch advances start a new lifecycle. Within one epoch, receipts must
    /// name the same view and may only move forward through the lifecycle.
    pub fn accepts(&self, binding_epoch: u64, state: &EditorViewBindingState) -> bool {
        binding_epoch > self.binding_epoch
            || (binding_epoch == self.binding_epoch
                && state.binding().view_id == self.state.binding().view_id
                && state.phase_rank() >= self.state.phase_rank())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateEvent {
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causation_id: Option<String>,
    pub fact: StateFact,
}

impl StateEvent {
    pub fn new(event_id: impl Into<String>, fact: StateFact) -> Self {
        Self {
            event_id: event_id.into(),
            causation_id: None,
            fact,
        }
    }

    pub fn with_causation(mut self, causation_id: impl Into<String>) -> Self {
        self.causation_id = Some(causation_id.into());
        self
    }

    pub fn document_hash(&self) -> &str {
        self.fact.document_hash()
    }

    pub fn domain(&self) -> StateDomain {
        self.fact.domain()
    }

    /// The authority plane of a `document_authority_observed` fact.
    pub fn document_authority_plane(&self) -> Option<DocumentAuthorityPlane> {
        match &self.fact {
            StateFact::DocumentAuthorityObserved { authority, .. } => Some(authority.plane()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateFact {
    PreflightStarted {
        document_hash: String,
        cycle_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tracked_work_maintenance_required: Option<bool>,
    },
    /// Complete turn intent checkpoint stored in the durable Lazily ledger.
    ///
    /// This replaces the former `.agent-doc/state/cycles/*.json` hot-path
    /// authority. The opaque JSON is owned by `agent-doc-cycle-state-io`; the
    /// backbone only retains and projects the newest checkpoint for a cycle.
    TurnIntentCheckpointed {
        document_hash: String,
        cycle_id: String,
        #[serde(default)]
        checkpoint_sequence: u64,
        state_sha256: String,
        state_json: String,
    },
    RealtimeSteeringObserved {
        document_hash: String,
        cycle_id: String,
        steering: TurnSteeringProjection,
        content_hash: String,
    },
    BaselineSaved {
        document_hash: String,
        cycle_id: String,
        baseline_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baseline_path: Option<String>,
    },
    /// Content-bearing merge baseline used by normal document transitions.
    /// Filesystem snapshots are cold recovery projections and never feed this
    /// authority.
    DocumentBaselineCheckpointed {
        document_hash: String,
        generation: u64,
        content_hash: String,
        content: String,
    },
    /// A landed live-turn commit, or a single-document command's write
    /// (`#q-e6af1a5b0ab5`), can replace only the baseline it was planned over. An
    /// intervening checkpoint stays authoritative in ledger order. The name is
    /// the first user's; existing ledgers hold it.
    DocumentBaselineAdvancedFromGit {
        document_hash: String,
        expected_generation: u64,
        expected_content_hash: Option<String>,
        content_hash: String,
        content: String,
    },
    /// Explicitly clear the normal merge baseline without deleting history.
    DocumentBaselineCleared {
        document_hash: String,
        generation: u64,
    },
    /// Content-bearing checkpoint used by undo/extract after an agent write.
    UndoCheckpointed {
        document_hash: String,
        generation: u64,
        content_hash: String,
        content: String,
    },
    /// Clear the active undo checkpoint while retaining its ledger history.
    UndoCheckpointCleared {
        document_hash: String,
        generation: u64,
    },
    /// Cold CRDT recovery projection retained in the durable state ledger.
    /// Live editor reads always come from Lazily; this is restart evidence only.
    CrdtRecoveryProjectionCheckpointed {
        document_hash: String,
        generation: u64,
        projection_sha256: String,
        projection_base64: String,
        lineage: String,
    },
    /// Clear the cold CRDT restart projection while retaining ledger history.
    CrdtRecoveryProjectionCleared {
        document_hash: String,
        generation: u64,
    },
    /// Ordered editor operations captured against one exact merge base.
    ///
    /// `ops_json` is an opaque serialized `Vec<EditorOp>` owned by
    /// `agent-doc-op-capture-io`. Keeping the content opaque avoids coupling the
    /// state model to the merge crate while still making the checkpoint a typed,
    /// replayable Lazily fact. Each checkpoint contains the complete active
    /// epoch, so it safely supersedes older checkpoints during retention.
    EditorOpCaptureCheckpointed {
        document_hash: String,
        canonical_path: String,
        epoch: u64,
        base_hash: String,
        ops_json: String,
        updated_ms: u64,
        /// `#keylogrebase`: SHA-256 of the editor text the epoch's ops produce
        /// (`replay(base, ops)`), as the editor itself attested. Empty when a
        /// producer supplied no lineage evidence, in which case the epoch
        /// cannot be chained onto and is never treated as verified.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tip_hash: String,
    },
    /// Clear the active editor-op epoch while retaining a monotonic epoch.
    EditorOpCaptureCleared { document_hash: String, epoch: u64 },
    FileWatchChangeObserved {
        document_hash: String,
        path: String,
        watch_generation: u64,
        content_hash: String,
    },
    /// A document projection written by agent-doc reached the filesystem.
    ///
    /// This durable fact replaces the former `.agent-doc/write-provenance`
    /// sidecar. The generation makes replay monotonic even when events are
    /// duplicated or delivered out of order.
    DocumentDiskWriteObserved {
        document_hash: String,
        generation: u64,
        content_len: u64,
        content_hash: String,
        write_id: String,
        actor: String,
    },
    DocumentAuthorityObserved {
        document_hash: String,
        authority: DocumentAuthority,
        authority_epoch: u64,
        source: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        editor_id: Option<String>,
    },
    /// A document was observed carrying one session identity.
    ///
    /// Event order, not the mutable registry projection, determines the owner
    /// when copied markdown documents contain the same UUID. This fact is never
    /// cleared by supervisor recycling or pane deregistration.
    DocumentSessionIdentityObserved {
        document_hash: String,
        canonical_path: String,
        session_id: String,
    },
    DocumentWriteDeferred {
        document_hash: String,
        intent_id: String,
        expected_hash: String,
        /// Full canonical/editor content the target was derived from. Older
        /// events may omit this field; reconnect recovery can use disk only
        /// when it still proves `expected_hash` in that compatibility case.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_content: Option<String>,
        target_hash: String,
        target_content: String,
        source: DocumentWriteSource,
        reason: DocumentWriteDeferredReason,
        /// `#retainedrevert`: the retained intent of the same lineage this
        /// target was composed over, as the writer observed it. Ingress
        /// refuses the fact when that lineage's pending intent has since
        /// advanced, so a concurrent writer can never publish a successor
        /// that omits an intent appended after its read. Absent on facts
        /// written before the precondition existed (accepted unconditionally).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        composed_over: Option<DocumentWriteComposedOver>,
    },
    DocumentWriteConverged {
        document_hash: String,
        intent_id: String,
        target_hash: String,
        /// Free-text tag for the *caller that cleared* the intent — a diagnostic
        /// actor label, deliberately not the intent's discriminant.
        source: String,
        /// The converged intent's own discriminant (`#adwritesourceenum`).
        ///
        /// Kept separate from `source` because they answer different questions:
        /// `source` is "who settled this", `intent_source` is "which closeout
        /// stage's write this was". Only the latter can be ordered. Older events
        /// omit it and deserialize as `Unknown("")`, which carries no stage and
        /// therefore never supersedes anything.
        #[serde(default)]
        intent_source: DocumentWriteSource,
    },
    /// Recovery/canonicalization invalidated an exact retained-write lineage.
    ///
    /// This is deliberately distinct from [`Self::DocumentWriteConverged`]: a
    /// semantically superseded intent did not reach its target, and recording
    /// false convergence would let ordering-based settlement treat that stale
    /// target as evidence for later closeout work. Intent ids make retirement
    /// fail closed when the durable lineage changed after recovery observed it.
    DocumentWriteLineageRetired {
        document_hash: String,
        intent_ids: Vec<String>,
        source: String,
    },
    /// Durable continuation for a compact projection whose editor-visible and
    /// disk projections have not converged yet.
    ///
    /// Compact admission owns archive creation and target construction. The
    /// controller graph owns the later authority+disk readiness join and
    /// completion effect, so the initiating RPC never has to wait, poll, or be
    /// called again after an editor observation.
    DocumentCompactProjectionRetained {
        document_hash: String,
        continuation_id: String,
        /// Wall-clock ingress time used only to schedule the controller-owned
        /// terminal deadline. Older retained facts deserialize as `0` and are
        /// therefore expired immediately by a newer controller after one
        /// failed completion attempt.
        #[serde(default)]
        retained_at_ms: u64,
        file: String,
        live_content: String,
        committed_content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_component: Option<String>,
        commit: bool,
    },
    /// Receipt from the compact completion effect. Identity matching prevents a
    /// delayed completion from clearing a newer compact continuation.
    DocumentCompactProjectionSettled {
        document_hash: String,
        continuation_id: String,
        settled_hash: String,
    },
    /// Terminal receipt for a retained compact whose settled authoritative
    /// target component advanced independently. The compact effect must not
    /// overwrite that newer content; identity matching retires only the
    /// continuation that observed the conflict.
    DocumentCompactProjectionSuperseded {
        document_hash: String,
        continuation_id: String,
        authoritative_hash: String,
    },
    /// Terminal deadline receipt for a retained compact that never reached the
    /// authority+disk fixed point. Identity matching prevents an old timer from
    /// clearing a newer continuation.
    DocumentCompactProjectionTimedOut {
        document_hash: String,
        continuation_id: String,
        retained_at_ms: u64,
        deadline_ms: u64,
    },
    QueueHeadSelected {
        document_hash: String,
        node_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backlog_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_text: Option<String>,
        drainable: bool,
        /// Hosting epoch this queue fact was produced under (`#xdocsuper3`). When
        /// present and behind the document's current hosting epoch the fact is
        /// rejected as a stale-overlay replay; `None` keeps legacy/un-hosted
        /// producers backward compatible (accepted at any epoch).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hosting_epoch: Option<u64>,
    },
    QueueHeadDeferred {
        document_hash: String,
        node_key: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hosting_epoch: Option<u64>,
    },
    QueueHeadCompleted {
        document_hash: String,
        node_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backlog_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hosting_epoch: Option<u64>,
    },
    QueueWorklistProjected {
        document_hash: String,
        queue_hash: String,
        entries: Vec<QueueWorklistEntry>,
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hosting_epoch: Option<u64>,
    },
    /// A supervisor-owned `/clear` or equivalent context-clear command is
    /// pending/settling for this document. The CP queue projection is the
    /// durable authority for this gate.
    QueueContextClearStarted {
        document_hash: String,
        file: String,
        target: String,
        harness: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_bytes: Option<usize>,
        clear_epoch: u64,
        marked_secs: u64,
    },
    /// The supervisor-owned context-clear window settled; queue drains may resume
    /// once this fact is folded into the CP graph.
    QueueContextClearSettled {
        document_hash: String,
        file: String,
        target: String,
        harness: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        clear_epoch: u64,
        marked_secs: u64,
        /// (`#clearsupersedenotice`) Why a still-DEFERRED clear was retired
        /// without being delivered (`newer_prompt`: the operator continued the
        /// conversation before the turn ended). `None` for a delivered or
        /// otherwise settled clear. Folded into
        /// [`QueueContextClearProjection::superseded`] so editors can tell the
        /// operator their queued clear was dropped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retired_reason: Option<String>,
    },
    /// An explicit operator clear was deferred while a queue-owned pane was busy;
    /// the supervisor idle watch should submit it at the next dispatch-ready gap.
    QueueContextClearDeferred {
        document_hash: String,
        file: String,
        target: String,
        harness: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_bytes: Option<usize>,
        clear_epoch: u64,
        marked_secs: u64,
    },
    /// A clean closeout still required queue continuation; the next preflight
    /// reconciles this one-shot queue-stall signal.
    QueueDrainStallContinuationRecorded {
        document_hash: String,
        file: String,
        cycle_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha256: Option<String>,
        #[serde(default)]
        drainable_head_count: usize,
        stall_epoch: u64,
        recorded_secs: u64,
    },
    /// The one-shot continuation-pending queue-stall signal was reconciled or
    /// superseded by active supervisor drain progress.
    QueueDrainStallContinuationCleared {
        document_hash: String,
        file: String,
        stall_epoch: u64,
        cleared_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A route-owned supervisor process begins hosting (or switches to) a
    /// document on a tmux pane/session (`#xdocsuper1`/`#xdocsuper3`).
    ///
    /// This is the pane→document host binding modeled as a backbone transition.
    /// When the `pane_session` hosting this document changes, or the same pane
    /// re-hosts at a higher `lease_epoch`, the projection treats it as a fresh
    /// host/switch: the document's stale per-document queue overlay is dropped
    /// and the document's hosting epoch advances, so any queue fact carrying an
    /// older `hosting_epoch` becomes a no-op by construction.
    SupervisorHosting {
        document_hash: String,
        pane_session: String,
        lease_epoch: u64,
    },
    /// Project-scoped supervisor recycle/restart was REQUESTED (stale binary,
    /// `admin recycle`, install fan-out, or a wedge trigger) but has not begun.
    /// The CP owns this pending-intent fact on the Lazily statechart so route
    /// callers and the editor projection see the pending restart durably.
    SupervisorRecycleRequested {
        document_hash: String,
        reason: String,
        recycle_epoch: u64,
        marked_secs: u64,
    },
    /// Project-scoped supervisor recycle began. Route callers wait on this
    /// Lazily state transition.
    SupervisorRecycleStarted {
        document_hash: String,
        reason: String,
        recycle_epoch: u64,
        marked_secs: u64,
    },
    /// Project-scoped supervisor recycle settled; route callers may inject
    /// triggers again once this fact is folded into the CP graph.
    SupervisorRecycleSettled {
        document_hash: String,
        reason: String,
        recycle_epoch: u64,
        marked_secs: u64,
    },
    /// Route input delivery is active for this document. This replaces the
    /// old route-submit marker files with a controller-backed route projection.
    RouteSubmitStarted {
        document_hash: String,
        pane_id: String,
        harness: String,
        reason: String,
        submit_epoch: u64,
        marked_secs: u64,
    },
    /// Route input delivery has settled, either through observed acceptance or
    /// by leaving the protected pane-input window.
    RouteSubmitSettled {
        document_hash: String,
        pane_id: String,
        harness: String,
        reason: String,
        submit_epoch: u64,
        marked_secs: u64,
    },
    /// Route input was accepted but did not produce dispatch-start proof; idle
    /// queue draining remains suppressed for the bounded blocked window.
    RouteSubmitBlocked {
        document_hash: String,
        pane_id: String,
        harness: String,
        reason: String,
        submit_epoch: u64,
        marked_secs: u64,
    },
    ResponseCaptured {
        document_hash: String,
        cycle_id: String,
        capture_id: String,
        response_sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_body: Option<String>,
        /// Full replayable turn payload, including typed component mutations.
        /// The canonical response body remains separate for materialization proof.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent_body: Option<String>,
        /// Sanitized, replayable typed closeout mutations (backlog, icebox,
        /// review, queue, and status). Transport overrides and sibling commits
        /// are deliberately excluded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mutation_plan_json: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_hash: Option<String>,
        /// Full editor-visible document content used as the response replay
        /// baseline. Hashes remain useful indexes, but recovery must retain
        /// the bytes needed to reconcile a partially materialized response.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baseline_content: Option<String>,
    },
    /// One Lazily-authoritative owner may advance a closeout cycle at a time.
    /// The claim expires unless the owner refreshes it; an exact release cannot
    /// clear a newer takeover claim.
    CloseoutOwnerClaimed {
        document_hash: String,
        cycle_id: String,
        owner_id: String,
        #[serde(default)]
        owner_token: String,
        owner_pid: u32,
        role: String,
        claimed_secs: u64,
        expires_secs: u64,
    },
    CloseoutOwnerReleased {
        document_hash: String,
        cycle_id: String,
        owner_id: String,
        reason: String,
        released_secs: u64,
    },
    /// Retire one content-bearing response projection after its materialization
    /// has been durably superseded (for example by compact archive placement).
    CapturedResponseRetired {
        document_hash: String,
        cycle_id: String,
        capture_id: String,
        reason: String,
    },
    /// Reactivate the exact retired payload after false-stale proof succeeds.
    CapturedResponseReactivated {
        document_hash: String,
        cycle_id: String,
        capture_id: String,
    },
    /// Latest streamed response draft for an open turn. Draft checkpoints are
    /// durable ledger facts, not filesystem sidecars, and do not advance the
    /// closeout phase.
    ResponseDraftCheckpointed {
        document_hash: String,
        cycle_id: String,
        checkpoint_id: String,
        checkpoint_count: u64,
        response_sha256: String,
        response_body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_hash: Option<String>,
    },
    ResponseDraftCleared {
        document_hash: String,
        cycle_id: String,
        reason: String,
    },
    ResponseReplayObserved {
        document_hash: String,
        cycle_id: String,
        capture_id: String,
    },
    WriteApplied {
        document_hash: String,
        cycle_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        patch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_hash: Option<String>,
    },
    /// One body-aware assistant response cell was applied to the canonical
    /// realtime document. This is both the durable CRDT operation receipt and
    /// the closeout `write_applied` transition; no editor-visible patch receipt
    /// is required to rediscover it after a restart.
    ResponseCellAdded {
        document_hash: String,
        cycle_id: String,
        operation_id: String,
        cell_id: String,
        response_sha256: String,
        content_hash: String,
        applied: bool,
    },
    CommitObserved {
        document_hash: String,
        cycle_id: String,
        commit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_hash: Option<String>,
    },
    SessionCheckPassed {
        document_hash: String,
        cycle_id: String,
    },
    CycleAbandoned {
        document_hash: String,
        cycle_id: String,
        reason: String,
    },
    /// The exact retained response proved that a narrowly classified capture
    /// retirement was false. This is the only event allowed to reopen that
    /// terminal projection, and it carries the capture identity plus the
    /// abandonment reason that must match the prior state.
    FalseStaleCaptureReactivated {
        document_hash: String,
        cycle_id: String,
        capture_id: String,
        response_sha256: String,
        retirement_reason: String,
    },
    #[serde(alias = "document_cell_merge_ack_recorded")]
    DocumentCellMergeConflictObserved {
        document_hash: String,
        cycle_id: String,
        component: String,
        id: String,
        reason: String,
        detail: String,
    },
    /// Read compatibility for ledgers written before conflict advisories became
    /// cycle-local reactive state. New code never emits this fact.
    #[serde(rename = "document_cell_merge_ack_carried_forward")]
    LegacyMergeConflictCarriedForward {
        document_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_cycle_id: Option<String>,
        target_cycle_id: String,
        component: String,
        id: String,
        reason: String,
        detail: String,
    },
    OwnerGenerationChanged {
        document_hash: String,
        owner: StateOwner,
        generation: u64,
    },
    EditorPatchQueued {
        document_hash: String,
        patch_id: String,
        actor_generation: u64,
    },
    EditorPatchApplied {
        document_hash: String,
        patch_id: String,
        actor_generation: u64,
    },
    EditorPatchRejected {
        document_hash: String,
        patch_id: String,
        actor_generation: u64,
        reason: String,
    },
    VisibleWriteCommitCandidateObserved {
        document_hash: String,
        patch_id: String,
        model_revision: u64,
        editor_visible_hash: String,
        commit_candidate_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_candidate_content: Option<String>,
        source: String,
    },
    /// `#visiblecandidateretention`: the commit candidate keyed by
    /// `commit_candidate_hash`, at or below `model_revision`, can no longer be
    /// elected by any visible-write lookup.
    ///
    /// Minted only by [`VisibleWriteProjection::superseded_commit_candidates`]:
    /// a strictly newer candidate (`superseded_by_*`) whose exact content a
    /// `DocumentWriteConverged` settled (`converged_target_hash`). The editor
    /// has visibly moved past this candidate and the write that moved it
    /// converged, so the older image no longer proves editor-visible content.
    /// The fact is hash-only on purpose: it is the small record that outlives
    /// the retired image once retention drops the image row.
    VisibleWriteCommitCandidateRetired {
        document_hash: String,
        commit_candidate_hash: String,
        model_revision: u64,
        superseded_by_commit_candidate_hash: String,
        superseded_by_model_revision: u64,
        converged_target_hash: String,
        source: String,
    },
    VisibleWriteMaterializedCarryForwardObserved {
        document_hash: String,
        model_revision: u64,
        live_buffer_hash: String,
        file_content_hash: String,
        commit_candidate_hash: String,
        source: String,
    },
    IpcProofInsufficient {
        document_hash: String,
        patch_id: String,
        actor_generation: u64,
        reason: String,
    },
    EditorPatchRetryRequested {
        document_hash: String,
        patch_id: String,
        actor_generation: u64,
        reason: String,
    },
    ForceDiskFallbackRecorded {
        document_hash: String,
        patch_id: String,
        actor_generation: u64,
        reason: String,
    },
    TerminalCloseoutProofRecorded {
        document_hash: String,
        cycle_id: String,
        last_event: String,
        did_commit: bool,
        file_hash: String,
        snapshot_hash: String,
        head_hash: String,
        state_file_hash_matches: bool,
        state_snapshot_hash_matches: bool,
        agreement: TerminalCloseoutAgreement,
        #[serde(default)]
        response_materialized_in_head: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_sha256: Option<String>,
        recorded_at_ms: u64,
    },
    CloseoutRecoveryEvidenceRecorded {
        document_hash: String,
        evidence_key: String,
        visible_markdown_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_cycle_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_cycle_phase: Option<CyclePhase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_capture_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_capture_cycle_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_capture_state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_capture_response_sha256: Option<String>,
        response_body: CloseoutRecoveryResponseBodyEvidence,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_only_drift: Option<CloseoutRecoveryQueueOnlyDriftEvidence>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_head_drift: Option<CloseoutRecoveryDriftEvidence>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_visible_drift: Option<CloseoutRecoveryDriftEvidence>,
        editor_ipc: CloseoutRecoveryEditorIpcEvidence,
        binary_freshness: CloseoutRecoveryBinaryFreshnessEvidence,
        recorded_at_ms: u64,
    },
    ActorLifecycleObserved {
        document_hash: String,
        owner: StateOwner,
        generation: u64,
        event: ActorLifecycleEvent,
    },
    AgentRestartPerformed {
        document_hash: String,
        owner: StateOwner,
        generation: u64,
    },
    CapabilityProofObserved {
        document_hash: String,
        owner: StateOwner,
        generation: u64,
        capability: String,
    },
    StartingActorTimeoutRecorded {
        document_hash: String,
        pane_id: String,
        generation: u64,
        log_line: String,
    },
    StartingActorTimeoutCleared {
        document_hash: String,
        pane_id: String,
        generation: u64,
    },
    /// Durable ownership miss for a routed session start. This replaces the
    /// former per-document startup-miss JSON marker.
    StartupMissRecorded {
        document_hash: String,
        file: String,
        pane_id: String,
        session_id: String,
        harness: String,
        timestamp: u64,
        origin: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cycle_baseline_id: Option<String>,
    },
    /// Identity-CAS clear for the current startup miss. A delayed clear cannot
    /// erase a newer miss for another pane/session.
    StartupMissCleared {
        document_hash: String,
        pane_id: String,
        session_id: String,
        timestamp: u64,
    },
    RoutePaneObserved {
        document_hash: String,
        pane_id: String,
        actor_generation: u64,
    },
    RouteReadinessObserved {
        document_hash: String,
        actor_generation: u64,
        event: RouteReadinessEvent,
    },
    /// Superseding durable snapshot of one document's detached editor view.
    EditorViewBindingObserved {
        document_hash: String,
        canonical_path: String,
        binding_epoch: u64,
        state: EditorViewBindingState,
    },
    DispatchProofObserved {
        document_hash: String,
        actor_generation: u64,
        proof_id: String,
    },
    ProofMarkerObserved {
        document_hash: String,
        marker: String,
        source: String,
    },
    ProofMarkerDisproved {
        document_hash: String,
        marker: String,
        source: String,
    },
}

impl StateFact {
    pub fn document_hash(&self) -> &str {
        match self {
            Self::PreflightStarted { document_hash, .. }
            | Self::TurnIntentCheckpointed { document_hash, .. }
            | Self::RealtimeSteeringObserved { document_hash, .. }
            | Self::BaselineSaved { document_hash, .. }
            | Self::DocumentBaselineCheckpointed { document_hash, .. }
            | Self::DocumentBaselineAdvancedFromGit { document_hash, .. }
            | Self::DocumentBaselineCleared { document_hash, .. }
            | Self::UndoCheckpointed { document_hash, .. }
            | Self::UndoCheckpointCleared { document_hash, .. }
            | Self::CrdtRecoveryProjectionCheckpointed { document_hash, .. }
            | Self::CrdtRecoveryProjectionCleared { document_hash, .. }
            | Self::EditorOpCaptureCheckpointed { document_hash, .. }
            | Self::EditorOpCaptureCleared { document_hash, .. }
            | Self::FileWatchChangeObserved { document_hash, .. }
            | Self::DocumentDiskWriteObserved { document_hash, .. }
            | Self::DocumentAuthorityObserved { document_hash, .. }
            | Self::DocumentSessionIdentityObserved { document_hash, .. }
            | Self::DocumentWriteDeferred { document_hash, .. }
            | Self::DocumentWriteConverged { document_hash, .. }
            | Self::DocumentWriteLineageRetired { document_hash, .. }
            | Self::DocumentCompactProjectionRetained { document_hash, .. }
            | Self::DocumentCompactProjectionSettled { document_hash, .. }
            | Self::DocumentCompactProjectionSuperseded { document_hash, .. }
            | Self::DocumentCompactProjectionTimedOut { document_hash, .. }
            | Self::QueueHeadSelected { document_hash, .. }
            | Self::QueueHeadDeferred { document_hash, .. }
            | Self::QueueHeadCompleted { document_hash, .. }
            | Self::QueueWorklistProjected { document_hash, .. }
            | Self::QueueContextClearStarted { document_hash, .. }
            | Self::QueueContextClearSettled { document_hash, .. }
            | Self::QueueContextClearDeferred { document_hash, .. }
            | Self::QueueDrainStallContinuationRecorded { document_hash, .. }
            | Self::QueueDrainStallContinuationCleared { document_hash, .. }
            | Self::ResponseCaptured { document_hash, .. }
            | Self::CloseoutOwnerClaimed { document_hash, .. }
            | Self::CloseoutOwnerReleased { document_hash, .. }
            | Self::CapturedResponseRetired { document_hash, .. }
            | Self::CapturedResponseReactivated { document_hash, .. }
            | Self::ResponseDraftCheckpointed { document_hash, .. }
            | Self::ResponseDraftCleared { document_hash, .. }
            | Self::ResponseReplayObserved { document_hash, .. }
            | Self::WriteApplied { document_hash, .. }
            | Self::ResponseCellAdded { document_hash, .. }
            | Self::CommitObserved { document_hash, .. }
            | Self::SessionCheckPassed { document_hash, .. }
            | Self::CycleAbandoned { document_hash, .. }
            | Self::FalseStaleCaptureReactivated { document_hash, .. }
            | Self::DocumentCellMergeConflictObserved { document_hash, .. }
            | Self::LegacyMergeConflictCarriedForward { document_hash, .. }
            | Self::OwnerGenerationChanged { document_hash, .. }
            | Self::EditorPatchQueued { document_hash, .. }
            | Self::EditorPatchApplied { document_hash, .. }
            | Self::EditorPatchRejected { document_hash, .. }
            | Self::VisibleWriteCommitCandidateObserved { document_hash, .. }
            | Self::VisibleWriteCommitCandidateRetired { document_hash, .. }
            | Self::VisibleWriteMaterializedCarryForwardObserved { document_hash, .. }
            | Self::IpcProofInsufficient { document_hash, .. }
            | Self::EditorPatchRetryRequested { document_hash, .. }
            | Self::ForceDiskFallbackRecorded { document_hash, .. }
            | Self::TerminalCloseoutProofRecorded { document_hash, .. }
            | Self::CloseoutRecoveryEvidenceRecorded { document_hash, .. }
            | Self::ActorLifecycleObserved { document_hash, .. }
            | Self::AgentRestartPerformed { document_hash, .. }
            | Self::CapabilityProofObserved { document_hash, .. }
            | Self::StartingActorTimeoutRecorded { document_hash, .. }
            | Self::StartingActorTimeoutCleared { document_hash, .. }
            | Self::StartupMissRecorded { document_hash, .. }
            | Self::StartupMissCleared { document_hash, .. }
            | Self::RoutePaneObserved { document_hash, .. }
            | Self::RouteReadinessObserved { document_hash, .. }
            | Self::EditorViewBindingObserved { document_hash, .. }
            | Self::DispatchProofObserved { document_hash, .. }
            | Self::RouteSubmitStarted { document_hash, .. }
            | Self::RouteSubmitSettled { document_hash, .. }
            | Self::RouteSubmitBlocked { document_hash, .. }
            | Self::ProofMarkerObserved { document_hash, .. }
            | Self::ProofMarkerDisproved { document_hash, .. }
            | Self::SupervisorHosting { document_hash, .. }
            | Self::SupervisorRecycleRequested { document_hash, .. }
            | Self::SupervisorRecycleStarted { document_hash, .. }
            | Self::SupervisorRecycleSettled { document_hash, .. } => document_hash,
        }
    }

    pub fn domain(&self) -> StateDomain {
        match self {
            Self::PreflightStarted { .. }
            | Self::TurnIntentCheckpointed { .. }
            | Self::RealtimeSteeringObserved { .. }
            | Self::ResponseCaptured { .. }
            | Self::CloseoutOwnerClaimed { .. }
            | Self::CloseoutOwnerReleased { .. }
            | Self::CapturedResponseRetired { .. }
            | Self::CapturedResponseReactivated { .. }
            | Self::ResponseDraftCheckpointed { .. }
            | Self::ResponseDraftCleared { .. }
            | Self::ResponseReplayObserved { .. }
            | Self::WriteApplied { .. }
            | Self::ResponseCellAdded { .. }
            | Self::CommitObserved { .. }
            | Self::SessionCheckPassed { .. }
            | Self::CycleAbandoned { .. }
            | Self::FalseStaleCaptureReactivated { .. }
            | Self::DocumentCellMergeConflictObserved { .. }
            | Self::LegacyMergeConflictCarriedForward { .. } => StateDomain::Closeout,
            Self::BaselineSaved { .. }
            | Self::DocumentBaselineCheckpointed { .. }
            | Self::DocumentBaselineAdvancedFromGit { .. }
            | Self::DocumentBaselineCleared { .. }
            | Self::UndoCheckpointed { .. }
            | Self::UndoCheckpointCleared { .. }
            | Self::CrdtRecoveryProjectionCheckpointed { .. }
            | Self::CrdtRecoveryProjectionCleared { .. }
            | Self::EditorOpCaptureCheckpointed { .. }
            | Self::EditorOpCaptureCleared { .. }
            | Self::FileWatchChangeObserved { .. }
            | Self::DocumentDiskWriteObserved { .. }
            | Self::DocumentAuthorityObserved { .. }
            | Self::DocumentSessionIdentityObserved { .. }
            | Self::DocumentWriteDeferred { .. }
            | Self::DocumentWriteConverged { .. }
            | Self::DocumentWriteLineageRetired { .. }
            | Self::DocumentCompactProjectionRetained { .. }
            | Self::DocumentCompactProjectionSettled { .. }
            | Self::DocumentCompactProjectionSuperseded { .. }
            | Self::DocumentCompactProjectionTimedOut { .. } => StateDomain::Document,
            Self::QueueHeadSelected { .. }
            | Self::QueueHeadDeferred { .. }
            | Self::QueueHeadCompleted { .. }
            | Self::QueueWorklistProjected { .. }
            | Self::QueueContextClearStarted { .. }
            | Self::QueueContextClearSettled { .. }
            | Self::QueueContextClearDeferred { .. }
            | Self::QueueDrainStallContinuationRecorded { .. }
            | Self::QueueDrainStallContinuationCleared { .. } => StateDomain::Queue,
            Self::EditorPatchQueued { .. }
            | Self::EditorPatchApplied { .. }
            | Self::EditorPatchRejected { .. }
            | Self::VisibleWriteCommitCandidateObserved { .. }
            | Self::VisibleWriteCommitCandidateRetired { .. }
            | Self::VisibleWriteMaterializedCarryForwardObserved { .. }
            | Self::IpcProofInsufficient { .. }
            | Self::EditorPatchRetryRequested { .. }
            | Self::ForceDiskFallbackRecorded { .. } => StateDomain::Transport,
            Self::OwnerGenerationChanged { .. }
            | Self::ActorLifecycleObserved { .. }
            | Self::AgentRestartPerformed { .. }
            | Self::CapabilityProofObserved { .. }
            | Self::SupervisorHosting { .. }
            | Self::SupervisorRecycleRequested { .. }
            | Self::SupervisorRecycleStarted { .. }
            | Self::SupervisorRecycleSettled { .. }
            | Self::StartupMissRecorded { .. }
            | Self::StartupMissCleared { .. } => StateDomain::Supervisor,
            Self::StartingActorTimeoutRecorded { .. }
            | Self::StartingActorTimeoutCleared { .. }
            | Self::RoutePaneObserved { .. }
            | Self::RouteReadinessObserved { .. }
            | Self::DispatchProofObserved { .. }
            | Self::RouteSubmitStarted { .. }
            | Self::RouteSubmitSettled { .. }
            | Self::RouteSubmitBlocked { .. } => StateDomain::Route,
            Self::EditorViewBindingObserved { .. } => StateDomain::EditorView,
            Self::ProofMarkerObserved { .. }
            | Self::ProofMarkerDisproved { .. }
            | Self::TerminalCloseoutProofRecorded { .. }
            | Self::CloseoutRecoveryEvidenceRecorded { .. } => StateDomain::Proof,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::PreflightStarted { .. } => "preflight_started",
            Self::TurnIntentCheckpointed { .. } => "turn_intent_checkpointed",
            Self::RealtimeSteeringObserved { .. } => "realtime_steering_observed",
            Self::BaselineSaved { .. } => "baseline_saved",
            Self::DocumentBaselineCheckpointed { .. } => "document_baseline_checkpointed",
            Self::DocumentBaselineAdvancedFromGit { .. } => "document_baseline_advanced_from_git",
            Self::DocumentBaselineCleared { .. } => "document_baseline_cleared",
            Self::UndoCheckpointed { .. } => "undo_checkpointed",
            Self::UndoCheckpointCleared { .. } => "undo_checkpoint_cleared",
            Self::CrdtRecoveryProjectionCheckpointed { .. } => {
                "crdt_recovery_projection_checkpointed"
            }
            Self::CrdtRecoveryProjectionCleared { .. } => "crdt_recovery_projection_cleared",
            Self::EditorOpCaptureCheckpointed { .. } => "editor_op_capture_checkpointed",
            Self::EditorOpCaptureCleared { .. } => "editor_op_capture_cleared",
            Self::FileWatchChangeObserved { .. } => "file_watch_change_observed",
            Self::DocumentDiskWriteObserved { .. } => "document_disk_write_observed",
            Self::DocumentAuthorityObserved { .. } => "document_authority_observed",
            Self::DocumentSessionIdentityObserved { .. } => "document_session_identity_observed",
            Self::DocumentWriteDeferred { .. } => "document_write_deferred",
            Self::DocumentWriteConverged { .. } => "document_write_converged",
            Self::DocumentWriteLineageRetired { .. } => "document_write_lineage_retired",
            Self::DocumentCompactProjectionRetained { .. } => {
                "document_compact_projection_retained"
            }
            Self::DocumentCompactProjectionSettled { .. } => "document_compact_projection_settled",
            Self::DocumentCompactProjectionSuperseded { .. } => {
                "document_compact_projection_superseded"
            }
            Self::DocumentCompactProjectionTimedOut { .. } => {
                "document_compact_projection_timed_out"
            }
            Self::QueueHeadSelected { .. } => "queue_head_selected",
            Self::QueueHeadDeferred { .. } => "queue_head_deferred",
            Self::QueueHeadCompleted { .. } => "queue_head_completed",
            Self::QueueWorklistProjected { .. } => "queue_worklist_projected",
            Self::QueueContextClearStarted { .. } => "queue_context_clear_started",
            Self::QueueContextClearSettled { .. } => "queue_context_clear_settled",
            Self::QueueContextClearDeferred { .. } => "queue_context_clear_deferred",
            Self::QueueDrainStallContinuationRecorded { .. } => {
                "queue_drain_stall_continuation_recorded"
            }
            Self::QueueDrainStallContinuationCleared { .. } => {
                "queue_drain_stall_continuation_cleared"
            }
            Self::SupervisorHosting { .. } => "supervisor_hosting",
            Self::ResponseCaptured { .. } => "response_captured",
            Self::CloseoutOwnerClaimed { .. } => "closeout_owner_claimed",
            Self::CloseoutOwnerReleased { .. } => "closeout_owner_released",
            Self::CapturedResponseRetired { .. } => "captured_response_retired",
            Self::CapturedResponseReactivated { .. } => "captured_response_reactivated",
            Self::ResponseDraftCheckpointed { .. } => "response_draft_checkpointed",
            Self::ResponseDraftCleared { .. } => "response_draft_cleared",
            Self::ResponseReplayObserved { .. } => "response_replay_observed",
            Self::WriteApplied { .. } => "write_applied",
            Self::ResponseCellAdded { .. } => "response_cell_added",
            Self::CommitObserved { .. } => "commit_observed",
            Self::SessionCheckPassed { .. } => "session_check_passed",
            Self::CycleAbandoned { .. } => "cycle_abandoned",
            Self::FalseStaleCaptureReactivated { .. } => "false_stale_capture_reactivated",
            Self::DocumentCellMergeConflictObserved { .. } => {
                "document_cell_merge_conflict_observed"
            }
            Self::LegacyMergeConflictCarriedForward { .. } => {
                "document_cell_merge_ack_carried_forward"
            }
            Self::OwnerGenerationChanged { .. } => "owner_generation_changed",
            Self::EditorPatchQueued { .. } => "editor_patch_queued",
            Self::EditorPatchApplied { .. } => "editor_patch_applied",
            Self::EditorPatchRejected { .. } => "editor_patch_rejected",
            Self::VisibleWriteCommitCandidateObserved { .. } => {
                "visible_write_commit_candidate_observed"
            }
            Self::VisibleWriteCommitCandidateRetired { .. } => {
                "visible_write_commit_candidate_retired"
            }
            Self::VisibleWriteMaterializedCarryForwardObserved { .. } => {
                "visible_write_materialized_carry_forward_observed"
            }
            Self::IpcProofInsufficient { .. } => "ipc_proof_insufficient",
            Self::EditorPatchRetryRequested { .. } => "editor_patch_retry_requested",
            Self::ForceDiskFallbackRecorded { .. } => "force_disk_fallback_recorded",
            Self::TerminalCloseoutProofRecorded { .. } => "terminal_closeout_proof_recorded",
            Self::CloseoutRecoveryEvidenceRecorded { .. } => "closeout_recovery_evidence_recorded",
            Self::ActorLifecycleObserved { .. } => "actor_lifecycle_observed",
            Self::AgentRestartPerformed { .. } => "agent_restart_performed",
            Self::CapabilityProofObserved { .. } => "capability_proof_observed",
            Self::StartingActorTimeoutRecorded { .. } => "starting_actor_timeout_recorded",
            Self::StartingActorTimeoutCleared { .. } => "starting_actor_timeout_cleared",
            Self::StartupMissRecorded { .. } => "startup_miss_recorded",
            Self::StartupMissCleared { .. } => "startup_miss_cleared",
            Self::RoutePaneObserved { .. } => "route_pane_observed",
            Self::RouteReadinessObserved { .. } => "route_readiness_observed",
            Self::EditorViewBindingObserved { .. } => "editor_view_binding_observed",
            Self::DispatchProofObserved { .. } => "dispatch_proof_observed",
            Self::RouteSubmitStarted { .. } => "route_submit_started",
            Self::RouteSubmitSettled { .. } => "route_submit_settled",
            Self::RouteSubmitBlocked { .. } => "route_submit_blocked",
            Self::ProofMarkerObserved { .. } => "proof_marker_observed",
            Self::ProofMarkerDisproved { .. } => "proof_marker_disproved",
            Self::SupervisorRecycleRequested { .. } => "supervisor_recycle_requested",
            Self::SupervisorRecycleStarted { .. } => "supervisor_recycle_started",
            Self::SupervisorRecycleSettled { .. } => "supervisor_recycle_settled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventLedger {
    events: Vec<StateEvent>,
}

impl EventLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, event: StateEvent) {
        self.events.push(event);
    }

    pub fn events(&self) -> &[StateEvent] {
        &self.events
    }

    pub fn project(&self) -> StateBackboneProjection {
        StateBackboneProjection::from_events(self.events())
    }

    /// Return the globally-deduped accepted event stream in append order.
    ///
    /// The ledger is append-only and may carry duplicate `event_id`s (re-emits,
    /// CRDT/supervisor replays). The projection's `seen_event_ids` absorbs those
    /// during a global fold; this helper exposes the same deduped subsequence so
    /// per-document epoch counts and bounded replay stay consistent with
    /// [`StateBackboneProjection::from_events`].
    pub fn accepted_events(&self) -> Vec<&StateEvent> {
        let mut seen = BTreeSet::new();
        self.events
            .iter()
            .filter(|event| seen.insert(event.event_id.clone()))
            .collect()
    }

    /// Monotonic per-document epoch = number of accepted (deduped) events that
    /// target `document_hash`. A re-emit does not bump the epoch (idempotent ⇒
    /// no-op delta). This is the `lazily-spec` `epoch` for the document's state
    /// graph (`#lazilystatesync2`).
    pub fn document_epoch(&self, document_hash: &str) -> u64 {
        self.accepted_events()
            .iter()
            .filter(|event| event.document_hash() == document_hash)
            .count() as u64
    }

    /// The document's current hosting epoch (`#xdocsuper3`), or `None` when the
    /// document has no `SupervisorHosting` fact yet. Live queue-fact producers
    /// (supervisor host loop / FFI) call this and stamp the returned value onto
    /// new `QueueHead*` facts so a later host/switch makes them stale.
    pub fn document_hosting_epoch(&self, document_hash: &str) -> Option<u64> {
        self.project_document(document_hash)
            .and_then(|projection| projection.hosting_epoch())
    }

    /// Project the current state for a single document from the deduped event
    /// stream. Returns `None` when no accepted event targets the document.
    pub fn project_document(&self, document_hash: &str) -> Option<DocumentStateProjection> {
        let accepted: Vec<&StateEvent> = self
            .accepted_events()
            .into_iter()
            .filter(|event| event.document_hash() == document_hash)
            .collect();
        if accepted.is_empty() {
            return None;
        }
        let mut projection = DocumentStateProjection::new(document_hash);
        for event in accepted {
            projection.apply_fact(&event.fact);
        }
        Some(projection)
    }

    /// Project the document state as it stood after the first `epoch` accepted
    /// events for that document were applied. Used to derive deltas since a
    /// caller's `last_epoch` (`#lazilystatesync2`). `epoch` is clamped to the
    /// current document epoch.
    pub fn project_document_at_epoch(
        &self,
        document_hash: &str,
        epoch: u64,
    ) -> DocumentStateProjection {
        let mut projection = DocumentStateProjection::new(document_hash);
        let mut accepted_for_doc: u64 = 0;
        for event in self.accepted_events() {
            if event.document_hash() != document_hash {
                continue;
            }
            if accepted_for_doc >= epoch {
                break;
            }
            projection.apply_fact(&event.fact);
            accepted_for_doc += 1;
        }
        projection
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StateBackboneProjection {
    pub documents: BTreeMap<String, DocumentStateProjection>,
    #[serde(skip)]
    seen_event_ids: BTreeSet<String>,
}

impl StateBackboneProjection {
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a StateEvent>) -> Self {
        let mut projection = Self::default();
        for event in events {
            projection.apply(event);
        }
        projection
    }

    pub fn document(&self, document_hash: &str) -> Option<&DocumentStateProjection> {
        self.documents.get(document_hash)
    }

    pub fn project_supervisor_recycle(&self) -> SupervisorRecycleProjection {
        self.document(PROJECT_SUPERVISOR_DOCUMENT_HASH)
            .map(|document| document.supervisor.recycle.clone())
            .unwrap_or_default()
    }

    /// Latest durable detached-view fact for every document, including
    /// `Released` receipts needed to fence stale lifecycle effects.
    pub fn editor_view_bindings(&self) -> BTreeMap<String, EditorViewBindingProjection> {
        self.documents
            .iter()
            .filter_map(|(document_hash, document)| {
                document
                    .editor_view_binding
                    .clone()
                    .map(|binding| (document_hash.clone(), binding))
            })
            .collect()
    }

    /// Bindings that must be excluded from main layout publication during
    /// startup hydration and live operation.
    pub fn active_editor_view_bindings(&self) -> BTreeMap<String, EditorViewBindingProjection> {
        self.editor_view_bindings()
            .into_iter()
            .filter(|(_, binding)| binding.excludes_from_main())
            .collect()
    }

    pub fn apply(&mut self, event: &StateEvent) {
        if !self.seen_event_ids.insert(event.event_id.clone()) {
            return;
        }
        self.apply_durable_unique(event);
    }

    /// Apply an event whose identity was already deduplicated by a durable
    /// ingress boundary.
    ///
    /// The project controller's SQLite `state_events.event_id` uniqueness
    /// constraint is the durable authority for event identity. Retaining those
    /// same ids forever in the long-lived controller projection made memory
    /// usage proportional to process age (GH #141). Controller hydration and
    /// live append use this entry point after SQLite has proved uniqueness;
    /// standalone in-memory ledgers continue to use [`Self::apply`] and retain
    /// their own deduplication semantics.
    pub fn apply_durable_unique(&mut self, event: &StateEvent) {
        let document = self
            .documents
            .entry(event.document_hash().to_string())
            .or_insert_with(|| DocumentStateProjection::new(event.document_hash()));
        document.apply(&event.fact);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentStateProjection {
    pub document_hash: String,
    pub document: DocumentProjection,
    pub queue: QueueProjection,
    pub closeout: CloseoutProjection,
    pub transport: TransportProjection,
    pub visible_write: VisibleWriteProjection,
    pub supervisor: SupervisorProjection,
    pub route: RouteProjection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_view_binding: Option<EditorViewBindingProjection>,
    pub proof: ProofProjection,
    /// Pane→document host binding for this document (`#xdocsuper1`/`#xdocsuper3`).
    /// Tracks which `pane_session` currently hosts the document and the hosting
    /// epoch that gates the queue overlay. `None` until the first
    /// `SupervisorHosting` fact is observed (legacy/un-hosted documents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosting: Option<SupervisorHostingProjection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_stale_events: Vec<RejectedStaleEvent>,
}

/// Reactive proof that a submitted turn effect entered a document cycle after
/// the caller's pre-dispatch projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAdmissionProjection {
    pub cycle_id: String,
    pub phase: CyclePhase,
}

impl DocumentStateProjection {
    /// Project the document cycle created after `baseline_cycle_id`.
    ///
    /// A submitter captures the baseline before publishing its effect, then
    /// awaits this derived projection through the Project Controller's
    /// state-change condition variable. A terminal phase still proves
    /// admission: a fast harness may finish the whole cycle before the caller
    /// wakes.
    pub fn turn_admission_after(
        &self,
        baseline_cycle_id: Option<&str>,
    ) -> Option<TurnAdmissionProjection> {
        let cycle_id = self.closeout.cycle_id.as_deref()?;
        if baseline_cycle_id == Some(cycle_id) {
            return None;
        }
        Some(TurnAdmissionProjection {
            cycle_id: cycle_id.to_string(),
            phase: self.closeout.phase?,
        })
    }

    /// Return the durable document-write effect that still owns the current
    /// captured response, if any.
    ///
    /// The effect target and the content-bearing capture already provide the
    /// correlation needed here. Keeping that relationship in the live Lazily
    /// projection avoids a second capture journal or a recovery-time SQLite
    /// scan.
    /// Whether `intent`'s target is already the observed authority content.
    ///
    /// Convergence is **derived**, not remembered. `DocumentWriteConverged` is an
    /// event some code path has to emit, and a path that commits without emitting it
    /// leaves the journal entry alive forever — observed 2026-07-25, where a cycle
    /// committed successfully (disk == live == HEAD) yet the retained entry survived
    /// and blocked *every* subsequent cycle for the document, while `doctor`,
    /// `session-check`, and `repair` all reported clean.
    ///
    /// Comparing the intent's `target_hash` against the authority's observed
    /// `content_hash` answers the same question from state that already exists, so a
    /// missed emission self-heals on the next read instead of wedging permanently.
    /// The durable journal prune stays an effect gated on this signal
    /// (`#lzdurablesink`) — this is the fact, not the sink write.
    ///
    /// Equality here means the authority literally holds the target content, which is
    /// exactly what "the write landed" means, so treating it as converged cannot
    /// discard a response that is not actually present.
    pub fn write_intent_converged(&self, intent: &DocumentWriteIntentProjection) -> bool {
        self.document
            .latest_authority
            .as_ref()
            .and_then(|authority| authority.content_hash.as_deref())
            .is_some_and(|observed| observed == intent.target_hash)
    }

    /// Whether the terminal closeout proof settles the current captured response.
    ///
    /// A successful closeout can be followed immediately by queue maintenance or
    /// editor reconciliation, so the live authority hash may legitimately advance
    /// beyond an older retained write target before its convergence event prunes
    /// the journal. The terminal proof is stronger evidence for response ownership:
    /// it identifies this exact capture and response, and proves file/snapshot/HEAD
    /// agreement. Once that proof exists, no older document-write effect can still
    /// own the captured response.
    fn captured_response_terminally_proven(&self, capture: &CapturedResponseProjection) -> bool {
        self.proof
            .terminal_closeouts
            .get(&capture.cycle_id)
            .is_some_and(|proof| {
                proof.capture_id.as_deref() == Some(capture.capture_id.as_str())
                    && proof.response_sha256.as_deref() == Some(capture.response_sha256.as_str())
                    // `commit_already_current` records `did_commit=false`: Git
                    // created no commit because the exact response was already
                    // materialized in HEAD. That proof still settles response
                    // ownership; otherwise a later queue-only target appears
                    // to own the older response merely because it contains it.
                    && (proof.did_commit || proof.response_materialized_in_head)
                    && proof.state_snapshot_hash_matches
                    && proof.snapshot_hash == proof.head_hash
                    && (proof.file_hash == proof.snapshot_hash
                        || proof.response_materialized_in_head)
            })
    }

    /// Return the captured response that may still project queue strikes.
    ///
    /// Queue strike projection belongs to the capture's exact closeout cycle. A
    /// response may be captured after the supervisor prematurely abandoned that
    /// cycle; if the write path still materializes it, the same-cycle capture must
    /// retain its answered-head effect so closeout cannot commit a response while
    /// leaving its queue prompt runnable (GH #313). A committed capture remains
    /// durable for audit and recovery, but no longer owns queue text typed after
    /// that cycle committed. A later admission clears the old capture, so the
    /// abandoned-cycle allowance cannot cross into a new turn.
    pub fn active_captured_response_for_queue_strike(&self) -> Option<&CapturedResponseProjection> {
        let capture = self.closeout.captured_response.as_ref()?;
        (self
            .closeout
            .phase
            .is_some_and(|phase| phase.is_open() || phase == CyclePhase::Abandoned)
            && self.closeout.cycle_id.as_deref() == Some(capture.cycle_id.as_str())
            && !self.captured_response_terminally_proven(capture))
        .then_some(capture)
    }

    /// Whether `intent` merely builds on a response its capture's cycle already
    /// committed (GH #131, `#retainedcommittedbody`).
    ///
    /// A deferred write pins `closeout.captured_response` as its continuation,
    /// so a tracked-work-only write issued AFTER the response committed (a
    /// `write --done <id> --pending-only --commit` repair) pinned the committed
    /// capture too — and its target contains the response body for the plain
    /// reason that the document already did. While its editor delivery stayed
    /// unconverged, that intent read as "a retained document-write effect still
    /// owns the prior captured response", so every new preflight was refused,
    /// even though the response was in HEAD and nothing this intent could
    /// deliver would add it.
    ///
    /// Ownership belongs to the transition that INTRODUCES the response: an
    /// intent whose own base already materializes it, for a capture whose cycle
    /// is committed, delivers only its own (tracked-work) delta. Conservative on
    /// both halves: an intent with no recorded base, or a cycle that is not
    /// committed, keeps the old reading. A response-bearing intent earlier in
    /// the journal (whose base lacks the body) still owns it, so the race in
    /// which a cycle crossed `committed` before its response was delivered keeps
    /// blocking exactly as before.
    fn intent_builds_on_committed_response(
        &self,
        intent: &DocumentWriteIntentProjection,
        capture: &CapturedResponseProjection,
    ) -> bool {
        self.closeout.cycle_id.as_deref() == Some(capture.cycle_id.as_str())
            && self.closeout.phase == Some(CyclePhase::Committed)
            && intent.expected_content.as_deref().is_some_and(|base| {
                agent_doc_turn::response_replay::response_materialized_in_content(
                    &capture.response_body,
                    base,
                )
            })
    }

    pub fn retained_captured_response_write(&self) -> Option<&DocumentWriteIntentProjection> {
        let retains_capture = |pending: &&DocumentWriteIntentProjection| {
            pending
                .continuation
                .as_ref()
                .or(self.closeout.captured_response.as_ref())
                .is_some_and(|capture| {
                    !self.captured_response_terminally_proven(capture)
                        && agent_doc_turn::response_replay::response_materialized_in_content(
                            &capture.response_body,
                            &pending.target_content,
                        )
                        && !self.intent_builds_on_committed_response(pending, capture)
                        && !self.write_intent_converged(pending)
                })
        };

        self.document
            .pending_write_journal
            .iter()
            .find(retains_capture)
            .or_else(|| self.document.pending_write.as_ref().filter(retains_capture))
    }

    /// Construct an empty projection for `document_hash`. Public so the wire
    /// delta derivation (`state_wire`) can build the cold/empty projection used
    /// when a document has no accepted events yet (`#lazilystatesync2`).
    pub fn new(document_hash: &str) -> Self {
        Self {
            document_hash: document_hash.to_string(),
            document: DocumentProjection::default(),
            queue: QueueProjection::default(),
            closeout: CloseoutProjection::default(),
            transport: TransportProjection::default(),
            visible_write: VisibleWriteProjection::default(),
            supervisor: SupervisorProjection::default(),
            route: RouteProjection::default(),
            editor_view_binding: None,
            proof: ProofProjection::default(),
            hosting: None,
            rejected_stale_events: Vec::new(),
        }
    }

    pub fn projection_summary(&self) -> ProjectionSummary {
        ProjectionSummary::from_document(self)
    }

    /// The document's current hosting epoch (`#xdocsuper3`), or `None` when no
    /// `SupervisorHosting` fact has been observed yet. Producers stamp new queue
    /// facts with this value so a later host/switch makes them stale.
    pub fn hosting_epoch(&self) -> Option<u64> {
        self.hosting.as_ref().map(|hosting| hosting.hosting_epoch)
    }

    pub fn applied_visible_write_candidate(
        &self,
        commit_candidate_hash: &str,
    ) -> Option<&VisibleWriteCommitCandidateProjection> {
        self.visible_write
            .applied_candidate(&self.transport, commit_candidate_hash)
    }

    pub fn applied_visible_write_candidate_for_patch(
        &self,
        patch_id: &str,
    ) -> Option<&VisibleWriteCommitCandidateProjection> {
        self.visible_write
            .applied_candidate_for_patch(&self.transport, patch_id)
    }

    /// Candidates the document's latest converged write has superseded
    /// (`#visiblecandidateretention`). A pure function of the projection, so a
    /// writer can re-derive it after any fact and an already-recorded
    /// retirement is simply absent from the answer.
    pub fn superseded_visible_write_candidates(
        &self,
        content_hash: impl FnMut(&VisibleWriteCommitCandidateProjection) -> Option<String>,
    ) -> Vec<VisibleWriteCommitCandidateRetirement> {
        let Some(converged) = self.document.latest_converged_write.as_ref() else {
            return Vec::new();
        };
        self.visible_write.superseded_commit_candidates(
            &self.transport,
            &converged.target_hash,
            content_hash,
        )
    }

    pub fn materialized_visible_write_carry_forward(
        &self,
        commit_candidate_hash: &str,
        file_content_hash: &str,
        live_buffer_hash: &str,
    ) -> Option<&VisibleWriteMaterializedCarryForwardProjection> {
        self.visible_write.materialized_carry_forward(
            commit_candidate_hash,
            file_content_hash,
            live_buffer_hash,
        )
    }

    /// Apply a single state fact to this document projection. Public so the
    /// wire/delta derivation (`state_wire`) can replay a bounded slice of the
    /// accepted event stream into a fresh projection without going through the
    /// backbone's global dedup map (`#lazilystatesync2`).
    pub fn apply_fact(&mut self, fact: &StateFact) {
        self.apply(fact);
    }

    fn apply(&mut self, fact: &StateFact) {
        match fact {
            StateFact::TurnIntentCheckpointed {
                cycle_id,
                checkpoint_sequence,
                state_sha256,
                state_json,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() != Some(cycle_id)
                    && self.retained_captured_response_write().is_some()
                {
                    // A new preflight checkpoint must not hide the exact
                    // capture owned by a still-pending document-write effect.
                    // Replaying the ledger after a controller restart must
                    // reach the same decision.
                    self.reject_stale(StateDomain::Closeout, StateOwner::DocumentWriter);
                } else {
                    self.closeout.turn_intent_checkpoint = Some(TurnIntentCheckpointProjection {
                        cycle_id: cycle_id.clone(),
                        checkpoint_sequence: *checkpoint_sequence,
                        state_sha256: state_sha256.clone(),
                        state_json: state_json.clone(),
                    });
                }
            }
            StateFact::BaselineSaved {
                cycle_id,
                baseline_hash,
                baseline_path,
                ..
            } => {
                self.document.latest_baseline = Some(BaselineProjection {
                    cycle_id: cycle_id.clone(),
                    baseline_hash: baseline_hash.clone(),
                    baseline_path: baseline_path.clone(),
                });
            }
            StateFact::DocumentBaselineCheckpointed {
                generation,
                content_hash,
                content,
                ..
            } => {
                self.document.merge_baseline_generation = *generation;
                self.document.merge_baseline = Some(DocumentBaselineProjection {
                    generation: *generation,
                    content_hash: content_hash.clone(),
                    content: content.clone(),
                });
            }
            StateFact::DocumentBaselineAdvancedFromGit {
                expected_generation,
                expected_content_hash,
                content_hash,
                content,
                ..
            } => {
                if self
                    .document
                    .merge_baseline_matches(*expected_generation, expected_content_hash.as_deref())
                {
                    let generation = expected_generation.saturating_add(1);
                    self.document.merge_baseline_generation = generation;
                    self.document.merge_baseline = Some(DocumentBaselineProjection {
                        generation,
                        content_hash: content_hash.clone(),
                        content: content.clone(),
                    });
                }
            }
            StateFact::DocumentBaselineCleared { generation, .. } => {
                self.document.merge_baseline_generation = *generation;
                self.document.merge_baseline = None;
            }
            StateFact::UndoCheckpointed {
                generation,
                content_hash,
                content,
                ..
            } => {
                self.document.undo_checkpoint_generation = *generation;
                self.document.undo_checkpoint = Some(DocumentBaselineProjection {
                    generation: *generation,
                    content_hash: content_hash.clone(),
                    content: content.clone(),
                });
            }
            StateFact::UndoCheckpointCleared { generation, .. } => {
                self.document.undo_checkpoint_generation = *generation;
                self.document.undo_checkpoint = None;
            }
            StateFact::CrdtRecoveryProjectionCheckpointed {
                generation,
                projection_sha256,
                projection_base64,
                lineage,
                ..
            } => {
                self.document.crdt_recovery_projection_generation = *generation;
                self.document.crdt_recovery_projection = Some(CrdtRecoveryProjection {
                    generation: *generation,
                    projection_sha256: projection_sha256.clone(),
                    projection_base64: projection_base64.clone(),
                    lineage: lineage.clone(),
                });
            }
            StateFact::CrdtRecoveryProjectionCleared { generation, .. } => {
                self.document.crdt_recovery_projection_generation = *generation;
                self.document.crdt_recovery_projection = None;
            }
            StateFact::EditorOpCaptureCheckpointed {
                epoch,
                canonical_path,
                base_hash,
                ops_json,
                updated_ms,
                tip_hash,
                ..
            } => {
                if *epoch >= self.document.editor_op_capture_generation {
                    self.document.editor_op_capture_generation = *epoch;
                    let capture = EditorOpCaptureProjection {
                        epoch: *epoch,
                        canonical_path: canonical_path.clone(),
                        base_hash: base_hash.clone(),
                        ops_json: ops_json.clone(),
                        updated_ms: *updated_ms,
                        tip_hash: tip_hash.clone(),
                    };
                    self.document.last_editor_op_capture = Some(capture.clone());
                    self.document.editor_op_capture = Some(capture);
                } else {
                    self.reject_stale(StateDomain::Document, StateOwner::DocumentWriter);
                }
            }
            StateFact::EditorOpCaptureCleared { epoch, .. } => {
                if *epoch >= self.document.editor_op_capture_generation {
                    self.document.editor_op_capture_generation = *epoch;
                    self.document.editor_op_capture = None;
                } else {
                    self.reject_stale(StateDomain::Document, StateOwner::DocumentWriter);
                }
            }
            StateFact::FileWatchChangeObserved {
                path,
                watch_generation,
                content_hash,
                ..
            } => {
                self.document.latest_file_watch_change = Some(FileWatchChangeProjection {
                    path: path.clone(),
                    watch_generation: *watch_generation,
                    content_hash: content_hash.clone(),
                });
            }
            StateFact::DocumentDiskWriteObserved {
                generation,
                content_len,
                content_hash,
                write_id,
                actor,
                ..
            } => {
                let accept = self
                    .document
                    .latest_disk_write
                    .as_ref()
                    .is_none_or(|current| *generation > current.generation);
                if accept {
                    self.document.latest_disk_write = Some(DocumentDiskWriteProjection {
                        generation: *generation,
                        content_len: *content_len,
                        content_hash: content_hash.clone(),
                        write_id: write_id.clone(),
                        actor: actor.clone(),
                    });
                } else {
                    self.reject_stale(StateDomain::Document, StateOwner::DocumentWriter);
                }
                if self
                    .closeout
                    .response_cell
                    .as_ref()
                    .is_some_and(|cell| cell.content_hash.eq_ignore_ascii_case(content_hash))
                {
                    self.closeout
                        .prove_write_through(write_pipeline::DocumentWritePhase::DiskProjected);
                }
            }
            StateFact::DocumentAuthorityObserved {
                authority,
                authority_epoch,
                source,
                reason,
                content_hash,
                editor_id,
                ..
            } => {
                if !self.document.apply_authority(
                    *authority,
                    *authority_epoch,
                    source,
                    reason,
                    content_hash.as_deref(),
                    editor_id.as_deref(),
                ) {
                    self.reject_stale(StateDomain::Document, StateOwner::DocumentWriter);
                }
            }
            StateFact::DocumentSessionIdentityObserved { .. } => {
                // This fact projects across documents from global ledger order.
                // The per-document projection intentionally has no mutable
                // ownership cell that recycling could reset.
            }
            StateFact::DocumentWriteDeferred {
                intent_id,
                expected_hash,
                expected_content,
                target_hash,
                target_content,
                source,
                reason,
                ..
            } => {
                // Pin the continuation that owns this Base -> Target transition.
                // `closeout.captured_response` is a moving projection: a later
                // cycle may replace or clear it while this write remains retained.
                // Copying it into the intent makes replay reconstruct the exact
                // continuation from the event order without adding a sidecar or a
                // second imperative receipt.
                let continuation = self.closeout.captured_response.clone();
                let pending = DocumentWriteIntentProjection {
                    intent_id: intent_id.clone(),
                    expected_hash: expected_hash.clone(),
                    expected_content: expected_content.clone(),
                    target_hash: target_hash.clone(),
                    target_content: target_content.clone(),
                    source: source.clone(),
                    reason: reason.clone(),
                    continuation,
                    ordinal: self.document.next_write_fact_ordinal(),
                };
                if *reason == DocumentWriteDeferredReason::PendingUserDecisionExternalDiskVsEditor {
                    // External file-cache conflicts and agent-owned response
                    // delivery are independent durable lineages. One must
                    // never replace or clear the other.
                    self.document.pending_external_disk = Some(pending);
                } else {
                    self.document
                        .seed_pending_write_journal_from_legacy_projection();
                    if !self
                        .document
                        .pending_write_journal
                        .iter()
                        .any(|existing| existing.intent_id == pending.intent_id)
                    {
                        self.document.pending_write_journal.push(pending.clone());
                    }
                    self.document.pending_write = Some(pending);
                }
            }
            StateFact::DocumentWriteConverged {
                intent_id,
                target_hash,
                intent_source,
                ..
            } => {
                self.document.latest_converged_write = Some(ConvergedWriteProjection {
                    intent_id: intent_id.clone(),
                    target_hash: target_hash.clone(),
                    source: intent_source.clone(),
                    ordinal: self.document.next_write_fact_ordinal(),
                });
                self.document
                    .seed_pending_write_journal_from_legacy_projection();
                if let Some(index) =
                    self.document
                        .pending_write_journal
                        .iter()
                        .position(|pending| {
                            pending.intent_id == *intent_id && pending.target_hash == *target_hash
                        })
                {
                    // Each newer deferred target is composed from every older
                    // retained agent intent. Convergence of that target settles
                    // the whole included prefix while preserving any later
                    // intent that raced ahead of the ACK.
                    self.document.pending_write_journal.drain(..=index);
                    self.document.pending_write =
                        self.document.pending_write_journal.last().cloned();
                } else if self.document.pending_write.as_ref().is_some_and(|pending| {
                    pending.intent_id == *intent_id && pending.target_hash == *target_hash
                }) {
                    self.document.pending_write = None;
                }
                if self
                    .closeout
                    .response_cell
                    .as_ref()
                    .is_some_and(|cell| cell.content_hash.eq_ignore_ascii_case(target_hash))
                {
                    self.closeout
                        .prove_write_through(write_pipeline::DocumentWritePhase::DiskProjected);
                }
                // An external disk candidate is a replaceable user-decision
                // value: every settlement (accepted, saved over, superseded by
                // the editor, last editor closed) resolves the decision, and
                // the intent id alone names it. Matching the target too left a
                // candidate settled with the *editor's* hash pending forever,
                // and the intent-keyed event id deduplicated every later
                // corrected settlement (`#stopreplaynoopretained`: lazily.md
                // logged 260 `pending_cleared=true` for one 2026-08-05
                // candidate).
                if self
                    .document
                    .pending_external_disk
                    .as_ref()
                    .is_some_and(|pending| pending.intent_id == *intent_id)
                {
                    self.document.pending_external_disk = None;
                }
            }
            StateFact::DocumentWriteLineageRetired { intent_ids, .. } => {
                self.document
                    .seed_pending_write_journal_from_legacy_projection();
                self.document.pending_write_journal.retain(|pending| {
                    !intent_ids
                        .iter()
                        .any(|intent_id| intent_id == &pending.intent_id)
                });
                self.document.pending_write = self.document.pending_write_journal.last().cloned();
            }
            StateFact::DocumentCompactProjectionRetained {
                continuation_id,
                retained_at_ms,
                file,
                live_content,
                committed_content,
                target_component,
                commit,
                ..
            } => {
                self.document.pending_compact_projection =
                    Some(DocumentCompactProjectionContinuation {
                        continuation_id: continuation_id.clone(),
                        retained_at_ms: *retained_at_ms,
                        file: file.clone(),
                        live_content: live_content.clone(),
                        committed_content: committed_content.clone(),
                        target_component: target_component.clone(),
                        commit: *commit,
                    });
            }
            StateFact::DocumentCompactProjectionSettled {
                continuation_id, ..
            }
            | StateFact::DocumentCompactProjectionSuperseded {
                continuation_id, ..
            }
            | StateFact::DocumentCompactProjectionTimedOut {
                continuation_id, ..
            } => {
                if self
                    .document
                    .pending_compact_projection
                    .as_ref()
                    .is_some_and(|pending| pending.continuation_id == *continuation_id)
                {
                    self.document.pending_compact_projection = None;
                }
            }
            StateFact::QueueHeadSelected {
                node_key,
                backlog_id,
                prompt_text,
                drainable,
                hosting_epoch,
                ..
            } => {
                if self.hosting_epoch_current(*hosting_epoch) {
                    self.queue.apply_selected(
                        node_key,
                        backlog_id.as_deref(),
                        prompt_text.as_deref(),
                        *drainable,
                    );
                } else {
                    self.reject_stale(StateDomain::Queue, StateOwner::QueueOrchestrator);
                }
            }
            StateFact::QueueHeadDeferred {
                node_key,
                reason,
                hosting_epoch,
                ..
            } => {
                if self.hosting_epoch_current(*hosting_epoch) {
                    self.queue.apply_deferred(node_key, reason);
                } else {
                    self.reject_stale(StateDomain::Queue, StateOwner::QueueOrchestrator);
                }
            }
            StateFact::QueueHeadCompleted {
                node_key,
                backlog_id,
                hosting_epoch,
                ..
            } => {
                if self.hosting_epoch_current(*hosting_epoch) {
                    self.queue.apply_completed(node_key, backlog_id.as_deref());
                } else {
                    self.reject_stale(StateDomain::Queue, StateOwner::QueueOrchestrator);
                }
            }
            StateFact::QueueWorklistProjected {
                queue_hash,
                entries,
                active,
                hosting_epoch,
                ..
            } => {
                if self.hosting_epoch_current(*hosting_epoch) {
                    self.queue.apply_worklist(queue_hash, entries, *active);
                } else {
                    self.reject_stale(StateDomain::Queue, StateOwner::QueueOrchestrator);
                }
            }
            StateFact::QueueContextClearStarted {
                file,
                target,
                harness,
                command,
                source,
                head_sha256,
                head_bytes,
                clear_epoch,
                marked_secs,
                ..
            } => {
                self.queue.apply_context_clear_event(
                    QueueContextClearEvent::Started,
                    QueueContextClearFields {
                        file,
                        target,
                        harness,
                        command,
                        source: source.as_deref(),
                        head_sha256: head_sha256.as_deref(),
                        head_bytes: *head_bytes,
                    },
                    *clear_epoch,
                    *marked_secs,
                );
            }
            StateFact::QueueContextClearSettled {
                file,
                target,
                harness,
                command,
                source,
                clear_epoch,
                marked_secs,
                retired_reason,
                ..
            } => {
                self.queue.apply_context_clear_settled(
                    QueueContextClearFields {
                        file,
                        target,
                        harness,
                        command,
                        source: source.as_deref(),
                        head_sha256: None,
                        head_bytes: None,
                    },
                    *clear_epoch,
                    *marked_secs,
                    retired_reason.as_deref(),
                );
            }
            StateFact::QueueContextClearDeferred {
                file,
                target,
                harness,
                command,
                source,
                head_sha256,
                head_bytes,
                clear_epoch,
                marked_secs,
                ..
            } => {
                self.queue.apply_context_clear_event(
                    QueueContextClearEvent::Deferred,
                    QueueContextClearFields {
                        file,
                        target,
                        harness,
                        command,
                        source: source.as_deref(),
                        head_sha256: head_sha256.as_deref(),
                        head_bytes: *head_bytes,
                    },
                    *clear_epoch,
                    *marked_secs,
                );
            }
            StateFact::QueueDrainStallContinuationRecorded {
                file,
                cycle_id,
                head_sha256,
                drainable_head_count,
                stall_epoch,
                recorded_secs,
                ..
            } => {
                self.queue.apply_drain_stall_event(
                    QueueDrainStallEvent::Recorded,
                    QueueDrainStallFields {
                        file,
                        cycle_id: Some(cycle_id),
                        head_sha256: head_sha256.as_deref(),
                        drainable_head_count: Some(*drainable_head_count),
                        reason: None,
                    },
                    *stall_epoch,
                    *recorded_secs,
                );
            }
            StateFact::QueueDrainStallContinuationCleared {
                file,
                stall_epoch,
                cleared_secs,
                reason,
                ..
            } => {
                self.queue.apply_drain_stall_event(
                    QueueDrainStallEvent::Cleared,
                    QueueDrainStallFields {
                        file,
                        cycle_id: None,
                        head_sha256: None,
                        drainable_head_count: None,
                        reason: reason.as_deref(),
                    },
                    *stall_epoch,
                    *cleared_secs,
                );
            }
            StateFact::PreflightStarted {
                cycle_id,
                session_id,
                tracked_work_maintenance_required,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() != Some(cycle_id)
                    && self.retained_captured_response_write().is_some()
                {
                    self.reject_stale(StateDomain::Closeout, StateOwner::DocumentWriter);
                } else {
                    self.closeout
                        .apply_cycle_event(cycle_id, CycleEvent::StartPreflight);
                    self.closeout.session_id = session_id.clone();
                    self.closeout.tracked_work_maintenance_required =
                        *tracked_work_maintenance_required;
                }
            }
            StateFact::RealtimeSteeringObserved {
                cycle_id,
                steering,
                content_hash,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id)
                    && self.closeout.phase.is_some_and(CyclePhase::is_open)
                {
                    self.closeout.realtime_steering = steering
                        .clone()
                        .with_observed_content_hash(content_hash.clone());
                }
            }
            StateFact::ResponseCaptured {
                cycle_id,
                file_hash,
                ..
            }
            | StateFact::WriteApplied {
                cycle_id,
                file_hash,
                ..
            } if self
                .closeout
                .is_post_commit_replay(cycle_id, file_hash.as_deref()) =>
            {
                self.reject_stale(StateDomain::Closeout, StateOwner::DocumentWriter);
            }
            StateFact::ResponseCellAdded {
                cycle_id,
                content_hash,
                ..
            } if self
                .closeout
                .is_post_commit_replay(cycle_id, Some(content_hash.as_str())) =>
            {
                self.reject_stale(StateDomain::Closeout, StateOwner::DocumentWriter);
            }
            StateFact::ResponseCaptured {
                cycle_id,
                capture_id,
                response_sha256,
                response_body,
                intent_body,
                mutation_plan_json,
                file_hash,
                snapshot_hash,
                baseline_content,
                ..
            } => {
                self.closeout
                    .apply_cycle_event(cycle_id, CycleEvent::ResponseCaptured);
                self.closeout.write_phase =
                    Some(write_pipeline::DocumentWritePhase::IntentCaptured);
                self.closeout.captured_response_retired_reason = None;
                self.closeout.response_draft = None;
                self.closeout.response_draft_clear_reason =
                    Some("final_response_captured".to_string());
                self.closeout.capture_id = Some(capture_id.clone());
                self.closeout.response_sha256 = Some(response_sha256.clone());
                if file_hash.is_some() {
                    self.closeout.response_file_hash = file_hash.clone();
                }
                if snapshot_hash.is_some() {
                    self.closeout.response_snapshot_hash = snapshot_hash.clone();
                }
                if let Some(response_body) = response_body {
                    // `#compactcapturefence`: a compact continuation is a
                    // generation-specific publication target. A later final
                    // response capture supersedes that generation unless the
                    // retained live target already materializes the exact
                    // response. Keeping the older continuation eligible lets a
                    // delayed editor ACK publish it after the newer response and
                    // erase that response from both live content and HEAD.
                    //
                    // The ResponseCaptured fact is itself durable supersession
                    // evidence, so clearing the computed continuation is the
                    // reducer-side equivalent of cancelling an unpublished temp
                    // file. An already-running effect still has the document
                    // compare-and-swap fence and the newer response replay wins
                    // the serialized controller effect order.
                    let superseded_compact_target = self
                        .document
                        .pending_compact_projection
                        .as_ref()
                        .filter(|pending| {
                            !agent_doc_turn::response_replay::response_materialized_in_content(
                                response_body,
                                &pending.live_content,
                            )
                        })
                        .map(|pending| pending.live_content.clone());
                    if let Some(superseded_compact_target) = superseded_compact_target {
                        self.document.pending_compact_projection = None;
                        // A retained compact is paired with the deferred
                        // authority write that attempted to publish its exact
                        // live target. Cancelling only the continuation leaves
                        // that older generation as `editor_projection_pending`,
                        // so preflight keeps refusing the newer captured
                        // response even though the compact can no longer run.
                        // Retire exact-target intents as part of the same pure
                        // supersession transition. Any later/composed write has
                        // different content (including this response) and
                        // remains in the journal.
                        self.document
                            .seed_pending_write_journal_from_legacy_projection();
                        self.document
                            .pending_write_journal
                            .retain(|pending| pending.target_content != superseded_compact_target);
                        self.document.pending_write =
                            self.document.pending_write_journal.last().cloned();
                    }
                    self.closeout.captured_response = Some(CapturedResponseProjection {
                        cycle_id: cycle_id.clone(),
                        capture_id: capture_id.clone(),
                        response_sha256: response_sha256.clone(),
                        response_body: response_body.clone(),
                        intent_body: intent_body.clone(),
                        mutation_plan_json: mutation_plan_json.clone(),
                        file_hash: file_hash
                            .clone()
                            .or_else(|| self.closeout.response_file_hash.clone()),
                        snapshot_hash: snapshot_hash
                            .clone()
                            .or_else(|| self.closeout.response_snapshot_hash.clone()),
                        baseline_content: baseline_content.clone(),
                    });
                    self.closeout.pending_response = Some(PendingResponseProjection {
                        cycle_id: cycle_id.clone(),
                        capture_id: capture_id.clone(),
                        response_sha256: response_sha256.clone(),
                        response_body: intent_body.clone().unwrap_or_else(|| response_body.clone()),
                    });
                }
            }
            StateFact::CloseoutOwnerClaimed {
                cycle_id,
                owner_id,
                owner_token,
                owner_pid,
                role,
                claimed_secs,
                expires_secs,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id)
                    && self.closeout.phase.is_some_and(CyclePhase::is_open)
                {
                    self.closeout.owner = Some(CloseoutOwnerProjection {
                        cycle_id: cycle_id.clone(),
                        owner_id: owner_id.clone(),
                        owner_token: owner_token.clone(),
                        owner_pid: *owner_pid,
                        role: role.clone(),
                        claimed_secs: *claimed_secs,
                        expires_secs: *expires_secs,
                    });
                }
            }
            StateFact::CloseoutOwnerReleased {
                cycle_id, owner_id, ..
            } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id)
                    && self.closeout.owner.as_ref().is_some_and(|owner| {
                        owner.cycle_id == *cycle_id && owner.owner_id == *owner_id
                    })
                {
                    self.closeout.owner = None;
                }
            }
            StateFact::CapturedResponseRetired {
                cycle_id,
                capture_id,
                reason,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id)
                    && self
                        .closeout
                        .captured_response
                        .as_ref()
                        .is_some_and(|capture| capture.capture_id == *capture_id)
                {
                    // Retirement removes this capture from the active closeout
                    // path, but its payload remains durable evidence. Exact
                    // false-stale recovery must be able to prove and reactivate
                    // the same response without consulting a filesystem
                    // sidecar or recapturing agent output.
                    self.closeout.captured_response_retired_reason = Some(reason.clone());
                    if self
                        .closeout
                        .pending_response
                        .as_ref()
                        .is_some_and(|pending| {
                            pending.cycle_id == *cycle_id && pending.capture_id == *capture_id
                        })
                    {
                        self.closeout.pending_response = None;
                        self.closeout.pending_response_clear_reason = Some(reason.clone());
                    }
                }
            }
            StateFact::CapturedResponseReactivated {
                cycle_id,
                capture_id,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id)
                    && self
                        .closeout
                        .captured_response
                        .as_ref()
                        .is_some_and(|capture| capture.capture_id == *capture_id)
                {
                    self.closeout.captured_response_retired_reason = None;
                }
            }
            StateFact::ResponseDraftCheckpointed {
                cycle_id,
                checkpoint_id,
                checkpoint_count,
                response_sha256,
                response_body,
                file_hash,
                ..
            } => {
                let should_replace = self.closeout.response_draft.as_ref().is_none_or(|draft| {
                    draft.cycle_id != *cycle_id || *checkpoint_count >= draft.checkpoint_count
                });
                if should_replace {
                    self.closeout.response_draft = Some(ResponseDraftProjection {
                        cycle_id: cycle_id.clone(),
                        checkpoint_id: checkpoint_id.clone(),
                        checkpoint_count: *checkpoint_count,
                        response_sha256: response_sha256.clone(),
                        response_body: response_body.clone(),
                        file_hash: file_hash.clone(),
                    });
                }
            }
            StateFact::ResponseDraftCleared {
                cycle_id, reason, ..
            } => {
                if self
                    .closeout
                    .response_draft
                    .as_ref()
                    .is_some_and(|draft| draft.cycle_id == *cycle_id)
                {
                    self.closeout.response_draft = None;
                    self.closeout.response_draft_clear_reason = Some(reason.clone());
                }
            }
            StateFact::ResponseReplayObserved {
                cycle_id,
                capture_id,
                ..
            } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id)
                    && self.closeout.capture_id.as_deref() == Some(capture_id)
                {
                    self.closeout.capture_replayed = true;
                }
            }
            StateFact::WriteApplied {
                cycle_id,
                patch_id,
                file_hash,
                snapshot_hash,
                ..
            } => {
                self.closeout
                    .apply_cycle_event(cycle_id, CycleEvent::WriteApplied);
                self.closeout.patch_id = patch_id.clone();
                self.closeout
                    .prove_write_through(write_pipeline::DocumentWritePhase::CanonicalApplied);
                if patch_id.as_ref().is_some_and(|patch_id| {
                    self.transport.patch_terminal_receipt_outcome(patch_id)
                        == Some(ReceiptOutcome::Applied)
                }) {
                    self.closeout
                        .prove_write_through(write_pipeline::DocumentWritePhase::ReplicaVisible);
                }
                self.closeout
                    .clear_pending_response_for_cycle(cycle_id, "write_applied");
                self.closeout.refresh_capture_content_hashes(
                    cycle_id,
                    file_hash.as_deref(),
                    snapshot_hash.as_deref(),
                );
            }
            StateFact::ResponseCellAdded {
                cycle_id,
                operation_id,
                cell_id,
                response_sha256,
                content_hash,
                applied,
                ..
            } => {
                self.closeout
                    .apply_cycle_event(cycle_id, CycleEvent::WriteApplied);
                self.closeout.patch_id = Some(operation_id.clone());
                self.closeout.response_cell = Some(ResponseCellProjection {
                    operation_id: operation_id.clone(),
                    cell_id: cell_id.clone(),
                    response_sha256: response_sha256.clone(),
                    content_hash: content_hash.clone(),
                    applied: *applied,
                });
                if *applied {
                    self.closeout
                        .prove_write_through(write_pipeline::DocumentWritePhase::CanonicalApplied);
                }
                self.closeout
                    .clear_pending_response_for_cycle(cycle_id, "response_cell_added");
            }
            StateFact::CommitObserved {
                cycle_id,
                commit,
                file_hash,
                snapshot_hash,
                ..
            } => {
                self.closeout
                    .apply_cycle_event(cycle_id, CycleEvent::Committed);
                self.closeout.commit = Some(commit.clone());
                self.closeout
                    .prove_write_through(write_pipeline::DocumentWritePhase::Committed);
                self.closeout.realtime_steering = TurnSteeringProjection::none();
                self.closeout
                    .clear_pending_response_for_cycle(cycle_id, "committed");
                self.closeout.refresh_capture_content_hashes(
                    cycle_id,
                    file_hash.as_deref(),
                    snapshot_hash.as_deref(),
                );
            }
            StateFact::SessionCheckPassed { cycle_id, .. } => {
                if self.closeout.cycle_id.as_deref() == Some(cycle_id) {
                    self.closeout.session_check_passed = true;
                }
            }
            StateFact::CycleAbandoned {
                cycle_id, reason, ..
            } => {
                self.closeout
                    .apply_cycle_event(cycle_id, CycleEvent::Abandoned);
                self.closeout.abandoned_reason = Some(reason.clone());
                self.closeout.realtime_steering = TurnSteeringProjection::none();
                self.closeout
                    .clear_pending_response_for_cycle(cycle_id, "abandoned");
                // A stranded cycle and its captured editor frontier are one
                // document-scoped state transition. Clearing the projection in
                // this reducer arm prevents an abandoned epoch from being
                // replayed after the cycle itself is gone.
                self.document.clear_editor_op_capture();
            }
            StateFact::FalseStaleCaptureReactivated {
                cycle_id,
                capture_id,
                response_sha256,
                retirement_reason,
                ..
            } => {
                let exact_false_stale_retirement = self.closeout.cycle_id.as_deref()
                    == Some(cycle_id)
                    && self.closeout.phase == Some(CyclePhase::Abandoned)
                    && self.closeout.abandoned_reason.as_deref() == Some(retirement_reason)
                    && self.closeout.capture_id.as_deref() == Some(capture_id)
                    && self.closeout.response_sha256.as_deref() == Some(response_sha256);
                if exact_false_stale_retirement {
                    self.closeout.phase = Some(CyclePhase::ResponseCaptured);
                    self.closeout.abandoned_reason = None;
                    self.closeout.session_check_passed = false;
                }
            }
            StateFact::DocumentCellMergeConflictObserved {
                cycle_id,
                component,
                id,
                reason,
                detail,
                ..
            } => {
                self.closeout.apply_semantic_merge_conflict_advisory(
                    component,
                    id,
                    reason,
                    detail,
                    Some(cycle_id),
                );
            }
            StateFact::LegacyMergeConflictCarriedForward { .. } => {}
            StateFact::OwnerGenerationChanged {
                owner, generation, ..
            } => {
                self.supervisor.change_generation(*owner, *generation);
                if *owner == StateOwner::RouteDispatch {
                    self.route.generation = Some(*generation);
                    self.route.readiness = RouteReadinessPhase::Unknown;
                }
                if *owner == StateOwner::EditorIpcBridge {
                    self.transport.editor_generation = Some(*generation);
                }
            }
            StateFact::EditorPatchQueued {
                patch_id,
                actor_generation,
                ..
            } => {
                if self.current_generation_matches(StateOwner::EditorIpcBridge, *actor_generation) {
                    self.transport.apply_patch_event(
                        patch_id,
                        TransportPatchEvent::PatchQueued,
                        *actor_generation,
                    );
                } else {
                    self.reject_stale(StateDomain::Transport, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::EditorPatchApplied {
                patch_id,
                actor_generation,
                ..
            } => {
                if self.current_generation_matches(StateOwner::EditorIpcBridge, *actor_generation) {
                    self.transport
                        .apply_patch_applied_receipt(patch_id, *actor_generation);
                    if self.closeout.patch_id.as_deref() == Some(patch_id) {
                        self.closeout.prove_write_through(
                            write_pipeline::DocumentWritePhase::ReplicaVisible,
                        );
                    }
                } else {
                    self.reject_stale(StateDomain::Transport, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::EditorPatchRejected {
                patch_id,
                actor_generation,
                reason,
                ..
            } => {
                if self.current_generation_matches(StateOwner::EditorIpcBridge, *actor_generation) {
                    if self.transport.apply_patch_rejected_receipt(
                        patch_id,
                        *actor_generation,
                        reason,
                    ) {
                        self.transport.last_rejected_reason = Some(reason.clone());
                    }
                } else {
                    self.reject_stale(StateDomain::Transport, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::VisibleWriteCommitCandidateObserved {
                patch_id,
                model_revision,
                editor_visible_hash,
                commit_candidate_hash,
                commit_candidate_content,
                source,
                ..
            } => {
                self.visible_write.observe_commit_candidate(
                    patch_id,
                    *model_revision,
                    editor_visible_hash,
                    commit_candidate_hash,
                    commit_candidate_content.as_deref(),
                    source,
                );
            }
            StateFact::VisibleWriteCommitCandidateRetired {
                commit_candidate_hash,
                model_revision,
                ..
            } => {
                self.visible_write
                    .retire_commit_candidate(commit_candidate_hash, *model_revision);
            }
            StateFact::VisibleWriteMaterializedCarryForwardObserved {
                model_revision,
                live_buffer_hash,
                file_content_hash,
                commit_candidate_hash,
                source,
                ..
            } => {
                self.visible_write.observe_materialized_carry_forward(
                    *model_revision,
                    live_buffer_hash,
                    file_content_hash,
                    commit_candidate_hash,
                    source,
                );
            }
            StateFact::IpcProofInsufficient {
                patch_id,
                actor_generation,
                reason,
                ..
            } => {
                if self.current_generation_matches(StateOwner::EditorIpcBridge, *actor_generation) {
                    self.transport.apply_patch_event(
                        patch_id,
                        TransportPatchEvent::ProofInsufficient,
                        *actor_generation,
                    );
                    self.transport.last_unproven_reason = Some(reason.clone());
                } else {
                    self.reject_stale(StateDomain::Transport, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::EditorPatchRetryRequested {
                patch_id,
                actor_generation,
                reason,
                ..
            } => {
                if self.current_generation_matches(StateOwner::EditorIpcBridge, *actor_generation) {
                    self.transport.apply_patch_event(
                        patch_id,
                        TransportPatchEvent::RetryRequested,
                        *actor_generation,
                    );
                    self.transport.last_retry_reason = Some(reason.clone());
                } else {
                    self.reject_stale(StateDomain::Transport, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::ForceDiskFallbackRecorded {
                patch_id,
                actor_generation,
                reason,
                ..
            } => {
                if self.current_generation_matches(StateOwner::EditorIpcBridge, *actor_generation) {
                    self.transport.apply_patch_event(
                        patch_id,
                        TransportPatchEvent::ForceDiskFallback,
                        *actor_generation,
                    );
                    self.transport.force_disk_reason = Some(reason.clone());
                } else {
                    self.reject_stale(StateDomain::Transport, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::ActorLifecycleObserved {
                owner,
                generation,
                event,
                ..
            } => {
                if self.current_generation_matches(*owner, *generation) {
                    self.supervisor
                        .apply_lifecycle_event(*owner, *generation, *event);
                } else {
                    self.reject_stale(StateDomain::Supervisor, *owner);
                }
            }
            StateFact::AgentRestartPerformed {
                owner, generation, ..
            } => {
                if self.current_generation_matches(*owner, *generation) {
                    self.supervisor.apply_lifecycle_event(
                        *owner,
                        *generation,
                        ActorLifecycleEvent::RestartPerformed,
                    );
                } else {
                    self.reject_stale(StateDomain::Supervisor, *owner);
                }
            }
            StateFact::CapabilityProofObserved {
                owner,
                generation,
                capability,
                ..
            } => {
                if self.current_generation_matches(*owner, *generation) {
                    self.supervisor
                        .capability_proof(*owner, *generation, capability);
                } else {
                    self.reject_stale(StateDomain::Supervisor, *owner);
                }
            }
            StateFact::SupervisorHosting {
                pane_session,
                lease_epoch,
                ..
            } => {
                self.apply_supervisor_hosting(pane_session, *lease_epoch);
            }
            StateFact::SupervisorRecycleRequested {
                reason,
                recycle_epoch,
                marked_secs,
                ..
            } => {
                self.supervisor.apply_recycle_event(
                    SupervisorRecycleEvent::Requested,
                    reason,
                    *recycle_epoch,
                    *marked_secs,
                );
            }
            StateFact::SupervisorRecycleStarted {
                reason,
                recycle_epoch,
                marked_secs,
                ..
            } => {
                self.supervisor.apply_recycle_event(
                    SupervisorRecycleEvent::Started,
                    reason,
                    *recycle_epoch,
                    *marked_secs,
                );
            }
            StateFact::SupervisorRecycleSettled {
                reason,
                recycle_epoch,
                marked_secs,
                ..
            } => {
                self.supervisor.apply_recycle_event(
                    SupervisorRecycleEvent::Settled,
                    reason,
                    *recycle_epoch,
                    *marked_secs,
                );
            }
            StateFact::StartingActorTimeoutRecorded {
                pane_id,
                generation,
                log_line,
                ..
            } => {
                self.route.starting_actor_timeout = Some(StartingActorTimeoutProjection {
                    pane_id: pane_id.clone(),
                    generation: *generation,
                    log_line: log_line.clone(),
                });
            }
            StateFact::StartingActorTimeoutCleared {
                pane_id,
                generation,
                ..
            } => {
                if self
                    .route
                    .starting_actor_timeout
                    .as_ref()
                    .is_some_and(|timeout| {
                        timeout.pane_id == *pane_id && timeout.generation == *generation
                    })
                {
                    self.route.starting_actor_timeout = None;
                }
            }
            StateFact::StartupMissRecorded {
                file,
                pane_id,
                session_id,
                harness,
                timestamp,
                origin,
                cycle_baseline_id,
                ..
            } => {
                self.supervisor.startup_miss = Some(StartupMissProjection {
                    file: file.clone(),
                    pane_id: pane_id.clone(),
                    session_id: session_id.clone(),
                    harness: harness.clone(),
                    timestamp: *timestamp,
                    origin: origin.clone(),
                    cycle_baseline_id: cycle_baseline_id.clone(),
                });
            }
            StateFact::StartupMissCleared {
                pane_id,
                session_id,
                timestamp,
                ..
            } => {
                if self.supervisor.startup_miss.as_ref().is_some_and(|miss| {
                    miss.pane_id == *pane_id
                        && miss.session_id == *session_id
                        && miss.timestamp == *timestamp
                }) {
                    self.supervisor.startup_miss = None;
                }
            }
            StateFact::RoutePaneObserved {
                pane_id,
                actor_generation,
                ..
            } => {
                if self.current_generation_matches(StateOwner::RouteDispatch, *actor_generation) {
                    self.route.pane_id = Some(pane_id.clone());
                    self.route.generation = Some(*actor_generation);
                    self.route
                        .apply_readiness_event(RouteReadinessEvent::PaneObserved);
                } else {
                    self.reject_stale(StateDomain::Route, StateOwner::RouteDispatch);
                }
            }
            StateFact::RouteReadinessObserved {
                actor_generation,
                event,
                ..
            } => {
                if self.current_generation_matches(StateOwner::RouteDispatch, *actor_generation) {
                    self.route.generation = Some(*actor_generation);
                    self.route.apply_readiness_event(*event);
                } else {
                    self.reject_stale(StateDomain::Route, StateOwner::RouteDispatch);
                }
            }
            StateFact::EditorViewBindingObserved {
                canonical_path,
                binding_epoch,
                state,
                ..
            } => {
                let accept = self
                    .editor_view_binding
                    .as_ref()
                    .is_none_or(|current| current.accepts(*binding_epoch, state));
                if accept {
                    self.editor_view_binding = Some(EditorViewBindingProjection {
                        canonical_path: canonical_path.clone(),
                        binding_epoch: *binding_epoch,
                        state: state.clone(),
                    });
                } else {
                    self.reject_stale(StateDomain::EditorView, StateOwner::EditorIpcBridge);
                }
            }
            StateFact::DispatchProofObserved {
                actor_generation,
                proof_id,
                ..
            } => {
                if self.current_generation_matches(StateOwner::RouteDispatch, *actor_generation) {
                    self.route.generation = Some(*actor_generation);
                    self.route
                        .apply_readiness_event(RouteReadinessEvent::DispatchProven);
                    self.route.dispatch_proofs.insert(proof_id.clone());
                } else {
                    self.reject_stale(StateDomain::Route, StateOwner::RouteDispatch);
                }
            }
            StateFact::RouteSubmitStarted {
                pane_id,
                harness,
                reason,
                submit_epoch,
                marked_secs,
                ..
            } => {
                self.route.apply_submit_event(
                    RouteSubmitEvent::Started,
                    pane_id,
                    harness,
                    reason,
                    *submit_epoch,
                    *marked_secs,
                );
            }
            StateFact::RouteSubmitSettled {
                pane_id,
                harness,
                reason,
                submit_epoch,
                marked_secs,
                ..
            } => {
                self.route.apply_submit_event(
                    RouteSubmitEvent::Settled,
                    pane_id,
                    harness,
                    reason,
                    *submit_epoch,
                    *marked_secs,
                );
            }
            StateFact::RouteSubmitBlocked {
                pane_id,
                harness,
                reason,
                submit_epoch,
                marked_secs,
                ..
            } => {
                self.route.apply_submit_event(
                    RouteSubmitEvent::Blocked,
                    pane_id,
                    harness,
                    reason,
                    *submit_epoch,
                    *marked_secs,
                );
            }
            StateFact::ProofMarkerObserved { marker, source, .. } => {
                self.proof
                    .apply(marker, source, ProofGateEvent::MarkerObserved);
            }
            StateFact::ProofMarkerDisproved { marker, source, .. } => {
                self.proof
                    .apply(marker, source, ProofGateEvent::MarkerDisproved);
            }
            StateFact::TerminalCloseoutProofRecorded {
                cycle_id,
                last_event,
                did_commit,
                file_hash,
                snapshot_hash,
                head_hash,
                state_file_hash_matches,
                state_snapshot_hash_matches,
                agreement,
                response_materialized_in_head,
                capture_id,
                response_sha256,
                recorded_at_ms,
                ..
            } => {
                self.proof
                    .apply_terminal_closeout(TerminalCloseoutProofProjection {
                        cycle_id: cycle_id.clone(),
                        last_event: last_event.clone(),
                        did_commit: *did_commit,
                        file_hash: file_hash.clone(),
                        snapshot_hash: snapshot_hash.clone(),
                        head_hash: head_hash.clone(),
                        state_file_hash_matches: *state_file_hash_matches,
                        state_snapshot_hash_matches: *state_snapshot_hash_matches,
                        agreement: *agreement,
                        response_materialized_in_head: *response_materialized_in_head,
                        capture_id: capture_id.clone(),
                        response_sha256: response_sha256.clone(),
                        recorded_at_ms: *recorded_at_ms,
                    });
            }
            StateFact::CloseoutRecoveryEvidenceRecorded {
                evidence_key,
                visible_markdown_hash,
                snapshot_hash,
                active_cycle_id,
                active_cycle_phase,
                active_capture_id,
                active_capture_cycle_id,
                active_capture_state,
                active_capture_response_sha256,
                response_body,
                queue_only_drift,
                snapshot_head_drift,
                snapshot_visible_drift,
                editor_ipc,
                binary_freshness,
                recorded_at_ms,
                ..
            } => {
                self.proof
                    .apply_closeout_recovery_evidence(CloseoutRecoveryEvidenceProjection {
                        evidence_key: evidence_key.clone(),
                        visible_markdown_hash: visible_markdown_hash.clone(),
                        snapshot_hash: snapshot_hash.clone(),
                        active_cycle_id: active_cycle_id.clone(),
                        active_cycle_phase: *active_cycle_phase,
                        active_capture_id: active_capture_id.clone(),
                        active_capture_cycle_id: active_capture_cycle_id.clone(),
                        active_capture_state: active_capture_state.clone(),
                        active_capture_response_sha256: active_capture_response_sha256.clone(),
                        response_body: response_body.clone(),
                        queue_only_drift: queue_only_drift.clone(),
                        snapshot_head_drift: *snapshot_head_drift,
                        snapshot_visible_drift: *snapshot_visible_drift,
                        editor_ipc: editor_ipc.clone(),
                        binary_freshness: binary_freshness.clone(),
                        recorded_at_ms: *recorded_at_ms,
                    });
            }
        }
    }

    fn current_generation_matches(&self, owner: StateOwner, generation: u64) -> bool {
        self.supervisor
            .owners
            .get(&owner)
            .and_then(|projection| projection.generation)
            .is_none_or(|current| current == generation)
    }

    /// Apply a `SupervisorHosting` transition (`#xdocsuper1`/`#xdocsuper3`).
    ///
    /// Determines whether this host event is a fresh host or a switch — the
    /// `pane_session` differs from the one currently hosting the document, or the
    /// same pane re-hosts at a strictly higher `lease_epoch`. On a fresh
    /// host/switch the document's hosting epoch advances and the stale
    /// per-document queue overlay is dropped, so any queue fact carrying the old
    /// `hosting_epoch` is rejected by [`Self::hosting_epoch_current`] — the
    /// stale-overlay replay becomes a no-op by construction. A re-emit of the
    /// same `(pane_session, lease_epoch)` is idempotent (no reset, no epoch bump).
    fn apply_supervisor_hosting(&mut self, pane_session: &str, lease_epoch: u64) {
        let (is_switch, next_hosting_epoch) = match &self.hosting {
            None => (true, 1),
            Some(current) => {
                let switched =
                    current.pane_session != pane_session || lease_epoch > current.lease_epoch;
                if switched {
                    (true, current.hosting_epoch + 1)
                } else {
                    (false, current.hosting_epoch)
                }
            }
        };
        if is_switch {
            // First step on every document handoff/host: drop the prior
            // document's stale in-memory queue overlay before any new-hosting
            // queue fact can be accepted. Queue facts at the old hosting epoch
            // are then rejected even if reordered/replayed.
            self.queue = QueueProjection::default();
        }
        self.hosting = Some(SupervisorHostingProjection {
            pane_session: pane_session.to_string(),
            lease_epoch,
            hosting_epoch: next_hosting_epoch,
        });
    }

    /// A queue fact's `hosting_epoch` is current when it matches the document's
    /// hosting epoch. `None` (legacy/un-hosted producers) is always accepted so
    /// the gate is backward compatible; a fact stamped with an epoch older than
    /// the current hosting is a stale-overlay replay and rejected.
    fn hosting_epoch_current(&self, fact_hosting_epoch: Option<u64>) -> bool {
        match (fact_hosting_epoch, &self.hosting) {
            (None, _) => true,
            (Some(_), None) => true,
            (Some(fact_epoch), Some(hosting)) => fact_epoch >= hosting.hosting_epoch,
        }
    }

    fn reject_stale(&mut self, domain: StateDomain, owner: StateOwner) {
        self.rejected_stale_events
            .push(RejectedStaleEvent { domain, owner });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_readiness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_transport_patch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_transport_phase: Option<String>,
    pub proof_markers: usize,
}

impl ProjectionSummary {
    pub fn from_document(projection: &DocumentStateProjection) -> Self {
        let latest_patch = projection.transport.patches.iter().next_back();
        Self {
            route_readiness: serde_name(&projection.route.readiness),
            route_pane_id: projection.route.pane_id.clone(),
            latest_transport_patch_id: latest_patch.map(|(patch_id, _)| patch_id.clone()),
            latest_transport_phase: latest_patch.and_then(|(_, patch)| serde_name(&patch.phase)),
            proof_markers: projection.proof.markers.len(),
        }
    }

    pub fn compact(&self) -> String {
        format!(
            "route={} pane={} transport={}:{} proof_markers={}",
            self.route_readiness.as_deref().unwrap_or("unknown"),
            self.route_pane_id.as_deref().unwrap_or("-"),
            self.latest_transport_patch_id.as_deref().unwrap_or("-"),
            self.latest_transport_phase.as_deref().unwrap_or("-"),
            self.proof_markers
        )
    }
}

fn serde_name<T: Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_string))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedStaleEvent {
    pub domain: StateDomain,
    pub owner: StateOwner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DocumentProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_baseline: Option<BaselineProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_baseline: Option<DocumentBaselineProjection>,
    /// Monotonic checkpoint/clear generation, retained even when no baseline is active.
    #[serde(default)]
    pub merge_baseline_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_checkpoint: Option<DocumentBaselineProjection>,
    /// Monotonic checkpoint/clear generation for undo state.
    #[serde(default)]
    pub undo_checkpoint_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crdt_recovery_projection: Option<CrdtRecoveryProjection>,
    /// Monotonic checkpoint/clear generation for cold CRDT restart state.
    #[serde(default)]
    pub crdt_recovery_projection_generation: u64,
    /// Active editor-op epoch captured against one exact merge base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_op_capture: Option<EditorOpCaptureProjection>,
    /// Newest durable editor-op checkpoint, retained after the active epoch is
    /// consumed so lossy editor projections can be reconstructed from their
    /// exact merge base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_editor_op_capture: Option<EditorOpCaptureProjection>,
    /// Monotonic checkpoint/clear generation retained after consumption.
    #[serde(default)]
    pub editor_op_capture_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_file_watch_change: Option<FileWatchChangeProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_disk_write: Option<DocumentDiskWriteProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_authority: Option<DocumentAuthorityProjection>,
    /// Latest editor-plane observation, retained separately from the global
    /// authority winner so a reconstructed controller can hydrate both inputs
    /// of retained-write settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_editor_authority: Option<DocumentAuthorityProjection>,
    /// Latest disk-plane observation. This remains available when a newer
    /// editor observation owns the global authority projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_disk_authority: Option<DocumentAuthorityProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_write: Option<DocumentWriteIntentProjection>,
    /// Ordered durable agent-write intents. `pending_write` remains the newest
    /// compatibility projection; this journal keeps each composed change
    /// independently observable and recoverable until an ACK settles the target
    /// that includes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_write_journal: Vec<DocumentWriteIntentProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_external_disk: Option<DocumentWriteIntentProjection>,
    /// Compact work admitted before editor-visible and disk projections reached
    /// the same version. This content-bearing continuation survives controller
    /// replacement and is consumed only by its identity-matched effect receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_compact_projection: Option<DocumentCompactProjectionContinuation>,
    /// Monotone counter behind `DocumentWriteIntentProjection::ordinal` and
    /// [`ConvergedWriteProjection::ordinal`]. Advanced by every write fact the
    /// projection applies, so replay assigns the same ordinals every time.
    #[serde(default)]
    pub write_fact_ordinal: u64,
    /// The newest write that reached convergence (`#adwritesourceenum`).
    ///
    /// A closeout's later stage routinely overtakes an earlier stage's retained
    /// intent and then converges, draining itself out of `pending_write_journal`
    /// and leaving nothing to compare against. Keeping the last converged write
    /// is what lets settlement ask "was I superseded by my own successor" as an
    /// ordering comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_converged_write: Option<ConvergedWriteProjection>,
}

impl DocumentProjection {
    /// The baseline identity an exact Git receipt can advance.
    pub fn merge_baseline_matches(&self, generation: u64, content_hash: Option<&str>) -> bool {
        self.merge_baseline_generation == generation
            && self
                .merge_baseline
                .as_ref()
                .map(|baseline| baseline.content_hash.as_str())
                == content_hash
    }

    pub fn clear_editor_op_capture(&mut self) {
        self.editor_op_capture_generation = self.editor_op_capture_generation.saturating_add(1);
        self.editor_op_capture = None;
    }
}

/// Wire name of the [`EditorDocumentDigestReadProjection`] slice of the
/// controller's `document_state_projection` query (its `diagnostic_payload`).
pub const EDITOR_DOCUMENT_DIGEST_SLICE: &str = "editor_document_digest";

/// `#keystrokeproportional`: the document facts an embedded editor host reads
/// on every quiet typing boundary — the merge baseline's identity (the base
/// hash captured editor ops are stamped with) and the pending external-disk
/// candidate its edits may supersede. The whole [`DocumentStateProjection`]
/// carries the baseline text and every closeout, proof, and visible-write image
/// (4.7 MB for a 1 MB session document), and the editor parsed it twice per
/// typing pause only to read these. Field names stay aligned with
/// [`DocumentProjection`], so an older controller that answers with its full
/// projection still deserializes into this slice during a rolling upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorDocumentDigestReadProjection {
    #[serde(default)]
    pub merge_baseline: Option<DocumentBaselineDigest>,
    #[serde(default)]
    pub pending_external_disk: Option<DocumentWriteIntentProjection>,
}

/// [`DocumentBaselineProjection`] without its content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentBaselineDigest {
    pub generation: u64,
    /// `agent_doc_hash::content_hash` of the baseline content, as checkpointed.
    pub content_hash: String,
}

impl From<&DocumentProjection> for EditorDocumentDigestReadProjection {
    fn from(document: &DocumentProjection) -> Self {
        Self {
            merge_baseline: document.merge_baseline.as_ref().map(|baseline| {
                DocumentBaselineDigest {
                    generation: baseline.generation,
                    content_hash: baseline.content_hash.clone(),
                }
            }),
            pending_external_disk: document.pending_external_disk.clone(),
        }
    }
}

/// The editor-operation epochs needed to recover a response. Keep these field
/// names aligned with `DocumentProjection` so older controllers can answer
/// the same request with their full projection during a rolling upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorOpCaptureReadProjection {
    #[serde(default)]
    pub editor_op_capture_generation: u64,
    pub editor_op_capture: Option<EditorOpCaptureProjection>,
    pub last_editor_op_capture: Option<EditorOpCaptureProjection>,
}

impl From<&DocumentProjection> for EditorOpCaptureReadProjection {
    fn from(document: &DocumentProjection) -> Self {
        Self {
            editor_op_capture_generation: document.editor_op_capture_generation,
            editor_op_capture: document.editor_op_capture.clone(),
            last_editor_op_capture: document.last_editor_op_capture.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorOpCaptureProjection {
    pub epoch: u64,
    pub canonical_path: String,
    pub base_hash: String,
    /// Opaque serialized `Vec<EditorOp>` owned by op-capture I/O.
    pub ops_json: String,
    pub updated_ms: u64,
    /// `#keylogrebase`: hash of `replay(base, ops)` as attested by the editor;
    /// empty for an epoch recorded without lineage evidence.
    #[serde(default)]
    pub tip_hash: String,
}

/// Lineage evidence an editor attaches to one captured burst (`#keylogrebase`).
///
/// `pre_hash` is the SHA-256 of the editor text the burst's offsets are
/// relative to (the buffer immediately before its first op); `post_hash` is
/// the SHA-256 of the buffer after its last op. An epoch's `base_hash` used to
/// be the merge baseline the editor looked up, which lags the editor whenever a
/// non-operator projection (a compaction, an agent write) lands before its
/// commit checkpoint. The ledger then carried offsets relative to one text
/// under the hash of another (live 2026-10-15: `merge_base=97b41a5fa5b6` for
/// ops typed into the compacted `c9a1a6...` buffer), so no consumer could ever
/// replay it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorOpBurstLineage {
    pub pre_hash: String,
    pub post_hash: String,
}

/// How one incoming burst joins the editor-op ledger (`#keylogrebase`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOpEpochAppend {
    /// Append to the active epoch; it keeps `base_hash` and advances to `tip_hash`.
    Continue { base_hash: String, tip_hash: String },
    /// Open a fresh epoch at `base_hash`, superseding any active one.
    Open { base_hash: String, tip_hash: String },
}

/// Decide how a burst joins the ledger so the epoch's `base_hash` is always the
/// text its offsets are relative to (`#keylogrebase`).
///
/// With lineage evidence the stamped base is irrelevant: the burst continues the
/// active epoch only when that epoch's attested tip IS the burst's pre-text, and
/// otherwise opens a fresh epoch based on the pre-text itself. Every consumer
/// clear, projection fence, lost burst or restart therefore re-bases the ledger
/// on the text the editor actually typed into, never on a hash looked up beside
/// it. Without lineage (internal producers that know their base text, and older
/// editor builds) the legacy rule applies and the resulting epoch has no tip, so
/// it can never be chained onto or treated as verified.
pub fn plan_editor_op_epoch_append(
    active: Option<(&str, &str)>,
    stamped_base_hash: &str,
    lineage: Option<&EditorOpBurstLineage>,
) -> EditorOpEpochAppend {
    match lineage {
        Some(lineage) => match active {
            Some((base_hash, tip_hash)) if !tip_hash.is_empty() && tip_hash == lineage.pre_hash => {
                EditorOpEpochAppend::Continue {
                    base_hash: base_hash.to_string(),
                    tip_hash: lineage.post_hash.clone(),
                }
            }
            _ => EditorOpEpochAppend::Open {
                base_hash: lineage.pre_hash.clone(),
                tip_hash: lineage.post_hash.clone(),
            },
        },
        None => match active {
            Some((base_hash, _)) if base_hash == stamped_base_hash => {
                EditorOpEpochAppend::Continue {
                    base_hash: base_hash.to_string(),
                    tip_hash: String::new(),
                }
            }
            _ => EditorOpEpochAppend::Open {
                base_hash: stamped_base_hash.to_string(),
                tip_hash: String::new(),
            },
        },
    }
}

/// The newest write that converged on a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvergedWriteProjection {
    pub intent_id: String,
    pub target_hash: String,
    pub source: DocumentWriteSource,
    #[serde(default)]
    pub ordinal: u64,
}

/// `#retainedrevert`: the pending intent a `DocumentWriteDeferred` successor
/// was composed over. `pending_intent_id: None` means the writer observed no
/// pending intent in that lineage and started a fresh one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentWriteComposedOver {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_intent_id: Option<String>,
}

/// Stable token on the ingress refusal of a `DocumentWriteDeferred` whose
/// composition basis is no longer the pending intent. It crosses the
/// controller RPC as text, so writers classify the refusal by this token.
pub const DEFERRED_WRITE_BASIS_ADVANCED_TOKEN: &str = "deferred_write_basis_advanced";

/// `#retainedrevert`: why a `DocumentWriteDeferred` successor must not be
/// appended — the lineage's pending intent moved after the writer read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredWriteBasisAdvanced {
    pub intent_id: String,
    pub composed_over: Option<String>,
    pub current_pending: Option<String>,
}

impl std::fmt::Display for DeferredWriteBasisAdvanced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{DEFERRED_WRITE_BASIS_ADVANCED_TOKEN}: deferred write {} was composed over pending intent {} but the pending intent is now {}; recompose over the current pending intent (#retainedrevert)",
            self.intent_id,
            self.composed_over.as_deref().unwrap_or("none"),
            self.current_pending.as_deref().unwrap_or("none"),
        )
    }
}

impl std::error::Error for DeferredWriteBasisAdvanced {}

/// `#retainedrevert`: the ingress precondition of a `DocumentWriteDeferred`
/// fact against the current projection of its document.
///
/// Every successor intent is composed from the lineage's pending intent and
/// then replaces it as `pending_write`. Two writers that read the same pending
/// intent and both append therefore lose the first writer's change: the second
/// successor never saw it. Observed 2026-11-23 on `agent-doc-bugs.md`: a
/// `status_set` intent appended at 18:49:26 was replaced 5s later by a
/// `serialized_atomic_write` successor composed over the intent before it, and
/// the retained transition effect re-projected the older status over the
/// editor. Facts without `composed_over` (written before this precondition)
/// pass unconditionally.
pub fn deferred_write_basis_advanced(
    projection: Option<&DocumentStateProjection>,
    fact: &StateFact,
) -> Option<DeferredWriteBasisAdvanced> {
    let StateFact::DocumentWriteDeferred {
        intent_id,
        reason,
        composed_over: Some(composed_over),
        ..
    } = fact
    else {
        return None;
    };
    let lineage_pending = projection.and_then(|projection| {
        if *reason == DocumentWriteDeferredReason::PendingUserDecisionExternalDiskVsEditor {
            projection.document.pending_external_disk.as_ref()
        } else {
            projection.document.pending_write.as_ref()
        }
    });
    let current_pending = lineage_pending.map(|pending| pending.intent_id.clone());
    // Re-delivery of the same fact (an idempotent retry after a deadline)
    // finds itself pending; the ledger's event-id dedup owns that case.
    if current_pending.as_deref() == Some(intent_id.as_str())
        || current_pending == composed_over.pending_intent_id
    {
        return None;
    }
    Some(DeferredWriteBasisAdvanced {
        intent_id: intent_id.clone(),
        composed_over: composed_over.pending_intent_id.clone(),
        current_pending,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentWriteIntentProjection {
    pub intent_id: String,
    pub expected_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_content: Option<String>,
    pub target_hash: String,
    pub target_content: String,
    pub source: DocumentWriteSource,
    pub reason: DocumentWriteDeferredReason,
    /// Capture/turn continuation that produced this retained transition.
    ///
    /// This is projected from the preceding `ResponseCaptured` fact when the
    /// deferred-write fact is replayed. It deliberately lives with the
    /// transition instead of consulting the mutable current-cycle closeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<CapturedResponseProjection>,
    /// Monotone ordinal the projection assigns to every write fact it applies
    /// (`#adwritesourceenum`).
    ///
    /// Stage ordering alone cannot say whether a converged write came *before*
    /// or *after* a retained intent — a `post_commit_reposition` from the
    /// previous cycle outranks this cycle's `pending_write` by stage while being
    /// strictly older in time. The ordinal supplies that missing half, and being
    /// assigned during replay keeps it deterministic. `#[serde(default)]` so
    /// projections written before this field deserialize as ordinal 0.
    #[serde(default)]
    pub ordinal: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentCompactProjectionContinuation {
    pub continuation_id: String,
    #[serde(default)]
    pub retained_at_ms: u64,
    pub file: String,
    pub live_content: String,
    pub committed_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_component: Option<String>,
    pub commit: bool,
}

impl DocumentProjection {
    /// Next ordinal in the document's write-fact sequence.
    ///
    /// Assigned during projection (not at emit time) so replaying the same
    /// ledger produces the same ordinals — the property that lets a stale
    /// controller and a fresh one agree on which write came later.
    fn next_write_fact_ordinal(&mut self) -> u64 {
        self.write_fact_ordinal = self.write_fact_ordinal.saturating_add(1);
        self.write_fact_ordinal
    }

    /// The stage of a converged write that is strictly newer than `intent` and
    /// strictly later in the closeout sequence — i.e. `intent`'s own successor
    /// overtook it (`#adwritesourceenum`).
    ///
    /// Both halves are required. Stage alone cannot order across cycles (last
    /// cycle's `post_commit_reposition` outranks this cycle's `pending_write` by
    /// stage while being older in time), and the ordinal alone says nothing
    /// about whether the newer write belongs to the same closeout sequence.
    pub fn superseding_closeout_stage(
        &self,
        intent: &DocumentWriteIntentProjection,
    ) -> Option<CloseoutStage> {
        let converged = self.latest_converged_write.as_ref()?;
        if converged.ordinal <= intent.ordinal {
            return None;
        }
        let stage = converged.source.closeout_stage()?;
        intent
            .source
            .superseded_by(&converged.source)
            .then_some(stage)
    }

    fn seed_pending_write_journal_from_legacy_projection(&mut self) {
        if self.pending_write_journal.is_empty()
            && let Some(pending) = self.pending_write.clone()
        {
            self.pending_write_journal.push(pending);
        }
    }

    fn apply_authority(
        &mut self,
        authority: DocumentAuthority,
        authority_epoch: u64,
        source: &str,
        reason: &str,
        content_hash: Option<&str>,
        editor_id: Option<&str>,
    ) -> bool {
        let observed = DocumentAuthorityProjection {
            authority,
            authority_epoch,
            source: source.to_string(),
            reason: reason.to_string(),
            content_hash: content_hash.map(str::to_string),
            editor_id: editor_id.map(str::to_string),
            write_fact_ordinal: self.write_fact_ordinal,
        };
        let plane = match authority.plane() {
            DocumentAuthorityPlane::Editor => &mut self.latest_editor_authority,
            DocumentAuthorityPlane::Disk => &mut self.latest_disk_authority,
        };
        if plane
            .as_ref()
            .is_none_or(|current| authority_epoch >= current.authority_epoch)
        {
            *plane = Some(observed.clone());
        }
        let accept = match &self.latest_authority {
            None => true,
            Some(current) if authority_epoch > current.authority_epoch => true,
            Some(current) if authority_epoch == current.authority_epoch => {
                authority.editor_active() && !current.authority.editor_active()
            }
            Some(_) => false,
        };
        if !accept {
            return false;
        }
        self.latest_authority = Some(observed);
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentAuthority {
    /// No active editor replica owns the document; disk participates as the
    /// current document replica.
    DiskReplica,
    /// A live editor relay supplied the authoritative current text.
    EditorRelay,
    /// A live editor owns the document, but no relay replica has registered yet.
    EditorAttachedMissingReplica,
    /// A live editor owns the document, but relay delivery has not converged.
    EditorSyncPending,
}

impl DocumentAuthority {
    pub fn editor_active(self) -> bool {
        matches!(
            self,
            Self::EditorRelay | Self::EditorAttachedMissingReplica | Self::EditorSyncPending
        )
    }

    /// The projection plane this observation folds into
    /// (`latest_editor_authority` or `latest_disk_authority`).
    pub fn plane(self) -> DocumentAuthorityPlane {
        if self.editor_active() {
            DocumentAuthorityPlane::Editor
        } else {
            DocumentAuthorityPlane::Disk
        }
    }
}

/// One of the two authority planes a document projection keeps separately.
///
/// A latest-value store of authority observations must coalesce per plane,
/// never across planes: a newer disk observation does not supersede the
/// editor plane, and the disk-write guard reads both
/// (GH #486).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentAuthorityPlane {
    Editor,
    Disk,
}

impl DocumentAuthorityPlane {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Editor => "editor",
            Self::Disk => "disk",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentAuthorityProjection {
    pub authority: DocumentAuthority,
    pub authority_epoch: u64,
    pub source: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_id: Option<String>,
    /// Write-fact frontier when this plane was observed. A rebuilt actor may
    /// use the observation only for an intent at or before this ordinal; this
    /// prevents an old coincidental hash match from settling a newer write.
    #[serde(default)]
    pub write_fact_ordinal: u64,
}

impl DocumentAuthorityProjection {
    /// A cold membership miss leaves the editor plane authoritative until a
    /// last-editor-close disk observation reaches at least its epoch. Ordinary
    /// disk read stamps cannot release editor authority.
    pub fn editor_outlives_disk(&self, disk: Option<&Self>) -> bool {
        self.authority.editor_active()
            && disk.is_none_or(|disk| {
                disk.authority_epoch < self.authority_epoch
                    || !disk.source.contains("last_editor_close")
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineProjection {
    pub cycle_id: String,
    pub baseline_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentBaselineProjection {
    pub generation: u64,
    pub content_hash: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrdtRecoveryProjection {
    pub generation: u64,
    pub projection_sha256: String,
    pub projection_base64: String,
    pub lineage: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWatchChangeProjection {
    pub path: String,
    pub watch_generation: u64,
    pub content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentDiskWriteProjection {
    pub generation: u64,
    pub content_len: u64,
    pub content_hash: String,
    pub write_id: String,
    pub actor: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QueueProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_head: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub active_heads: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub heads: BTreeMap<String, QueueHeadProjection>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub completed_heads: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worklist: Vec<QueueWorklistEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worklist_queue_hash: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worklist_active: bool,
    #[serde(default)]
    pub context_clear: QueueContextClearProjection,
    #[serde(default)]
    pub drain_stall: QueueDrainStallProjection,
}

impl QueueProjection {
    fn apply_selected(
        &mut self,
        node_key: &str,
        backlog_id: Option<&str>,
        prompt_text: Option<&str>,
        drainable: bool,
    ) {
        let head = self
            .heads
            .entry(node_key.to_string())
            .or_insert_with(|| QueueHeadProjection::new(backlog_id));
        head.backlog_id = backlog_id.map(str::to_string).or(head.backlog_id.clone());
        head.prompt_text = prompt_text.map(str::to_string).or(head.prompt_text.clone());
        head.drainable = drainable;
        head.defer_reason = None;
        if head.transition(QueueHeadEvent::Selected) {
            self.active_head = Some(node_key.to_string());
            self.active_heads.insert(node_key.to_string());
        }
    }

    fn apply_deferred(&mut self, node_key: &str, reason: &str) {
        let head = self
            .heads
            .entry(node_key.to_string())
            .or_insert_with(|| QueueHeadProjection::new(None));
        head.defer_reason = Some(reason.to_string());
        head.drainable = false;
        head.transition(QueueHeadEvent::Deferred);
        if self.active_head.as_deref() == Some(node_key) {
            self.active_head = None;
        }
        self.active_heads.remove(node_key);
    }

    fn apply_completed(&mut self, node_key: &str, backlog_id: Option<&str>) {
        let head = self
            .heads
            .entry(node_key.to_string())
            .or_insert_with(|| QueueHeadProjection::new(backlog_id));
        head.backlog_id = backlog_id.map(str::to_string).or(head.backlog_id.clone());
        head.transition(QueueHeadEvent::Completed);
        self.completed_heads.insert(node_key.to_string());
        if self.active_head.as_deref() == Some(node_key) {
            self.active_head = None;
        }
        self.active_heads.remove(node_key);
    }

    fn apply_worklist(&mut self, queue_hash: &str, entries: &[QueueWorklistEntry], active: bool) {
        if active {
            for entry in entries {
                let Some(node_key) = entry.node_key.as_deref() else {
                    continue;
                };
                if self.completed_heads.remove(node_key) {
                    self.heads.insert(
                        node_key.to_string(),
                        QueueHeadProjection::new(entry.backlog_id.as_deref()),
                    );
                    self.active_heads.remove(node_key);
                    if self.active_head.as_deref() == Some(node_key) {
                        self.active_head = None;
                    }
                }
            }
        }
        self.worklist_queue_hash = Some(queue_hash.to_string());
        self.worklist_active = active;
        self.worklist = if active { entries.to_vec() } else { Vec::new() };
    }

    fn apply_context_clear_event(
        &mut self,
        event: QueueContextClearEvent,
        fields: QueueContextClearFields<'_>,
        clear_epoch: u64,
        marked_secs: u64,
    ) {
        self.context_clear
            .apply_event(event, fields, clear_epoch, marked_secs);
    }

    /// (`#clearsupersedenotice`) Settle the context-clear window. A still-
    /// deferred clear retired with a reason was DROPPED, not delivered: record
    /// that as the projection's `superseded` notice so the editor can tell the
    /// operator, who otherwise sees nothing happen after pressing Clear.
    fn apply_context_clear_settled(
        &mut self,
        fields: QueueContextClearFields<'_>,
        clear_epoch: u64,
        marked_secs: u64,
        retired_reason: Option<&str>,
    ) {
        let retired_deferral = (clear_epoch >= self.context_clear.clear_epoch
            && matches!(self.context_clear.phase, QueueContextClearPhase::Deferred))
        .then(|| {
            (
                self.context_clear.source.clone(),
                self.context_clear.marked_secs,
            )
        });
        self.context_clear.apply_event(
            QueueContextClearEvent::Settled,
            fields,
            clear_epoch,
            marked_secs,
        );
        if let (Some((source, deferred_at)), Some(reason)) = (retired_deferral, retired_reason) {
            self.context_clear.superseded = Some(QueueContextClearSupersession {
                clear_epoch,
                target: fields.target.to_string(),
                source,
                reason: reason.to_string(),
                deferred_at,
                superseded_at: marked_secs,
            });
        }
    }

    fn apply_drain_stall_event(
        &mut self,
        event: QueueDrainStallEvent,
        fields: QueueDrainStallFields<'_>,
        stall_epoch: u64,
        event_secs: u64,
    ) {
        self.drain_stall
            .apply_event(event, fields, stall_epoch, event_secs);
    }
}

#[derive(Debug, Clone, Copy)]
struct QueueDrainStallFields<'a> {
    file: &'a str,
    cycle_id: Option<&'a str>,
    head_sha256: Option<&'a str>,
    drainable_head_count: Option<usize>,
    reason: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QueueDrainStallProjection {
    pub phase: QueueDrainStallPhase,
    pub file: String,
    pub cycle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha256: Option<String>,
    #[serde(default)]
    pub drainable_head_count: usize,
    pub stall_epoch: u64,
    pub recorded_secs: u64,
    pub cleared_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_reason: Option<String>,
}

impl QueueDrainStallProjection {
    fn apply_event(
        &mut self,
        event: QueueDrainStallEvent,
        fields: QueueDrainStallFields<'_>,
        stall_epoch: u64,
        event_secs: u64,
    ) {
        if stall_epoch < self.stall_epoch {
            return;
        }
        if let Some(next) = QueueDrainStallMachine::transition(self.phase, event) {
            self.phase = next;
            self.file = fields.file.to_string();
            self.stall_epoch = stall_epoch;
            match event {
                QueueDrainStallEvent::Recorded => {
                    self.cycle_id = fields.cycle_id.unwrap_or_default().to_string();
                    self.head_sha256 = fields.head_sha256.map(str::to_string);
                    self.drainable_head_count = fields.drainable_head_count.unwrap_or_default();
                    self.recorded_secs = event_secs;
                    self.cleared_secs = 0;
                    self.clear_reason = None;
                }
                QueueDrainStallEvent::Cleared => {
                    self.cleared_secs = event_secs;
                    self.clear_reason = fields.reason.map(str::to_string);
                }
            }
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.phase, QueueDrainStallPhase::Pending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QueueDrainStallPhase {
    #[default]
    Idle,
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueDrainStallEvent {
    Recorded,
    Cleared,
}

/// A lazily context whose **lifetime is part of its type** (`#stategraphjoin`).
///
/// Full rationale on the scope types themselves lives in [`agent_doc_state_scope`].
/// The short form: a shared context is necessary but not sufficient, because a bare
/// `&ThreadSafeContext` lets a cell join a graph with the wrong lifetime, and neither
/// direction is caught at runtime — both surface much later as a stale value.
///
/// The scope types live in the leaf crate [`agent_doc_state_scope`] so every crate
/// holding reactive state can name one.
///
/// They started here, but this crate depends on `agent-doc-turn` — so the crates
/// holding the remaining islands could not join a scope without a dependency cycle.
/// A leaf crate with nothing but `lazily` under it can be depended on from anywhere,
/// which is what makes the rule enforceable workspace-wide rather than in one crate.
/// Re-exported so existing `agent_doc_state_backbone::DocumentScope` paths keep
/// working.
pub use agent_doc_state_scope::{DocumentScope, ProcessScope, TurnScope};

/// Constructors for the nine document-scoped machines, as an extension trait.
///
/// It is a trait rather than an inherent `impl` because [`DocumentScope`] now lives in
/// the leaf crate `agent-doc-state-scope` (the orphan rule), and moving it there is
/// what let the crates below this one join a scope at all. The ergonomics are
/// unchanged for anyone who imports the trait; `Machine::new_in(&scope, ..)` remains
/// the direct form.
pub trait DocumentScopeMachines {
    fn queue_drain_stall(&self, initial: QueueDrainStallPhase) -> QueueDrainStallMachine;

    fn queue_context_clear(&self, initial: QueueContextClearPhase) -> QueueContextClearMachine;

    fn supervisor_recycle(&self, initial: SupervisorRecyclePhase) -> SupervisorRecycleMachine;

    fn route_submit(&self, initial: RouteSubmitPhase) -> RouteSubmitMachine;

    fn queue_head(&self, initial: QueueHeadPhase) -> QueueHeadMachine;

    fn transport_patch(&self, initial: TransportPatchPhase) -> TransportPatchMachine;

    fn actor_lifecycle(&self, initial: ActorLifecyclePhase) -> ActorLifecycleMachine;

    fn route_readiness(&self, initial: RouteReadinessPhase) -> RouteReadinessMachine;

    fn proof_gate(&self, initial: ProofGatePhase) -> ProofGateMachine;
}

impl DocumentScopeMachines for DocumentScope {
    fn queue_drain_stall(&self, initial: QueueDrainStallPhase) -> QueueDrainStallMachine {
        QueueDrainStallMachine::new_in(self, initial)
    }

    fn queue_context_clear(&self, initial: QueueContextClearPhase) -> QueueContextClearMachine {
        QueueContextClearMachine::new_in(self, initial)
    }

    fn supervisor_recycle(&self, initial: SupervisorRecyclePhase) -> SupervisorRecycleMachine {
        SupervisorRecycleMachine::new_in(self, initial)
    }

    fn route_submit(&self, initial: RouteSubmitPhase) -> RouteSubmitMachine {
        RouteSubmitMachine::new_in(self, initial)
    }

    fn queue_head(&self, initial: QueueHeadPhase) -> QueueHeadMachine {
        QueueHeadMachine::new_in(self, initial)
    }

    fn transport_patch(&self, initial: TransportPatchPhase) -> TransportPatchMachine {
        TransportPatchMachine::new_in(self, initial)
    }

    fn actor_lifecycle(&self, initial: ActorLifecyclePhase) -> ActorLifecycleMachine {
        ActorLifecycleMachine::new_in(self, initial)
    }

    fn route_readiness(&self, initial: RouteReadinessPhase) -> RouteReadinessMachine {
        RouteReadinessMachine::new_in(self, initial)
    }

    fn proof_gate(&self, initial: ProofGatePhase) -> ProofGateMachine {
        ProofGateMachine::new_in(self, initial)
    }
}

pub struct QueueDrainStallMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<QueueDrainStallPhase, QueueDrainStallEvent>,
}

impl QueueDrainStallMachine {
    pub fn new(initial: QueueDrainStallPhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_queue_drain_stall);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: QueueDrainStallPhase) -> Self {
        let machine =
            ThreadSafeStateMachine::new(scope.ctx(), initial, transition_queue_drain_stall);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> QueueDrainStallPhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: QueueDrainStallEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> QueueDrainStallPhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: QueueDrainStallPhase,
        event: QueueDrainStallEvent,
    ) -> Option<QueueDrainStallPhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_queue_drain_stall(
    _current: &QueueDrainStallPhase,
    event: &QueueDrainStallEvent,
) -> Option<QueueDrainStallPhase> {
    match event {
        QueueDrainStallEvent::Recorded => Some(QueueDrainStallPhase::Pending),
        QueueDrainStallEvent::Cleared => Some(QueueDrainStallPhase::Idle),
    }
}

#[derive(Debug, Clone, Copy)]
struct QueueContextClearFields<'a> {
    file: &'a str,
    target: &'a str,
    harness: &'a str,
    command: &'a str,
    source: Option<&'a str>,
    head_sha256: Option<&'a str>,
    head_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QueueContextClearProjection {
    pub phase: QueueContextClearPhase,
    pub file: String,
    pub target: String,
    pub harness: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_bytes: Option<usize>,
    pub clear_epoch: u64,
    pub marked_secs: u64,
    /// (`#clearsupersedenotice`) The most recent deferred clear that was
    /// retired WITHOUT being delivered. Replaced by the next supersession and
    /// cleared when a newer clear is deferred or started, so it always
    /// describes the operator's latest queued clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded: Option<QueueContextClearSupersession>,
}

/// (`#clearsupersedenotice`) A deferred operator clear dropped because the
/// operator continued the conversation before its turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueContextClearSupersession {
    /// Epoch of the dropped clear; editors notify once per epoch.
    pub clear_epoch: u64,
    /// Pane the clear was queued for.
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Why it was dropped (`newer_prompt`).
    pub reason: String,
    /// When the clear was (last) queued, Unix seconds.
    pub deferred_at: u64,
    /// When the supervisor dropped it, Unix seconds.
    pub superseded_at: u64,
}

impl QueueContextClearProjection {
    fn apply_event(
        &mut self,
        event: QueueContextClearEvent,
        fields: QueueContextClearFields<'_>,
        clear_epoch: u64,
        marked_secs: u64,
    ) {
        if clear_epoch < self.clear_epoch {
            return;
        }
        if let Some(next) = QueueContextClearMachine::transition(self.phase, event) {
            self.phase = next;
            self.file = fields.file.to_string();
            self.target = fields.target.to_string();
            self.harness = fields.harness.to_string();
            self.command = fields.command.to_string();
            self.source = fields.source.map(str::to_string);
            if matches!(
                event,
                QueueContextClearEvent::Deferred | QueueContextClearEvent::Started
            ) {
                self.head_sha256 = fields.head_sha256.map(str::to_string);
                self.head_bytes = fields.head_bytes;
            }
            self.clear_epoch = clear_epoch;
            self.marked_secs = marked_secs;
            // A newer queued or started clear supersedes any earlier
            // "your queued clear was dropped" notice.
            if matches!(
                event,
                QueueContextClearEvent::Deferred | QueueContextClearEvent::Started
            ) {
                self.superseded = None;
            }
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        match self.phase {
            QueueContextClearPhase::InFlight => QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS,
            QueueContextClearPhase::Deferred | QueueContextClearPhase::Idle => 0,
        }
    }

    pub fn is_pending_at(&self, now_secs: u64) -> bool {
        matches!(self.phase, QueueContextClearPhase::InFlight)
            && now_secs.saturating_sub(self.marked_secs) <= self.ttl_secs()
    }

    pub fn is_deferred_operator_clear(&self) -> bool {
        matches!(self.phase, QueueContextClearPhase::Deferred)
            && matches!(
                self.source.as_deref(),
                Some(
                    QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED
                        | QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED
                )
            )
    }

    /// (`#clearqueuedliveturn`) A deferred operator clear queued behind a live
    /// harness turn (no auto-queue loop involved).
    pub fn is_live_turn_deferred_operator_clear(&self) -> bool {
        matches!(self.phase, QueueContextClearPhase::Deferred)
            && self.source.as_deref()
                == Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED)
    }

    pub fn is_manual_operator_clear_cooldown(&self) -> bool {
        matches!(self.phase, QueueContextClearPhase::InFlight)
            && self.source.as_deref() == Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_MANUAL_COOLDOWN)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QueueContextClearPhase {
    #[default]
    Idle,
    Deferred,
    InFlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueContextClearEvent {
    Deferred,
    Started,
    Settled,
}

pub struct QueueContextClearMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<QueueContextClearPhase, QueueContextClearEvent>,
}

impl QueueContextClearMachine {
    pub fn new(initial: QueueContextClearPhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_queue_context_clear);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: QueueContextClearPhase) -> Self {
        let machine =
            ThreadSafeStateMachine::new(scope.ctx(), initial, transition_queue_context_clear);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> QueueContextClearPhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: QueueContextClearEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> QueueContextClearPhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: QueueContextClearPhase,
        event: QueueContextClearEvent,
    ) -> Option<QueueContextClearPhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_queue_context_clear(
    _current: &QueueContextClearPhase,
    event: &QueueContextClearEvent,
) -> Option<QueueContextClearPhase> {
    match event {
        QueueContextClearEvent::Deferred => Some(QueueContextClearPhase::Deferred),
        QueueContextClearEvent::Started => Some(QueueContextClearPhase::InFlight),
        QueueContextClearEvent::Settled => Some(QueueContextClearPhase::Idle),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueWorklistEntryKind {
    Prompt,
    Preset,
    Dispatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueWorklistEntry {
    pub kind: QueueWorklistEntryKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog_id: Option<String>,
    pub drainable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueHeadProjection {
    pub phase: QueueHeadPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    pub drainable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_reason: Option<String>,
}

impl QueueHeadProjection {
    fn new(backlog_id: Option<&str>) -> Self {
        Self {
            phase: QueueHeadPhase::Pending,
            backlog_id: backlog_id.map(str::to_string),
            prompt_text: None,
            drainable: false,
            defer_reason: None,
        }
    }

    fn transition(&mut self, event: QueueHeadEvent) -> bool {
        if let Some(next) = QueueHeadMachine::transition(self.phase, event) {
            self.phase = next;
            true
        } else {
            false
        }
    }
}

fn turn_steering_projection_is_none(steering: &TurnSteeringProjection) -> bool {
    !steering.is_present() && !steering.has_observation_receipt()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CloseoutProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<CloseoutOwnerProjection>,
    /// Newest complete turn-intent checkpoint from the state ledger. Normal
    /// execution reads this projection; filesystem projections are recovery-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_intent_checkpoint: Option<TurnIntentCheckpointProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<CyclePhase>,
    /// Monotonic proof frontier for the current immutable response intent.
    /// Retry/reconnect events never move this state backward or create a new
    /// intent; stronger durable facts prove the intervening stages in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_phase: Option<write_pipeline::DocumentWritePhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_file_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_snapshot_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_response: Option<CapturedResponseProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_response_retired_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_draft: Option<ResponseDraftProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_draft_clear_reason: Option<String>,
    #[serde(default)]
    pub capture_replayed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_cell: Option<ResponseCellProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub session_check_passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracked_work_maintenance_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoned_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_response: Option<PendingResponseProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_response_clear_reason: Option<String>,
    #[serde(default, skip_serializing_if = "turn_steering_projection_is_none")]
    pub realtime_steering: TurnSteeringProjection,
    #[serde(
        default,
        alias = "pending_semantic_merge_acks",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub semantic_merge_conflict_advisories: Vec<DocumentCellMergeConflictProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnIntentCheckpointProjection {
    pub cycle_id: String,
    pub checkpoint_sequence: u64,
    pub state_sha256: String,
    pub state_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseDraftProjection {
    pub cycle_id: String,
    pub checkpoint_id: String,
    pub checkpoint_count: u64,
    pub response_sha256: String,
    pub response_body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_hash: Option<String>,
}

impl CloseoutProjection {
    /// Decide a closeout-owner compare-and-swap from the Lazily projection.
    ///
    /// The caller supplies process liveness as typed evidence; the decision never
    /// consults SQLite or a filesystem lock. The document actor must serialize
    /// this decision with the resulting `CloseoutOwnerClaimed` fact append.
    pub fn decide_owner_claim(
        &self,
        request: &CloseoutOwnerClaimRequest,
        current_owner_alive: Option<bool>,
    ) -> CloseoutOwnerClaimOutcome {
        self.decide_owner_claim_with_authorization(
            request,
            current_owner_alive,
            &CloseoutOwnerClaimAuthorization::Exclusive,
        )
    }

    /// Decide a closeout-owner transition from the current projection.
    ///
    /// Ordinary callers are mutually exclusive. The one exception is an exact
    /// retained continuation: once the reactive document projection proves the
    /// pinned capture ready, its captured-finalize worker continues the same
    /// logical closeout instead of competing with the foreground worker that
    /// created it.
    pub fn decide_owner_claim_with_authorization(
        &self,
        request: &CloseoutOwnerClaimRequest,
        current_owner_alive: Option<bool>,
        authorization: &CloseoutOwnerClaimAuthorization,
    ) -> CloseoutOwnerClaimOutcome {
        let Some(cycle_id) = self.cycle_id.as_deref() else {
            return CloseoutOwnerClaimOutcome::CycleSuperseded;
        };
        if !self.phase.is_some_and(CyclePhase::is_open)
            || request
                .expected_cycle_id
                .as_deref()
                .is_some_and(|expected| expected != cycle_id)
        {
            return CloseoutOwnerClaimOutcome::CycleSuperseded;
        }

        // `#closeoutterminalreactive`: ask the derived facts before the clock.
        // `release_reason` answers "superseded by a new turn" and "owner process
        // is gone" first, and only falls through to lease expiry as the stopgap.
        // Previously this consulted `is_active_at` directly, so an owner claimed
        // during a turn that had since closed still blocked the next turn for
        // the full lease — a timeout standing in for a fact already known.
        if let Some(owner) = self.owner.as_ref() {
            let exact_owner_identity = owner.owner_id == request.owner_id
                && owner.owner_pid == request.owner_pid
                && owner.role == request.role;
            let authorized_handoff = owner.owner_id != request.owner_id
                && authorization.authorizes_retained_continuation_handoff(self, owner, request);
            if !exact_owner_identity
                && !authorized_handoff
                && owner
                    .release_reason(
                        cycle_id,
                        request.now_secs,
                        current_owner_alive,
                        request.allow_dead_owner_takeover,
                    )
                    .is_none()
            {
                return CloseoutOwnerClaimOutcome::HeldByOther(owner.clone());
            }
        }

        let owner_token = self
            .owner
            .as_ref()
            .filter(|owner| {
                owner.cycle_id == cycle_id
                    && owner.owner_id == request.owner_id
                    && owner.owner_pid == request.owner_pid
                    && owner.role == request.role
            })
            .map(|owner| owner.owner_token.clone())
            .unwrap_or_default();
        CloseoutOwnerClaimOutcome::Acquired(CloseoutOwnerProjection {
            cycle_id: cycle_id.to_string(),
            owner_id: request.owner_id.clone(),
            owner_token,
            owner_pid: request.owner_pid,
            role: request.role.clone(),
            claimed_secs: request.now_secs,
            expires_secs: request.now_secs.saturating_add(request.lease_secs.max(1)),
        })
    }

    pub fn owner_release_matches(
        &self,
        cycle_id: &str,
        owner_id: &str,
        owner_token: &str,
        owner_pid: u32,
        role: &str,
    ) -> bool {
        self.owner.as_ref().is_some_and(|owner| {
            owner.cycle_id == cycle_id
                && owner.owner_id == owner_id
                && !owner.owner_token.is_empty()
                && owner.owner_token == owner_token
                && owner.owner_pid == owner_pid
                && owner.role == role
        })
    }

    /// A pre-commit lifecycle fact (`ResponseCaptured`, `WriteApplied`,
    /// `ResponseCellAdded`) for ANOTHER cycle that names the exact content the
    /// projected cycle already committed is a replay of already-committed work,
    /// never a new cycle. Same-cycle facts stay admitted (repair legitimately
    /// captures against a committed cycle whose snapshot lags HEAD) and cannot
    /// regress the phase: the cycle machine refuses `Committed` → open.
    ///
    /// `#closeoutcommitfactmissing` (fpe.md, 2026-09-30): `CommitObserved` for
    /// synthetic-1790730269723 landed, then the retained closeout appended the
    /// older cycle's capture (same response, file hash = the committed content)
    /// and the synthetic capture + an unapplied response cell. Each reset or
    /// re-opened the projection, which ended at `write_applied` /
    /// `intent_captured` / `session_check_passed=false` while the turn-intent
    /// checkpoint and terminal proof said committed, and the route treated the
    /// finished cycle as open (`#fpenoop`).
    fn is_post_commit_replay(&self, cycle_id: &str, content_hash: Option<&str>) -> bool {
        if self.phase != Some(CyclePhase::Committed) || self.cycle_id.as_deref() == Some(cycle_id) {
            return false;
        }
        let committed_hash = self
            .commit
            .as_deref()
            .and_then(|commit| commit.strip_prefix("content:"));
        content_hash.is_some_and(|hash| committed_hash == Some(hash))
    }

    fn refresh_capture_content_hashes(
        &mut self,
        cycle_id: &str,
        file_hash: Option<&str>,
        snapshot_hash: Option<&str>,
    ) {
        if self.cycle_id.as_deref() != Some(cycle_id) {
            return;
        }
        if let Some(file_hash) = file_hash {
            self.response_file_hash = Some(file_hash.to_string());
        }
        if let Some(snapshot_hash) = snapshot_hash {
            self.response_snapshot_hash = Some(snapshot_hash.to_string());
        }
        if let Some(capture) = self.captured_response.as_mut()
            && capture.cycle_id == cycle_id
        {
            if let Some(file_hash) = file_hash {
                capture.file_hash = Some(file_hash.to_string());
            }
            if let Some(snapshot_hash) = snapshot_hash {
                capture.snapshot_hash = Some(snapshot_hash.to_string());
            }
        }
    }

    fn prove_write_through(&mut self, target: write_pipeline::DocumentWritePhase) {
        use write_pipeline::{DocumentWriteEvent as Event, DocumentWritePhase as Phase};

        let mut current = self.write_phase.unwrap_or(Phase::IntentCaptured);
        while current < target {
            let event = match current {
                Phase::IntentCaptured => Event::CanonicalApplied,
                Phase::CanonicalApplied => Event::ReplicaAccepted,
                Phase::ReplicaAccepted => Event::ReplicaVisible,
                Phase::ReplicaVisible => Event::DiskProjected,
                Phase::DiskProjected => Event::Committed,
                Phase::Committed => break,
            };
            let Some(next) = write_pipeline::transition_document_write(&current, &event) else {
                break;
            };
            current = next;
        }
        self.write_phase = Some(current);
    }

    fn apply_cycle_event(&mut self, cycle_id: &str, event: CycleEvent) {
        if self.cycle_id.as_deref() != Some(cycle_id) || matches!(event, CycleEvent::StartPreflight)
        {
            if self.cycle_id.as_deref() != Some(cycle_id) {
                // Every field below is evidence about one immutable turn intent.
                // Carrying any of it into a new cycle creates a projection whose
                // phase names the new cycle while its proofs still describe the
                // old one.
                // The checkpoint event is appended before the typed transition
                // event, so it may already describe this new cycle. Keep it;
                // `load` validates the checkpoint cycle against the projection.
                self.session_id = None;
                self.owner = None;
                self.write_phase = None;
                self.capture_id = None;
                self.response_sha256 = None;
                self.response_file_hash = None;
                self.response_snapshot_hash = None;
                self.captured_response = None;
                self.pending_response = None;
                self.pending_response_clear_reason = None;
                self.captured_response_retired_reason = None;
                self.response_draft = None;
                self.response_draft_clear_reason = None;
                self.capture_replayed = false;
                self.patch_id = None;
                self.response_cell = None;
                self.commit = None;
                self.session_check_passed = false;
                self.tracked_work_maintenance_required = None;
                self.abandoned_reason = None;
                self.semantic_merge_conflict_advisories.clear();
            }
            self.cycle_id = Some(cycle_id.to_string());
            self.phase = Some(CyclePhase::PreflightStarted);
            self.session_check_passed = false;
            self.response_file_hash = None;
            self.response_snapshot_hash = None;
            self.captured_response = None;
            self.owner = None;
            self.response_cell = None;
            self.write_phase = None;
            self.realtime_steering = TurnSteeringProjection::none();
        }
        let current = self.phase.unwrap_or(CyclePhase::PreflightStarted);
        if let Some(next) = CyclePhaseMachine::transition(current, event) {
            self.phase = Some(next);
        }
    }

    fn clear_pending_response_for_cycle(&mut self, cycle_id: &str, reason: &str) {
        if self.cycle_id.as_deref() == Some(cycle_id)
            && self
                .pending_response
                .as_ref()
                .is_none_or(|pending| pending.cycle_id == cycle_id)
        {
            self.pending_response = None;
            self.pending_response_clear_reason = Some(reason.to_string());
        }
    }

    fn apply_semantic_merge_conflict_advisory(
        &mut self,
        component: &str,
        id: &str,
        reason: &str,
        detail: &str,
        recorded_cycle_id: Option<&str>,
    ) {
        if let Some(existing) =
            self.semantic_merge_conflict_advisories
                .iter_mut()
                .find(|existing| {
                    existing.component == component
                        && existing.id == id
                        && existing.reason == reason
                })
        {
            existing.detail = detail.to_string();
            existing.recorded_cycle_id = recorded_cycle_id.map(str::to_string);
            return;
        }
        self.semantic_merge_conflict_advisories
            .push(DocumentCellMergeConflictProjection {
                component: component.to_string(),
                id: id.to_string(),
                reason: reason.to_string(),
                detail: detail.to_string(),
                recorded_cycle_id: recorded_cycle_id.map(str::to_string),
            });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseCellProjection {
    pub operation_id: String,
    pub cell_id: String,
    pub response_sha256: String,
    pub content_hash: String,
    pub applied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingResponseProjection {
    pub cycle_id: String,
    pub capture_id: String,
    pub response_sha256: String,
    pub response_body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedResponseProjection {
    pub cycle_id: String,
    pub capture_id: String,
    pub response_sha256: String,
    pub response_body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_plan_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseoutOwnerProjection {
    pub cycle_id: String,
    pub owner_id: String,
    #[serde(default)]
    pub owner_token: String,
    pub owner_pid: u32,
    pub role: String,
    pub claimed_secs: u64,
    pub expires_secs: u64,
}

/// Why an incumbent closeout owner stopped blocking a new claim.
///
/// `#closeoutterminalreactive`: the release reason is part of the decision, not
/// a log line reconstructed afterwards, because the two reasons mean opposite
/// things. `SupersededByNewTurn` is the system working — the turn advanced and
/// the old settlement is moot. `LeaseExpired` is the **stopgap firing**: a clock
/// released something a derived fact should have released first. Surfacing them
/// as distinct values is what lets the timeout be feedback rather than the
/// mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloseoutOwnerRelease {
    /// The owner belongs to a turn that is no longer the open one.
    SupersededByNewTurn,
    /// The owner's process is gone and takeover was permitted.
    OwnerProcessGone,
    /// The lease ran out. The backstop — should never be the reason in a
    /// healthy system.
    LeaseExpired,
}

impl CloseoutOwnerRelease {
    pub const fn token(self) -> &'static str {
        match self {
            Self::SupersededByNewTurn => "superseded_by_new_turn",
            Self::OwnerProcessGone => "owner_process_gone",
            Self::LeaseExpired => "lease_expired",
        }
    }

    /// True when the clock, rather than a derived fact, is what freed the claim.
    ///
    /// A healthy system never answers `true` here; when it does, that is the
    /// feedback signal that a supersession path is missing.
    pub const fn is_stopgap(self) -> bool {
        matches!(self, Self::LeaseExpired)
    }
}

impl CloseoutOwnerProjection {
    pub fn is_active_at(&self, now_secs: u64) -> bool {
        now_secs < self.expires_secs
    }

    /// Whether this owner's claim still belongs to the open turn.
    pub fn belongs_to_cycle(&self, open_cycle_id: &str) -> bool {
        self.cycle_id == open_cycle_id
    }

    /// Why this owner does **not** block a new claim, or `None` if it does.
    ///
    /// Ordered so the derived facts answer first and the clock answers last
    /// (`#closeoutterminalreactive`). The turn check is the one that matters:
    /// an owner claimed during a turn that has since closed is moot the instant
    /// the next turn opens, and waiting out its lease is waiting on a guess for
    /// a fact already known. That is the 2026-07-26 wedge — a `session-check`
    /// probe from a superseded turn blocked every later probe until its lease
    /// ran out, and the refusal it produced told the operator to re-run the
    /// blocked command.
    pub fn release_reason(
        &self,
        open_cycle_id: &str,
        now_secs: u64,
        owner_alive: Option<bool>,
        allow_dead_owner_takeover: bool,
    ) -> Option<CloseoutOwnerRelease> {
        if !self.belongs_to_cycle(open_cycle_id) {
            return Some(CloseoutOwnerRelease::SupersededByNewTurn);
        }
        if allow_dead_owner_takeover && owner_alive == Some(false) {
            return Some(CloseoutOwnerRelease::OwnerProcessGone);
        }
        if !self.is_active_at(now_secs) {
            return Some(CloseoutOwnerRelease::LeaseExpired);
        }
        None
    }
}

/// Lease for a foreground owner that is actually writing a closeout.
///
/// Long on purpose: a real write closeout can take minutes, and stealing it
/// mid-flight is worse than waiting.
pub const CLOSEOUT_OWNER_LEASE_SECS: u64 = 300;

/// Lease for a **status-only** recovery probe (`session-check`).
///
/// `#closeoutwaitchurn`: `session-check` is status-only — its own refusal text
/// says so — but it claimed the full write-closeout lease. So a probe that
/// lingered blocked every subsequent probe for five minutes, and the refusal it
/// produced told the operator to run *that same command* again. The advice
/// manufactured the contention it was reporting, which is how a bounded wait
/// turns into a poll loop.
///
/// Observed 2026-07-26 on `tasks/agent-doc/agent-doc-bugs2.md`: a live
/// `agent-doc session-check` pid held `role=session_check_recovery` for 300s
/// while every retry failed against it.
///
/// Short because the probe's own work is short. If one genuinely needs longer
/// it renews; if it wedges, the next probe reclaims it in seconds instead of
/// minutes.
pub const CLOSEOUT_RECOVERY_LEASE_SECS: u64 = 20;

/// The role that marks a status-only `session-check` recovery claim.
pub const CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY: &str = "session_check_recovery";

/// Lease duration for `role`.
///
/// Scoped by role rather than fixed, because "how long may this owner block
/// everyone else" is a property of what the owner is doing, not of the lock.
pub fn closeout_owner_lease_secs(role: &str) -> u64 {
    match role {
        CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY => CLOSEOUT_RECOVERY_LEASE_SECS,
        _ => CLOSEOUT_OWNER_LEASE_SECS,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseoutOwnerClaimRequest {
    /// `None` claims the currently open cycle. Recovery supplies the exact
    /// captured cycle so a stale worker cannot claim a successor turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_cycle_id: Option<String>,
    pub owner_id: String,
    pub owner_pid: u32,
    pub role: String,
    pub now_secs: u64,
    pub lease_secs: u64,
    #[serde(default)]
    pub allow_dead_owner_takeover: bool,
}

pub const CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE: &str = "foreground_finalize";
pub const CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME: &str = "captured_finalize_resume";

/// Projection-derived authority for a closeout owner transition.
///
/// This is deliberately not a field on [`CloseoutOwnerClaimRequest`]: callers
/// cannot request a handoff. The controller derives it from the exact retained
/// continuation projection and the state backbone validates its capture
/// identity against the current cycle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CloseoutOwnerClaimAuthorization {
    #[default]
    Exclusive,
    RetainedContinuation {
        cycle_id: String,
        capture_id: String,
        response_sha256: String,
    },
}

impl CloseoutOwnerClaimAuthorization {
    /// `#resumemaintrace`: an exact retained continuation succeeds only a
    /// foreground owner that has left its document apply transaction.
    ///
    /// A live `respond`/`write --commit` holds the document's queue apply
    /// capability from its first mutation through response, queue lifecycle,
    /// and commit. A continuation that took the closeout lease from it could
    /// not mutate anything (its own apply acquisition is refused as
    /// `queue mutation deferred`), while the displaced foreground's next fenced
    /// effect observed a lost lease (`closeout owner lease ... was lost`,
    /// `terminal closeout effect did not close the owned cycle`). Both sides
    /// failed one closeout that the foreground was completing.
    ///
    /// `live_apply_holder_pid` is the pid of the live process that holds the
    /// document's apply transaction, if any. When it is the incumbent
    /// foreground owner's pid, the handoff is withheld and the continuation is
    /// ordinary mutually-exclusive recovery again: it waits on the
    /// foreground's release (or the cycle's terminal edge), never a lease
    /// timer.
    #[must_use]
    pub fn yield_to_incumbent_apply_transaction(
        self,
        incumbent: Option<&CloseoutOwnerProjection>,
        live_apply_holder_pid: Option<u32>,
    ) -> Self {
        let incumbent_in_transaction = incumbent.is_some_and(|owner| {
            owner.role == CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE
                && live_apply_holder_pid == Some(owner.owner_pid)
        });
        match self {
            Self::RetainedContinuation { .. } if incumbent_in_transaction => Self::Exclusive,
            other => other,
        }
    }

    fn authorizes_retained_continuation_handoff(
        &self,
        closeout: &CloseoutProjection,
        owner: &CloseoutOwnerProjection,
        request: &CloseoutOwnerClaimRequest,
    ) -> bool {
        let Self::RetainedContinuation {
            cycle_id,
            capture_id,
            response_sha256,
        } = self
        else {
            return false;
        };
        owner.role == CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE
            && request.role == CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME
            && closeout.cycle_id.as_deref() == Some(cycle_id.as_str())
            && closeout.capture_id.as_deref() == Some(capture_id.as_str())
            && closeout.response_sha256.as_deref() == Some(response_sha256.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseoutOwnerClaimOutcome {
    Acquired(CloseoutOwnerProjection),
    HeldByOther(CloseoutOwnerProjection),
    CycleSuperseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentCellMergeConflictProjection {
    pub component: String,
    pub id: String,
    pub reason: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_cycle_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TransportProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub patches: BTreeMap<String, TransportPatchProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rejected_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_unproven_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_retry_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_disk_reason: Option<String>,
    #[serde(skip)]
    receipt_projection: ReceiptProjection,
}

impl PartialEq for TransportProjection {
    fn eq(&self, other: &Self) -> bool {
        self.editor_generation == other.editor_generation
            && self.patches == other.patches
            && self.last_rejected_reason == other.last_rejected_reason
            && self.last_unproven_reason == other.last_unproven_reason
            && self.last_retry_reason == other.last_retry_reason
            && self.force_disk_reason == other.force_disk_reason
    }
}

impl Eq for TransportProjection {}

impl TransportProjection {
    fn apply_patch_event(
        &mut self,
        patch_id: &str,
        event: TransportPatchEvent,
        actor_generation: u64,
    ) -> bool {
        self.apply_patch_phase_event(patch_id, event, actor_generation)
    }

    fn apply_patch_applied_receipt(&mut self, patch_id: &str, actor_generation: u64) -> bool {
        self.apply_patch_receipt(
            patch_id,
            actor_generation,
            ReceiptOutcome::Applied,
            None,
            TransportPatchEvent::PatchApplied,
        )
    }

    fn apply_patch_rejected_receipt(
        &mut self,
        patch_id: &str,
        actor_generation: u64,
        reason: &str,
    ) -> bool {
        self.apply_patch_receipt(
            patch_id,
            actor_generation,
            ReceiptOutcome::Rejected,
            Some(reason),
            TransportPatchEvent::PatchRejected,
        )
    }

    pub fn patch_terminal_receipt_outcome(&self, patch_id: &str) -> Option<ReceiptOutcome> {
        self.receipt_projection
            .terminal_for(patch_id)
            .map(|receipt| receipt.outcome)
            .or_else(|| {
                self.patches
                    .get(patch_id)
                    .and_then(|patch| patch.phase.terminal_receipt_outcome())
            })
    }

    fn apply_patch_receipt(
        &mut self,
        patch_id: &str,
        actor_generation: u64,
        outcome: ReceiptOutcome,
        reason: Option<&str>,
        phase_event: TransportPatchEvent,
    ) -> bool {
        if let Some(existing) = self.patch_terminal_receipt_outcome(patch_id)
            && existing != outcome
        {
            return false;
        }

        let receipt = match outcome {
            ReceiptOutcome::Applied => CausalReceipt::applied(
                patch_receipt_id(patch_id, actor_generation, outcome),
                patch_id,
                "agent-doc.editor-ipc-bridge",
                actor_generation,
            ),
            ReceiptOutcome::Rejected => {
                let receipt = CausalReceipt::rejected(
                    patch_receipt_id(patch_id, actor_generation, outcome),
                    patch_id,
                    "agent-doc.editor-ipc-bridge",
                    actor_generation,
                );
                match reason {
                    Some(reason) => receipt.with_reason(reason),
                    None => receipt,
                }
            }
            ReceiptOutcome::Observed | ReceiptOutcome::Accepted => return false,
        };

        match self
            .receipt_projection
            .observe(self.editor_generation, receipt)
        {
            ReceiptApplyStatus::Recorded | ReceiptApplyStatus::Duplicate => {
                self.apply_patch_phase_event(patch_id, phase_event, actor_generation)
            }
            ReceiptApplyStatus::StaleGeneration { .. }
            | ReceiptApplyStatus::TerminalConflict { .. } => false,
        }
    }

    fn apply_patch_phase_event(
        &mut self,
        patch_id: &str,
        event: TransportPatchEvent,
        actor_generation: u64,
    ) -> bool {
        self.editor_generation = Some(actor_generation);
        let patch =
            self.patches
                .entry(patch_id.to_string())
                .or_insert_with(|| TransportPatchProjection {
                    phase: TransportPatchPhase::Queued,
                    actor_generation,
                });
        patch.actor_generation = actor_generation;
        if let Some(next) = TransportPatchMachine::transition(patch.phase, event) {
            patch.phase = next;
            true
        } else {
            false
        }
    }
}

fn patch_receipt_id(patch_id: &str, actor_generation: u64, outcome: ReceiptOutcome) -> String {
    let outcome = match outcome {
        ReceiptOutcome::Observed => "observed",
        ReceiptOutcome::Accepted => "accepted",
        ReceiptOutcome::Applied => "applied",
        ReceiptOutcome::Rejected => "rejected",
    };
    format!("agent-doc-editor:{patch_id}:{actor_generation}:{outcome}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VisibleWriteProjection {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub commit_candidates: BTreeMap<String, VisibleWriteCommitCandidateProjection>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub materialized_carry_forward:
        BTreeMap<String, VisibleWriteMaterializedCarryForwardProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_model_revision: Option<u64>,
}

impl VisibleWriteProjection {
    pub fn observe_commit_candidate(
        &mut self,
        patch_id: &str,
        model_revision: u64,
        editor_visible_hash: &str,
        commit_candidate_hash: &str,
        commit_candidate_content: Option<&str>,
        source: &str,
    ) {
        let current_revision = self
            .commit_candidates
            .get(commit_candidate_hash)
            .map(|candidate| candidate.model_revision);
        if current_revision.is_some_and(|current| current > model_revision) {
            return;
        }
        self.latest_model_revision = Some(
            self.latest_model_revision
                .unwrap_or_default()
                .max(model_revision),
        );
        self.commit_candidates.insert(
            commit_candidate_hash.to_string(),
            VisibleWriteCommitCandidateProjection {
                patch_id: patch_id.to_string(),
                model_revision,
                editor_visible_hash: editor_visible_hash.to_string(),
                commit_candidate_hash: commit_candidate_hash.to_string(),
                commit_candidate_content: commit_candidate_content.map(str::to_string),
                source: source.to_string(),
            },
        );
    }

    /// Apply a `VisibleWriteCommitCandidateRetired` fact
    /// (`#visiblecandidateretention`).
    ///
    /// Removes the candidate only while the retired revision still covers it,
    /// so a later re-observation of the same content (a fresh editor
    /// publication at a higher revision) stays electable. `latest_model_revision`
    /// is deliberately untouched: it is a running max, and retirement never
    /// covers the newest candidate (see [`Self::superseded_commit_candidates`]),
    /// so the max survives both this fold and retention's row deletion.
    pub fn retire_commit_candidate(&mut self, commit_candidate_hash: &str, model_revision: u64) {
        if self
            .commit_candidates
            .get(commit_candidate_hash)
            .is_some_and(|candidate| candidate.model_revision <= model_revision)
        {
            self.commit_candidates.remove(commit_candidate_hash);
        }
    }

    /// The candidates a converged write has superseded
    /// (`#visiblecandidateretention`).
    ///
    /// The superseding candidate is the newest applied candidate whose exact
    /// content `converged_target_hash` names. `content_hash` answers a
    /// candidate's image hash in the hash `DocumentWriteConverged::target_hash`
    /// uses, or `None` when the image is absent or not hashed yet (such a
    /// candidate cannot supersede, but can still be superseded). Every candidate with a
    /// strictly lower `model_revision` is retired: the editor visibly applied a
    /// later patch, and that later write converged, so an older image can no
    /// longer prove what the editor shows. A candidate newer than the
    /// superseding one (a write still in flight) is never touched, and neither
    /// is the superseding candidate itself, which remains the editor-visible
    /// proof of the converged content.
    ///
    /// The candidate key is the hash of the *normalized* content while the
    /// converged target hash is over the raw content, so the match needs a
    /// hash of each candidate image; the caller owns hashing (and memoizing)
    /// it. Candidates are asked newest-first and the search stops at the first
    /// match, so older images are never hashed. After the first retirement a
    /// document holds only its superseding candidate plus in-flight ones.
    pub fn superseded_commit_candidates(
        &self,
        transport: &TransportProjection,
        converged_target_hash: &str,
        mut content_hash: impl FnMut(&VisibleWriteCommitCandidateProjection) -> Option<String>,
    ) -> Vec<VisibleWriteCommitCandidateRetirement> {
        if self.commit_candidates.len() < 2 {
            return Vec::new();
        }
        let mut newest_first = self.commit_candidates.values().collect::<Vec<_>>();
        newest_first.sort_by(|left, right| {
            right
                .model_revision
                .cmp(&left.model_revision)
                .then_with(|| right.commit_candidate_hash.cmp(&left.commit_candidate_hash))
        });
        let Some(superseding) = newest_first.iter().copied().find(|candidate| {
            transport
                .patches
                .get(&candidate.patch_id)
                .is_some_and(|patch| patch.phase.is_applied())
                && content_hash(candidate)
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(converged_target_hash))
        }) else {
            return Vec::new();
        };
        newest_first
            .into_iter()
            .filter(|candidate| candidate.model_revision < superseding.model_revision)
            .map(|candidate| VisibleWriteCommitCandidateRetirement {
                commit_candidate_hash: candidate.commit_candidate_hash.clone(),
                model_revision: candidate.model_revision,
                superseded_by_commit_candidate_hash: superseding.commit_candidate_hash.clone(),
                superseded_by_model_revision: superseding.model_revision,
                converged_target_hash: converged_target_hash.to_string(),
            })
            .collect()
    }

    pub fn applied_candidate<'a>(
        &'a self,
        transport: &'a TransportProjection,
        commit_candidate_hash: &str,
    ) -> Option<&'a VisibleWriteCommitCandidateProjection> {
        self.commit_candidates
            .get(commit_candidate_hash)
            .filter(|candidate| {
                transport
                    .patches
                    .get(&candidate.patch_id)
                    .is_some_and(|patch| patch.phase.is_applied())
            })
    }

    pub fn applied_candidate_for_patch<'a>(
        &'a self,
        transport: &'a TransportProjection,
        patch_id: &str,
    ) -> Option<&'a VisibleWriteCommitCandidateProjection> {
        self.commit_candidates
            .values()
            .filter(|candidate| candidate.patch_id == patch_id)
            .filter(|candidate| {
                transport
                    .patches
                    .get(&candidate.patch_id)
                    .is_some_and(|patch| patch.phase.is_applied())
            })
            .max_by_key(|candidate| candidate.model_revision)
    }

    pub fn observe_materialized_carry_forward(
        &mut self,
        model_revision: u64,
        live_buffer_hash: &str,
        file_content_hash: &str,
        commit_candidate_hash: &str,
        source: &str,
    ) {
        let current_revision = self
            .materialized_carry_forward
            .get(commit_candidate_hash)
            .map(|proof| proof.model_revision);
        if current_revision.is_some_and(|current| current > model_revision) {
            return;
        }
        self.latest_model_revision = Some(
            self.latest_model_revision
                .unwrap_or_default()
                .max(model_revision),
        );
        self.materialized_carry_forward.insert(
            commit_candidate_hash.to_string(),
            VisibleWriteMaterializedCarryForwardProjection {
                model_revision,
                live_buffer_hash: live_buffer_hash.to_string(),
                file_content_hash: file_content_hash.to_string(),
                commit_candidate_hash: commit_candidate_hash.to_string(),
                source: source.to_string(),
            },
        );
    }

    pub fn materialized_carry_forward(
        &self,
        commit_candidate_hash: &str,
        file_content_hash: &str,
        live_buffer_hash: &str,
    ) -> Option<&VisibleWriteMaterializedCarryForwardProjection> {
        self.materialized_carry_forward
            .get(commit_candidate_hash)
            .filter(|proof| {
                proof
                    .file_content_hash
                    .eq_ignore_ascii_case(file_content_hash)
                    && proof
                        .live_buffer_hash
                        .eq_ignore_ascii_case(live_buffer_hash)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleWriteCommitCandidateProjection {
    pub patch_id: String,
    pub model_revision: u64,
    pub editor_visible_hash: String,
    pub commit_candidate_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_candidate_content: Option<String>,
    pub source: String,
}

/// One candidate [`VisibleWriteProjection::superseded_commit_candidates`]
/// found superseded, ready to record as a
/// [`StateFact::VisibleWriteCommitCandidateRetired`] (`#visiblecandidateretention`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleWriteCommitCandidateRetirement {
    pub commit_candidate_hash: String,
    pub model_revision: u64,
    pub superseded_by_commit_candidate_hash: String,
    pub superseded_by_model_revision: u64,
    pub converged_target_hash: String,
}

impl VisibleWriteCommitCandidateRetirement {
    /// The retirement as a durable event. The id is a pure function of the
    /// retired `(document, candidate, revision)`, so re-deriving the same
    /// retirement after a reload deduplicates on the ledger's unique event id.
    pub fn into_event(self, document_hash: &str, source: &str) -> StateEvent {
        StateEvent::new(
            format!(
                "visible-write-candidate-retired-{document_hash}-{}-{}",
                self.commit_candidate_hash, self.model_revision
            ),
            StateFact::VisibleWriteCommitCandidateRetired {
                document_hash: document_hash.to_string(),
                commit_candidate_hash: self.commit_candidate_hash,
                model_revision: self.model_revision,
                superseded_by_commit_candidate_hash: self.superseded_by_commit_candidate_hash,
                superseded_by_model_revision: self.superseded_by_model_revision,
                converged_target_hash: self.converged_target_hash,
                source: source.to_string(),
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleWriteMaterializedCarryForwardProjection {
    pub model_revision: u64,
    pub live_buffer_hash: String,
    pub file_content_hash: String,
    pub commit_candidate_hash: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportPatchProjection {
    pub phase: TransportPatchPhase,
    pub actor_generation: u64,
}

/// Pane→document host binding for a single document (`#xdocsuper1`/`#xdocsuper3`).
///
/// `pane_session` is the route-owned supervisor pane/session currently hosting
/// the document, `lease_epoch` is the supervisor lease incarnation that hosted
/// it, and `hosting_epoch` is the monotonic per-document counter that gates the
/// queue overlay. The counter advances on every fresh host / document switch so
/// queue facts from a prior hosting become no-ops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorHostingProjection {
    pub pane_session: String,
    pub lease_epoch: u64,
    pub hosting_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SupervisorProjection {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owners: BTreeMap<StateOwner, OwnerProjection>,
    #[serde(default)]
    pub recycle: SupervisorRecycleProjection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_miss: Option<StartupMissProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupMissProjection {
    pub file: String,
    pub pane_id: String,
    pub session_id: String,
    pub harness: String,
    pub timestamp: u64,
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_baseline_id: Option<String>,
}

impl SupervisorProjection {
    fn change_generation(&mut self, owner: StateOwner, generation: u64) {
        self.owners.insert(
            owner,
            OwnerProjection {
                generation: Some(generation),
                phase: ActorLifecyclePhase::Starting,
                capabilities: BTreeSet::new(),
            },
        );
    }

    fn apply_lifecycle_event(
        &mut self,
        owner: StateOwner,
        generation: u64,
        event: ActorLifecycleEvent,
    ) {
        let actor = self.owners.entry(owner).or_insert_with(|| OwnerProjection {
            generation: Some(generation),
            phase: ActorLifecyclePhase::Starting,
            capabilities: BTreeSet::new(),
        });
        actor.generation = Some(generation);
        if let Some(next) = ActorLifecycleMachine::transition(actor.phase, event) {
            actor.phase = next;
        }
    }

    fn capability_proof(&mut self, owner: StateOwner, generation: u64, capability: &str) {
        let actor = self.owners.entry(owner).or_insert_with(|| OwnerProjection {
            generation: Some(generation),
            phase: ActorLifecyclePhase::Starting,
            capabilities: BTreeSet::new(),
        });
        actor.generation = Some(generation);
        actor.capabilities.insert(capability.to_string());
        if let Some(next) = ActorLifecycleMachine::transition(
            actor.phase,
            ActorLifecycleEvent::CapabilityProofObserved,
        ) {
            actor.phase = next;
        }
    }

    fn apply_recycle_event(
        &mut self,
        event: SupervisorRecycleEvent,
        reason: &str,
        recycle_epoch: u64,
        marked_secs: u64,
    ) {
        if recycle_epoch < self.recycle.recycle_epoch {
            return;
        }
        if let Some(next) = SupervisorRecycleMachine::transition(self.recycle.phase, event) {
            self.recycle.phase = next;
            self.recycle.reason = Some(reason.to_string());
            self.recycle.recycle_epoch = recycle_epoch;
            self.recycle.marked_secs = marked_secs;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorRecycleProjection {
    pub phase: SupervisorRecyclePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub recycle_epoch: u64,
    pub marked_secs: u64,
}

impl Default for SupervisorRecycleProjection {
    fn default() -> Self {
        Self {
            phase: SupervisorRecyclePhase::Settled,
            reason: None,
            recycle_epoch: 0,
            marked_secs: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorRecyclePhase {
    Settled,
    /// A recycle/restart has been REQUESTED (stale binary, `admin recycle`,
    /// install fan-out, or a wedge trigger) but the `execve` has not begun. This
    /// is the "restart intent" state, modelled on the Lazily statechart so route
    /// callers and the editor projection see the pending restart durably. The
    /// request `reason` carries the cause (e.g. `stale_binary`).
    Requested,
    InFlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorRecycleEvent {
    Requested,
    Started,
    Settled,
}

pub struct SupervisorRecycleMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<SupervisorRecyclePhase, SupervisorRecycleEvent>,
}

impl SupervisorRecycleMachine {
    pub fn new(initial: SupervisorRecyclePhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_supervisor_recycle);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: SupervisorRecyclePhase) -> Self {
        let machine =
            ThreadSafeStateMachine::new(scope.ctx(), initial, transition_supervisor_recycle);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> SupervisorRecyclePhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: SupervisorRecycleEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> SupervisorRecyclePhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: SupervisorRecyclePhase,
        event: SupervisorRecycleEvent,
    ) -> Option<SupervisorRecyclePhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_supervisor_recycle(
    current: &SupervisorRecyclePhase,
    event: &SupervisorRecycleEvent,
) -> Option<SupervisorRecyclePhase> {
    match event {
        // A pending request may be refreshed while still requested, but never
        // walks an in-flight recycle backwards. The refresh updates its durable
        // heartbeat without creating a second authority.
        SupervisorRecycleEvent::Requested => match current {
            SupervisorRecyclePhase::Settled | SupervisorRecyclePhase::Requested => {
                Some(SupervisorRecyclePhase::Requested)
            }
            SupervisorRecyclePhase::InFlight => None,
        },
        SupervisorRecycleEvent::Started => Some(SupervisorRecyclePhase::InFlight),
        SupervisorRecycleEvent::Settled => Some(SupervisorRecyclePhase::Settled),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateOwner {
    DocumentWriter,
    EditorIpcBridge,
    RouteDispatch,
    Supervisor,
    QueueOrchestrator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub phase: ActorLifecyclePhase,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub capabilities: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RouteProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    pub readiness: RouteReadinessPhase,
    #[serde(default)]
    pub submit: RouteSubmitProjection,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dispatch_proofs: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting_actor_timeout: Option<StartingActorTimeoutProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartingActorTimeoutProjection {
    pub pane_id: String,
    pub generation: u64,
    pub log_line: String,
}

impl RouteProjection {
    fn apply_readiness_event(&mut self, event: RouteReadinessEvent) {
        if let Some(next) = RouteReadinessMachine::transition(self.readiness, event) {
            self.readiness = next;
        }
    }

    fn apply_submit_event(
        &mut self,
        event: RouteSubmitEvent,
        pane_id: &str,
        harness: &str,
        reason: &str,
        submit_epoch: u64,
        marked_secs: u64,
    ) {
        if submit_epoch < self.submit.submit_epoch {
            return;
        }
        if let Some(next) = RouteSubmitMachine::transition(self.submit.phase, event) {
            self.submit.phase = next;
            self.submit.pane_id = Some(pane_id.to_string());
            self.submit.harness = Some(harness.to_string());
            self.submit.reason = Some(reason.to_string());
            self.submit.submit_epoch = submit_epoch;
            self.submit.marked_secs = marked_secs;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RouteSubmitProjection {
    pub phase: RouteSubmitPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub submit_epoch: u64,
    pub marked_secs: u64,
}

impl RouteSubmitProjection {
    pub fn ttl_secs(&self) -> u64 {
        match self.phase {
            RouteSubmitPhase::Blocked => ROUTE_SUBMIT_BLOCKED_TTL_SECS,
            RouteSubmitPhase::InFlight
                if self.reason.as_deref() == Some(ROUTE_DISPATCH_ONLY_READY_PROBE_REASON) =>
            {
                ROUTE_SUBMIT_READY_PROBE_TTL_SECS
            }
            RouteSubmitPhase::InFlight => ROUTE_SUBMIT_IN_FLIGHT_TTL_SECS,
            RouteSubmitPhase::Idle => 0,
        }
    }

    pub fn is_pending_at(&self, now_secs: u64) -> bool {
        !matches!(self.phase, RouteSubmitPhase::Idle)
            && now_secs.saturating_sub(self.marked_secs) <= self.ttl_secs()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RouteSubmitPhase {
    #[default]
    Idle,
    InFlight,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteSubmitEvent {
    Started,
    Settled,
    Blocked,
}

pub struct RouteSubmitMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<RouteSubmitPhase, RouteSubmitEvent>,
}

impl RouteSubmitMachine {
    pub fn new(initial: RouteSubmitPhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_route_submit);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: RouteSubmitPhase) -> Self {
        let machine = ThreadSafeStateMachine::new(scope.ctx(), initial, transition_route_submit);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> RouteSubmitPhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: RouteSubmitEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> RouteSubmitPhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: RouteSubmitPhase,
        event: RouteSubmitEvent,
    ) -> Option<RouteSubmitPhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_route_submit(
    _current: &RouteSubmitPhase,
    event: &RouteSubmitEvent,
) -> Option<RouteSubmitPhase> {
    match event {
        RouteSubmitEvent::Started => Some(RouteSubmitPhase::InFlight),
        RouteSubmitEvent::Settled => Some(RouteSubmitPhase::Idle),
        RouteSubmitEvent::Blocked => Some(RouteSubmitPhase::Blocked),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProofProjection {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub markers: BTreeMap<String, ProofMarkerProjection>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub terminal_closeouts: BTreeMap<String, TerminalCloseoutProofProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_terminal_closeout_cycle_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closeout_recovery_evidence: BTreeMap<String, CloseoutRecoveryEvidenceProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_closeout_recovery_evidence_key: Option<String>,
}

impl ProofProjection {
    fn apply(&mut self, marker: &str, source: &str, event: ProofGateEvent) {
        let projection =
            self.markers
                .entry(marker.to_string())
                .or_insert_with(|| ProofMarkerProjection {
                    phase: ProofGatePhase::Unknown,
                    sources: BTreeSet::new(),
                });
        projection.sources.insert(source.to_string());
        if let Some(next) = ProofGateMachine::transition(projection.phase, event) {
            projection.phase = next;
        }
    }

    fn apply_terminal_closeout(&mut self, proof: TerminalCloseoutProofProjection) {
        self.latest_terminal_closeout_cycle_id = Some(proof.cycle_id.clone());
        self.terminal_closeouts
            .insert(proof.cycle_id.clone(), proof);
    }

    fn apply_closeout_recovery_evidence(&mut self, evidence: CloseoutRecoveryEvidenceProjection) {
        self.latest_closeout_recovery_evidence_key = Some(evidence.evidence_key.clone());
        self.closeout_recovery_evidence
            .insert(evidence.evidence_key.clone(), evidence);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofMarkerProjection {
    pub phase: ProofGatePhase,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sources: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalCloseoutAgreement {
    FileSnapshotHead,
    FileSnapshotTransientHead,
    SnapshotHeadVisibleDrift,
    SnapshotTransientHeadVisibleDrift,
}

impl TerminalCloseoutAgreement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FileSnapshotHead => "file_snapshot_head",
            Self::FileSnapshotTransientHead => "file_snapshot_transient_head",
            Self::SnapshotHeadVisibleDrift => "snapshot_head_visible_drift",
            Self::SnapshotTransientHeadVisibleDrift => "snapshot_transient_head_visible_drift",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalCloseoutProofProjection {
    pub cycle_id: String,
    pub last_event: String,
    pub did_commit: bool,
    pub file_hash: String,
    pub snapshot_hash: String,
    pub head_hash: String,
    pub state_file_hash_matches: bool,
    pub state_snapshot_hash_matches: bool,
    pub agreement: TerminalCloseoutAgreement,
    #[serde(default)]
    pub response_materialized_in_head: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_sha256: Option<String>,
    pub recorded_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseoutRecoveryEvidenceProjection {
    pub evidence_key: String,
    pub visible_markdown_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_cycle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_cycle_phase: Option<CyclePhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_capture_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_capture_cycle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_capture_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_capture_response_sha256: Option<String>,
    pub response_body: CloseoutRecoveryResponseBodyEvidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_only_drift: Option<CloseoutRecoveryQueueOnlyDriftEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_head_drift: Option<CloseoutRecoveryDriftEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_visible_drift: Option<CloseoutRecoveryDriftEvidence>,
    pub editor_ipc: CloseoutRecoveryEditorIpcEvidence,
    pub binary_freshness: CloseoutRecoveryBinaryFreshnessEvidence,
    pub recorded_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CloseoutRecoveryResponseBodyEvidence {
    NoActiveCapture,
    EmptyCapture { capture_id: String },
    PresentInVisible { capture_id: String },
    SupersededByVisibleExchange { capture_id: String, proof: String },
    MissingFromVisible { capture_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseoutRecoveryQueueOnlyDriftEvidence {
    pub file_hash_mismatch: bool,
    pub snapshot_hash_mismatch: bool,
    pub proven_queue_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseoutRecoveryDriftEvidence {
    BoundaryOnly,
    MetadataOnly,
    Content,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CloseoutRecoveryEditorIpcEvidence {
    NoLiveBuffer {
        socket_degraded: bool,
    },
    FreshLiveBuffer {
        live_buffer_count: usize,
        socket_degraded: bool,
    },
    DivergedLiveBuffer {
        live_buffer_count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        editor_id: Option<String>,
        live_len: usize,
        live_hash: String,
        socket_degraded: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CloseoutRecoveryBinaryFreshnessEvidence {
    NoStaleWarning,
    Stale { warning: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueHeadPhase {
    Pending,
    Selected,
    Deferred,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueHeadEvent {
    Selected,
    Deferred,
    Completed,
    Requeued,
}

pub struct QueueHeadMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<QueueHeadPhase, QueueHeadEvent>,
}

impl QueueHeadMachine {
    pub fn new(initial: QueueHeadPhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_queue_head);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: QueueHeadPhase) -> Self {
        let machine = ThreadSafeStateMachine::new(scope.ctx(), initial, transition_queue_head);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> QueueHeadPhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: QueueHeadEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> QueueHeadPhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(initial: QueueHeadPhase, event: QueueHeadEvent) -> Option<QueueHeadPhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_queue_head(
    current: &QueueHeadPhase,
    event: &QueueHeadEvent,
) -> Option<QueueHeadPhase> {
    match event {
        QueueHeadEvent::Selected => match current {
            QueueHeadPhase::Pending | QueueHeadPhase::Selected | QueueHeadPhase::Deferred => {
                Some(QueueHeadPhase::Selected)
            }
            QueueHeadPhase::Completed => None,
        },
        QueueHeadEvent::Deferred => match current {
            QueueHeadPhase::Pending | QueueHeadPhase::Selected | QueueHeadPhase::Deferred => {
                Some(QueueHeadPhase::Deferred)
            }
            QueueHeadPhase::Completed => None,
        },
        QueueHeadEvent::Completed => Some(QueueHeadPhase::Completed),
        QueueHeadEvent::Requeued => match current {
            QueueHeadPhase::Pending | QueueHeadPhase::Selected | QueueHeadPhase::Deferred => {
                Some(QueueHeadPhase::Pending)
            }
            QueueHeadPhase::Completed => None,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportPatchPhase {
    Queued,
    Applied,
    Rejected,
    InsufficientProof,
    Retrying,
    ForceDiskFallback,
}

impl TransportPatchPhase {
    pub fn is_applied(self) -> bool {
        matches!(self, Self::Applied)
    }

    pub fn terminal_receipt_outcome(self) -> Option<ReceiptOutcome> {
        match self {
            Self::Applied => Some(ReceiptOutcome::Applied),
            Self::Rejected => Some(ReceiptOutcome::Rejected),
            Self::Queued | Self::InsufficientProof | Self::Retrying | Self::ForceDiskFallback => {
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPatchEvent {
    PatchQueued,
    PatchApplied,
    PatchRejected,
    ProofInsufficient,
    RetryRequested,
    ForceDiskFallback,
}

pub struct TransportPatchMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<TransportPatchPhase, TransportPatchEvent>,
}

impl TransportPatchMachine {
    pub fn new(initial: TransportPatchPhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_transport_patch);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: TransportPatchPhase) -> Self {
        let machine = ThreadSafeStateMachine::new(scope.ctx(), initial, transition_transport_patch);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> TransportPatchPhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: TransportPatchEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> TransportPatchPhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: TransportPatchPhase,
        event: TransportPatchEvent,
    ) -> Option<TransportPatchPhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_transport_patch(
    current: &TransportPatchPhase,
    event: &TransportPatchEvent,
) -> Option<TransportPatchPhase> {
    match event {
        TransportPatchEvent::PatchQueued => match current {
            TransportPatchPhase::Queued
            | TransportPatchPhase::InsufficientProof
            | TransportPatchPhase::Retrying => Some(TransportPatchPhase::Queued),
            TransportPatchPhase::Applied
            | TransportPatchPhase::Rejected
            | TransportPatchPhase::ForceDiskFallback => None,
        },
        TransportPatchEvent::PatchApplied => match current {
            TransportPatchPhase::Queued
            | TransportPatchPhase::InsufficientProof
            | TransportPatchPhase::Retrying
            | TransportPatchPhase::Applied => Some(TransportPatchPhase::Applied),
            TransportPatchPhase::Rejected | TransportPatchPhase::ForceDiskFallback => None,
        },
        TransportPatchEvent::PatchRejected => match current {
            TransportPatchPhase::Queued
            | TransportPatchPhase::InsufficientProof
            | TransportPatchPhase::Retrying
            | TransportPatchPhase::Rejected => Some(TransportPatchPhase::Rejected),
            TransportPatchPhase::Applied | TransportPatchPhase::ForceDiskFallback => None,
        },
        TransportPatchEvent::ProofInsufficient => match current {
            TransportPatchPhase::Queued
            | TransportPatchPhase::InsufficientProof
            | TransportPatchPhase::Retrying => Some(TransportPatchPhase::InsufficientProof),
            TransportPatchPhase::Applied
            | TransportPatchPhase::Rejected
            | TransportPatchPhase::ForceDiskFallback => None,
        },
        TransportPatchEvent::RetryRequested => match current {
            TransportPatchPhase::InsufficientProof | TransportPatchPhase::Retrying => {
                Some(TransportPatchPhase::Retrying)
            }
            TransportPatchPhase::Queued
            | TransportPatchPhase::Applied
            | TransportPatchPhase::Rejected
            | TransportPatchPhase::ForceDiskFallback => None,
        },
        TransportPatchEvent::ForceDiskFallback => match current {
            TransportPatchPhase::Queued
            | TransportPatchPhase::InsufficientProof
            | TransportPatchPhase::Retrying
            | TransportPatchPhase::ForceDiskFallback => {
                Some(TransportPatchPhase::ForceDiskFallback)
            }
            TransportPatchPhase::Applied | TransportPatchPhase::Rejected => None,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorLifecyclePhase {
    Starting,
    Ready,
    Busy,
    WaitingInput,
    Restarting,
    Stale,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorLifecycleEvent {
    StartingObserved,
    ReadyObserved,
    BusyObserved,
    WaitingInputObserved,
    RestartRequested,
    RestartPerformed,
    StaleObserved,
    ClosedObserved,
    CapabilityProofObserved,
}

pub struct ActorLifecycleMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<ActorLifecyclePhase, ActorLifecycleEvent>,
}

impl ActorLifecycleMachine {
    pub fn new(initial: ActorLifecyclePhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_actor_lifecycle);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: ActorLifecyclePhase) -> Self {
        let machine = ThreadSafeStateMachine::new(scope.ctx(), initial, transition_actor_lifecycle);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> ActorLifecyclePhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: ActorLifecycleEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> ActorLifecyclePhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: ActorLifecyclePhase,
        event: ActorLifecycleEvent,
    ) -> Option<ActorLifecyclePhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_actor_lifecycle(
    current: &ActorLifecyclePhase,
    event: &ActorLifecycleEvent,
) -> Option<ActorLifecyclePhase> {
    match event {
        ActorLifecycleEvent::StartingObserved => match current {
            ActorLifecyclePhase::Closed => None,
            ActorLifecyclePhase::Starting
            | ActorLifecyclePhase::Ready
            | ActorLifecyclePhase::Busy
            | ActorLifecyclePhase::WaitingInput
            | ActorLifecyclePhase::Restarting
            | ActorLifecyclePhase::Stale => Some(ActorLifecyclePhase::Starting),
        },
        ActorLifecycleEvent::ReadyObserved | ActorLifecycleEvent::CapabilityProofObserved => {
            match current {
                ActorLifecyclePhase::Closed => None,
                ActorLifecyclePhase::Starting
                | ActorLifecyclePhase::Ready
                | ActorLifecyclePhase::Busy
                | ActorLifecyclePhase::WaitingInput
                | ActorLifecyclePhase::Restarting
                | ActorLifecyclePhase::Stale => Some(ActorLifecyclePhase::Ready),
            }
        }
        ActorLifecycleEvent::BusyObserved => match current {
            ActorLifecyclePhase::Ready | ActorLifecyclePhase::Busy => {
                Some(ActorLifecyclePhase::Busy)
            }
            ActorLifecyclePhase::Starting
            | ActorLifecyclePhase::WaitingInput
            | ActorLifecyclePhase::Restarting
            | ActorLifecyclePhase::Stale
            | ActorLifecyclePhase::Closed => None,
        },
        ActorLifecycleEvent::WaitingInputObserved => match current {
            ActorLifecyclePhase::Starting
            | ActorLifecyclePhase::Ready
            | ActorLifecyclePhase::Busy
            | ActorLifecyclePhase::WaitingInput => Some(ActorLifecyclePhase::WaitingInput),
            ActorLifecyclePhase::Restarting
            | ActorLifecyclePhase::Stale
            | ActorLifecyclePhase::Closed => None,
        },
        ActorLifecycleEvent::RestartRequested => match current {
            ActorLifecyclePhase::Closed => None,
            ActorLifecyclePhase::Starting
            | ActorLifecyclePhase::Ready
            | ActorLifecyclePhase::Busy
            | ActorLifecyclePhase::WaitingInput
            | ActorLifecyclePhase::Restarting
            | ActorLifecyclePhase::Stale => Some(ActorLifecyclePhase::Restarting),
        },
        ActorLifecycleEvent::RestartPerformed => match current {
            ActorLifecyclePhase::Restarting | ActorLifecyclePhase::Stale => {
                Some(ActorLifecyclePhase::Starting)
            }
            ActorLifecyclePhase::Starting
            | ActorLifecyclePhase::Ready
            | ActorLifecyclePhase::Busy
            | ActorLifecyclePhase::WaitingInput
            | ActorLifecyclePhase::Closed => None,
        },
        ActorLifecycleEvent::StaleObserved => match current {
            ActorLifecyclePhase::Closed => None,
            ActorLifecyclePhase::Starting
            | ActorLifecyclePhase::Ready
            | ActorLifecyclePhase::Busy
            | ActorLifecyclePhase::WaitingInput
            | ActorLifecyclePhase::Restarting
            | ActorLifecyclePhase::Stale => Some(ActorLifecyclePhase::Stale),
        },
        ActorLifecycleEvent::ClosedObserved => Some(ActorLifecyclePhase::Closed),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RouteReadinessPhase {
    #[default]
    Unknown,
    PaneKnown,
    PromptReady,
    DispatchAuthorized,
    DispatchAccepted,
    DispatchProven,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteReadinessEvent {
    PaneObserved,
    PromptReady,
    DispatchAuthorized,
    DispatchAccepted,
    DispatchProven,
    Blocked,
    Reset,
}

pub struct RouteReadinessMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<RouteReadinessPhase, RouteReadinessEvent>,
}

impl RouteReadinessMachine {
    pub fn new(initial: RouteReadinessPhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_route_readiness);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: RouteReadinessPhase) -> Self {
        let machine = ThreadSafeStateMachine::new(scope.ctx(), initial, transition_route_readiness);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> RouteReadinessPhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: RouteReadinessEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> RouteReadinessPhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: RouteReadinessPhase,
        event: RouteReadinessEvent,
    ) -> Option<RouteReadinessPhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_route_readiness(
    current: &RouteReadinessPhase,
    event: &RouteReadinessEvent,
) -> Option<RouteReadinessPhase> {
    match event {
        RouteReadinessEvent::Reset => Some(RouteReadinessPhase::Unknown),
        RouteReadinessEvent::Blocked => Some(RouteReadinessPhase::Blocked),
        RouteReadinessEvent::PaneObserved => match current {
            RouteReadinessPhase::Unknown
            | RouteReadinessPhase::PaneKnown
            | RouteReadinessPhase::Blocked => Some(RouteReadinessPhase::PaneKnown),
            RouteReadinessPhase::PromptReady
            | RouteReadinessPhase::DispatchAuthorized
            | RouteReadinessPhase::DispatchAccepted
            | RouteReadinessPhase::DispatchProven => None,
        },
        RouteReadinessEvent::PromptReady => match current {
            RouteReadinessPhase::PaneKnown | RouteReadinessPhase::PromptReady => {
                Some(RouteReadinessPhase::PromptReady)
            }
            RouteReadinessPhase::Unknown
            | RouteReadinessPhase::DispatchAuthorized
            | RouteReadinessPhase::DispatchAccepted
            | RouteReadinessPhase::DispatchProven
            | RouteReadinessPhase::Blocked => None,
        },
        RouteReadinessEvent::DispatchAuthorized => match current {
            RouteReadinessPhase::PromptReady | RouteReadinessPhase::DispatchAuthorized => {
                Some(RouteReadinessPhase::DispatchAuthorized)
            }
            RouteReadinessPhase::Unknown
            | RouteReadinessPhase::PaneKnown
            | RouteReadinessPhase::DispatchAccepted
            | RouteReadinessPhase::DispatchProven
            | RouteReadinessPhase::Blocked => None,
        },
        RouteReadinessEvent::DispatchAccepted => match current {
            RouteReadinessPhase::DispatchAuthorized | RouteReadinessPhase::DispatchAccepted => {
                Some(RouteReadinessPhase::DispatchAccepted)
            }
            RouteReadinessPhase::Unknown
            | RouteReadinessPhase::PaneKnown
            | RouteReadinessPhase::PromptReady
            | RouteReadinessPhase::DispatchProven
            | RouteReadinessPhase::Blocked => None,
        },
        RouteReadinessEvent::DispatchProven => match current {
            RouteReadinessPhase::DispatchAccepted | RouteReadinessPhase::DispatchProven => {
                Some(RouteReadinessPhase::DispatchProven)
            }
            RouteReadinessPhase::Unknown
            | RouteReadinessPhase::PaneKnown
            | RouteReadinessPhase::PromptReady
            | RouteReadinessPhase::DispatchAuthorized
            | RouteReadinessPhase::Blocked => None,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofGatePhase {
    Unknown,
    Observed,
    Disproved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofGateEvent {
    MarkerObserved,
    MarkerDisproved,
    Reset,
}

pub struct ProofGateMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<ProofGatePhase, ProofGateEvent>,
}

impl ProofGateMachine {
    pub fn new(initial: ProofGatePhase) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(&ctx, initial, transition_proof_gate);
        Self { ctx, machine }
    }
    /// Construct this machine **inside an existing document state graph**
    /// (`#stategraphjoin`), so its cells share one `ThreadSafeContext` with the rest
    /// of the document's state instead of forming a private island.
    ///
    /// [`Self::new`] keeps its own context for standalone/pure-transition use; it is
    /// the isolated form, and every long-lived owner should prefer this one so cells
    /// can eventually derive from one another and invalidate together.
    pub fn new_in(scope: &DocumentScope, initial: ProofGatePhase) -> Self {
        let machine = ThreadSafeStateMachine::new(scope.ctx(), initial, transition_proof_gate);
        Self {
            ctx: scope.ctx().clone(),
            machine,
        }
    }

    /// Read this machine's state through an explicitly supplied context. Proves the
    /// cells really live in the graph's context rather than a private one.
    pub fn state_in(&self, ctx: &ThreadSafeContext) -> ProofGatePhase {
        self.machine.state(ctx)
    }

    pub fn send(&self, event: ProofGateEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> ProofGatePhase {
        self.machine.state(&self.ctx)
    }

    pub fn transition(initial: ProofGatePhase, event: ProofGateEvent) -> Option<ProofGatePhase> {
        let machine = Self::new(initial);
        if machine.send(event) {
            Some(machine.state())
        } else {
            None
        }
    }
}

pub fn transition_proof_gate(
    current: &ProofGatePhase,
    event: &ProofGateEvent,
) -> Option<ProofGatePhase> {
    match event {
        ProofGateEvent::Reset => Some(ProofGatePhase::Unknown),
        ProofGateEvent::MarkerObserved => match current {
            ProofGatePhase::Unknown | ProofGatePhase::Observed => Some(ProofGatePhase::Observed),
            ProofGatePhase::Disproved => None,
        },
        ProofGateEvent::MarkerDisproved => match current {
            ProofGatePhase::Unknown | ProofGatePhase::Disproved => Some(ProofGatePhase::Disproved),
            ProofGatePhase::Observed => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_unique_projection_does_not_retain_event_id_history() {
        let document_hash = "controller-memory-bound";
        let mut projection = StateBackboneProjection::default();
        for sequence in 0..1_000 {
            projection.apply_durable_unique(&StateEvent::new(
                format!("event-{sequence}"),
                StateFact::BaselineSaved {
                    document_hash: document_hash.to_string(),
                    cycle_id: format!("cycle-{sequence}"),
                    baseline_hash: format!("hash-{sequence}"),
                    baseline_path: None,
                },
            ));
        }

        assert!(
            projection.seen_event_ids.is_empty(),
            "SQLite-deduped controller ingress must not duplicate every durable id in RSS"
        );
        assert_eq!(projection.documents.len(), 1);
        assert_eq!(
            projection
                .document(document_hash)
                .and_then(|document| document.document.latest_baseline.as_ref())
                .map(|baseline| baseline.baseline_hash.as_str()),
            Some("hash-999")
        );
    }

    #[test]
    fn compact_supersession_retires_only_its_identity_matched_continuation() {
        let document_hash = "doc-compact-supersession";
        let mut projection = DocumentStateProjection::new(document_hash);
        projection.apply_fact(&StateFact::DocumentCompactProjectionRetained {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-current".to_string(),
            retained_at_ms: 100,
            file: "/work/sample.md".to_string(),
            live_content: "retained live".to_string(),
            committed_content: "retained committed".to_string(),
            target_component: Some("exchange".to_string()),
            commit: true,
        });

        projection.apply_fact(&StateFact::DocumentCompactProjectionSuperseded {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-stale".to_string(),
            authoritative_hash: "newer-authority".to_string(),
        });
        assert_eq!(
            projection
                .document
                .pending_compact_projection
                .as_ref()
                .map(|pending| pending.continuation_id.as_str()),
            Some("compact-current"),
            "a delayed terminal receipt cannot clear a newer continuation"
        );

        let receipt = StateFact::DocumentCompactProjectionSuperseded {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-current".to_string(),
            authoritative_hash: "newer-authority".to_string(),
        };
        assert_eq!(receipt.domain(), StateDomain::Document);
        assert_eq!(receipt.label(), "document_compact_projection_superseded");
        projection.apply_fact(&receipt);
        assert!(
            projection.document.pending_compact_projection.is_none(),
            "settled same-component authority is terminal, not a retry frontier"
        );
    }

    #[test]
    fn compact_timeout_retires_only_its_identity_matched_continuation() {
        let document_hash = "doc-compact-timeout";
        let mut projection = DocumentStateProjection::new(document_hash);
        projection.apply_fact(&StateFact::DocumentCompactProjectionRetained {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-current".to_string(),
            retained_at_ms: 100,
            file: "/work/sample.md".to_string(),
            live_content: "retained live".to_string(),
            committed_content: "retained committed".to_string(),
            target_component: Some("exchange".to_string()),
            commit: true,
        });

        projection.apply_fact(&StateFact::DocumentCompactProjectionTimedOut {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-stale".to_string(),
            retained_at_ms: 10,
            deadline_ms: 20,
        });
        assert!(projection.document.pending_compact_projection.is_some());

        let receipt = StateFact::DocumentCompactProjectionTimedOut {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-current".to_string(),
            retained_at_ms: 100,
            deadline_ms: 150,
        };
        assert_eq!(receipt.domain(), StateDomain::Document);
        assert_eq!(receipt.label(), "document_compact_projection_timed_out");
        projection.apply_fact(&receipt);
        assert!(projection.document.pending_compact_projection.is_none());
    }

    #[test]
    fn newer_response_capture_cancels_compact_target_without_that_response() {
        // Live sequence from tsift.md: compact A was retained while the editor
        // was disconnected, then closeout captured response B. A must not remain
        // eligible to publish after B merely because its delayed ACK arrives.
        let document_hash = "doc-compact-capture-fence";
        let compact_target = "## Exchange\n\nCompacted generation A.\n";
        let mut projection = DocumentStateProjection::new(document_hash);
        projection.apply_fact(&StateFact::DocumentWriteDeferred {
            document_hash: document_hash.to_string(),
            intent_id: "compact-write-generation-a".to_string(),
            expected_hash: "pre-compact".to_string(),
            expected_content: Some("## Exchange\n\nGeneration A.\n".to_string()),
            target_hash: "compact-generation-a".to_string(),
            target_content: compact_target.to_string(),
            source: DocumentWriteSource::SerializedAtomicWrite,
            reason: DocumentWriteDeferredReason::EditorProjectionPending,
            composed_over: None,
        });
        projection.apply_fact(&StateFact::DocumentCompactProjectionRetained {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-generation-a".to_string(),
            retained_at_ms: 100,
            file: "/work/tsift.md".to_string(),
            live_content: compact_target.to_string(),
            committed_content: compact_target.to_string(),
            target_component: Some("exchange".to_string()),
            commit: true,
        });

        projection.apply_fact(&StateFact::ResponseCaptured {
            document_hash: document_hash.to_string(),
            cycle_id: "cycle-b".to_string(),
            capture_id: "capture-b".to_string(),
            response_sha256: "response-b".to_string(),
            response_body: Some("### Re: newer\n\nResponse generation B.\n".to_string()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: None,
            snapshot_hash: None,
            baseline_content: None,
        });

        assert!(
            projection.document.pending_compact_projection.is_none(),
            "a compact target missing the newer captured response is superseded"
        );
        assert!(
            projection.document.pending_write.is_none()
                && projection.document.pending_write_journal.is_empty(),
            "the canceled compact generation must not survive as an editor-pending write"
        );
        assert_eq!(
            projection
                .closeout
                .captured_response
                .as_ref()
                .map(|capture| capture.capture_id.as_str()),
            Some("capture-b"),
        );
    }

    #[test]
    fn response_capture_keeps_compact_target_that_already_materializes_it() {
        let document_hash = "doc-compact-capture-contained";
        let response = "### Re: current\n\nAlready materialized response.\n";
        let mut projection = DocumentStateProjection::new(document_hash);
        projection.apply_fact(&StateFact::DocumentCompactProjectionRetained {
            document_hash: document_hash.to_string(),
            continuation_id: "compact-current".to_string(),
            retained_at_ms: 100,
            file: "/work/session.md".to_string(),
            live_content: format!("## Exchange\n\n{response}"),
            committed_content: format!("## Exchange\n\n{response}"),
            target_component: Some("exchange".to_string()),
            commit: true,
        });

        projection.apply_fact(&StateFact::ResponseCaptured {
            document_hash: document_hash.to_string(),
            cycle_id: "cycle-current".to_string(),
            capture_id: "capture-current".to_string(),
            response_sha256: "response-current".to_string(),
            response_body: Some(response.to_string()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: None,
            snapshot_hash: None,
            baseline_content: None,
        });

        assert_eq!(
            projection
                .document
                .pending_compact_projection
                .as_ref()
                .map(|pending| pending.continuation_id.as_str()),
            Some("compact-current"),
            "idempotent recapture must not cancel an exact containing target"
        );
    }

    fn owner_at(cycle_id: &str, claimed: u64, lease: u64) -> CloseoutOwnerProjection {
        CloseoutOwnerProjection {
            cycle_id: cycle_id.to_string(),
            owner_id: "owner-old".to_string(),
            owner_token: "token-old".to_string(),
            owner_pid: 4242,
            role: CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY.to_string(),
            claimed_secs: claimed,
            expires_secs: claimed + lease,
        }
    }

    #[test]
    fn legacy_crdt_ack_reason_decodes_to_the_lazy_editor_projection_reason() {
        let migrated = DocumentWriteDeferredReason::from("crdt_delivery_ack_pending");
        assert_eq!(
            migrated,
            DocumentWriteDeferredReason::EditorProjectionPending
        );
        assert_eq!(migrated.token(), "editor_projection_pending");
        assert_eq!(
            DocumentWriteDeferredReason::from("editor_projection_pending"),
            migrated
        );
    }

    #[test]
    fn an_owner_from_a_closed_turn_is_superseded_without_waiting_for_its_lease() {
        // #closeoutterminalreactive: the turn advanced, so the old settlement is
        // moot the instant the new turn opens. Waiting out its lease is waiting
        // on a guess for a fact already known. This is the 2026-07-26 wedge: a
        // session-check probe from a superseded turn blocked every later probe
        // until expiry, while its own refusal said to re-run the blocked command.
        let owner = owner_at("cycle-old", 1_000, CLOSEOUT_OWNER_LEASE_SECS);

        // Mid-lease, process alive: the clock alone would still be blocking.
        assert!(owner.is_active_at(1_010));
        assert_eq!(
            owner.release_reason("cycle-new", 1_010, Some(true), false),
            Some(CloseoutOwnerRelease::SupersededByNewTurn),
            "a new turn must release the old turn's claim without consulting the clock"
        );
    }

    #[test]
    fn an_owner_of_the_open_turn_still_blocks_while_its_lease_is_live() {
        // The other half: supersession must not become a way to steal a live
        // closeout out from under the process actually writing it.
        let owner = owner_at("cycle-open", 1_000, CLOSEOUT_OWNER_LEASE_SECS);

        assert_eq!(
            owner.release_reason("cycle-open", 1_010, Some(true), true),
            None
        );
        assert_eq!(
            owner.release_reason("cycle-open", 1_010, Some(false), true),
            Some(CloseoutOwnerRelease::OwnerProcessGone),
            "a dead owner is released by liveness evidence, not by its lease"
        );
    }

    #[test]
    fn lease_expiry_is_the_stopgap_and_is_reported_as_such() {
        // The timeout stays as a backstop, but it is distinguishable so it can
        // drive feedback: if this is ever the release reason in production, a
        // supersession path is missing.
        let owner = owner_at("cycle-open", 1_000, CLOSEOUT_RECOVERY_LEASE_SECS);
        let expired = 1_000 + CLOSEOUT_RECOVERY_LEASE_SECS;

        let reason = owner
            .release_reason("cycle-open", expired, Some(true), true)
            .expect("an expired lease must release");
        assert_eq!(reason, CloseoutOwnerRelease::LeaseExpired);
        assert!(
            reason.is_stopgap(),
            "the clock path must be flagged as the stopgap"
        );
        assert!(!CloseoutOwnerRelease::SupersededByNewTurn.is_stopgap());
        assert!(!CloseoutOwnerRelease::OwnerProcessGone.is_stopgap());
    }

    #[test]
    fn a_stale_turn_owner_does_not_block_a_new_claim() {
        // End to end through the claim decision, which is what actually wedged.
        let mut closeout = CloseoutProjection {
            cycle_id: Some("cycle-new".to_string()),
            phase: Some(CyclePhase::PreflightStarted),
            ..Default::default()
        };
        closeout.owner = Some(owner_at("cycle-old", 1_000, CLOSEOUT_OWNER_LEASE_SECS));

        let outcome = closeout.decide_owner_claim(
            &CloseoutOwnerClaimRequest {
                expected_cycle_id: Some("cycle-new".to_string()),
                owner_id: "owner-new".to_string(),
                owner_pid: 5,
                role: CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY.to_string(),
                now_secs: 1_010,
                lease_secs: CLOSEOUT_RECOVERY_LEASE_SECS,
                allow_dead_owner_takeover: true,
            },
            // The old owner's process is still alive; only the turn moved on.
            Some(true),
        );

        assert!(
            matches!(outcome, CloseoutOwnerClaimOutcome::Acquired(_)),
            "expected Acquired, got {outcome:?}"
        );
    }

    #[test]
    fn a_status_only_recovery_probe_does_not_hold_the_write_closeout_lease() {
        // #closeoutwaitchurn: `session-check` is status-only, but it claimed the
        // full 300s write-closeout lease. A probe that lingered then blocked
        // every subsequent probe for five minutes — while the refusal it
        // produced told the operator to run that same command again. Observed
        // 2026-07-26 with a live `agent-doc session-check` pid holding
        // role=session_check_recovery for the full lease.
        let recovery = closeout_owner_lease_secs(CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY);
        let writing = closeout_owner_lease_secs("foreground_write_closeout");

        assert_eq!(writing, CLOSEOUT_OWNER_LEASE_SECS);
        assert_eq!(recovery, CLOSEOUT_RECOVERY_LEASE_SECS);
        assert!(
            recovery * 4 <= writing,
            "a status-only probe must reclaim in a small fraction of the write lease \
             (recovery={recovery}s, writing={writing}s)"
        );
    }

    #[test]
    fn an_expired_recovery_lease_stops_blocking_at_its_own_deadline() {
        // The lease is what a waiter is waiting on, so its deadline is the
        // waiter's worst case. Pin that the recovery deadline is derived from
        // the recovery lease and not from the write lease.
        let claimed = 1_000_u64;
        let owner = CloseoutOwnerProjection {
            cycle_id: "cycle-1".to_string(),
            owner_id: "owner-1".to_string(),
            owner_token: "token-1".to_string(),
            owner_pid: 1,
            role: CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY.to_string(),
            claimed_secs: claimed,
            expires_secs: claimed + closeout_owner_lease_secs(CLOSEOUT_ROLE_SESSION_CHECK_RECOVERY),
        };

        assert!(owner.is_active_at(claimed + CLOSEOUT_RECOVERY_LEASE_SECS - 1));
        assert!(!owner.is_active_at(claimed + CLOSEOUT_RECOVERY_LEASE_SECS));
        assert!(
            !owner.is_active_at(claimed + CLOSEOUT_OWNER_LEASE_SECS),
            "a status-only probe must never block for the write-closeout lease"
        );
    }

    fn state_event(event_id: impl Into<String>, fact: StateFact) -> StateEvent {
        StateEvent::new(event_id, fact)
    }

    #[test]
    fn exact_false_stale_capture_reactivation_is_the_only_abandoned_cycle_reopen() {
        let mut projection = DocumentStateProjection::new("doc-reactivation");
        projection.apply(&StateFact::PreflightStarted {
            document_hash: "doc-reactivation".into(),
            cycle_id: "cycle-1".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        projection.apply(&StateFact::ResponseCaptured {
            document_hash: "doc-reactivation".into(),
            cycle_id: "cycle-1".into(),
            capture_id: "cycle-1".into(),
            response_sha256: "response-1".into(),
            response_body: Some("response body".into()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: None,
            snapshot_hash: None,
            baseline_content: None,
        });
        projection.apply(&StateFact::CycleAbandoned {
            document_hash: "doc-reactivation".into(),
            cycle_id: "cycle-1".into(),
            reason: "repair_retire_superseded_captured_only_orphan".into(),
        });
        assert_eq!(projection.closeout.phase, Some(CyclePhase::Abandoned));

        projection.apply(&StateFact::FalseStaleCaptureReactivated {
            document_hash: "doc-reactivation".into(),
            cycle_id: "cycle-1".into(),
            capture_id: "wrong-capture".into(),
            response_sha256: "response-1".into(),
            retirement_reason: "repair_retire_superseded_captured_only_orphan".into(),
        });
        assert_eq!(
            projection.closeout.phase,
            Some(CyclePhase::Abandoned),
            "mismatched capture identity must remain terminal"
        );

        projection.apply(&StateFact::FalseStaleCaptureReactivated {
            document_hash: "doc-reactivation".into(),
            cycle_id: "cycle-1".into(),
            capture_id: "cycle-1".into(),
            response_sha256: "response-1".into(),
            retirement_reason: "repair_retire_superseded_captured_only_orphan".into(),
        });
        assert_eq!(
            projection.closeout.phase,
            Some(CyclePhase::ResponseCaptured)
        );
        assert!(projection.closeout.abandoned_reason.is_none());
    }

    #[test]
    fn closeout_owner_claim_is_a_lazily_projection_cas() {
        let mut projection = CloseoutProjection {
            cycle_id: Some("cycle-1".into()),
            phase: Some(CyclePhase::ResponseCaptured),
            capture_id: Some("capture-1".into()),
            response_sha256: Some("response-1".into()),
            ..CloseoutProjection::default()
        };
        let request = CloseoutOwnerClaimRequest {
            expected_cycle_id: Some("cycle-1".into()),
            owner_id: "foreground-1".into(),
            owner_pid: 101,
            role: "foreground_finalize".into(),
            now_secs: 10,
            lease_secs: 30,
            allow_dead_owner_takeover: true,
        };
        let acquired = projection.decide_owner_claim(&request, None);
        let CloseoutOwnerClaimOutcome::Acquired(mut owner) = acquired else {
            panic!("open Lazily cycle should be claimable");
        };
        owner.owner_token = "controller-minted-token".into();
        assert_eq!(owner.cycle_id, "cycle-1");
        assert_eq!(owner.expires_secs, 40);
        projection.owner = Some(owner.clone());

        let recovery = CloseoutOwnerClaimRequest {
            expected_cycle_id: Some("cycle-1".into()),
            owner_id: "recovery-1".into(),
            owner_pid: 202,
            role: "session_check_recovery".into(),
            now_secs: 20,
            lease_secs: 30,
            allow_dead_owner_takeover: true,
        };
        assert_eq!(
            projection.decide_owner_claim(&recovery, Some(true)),
            CloseoutOwnerClaimOutcome::HeldByOther(owner.clone())
        );
        assert!(matches!(
            projection.decide_owner_claim(&recovery, Some(false)),
            CloseoutOwnerClaimOutcome::Acquired(CloseoutOwnerProjection {
                ref owner_id,
                owner_pid: 202,
                ..
            }) if owner_id == "recovery-1"
        ));

        let stale_cycle = CloseoutOwnerClaimRequest {
            expected_cycle_id: Some("cycle-0".into()),
            ..recovery
        };
        assert_eq!(
            projection.decide_owner_claim(&stale_cycle, Some(false)),
            CloseoutOwnerClaimOutcome::CycleSuperseded
        );
        let owner = projection.owner.as_ref().unwrap();
        assert!(projection.owner_release_matches(
            "cycle-1",
            "foreground-1",
            &owner.owner_token,
            owner.owner_pid,
            &owner.role,
        ));
        assert!(!projection.owner_release_matches(
            "cycle-1",
            "recovery-1",
            &owner.owner_token,
            owner.owner_pid,
            &owner.role,
        ));
        assert!(!projection.owner_release_matches(
            "cycle-1",
            "foreground-1",
            "forged-token",
            owner.owner_pid,
            &owner.role,
        ));
        assert!(!projection.owner_release_matches(
            "cycle-1",
            "foreground-1",
            &owner.owner_token,
            owner.owner_pid.saturating_add(1),
            &owner.role,
        ));
        assert!(!projection.owner_release_matches(
            "cycle-1",
            "foreground-1",
            &owner.owner_token,
            owner.owner_pid,
            "forged-role",
        ));
    }

    #[test]
    fn closeout_owner_refresh_rejects_reconstructed_pid_or_role() {
        let owner = CloseoutOwnerProjection {
            cycle_id: "cycle-1".into(),
            owner_id: "owner-1".into(),
            owner_token: "token-1".into(),
            owner_pid: 101,
            role: CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME.into(),
            claimed_secs: 10,
            expires_secs: 310,
        };
        let projection = CloseoutProjection {
            cycle_id: Some("cycle-1".into()),
            phase: Some(CyclePhase::WriteApplied),
            owner: Some(owner.clone()),
            ..CloseoutProjection::default()
        };
        let exact = CloseoutOwnerClaimRequest {
            expected_cycle_id: Some("cycle-1".into()),
            owner_id: "owner-1".into(),
            owner_pid: 101,
            role: CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME.into(),
            now_secs: 20,
            lease_secs: 300,
            allow_dead_owner_takeover: false,
        };
        assert!(matches!(
            projection.decide_owner_claim(&exact, Some(true)),
            CloseoutOwnerClaimOutcome::Acquired(_)
        ));
        for forged in [
            CloseoutOwnerClaimRequest {
                owner_pid: 202,
                ..exact.clone()
            },
            CloseoutOwnerClaimRequest {
                role: CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE.into(),
                ..exact.clone()
            },
        ] {
            assert_eq!(
                projection.decide_owner_claim(&forged, Some(true)),
                CloseoutOwnerClaimOutcome::HeldByOther(owner.clone()),
                "owner id alone must not reconstruct the lease capability"
            );
        }
    }

    #[test]
    fn exact_retained_continuation_transitions_foreground_owner_without_a_lease_wait() {
        let foreground = CloseoutOwnerProjection {
            cycle_id: "cycle-1".into(),
            owner_id: "foreground-1".into(),
            owner_token: "token-foreground".into(),
            owner_pid: 101,
            role: CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE.into(),
            claimed_secs: 10,
            expires_secs: 310,
        };
        let projection = CloseoutProjection {
            cycle_id: Some("cycle-1".into()),
            phase: Some(CyclePhase::WriteApplied),
            capture_id: Some("capture-1".into()),
            response_sha256: Some("response-1".into()),
            owner: Some(foreground.clone()),
            ..CloseoutProjection::default()
        };
        let resume = CloseoutOwnerClaimRequest {
            expected_cycle_id: Some("cycle-1".into()),
            owner_id: "captured-resume-1".into(),
            owner_pid: 202,
            role: CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME.into(),
            now_secs: 20,
            lease_secs: 30,
            allow_dead_owner_takeover: false,
        };
        let exact = CloseoutOwnerClaimAuthorization::RetainedContinuation {
            cycle_id: "cycle-1".into(),
            capture_id: "capture-1".into(),
            response_sha256: "response-1".into(),
        };

        assert_eq!(
            projection.decide_owner_claim(&resume, Some(true)),
            CloseoutOwnerClaimOutcome::HeldByOther(foreground.clone()),
            "ordinary recovery must remain mutually exclusive"
        );
        assert!(matches!(
            projection.decide_owner_claim_with_authorization(&resume, Some(true), &exact),
            CloseoutOwnerClaimOutcome::Acquired(CloseoutOwnerProjection {
                ref owner_id,
                owner_pid: 202,
                ..
            }) if owner_id == "captured-resume-1"
        ));

        for authorization in [
            CloseoutOwnerClaimAuthorization::RetainedContinuation {
                cycle_id: "cycle-old".into(),
                capture_id: "capture-1".into(),
                response_sha256: "response-1".into(),
            },
            CloseoutOwnerClaimAuthorization::RetainedContinuation {
                cycle_id: "cycle-1".into(),
                capture_id: "capture-old".into(),
                response_sha256: "response-1".into(),
            },
            CloseoutOwnerClaimAuthorization::RetainedContinuation {
                cycle_id: "cycle-1".into(),
                capture_id: "capture-1".into(),
                response_sha256: "response-old".into(),
            },
        ] {
            assert_eq!(
                projection.decide_owner_claim_with_authorization(
                    &resume,
                    Some(true),
                    &authorization,
                ),
                CloseoutOwnerClaimOutcome::HeldByOther(foreground.clone()),
                "stale continuation identity must not displace a live owner"
            );
        }
    }

    /// `#resumemaintrace`: the exact continuation must not displace a live
    /// foreground finalize that still holds the document apply transaction.
    #[test]
    fn exact_retained_continuation_yields_to_a_foreground_inside_its_apply_transaction() {
        let foreground = CloseoutOwnerProjection {
            cycle_id: "cycle-1".into(),
            owner_id: "foreground-1".into(),
            owner_token: "token-foreground".into(),
            owner_pid: 101,
            role: CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE.into(),
            claimed_secs: 10,
            expires_secs: 310,
        };
        let projection = CloseoutProjection {
            cycle_id: Some("cycle-1".into()),
            phase: Some(CyclePhase::WriteApplied),
            capture_id: Some("capture-1".into()),
            response_sha256: Some("response-1".into()),
            owner: Some(foreground.clone()),
            ..CloseoutProjection::default()
        };
        let resume = CloseoutOwnerClaimRequest {
            expected_cycle_id: Some("cycle-1".into()),
            owner_id: "captured-resume-1".into(),
            owner_pid: 202,
            role: CLOSEOUT_OWNER_ROLE_CAPTURED_FINALIZE_RESUME.into(),
            now_secs: 20,
            lease_secs: 30,
            allow_dead_owner_takeover: false,
        };
        let exact = || CloseoutOwnerClaimAuthorization::RetainedContinuation {
            cycle_id: "cycle-1".into(),
            capture_id: "capture-1".into(),
            response_sha256: "response-1".into(),
        };

        let in_transaction =
            exact().yield_to_incumbent_apply_transaction(Some(&foreground), Some(101));
        assert_eq!(in_transaction, CloseoutOwnerClaimAuthorization::Exclusive);
        assert_eq!(
            projection.decide_owner_claim_with_authorization(&resume, Some(true), &in_transaction),
            CloseoutOwnerClaimOutcome::HeldByOther(foreground.clone()),
            "a foreground inside its apply transaction keeps its closeout lease"
        );

        for holder in [None, Some(202), Some(303)] {
            let authorization =
                exact().yield_to_incumbent_apply_transaction(Some(&foreground), holder);
            assert_eq!(
                authorization,
                exact(),
                "holder {holder:?} is not the incumbent"
            );
            assert!(matches!(
                projection.decide_owner_claim_with_authorization(
                    &resume,
                    Some(true),
                    &authorization
                ),
                CloseoutOwnerClaimOutcome::Acquired(CloseoutOwnerProjection { owner_pid: 202, .. })
            ));
        }

        let recovery = CloseoutOwnerProjection {
            role: "session_check_recovery".into(),
            ..foreground.clone()
        };
        assert_eq!(
            exact().yield_to_incumbent_apply_transaction(Some(&recovery), Some(101)),
            exact(),
            "only a foreground finalize incumbent is protected by this rule"
        );
        assert_eq!(
            CloseoutOwnerClaimAuthorization::Exclusive
                .yield_to_incumbent_apply_transaction(Some(&foreground), Some(101)),
            CloseoutOwnerClaimAuthorization::Exclusive
        );
    }

    #[test]
    fn exact_owner_release_cannot_clear_a_newer_lazily_claim() {
        let mut projection = DocumentStateProjection::new("doc-owner");
        projection.apply(&StateFact::PreflightStarted {
            document_hash: "doc-owner".into(),
            cycle_id: "cycle-1".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        projection.apply(&StateFact::CloseoutOwnerClaimed {
            document_hash: "doc-owner".into(),
            cycle_id: "cycle-1".into(),
            owner_id: "owner-new".into(),
            owner_token: "token-new".into(),
            owner_pid: 202,
            role: "recovery".into(),
            claimed_secs: 20,
            expires_secs: 50,
        });
        projection.apply(&StateFact::CloseoutOwnerReleased {
            document_hash: "doc-owner".into(),
            cycle_id: "cycle-1".into(),
            owner_id: "owner-old".into(),
            reason: "late_drop".into(),
            released_secs: 21,
        });
        assert_eq!(
            projection
                .closeout
                .owner
                .as_ref()
                .map(|owner| owner.owner_id.as_str()),
            Some("owner-new")
        );

        projection.apply(&StateFact::CloseoutOwnerReleased {
            document_hash: "doc-owner".into(),
            cycle_id: "cycle-1".into(),
            owner_id: "owner-new".into(),
            reason: "finished".into(),
            released_secs: 22,
        });
        assert!(projection.closeout.owner.is_none());
    }

    fn authority_event(
        event_id: &str,
        document_hash: &str,
        authority: DocumentAuthority,
        authority_epoch: u64,
    ) -> StateEvent {
        state_event(
            event_id,
            StateFact::DocumentAuthorityObserved {
                document_hash: document_hash.into(),
                authority,
                authority_epoch,
                source: "test".into(),
                reason: "test".into(),
                content_hash: None,
                editor_id: None,
            },
        )
    }

    #[test]
    fn realtime_steering_is_scoped_to_the_open_closeout_cycle() {
        use agent_doc_turn::cp_projection::{
            TurnSteeringElementProjection, TurnSteeringProjection, TurnSteeringState,
        };

        let mut projection = DocumentStateProjection::new("doc-steering");
        projection.apply(&StateFact::PreflightStarted {
            document_hash: "doc-steering".into(),
            cycle_id: "cycle-1".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        let elements = BTreeMap::from([
            (
                "first-id".into(),
                TurnSteeringElementProjection {
                    state: TurnSteeringState::PromptTarget,
                    ordinal: 0,
                    preview: Some("first prompt".into()),
                    verbatim: "first prompt".into(),
                },
            ),
            (
                "second-id".into(),
                TurnSteeringElementProjection {
                    state: TurnSteeringState::PromptTarget,
                    ordinal: 1,
                    preview: Some("second prompt".into()),
                    verbatim: "second prompt".into(),
                },
            ),
        ]);
        projection.apply(&StateFact::RealtimeSteeringObserved {
            document_hash: "doc-steering".into(),
            cycle_id: "cycle-1".into(),
            steering: TurnSteeringProjection::observed_identity_set(
                TurnSteeringState::PromptTarget,
                Some("first prompt".into()),
                Some("both prompts verbatim".into()),
                elements,
            ),
            content_hash: "hash-1".into(),
        });
        assert_eq!(projection.closeout.realtime_steering.count, 2);
        assert_eq!(projection.closeout.realtime_steering.elements.len(), 2);
        assert_eq!(
            projection
                .closeout
                .realtime_steering
                .observed_content_hash
                .as_deref(),
            Some("hash-1")
        );
        assert_eq!(
            projection.closeout.realtime_steering.verbatim.as_deref(),
            Some("both prompts verbatim")
        );

        projection.apply(&StateFact::RealtimeSteeringObserved {
            document_hash: "doc-steering".into(),
            cycle_id: "cycle-1".into(),
            steering: TurnSteeringProjection::observed_identity_set(
                TurnSteeringState::PromptTarget,
                Some("second prompt".into()),
                Some("second prompt".into()),
                BTreeMap::from([(
                    "second-id".into(),
                    TurnSteeringElementProjection {
                        state: TurnSteeringState::PromptTarget,
                        ordinal: 0,
                        preview: Some("second prompt".into()),
                        verbatim: "second prompt".into(),
                    },
                )]),
            ),
            content_hash: "hash-2".into(),
        });
        assert_eq!(projection.closeout.realtime_steering.elements.len(), 1);
        assert_eq!(
            projection
                .closeout
                .realtime_steering
                .observed_content_hash
                .as_deref(),
            Some("hash-2")
        );
        assert!(
            !projection
                .closeout
                .realtime_steering
                .elements
                .contains_key("first-id")
        );
        assert!(
            projection
                .closeout
                .realtime_steering
                .elements
                .contains_key("second-id")
        );

        projection.apply(&StateFact::CommitObserved {
            document_hash: "doc-steering".into(),
            cycle_id: "cycle-1".into(),
            commit: "abc123".into(),
            file_hash: None,
            snapshot_hash: None,
        });
        assert!(!projection.closeout.realtime_steering.is_present());

        projection.apply(&StateFact::PreflightStarted {
            document_hash: "doc-steering".into(),
            cycle_id: "cycle-2".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        projection.apply(&StateFact::RealtimeSteeringObserved {
            document_hash: "doc-steering".into(),
            cycle_id: "cycle-1".into(),
            steering: TurnSteeringProjection::observed(
                TurnSteeringState::ContentEdit,
                Some("stale".into()),
            ),
            content_hash: "hash-stale".into(),
        });
        assert!(!projection.closeout.realtime_steering.is_present());
    }

    #[test]
    fn post_commit_capture_replays_do_not_reopen_committed_cycle() {
        // #closeoutcommitfactmissing live order (fpe.md state.db 511361..511365).
        let doc = "doc-fpe";
        let committed = "524cf7";
        let mut projection = DocumentStateProjection::new(doc);
        projection.apply(&StateFact::CommitObserved {
            document_hash: doc.into(),
            cycle_id: "synthetic-1".into(),
            commit: format!("content:{committed}"),
            file_hash: Some(committed.into()),
            snapshot_hash: Some(committed.into()),
        });
        assert_eq!(projection.closeout.phase, Some(CyclePhase::Committed));
        let capture = |cycle: &str| StateFact::ResponseCaptured {
            document_hash: doc.into(),
            cycle_id: cycle.into(),
            capture_id: cycle.into(),
            response_sha256: "d0837a".into(),
            response_body: Some("### Re: x".into()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: Some(committed.into()),
            snapshot_hash: None,
            baseline_content: None,
        };
        projection.apply(&capture("cycle-older"));
        projection.apply(&capture("synthetic-1"));
        projection.apply(&StateFact::ResponseCellAdded {
            document_hash: doc.into(),
            cycle_id: "synthetic-1".into(),
            operation_id: "response-cell:synthetic-1:d0837a".into(),
            cell_id: "r:1".into(),
            response_sha256: "d0837a".into(),
            content_hash: committed.into(),
            applied: false,
        });
        projection.apply(&StateFact::WriteApplied {
            document_hash: doc.into(),
            cycle_id: "synthetic-1".into(),
            patch_id: None,
            file_hash: Some(committed.into()),
            snapshot_hash: None,
        });

        assert_eq!(projection.closeout.cycle_id.as_deref(), Some("synthetic-1"));
        assert_eq!(projection.closeout.phase, Some(CyclePhase::Committed));
        // Only the older cycle's replay is refused; the committed cycle's own
        // late facts are admitted and the cycle machine keeps it committed.
        assert_eq!(projection.rejected_stale_events.len(), 1);

        // A different cycle carrying NEW content is real progress, and a new
        // preflight still opens the next cycle.
        projection.apply(&StateFact::ResponseCaptured {
            document_hash: doc.into(),
            cycle_id: "cycle-next".into(),
            capture_id: "cycle-next".into(),
            response_sha256: "fresh".into(),
            response_body: Some("### Re: y".into()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: Some("new-content".into()),
            snapshot_hash: None,
            baseline_content: None,
        });
        assert_eq!(projection.closeout.cycle_id.as_deref(), Some("cycle-next"));
        assert_eq!(
            projection.closeout.phase,
            Some(CyclePhase::ResponseCaptured)
        );
    }

    #[test]
    fn document_authority_rejects_late_disk_replica_after_active_editor() {
        let mut ledger = EventLedger::new();
        ledger.append(authority_event(
            "e1",
            "doc-authority",
            DocumentAuthority::EditorRelay,
            10,
        ));
        ledger.append(authority_event(
            "e2",
            "doc-authority",
            DocumentAuthority::DiskReplica,
            9,
        ));

        let projection = ledger
            .project_document("doc-authority")
            .expect("projection exists");
        let authority = projection
            .document
            .latest_authority
            .expect("authority projected");
        assert_eq!(authority.authority, DocumentAuthority::EditorRelay);
        assert_eq!(authority.authority_epoch, 10);
        let editor_plane = projection
            .document
            .latest_editor_authority
            .as_ref()
            .expect("editor plane projected");
        assert_eq!(editor_plane.authority_epoch, 10);
        let disk_plane = projection
            .document
            .latest_disk_authority
            .as_ref()
            .expect("late disk remains a plane observation");
        assert_eq!(disk_plane.authority_epoch, 9);
        assert_eq!(projection.rejected_stale_events.len(), 1);
        assert_eq!(
            projection.rejected_stale_events[0].domain,
            StateDomain::Document
        );
    }

    #[test]
    fn document_authority_allows_newer_disk_replica_after_detach() {
        let mut ledger = EventLedger::new();
        ledger.append(authority_event(
            "e1",
            "doc-authority-detach",
            DocumentAuthority::EditorRelay,
            10,
        ));
        ledger.append(authority_event(
            "e2",
            "doc-authority-detach",
            DocumentAuthority::DiskReplica,
            11,
        ));

        let projection = ledger
            .project_document("doc-authority-detach")
            .expect("projection exists");
        let authority = projection
            .document
            .latest_authority
            .expect("authority projected");
        assert_eq!(authority.authority, DocumentAuthority::DiskReplica);
        assert_eq!(authority.authority_epoch, 11);
        assert!(projection.rejected_stale_events.is_empty());
    }

    fn socket_apply_events(
        prefix: &str,
        document_hash: &str,
        patch_id: &str,
        generation: u64,
    ) -> Vec<StateEvent> {
        vec![
            state_event(
                format!("{prefix}:editor-generation"),
                StateFact::OwnerGenerationChanged {
                    document_hash: document_hash.into(),
                    owner: StateOwner::EditorIpcBridge,
                    generation,
                },
            ),
            state_event(
                format!("{prefix}:patch-queued"),
                StateFact::EditorPatchQueued {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation,
                },
            ),
            state_event(
                format!("{prefix}:patch-applied"),
                StateFact::EditorPatchApplied {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation,
                },
            ),
        ]
    }

    fn file_retry_then_apply_events(
        prefix: &str,
        document_hash: &str,
        patch_id: &str,
        generation: u64,
        reason: &str,
    ) -> Vec<StateEvent> {
        vec![
            state_event(
                format!("{prefix}:editor-generation-{generation}"),
                StateFact::OwnerGenerationChanged {
                    document_hash: document_hash.into(),
                    owner: StateOwner::EditorIpcBridge,
                    generation,
                },
            ),
            state_event(
                format!("{prefix}:patch-queued-{generation}"),
                StateFact::EditorPatchQueued {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation,
                },
            ),
            state_event(
                format!("{prefix}:proof-insufficient"),
                StateFact::IpcProofInsufficient {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation,
                    reason: reason.into(),
                },
            ),
            state_event(
                format!("{prefix}:retry-requested"),
                StateFact::EditorPatchRetryRequested {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation,
                    reason: "retry_without_disk_write".into(),
                },
            ),
            state_event(
                format!("{prefix}:editor-generation-{}", generation + 1),
                StateFact::OwnerGenerationChanged {
                    document_hash: document_hash.into(),
                    owner: StateOwner::EditorIpcBridge,
                    generation: generation + 1,
                },
            ),
            state_event(
                format!("{prefix}:patch-requeued"),
                StateFact::EditorPatchQueued {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation + 1,
                },
            ),
            state_event(
                format!("{prefix}:patch-applied"),
                StateFact::EditorPatchApplied {
                    document_hash: document_hash.into(),
                    patch_id: patch_id.into(),
                    actor_generation: generation + 1,
                },
            ),
        ]
    }

    fn route_started_events(
        prefix: &str,
        document_hash: &str,
        pane_id: &str,
        generation: u64,
    ) -> Vec<StateEvent> {
        vec![
            state_event(
                format!("{prefix}:route-generation"),
                StateFact::OwnerGenerationChanged {
                    document_hash: document_hash.into(),
                    owner: StateOwner::RouteDispatch,
                    generation,
                },
            ),
            state_event(
                format!("{prefix}:route-pane"),
                StateFact::RoutePaneObserved {
                    document_hash: document_hash.into(),
                    pane_id: pane_id.into(),
                    actor_generation: generation,
                },
            ),
            state_event(
                format!("{prefix}:route-prompt-ready"),
                StateFact::RouteReadinessObserved {
                    document_hash: document_hash.into(),
                    actor_generation: generation,
                    event: RouteReadinessEvent::PromptReady,
                },
            ),
            state_event(
                format!("{prefix}:route-started"),
                StateFact::RouteReadinessObserved {
                    document_hash: document_hash.into(),
                    actor_generation: generation,
                    event: RouteReadinessEvent::DispatchAuthorized,
                },
            ),
        ]
    }

    fn route_proven_events(
        prefix: &str,
        document_hash: &str,
        generation: u64,
        proof_id: &str,
    ) -> Vec<StateEvent> {
        vec![
            state_event(
                format!("{prefix}:route-accepted"),
                StateFact::RouteReadinessObserved {
                    document_hash: document_hash.into(),
                    actor_generation: generation,
                    event: RouteReadinessEvent::DispatchAccepted,
                },
            ),
            state_event(
                format!("{prefix}:route-proven"),
                StateFact::DispatchProofObserved {
                    document_hash: document_hash.into(),
                    actor_generation: generation,
                    proof_id: proof_id.into(),
                },
            ),
            state_event(
                format!("{prefix}:proof-marker-observed"),
                StateFact::ProofMarkerObserved {
                    document_hash: document_hash.into(),
                    marker: "dispatch_start".into(),
                    source: proof_id.into(),
                },
            ),
        ]
    }

    fn route_blocked_events(
        prefix: &str,
        document_hash: &str,
        generation: u64,
        reason: &str,
    ) -> Vec<StateEvent> {
        vec![
            state_event(
                format!("{prefix}:route-blocked"),
                StateFact::RouteReadinessObserved {
                    document_hash: document_hash.into(),
                    actor_generation: generation,
                    event: RouteReadinessEvent::Blocked,
                },
            ),
            state_event(
                format!("{prefix}:proof-marker-disproved"),
                StateFact::ProofMarkerDisproved {
                    document_hash: document_hash.into(),
                    marker: "dispatch_start".into(),
                    source: reason.into(),
                },
            ),
        ]
    }

    #[test]
    fn pending_response_projection_is_state_backbone_authority() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "p1",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                session_id: Some("session-1".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "p2",
            StateFact::ResponseCaptured {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                capture_id: "capture-1".into(),
                response_sha256: "sha-response".into(),
                response_body: Some("### Re: topic — gpt-5\n\nDone.\n".into()),
                intent_body: Some(
                    "<!-- agent:patch:exchange -->\nDone.\n<!-- /agent:patch:exchange -->\n<!-- agent:patch:backlog -->\n- [ ] [#bpcontract] Preserve every pending change.\n<!-- /agent:patch:backlog -->\n"
                        .into(),
                ),
                mutation_plan_json: Some("{\"pending_edit\":[\"#bpcontract=keep open\"]}".into()),
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        let captured = projected
            .closeout
            .captured_response
            .as_ref()
            .expect("canonical response proof");
        assert_eq!(captured.response_body, "### Re: topic — gpt-5\n\nDone.\n");
        assert!(
            captured
                .intent_body
                .as_deref()
                .is_some_and(|intent| intent.contains("[#bpcontract]")),
            "canonical response proof and replayable full intent must remain distinct"
        );
        let pending = projected.closeout.pending_response.unwrap();
        assert_eq!(pending.cycle_id, "cycle-1");
        assert_eq!(pending.capture_id, "capture-1");
        assert_eq!(
            pending.response_body,
            "<!-- agent:patch:exchange -->\nDone.\n<!-- /agent:patch:exchange -->\n<!-- agent:patch:backlog -->\n- [ ] [#bpcontract] Preserve every pending change.\n<!-- /agent:patch:backlog -->\n"
        );

        ledger.append(state_event(
            "p3",
            StateFact::WriteApplied {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                patch_id: Some("patch-1".into()),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.closeout.pending_response, None);
        assert_eq!(
            projected.closeout.pending_response_clear_reason.as_deref(),
            Some("write_applied")
        );
    }

    #[test]
    fn response_cell_receipt_is_the_write_applied_transition_and_is_replay_safe() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "cell-preflight",
            StateFact::PreflightStarted {
                document_hash: "doc-cell".into(),
                cycle_id: "cycle-cell".into(),
                session_id: Some("session-cell".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "cell-pending",
            StateFact::ResponseCaptured {
                document_hash: "doc-cell".into(),
                cycle_id: "cycle-cell".into(),
                capture_id: "capture-cell".into(),
                response_sha256: "response-sha".into(),
                response_body: Some("### Re: cell — gpt-5\n\nDone.\n".into()),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));
        let receipt = state_event(
            "cell-receipt",
            StateFact::ResponseCellAdded {
                document_hash: "doc-cell".into(),
                cycle_id: "cycle-cell".into(),
                operation_id: "response-cell:cycle-cell:response-sha".into(),
                cell_id: "cell-id".into(),
                response_sha256: "response-sha".into(),
                content_hash: "content-sha".into(),
                applied: true,
            },
        );
        ledger.append(receipt.clone());
        ledger.append(receipt);
        assert_eq!(
            ledger.document_epoch("doc-cell"),
            3,
            "duplicate operation fact must not advance the accepted epoch"
        );

        let projected = ledger.project_document("doc-cell").unwrap();
        assert_eq!(projected.closeout.phase, Some(CyclePhase::WriteApplied));
        assert_eq!(projected.closeout.pending_response, None);
        assert_eq!(
            projected.closeout.pending_response_clear_reason.as_deref(),
            Some("response_cell_added")
        );
        let cell = projected
            .closeout
            .response_cell
            .expect("response cell receipt");
        assert_eq!(cell.cell_id, "cell-id");
        assert_eq!(cell.operation_id, "response-cell:cycle-cell:response-sha");
        assert!(cell.applied);
    }

    #[test]
    fn response_captured_projection_keeps_guard_payload_after_commit() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "r1",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                session_id: Some("session-1".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "r2",
            StateFact::ResponseCaptured {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                capture_id: "capture-1".into(),
                response_sha256: "sha-response".into(),
                response_body: Some("### Re: topic - gpt-5\n\nDone.\n".into()),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: Some("file-sha".into()),
                snapshot_hash: Some("snapshot-sha".into()),
                baseline_content: Some("captured baseline\n".into()),
            },
        ));
        ledger.append(state_event(
            "r3",
            StateFact::WriteApplied {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                patch_id: Some("patch-1".into()),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "r4",
            StateFact::CommitObserved {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                commit: "head-sha".into(),
                file_hash: None,
                snapshot_hash: None,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.closeout.phase, Some(CyclePhase::Committed));
        let captured = projected
            .closeout
            .captured_response
            .expect("captured response projection");
        assert_eq!(captured.cycle_id, "cycle-1");
        assert_eq!(captured.capture_id, "capture-1");
        assert_eq!(captured.response_sha256, "sha-response");
        assert_eq!(captured.response_body, "### Re: topic - gpt-5\n\nDone.\n");
        assert_eq!(captured.file_hash.as_deref(), Some("file-sha"));
        assert_eq!(captured.snapshot_hash.as_deref(), Some("snapshot-sha"));
        assert_eq!(
            captured.baseline_content.as_deref(),
            Some("captured baseline\n")
        );
    }

    #[test]
    fn write_applied_records_pending_response_clear_without_capture_event() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "p1",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                session_id: Some("session-1".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "p2",
            StateFact::WriteApplied {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                patch_id: Some("patch-1".into()),
                file_hash: None,
                snapshot_hash: None,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.closeout.pending_response, None);
        assert_eq!(
            projected.closeout.pending_response_clear_reason.as_deref(),
            Some("write_applied")
        );
    }

    #[test]
    fn semantic_merge_conflict_projection_is_cycle_local_and_legacy_carry_is_ignored() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "cycle-1-start",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                session_id: None,
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "cycle-1-conflict",
            StateFact::DocumentCellMergeConflictObserved {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                component: "exchange".into(),
                id: "node-1".into(),
                reason: "same_node_operator_override".into(),
                detail: "operator value won".into(),
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(
            projected.closeout.semantic_merge_conflict_advisories.len(),
            1
        );

        ledger.append(state_event(
            "cycle-2-start",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-2".into(),
                session_id: None,
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "cycle-2-legacy-carry",
            StateFact::LegacyMergeConflictCarriedForward {
                document_hash: "doc-a".into(),
                source_cycle_id: Some("cycle-1".into()),
                target_cycle_id: "cycle-2".into(),
                component: "exchange".into(),
                id: "node-1".into(),
                reason: "same_node_operator_override".into(),
                detail: "operator value won".into(),
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.closeout.cycle_id.as_deref(), Some("cycle-2"));
        assert!(
            projected
                .closeout
                .semantic_merge_conflict_advisories
                .is_empty(),
            "legacy courtesy-turn carry facts remain readable but have no projected effect"
        );
    }

    #[test]
    fn terminal_closeout_proof_projects_hash_agreement_payload() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "cycle-1-start",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                session_id: None,
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "cycle-1-commit",
            StateFact::CommitObserved {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                commit: "abc123".into(),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "cycle-1-proof",
            StateFact::TerminalCloseoutProofRecorded {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                last_event: "commit_success".into(),
                did_commit: true,
                file_hash: "file-sha".into(),
                snapshot_hash: "head-sha".into(),
                head_hash: "head-sha".into(),
                state_file_hash_matches: false,
                state_snapshot_hash_matches: true,
                agreement: TerminalCloseoutAgreement::SnapshotHeadVisibleDrift,
                response_materialized_in_head: true,
                capture_id: Some("capture-1".into()),
                response_sha256: Some("response-sha".into()),
                recorded_at_ms: 42,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(
            projected.proof.latest_terminal_closeout_cycle_id.as_deref(),
            Some("cycle-1")
        );
        let proof = projected
            .proof
            .terminal_closeouts
            .get("cycle-1")
            .expect("terminal proof projection");
        assert_eq!(proof.last_event, "commit_success");
        assert_eq!(proof.snapshot_hash, "head-sha");
        assert_eq!(proof.head_hash, "head-sha");
        assert_eq!(proof.file_hash, "file-sha");
        assert!(!proof.state_file_hash_matches);
        assert!(proof.state_snapshot_hash_matches);
        assert_eq!(
            proof.agreement,
            TerminalCloseoutAgreement::SnapshotHeadVisibleDrift
        );
        assert!(proof.response_materialized_in_head);
        assert_eq!(proof.capture_id.as_deref(), Some("capture-1"));
        assert_eq!(proof.response_sha256.as_deref(), Some("response-sha"));
        assert_eq!(proof.recorded_at_ms, 42);
    }

    #[test]
    fn closeout_recovery_evidence_projects_recovery_payload() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "cycle-1-recovery-evidence",
            StateFact::CloseoutRecoveryEvidenceRecorded {
                document_hash: "doc-a".into(),
                evidence_key: "evidence-sha".into(),
                visible_markdown_hash: "visible-sha".into(),
                snapshot_hash: Some("snapshot-sha".into()),
                active_cycle_id: Some("cycle-1".into()),
                active_cycle_phase: Some(CyclePhase::ResponseCaptured),
                active_capture_id: Some("capture-1".into()),
                active_capture_cycle_id: Some("cycle-1".into()),
                active_capture_state: Some("captured".into()),
                active_capture_response_sha256: Some("response-sha".into()),
                response_body: CloseoutRecoveryResponseBodyEvidence::SupersededByVisibleExchange {
                    capture_id: "capture-1".into(),
                    proof: "heading is answered".into(),
                },
                queue_only_drift: Some(CloseoutRecoveryQueueOnlyDriftEvidence {
                    file_hash_mismatch: true,
                    snapshot_hash_mismatch: false,
                    proven_queue_only: true,
                }),
                snapshot_head_drift: Some(CloseoutRecoveryDriftEvidence::MetadataOnly),
                snapshot_visible_drift: Some(CloseoutRecoveryDriftEvidence::BoundaryOnly),
                editor_ipc: CloseoutRecoveryEditorIpcEvidence::DivergedLiveBuffer {
                    live_buffer_count: 1,
                    editor_id: Some("editor-1".into()),
                    live_len: 128,
                    live_hash: "live-sha".into(),
                    socket_degraded: true,
                },
                binary_freshness: CloseoutRecoveryBinaryFreshnessEvidence::Stale {
                    warning: "binary stale".into(),
                },
                recorded_at_ms: 42,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(
            projected
                .proof
                .latest_closeout_recovery_evidence_key
                .as_deref(),
            Some("evidence-sha")
        );
        let evidence = projected
            .proof
            .closeout_recovery_evidence
            .get("evidence-sha")
            .expect("closeout recovery evidence projection");
        assert_eq!(evidence.visible_markdown_hash, "visible-sha");
        assert_eq!(evidence.snapshot_hash.as_deref(), Some("snapshot-sha"));
        assert_eq!(evidence.active_cycle_id.as_deref(), Some("cycle-1"));
        assert_eq!(
            evidence.active_cycle_phase,
            Some(CyclePhase::ResponseCaptured)
        );
        assert_eq!(evidence.active_capture_id.as_deref(), Some("capture-1"));
        assert_eq!(
            evidence.active_capture_response_sha256.as_deref(),
            Some("response-sha")
        );
        assert_eq!(
            evidence
                .queue_only_drift
                .as_ref()
                .map(|drift| drift.proven_queue_only),
            Some(true)
        );
        assert_eq!(
            evidence.snapshot_head_drift,
            Some(CloseoutRecoveryDriftEvidence::MetadataOnly)
        );
        assert_eq!(
            evidence.snapshot_visible_drift,
            Some(CloseoutRecoveryDriftEvidence::BoundaryOnly)
        );
        assert!(matches!(
            evidence.response_body,
            CloseoutRecoveryResponseBodyEvidence::SupersededByVisibleExchange { .. }
        ));
        assert!(matches!(
            evidence.editor_ipc,
            CloseoutRecoveryEditorIpcEvidence::DivergedLiveBuffer { .. }
        ));
        assert!(matches!(
            evidence.binary_freshness,
            CloseoutRecoveryBinaryFreshnessEvidence::Stale { .. }
        ));
        assert_eq!(evidence.recorded_at_ms, 42);
    }

    #[test]
    fn replay_projection_reduces_events_idempotently() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "e1",
            StateFact::PreflightStarted {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                session_id: Some("session-1".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "e2",
            StateFact::BaselineSaved {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                baseline_hash: "baseline-a".into(),
                baseline_path: Some(".agent-doc/baselines/doc-a.md".into()),
            },
        ));
        ledger.append(state_event(
            "e3",
            StateFact::OwnerGenerationChanged {
                document_hash: "doc-a".into(),
                owner: StateOwner::EditorIpcBridge,
                generation: 7,
            },
        ));
        ledger.append(state_event(
            "e4",
            StateFact::QueueHeadSelected {
                document_hash: "doc-a".into(),
                node_key: "queue-node-1".into(),
                backlog_id: Some("#advr-state".into()),
                prompt_text: None,
                drainable: true,
                hosting_epoch: None,
            },
        ));
        ledger.append(state_event(
            "e5",
            StateFact::ResponseCaptured {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                capture_id: "capture-1".into(),
                response_sha256: "sha-response".into(),
                response_body: None,
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));
        ledger.append(state_event(
            "e6",
            StateFact::EditorPatchQueued {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                actor_generation: 7,
            },
        ));
        ledger.append(state_event(
            "e7",
            StateFact::IpcProofInsufficient {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                actor_generation: 7,
                reason: "missing_response_proof".into(),
            },
        ));
        ledger.append(state_event(
            "e8",
            StateFact::EditorPatchRetryRequested {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                actor_generation: 7,
                reason: "retry_without_disk_write".into(),
            },
        ));
        ledger.append(state_event(
            "e9",
            StateFact::EditorPatchApplied {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                actor_generation: 7,
            },
        ));
        ledger.append(state_event(
            "e10",
            StateFact::WriteApplied {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                patch_id: Some("patch-1".into()),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "e11",
            StateFact::CommitObserved {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
                commit: "abc123".into(),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "e12",
            StateFact::SessionCheckPassed {
                document_hash: "doc-a".into(),
                cycle_id: "cycle-1".into(),
            },
        ));
        ledger.append(state_event(
            "e13",
            StateFact::QueueHeadCompleted {
                document_hash: "doc-a".into(),
                node_key: "queue-node-1".into(),
                backlog_id: Some("#advr-state".into()),
                hosting_epoch: None,
            },
        ));

        let projection = ledger.project();
        let duplicate_replay =
            StateBackboneProjection::from_events(ledger.events().iter().chain(ledger.events()));
        assert_eq!(projection, duplicate_replay);

        let doc = projection.document("doc-a").unwrap();
        assert_eq!(doc.closeout.phase, Some(CyclePhase::Committed));
        assert!(doc.closeout.session_check_passed);
        assert_eq!(doc.queue.active_head, None);
        assert_eq!(
            doc.queue.heads["queue-node-1"].phase,
            QueueHeadPhase::Completed
        );
        assert_eq!(
            doc.transport.patches["patch-1"].phase,
            TransportPatchPhase::Applied
        );
    }

    #[test]
    fn file_watch_change_projects_latest_document_event() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "watch-1",
            StateFact::FileWatchChangeObserved {
                document_hash: "doc-watch".into(),
                path: "/tmp/doc-watch.md".into(),
                watch_generation: 1,
                content_hash: "hash-one".into(),
            },
        ));
        ledger.append(state_event(
            "watch-2",
            StateFact::FileWatchChangeObserved {
                document_hash: "doc-watch".into(),
                path: "/tmp/doc-watch.md".into(),
                watch_generation: 2,
                content_hash: "hash-two".into(),
            },
        ));

        let projection = ledger.project();
        let latest = projection
            .document("doc-watch")
            .and_then(|doc| doc.document.latest_file_watch_change.as_ref())
            .expect("watch projection");

        assert_eq!(latest.watch_generation, 2);
        assert_eq!(latest.content_hash, "hash-two");
    }

    #[test]
    fn document_disk_write_projection_is_monotonic_under_reordered_replay() {
        let newer = StateFact::DocumentDiskWriteObserved {
            document_hash: "doc-write".into(),
            generation: 20,
            content_len: 200,
            content_hash: "hash-new".into(),
            write_id: "write-new".into(),
            actor: "agent".into(),
        };
        let older = StateFact::DocumentDiskWriteObserved {
            document_hash: "doc-write".into(),
            generation: 10,
            content_len: 100,
            content_hash: "hash-old".into(),
            write_id: "write-old".into(),
            actor: "agent".into(),
        };

        let mut projection = DocumentStateProjection::new("doc-write");
        projection.apply_fact(&newer);
        projection.apply_fact(&older);
        projection.apply_fact(&newer);

        let latest = projection
            .document
            .latest_disk_write
            .expect("disk write projection");
        assert_eq!(latest.generation, 20);
        assert_eq!(latest.content_hash, "hash-new");
        assert_eq!(projection.rejected_stale_events.len(), 2);
    }

    #[test]
    fn cross_editor_live_ipc_projection_summaries_match_bridge_contract() {
        let mut events = Vec::new();
        events.extend(socket_apply_events(
            "jb-socket",
            "doc-jb-socket",
            "jb-socket-patch",
            11,
        ));
        events.extend(route_started_events(
            "jb-socket",
            "doc-jb-socket",
            "%11",
            31,
        ));
        events.extend(route_proven_events(
            "jb-socket",
            "doc-jb-socket",
            31,
            "jb-socket-dispatch",
        ));

        events.extend(file_retry_then_apply_events(
            "jb-file",
            "doc-jb-file",
            "jb-file-patch",
            21,
            "socket_ack_timeout",
        ));
        events.extend(route_started_events("jb-file", "doc-jb-file", "%12", 32));
        events.extend(route_blocked_events(
            "jb-file",
            "doc-jb-file",
            32,
            "route blocked before retry proof",
        ));

        events.extend(file_retry_then_apply_events(
            "vscode-file",
            "doc-vscode-file",
            "vscode-file-patch",
            41,
            "cp_delivery_timeout",
        ));
        events.extend(route_started_events(
            "vscode-file",
            "doc-vscode-file",
            "%13",
            33,
        ));
        events.extend(route_proven_events(
            "vscode-file",
            "doc-vscode-file",
            33,
            "vscode-file-dispatch",
        ));

        let projection = StateBackboneProjection::from_events(&events);

        let jb_socket = projection.document("doc-jb-socket").unwrap();
        assert_eq!(
            jb_socket.transport.patches["jb-socket-patch"].phase,
            TransportPatchPhase::Applied
        );
        assert_eq!(
            jb_socket.route.readiness,
            RouteReadinessPhase::DispatchProven
        );
        assert!(
            jb_socket
                .route
                .dispatch_proofs
                .contains("jb-socket-dispatch")
        );
        assert_eq!(
            serde_json::to_value(jb_socket.projection_summary()).unwrap(),
            serde_json::json!({
                "routeReadiness": "dispatch_proven",
                "routePaneId": "%11",
                "latestTransportPatchId": "jb-socket-patch",
                "latestTransportPhase": "applied",
                "proofMarkers": 1,
            })
        );
        assert_eq!(
            jb_socket.projection_summary().compact(),
            "route=dispatch_proven pane=%11 transport=jb-socket-patch:applied proof_markers=1"
        );

        let jb_file = projection.document("doc-jb-file").unwrap();
        assert_eq!(
            jb_file.transport.patches["jb-file-patch"].phase,
            TransportPatchPhase::Applied
        );
        assert_eq!(
            jb_file.transport.last_unproven_reason.as_deref(),
            Some("socket_ack_timeout")
        );
        assert_eq!(
            jb_file.transport.last_retry_reason.as_deref(),
            Some("retry_without_disk_write")
        );
        assert_eq!(jb_file.route.readiness, RouteReadinessPhase::Blocked);
        assert_eq!(
            jb_file.proof.markers["dispatch_start"].phase,
            ProofGatePhase::Disproved
        );
        assert_eq!(
            jb_file.projection_summary().compact(),
            "route=blocked pane=%12 transport=jb-file-patch:applied proof_markers=1"
        );

        let vscode_file = projection.document("doc-vscode-file").unwrap();
        assert_eq!(
            vscode_file.transport.patches["vscode-file-patch"].phase,
            TransportPatchPhase::Applied
        );
        assert_eq!(
            vscode_file.transport.last_unproven_reason.as_deref(),
            Some("cp_delivery_timeout")
        );
        assert_eq!(
            vscode_file.route.readiness,
            RouteReadinessPhase::DispatchProven
        );
        assert!(
            vscode_file
                .route
                .dispatch_proofs
                .contains("vscode-file-dispatch")
        );
        assert_eq!(
            vscode_file.projection_summary().compact(),
            "route=dispatch_proven pane=%13 transport=vscode-file-patch:applied proof_markers=1"
        );
    }

    #[test]
    fn starting_actor_timeout_is_a_clearable_route_projection() {
        let events = vec![
            state_event(
                "timeout-recorded",
                StateFact::StartingActorTimeoutRecorded {
                    document_hash: "doc-a".into(),
                    pane_id: "%15".into(),
                    generation: 9,
                    log_line: "actor still starting".into(),
                },
            ),
            state_event(
                "stale-timeout-clear",
                StateFact::StartingActorTimeoutCleared {
                    document_hash: "doc-a".into(),
                    pane_id: "%old".into(),
                    generation: 8,
                },
            ),
            state_event(
                "timeout-cleared",
                StateFact::StartingActorTimeoutCleared {
                    document_hash: "doc-a".into(),
                    pane_id: "%15".into(),
                    generation: 9,
                },
            ),
        ];

        let recorded = StateBackboneProjection::from_events(&events[..1]);
        assert_eq!(
            recorded
                .document("doc-a")
                .unwrap()
                .route
                .starting_actor_timeout,
            Some(StartingActorTimeoutProjection {
                pane_id: "%15".into(),
                generation: 9,
                log_line: "actor still starting".into(),
            })
        );

        let stale_clear = StateBackboneProjection::from_events(&events[..2]);
        assert!(
            stale_clear
                .document("doc-a")
                .unwrap()
                .route
                .starting_actor_timeout
                .is_some(),
            "a stale clear must not erase a newer route timeout record"
        );

        let cleared = StateBackboneProjection::from_events(&events);
        assert_eq!(
            cleared
                .document("doc-a")
                .unwrap()
                .route
                .starting_actor_timeout,
            None
        );
    }

    #[test]
    fn startup_miss_clear_is_identity_cas_and_cannot_erase_newer_owner() {
        let recorded = state_event(
            "startup-miss-recorded",
            StateFact::StartupMissRecorded {
                document_hash: "doc-a".into(),
                file: "/project/session.md".into(),
                pane_id: "%15".into(),
                session_id: "session-new".into(),
                harness: "claude".into(),
                timestamp: 20,
                origin: "routed_trigger".into(),
                cycle_baseline_id: Some("cycle-20".into()),
            },
        );
        let stale_clear = state_event(
            "startup-miss-stale-clear",
            StateFact::StartupMissCleared {
                document_hash: "doc-a".into(),
                pane_id: "%14".into(),
                session_id: "session-old".into(),
                timestamp: 19,
            },
        );
        let matching_clear = state_event(
            "startup-miss-matching-clear",
            StateFact::StartupMissCleared {
                document_hash: "doc-a".into(),
                pane_id: "%15".into(),
                session_id: "session-new".into(),
                timestamp: 20,
            },
        );

        let stale = StateBackboneProjection::from_events([&recorded, &stale_clear]);
        assert!(
            stale
                .document("doc-a")
                .unwrap()
                .supervisor
                .startup_miss
                .is_some()
        );

        let cleared =
            StateBackboneProjection::from_events([&recorded, &stale_clear, &matching_clear]);
        assert!(
            cleared
                .document("doc-a")
                .unwrap()
                .supervisor
                .startup_miss
                .is_none()
        );
    }

    #[test]
    fn stale_actor_reports_are_rejected_by_generation() {
        let events = vec![
            state_event(
                "e1",
                StateFact::OwnerGenerationChanged {
                    document_hash: "doc-a".into(),
                    owner: StateOwner::RouteDispatch,
                    generation: 2,
                },
            ),
            state_event(
                "e2",
                StateFact::RoutePaneObserved {
                    document_hash: "doc-a".into(),
                    pane_id: "%1".into(),
                    actor_generation: 1,
                },
            ),
            state_event(
                "e3",
                StateFact::RoutePaneObserved {
                    document_hash: "doc-a".into(),
                    pane_id: "%2".into(),
                    actor_generation: 2,
                },
            ),
        ];

        let projection = StateBackboneProjection::from_events(&events);
        let doc = projection.document("doc-a").unwrap();
        assert_eq!(doc.route.pane_id.as_deref(), Some("%2"));
        assert_eq!(doc.route.readiness, RouteReadinessPhase::PaneKnown);
        assert_eq!(
            doc.rejected_stale_events,
            vec![RejectedStaleEvent {
                domain: StateDomain::Route,
                owner: StateOwner::RouteDispatch,
            }]
        );
    }

    #[test]
    fn supervisor_hosting_switch_resets_stale_queue_overlay() {
        // `#xdocsuper1`/`#xdocsuper3`: a route-owned supervisor hosts doc-a, answers
        // a free-text queue head (completed), then the SAME pane re-hosts doc-a at a
        // higher lease epoch (a fresh host / stale-CRDT replay boundary). The prior
        // hosting's answered-head residue must be dropped, and a stale queue fact
        // stamped with the old hosting epoch must be rejected by construction.
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "host-1",
            StateFact::SupervisorHosting {
                document_hash: "doc-a".into(),
                pane_session: "%73:session-a".into(),
                lease_epoch: 1,
            },
        ));
        // Hosting epoch is now 1; the producer stamps queue facts with it.
        assert_eq!(ledger.document_hosting_epoch("doc-a"), Some(1));
        ledger.append(state_event(
            "sel-1",
            StateFact::QueueHeadSelected {
                document_hash: "doc-a".into(),
                node_key: "free-text-head".into(),
                backlog_id: None,
                prompt_text: None,
                drainable: true,
                hosting_epoch: Some(1),
            },
        ));
        ledger.append(state_event(
            "done-1",
            StateFact::QueueHeadCompleted {
                document_hash: "doc-a".into(),
                node_key: "free-text-head".into(),
                backlog_id: None,
                hosting_epoch: Some(1),
            },
        ));
        let before = ledger.project_document("doc-a").unwrap();
        assert!(before.queue.completed_heads.contains("free-text-head"));

        // Fresh host on the same document (higher lease epoch) = switch boundary.
        ledger.append(state_event(
            "host-2",
            StateFact::SupervisorHosting {
                document_hash: "doc-a".into(),
                pane_session: "%73:session-a".into(),
                lease_epoch: 2,
            },
        ));
        let after = ledger.project_document("doc-a").unwrap();
        assert_eq!(after.hosting_epoch(), Some(2));
        assert!(
            after.queue.completed_heads.is_empty(),
            "fresh host must drop the prior hosting's answered-head residue"
        );
        assert!(after.queue.heads.is_empty());
        assert_eq!(after.queue.active_head, None);

        // A stale queue fact replayed at the OLD hosting epoch is a no-op.
        ledger.append(state_event(
            "stale-done",
            StateFact::QueueHeadCompleted {
                document_hash: "doc-a".into(),
                node_key: "free-text-head".into(),
                backlog_id: None,
                hosting_epoch: Some(1),
            },
        ));
        let replayed = ledger.project_document("doc-a").unwrap();
        assert!(
            replayed.queue.completed_heads.is_empty(),
            "stale-epoch queue fact must be rejected, not re-inject the answered head"
        );
        assert_eq!(
            replayed.rejected_stale_events,
            vec![RejectedStaleEvent {
                domain: StateDomain::Queue,
                owner: StateOwner::QueueOrchestrator,
            }]
        );
    }

    #[test]
    fn cross_document_switch_does_not_contaminate_sibling_overlay() {
        // `#xdocsuper1`: ONE pane hosts doc-a (answers a head), then switches to
        // doc-b. doc-b's queue projection must read its own state with NO doc-a
        // overlay, and doc-a's state must be untouched by the switch.
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "a-host",
            StateFact::SupervisorHosting {
                document_hash: "doc-a".into(),
                pane_session: "%73:session-a".into(),
                lease_epoch: 1,
            },
        ));
        ledger.append(state_event(
            "a-done",
            StateFact::QueueHeadCompleted {
                document_hash: "doc-a".into(),
                node_key: "a-head".into(),
                backlog_id: None,
                hosting_epoch: Some(1),
            },
        ));
        // Same pane now hosts doc-b.
        ledger.append(state_event(
            "b-host",
            StateFact::SupervisorHosting {
                document_hash: "doc-b".into(),
                pane_session: "%73:session-a".into(),
                lease_epoch: 1,
            },
        ));
        ledger.append(state_event(
            "b-sel",
            StateFact::QueueHeadSelected {
                document_hash: "doc-b".into(),
                node_key: "b-head".into(),
                backlog_id: None,
                prompt_text: None,
                drainable: true,
                hosting_epoch: Some(1),
            },
        ));

        let doc_b = ledger.project_document("doc-b").unwrap();
        assert_eq!(doc_b.hosting_epoch(), Some(1));
        assert!(
            !doc_b.queue.heads.contains_key("a-head"),
            "doc-b must not inherit doc-a's queue head"
        );
        assert!(doc_b.queue.completed_heads.is_empty());
        assert_eq!(doc_b.queue.active_head.as_deref(), Some("b-head"));

        let doc_a = ledger.project_document("doc-a").unwrap();
        assert!(
            doc_a.queue.completed_heads.contains("a-head"),
            "switching the pane to doc-b must not mutate doc-a's state"
        );
        assert_eq!(doc_a.hosting_epoch(), Some(1));
    }

    #[test]
    fn re_emit_same_hosting_is_idempotent() {
        // A re-emit of the same (pane_session, lease_epoch) must not bump the
        // hosting epoch or reset the queue overlay.
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "host-1",
            StateFact::SupervisorHosting {
                document_hash: "doc-a".into(),
                pane_session: "%5:session-a".into(),
                lease_epoch: 3,
            },
        ));
        ledger.append(state_event(
            "done-1",
            StateFact::QueueHeadCompleted {
                document_hash: "doc-a".into(),
                node_key: "head".into(),
                backlog_id: None,
                hosting_epoch: Some(1),
            },
        ));
        // Different event_id, identical hosting binding (CRDT/supervisor replay).
        ledger.append(state_event(
            "host-1-replay",
            StateFact::SupervisorHosting {
                document_hash: "doc-a".into(),
                pane_session: "%5:session-a".into(),
                lease_epoch: 3,
            },
        ));
        let doc = ledger.project_document("doc-a").unwrap();
        assert_eq!(doc.hosting_epoch(), Some(1));
        assert!(
            doc.queue.completed_heads.contains("head"),
            "an idempotent re-host must not drop in-hosting queue state"
        );
    }

    #[test]
    fn visible_write_commit_candidate_requires_lazily_transport_event() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "editor-gen-7",
            StateFact::OwnerGenerationChanged {
                document_hash: "doc-a".into(),
                owner: StateOwner::EditorIpcBridge,
                generation: 7,
            },
        ));
        ledger.append(state_event(
            "patch-queued",
            StateFact::EditorPatchQueued {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                actor_generation: 7,
            },
        ));
        ledger.append(state_event(
            "candidate",
            StateFact::VisibleWriteCommitCandidateObserved {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                model_revision: 7,
                editor_visible_hash: "candidate-a".into(),
                commit_candidate_hash: "candidate-a".into(),
                commit_candidate_content: Some("editor-visible candidate".into()),
                source: "test".into(),
            },
        ));
        let doc = ledger.project_document("doc-a").unwrap();
        assert!(doc.applied_visible_write_candidate("candidate-a").is_none());

        ledger.append(state_event(
            "patch-applied",
            StateFact::EditorPatchApplied {
                document_hash: "doc-a".into(),
                patch_id: "patch-1".into(),
                actor_generation: 7,
            },
        ));
        let doc = ledger.project_document("doc-a").unwrap();
        let candidate = doc
            .applied_visible_write_candidate("candidate-a")
            .expect("applied candidate");
        assert_eq!(candidate.patch_id, "patch-1");
        assert_eq!(candidate.model_revision, 7);
        assert_eq!(
            candidate.commit_candidate_content.as_deref(),
            Some("editor-visible candidate")
        );
        assert!(doc.applied_visible_write_candidate("candidate-b").is_none());
    }

    /// The raw-content hash `DocumentWriteConverged::target_hash` would carry
    /// in these fixtures; the candidate key stays an unrelated normalized hash.
    fn retire_fixture_raw_hash(content: &str) -> String {
        format!("raw:{content}")
    }

    fn retire_fixture_candidate_hash(
        candidate: &VisibleWriteCommitCandidateProjection,
    ) -> Option<String> {
        candidate
            .commit_candidate_content
            .as_deref()
            .map(retire_fixture_raw_hash)
    }

    /// Append the controller's three-event candidate receipt (generation,
    /// patch applied, candidate) for one editor-applied visible write.
    fn append_retire_fixture_candidate(ledger: &mut EventLedger, revision: u64, content: &str) {
        ledger.append(state_event(
            format!("gen-{revision}"),
            StateFact::OwnerGenerationChanged {
                document_hash: "doc-r".into(),
                owner: StateOwner::EditorIpcBridge,
                generation: revision,
            },
        ));
        ledger.append(state_event(
            format!("applied-{revision}"),
            StateFact::EditorPatchApplied {
                document_hash: "doc-r".into(),
                patch_id: format!("patch-{revision}"),
                actor_generation: revision,
            },
        ));
        ledger.append(state_event(
            format!("candidate-{revision}"),
            StateFact::VisibleWriteCommitCandidateObserved {
                document_hash: "doc-r".into(),
                patch_id: format!("patch-{revision}"),
                model_revision: revision,
                editor_visible_hash: format!("norm:{content}"),
                commit_candidate_hash: format!("norm:{content}"),
                commit_candidate_content: Some(content.into()),
                source: "test".into(),
            },
        ));
    }

    fn append_retire_fixture_converged(ledger: &mut EventLedger, content: &str) {
        ledger.append(state_event(
            format!("converged-{content}"),
            StateFact::DocumentWriteConverged {
                document_hash: "doc-r".into(),
                intent_id: format!("intent-{content}"),
                target_hash: retire_fixture_raw_hash(content),
                source: "test".into(),
                intent_source: Default::default(),
            },
        ));
    }

    /// `#visiblecandidateretention`: a converged write retires exactly the
    /// candidates older than the candidate whose content it converged. Every
    /// other candidate answers every lookup exactly as before; the retired one
    /// answers none, and the running revision max is unchanged.
    #[test]
    fn converged_write_retires_only_candidates_older_than_its_visible_candidate() {
        let mut ledger = EventLedger::new();
        append_retire_fixture_candidate(&mut ledger, 10, "first");
        append_retire_fixture_candidate(&mut ledger, 20, "second");
        append_retire_fixture_candidate(&mut ledger, 30, "in-flight");
        append_retire_fixture_converged(&mut ledger, "second");
        let before = ledger.project_document("doc-r").unwrap();

        let retirements = before.superseded_visible_write_candidates(retire_fixture_candidate_hash);
        assert_eq!(
            retirements,
            vec![VisibleWriteCommitCandidateRetirement {
                commit_candidate_hash: "norm:first".into(),
                model_revision: 10,
                superseded_by_commit_candidate_hash: "norm:second".into(),
                superseded_by_model_revision: 20,
                converged_target_hash: "raw:second".into(),
            }],
            "only the candidate older than the converged one is superseded; the in-flight newer one is not"
        );
        for retirement in retirements {
            ledger.append(retirement.into_event("doc-r", "test"));
        }
        let after = ledger.project_document("doc-r").unwrap();

        assert!(
            after
                .applied_visible_write_candidate("norm:first")
                .is_none()
        );
        assert!(
            after
                .applied_visible_write_candidate_for_patch("patch-10")
                .is_none()
        );
        for (hash, patch) in [("norm:second", "patch-20"), ("norm:in-flight", "patch-30")] {
            assert_eq!(
                after.applied_visible_write_candidate(hash),
                before.applied_visible_write_candidate(hash),
            );
            assert!(after.applied_visible_write_candidate(hash).is_some());
            assert_eq!(
                after.applied_visible_write_candidate_for_patch(patch),
                before.applied_visible_write_candidate_for_patch(patch),
            );
        }
        assert_eq!(after.visible_write.latest_model_revision, Some(30));
        assert!(
            after
                .superseded_visible_write_candidates(retire_fixture_candidate_hash)
                .is_empty(),
            "a recorded retirement is not re-derived"
        );
    }

    /// Without a converged write naming an applied candidate's content there is
    /// no superseding candidate, so nothing retires — however many accumulate.
    #[test]
    fn retirement_needs_a_converged_write_that_names_an_applied_candidate() {
        let mut ledger = EventLedger::new();
        append_retire_fixture_candidate(&mut ledger, 10, "first");
        assert!(
            ledger
                .project_document("doc-r")
                .unwrap()
                .superseded_visible_write_candidates(retire_fixture_candidate_hash)
                .is_empty()
        );
        append_retire_fixture_candidate(&mut ledger, 20, "second");
        append_retire_fixture_converged(&mut ledger, "disk-only target");
        assert!(
            ledger
                .project_document("doc-r")
                .unwrap()
                .superseded_visible_write_candidates(retire_fixture_candidate_hash)
                .is_empty()
        );
        // The converged write names the OLDEST candidate: nothing is older.
        append_retire_fixture_converged(&mut ledger, "first");
        assert!(
            ledger
                .project_document("doc-r")
                .unwrap()
                .superseded_visible_write_candidates(retire_fixture_candidate_hash)
                .is_empty()
        );
    }

    /// A retirement covers the retired revision only: the same content
    /// re-published by the editor later is a fresh, electable candidate.
    #[test]
    fn retirement_does_not_cover_a_later_reobservation_of_the_same_content() {
        let mut ledger = EventLedger::new();
        append_retire_fixture_candidate(&mut ledger, 10, "first");
        append_retire_fixture_candidate(&mut ledger, 20, "second");
        append_retire_fixture_converged(&mut ledger, "second");
        for retirement in ledger
            .project_document("doc-r")
            .unwrap()
            .superseded_visible_write_candidates(retire_fixture_candidate_hash)
        {
            ledger.append(retirement.into_event("doc-r", "test"));
        }
        append_retire_fixture_candidate(&mut ledger, 40, "first");
        let doc = ledger.project_document("doc-r").unwrap();
        let candidate = doc
            .applied_visible_write_candidate("norm:first")
            .expect("re-observed candidate is electable");
        assert_eq!(candidate.model_revision, 40);

        let mut projection = doc.visible_write.clone();
        projection.retire_commit_candidate("norm:first", 10);
        assert_eq!(
            projection
                .commit_candidates
                .get("norm:first")
                .map(|candidate| candidate.model_revision),
            Some(40),
            "a stale retirement must not remove a newer observation"
        );
    }

    /// `#retainedrevert`: a deferred-write successor is admitted only while the
    /// pending intent of its lineage is the one it was composed over.
    #[test]
    fn deferred_write_basis_precondition_refuses_a_successor_over_an_advanced_pending() {
        fn deferred(
            intent_id: &str,
            reason: &str,
            composed_over: Option<Option<&str>>,
        ) -> StateFact {
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-basis".into(),
                intent_id: intent_id.into(),
                expected_hash: "base".into(),
                expected_content: Some("base".into()),
                target_hash: format!("target-{intent_id}"),
                target_content: format!("target {intent_id}"),
                source: "status_set".into(),
                reason: reason.into(),
                composed_over: composed_over.map(|pending| DocumentWriteComposedOver {
                    pending_intent_id: pending.map(str::to_string),
                }),
            }
        }
        let agent = "editor_projection_pending";
        let external = "pending_user_decision_external_disk_vs_editor";

        // A fresh lineage admits a successor composed over nothing.
        assert_eq!(
            deferred_write_basis_advanced(None, &deferred("a", agent, Some(None))),
            None
        );

        let mut projection = DocumentStateProjection::new("doc-basis");
        projection.apply_fact(&deferred("a", agent, Some(None)));

        // Composed over the current pending intent: admitted.
        assert_eq!(
            deferred_write_basis_advanced(
                Some(&projection),
                &deferred("b", agent, Some(Some("a")))
            ),
            None
        );
        // Composed over nothing although `a` is pending: refused.
        let refusal =
            deferred_write_basis_advanced(Some(&projection), &deferred("b", agent, Some(None)))
                .expect("a successor that never saw `a` must be refused");
        assert_eq!(refusal.current_pending.as_deref(), Some("a"));
        assert!(
            refusal
                .to_string()
                .contains(DEFERRED_WRITE_BASIS_ADVANCED_TOKEN)
        );

        // `b` lands over `a`; a writer that still composed over `a` is refused.
        projection.apply_fact(&deferred("b", agent, Some(Some("a"))));
        let refusal = deferred_write_basis_advanced(
            Some(&projection),
            &deferred("c", agent, Some(Some("a"))),
        )
        .expect("a successor composed over the superseded `a` must be refused");
        assert_eq!(refusal.composed_over.as_deref(), Some("a"));
        assert_eq!(refusal.current_pending.as_deref(), Some("b"));

        // Re-delivery of the pending fact itself is idempotent, not a refusal.
        assert_eq!(
            deferred_write_basis_advanced(
                Some(&projection),
                &deferred("b", agent, Some(Some("a")))
            ),
            None
        );
        // Facts written before the precondition existed are unconditional.
        assert_eq!(
            deferred_write_basis_advanced(Some(&projection), &deferred("d", agent, None)),
            None
        );
        // The external-disk lineage is independent of the agent lineage.
        assert_eq!(
            deferred_write_basis_advanced(Some(&projection), &deferred("x", external, Some(None))),
            None
        );
        // Convergence clears the pending intent; a fresh successor is admitted.
        projection.apply_fact(&StateFact::DocumentWriteConverged {
            document_hash: "doc-basis".into(),
            intent_id: "b".into(),
            target_hash: "target-b".into(),
            source: "test".into(),
            intent_source: "status_set".into(),
        });
        assert_eq!(
            deferred_write_basis_advanced(Some(&projection), &deferred("e", agent, Some(None))),
            None
        );
    }

    #[test]
    fn deferred_document_write_remains_durable_until_matching_convergence() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "write-deferred",
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-a".into(),
                intent_id: "intent-1".into(),
                expected_hash: "base".into(),
                expected_content: Some("editor-owned base".into()),
                target_hash: "target".into(),
                target_content: "editor-owned target".into(),
                source: "boundary".into(),
                reason: "editor_owner_without_registered_replica".into(),
                composed_over: None,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        let pending = projected
            .document
            .pending_write
            .as_ref()
            .expect("pending write");
        assert_eq!(pending.target_content, "editor-owned target");
        assert_eq!(
            pending.expected_content.as_deref(),
            Some("editor-owned base")
        );

        ledger.append(state_event(
            "wrong-write-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "intent-2".into(),
                target_hash: "target".into(),
                source: "test".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        assert!(
            ledger
                .project_document("doc-a")
                .unwrap()
                .document
                .pending_write
                .is_some(),
            "an unrelated receipt must not clear the intent"
        );

        ledger.append(state_event(
            "write-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "intent-1".into(),
                target_hash: "target".into(),
                source: "test".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        assert!(
            ledger
                .project_document("doc-a")
                .unwrap()
                .document
                .pending_write
                .is_none()
        );
    }

    #[test]
    fn superseding_closeout_stage_requires_a_newer_fact_at_a_later_stage() {
        let mut ledger = EventLedger::new();

        // A high-rank stage from before the retained intent must not satisfy it.
        // Stage ordering alone is insufficient across closeouts; the projection
        // ordinal supplies the chronological half of the proof.
        ledger.append(state_event(
            "older-reposition-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "older-reposition".into(),
                target_hash: "older-target".into(),
                source: "test".into(),
                intent_source: DocumentWriteSource::PostCommitReposition,
            },
        ));
        ledger.append(state_event(
            "write-deferred",
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-a".into(),
                intent_id: "response-write".into(),
                expected_hash: "base".into(),
                expected_content: Some("base".into()),
                target_hash: "response-target".into(),
                target_content: "response".into(),
                source: DocumentWriteSource::PendingWrite,
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        let pending = projected.document.pending_write.as_ref().unwrap();
        assert_eq!(
            projected.document.superseding_closeout_stage(pending),
            None,
            "an older post-commit reposition must not supersede a newer response write"
        );

        // A newer write at the same stage is chronological evidence, but not a
        // closeout successor. Supersession is strict in both dimensions.
        ledger.append(state_event(
            "later-response-write-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "other-response-write".into(),
                target_hash: "other-response-target".into(),
                source: "test".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        let pending = projected.document.pending_write.as_ref().unwrap();
        assert_eq!(
            projected.document.superseding_closeout_stage(pending),
            None,
            "a newer write at the same stage must not count as a successor"
        );

        ledger.append(state_event(
            "queue-mirror-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "queue-mirror".into(),
                target_hash: "queue-mirror-target".into(),
                source: "test".into(),
                intent_source: DocumentWriteSource::PendingAddSync,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        let pending = projected.document.pending_write.as_ref().unwrap();
        assert_eq!(
            projected.document.superseding_closeout_stage(pending),
            Some(CloseoutStage::QueueMirror)
        );
    }

    /// `#stategraphjoin` — machines built from one [`DocumentScope`] must have their
    /// cells in THAT scope's context, not private ones.
    ///
    /// The assertion is deliberately not "it compiles": each machine already stores a
    /// context, so a private-island version type-checks identically. Reading state
    /// back through the *scope's* context is what distinguishes a joined graph from
    /// nine islands — a machine whose cells lived in its own context could not answer
    /// through this one.
    #[test]
    fn machines_built_from_a_scope_share_that_scopes_graph() {
        let document = DocumentScope::new();
        let drain = document.queue_drain_stall(QueueDrainStallPhase::Idle);
        let head = document.queue_head(QueueHeadPhase::Pending);

        assert_eq!(drain.state_in(document.ctx()), QueueDrainStallPhase::Idle);
        assert_eq!(head.state_in(document.ctx()), QueueHeadPhase::Pending);

        // A transition on one machine is visible through the shared context, and does
        // not disturb its neighbour in the same graph.
        assert!(drain.send(QueueDrainStallEvent::Recorded));
        assert_eq!(
            drain.state_in(document.ctx()),
            QueueDrainStallPhase::Pending
        );
        assert_eq!(
            head.state_in(document.ctx()),
            QueueHeadPhase::Pending,
            "joining one graph must not entangle unrelated machines"
        );

        // A separate scope is a separate lifetime and a separate graph.
        let other = DocumentScope::new();
        let other_drain = other.queue_drain_stall(QueueDrainStallPhase::Idle);
        assert_eq!(
            other_drain.state_in(other.ctx()),
            QueueDrainStallPhase::Idle,
            "a second scope starts its own graph"
        );
    }

    #[test]
    fn retained_capture_effect_rejects_overtaking_preflight_until_convergence() {
        let document_hash = "doc-retained";
        let cycle_1 = "cycle-retained";
        let cycle_2 = "cycle-overtaking";
        let response = "### Re: retained — gpt-5\n\nThe durable response.\n";
        let target = format!(
            "# Session\n\n<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n",
            response.trim_end()
        );
        let mut ledger = EventLedger::new();

        ledger.append(state_event(
            "checkpoint-retained",
            StateFact::TurnIntentCheckpointed {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                checkpoint_sequence: 1,
                state_sha256: "checkpoint-retained-sha".into(),
                state_json: r#"{"cycle_id":"cycle-retained"}"#.into(),
            },
        ));
        ledger.append(state_event(
            "preflight-retained",
            StateFact::PreflightStarted {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                session_id: Some("session-retained".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "capture-retained",
            StateFact::ResponseCaptured {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                capture_id: "capture-retained".into(),
                response_sha256: "response-retained-sha".into(),
                response_body: Some(response.into()),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));
        ledger.append(state_event(
            "write-retained",
            StateFact::DocumentWriteDeferred {
                document_hash: document_hash.into(),
                intent_id: "intent-retained".into(),
                expected_hash: "base".into(),
                expected_content: Some("# Session\n".into()),
                target_hash: "target-retained".into(),
                target_content: target,
                source: "finalize".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));

        let retained = ledger.project_document(document_hash).unwrap();
        assert_eq!(
            retained
                .retained_captured_response_write()
                .map(|pending| pending.intent_id.as_str()),
            Some("intent-retained"),
        );
        assert_eq!(
            retained
                .document
                .pending_write
                .as_ref()
                .and_then(|pending| pending.continuation.as_ref())
                .map(|capture| (capture.cycle_id.as_str(), capture.capture_id.as_str())),
            Some((cycle_1, "capture-retained")),
            "a retained transition pins its own continuation instead of following the current cycle",
        );

        // `#convergedderived` — the same retained entry must stop being retained the
        // moment the authority is observed holding its target, WITHOUT any
        // `DocumentWriteConverged` emission. A commit path that lands the write but
        // never emits that event used to leave this entry alive forever, blocking
        // every subsequent cycle for the document while `doctor`/`session-check`/
        // `repair` all reported clean (observed 2026-07-25).
        ledger.append(state_event(
            "authority-observed-target",
            StateFact::DocumentAuthorityObserved {
                document_hash: document_hash.into(),
                authority: DocumentAuthority::EditorRelay,
                authority_epoch: 1,
                source: "test".into(),
                reason: "converged".into(),
                content_hash: Some("target-retained".into()),
                editor_id: None,
            },
        ));
        let converged = ledger.project_document(document_hash).unwrap();
        assert!(
            converged.retained_captured_response_write().is_none(),
            "an intent whose target IS the observed authority content has converged \
             by derivation; a missed emission must self-heal, not wedge"
        );

        // A different authority content must NOT be mistaken for convergence.
        ledger.append(state_event(
            "authority-observed-other",
            StateFact::DocumentAuthorityObserved {
                document_hash: document_hash.into(),
                authority: DocumentAuthority::EditorRelay,
                authority_epoch: 2,
                source: "test".into(),
                reason: "still-pending".into(),
                content_hash: Some("some-other-content".into()),
                editor_id: None,
            },
        ));
        let still_retained = ledger.project_document(document_hash).unwrap();
        assert_eq!(
            still_retained
                .retained_captured_response_write()
                .map(|pending| pending.intent_id.as_str()),
            Some("intent-retained"),
            "an unlanded write must stay retained and keep blocking a new cycle"
        );

        // Reproduce the churn: a later session tries to checkpoint and start a
        // new preflight while the captured response is still awaiting ACK.
        ledger.append(state_event(
            "checkpoint-overtaking",
            StateFact::TurnIntentCheckpointed {
                document_hash: document_hash.into(),
                cycle_id: cycle_2.into(),
                checkpoint_sequence: 2,
                state_sha256: "checkpoint-overtaking-sha".into(),
                state_json: r#"{"cycle_id":"cycle-overtaking"}"#.into(),
            },
        ));
        ledger.append(state_event(
            "preflight-overtaking",
            StateFact::PreflightStarted {
                document_hash: document_hash.into(),
                cycle_id: cycle_2.into(),
                session_id: Some("session-overtaking".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));

        let still_retained = ledger.project_document(document_hash).unwrap();
        assert_eq!(still_retained.closeout.cycle_id.as_deref(), Some(cycle_1));
        assert_eq!(
            still_retained
                .closeout
                .turn_intent_checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.cycle_id.as_str()),
            Some(cycle_1),
        );
        assert_eq!(
            still_retained
                .closeout
                .captured_response
                .as_ref()
                .map(|capture| capture.capture_id.as_str()),
            Some("capture-retained"),
        );

        ledger.append(state_event(
            "write-retained-converged",
            StateFact::DocumentWriteConverged {
                document_hash: document_hash.into(),
                intent_id: "intent-retained".into(),
                target_hash: "target-retained".into(),
                source: "editor_ack".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        ledger.append(state_event(
            "checkpoint-after-convergence",
            StateFact::TurnIntentCheckpointed {
                document_hash: document_hash.into(),
                cycle_id: cycle_2.into(),
                checkpoint_sequence: 3,
                state_sha256: "checkpoint-after-convergence-sha".into(),
                state_json: r#"{"cycle_id":"cycle-overtaking"}"#.into(),
            },
        ));
        ledger.append(state_event(
            "preflight-after-convergence",
            StateFact::PreflightStarted {
                document_hash: document_hash.into(),
                cycle_id: cycle_2.into(),
                session_id: Some("session-overtaking".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));

        let advanced = ledger.project_document(document_hash).unwrap();
        assert_eq!(advanced.closeout.cycle_id.as_deref(), Some(cycle_2));
        assert_eq!(
            advanced
                .closeout
                .turn_intent_checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.checkpoint_sequence),
            Some(3),
        );
    }

    /// GH #131 (shape 3): preflight refused every new turn with "a retained
    /// document-write effect still owns the prior captured response" while the
    /// response was already committed and the only retained intent was a later
    /// `write --done <id> --pending-only --commit` repair whose editor delivery
    /// had not converged. Replays the exact fact order through the same reducer
    /// the controller's `ingest_state_event` gate reads.
    #[test]
    fn pending_only_intent_over_committed_response_does_not_block_admission() {
        let document_hash = "doc-gh131-admission";
        let cycle_1 = "cycle-gh131-committed";
        let cycle_2 = "cycle-gh131-next";
        let response = "### Re: turn lease sweep — gpt-5\n\nThe committed response.\n";
        let committed = format!(
            "# Session\n\n<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n<!-- agent:backlog -->\n- [ ] [#turnleasesweep] sweep\n<!-- /agent:backlog -->\n",
            response.trim_end()
        );
        let done_target = committed.replace("- [ ] [#turnleasesweep] sweep\n", "");
        let mut ledger = EventLedger::new();
        let preflight = |id: &str, cycle: &str| {
            state_event(
                id,
                StateFact::PreflightStarted {
                    document_hash: document_hash.into(),
                    cycle_id: cycle.into(),
                    session_id: Some("session-gh131".into()),
                    tracked_work_maintenance_required: Some(false),
                },
            )
        };
        ledger.append(preflight("preflight-1", cycle_1));
        ledger.append(state_event(
            "capture-1",
            StateFact::ResponseCaptured {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                capture_id: "capture-gh131".into(),
                response_sha256: "response-gh131-sha".into(),
                response_body: Some(response.into()),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));
        ledger.append(state_event(
            "write-applied-1",
            StateFact::WriteApplied {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                patch_id: Some("patch-gh131".into()),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "commit-1",
            StateFact::CommitObserved {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                commit: "ba7696e".into(),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        // The pending-only repair: its base is the committed document, which
        // already carries the response; only the done reap is new.
        ledger.append(state_event(
            "write-pending-only",
            StateFact::DocumentWriteDeferred {
                document_hash: document_hash.into(),
                intent_id: "intent-pending-only".into(),
                expected_hash: "committed-hash".into(),
                expected_content: Some(committed.clone()),
                target_hash: "done-target-hash".into(),
                target_content: done_target,
                source: "pending_status_write".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));

        let retained = ledger.project_document(document_hash).unwrap();
        assert!(
            retained.document.pending_write.is_some(),
            "the pending-only intent itself stays retained until its delivery converges"
        );
        assert!(
            retained.retained_captured_response_write().is_none(),
            "an intent whose base already carries the committed response owns only its own delta"
        );

        ledger.append(preflight("preflight-2", cycle_2));
        let admitted = ledger.project_document(document_hash).unwrap();
        assert_eq!(
            admitted.closeout.cycle_id.as_deref(),
            Some(cycle_2),
            "turn admission must not be refused over a response that is already committed"
        );
    }

    /// The conservative half of the same rule: a response-bearing intent whose
    /// base LACKS the body still owns the capture even after the cycle crossed
    /// `committed`, and a later pending-only intent does not launder that away.
    #[test]
    fn response_bearing_intent_still_owns_capture_after_cycle_commits() {
        let document_hash = "doc-gh131-still-owned";
        let cycle_1 = "cycle-gh131-owned";
        let response = "### Re: undelivered — gpt-5\n\nNot yet delivered.\n";
        let with_body = format!(
            "# Session\n\n<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n",
            response.trim_end()
        );
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "preflight-1",
            StateFact::PreflightStarted {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                session_id: Some("session-owned".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "capture-1",
            StateFact::ResponseCaptured {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                capture_id: "capture-owned".into(),
                response_sha256: "response-owned-sha".into(),
                response_body: Some(response.into()),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));
        ledger.append(state_event(
            "write-response",
            StateFact::DocumentWriteDeferred {
                document_hash: document_hash.into(),
                intent_id: "intent-response".into(),
                expected_hash: "base".into(),
                expected_content: Some("# Session\n".into()),
                target_hash: "target-response".into(),
                target_content: with_body.clone(),
                source: "finalize".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));
        ledger.append(state_event(
            "write-applied-1",
            StateFact::WriteApplied {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                patch_id: None,
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "commit-1",
            StateFact::CommitObserved {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                commit: "head-without-body".into(),
                file_hash: None,
                snapshot_hash: None,
            },
        ));
        ledger.append(state_event(
            "write-pending-only",
            StateFact::DocumentWriteDeferred {
                document_hash: document_hash.into(),
                intent_id: "intent-pending-only".into(),
                expected_hash: "target-response".into(),
                expected_content: Some(with_body.clone()),
                target_hash: "target-pending-only".into(),
                target_content: format!(
                    "{with_body}\n<!-- agent:backlog -->\n<!-- /agent:backlog -->\n"
                ),
                source: "pending_status_write".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));
        let projected = ledger.project_document(document_hash).unwrap();
        assert_eq!(
            projected
                .retained_captured_response_write()
                .map(|pending| pending.intent_id.as_str()),
            Some("intent-response"),
            "the intent that introduces the response still owns it"
        );
    }

    #[test]
    fn matching_terminal_proof_releases_retained_capture_after_authority_advances() {
        let document_hash = "doc-terminal-retained";
        let cycle_1 = "cycle-terminal-retained";
        let cycle_2 = "cycle-after-terminal";
        let capture_id = "capture-terminal-retained";
        let response_sha256 = "response-terminal-retained-sha";
        let committed_hash = "committed-terminal-hash";
        let response = "### Re: completed work — gpt-5\n\nThe durable response.\n";
        let target = format!(
            "# Session\n\n<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n",
            response.trim_end()
        );
        let mut ledger = EventLedger::new();

        ledger.append(state_event(
            "checkpoint-terminal-retained",
            StateFact::TurnIntentCheckpointed {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                checkpoint_sequence: 1,
                state_sha256: "checkpoint-terminal-retained-sha".into(),
                state_json: r#"{"cycle_id":"cycle-terminal-retained"}"#.into(),
            },
        ));
        ledger.append(state_event(
            "preflight-terminal-retained",
            StateFact::PreflightStarted {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                session_id: Some("session-terminal-retained".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));
        ledger.append(state_event(
            "capture-terminal-retained",
            StateFact::ResponseCaptured {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                capture_id: capture_id.into(),
                response_sha256: response_sha256.into(),
                response_body: Some(response.into()),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        ));
        ledger.append(state_event(
            "write-terminal-retained",
            StateFact::DocumentWriteDeferred {
                document_hash: document_hash.into(),
                intent_id: "intent-terminal-retained".into(),
                expected_hash: "base".into(),
                expected_content: Some("# Session\n".into()),
                target_hash: "target-terminal-retained".into(),
                target_content: target,
                source: "finalize".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));
        ledger.append(state_event(
            "authority-after-terminal-target",
            StateFact::DocumentAuthorityObserved {
                document_hash: document_hash.into(),
                authority: DocumentAuthority::EditorRelay,
                authority_epoch: 1,
                source: "test".into(),
                reason: "queue-maintenance-advanced-authority".into(),
                content_hash: Some("newer-authority-content".into()),
                editor_id: None,
            },
        ));

        let retained = ledger.project_document(document_hash).unwrap();
        assert!(
            retained.retained_captured_response_write().is_some(),
            "authority drift alone must not release an unproven captured response"
        );

        ledger.append(state_event(
            "mismatched-terminal-proof-retained",
            StateFact::TerminalCloseoutProofRecorded {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                last_event: "commit_success".into(),
                did_commit: true,
                file_hash: committed_hash.into(),
                snapshot_hash: committed_hash.into(),
                head_hash: committed_hash.into(),
                state_file_hash_matches: true,
                state_snapshot_hash_matches: true,
                agreement: TerminalCloseoutAgreement::FileSnapshotHead,
                response_materialized_in_head: true,
                capture_id: Some(capture_id.into()),
                response_sha256: Some("different-response-sha".into()),
                recorded_at_ms: 1,
            },
        ));
        let mismatched = ledger.project_document(document_hash).unwrap();
        assert!(
            mismatched.retained_captured_response_write().is_some(),
            "a terminal proof for a different response must not release ownership"
        );

        ledger.append(state_event(
            "terminal-proof-without-materialized-response",
            StateFact::TerminalCloseoutProofRecorded {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                last_event: "commit_already_current".into(),
                did_commit: false,
                file_hash: committed_hash.into(),
                snapshot_hash: committed_hash.into(),
                head_hash: committed_hash.into(),
                state_file_hash_matches: true,
                state_snapshot_hash_matches: true,
                agreement: TerminalCloseoutAgreement::FileSnapshotHead,
                response_materialized_in_head: false,
                capture_id: Some(capture_id.into()),
                response_sha256: Some(response_sha256.into()),
                recorded_at_ms: 2,
            },
        ));
        let unmaterialized = ledger.project_document(document_hash).unwrap();
        assert!(
            unmaterialized.retained_captured_response_write().is_some(),
            "an already-current proof without the response in HEAD must retain ownership"
        );

        ledger.append(state_event(
            "terminal-proof-retained",
            StateFact::TerminalCloseoutProofRecorded {
                document_hash: document_hash.into(),
                cycle_id: cycle_1.into(),
                last_event: "commit_already_current".into(),
                did_commit: false,
                file_hash: "newer-queue-only-visible-hash".into(),
                snapshot_hash: committed_hash.into(),
                head_hash: committed_hash.into(),
                state_file_hash_matches: false,
                state_snapshot_hash_matches: true,
                agreement: TerminalCloseoutAgreement::SnapshotHeadVisibleDrift,
                response_materialized_in_head: true,
                capture_id: Some(capture_id.into()),
                response_sha256: Some(response_sha256.into()),
                recorded_at_ms: 3,
            },
        ));

        let terminal = ledger.project_document(document_hash).unwrap();
        assert!(
            terminal.retained_captured_response_write().is_none(),
            "an exact already-current proof must release response ownership even after authority advances"
        );

        ledger.append(state_event(
            "checkpoint-after-terminal",
            StateFact::TurnIntentCheckpointed {
                document_hash: document_hash.into(),
                cycle_id: cycle_2.into(),
                checkpoint_sequence: 2,
                state_sha256: "checkpoint-after-terminal-sha".into(),
                state_json: r#"{"cycle_id":"cycle-after-terminal"}"#.into(),
            },
        ));
        ledger.append(state_event(
            "preflight-after-terminal",
            StateFact::PreflightStarted {
                document_hash: document_hash.into(),
                cycle_id: cycle_2.into(),
                session_id: Some("session-after-terminal".into()),
                tracked_work_maintenance_required: Some(false),
            },
        ));

        let advanced = ledger.project_document(document_hash).unwrap();
        assert_eq!(advanced.closeout.cycle_id.as_deref(), Some(cycle_2));
        assert_eq!(
            advanced
                .closeout
                .turn_intent_checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.checkpoint_sequence),
            Some(2),
        );
    }

    #[test]
    fn deferred_agent_changes_are_journaled_and_settle_monotonically() {
        let mut ledger = EventLedger::new();
        for (intent, target) in [("intent-1", "target-1"), ("intent-2", "target-2")] {
            ledger.append(state_event(
                format!("deferred-{intent}"),
                StateFact::DocumentWriteDeferred {
                    document_hash: "doc-a".into(),
                    intent_id: intent.into(),
                    expected_hash: "base".into(),
                    expected_content: Some("editor base".into()),
                    target_hash: target.into(),
                    target_content: format!("composed {target}"),
                    source: "finalize".into(),
                    reason: DocumentWriteDeferredReason::EditorProjectionPending,
                    composed_over: None,
                },
            ));
        }

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.document.pending_write_journal.len(), 2);
        assert_eq!(
            projected
                .document
                .pending_write
                .as_ref()
                .map(|pending| pending.intent_id.as_str()),
            Some("intent-2")
        );

        // A late ACK for the older target settles only the prefix it proves;
        // the newer composed target remains pending.
        ledger.append(state_event(
            "converged-intent-1",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "intent-1".into(),
                target_hash: "target-1".into(),
                source: "editor_ack".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.document.pending_write_journal.len(), 1);
        assert_eq!(
            projected.document.pending_write_journal[0].intent_id,
            "intent-2"
        );

        ledger.append(state_event(
            "converged-intent-2",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "intent-2".into(),
                target_hash: "target-2".into(),
                source: "editor_ack".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        assert!(projected.document.pending_write_journal.is_empty());
        assert!(projected.document.pending_write.is_none());
    }

    #[test]
    fn semantic_retirement_removes_only_the_named_lineage_without_claiming_convergence() {
        let mut ledger = EventLedger::new();
        for intent in ["intent-before-recovery", "intent-after-recovery"] {
            ledger.append(state_event(
                format!("deferred-{intent}"),
                StateFact::DocumentWriteDeferred {
                    document_hash: "doc-a".into(),
                    intent_id: intent.into(),
                    expected_hash: "base".into(),
                    expected_content: Some("editor base".into()),
                    target_hash: format!("target-{intent}"),
                    target_content: format!("content-{intent}"),
                    source: "finalize".into(),
                    reason: DocumentWriteDeferredReason::EditorProjectionPending,
                    composed_over: None,
                },
            ));
        }

        ledger.append(state_event(
            "retire-observed-lineage",
            StateFact::DocumentWriteLineageRetired {
                document_hash: "doc-a".into(),
                intent_ids: vec!["intent-before-recovery".into()],
                source: "preflight_recovery".into(),
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(projected.document.pending_write_journal.len(), 1);
        assert_eq!(
            projected
                .document
                .pending_write
                .as_ref()
                .map(|intent| intent.intent_id.as_str()),
            Some("intent-after-recovery"),
        );
        assert!(
            projected.document.latest_converged_write.is_none(),
            "semantic invalidation is not evidence that the stale target converged",
        );
    }

    #[test]
    fn external_disk_candidate_settles_by_intent_even_with_editor_target_hash() {
        // `#stopreplaynoopretained`: the editor-supersedes path recorded the
        // editor's hash as the settled target. The candidate must still clear.
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "external-disk-deferred",
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-a".into(),
                intent_id: "disk-intent".into(),
                expected_hash: "editor-base".into(),
                expected_content: Some("editor base".into()),
                target_hash: "disk-target".into(),
                target_content: "external disk edit".into(),
                source: "force_disk".into(),
                reason: DocumentWriteDeferredReason::PendingUserDecisionExternalDiskVsEditor,
                composed_over: None,
            },
        ));
        ledger.append(state_event(
            "agent-write-deferred",
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-a".into(),
                intent_id: "agent-intent".into(),
                expected_hash: "editor-base".into(),
                expected_content: Some("editor base".into()),
                target_hash: "agent-target".into(),
                target_content: "agent response".into(),
                source: "finalize".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));
        ledger.append(state_event(
            "external-disk-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "disk-intent".into(),
                target_hash: "editor-hash".into(),
                source: "editor_reconnect_superseded_external_disk".into(),
                intent_source: DocumentWriteSource::from("force_disk"),
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        assert!(projected.document.pending_external_disk.is_none());
        // The agent-write lineage keeps its exact-target rule.
        ledger.append(state_event(
            "agent-converged-other-target",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "agent-intent".into(),
                target_hash: "other-target".into(),
                source: "editor_ack".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(
            projected
                .document
                .pending_write
                .as_ref()
                .map(|pending| pending.intent_id.as_str()),
            Some("agent-intent")
        );
    }

    #[test]
    fn external_disk_candidate_does_not_replace_agent_write_lineage() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "agent-write-deferred",
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-a".into(),
                intent_id: "agent-intent".into(),
                expected_hash: "editor-base".into(),
                expected_content: Some("editor base".into()),
                target_hash: "agent-target".into(),
                target_content: "agent response".into(),
                source: "finalize".into(),
                reason: DocumentWriteDeferredReason::EditorProjectionPending,
                composed_over: None,
            },
        ));
        ledger.append(state_event(
            "external-disk-deferred",
            StateFact::DocumentWriteDeferred {
                document_hash: "doc-a".into(),
                intent_id: "disk-intent".into(),
                expected_hash: "editor-base".into(),
                expected_content: Some("editor base".into()),
                target_hash: "disk-target".into(),
                target_content: "external disk edit".into(),
                source: "file_watch".into(),
                reason: DocumentWriteDeferredReason::PendingUserDecisionExternalDiskVsEditor,
                composed_over: None,
            },
        ));

        let projected = ledger.project_document("doc-a").unwrap();
        assert_eq!(
            projected
                .document
                .pending_write
                .as_ref()
                .map(|pending| pending.intent_id.as_str()),
            Some("agent-intent")
        );
        assert_eq!(
            projected
                .document
                .pending_external_disk
                .as_ref()
                .map(|pending| pending.intent_id.as_str()),
            Some("disk-intent")
        );

        ledger.append(state_event(
            "external-disk-converged",
            StateFact::DocumentWriteConverged {
                document_hash: "doc-a".into(),
                intent_id: "disk-intent".into(),
                target_hash: "disk-target".into(),
                source: "editor_save".into(),
                intent_source: DocumentWriteSource::PendingWrite,
            },
        ));
        let projected = ledger.project_document("doc-a").unwrap();
        assert!(projected.document.pending_external_disk.is_none());
        assert_eq!(
            projected
                .document
                .pending_write
                .as_ref()
                .map(|pending| pending.intent_id.as_str()),
            Some("agent-intent")
        );
    }

    #[test]
    fn visible_write_materialized_carry_forward_requires_all_hashes() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "carry-forward",
            StateFact::VisibleWriteMaterializedCarryForwardObserved {
                document_hash: "doc-a".into(),
                model_revision: 3,
                live_buffer_hash: "live-a".into(),
                file_content_hash: "file-a".into(),
                commit_candidate_hash: "candidate-a".into(),
                source: "test".into(),
            },
        ));
        let doc = ledger.project_document("doc-a").unwrap();
        let proof = doc
            .materialized_visible_write_carry_forward("candidate-a", "file-a", "live-a")
            .expect("materialized carry-forward proof");
        assert_eq!(proof.model_revision, 3);
        assert!(
            doc.materialized_visible_write_carry_forward("candidate-a", "file-b", "live-a")
                .is_none(),
            "file hash must match the proof"
        );
        assert!(
            doc.materialized_visible_write_carry_forward("candidate-a", "file-a", "live-b")
                .is_none(),
            "live-buffer hash must match the proof"
        );
    }

    #[test]
    fn supervisor_recycle_projection_folds_requested_then_started_then_settled() {
        // The lazily statechart models the pending recycle/restart intent
        // (`Requested`) that used to live only in the on-disk recycle-request marker.
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "recycle-requested-1",
            StateFact::SupervisorRecycleRequested {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "stale_binary".into(),
                recycle_epoch: 1,
                marked_secs: 5,
            },
        ));
        let requested = ledger.project().project_supervisor_recycle();
        assert_eq!(requested.phase, SupervisorRecyclePhase::Requested);
        assert_eq!(requested.reason.as_deref(), Some("stale_binary"));

        // A duplicate request while already Requested is a no-op (chart stays put).
        ledger.append(state_event(
            "recycle-requested-2",
            StateFact::SupervisorRecycleRequested {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "admin_recycle".into(),
                recycle_epoch: 2,
                marked_secs: 6,
            },
        ));
        assert_eq!(
            ledger.project().project_supervisor_recycle().phase,
            SupervisorRecyclePhase::Requested,
            "a second request must not walk the chart backwards or double-arm"
        );

        // The actual recycle begins → InFlight, then settles.
        ledger.append(state_event(
            "recycle-started-1",
            StateFact::SupervisorRecycleStarted {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "stale_binary".into(),
                recycle_epoch: 3,
                marked_secs: 7,
            },
        ));
        assert_eq!(
            ledger.project().project_supervisor_recycle().phase,
            SupervisorRecyclePhase::InFlight
        );

        // A stale (lower-epoch) request after the recycle is in flight is rejected —
        // it must NOT re-arm a recycle already underway.
        ledger.append(state_event(
            "recycle-requested-stale",
            StateFact::SupervisorRecycleRequested {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "stale_race".into(),
                recycle_epoch: 2,
                marked_secs: 8,
            },
        ));
        assert_eq!(
            ledger.project().project_supervisor_recycle().phase,
            SupervisorRecyclePhase::InFlight,
            "a stale-epoch request must not re-arm an in-flight recycle"
        );

        ledger.append(state_event(
            "recycle-settled-1",
            StateFact::SupervisorRecycleSettled {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "watch_loop_started".into(),
                recycle_epoch: 3,
                marked_secs: 9,
            },
        ));
        assert_eq!(
            ledger.project().project_supervisor_recycle().phase,
            SupervisorRecyclePhase::Settled
        );
    }

    /// `#fixruninfra`: the durable rows observed on `infra.md` were
    /// `requested-13437`, `started-13438`, `settled-13437`. Replaying them alone
    /// pins the recycle `InFlight` forever; the controller's covering
    /// `settled-13438` re-mint is what settles it, and it must settle on replay
    /// too, not only in the live projection.
    #[test]
    fn supervisor_recycle_stale_epoch_settle_is_covered_by_a_reminted_settle() {
        let hash = "ce164b";
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "requested-13437",
            StateFact::SupervisorRecycleRequested {
                document_hash: hash.into(),
                reason: "install_fanout".into(),
                recycle_epoch: 13437,
                marked_secs: 1,
            },
        ));
        ledger.append(state_event(
            "started-13438",
            StateFact::SupervisorRecycleStarted {
                document_hash: hash.into(),
                reason: "auto_install_reexec".into(),
                recycle_epoch: 13438,
                marked_secs: 2,
            },
        ));
        ledger.append(state_event(
            "settled-13437",
            StateFact::SupervisorRecycleSettled {
                document_hash: hash.into(),
                reason: "watch_loop_started".into(),
                recycle_epoch: 13437,
                marked_secs: 6,
            },
        ));
        let stuck = ledger
            .project()
            .document(hash)
            .map(|document| document.supervisor.recycle.clone())
            .unwrap();
        assert_eq!(
            stuck.phase,
            SupervisorRecyclePhase::InFlight,
            "a settle minted below the started epoch is dropped as stale"
        );
        assert_eq!(stuck.recycle_epoch, 13438);

        ledger.append(state_event(
            "settled-13438",
            StateFact::SupervisorRecycleSettled {
                document_hash: hash.into(),
                reason: "watch_loop_started".into(),
                recycle_epoch: 13438,
                marked_secs: 6,
            },
        ));
        let healed = ledger
            .project()
            .document(hash)
            .map(|document| document.supervisor.recycle.clone())
            .unwrap();
        assert_eq!(healed.phase, SupervisorRecyclePhase::Settled);
        assert_eq!(healed.recycle_epoch, 13438);
    }

    #[test]
    fn supervisor_recycle_projection_folds_started_and_settled() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "recycle-started-1",
            StateFact::SupervisorRecycleStarted {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "auto_install".into(),
                recycle_epoch: 1,
                marked_secs: 10,
            },
        ));
        let started = ledger.project().project_supervisor_recycle();
        assert_eq!(started.phase, SupervisorRecyclePhase::InFlight);
        assert_eq!(started.reason.as_deref(), Some("auto_install"));
        assert_eq!(started.recycle_epoch, 1);

        ledger.append(state_event(
            "recycle-settled-1",
            StateFact::SupervisorRecycleSettled {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "watch_loop_started".into(),
                recycle_epoch: 1,
                marked_secs: 11,
            },
        ));
        let settled = ledger.project().project_supervisor_recycle();
        assert_eq!(settled.phase, SupervisorRecyclePhase::Settled);
        assert_eq!(settled.reason.as_deref(), Some("watch_loop_started"));
        assert_eq!(settled.recycle_epoch, 1);

        ledger.append(state_event(
            "recycle-settled-0",
            StateFact::SupervisorRecycleSettled {
                document_hash: PROJECT_SUPERVISOR_DOCUMENT_HASH.into(),
                reason: "stale".into(),
                recycle_epoch: 0,
                marked_secs: 12,
            },
        ));
        let after_stale = ledger.project().project_supervisor_recycle();
        assert_eq!(after_stale.phase, SupervisorRecyclePhase::Settled);
        assert_eq!(after_stale.reason.as_deref(), Some("watch_loop_started"));
    }

    #[test]
    fn route_submit_projection_folds_started_blocked_settled_and_freshness() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "route-submit-started",
            StateFact::RouteSubmitStarted {
                document_hash: "doc-a".into(),
                pane_id: "%1".into(),
                harness: "codex".into(),
                reason: ROUTE_DISPATCH_ONLY_READY_PROBE_REASON.into(),
                submit_epoch: 1,
                marked_secs: 1_000,
            },
        ));

        let projection = ledger.project();
        let submit = &projection.document("doc-a").unwrap().route.submit;
        assert_eq!(submit.phase, RouteSubmitPhase::InFlight);
        assert_eq!(submit.ttl_secs(), ROUTE_SUBMIT_READY_PROBE_TTL_SECS);
        assert!(submit.is_pending_at(1_000 + ROUTE_SUBMIT_IN_FLIGHT_TTL_SECS + 1));
        assert!(!submit.is_pending_at(1_000 + ROUTE_SUBMIT_READY_PROBE_TTL_SECS + 1));

        ledger.append(state_event(
            "route-submit-blocked",
            StateFact::RouteSubmitBlocked {
                document_hash: "doc-a".into(),
                pane_id: "%1".into(),
                harness: "codex".into(),
                reason: "accepted_without_dispatch_start_proof".into(),
                submit_epoch: 2,
                marked_secs: 2_000,
            },
        ));
        let projection = ledger.project();
        let submit = &projection.document("doc-a").unwrap().route.submit;
        assert_eq!(submit.phase, RouteSubmitPhase::Blocked);
        assert_eq!(submit.ttl_secs(), ROUTE_SUBMIT_BLOCKED_TTL_SECS);
        assert!(submit.is_pending_at(2_000 + ROUTE_SUBMIT_BLOCKED_TTL_SECS));
        assert!(!submit.is_pending_at(2_000 + ROUTE_SUBMIT_BLOCKED_TTL_SECS + 1));

        ledger.append(state_event(
            "route-submit-stale-settled",
            StateFact::RouteSubmitSettled {
                document_hash: "doc-a".into(),
                pane_id: "%1".into(),
                harness: "codex".into(),
                reason: "stale_drop".into(),
                submit_epoch: 1,
                marked_secs: 2_001,
            },
        ));
        let projection = ledger.project();
        assert_eq!(
            projection.document("doc-a").unwrap().route.submit.phase,
            RouteSubmitPhase::Blocked
        );

        ledger.append(state_event(
            "route-submit-settled",
            StateFact::RouteSubmitSettled {
                document_hash: "doc-a".into(),
                pane_id: "%1".into(),
                harness: "codex".into(),
                reason: "guard_dropped".into(),
                submit_epoch: 2,
                marked_secs: 2_002,
            },
        ));
        let projection = ledger.project();
        assert_eq!(
            projection.document("doc-a").unwrap().route.submit.phase,
            RouteSubmitPhase::Idle
        );
    }

    #[test]
    fn queue_context_clear_projection_folds_started_settled_and_freshness() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "context-clear-started-1",
            StateFact::QueueContextClearStarted {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some("operator_deferred_clear".into()),
                head_sha256: Some("head-hash".into()),
                head_bytes: Some(12),
                clear_epoch: 1,
                marked_secs: 1_000,
            },
        ));

        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::InFlight);
        assert_eq!(
            context_clear.ttl_secs(),
            QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS
        );
        assert!(context_clear.is_pending_at(1_000 + QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS));
        assert!(!context_clear.is_pending_at(1_000 + QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS + 1));
        assert_eq!(context_clear.head_sha256.as_deref(), Some("head-hash"));

        ledger.append(state_event(
            "context-clear-started-2",
            StateFact::QueueContextClearStarted {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some("queue_slash_clear".into()),
                head_sha256: Some("new-head".into()),
                head_bytes: Some(24),
                clear_epoch: 2,
                marked_secs: 2_000,
            },
        ));
        ledger.append(state_event(
            "context-clear-stale-settled",
            StateFact::QueueContextClearSettled {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some("stale".into()),
                clear_epoch: 1,
                marked_secs: 2_001,
                retired_reason: None,
            },
        ));
        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::InFlight);
        assert_eq!(context_clear.clear_epoch, 2);
        assert_eq!(context_clear.head_sha256.as_deref(), Some("new-head"));

        ledger.append(state_event(
            "context-clear-settled",
            StateFact::QueueContextClearSettled {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some("settled".into()),
                clear_epoch: 2,
                marked_secs: 2_002,
                retired_reason: None,
            },
        ));
        let projection = ledger.project();
        assert_eq!(
            projection
                .document("doc-a")
                .unwrap()
                .queue
                .context_clear
                .phase,
            QueueContextClearPhase::Idle
        );
    }

    #[test]
    fn queue_context_clear_projection_tracks_deferred_operator_clear_without_ttl() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "context-clear-deferred",
            StateFact::QueueContextClearDeferred {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some("operator_deferred_clear".into()),
                head_sha256: Some("head-hash".into()),
                head_bytes: Some(12),
                clear_epoch: 1,
                marked_secs: 1_000,
            },
        ));

        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::Deferred);
        assert!(context_clear.is_deferred_operator_clear());
        assert!(!context_clear.is_live_turn_deferred_operator_clear());
        assert!(!context_clear.is_pending_at(1_000));
        assert!(!context_clear.is_pending_at(10_000));

        ledger.append(state_event(
            "context-clear-started",
            StateFact::QueueContextClearStarted {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some("operator_deferred_clear".into()),
                head_sha256: Some("head-hash".into()),
                head_bytes: Some(12),
                clear_epoch: 2,
                marked_secs: 2_000,
            },
        ));
        let projection = ledger.project();
        assert_eq!(
            projection
                .document("doc-a")
                .unwrap()
                .queue
                .context_clear
                .phase,
            QueueContextClearPhase::InFlight
        );
    }

    /// `#clearqueuedliveturn`: a clear queued behind a live turn is a deferred
    /// operator clear (the supervisor watch delivers it) and is told apart from
    /// the auto-loop deferral so its delivery gate can also wait out a
    /// `running` dispatch receipt.
    #[test]
    fn queue_context_clear_projection_tracks_live_turn_deferred_operator_clear() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "context-clear-live-turn-deferred",
            StateFact::QueueContextClearDeferred {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%149".into(),
                harness: "claude".into(),
                command: "/clear".into(),
                source: Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED.into()),
                head_sha256: None,
                head_bytes: None,
                clear_epoch: 1,
                marked_secs: 1_000,
            },
        ));
        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::Deferred);
        assert!(context_clear.is_deferred_operator_clear());
        assert!(context_clear.is_live_turn_deferred_operator_clear());
        assert!(!context_clear.is_manual_operator_clear_cooldown());
        assert!(!context_clear.is_pending_at(1_000));
    }

    /// `#clearsupersedenotice`: a deferred clear retired with a reason (a newer
    /// prompt started before its turn ended) is projected as a `superseded`
    /// notice naming the dropped epoch; a plain settle (delivery) is not, and
    /// the next queued clear retires the notice.
    #[test]
    fn queue_context_clear_projection_records_superseded_deferred_clear_notice() {
        let deferred = |id: &str, epoch: u64, at: u64| {
            state_event(
                id,
                StateFact::QueueContextClearDeferred {
                    document_hash: "doc-a".into(),
                    file: "/tmp/plan.md".into(),
                    target: "%149".into(),
                    harness: "claude".into(),
                    command: "/clear".into(),
                    source: Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED.into()),
                    head_sha256: None,
                    head_bytes: None,
                    clear_epoch: epoch,
                    marked_secs: at,
                },
            )
        };
        let settled = |id: &str, epoch: u64, at: u64, reason: Option<&str>| {
            state_event(
                id,
                StateFact::QueueContextClearSettled {
                    document_hash: "doc-a".into(),
                    file: "/tmp/plan.md".into(),
                    target: "%149".into(),
                    harness: "claude".into(),
                    command: "/clear".into(),
                    source: Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED.into()),
                    clear_epoch: epoch,
                    marked_secs: at,
                    retired_reason: reason.map(str::to_string),
                },
            )
        };
        let mut ledger = EventLedger::new();
        ledger.append(deferred("deferred-1", 1, 1_000));
        ledger.append(settled("settled-1", 1, 1_040, Some("newer_prompt")));
        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::Idle);
        assert_eq!(
            context_clear.superseded,
            Some(QueueContextClearSupersession {
                clear_epoch: 1,
                target: "%149".into(),
                source: Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED.into()),
                reason: "newer_prompt".into(),
                deferred_at: 1_000,
                superseded_at: 1_040,
            })
        );
        let json = serde_json::to_string(context_clear).unwrap();
        assert!(json.contains("\"superseded\""), "{json}");

        // A newer queued clear retires the notice.
        ledger.append(deferred("deferred-2", 2, 1_100));
        let projection = ledger.project();
        assert_eq!(
            projection
                .document("doc-a")
                .unwrap()
                .queue
                .context_clear
                .superseded,
            None
        );

        // A delivered clear (settled with no retirement reason) is not a drop.
        ledger.append(settled("settled-2", 2, 1_200, None));
        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::Idle);
        assert_eq!(context_clear.superseded, None);
        assert!(
            !serde_json::to_string(context_clear)
                .unwrap()
                .contains("superseded")
        );

        // A reason on a clear that was not deferred (in-flight) is not a drop.
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "started-1",
            StateFact::QueueContextClearStarted {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%149".into(),
                harness: "claude".into(),
                command: "/clear".into(),
                source: Some("operator_deferred_clear".into()),
                head_sha256: None,
                head_bytes: None,
                clear_epoch: 1,
                marked_secs: 1_000,
            },
        ));
        ledger.append(settled("settled-started-1", 1, 1_010, Some("newer_prompt")));
        let projection = ledger.project();
        assert_eq!(
            projection
                .document("doc-a")
                .unwrap()
                .queue
                .context_clear
                .superseded,
            None
        );
    }

    #[test]
    fn queue_context_clear_projection_tracks_manual_operator_cooldown_as_named_state() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "context-clear-manual-cooldown",
            StateFact::QueueContextClearStarted {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_MANUAL_COOLDOWN.into()),
                head_sha256: None,
                head_bytes: None,
                clear_epoch: 1,
                marked_secs: 1_000,
            },
        ));

        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::InFlight);
        assert!(context_clear.is_manual_operator_clear_cooldown());
        assert!(context_clear.is_pending_at(1_000 + QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS));
        assert!(!context_clear.is_pending_at(1_000 + QUEUE_CONTEXT_CLEAR_IN_FLIGHT_TTL_SECS + 1));
        assert!(
            context_clear.is_manual_operator_clear_cooldown(),
            "manual cooldown remains source-identifiable after freshness TTL for source-aware helpers"
        );

        ledger.append(state_event(
            "context-clear-manual-cooldown-settled",
            StateFact::QueueContextClearSettled {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                target: "%1".into(),
                harness: "codex".into(),
                command: "/clear".into(),
                source: Some(QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_MANUAL_COOLDOWN.into()),
                clear_epoch: 1,
                marked_secs: 1_100,
                retired_reason: None,
            },
        ));
        let projection = ledger.project();
        let context_clear = &projection.document("doc-a").unwrap().queue.context_clear;
        assert_eq!(context_clear.phase, QueueContextClearPhase::Idle);
        assert!(!context_clear.is_manual_operator_clear_cooldown());
    }

    #[test]
    fn queue_drain_stall_projection_folds_recorded_cleared_and_rejects_stale_clear() {
        let mut ledger = EventLedger::new();
        ledger.append(state_event(
            "drain-stall-recorded-1",
            StateFact::QueueDrainStallContinuationRecorded {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                cycle_id: "cycle-1".into(),
                head_sha256: Some("head-1".into()),
                drainable_head_count: 1,
                stall_epoch: 1,
                recorded_secs: 1_000,
            },
        ));

        let projection = ledger.project();
        let drain_stall = &projection.document("doc-a").unwrap().queue.drain_stall;
        assert_eq!(drain_stall.phase, QueueDrainStallPhase::Pending);
        assert!(drain_stall.is_pending());
        assert_eq!(drain_stall.cycle_id, "cycle-1");
        assert_eq!(drain_stall.head_sha256.as_deref(), Some("head-1"));
        assert_eq!(drain_stall.drainable_head_count, 1);

        ledger.append(state_event(
            "drain-stall-recorded-2",
            StateFact::QueueDrainStallContinuationRecorded {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                cycle_id: "cycle-2".into(),
                head_sha256: Some("head-2".into()),
                drainable_head_count: 2,
                stall_epoch: 2,
                recorded_secs: 2_000,
            },
        ));
        ledger.append(state_event(
            "drain-stall-stale-clear",
            StateFact::QueueDrainStallContinuationCleared {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                stall_epoch: 1,
                cleared_secs: 2_001,
                reason: Some("stale".into()),
            },
        ));
        let projection = ledger.project();
        let drain_stall = &projection.document("doc-a").unwrap().queue.drain_stall;
        assert_eq!(drain_stall.phase, QueueDrainStallPhase::Pending);
        assert_eq!(drain_stall.stall_epoch, 2);
        assert_eq!(drain_stall.cycle_id, "cycle-2");
        assert_eq!(drain_stall.head_sha256.as_deref(), Some("head-2"));
        assert_eq!(drain_stall.drainable_head_count, 2);

        ledger.append(state_event(
            "drain-stall-clear",
            StateFact::QueueDrainStallContinuationCleared {
                document_hash: "doc-a".into(),
                file: "/tmp/plan.md".into(),
                stall_epoch: 2,
                cleared_secs: 2_002,
                reason: Some("preflight_reconciled".into()),
            },
        ));
        let projection = ledger.project();
        let drain_stall = &projection.document("doc-a").unwrap().queue.drain_stall;
        assert_eq!(drain_stall.phase, QueueDrainStallPhase::Idle);
        assert!(!drain_stall.is_pending());
        assert_eq!(
            drain_stall.clear_reason.as_deref(),
            Some("preflight_reconciled")
        );
    }

    #[test]
    fn legacy_queue_drain_stall_projection_deserializes_without_head_evidence() {
        let projection: QueueDrainStallProjection = serde_json::from_value(serde_json::json!({
            "phase": "pending",
            "file": "/tmp/plan.md",
            "cycle_id": "cycle-legacy",
            "stall_epoch": 3,
            "recorded_secs": 1_000,
            "cleared_secs": 0
        }))
        .unwrap();

        assert!(projection.is_pending());
        assert_eq!(projection.head_sha256, None);
        assert_eq!(projection.drainable_head_count, 0);
    }

    #[test]
    fn transport_patch_terminals_are_lazily_receipts() {
        let mut transport = TransportProjection {
            editor_generation: Some(7),
            ..TransportProjection::default()
        };

        assert!(
            !transport.apply_patch_applied_receipt("patch-1", 6),
            "stale receipt generations must not mutate transport state"
        );
        assert!(!transport.patches.contains_key("patch-1"));
        assert!(transport.apply_patch_applied_receipt("patch-1", 7));
        assert_eq!(
            transport.patch_terminal_receipt_outcome("patch-1"),
            Some(ReceiptOutcome::Applied)
        );
        assert!(
            !transport.apply_patch_rejected_receipt("patch-1", 7, "late reject"),
            "a conflicting terminal receipt must fail closed"
        );
        assert_eq!(
            transport.patches["patch-1"].phase,
            TransportPatchPhase::Applied
        );

        let serialized = serde_json::to_string(&transport).unwrap();
        let restored: TransportProjection = serde_json::from_str(&serialized).unwrap();
        assert_eq!(transport, restored);
        assert_eq!(
            restored.patch_terminal_receipt_outcome("patch-1"),
            Some(ReceiptOutcome::Applied),
            "terminal receipt outcome is reconstructable from persisted phase"
        );
    }

    #[test]
    fn local_state_machines_guard_closed_domains() {
        assert_eq!(
            QueueHeadMachine::transition(QueueHeadPhase::Completed, QueueHeadEvent::Selected),
            None
        );
        let mut queue = QueueProjection::default();
        queue.apply_completed("node-1", None);
        queue.apply_selected("node-1", None, None, true);
        assert_eq!(queue.active_head, None);
        assert_eq!(queue.heads["node-1"].phase, QueueHeadPhase::Completed);
        queue.apply_worklist(
            "queue-hash-reintroduced",
            &[QueueWorklistEntry {
                kind: QueueWorklistEntryKind::Prompt,
                text: "do [#again]".into(),
                node_key: Some("node-1".into()),
                backlog_id: Some("again".into()),
                drainable: true,
            }],
            true,
        );
        assert!(!queue.completed_heads.contains("node-1"));
        assert_eq!(queue.heads["node-1"].phase, QueueHeadPhase::Pending);
        queue.apply_selected("node-1", Some("again"), Some("do [#again]"), true);
        assert_eq!(queue.active_head.as_deref(), Some("node-1"));
        assert_eq!(queue.heads["node-1"].phase, QueueHeadPhase::Selected);
        let mut deferred_queue = QueueProjection::default();
        deferred_queue.apply_selected("node-2", Some("alpha"), Some("do [#alpha]"), true);
        deferred_queue.apply_deferred("node-2", "stop_fence");
        assert_eq!(deferred_queue.active_head, None);
        assert_eq!(
            deferred_queue.heads["node-2"].phase,
            QueueHeadPhase::Deferred
        );
        assert!(!deferred_queue.heads["node-2"].drainable);
        assert_eq!(
            deferred_queue.heads["node-2"].defer_reason.as_deref(),
            Some("stop_fence")
        );
        deferred_queue.apply_selected("node-2", None, None, true);
        assert_eq!(deferred_queue.active_head.as_deref(), Some("node-2"));
        assert_eq!(
            deferred_queue.heads["node-2"].phase,
            QueueHeadPhase::Selected
        );
        assert_eq!(deferred_queue.heads["node-2"].defer_reason, None);
        assert!(deferred_queue.heads["node-2"].drainable);
        deferred_queue.apply_worklist(
            "queue-hash-a",
            &[QueueWorklistEntry {
                kind: QueueWorklistEntryKind::Prompt,
                text: "do [#alpha]".into(),
                node_key: Some("node-2".into()),
                backlog_id: Some("alpha".into()),
                drainable: true,
            }],
            true,
        );
        assert!(deferred_queue.worklist_active);
        assert_eq!(
            deferred_queue.worklist_queue_hash.as_deref(),
            Some("queue-hash-a")
        );
        assert_eq!(deferred_queue.worklist[0].text, "do [#alpha]");
        deferred_queue.apply_worklist("queue-hash-b", &[], false);
        assert!(!deferred_queue.worklist_active);
        assert_eq!(
            deferred_queue.worklist_queue_hash.as_deref(),
            Some("queue-hash-b")
        );
        assert!(deferred_queue.worklist.is_empty());
        assert_eq!(
            TransportPatchMachine::transition(
                TransportPatchPhase::InsufficientProof,
                TransportPatchEvent::RetryRequested,
            ),
            Some(TransportPatchPhase::Retrying)
        );
        assert_eq!(
            TransportPatchMachine::transition(
                TransportPatchPhase::Applied,
                TransportPatchEvent::ForceDiskFallback,
            ),
            None
        );
        assert_eq!(
            ActorLifecycleMachine::transition(
                ActorLifecyclePhase::Ready,
                ActorLifecycleEvent::BusyObserved,
            ),
            Some(ActorLifecyclePhase::Busy)
        );
        assert_eq!(
            ActorLifecycleMachine::transition(
                ActorLifecyclePhase::Closed,
                ActorLifecycleEvent::ReadyObserved,
            ),
            None
        );
        assert_eq!(
            RouteReadinessMachine::transition(
                RouteReadinessPhase::DispatchAccepted,
                RouteReadinessEvent::DispatchProven,
            ),
            Some(RouteReadinessPhase::DispatchProven)
        );
        assert_eq!(
            RouteReadinessMachine::transition(
                RouteReadinessPhase::Unknown,
                RouteReadinessEvent::DispatchAccepted,
            ),
            None
        );
        assert_eq!(
            ProofGateMachine::transition(ProofGatePhase::Observed, ProofGateEvent::MarkerDisproved),
            None
        );
    }

    #[test]
    fn turn_admission_projection_advances_only_for_a_new_cycle() {
        let mut projection = DocumentStateProjection::new("doc");
        projection.apply_fact(&StateFact::PreflightStarted {
            document_hash: "doc".into(),
            cycle_id: "cycle-old".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        projection.closeout.phase = Some(CyclePhase::Committed);

        assert_eq!(
            projection.turn_admission_after(Some("cycle-old")),
            None,
            "same-cycle terminal churn is not a routed admission"
        );

        projection.apply_fact(&StateFact::PreflightStarted {
            document_hash: "doc".into(),
            cycle_id: "cycle-new".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        assert_eq!(
            projection.turn_admission_after(Some("cycle-old")),
            Some(TurnAdmissionProjection {
                cycle_id: "cycle-new".into(),
                phase: CyclePhase::PreflightStarted,
            })
        );

        projection.closeout.phase = Some(CyclePhase::Committed);
        assert_eq!(
            projection.turn_admission_after(Some("cycle-old")),
            Some(TurnAdmissionProjection {
                cycle_id: "cycle-new".into(),
                phase: CyclePhase::Committed,
            }),
            "a fast terminal cycle still proves that admission occurred"
        );
    }

    #[test]
    fn queue_strike_capture_survives_same_cycle_abandonment_until_commit() {
        let mut projection = DocumentStateProjection::new("doc");
        projection.apply_fact(&StateFact::PreflightStarted {
            document_hash: "doc".into(),
            cycle_id: "cycle-1".into(),
            session_id: None,
            tracked_work_maintenance_required: None,
        });
        projection.apply_fact(&StateFact::CycleAbandoned {
            document_hash: "doc".into(),
            cycle_id: "cycle-1".into(),
            reason: "supervisor considered the live turn abandoned".into(),
        });
        projection.apply_fact(&StateFact::ResponseCaptured {
            document_hash: "doc".into(),
            cycle_id: "cycle-1".into(),
            capture_id: "capture-1".into(),
            response_sha256: "response-1".into(),
            response_body: Some("response".into()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: None,
            snapshot_hash: None,
            baseline_content: Some("- deploy to staging\n".into()),
        });

        assert_eq!(projection.closeout.phase, Some(CyclePhase::Abandoned));
        assert_eq!(
            projection
                .active_captured_response_for_queue_strike()
                .map(|capture| capture.capture_id.as_str()),
            Some("capture-1"),
            "a response captured after same-cycle abandonment must still consume its answered command"
        );

        projection.closeout.phase = Some(CyclePhase::Committed);
        assert!(
            projection
                .active_captured_response_for_queue_strike()
                .is_none(),
            "a terminal capture must not strike a recurring command typed later"
        );
    }

    #[test]
    fn editor_op_capture_epoch_is_monotonic_and_rejects_stale_checkpoint() {
        let mut projection = DocumentStateProjection::new("doc");
        projection.apply_fact(&StateFact::EditorOpCaptureCheckpointed {
            document_hash: "doc".into(),
            canonical_path: "/tmp/doc.md".into(),
            epoch: 1,
            base_hash: "base-a".into(),
            ops_json: r#"[{"insert":"a"}]"#.into(),
            updated_ms: 10,
            tip_hash: String::new(),
        });
        projection.apply_fact(&StateFact::EditorOpCaptureCheckpointed {
            document_hash: "doc".into(),
            canonical_path: "/tmp/doc.md".into(),
            epoch: 2,
            base_hash: "base-b".into(),
            ops_json: r#"[{"insert":"b"}]"#.into(),
            updated_ms: 20,
            tip_hash: String::new(),
        });
        projection.apply_fact(&StateFact::EditorOpCaptureCheckpointed {
            document_hash: "doc".into(),
            canonical_path: "/tmp/doc.md".into(),
            epoch: 1,
            base_hash: "stale".into(),
            ops_json: "[]".into(),
            updated_ms: 30,
            tip_hash: String::new(),
        });

        let active = projection
            .document
            .editor_op_capture
            .as_ref()
            .expect("newest epoch remains active");
        assert_eq!(active.epoch, 2);
        assert_eq!(active.base_hash, "base-b");
        let retained = projection
            .document
            .last_editor_op_capture
            .as_ref()
            .expect("newest checkpoint remains retained");
        assert_eq!(retained.epoch, 2);
        assert_eq!(retained.base_hash, "base-b");
        assert_eq!(projection.document.editor_op_capture_generation, 2);
        assert_eq!(projection.rejected_stale_events.len(), 1);
    }

    /// `#keylogrebase`: a burst with lineage evidence continues the active
    /// epoch only from its attested tip, and otherwise opens an epoch based on
    /// the text it was typed into -- never on the stamped merge baseline.
    #[test]
    fn editor_op_epoch_append_rebases_on_the_burst_pre_text() {
        let lineage = |pre: &str, post: &str| EditorOpBurstLineage {
            pre_hash: pre.into(),
            post_hash: post.into(),
        };
        // Compaction closed the epoch; the baseline still names the
        // pre-compaction text. The first burst opens at the compacted text.
        assert_eq!(
            plan_editor_op_epoch_append(None, "pre-compaction", Some(&lineage("compacted", "t1"))),
            EditorOpEpochAppend::Open {
                base_hash: "compacted".into(),
                tip_hash: "t1".into()
            }
        );
        // The next burst chains from the tip, whatever baseline is stamped.
        assert_eq!(
            plan_editor_op_epoch_append(
                Some(("compacted", "t1")),
                "committed-later",
                Some(&lineage("t1", "t2"))
            ),
            EditorOpEpochAppend::Continue {
                base_hash: "compacted".into(),
                tip_hash: "t2".into()
            }
        );
        // A burst that does not start at the tip (a lost burst, a fence the
        // editor did not see) can never be appended: it re-bases on itself.
        assert_eq!(
            plan_editor_op_epoch_append(
                Some(("compacted", "t2")),
                "compacted",
                Some(&lineage("elsewhere", "t3"))
            ),
            EditorOpEpochAppend::Open {
                base_hash: "elsewhere".into(),
                tip_hash: "t3".into()
            }
        );
        // An epoch without an attested tip is never chained onto.
        assert_eq!(
            plan_editor_op_epoch_append(Some(("b", "")), "b", Some(&lineage("", "t"))),
            EditorOpEpochAppend::Open {
                base_hash: String::new(),
                tip_hash: "t".into()
            }
        );
        // Legacy producers keep the stamped-base rule and leave no tip.
        assert_eq!(
            plan_editor_op_epoch_append(Some(("b", "t")), "b", None),
            EditorOpEpochAppend::Continue {
                base_hash: "b".into(),
                tip_hash: String::new()
            }
        );
        assert_eq!(
            plan_editor_op_epoch_append(Some(("b", "t")), "c", None),
            EditorOpEpochAppend::Open {
                base_hash: "c".into(),
                tip_hash: String::new()
            }
        );
    }

    #[test]
    fn editor_op_checkpoint_without_tip_round_trips_legacy_payloads() {
        let legacy = r#"{"type":"editor_op_capture_checkpointed","document_hash":"d","canonical_path":"/p","epoch":1,"base_hash":"b","ops_json":"[]","updated_ms":1}"#;
        let fact: StateFact = serde_json::from_str(legacy).expect("legacy payload decodes");
        match &fact {
            StateFact::EditorOpCaptureCheckpointed { tip_hash, .. } => assert!(tip_hash.is_empty()),
            other => panic!("unexpected fact {other:?}"),
        }
        assert_eq!(
            serde_json::to_string(&fact).unwrap(),
            legacy,
            "an untipped checkpoint must serialize byte-identically to the legacy shape"
        );
    }

    #[test]
    fn abandoning_cycle_atomically_clears_editor_op_epoch() {
        let mut projection = DocumentStateProjection::new("doc");
        projection.apply_fact(&StateFact::EditorOpCaptureCheckpointed {
            document_hash: "doc".into(),
            canonical_path: "/tmp/doc.md".into(),
            epoch: 4,
            base_hash: "base".into(),
            ops_json: "[]".into(),
            updated_ms: 10,
            tip_hash: String::new(),
        });
        projection.apply_fact(&StateFact::CycleAbandoned {
            document_hash: "doc".into(),
            cycle_id: "cycle".into(),
            reason: "operator_clear".into(),
        });

        assert!(projection.document.editor_op_capture.is_none());
        let retained = projection
            .document
            .last_editor_op_capture
            .as_ref()
            .expect("consumed editor operations remain recovery evidence");
        assert_eq!(retained.epoch, 4);
        assert_eq!(retained.base_hash, "base");
        assert_eq!(projection.document.editor_op_capture_generation, 5);
        assert_eq!(projection.closeout.phase, Some(CyclePhase::Abandoned));
    }

    fn editor_view_identity(view_id: &str) -> EditorViewBindingIdentity {
        EditorViewBindingIdentity {
            view_id: view_id.to_string(),
            client_family: "jetbrains-client-a".to_string(),
            connection_generation: 2,
            surface_id: "dock-window-1".to_string(),
            surface_generation: 3,
            view_session: "agent-doc-view-a1b2".to_string(),
        }
    }

    fn editor_view_fact(epoch: u64, state: EditorViewBindingState) -> StateFact {
        StateFact::EditorViewBindingObserved {
            document_hash: "doc-view".to_string(),
            canonical_path: "/tmp/view.md".to_string(),
            binding_epoch: epoch,
            state,
        }
    }

    #[test]
    fn editor_view_binding_fact_round_trips_every_phase() {
        let binding = editor_view_identity("view-a");
        let pane = EditorViewPaneReceipt {
            pane_id: "%9".to_string(),
            actor_generation: 7,
            session_name: binding.view_session.clone(),
            window_id: "@4".to_string(),
        };
        let states = [
            EditorViewBindingState::BindPending {
                binding: binding.clone(),
            },
            EditorViewBindingState::Bound {
                binding: binding.clone(),
                pane: pane.clone(),
            },
            EditorViewBindingState::ReleasePending {
                binding: binding.clone(),
                pane: Some(pane.clone()),
                reason: EditorViewReleaseReason::MainVisible,
                destination: EditorViewReleaseDestination::MainStash,
            },
            EditorViewBindingState::Released {
                binding,
                pane: Some(pane),
                reason: EditorViewReleaseReason::MainVisible,
                destination: EditorViewReleaseDestination::MainStash,
            },
        ];
        for state in states {
            let event = StateEvent::new("event", editor_view_fact(11, state));
            let json = serde_json::to_string(&event).unwrap();
            let decoded: StateEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, event);
            assert_eq!(decoded.domain(), StateDomain::EditorView);
            assert_eq!(decoded.fact.label(), "editor_view_binding_observed");
        }
    }

    #[test]
    fn editor_view_projection_fences_epoch_view_and_phase_regressions() {
        let binding = editor_view_identity("view-a");
        let pane = EditorViewPaneReceipt {
            pane_id: "%9".to_string(),
            actor_generation: 7,
            session_name: binding.view_session.clone(),
            window_id: "@4".to_string(),
        };
        let mut projection = DocumentStateProjection::new("doc-view");
        projection.apply_fact(&editor_view_fact(
            5,
            EditorViewBindingState::BindPending {
                binding: binding.clone(),
            },
        ));
        projection.apply_fact(&editor_view_fact(
            5,
            EditorViewBindingState::Bound {
                binding: binding.clone(),
                pane: pane.clone(),
            },
        ));
        projection.apply_fact(&editor_view_fact(
            5,
            EditorViewBindingState::Released {
                binding: binding.clone(),
                pane: Some(pane.clone()),
                reason: EditorViewReleaseReason::OwnerClosed,
                destination: EditorViewReleaseDestination::MainStash,
            },
        ));
        projection.apply_fact(&editor_view_fact(
            5,
            EditorViewBindingState::Bound {
                binding: binding.clone(),
                pane: pane.clone(),
            },
        ));
        projection.apply_fact(&editor_view_fact(
            4,
            EditorViewBindingState::BindPending {
                binding: binding.clone(),
            },
        ));
        projection.apply_fact(&editor_view_fact(
            5,
            EditorViewBindingState::Released {
                binding: editor_view_identity("view-b"),
                pane: Some(pane),
                reason: EditorViewReleaseReason::OwnerClosed,
                destination: EditorViewReleaseDestination::MainStash,
            },
        ));

        let current = projection.editor_view_binding.as_ref().unwrap();
        assert_eq!(current.binding_epoch, 5);
        assert!(matches!(
            current.state,
            EditorViewBindingState::Released { .. }
        ));
        assert_eq!(current.state.binding().view_id, "view-a");
        assert_eq!(
            projection
                .rejected_stale_events
                .iter()
                .filter(|rejected| rejected.domain == StateDomain::EditorView)
                .count(),
            3
        );
    }

    #[test]
    fn editor_view_hydration_excludes_pending_and_bound_but_not_released() {
        let binding = editor_view_identity("view-a");
        let events = [
            StateEvent::new(
                "a",
                StateFact::EditorViewBindingObserved {
                    document_hash: "pending".to_string(),
                    canonical_path: "/tmp/pending.md".to_string(),
                    binding_epoch: 1,
                    state: EditorViewBindingState::BindPending {
                        binding: binding.clone(),
                    },
                },
            ),
            StateEvent::new(
                "b",
                StateFact::EditorViewBindingObserved {
                    document_hash: "releasing".to_string(),
                    canonical_path: "/tmp/releasing.md".to_string(),
                    binding_epoch: 2,
                    state: EditorViewBindingState::ReleasePending {
                        binding: binding.clone(),
                        pane: None,
                        reason: EditorViewReleaseReason::RecoveryCompensation,
                        destination: EditorViewReleaseDestination::MainStash,
                    },
                },
            ),
            StateEvent::new(
                "c",
                StateFact::EditorViewBindingObserved {
                    document_hash: "released".to_string(),
                    canonical_path: "/tmp/released.md".to_string(),
                    binding_epoch: 3,
                    state: EditorViewBindingState::Released {
                        binding,
                        pane: None,
                        reason: EditorViewReleaseReason::OwnerClosed,
                        destination: EditorViewReleaseDestination::MainStash,
                    },
                },
            ),
        ];
        let projection = StateBackboneProjection::from_events(&events);
        assert_eq!(projection.editor_view_bindings().len(), 3);
        assert_eq!(
            projection
                .active_editor_view_bindings()
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["pending".to_string(), "releasing".to_string()])
        );
    }
}
