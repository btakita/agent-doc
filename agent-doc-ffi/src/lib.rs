//! C-ABI exports for FFI consumers (editor plugins, Python bindings).
//!
//! Pure FFI owner: functions here depend only on focused data/merge crates and
//! no orchestration-layer state. The root cdylib force-links these symbols but
//! does not re-own their policy.
//!
//! `#k9e1-ffi-simple` (`#epv5`) relocated the four simplest pure FFI
//! functions (`agent_doc_parse_components`, `agent_doc_visual_tokens_json`,
//! `agent_doc_merge_frontmatter`, `agent_doc_normalize_template_structure`)
//! plus the shared `FfiPatchResult` C-ABI type and its constructor helpers,
//! which the boundary/apply-patch surfaces (`#vb8h` / `#e130`) also depend on.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::ptr;
use std::sync::{Arc, OnceLock};

use agent_doc_element::element;

use agent_doc_frontmatter::frontmatter;
use agent_doc_merge::crdt;
use agent_doc_merge::crdt_sync::{DivergentHistory, ReplicaState};
use agent_doc_syntax as syntax;
use agent_doc_template as template;

mod lossless_tree;
mod node_patch;

pub use lossless_tree::{
    agent_doc_lossless_tree_capability, agent_doc_lossless_tree_project,
    agent_doc_lossless_tree_projection_current, agent_doc_lossless_tree_render,
};
pub use node_patch::agent_doc_apply_node_patches;

/// Free a string returned by an `agent_doc_*` function.
///
/// # Safety
///
/// `ptr` must have been returned by an `agent_doc_*` function, or be null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(unsafe { CString::from_raw(ptr) });
    }
}

/// Free a state buffer returned by an `agent_doc_*` function (e.g.
/// `agent_doc_crdt_merge`).
///
/// # Safety
///
/// `ptr` and `len` must match a state buffer returned by an
/// `agent_doc_*` function, or `ptr` must be null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_free_state(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        drop(unsafe { Vec::from_raw_parts(ptr, len, len) });
    }
}

/// Serialized component info returned by [`agent_doc_parse_components`].
#[repr(C)]
pub struct FfiComponentList {
    /// JSON-encoded array of components. Free with [`agent_doc_free_string`].
    pub json: *mut c_char,
    /// Number of components parsed (convenience — also available in the JSON).
    pub count: usize,
}

/// Result of a patch-style FFI function (`agent_doc_apply_patch`,
/// `agent_doc_merge_frontmatter`, `agent_doc_normalize_template_structure`,
/// the `agent_doc_reposition_boundary_*` family, …).
#[repr(C)]
pub struct FfiPatchResult {
    /// The patched document text, or null on error. Free with [`agent_doc_free_string`].
    pub text: *mut c_char,
    /// Error message if `text` is null. Free with [`agent_doc_free_string`].
    pub error: *mut c_char,
}

/// Build a successful [`FfiPatchResult`] from patched document text.
pub fn ffi_patch_ok(text: String) -> FfiPatchResult {
    FfiPatchResult {
        text: CString::new(text).unwrap_or_default().into_raw(),
        error: ptr::null_mut(),
    }
}

/// Build an error [`FfiPatchResult`] from a message.
pub fn ffi_patch_err(msg: &str) -> FfiPatchResult {
    FfiPatchResult {
        text: ptr::null_mut(),
        error: CString::new(msg).unwrap_or_default().into_raw(),
    }
}

/// Convert an `anyhow::Result<String>` into an [`FfiPatchResult`].
pub fn ffi_patch_from_result(result: anyhow::Result<String>) -> FfiPatchResult {
    match result {
        Ok(text) => ffi_patch_ok(text),
        Err(e) => ffi_patch_err(&format!("{e:#}")),
    }
}

/// Run the editor-visible template-structure normalization pass over patched text.
pub fn normalize_editor_visible_result(text: String) -> anyhow::Result<String> {
    template::normalize_editor_visible_template_structure(&text)
}

/// Map UTF-8 byte offsets to UTF-16 code-unit offsets in a single pass.
///
/// Editor range APIs (JetBrains, VS Code) consume UTF-16 offsets, while the
/// document parser works in UTF-8 byte offsets. The `targets` are byte offsets
/// to translate; the returned map keys them to their UTF-16 positions.
fn utf8_offsets_to_utf16_offsets(doc: &str, offsets: &[usize]) -> HashMap<usize, usize> {
    let mut targets = offsets.to_vec();
    targets.sort_unstable();
    targets.dedup();

    let mut mapped = HashMap::with_capacity(targets.len());
    let mut target_idx = 0usize;
    let mut utf8_offset = 0usize;
    let mut utf16_offset = 0usize;

    while target_idx < targets.len() && targets[target_idx] == 0 {
        mapped.insert(0, 0);
        target_idx += 1;
    }

    for ch in doc.chars() {
        let next_utf8 = utf8_offset + ch.len_utf8();
        while target_idx < targets.len() && targets[target_idx] < next_utf8 {
            mapped.insert(targets[target_idx], utf16_offset);
            target_idx += 1;
        }

        utf8_offset = next_utf8;
        utf16_offset += ch.len_utf16();

        while target_idx < targets.len() && targets[target_idx] == utf8_offset {
            mapped.insert(targets[target_idx], utf16_offset);
            target_idx += 1;
        }
    }

    while target_idx < targets.len() {
        mapped.insert(targets[target_idx], utf16_offset);
        target_idx += 1;
    }

    mapped
}

/// Parse components from a document.
///
/// Returns a [`FfiComponentList`] with a JSON-encoded array of components.
/// Each component object has: `name`, `attrs`, `open_start`, `open_end`,
/// `close_start`, `close_end`, `content`.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_parse_components(doc: *const c_char) -> FfiComponentList {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(_) => {
            return FfiComponentList {
                json: ptr::null_mut(),
                count: 0,
            };
        }
    };

    let components = match element::parse(doc_str) {
        Ok(c) => c,
        Err(_) => {
            return FfiComponentList {
                json: ptr::null_mut(),
                count: 0,
            };
        }
    };

    let count = components.len();

    // Serialize to JSON with content included
    let json_items: Vec<serde_json::Value> = components
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name,
                "attrs": c.attrs,
                "open_start": c.open_start,
                "open_end": c.open_end,
                "close_start": c.close_start,
                "close_end": c.close_end,
                "content": c.content(doc_str),
            })
        })
        .collect();

    let json_str = serde_json::to_string(&json_items).unwrap_or_default();
    let c_json = CString::new(json_str).unwrap_or_default();

    FfiComponentList {
        json: c_json.into_raw(),
        count,
    }
}

/// Associate each parsed closing marker with its opening tag's spelling and identity.
fn component_close_contexts(doc: &str) -> HashMap<usize, String> {
    let Ok(components) = element::parse(doc) else {
        // Syntax coloring remains available while the structure is incomplete.
        return HashMap::new();
    };
    let mut previous_open = 0;
    let mut opening_line = 1;
    components
        .iter()
        .filter_map(|component| {
            // The parser returns components in opening order, even when nested.
            opening_line += doc.as_bytes()[previous_open..component.open_start]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            previous_open = component.open_start;
            let opener = doc[component.open_start..component.open_end]
                .trim_end()
                .strip_prefix("<!--")?
                .strip_suffix("-->")?;
            let tag = opener.split_whitespace().next()?;
            let context = match component.attrs.get("id").filter(|id| !id.is_empty()) {
                Some(id) => format!("{tag} id={id:?}"),
                None => format!("{tag} (line {opening_line})"),
            };
            Some((component.close_start, context))
        })
        .collect()
}

/// Collect editor-facing visual token ranges from a markdown document.
///
/// The returned JSON array contains `{ kind, start, end }` objects, where
/// offsets are UTF-16 document positions suitable for JetBrains and VS Code
/// range APIs. A paired component closing marker also carries `opening_context`.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_visual_tokens_json(doc: *const c_char) -> *mut c_char {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(_) => return ptr::null_mut(),
    };
    let tokens = syntax::collect_visual_tokens(doc_str);
    let closing_contexts = component_close_contexts(doc_str);
    let offsets: Vec<usize> = tokens
        .iter()
        .flat_map(|token| [token.start, token.end])
        .collect();
    let utf16_offsets = utf8_offsets_to_utf16_offsets(doc_str, &offsets);
    let editor_tokens: Vec<_> = tokens
        .iter()
        .map(|token| {
            let mut editor_token = serde_json::json!({
                "kind": token.kind,
                "start": utf16_offsets[&token.start],
                "end": utf16_offsets[&token.end],
            });
            if token.kind == syntax::VisualTokenKind::ComponentClose
                && let Some(context) = closing_contexts.get(&token.start)
            {
                editor_token["opening_context"] = context.as_str().into();
            }
            editor_token
        })
        .collect();
    let json = match serde_json::to_string(&editor_tokens) {
        Ok(json) => json,
        Err(_) => return ptr::null_mut(),
    };
    match CString::new(json) {
        Ok(value) => value.into_raw(),
        Err(_) => ptr::null_mut(),
    }
}

