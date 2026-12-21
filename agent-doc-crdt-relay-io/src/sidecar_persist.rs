//! `agent-doc/persistCurrent` (`editors/EDITOR-API.md` section 3.4): the
//! native save request for an editor bridge.
//!
//! A bridge replica (`agent-doc editor-lsp`) has no PID-scoped editor
//! endpoint, so the retained-persistence save request
//! ([`crate::request_native_save_for_current_projection`]) finds no route for
//! it. A bridge whose client can save on request opts in at registration
//! (`persist_current: true`). The controller then stages the request here, and
//! the bridge takes it with its next `replica_pull` and forwards it to the
//! editor. The exact disk proves the save, as for any other route.
//!
//! A bridge whose kind advertises `lazily_transport_receipts_v1` also answers
//! each request with a typed receipt (`replica_persist_receipt`: `saved`,
//! `rejected` or `deferred`), recorded here per member and revision. Such a
//! bridge is on the reliable-sync liveness plane too (EDITOR-API.md section
//! 3.8), so the save request treats it as a route like a native endpoint:
//! [`bridge_native_save`] stages the request and reads the member's receipt,
//! and the outcome names what the editor answered instead of "no live
//! registration".
//!
//! Process-local, like the relay hubs: a relaunched controller holds no
//! opt-in until each bridge registers again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// One staged save request: the exact revision the editor must still show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidecarPersistRequest {
    /// `agent_doc_hash::content_hash` of the revision to save.
    pub content_hash: String,
    /// Its length in bytes.
    pub content_len: usize,
}

/// What a bridge's client answered to one `agent-doc/persistCurrent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidecarPersistOutcome {
    /// The buffer showed the revision and the client saved it.
    Saved,
    /// The buffer shows another revision: nothing was written.
    Rejected,
    /// The client could not save now (a conflict prompt, a write error).
    Deferred,
}

impl SidecarPersistOutcome {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "saved" => Some(Self::Saved),
            "rejected" => Some(Self::Rejected),
            "deferred" => Some(Self::Deferred),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Rejected => "rejected",
            Self::Deferred => "deferred",
        }
    }
}

/// A member's receipt for one exact revision.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SidecarPersistReceipt {
    request: SidecarPersistRequest,
    outcome: SidecarPersistOutcome,
}

/// One bridge route's state for a native save of an exact revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeNativeSave {
    /// The identity is not a bridge member that saves on request.
    NotMember,
    /// The request is staged (or still is): no receipt for this revision yet.
    AwaitingReceipt,
    /// The member's receipt for exactly this revision.
    Answered(SidecarPersistOutcome),
}

#[derive(Default)]
struct DocumentPersist {
    /// Bridge identities that opted in at registration.
    members: BTreeSet<String>,
    /// The latest request per member, taken by its next pull.
    pending: BTreeMap<String, SidecarPersistRequest>,
    /// The latest receipt per member.
    receipts: BTreeMap<String, SidecarPersistReceipt>,
}

fn registry() -> &'static Mutex<BTreeMap<String, DocumentPersist>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, DocumentPersist>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn document_key(file: &Path) -> String {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    agent_doc_hash::document_id_for_path(&canonical)
}

fn with_registry<T>(update: impl FnOnce(&mut BTreeMap<String, DocumentPersist>) -> T) -> T {
    let mut registry = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(&mut registry)
}

/// Record whether a bridge registration of `file` can save on request.
/// A registration without the opt-in withdraws an earlier one.
pub fn set_sidecar_persist_member(file: &Path, identity: &str, persist_current: bool) {
    let key = document_key(file);
    with_registry(|registry| {
        if persist_current {
            registry
                .entry(key)
                .or_default()
                .members
                .insert(identity.to_string());
        } else if let Some(document) = registry.get_mut(&key) {
            document.members.remove(identity);
            document.pending.remove(identity);
            document.receipts.remove(identity);
            if document.members.is_empty() {
                registry.remove(&key);
            }
        }
    });
}

/// Forget a bridge replica that left the relay.
pub fn remove_sidecar_persist_member(file: &Path, identity: &str) {
    set_sidecar_persist_member(file, identity, false);
}

/// Stage a save of the exact revision for every opted-in bridge replica of
/// `file`, replacing any older request. Returns how many were staged.
pub fn request_sidecar_persist_current(
    file: &Path,
    content_hash: &str,
    content_len: usize,
) -> usize {
    let key = document_key(file);
    with_registry(|registry| {
        let Some(document) = registry.get_mut(&key) else {
            return 0;
        };
        let request = SidecarPersistRequest {
            content_hash: content_hash.to_string(),
            content_len,
        };
        for member in &document.members {
            document.pending.insert(member.clone(), request.clone());
        }
        document.members.len()
    })
}

/// Take the request staged for one bridge replica, if any.
pub fn take_sidecar_persist_current(file: &Path, identity: &str) -> Option<SidecarPersistRequest> {
    let key = document_key(file);
    with_registry(|registry| registry.get_mut(&key)?.pending.remove(identity))
}

