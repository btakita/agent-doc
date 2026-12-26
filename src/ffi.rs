//! # Module: ffi
//!
//! ## Spec
//! - Exports a C ABI (`extern "C"`) surface consumed by the JetBrains plugin via JNA and the VS
//!   Code extension via Node native addons, eliminating duplicated parsing/merge logic in Kotlin
//!   and TypeScript.
//! - `agent_doc_parse_components(doc)`: parses all `<!-- agent:name -->` components and returns a
//!   JSON-encoded array with fields `name`, `attrs`, `open_start`, `open_end`, `close_start`,
//!   `close_end`, `content`.
//! - `agent_doc_visual_tokens_json(doc)`: returns a JSON-encoded array of visual token ranges used
//!   by editor plugins to highlight agent-doc-specific markdown structures consistently. Exported
//!   offsets are UTF-16 document positions so editor APIs can consume them directly.
//! - `agent_doc_apply_patch(doc, component_name, content, mode)`: applies a patch to a named
//!   component using `replace`, `append`, or `prepend` mode.
//! - `agent_doc_apply_patch_with_caret(…, caret_offset)`: caret-aware append — inserts content at
//!   the line boundary before the caret when `mode == "append"` and `caret_offset >= 0`.  Falls
//!   back to `apply_patch` otherwise.
//! - `agent_doc_apply_patch_with_boundary(…, boundary_id)`: boundary-marker-aware append — inserts
//!   content at the named boundary marker position, then falls back to `apply_patch` if the marker
//!   is not found.
//! - `agent_doc_crdt_merge(base_state, base_state_len, ours, theirs)`: 3-way CRDT merge; `base_state`
//!   may be null for the first merge.  Returns merged text and updated opaque CRDT state bytes.
//! - `agent_doc_merge_frontmatter(doc, yaml_fields)`: merges YAML key/value pairs into the
//!   document's frontmatter additively (never removes keys).
//! - `agent_doc_reposition_boundary_to_end(doc)`: removes all existing boundary markers and inserts
//!   a single fresh one at the end of the `exchange` component.
//! - `agent_doc_lazily_current_observed_v1(...)`: publishes the editor's complete current
//!   document into the Lazily authority model. No typing, live-buffer, or status sidecar is
//!   created.
//! - `agent_doc_record_editor_surface_event(...)`: records one cross-editor surface event through
//!   the shared Rust ops-log formatter so JetBrains and VS Code emit the same schema.
//! - `agent_doc_admin_*_json(...)`: controller-backed admin/editor wrappers for inspect, queue
//!   pause/resume/drain, handoff, reap, and projection repair. They return the same JSON receipt
//!   envelopes as the CLI `--json` forms.
//! - `agent_doc_build_info_json()`: the loaded library's `agent-doc-build-info-v1` identity
//!   (version, IPC `build_id`, expected editor plugin generations) for editor "About Agent Doc".
//! - `agent_doc_free_string(ptr)` / `agent_doc_free_state(ptr, len)`: free memory returned by any
//!   `agent_doc_*` function.  Must be called for every non-null pointer.
//!
//! ## Agentic Contracts
//! - All string parameters must be valid, non-null, NUL-terminated UTF-8; violation is UB.
//! - Every non-null `text` or `error` pointer in a result struct must be freed exactly once with
//!   `agent_doc_free_string`; CRDT `state` pointers must be freed with `agent_doc_free_state`.
//! - On parse/apply errors, `text` (or `json`) is null and `error` holds a message; callers must
//!   check nullability before use.
//!
//! ## Evals
//! - parse_components_roundtrip: single `agent:status` component → JSON count=1, content="hello\n"
//! - apply_patch_replace: replace mode on `agent:output` → new content present, old content absent
//! - merge_frontmatter_adds_field: add `model: opus` to existing frontmatter → both keys present, body unchanged
//! - reposition_boundary_removes_stale: two boundary markers in exchange → exactly one marker at end
//! - crdt_merge_no_base: identical `ours`/`theirs` with null base → merged text equals input

use crate::op_capture_refusal_coalesce::RefusalAdmission;
use agent_doc_state_backbone::{EventLedger, StateEvent, StateFact};
use agent_doc_sync::{
    DEFAULT_SYNC_LOCK_STALE_BOUND_MS, SyncLockDecision, sync_lock_acquire_decision,
};
use agent_doc_turn::op_log::OpsLogEvent;
use anyhow::Context as _;
use serde::Serialize;
use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cross-editor sync lock — prevents concurrent layout syncs.
static SYNC_LOCKED: AtomicBool = AtomicBool::new(false);

/// Sync debounce generation counter — only the latest scheduled sync fires.
static SYNC_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Epoch-millis when the current [`SYNC_LOCKED`] holder acquired the guard (`0` = no
/// holder). Lets a later acquire detect a guard held past the stale bound — a wedged or
/// dead holder that never called `agent_doc_sync_unlock` (`#recyclerestart` Q2) — and
/// supersede it instead of deferring forever with "another sync is already running".
static SYNC_LOCK_ACQUIRED_AT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The plugin callback one IPC listener dispatches to.
type IpcHandler = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Swappable handler slot shared by a listener thread and its registry entry.
type IpcHandlerSlot = std::sync::Arc<parking_lot::RwLock<IpcHandler>>;

struct IpcListenerGeneration {
    root: PathBuf,
    shutdown: std::sync::Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    handler: IpcHandlerSlot,
}

/// `#jbstalecallback`: route a message through the slot's CURRENT handler, so
/// a restart against a live listener takes effect on the next message.
fn dispatch_ipc_message(slot: &IpcHandlerSlot, message: &str) -> Option<String> {
    let handler = std::sync::Arc::clone(&slot.read());
    handler(message)
}

static IPC_LISTENER_GENERATIONS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, IpcListenerGeneration>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Reject new listeners while the currently-loaded cdylib is crossing its
/// quiesce boundary. A freshly loaded generation starts with this flag clear.
static NATIVE_GENERATION_QUIESCING: AtomicBool = AtomicBool::new(false);

/// Write a native-host diagnostic without ever turning a closed stderr pipe
/// into a second panic inside the IDE process.
fn write_ffi_diagnostic(mut output: impl std::io::Write, message: std::fmt::Arguments<'_>) {
    let _ = output.write_fmt(message);
    let _ = output.write_all(b"\n");
    let _ = output.flush();
}

fn ffi_diagnostic(message: std::fmt::Arguments<'_>) {
    write_ffi_diagnostic(std::io::stderr(), message);
}

/// This module is the native-host ABI surface. Shadow the standard macro so
/// every existing and future diagnostic here inherits the closed-pipe-safe
/// writer; a single stray standard `eprintln!` can otherwise abort the IDE.
macro_rules! eprintln {
    ($($arguments:tt)*) => {
        ffi_diagnostic(format_args!($($arguments)*))
    };
}

/// Keep a Rust panic inside a void C-ABI callback from unwinding across JNA.
///
/// The root cdylib is loaded into the editor process. Any panic that reaches an
/// `extern "C"` boundary is non-unwinding and aborts the whole IDE, so callback
/// entrypoints must degrade to a logged no-op instead.
fn catch_ffi_void(name: &str, body: impl FnOnce()) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        let message = payload
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic>");
        ffi_diagnostic(format_args!(
            "agent-doc FFI panic caught in {name} (degrading to no-op): {message}"
        ));
    }
}

fn sync_lock_now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sync_try_lock_with_bound(stale_bound_ms: u64) -> i32 {
    let now = sync_lock_now_epoch_ms();
    // Fast path: take a free guard.
    if SYNC_LOCKED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        SYNC_LOCK_ACQUIRED_AT_MS.store(now, Ordering::SeqCst);
        return 1;
    }
    // Held: self-heal a guard wedged past the stale bound so it can never block every
    // later sync (`#recyclerestart` Q2). The CLI keeps its own `.agent-doc/sync.lock`
    // file-lock with stale-orphan reaping, so superseding here cannot double-run a sync.
    let acquired_at = SYNC_LOCK_ACQUIRED_AT_MS.load(Ordering::SeqCst);
    match sync_lock_acquire_decision(true, acquired_at, now, stale_bound_ms) {
        SyncLockDecision::SupersedeStaleHolder { held_ms } => {
            SYNC_LOCK_ACQUIRED_AT_MS.store(now, Ordering::SeqCst);
            eprintln!(
                "[sync] sync_guard_released reason=stale_holder_superseded held_ms={held_ms} bound_ms={stale_bound_ms}"
            );
            1
        }
        SyncLockDecision::Defer => 0,
        // Raced free between the CAS and the load — take it if still free.
        SyncLockDecision::Acquire => {
            if SYNC_LOCKED
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                SYNC_LOCK_ACQUIRED_AT_MS.store(now, Ordering::SeqCst);
                1
            } else {
                0
            }
        }
    }
}

/// Result of [`agent_doc_resolve_project_path`].
#[repr(C)]
pub struct FfiProjectPath {
    /// Absolute path to the project root (nearest ancestor containing `.agent-doc/`),
    /// or null if no ancestor has `.agent-doc/`. Free with [`agent_doc_free_string`].
    pub project_root: *mut c_char,
    /// Path to the input file, relative to `project_root`. Null when `project_root`
    /// is null. Free with [`agent_doc_free_string`].
    pub relative_path: *mut c_char,
}

/// JSON result returned by controller-backed editor/admin FFI wrappers.
#[repr(C)]
pub struct FfiJsonResult {
    /// JSON object on success, or null on error. Free with [`agent_doc_free_string`].
    pub json: *mut c_char,
    /// Error message when `json` is null. Free with [`agent_doc_free_string`].
    pub error: *mut c_char,
}

fn ffi_json_ok<T: Serialize>(value: &T) -> FfiJsonResult {
    match serde_json::to_string(value) {
        Ok(json) => FfiJsonResult {
            json: CString::new(json).unwrap_or_default().into_raw(),
            error: ptr::null_mut(),
        },
        Err(err) => ffi_json_err(&format!("failed to serialize JSON result: {err}")),
    }
}

fn ffi_json_err(message: &str) -> FfiJsonResult {
    FfiJsonResult {
        json: ptr::null_mut(),
        error: CString::new(message).unwrap_or_default().into_raw(),
    }
}

fn ffi_json_from_result<T: Serialize>(result: anyhow::Result<T>) -> FfiJsonResult {
    match result {
        Ok(value) => ffi_json_ok(&value),
        Err(err) => ffi_json_err(&format!("{err:#}")),
    }
}

unsafe fn optional_ffi_string(ptr: *const c_char, name: &str) -> anyhow::Result<Option<String>> {
    if ptr.is_null() {
        return Ok(None);
    }
    let value = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .with_context(|| format!("{name} is not valid UTF-8"))?
        .trim();
    if value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(value.to_string()))
    }
}

unsafe fn required_ffi_string(ptr: *const c_char, name: &str) -> anyhow::Result<String> {
    unsafe { optional_ffi_string(ptr, name) }?.with_context(|| format!("{name} is required"))
}

fn optional_generation(value: i64, name: &str) -> anyhow::Result<Option<u64>> {
    if value < 0 {
        return Ok(None);
    }
    u64::try_from(value)
        .map(Some)
        .with_context(|| format!("{name} is out of range"))
}

fn required_generation(value: i64, name: &str) -> anyhow::Result<u64> {
    optional_generation(value, name)?.with_context(|| format!("{name} is required"))
}

fn optional_path(value: Option<String>) -> Option<PathBuf> {
    value.map(PathBuf::from)
}

fn editor_surface_relative_path(project_root: &Path, file_path: &str) -> String {
    if file_path == "." {
        return ".".to_string();
    }
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let file = Path::new(file_path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(file_path));
    let relative = file.strip_prefix(&root).unwrap_or(&file);
    let rendered = relative.to_string_lossy();
    if rendered.is_empty() {
        ".".to_string()
    } else {
        rendered.into_owned()
    }
}

struct EditorSurfaceEvent<'a> {
    source: &'a str,
    file_path: &'a str,
    surface: &'a str,
    action: &'a str,
    agent_command: &'a str,
    patch_id: Option<&'a str>,
    status: &'a str,
}

fn editor_surface_event_message(project_root: &Path, event: EditorSurfaceEvent<'_>) -> String {
    let relative_path = editor_surface_relative_path(project_root, event.file_path);
    let doc = Path::new(&relative_path)
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && *value != ".")
        .unwrap_or("project");
    format!(
        "editor_surface_event source={} surface={} action={} agent_command={} status={} \
         file={relative_path} patch_id={} doc={doc} #cyh0",
        event.source,
        event.surface,
        event.action,
        event.agent_command,
        event.status,
        event.patch_id.unwrap_or("-")
    )
}

/// `#controllerrecyclelost`: keep the durable record of a replica attach the
/// editor paused on operator evidence in step with the outcome it just
/// reported. This runs inside the editor process, so the recorded pid is the
/// editor that disarmed its retry. A record failure is logged, never swallowed;
/// the surface event itself is already appended.
fn apply_editor_attach_hold_transition(
    project_root: &Path,
    source: &str,
    file_path: &str,
    surface: &str,
    status: &str,
) {
    use agent_doc_crdt_relay_io::editor_attach_hold;
    use agent_doc_editor_surface::attach_failure::{AttachHoldTransition, attach_hold_transition};
    let Some(transition) = attach_hold_transition(surface, status) else {
        return;
    };
    if file_path.is_empty() || file_path == "." {
        return;
    }
    let file = if Path::new(file_path).is_absolute() {
        PathBuf::from(file_path)
    } else {
        project_root.join(file_path)
    };
    let file = file.as_path();
    let outcome = match &transition {
        AttachHoldTransition::Record { status_token } => editor_attach_hold::record(
            project_root,
            file,
            &editor_attach_hold::EditorAttachHold {
                status_token: status_token.clone(),
                editor_source: source.to_string(),
                editor_pid: std::process::id(),
                canonical_path: file
                    .canonicalize()
                    .unwrap_or_else(|_| file.to_path_buf())
                    .display()
                    .to_string(),
                recorded_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as u64)
                    .unwrap_or_default(),
            },
        )
        .map(|()| format!("action=recorded status_token={status_token}")),
        AttachHoldTransition::Clear => editor_attach_hold::clear(project_root, file)
            .map(|removed| format!("action=superseded removed={removed}")),
    };
    let message = match outcome {
        Ok(outcome) => format!(
            "editor_attach_hold_transition file={} source={source} editor_pid={} {outcome} (#controllerrecyclelost)",
            editor_surface_relative_path(project_root, file_path),
            std::process::id(),
        ),
        Err(error) => {
            eprintln!("[ffi] editor attach hold transition failed: {error:#}");
            format!(
                "editor_attach_hold_transition_failed file={} source={source} error={error:#} (#controllerrecyclelost)",
                editor_surface_relative_path(project_root, file_path),
            )
        }
    };
    if let Err(error) = agent_doc_ops_log_io::try_append_ops_log_at_project(
        project_root,
        &message,
        agent_doc_ops_log_io::OpsLogTracking::default(),
    ) {
        eprintln!("[ffi] editor attach hold transition log failed: {error:#}");
    }
}

/// Record a typed editor-surface outcome in the project ops log.
///
/// This is the shared formatter/writer for JetBrains and VS Code. `file_path`
/// may be `"."` for a project-scoped event and `patch_id` may be null or empty.
/// Returns `1` only when the event was appended, and `0` for invalid input or an
/// ops-log write failure.
///
/// # Safety
/// Every non-null pointer must reference a NUL-terminated UTF-8 string for the
/// duration of this call. `patch_id` is the only nullable argument.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_record_editor_surface_event(
    project_root: *const c_char,
    source: *const c_char,
    file_path: *const c_char,
    surface: *const c_char,
    action: *const c_char,
    agent_command: *const c_char,
    patch_id: *const c_char,
    status: *const c_char,
) -> c_int {
    let result = (|| -> anyhow::Result<()> {
        let project_root =
            PathBuf::from(unsafe { required_ffi_string(project_root, "project_root") }?);
        let source = unsafe { required_ffi_string(source, "source") }?;
        let file_path = unsafe { required_ffi_string(file_path, "file_path") }?;
        let surface = unsafe { required_ffi_string(surface, "surface") }?;
        let action = unsafe { required_ffi_string(action, "action") }?;
        let agent_command = unsafe { required_ffi_string(agent_command, "agent_command") }?;
        let patch_id = unsafe { optional_ffi_string(patch_id, "patch_id") }?;
        let status = unsafe { required_ffi_string(status, "status") }?;
        anyhow::ensure!(
            project_root.join(".agent-doc").is_dir(),
            "project_root has no .agent-doc directory"
        );
        let message = editor_surface_event_message(
            &project_root,
            EditorSurfaceEvent {
                source: &source,
                file_path: &file_path,
                surface: &surface,
                action: &action,
                agent_command: &agent_command,
                patch_id: patch_id.as_deref(),
                status: &status,
            },
        );
        agent_doc_ops_log_io::append_ops_log_at_project(
            &project_root,
            &message,
            agent_doc_ops_log_io::OpsLogTracking::default(),
        )
        .context("failed to append editor surface event")?;
        apply_editor_attach_hold_transition(&project_root, &source, &file_path, &surface, &status);
        Ok(())
    })();

    match result {
        Ok(()) => 1,
        Err(error) => {
            eprintln!("[ffi] record editor surface event failed: {error:#}");
            0
        }
    }
}

fn resolve_admin_root(
    project_root: Option<&str>,
    document: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    if let Some(root) = project_root {
        return Ok(PathBuf::from(root));
    }
    if let Some(document) = document
        && let Some(root) = agent_doc_fs::find_project_root(document)
    {
        return Ok(root);
    }
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    agent_doc_fs::find_project_root(&cwd)
        .with_context(|| format!("no .agent-doc project root found from {}", cwd.display()))
}

/// Current change notification with replica-churn provenance.
///
/// Carries `no_unsaved_operator_edits`: pass `1` when the editor has proven the
/// buffer holds no unsaved *local operator* edits ahead of disk (any divergence
/// is replica-driven — a `remoteCrdtApply`), so the binary re-merges on replica
/// churn instead of failing the visible-write guard closed. Pass `0` when there
/// may be unsaved operator text, which keeps operator text authoritative.
///
/// # Safety
///
/// `file_path`, `content`, `editor_id`, `editor_kind`, `editor_version`, and
/// `capabilities_csv` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_lazily_current_observed_v1(
    file_path: *const c_char,
    content: *const c_char,
    editor_id: *const c_char,
    _editor_kind: *const c_char,
    _editor_version: *const c_char,
    _capabilities_csv: *const c_char,
    no_unsaved_operator_edits: i32,
) {
    catch_ffi_void("agent_doc_lazily_current_observed_v1", || {
        mark_embedded_editor_host();
        let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
            Ok(path) => path,
            Err(_) => return,
        };
        let text = match unsafe { CStr::from_ptr(content) }.to_str() {
            Ok(text) => text,
            Err(_) => return,
        };
        let editor_id = match unsafe { CStr::from_ptr(editor_id) }.to_str() {
            Ok(editor_id) => editor_id,
            Err(_) => return,
        };
        let file = Path::new(path);
        if agent_doc_frontmatter_io::session::is_agent_doc_document_for_file(text, file)
            && let Some(project_root) = agent_doc_project_root_io::project_root_containing(file)
        {
            let disk_persisted =
                std::fs::read(file).is_ok_and(|disk| disk.as_slice() == text.as_bytes());
            if let Err(err) =
                agent_doc_controller_io::project_controller::observe_editor_document_projection(
                    &project_root,
                    file,
                    editor_id,
                    &agent_doc_hash::content_hash(text),
                    disk_persisted,
                    "editor_document_state_projection",
                )
            {
                ffi_diagnostic(format_args!(
                    "[ffi] could not publish editor document projection for {path}: {err:#}"
                ));
            }
            if no_unsaved_operator_edits == 0
                && let Err(err) = observe_editor_current_from_ffi(
                    &project_root,
                    file,
                    text,
                    "operator_editor_content_advanced",
                )
            {
                ffi_diagnostic(format_args!(
                    "[deferred-write] could not reconcile operator editor authority for {path}: {err}"
                ));
            }
        }
    });
}

/// Retire legacy buffer state and mirror a document-close hint. Durable
/// multi-editor liveness is owned by the reliable-sync Lazily OR-set; this ABI
/// never counts filesystem sidecars to decide whether an editor remains open.
///
/// # Safety
///
/// `file_path` and `editor_id` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_document_closed_for_editor(
    file_path: *const c_char,
    editor_id: *const c_char,
) {
    mark_embedded_editor_host();
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(path) => path,
        Err(_) => return,
    };
    let _editor = match unsafe { CStr::from_ptr(editor_id) }.to_str() {
        Ok(editor) => editor,
        Err(_) => return,
    };
    agent_doc_document_realtime::editor_open_docs::editor_open_docs().mark_closed(path);
    if agent_doc_reliable_sync_io::plane_editor_live_for_path(path) == Some(false) {
        let file = std::path::Path::new(path);
        if let Some(project_root) = agent_doc_project_root_io::project_root_containing(file)
            && let Err(err) = document_closed_from_ffi(&project_root, file)
        {
            eprintln!("[ffi] last editor close projection failed for {path}: {err:#}");
        }
    }
}

/// `#cancel-orphans-preflight-cycle`: explicit run-cancel reclaim seam.
///
/// The JB plugin's "cancel run" action calls this only after it has canceled
/// the harness run, so an orphaned, empty
/// `preflight_started` cycle (no response capture) is abandoned immediately and
/// the next `Run Agent Doc` starts fresh instead of waiting for the staleness
/// window. The abandon decision is fail-safe in the binary: a cycle that
/// advanced past preflight or already owns a response capture is left intact.
///
/// Returns `1` if a cycle was abandoned, `0` if nothing was reclaimed
/// (no open cycle, or the cycle is protected), and `-1` on error.
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_cancel_preflight_cycle(file_path: *const c_char) -> i32 {
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    match agent_doc_repair_command_io::cancel_preflight_cycle_after_run_cancel(
        std::path::Path::new(path),
    ) {
        Ok(agent_doc_turn::repair::CancelOutcome::Abandoned) => 1,
        Ok(_) => 0,
        Err(e) => {
            eprintln!("[ffi] agent_doc_cancel_preflight_cycle failed for {path}: {e}");
            -1
        }
    }
}

/// Return the `agent:exchange` nodes of `file_path` as a JSON array
/// (`[{"id","kind","label"}, …]`), or `[]` on any error or when the document has no
/// exchange component. This is the Phase 4 read surface of the exchange document-tree
/// (`tasks/agent-doc/plan-exchange-tree-seqcrdt-and-ipc-unify.md`): editors use it to
/// show the exchange's distinct per-response / per-prompt structure.
///
/// Read-only by design — mutating operations go through the binary-owned
/// `agent-doc exchange {remove,add-response,add-prompt,move}` CLI so the snapshot +
/// CRDT re-baseline runs correctly (editors stay thin; the binary owns document
/// mutation).
///
/// Caller must free with `agent_doc_free_string`.
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_exchange_nodes(file_path: *const c_char) -> *mut c_char {
    fn empty() -> *mut c_char {
        CString::new("[]").unwrap().into_raw()
    }
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return empty(),
    };
    let Ok(doc) = std::fs::read_to_string(path) else {
        return empty();
    };
    let Ok(components) = agent_doc_element::element::parse(&doc) else {
        return empty();
    };
    let Some(comp) = components.into_iter().find(|c| c.name == "exchange") else {
        return empty();
    };
    let nodes = agent_doc_markdown_ast::exchange_tree::list_exchange_nodes(comp.content(&doc));
    let json = serde_json::to_string(
        &nodes
            .iter()
            .map(|n| serde_json::json!({ "id": n.node_id, "kind": n.kind, "label": n.label }))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    CString::new(json)
        .unwrap_or_else(|_| CString::new("[]").unwrap())
        .into_raw()
}

/// Return the read-only queue tree of a document's text as JSON
/// (`#queuetreeview`): the same nodes `agent-doc queue tree --json` prints.
///
/// The editor passes its live buffer text, so unsaved edits are reflected.
/// Each node carries a 1-based `line`, the inclusive `end_line` of its subtree
/// (fold `line + 1 ..= end_line` when `closed`), its `state` (`done`,
/// `waiting-on-you`, `answered`, `running`, `needs-integration`, `lost`,
/// `reconciling`, `blocked`, `pending`, `open`, `skipped`, `unknown`, `reply`,
/// `choice`, `follow-up`, `group`), the `glyph` a gutter icon shows, and a
/// waiting item's `rollup` (`you`, `agent`, `done`), and the `tooltip` the
/// gutter icon shows verbatim (`#queuetreegutter`). A node also carries
/// `queue_id` when the row has prompt text: the claim join key
/// (`queue-id:q-…`, `id:…`, or `text:…`, `#servequeuetree`). Editor plugins
/// render these as gutter icons and fold closed subtrees; they never derive
/// state or word it themselves (FFI-first). Extra fields are safe to ignore.
///
/// Returns null when `doc` is not UTF-8 or the document's components do not
/// parse (the reason goes to stderr). Caller must free with
/// `agent_doc_free_string`.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_queue_tree_json(doc: *const c_char) -> *mut c_char {
    if doc.is_null() {
        return std::ptr::null_mut();
    }
    let doc = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(doc) => doc,
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_json: document is not UTF-8: {error}");
            return std::ptr::null_mut();
        }
    };
    let tree = match agent_doc_queue::queue_tree::queue_tree(
        doc,
        &agent_doc_queue::queue_tree::QueueTreeOptions::default(),
    ) {
        Ok(tree) => tree,
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_json: {error:#}");
            return std::ptr::null_mut();
        }
    };
    match serde_json::to_string(&tree).map(CString::new) {
        Ok(Ok(json)) => json.into_raw(),
        Ok(Err(error)) => {
            eprintln!("[ffi] agent_doc_queue_tree_json: {error}");
            std::ptr::null_mut()
        }
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_json: {error}");
            std::ptr::null_mut()
        }
    }
}

/// Answer the tree-status query for the queue subtree at 1-based `line` of
/// `doc` (`#treestatusquery`): the same answer `agent-doc queue tree-status
/// FILE --line N --json` prints, read from the live buffer text, plus a `text`
/// field holding the CLI's compact rendering. Editor actions show `text`
/// verbatim and offer a delete quick-fix for each `deletable` row (delete
/// lines `line..=end_line`); they never derive or word a state themselves.
///
/// Returns null when `doc` is not UTF-8, its components do not parse, or the
/// line is outside every queue component (the reason goes to stderr). Caller
/// must free with `agent_doc_free_string`.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_queue_tree_status_json(
    doc: *const c_char,
    line: u32,
) -> *mut c_char {
    if doc.is_null() {
        return std::ptr::null_mut();
    }
    let doc = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(doc) => doc,
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_status_json: document is not UTF-8: {error}");
            return std::ptr::null_mut();
        }
    };
    let status = match agent_doc_queue::tree_status::tree_status(doc, line as usize) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_status_json: {error:#}");
            return std::ptr::null_mut();
        }
    };
    let mut value = match serde_json::to_value(&status) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_status_json: {error}");
            return std::ptr::null_mut();
        }
    };
    value["text"] = serde_json::Value::String(agent_doc_queue::tree_status::render_text(&status));
    match CString::new(value.to_string()) {
        Ok(json) => json.into_raw(),
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_tree_status_json: {error}");
            std::ptr::null_mut()
        }
    }
}

/// Answer the condensed queue view of `doc` for one lens (`#queueviewpane`):
/// what `agent-doc queue view FILE --once` prints, read from the live buffer
/// text, as JSON. `text` is that output; `lines` lists each rendered line with
/// its `kind` (`summary`, `legend`, `group`, `row`, `more`) and, for a row, its
/// 1-based document `line` and its own `id`; `states`, `group_bys` and
/// `limits` are the lens choices (`value`, `label`), the default first.
///
/// `options` is a JSON object with the optional fields `mine` (bool),
/// `states` (array of `--state` values), `group_by`, `limit` (0 for every
/// row) and `width` (columns); null or an empty string is the default lens.
/// Editor panels show each line's `text` verbatim and jump to a row's `line`;
/// they never derive, word, group or shorten a row themselves.
///
/// Returns null when `doc` or `options` is not UTF-8, an option is unknown,
/// or the document's components do not parse (the reason goes to stderr).
/// Caller must free with `agent_doc_free_string`.
///
/// # Safety
///
/// `doc` must be a valid, NUL-terminated string. `options` must be null or a
/// valid, NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_queue_view_json(
    doc: *const c_char,
    options: *const c_char,
) -> *mut c_char {
    if doc.is_null() {
        return std::ptr::null_mut();
    }
    let doc = match unsafe { CStr::from_ptr(doc) }.to_str() {
        Ok(doc) => doc,
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_view_json: document is not UTF-8: {error}");
            return std::ptr::null_mut();
        }
    };
    let options = if options.is_null() {
        ""
    } else {
        match unsafe { CStr::from_ptr(options) }.to_str() {
            Ok(options) => options,
            Err(error) => {
                eprintln!("[ffi] agent_doc_queue_view_json: options are not UTF-8: {error}");
                return std::ptr::null_mut();
            }
        }
    };
    match agent_doc_queue::queue_view::queue_view_json(doc, options).map(CString::new) {
        Ok(Ok(json)) => json.into_raw(),
        Ok(Err(error)) => {
            eprintln!("[ffi] agent_doc_queue_view_json: {error}");
            std::ptr::null_mut()
        }
        Err(error) => {
            eprintln!("[ffi] agent_doc_queue_view_json: {error:#}");
            std::ptr::null_mut()
        }
    }
}

/// Check whether a `.md` file is an opted-in agent-doc session document.
///
/// Returns `1` when the file carries agent-doc frontmatter, matches a
/// `[documents] include` glob in `.agent-doc/config.toml`, or runs under the
/// `auto_session_for_all_md` escape hatch; `0` otherwise (including unreadable
/// paths). Editor plugins call this to gate **Run Agent Doc** / SubmitAction so
/// a plain `.md` is not offered as a session. Mirrors the binary opt-in gate.
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_is_session_document(file_path: *const c_char) -> i32 {
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    agent_doc_frontmatter_io::session::is_agent_doc_document_for_file(
        &content,
        std::path::Path::new(path),
    ) as i32
}

/// Try to acquire the sync lock. Returns `true` if acquired, `false` if already held.
///
/// Editors call this before triggering `agent-doc sync`. If it returns `false`,
/// skip the sync (another sync is in progress). Call `agent_doc_sync_unlock()`
/// when the sync completes.
///
/// This is a cross-editor shared lock — prevents concurrent syncs from IntelliJ
/// and VS Code plugins simultaneously.
///
/// `#recyclerestart` Q2: the guard self-heals — a holder that wedges past
/// [`DEFAULT_SYNC_LOCK_STALE_BOUND_MS`] (a sync thread blocked on in-pane recovery that
/// never released) is superseded so a later `Sync Tmux Layout` can never be deferred
/// forever with "another sync is already running". A legitimately in-flight sync (held
/// under the bound) still defers as before. Use [`agent_doc_sync_try_lock_bounded`] to
/// override the bound.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_sync_try_lock() -> i32 {
    sync_try_lock_with_bound(DEFAULT_SYNC_LOCK_STALE_BOUND_MS)
}

