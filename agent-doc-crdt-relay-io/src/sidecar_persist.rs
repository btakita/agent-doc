//! `agent-doc/persistCurrent` (`editors/EDITOR-API.md` section 3.4): the
//! native save request for an editor bridge.
//!
//! A bridge replica (`agent-doc editor-lsp`) has no PID-scoped editor
//! endpoint, so the retained-persistence save request
//! ([`crate::request_native_save_for_current_projection`]) finds no route for
//! it. A bridge whose client can save on request opts in at registration
//! (`persist_current: true`). The controller then stages the request here, and
//! the bridge takes it with its next `replica_pull` and forwards it to the
//! editor. The proof of the save is the exact disk, as for any other route:
//! nothing here acknowledges it.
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

#[derive(Default)]
struct DocumentPersist {
    /// Bridge identities that opted in at registration.
    members: BTreeSet<String>,
    /// The latest request per member, taken by its next pull.
    pending: BTreeMap<String, SidecarPersistRequest>,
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
}
