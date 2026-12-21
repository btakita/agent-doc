//! The bridge's membership in the reliable-sync liveness plane
//! (`editors/EDITOR-API.md` section 3.8).
//!
//! The liveness plane is the controller's editor authority: an `Open` of
//! `(document, pid)` plus a `Register` naming the editor's kind, generation and
//! capabilities is what makes the controller treat a document as held by a
//! live editor (`reliable_sync_editor_live_for_file`), and what its
//! operator-text-authority fence reads before it sends a mutation through that
//! editor (`specs/14-realtime-workflow.md`). JetBrains and VS Code publish
//! these ops through the cdylib (`agent_doc_reliable_sync_liveness_enqueue`);
//! the bridge, which owns the CRDT replica for its client, publishes the same
//! ops through the same controller-owned durable outbox.
//!
//! A kind joins only while its `plugin-parity.tsv` column advertises
//! the operator-text-authority capability ([`joins_plane`]): a live registration without
//! that capability is an operator-authority fence that blocks every agent
//! write (`missing_operator_text_authority`), so a staged kind keeps the
//! relay-only attachment it had before.
//!
//! The pid is the bridge's own. The client starts one bridge per session and
//! the bridge exits with it, so the controller's process-exit watcher retires
//! the membership of a client that went away without a `didClose`. An
//! in-place binary handoff keeps the pid, and the handoff file carries each
//! document's add tag, so the replaced image can still close what it opened.
//!
//! The registration names the column's capabilities, except that
//! the transport-receipts capability is named only while the client answers
//! `agent-doc/persistCurrent` (`persist_current`): the receipt is that answer,
//! so a client that never saves on request owes none.

use agent_doc_document_realtime::editor_contract::{
    BridgeEditorKind, LAZILY_TRANSPORT_RECEIPTS_CAPABILITY, OPERATOR_TEXT_AUTHORITY_CAPABILITY,
};
use agent_doc_reliable_sync_io::liveness::{EditorRegistration, LivenessOp, Pid};
use anyhow::Result;
use std::path::Path;

/// Whether this kind's bridge publishes liveness: exactly while its column
/// advertises the operator-text-authority capability.
pub(crate) fn joins_plane(kind: BridgeEditorKind) -> bool {
    kind.capabilities()
        .contains(&OPERATOR_TEXT_AUTHORITY_CAPABILITY)
}

/// The identity facts a registration names, beside the document.
pub(crate) struct RegistrationFacts<'a> {
    pub kind: BridgeEditorKind,
    /// The replica identity (`<kind>-lsp:<pid>:<hash>`). It is the
    /// registration's `editor_id`, so a receipt the replica sends names the
    /// same member the plane does.
    pub editor_id: &'a str,
    pub editor_version: &'a str,
    /// Whether the client answers `agent-doc/persistCurrent`.
    pub persist_current: bool,
}

impl RegistrationFacts<'_> {
    /// The capabilities the registration names.
    pub(crate) fn capabilities(&self) -> Vec<String> {
        self.kind
            .capabilities()
            .iter()
            .filter(|capability| {
                self.persist_current || **capability != LAZILY_TRANSPORT_RECEIPTS_CAPABILITY
            })
            .map(|capability| (*capability).to_string())
            .collect()
    }
}

/// A fresh add tag for one `Open`: a re-open mints a new one, so it wins over
/// a lagging `Close` that observed only an earlier tag.
pub(crate) fn fresh_tag(editor_id: &str, now_ms: u64) -> String {
    format!("{editor_id}:{now_ms}")
}

/// `Open` plus `Register` for one document this bridge attached.
pub(crate) fn open_ops(
    file: &Path,
    pid: Pid,
    tag: &str,
    facts: &RegistrationFacts<'_>,
    now_ms: u64,
) -> Vec<LivenessOp> {
    let document_hash = agent_doc_hash::document_id_for_path(file);
    vec![
        LivenessOp::Open {
            document_hash: document_hash.clone(),
            pid,
            tag: tag.to_string(),
        },
        LivenessOp::Register(EditorRegistration {
            document_hash,
            pid,
            path: file.to_string_lossy().into_owned(),
            editor_id: facts.editor_id.to_string(),
            editor_kind: facts.kind.as_str().to_string(),
            editor_version: facts.editor_version.to_string(),
            capabilities: facts.capabilities(),
            timestamp_ms: now_ms,
            activation_receipt: None,
        }),
    ]
}

/// `Close` of the tag this bridge opened the document with.
pub(crate) fn close_ops(file: &Path, pid: Pid, tag: &str) -> Vec<LivenessOp> {
    vec![LivenessOp::Close {
        document_hash: agent_doc_hash::document_id_for_path(file),
        pid,
        observed_tags: vec![tag.to_string()],
    }]
}

/// Journal and flush one batch through the controller's reliable-sync outbox,
/// on the document's liveness channel (the document hash), exactly as the
/// native plugins' `agent_doc_reliable_sync_liveness_enqueue` does.
pub(crate) fn publish(project_root: &Path, file: &Path, ops: &[LivenessOp]) -> Result<()> {
    let frame = agent_doc_reliable_sync_io::liveness::encode_liveness_frame(ops)?;
    agent_doc_controller_io::project_controller::enqueue_reliable_sync_frame(
        project_root,
        None,
        &agent_doc_hash::document_id_for_path(file),
        frame,
        true,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_kind_advertising_operator_text_authority_joins() {
        for kind in BridgeEditorKind::ALL {
            assert_eq!(
                joins_plane(kind),
                kind.capabilities()
                    .contains(&OPERATOR_TEXT_AUTHORITY_CAPABILITY),
                "{kind}"
            );
        }
    }

    #[test]
    fn open_registers_the_bridge_pid_kind_and_column_and_close_observes_its_tag() {
        let file = Path::new("/project/doc.md");
        let facts = RegistrationFacts {
            kind: BridgeEditorKind::Nvim,
            editor_id: "nvim-lsp:42:abc",
            editor_version: "0.12.7",
            persist_current: true,
        };
        let tag = fresh_tag(facts.editor_id, 7);
        let ops = open_ops(file, 42, &tag, &facts, 7);
        let mut projection = agent_doc_reliable_sync_io::liveness::LivenessProjection::new();
        projection.apply_batch(&ops);
        let document_hash = agent_doc_hash::document_id_for_path(file);
        let live = projection.live_registrations(&document_hash);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].pid, 42);
        assert_eq!(live[0].editor_id, "nvim-lsp:42:abc");
        assert_eq!(live[0].editor_kind, "nvim");
        assert_eq!(
            live[0].capabilities,
            BridgeEditorKind::Nvim
                .capabilities()
                .iter()
                .map(|capability| capability.to_string())
                .collect::<Vec<_>>()
        );
        projection.apply_batch(&close_ops(file, 42, &tag));
        assert!(projection.live_registrations(&document_hash).is_empty());
        // A client that never saves on request owes no receipt.
        let no_persist = RegistrationFacts {
            persist_current: false,
            ..facts
        };
        assert!(
            !no_persist
                .capabilities()
                .contains(&LAZILY_TRANSPORT_RECEIPTS_CAPABILITY.to_string())
        );
        // A re-open mints a fresh tag, so the earlier close cannot shadow it.
        let reopened = fresh_tag(facts.editor_id, 8);
        projection.apply_batch(&open_ops(file, 42, &reopened, &facts, 8));
        projection.apply_batch(&close_ops(file, 42, &tag));
        assert_eq!(projection.live_registrations(&document_hash).len(), 1);
    }
}