/// Like [`agent_doc_sync_try_lock`] but with an explicit stale bound in milliseconds
/// (`<= 0` falls back to [`DEFAULT_SYNC_LOCK_STALE_BOUND_MS`]). Lets a caller that knows
/// its sync is fast use a tighter self-heal window.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_sync_try_lock_bounded(stale_bound_ms: i64) -> i32 {
    let bound = if stale_bound_ms <= 0 {
        DEFAULT_SYNC_LOCK_STALE_BOUND_MS
    } else {
        stale_bound_ms as u64
    };
    sync_try_lock_with_bound(bound)
}

/// Release the sync lock acquired by `agent_doc_sync_try_lock()`.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_sync_unlock() {
    // Clear the holder timestamp before releasing so a racing acquirer that observes the
    // free guard never reads a stale acquisition time.
    SYNC_LOCK_ACQUIRED_AT_MS.store(0, Ordering::SeqCst);
    SYNC_LOCKED.store(false, Ordering::SeqCst);
}

/// Bump the sync debounce generation. Returns the new generation number.
///
/// Editors call this when a layout change is detected. After a delay (e.g., 500ms),
/// they call `agent_doc_sync_check_generation(gen)` — if it returns `true`, the
/// generation is still current and the sync should proceed. If `false`, a newer
/// event superseded this one.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_sync_bump_generation() -> u64 {
    SYNC_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// Check if a generation is still current. Returns `true` if `generation` matches the
/// latest generation (no newer events have been scheduled).
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_sync_check_generation(generation: u64) -> i32 {
    (SYNC_GENERATION.load(Ordering::SeqCst) == generation) as i32
}

/// Read a NUL-terminated UTF-8 argument of the editor failure-ledger ABI.
unsafe fn effect_failure_arg<'a>(value: *const c_char) -> Option<&'a str> {
    if value.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(value) }.to_str().ok()
}

/// `#implementlazilyowned` (plan step 7): record one refused editor attempt of
/// `key` in `scope` and return its Lazily attempt number (1 for the first
/// refusal since the last clear), or `-1` on an invalid argument.
///
/// The editor reads its retry pace and give-up bound from this count, so the
/// retry decision is Lazily's (`agent_doc_effect_cas::failure_ledger`), not a
/// plugin-side counter. The ledger is in-memory and never blocks on I/O.
///
/// # Safety
///
/// `scope`, `key`, and `reason` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_effect_failure_record(
    scope: *const c_char,
    key: *const c_char,
    reason: *const c_char,
) -> i32 {
    let (Some(scope), Some(key)) = (unsafe { effect_failure_arg(scope) }, unsafe {
        effect_failure_arg(key)
    }) else {
        return -1;
    };
    let reason = unsafe { effect_failure_arg(reason) }.unwrap_or("refused");
    match agent_doc_effect_cas::failure_ledger::process_failure_ledger()
        .lock()
        .record_failure(scope, key, reason)
    {
        Ok(count) => i32::try_from(count).unwrap_or(i32::MAX),
        Err(error) => {
            eprintln!("[ffi] agent_doc_effect_failure_record failed for {scope}/{key}: {error}");
            -1
        }
    }
}

/// The Lazily attempt number of `key`'s retained failure in `scope` (0 when
/// none), or `-1` on an invalid argument.
///
/// # Safety
///
/// `scope` and `key` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_effect_failure_count(
    scope: *const c_char,
    key: *const c_char,
) -> i32 {
    let (Some(scope), Some(key)) = (unsafe { effect_failure_arg(scope) }, unsafe {
        effect_failure_arg(key)
    }) else {
        return -1;
    };
    let count = agent_doc_effect_cas::failure_ledger::process_failure_ledger()
        .lock()
        .count(scope, key);
    i32::try_from(count).unwrap_or(i32::MAX)
}

/// Receipt `key`'s retained failure in `scope`: `1` when one was retained,
/// `0` when none, `-1` on an invalid argument.
///
/// # Safety
///
/// `scope` and `key` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_effect_failure_clear(
    scope: *const c_char,
    key: *const c_char,
) -> i32 {
    let (Some(scope), Some(key)) = (unsafe { effect_failure_arg(scope) }, unsafe {
        effect_failure_arg(key)
    }) else {
        return -1;
    };
    agent_doc_effect_cas::failure_ledger::process_failure_ledger()
        .lock()
        .clear(scope, key) as i32
}

/// Drop every retained failure of `scope` (its owner was disposed). Returns how
/// many were retained, or `-1` on an invalid argument.
///
/// # Safety
///
/// `scope` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_effect_failure_clear_scope(scope: *const c_char) -> i32 {
    let Some(scope) = (unsafe { effect_failure_arg(scope) }) else {
        return -1;
    };
    let dropped = agent_doc_effect_cas::failure_ledger::process_failure_ledger()
        .lock()
        .clear_scope(scope);
    i32::try_from(dropped).unwrap_or(i32::MAX)
}

/// Start the IPC socket listener on a background thread.
///
/// The plugin calls this on project open to start listening for socket IPC
/// messages from the CLI. The callback receives each JSON message as a
/// read-only NUL-terminated string (do NOT free it) and returns `true` if
/// the message was handled successfully, `false` on error. The listener
/// generates the socket receipt response internally based on the return value.
///
/// Returns `true` if the listener was started, `false` on error.
///
/// # Safety
///
/// - `project_root` must be a valid, NUL-terminated UTF-8 string.
/// - `callback` must be a valid function pointer that remains valid for the
///   lifetime of the listener thread. The message pointer is borrowed — the
///   callback must NOT free it or hold a reference after returning.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_start_ipc_listener(
    project_root: *const c_char,
    callback: extern "C" fn(message: *const c_char) -> i32,
) -> i32 {
    let root_str = match unsafe { CStr::from_ptr(project_root) }.to_str() {
        Ok(s) => s.to_string(),
        Err(_) => return 0,
    };
    spawn_ipc_listener(root_str, "v1", move |msg| {
        // Lend the message to the callback (no ownership transfer).
        let c_msg = match CString::new(msg) {
            Ok(c) => c,
            Err(_) => {
                return Some(r#"{"type":"receipt","status":"rejected"}"#.to_string());
            }
        };
        let success = callback(c_msg.as_ptr()) != 0;
        if success {
            Some(r#"{"type":"receipt","status":"applied"}"#.to_string())
        } else {
            Some(r#"{"type":"receipt","status":"rejected"}"#.to_string())
        }
    })
}

/// V2 of [`agent_doc_start_ipc_listener`] with extended receipt-result encoding.
///
/// The callback returns one of five values:
/// - `0` → receipt `{"type":"receipt","status":"rejected"}` (apply failed)
/// - `1` → receipt `{"type":"receipt","status":"applied"}` (apply succeeded)
/// - `2` → receipt `{"type":"receipt","status":"applied","reason":"already_applied"}`
///   (plugin detected the patch is already in the live buffer and chose NOT
///   to re-apply; binary skips redundant CP delivery so a duplicate response
///   heading cannot land).
/// - `3` → receipt `{"type":"receipt","status":"deferred"}` (`#netadv5` R2: the
///   plugin's bounded wait elapsed; slow, still trying, never a refusal).
/// - `4` → receipt `{"type":"receipt","status":"deferred","reason":"projection_changed"}`
///   (the endpoint is live, but the request's expected projection is stale;
///   caller retries from current authority without degrading the endpoint).
///
/// Plugins should prefer v2 when available.
///
/// Early receipt (`#ipc-early-receipt`): the underlying
/// `agent_doc_ipc_io::start_listener` transport emits an `accepted` receipt the
/// instant it receives a patch that opted in (`"early_receipt": true`), before
/// this callback's blocking apply runs, then this callback's terminal receipt as
/// usual. The early receipt is owned by the Rust transport.
///
/// Plan: tasks/agent-doc/plan-ipc-corruption-and-duplicate-during-typing.md
/// `[#ipcpluginalready]`.
///
/// # Safety
///
/// Same as [`agent_doc_start_ipc_listener`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_start_ipc_listener_v2(
    project_root: *const c_char,
    callback: extern "C" fn(message: *const c_char) -> i32,
) -> i32 {
    let root_str = match unsafe { CStr::from_ptr(project_root) }.to_str() {
        Ok(s) => s.to_string(),
        Err(_) => return 0,
    };
    spawn_ipc_listener(root_str, "v2", move |msg| {
        let c_msg = match CString::new(msg) {
            Ok(c) => c,
            Err(_) => {
                return Some(r#"{"type":"receipt","status":"rejected"}"#.to_string());
            }
        };
        Some(v2_callback_receipt(callback(c_msg.as_ptr())).to_string())
    })
}

fn v2_callback_receipt(outcome: i32) -> &'static str {
    match outcome {
        1 => r#"{"type":"receipt","status":"applied"}"#,
        2 => r#"{"type":"receipt","status":"applied","reason":"already_applied"}"#,
        // `#netadv5` R2: the plugin's own bounded wait elapsed (replica
        // attach, document lane). Slow, not refused.
        3 => agent_doc_ipc_protocol::DEFERRED_RECEIPT_LINE,
        4 => agent_doc_ipc_protocol::PROJECTION_CHANGED_RECEIPT_LINE,
        _ => r#"{"type":"receipt","status":"rejected"}"#,
    }
}

fn spawn_ipc_listener<F>(root_str: String, label: &'static str, handler: F) -> i32
where
    F: Fn(&str) -> Option<String> + Send + Sync + 'static,
{
    // The listener thread logs, and an ops-log line reads the turn id from
    // `state.db` when the controller does not answer.
    mark_embedded_editor_host();
    if let Err(error) = agent_doc_project_root_io::ensure_project_root_allowed(Path::new(&root_str))
    {
        eprintln!("[ffi] refusing to start IPC listener: {error}");
        return 0;
    }
    if let Err(error) = agent_doc_ipc_io::set_local_build_id(concat!(
        env!("CARGO_PKG_VERSION"),
        "+",
        env!("AGENT_DOC_BUILD_ID")
    )) {
        eprintln!("[ffi] failed to initialize IPC build identity: {error}");
        return 0;
    }
    if NATIVE_GENERATION_QUIESCING.load(Ordering::SeqCst) {
        eprintln!("[ffi] refusing to start IPC listener while native generation is quiescing");
        return 0;
    }

    let mut generations = IPC_LISTENER_GENERATIONS.lock();
    if let Some(existing) = generations.remove(&root_str) {
        if !existing.thread.is_finished() {
            // `#jbstalecallback`: a running listener used to make this call a
            // silent no-op, so after a dynamic plugin reload the RETIRED
            // classloader's callback kept answering the socket -- with its own
            // editor id and code (2026-10-01: `deliver_crdt_remote rejected
            // cause=editor_id_mismatch` from IDE pid 2960722 for minutes after a
            // reload). The newest caller owns the socket, so swap its handler in.
            *existing.handler.write() = std::sync::Arc::new(handler);
            agent_doc_ops_log_io::log_op(
                &existing.root,
                &format!(
                    "ipc_listener_handler_replaced root={} label={label} reason=listener_already_running",
                    existing.root.display()
                ),
            );
            generations.insert(root_str, existing);
            return 1;
        }
        if existing.thread.join().is_err() {
            eprintln!("[ffi] previous IPC listener for {root_str} panicked");
        }
    }
    let handler: IpcHandlerSlot = std::sync::Arc::new(parking_lot::RwLock::new(
        std::sync::Arc::new(handler) as IpcHandler,
    ));
    let thread_handler = std::sync::Arc::clone(&handler);

    let root = PathBuf::from(&root_str);
    let thread_root = root.clone();
    let shutdown = std::sync::Arc::new(AtomicBool::new(false));
    let thread_shutdown = std::sync::Arc::clone(&shutdown);
    let thread = match std::thread::Builder::new()
        .name(format!("agent-doc-ipc-listener-{label}"))
        .spawn(move || {
            let result = agent_doc_ipc_io::start_listener_with_logger_until(
                &thread_root,
                move |message: &str| dispatch_ipc_message(&thread_handler, message),
                agent_doc_ops_log_io::log_op,
                thread_shutdown,
            );
            if let Err(error) = result {
                eprintln!("[ffi] IPC listener {label} error: {error}");
            }
        }) {
        Ok(thread) => thread,
        Err(error) => {
            eprintln!("[ffi] failed to spawn IPC listener {label}: {error}");
            return 0;
        }
    };
    generations.insert(
        root_str,
        IpcListenerGeneration {
            root,
            shutdown,
            thread,
            handler,
        },
    );
    1
}

fn stop_ipc_listener_generation(root_str: &str, timeout: std::time::Duration) -> bool {
    let Some(generation) = IPC_LISTENER_GENERATIONS.lock().remove(root_str) else {
        return true;
    };
    generation.shutdown.store(true, Ordering::SeqCst);
    let _ = agent_doc_ipc_io::wake_listener(&generation.root);
    let deadline = std::time::Instant::now() + timeout;
    while !generation.thread.is_finished() && std::time::Instant::now() < deadline {
        let _ = agent_doc_ipc_io::wake_listener(&generation.root);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if generation.thread.is_finished() {
        let _ = generation.thread.join();
        true
    } else {
        IPC_LISTENER_GENERATIONS
            .lock()
            .insert(root_str.to_string(), generation);
        false
    }
}

/// Stop and join one IPC socket listener.
///
/// # Safety
///
/// `project_root` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_stop_ipc_listener(project_root: *const c_char) -> c_int {
    let root_str = match unsafe { CStr::from_ptr(project_root) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    if !stop_ipc_listener_generation(root_str, std::time::Duration::from_secs(7)) {
        eprintln!("[ffi] timed out joining IPC listener for {root_str}");
        0
    } else {
        1
    }
}

/// Quiesce every writable/background resource owned by this native generation.
///
/// Returns `1` only after all IPC accept/connection threads and IPC connect
/// watchdog threads have joined and all cdylib-hosted CRDT replicas have been
/// dropped. A timeout returns `0`; the
/// caller must keep this generation loaded and may call
/// [`agent_doc_resume_after_reload_failure`] before restarting its listeners.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_quiesce_for_reload(timeout_ms: i64) -> i32 {
    let timeout = std::time::Duration::from_millis(timeout_ms.max(1) as u64);
    NATIVE_GENERATION_QUIESCING.store(true, Ordering::SeqCst);
    agent_doc_editor_surface_io::quiesce_for_reload();
    let mut generations = {
        let mut registry = IPC_LISTENER_GENERATIONS.lock();
        registry.drain().collect::<Vec<_>>()
    };
    for (_, generation) in &generations {
        generation.shutdown.store(true, Ordering::SeqCst);
        let _ = agent_doc_ipc_io::wake_listener(&generation.root);
    }

    let deadline = std::time::Instant::now() + timeout;
    while generations
        .iter()
        .any(|(_, generation)| !generation.thread.is_finished())
        && std::time::Instant::now() < deadline
    {
        for (_, generation) in &generations {
            if !generation.thread.is_finished() {
                let _ = agent_doc_ipc_io::wake_listener(&generation.root);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if generations
        .iter()
        .any(|(_, generation)| !generation.thread.is_finished())
    {
        let mut registry = IPC_LISTENER_GENERATIONS.lock();
        for (root, generation) in generations {
            registry.insert(root, generation);
        }
        NATIVE_GENERATION_QUIESCING.store(false, Ordering::SeqCst);
        agent_doc_editor_surface_io::resume_after_reload_failure();
        return 0;
    }
    for (_, generation) in generations.drain(..) {
        let _ = generation.thread.join();
    }
    // `#nativereloadhandoff`: every `wake_listener` above ran its connect on a
    // watchdog thread. Those are joined inline, but one abandoned on a connect
    // timeout may still be running this generation's code; it must exit before
    // the host may `dlclose` us.
    if !agent_doc_ipc_io::join_abandoned_connect_threads(deadline) {
        eprintln!(
            "[ffi] native generation quiesce timed out: {} IPC connect watchdog(s) still running",
            agent_doc_ipc_io::abandoned_connect_thread_count()
        );
        NATIVE_GENERATION_QUIESCING.store(false, Ordering::SeqCst);
        agent_doc_editor_surface_io::resume_after_reload_failure();
        return 0;
    }
    agent_doc_ffi::close_all_replicas_for_reload();
    1
}

/// Re-open a quiesced generation after the replacement library failed to load.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_resume_after_reload_failure() {
    NATIVE_GENERATION_QUIESCING.store(false, Ordering::SeqCst);
    agent_doc_editor_surface_io::resume_after_reload_failure();
}

/// Legacy ACK-content ABI retained only to fail old editor plugins closed.
///
/// Current editor plugins must publish lazily transport receipts through
/// `agent_doc_editor_patch_applied` / `agent_doc_editor_patch_rejected` and use
/// the capability-bearing editor content bridge below.
///
/// # Safety
///
/// `project_root` and `patch_id` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_write_ack_content(
    project_root: *const c_char,
    patch_id: *const c_char,
    content: *const c_char,
) -> i32 {
    let root_str = match unsafe { CStr::from_ptr(project_root) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let patch_id_str = match unsafe { CStr::from_ptr(patch_id) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let _ = content;
    eprintln!(
        "[ffi] incompatible editor plugin for {root_str}: agent_doc_write_ack_content is no longer supported for patch_id {}; update/reinstall the plugin so it publishes lazily transport receipts",
        &patch_id_str[..patch_id_str.len().min(8)]
    );
    0
}

fn record_lazily_visible_write_receipt(
    project_root: &Path,
    file: &Path,
    patch_id_str: &str,
    content_str: &str,
    source: &str,
) -> anyhow::Result<()> {
    mark_embedded_editor_host();
    let proof = record_visible_write_commit_candidate_from_ffi(
        project_root,
        file,
        patch_id_str,
        content_str,
        source,
    )?;
    eprintln!(
        "[ffi] lazily visible-write receipt recorded: patch_id {} model_revision={} candidate_hash={} source={}",
        &patch_id_str[..patch_id_str.len().min(8)],
        proof.model_revision,
        proof.commit_candidate_hash,
        source
    );
    Ok(())
}

fn record_visible_write_commit_candidate_from_ffi(
    project_root: &Path,
    file: &Path,
    patch_id: &str,
    candidate_content: &str,
    source: &str,
) -> anyhow::Result<agent_doc_state_backbone::VisibleWriteCommitCandidateProjection> {
    #[cfg(not(test))]
    {
        agent_doc_controller_io::project_controller::record_visible_write_commit_candidate_for_project_file(
            project_root,
            file,
            patch_id,
            candidate_content,
            source,
        )
    }
    #[cfg(test)]
    {
        agent_doc_controller_io::project_controller::record_visible_write_commit_candidate_for_test(
            project_root,
            file,
            patch_id,
            candidate_content,
            source,
        )
    }
}

fn record_editor_patch_receipt(
    file_path: &str,
    patch_id: &str,
    actor_generation: u64,
    rejected_reason: Option<&str>,
) -> i32 {
    mark_embedded_editor_host();
    let canonical = Path::new(file_path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(file_path));
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    let event_suffix = match rejected_reason {
        Some(reason) => format!(
            "editor-patch-rejected-{patch_id}-{actor_generation}-{}",
            agent_doc_hash::content_hash(reason)
        ),
        None => format!("editor-patch-applied-{patch_id}-{actor_generation}"),
    };
    let generation_event = StateEvent::new(
        format!("{document_hash}:editor-patch-generation-{patch_id}-{actor_generation}"),
        StateFact::OwnerGenerationChanged {
            document_hash: document_hash.clone(),
            owner: agent_doc_state_backbone::StateOwner::EditorIpcBridge,
            generation: actor_generation,
        },
    );
    let receipt_event_id = format!("{document_hash}:{event_suffix}");
    let fact = match rejected_reason {
        Some(reason) => StateFact::EditorPatchRejected {
            document_hash: document_hash.clone(),
            patch_id: patch_id.to_string(),
            actor_generation,
            reason: reason.to_string(),
        },
        None => StateFact::EditorPatchApplied {
            document_hash: document_hash.clone(),
            patch_id: patch_id.to_string(),
            actor_generation,
        },
    };
    let receipt_event = StateEvent::new(receipt_event_id, fact);
    {
        let mut ledger = state_ledger().lock();
        ledger.append(generation_event.clone());
        ledger.append(receipt_event.clone());
    }

    let Some(project_root) = agent_doc_project_root_io::project_root_containing(&canonical) else {
        eprintln!(
            "[state-projection] editor patch receipt rejected for {file_path}: no agent-doc project root found"
        );
        return 0;
    };
    if let Err(err) =
        append_editor_state_event_from_ffi(&project_root, &canonical, &generation_event)
    {
        eprintln!(
            "[state-projection] editor patch receipt rejected for {file_path}: durable generation append failed: {err}"
        );
        return 0;
    }
    if let Err(err) = append_editor_state_event_from_ffi(&project_root, &canonical, &receipt_event)
    {
        eprintln!(
            "[state-projection] editor patch receipt rejected for {file_path}: durable receipt append failed: {err}"
        );
        return 0;
    }
    1
}

fn append_editor_state_event_from_ffi(
    project_root: &Path,
    file: &Path,
    event: &StateEvent,
) -> anyhow::Result<bool> {
    #[cfg(not(test))]
    {
        agent_doc_controller_io::project_controller::publish_editor_state_event_existing(
            project_root,
            file,
            event,
        )
    }
    #[cfg(test)]
    {
        let _ = file;
        agent_doc_controller_io::project_controller::append_state_event_for_test(
            project_root,
            event,
        )
    }
}

/// Record that the editor applied a queued patch as a lazily transport receipt.
///
/// # Safety
///
/// `file_path` and `patch_id` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_patch_applied(
    file_path: *const c_char,
    patch_id: *const c_char,
    actor_generation: u64,
) -> i32 {
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(path) => path,
        Err(_) => return 0,
    };
    let patch = match unsafe { CStr::from_ptr(patch_id) }.to_str() {
        Ok(patch) => patch,
        Err(_) => return 0,
    };
    record_editor_patch_receipt(path, patch, actor_generation, None)
}

/// Record that the editor rejected a queued patch as a lazily transport receipt.
///
/// # Safety
///
/// `file_path`, `patch_id`, and `reason` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_patch_rejected(
    file_path: *const c_char,
    patch_id: *const c_char,
    actor_generation: u64,
    reason: *const c_char,
) -> i32 {
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(path) => path,
        Err(_) => return 0,
    };
    let patch = match unsafe { CStr::from_ptr(patch_id) }.to_str() {
        Ok(patch) => patch,
        Err(_) => return 0,
    };
    let rejection = match unsafe { CStr::from_ptr(reason) }.to_str() {
        Ok(reason) => reason,
        Err(_) => return 0,
    };
    record_editor_patch_receipt(path, patch, actor_generation, Some(rejection))
}

/// Record editor-applied content through one lazily receipt capability-bearing
/// ABI call.
///
/// This is the preferred editor endpoint when the content came from the live
/// editor buffer. The lazily/controller receipt is authoritative; file-backed
/// live-buffer sidecars are not written from this path.
///
/// # Safety
///
/// All pointers must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_content_applied_for_editor_v1(
    project_root: *const c_char,
    patch_id: *const c_char,
    file_path: *const c_char,
    content: *const c_char,
    editor_id: *const c_char,
    editor_kind: *const c_char,
    editor_version: *const c_char,
    capabilities_csv: *const c_char,
) -> i32 {
    let root_str = match unsafe { CStr::from_ptr(project_root) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let patch_id_str = match unsafe { CStr::from_ptr(patch_id) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(path) => path,
        Err(_) => return 0,
    };
    let text = match unsafe { CStr::from_ptr(content) }.to_str() {
        Ok(text) => text,
        Err(_) => return 0,
    };
    let _editor = match unsafe { CStr::from_ptr(editor_id) }.to_str() {
        Ok(editor) => editor,
        Err(_) => return 0,
    };
    let _kind = match unsafe { CStr::from_ptr(editor_kind) }.to_str() {
        Ok(kind) => kind,
        Err(_) => return 0,
    };
    let _version = match unsafe { CStr::from_ptr(editor_version) }.to_str() {
        Ok(version) => version,
        Err(_) => return 0,
    };
    let capabilities_raw = match unsafe { CStr::from_ptr(capabilities_csv) }.to_str() {
        Ok(capabilities) => capabilities,
        Err(_) => return 0,
    };
    let capabilities: Vec<&str> = capabilities_raw
        .split(',')
        .map(str::trim)
        .filter(|capability| !capability.is_empty())
        .collect();
    if !capabilities.contains(
        &agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
    ) {
        eprintln!(
            "[ffi] incompatible editor plugin for {path}: agent_doc_editor_content_applied_for_editor_v1 requires {}; update/reinstall the plugin so it publishes editor_patch_applied/editor_patch_rejected lazily receipts",
            agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY
        );
        return 0;
    }

    if let Err(err) = record_lazily_visible_write_receipt(
        Path::new(root_str),
        Path::new(path),
        patch_id_str,
        text,
        "editor_patch_applied_for_editor_v2",
    ) {
        eprintln!("[ffi] consolidated lazily receipt event failed for {path}: {err}");
        return 0;
    }
    eprintln!(
        "[ffi] lazily content proof recorded via CRDT/controller authority: {} bytes for patch_id {}",
        text.len(),
        &patch_id_str[..patch_id_str.len().min(8)]
    );
    1
}

/// Legacy ACK-content ABI retained only to fail old editor plugins closed.
///
/// # Safety
///
/// All pointers must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_write_ack_content_for_editor_v2(
    _project_root: *const c_char,
    patch_id: *const c_char,
    file_path: *const c_char,
    _content: *const c_char,
    _editor_id: *const c_char,
    _editor_kind: *const c_char,
    _editor_version: *const c_char,
    _capabilities_csv: *const c_char,
) -> i32 {
    let patch_id_str = match unsafe { CStr::from_ptr(patch_id) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let path = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(path) => path,
        Err(_) => return 0,
    };
    eprintln!(
        "[ffi] incompatible editor plugin for {path}: agent_doc_write_ack_content_for_editor_v2 is no longer supported for patch_id {}; update/reinstall the plugin so it publishes lazily transport receipts",
        &patch_id_str[..patch_id_str.len().min(8)]
    );
    0
}

/// Return true when the current disk file still matches committed `HEAD` and
/// that committed document already contains the incoming response patch body.
///
/// This gives editor plugins a safe late-replay gate: a stale File Cache
/// Conflict accept should no-op only when both disk and HEAD prove that the
/// response is already committed. If disk has drifted away from HEAD, the
/// plugin must not use HEAD alone as proof because the patch may be needed to
/// restore a stale editor buffer.
///
/// # Safety
///
/// `file_path` and `content` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_patch_content_already_committed(
    file_path: *const c_char,
    content: *const c_char,
) -> i32 {
    let file = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(s) => std::path::PathBuf::from(s),
        Err(_) => return 0,
    };
    let patch_content = match unsafe { CStr::from_ptr(content) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let Some(head) = ffi_show_head(&file) else {
        return 0;
    };
    let Ok(current) = std::fs::read_to_string(&file) else {
        return 0;
    };
    if ffi_normalize_transient_agent_doc_markers(&current)
        != ffi_normalize_transient_agent_doc_markers(&head)
    {
        return 0;
    }
    ffi_response_already_applied(&head, patch_content) as i32
}

fn ffi_show_head(file: &std::path::Path) -> Option<String> {
    let parent = file.parent()?;
    let root = std::process::Command::new("git")
        .current_dir(parent)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|stdout| std::path::PathBuf::from(stdout.trim()))?;
    let relative = file.strip_prefix(&root).ok()?;
    let spec = format!("HEAD:{}", relative.to_string_lossy());
    std::process::Command::new("git")
        .current_dir(root)
        .args(["show", &spec])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
}