/// Merge YAML key/value pairs into a document's frontmatter.
///
/// `yaml_fields` is a YAML string of fields to merge (additive — never removes keys).
/// Returns the updated document content via [`FfiPatchResult`].
///
/// # Safety
///
/// All string pointers must be valid, NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_merge_frontmatter(
    doc: *const c_char,
    yaml_fields: *const c_char,
) -> FfiPatchResult {
    let make_err = |msg: &str| FfiPatchResult {
        text: ptr::null_mut(),
        error: CString::new(msg).unwrap_or_default().into_raw(),
    };

    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return make_err(&format!("invalid doc UTF-8: {e}")),
    };
    let fields_str = match unsafe { CStr::from_ptr(yaml_fields) }.to_str() {
        Ok(s) => s,
        Err(e) => return make_err(&format!("invalid yaml_fields UTF-8: {e}")),
    };

    match frontmatter::merge_fields(doc_str, fields_str) {
        Ok(result) => FfiPatchResult {
            text: CString::new(result).unwrap_or_default().into_raw(),
            error: ptr::null_mut(),
        },
        Err(e) => make_err(&format!("{e}")),
    }
}

/// Read the `agent:` value a document's frontmatter declares.
///
/// Editor plugins call this on their *visible* buffer and pass the result to
/// `agent-doc session restart-agent --expect-agent`, so Restart Agent launches
/// that harness when controller authority has not yet merged the operator's
/// `agent:` edit (`#restartagentharness`). Uses the canonical frontmatter
/// parser, so quoting and comments resolve exactly as the binary resolves them.
///
/// Returns the trimmed value via [`FfiPatchResult::text`], an empty string when
/// the frontmatter has no `agent:` key (or no frontmatter at all), and an error
/// when the frontmatter does not parse.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_frontmatter_agent(doc: *const c_char) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    match frontmatter::parse(doc_str) {
        Ok((fm, _)) => ffi_patch_ok(fm.agent.as_deref().map(str::trim).unwrap_or("").to_string()),
        Err(e) => ffi_patch_err(&format!("{e:#}")),
    }
}

/// Converge the `agent:queue` opening-tag `auto` attribute to `want_auto`.
///
/// A content patch replaces only a component's body, so it cannot add or remove
/// the `auto` attribute on the `<!-- agent:queue auto -->` opening tag. Editor
/// plugins call this to converge a live route-owned buffer's queue tag to the
/// committed inactive shape after a queue halt (`#adoc-queue-ipc-buffer-divergence`),
/// pairing with the `queue_active` frontmatter merge that the same convergence
/// patch carries. Returns the (possibly unchanged) document via [`FfiPatchResult`];
/// an absent `queue` component or an already-converged tag returns the input
/// unchanged so the editor's normal no-op path applies.
///
/// `want_auto` is a C int (nonzero = ensure `auto`, zero = strip `auto`) rather
/// than a C `bool` so the JNA/FFI boundary stays on the reliable 32-bit-int ABI.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_converge_queue_auto(
    doc: *const c_char,
    want_auto: std::os::raw::c_int,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    let converged = element::converge_queue_auto(doc_str, want_auto != 0)
        .unwrap_or_else(|| doc_str.to_string());
    FfiPatchResult {
        text: CString::new(converged).unwrap_or_default().into_raw(),
        error: ptr::null_mut(),
    }
}

/// Normalize/fail-close template structure before editor-visible IPC writes.
///
/// Safe duplicate scaffold shells are repaired. Ambiguous duplicate scaffold
/// content, conversation text outside exchange, or malformed component shape
/// returns an error so editor plugins can refuse to mutate the visible buffer.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_normalize_template_structure(
    doc: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };

    ffi_patch_from_result(template::normalize_editor_visible_template_structure(
        doc_str,
    ))
}

/// Result of [`agent_doc_crdt_merge`].
#[repr(C)]
pub struct FfiMergeResult {
    /// Merged document text, or null on error. Free with [`agent_doc_free_string`].
    pub text: *mut c_char,
    /// Updated CRDT state bytes (caller must copy). Null on error.
    pub state: *mut u8,
    /// Length of `state` in bytes.
    pub state_len: usize,
    /// Error message if `text` is null. Free with [`agent_doc_free_string`].
    pub error: *mut c_char,
}

/// 3-way CRDT merge over opaque state bytes.
///
/// Returns the merged text plus updated CRDT state for persistence.
///
/// # Safety
///
/// - `ours` and `theirs` must be valid, NUL-terminated UTF-8.
/// - If `base_state` is non-null, `base_state_len` bytes must be readable from it.
/// - The caller must free `text` and `error` with [`agent_doc_free_string`].
/// - The caller must free `state` with [`agent_doc_free_state`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_crdt_merge(
    base_state: *const u8,
    base_state_len: usize,
    ours: *const c_char,
    theirs: *const c_char,
) -> FfiMergeResult {
    let make_err = |msg: &str| FfiMergeResult {
        text: ptr::null_mut(),
        state: ptr::null_mut(),
        state_len: 0,
        error: CString::new(msg).unwrap_or_default().into_raw(),
    };

    let ours_str = match unsafe { CStr::from_ptr(ours) }.to_str() {
        Ok(s) => s,
        Err(e) => return make_err(&format!("invalid ours UTF-8: {e}")),
    };
    let theirs_str = match unsafe { CStr::from_ptr(theirs) }.to_str() {
        Ok(s) => s,
        Err(e) => return make_err(&format!("invalid theirs UTF-8: {e}")),
    };

    let base = if base_state.is_null() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(base_state, base_state_len) })
    };

    match crdt::merge_by_component(base, ours_str, theirs_str) {
        Ok(merged_text) => {
            // Encode the merged state for persistence
            let doc = crdt::CrdtDoc::from_text(&merged_text);
            let state_bytes = doc.encode_state();
            let state_len = state_bytes.len();
            let state_ptr = {
                let mut boxed = state_bytes.into_boxed_slice();
                let ptr = boxed.as_mut_ptr();
                std::mem::forget(boxed);
                ptr
            };

            FfiMergeResult {
                text: CString::new(merged_text).unwrap_or_default().into_raw(),
                state: state_ptr,
                state_len,
                error: ptr::null_mut(),
            }
        }
        Err(e) => make_err(&format!("{e}")),
    }
}

// ---------------------------------------------------------------------------
// Editor-as-replica FFI (`#crdtauth2`) — the cdylib hosts a per-editor yrs replica.
//
// FFI-first per the Shared Foundation pattern: the CRDT node (a durable
// [`crate::crdt_sync::ReplicaState`]) lives in the shared library; thin editor
// plugins are bindings that forward local Document deltas (`apply_local`) and
// apply remote updates (`apply_update`), exchanging state vectors / updates with
// the CP/controller-owned canonical replica. Each replica is keyed by a caller-chosen
// `replica_id` (also its yrs client id, so distinct replicas order concurrent
// inserts deterministically). Authority gating (sync only under a multi-replica
// authority, `#crdtauth1sv`) lives in the orchestration layer over this transport.
// ---------------------------------------------------------------------------

/// Process-wide registry of cdylib-hosted CRDT replicas, keyed by `replica_id`.
///
/// The map lock protects membership only. Each replica has its own lock so an
/// expensive operation for one document never serializes unrelated document
/// replicas behind the process-wide registry.
type SharedReplica = Arc<Mutex<ReplicaState>>;
static REPLICA_REGISTRY: OnceLock<Mutex<HashMap<u64, SharedReplica>>> = OnceLock::new();

fn replica_registry() -> &'static Mutex<HashMap<u64, SharedReplica>> {
    REPLICA_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn replica_for(replica_id: u64) -> Option<SharedReplica> {
    replica_registry().lock().get(&replica_id).cloned()
}

/// Drop every cdylib-hosted replica before a native generation is unloaded.
///
/// Editor adapters normally close replicas individually. The generation
/// handoff calls this as a defensive final fence so a missed adapter reference
/// cannot keep writable CRDT state alive in the retired library.
pub fn close_all_replicas_for_reload() -> usize {
    let mut registry = replica_registry().lock();
    let count = registry.len();
    let replicas = registry
        .drain()
        .map(|(_, replica)| replica)
        .collect::<Vec<_>>();
    drop(registry);
    // Quiesce any operation which already cloned an entry before returning to
    // the native-generation handoff.
    for replica in replicas {
        drop(replica.lock());
    }
    count
}

/// Leak `bytes` to the C caller (freed with [`agent_doc_free_state`]); writes the
/// length to `out_len` when non-null.
fn leak_state(bytes: Vec<u8>, out_len: *mut usize) -> *mut u8 {
    let len = bytes.len();
    let mut boxed = bytes.into_boxed_slice();
    let ptr = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    if !out_len.is_null() {
        unsafe { *out_len = len };
    }
    ptr
}

