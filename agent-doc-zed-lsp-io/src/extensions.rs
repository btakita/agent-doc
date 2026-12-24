//! The `agent-doc/*` extensions of the bridge protocol
//! (`editors/EDITOR-API.md` sections 3.3, 3.4 and 3.6,
//! `editors/editor-protocol.tsv`).
//!
//! - `agent-doc/caret` (editor to bridge): the operator's caret, published as
//!   the replica's presence (`replica_awareness`).
//! - `agent-doc/queueView` (editor to bridge): the condensed queue view of the
//!   live buffer, the JSON `agent_doc_queue_view_json` answers.
//! - `agent-doc/persistCurrent` (bridge to editor): save the buffer only while
//!   it still shows the exact revision the controller asks to persist.
//! - `agent-doc/documentState` (bridge to editor): attach and replica health
//!   for a status line.
//!
//! A bridge-to-editor message goes only to a client that offers it in
//! `initialize` (`capabilities.experimental.agentDoc`), so a client that
//! predates it, such as Zed's, never sees it. The shapes are typed here; the
//! server in `lib.rs` owns the state they read.

use crate::text_sync::{LspPosition, LspRange, PositionEncoding, text_point_at};
use agent_doc_queue::queue_tree_compact::DEFAULT_WIDTH;
use agent_doc_queue::queue_view::{LensRequest, queue_view};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const CARET: &str = "agent-doc/caret";
pub(crate) const QUEUE_VIEW: &str = "agent-doc/queueView";
pub(crate) const PERSIST_CURRENT: &str = "agent-doc/persistCurrent";
pub(crate) const DOCUMENT_STATE: &str = "agent-doc/documentState";
/// Editor to bridge: visual-token ranges of the live buffer, in the
/// negotiated position encoding, including `opening_context` on a component
/// close (`editors/SPEC.md` section 11, `editors/EDITOR-API.md` section 3.6).
pub(crate) const VISUAL_TOKENS: &str = "agent-doc/visualTokens";
/// Bridge to editor: one derived operator notice (clear, restart, a dropped
/// queued clear, or `input_required`). The client renders it and does not
/// invent the wording.
pub(crate) const OPERATOR_NOTICE: &str = "agent-doc/operatorNotice";
/// Editor to bridge: the current tabpage's `winlayout()` evidence.
pub(crate) const SURFACE: &str = "agent-doc/surface";
/// Editor to bridge: CLI evidence for a session command. The bridge derives
/// `session_command_outcome` and sends [`OPERATOR_NOTICE`].
pub(crate) const SESSION_COMMAND: &str = "agent-doc/sessionCommand";
/// Editor to bridge: the shared document outline (`document_prompts`).
pub(crate) const DOCUMENT_OUTLINE: &str = "agent-doc/documentOutline";
/// Editor to bridge: a manual measured-layout sync.
pub(crate) const SYNC_LAYOUT: &str = "agent-doc/syncLayout";

/// LSP `RequestFailed`: the request was valid, but the answer cannot be
/// computed (the document's components do not parse).
pub(crate) const REQUEST_FAILED: i64 = -32803;

/// The `agent-doc/*` messages a client offers in `initialize`, under
/// `capabilities.experimental.agentDoc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct AgentDocClientCapabilities {
    /// The client answers `agent-doc/persistCurrent`.
    pub persist_current: bool,
    /// The client handles `agent-doc/documentState`.
    pub document_state: bool,
    /// The client renders `agent-doc/operatorNotice`.
    pub operator_notice: bool,
}

/// `capabilities.experimental` of `initialize`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExperimentalClientCapabilities {
    #[serde(default)]
    pub agent_doc: AgentDocClientCapabilities,
}