/// Recent prior-commit blob contents of `file` (newest first, up to `limit`
/// commits that touched the file). Used by the reconnect staleness check
/// (`#yzer`) to prove an editor buffer is stale committed content rather than
/// unsynced user edits. Best-effort: returns an empty vec on any git failure.
fn ffi_show_prior_blobs(file: &std::path::Path, limit: usize) -> Vec<String> {
    let Some(parent) = file.parent() else {
        return Vec::new();
    };
    let Some(root) = std::process::Command::new("git")
        .current_dir(parent)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|stdout| std::path::PathBuf::from(stdout.trim()))
    else {
        return Vec::new();
    };
    let Ok(relative) = file.strip_prefix(&root) else {
        return Vec::new();
    };
    let rel = relative.to_string_lossy().to_string();
    let commits = std::process::Command::new("git")
        .current_dir(&root)
        .args([
            "log",
            &format!("-n{limit}"),
            "--format=%H",
            "--",
            rel.as_str(),
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .unwrap_or_default();
    commits
        .lines()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .filter_map(|commit| {
            let spec = format!("{commit}:{rel}");
            std::process::Command::new("git")
                .current_dir(&root)
                .args(["show", &spec])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
        })
        .collect()
}

/// Decide how an editor plugin should reconcile its buffer with disk when it
/// (re)connects its IPC listener, and return the disk content to apply when a
/// re-read is warranted (`#yzer` / `#evmhplugin`).
///
/// Returns a JSON object (free with [`agent_doc_free_string`]):
/// ```json
/// {"decision": "reread_disk" | "keep_buffer" | "in_sync", "content": "<disk>"}
/// ```
/// `content` is present only for `reread_disk`. On any error the result is
/// `{"decision":"keep_buffer"}` (fail safe — never clobber the buffer on
/// uncertainty). Emits a `reconnect_buffer_decision` marker to the document's
/// `ops.log` so the path is verifiable from the logs.
///
/// # Safety
///
/// `project_root`, `file_path`, and `buffer_content` must be valid,
/// NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reconnect_buffer_decision(
    project_root: *const c_char,
    file_path: *const c_char,
    buffer_content: *const c_char,
) -> *mut c_char {
    use agent_doc_document_realtime::write_policy::{
        ReconnectBufferDecision, decide_reconnect_buffer,
    };
    let keep = || {
        CString::new(r#"{"decision":"keep_buffer"}"#)
            .unwrap()
            .into_raw()
    };
    let (Ok(file), Ok(buffer)) = (
        unsafe { CStr::from_ptr(file_path) }.to_str(),
        unsafe { CStr::from_ptr(buffer_content) }.to_str(),
    ) else {
        return keep();
    };
    let _ = project_root; // root is derived from the file's git toplevel
    let file_path_buf = std::path::PathBuf::from(file);
    let Ok(disk) = std::fs::read_to_string(&file_path_buf) else {
        return keep();
    };

    // Trailing-whitespace tolerant comparison: editor buffers routinely differ
    // from git blobs only by a trailing newline.
    let norm = |s: &str| s.trim_end().to_string();
    let buffer_n = norm(buffer);
    let disk_n = norm(&disk);

    let buffer_matches_disk = buffer_n == disk_n;
    let head = ffi_show_head(&file_path_buf);
    let disk_is_committed_head = head.as_deref().map(norm) == Some(disk_n.clone());
    let buffer_matches_prior_commit = ffi_show_prior_blobs(&file_path_buf, 10)
        .iter()
        .any(|blob| norm(blob) == buffer_n);

    let decision = decide_reconnect_buffer(
        buffer_matches_disk,
        disk_is_committed_head,
        buffer_matches_prior_commit,
    );

    agent_doc_ops_log_io::log_op(
        &file_path_buf,
        &format!(
            "reconnect_buffer_decision decision={} buffer_matches_disk={} disk_is_head={} buffer_is_prior_commit={} #yzer",
            decision.as_str(),
            buffer_matches_disk,
            disk_is_committed_head,
            buffer_matches_prior_commit,
        ),
    );

    let json = match decision {
        ReconnectBufferDecision::RereadDisk => serde_json::json!({
            "decision": decision.as_str(),
            "content": disk,
        }),
        _ => serde_json::json!({ "decision": decision.as_str() }),
    };
    match CString::new(json.to_string()) {
        Ok(c) => c.into_raw(),
        Err(_) => keep(),
    }
}

/// Record one real editor operation for op-capture (`#qnodemerge4wire` part 2).
///
/// The FFI-first ingestion point the thin editor reporters (JetBrains
/// `DocumentListener.documentChanged`, VS Code `onDidChangeTextDocument`) call to
/// feed the editor's *real* operations to the merge instead of a Myers
/// diff-guess. A replacement is reported as a `delete` followed by an `insert`.
///
/// `op_kind` is `"insert"` or `"delete"`. For `"insert"`, `insert_text` is the
/// inserted text and `delete_len` is ignored. For `"delete"`, `delete_len` is the
/// number of bytes removed at `offset` and `insert_text` may be null. `offset`
/// and `delete_len` are byte offsets/lengths into the buffer the op was captured
/// against, whose text hashes to `base_hash` (see
/// [`agent_doc_hash::content_hash`]). A later merge trusts
/// the op only when its resolved base hashes to the same value; otherwise the op
/// is silently disqualified and the merge falls back to the diff-guess (never
/// worse than today).
///
/// Returns `1` when the op was durably recorded, `0` on any error (bad UTF-8,
/// unknown kind, negative offset/len, or I/O failure) so the reporter can fall
/// back to the diff-guess path.
///
/// # Safety
///
/// `file_path`, `base_hash`, and `op_kind` must be valid, NUL-terminated UTF-8
/// strings. `insert_text` may be null (for deletes) or a valid NUL-terminated
/// UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_record_editor_op(
    file_path: *const c_char,
    base_hash: *const c_char,
    op_kind: *const c_char,
    offset: i64,
    insert_text: *const c_char,
    delete_len: i64,
) -> i32 {
    let (Ok(file), Ok(base), Ok(kind)) = (
        unsafe { CStr::from_ptr(file_path) }.to_str(),
        unsafe { CStr::from_ptr(base_hash) }.to_str(),
        unsafe { CStr::from_ptr(op_kind) }.to_str(),
    ) else {
        eprintln!("[op-capture] agent_doc_record_editor_op: non-UTF-8 argument; ignoring op");
        return 0;
    };
    let Ok(offset) = usize::try_from(offset) else {
        eprintln!("[op-capture] agent_doc_record_editor_op: negative offset {offset}; ignoring op");
        return 0;
    };
    let file_path_buf = std::path::PathBuf::from(file);

    let op = match kind {
        "insert" => {
            if insert_text.is_null() {
                eprintln!(
                    "[op-capture] agent_doc_record_editor_op: insert with null text; ignoring op"
                );
                return 0;
            }
            let Ok(text) = unsafe { CStr::from_ptr(insert_text) }.to_str() else {
                eprintln!(
                    "[op-capture] agent_doc_record_editor_op: non-UTF-8 insert text; ignoring op"
                );
                return 0;
            };
            agent_doc_merge::crdt::EditorOp::Insert {
                offset,
                text: text.to_string(),
            }
        }
        "delete" => {
            let Ok(len) = usize::try_from(delete_len) else {
                eprintln!(
                    "[op-capture] agent_doc_record_editor_op: negative delete_len {delete_len}; ignoring op"
                );
                return 0;
            };
            agent_doc_merge::crdt::EditorOp::Delete { offset, len }
        }
        other => {
            eprintln!(
                "[op-capture] agent_doc_record_editor_op: unknown op_kind {other:?}; ignoring"
            );
            return 0;
        }
    };

    let op_log_summary = match &op {
        agent_doc_merge::crdt::EditorOp::Insert { text, .. } => format!(
            "insert_bytes={} insert_non_ascii={}",
            text.len(),
            !text.is_ascii()
        ),
        agent_doc_merge::crdt::EditorOp::Delete { len, .. } => {
            format!("delete_len={len}")
        }
    };

    match agent_doc_op_capture_io::record_editor_ops_retaining(&file_path_buf, base, vec![op]) {
        Ok(agent_doc_op_capture_io::EditorOpsRecordOutcome::Retained {
            pending_batches,
            cause,
        }) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "editor_ops_retained count=1 kind={kind} pending={pending_batches} cause={cause} #editoropscheckpointfail"
                ),
            );
            1
        }
        Ok(agent_doc_op_capture_io::EditorOpsRecordOutcome::Recorded) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "{} kind={kind} offset={offset} {op_log_summary} base={} #qnodemerge4wire",
                    OpsLogEvent::EditorOpRecorded,
                    base.get(..12).unwrap_or(base),
                ),
            );
            1
        }
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "{} kind={kind} error={e:#} #qnodemerge4wire",
                    OpsLogEvent::EditorOpRecordFailed
                ),
            );
            0
        }
    }
}

/// Record an ordered editor-op burst in one bounded state-ledger transaction.
///
/// `ops_json` is either a JSON array of [`agent_doc_merge::crdt::EditorOp`]
/// values, e.g. `[{"kind":"insert","offset":3,"text":"x"}]` (legacy, no lineage
/// evidence), or a lineage-attested burst (`#keylogrebase`):
/// `{"pre_hash":"<sha256 of the buffer before the first op>",
///   "post_hash":"<sha256 of the buffer after the last op>","ops":[...]}`.
/// With lineage the ledger labels the ops with the text they were typed into
/// (`pre_hash`) unless they continue the active epoch from exactly its attested
/// tip; `base_hash` is then only the editor's view of the merge baseline. That
/// view lags the editor after every non-operator projection until the next
/// commit checkpoint, which is how a compaction left the ledger labelled with
/// the pre-compaction hash (`merge_base=97b41a5fa5b6`, 2026-10-15). Returns `1` when the
/// complete batch was durably recorded, or was retained for in-order retry by
/// the binary after a transient controller/store failure
/// (`#editoropscheckpointfail`), and `0` on malformed input or a definitive
/// rejection. The caller can safely fall back to the diff-guess path on `0`.
///
/// # Safety
///
/// `file_path`, `base_hash`, and `ops_json` must be valid, NUL-terminated UTF-8
/// strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_record_editor_ops_json(
    file_path: *const c_char,
    base_hash: *const c_char,
    ops_json: *const c_char,
) -> i32 {
    let (Ok(file), Ok(base), Ok(ops_json)) = (
        unsafe { CStr::from_ptr(file_path) }.to_str(),
        unsafe { CStr::from_ptr(base_hash) }.to_str(),
        unsafe { CStr::from_ptr(ops_json) }.to_str(),
    ) else {
        eprintln!(
            "[op-capture] agent_doc_record_editor_ops_json: non-UTF-8 argument; ignoring batch"
        );
        return 0;
    };
    let Some((ops, lineage)) = parse_editor_ops_batch_json(ops_json) else {
        eprintln!(
            "[op-capture] agent_doc_record_editor_ops_json: malformed ops JSON; ignoring batch"
        );
        return 0;
    };
    if ops.is_empty() {
        return 1;
    }

    let file_path_buf = std::path::PathBuf::from(file);
    let op_count = ops.len();
    // `#opcaptureliveread`: carry the same per-op byte summary the merge consumer
    // renders. Without it the batch marker proved only that N ops were recorded, so
    // `verify-op-capture --expect-cafe-demo` — documented for live JB/VS Code plugin
    // tests — could be satisfied ONLY by the one-op FFI the JetBrains TypingTracker
    // never calls. Same false-negative shape as `#opcaptureverifybatchproducer`.
    let op_log_summary = agent_doc_merge::crdt::summarize_editor_ops_for_log(&ops);
    let base_receipt = agent_doc_op_capture_io::editor_ops_base_receipt(base, lineage.as_ref());
    match agent_doc_op_capture_io::record_editor_ops_retaining_with_lineage(
        &file_path_buf,
        base,
        ops,
        lineage,
    ) {
        Ok(agent_doc_op_capture_io::EditorOpsRecordOutcome::Retained {
            pending_batches,
            cause,
        }) => {
            // `#editoropscheckpointfail`: not yet recorded, but owned by the
            // binary's in-order retry drainer, which writes the matching
            // `editor_ops_recorded ... retained_retry=true` receipt.
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "editor_ops_retained count={op_count} {base_receipt} pending={pending_batches} transaction=batch cause={cause} #qbasehashmemo #editoropscheckpointfail",
                ),
            );
            1
        }
        Ok(agent_doc_op_capture_io::EditorOpsRecordOutcome::Recorded) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "editor_ops_recorded count={op_count} {base_receipt} transaction=batch {op_log_summary} #qbasehashmemo",
                ),
            );
            1
        }
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "editor_ops_record_failed count={op_count} transaction=batch error={error:#} #qbasehashmemo"
                ),
            );
            0
        }
    }
}

/// Run the component-marker check on the editor buffer before a captured
/// editor-op burst is recorded (`#componentownclose`, gap 1 of the
/// todo-collapse fix).
///
/// [`agent_doc_record_editor_ops_json`] carries only offsets and lengths, so it
/// cannot see that a deleted range held a `<!-- agent:NAME -->` /
/// `<!-- /agent:NAME -->` marker. The editor passes the text the burst was typed
/// into (`pre_text`) and the buffer it produced (`post_text`), and this applies
/// the live relay fence's own predicate
/// ([`agent_doc_crdt_relay_io::edit_removed_component_marker`]). An edit that
/// removed a marker writes the `⚠ agent-doc:` marker diagnostic the editor
/// status label renders; an edit that made the markers pair again clears it.
/// The editor text is never changed and the burst is still recorded.
///
/// Returns `0` when the burst left the component structure unchanged, `1`
/// when it removed a marker (diagnostic shown), `2` when it repaired the
/// markers (diagnostic cleared), and `-1` on invalid UTF-8 or a caught panic.
///
/// # Safety
///
/// `file_path`, `pre_text`, and `post_text` must be valid, NUL-terminated
/// UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_check_editor_ops_component_markers(
    file_path: *const c_char,
    pre_text: *const c_char,
    post_text: *const c_char,
) -> i32 {
    if file_path.is_null() || pre_text.is_null() || post_text.is_null() {
        return -1;
    }
    let (Ok(file), Ok(before), Ok(after)) = (
        unsafe { CStr::from_ptr(file_path) }.to_str(),
        unsafe { CStr::from_ptr(pre_text) }.to_str(),
        unsafe { CStr::from_ptr(post_text) }.to_str(),
    ) else {
        eprintln!(
            "[op-capture] agent_doc_check_editor_ops_component_markers: non-UTF-8 argument; skipping check"
        );
        return -1;
    };
    let file = std::path::PathBuf::from(file);
    let mut code = -1;
    catch_ffi_void("agent_doc_check_editor_ops_component_markers", || {
        code = agent_doc_crdt_relay_io::check_editor_ops_component_markers(&file, before, after)
            .code();
    });
    code
}

/// Decode the `ops_json` argument of [`agent_doc_record_editor_ops_json`]: a
/// bare op array (legacy, no lineage) or a lineage-attested burst object
/// (`#keylogrebase`). `None` when it is neither, or when an attested burst
/// leaves either hash empty -- an attestation that names no text proves nothing.
fn parse_editor_ops_batch_json(
    ops_json: &str,
) -> Option<(
    Vec<agent_doc_merge::crdt::EditorOp>,
    Option<agent_doc_state_backbone::EditorOpBurstLineage>,
)> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Batch {
        Legacy(Vec<agent_doc_merge::crdt::EditorOp>),
        Attested {
            pre_hash: String,
            post_hash: String,
            ops: Vec<agent_doc_merge::crdt::EditorOp>,
        },
    }
    match serde_json::from_str::<Batch>(ops_json).ok()? {
        Batch::Legacy(ops) => Some((ops, None)),
        Batch::Attested {
            pre_hash,
            post_hash,
            ops,
        } => {
            if pre_hash.is_empty() || post_hash.is_empty() {
                return None;
            }
            Some((
                ops,
                Some(agent_doc_state_backbone::EditorOpBurstLineage {
                    pre_hash,
                    post_hash,
                }),
            ))
        }
    }
}

/// Per-document coalescing of identical op-capture refusals (GH #242).
static OP_CAPTURE_REFUSAL_COALESCER: std::sync::LazyLock<
    parking_lot::Mutex<crate::op_capture_refusal_coalesce::RefusalCoalescer>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(Default::default()));

/// Record why an editor refused to hand a captured operator burst to op capture.
///
/// `#opcapturedormant`: every early return in the JetBrains `TypingTracker`
/// reporter chain used to be silent, so a dormant ledger read as
/// *zero recorded ops AND zero failures* — indistinguishable from "the operator
/// never typed". Neither `editor_ops_recorded` nor `editor_ops_record_failed` is
/// written when the burst never reaches [`agent_doc_record_editor_ops_json`], so
/// the refusal itself has to be a receipt.
///
/// `reason` is a stable snake_case token (`all_ops_non_operator`,
/// `shadow_replay_mismatch`, `doc_advanced_during_drain`,
/// `base_hash_unavailable`); `detail` is free-form diagnostic context and may be
/// empty. Returns `1` when the receipt was accepted (written, or folded into a
/// coalesced repeat count) and `0` on invalid UTF-8.
///
/// Identical `(reason, detail)` refusals for one path inside
/// `REFUSAL_COALESCE_WINDOW` are counted instead of written, and skip the
/// `doc_advanced_during_drain` activity refresh (GH #242); the next emission
/// carries `coalesced_repeats=<n>`.
///
/// # Safety
///
/// `file_path`, `reason`, and `detail` must be valid, NUL-terminated UTF-8
/// strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_log_editor_op_capture_refusal(
    file_path: *const c_char,
    reason: *const c_char,
    detail: *const c_char,
) -> i32 {
    let (Ok(file), Ok(reason), Ok(detail)) = (
        unsafe { CStr::from_ptr(file_path) }.to_str(),
        unsafe { CStr::from_ptr(reason) }.to_str(),
        unsafe { CStr::from_ptr(detail) }.to_str(),
    ) else {
        eprintln!(
            "[op-capture] agent_doc_log_editor_op_capture_refusal: non-UTF-8 argument; dropping receipt"
        );
        return 0;
    };
    let file_path_buf = std::path::PathBuf::from(file);
    // GH #242: an editor reporter that re-refuses the same burst in a loop must not
    // write one `ops.log` line and one Lazily actor round trip per attempt. The
    // first refusal of a run is the receipt; identical repeats inside the window
    // are counted and surface as `coalesced_repeats=<n>` on the next emission.
    let admission = OP_CAPTURE_REFUSAL_COALESCER.lock().admit(
        &file_path_buf,
        reason,
        detail,
        std::time::Instant::now(),
    );
    let RefusalAdmission::Emit {
        coalesced_repeats,
        flushed,
    } = admission
    else {
        return 1;
    };
    if let Some(run) = flushed {
        agent_doc_ops_log_io::log_op(
            &file_path_buf,
            &format!(
                "{} reason={} detail={} coalesced_repeats={} #opcapturedormant",
                OpsLogEvent::EditorOpCaptureRefused,
                sanitize_op_capture_refusal_field(&run.reason),
                sanitize_op_capture_refusal_field(&run.detail),
                run.suppressed,
            ),
        );
    }
    let repeats_field = if coalesced_repeats > 0 {
        format!(" coalesced_repeats={coalesced_repeats}")
    } else {
        String::new()
    };
    agent_doc_ops_log_io::log_op(
        &file_path_buf,
        &format!(
            "{} reason={} detail={}{} #opcapturedormant",
            OpsLogEvent::EditorOpCaptureRefused,
            sanitize_op_capture_refusal_field(reason),
            sanitize_op_capture_refusal_field(detail),
            repeats_field,
        ),
    );
    if reason == "doc_advanced_during_drain"
        && let Err(error) = agent_doc_op_capture_io::refresh_op_capture_activity(&file_path_buf)
    {
        agent_doc_ops_log_io::log_op(
            &file_path_buf,
            &format!(
                "editor_op_capture_activity_refresh_failed reason=doc_advanced_during_drain error={} #opcapturedormant",
                sanitize_op_capture_refusal_field(&format!("{error:#}")),
            ),
        );
    }
    1
}

/// Record the positive evidence a captured operator burst was handed over.
///
/// `#opcaptureliveread`: the refusal receipt
/// ([`agent_doc_log_editor_op_capture_refusal`]) made a *dormant* ledger
/// diagnosable, but a ledger that DOES record still proved the four facts
/// `verify-op-capture` depends on only by the absence of a refusal. Absence of a
/// refusal is not evidence: a reporter whose listener never ran writes neither,
/// and reading "no refusal" as "all four held" is the same inversion
/// `#idlerevisionreactive` names. So the success path states them.
///
/// The four facts, in the order the reporter resolves them:
/// - `epoch_generation` — the live op-capture epoch the burst belongs to. A
///   captured burst is replayable only while its path is still at the epoch it was
///   captured in, because every remote/agent projection closes the epoch first
///   ([`agent_doc_clear_editor_op_epoch`]). `-1` when the reporter holds none,
///   logged as `unknown`. This is the generation that bounds the burst's validity,
///   not a count of live editors — the reporter cannot observe the latter without
///   a controller round trip per burst, which is exactly the load
///   `#idlerevisionreactive` forbids on a hot path.
/// - `operator_ops` / `non_operator_ops` — the `isOperatorDocumentEvent`
///   classification split across the drained burst.
/// - `shadow_replay_agreed` — whether the recorded ops reconstructed the reported
///   buffer (`prepareEditorOpReports` returned reports rather than `null`).
/// - `base_hash` — the merge base the ops are stamped against; empty or NULL is
///   logged as `unavailable`.
///
/// Returns `1` when the receipt was written and `0` on invalid UTF-8.
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string. `base_hash` may be
/// NULL; when non-NULL it must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_log_editor_op_capture_proof(
    file_path: *const c_char,
    epoch_generation: i64,
    operator_ops: i64,
    non_operator_ops: i64,
    shadow_replay_agreed: i32,
    base_hash: *const c_char,
) -> i32 {
    let Ok(file) = unsafe { CStr::from_ptr(file_path) }.to_str() else {
        eprintln!(
            "[op-capture] agent_doc_log_editor_op_capture_proof: non-UTF-8 file path; dropping receipt"
        );
        return 0;
    };
    let base = if base_hash.is_null() {
        None
    } else {
        match unsafe { CStr::from_ptr(base_hash) }.to_str() {
            Ok(base) => Some(base),
            Err(_) => {
                eprintln!(
                    "[op-capture] agent_doc_log_editor_op_capture_proof: non-UTF-8 base hash; dropping receipt"
                );
                return 0;
            }
        }
    };
    let file_path_buf = std::path::PathBuf::from(file);
    let generation = if epoch_generation < 0 {
        "unknown".to_string()
    } else {
        epoch_generation.to_string()
    };
    let merge_base = match base {
        Some(base) if !base.is_empty() => base.get(..12).unwrap_or(base).to_string(),
        _ => "unavailable".to_string(),
    };
    agent_doc_ops_log_io::log_op(
        &file_path_buf,
        &format!(
            "{} epoch_generation={generation} operator_ops={operator_ops} \
             non_operator_ops={non_operator_ops} shadow_replay={} merge_base={merge_base} \
             #opcaptureliveread",
            OpsLogEvent::EditorOpCaptureProof,
            if shadow_replay_agreed != 0 {
                "agreed"
            } else {
                "disagreed"
            },
        ),
    );
    1
}

/// Keep one ops-log receipt on one line with parseable `key=value` fields.
fn sanitize_op_capture_refusal_field(value: &str) -> String {
    let collapsed: String = value
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect();
    if collapsed.is_empty() {
        "none".to_string()
    } else {
        collapsed
    }
}

/// Close the current editor-op epoch before applying a non-operator projection.
///
/// Captured operator operations are meaningful only within one uninterrupted
/// editor frontier. A remote/agent mutation changes that frontier even when the
/// CRDT merge base sidecar has not advanced yet; retaining the old sidecar would
/// concatenate later operator edits onto an obsolete base. Editor integrations
/// call this immediately before applying any non-operator text mutation.
///
/// Returns `1` when the epoch was cleared (including an already-empty epoch), or
/// `0` for invalid UTF-8 / I/O failure.
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_clear_editor_op_epoch(file_path: *const c_char) -> i32 {
    let Ok(file) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        eprintln!("[op-capture] agent_doc_clear_editor_op_epoch: non-UTF-8 path; retaining epoch");
        return 0;
    };
    let file_path_buf = std::path::PathBuf::from(file);
    match agent_doc_op_capture_io::clear_op_capture_for_editor_projection(&file_path_buf) {
        Ok(()) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                "editor_op_epoch_closed cause=non_operator_projection action=cleared",
            );
            1
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!("editor_op_epoch_close_failed cause=non_operator_projection error={err}"),
            );
            0
        }
    }
}

/// Compute the `base_hash` the editor op reporters must stamp on captured ops
/// (`#qnodemerge4wire`) so the write-time merge accepts them — the SHA256 hex of
/// the same CRDT merge base text [`agent_doc_merge_io::merge_contents_crdt_with_ops`]
/// resolves. The reporter calls this once per edit (cheap; the editor offsets it
/// pairs with are relative to this base) and passes the result to
/// [`agent_doc_record_editor_op`].
///
/// Returns a NUL-terminated string (the empty-text hash when no snapshot/CRDT
/// base exists yet), or null on a bad path / resolution error so the reporter
/// skips op capture for this edit and the merge falls back to the diff-guess —
/// never worse than today. Caller must free with `agent_doc_free_string`.
///
/// `#basehashsilentnull`: a null return used to name its cause only on the
/// cdylib's stderr, which a JetBrains IDE discards — so the reporter wrote
/// `editor_op_capture_refused reason=base_hash_unavailable ... base_hash=null`
/// and the cause was unobservable from anywhere an operator or agent can read.
/// Observed live 2026-09-28: 16 such refusals across two repositories with zero
/// `editor_ops_recorded` ever written, and no diagnosis available for any of
/// them. The failure is now a typed ops.log receipt beside the refusal that
/// quotes it.
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_document_base_hash(file_path: *const c_char) -> *mut c_char {
    let Ok(path) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        eprintln!("[op-capture] agent_doc_document_base_hash: non-UTF-8 path; returning null");
        return std::ptr::null_mut();
    };
    let file_path_buf = std::path::PathBuf::from(path);
    match ffi_document_base_hash(&file_path_buf) {
        Ok(hash) => CString::new(hash)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                &file_path_buf,
                &format!(
                    "{} error={} #basehashsilentnull",
                    OpsLogEvent::EditorOpBaseHashUnresolved,
                    sanitize_op_capture_refusal_field(&format!("{e:#}")),
                ),
            );
            eprintln!("[op-capture] agent_doc_document_base_hash: {e}; returning null");
            std::ptr::null_mut()
        }
    }
}

/// Resolve the merge base hash for `doc` from whichever plane this process is
/// allowed to read.
///
/// `#basehashforbiddenstatedb`: every shipped cdylib entrypoint calls
/// [`mark_embedded_editor_host`], which permanently forbids `state.db`
/// connections for the process — an IDE must consume the controller's
/// projection, never map its WAL. `load_document_baseline` opens `state.db`
/// directly, so inside a JetBrains IDE the base-hash resolver could not succeed
/// **once**: `open_state_db` refused, the reporter got null, and the batch
/// op-capture path was structurally dead. Observed 2026-09-28 across two
/// repositories: 16 `base_hash_unavailable` refusals, zero `editor_ops_recorded`
/// and zero `editor_op_capture_proof` in the whole history of either ops.log.
///
/// An embedded host therefore reads the same baseline over the controller's
/// projection plane. Both planes report "no document state yet" the same way —
/// an absent projection or an absent merge baseline is the empty baseline, which
/// is exactly the base the write-time merge resolves for an unseeded document —
/// so a cold document still stamps the matching hash rather than failing.
fn ffi_document_base_hash(doc: &std::path::Path) -> anyhow::Result<String> {
    ffi_document_base_hash_on_plane(
        doc,
        agent_doc_sqlite::state_store::state_db_connections_forbidden_for_process(),
    )
}

/// [`ffi_document_base_hash`] with the plane named explicitly.
///
/// The embedded-host flag is a process-global latch, so taking it as an argument
/// is what lets a test exercise the editor plane without forbidding `state.db`
/// for every other test sharing the process.
fn ffi_document_base_hash_on_plane(
    doc: &std::path::Path,
    state_db_forbidden: bool,
) -> anyhow::Result<String> {
    let resolve_base_state = |_doc: &std::path::Path, baseline: &str| -> anyhow::Result<Vec<u8>> {
        Ok(agent_doc_merge::crdt::CrdtDoc::from_text(baseline).encode_state())
    };
    if !state_db_forbidden {
        return agent_doc_op_capture_io::current_base_hash_with(doc, resolve_base_state);
    }
    // `#keystrokeproportional`: the reporter asks once per typing pause. The
    // merge base text round-trips through `CrdtDoc` unchanged
    // (`from_text(b).encode_state()` is `b`'s bytes and decodes back to `b`), so
    // the base hash IS the checkpointed baseline's content hash. Read that
    // digest instead of the whole document projection (the baseline text plus
    // every closeout and visible-write image: 4.7 MB of JSON for a 1 MB
    // document) and hashing the baseline again.
    let project_root = agent_doc_project_root_io::project_root_or_file_parent(doc)?;
    Ok(
        agent_doc_controller_io::project_controller::editor_document_digest_existing(
            &project_root,
            doc,
        )?
        .and_then(|digest| digest.merge_baseline)
        .map(|baseline| baseline.content_hash)
        .unwrap_or_else(|| agent_doc_hash::content_hash("")),
    )
}