/// The null byte-buffer result: null pointer with `*out_len = 0`.
fn null_state(out_len: *mut usize) -> *mut u8 {
    if !out_len.is_null() {
        unsafe { *out_len = 0 };
    }
    ptr::null_mut()
}

/// Sentinel returned by a replica FFI call that panicked. This cdylib is loaded
/// into the host IDE process, so an uncaught panic would `abort()` the whole
/// editor (observed 2026-07-09: a SIGABRT from `agent_doc_replica_apply_local`
/// killed IntelliJ IDEA). Every replica `extern "C"` export wraps its body in
/// [`ffi_guard`] so a Rust panic degrades to this benign error — the editor
/// plugin re-seeds the replica on failure — instead of crashing the host.
/// Requires `panic = "unwind"` (the `release` profile no longer forces abort).
const ERR_FFI_PANIC: i32 = -99;
/// `agent_doc_replica_apply_update` refused an update encoded against a
/// different CRDT history (`#replicapositiondrift`).
const ERR_DIVERGENT_HISTORY: i32 = -4;

/// Run `$body` and return its value, or `$fallback` if it panicked, logging the
/// panic payload to stderr first (per the "never swallow errors silently" rule).
/// Mandatory at every `extern "C"` boundary: an uncaught panic unwinding into the
/// JVM, or aborting under `panic = abort`, is fatal to the host IDE process.
macro_rules! ffi_guard {
    ($fallback:expr, $body:expr) => {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| $body)) {
            Ok(v) => v,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&'static str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("<non-string panic>");
                eprintln!("agent-doc FFI panic caught (degrading to fallback): {msg}");
                $fallback
            }
        }
    };
}

/// Plan captured editor splices against a newer canonical cut. Returns JSON
/// splices or an explicit error; never falls back to a whole-buffer overwrite.
///
/// `edits_json` is a captured batch, or (GH #326 phase 5c) the optional
/// `registration` input: `{"registration": {"buffer": ...}}` asks native to
/// shape the one splice from `base` (the settled shadow) to that buffer itself
/// (see [`agent_doc_merge::captured_splice_request`]).
///
/// # Safety
/// All arguments must point to valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_rebase_captured_splices(
    base: *const c_char,
    canonical: *const c_char,
    edits_json: *const c_char,
) -> FfiPatchResult {
    if base.is_null() || canonical.is_null() || edits_json.is_null() {
        return ffi_patch_err("null captured splice argument");
    }
    ffi_guard!(
        ffi_patch_err("captured splice planner panicked"),
        ffi_patch_from_result((|| {
            let base = unsafe { CStr::from_ptr(base) }.to_str()?;
            let canonical = unsafe { CStr::from_ptr(canonical) }.to_str()?;
            let edits_json = unsafe { CStr::from_ptr(edits_json) }.to_str()?;
            let request =
                agent_doc_merge::captured_splice_request::CapturedSpliceRequest::parse(edits_json)?;
            Ok(serde_json::to_string(
                &agent_doc_merge::captured_splice_request::rebased(base, canonical, &request)?,
            )?)
        })())
    )
}

/// `#ambiguousholdforever`: answer `"true"` when `canonical` already carries every
/// captured editor change from `base` (see
/// [`agent_doc_merge::captured_splice::canonical_contains_captured`]), `"false"`
/// otherwise, or an explicit error. Registration-only proof; never a write.
///
/// `edits_json` is a captured batch, or (GH #326 phase 5c) the optional
/// `registration` input: `{"registration": {"buffer": ..., "operatorText": true}}`
/// asks native to compare operator text only and shape the one splice from
/// `base` (the settled shadow) to that buffer itself.
///
/// # Safety
/// All arguments must point to valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_captured_splices_contained(
    base: *const c_char,
    canonical: *const c_char,
    edits_json: *const c_char,
) -> FfiPatchResult {
    if base.is_null() || canonical.is_null() || edits_json.is_null() {
        return ffi_patch_err("null captured splice argument");
    }
    ffi_guard!(
        ffi_patch_err("captured splice containment proof panicked"),
        ffi_patch_from_result((|| {
            let base = unsafe { CStr::from_ptr(base) }.to_str()?;
            let canonical = unsafe { CStr::from_ptr(canonical) }.to_str()?;
            let edits_json = unsafe { CStr::from_ptr(edits_json) }.to_str()?;
            let request =
                agent_doc_merge::captured_splice_request::CapturedSpliceRequest::parse(edits_json)?;
            Ok(
                agent_doc_merge::captured_splice_request::contained(base, canonical, &request)?
                    .to_string(),
            )
        })())
    )
}

/// Open (or reset) the cdylib-hosted CRDT replica `replica_id`, optionally
/// bootstrapping it from a previously encoded state (`init_state` / `init_len`;
/// pass null / 0 for a fresh empty replica). `replica_id` is also the yrs client
/// id, so distinct live replicas MUST use distinct ids.
///
/// Returns 0 on success, -2 on an invalid init state.
///
/// # Safety
/// If `init_state` is non-null, `init_len` bytes must be readable from it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_open(
    replica_id: u64,
    init_state: *const u8,
    init_len: usize,
) -> i32 {
    ffi_guard!(ERR_FFI_PANIC, {
        let replica = if init_state.is_null() || init_len == 0 {
            ReplicaState::new(replica_id)
        } else {
            let bytes = unsafe { std::slice::from_raw_parts(init_state, init_len) };
            match ReplicaState::from_encoded(replica_id, bytes) {
                Ok(r) => r,
                Err(_) => return -2,
            }
        };
        {
            replica_registry()
                .lock()
                .insert(replica_id, Arc::new(Mutex::new(replica)));
            0
        }
    })
}

/// Apply a local edit to replica `replica_id` (the editor forwarding a local
/// `Document` delta): delete `delete_len` chars at `offset`, then insert
/// `insert`. Returns 0 ok, -2 bad UTF-8, -3 replica not open.
///
/// # Safety
/// `insert` must be a valid NUL-terminated UTF-8 string (may be empty), or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_apply_local(
    replica_id: u64,
    offset: u32,
    delete_len: u32,
    insert: *const c_char,
) -> i32 {
    ffi_guard!(ERR_FFI_PANIC, {
        let insert_str = if insert.is_null() {
            ""
        } else {
            match unsafe { CStr::from_ptr(insert) }.to_str() {
                Ok(s) => s,
                Err(_) => return -2,
            }
        };
        {
            match replica_for(replica_id) {
                Some(replica) => {
                    replica
                        .lock()
                        .apply_local_edit(offset, delete_len, insert_str);
                    0
                }
                None => -3,
            }
        }
    })
}

/// The current text of replica `replica_id`, or null if not open.
/// Free with [`agent_doc_free_string`].
///
/// # Safety
/// Always safe to call (no pointer arguments). The returned pointer, when
/// non-null, must be freed exactly once with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_text(replica_id: u64) -> *mut c_char {
    ffi_guard!(ptr::null_mut(), {
        {
            match replica_for(replica_id) {
                Some(replica) => CString::new(replica.lock().text())
                    .unwrap_or_default()
                    .into_raw(),
                None => ptr::null_mut(),
            }
        }
    })
}

/// The encoded state vector of replica `replica_id` (the compact causal summary a
/// replica announces to a peer). Writes the length to `out_len`. Returns null
/// (with `*out_len = 0`) if not open. Free with [`agent_doc_free_state`].
///
/// # Safety
/// `out_len` must be a valid writable `usize` pointer, or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_state_vector(
    replica_id: u64,
    out_len: *mut usize,
) -> *mut u8 {
    ffi_guard!(null_state(out_len), {
        {
            match replica_for(replica_id) {
                Some(replica) => leak_state(replica.lock().state_vector(), out_len),
                None => null_state(out_len),
            }
        }
    })
}

/// The incremental update replica `replica_id` should send a peer whose state
/// vector is `their_sv` — only the ops that peer is missing (a delta, not a
/// snapshot). Writes length to `out_len`. Returns null on not-open / bad-sv.
/// Free with [`agent_doc_free_state`].
///
/// # Safety
/// `their_sv` must point to `their_sv_len` readable bytes; `out_len` writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_diff(
    replica_id: u64,
    their_sv: *const u8,
    their_sv_len: usize,
    out_len: *mut usize,
) -> *mut u8 {
    ffi_guard!(null_state(out_len), {
        if their_sv.is_null() {
            return null_state(out_len);
        }
        let sv = unsafe { std::slice::from_raw_parts(their_sv, their_sv_len) };
        {
            match replica_for(replica_id) {
                Some(replica) => match replica.lock().diff(sv) {
                    Ok(update) => leak_state(update, out_len),
                    Err(_) => null_state(out_len),
                },
                None => null_state(out_len),
            }
        }
    })
}