/// What the bridge serves, in `initialize`'s
/// `capabilities.experimental.agentDoc`.
pub(crate) fn server_capabilities() -> Value {
    json!({
        "caret": true,
        "queueView": true,
        "persistCurrent": true,
        "documentState": true,
        "visualTokens": true,
        "operatorNotice": true,
        "surface": true,
        "sessionCommand": true,
        "documentOutline": true,
        "syncLayout": true,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TextDocumentIdentifier {
    pub uri: String,
}

// ---------------------------------------------------------------------------
// agent-doc/caret
// ---------------------------------------------------------------------------

/// `agent-doc/caret` params: the caret, and the selection when one is active,
/// in the negotiated position encoding.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CaretParams {
    pub text_document: TextDocumentIdentifier,
    pub position: LspPosition,
    #[serde(default)]
    pub selection: Option<LspRange>,
}

/// A caret in code points of the buffer, the unit the CRDT replica counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caret {
    pub cursor: u32,
    pub selection: Option<(u32, u32)>,
}

impl Caret {
    /// Resolve the params against the buffer they were sent for.
    pub(crate) fn resolve(text: &str, encoding: PositionEncoding, params: &CaretParams) -> Self {
        let at = |position: LspPosition| {
            u32::try_from(text_point_at(text, encoding, position).char).unwrap_or(u32::MAX)
        };
        Self {
            cursor: at(params.position),
            selection: params
                .selection
                .filter(|range| range.start != range.end)
                .map(|range| (at(range.start), at(range.end))),
        }
    }

    /// The `replica_awareness` payload: a base64 JSON `AwarenessState`.
    pub(crate) fn awareness_fields(self, user: &str) -> Value {
        use base64::Engine as _;
        let state = json!({
            "cursor": self.cursor,
            "selection": self.selection.map(|(anchor, head)| json!([anchor, head])),
            "user": user,
        });
        json!({
            "awareness_b64": base64::engine::general_purpose::STANDARD.encode(state.to_string()),
        })
    }
}

// ---------------------------------------------------------------------------
// agent-doc/queueView
// ---------------------------------------------------------------------------

/// `agent-doc/queueView` params: the buffer and, optionally, the lens
/// (`LensRequest`: `mine`, `states`, `group_by`, `limit`, `width`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueueViewParams {
    pub text_document: TextDocumentIdentifier,
    #[serde(default)]
    pub options: Option<Value>,
}

/// Why a queue view request has no view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueueViewError {
    /// The lens is not one `LensRequest` accepts: LSP `InvalidParams`.
    InvalidOptions(String),
    /// The document's components do not parse: LSP `RequestFailed`.
    Unparseable(String),
}

/// The view of the live buffer `text`: the same JSON
/// `agent_doc_queue_view_json(text, options)` answers.
pub(crate) fn queue_view_result(
    text: &str,
    options: Option<&Value>,
) -> Result<Value, QueueViewError> {
    let request = match options {
        None | Some(Value::Null) => LensRequest::default(),
        Some(options) => {
            serde_json::from_value::<LensRequest>(options.clone()).map_err(|error| {
                QueueViewError::InvalidOptions(format!("invalid queue view options: {error}"))
            })?
        }
    };
    let options = request
        .compact_options(DEFAULT_WIDTH)
        .map_err(|error| QueueViewError::InvalidOptions(format!("{error:#}")))?;
    let view = queue_view(text, &options)
        .map_err(|error| QueueViewError::Unparseable(format!("{error:#}")))?;
    serde_json::to_value(view).map_err(|error| QueueViewError::Unparseable(error.to_string()))
}

// ---------------------------------------------------------------------------
// agent-doc/persistCurrent
// ---------------------------------------------------------------------------

/// A native save the controller staged for this replica: the `persist_current`
/// field of a delta `replica_pull` answer (`editors/CRDT-REPLICA-WIRE.md`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct PersistCurrentRequest {
    pub content_hash: String,
    /// Bytes.
    pub content_len: usize,
}

#[derive(Deserialize)]
struct PullPersistShape {
    #[serde(default)]
    persist_current: Option<PersistCurrentRequest>,
}