fn ffi_normalize_transient_agent_doc_markers(content: &str) -> String {
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("<!-- agent:boundary:") {
                return None;
            }
            let stripped = if (trimmed.starts_with('#') || trimmed.starts_with("**"))
                && line.ends_with(" (HEAD)")
            {
                line.strip_suffix(" (HEAD)").unwrap_or(line)
            } else {
                line
            };
            Some(stripped.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ffi_response_already_applied(doc: &str, response: &str) -> bool {
    let response_lines = ffi_normalized_response_lines(response);
    if response_lines.is_empty() {
        return false;
    }
    let doc_lines = ffi_normalized_response_lines(doc);
    doc_lines
        .windows(response_lines.len())
        .any(|window| window == response_lines.as_slice())
}

fn ffi_normalized_response_lines(content: &str) -> Vec<String> {
    content
        .lines()
        .filter_map(ffi_normalize_response_line)
        .collect()
}

fn ffi_normalize_response_line(line: &str) -> Option<String> {
    let raw = line.trim_end_matches('\r');
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<!-- patch:")
        || trimmed.starts_with("<!-- /patch:")
        || trimmed.starts_with("<!-- agent:")
        || trimmed.starts_with("<!-- /agent:")
    {
        return None;
    }
    if let Some(stripped) = raw.strip_suffix(" (HEAD)") {
        let trimmed = stripped.trim_start();
        if trimmed.starts_with("### Re:") || trimmed.starts_with("**Re:") && trimmed.ends_with("**")
        {
            return Some(stripped.to_string());
        }
    }
    let trimmed_start = raw.trim_start();
    if let Some(stripped) = trimmed_start.strip_prefix("❯ ") {
        let indent_len = raw.len() - trimmed_start.len();
        return Some(format!("{}{}", &raw[..indent_len], stripped));
    }
    Some(raw.to_string())
}

/// Commit the document at `file_path` to git (Fix 4: plugin post-apply commit).
///
/// Defense-in-depth guarantee: editor plugins call this after successfully applying
/// a patch so the agent response is committed even when the shell-side `--commit`
/// was skipped (e.g., IPC timeout path). Uses a minimal inline git flow rather than
/// the full `git::commit` (which lives in the binary crate) — stages the document
/// file and commits with a timestamp message.
///
/// Returns `true` on success, `false` on failure (null pointer, invalid UTF-8, git error).
///
/// # Safety
///
/// `file_path` must be a valid NUL-terminated UTF-8 string, or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_commit(file_path: *const c_char) -> i32 {
    if file_path.is_null() {
        return 0;
    }
    let path_str = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let path = std::path::Path::new(path_str);
    ffi_git_commit(path) as i32
}

/// Minimal git commit for the FFI context (no full git module dependency).
/// Stages the snapshot if present (via hash-object + update-index), falls back
/// to `git add`, then commits. Skips hooks, HEAD markers, and ops logging — those
/// live in the binary's git::commit. This is a best-effort backstop only.
fn ffi_git_commit(file: &std::path::Path) -> bool {
    let parent = file.parent().unwrap_or(file);
    // Unset git env vars inherited from parent hooks (GIT_DIR etc.) so git
    // discovers the correct repo from current_dir rather than the outer repo.
    let git_root_out = std::process::Command::new("git")
        .current_dir(parent)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .args(["rev-parse", "--show-toplevel"])
        .output();
    let git_root = match git_root_out {
        Ok(o) if o.status.success() => {
            std::path::PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string())
        }
        _ => return false,
    };

    let doc_name = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    // Use unix timestamp (chrono not available in lib crate); full datetime in binary git::commit
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let msg = format!("agent-doc({}): {}", doc_name, secs);

    // Stage the document file
    let add_ok = std::process::Command::new("git")
        .current_dir(&git_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .args(["add", &file.to_string_lossy()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !add_ok {
        eprintln!(
            "[ffi] agent_doc_commit: git add failed for {}",
            file.display()
        );
        return false;
    }

    std::process::Command::new("git")
        .current_dir(&git_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .args(["commit", "-m", &msg, "--no-verify"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Get the agent-doc library version.
///
/// Returns a NUL-terminated string like "0.26.1".
/// Caller must free with `agent_doc_free_string`.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_version() -> *mut c_char {
    mark_embedded_editor_host();
    CString::new(env!("CARGO_PKG_VERSION")).unwrap().into_raw()
}

/// Get the loaded library's build identity as `agent-doc-build-info-v1` JSON
/// (`editoractionmenu`): `version`, the IPC `build_id`
/// (`<version>+<source digest>`), and the editor plugin generations this build
/// expects. Editors use it for "About Agent Doc" to prove whether the loaded
/// library and the CLI binary are the same build. Older libraries lack the
/// symbol; callers must treat that as "build id unknown", not as a failure.
///
/// Caller must free with `agent_doc_free_string`.
#[unsafe(no_mangle)]
pub extern "C" fn agent_doc_build_info_json() -> *mut c_char {
    mark_embedded_editor_host();
    let json = serde_json::to_string(&crate::build_info::native_library_build_info())
        .unwrap_or_else(|_| "{}".to_string());
    CString::new(json).unwrap_or_default().into_raw()
}

#[inline]
fn mark_embedded_editor_host() {
    // Unit tests exercise the legacy pure/local adapters without an IDE host.
    // Every shipped cdylib entrypoint that can cross the controller boundary
    // calls this before doing so.
    #[cfg(not(test))]
    {
        agent_doc_sqlite::state_store::forbid_state_db_connections_for_process();
        agent_doc_controller_io::project_controller::mark_embedded_native_host();
    }
}

fn observe_editor_current_from_ffi(
    project_root: &Path,
    file: &Path,
    editor_content: &str,
    source: &str,
) -> anyhow::Result<()> {
    #[cfg(not(test))]
    {
        let Some(document) =
            agent_doc_controller_io::project_controller::editor_document_digest_existing(
                project_root,
                file,
            )?
        else {
            return Ok(());
        };
        let Some(pending) = document.pending_external_disk else {
            return Ok(());
        };
        let editor_hash = agent_doc_hash::content_hash(editor_content);
        let supersedes = if pending.expected_hash.is_empty() {
            !editor_hash.eq_ignore_ascii_case(&pending.target_hash)
        } else {
            agent_doc_document_realtime::external_disk_decision(
                &pending.expected_hash,
                &pending.target_hash,
                &editor_hash,
            ) == agent_doc_document_realtime::ExternalDiskDecision::EditorSupersedes
        };
        if supersedes {
            // Settle the candidate's own target (as the in-process path does);
            // the editor hash is not the intent's target (`#stopreplaynoopretained`).
            let target_hash = pending.target_hash.clone();
            append_editor_convergence_from_ffi(project_root, file, pending, &target_hash, source)?;
        }
        Ok(())
    }
    #[cfg(test)]
    {
        let _ = project_root;
        agent_doc_document_realtime_io::clear_pending_external_disk_decision_on_editor_edit(
            file,
            editor_content,
            source,
        )
        .map(|_| ())
    }
}

fn document_closed_from_ffi(project_root: &Path, file: &Path) -> anyhow::Result<bool> {
    #[cfg(not(test))]
    {
        // Reliable-sync Close membership is already sent to the controller,
        // which owns last-editor-close projection. The native library must not
        // independently materialize that durable transition.
        let _ = (project_root, file);
        Ok(false)
    }
    #[cfg(test)]
    {
        let _ = project_root;
        agent_doc_document_realtime_io::materialize_last_editor_close_through_authority(
            file,
            "last_editor_closed",
        )
    }
}

struct EditorReconnectProjection {
    content: Option<String>,
    external_disk_pending: bool,
}

fn editor_reconnect_projection_from_ffi(
    project_root: &Path,
    file: &Path,
    editor_content: &str,
) -> anyhow::Result<EditorReconnectProjection> {
    let _ = project_root;
    // `deferred_document_write_reconnect_content` is the single reconnect
    // policy owner. It replays the ordered durable intent journal over the
    // exact editor cut, preserving operator edits and retaining a successor
    // intent when the result advances beyond the previous target. The former
    // FFI-only shortcut accepted a retained write only when the editor already
    // equaled its target, which made a post-restart projection impossible.
    let content = agent_doc_document_realtime_io::deferred_document_write_reconnect_content(
        file,
        editor_content,
    )?;
    let external_disk_pending =
        agent_doc_document_realtime_io::pending_external_disk_candidate(file).is_some();
    Ok(EditorReconnectProjection {
        content,
        external_disk_pending,
    })
}

fn deferred_write_reconnect_propagated_from_ffi(
    project_root: &Path,
    file: &Path,
    editor_content: &str,
) -> anyhow::Result<bool> {
    #[cfg(not(test))]
    {
        let Some(document) =
            agent_doc_controller_io::project_controller::editor_document_digest_existing(
                project_root,
                file,
            )?
        else {
            return Ok(false);
        };
        let Some(pending) = document.pending_external_disk else {
            return Ok(false);
        };
        let editor_hash = agent_doc_hash::content_hash(editor_content);
        if !editor_hash.eq_ignore_ascii_case(&pending.target_hash) {
            return Ok(false);
        }
        append_editor_convergence_from_ffi(
            project_root,
            file,
            pending,
            &editor_hash,
            "editor_crdt_reconnect_propagated",
        )?;
        Ok(true)
    }
    #[cfg(test)]
    {
        let _ = project_root;
        agent_doc_document_realtime_io::clear_pending_external_disk_decision_after_editor_propagation(
            file,
            editor_content,
            "editor_crdt_reconnect_propagated",
        )
    }
}

#[cfg(not(test))]
fn append_editor_convergence_from_ffi(
    project_root: &Path,
    file: &Path,
    pending: agent_doc_state_backbone::DocumentWriteIntentProjection,
    target_hash: &str,
    source: &str,
) -> anyhow::Result<()> {
    let document_hash = agent_doc_hash::document_id_for_path(file);
    let event = StateEvent::new(
        format!(
            "document-write-converged-{document_hash}-{}",
            pending.intent_id
        ),
        StateFact::DocumentWriteConverged {
            document_hash,
            intent_id: pending.intent_id,
            target_hash: target_hash.to_string(),
            source: source.to_string(),
            intent_source: pending.source,
        },
    );
    append_editor_state_event_from_ffi(project_root, file, &event)?;
    Ok(())
}

/// Process-global lazily state-backbone event ledger backing the FFI
/// state-projection exports. Phase 1 of `tasks/software/plan-lazily-ffi-state-projection.md`
/// (`#lzffistate1`): plugins become thin event-reporters + projection-renderers while
/// the binary owns the durable FSMs. Default-initialized on first access.
static STATE_LEDGER: std::sync::OnceLock<parking_lot::Mutex<EventLedger>> =
    std::sync::OnceLock::new();

fn state_ledger() -> &'static parking_lot::Mutex<EventLedger> {
    STATE_LEDGER.get_or_init(|| parking_lot::Mutex::new(EventLedger::new()))
}

/// Stamp a queue `StateFact` reported without an explicit `hosting_epoch` with
/// the document's current hosting epoch (`#xdocsuper3`). The binary owns the
/// gate so live producers stay thin: a queue fact reported during the current
/// hosting carries that epoch and is rejected as stale after a host/switch.
/// Facts that already carry an explicit `hosting_epoch` (e.g. an intentional
/// stale-replay test) are left untouched, as are non-queue facts.
fn stamp_queue_fact_hosting_epoch(ledger: &EventLedger, event: &mut StateEvent) {
    use agent_doc_state_backbone::StateFact;
    let current = ledger.document_hosting_epoch(event.document_hash());
    let Some(current) = current else {
        return;
    };
    match &mut event.fact {
        StateFact::QueueHeadSelected { hosting_epoch, .. }
        | StateFact::QueueHeadDeferred { hosting_epoch, .. }
        | StateFact::QueueHeadCompleted { hosting_epoch, .. }
        | StateFact::QueueWorklistProjected { hosting_epoch, .. }
            if hosting_epoch.is_none() =>
        {
            *hosting_epoch = Some(current);
        }
        _ => {}
    }
}

/// Read the binary's lazily-powered state projection for a document.
///
/// Returns a NUL-terminated JSON string of `DocumentStateProjection`
/// (document/queue/closeout/transport/supervisor/route/proof slices) for the given
/// `document_hash`, or `"null"` when no events have been recorded for it. The
/// projection is recomputed from the in-process event ledger on every call. Plugins
/// render this without re-deriving the durable FSMs (FFI-first rule).
///
/// Caller must free the returned pointer with `agent_doc_free_string`.
///
/// # Safety
///
/// `document_hash` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_state_projection(document_hash: *const c_char) -> *mut c_char {
    let doc_hash = match unsafe { CStr::from_ptr(document_hash) }.to_str() {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "[state-projection] agent_doc_state_projection: non-UTF-8 document_hash; returning null: {err}"
            );
            return CString::new("null").unwrap().into_raw();
        }
    };
    let json = match state_ledger().lock().project().document(doc_hash) {
        Some(doc) => serde_json::to_string(doc).unwrap_or_else(|err| {
            eprintln!(
                "[state-projection] agent_doc_state_projection: serialize failed for {doc_hash}: {err}"
            );
            "null".to_string()
        }),
        None => "null".to_string(),
    };
    CString::new(json)
        .unwrap_or_else(|_| CString::new("null").unwrap())
        .into_raw()
}

/// Reconcile an editor buffer that re-registers after a deferred document
/// write. Ordinary CRDT-delivery targets retain their proven merge lineage.
/// An explicit external-disk target remains pending while the editor shows its
/// pre-write cut and is cleared when a newer editor cut appears.
///
/// Returns non-null only when the result is byte-identical to the visible editor
/// cut. Divergent retained targets remain binary-owned semantic intents; an
/// editor refresh must publish its exact live baseline before normal delivery
/// replays them. This fail-closed filter protects older plugin jars that treated
/// a divergent result as permission to replace and save the whole document.
/// Caller must free a non-null result with [`agent_doc_free_string`].
///
/// # Safety
///
/// Both arguments must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_deferred_write_reconnect_content(
    file_path: *const c_char,
    editor_content: *const c_char,
) -> *mut c_char {
    let Ok(path) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        eprintln!("[deferred-write] reconnect: non-UTF-8 file path; returning null");
        return std::ptr::null_mut();
    };
    let Ok(editor_content) = (unsafe { CStr::from_ptr(editor_content) }).to_str() else {
        eprintln!("[deferred-write] reconnect: non-UTF-8 editor content; returning null");
        return std::ptr::null_mut();
    };
    let file = std::path::Path::new(path);
    let recovered = deferred_write_reconnect_candidate(file, editor_content);
    let recovered = exact_editor_reregister_candidate(file, editor_content, recovered);
    recovered
        .and_then(|content| CString::new(content).ok())
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// Recover a deferred write after a replacement replica has registered the
/// exact visible editor baseline.
///
/// Unlike [`agent_doc_deferred_write_reconnect_content`], this entrypoint may
/// return a different document. The returned content is a validated semantic
/// replay over `editor_content`; callers must fence the still-visible editor
/// bytes, install through the editor API, persist safely, and publish the
/// resulting local CRDT delta.
///
/// Caller must free a non-null result with [`agent_doc_free_string`].
///
/// # Safety
///
/// Both arguments must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_deferred_write_post_register_content(
    file_path: *const c_char,
    editor_content: *const c_char,
) -> *mut c_char {
    let Ok(path) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        eprintln!("[deferred-write] post-register reconnect: non-UTF-8 file path; returning null");
        return std::ptr::null_mut();
    };
    let Ok(editor_content) = (unsafe { CStr::from_ptr(editor_content) }).to_str() else {
        eprintln!(
            "[deferred-write] post-register reconnect: non-UTF-8 editor content; returning null"
        );
        return std::ptr::null_mut();
    };
    deferred_write_reconnect_candidate(std::path::Path::new(path), editor_content)
        .and_then(|content| CString::new(content).ok())
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// Reconstruct a retained post-registration write and project it through the
/// controller-owned CRDT authority. The ABI returns status only: editor bytes
/// must arrive through ordinary replica delivery so a queued EDT effect can be
/// fenced against retired, superseded, or model-less endpoints.
///
/// # Safety
///
/// Both pointers must be non-null, NUL-terminated UTF-8 strings that remain
/// valid for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_deferred_write_post_register_project(
    file_path: *const c_char,
    editor_content: *const c_char,
) -> c_int {
    let Ok(path) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        eprintln!(
            "[deferred-write] post-register projection: non-UTF-8 file path; refusing projection"
        );
        return 0;
    };
    let Ok(editor_content) = (unsafe { CStr::from_ptr(editor_content) }).to_str() else {
        eprintln!(
            "[deferred-write] post-register projection: non-UTF-8 editor content; refusing projection"
        );
        return 0;
    };
    let file = std::path::Path::new(path);
    let Some(recovered) = deferred_write_reconnect_candidate(file, editor_content) else {
        return 1;
    };
    if recovered == editor_content {
        return 1;
    }
    match agent_doc_document_realtime_io::apply_cp_write_through_relay_authority(
        file,
        editor_content,
        &recovered,
        "editor_post_register_projection",
    ) {
        Ok(Some(write)) if cp_projection_reached_exact_target(&write, &recovered) => {
            eprintln!(
                "[deferred-write] post-register intent projected for {}; outcome={} target_hash={} targets={} live_editors={}",
                file.display(),
                if write.applied {
                    "applied"
                } else {
                    "already_current"
                },
                write.content_hash,
                write.targets,
                write.live_editors,
            );
            1
        }
        Ok(Some(write)) => {
            eprintln!(
                "[deferred-write] post-register intent refused for {}; reason=projection_not_applied target_hash={}",
                file.display(),
                write.content_hash,
            );
            0
        }
        Ok(None) => {
            eprintln!(
                "[deferred-write] post-register intent refused for {}; reason=no_live_controller_model",
                file.display(),
            );
            0
        }
        Err(err) => {
            eprintln!(
                "[deferred-write] post-register intent projection failed for {}: {err}",
                file.display(),
            );
            0
        }
    }
}

/// A CP relay write is successful when controller canonical reached the exact
/// requested target, whether this call applied it or raced behind an earlier
/// publication of the same retained intent. `applied` alone is insufficient:
/// idempotent relay retries deliberately report `applied=false` so they preserve
/// the existing editor-delivery frontier.
fn cp_projection_reached_exact_target(
    write: &agent_doc_crdt_relay_io::CpRelayWrite,
    target: &str,
) -> bool {
    write.content_len == target.len() && write.content_hash == agent_doc_hash::content_hash(target)
}

fn deferred_write_reconnect_candidate(
    file: &std::path::Path,
    editor_content: &str,
) -> Option<String> {
    let candidate = deferred_write_reconnect_candidate_unchecked(file, editor_content)?;
    refuse_reconnect_candidate_adding_lossy_copy(file, editor_content, candidate)
}

/// GH #274: a reconnect/re-register projection never yields a candidate that
/// adds a line beside its own encoder-replaced (`?` / U+FFFD) rendering. The
/// incident's editor baseline already held a lossy copy of a committed
/// response; replaying the retained write next to it produced a document with
/// both copies, which a later repair committed. The projection fails closed
/// (no candidate) and names both lines; removing operator-visible text is the
/// operator's decision.
fn refuse_reconnect_candidate_adding_lossy_copy(
    file: &std::path::Path,
    editor_content: &str,
    candidate: String,
) -> Option<String> {
    let Some(violation) =
        agent_doc_turn::committed_text_integrity::added_lossy_copy_pair(&candidate, editor_content)
    else {
        return Some(candidate);
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "deferred_write_lossy_copy_refused file={} kind={} editor_hash={} candidate_hash={}",
            file.display(),
            violation.kind.as_str(),
            agent_doc_hash::content_hash(editor_content),
            agent_doc_hash::content_hash(&candidate),
        ),
    );
    eprintln!(
        "[deferred-write] reconnect candidate refused for {}: it would place `{}` beside its lossy rendering `{}`",
        file.display(),
        violation.committed_line,
        violation.candidate_line,
    );
    None
}

fn deferred_write_reconnect_candidate_unchecked(
    file: &std::path::Path,
    editor_content: &str,
) -> Option<String> {
    mark_embedded_editor_host();
    let project_root = agent_doc_project_root_io::project_root_containing(file)?;
    match editor_reconnect_projection_from_ffi(&project_root, file, editor_content) {
        Ok(projection) if projection.content.is_some() => projection.content,
        Ok(projection) if projection.external_disk_pending => None,
        Ok(_) => match agent_doc_capture_io::load_active(file) {
            Ok(Some(capture))
                if capture.committed_at.is_none()
                    && capture.discarded_at.is_none()
                    && !capture.response_body.trim().is_empty()
                    && !agent_doc_turn::response_replay::response_materialized_in_content(
                        &capture.response_body,
                        editor_content,
                    ) =>
            {
                match agent_doc_template_io::parse_template_patchback(
                    file,
                    &capture.response_body,
                    "editor_reconnect_capture_fallback",
                    agent_doc_ops_log_io::log_op,
                )
                .and_then(|plan| {
                    agent_doc_template_io::apply_patches(
                        editor_content,
                        &plan.patches,
                        &plan.unmatched,
                        file,
                    )
                }) {
                    Ok(content)
                        if agent_doc_turn::response_replay::response_materialized_in_content(
                            &capture.response_body,
                            &content,
                        ) =>
                    {
                        Some(content)
                    }
                    Ok(_) => None,
                    Err(err) => {
                        eprintln!(
                            "[deferred-write] capture fallback failed for {}: {err}",
                            file.display()
                        );
                        None
                    }
                }
            }
            Ok(_) => None,
            Err(err) => {
                eprintln!(
                    "[deferred-write] capture lookup failed for {}: {err}",
                    file.display()
                );
                None
            }
        },
        Err(err) => {
            eprintln!(
                "[deferred-write] reconnect failed for {}: {err}",
                file.display()
            );
            None
        }
    }
}

fn exact_editor_reregister_candidate(
    file: &std::path::Path,
    editor_content: &str,
    candidate: Option<String>,
) -> Option<String> {
    candidate.and_then(|content| {
        if content == editor_content {
            return Some(content);
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "deferred_write_editor_reregister_held file={} editor_hash={} candidate_hash={} reason=live_editor_baseline_first visible_editor_mutation=none",
                file.display(),
                agent_doc_hash::content_hash(editor_content),
                agent_doc_hash::content_hash(&content),
            ),
        );
        None
    })
}

/// Settle a pending external-disk candidate after the editor has successfully
/// reset/seeded its CRDT replica from the exact visible target.
///
/// # Safety
/// Both arguments must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_deferred_write_reconnect_propagated(
    file_path: *const c_char,
    editor_content: *const c_char,
) -> i32 {
    mark_embedded_editor_host();
    let Ok(path) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        return 0;
    };
    let Ok(content) = (unsafe { CStr::from_ptr(editor_content) }).to_str() else {
        return 0;
    };
    let file = Path::new(path);
    let result = agent_doc_project_root_io::project_root_containing(file)
        .context("no project root for propagated reconnect")
        .and_then(|project_root| {
            deferred_write_reconnect_propagated_from_ffi(&project_root, file, content)
        });
    match result {
        Ok(cleared) => i32::from(cleared),
        Err(err) => {
            eprintln!("[deferred-write] propagated settlement failed for {path}: {err}");
            0
        }
    }
}

/// Record a lazily state-backbone event from a plugin.
///
/// `fact_json` must be a JSON object deserializable as a `StateEvent`
/// (`{ "event_id": "...", "fact": { "type": "baseline_saved", ... } }`). The event
/// is appended to the in-process ledger; the projection's `seen_event_ids` dedupe
/// absorbs replays. Returns `1` on success, `0` on a parse/lock failure (logged to
/// stderr). Plugins trigger transitions by reporting events here rather than running
/// durable FSMs in-process (FFI-first rule).
///
/// # Safety
///
/// `document_hash` and `fact_json` must be valid, NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_record_state_event(
    document_hash: *const c_char,
    fact_json: *const c_char,
) -> i32 {
    let doc_hash = match unsafe { CStr::from_ptr(document_hash) }.to_str() {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "[state-projection] agent_doc_record_state_event: non-UTF-8 document_hash: {err}"
            );
            return 0;
        }
    };
    let fact_str = match unsafe { CStr::from_ptr(fact_json) }.to_str() {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "[state-projection] agent_doc_record_state_event: non-UTF-8 fact_json for {doc_hash}: {err}"
            );
            return 0;
        }
    };
    let mut event: StateEvent = match serde_json::from_str(fact_str) {
        Ok(e) => e,
        Err(err) => {
            eprintln!(
                "[state-projection] agent_doc_record_state_event: failed to parse StateEvent JSON for {doc_hash}: {err}"
            );
            return 0;
        }
    };
    let mut ledger = state_ledger().lock();
    // `#xdocsuper3`: the binary owns the hosting-epoch gate (FFI-first).
    // Queue facts reported by a live producer without an explicit
    // `hosting_epoch` are stamped with the document's CURRENT hosting
    // epoch, so a later host/switch makes them stale automatically and
    // a producer never has to track the epoch itself.
    stamp_queue_fact_hosting_epoch(&ledger, &mut event);
    ledger.append(event);
    1
}

/// Subscribe to the agent-doc state projection for a document (`#lazilystatesync2`).
///
/// `last_epoch` is the caller's last-seen lazily epoch for this document. The
/// return value is a NUL-terminated JSON message in the canonical native lazily
/// wire (externally-tagged `IpcMessage`, `#lzsync` 3B clean split):
/// - `{ "Snapshot": { "epoch": .., "nodes": [..], "edges": [..], "roots": [..] } }`
///   when `last_epoch == 0` (cold read) or the document has no state yet — a full
///   graph image the consumer's `GraphView` folds once.
/// - `{ "Delta": { "base_epoch": <last_epoch>, "epoch": <current>, "ops": [..] } }`
///   when `0 < last_epoch < current_epoch` — the ordered ops the view folds
///   verbatim to converge from `last_epoch` to current.
/// - `{ "Delta": { "ops": [], .. } }` when the caller is already current.
///
/// The fold is a pure replay of deduped events, so delta application is
/// deterministic and idempotent: a re-emit/replay yields an empty (no-op) delta.
/// Because the ledger is append-only within a process lifetime, any
/// `last_epoch <= current_epoch` is satisfiable without a resync.
///
/// This complements [`agent_doc_state_projection`], which stays as the full
/// `DocumentStateProjection` JSON for round-trip/human reads (the cold path).
/// Plugins that want reactive updates subscribe here and fold the native message
/// into a generic lazily `GraphView` instead of re-rendering the snapshot.
///
/// Caller must free the returned pointer with `agent_doc_free_string`.
///
/// # Safety
///
/// `document_hash` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_state_subscribe(
    document_hash: *const c_char,
    last_epoch: u64,
) -> *mut c_char {
    let doc_hash = match unsafe { CStr::from_ptr(document_hash) }.to_str() {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "[state-projection] agent_doc_state_subscribe: non-UTF-8 document_hash; returning null: {err}"
            );
            return CString::new("null").unwrap().into_raw();
        }
    };
    let json = {
        let ledger = state_ledger().lock();
        // `#lzsync` 3B wire cutover (flipped): emit the canonical native lazily
        // wire (`IpcMessage` Snapshot/Delta) instead of the bespoke base64
        // `WireSubscribe` JSON. Plugins fold this through a generic lazily
        // `GraphView`. `build_delta` still produces the internal `WireDelta`
        // producer form; the state-wire bridge converts it here.
        let wire = agent_doc_state_wire::subscribe(&ledger, doc_hash, last_epoch);
        match agent_doc_state_wire::lazily_convert::wire_subscribe_to_ipc_message(&wire) {
            Ok(message) => serde_json::to_string(&message).unwrap_or_else(|err| {
                eprintln!(
                    "[state-projection] agent_doc_state_subscribe: serialize native IpcMessage failed: {err}"
                );
                "null".to_string()
            }),
            Err(err) => {
                eprintln!(
                    "[state-projection] agent_doc_state_subscribe: wire→native conversion failed: {err}"
                );
                "null".to_string()
            }
        }
    };
    CString::new(json)
        .unwrap_or_else(|_| CString::new("null").unwrap())
        .into_raw()
}

/// Canonical path-based document id (`document_id_for_path`) — the same id the
/// controller keys sessions/liveness by. The editor plugins use it as the
/// reliable-sync `document_hash` so the pushed liveness lines up with the
/// controller's projection (sidecar-retirement Phase 3C). Returns a heap string
/// to free with [`agent_doc_free_string`], or null on a non-UTF-8 path.
///
/// # Safety
///
/// `file_path` must be a NUL-terminated UTF-8 pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_document_id_for_path(file_path: *const c_char) -> *mut c_char {
    let Ok(path) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        eprintln!("[reliable-sync] agent_doc_document_id_for_path: non-UTF-8 path; returning null");
        return std::ptr::null_mut();
    };
    let id = agent_doc_hash::document_id_for_path(Path::new(path));
    CString::new(id)
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn enqueue_liveness_ops(
    project_root: &Path,
    document_hash: &str,
    ops: &[agent_doc_reliable_sync_io::liveness::LivenessOp],
) -> anyhow::Result<()> {
    mark_embedded_editor_host();
    let frame = agent_doc_reliable_sync_io::liveness::encode_liveness_frame(ops)?;
    agent_doc_controller_io::project_controller::enqueue_reliable_sync_frame(
        project_root,
        None,
        document_hash,
        frame,
        false,
    )?;
    Ok(())
}

fn flush_liveness_endpoint(project_root: &Path, document_hash: &str) -> anyhow::Result<u64> {
    mark_embedded_editor_host();
    Ok(
        agent_doc_controller_io::project_controller::flush_reliable_sync_channel(
            project_root,
            None,
            document_hash,
        )?
        .ack_through,
    )
}

fn document_op_channel_hash(file_path: &Path) -> String {
    format!(
        "{}:document-op",
        agent_doc_hash::document_id_for_path(file_path)
    )
}

fn enqueue_document_push_frame(
    project_root: &Path,
    file_path: &Path,
    frame: lazily::IpcMessage,
) -> anyhow::Result<()> {
    mark_embedded_editor_host();
    let channel_hash = document_op_channel_hash(file_path);
    agent_doc_controller_io::project_controller::enqueue_reliable_sync_frame(
        project_root,
        Some(file_path),
        &channel_hash,
        frame,
        true,
    )?;
    Ok(())
}

fn flush_document_push_endpoint(project_root: &Path, file_path: &Path) -> anyhow::Result<()> {
    mark_embedded_editor_host();
    let channel_hash = document_op_channel_hash(file_path);
    agent_doc_controller_io::project_controller::flush_reliable_sync_channel(
        project_root,
        Some(file_path),
        &channel_hash,
    )?;
    Ok(())
}

/// Enqueue a JSON batch of `LivenessOp`s through the controller-owned durable
/// push outbox (sidecar-retirement Phase 3C). The reloadable cdylib encodes the
/// frame but never opens SQLite. Returns `0` on success, `-1` on error.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reliable_sync_liveness_enqueue(
    project_root: *const c_char,
    document_hash: *const c_char,
    ops_json: *const c_char,
) -> c_int {
    let result = (|| -> anyhow::Result<()> {
        let project_root = unsafe { required_ffi_string(project_root, "project_root") }?;
        let document_hash = unsafe { required_ffi_string(document_hash, "document_hash") }?;
        let ops_json = unsafe { required_ffi_string(ops_json, "ops_json") }?;
        let ops: Vec<agent_doc_reliable_sync_io::liveness::LivenessOp> =
            serde_json::from_str(&ops_json).context("parse liveness ops_json")?;
        let root = PathBuf::from(&project_root);
        enqueue_liveness_ops(&root, &document_hash, &ops)
    })();
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("[ffi] agent_doc_reliable_sync_liveness_enqueue: {err:#}");
            -1
        }
    }
}

/// `#ctrlkillreregister` Tier 3 editor-side consumer: which documents this editor has
/// registered but holds no replica for.
///
/// The editor is the only process that can create its own replica, so it asks about
/// itself and repairs, instead of the controller pushing a rebuild request at it.
/// A push has to reach the editor — the failure behind `reload-lib reached 1/4
/// endpoints` — while this is driven by a process that is provably alive, because it
/// just called. It is therefore correct whichever side restarted: a controller that
/// lost its process-local hub, an editor that reconnected, or a registration that
/// arrived after any fan-out already ran.
///
/// `held_json` is a JSON array of document hashes the caller already has a replica
/// for; an up-to-date editor gets back `[]` and does nothing. Returns a JSON array of
/// registrations to rebuild, or null on error. Free with `agent_doc_string_free`.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_peer_replicas_missing(
    project_root: *const c_char,
    pid: u64,
    held_json: *const c_char,
) -> *mut c_char {
    let result = (|| -> anyhow::Result<String> {
        let project_root = unsafe { required_ffi_string(project_root, "project_root") }?;
        let held: Vec<String> = match unsafe { optional_ffi_string(held_json, "held_json") }? {
            Some(raw) if !raw.trim().is_empty() => {
                serde_json::from_str(&raw).context("parse held_json")?
            }
            _ => Vec::new(),
        };
        let missing = agent_doc_controller_io::project_controller::peer_replicas_missing(
            &PathBuf::from(&project_root),
            pid,
            &held,
        )?;
        serde_json::to_string(&missing).context("serialize missing replica registrations")
    })();
    match result {
        Ok(json) => CString::new(json).unwrap_or_default().into_raw(),
        // Never swallow: an editor that cannot ask is one that stays stranded.
        Err(err) => {
            eprintln!("[ffi] agent_doc_peer_replicas_missing: {err:#}");
            ptr::null_mut()
        }
    }
}

/// Ask the controller to flush its durable push outbox through `reliable_sync`
/// (sidecar-retirement Phase 3C). Returns the ack cursor (`>= 0`) on success,
/// `-1` on error.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reliable_sync_liveness_flush(
    project_root: *const c_char,
    document_hash: *const c_char,
) -> i64 {
    let result = (|| -> anyhow::Result<u64> {
        let project_root = unsafe { required_ffi_string(project_root, "project_root") }?;
        let document_hash = unsafe { required_ffi_string(document_hash, "document_hash") }?;
        let root = PathBuf::from(&project_root);
        flush_liveness_endpoint(&root, &document_hash)
    })();
    match result {
        Ok(ack) => ack as i64,
        Err(err) => {
            eprintln!("[ffi] agent_doc_reliable_sync_liveness_flush: {err:#}");
            -1
        }
    }
}

/// Durably append and flush one incremental `Vec<TextOp>` produced by
/// `agent_doc_replica_diff`. The file-scoped controller request continuously feeds
/// the relay canonical; retries and controller downtime are absorbed by the
/// controller-owned SQLite outbox. Returns `0` after durable enqueue (including
/// retain-and-stall), `-1` on invalid input/internal error.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reliable_sync_document_op_push(
    project_root: *const c_char,
    file_path: *const c_char,
    delta_json: *const c_char,
) -> c_int {
    let result = (|| -> anyhow::Result<()> {
        let project_root = unsafe { required_ffi_string(project_root, "project_root") }?;
        let file_path = unsafe { required_ffi_string(file_path, "file_path") }?;
        let delta_json = unsafe { required_ffi_string(delta_json, "delta_json") }?;
        let Some(frame) =
            agent_doc_reliable_sync_io::document_op::encode_document_op_json_frame(&delta_json)?
        else {
            return flush_document_push_endpoint(Path::new(&project_root), Path::new(&file_path));
        };
        enqueue_document_push_frame(Path::new(&project_root), Path::new(&file_path), frame)
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("[ffi] agent_doc_reliable_sync_document_op_push: {error:#}");
            -1
        }
    }
}

/// Compatibility symbol for plugins that still link the retired text-adopt ABI.
///
/// Whole-editor recovery publication is no longer accepted. The controller's
/// retained Lazily projection is the only whole-document authority, so callers
/// receive `-1` and must consume the next controller bootstrap/delivery.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reliable_sync_text_adopt_push(
    project_root: *const c_char,
    file_path: *const c_char,
    text: *const c_char,
) -> c_int {
    let _ = (&project_root, &file_path, &text);
    -1
}

/// Retry the retained document-op suffix without enqueueing a new frame.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reliable_sync_document_op_flush(
    project_root: *const c_char,
    file_path: *const c_char,
) -> c_int {
    let result = (|| -> anyhow::Result<()> {
        let project_root = unsafe { required_ffi_string(project_root, "project_root") }?;
        let file_path = unsafe { required_ffi_string(file_path, "file_path") }?;
        flush_document_push_endpoint(Path::new(&project_root), Path::new(&file_path))
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("[ffi] agent_doc_reliable_sync_document_op_flush: {error:#}");
            -1
        }
    }
}

