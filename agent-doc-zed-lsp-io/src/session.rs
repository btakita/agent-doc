//! What one bridge session is serving: the editor kind (`--editor` or
//! `clientInfo`) and what `initialize` negotiated (`editors/EDITOR-API.md`
//! sections 3.1 and 3.7). Typed LSP params the bridge reads live here too.

use crate::extensions::{AgentDocClientCapabilities, ExperimentalClientCapabilities};
use crate::text_sync::{ContentChange, PositionEncoding};
use agent_doc_document_realtime::editor_contract::BridgeEditorKind;
use serde::{Deserialize, Serialize};

/// How the bridge was launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeOptions {
    /// `--editor <kind>`. `None` resolves the kind from `clientInfo.name`.
    pub editor: Option<BridgeEditorKind>,
    pub command: BridgeCommand,
}

/// The subcommand that started the bridge; it names the server in
/// `serverInfo` and is kept across binary handoff by argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeCommand {
    /// `agent-doc zed-lsp`: the Zed alias, `--editor zed`.
    ZedLsp,
    /// `agent-doc editor-lsp [--editor <kind>]`.
    EditorLsp,
}

impl BridgeOptions {
    pub const fn zed() -> Self {
        Self {
            editor: Some(BridgeEditorKind::Zed),
            command: BridgeCommand::ZedLsp,
        }
    }

    pub const fn editor(editor: Option<BridgeEditorKind>) -> Self {
        Self {
            editor,
            command: BridgeCommand::EditorLsp,
        }
    }

    pub(crate) const fn server_name(self) -> &'static str {
        match self.command {
            BridgeCommand::ZedLsp => "agent-doc-zed-lsp",
            BridgeCommand::EditorLsp => "agent-doc-editor-lsp",
        }
    }
}

/// LSP `clientInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct ClientInfo {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
}

/// What `initialize` negotiated. Carried through binary handoff, because
/// the editor never re-initializes the server it keeps talking to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct NegotiatedSession {
    pub client: Option<ClientInfo>,
    pub position_encoding: PositionEncoding,
    /// The client applies `documentChanges` (versioned) workspace edits.
    pub document_changes: bool,
    /// The bridge-to-editor `agent-doc/*` messages the client handles.
    pub agent_doc: AgentDocClientCapabilities,
}

impl NegotiatedSession {
    pub(crate) fn from_initialize(params: &InitializeParams) -> Self {
        let capabilities = &params.capabilities;
        Self {
            client: params.client_info.clone(),
            position_encoding: PositionEncoding::negotiate(
                &capabilities.general.position_encodings,
            ),
            document_changes: capabilities.workspace.workspace_edit.document_changes,
            agent_doc: capabilities.experimental.agent_doc,
        }
    }

    /// The editor kind: `--editor` wins, then `clientInfo.name`.
    pub(crate) fn editor_kind(&self, options: BridgeOptions) -> Option<BridgeEditorKind> {
        options.editor.or_else(|| {
            self.client
                .as_ref()
                .and_then(|client| BridgeEditorKind::from_client_name(&client.name))
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeParams {
    #[serde(default)]
    pub client_info: Option<ClientInfo>,
    #[serde(default)]
    pub capabilities: ClientCapabilities,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ClientCapabilities {
    #[serde(default)]
    pub general: GeneralClientCapabilities,
    #[serde(default)]
    pub workspace: WorkspaceClientCapabilities,
    #[serde(default)]
    pub experimental: ExperimentalClientCapabilities,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GeneralClientCapabilities {
    #[serde(default)]
    pub position_encodings: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceClientCapabilities {
    #[serde(default)]
    pub workspace_edit: WorkspaceEditClientCapabilities,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceEditClientCapabilities {
    #[serde(default)]
    pub document_changes: bool,
}

/// `textDocument/didOpen` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DidOpenParams {
    pub text_document: TextDocumentItem,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TextDocumentItem {
    pub uri: String,
    pub text: String,
    #[serde(default)]
    pub version: Option<i64>,
}

/// `textDocument/didChange` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DidChangeParams {
    pub text_document: VersionedTextDocumentIdentifier,
    pub content_changes: Vec<ContentChange>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct VersionedTextDocumentIdentifier {
    pub uri: String,
    #[serde(default)]
    pub version: Option<i64>,
}

/// The client's answer to `workspace/applyEdit`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ApplyWorkspaceEditResult {
    pub applied: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn initialize(params: serde_json::Value) -> NegotiatedSession {
        NegotiatedSession::from_initialize(&serde_json::from_value(params).unwrap())
    }

    #[test]
    fn an_empty_initialize_negotiates_the_pre_bridge_defaults() {
        let session = initialize(json!({}));
        assert_eq!(session, NegotiatedSession::default());
        assert_eq!(session.position_encoding, PositionEncoding::Utf16);
        assert!(!session.document_changes);
        assert_eq!(
            session.editor_kind(BridgeOptions::zed()),
            Some(BridgeEditorKind::Zed)
        );
        assert_eq!(session.editor_kind(BridgeOptions::editor(None)), None);
    }

    #[test]
    fn a_client_offers_the_bridge_to_editor_extensions_it_handles() {
        let session = initialize(json!({
            "capabilities": {
                "experimental": { "agentDoc": { "persistCurrent": true, "documentState": true } }
            }
        }));
        assert_eq!(
            session.agent_doc,
            AgentDocClientCapabilities {
                persist_current: true,
                document_state: true,
                operator_notice: false,
            }
        );
        // An `experimental` object of another server is ignored.
        let other = initialize(json!({ "capabilities": { "experimental": { "other": 1 } } }));
        assert_eq!(other.agent_doc, AgentDocClientCapabilities::default());
    }

    #[test]
    fn client_info_names_the_kind_unless_editor_is_given() {
        let session = initialize(json!({
            "clientInfo": { "name": "Neovim", "version": "0.12.7" },
            "capabilities": {
                "general": { "positionEncodings": ["utf-8", "utf-16"] },
                "workspace": { "workspaceEdit": { "documentChanges": true } }
            }
        }));
        assert_eq!(session.position_encoding, PositionEncoding::Utf8);
        assert!(session.document_changes);
        assert_eq!(session.agent_doc, AgentDocClientCapabilities::default());
        assert_eq!(
            session.editor_kind(BridgeOptions::editor(None)),
            Some(BridgeEditorKind::Nvim)
        );
        assert_eq!(
            session.editor_kind(BridgeOptions::editor(Some(BridgeEditorKind::Emacs))),
            Some(BridgeEditorKind::Emacs)
        );
    }
}