/// Apply a remote update to replica `replica_id` (the editor applying a peer's
/// ops — idempotent and causal-buffered). Returns 0 ok, -2 bad
/// update bytes, -3 replica not open, -4 refused because the update was encoded
/// against a different CRDT history (`#replicapositiondrift`).
///
/// The -4 refusal is the replica-side guard against a misplaced apply: an
/// update that restates an op id this replica stores with a different
/// character or origin comes from a history that reuses its ids (a controller
/// epoch rebuilt from text), and applying it would tombstone and anchor onto
/// unrelated characters. Nothing is applied; the editor must re-register the
/// replica from its visible buffer.
///
/// # Safety
/// `update` must point to `update_len` readable bytes, or be null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_apply_update(
    replica_id: u64,
    update: *const u8,
    update_len: usize,
) -> i32 {
    ffi_guard!(ERR_FFI_PANIC, {
        if update.is_null() {
            return -2;
        }
        let bytes = unsafe { std::slice::from_raw_parts(update, update_len) };
        {
            match replica_for(replica_id) {
                Some(replica) => match replica.lock().apply_update_verified(bytes) {
                    Ok(()) => 0,
                    Err(error) if error.is::<DivergentHistory>() => ERR_DIVERGENT_HISTORY,
                    Err(_) => -2,
                },
                None => -3,
            }
        }
    })
}

/// The full encoded state of replica `replica_id` (a durable checkpoint, or the
/// snapshot a peer needs on first contact). Writes length to `out_len`. Returns
/// null if not open. Free with [`agent_doc_free_state`].
///
/// # Safety
/// `out_len` must be writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_encode_state(
    replica_id: u64,
    out_len: *mut usize,
) -> *mut u8 {
    ffi_guard!(null_state(out_len), {
        {
            match replica_for(replica_id) {
                Some(replica) => leak_state(replica.lock().encode_state(), out_len),
                None => null_state(out_len),
            }
        }
    })
}

/// Close (drop) replica `replica_id`. Returns 0 if it was open, -3 if it was
/// not open.
///
/// # Safety
/// Always safe to call (no pointer arguments).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_close(replica_id: u64) -> i32 {
    ffi_guard!(ERR_FFI_PANIC, {
        {
            let removed = replica_registry().lock().remove(&replica_id);
            if let Some(replica) = removed {
                // An operation which resolved membership immediately before the
                // close must finish before close reports success.
                drop(replica.lock());
                0
            } else {
                -3
            }
        }
    })
}

/// Persist replica `replica_id` to a local file for crash safety (`#crdtauth4`,
/// disk demotion / plan phase 6). Each FFI node writes its OWN replica's encoded
/// state through this so a plugin/IDE crash mid-lag does not lose un-synced ops.
///
/// The file is a **write-through durable recovery projection only** — it is read
/// back by [`agent_doc_replica_recover`] on restart, never the coordination
/// medium. The write is atomic (temp file + rename) so a crash mid-write cannot
/// truncate the projection.
///
/// Returns 0 on success, -2 on a bad path / IO error, -3 if the
/// replica is not open.
///
/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_persist(replica_id: u64, path: *const c_char) -> i32 {
    ffi_guard!(ERR_FFI_PANIC, {
        if path.is_null() {
            return -2;
        }
        let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
            Ok(s) => s,
            Err(_) => return -2,
        };
        let state = {
            match replica_for(replica_id) {
                Some(replica) => replica.lock().encode_state(),
                None => return -3,
            }
        };
        match atomic_write_bytes(std::path::Path::new(path_str), &state) {
            Ok(()) => 0,
            Err(_) => -2,
        }
    })
}

/// Recover (open) replica `replica_id` from a local durable recovery projection
/// written by [`agent_doc_replica_persist`] (`#crdtauth4`, disk demotion / plan
/// phase 6). On restart the node rebuilds its in-memory replica from disk; live
/// peers re-sync any newer ops via the normal state-vector exchange afterward, so
/// the recovered projection is a starting point, not authority.
///
/// Returns 0 on success, -2 on a bad path / IO / decode error.
///
/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_replica_recover(replica_id: u64, path: *const c_char) -> i32 {
    ffi_guard!(ERR_FFI_PANIC, {
        if path.is_null() {
            return -2;
        }
        let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
            Ok(s) => s,
            Err(_) => return -2,
        };
        let bytes = match std::fs::read(path_str) {
            Ok(b) => b,
            Err(_) => return -2,
        };
        let replica = match ReplicaState::from_encoded(replica_id, &bytes) {
            Ok(r) => r,
            Err(_) => return -2,
        };
        {
            replica_registry()
                .lock()
                .insert(replica_id, Arc::new(Mutex::new(replica)));
            0
        }
    })
}

/// Atomically write `bytes` to `path` (sibling temp file + rename) so a crash
/// mid-write cannot truncate a recovery projection.
fn atomic_write_bytes(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let tmp_path = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => path.with_extension(format!("{ext}.tmp.{pid}")),
        None => path.with_extension(format!("tmp.{pid}")),
    };
    {
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Text-based CRDT 3-way merge. Simpler interface than [`agent_doc_crdt_merge`].
///
/// All three parameters are plain UTF-8 text (not CRDT state bytes).
/// Returns the conflict-free merged text. On any error, falls back to `ours`.
///
/// Intended for editor plugin use (replaces `git merge-file` in `PromptPoller`).
///
/// # Safety
///
/// `base`, `ours`, and `theirs` must be valid, NUL-terminated UTF-8.
/// The caller must free the returned pointer with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_merge_crdt(
    base: *const c_char,
    ours: *const c_char,
    theirs: *const c_char,
) -> *mut c_char {
    let base_str = match unsafe { CStr::from_ptr(base) }.to_str() {
        Ok(s) => s,
        Err(_) => return CString::new("").unwrap_or_default().into_raw(),
    };
    let ours_str = match unsafe { CStr::from_ptr(ours) }.to_str() {
        Ok(s) => s,
        Err(_) => return CString::new("").unwrap_or_default().into_raw(),
    };
    let theirs_str = match unsafe { CStr::from_ptr(theirs) }.to_str() {
        Ok(s) => s,
        Err(_) => return CString::new("").unwrap_or_default().into_raw(),
    };

    // Encode base text as CRDT state for proper 3-way merge
    let base_doc = crdt::CrdtDoc::from_text(base_str);
    let base_state = base_doc.encode_state();

    let merged = crdt::merge_by_component(Some(&base_state), ours_str, theirs_str)
        .unwrap_or_else(|_| ours_str.to_string());
    CString::new(merged).unwrap_or_default().into_raw()
}

/// Reconcile the operator's live buffer with the agent's version of the same
/// document (`#editorauth4`): the merge proved in
/// `formal/authority_ladder/ConflictReconciliation.lean`, implemented in
/// [`agent_doc_merge::conflict_reconcile::reconcile`].
///
/// Same-point appends put the agent's text first and keep the operator's
/// cursor at the end of their own text; independent edits both apply; an
/// overlapping edit is surfaced in the buffer as a compact conflict (inline
/// CriticMarkup or a minimal block), never dropped.
///
/// `cursor_utf16` is the operator's caret in UTF-16 code units (the offset
/// unit of both JetBrains and VS Code), or negative for none. Returns JSON:
/// `{"ok":true,"text":…,"cursor_utf16":N|null,"conflicts":N}` or
/// `{"ok":false,"error":"marker_syntax_in_input"|"cursor_out_of_bounds"|"invalid_utf8"|"line_anchor_lost"}`.
/// On `ok:false` the caller keeps the operator's buffer unchanged.
///
/// `#jetbrainscleanregistrati`: the reconcile diffs by character with no line
/// anchoring, so a conflict-free answer can re-anchor one side's change onto
/// the other side's new text (an operator who deleted `- ~~do [#tdc]~~` and
/// typed `- do [#sdkexamples]` while the agent closed `- do [#sdkdocs]` got
/// `- do [#sdkexamples] (closed)`, zero conflicts). A conflict-free answer is
/// therefore returned only when it keeps whole-line anchoring
/// ([`agent_doc_merge::captured_splice::clean_merge_keeps_line_anchors`]);
/// otherwise the result is `{"ok":false,"error":"line_anchor_lost"}`. Plugins
/// that predate the fix call this first for a registration merge and fall back
/// to the captured-splice rebase on `ok:false`, so this also closes the hole
/// for them while the native library is newer than the plugin.
///
/// # Safety
///
/// `base`, `yours`, and `agent` must be valid, NUL-terminated strings. The
/// caller must free the returned pointer with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reconcile_text(
    base: *const c_char,
    yours: *const c_char,
    agent: *const c_char,
    cursor_utf16: i64,
) -> *mut c_char {
    let json = (|| {
        let read = |p: *const c_char| unsafe { CStr::from_ptr(p) }.to_str().ok();
        let (Some(base), Some(yours), Some(agent)) = (read(base), read(yours), read(agent)) else {
            return serde_json::json!({"ok": false, "error": "invalid_utf8"});
        };
        let cursor = if cursor_utf16 < 0 {
            None
        } else {
            match utf16_to_byte_offset(yours, cursor_utf16 as usize) {
                Some(byte) => Some(byte),
                None => return serde_json::json!({"ok": false, "error": "cursor_out_of_bounds"}),
            }
        };
        match agent_doc_merge::conflict_reconcile::reconcile(base, yours, agent, cursor) {
            Ok(out)
                if out.conflicts == 0
                    && !agent_doc_merge::captured_splice::clean_merge_keeps_line_anchors(
                        base, yours, agent, &out.text,
                    ) =>
            {
                serde_json::json!({"ok": false, "error": "line_anchor_lost"})
            }
            Ok(out) => serde_json::json!({
                "ok": true,
                "cursor_utf16": out.cursor.map(|c| out.text[..c].encode_utf16().count()),
                "text": out.text,
                "conflicts": out.conflicts,
            }),
            Err(agent_doc_merge::conflict_reconcile::ReconcileError::MarkerSyntaxInInput) => {
                serde_json::json!({"ok": false, "error": "marker_syntax_in_input"})
            }
            Err(agent_doc_merge::conflict_reconcile::ReconcileError::CursorOutOfBounds) => {
                serde_json::json!({"ok": false, "error": "cursor_out_of_bounds"})
            }
        }
    })();
    CString::new(json.to_string())
        .unwrap_or_default()
        .into_raw()
}