/// Record a member's receipt for one exact revision. A receipt from an
/// identity that is not a member (it deregistered, or never opted in) is not
/// recorded: `false`.
pub fn record_sidecar_persist_receipt(
    file: &Path,
    identity: &str,
    content_hash: &str,
    content_len: usize,
    outcome: SidecarPersistOutcome,
) -> bool {
    let key = document_key(file);
    with_registry(|registry| {
        let Some(document) = registry.get_mut(&key) else {
            return false;
        };
        if !document.members.contains(identity) {
            return false;
        }
        document.receipts.insert(
            identity.to_string(),
            SidecarPersistReceipt {
                request: SidecarPersistRequest {
                    content_hash: content_hash.to_string(),
                    content_len,
                },
                outcome,
            },
        );
        true
    })
}

/// One native-save attempt through the bridge member `identity`.
///
/// A `saved` receipt for exactly this revision stays the answer: the revision
/// cannot be unsaved. A `rejected` or `deferred` one answers this attempt once
/// and is consumed, and the request is staged again, so the member is asked
/// again as a native endpoint is on each attempt. With no receipt for the
/// revision, the request is staged for the member's next pull.
pub fn bridge_native_save(
    file: &Path,
    identity: &str,
    content_hash: &str,
    content_len: usize,
) -> BridgeNativeSave {
    let key = document_key(file);
    let request = SidecarPersistRequest {
        content_hash: content_hash.to_string(),
        content_len,
    };
    with_registry(|registry| {
        let Some(document) = registry.get_mut(&key) else {
            return BridgeNativeSave::NotMember;
        };
        if !document.members.contains(identity) {
            return BridgeNativeSave::NotMember;
        }
        if let Some(receipt) = document.receipts.get(identity)
            && receipt.request == request
        {
            let outcome = receipt.outcome;
            if outcome != SidecarPersistOutcome::Saved {
                document.receipts.remove(identity);
                document.pending.insert(identity.to_string(), request);
            }
            return BridgeNativeSave::Answered(outcome);
        }
        document.pending.insert(identity.to_string(), request);
        BridgeNativeSave::AwaitingReceipt
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_reaches_only_opted_in_replicas_and_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(request_sidecar_persist_current(&file, "h0", 1), 0);
        set_sidecar_persist_member(&file, "nvim-lsp:1:a", true);
        set_sidecar_persist_member(&file, "zed-lsp:2:b", false);
        assert_eq!(request_sidecar_persist_current(&file, "h1", 3), 1);
        // A newer request replaces the older one.
        assert_eq!(request_sidecar_persist_current(&file, "h2", 4), 1);
        assert_eq!(take_sidecar_persist_current(&file, "zed-lsp:2:b"), None);
        assert_eq!(
            take_sidecar_persist_current(&file, "nvim-lsp:1:a"),
            Some(SidecarPersistRequest {
                content_hash: "h2".to_string(),
                content_len: 4,
            })
        );
        assert_eq!(take_sidecar_persist_current(&file, "nvim-lsp:1:a"), None);
        remove_sidecar_persist_member(&file, "nvim-lsp:1:a");
        assert_eq!(request_sidecar_persist_current(&file, "h3", 5), 0);
    }

    #[test]
    fn a_bridge_route_stages_then_reads_its_receipt_for_the_exact_revision() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "x").unwrap();
        let member = "vim-lsp:7:c";
        let saved = SidecarPersistOutcome::Saved;
        assert_eq!(
            bridge_native_save(&file, member, "h1", 2),
            BridgeNativeSave::NotMember
        );
        set_sidecar_persist_member(&file, member, true);
        assert!(!record_sidecar_persist_receipt(
            &file,
            "nvim-lsp:8:d",
            "h1",
            2,
            saved
        ));
        assert_eq!(
            bridge_native_save(&file, member, "h1", 2),
            BridgeNativeSave::AwaitingReceipt
        );
        assert_eq!(
            take_sidecar_persist_current(&file, member),
            Some(SidecarPersistRequest {
                content_hash: "h1".to_string(),
                content_len: 2,
            })
        );
        // A receipt for another revision does not answer this one.
        assert!(record_sidecar_persist_receipt(
            &file, member, "h0", 1, saved
        ));
        assert_eq!(
            bridge_native_save(&file, member, "h1", 2),
            BridgeNativeSave::AwaitingReceipt
        );
        // A deferred answer is consumed by the attempt that reads it, which
        // asks again.
        let deferred = SidecarPersistOutcome::Deferred;
        assert!(record_sidecar_persist_receipt(
            &file, member, "h1", 2, deferred
        ));
        assert_eq!(
            bridge_native_save(&file, member, "h1", 2),
            BridgeNativeSave::Answered(deferred)
        );
        assert!(take_sidecar_persist_current(&file, member).is_some());
        assert_eq!(
            bridge_native_save(&file, member, "h1", 2),
            BridgeNativeSave::AwaitingReceipt
        );
        // A saved answer stays the answer for that revision.
        assert!(record_sidecar_persist_receipt(
            &file, member, "h1", 2, saved
        ));
        for _ in 0..2 {
            assert_eq!(
                bridge_native_save(&file, member, "h1", 2),
                BridgeNativeSave::Answered(saved)
            );
        }
        remove_sidecar_persist_member(&file, member);
        assert_eq!(
            bridge_native_save(&file, member, "h1", 2),
            BridgeNativeSave::NotMember
        );
    }
}