/// Compatibility-only no-op for plugins that still link the retired full-state-adopt ABI.
///
/// Sending the replica's full operation log here caused an editor/canonical feedback
/// loop and unbounded tombstone growth. The symbol remains exported so an older loaded
/// plugin cannot fail linkage while upgrading, but it refuses the request.
///
/// # Safety
///
/// Non-null pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_reliable_sync_push_full_state_adopt(
    project_root: *const c_char,
    file_path: *const c_char,
    full_state_json: *const c_char,
) -> c_int {
    let _ = (&project_root, &file_path, &full_state_json);
    // Retired after the 2026-07-13 live incident: pushing `encode_state` on every buffer
    // alignment fed canonical output back into the editor and grew tombstones without
    // bound. Keep the symbol as a permanent refusal for rolling plugin/native upgrades.
    -1
}

/// Inspect one actor through the project controller and return the same JSON
/// shape as `agent-doc admin inspect --json`.
///
/// Null or empty `project_root`, `document_path`, `session_id`, and `pane_id`
/// values are treated as absent.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_admin_inspect_json(
    project_root: *const c_char,
    document_path: *const c_char,
    session_id: *const c_char,
    pane_id: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let document_path =
            optional_path(unsafe { optional_ffi_string(document_path, "document_path") }?);
        let session_id = unsafe { optional_ffi_string(session_id, "session_id") }?;
        let pane_id = unsafe { optional_ffi_string(pane_id, "pane_id") }?;
        let root = resolve_admin_root(project_root.as_deref(), document_path.as_deref())?;
        agent_doc_controller_io::project_controller::inspect_actor(
            &root,
            document_path.as_deref(),
            session_id.as_deref(),
            pane_id.as_deref(),
        )
    })())
}

/// Return the Project Controller-owned tmux focus projection for a project.
///
/// The response reports an active document only when the configured tmux
/// session's current window is `agent-doc`; other tmux windows intentionally
/// return an inactive projection so editor selection is not recalled from a
/// stale agent-doc pane.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_tmux_focus_state_json(
    project_root: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let root = resolve_admin_root(project_root.as_deref(), None)?;
        agent_doc_controller_io::project_controller::tmux_focus_state(&root)
    })())
}

/// Return the tmux focus projection of the navigation lane `client_id`
/// navigates (`#ideriderindependentnav` P3).
///
/// `client_id` is the editor's surface client id
/// (`<family>@<installation>-pid:<pid>`). In the default `shared` navigation
/// mode, for an unscoped client, and for a null/empty id this is exactly
/// [`agent_doc_tmux_focus_state_json`]. In `per_installation` mode an
/// installation-scoped client reads its own lane session, and the projection
/// carries `navigation_lane` (the installation id) so an editor can ignore a
/// projection of any other lane.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_tmux_focus_state_for_client_json(
    project_root: *const c_char,
    client_id: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let client_id = unsafe { optional_ffi_string(client_id, "client_id") }?;
        let root = resolve_admin_root(project_root.as_deref(), None)?;
        agent_doc_controller_io::project_controller::tmux_focus_state_for_client(
            &root,
            client_id.as_deref().unwrap_or_default(),
        )
    })())
}

/// Report what an editor looks like right now to the controller-owned graph
/// (`#jbpluginlazilyeffects`).
///
/// `surface_json` is an `EditorSurface`: `{ "focused": "<path>", "visible":
/// ["<path>", ...], "columns": [{ "files": ["<path>", ...] }, ...],
/// "force_reconcile": false, "preserve_focus": false }`.
///
/// Note there is no `layout_synced`: the Project Controller observes tmux
/// locally, so a plugin never reports a fact it would have to ask the
/// controller for.
///
/// This is the entry point a plugin should call instead of choosing between
/// [`agent_doc_focus_document_pane_json`] and [`agent_doc_sync_tmux_layout_json`]
/// itself. Native transport adds `(client_id, generation, sequence)` and sends
/// the observation only to an existing controller. The controller derives
/// intent from it and the previous observation, publishes the accepted
/// projection, and owns the consequence `Effect`. An identical observation
/// costs nothing, so plugins need no dedup of their own.
///
/// Returns a receipt: `{ "intent": {...}, "idle": bool, "outcome": string|null,
/// "error": string|null }`.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_surface_observe_json(
    project_root: *const c_char,
    surface_json: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root =
            PathBuf::from(unsafe { required_ffi_string(project_root, "project_root") }?);
        let surface_json = unsafe { required_ffi_string(surface_json, "surface_json") }?;
        agent_doc_editor_surface_io::observe_from_json(&project_root, &surface_json)
    })())
}

/// Resolve a Remote Dev backend's editor split layout (GH #134).
///
/// A JetBrains Remote Dev backend has no local editor windows, and its
/// per-client selected files name only the focused document, so a plugin
/// cannot see the frontend's splits itself. `evidence_json` is a
/// `RemoteLayoutEvidence`: `{ "clients": [{ "visible": [...], "selected":
/// [...], "open": [...] }], "focused": [...] }` restricted to session
/// documents. The native fold keeps the previous resolution per project root,
/// so a single-selection observation retains a known split instead of
/// collapsing it to one pane.
///
/// Returns `{ "columns": [{ "files": [...] }], "source": "...", "reason": ... }`.
/// Empty `columns` (`source: "unknown"`) means no structural authority.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_surface_resolve_remote_layout_json(
    project_root: *const c_char,
    evidence_json: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root =
            PathBuf::from(unsafe { required_ffi_string(project_root, "project_root") }?);
        let evidence_json = unsafe { required_ffi_string(evidence_json, "evidence_json") }?;
        agent_doc_editor_surface_io::resolve_remote_layout_from_json(&project_root, &evidence_json)
    })())
}

/// Answer one editor derivation over the hot-reloadable native boundary
/// (GH #326, the #295 "path 2" lever).
///
/// The JetBrains exact-263 plugin generation can only be replaced by an IDE
/// restart, while this library hot-reloads under the running IDE. Plugins
/// therefore report evidence and ask this one entry point what it means:
/// `request_json` is `{"derivation": "<name>", "input": {...}}` and the answer
/// is `{"derivation": "<name>", "output": {...}}`. A new rule, or a changed
/// one, is a native change with no new JNA method and no plugin generation.
///
/// Compatibility: a shipped derivation is never removed or renamed, and its
/// input fields stay optional, because after a hot reload this library is
/// newer than the plugin calling it. An unknown derivation is an error the
/// plugin answers with its frozen compatibility fallback. `capabilities`
/// lists every derivation this library answers.
///
/// # Safety
///
/// `request_json` must be a NUL-terminated UTF-8 string. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_derive_json(
    request_json: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let request_json = unsafe { required_ffi_string(request_json, "request_json") }?;
        agent_doc_editor_surface_io::derive_editor_from_json(&request_json)
    })())
}

/// Validate and enqueue one editor-surface observation without waiting for its
/// controller probe or tmux consequence.
///
/// Returns `1` when queued and `-1` for an invalid argument or payload.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_surface_enqueue_json(
    project_root: *const c_char,
    surface_json: *const c_char,
) -> c_int {
    let Ok(project_root) = (unsafe { required_ffi_string(project_root, "project_root") }) else {
        return -1;
    };
    let Ok(surface_json) = (unsafe { required_ffi_string(surface_json, "surface_json") }) else {
        return -1;
    };
    match agent_doc_editor_surface_io::enqueue_from_json(Path::new(&project_root), &surface_json) {
        Ok(()) => 1,
        Err(error) => {
            eprintln!("[editor-surface] enqueue rejected: {error:#}");
            -1
        }
    }
}

/// Read the latest controller-published authority for one open document.
///
/// This is a cache read over the native Lazily graph. The editor surface owns
/// subscription membership; no controller request, SQLite read, or filesystem
/// probe occurs here.
///
/// # Safety
///
/// `project_root` and `document_path` must each be valid, NUL-terminated UTF-8
/// strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_document_authority_json(
    project_root: *const c_char,
    document_path: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root =
            PathBuf::from(unsafe { required_ffi_string(project_root, "project_root") }?);
        let document_path = unsafe { required_ffi_string(document_path, "document_path") }?;
        Ok(agent_doc_editor_surface_io::document_authority(
            &project_root,
            &document_path,
        ))
    })())
}

/// Read selected document × controller authority from the native Computed.
///
/// # Safety
///
/// `project_root` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_current_document_authority_json(
    project_root: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root =
            PathBuf::from(unsafe { required_ffi_string(project_root, "project_root") }?);
        Ok(agent_doc_editor_surface_io::current_document_authority(
            &project_root,
        ))
    })())
}

/// Report the column layout tmux is currently showing at `project_root`.
///
/// The controller's half of the mirror. `layout_json` is a `TmuxLayout`:
/// `{ "columns": [{ "files": ["<path>", ...] }, ...] }`; pass a null pointer to
/// record that no tmux layout is known.
///
/// Drift observed here drives a reconcile on its own — no editor event is
/// required, and nothing about it is reported by a plugin.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_surface_observe_tmux_json(
    project_root: *const c_char,
    layout_json: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root =
            PathBuf::from(unsafe { required_ffi_string(project_root, "project_root") }?);
        let layout_json = unsafe { optional_ffi_string(layout_json, "layout_json") }?;
        let layout = match layout_json {
            Some(json) => Some(
                serde_json::from_str::<agent_doc_editor_surface::TmuxLayout>(&json)
                    .context("parse tmux layout json")?,
            ),
            None => None,
        };
        Ok(agent_doc_editor_surface_io::observe_tmux(
            &project_root,
            layout,
        ))
    })())
}

/// Forget an editor surface — the editor closed the project.
///
/// Discards that root's reconciled-layout history and unsubscribes its
/// consequence. Returns `1` when a surface was forgotten, `0` when none was
/// registered, and `-1` on a bad argument.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_editor_surface_forget(project_root: *const c_char) -> c_int {
    let Ok(project_root) = (unsafe { required_ffi_string(project_root, "project_root") }) else {
        return -1;
    };
    c_int::from(agent_doc_editor_surface_io::forget(Path::new(
        &project_root,
    )))
}

/// Ensure a project controller is serving requests, recovering it if it is not.
///
/// `#rebootselfheal`. Editor plugins connect to `.agent-doc/controller.sock`
/// directly, and after a host reboot that connect fails in two ways that both
/// mean exactly "nothing is listening": `ENOENT` when the socket file is gone
/// with the tmpfs, and `ECONNREFUSED` when the file outlived the process that
/// bound it. Neither is recoverable by retrying the connect, so the plugin
/// surfaced them verbatim — "Sync failed: ... Connection refused" — and stayed
/// broken until a human intervened. Reported 2026-08-03 after an X11 wedge and
/// reboot.
///
/// The binary already recovers from both: `connect_or_launch` adopts a live
/// controller or launches one, and the bind path unlinks a stale socket file
/// before listening. Only the editors lacked a way to ask for it, so this
/// exposes the existing recovery rather than reimplementing it — per the
/// Shared-Foundation rule, plugins must not carry their own socket recovery
/// logic.
///
/// Returns `1` when a controller is serving on return (already running or
/// freshly launched), `0` when recovery was attempted but did not come up,
/// and `-1` on a bad argument.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_ensure_controller_running(project_root: *const c_char) -> c_int {
    mark_embedded_editor_host();
    let Ok(project_root) = (unsafe { required_ffi_string(project_root, "project_root") }) else {
        return -1;
    };
    let project_root = Path::new(&project_root);
    match agent_doc_controller_io::project_controller::ensure_serving_controller(
        project_root,
        agent_doc_controller::status::LaunchMode::Lazy,
    ) {
        Ok(()) => 1,
        Err(err) => {
            // Never swallow: a failed launch is why the caller is stuck.
            agent_doc_ops_log_io::log_op(
                project_root,
                &format!(
                    "ffi_ensure_controller_running_failed project_root={} error={err:#}",
                    project_root.display()
                ),
            );
            eprintln!("[agent-doc] ensure controller running failed: {err:#}");
            0
        }
    }
}

/// Wait for an in-progress controller handoff to publish a connectable replacement.
///
/// This is deliberately not a launch API. The editor calls it only after an
/// idempotent operator command loses its transport to a reset/EOF, then replays
/// the exact same command ID at most once.
///
/// Returns `1` when a controller is connectable on return, `0` when the handoff
/// did not publish one within its bounded wait, and `-1` on a bad argument.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_wait_for_controller_replacement(
    project_root: *const c_char,
) -> c_int {
    mark_embedded_editor_host();
    let Ok(project_root) = (unsafe { required_ffi_string(project_root, "project_root") }) else {
        return -1;
    };
    let project_root = Path::new(&project_root);
    match agent_doc_controller_io::project_controller::wait_for_controller_replacement(project_root)
    {
        Ok(()) => 1,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                project_root,
                &format!(
                    "ffi_wait_for_controller_replacement_failed project_root={} error={err:#}",
                    project_root.display()
                ),
            );
            0
        }
    }
}

/// Focus the actor pane for a document through the Project Controller.
///
/// This centralizes pane selection behind the controller so JetBrains does not
/// run `agent-doc focus` or raw tmux commands for editor focus handoff.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_focus_document_pane_json(
    project_root: *const c_char,
    document_path: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let document_path =
            PathBuf::from(unsafe { required_ffi_string(document_path, "document_path") }?);
        let root = resolve_admin_root(project_root.as_deref(), Some(&document_path))?;
        agent_doc_controller_io::project_controller::focus_document_pane(&root, &document_path)
    })())
}

/// Sync the tmux layout through the Project Controller.
///
/// `columns_json` is a JSON array of column strings using the same comma-joined
/// column representation as `agent-doc sync --col`.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_sync_tmux_layout_json(
    project_root: *const c_char,
    columns_json: *const c_char,
    window: *const c_char,
    focus: *const c_char,
    no_autostart: c_int,
    exact_visible: c_int,
) -> FfiJsonResult {
    unsafe {
        agent_doc_sync_tmux_layout_for_client_json(
            project_root,
            columns_json,
            window,
            focus,
            no_autostart,
            exact_visible,
            std::ptr::null(),
        )
    }
}

/// [`agent_doc_sync_tmux_layout_json`] for one editor client
/// (`#ideriderindependentnav` P6): with `editor_navigation = "per_installation"`
/// an installation-scoped `client_id` arranges that client's own navigation
/// lane session. A null `client_id`, an unscoped client, and `shared` mode are
/// the shared lane, exactly like [`agent_doc_sync_tmux_layout_json`].
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_sync_tmux_layout_for_client_json(
    project_root: *const c_char,
    columns_json: *const c_char,
    window: *const c_char,
    focus: *const c_char,
    no_autostart: c_int,
    exact_visible: c_int,
    client_id: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let columns_json = unsafe { required_ffi_string(columns_json, "columns_json") }?;
        let window = unsafe { optional_ffi_string(window, "window") }?;
        let focus = unsafe { optional_ffi_string(focus, "focus") }?;
        let client_id = unsafe { optional_ffi_string(client_id, "client_id") }?;
        let columns: Vec<String> =
            serde_json::from_str(&columns_json).context("parse columns_json")?;
        let focus_path = focus.as_deref().map(Path::new);
        let root = resolve_admin_root(project_root.as_deref(), focus_path)?;
        agent_doc_controller_io::project_controller::sync_tmux_layout(
            &root,
            sync_tmux_layout_ffi_invocation(
                columns,
                window,
                focus,
                no_autostart != 0,
                exact_visible != 0,
                client_id,
            ),
        )
    })())
}

fn sync_tmux_layout_ffi_invocation(
    columns: Vec<String>,
    window: Option<String>,
    focus: Option<String>,
    no_autostart: bool,
    exact_visible: bool,
    client_id: Option<String>,
) -> agent_doc_controller_io::project_controller::ControllerTmuxLayoutSyncInvocation {
    agent_doc_controller_io::project_controller::ControllerTmuxLayoutSyncInvocation {
        columns,
        window,
        focus,
        no_autostart,
        exact_visible,
        caller_kind: if no_autostart {
            "automatic".to_string()
        } else {
            "manual".to_string()
        },
        column_order: Default::default(),
        actor_bindings: Vec::new(),
        client_id,
        unstarted_session_bootstrap: false,
        layout_authority: None,
        editor_column_authority: false,
    }
}

/// Pause, resume, or drain queue work through the project controller and return
/// the same receipt JSON shape as `agent-doc admin queue ... --json`.
///
/// Pass `observed_generation = -1` when no generation guard is supplied.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_admin_queue_control_json(
    project_root: *const c_char,
    document_path: *const c_char,
    action: *const c_char,
    observed_generation: i64,
    reason: *const c_char,
    item_id: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let document_path =
            optional_path(unsafe { optional_ffi_string(document_path, "document_path") }?);
        let action = unsafe { required_ffi_string(action, "action") }?;
        let observed_generation = optional_generation(observed_generation, "observed_generation")?;
        let reason = unsafe { optional_ffi_string(reason, "reason") }?;
        let item_id = unsafe { optional_ffi_string(item_id, "item_id") }?;
        let root = resolve_admin_root(project_root.as_deref(), document_path.as_deref())?;
        agent_doc_controller_io::project_controller::control_queue(
            &root,
            document_path.as_deref(),
            &action,
            observed_generation,
            reason.as_deref(),
            item_id.as_deref(),
        )
    })())
}

/// Reap a stale actor through the project controller and return the same
/// receipt JSON shape as `agent-doc admin reap --json`.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_admin_reap_json(
    project_root: *const c_char,
    document_path: *const c_char,
    session_id: *const c_char,
    pane_id: *const c_char,
    observed_generation: i64,
    reason: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let document_path =
            optional_path(unsafe { optional_ffi_string(document_path, "document_path") }?);
        let session_id = unsafe { optional_ffi_string(session_id, "session_id") }?;
        let pane_id = unsafe { optional_ffi_string(pane_id, "pane_id") }?;
        let observed_generation = required_generation(observed_generation, "observed_generation")?;
        let reason = unsafe { required_ffi_string(reason, "reason") }?;
        let root = resolve_admin_root(project_root.as_deref(), document_path.as_deref())?;
        agent_doc_controller_io::project_controller::admin_reap(
            &root,
            document_path.as_deref(),
            session_id.as_deref(),
            pane_id.as_deref(),
            observed_generation,
            &reason,
        )
    })())
}

/// Handoff a document actor through the project controller and return the same
/// receipt JSON shape as `agent-doc admin handoff --json`.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_admin_handoff_json(
    project_root: *const c_char,
    document_path: *const c_char,
    to_pane: *const c_char,
    observed_generation: i64,
    reason: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let document_path =
            PathBuf::from(unsafe { required_ffi_string(document_path, "document_path") }?);
        let to_pane = unsafe { required_ffi_string(to_pane, "to_pane") }?;
        let observed_generation = required_generation(observed_generation, "observed_generation")?;
        let reason = unsafe { required_ffi_string(reason, "reason") }?;
        let root = resolve_admin_root(project_root.as_deref(), Some(document_path.as_path()))?;
        agent_doc_controller_io::project_controller::admin_handoff(
            &root,
            &document_path,
            &to_pane,
            observed_generation,
            &reason,
        )
    })())
}

/// Repair controller compatibility projections and return the same receipt JSON
/// shape as `agent-doc admin repair-projection --json`.
///
/// Pass `observed_generation = -1` when no generation guard is supplied.
///
/// # Safety
///
/// Non-null string pointers must be NUL-terminated UTF-8. Returned pointers must
/// be freed with [`agent_doc_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_admin_repair_projection_json(
    project_root: *const c_char,
    document_path: *const c_char,
    projection: *const c_char,
    observed_generation: i64,
    reason: *const c_char,
) -> FfiJsonResult {
    ffi_json_from_result((|| -> anyhow::Result<_> {
        let project_root = unsafe { optional_ffi_string(project_root, "project_root") }?;
        let document_path =
            optional_path(unsafe { optional_ffi_string(document_path, "document_path") }?);
        let projection = unsafe { required_ffi_string(projection, "projection") }?;
        let observed_generation = optional_generation(observed_generation, "observed_generation")?;
        let reason = unsafe { optional_ffi_string(reason, "reason") }?;
        let root = resolve_admin_root(project_root.as_deref(), document_path.as_deref())?;
        agent_doc_controller_io::project_controller::repair_projection(
            &root,
            document_path.as_deref(),
            &projection,
            observed_generation,
            reason.as_deref(),
        )
    })())
}

/// Walk up from `path` to find the nearest ancestor containing `.agent-doc/`.
/// Delegates to [`agent_doc_fs::find_project_root`].
fn find_project_root_ffi(path: &std::path::Path) -> Option<std::path::PathBuf> {
    agent_doc_fs::find_project_root(path)
}