/// Byte offset of a UTF-16 offset into `text`; `None` past the end or inside a
/// surrogate pair.
fn utf16_to_byte_offset(text: &str, utf16: usize) -> Option<usize> {
    let mut units = 0usize;
    for (byte, ch) in text.char_indices() {
        if units == utf16 {
            return Some(byte);
        }
        units += ch.len_utf16();
        if units > utf16 {
            return None;
        }
    }
    (units == utf16).then_some(text.len())
}

/// Reposition boundary marker to end of exchange component.
///
/// Removes all existing boundary markers from the document, strips transient
/// heading-level ` (HEAD)` suffixes, and inserts a single fresh boundary at the
/// end of the exchange component. Returns the document unchanged if no exchange
/// component exists.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reposition_boundary_to_end(
    doc: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };

    let result = template::reposition_boundary_to_end_clean(doc_str);
    ffi_patch_from_result(normalize_editor_visible_result(result))
}

/// Reposition boundary marker to end of exchange component using an explicit ID.
///
/// This is used by post-commit editor refresh so the live buffer can be
/// normalized back to the exact boundary marker already committed in `HEAD`
/// rather than generating a fresh boundary-only local diff.
///
/// # Safety
///
/// `doc` and `boundary_id` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reposition_boundary_to_end_with_id(
    doc: *const c_char,
    boundary_id: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    let boundary_id_str = match unsafe { CStr::from_ptr(boundary_id) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid boundary_id UTF-8: {e}")),
    };

    let result = template::reposition_boundary_to_end_clean_with_id(doc_str, Some(boundary_id_str));
    ffi_patch_from_result(normalize_editor_visible_result(result))
}

/// Reposition boundary marker to end of exchange, preserving `(HEAD)` markers.
///
/// Used for post-commit working-tree cleanup where `(HEAD)` annotations should
/// remain visible to the user. The committed blob and snapshot use the `_clean`
/// variant; the working tree and editor buffer use this variant.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reposition_boundary_to_end_preserve_head(
    doc: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };

    let result = template::reposition_boundary_to_end_preserve_head(doc_str);
    ffi_patch_from_result(normalize_editor_visible_result(result))
}

/// Reposition boundary using an explicit ID, preserving `(HEAD)` markers.
///
/// # Safety
///
/// `doc` and `boundary_id` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reposition_boundary_to_end_preserve_head_with_id(
    doc: *const c_char,
    boundary_id: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    let boundary_id_str = match unsafe { CStr::from_ptr(boundary_id) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid boundary_id UTF-8: {e}")),
    };

    let result =
        template::reposition_boundary_to_end_preserve_head_with_id(doc_str, Some(boundary_id_str));
    ffi_patch_from_result(normalize_editor_visible_result(result))
}

/// Apply a patch to a document component.
///
/// `mode` must be one of: `"replace"`, `"append"`, `"prepend"`.
///
/// # Safety
///
/// All string pointers must be valid, NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_apply_patch(
    doc: *const c_char,
    component_name: *const c_char,
    content: *const c_char,
    mode: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    let name = match unsafe { CStr::from_ptr(component_name) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid component name UTF-8: {e}")),
    };
    let patch_content = match unsafe { CStr::from_ptr(content) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid content UTF-8: {e}")),
    };
    let mode_str = match unsafe { CStr::from_ptr(mode) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid mode UTF-8: {e}")),
    };

    // Build a patch block and apply it
    let patch = template::PatchBlock::new(name, patch_content);

    // Use mode overrides to force the specified mode
    let mut overrides = HashMap::new();
    overrides.insert(name.to_string(), mode_str.to_string());

    // Editor FFI applies to in-memory content with explicit overrides — no
    // backing file, so summary is None and component/max_lines configs are empty.
    ffi_patch_from_result(
        template::apply_patches_with_overrides_pure(
            doc_str,
            &[patch],
            "",
            None,
            &HashMap::new(),
            &HashMap::new(),
            &overrides,
        )
        .and_then(normalize_editor_visible_result),
    )
}

/// Apply a component patch with cursor-aware ordering for append mode.
///
/// When `mode` is `"append"` and `caret_offset >= 0`, the content is inserted
/// at the line boundary before the caret position (if the caret is inside the
/// component). This ensures agent responses appear above where the user is typing.
///
/// Pass `caret_offset = -1` for normal behavior (identical to `agent_doc_apply_patch`).
///
/// # Safety
///
/// All pointers must be valid, non-null, NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_apply_patch_with_caret(
    doc: *const c_char,
    component_name: *const c_char,
    content: *const c_char,
    mode: *const c_char,
    caret_offset: i32,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    let name = match unsafe { CStr::from_ptr(component_name) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid component name UTF-8: {e}")),
    };
    let patch_content = match unsafe { CStr::from_ptr(content) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid content UTF-8: {e}")),
    };
    let mode_str = match unsafe { CStr::from_ptr(mode) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid mode UTF-8: {e}")),
    };

    // If append mode with a valid caret, use cursor-aware insertion
    if mode_str == "append" && caret_offset >= 0 {
        let components = match element::parse(doc_str) {
            Ok(c) => c,
            Err(e) => return ffi_patch_err(&format!("{e}")),
        };
        if let Some(comp) = components.iter().find(|c| c.name == name) {
            let result =
                comp.append_with_caret(doc_str, patch_content, Some(caret_offset as usize));
            return ffi_patch_from_result(normalize_editor_visible_result(result));
        }
    }

    // Fall back to normal apply_patch behavior
    let patch = template::PatchBlock::new(name, patch_content);
    let mut overrides = HashMap::new();
    overrides.insert(name.to_string(), mode_str.to_string());
    ffi_patch_from_result(
        template::apply_patches_with_overrides_pure(
            doc_str,
            &[patch],
            "",
            None,
            &HashMap::new(),
            &HashMap::new(),
            &overrides,
        )
        .and_then(normalize_editor_visible_result),
    )
}