impl PersistCurrentRequest {
    /// The request a pull answer carries, if any.
    pub(crate) fn from_pull(data: &Value) -> Option<Self> {
        PullPersistShape::deserialize(data).ok()?.persist_current
    }

    /// Whether `text` is exactly the revision to persist.
    pub(crate) fn matches(&self, text: &str) -> bool {
        text.len() == self.content_len && agent_doc_hash::content_hash(text) == self.content_hash
    }

    /// The `agent-doc/persistCurrent` params for the buffer at `version`.
    pub(crate) fn params(&self, uri: &str, version: Option<i64>) -> Value {
        json!({
            "textDocument": { "uri": uri, "version": version },
            "expectedContentHash": self.content_hash,
            "expectedContentLength": self.content_len,
        })
    }
}

/// What the bridge does with a staged save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistDecision {
    /// Ask the client to save.
    Ask,
    /// The buffer the bridge last saw shows another revision: never ask.
    BufferDiffers,
    /// A save request for the document is still unanswered. The controller
    /// stages the save again on its next retry.
    InFlight,
    /// The client does not answer `agent-doc/persistCurrent`.
    Unsupported,
}

impl PersistDecision {
    pub(crate) fn decide(
        supported: bool,
        in_flight: bool,
        visible: &str,
        request: &PersistCurrentRequest,
    ) -> Self {
        if !supported {
            Self::Unsupported
        } else if !request.matches(visible) {
            Self::BufferDiffers
        } else if in_flight {
            Self::InFlight
        } else {
            Self::Ask
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Ask => "asked",
            Self::BufferDiffers => "buffer_differs",
            Self::InFlight => "in_flight",
            Self::Unsupported => "unsupported",
        }
    }
}

/// The client's answer to `agent-doc/persistCurrent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PersistOutcome {
    /// The buffer matched and was saved; `didSave` follows.
    Saved,
    /// The buffer no longer shows the revision: nothing was saved.
    Rejected,
    /// The client could not save now; the controller retries.
    Deferred,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PersistCurrentResult {
    pub outcome: PersistOutcome,
    #[serde(default)]
    pub reason: Option<String>,
}

impl PersistOutcome {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Rejected => "rejected",
            Self::Deferred => "deferred",
        }
    }
}

// ---------------------------------------------------------------------------
// agent-doc/documentState
// ---------------------------------------------------------------------------

/// Whether a session buffer holds a live replica of the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Attachment {
    /// Registered; local edits reach the controller.
    Attached,
    /// The replica refused a delivery as another CRDT history and waits for
    /// its guarded re-register; the buffer is kept, nothing is published.
    Divergent,
    /// Not registered: the buffer left agent-doc mode, or no controller
    /// accepted the registration. The next edit attaches again.
    Detached,
}

/// Whether the replica holds text the buffer does not show yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    /// The buffer shows everything the replica holds.
    Idle,
    /// A `workspace/applyEdit` is owed or in flight.
    Pending,
    /// The client refused the delivery repeatedly; it resumes once the
    /// buffer changes.
    Stalled,
}

/// `agent-doc/documentState` params. Sent whenever any field changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DocumentState {
    pub text_document: DocumentStateIdentifier,
    pub attachment: Attachment,
    pub delivery: Delivery,
    /// The editor kind the bridge registered the buffer as.
    pub editor_kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DocumentStateIdentifier {
    pub uri: String,
}