/// Resolve a file's agent-doc project root and the path relative to that root.
///
/// Walks up from the file's parent directory looking for the nearest ancestor
/// containing a `.agent-doc/` directory. Editor plugins use this to detect when
/// a file inside a submodule belongs to its own agent-doc project (with its own
/// sessions, snapshots, etc.) rather than the enclosing workspace.
///
/// Returns `FfiProjectPath` with:
/// - `project_root`: absolute path of the nearest `.agent-doc/`-containing
///   ancestor, or null if none exists.
/// - `relative_path`: `file_path` made relative to `project_root`, or null when
///   `project_root` is null or the relative computation fails.
///
/// Both strings (when non-null) must be freed with [`agent_doc_free_string`].
///
/// # Safety
///
/// `file_path` must be a valid, NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn agent_doc_resolve_project_path(
    file_path: *const c_char,
) -> FfiProjectPath {
    let null_result = FfiProjectPath {
        project_root: ptr::null_mut(),
        relative_path: ptr::null_mut(),
    };

    let path_str = match unsafe { CStr::from_ptr(file_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return null_result,
    };
    let path = std::path::Path::new(path_str);

    // Canonicalize when possible so ancestor walks resolve symlinks (submodule
    // worktrees often live inside symlinked trees). Fall back to the raw path
    // when canonicalization fails (e.g., file does not yet exist) — the walk
    // still works on lexical parents.
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    let project_root = match find_project_root_ffi(&resolved) {
        Some(root) => root,
        None => return null_result,
    };

    let rel = match resolved.strip_prefix(&project_root) {
        Ok(p) => p.to_path_buf(),
        Err(_) => return null_result,
    };

    let root_c = match CString::new(project_root.to_string_lossy().as_ref()) {
        Ok(s) => s,
        Err(_) => return null_result,
    };
    let rel_c = match CString::new(rel.to_string_lossy().as_ref()) {
        Ok(s) => s,
        Err(_) => return null_result,
    };

    FfiProjectPath {
        project_root: root_c.into_raw(),
        relative_path: rel_c.into_raw(),
    }
}

/// Free a string returned by any `agent_doc_*` function.
///
/// # Safety
///
// `agent_doc_free_string` and `agent_doc_free_state` moved to
// `agent_doc_ffi` (Wave 5 / `#k9e1` proof-of-concept). They are
// re-exported below via `pub use agent_doc_ffi::*;`. The
// `force_link_core_ffi_symbols` function below references them to
// prevent the static linker from stripping them out of the main cdylib.
pub use agent_doc_ffi::*;

/// Prevent the static linker from stripping the `agent_doc_ffi`
/// symbols out of `libagent_doc.{so,dylib,dll}`. Called from `lib.rs`
/// via a constructor-style reference path so editor plugins
/// (JetBrains, VS Code) continue to find the symbols at runtime.
///
/// The function itself is never called — we just need the symbol
/// references to exist in the main crate's compilation unit so the
/// linker keeps them in the cdylib export table.
#[allow(dead_code)]
fn force_link_core_ffi_symbols() {
    use agent_doc_ffi::{
        FfiComponentList, FfiMergeResult, FfiPatchResult, agent_doc_apply_node_patches,
        agent_doc_apply_patch, agent_doc_apply_patch_with_boundary,
        agent_doc_apply_patch_with_caret, agent_doc_converge_queue_auto, agent_doc_crdt_merge,
        agent_doc_free_state, agent_doc_free_string, agent_doc_frontmatter_agent,
        agent_doc_lossless_tree_capability, agent_doc_lossless_tree_project,
        agent_doc_lossless_tree_projection_current, agent_doc_lossless_tree_render,
        agent_doc_merge_crdt, agent_doc_merge_frontmatter, agent_doc_normalize_template_structure,
        agent_doc_parse_components, agent_doc_rebase_captured_splices, agent_doc_reconcile_text,
        agent_doc_reposition_boundary_to_end, agent_doc_reposition_boundary_to_end_preserve_head,
        agent_doc_reposition_boundary_to_end_preserve_head_with_id,
        agent_doc_reposition_boundary_to_end_with_id, agent_doc_visual_tokens_json,
    };
    let _: unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> FfiPatchResult = agent_doc_apply_patch;
    let _: unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
        i32,
    ) -> FfiPatchResult = agent_doc_apply_patch_with_caret;
    let _: unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> FfiPatchResult = agent_doc_apply_patch_with_boundary;
    let _: unsafe extern "C" fn(*mut c_char) = agent_doc_free_string;
    let _: unsafe extern "C" fn(*mut u8, usize) = agent_doc_free_state;
    let _: unsafe extern "C" fn(*const c_char, *const c_char) -> FfiPatchResult =
        agent_doc_apply_node_patches;
    let _: extern "C" fn() -> *const c_char = agent_doc_lossless_tree_capability;
    let _: unsafe extern "C" fn(*const c_char) -> *mut c_char = agent_doc_lossless_tree_project;
    let _: unsafe extern "C" fn(*const c_char) -> *mut c_char = agent_doc_lossless_tree_render;
    let _: unsafe extern "C" fn(*const c_char, *const c_char) -> i32 =
        agent_doc_lossless_tree_projection_current;
    let _: unsafe extern "C" fn(*const c_char) -> FfiComponentList = agent_doc_parse_components;
    let _: unsafe extern "C" fn(*const c_char) -> *mut c_char = agent_doc_visual_tokens_json;
    let _: unsafe extern "C" fn(*const c_char, *const c_char) -> FfiPatchResult =
        agent_doc_merge_frontmatter;
    let _: unsafe extern "C" fn(*const c_char, std::os::raw::c_int) -> FfiPatchResult =
        agent_doc_converge_queue_auto;
    let _: unsafe extern "C" fn(*const c_char) -> FfiPatchResult = agent_doc_frontmatter_agent;
    let _: unsafe extern "C" fn(*const c_char) -> FfiPatchResult =
        agent_doc_normalize_template_structure;
    let _: unsafe extern "C" fn(*const u8, usize, *const c_char, *const c_char) -> FfiMergeResult =
        agent_doc_crdt_merge;
    let _: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> *mut c_char =
        agent_doc_merge_crdt;
    let _: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, i64) -> *mut c_char =
        agent_doc_reconcile_text;
    let _: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> FfiPatchResult =
        agent_doc_rebase_captured_splices;
    // Editor-as-replica FFI (#crdtauth2).
    let _: unsafe extern "C" fn(u64, *const u8, usize) -> i32 = agent_doc_replica_open;
    let _: unsafe extern "C" fn(u64, u32, u32, *const c_char) -> i32 =
        agent_doc_replica_apply_local;
    let _: unsafe extern "C" fn(u64) -> *mut c_char = agent_doc_replica_text;
    let _: unsafe extern "C" fn(u64, *mut usize) -> *mut u8 = agent_doc_replica_state_vector;
    let _: unsafe extern "C" fn(u64, *const u8, usize, *mut usize) -> *mut u8 =
        agent_doc_replica_diff;
    let _: unsafe extern "C" fn(u64, *const u8, usize) -> i32 = agent_doc_replica_apply_update;
    let _: unsafe extern "C" fn(u64, *mut usize) -> *mut u8 = agent_doc_replica_encode_state;
    let _: unsafe extern "C" fn(u64) -> i32 = agent_doc_replica_close;
    let _: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> c_int =
        agent_doc_reliable_sync_document_op_push;
    let _: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> c_int =
        agent_doc_reliable_sync_text_adopt_push;
    let _: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int =
        agent_doc_reliable_sync_document_op_flush;
    let _: unsafe extern "C" fn(*const c_char) -> FfiPatchResult =
        agent_doc_reposition_boundary_to_end;
    let _: unsafe extern "C" fn(*const c_char, *const c_char) -> FfiPatchResult =
        agent_doc_reposition_boundary_to_end_with_id;
    let _: unsafe extern "C" fn(*const c_char) -> FfiPatchResult =
        agent_doc_reposition_boundary_to_end_preserve_head;
    let _: unsafe extern "C" fn(*const c_char, *const c_char) -> FfiPatchResult =
        agent_doc_reposition_boundary_to_end_preserve_head_with_id;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#implementlazilyowned` step 7: the editor failure-ledger ABI the
    /// JetBrains `EffectFailureLedger` binds counts Lazily attempts per
    /// `(scope, key)`, restarts at 1 after a clear, and drops a disposed scope.
    #[test]
    fn effect_failure_ledger_abi_counts_lazily_attempts_per_scope_and_key() {
        let scope = std::ffi::CString::new("ffi-test.local-editor-flush@1").unwrap();
        let other = std::ffi::CString::new("ffi-test.local-editor-flush@2").unwrap();
        let key = std::ffi::CString::new("/docs/plan.md").unwrap();
        let reason = std::ffi::CString::new("refused").unwrap();
        unsafe {
            assert_eq!(
                agent_doc_effect_failure_count(scope.as_ptr(), key.as_ptr()),
                0
            );
            assert_eq!(
                agent_doc_effect_failure_record(scope.as_ptr(), key.as_ptr(), reason.as_ptr()),
                1
            );
            assert_eq!(
                agent_doc_effect_failure_record(scope.as_ptr(), key.as_ptr(), std::ptr::null()),
                2
            );
            assert_eq!(
                agent_doc_effect_failure_record(other.as_ptr(), key.as_ptr(), reason.as_ptr()),
                1
            );
            assert_eq!(
                agent_doc_effect_failure_count(scope.as_ptr(), key.as_ptr()),
                2
            );
            assert_eq!(
                agent_doc_effect_failure_clear(scope.as_ptr(), key.as_ptr()),
                1
            );
            assert_eq!(
                agent_doc_effect_failure_clear(scope.as_ptr(), key.as_ptr()),
                0
            );
            assert_eq!(
                agent_doc_effect_failure_record(scope.as_ptr(), key.as_ptr(), reason.as_ptr()),
                1
            );
            assert_eq!(agent_doc_effect_failure_clear_scope(scope.as_ptr()), 1);
            assert_eq!(agent_doc_effect_failure_clear_scope(other.as_ptr()), 1);
            assert_eq!(
                agent_doc_effect_failure_record(std::ptr::null(), key.as_ptr(), reason.as_ptr()),
                -1
            );
        }
    }

    #[test]
    fn post_register_projection_accepts_exact_idempotent_relay_target_only() {
        let target = "retained target awaiting editor visibility\n";
        let exact_noop = agent_doc_crdt_relay_io::CpRelayWrite {
            applied: false,
            content_len: target.len(),
            content_hash: agent_doc_hash::content_hash(target),
            update_bytes: 0,
            targets: 0,
            live_editors: 1,
            delivery_converged: false,
        };
        assert!(cp_projection_reached_exact_target(&exact_noop, target));

        let mut mismatched = exact_noop.clone();
        mismatched.content_hash = agent_doc_hash::content_hash("different target\n");
        assert!(!cp_projection_reached_exact_target(&mismatched, target));

        let mut wrong_len = exact_noop;
        wrong_len.content_len += 1;
        assert!(!cp_projection_reached_exact_target(&wrong_len, target));
    }

    /// `#basehashforbiddenstatedb`: inside an editor host the merge base must be
    /// resolvable from the controller's projection plane alone. Every shipped
    /// cdylib entrypoint forbids `state.db` connections for the process, so a
    /// resolver that reaches for `state.db` cannot succeed even once there —
    /// which is what left `editor_ops_recorded` and `editor_op_capture_proof` at
    /// zero for the entire recorded history of two repositories.
    #[test]
    fn document_base_hash_resolves_on_the_editor_plane_without_the_state_db() {
        let tmp = tempfile::TempDir::new().unwrap();
        let agent_dir = tmp.path().join(".agent-doc");
        std::fs::create_dir_all(&agent_dir).unwrap();
        // Unreadable to any direct `state.db` open: the editor plane must never
        // touch it, so this must not change the editor-plane answer.
        std::fs::write(agent_dir.join("state.db"), b"not a sqlite database").unwrap();
        let doc = tmp.path().join("tasks/session.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "body\n").unwrap();

        let direct = ffi_document_base_hash_on_plane(&doc, false)
            .expect_err("the direct state.db plane still fails closed on an unreadable ledger");
        assert!(
            format!("{direct:#}").contains("state db"),
            "the direct plane fails on the ledger it opens, got: {direct:#}"
        );

        // No controller is running for this temporary root, so the editor plane
        // cannot resolve a baseline either — but it must fail on the projection
        // plane it is allowed to read, never on the forbidden ledger. That
        // difference is the whole defect: the old resolver reported the ledger
        // error inside every IDE, where the ledger can never be opened at all.
        let editor = ffi_document_base_hash_on_plane(&doc, true)
            .expect_err("no controller is live for this root");
        let editor = format!("{editor:#}");
        assert!(
            editor.contains("controller"),
            "the editor plane must fail on the controller projection, got: {editor}"
        );
        assert!(
            !editor.contains("state db"),
            "the editor plane must never reach the forbidden state.db, got: {editor}"
        );
    }

    /// GH #170: a controller with no document projection replies with the valid
    /// optional-result envelope `{"data":null,"ok":true}`. The embedded
    /// resolver must treat that as an empty baseline, not as missing envelope
    /// data, so a cold editor can capture its first operation burst.
    #[test]
    fn document_base_hash_maps_a_null_projection_response_to_the_empty_baseline() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = tmp.path().join("tasks/cold-editor.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "body\n").unwrap();
        let _actor =
            agent_doc_controller_io::project_controller::start_state_actor_for_tests(tmp.path())
                .unwrap();

        let hash = ffi_document_base_hash_on_plane(&doc, true)
            .expect("a null projection payload must resolve as the empty baseline");
        assert_eq!(hash, agent_doc_hash::content_hash(""));
    }

    /// `#keystrokeproportional`: the editor plane answers the base hash from
    /// the baseline digest. That is only sound because the merge base text
    /// round-trips through `CrdtDoc` unchanged, so the resolver's hash of the
    /// decoded base IS the baseline's content hash.
    #[test]
    fn document_base_hash_is_the_merge_baseline_content_hash() {
        let doc = std::path::Path::new("/tmp/agent-doc-base-hash-round-trip.md");
        for baseline in [
            "",
            "body\n",
            "crlf\r\nline\r\n",
            "unicode ⟦addressed-at⟧ ✅ 🧪\n",
            &"long prose line\n".repeat(4096),
        ] {
            let resolved = agent_doc_op_capture_io::current_base_hash_from_baseline_with(
                doc,
                baseline,
                |_doc, baseline| {
                    Ok(agent_doc_merge::crdt::CrdtDoc::from_text(baseline).encode_state())
                },
            )
            .unwrap();
            assert_eq!(resolved, agent_doc_hash::content_hash(baseline));
        }
    }

    /// The editor plane reads the checkpointed baseline's identity through the
    /// live controller's digest slice and stamps exactly its content hash.
    #[test]
    fn document_base_hash_reads_the_controller_baseline_digest() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("tasks/digest-editor.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        let baseline = "checkpointed merge base\n".repeat(64);
        std::fs::write(&doc, format!("{baseline}typed\n")).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &baseline, |_, _| {}).unwrap();
        let _actor =
            agent_doc_controller_io::project_controller::start_state_actor_for_tests(tmp.path())
                .unwrap();

        let hash = ffi_document_base_hash_on_plane(&doc, true).unwrap();
        assert_eq!(hash, agent_doc_hash::content_hash(&baseline));
    }

    /// `#basehashsilentnull`: a merge base the resolver cannot project must name
    /// its cause where an operator or agent can read it. Before this, the only
    /// record of the failure was the cdylib's stderr — which a JetBrains IDE
    /// discards — so `editor_op_capture_refused reason=base_hash_unavailable`
    /// stood alone with no cause attached to it anywhere.
    #[test]
    fn document_base_hash_failure_writes_a_named_ops_log_receipt() {
        let tmp = tempfile::TempDir::new().unwrap();
        let agent_dir = tmp.path().join(".agent-doc");
        std::fs::create_dir_all(&agent_dir).unwrap();
        // An unreadable state store is the shape of every observed failure: the
        // projection load errors, so no baseline can be resolved at all.
        std::fs::write(agent_dir.join("state.db"), b"not a sqlite database").unwrap();
        let doc = tmp.path().join("tasks/session.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "body\n").unwrap();

        let file = CString::new(doc.to_string_lossy().as_bytes()).unwrap();
        let hash = unsafe { agent_doc_document_base_hash(file.as_ptr()) };
        assert!(
            hash.is_null(),
            "an unresolvable merge base must still return null to the reporter"
        );

        let ops_log = std::fs::read_to_string(agent_dir.join("logs/ops.log"))
            .expect("a base-hash failure must write an ops.log receipt");
        let line = ops_log
            .lines()
            .find(|line| line.contains(OpsLogEvent::EditorOpBaseHashUnresolved.as_str()))
            .expect("the receipt must name editor_op_base_hash_unresolved");
        assert!(
            line.contains("error="),
            "the receipt must quote the resolver error, got: {line}"
        );
        assert!(
            !line.contains("error=none"),
            "the receipt must carry the actual cause, not an empty field: {line}"
        );
        let error_field = line
            .split("error=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("the receipt must carry an error= field");
        assert!(
            error_field.len() > "none".len(),
            "the error field must survive whitespace collapsing as one token: {line}"
        );
    }

    #[test]
    fn editor_surface_event_ffi_writes_one_shared_cross_editor_schema() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("tasks/session.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "body\n").unwrap();

        let root = CString::new(tmp.path().to_string_lossy().as_bytes()).unwrap();
        let source = CString::new("vscode").unwrap();
        let file = CString::new(doc.to_string_lossy().as_bytes()).unwrap();
        let surface = CString::new("vcs_refresh_save").unwrap();
        let action = CString::new("save_document").unwrap();
        let command = CString::new("save_document").unwrap();
        let patch = CString::new("patch-1").unwrap();
        let status = CString::new("saved").unwrap();

        let recorded = unsafe {
            agent_doc_record_editor_surface_event(
                root.as_ptr(),
                source.as_ptr(),
                file.as_ptr(),
                surface.as_ptr(),
                action.as_ptr(),
                command.as_ptr(),
                patch.as_ptr(),
                status.as_ptr(),
            )
        };
        assert_eq!(recorded, 1);

        let ops = std::fs::read_to_string(tmp.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("editor_surface_event source=vscode"));
        assert!(ops.contains("surface=vcs_refresh_save action=save_document"));
        assert!(ops.contains("agent_command=save_document status=saved"));
        assert!(ops.contains("file=tasks/session.md patch_id=patch-1 doc=session #cyh0"));
    }

    /// `#controllerrecyclelost`: the JetBrains plugin reports a paused attach
    /// through this one native call (`status=attach_refused_ambiguous-retained-projection`,
    /// 2026-11-04 `sdk-dev.md`). The call durably records the hold against the
    /// calling editor process, and the next registration outcome that is not a
    /// hold supersedes it, so the retained-write readers can name the operator
    /// action without a plugin generation.
    #[test]
    fn a_paused_replica_attach_event_records_and_a_later_outcome_clears_the_hold() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("tasks/sdk-dev.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "body\n").unwrap();
        let record = |status: &str| {
            let root = CString::new(tmp.path().to_string_lossy().as_bytes()).unwrap();
            let source = CString::new("jetbrains").unwrap();
            let file = CString::new(doc.to_string_lossy().as_bytes()).unwrap();
            let surface = CString::new("replica_registration").unwrap();
            let action = CString::new("replica_attach").unwrap();
            let command = CString::new("automatic_attach").unwrap();
            let status = CString::new(status).unwrap();
            unsafe {
                agent_doc_record_editor_surface_event(
                    root.as_ptr(),
                    source.as_ptr(),
                    file.as_ptr(),
                    surface.as_ptr(),
                    action.as_ptr(),
                    command.as_ptr(),
                    ptr::null(),
                    status.as_ptr(),
                )
            }
        };

        assert_eq!(record("attach_refused_ambiguous-retained-projection"), 1);
        let hold = agent_doc_crdt_relay_io::editor_attach_hold::load(tmp.path(), &doc)
            .unwrap()
            .expect("the paused attach is durably recorded");
        assert_eq!(hold.status_token, "ambiguous-retained-projection");
        assert_eq!(hold.editor_source, "jetbrains");
        assert_eq!(hold.editor_pid, std::process::id());
        assert_eq!(
            agent_doc_crdt_relay_io::editor_attach_hold::observe(&doc),
            Some(hold)
        );

        // A transient refusal re-arms the editor's own retry: no longer a hold.
        assert_eq!(record("attach_refused_controller-register"), 1);
        assert_eq!(
            agent_doc_crdt_relay_io::editor_attach_hold::load(tmp.path(), &doc).unwrap(),
            None
        );
        let ops = std::fs::read_to_string(tmp.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("editor_attach_hold_transition file=tasks/sdk-dev.md source=jetbrains"),
            "{ops}"
        );
        assert!(
            ops.contains("action=recorded status_token=ambiguous-retained-projection"),
            "{ops}"
        );
        assert!(ops.contains("action=superseded removed=true"), "{ops}");
    }

    #[test]
    fn editor_reregister_never_returns_a_divergent_whole_document_candidate() {
        let file = std::path::Path::new("session.md");
        let live = "<!-- agent:exchange -->\n❯ live prompt\n<!-- /agent:exchange -->\n";
        let stale = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n";

        assert_eq!(
            exact_editor_reregister_candidate(file, live, Some(live.to_string())).as_deref(),
            Some(live),
        );
        assert_eq!(
            exact_editor_reregister_candidate(file, live, Some(stale.to_string())),
            None,
        );
    }

    #[test]
    fn post_register_reconnect_returns_semantic_replay_over_exact_editor_cut() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let baseline = concat!(
            "---\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: base — gpt-5\n\nBase response.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#deleted-unsaved]\n",
            "- do [#kept]\n",
            "<!-- /agent:queue -->\n",
        );
        let editor_cut = baseline.replace("- do [#deleted-unsaved]\n", "");
        let target = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: retained — gpt-5\n\nRetained response.\n<!-- /agent:exchange -->",
        );
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(&file, baseline).unwrap();
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &file,
            baseline,
            &target,
            "ffi_post_register_test",
            agent_doc_state_backbone::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
        )
        .unwrap();

        let path = CString::new(file.to_string_lossy().as_bytes()).unwrap();
        let editor = CString::new(editor_cut.as_bytes()).unwrap();
        let ptr = unsafe {
            agent_doc_deferred_write_post_register_content(path.as_ptr(), editor.as_ptr())
        };
        assert!(!ptr.is_null());
        let recovered = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(ptr) };

        assert!(recovered.contains("Retained response."));
        assert!(recovered.contains("- do [#kept]"));
        assert!(!recovered.contains("- do [#deleted-unsaved]"));
        assert_ne!(recovered, editor_cut);
        assert_eq!(
            exact_editor_reregister_candidate(&file, &editor_cut, Some(recovered)),
            None,
            "the legacy reconnect entrypoint must remain fail-closed",
        );

        let projected = unsafe {
            agent_doc_deferred_write_post_register_project(path.as_ptr(), editor.as_ptr())
        };
        assert_eq!(
            projected, 0,
            "a model-less endpoint must not admit an editor mutation",
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            baseline,
            "post-registration FFI is transport-only and must not write disk",
        );
    }

    /// `#idedeferredspin` (2026-12-04, JetBrains, 990 KB `sdk-dev.md`): the
    /// post-register projection replays every retained intent over the editor
    /// cut. Each replay built whole-document `TextCrdt`s only to carry text as
    /// encoded state, so one call held the document's replica lane at 100% of a
    /// core for about 90 s. A large document with a three-intent journal must
    /// replay as text work.
    ///
    /// The assertion counts builds, and the count depends on the intents, not
    /// on the size: with an eager `CrdtDoc` this replay builds 11 at 2 KB and
    /// at 1 MB. The size only has to select the large-document branches, and
    /// the merge switches at 64 KiB (`COMPONENT_BODY_MYERS_MAX_BYTES` in
    /// `agent-doc-merge`). A megabyte took about 50 s in a debug build, since
    /// the rest of the replay is linear in the document. The counter covers
    /// `CrdtDoc` only, not the leaves of the lossless-tree merge.
    #[test]
    fn post_register_projection_of_a_large_journal_builds_no_text_crdt() {
        const HISTORY_BYTES: usize = 72 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let mut history = String::new();
        let mut topic = 0usize;
        while history.len() < HISTORY_BYTES {
            topic += 1;
            history.push_str(&format!(
                "### Re: topic {topic} — gpt-5\n\nCommitted response {topic}.\n- detail {topic}\n\n",
            ));
        }
        let baseline = format!(
            "---\nagent_doc_format: template\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n{history}<!-- /agent:exchange -->\n\n<!-- agent:queue go -->\n- do [#first]\n<!-- /agent:queue -->\n",
        );
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(&file, &baseline).unwrap();
        let mut retained = baseline.clone();
        for row in ["second", "third", "fourth"] {
            let target = retained.replace(
                "<!-- /agent:queue -->",
                &format!("- do [#{row}]\n<!-- /agent:queue -->"),
            );
            agent_doc_document_realtime_io::retain_deferred_document_write_target(
                &file,
                &retained,
                &target,
                "ffi_post_register_large_test",
                agent_doc_state_backbone::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
            )
            .unwrap();
            retained = target;
        }
        let editor_cut = baseline.replace(
            "<!-- /agent:exchange -->",
            "\u{276f} The operator types a new prompt.\n<!-- /agent:exchange -->",
        );

        let path = CString::new(file.to_string_lossy().as_bytes()).unwrap();
        let editor = CString::new(editor_cut.as_bytes()).unwrap();
        let before = agent_doc_merge::crdt::crdt_doc_materializations_on_this_thread();
        let projected = unsafe {
            agent_doc_deferred_write_post_register_project(path.as_ptr(), editor.as_ptr())
        };
        let built = agent_doc_merge::crdt::crdt_doc_materializations_on_this_thread() - before;

        assert_eq!(
            built, 0,
            "the post-register replay is text work; it built {built} whole-document TextCrdts",
        );
        assert_eq!(
            projected, 0,
            "a model-less endpoint must not admit an editor mutation",
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            baseline,
            "post-registration FFI is transport-only and must not write disk",
        );
    }

    /// GH #274 reproduction: the editor baseline holds a lossy (`?` for every
    /// non-ASCII character) copy of the response the retained write carries.
    /// The semantic replay alone puts the correct response beside the lossy
    /// one; the reconnect candidate must refuse instead of projecting both.
    #[test]
    fn gh274_post_register_reconnect_refuses_original_beside_lossy_copy() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let response = concat!(
            "### Re: upgrade to 0.35.508 and viewpane issue dispatched \u{2014} opus-5.5 \u{b7} 2026-10-15T11:20-04:00\n\n",
            "- **Upgraded 0.35.505 \u{2192} 0.35.508** (`agent-doc upgrade`, exit 0).\n",
        );
        let lossy: String = response
            .chars()
            .map(|ch| if ch.is_ascii() { ch } else { '?' })
            .collect();
        let baseline = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange -->\n",
            "\u{276f} upgrade please\n",
            "<!-- /agent:exchange -->\n",
        );
        let target = baseline.replace(
            "<!-- /agent:exchange -->",
            &format!("{response}<!-- /agent:exchange -->"),
        );
        let editor_cut = baseline.replace(
            "<!-- /agent:exchange -->",
            &format!("{lossy}<!-- /agent:exchange -->"),
        );
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(&file, baseline).unwrap();
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &file,
            baseline,
            &target,
            "ffi_gh274_test",
            agent_doc_state_backbone::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
        )
        .unwrap();

        let unchecked = deferred_write_reconnect_candidate_unchecked(&file, &editor_cut)
            .expect("the retained write replays over the lossy editor cut");
        assert!(unchecked.contains(response) && unchecked.contains(&lossy));

        let path = CString::new(file.to_string_lossy().as_bytes()).unwrap();
        let editor = CString::new(editor_cut.as_bytes()).unwrap();
        let ptr = unsafe {
            agent_doc_deferred_write_post_register_content(path.as_ptr(), editor.as_ptr())
        };
        assert!(
            ptr.is_null(),
            "a candidate carrying both copies must not be returned"
        );
        let projected = unsafe {
            agent_doc_deferred_write_post_register_project(path.as_ptr(), editor.as_ptr())
        };
        assert_eq!(
            projected, 1,
            "nothing is projected; the editor keeps its bytes"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), baseline);
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains("deferred_write_lossy_copy_refused")
                && ops.contains("kind=lossy_committed_text_copy"),
            "{ops}"
        );
    }

    #[test]
    fn state_projection_ffi_round_trip() {
        use agent_doc_state_backbone::{StateEvent, StateFact};

        let doc_hash = "state_projection_ffi_round_trip_doc";
        let event = StateEvent::new(
            "evt-ffi-roundtrip-1",
            StateFact::BaselineSaved {
                document_hash: doc_hash.to_string(),
                cycle_id: "cycle-1".to_string(),
                baseline_hash: "baseline-1".to_string(),
                baseline_path: None,
            },
        );
        let fact_json = CString::new(serde_json::to_string(&event).unwrap()).unwrap();
        let doc_hash_c = CString::new(doc_hash).unwrap();

        let rc = unsafe { agent_doc_record_state_event(doc_hash_c.as_ptr(), fact_json.as_ptr()) };
        assert_eq!(
            1, rc,
            "record_state_event should succeed on valid StateEvent JSON"
        );

        let proj_ptr = unsafe { agent_doc_state_projection(doc_hash_c.as_ptr()) };
        let proj = unsafe { CStr::from_ptr(proj_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        drop(unsafe { CString::from_raw(proj_ptr) });

        assert_ne!(
            "null", proj,
            "projection should exist after recording an event"
        );
        assert!(
            proj.contains(doc_hash),
            "projection should reference the document hash: {proj}"
        );

        // Replaying the same event_id still appends (returns 1); the projection's
        // seen_event_ids dedupe absorbs the duplicate on the next project() call.
        let replay_rc =
            unsafe { agent_doc_record_state_event(doc_hash_c.as_ptr(), fact_json.as_ptr()) };
        assert_eq!(1, replay_rc, "replay record should still return success");

        // Unknown document_hash yields "null".
        let missing_c = CString::new("no-such-doc-hash").unwrap();
        let missing_ptr = unsafe { agent_doc_state_projection(missing_c.as_ptr()) };
        let missing = unsafe { CStr::from_ptr(missing_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        drop(unsafe { CString::from_raw(missing_ptr) });
        assert_eq!(
            "null", missing,
            "unknown document_hash should project to null"
        );
    }

    #[test]
    fn state_projection_ffi_accepts_editor_patch_applied_event() {
        let doc_hash = "state_projection_ffi_applied_doc";
        let event_json = CString::new(format!(
            r#"{{
                "event_id":"{doc_hash}:applied",
                "fact":{{
                    "type":"editor_patch_applied",
                    "document_hash":"{doc_hash}",
                    "patch_id":"patch-applied",
                    "actor_generation":1
                }}
            }}"#
        ))
        .unwrap();
        let doc_hash_c = CString::new(doc_hash).unwrap();

        let rc = unsafe { agent_doc_record_state_event(doc_hash_c.as_ptr(), event_json.as_ptr()) };
        assert_eq!(1, rc, "applied lazily receipt events should be accepted");
    }

    #[test]
    fn state_projection_ffi_rejects_unknown_legacy_receipt_event() {
        let doc_hash = "state_projection_ffi_legacy_receipt_doc";
        let event_json = CString::new(format!(
            r#"{{
                "event_id":"{doc_hash}:legacy-receipt",
                "fact":{{
                    "type":"legacy_editor_receipt_observed",
                    "document_hash":"{doc_hash}",
                    "patch_id":"patch-legacy",
                    "actor_generation":1
                }}
            }}"#
        ))
        .unwrap();
        let doc_hash_c = CString::new(doc_hash).unwrap();

        let rc = unsafe { agent_doc_record_state_event(doc_hash_c.as_ptr(), event_json.as_ptr()) };
        assert_eq!(0, rc, "unknown legacy receipt events must be rejected");
    }

    #[test]
    fn editor_patch_applied_ffi_records_lazily_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let file = tmp.path().join("doc.md");
        std::fs::write(&file, "hello\n").unwrap();
        let canonical = file.canonicalize().unwrap();
        let doc_hash = agent_doc_hash::document_id_for_path(&canonical);
        let file_c = CString::new(canonical.to_string_lossy().as_ref()).unwrap();
        let patch_c = CString::new("patch-applied-ffi").unwrap();

        let rc = unsafe { agent_doc_editor_patch_applied(file_c.as_ptr(), patch_c.as_ptr(), 7) };
        assert_eq!(1, rc, "applied receipt should be recorded");

        let doc_hash_c = CString::new(doc_hash.clone()).unwrap();
        let proj_ptr = unsafe { agent_doc_state_projection(doc_hash_c.as_ptr()) };
        let proj = unsafe { CStr::from_ptr(proj_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        drop(unsafe { CString::from_raw(proj_ptr) });
        assert!(
            proj.contains(r#""phase":"applied""#),
            "projection should contain applied transport receipt: {proj}"
        );

        let durable =
            agent_doc_controller_io::project_controller::load_state_backbone_projection(tmp.path())
                .unwrap();
        let document = durable
            .document(&doc_hash)
            .expect("durable receipt should project for the document");
        assert_eq!(
            document
                .transport
                .patches
                .get("patch-applied-ffi")
                .map(|patch| patch.phase),
            Some(agent_doc_state_backbone::TransportPatchPhase::Applied)
        );
    }

    #[test]
    fn editor_patch_rejected_ffi_records_durable_lazily_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let file = tmp.path().join("doc.md");
        std::fs::write(&file, "hello\n").unwrap();
        let canonical = file.canonicalize().unwrap();
        let doc_hash = agent_doc_hash::document_id_for_path(&canonical);
        let file_c = CString::new(canonical.to_string_lossy().as_ref()).unwrap();
        let patch_c = CString::new("patch-rejected-ffi").unwrap();
        let reason_c = CString::new("file_apply_failed").unwrap();

        let rc = unsafe {
            agent_doc_editor_patch_rejected(file_c.as_ptr(), patch_c.as_ptr(), 8, reason_c.as_ptr())
        };
        assert_eq!(1, rc, "rejected receipt should be recorded durably");

        let durable =
            agent_doc_controller_io::project_controller::load_state_backbone_projection(tmp.path())
                .unwrap();
        let document = durable
            .document(&doc_hash)
            .expect("durable rejection should project for the document");
        assert_eq!(
            document
                .transport
                .patches
                .get("patch-rejected-ffi")
                .map(|patch| patch.phase),
            Some(agent_doc_state_backbone::TransportPatchPhase::Rejected)
        );
        assert_eq!(
            document.transport.last_rejected_reason.as_deref(),
            Some("file_apply_failed")
        );
    }

    #[test]
    fn record_state_event_stamps_and_gates_queue_hosting_epoch() {
        use agent_doc_state_backbone::{StateEvent, StateFact};

        let doc_hash = "ffi_hosting_epoch_gate_doc";
        let doc_hash_c = CString::new(doc_hash).unwrap();

        let record = |event: &StateEvent| {
            let json = CString::new(serde_json::to_string(event).unwrap()).unwrap();
            let rc = unsafe { agent_doc_record_state_event(doc_hash_c.as_ptr(), json.as_ptr()) };
            assert_eq!(1, rc, "record_state_event should succeed");
        };
        let projection = || {
            let ptr = unsafe { agent_doc_state_projection(doc_hash_c.as_ptr()) };
            let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
            drop(unsafe { CString::from_raw(ptr) });
            json
        };

        // Supervisor begins hosting on a pane (hosting epoch 1).
        record(&StateEvent::new(
            "ffi-host-1",
            StateFact::SupervisorHosting {
                document_hash: doc_hash.to_string(),
                pane_session: "%9:ffi-session".to_string(),
                lease_epoch: 1,
            },
        ));
        // A live producer reports a completed head WITHOUT a hosting_epoch; the
        // binary stamps it with epoch 1 so it is accepted now.
        record(&StateEvent::new(
            "ffi-done-1",
            StateFact::QueueHeadCompleted {
                document_hash: doc_hash.to_string(),
                node_key: "ffi-answered-head".to_string(),
                backlog_id: None,
                hosting_epoch: None,
            },
        ));
        assert!(
            projection().contains("ffi-answered-head"),
            "in-hosting completed head should be accepted and projected"
        );

        // Supervisor re-hosts at a higher lease epoch (switch boundary): the
        // answered-head residue is dropped by the reset.
        record(&StateEvent::new(
            "ffi-host-2",
            StateFact::SupervisorHosting {
                document_hash: doc_hash.to_string(),
                pane_session: "%9:ffi-session".to_string(),
                lease_epoch: 2,
            },
        ));
        assert!(
            !projection().contains("ffi-answered-head"),
            "fresh host must drop the prior hosting's answered-head residue"
        );

        // A stale producer replays the answered head stamped with the OLD epoch;
        // it must be rejected, not re-injected.
        record(&StateEvent::new(
            "ffi-stale-done",
            StateFact::QueueHeadCompleted {
                document_hash: doc_hash.to_string(),
                node_key: "ffi-answered-head".to_string(),
                backlog_id: None,
                hosting_epoch: Some(1),
            },
        ));
        assert!(
            !projection().contains("ffi-answered-head"),
            "stale-epoch queue replay must not re-inject the answered head"
        );
    }

    #[test]
    fn state_subscribe_ffi_emits_snapshot_then_delta() {
        use agent_doc_state_backbone::{StateEvent, StateFact};

        let doc_hash = "state_subscribe_ffi_round_trip_doc";
        let doc_hash_c = CString::new(doc_hash).unwrap();

        // Cold read with no events: snapshot, epoch 0, empty graph.
        let cold_ptr = unsafe { agent_doc_state_subscribe(doc_hash_c.as_ptr(), 0) };
        let cold = unsafe { CStr::from_ptr(cold_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        drop(unsafe { CString::from_raw(cold_ptr) });
        assert!(
            cold.contains("\"Snapshot\""),
            "cold subscribe with no state must yield a native Snapshot: {cold}"
        );
        assert!(
            cold.contains("\"epoch\":0"),
            "empty cold read is epoch 0: {cold}"
        );

        // Record one baseline event.
        let baseline = StateEvent::new(
            "evt-subscribe-ffi-1",
            StateFact::BaselineSaved {
                document_hash: doc_hash.to_string(),
                cycle_id: "cycle-subscribe".to_string(),
                baseline_hash: "bl-subscribe".to_string(),
                baseline_path: None,
            },
        );
        let baseline_json = CString::new(serde_json::to_string(&baseline).unwrap()).unwrap();
        let rc =
            unsafe { agent_doc_record_state_event(doc_hash_c.as_ptr(), baseline_json.as_ptr()) };
        assert_eq!(1, rc, "record_state_event should succeed");

        // Cold read now carries the baseline node at epoch 1.
        let cold_ptr = unsafe { agent_doc_state_subscribe(doc_hash_c.as_ptr(), 0) };
        let cold = unsafe { CStr::from_ptr(cold_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        drop(unsafe { CString::from_raw(cold_ptr) });
        assert!(
            cold.contains("\"epoch\":1"),
            "one accepted event bumps epoch: {cold}"
        );
        assert!(
            cold.contains("agent_doc.document.baseline"),
            "cold snapshot must include the baseline type_tag: {cold}"
        );

        // Warm read at last_epoch=1 (caller is current) yields a no-op delta.
        let delta_ptr = unsafe { agent_doc_state_subscribe(doc_hash_c.as_ptr(), 1) };
        let delta = unsafe { CStr::from_ptr(delta_ptr) }
            .to_str()
            .unwrap()
            .to_string();
        drop(unsafe { CString::from_raw(delta_ptr) });
        assert!(
            delta.contains("\"Delta\""),
            "warm read must yield a native Delta: {delta}"
        );
        assert!(
            delta.contains("\"base_epoch\":1") && delta.contains("\"epoch\":1"),
            "no-op delta keeps base_epoch == epoch == current: {delta}"
        );
        assert!(
            delta.contains("\"ops\":[]"),
            "caller-current delta must be empty: {delta}"
        );
    }

    #[test]
    fn record_editor_ops_json_ffi_bases_an_attested_burst_on_its_pre_text() {
        // `#keylogrebase`: the JetBrains reporter stamps the merge baseline its
        // memo resolved, which lags the buffer after a compaction. An attested
        // burst must be labelled by the text it was typed into instead, and the
        // receipt must say both so the window is visible in ops.log.
        use agent_doc_op_capture_io as op_capture;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let stale_baseline = "pre-compaction text with a long history\n";
        let typed_into = "compacted\n";
        let ops = vec![agent_doc_merge::crdt::EditorOp::Insert {
            offset: 0,
            text: "- ".into(),
        }];
        let after = agent_doc_merge::crdt::replay_editor_ops(typed_into, &ops).unwrap();
        let attested = serde_json::json!({
            "pre_hash": agent_doc_hash::content_hash(typed_into),
            "post_hash": agent_doc_hash::content_hash(&after),
            "ops": ops,
        });
        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let base_c = CString::new(agent_doc_hash::content_hash(stale_baseline)).unwrap();
        let ops_c = CString::new(attested.to_string()).unwrap();
        let rc = unsafe {
            agent_doc_record_editor_ops_json(file_c.as_ptr(), base_c.as_ptr(), ops_c.as_ptr())
        };
        assert_eq!(rc, 1, "an attested burst must record");
        assert!(
            op_capture::editor_ops_for_base(&doc, stale_baseline)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            op_capture::verified_editor_ops_for_base(&doc, typed_into).unwrap(),
            Some(ops)
        );
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        let receipt = log
            .lines()
            .find(|line| line.contains("editor_ops_recorded count=1"))
            .expect("recorded receipt");
        assert!(
            receipt.contains(&format!(
                "lineage_pre={}",
                &agent_doc_hash::content_hash(typed_into)[..12]
            )) && receipt.contains("#keylogrebase"),
            "{receipt}"
        );

        // An attestation that names no text is malformed, not a legacy batch.
        let empty = CString::new(r#"{"pre_hash":"","post_hash":"x","ops":[]}"#).unwrap();
        let rc = unsafe {
            agent_doc_record_editor_ops_json(file_c.as_ptr(), base_c.as_ptr(), empty.as_ptr())
        };
        assert_eq!(rc, 0);
    }

    /// `#componentownclose`: the incident edit (one burst deleting the
    /// loop's close, the todo heading, its opener and items) reaches the
    /// editor-op path as offsets and lengths only. The check must warn at edit
    /// time with the same `⚠ agent-doc:` diagnostic the relay fence writes,
    /// once, and the repairing burst must clear it.
    #[test]
    fn editor_ops_marker_check_warns_on_a_removed_marker_and_clears_on_repair() {
        use agent_doc_element::sibling_span_fixture::{
            ALL_EDITS, ALL_STYLES, LoopEdit, document, edit_is_structurally_valid,
        };
        for style in ALL_STYLES {
            for edit in ALL_EDITS {
                let dir = tempfile::TempDir::new().unwrap();
                std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
                let doc = dir.path().join("bugs.md");
                let valid = document(style, LoopEdit::None);
                std::fs::write(&doc, &valid).unwrap();
                let edited = document(style, edit);
                let label = format!("{style:?}/{edit:?}");

                let check = |before: &str, after: &str| {
                    let file_c = CString::new(doc.to_str().unwrap()).unwrap();
                    let pre_c = CString::new(before).unwrap();
                    let post_c = CString::new(after).unwrap();
                    unsafe {
                        agent_doc_check_editor_ops_component_markers(
                            file_c.as_ptr(),
                            pre_c.as_ptr(),
                            post_c.as_ptr(),
                        )
                    }
                };
                let diagnostic_path =
                    agent_doc_controller::editor_route_error::editor_route_error_path_for_file(
                        &doc,
                    )
                    .expect("diagnostic path");
                let ops_log = || {
                    std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log"))
                        .unwrap_or_default()
                };

                if edit_is_structurally_valid(edit) {
                    assert_eq!(check(&valid, &edited), 0, "{label}: a valid edit is silent");
                    assert!(!diagnostic_path.exists(), "{label}");
                    continue;
                }

                assert_eq!(
                    check(&valid, &edited),
                    1,
                    "{label}: a removed marker must warn"
                );
                let reason = agent_doc_element::element::component_parse_failure(&edited)
                    .expect("the edit breaks the markers");
                assert_eq!(
                    std::fs::read_to_string(&diagnostic_path).expect("diagnostic written"),
                    agent_doc_crdt_relay_io::reseed_structure_refusal_diagnostic(&doc, &reason),
                    "{label}: the editor-op path writes the relay fence's diagnostic"
                );
                // Only a warning: disk (and so the editor text) is untouched.
                assert_eq!(std::fs::read_to_string(&doc).unwrap(), valid, "{label}");

                // Typing on in the broken buffer neither re-warns nor clears.
                let typed_on = format!("{edited}more\n");
                assert_eq!(check(&edited, &typed_on), 0, "{label}");
                assert!(diagnostic_path.is_file(), "{label}");
                assert_eq!(
                    ops_log()
                        .matches(agent_doc_crdt_relay_io::EDITOR_OPS_MARKERS_REMOVED_EVENT)
                        .count(),
                    1,
                    "{label}: one receipt per distinct break: {}",
                    ops_log()
                );

                // The repairing burst (restoring the markers) clears it.
                assert_eq!(check(&typed_on, &valid), 2, "{label}");
                assert!(!diagnostic_path.exists(), "{label}");
                assert!(
                    ops_log().contains(agent_doc_crdt_relay_io::EDITOR_OPS_MARKERS_REPAIRED_EVENT),
                    "{label}: {}",
                    ops_log()
                );
            }
        }
    }

    /// `#componentownclose`: only a deleted marker warns. A marker retyped
    /// in place or a half-typed code fence is operator text in progress, and a
    /// check that cannot read its arguments refuses instead of guessing.
    #[test]
    fn editor_ops_marker_check_ignores_in_place_marker_edits_and_bad_input() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("plan.md");
        let before =
            "intro\n<!-- agent:backlog priority queue -->\n- [ ] item\n<!-- /agent:backlog -->\n";
        std::fs::write(&doc, before).unwrap();
        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let pre_c = CString::new(before).unwrap();
        for after in [
            before.replace("agent:backlog priority", "agent: priority"),
            before.replace("- [ ] item\n", "- [ ] item\n```\n"),
        ] {
            let post_c = CString::new(after.as_str()).unwrap();
            let rc = unsafe {
                agent_doc_check_editor_ops_component_markers(
                    file_c.as_ptr(),
                    pre_c.as_ptr(),
                    post_c.as_ptr(),
                )
            };
            assert_eq!(rc, 0, "{after}");
        }
        let diagnostic_path =
            agent_doc_controller::editor_route_error::editor_route_error_path_for_file(&doc)
                .expect("diagnostic path");
        assert!(!diagnostic_path.exists());
        let rc = unsafe {
            agent_doc_check_editor_ops_component_markers(
                std::ptr::null(),
                pre_c.as_ptr(),
                pre_c.as_ptr(),
            )
        };
        assert_eq!(rc, -1);
    }

    #[test]
    fn record_editor_op_ffi_writes_base_keyed_sidecar() {
        use agent_doc_op_capture_io as op_capture;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let base_text = "hello world\n";
        let base_hash = agent_doc_hash::content_hash(base_text);

        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let base_c = CString::new(base_hash.as_str()).unwrap();
        let insert_kind = CString::new("insert").unwrap();
        let delete_kind = CString::new("delete").unwrap();
        let text_c = CString::new("!").unwrap();

        // Insert op records (returns 1).
        let rc = unsafe {
            agent_doc_record_editor_op(
                file_c.as_ptr(),
                base_c.as_ptr(),
                insert_kind.as_ptr(),
                5,
                text_c.as_ptr(),
                0,
            )
        };
        assert_eq!(rc, 1, "valid insert op must record");

        // Delete op appends within the same epoch (null insert_text is allowed).
        let rc = unsafe {
            agent_doc_record_editor_op(
                file_c.as_ptr(),
                base_c.as_ptr(),
                delete_kind.as_ptr(),
                0,
                std::ptr::null(),
                3,
            )
        };
        assert_eq!(rc, 1, "valid delete op must record");

        // The consumer trusts the sidecar only against the matching base, and the
        // ops round-trip in editor order.
        let ops = op_capture::editor_ops_for_base(&doc, base_text)
            .unwrap()
            .expect("ops captured against the base must be trusted");
        assert_eq!(ops.len(), 2);
        assert_eq!(
            ops[0],
            agent_doc_merge::crdt::EditorOp::Insert {
                offset: 5,
                text: "!".into()
            }
        );
        assert_eq!(
            ops[1],
            agent_doc_merge::crdt::EditorOp::Delete { offset: 0, len: 3 }
        );

        // Unknown kind and negative offset fail closed (return 0, record nothing).
        let bad_kind = CString::new("replace").unwrap();
        let rc = unsafe {
            agent_doc_record_editor_op(
                file_c.as_ptr(),
                base_c.as_ptr(),
                bad_kind.as_ptr(),
                0,
                text_c.as_ptr(),
                0,
            )
        };
        assert_eq!(rc, 0, "unknown op_kind must fail closed");
        let rc = unsafe {
            agent_doc_record_editor_op(
                file_c.as_ptr(),
                base_c.as_ptr(),
                insert_kind.as_ptr(),
                -1,
                text_c.as_ptr(),
                0,
            )
        };
        assert_eq!(rc, 0, "negative offset must fail closed");
        let ops = op_capture::editor_ops_for_base(&doc, base_text)
            .unwrap()
            .unwrap();
        assert_eq!(ops.len(), 2, "failed ops must not be recorded");
    }

    #[test]
    fn clear_editor_op_epoch_ffi_prevents_cross_projection_replay() {
        use agent_doc_op_capture_io as op_capture;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let base_text = "before projection\n";
        let base_hash = agent_doc_hash::content_hash(base_text);
        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let base_c = CString::new(base_hash.as_str()).unwrap();
        let delete_kind = CString::new("delete").unwrap();
        assert_eq!(
            unsafe {
                agent_doc_record_editor_op(
                    file_c.as_ptr(),
                    base_c.as_ptr(),
                    delete_kind.as_ptr(),
                    0,
                    std::ptr::null(),
                    1,
                )
            },
            1
        );
        assert!(op_capture::has_pending_editor_ops(&doc));

        assert_eq!(
            unsafe { agent_doc_clear_editor_op_epoch(file_c.as_ptr()) },
            1
        );
        assert!(
            !op_capture::has_pending_editor_ops(&doc),
            "a remote projection must end the previous op epoch"
        );
        assert!(
            op_capture::editor_ops_for_base(&doc, base_text)
                .unwrap()
                .is_none(),
            "later edits cannot inherit operations from the prior frontier"
        );
    }

    #[test]
    fn record_editor_op_ffi_preserves_non_ascii_byte_offsets() {
        use agent_doc_op_capture_io as op_capture;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let base_text = "café 日本 😀\n";
        let base_hash = agent_doc_hash::content_hash(base_text);
        let offset = "café ".len() as i64;
        let delete_len = "日本".len() as i64;

        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let base_c = CString::new(base_hash.as_str()).unwrap();
        let insert_kind = CString::new("insert").unwrap();
        let delete_kind = CString::new("delete").unwrap();
        let insert_text = CString::new("世界").unwrap();

        let rc = unsafe {
            agent_doc_record_editor_op(
                file_c.as_ptr(),
                base_c.as_ptr(),
                delete_kind.as_ptr(),
                offset,
                std::ptr::null(),
                delete_len,
            )
        };
        assert_eq!(rc, 1, "valid non-ASCII delete op must record");
        let rc = unsafe {
            agent_doc_record_editor_op(
                file_c.as_ptr(),
                base_c.as_ptr(),
                insert_kind.as_ptr(),
                offset,
                insert_text.as_ptr(),
                0,
            )
        };
        assert_eq!(rc, 1, "valid non-ASCII insert op must record");

        let ops = op_capture::editor_ops_for_base(&doc, base_text)
            .unwrap()
            .expect("non-ASCII ops captured against the base must be trusted");
        assert_eq!(
            ops,
            vec![
                agent_doc_merge::crdt::EditorOp::Delete { offset: 6, len: 6 },
                agent_doc_merge::crdt::EditorOp::Insert {
                    offset: 6,
                    text: "世界".into()
                },
            ]
        );

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("editor_op_recorded kind=delete offset=6 delete_len=6"),
            "delete byte evidence missing:\n{ops_log}"
        );
        assert!(
            ops_log.contains(
                "editor_op_recorded kind=insert offset=6 insert_bytes=6 insert_non_ascii=true"
            ),
            "insert byte evidence missing:\n{ops_log}"
        );
        assert!(
            !ops_log.contains('�'),
            "ops log should not contain mojibake:\n{ops_log}"
        );
    }

    #[test]
    fn op_capture_refusal_receipt_names_its_reason_on_one_line() {
        // `#opcapturedormant`: a dormant ledger writes no producer and no failure
        // marker, so the refusal receipt is the only evidence of WHY. It has to stay
        // one parseable line with a `reason=` field even when the detail has spaces.
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let reason_c = CString::new("shadow_replay_mismatch").unwrap();
        let detail_c = CString::new("ops=3 operator_ops=2").unwrap();
        let rc = unsafe {
            agent_doc_log_editor_op_capture_refusal(
                file_c.as_ptr(),
                reason_c.as_ptr(),
                detail_c.as_ptr(),
            )
        };
        assert_eq!(rc, 1, "a well-formed refusal must be recorded");

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        let receipt = ops_log
            .lines()
            .find(|line| OpsLogEvent::EditorOpCaptureRefused.is_line(line))
            .unwrap_or_else(|| panic!("no refusal receipt written:\n{ops_log}"));
        assert!(
            receipt.contains("reason=shadow_replay_mismatch"),
            "the reason must be a parseable field: {receipt}"
        );
        assert!(
            receipt.contains("detail=ops=3_operator_ops=2"),
            "whitespace in the detail must not split the field: {receipt}"
        );
        assert!(
            receipt.contains("#opcapturedormant"),
            "the receipt must carry its anchor: {receipt}"
        );
    }

    #[test]
    fn op_capture_refusal_receipt_records_an_empty_detail_as_none() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let reason_c = CString::new("base_hash_unavailable").unwrap();
        let detail_c = CString::new("").unwrap();
        let rc = unsafe {
            agent_doc_log_editor_op_capture_refusal(
                file_c.as_ptr(),
                reason_c.as_ptr(),
                detail_c.as_ptr(),
            )
        };
        assert_eq!(rc, 1);

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("reason=base_hash_unavailable detail=none"),
            "an empty detail must not leave a dangling field:\n{ops_log}"
        );
    }

    #[test]
    fn identical_op_capture_refusals_write_one_receipt_not_one_per_attempt() {
        // GH #242: one requeued burst was refused 32,277 times in 92 minutes, each
        // writing an ops.log line and making a Lazily actor round trip. Identical
        // repeats inside the coalescing window must write nothing further.
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        let file_c = CString::new(doc.to_str().unwrap()).unwrap();
        let reason_c = CString::new("shadow_replay_mismatch").unwrap();
        let detail_c = CString::new("ops=1 operator_ops=1").unwrap();
        for _ in 0..50 {
            let rc = unsafe {
                agent_doc_log_editor_op_capture_refusal(
                    file_c.as_ptr(),
                    reason_c.as_ptr(),
                    detail_c.as_ptr(),
                )
            };
            assert_eq!(rc, 1, "a coalesced refusal is still accepted");
        }
        // A different refusal flushes the folded count for the prior run.
        let other_c = CString::new("all_ops_non_operator").unwrap();
        let other_detail_c = CString::new("ops=1").unwrap();
        unsafe {
            agent_doc_log_editor_op_capture_refusal(
                file_c.as_ptr(),
                other_c.as_ptr(),
                other_detail_c.as_ptr(),
            )
        };

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        let receipts: Vec<&str> = ops_log
            .lines()
            .filter(|line| OpsLogEvent::EditorOpCaptureRefused.is_line(line))
            .collect();
        assert_eq!(
            receipts.len(),
            3,
            "first receipt + flushed count + the new reason, not 51 lines:\n{ops_log}"
        );
        assert!(
            !receipts[0].contains("coalesced_repeats="),
            "the first refusal of a run is a plain receipt: {}",
            receipts[0]
        );
        assert!(
            receipts[1].contains("reason=shadow_replay_mismatch")
                && receipts[1].contains("coalesced_repeats=49"),
            "the folded repeats must be counted, not lost: {}",
            receipts[1]
        );
        assert!(
            receipts[2].contains("reason=all_ops_non_operator"),
            "{}",
            receipts[2]
        );
    }

    #[test]
    fn sync_try_lock_supersedes_a_guard_wedged_past_the_bound() {
        // Acquire, then simulate a holder that wedged ~1 minute ago by back-dating the
        // recorded acquisition time. A 45s-bound acquire must self-heal (supersede), and
        // a fresh acquire afterward must defer (the new holder is in-flight).
        assert_eq!(agent_doc_sync_try_lock(), 1, "free guard acquires");
        SYNC_LOCK_ACQUIRED_AT_MS.store(
            sync_lock_now_epoch_ms().saturating_sub(60_000),
            Ordering::SeqCst,
        );
        assert_eq!(
            agent_doc_sync_try_lock(),
            1,
            "a guard wedged past the bound is superseded, not deferred forever"
        );
        // The superseding acquire reset the timestamp to now, so a second contender defers.
        assert_eq!(
            agent_doc_sync_try_lock(),
            0,
            "a fresh in-flight holder still serializes later syncs"
        );
        agent_doc_sync_unlock();
        assert_eq!(
            SYNC_LOCK_ACQUIRED_AT_MS.load(Ordering::SeqCst),
            0,
            "unlock clears the holder timestamp"
        );
        assert_eq!(
            agent_doc_sync_try_lock(),
            1,
            "guard is free again after unlock"
        );
        agent_doc_sync_unlock();
    }

    /// `#queuetreeview`: the editor gutter reads per-node queue states from
    /// the live buffer text through one FFI call.
    #[test]
    fn queue_tree_json_exposes_node_states_for_editor_gutters() {
        let doc = concat!(
            "<!-- agent:queue id=\"main\" -->\n",
            "- ### ~~Ship alpha [#q-alpha]~~\n",
            "  - ~~step one~~\n",
            "- ### ☑️ [#subagent:gamma#1] Fix gamma [#q-gamma]\n",
            "<!-- /agent:queue -->\n",
        );
        let c_doc = CString::new(doc).unwrap();
        let ptr = unsafe { agent_doc_queue_tree_json(c_doc.as_ptr()) };
        assert!(!ptr.is_null());
        let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(ptr) };
        let tree: serde_json::Value = serde_json::from_str(&json).unwrap();
        let nodes = tree["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 3, "{json}");
        assert_eq!(nodes[0]["line"], 2);
        assert_eq!(nodes[0]["end_line"], 3);
        assert_eq!(nodes[0]["state"], "done");
        assert_eq!(nodes[0]["closed"], true);
        assert_eq!(nodes[2]["state"], "needs-integration");
        assert_eq!(nodes[2]["tooltip"], "needs integration");
        assert_eq!(tree["summary"]["items"], 3);
        assert!(unsafe { agent_doc_queue_tree_json(std::ptr::null()) }.is_null());
    }

    /// `#treestatusquery`: an editor action reads one subtree's answer from
    /// the live buffer text.
    #[test]
    fn queue_tree_status_json_answers_for_the_caret_subtree() {
        let doc = concat!(
            "<!-- agent:queue id=\"main\" -->\n",
            "- ~~do [#alpha]~~\n",
            "  - ~~step one~~\n",
            "- 🚧 [#subagent:beta#1] do [#beta]\n",
            "<!-- /agent:queue -->\n",
        );
        let c_doc = CString::new(doc).unwrap();
        let ptr = unsafe { agent_doc_queue_tree_status_json(c_doc.as_ptr(), 1) };
        assert!(!ptr.is_null());
        let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(ptr) };
        let status: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(status["whole_queue"], true, "{json}");
        assert_eq!(status["deletable"][0]["line"], 2, "{json}");
        assert_eq!(status["deletable"][0]["end_line"], 3, "{json}");
        assert_eq!(status["agent"][0]["id"], "beta", "{json}");
        assert!(
            status["text"].as_str().unwrap().contains("Deletable:"),
            "{json}"
        );
        let outside = CString::new("# no queue\n").unwrap();
        assert!(unsafe { agent_doc_queue_tree_status_json(outside.as_ptr(), 1) }.is_null());
        assert!(unsafe { agent_doc_queue_tree_status_json(std::ptr::null(), 1) }.is_null());
    }

    /// `#treestatusquery`: the native answer for an `agent:run` queue (the
    /// spelling every new document uses), on a `- ### ` heading row with
    /// multi-byte glyphs, at the caret line of that row.
    #[test]
    fn queue_tree_status_json_answers_for_an_agent_run_queue() {
        let doc = concat!(
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- ### 🙋 [#q-a] follow-up: operator: decide → ⚠️ now [operator-verify]\n",
            "- ### ⛔ do [#beta]\n",
            "<!-- /agent:run -->\n",
        );
        let c_doc = CString::new(doc).unwrap();
        let ptr = unsafe { agent_doc_queue_tree_status_json(c_doc.as_ptr(), 3) };
        assert!(!ptr.is_null());
        let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(ptr) };
        let status: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(status["line"], 3, "{json}");
        assert_eq!(status["whole_queue"], false, "{json}");
        assert!(agent_doc_queue::queue_tree::may_contain_queue_component(
            doc
        ));
    }

    /// `#queueviewpane`: an editor panel reads the condensed view of the live
    /// buffer text for the lens its controls hold.
    #[test]
    fn queue_view_json_answers_the_condensed_view_for_a_lens() {
        let doc = concat!(
            "<!-- agent:queue id=\"main\" -->\n",
            "- ~~do [#alpha]~~\n",
            "- 🚧 [#subagent:beta#1] do [#beta]\n",
            "- 📥 write the notes [#gamma]\n",
            "<!-- /agent:queue -->\n",
        );
        let view = |options: Option<&str>| -> Option<serde_json::Value> {
            let c_doc = CString::new(doc).unwrap();
            let c_options = options.map(|options| CString::new(options).unwrap());
            let ptr = unsafe {
                agent_doc_queue_view_json(
                    c_doc.as_ptr(),
                    c_options.as_ref().map_or(std::ptr::null(), |o| o.as_ptr()),
                )
            };
            if ptr.is_null() {
                return None;
            }
            let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
            unsafe { agent_doc_free_string(ptr) };
            Some(serde_json::from_str(&json).unwrap())
        };
        let default = view(None).expect("the default lens");
        assert_eq!(default, view(Some("")).unwrap());
        assert_eq!(default, view(Some("{}")).unwrap());
        let text = default["text"].as_str().unwrap();
        assert!(text.starts_with("2 rows: 1 running · 1 open\n"), "{text}");
        let rows = default["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|line| line["kind"] == "row")
            .map(|line| line["line"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows, vec![3, 4], "{default}");
        assert_eq!(default["states"][0]["value"], "live");

        let running = view(Some(r#"{"states":["running"],"width":40}"#)).unwrap();
        assert!(
            running["text"]
                .as_str()
                .unwrap()
                .starts_with("1 row: 1 running\n"),
            "{running}"
        );
        assert!(view(Some(r#"{"states":["sideways"]}"#)).is_none());
        assert!(view(Some("not json")).is_none());
        assert!(unsafe { agent_doc_queue_view_json(std::ptr::null(), std::ptr::null()) }.is_null());
    }

    fn parse_visual_tokens_json(doc: &str) -> Vec<serde_json::Value> {
        let c_doc = CString::new(doc).unwrap();
        let ptr = unsafe { agent_doc_visual_tokens_json(c_doc.as_ptr()) };
        assert!(!ptr.is_null(), "visual token JSON should not be null");
        let json_str = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { agent_doc_free_string(ptr) };
        serde_json::from_str(&json_str).unwrap()
    }

    fn ffi_json_value(result: FfiJsonResult) -> serde_json::Value {
        if !result.error.is_null() {
            let error = unsafe { CStr::from_ptr(result.error) }
                .to_str()
                .unwrap()
                .to_string();
            unsafe { agent_doc_free_string(result.error) };
            panic!("unexpected FFI error: {error}");
        }
        assert!(!result.json.is_null(), "FFI JSON should not be null");
        let json = unsafe { CStr::from_ptr(result.json) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe { agent_doc_free_string(result.json) };
        serde_json::from_str(&json).unwrap()
    }

    fn utf16_len(text: &str) -> usize {
        text.encode_utf16().count()
    }

    /// `#ideriderindependentnav` P3: the client-scoped focus FFI reads the
    /// requesting installation's own navigation lane and labels the projection
    /// with it; the legacy entry point, an unscoped client, and `shared` mode
    /// keep the shared lane (no `navigation_lane`). No `tmux_session` pin keeps
    /// every read off tmux entirely.
    #[test]
    fn tmux_focus_state_for_client_ffi_reports_the_clients_navigation_lane() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let root = CString::new(tmp.path().to_string_lossy().as_ref()).unwrap();
        let idea = CString::new("jetbrains@IU.0a1b2c3d-pid:41").unwrap();
        let vscode = CString::new("vscode-pid:7").unwrap();
        let read = |client: Option<&CString>| {
            ffi_json_value(unsafe {
                match client {
                    Some(client) => {
                        agent_doc_tmux_focus_state_for_client_json(root.as_ptr(), client.as_ptr())
                    }
                    None => agent_doc_tmux_focus_state_json(root.as_ptr()),
                }
            })
        };

        std::fs::write(
            tmp.path().join(".agent-doc/config.toml"),
            "editor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let lane = read(Some(&idea));
        assert_eq!(lane["reason"], "missing_tmux_session");
        assert_eq!(lane["navigation_lane"], "IU.0a1b2c3d");
        for shared in [read(None), read(Some(&vscode))] {
            assert_eq!(shared["reason"], "missing_tmux_session");
            assert!(shared.get("navigation_lane").is_none(), "{shared}");
        }
        let null_client = ffi_json_value(unsafe {
            agent_doc_tmux_focus_state_for_client_json(root.as_ptr(), std::ptr::null())
        });
        assert!(
            null_client.get("navigation_lane").is_none(),
            "{null_client}"
        );

        std::fs::write(tmp.path().join(".agent-doc/config.toml"), "").unwrap();
        let shared_mode = read(Some(&idea));
        assert!(
            shared_mode.get("navigation_lane").is_none(),
            "shared mode never reports an installation lane: {shared_mode}"
        );
    }

    /// `#ideriderindependentnav` P6: the client-scoped sync FFI names its
    /// client on the `sync_tmux_layout` invocation; the legacy entry point (a
    /// null client id) keeps the pre-lane wire shape with no `client_id`.
    #[test]
    fn sync_tmux_layout_for_client_ffi_names_the_requesting_client() {
        let columns = vec!["/p/a.md".to_string()];
        let lane = sync_tmux_layout_ffi_invocation(
            columns.clone(),
            None,
            Some("/p/a.md".to_string()),
            false,
            true,
            Some("jetbrains@IU.0a1b2c3d-pid:41".to_string()),
        );
        assert_eq!(
            lane.client_id.as_deref(),
            Some("jetbrains@IU.0a1b2c3d-pid:41")
        );
        assert_eq!(lane.caller_kind, "manual");
        let wire = serde_json::to_value(&lane).unwrap();
        assert_eq!(wire["client_id"], "jetbrains@IU.0a1b2c3d-pid:41");

        let legacy = sync_tmux_layout_ffi_invocation(columns, None, None, true, false, None);
        assert_eq!(legacy.caller_kind, "automatic");
        let wire = serde_json::to_value(&legacy).unwrap();
        assert!(wire.get("client_id").is_none(), "{wire}");
    }

    /// GH #343: the legacy Remote Dev shape (`windows=0`, one remote client)
    /// contains only flat visible/selected/open sets. The compatibility FFI
    /// must not turn those sets into split columns, even after repetition or a
    /// following single-selection observation.
    #[test]
    fn gh343_remote_layout_ffi_never_invents_split_columns() {
        let root = CString::new("/tmp/gh134-ffi-remote-layout").unwrap();
        let split = CString::new(
            r#"{"clients":[{"visible":["tasks/pmt2/mr/1061.md","tasks/agent-doc/agent-doc.ad.md"],"selected":["tasks/pmt2/mr/1061.md"],"open":["tasks/pmt2/mr/1061.md","tasks/agent-doc/agent-doc.ad.md"]}],"focused":["tasks/pmt2/mr/1061.md"]}"#,
        )
        .unwrap();
        let single = CString::new(
            r#"{"clients":[{"selected":["tasks/agent-doc/agent-doc.ad.md"],"open":["tasks/pmt2/mr/1061.md","tasks/agent-doc/agent-doc.ad.md"]}],"focused":["tasks/agent-doc/agent-doc.ad.md"]}"#,
        )
        .unwrap();
        for _ in 0..100 {
            let flat = ffi_json_value(unsafe {
                agent_doc_editor_surface_resolve_remote_layout_json(root.as_ptr(), split.as_ptr())
            });
            assert_eq!(flat["source"], "unknown");
            assert_eq!(flat["columns"], serde_json::json!([]));
            assert_eq!(flat["column_order"], "unknown");
        }
        let second = ffi_json_value(unsafe {
            agent_doc_editor_surface_resolve_remote_layout_json(root.as_ptr(), single.as_ptr())
        });
        assert_eq!(second["source"], "unknown");
        assert_eq!(second["columns"], serde_json::json!([]));
        let bad = CString::new("not json").unwrap();
        let result = unsafe {
            agent_doc_editor_surface_resolve_remote_layout_json(root.as_ptr(), bad.as_ptr())
        };
        assert!(
            result.json.is_null(),
            "invalid evidence is an error, not columns"
        );
        unsafe { agent_doc_free_string(result.error) };
    }

    /// GH #326: the hot-reloadable derivation channel answers the layout
    /// derivations a plugin generation asks for, and refuses an unknown one so
    /// the plugin can take its frozen fallback.
    #[test]
    fn gh326_editor_derive_ffi_answers_layout_derivations() {
        let request = CString::new(
            r#"{"derivation":"window_layout","input":{"base_path":"/repo","windows":[
                {"x":0,"y":0,"selected":"/repo/a.md","session_tabs":["/repo/a.md"]},
                {"selected":"/repo/b.md","session_tabs":["/repo/b.md"]}]}}"#,
        )
        .unwrap();
        let answer = ffi_json_value(unsafe { agent_doc_editor_derive_json(request.as_ptr()) });
        assert_eq!(answer["derivation"], "window_layout");
        assert_eq!(answer["output"]["column_order"], "unknown");
        assert_eq!(
            answer["output"]["columns"],
            serde_json::json!([{"files": ["a.md"]}, {"files": ["b.md"]}])
        );
        let capabilities = CString::new(r#"{"derivation":"capabilities"}"#).unwrap();
        let listed = ffi_json_value(unsafe { agent_doc_editor_derive_json(capabilities.as_ptr()) });
        assert!(
            listed["output"]["derivations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("client_measured_layout"))
        );
        assert!(
            listed["output"]["derivations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("surface_projection")),
            "GH #326 phase 2: the surface projection is a shipped derivation"
        );
        assert!(
            listed["output"]["derivations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("sync_layout")),
            "GH #326 phase 3: the Sync Tmux Layout snapshot is a shipped derivation"
        );
        for derivation in ["remote_layout", "remote_client_surface"] {
            assert!(
                listed["output"]["derivations"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(derivation)),
                "GH #326 phase 4: {derivation} is a shipped derivation"
            );
        }
        assert!(
            listed["output"]["derivations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("registration_projection")),
            "GH #326 phase 5: the replica registration direction is a shipped derivation"
        );
        assert!(
            listed["output"]["derivations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("editor_group_layout")),
            "#vscodeupgradelayout: the VS Code editor-group layout is a shipped derivation"
        );
        assert!(
            listed["output"]["derivations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("attach_failure_diagnosis")),
            "GH #326 phase 5b: the attach-failure diagnosis is a shipped derivation"
        );
        assert!(
            listed["output"]["captured_splice_inputs"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("registration")),
            "GH #326 phase 5c: the captured-splice calls shape a registration natively"
        );
        let unknown = CString::new(r#"{"derivation":"later_rule"}"#).unwrap();
        let result = unsafe { agent_doc_editor_derive_json(unknown.as_ptr()) };
        assert!(result.json.is_null(), "an unknown derivation is an error");
        unsafe { agent_doc_free_string(result.error) };
    }

    #[test]
    fn parse_components_roundtrip() {
        let doc = "before\n<!-- agent:status -->\nhello\n<!-- /agent:status -->\nafter\n";
        let c_doc = CString::new(doc).unwrap();
        let result = unsafe { agent_doc_parse_components(c_doc.as_ptr()) };
        assert_eq!(result.count, 1);
        assert!(!result.json.is_null());
        let json_str = unsafe { CStr::from_ptr(result.json) }.to_str().unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(json_str).unwrap();
        assert_eq!(parsed[0]["name"], "status");
        assert_eq!(parsed[0]["content"], "hello\n");
        unsafe { agent_doc_free_string(result.json) };
    }

    #[test]
    fn admin_queue_control_ffi_returns_typed_receipt_json() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("tasks/admin-ffi.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(
            &doc,
            "---\nagent_doc_session: session-admin-ffi\nagent: codex\n---\nBody\n",
        )
        .unwrap();
        agent_doc_session_actor_io::record_session_start_direct(
            &doc,
            "session-admin-ffi",
            "%41",
            "@1",
            1,
        )
        .unwrap();

        let root = CString::new(dir.path().to_string_lossy().to_string()).unwrap();
        let document = CString::new(doc.to_string_lossy().to_string()).unwrap();
        let action = CString::new("pause").unwrap();
        let reason = CString::new("ffi pause").unwrap();
        let accepted = unsafe {
            agent_doc_admin_queue_control_json(
                root.as_ptr(),
                document.as_ptr(),
                action.as_ptr(),
                1,
                reason.as_ptr(),
                std::ptr::null(),
            )
        };
        let accepted = ffi_json_value(accepted);
        assert_eq!(accepted["operation_kind"], "queue_paused");
        assert_eq!(accepted["status"], "accepted");
        assert!(accepted["receipt_id"].as_u64().unwrap() > 0);

        let stale = unsafe {
            agent_doc_admin_queue_control_json(
                root.as_ptr(),
                document.as_ptr(),
                action.as_ptr(),
                0,
                reason.as_ptr(),
                std::ptr::null(),
            )
        };
        let stale = ffi_json_value(stale);
        assert_eq!(stale["status"], "rejected");
        assert_eq!(stale["failed_stage"], "stale_generation");
        assert_eq!(stale["current_generation"], 1);
    }

    #[test]
    fn admin_inspect_ffi_returns_queue_diagnostics_json() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("tasks/admin-inspect-ffi.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(
            &doc,
            "---\nagent_doc_session: session-inspect-ffi\nagent: codex\n---\nBody\n",
        )
        .unwrap();
        agent_doc_session_actor_io::record_session_start_direct(
            &doc,
            "session-inspect-ffi",
            "%42",
            "@1",
            1,
        )
        .unwrap();

        let root = CString::new(dir.path().to_string_lossy().to_string()).unwrap();
        let document = CString::new(doc.to_string_lossy().to_string()).unwrap();
        let action = CString::new("drain").unwrap();
        let reason = CString::new("ffi drain").unwrap();
        let item_id = CString::new("next").unwrap();
        let receipt = unsafe {
            agent_doc_admin_queue_control_json(
                root.as_ptr(),
                document.as_ptr(),
                action.as_ptr(),
                1,
                reason.as_ptr(),
                item_id.as_ptr(),
            )
        };
        assert_eq!(ffi_json_value(receipt)["status"], "accepted");

        let inspection = unsafe {
            agent_doc_admin_inspect_json(
                root.as_ptr(),
                document.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        let inspection = ffi_json_value(inspection);
        assert_eq!(inspection["record"]["pane_id"], "%42");
        assert_eq!(inspection["queue_control"]["state"], "draining");
        assert!(
            inspection["admin_operations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|operation| operation["operation_kind"] == "queue_draining"
                    && operation["status"] == "accepted")
        );
    }

    #[test]
    fn visual_tokens_json_uses_utf16_document_offsets() {
        let doc = "\
é
😀
❯ do #qey0. spec-test-build-install-commit-push
### Re: café — gpt-5
- [recommended] next
";
        let tokens = parse_visual_tokens_json(doc);
        let find = |kind: &str| {
            tokens
                .iter()
                .find(|token| token["kind"] == kind)
                .unwrap_or_else(|| panic!("missing token kind {kind}"))
        };

        let prompt = find("prompt");
        assert_eq!(
            prompt["start"].as_u64().unwrap() as usize,
            utf16_len("é\n😀\n")
        );
        assert_eq!(
            prompt["end"].as_u64().unwrap() as usize,
            utf16_len("é\n😀\n❯ do #qey0. spec-test-build-install-commit-push")
        );

        let heading = find("response_heading");
        assert_eq!(
            heading["start"].as_u64().unwrap() as usize,
            utf16_len("é\n😀\n❯ do #qey0. spec-test-build-install-commit-push\n")
        );
        assert_eq!(
            heading["end"].as_u64().unwrap() as usize,
            utf16_len(
                "é\n😀\n❯ do #qey0. spec-test-build-install-commit-push\n### Re: café — gpt-5"
            )
        );

        let label = find("label_tag");
        assert_eq!(
            label["start"].as_u64().unwrap() as usize,
            utf16_len(
                "é\n😀\n❯ do #qey0. spec-test-build-install-commit-push\n### Re: café — gpt-5\n- "
            )
        );
        assert_eq!(
            label["end"].as_u64().unwrap() as usize,
            utf16_len(
                "é\n😀\n❯ do #qey0. spec-test-build-install-commit-push\n### Re: café — gpt-5\n- [recommended]"
            )
        );
    }

    #[test]
    fn apply_patch_replace() {
        let doc = "<!-- agent:output -->\nold\n<!-- /agent:output -->\n";
        let c_doc = CString::new(doc).unwrap();
        let c_name = CString::new("output").unwrap();
        let c_content = CString::new("new content\n").unwrap();
        let c_mode = CString::new("replace").unwrap();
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
        assert!(text.contains("new content"));
        assert!(!text.contains("old"));
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn apply_patch_with_boundary_marks_new_exchange_heading_with_head() {
        let doc = "<!-- agent:exchange patch=append -->\n### Re: earlier — gpt-5\nBody.\n<!-- agent:boundary:abc12345 -->\n<!-- /agent:exchange -->\n";
        let c_doc = CString::new(doc).unwrap();
        let c_name = CString::new("exchange").unwrap();
        let c_content = CString::new("### Re: latest — gpt-5\nNew body.\n").unwrap();
        let c_mode = CString::new("append").unwrap();
        let c_boundary = CString::new("abc12345").unwrap();
        let result = unsafe {
            agent_doc_apply_patch_with_boundary(
                c_doc.as_ptr(),
                c_name.as_ptr(),
                c_content.as_ptr(),
                c_mode.as_ptr(),
                c_boundary.as_ptr(),
            )
        };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert!(text.contains("### Re: earlier — gpt-5\n"));
        assert!(text.contains("### Re: latest — gpt-5 (HEAD)\n"));
        assert_eq!(text.matches("(HEAD)").count(), 1, "got:\n{text}");
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn normalize_template_structure_ffi_repairs_safe_duplicate_scaffold() {
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#aaaa] keep me\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#aaaa] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        let c_doc = CString::new(doc).unwrap();

        let result = unsafe { agent_doc_normalize_template_structure(c_doc.as_ptr()) };

        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert_eq!(text.matches("<!-- /agent:exchange -->").count(), 1);
        assert_eq!(text.matches("<!-- agent:queue -->").count(), 1);
        assert_eq!(text.matches("<!-- agent:backlog -->").count(), 1);
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn normalize_template_structure_ffi_rejects_mixed_duplicate_scaffold() {
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n",
            "user typed into duplicated shell\n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n"
        );
        let c_doc = CString::new(doc).unwrap();

        let result = unsafe { agent_doc_normalize_template_structure(c_doc.as_ptr()) };

        assert!(result.text.is_null());
        assert!(!result.error.is_null());
        let error = unsafe { CStr::from_ptr(result.error) }.to_str().unwrap();
        assert!(
            error.contains("mixed duplicate scaffold"),
            "unexpected error: {error}"
        );
        unsafe { agent_doc_free_string(result.error) };
    }

    /// Any-heading prefix: the JetBrains template-structure guard
    /// (`CrdtReplicaManager.templateStructureState` -> `NativePatching.inspectTemplateStructure`)
    /// is this FFI call. It refused the live `## Queue: Main <!-- agent:run ... -->`
    /// line 363 times on 2026-10-26; it must now pass it through unchanged, and
    /// still refuse a closing tag after a heading with the exact tag and line.
    #[test]
    fn normalize_template_structure_ffi_accepts_any_heading_prefixed_opener() {
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "prompt\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue: Main <!-- agent:run id=\"main\" subagents preset=\"#spec-test-build-install-commit-push\" priority go -->\n",
            "- ship it\n",
            "<!-- /agent:run -->\n\n",
            "## Later <!-- agent:backlog -->\n",
            "- [ ] [#aaaa] keep me\n",
            "<!-- /agent:backlog -->\n",
        );
        let c_doc = CString::new(doc).unwrap();
        let result = unsafe { agent_doc_normalize_template_structure(c_doc.as_ptr()) };
        assert!(result.error.is_null(), "{}", unsafe {
            CStr::from_ptr(result.error).to_string_lossy()
        });
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert_eq!(text, doc, "the guard must report the projection Exact");
        unsafe { agent_doc_free_string(result.text) };

        let close_after_heading = doc.replace(
            "- ship it\n<!-- /agent:run -->\n",
            "- ship it\n## Done <!-- /agent:run -->\n",
        );
        let c_doc = CString::new(close_after_heading).unwrap();
        let result = unsafe { agent_doc_normalize_template_structure(c_doc.as_ptr()) };
        assert!(result.text.is_null());
        let error = unsafe { CStr::from_ptr(result.error) }.to_str().unwrap();
        assert!(
            error.contains("non_standalone_component_marker:/agent:run:close:line7"),
            "unexpected error: {error}"
        );
        unsafe { agent_doc_free_string(result.error) };
    }

    #[test]
    fn normalize_template_structure_ffi_rejects_truncated_agent_comment() {
        let doc = concat!(
            "<!-- agent:queue -->\n",
            "- a\n",
            "<!-- /agent:queue ->\n",
            "<!-- /agent:exchange --\n",
        );
        let c_doc = CString::new(doc).unwrap();

        let result = unsafe { agent_doc_normalize_template_structure(c_doc.as_ptr()) };

        assert!(result.text.is_null());
        assert!(!result.error.is_null());
        let error = unsafe { CStr::from_ptr(result.error) }.to_str().unwrap();
        assert!(
            error.contains("malformed_agent_comment"),
            "unexpected error: {error}"
        );
        unsafe { agent_doc_free_string(result.error) };
    }

    #[test]
    fn merge_frontmatter_adds_field() {
        let doc = "---\nagent_doc_session: abc\n---\nBody\n";
        let fields = "model: opus";
        let c_doc = CString::new(doc).unwrap();
        let c_fields = CString::new(fields).unwrap();
        let result = unsafe { agent_doc_merge_frontmatter(c_doc.as_ptr(), c_fields.as_ptr()) };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert!(text.contains("model: opus"));
        assert!(text.contains("agent_doc_session: abc"));
        assert!(text.contains("Body"));
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn reposition_boundary_removes_stale() {
        let doc = "<!-- agent:exchange patch=append -->\ntext\n<!-- agent:boundary:aaaa1111 -->\nmore\n<!-- agent:boundary:bbbb2222 -->\n<!-- /agent:exchange -->\n";
        let c_doc = CString::new(doc).unwrap();
        let result = unsafe { agent_doc_reposition_boundary_to_end(c_doc.as_ptr()) };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        // Should have exactly one boundary marker at the end
        let boundary_count = text.matches("<!-- agent:boundary:").count();
        assert_eq!(
            boundary_count, 1,
            "should have exactly 1 boundary, got {}",
            boundary_count
        );
        // The boundary should be just before the close tag
        assert!(text.contains("more\n<!-- agent:boundary:"));
        assert!(text.contains(" -->\n<!-- /agent:exchange -->"));
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn reposition_boundary_with_id_reuses_requested_marker() {
        let doc = "<!-- agent:exchange patch=append -->\ntext\n<!-- agent:boundary:aaaa1111 -->\nmore\n<!-- /agent:exchange -->\n";
        let c_doc = CString::new(doc).unwrap();
        let c_id = CString::new("keep-this-id").unwrap();
        let result =
            unsafe { agent_doc_reposition_boundary_to_end_with_id(c_doc.as_ptr(), c_id.as_ptr()) };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert!(text.contains("<!-- agent:boundary:keep-this-id -->"));
        assert_eq!(text.matches("<!-- agent:boundary:").count(), 1);
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn reposition_preserve_head_keeps_head_markers() {
        let doc = "<!-- agent:exchange patch=append -->\n### Re: topic (HEAD)\ntext\n<!-- agent:boundary:aaaa1111 -->\n<!-- /agent:exchange -->\n";
        let c_doc = CString::new(doc).unwrap();
        let result = unsafe { agent_doc_reposition_boundary_to_end_preserve_head(c_doc.as_ptr()) };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert!(
            text.contains("### Re: topic (HEAD)"),
            "preserve_head FFI must keep (HEAD); got:\n{text}"
        );
        assert!(!text.contains("aaaa1111"), "old boundary gone");
        assert_eq!(text.matches("<!-- agent:boundary:").count(), 1);
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn reposition_preserve_head_with_id_keeps_head_and_id() {
        let doc = "<!-- agent:exchange patch=append -->\n### Re: topic (HEAD)\ntext\n<!-- agent:boundary:aaaa1111 -->\n<!-- /agent:exchange -->\n";
        let c_doc = CString::new(doc).unwrap();
        let c_id = CString::new("my-id").unwrap();
        let result = unsafe {
            agent_doc_reposition_boundary_to_end_preserve_head_with_id(
                c_doc.as_ptr(),
                c_id.as_ptr(),
            )
        };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert!(
            text.contains("### Re: topic (HEAD)"),
            "preserve_head FFI must keep (HEAD); got:\n{text}"
        );
        assert!(
            text.contains("<!-- agent:boundary:my-id -->"),
            "explicit id used; got:\n{text}"
        );
        assert_eq!(text.matches("<!-- agent:boundary:").count(), 1);
        unsafe { agent_doc_free_string(result.text) };
    }

    #[test]
    fn resolve_project_path_finds_nested_submodule() {
        use tempfile::TempDir;
        let outer = TempDir::new().unwrap();
        // Outer project root has .agent-doc/
        std::fs::create_dir_all(outer.path().join(".agent-doc")).unwrap();
        // Nested submodule with its own .agent-doc/
        let sub = outer.path().join("src/session-share");
        std::fs::create_dir_all(sub.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(sub.join("tasks")).unwrap();
        let doc = sub.join("tasks/claudescore.md");
        std::fs::write(&doc, "# test\n").unwrap();

        let c_path = CString::new(doc.to_str().unwrap()).unwrap();
        let result = unsafe { agent_doc_resolve_project_path(c_path.as_ptr()) };
        assert!(
            !result.project_root.is_null(),
            "project_root should be non-null"
        );
        assert!(
            !result.relative_path.is_null(),
            "relative_path should be non-null"
        );

        let root = unsafe { CStr::from_ptr(result.project_root) }
            .to_str()
            .unwrap();
        let rel = unsafe { CStr::from_ptr(result.relative_path) }
            .to_str()
            .unwrap();
        // Nearest .agent-doc/ is the submodule, not the outer project.
        let expected_root = sub.canonicalize().unwrap();
        assert_eq!(std::path::Path::new(root), expected_root);
        assert_eq!(rel, "tasks/claudescore.md");

        unsafe {
            agent_doc_free_string(result.project_root);
            agent_doc_free_string(result.relative_path);
        }
    }

    #[test]
    fn resolve_project_path_prefers_nearest_ancestor() {
        use tempfile::TempDir;
        let outer = TempDir::new().unwrap();
        std::fs::create_dir_all(outer.path().join(".agent-doc")).unwrap();
        let mid = outer.path().join("mid");
        std::fs::create_dir_all(mid.join(".agent-doc")).unwrap();
        let deep = mid.join("deep/subdir");
        std::fs::create_dir_all(&deep).unwrap();
        let doc = deep.join("doc.md");
        std::fs::write(&doc, "").unwrap();

        let c_path = CString::new(doc.to_str().unwrap()).unwrap();
        let result = unsafe { agent_doc_resolve_project_path(c_path.as_ptr()) };
        let root = unsafe { CStr::from_ptr(result.project_root) }
            .to_str()
            .unwrap();
        let rel = unsafe { CStr::from_ptr(result.relative_path) }
            .to_str()
            .unwrap();
        assert_eq!(
            std::path::Path::new(root),
            mid.canonicalize().unwrap(),
            "should prefer nearest (mid) over outer"
        );
        assert_eq!(rel, "deep/subdir/doc.md");
        unsafe {
            agent_doc_free_string(result.project_root);
            agent_doc_free_string(result.relative_path);
        }
    }

    #[test]
    fn resolve_project_path_file_directly_in_root() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("plan.md");
        std::fs::write(&doc, "").unwrap();

        let c_path = CString::new(doc.to_str().unwrap()).unwrap();
        let result = unsafe { agent_doc_resolve_project_path(c_path.as_ptr()) };
        assert!(!result.project_root.is_null());
        let rel = unsafe { CStr::from_ptr(result.relative_path) }
            .to_str()
            .unwrap();
        assert_eq!(rel, "plan.md");
        unsafe {
            agent_doc_free_string(result.project_root);
            agent_doc_free_string(result.relative_path);
        }
    }

    #[test]
    fn crdt_merge_no_base() {
        let c_ours = CString::new("hello world").unwrap();
        let c_theirs = CString::new("hello world").unwrap();
        let result =
            unsafe { agent_doc_crdt_merge(ptr::null(), 0, c_ours.as_ptr(), c_theirs.as_ptr()) };
        assert!(result.error.is_null());
        assert!(!result.text.is_null());
        let text = unsafe { CStr::from_ptr(result.text) }.to_str().unwrap();
        assert_eq!(text, "hello world");
        unsafe {
            agent_doc_free_string(result.text);
            agent_doc_free_state(result.state, result.state_len);
        };
    }
}

#[cfg(test)]
mod ack_content_tests {
    use super::*;
    use std::ffi::CString;
    use tempfile::TempDir;

    #[test]
    fn test_write_ack_content_legacy_abi_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let project_root = CString::new(tmp.path().to_str().unwrap()).unwrap();
        let patch_id = CString::new("test-patch-id-123").unwrap();
        let content = CString::new("hello world").unwrap();

        let result = unsafe {
            agent_doc_write_ack_content(project_root.as_ptr(), patch_id.as_ptr(), content.as_ptr())
        };
        assert_eq!(result, 0, "legacy no-capability ABI should fail closed");

        let sidecar = tmp
            .path()
            .join(".agent-doc/ack-content/test-patch-id-123.md");
        assert!(
            !sidecar.exists(),
            "legacy ABI must not write a projection sidecar at {:?}",
            sidecar
        );
    }

    #[test]
    fn test_editor_content_applied_for_editor_v1_records_receipt_without_live_buffer_sidecar() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "before\n").unwrap();
        let project_root = CString::new(tmp.path().to_str().unwrap()).unwrap();
        let patch_id = CString::new("test-patch-id-ack-v2").unwrap();
        let file_path = CString::new(doc.to_string_lossy().to_string()).unwrap();
        let content = CString::new("before\n### Re: done\n").unwrap();
        let editor_id = CString::new("jetbrains:test").unwrap();
        let editor_kind = CString::new("jetbrains").unwrap();
        let editor_version = CString::new("test").unwrap();
        let capabilities = CString::new(format!(
            "{},{}",
            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY,
            agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY
        ))
        .unwrap();

        let result = unsafe {
            agent_doc_editor_content_applied_for_editor_v1(
                project_root.as_ptr(),
                patch_id.as_ptr(),
                file_path.as_ptr(),
                content.as_ptr(),
                editor_id.as_ptr(),
                editor_kind.as_ptr(),
                editor_version.as_ptr(),
                capabilities.as_ptr(),
            )
        };
        assert_eq!(result, 1, "should return 1 on success");

        assert!(
            !tmp.path()
                .join(".agent-doc/ack-content/test-patch-id-ack-v2.md")
                .exists(),
            "current lazily receipt ABI must not write an ack-content compatibility sidecar"
        );
        let proof =
            agent_doc_controller_io::project_controller::visible_write_commit_candidate_for_patch_file(
                &doc,
                "test-patch-id-ack-v2",
            )
            .expect("consolidated receipt should publish a visible-write projection");
        assert_eq!(
            proof.commit_candidate_hash,
            agent_doc_hash::content_hash(
                &agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                    "before\n### Re: done\n"
                )
            )
        );
        assert_eq!(
            proof.source, "editor_patch_applied_for_editor_v2",
            "visible-write projection should record the editor ABI source"
        );

        assert!(
            !tmp.path().join(".agent-doc/live-buffer").exists(),
            "editor-applied receipt must not create live-buffer sidecars"
        );
    }

    #[test]
    fn test_lazily_current_observed_v1_does_not_touch_legacy_sidecar() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        let doc_content = "---\nagent: claude\nagent_doc_format: template\n---\n\n### Re: remote\n";
        std::fs::write(&doc, doc_content).unwrap();
        let file_path = CString::new(doc.to_string_lossy().to_string()).unwrap();
        let content = CString::new(doc_content).unwrap();
        let editor_id = CString::new("jetbrains:test").unwrap();
        let editor_kind = CString::new("jetbrains").unwrap();
        let editor_version = CString::new("test").unwrap();
        let capabilities = CString::new(format!(
            "{},{}",
            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY,
            agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY
        ))
        .unwrap();

        unsafe {
            agent_doc_lazily_current_observed_v1(
                file_path.as_ptr(),
                content.as_ptr(),
                editor_id.as_ptr(),
                editor_kind.as_ptr(),
                editor_version.as_ptr(),
                capabilities.as_ptr(),
                1,
            )
        };

        assert!(
            !tmp.path().join(".agent-doc/live-buffer").exists(),
            "the current edit hot path must not create legacy sidecars"
        );
    }

    #[test]
    fn lazily_current_observation_panic_stays_inside_the_ffi_boundary() {
        let boundary = std::panic::catch_unwind(|| {
            catch_ffi_void("agent_doc_lazily_current_observed_v1", || {
                panic!("simulated editor observation panic")
            });
        });

        assert!(
            boundary.is_ok(),
            "a native observation panic must degrade to a no-op, not unwind into the IDE"
        );
    }

    #[test]
    fn ffi_diagnostic_ignores_a_closed_host_pipe() {
        struct ClosedPipe;

        impl std::io::Write for ClosedPipe {
            fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "host launcher exited",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "host launcher exited",
                ))
            }
        }

        let boundary = std::panic::catch_unwind(|| {
            write_ffi_diagnostic(ClosedPipe, format_args!("replica is not registered"));
        });
        assert!(
            boundary.is_ok(),
            "a closed IDEA launcher pipe must not make an FFI diagnostic panic"
        );
    }

    #[test]
    fn test_editor_content_applied_for_editor_v1_requires_lazily_receipt_capability() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "before\n").unwrap();
        let project_root = CString::new(tmp.path().to_str().unwrap()).unwrap();
        let patch_id = CString::new("test-patch-id-missing-cap").unwrap();
        let file_path = CString::new(doc.to_string_lossy().to_string()).unwrap();
        let content = CString::new("before\n### Re: done\n").unwrap();
        let editor_id = CString::new("jetbrains:test").unwrap();
        let editor_kind = CString::new("jetbrains").unwrap();
        let editor_version = CString::new("test").unwrap();
        let capabilities = CString::new(
            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY,
        )
        .unwrap();

        let result = unsafe {
            agent_doc_editor_content_applied_for_editor_v1(
                project_root.as_ptr(),
                patch_id.as_ptr(),
                file_path.as_ptr(),
                content.as_ptr(),
                editor_id.as_ptr(),
                editor_kind.as_ptr(),
                editor_version.as_ptr(),
                capabilities.as_ptr(),
            )
        };
        assert_eq!(
            result, 0,
            "current editor bridge should reject plugins without lazily receipt support"
        );
        assert!(
            !tmp.path()
                .join(".agent-doc/ack-content/test-patch-id-missing-cap.md")
                .exists(),
            "missing-capability call must not write a projection sidecar"
        );
        assert!(
            !tmp.path().join(".agent-doc/live-buffer").exists(),
            "missing-capability call must not create live-buffer proof"
        );
    }

    #[test]
    fn test_write_ack_content_for_editor_v2_legacy_abi_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "before\n").unwrap();
        let project_root = CString::new(tmp.path().to_str().unwrap()).unwrap();
        let patch_id = CString::new("test-patch-id-old-v2").unwrap();
        let file_path = CString::new(doc.to_string_lossy().to_string()).unwrap();
        let content = CString::new("before\n### Re: done\n").unwrap();
        let editor_id = CString::new("jetbrains:test").unwrap();
        let editor_kind = CString::new("jetbrains").unwrap();
        let editor_version = CString::new("test").unwrap();
        let capabilities = CString::new(format!(
            "{},{}",
            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY,
            agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY
        ))
        .unwrap();

        let result = unsafe {
            agent_doc_write_ack_content_for_editor_v2(
                project_root.as_ptr(),
                patch_id.as_ptr(),
                file_path.as_ptr(),
                content.as_ptr(),
                editor_id.as_ptr(),
                editor_kind.as_ptr(),
                editor_version.as_ptr(),
                capabilities.as_ptr(),
            )
        };
        assert_eq!(result, 0, "legacy receipt-named v2 ABI should fail closed");
        assert!(
            !tmp.path()
                .join(".agent-doc/ack-content/test-patch-id-old-v2.md")
                .exists(),
            "legacy receipt-named v2 ABI must not write a projection sidecar"
        );
    }

    #[test]
    fn patch_content_already_committed_requires_disk_to_match_head() {
        use std::process::Command;
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        macro_rules! git {
            ($($arg:expr),+) => {
                Command::new("git")
                    .current_dir(root)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_INDEX_FILE")
                    .env_remove("GIT_WORK_TREE")
                    .args([$($arg),+])
                    .output()
                    .unwrap()
            };
        }

        git!["init"];
        git!["config", "user.email", "test@test.com"];
        git!["config", "user.name", "Test"];

        let doc = root.join("doc.md");
        let committed = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: committed — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, committed).unwrap();
        git!["add", "doc.md"];
        git!["commit", "-m", "committed response", "--no-verify"];

        let file_path = CString::new(doc.to_string_lossy().as_ref()).unwrap();
        let patch_content = CString::new("### Re: committed — gpt-5\n\nDone.\n").unwrap();
        assert_eq!(
            unsafe {
                agent_doc_patch_content_already_committed(
                    file_path.as_ptr(),
                    patch_content.as_ptr(),
                )
            },
            1,
            "committed disk content should prove the patch is already present"
        );

        std::fs::write(
            &doc,
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        assert_eq!(
            unsafe {
                agent_doc_patch_content_already_committed(
                    file_path.as_ptr(),
                    patch_content.as_ptr(),
                )
            },
            0,
            "HEAD alone must not be enough when disk drifted away from HEAD"
        );
    }

    // --- Fix 4: agent_doc_commit FFI export ---

    #[test]
    fn agent_doc_commit_returns_false_for_null() {
        let result = unsafe { agent_doc_commit(std::ptr::null()) };
        assert_eq!(result, 0, "null path should return 0");
    }

    #[test]
    fn ffi_git_commit_commits_staged_file() {
        use std::process::Command;
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // Helper: run git command isolated from any parent git hook env vars.
        // Pre-commit hooks set GIT_DIR/GIT_INDEX_FILE which would confuse
        // git commands targeting the temp repo.
        macro_rules! git {
            ($($arg:expr),+) => {
                Command::new("git")
                    .current_dir(root)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_INDEX_FILE")
                    .env_remove("GIT_WORK_TREE")
                    .args([$($arg),+])
                    .output()
                    .unwrap()
            };
        }

        // Set up minimal git repo
        git!["init"];
        git!["config", "user.email", "test@test.com"];
        git!["config", "user.name", "Test"];

        // Commit initial file so HEAD exists
        let readme = root.join("README.md");
        std::fs::write(&readme, "# test\n").unwrap();
        git!["add", "README.md"];
        git!["commit", "-m", "initial", "--no-verify"];

        // Create a document file (not yet committed)
        let doc = root.join("session.md");
        std::fs::write(&doc, "# content\n").unwrap();

        // ffi_git_commit should stage + commit the doc
        let ok = ffi_git_commit(&doc);
        assert!(ok, "ffi_git_commit should succeed for a valid git repo");

        // Verify git log contains the commit
        let log = git!["log", "--oneline", "-2"];
        let log_str = String::from_utf8_lossy(&log.stdout);
        assert!(
            log_str.contains("agent-doc(session):"),
            "git log should contain agent-doc commit, got:\n{log_str}"
        );
    }
}

#[cfg(test)]
mod ipc_listener_handler_swap_tests {
    use super::*;

    #[test]
    fn v2_callback_projection_change_is_deferred_not_rejected() {
        assert_eq!(
            v2_callback_receipt(4),
            agent_doc_ipc_protocol::PROJECTION_CHANGED_RECEIPT_LINE
        );
        assert_eq!(
            agent_doc_ipc_protocol::classify_socket_receipt(v2_callback_receipt(4)),
            agent_doc_ipc_protocol::SocketReceiptClassification::Deferred
        );
    }

    #[test]
    fn dispatch_uses_the_handler_installed_last() {
        let slot: IpcHandlerSlot =
            std::sync::Arc::new(parking_lot::RwLock::new(std::sync::Arc::new(|_: &str| {
                Some("retired".to_string())
            }) as IpcHandler));
        assert_eq!(
            dispatch_ipc_message(&slot, "{}").as_deref(),
            Some("retired")
        );
        *slot.write() = std::sync::Arc::new(|_: &str| Some("current".to_string()));
        assert_eq!(
            dispatch_ipc_message(&slot, "{}").as_deref(),
            Some("current")
        );
    }

    /// `#jbstalecallback`: a second start against a live listener (a reloaded
    /// plugin generation) must take over the socket instead of being ignored.
    #[test]
    fn restarting_a_live_listener_routes_to_the_new_handler() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let root_str = root.to_string_lossy().into_owned();

        let retired = r#"{"type":"receipt","status":"rejected"}"#;
        let current = r#"{"type":"receipt","status":"applied"}"#;
        assert_eq!(
            spawn_ipc_listener(root_str.clone(), "v2", move |_| Some(retired.to_string())),
            1
        );
        assert_eq!(
            spawn_ipc_listener(root_str.clone(), "v2", move |_| Some(current.to_string())),
            1
        );

        let mut response = None;
        for _ in 0..200 {
            if let Ok(Some(reply)) =
                agent_doc_ipc_io::send_message(&root, &serde_json::json!({ "type": "refresh_vcs" }))
            {
                response = Some(reply);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(stop_ipc_listener_generation(
            &root_str,
            std::time::Duration::from_secs(7)
        ));
        let response = response.expect("listener never answered");
        assert!(
            response.contains("\"applied\""),
            "the retired handler still answered: {response}"
        );
    }
}
