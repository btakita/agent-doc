//! Encoding of a whole text-CRDT graph for a phone's first load.
//!
//! Separate from [`crate::crdt_sync::encode_update_ops`]: the controller and the
//! editors keep sending and accepting exactly what they do today. The matching
//! Dart decoder is `agent-doc-merge/dart/lib/first_load.dart`. The requirement
//! and the shared check are in `docs/topics/phone-first-load.md`.

use anyhow::{Context, Result};
use lazily::TextOp;

/// Encode every op of a replica, in whatever order the caller holds them.
pub fn encode_first_load(ops: &[TextOp]) -> Result<Vec<u8>> {
    serde_json::to_vec(ops).context("encode first load")
}

/// Decode an encoded first load. Op order need not match the encoder's input.
pub fn decode_first_load(encoded: &[u8]) -> Result<Vec<TextOp>> {
    let ops: Vec<TextOp> = serde_json::from_slice(encoded).context("decode first load")?;
    crate::crdt_sync::validate_text_ops(&ops)?;
    Ok(ops)
}