impl DocumentState {
    pub(crate) fn notification(&self) -> Value {
        json!({ "jsonrpc": "2.0", "method": DOCUMENT_STATE, "params": self })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caret_resolves_to_code_points_in_the_negotiated_encoding() {
        let text = "日本語 ok\nsecond\n";
        let params: CaretParams = serde_json::from_value(json!({
            "textDocument": { "uri": "file:///doc.md" },
            "position": { "line": 0, "character": 10 },
            "selection": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 3 } }
        }))
        .unwrap();
        // Byte column 10 is after `日本語 ` (9 bytes and a space).
        let caret = Caret::resolve(text, PositionEncoding::Utf8, &params);
        assert_eq!(caret.cursor, 4);
        assert_eq!(caret.selection, Some((7, 10)));
        // The same column in utf-16 units is past the line: it clamps.
        assert_eq!(
            Caret::resolve(text, PositionEncoding::Utf16, &params).cursor,
            6
        );
        // An empty selection is no selection.
        let collapsed: CaretParams = serde_json::from_value(json!({
            "textDocument": { "uri": "file:///doc.md" },
            "position": { "line": 1, "character": 1 },
            "selection": { "start": { "line": 1, "character": 1 }, "end": { "line": 1, "character": 1 } }
        }))
        .unwrap();
        assert_eq!(
            Caret::resolve(text, PositionEncoding::Utf8, &collapsed).selection,
            None
        );
    }

    #[test]
    fn the_queue_view_is_the_native_json_and_types_its_errors() {
        let text = "<!-- agent:queue id=\"main\" -->\n- do [#alpha]\n<!-- /agent:queue -->\n";
        let native: Value =
            serde_json::from_str(&agent_doc_queue::queue_view::queue_view_json(text, "").unwrap())
                .unwrap();
        assert_eq!(queue_view_result(text, None).unwrap(), native);
        let lens = json!({ "states": ["all"], "width": 40 });
        let native: Value = serde_json::from_str(
            &agent_doc_queue::queue_view::queue_view_json(text, &lens.to_string()).unwrap(),
        )
        .unwrap();
        assert_eq!(queue_view_result(text, Some(&lens)).unwrap(), native);
        assert!(matches!(
            queue_view_result(text, Some(&json!({ "nope": 1 }))),
            Err(QueueViewError::InvalidOptions(_))
        ));
        assert!(matches!(
            queue_view_result(text, Some(&json!({ "states": ["sideways"] }))),
            Err(QueueViewError::InvalidOptions(_))
        ));
    }

    #[test]
    fn a_staged_save_is_asked_only_for_the_exact_visible_revision() {
        let text = "---\nagent_doc_session: s\n---\nbody\n";
        let pull = json!({
            "kind": "delta",
            "updates": [],
            "persist_current": {
                "content_hash": agent_doc_hash::content_hash(text),
                "content_len": text.len(),
            }
        });
        let request = PersistCurrentRequest::from_pull(&pull).unwrap();
        assert_eq!(
            PersistCurrentRequest::from_pull(&json!({ "kind": "delta" })),
            None
        );
        assert_eq!(
            PersistDecision::decide(true, false, text, &request),
            PersistDecision::Ask
        );
        assert_eq!(
            PersistDecision::decide(true, false, &format!("{text}typed\n"), &request),
            PersistDecision::BufferDiffers
        );
        assert_eq!(
            PersistDecision::decide(true, true, text, &request),
            PersistDecision::InFlight
        );
        assert_eq!(
            PersistDecision::decide(false, false, text, &request),
            PersistDecision::Unsupported
        );
        let answer: PersistCurrentResult =
            serde_json::from_value(json!({ "outcome": "rejected", "reason": "moved" })).unwrap();
        assert_eq!(answer.outcome, PersistOutcome::Rejected);
    }

    #[test]
    fn document_state_serializes_its_wire_shape() {
        let state = DocumentState {
            text_document: DocumentStateIdentifier {
                uri: "file:///doc.md".to_string(),
            },
            attachment: Attachment::Attached,
            delivery: Delivery::Pending,
            editor_kind: "nvim",
        };
        assert_eq!(
            state.notification()["params"],
            json!({
                "textDocument": { "uri": "file:///doc.md" },
                "attachment": "attached",
                "delivery": "pending",
                "editorKind": "nvim"
            })
        );
    }
}