/// Apply a component patch using a boundary marker for insertion point.
///
/// When `mode` is `"append"` and `boundary_id` is provided, the content is
/// inserted at the boundary marker position (replacing the marker). This ensures
/// agent responses appear after the prompt that triggered them, even if the user
/// has typed new text below.
///
/// Falls back to normal patch application if the boundary is not found.
///
/// # Safety
///
/// All pointers must be valid, non-null, NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_apply_patch_with_boundary(
    doc: *const c_char,
    component_name: *const c_char,
    content: *const c_char,
    mode: *const c_char,
    boundary_id: *const c_char,
) -> FfiPatchResult {
    let doc_str = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid doc UTF-8: {e}")),
    };
    let name = match unsafe { CStr::from_ptr(component_name) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid component name UTF-8: {e}")),
    };
    let patch_content = match unsafe { CStr::from_ptr(content) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid content UTF-8: {e}")),
    };
    let mode_str = match unsafe { CStr::from_ptr(mode) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid mode UTF-8: {e}")),
    };
    let bid = match unsafe { CStr::from_ptr(boundary_id) }.to_str() {
        Ok(s) => s,
        Err(e) => return ffi_patch_err(&format!("invalid boundary_id UTF-8: {e}")),
    };

    // Use boundary-aware insertion for append mode
    if mode_str == "append" && !bid.is_empty() {
        let components = match element::parse(doc_str) {
            Ok(c) => c,
            Err(e) => return ffi_patch_err(&format!("{e}")),
        };
        if let Some(comp) = components.iter().find(|c| c.name == name) {
            let result = comp.append_with_boundary(doc_str, patch_content, bid);
            let result = if name == "exchange" {
                template::annotate_exchange_headings_against_baseline(&result, doc_str)
            } else {
                result
            };
            return ffi_patch_from_result(normalize_editor_visible_result(result));
        }
    }

    // Fall back to normal apply_patch behavior
    let patch = template::PatchBlock::new(name, patch_content);
    let mut overrides = HashMap::new();
    overrides.insert(name.to_string(), mode_str.to_string());
    ffi_patch_from_result(
        template::apply_patches_with_overrides_pure(
            doc_str,
            &[patch],
            "",
            None,
            &HashMap::new(),
            &HashMap::new(),
            &overrides,
        )
        .and_then(normalize_editor_visible_result),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};

    fn visual_tokens_json(doc: &str) -> Vec<serde_json::Value> {
        let input = CString::new(doc).unwrap();
        let ptr = unsafe { agent_doc_visual_tokens_json(input.as_ptr()) };
        assert!(!ptr.is_null());
        let tokens = serde_json::from_slice(unsafe { CStr::from_ptr(ptr) }.to_bytes()).unwrap();
        unsafe { agent_doc_free_string(ptr) };
        tokens
    }

    #[test]
    fn closing_tag_context_matches_nested_and_adjacent_openers() {
        let doc = concat!(
            "😀\r\n",
            "<!-- agent:run id=outer -->\r\n",
            "<!-- agent:run id=\"inner queue\" -->\n",
            "<!-- /agent:run -->\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:queue id=next-->\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let tokens = visual_tokens_json(doc);
        let closes: Vec<_> = tokens
            .iter()
            .filter(|token| token["kind"] == "component_close")
            .collect();
        let expected = [
            "agent:run id=\"inner queue\"",
            "agent:run id=\"outer\"",
            "agent:queue id=\"next\"",
            "agent:exchange (line 8)",
        ];
        assert_eq!(closes.len(), expected.len());
        for ((token, context), (start, _)) in closes
            .into_iter()
            .zip(expected)
            .zip(doc.match_indices("<!-- /agent:"))
        {
            let end = start + doc[start..].find("-->").unwrap() + 3;
            assert_eq!(token["opening_context"], context);
            assert_eq!(token["start"], doc[..start].encode_utf16().count());
            assert_eq!(token["end"], doc[..end].encode_utf16().count());
        }
    }

    #[test]
    fn closing_tag_context_excludes_literals_and_malformed_pairs() {
        let tokens = visual_tokens_json(concat!(
            "```md\n<!-- agent:run id=code -->\n<!-- /agent:run -->\n```\n",
            "> <!-- agent:run id=quote -->\n> <!-- /agent:run -->\n\n",
            "<!-- agent:run id=real -->\n<!-- /agent:run -->\n",
        ));
        let contexts: Vec<_> = tokens
            .iter()
            .filter_map(|token| token["opening_context"].as_str())
            .collect();
        assert_eq!(contexts, ["agent:run id=\"real\""]);

        for doc in [
            "<!-- /agent:run -->",
            "<!-- agent:run id=bogus -->\n<!-- /agent:queue -->",
        ] {
            let tokens = visual_tokens_json(doc);
            assert!(
                tokens
                    .iter()
                    .any(|token| token["kind"] == "component_close")
            );
            assert!(
                tokens
                    .iter()
                    .all(|token| token.get("opening_context").is_none())
            );
        }
    }

    fn reconcile_json(base: &str, yours: &str, agent: &str, cursor: i64) -> serde_json::Value {
        let (b, y, a) = (
            CString::new(base).unwrap(),
            CString::new(yours).unwrap(),
            CString::new(agent).unwrap(),
        );
        let ptr = unsafe { agent_doc_reconcile_text(b.as_ptr(), y.as_ptr(), a.as_ptr(), cursor) };
        let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(ptr) };
        serde_json::from_str(&json).unwrap()
    }

    fn frontmatter_agent(doc: &str) -> Result<String, String> {
        let c_doc = CString::new(doc).unwrap();
        let result = unsafe { agent_doc_frontmatter_agent(c_doc.as_ptr()) };
        let read = |ptr: *mut c_char| unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        let outcome = if result.error.is_null() {
            Ok(read(result.text))
        } else {
            Err(read(result.error))
        };
        unsafe {
            agent_doc_free_string(result.text);
            agent_doc_free_string(result.error);
        }
        outcome
    }

    #[test]
    fn frontmatter_agent_reads_the_visible_declared_agent() {
        // The 2026-10-27 lazily.md frontmatter shape (`#restartagentharness`).
        let doc = "---\nagent_doc_session: d818612d\nresume:\n  claude: 62d9849d\nagent: grok\nclaude_model: opus\n---\nBody\n";
        assert_eq!(frontmatter_agent(doc).as_deref(), Ok("grok"));
        assert_eq!(
            frontmatter_agent("---\nagent: \"codex\" # switched\n---\n").as_deref(),
            Ok("codex")
        );
        assert_eq!(
            frontmatter_agent("---\nagent_doc_session: abc\n---\nBody\n").as_deref(),
            Ok("")
        );
        assert_eq!(frontmatter_agent("no frontmatter\n").as_deref(), Ok(""));
        assert!(frontmatter_agent("---\nagent: [unclosed\n---\n").is_err());
    }

    #[test]
    fn reconcile_text_ffi_reports_utf16_cursor_and_conflicts() {
        // "😀" is two UTF-16 units: the caret after "😀 note" is 7 units in.
        let out = reconcile_json("😀\n", "😀 note\n", "😀\nreply\n", 7);
        assert_eq!(out["ok"], true);
        assert_eq!(out["text"], "😀 note\nreply\n");
        assert_eq!(out["cursor_utf16"], 7);
        assert_eq!(out["conflicts"], 0);

        let out = reconcile_json("a lazy b\n", "a quick b\n", "a slow b\n", -1);
        assert_eq!(out["text"], "a {~~quick~>slow~~} b\n");
        assert_eq!(out["conflicts"], 1);
        assert!(out["cursor_utf16"].is_null());

        // Inside the surrogate pair: refused, never guessed.
        let out = reconcile_json("😀\n", "😀\n", "😀\n", 1);
        assert_eq!(out["ok"], false);
        assert_eq!(out["error"], "cursor_out_of_bounds");
    }

    /// `#jetbrainscleanregistrati`: a conflict-free char-level merge that
    /// re-anchors the agent's close onto a line the operator typed is refused
    /// over FFI, so a plugin that still asks this first for its registration
    /// merge falls back to the captured-splice rebase instead of adopting
    /// `- do [#sdkexamples] (closed)`.
    #[test]
    fn reconcile_text_ffi_refuses_a_clean_merge_that_reanchors_across_lines() {
        let base =
            "<!-- agent:queue -->\n- ~~do [#tdc]~~\n- do [#sdkdocs]\n<!-- /agent:queue -->\n";
        let yours = base.replace(
            "- ~~do [#tdc]~~\n- do [#sdkdocs]\n",
            "- do [#sdkdocs]\n- review [#retryloop]\n- do [#sdkexamples]\n",
        );
        let agent = base.replace("- do [#sdkdocs]\n", "- do [#sdkdocs] (closed)\n");
        let out = reconcile_json(base, &yours, &agent, -1);
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["error"], "line_anchor_lost");

        // Control: whole-line independent edits stay a clean merge.
        let yours = base.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:queue -->\n- do [#new]\n",
        );
        let out = reconcile_json(base, &yours, &agent, -1);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(
            out["text"],
            yours.replace("- do [#sdkdocs]\n", "- do [#sdkdocs] (closed)\n")
        );
        assert_eq!(out["conflicts"], 0);
    }

    #[test]
    fn apply_patch_append_preserves_leading_code_fence_after_prompt_fence() {
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ show fenced prompt\n",
            "```\n",
            "prompt body\n",
            "```\n",
            "<!-- /agent:exchange -->\n",
        );
        let c_doc = CString::new(doc).unwrap();
        let c_name = CString::new("exchange").unwrap();
        let c_content = CString::new("```\nresponse body\n```\n").unwrap();
        let c_mode = CString::new("append").unwrap();

        let result = unsafe {
            agent_doc_apply_patch(
                c_doc.as_ptr(),
                c_name.as_ptr(),
                c_content.as_ptr(),
                c_mode.as_ptr(),
            )
        };

        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert_eq!(
            text.matches("```").count(),
            4,
            "native IPC append must keep prompt and response fences:\n{text}"
        );
        assert!(
            text.contains("```\n```\nresponse body\n```"),
            "native IPC append stripped the response opening fence:\n{text}"
        );
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn replica_ffi_round_trip_converges_via_state_vector_exchange() {
        use std::ffi::CString;

        let a: u64 = 0xA11CE;
        let b: u64 = 0xB0B;
        assert_eq!(unsafe { agent_doc_replica_open(a, std::ptr::null(), 0) }, 0);
        assert_eq!(unsafe { agent_doc_replica_open(b, std::ptr::null(), 0) }, 0);

        // Each replica forwards a local Document delta (concurrent, non-overlapping).
        let ins_a = CString::new("alpha").unwrap();
        let ins_b = CString::new("beta").unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(a, 0, 0, ins_a.as_ptr()) },
            0
        );
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(b, 0, 0, ins_b.as_ptr()) },
            0
        );

        // Exchange state vectors → deltas (only the missing ops), then apply.
        let mut b_sv_len: usize = 0;
        let b_sv = unsafe { agent_doc_replica_state_vector(b, &mut b_sv_len) };
        assert!(!b_sv.is_null());
        let mut a_to_b_len: usize = 0;
        let a_to_b = unsafe { agent_doc_replica_diff(a, b_sv, b_sv_len, &mut a_to_b_len) };
        assert!(!a_to_b.is_null());

        let mut a_sv_len: usize = 0;
        let a_sv = unsafe { agent_doc_replica_state_vector(a, &mut a_sv_len) };
        let mut b_to_a_len: usize = 0;
        let b_to_a = unsafe { agent_doc_replica_diff(b, a_sv, a_sv_len, &mut b_to_a_len) };

        assert_eq!(
            unsafe { agent_doc_replica_apply_update(b, a_to_b, a_to_b_len) },
            0
        );
        assert_eq!(
            unsafe { agent_doc_replica_apply_update(a, b_to_a, b_to_a_len) },
            0
        );

        let ta = unsafe { agent_doc_replica_text(a) };
        let tb = unsafe { agent_doc_replica_text(b) };
        let sa = unsafe { CStr::from_ptr(ta) }.to_str().unwrap().to_string();
        let sb = unsafe { CStr::from_ptr(tb) }.to_str().unwrap().to_string();
        assert_eq!(sa, sb, "replicas converge after FFI state-vector exchange");
        assert!(sa.contains("alpha") && sa.contains("beta"));

        // Re-applying a known update over the FFI is idempotent.
        assert_eq!(
            unsafe { agent_doc_replica_apply_update(b, a_to_b, a_to_b_len) },
            0
        );
        let tb2 = unsafe { agent_doc_replica_text(b) };
        let sb2 = unsafe { CStr::from_ptr(tb2) }.to_str().unwrap().to_string();
        assert_eq!(sb2, sb, "re-applying a known update via FFI is idempotent");

        unsafe {
            agent_doc_free_state(b_sv, b_sv_len);
            agent_doc_free_state(a_sv, a_sv_len);
            agent_doc_free_state(a_to_b, a_to_b_len);
            agent_doc_free_state(b_to_a, b_to_a_len);
            agent_doc_free_string(ta);
            agent_doc_free_string(tb);
            agent_doc_free_string(tb2);
        }

        assert_eq!(unsafe { agent_doc_replica_close(a) }, 0);
        assert_eq!(unsafe { agent_doc_replica_close(b) }, 0);
        // Closing an already-closed replica reports not-open.
        assert_eq!(unsafe { agent_doc_replica_close(a) }, -3);
    }

    #[test]
    fn replica_ffi_reports_unopened_replica() {
        let id: u64 = 0xDEAD_BEEF;
        let ins = std::ffi::CString::new("x").unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(id, 0, 0, ins.as_ptr()) },
            -3,
            "apply_local on an unopened replica reports not-open"
        );
        // A null update is rejected before the lookup.
        assert_eq!(
            unsafe { agent_doc_replica_apply_update(id, std::ptr::null(), 0) },
            -2
        );
        assert!(unsafe { agent_doc_replica_text(id) }.is_null());
        let mut len: usize = 123;
        assert!(unsafe { agent_doc_replica_state_vector(id, &mut len) }.is_null());
        assert_eq!(len, 0, "null byte result sets out_len to 0");
        assert_eq!(unsafe { agent_doc_replica_close(id) }, -3);
    }

    /// `#replicapositiondrift`: the editor-facing apply refuses a delivery
    /// encoded against a rebuilt canonical history (same canonical client id,
    /// different text) with its own code, leaving the replica untouched.
    #[test]
    fn replica_ffi_refuses_a_delivery_from_a_rebuilt_history() {
        let id: u64 = 0x5EED_0042;
        let epoch_a = ReplicaState::new(1);
        epoch_a.apply_local_edit(0, 0, "- do [#a]\n- do [#b]\n- do [#c]\n- do [#d]\n");
        let state = epoch_a.encode_state();
        assert_eq!(
            unsafe { agent_doc_replica_open(id, state.as_ptr(), state.len()) },
            0
        );
        let grow = std::ffi::CString::new("note\n").unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(id, 0, 0, grow.as_ptr()) },
            0
        );
        let before = unsafe { CStr::from_ptr(agent_doc_replica_text(id)) }
            .to_str()
            .unwrap()
            .to_string();

        let epoch_b = ReplicaState::new(1);
        epoch_b.apply_local_edit(0, 0, &before);
        let frontier = epoch_b.state_vector();
        let at = before.find("- do [#a]").unwrap() as u32;
        epoch_b.apply_local_edit(at, 9, "- ~~do [#a]~~");
        let delta = epoch_b.diff(&frontier).unwrap();

        assert_eq!(
            unsafe { agent_doc_replica_apply_update(id, delta.as_ptr(), delta.len()) },
            ERR_DIVERGENT_HISTORY
        );
        let after = unsafe { CStr::from_ptr(agent_doc_replica_text(id)) }
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(after, before, "a refused delivery applies nothing");
        assert_eq!(unsafe { agent_doc_replica_close(id) }, 0);
    }

    #[test]
    fn distinct_replica_locks_do_not_share_a_process_wide_critical_section() {
        use std::sync::mpsc;
        use std::time::Duration;

        let blocked_id: u64 = 0xD0C0_0001;
        let independent_id: u64 = 0xD0C0_0002;
        assert_eq!(
            unsafe { agent_doc_replica_open(blocked_id, std::ptr::null(), 0) },
            0
        );
        assert_eq!(
            unsafe { agent_doc_replica_open(independent_id, std::ptr::null(), 0) },
            0
        );

        let blocked = replica_for(blocked_id).expect("blocked replica exists");
        let blocked_guard = blocked.lock();
        let (sent, received) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let independent = replica_for(independent_id).expect("independent replica exists");
            let text = independent.lock().text();
            sent.send(text).expect("test receiver remains alive");
        });

        assert_eq!(
            received.recv_timeout(Duration::from_millis(250)).unwrap(),
            "",
            "locking one document replica must not block another replica",
        );
        drop(blocked_guard);
        worker.join().unwrap();
        assert_eq!(unsafe { agent_doc_replica_close(blocked_id) }, 0);
        assert_eq!(unsafe { agent_doc_replica_close(independent_id) }, 0);
    }

    #[test]
    fn replica_ffi_persist_then_recover_round_trips_disk_projection() {
        // Disk demotion (#crdtauth4): each FFI node persists its OWN replica to a
        // local recovery projection and recovers it on restart.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.yrs");
        let path_c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();

        let src: u64 = 0x5151;
        assert_eq!(
            unsafe { agent_doc_replica_open(src, std::ptr::null(), 0) },
            0
        );
        let ins = std::ffi::CString::new("crash-safe").unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(src, 0, 0, ins.as_ptr()) },
            0
        );
        // Persist the node's own replica.
        assert_eq!(
            unsafe { agent_doc_replica_persist(src, path_c.as_ptr()) },
            0,
            "persist writes the recovery projection"
        );
        assert!(path.exists());
        assert_eq!(unsafe { agent_doc_replica_close(src) }, 0);

        // Recover into a fresh replica id (a restarted node) from disk.
        let recovered: u64 = 0x5252;
        assert_eq!(
            unsafe { agent_doc_replica_recover(recovered, path_c.as_ptr()) },
            0,
            "recover rebuilds the in-memory replica from disk"
        );
        let t = unsafe { agent_doc_replica_text(recovered) };
        assert!(!t.is_null());
        let text = unsafe { CStr::from_ptr(t) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(t) };
        assert_eq!(text, "crash-safe");
        assert_eq!(unsafe { agent_doc_replica_close(recovered) }, 0);
    }

    #[test]
    fn replica_ffi_persist_recover_reject_bad_args() {
        let id: u64 = 0x6363;
        // persist on an unopened replica → not-open.
        let p = std::ffi::CString::new("/tmp/agent-doc-nope.yrs").unwrap();
        assert_eq!(unsafe { agent_doc_replica_persist(id, p.as_ptr()) }, -3);
        // null path → bad arg.
        assert_eq!(
            unsafe { agent_doc_replica_persist(id, std::ptr::null()) },
            -2
        );
        // recover from a missing file → bad arg / IO.
        let missing = std::ffi::CString::new("/nonexistent/dir/agent-doc-missing.yrs").unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_recover(id, missing.as_ptr()) },
            -2
        );
    }

    #[test]
    fn replica_ffi_apply_local_handles_multibyte_codepoint_offsets() {
        // Regression for the IDEA SIGABRT crash (2026-07-09): the editor forwards
        // CODEPOINT offsets through agent_doc_replica_apply_local. A byte-offset
        // interpretation slices `text[..1]` (mid-`あ`) and panics inside the host
        // IDE process. Codepoint offsets must index lazily's char-indexed CRDT.
        let id: u64 = 0xC0DE;
        assert_eq!(
            unsafe { agent_doc_replica_open(id, std::ptr::null(), 0) },
            0
        );
        let seed = std::ffi::CString::new("あb✓c").unwrap(); // 4 codepoints, 9 bytes
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(id, 0, 0, seed.as_ptr()) },
            0
        );
        // Insert at codepoint offset 1 (between あ and b) — byte 1 is mid-`あ`.
        let x = std::ffi::CString::new("X").unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(id, 1, 0, x.as_ptr()) },
            0
        );
        let t = unsafe { agent_doc_replica_text(id) };
        let text = unsafe { CStr::from_ptr(t) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(t) };
        assert_eq!(text, "あXb✓c");
        assert_eq!(unsafe { agent_doc_replica_close(id) }, 0);
    }

    #[test]
    fn ffi_guard_maps_a_panic_to_a_sentinel_instead_of_aborting() {
        // The shipped cdylib runs inside the host IDE process; before this guard
        // (plus the unwind release profile) a panic here aborted IntelliJ via
        // SIGABRT. The guard must catch ANY panic and return ERR_FFI_PANIC.
        let result: i32 = ffi_guard!(ERR_FFI_PANIC, panic!("simulated FFI panic"));
        assert_eq!(result, ERR_FFI_PANIC);
        // A non-panicking body returns its value unchanged.
        let ok: i32 = ffi_guard!(ERR_FFI_PANIC, 42);
        assert_eq!(ok, 42);
    }

    fn replica_text_utf8(replica_id: u64) -> String {
        let ptr = unsafe { agent_doc_replica_text(replica_id) };
        assert!(!ptr.is_null(), "replica {replica_id} must be open");
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .expect("replica projection must be valid UTF-8")
            .to_string();
        unsafe { agent_doc_free_string(ptr) };
        text
    }

    fn take_state(ptr: *mut u8, len: usize) -> Vec<u8> {
        assert!(!ptr.is_null());
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        unsafe { agent_doc_free_state(ptr, len) };
        bytes
    }

    fn non_ascii_document() -> impl proptest::strategy::Strategy<Value = Vec<String>> {
        use proptest::prelude::*;
        let piece = prop_oneof![
            "[a-zA-Z0-9 #*`-]{1,8}".prop_map(|s| s),
            Just("\u{2014}".to_string()),
            Just("\u{b7}".to_string()),
            Just("\u{2192}".to_string()),
            Just("\u{2013}".to_string()),
            Just("\u{25CF}".to_string()),
            Just("\u{276F} ".to_string()),
            Just("\u{1F600}".to_string()),
            Just("\u{3042}".to_string()),
            Just("\n".to_string()),
        ];
        proptest::collection::vec(piece, 1..40)
    }

    proptest::proptest! {
        /// GH #274: the editor-to-replica projection path is byte-exact UTF-8.
        /// Every local insert (codepoint offsets, as the plugin sends them) of
        /// text carrying em dashes, `·`, `→`, `●`, `❯`, emoji and CJK projects
        /// back unchanged, and a peer replica synced from it by delta projects
        /// the identical bytes. No `?` and no U+FFFD can appear that the input
        /// did not carry.
        #[test]
        fn replica_projection_round_trips_non_ascii_byte_exact(pieces in non_ascii_document()) {
            static NEXT_ID: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0x2740_0000);
            let source = NEXT_ID.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
            let peer = source + 1;
            assert_eq!(unsafe { agent_doc_replica_open(source, ptr::null(), 0) }, 0);
            assert_eq!(unsafe { agent_doc_replica_open(peer, ptr::null(), 0) }, 0);

            let mut expected = String::new();
            for piece in &pieces {
                let offset = expected.chars().count() as u32;
                let insert = CString::new(piece.as_str()).unwrap();
                proptest::prop_assert_eq!(
                    unsafe { agent_doc_replica_apply_local(source, offset, 0, insert.as_ptr()) },
                    0
                );
                expected.push_str(piece);
            }
            let projected = replica_text_utf8(source);
            proptest::prop_assert_eq!(projected.as_bytes(), expected.as_bytes());

            let mut sv_len = 0usize;
            let sv = take_state(
                unsafe { agent_doc_replica_state_vector(peer, &mut sv_len) },
                sv_len,
            );
            let mut diff_len = 0usize;
            let diff = take_state(
                unsafe { agent_doc_replica_diff(source, sv.as_ptr(), sv.len(), &mut diff_len) },
                diff_len,
            );
            proptest::prop_assert_eq!(
                unsafe { agent_doc_replica_apply_update(peer, diff.as_ptr(), diff.len()) },
                0
            );
            let peer_text = replica_text_utf8(peer);
            proptest::prop_assert_eq!(peer_text.as_bytes(), expected.as_bytes());

            unsafe {
                agent_doc_replica_close(source);
                agent_doc_replica_close(peer);
            }
        }
    }

    /// GH #274: a non-UTF-8 insert is refused (`-2`), never substituted.
    #[test]
    fn replica_apply_local_refuses_non_utf8_insert() {
        let id = 0x2741_0000;
        assert_eq!(unsafe { agent_doc_replica_open(id, ptr::null(), 0) }, 0);
        // `·` (U+00B7) as a Latin-1 byte: not UTF-8.
        let latin1 = CString::new(vec![b'a', 0xB7, b'b']).unwrap();
        assert_eq!(
            unsafe { agent_doc_replica_apply_local(id, 0, 0, latin1.as_ptr()) },
            -2
        );
        assert_eq!(replica_text_utf8(id), "");
        unsafe { agent_doc_replica_close(id) };
    }

    fn captured_splice_call(
        call: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> FfiPatchResult,
        base: &str,
        canonical: &str,
        request: &serde_json::Value,
    ) -> Result<String, String> {
        let (b, c, r) = (
            CString::new(base).unwrap(),
            CString::new(canonical).unwrap(),
            CString::new(request.to_string()).unwrap(),
        );
        let result = unsafe { call(b.as_ptr(), c.as_ptr(), r.as_ptr()) };
        let read = |ptr: *mut c_char| {
            (!ptr.is_null()).then(|| {
                let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
                unsafe { agent_doc_free_string(ptr) };
                text
            })
        };
        let (text, error) = (read(result.text), read(result.error));
        match (text, error) {
            (Some(text), None) => Ok(text),
            (None, Some(error)) => Err(error),
            other => panic!("captured splice result must be text xor error: {other:?}"),
        }
    }

    /// GH #326 phase 5c: both captured-splice symbols shape a `registration`
    /// request natively (operator-text normalization and the single splice),
    /// and still answer a plugin-shaped batch exactly as before.
    #[test]
    fn captured_splice_symbols_shape_a_registration_request() {
        let shadow = "## Re: x\n\nbody\n<!-- agent:boundary:ab12 -->\n- é\n";
        let buffer = "<!-- agent:boundary:ab12 -->\n## Re: x (HEAD)\n\nbody\n- é\n- typed 🌍\n";
        let canonical = "## Re: x\n\nbody\n<!-- agent:boundary:ab12 -->\n- é\n- typed 🌍\n";
        let folded = serde_json::json!({
            "registration": {"buffer": buffer, "operatorText": true}
        });
        assert_eq!(
            captured_splice_call(
                agent_doc_captured_splices_contained,
                shadow,
                canonical,
                &folded
            ),
            Ok("true".into())
        );
        // The same texts without normalization: the marker moves are edits
        // canonical never made.
        let raw = serde_json::json!({"registration": {"buffer": buffer}});
        assert_eq!(
            captured_splice_call(
                agent_doc_captured_splices_contained,
                shadow,
                canonical,
                &raw
            ),
            Ok("false".into())
        );
        // The pre-5c request: the batch the plugin shaped over operator text.
        let op = agent_doc_merge::captured_splice_request::registration_operator_text;
        let batch =
            agent_doc_merge::captured_splice_request::single_splice(&op(shadow), &op(buffer));
        assert_eq!(
            captured_splice_call(
                agent_doc_captured_splices_contained,
                &op(shadow),
                &op(canonical),
                &serde_json::to_value(&batch).unwrap(),
            ),
            Ok("true".into())
        );

        let merge_shadow = "a\nb\nc\n";
        let merge_buffer = "a\nb typed\nc\n";
        let merge_canonical = "a\nb\nc\nresponse\n";
        let rebased = captured_splice_call(
            agent_doc_rebase_captured_splices,
            merge_shadow,
            merge_canonical,
            &serde_json::json!({"registration": {"buffer": merge_buffer}}),
        )
        .unwrap();
        let rebased: serde_json::Value = serde_json::from_str(&rebased).unwrap();
        assert_eq!(rebased["resultingText"], "a\nb typed\nc\nresponse\n");
        // A rebase answer is written text: it never runs over operator text.
        assert!(
            captured_splice_call(
                agent_doc_rebase_captured_splices,
                merge_shadow,
                merge_canonical,
                &serde_json::json!({"registration": {"buffer": merge_buffer, "operatorText": true}}),
            )
            .is_err()
        );
    }
}
