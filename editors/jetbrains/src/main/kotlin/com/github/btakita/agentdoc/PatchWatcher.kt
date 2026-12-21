package com.github.btakita.agentdoc

import com.sun.jna.Pointer
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ReadAction
import com.intellij.openapi.application.ex.ApplicationEx
import com.intellij.openapi.command.WriteCommandAction
import com.intellij.openapi.editor.CaretState
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.editor.EditorFactory
import com.intellij.openapi.editor.RangeMarker
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.vcs.changes.VcsDirtyScopeManager
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import java.awt.Point
import java.io.File
import java.security.MessageDigest
import java.time.Instant
import java.util.WeakHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import javax.swing.SwingUtilities

internal fun socketListenerRetryDelayMsUtil(failureCount: Int): Long {
    val exponent = (failureCount.coerceAtLeast(1) - 1).coerceAtMost(16)
    return (250L shl exponent).coerceAtMost(30_000L)
}

internal enum class ExtractResumeDecision {
    ALREADY_RESUMED,
    RESUME,
    REJECT_STALE_OPERATION,
}

internal fun extractResumeDecision(
    frozenOperationId: String?,
    requestedOperationId: String,
): ExtractResumeDecision =
    when (frozenOperationId) {
        null -> ExtractResumeDecision.ALREADY_RESUMED
        requestedOperationId -> ExtractResumeDecision.RESUME
        else -> ExtractResumeDecision.REJECT_STALE_OPERATION
    }

/** Cross-language editor intent names; mirrored by Rust and VS Code. */
private enum class EditorIntent(val token: String) {
    ApplyCanonical("apply_canonical"),
    /// Apply node-keyed structural ops (strike / mark_done) WITHOUT a whole-buffer
    /// canonical replace. Carries `node_patches` only (`#crdtstructops` Phase C).
    ApplyStructuralOp("apply_structural_op"),
    Reposition("reposition"),
    RefreshContent("refresh_content"),
    ObserveLazilyCurrent("observe_lazily_current"),
    PersistCurrent("persist_current"),
    DeliverCrdtRemote("deliver_crdt_remote"),
    FreezeForExtract("freeze_for_extract"),
    ResumeAfterExtract("resume_after_extract"),
    RefreshVcs("refresh_vcs"),
    PromptRestart("prompt_restart"),
    ReloadLibrary("reload_library"),
}

/**
 * Hosts PID-scoped endpoints for IntelliJ's registered Lazily replicas.
 * Document mutations arrive as typed messages and publish typed receipts;
 * normal realtime paths use minimal range edits so undo remains local.
 *
 * **Multi-root:** a single watcher starts with `project.basePath` and adds
 * roots on demand when an editor document or action resolves a submodule root.
 * It never scans the whole workspace for dormant `.agent-doc/` directories:
 * every registered root owns a native listener, so eager discovery multiplied
 * callbacks and made native generation handoff proportional to repository
 * history instead of the currently open editor surface.
 */
class PatchWatcher(private val project: Project) : Disposable {
    private data class RootState(
        val root: String,
        @Volatile var ipcCallback: AgentDocLib.IpcMessageCallback? = null,
        @Volatile var ipcCallbackV2: AgentDocLib.IpcMessageCallbackV2? = null,
        val listenerRetryScheduled: AtomicBoolean = AtomicBoolean(false),
        val listenerFailureCount: AtomicInteger = AtomicInteger(0),
    )

    /** Registered roots, keyed by absolute path. Written through [registerRoot]. */
    private val rootStates = java.util.concurrent.ConcurrentHashMap<String, RootState>()

    /** Dedup cache keyed by patch_id (globally unique). Shared across all roots. */
    private val appliedPatchIds = java.util.concurrent.ConcurrentHashMap<String, Long>()
    private data class FrozenExtract(val operationId: String, val wasWritable: Boolean)
    private val frozenExtracts = java.util.concurrent.ConcurrentHashMap<String, FrozenExtract>()

    /** Immutable EDT capture consumed by the socket listener worker. */
    private sealed interface PatchApplyCapture {
        data class Rejected(val retryReason: String = "socket_apply_failed") : PatchApplyCapture
        data object AlreadyApplied : PatchApplyCapture
        data class Editor(
            val targetFile: VirtualFile,
            val document: Document,
            val proof: EditorApplyProof,
            val content: String,
            val diskContent: String?,
            /** Text and disk bytes are filled by [resolveCapturedDocumentOffEdt]. */
            val textPending: Boolean = false,
        ) : PatchApplyCapture
        data class Detached(
            val targetFile: VirtualFile,
            val content: String,
            /** Disk bytes are filled by [resolveCapturedDocumentOffEdt]. */
            val textPending: Boolean = false,
            /** Virtual-file stamp captured on the EDT. The apply rechecks this instead of rereading bytes. */
            val fileStamp: Long = 0,
        ) : PatchApplyCapture
    }

    /** Pure/native worker result; no IntelliJ model object is read while producing it. */
    private sealed interface PatchComputation {
        data class Changed(
            val content: String,
            val hunks: List<DocumentHunk> = emptyList(),
        ) : PatchComputation
        data class NoOp(val projectionContent: String? = null) : PatchComputation
        data class Rejected(val retryReason: String = "socket_apply_failed") : PatchComputation
    }

    /** Typed receipt returned to the socket callback after the final EDT fence. */
    private data class PatchApplyOutcome(
        val applied: Boolean = false,
        val wasNoOp: Boolean = false,
        val projectionContent: String? = null,
        val retryReason: String = "socket_apply_failed",
    )

    @Volatile private var running = false
    @Volatile private var nativeEndpointsQuiesced = false

    private val APPLIED_PATCH_TTL_MS = 60_000L // 60s TTL

    /** Record a patch_id as applied (call after successful applyPatch). */
    private fun recordApplied(patchId: String?) {
        if (patchId == null) return
        appliedPatchIds[patchId] = System.currentTimeMillis()
        // Lazy cleanup: remove entries older than TTL
        val cutoff = System.currentTimeMillis() - APPLIED_PATCH_TTL_MS
        appliedPatchIds.entries.removeIf { it.value < cutoff }
    }

    /** Check if a patch_id was already applied (dedup guard). */
    private fun isAlreadyApplied(patchId: String?): Boolean {
        if (patchId == null) return false
        val ts = appliedPatchIds[patchId] ?: return false
        // Expired entries don't count
        if (System.currentTimeMillis() - ts > APPLIED_PATCH_TTL_MS) {
            appliedPatchIds.remove(patchId)
            return false
        }
        return true
    }

    private fun currentContentForProjection(filePath: String): String? {
        // Keep missing-file recovery path-scoped. A global LocalFileSystem
        // refresh can turn one receipt into a monorepo VFS scan when inotify is
        // degraded, blocking IDEA's write-intent queue.
        val localFileSystem = LocalFileSystem.getInstance()
        val file =
            localFileSystem.findFileByPath(filePath)
                ?: localFileSystem.refreshAndFindFileByIoFile(File(filePath))
        if (file == null) {
            LOG.warn("[content-projection] already_applied target file not found: $filePath")
            return null
        }
        // #patchwatcher-readaccess: this runs on a native socket callback.
        // Never queue that callback behind IDEA's write-intent permit; the
        // binary retains the intent and can retry when an immediate read is
        // unavailable.
        val application = ApplicationManager.getApplication()
        if (application.isReadAccessAllowed) {
            return FileDocumentManager.getInstance().getDocument(file)?.text
        }
        if (SwingUtilities.isEventDispatchThread()) {
            // `#edt-no-implicit-read`: the EDT is not read access on modern
            // platforms. This does NOT weaken the note above — the native socket
            // callback runs on a background thread and still takes the
            // non-blocking `tryRunReadAction` path below.
            return ReadAction.compute<String?, RuntimeException> {
                FileDocumentManager.getInstance().getDocument(file)?.text
            }
        }
        val applicationEx = application as? ApplicationEx ?: return null
        val content = AtomicReference<String?>()
        return if (
            applicationEx.tryRunReadAction {
                content.set(FileDocumentManager.getInstance().getDocument(file)?.text)
            }
        ) {
            content.get()
        } else {
            null
        }
    }

    private fun writeAlreadyAppliedContentProjection(patch: IpcPatch, source: String): Boolean {
        val content = currentContentForProjection(patch.file) ?: return false
        val ok = writeEditorContentProjection(patch.patchId, content, patch.file)
        if (ok) {
            LOG.info("[content-projection] already_applied source=$source patch_id ${patch.patchId} content_len=${content.length}")
        }
        return ok
    }

    private fun patchWatcherPluginVersion(): String =
        javaClass.`package`?.implementationVersion ?: "dev"

    fun start() {
        if (running) return
        running = true
        val basePath = project.basePath ?: return
        GenerationWork.executeOnPooledThread {
            if (!running || project.isDisposed) return@executeOnPooledThread
            registerRoot(basePath)
        }
    }

    /**
     * Register a root directory and its FFI socket listener.
     * Idempotent: calling with an already-registered root is a no-op.
     *
     * Called at startup for [project.basePath] + nested discoveries, and at runtime
     * by action code when a submodule root is resolved via FFI.
     */
    fun registerRoot(root: String) {
        if (!running) return
        if (!ProjectRoots.processPolicy.allows(File(root))) return
        if (rootStates.containsKey(root)) return
        val state = RootState(root)
        if (rootStates.putIfAbsent(root, state) != null) return // race: another caller won
        val startListener = Runnable {
            if (running && rootStates[root] === state) {
                startSocketListenerViaFfi(state)
            }
        }
        if (javax.swing.SwingUtilities.isEventDispatchThread()) {
            GenerationWork.executeOnPooledThread(startListener)
        } else {
            startListener.run()
        }
        LOG.info("[lazily-endpoint] registered root: $root")
    }

    /** Register only the concrete project root that owns an open editor file. */
    fun registerRootForFile(filePath: String) {
        resolveRootFor(filePath)?.let(::registerRoot)
    }

    internal fun quiesceNativeEndpointsForReload(): Boolean {
        nativeEndpointsQuiesced = true
        val lib = AgentDocLib.get()
        var allStopped = true
        for (state in rootStates.values) {
            synchronized(state) {
                val stopped = try {
                    state.ipcCallback == null && state.ipcCallbackV2 == null ||
                        lib?.agent_doc_stop_ipc_listener(state.root) == 1
                } catch (error: Throwable) {
                    LOG.warn("[native] failed to stop listener for ${state.root}", error)
                    false
                }
                if (stopped) {
                    state.ipcCallback = null
                    state.ipcCallbackV2 = null
                } else {
                    allStopped = false
                    LOG.warn("[native] listener did not quiesce for ${state.root}; retaining its callback")
                }
            }
        }
        return allStopped
    }

    internal fun restartNativeEndpointsAfterReload() {
        if (!running) return
        nativeEndpointsQuiesced = false
        for (state in rootStates.values) {
            if (state.ipcCallback == null && state.ipcCallbackV2 == null) {
                startSocketListenerViaFfi(state)
            }
        }
    }

    /**
     * Walk up from [filePath] to find the enclosing `.agent-doc/` root directory.
     * Returns the root path (parent of `.agent-doc/`) or null if not found.
     * Mirrors find_project_root in the Rust binary.
     */
    private fun resolveRootFor(filePath: String): String? =
        File(filePath).absoluteFile.parentFile?.let(ProjectRoots.processPolicy::find)?.absolutePath

    /**
     * Start socket IPC listener via FFI for a given root.
     * The callback dispatches messages to the EDT for Document API operations.
     * Keeps a strong reference to the callback (in [state]) to prevent GC.
     */
    private fun startSocketListenerViaFfi(state: RootState) {
        if (!socketListenerCanStart(state)) return
        synchronized(state) {
            if (!socketListenerCanStart(state)) return
            if (state.ipcCallback != null || state.ipcCallbackV2 != null) return
            val lib = AgentDocLib.get()
            if (lib == null) {
                LOG.info("[socket] FFI unavailable, deferring socket listener start for ${state.root}")
                scheduleSocketListenerRetry(state, "ffi_unavailable")
                return
            }

            // Prefer the v2 listener so we can emit `already_applied` acks. Older
            // binaries do not export v2 — fall back to v1 silently.
            // Plan: tasks/agent-doc/plan-ipc-corruption-and-duplicate-during-typing.md
            // `#ipcpluginalready`.
            val callbackV2 = object : AgentDocLib.IpcMessageCallbackV2 {
                override fun invoke(message: Pointer): Int {
                    return try {
                        val json = message.readNativeUtf8()
                        dispatchSocketMessage(json)
                    } catch (e: Exception) {
                        LOG.warn("[socket] callback error", e)
                        0
                    }
                }
            }
            val v2Started = try {
                lib.agent_doc_start_ipc_listener_v2(state.root, callbackV2)
            } catch (_: UnsatisfiedLinkError) {
                false
            } catch (_: NoSuchMethodError) {
                false
            } catch (error: Throwable) {
                LOG.warn("[socket] IPC listener v2 start failed for ${state.root}", error)
                false
            }
            if (v2Started) {
                state.ipcCallbackV2 = callbackV2
                socketListenerStarted(state)
                LOG.info("[socket] IPC listener v2 started via FFI for ${state.root}")
                return
            }

            val callback = object : AgentDocLib.IpcMessageCallback {
                override fun invoke(message: Pointer): Boolean {
                    return try {
                        val json = message.readNativeUtf8()
                        dispatchSocketMessage(json) == 1
                    } catch (e: Exception) {
                        LOG.warn("[socket] callback error", e)
                        false
                    }
                }
            }

            val started = try {
                lib.agent_doc_start_ipc_listener(state.root, callback)
            } catch (error: Throwable) {
                LOG.warn("[socket] IPC listener v1 start failed for ${state.root}", error)
                false
            }
            if (started) {
                // Store only a callback that owns a live listener. Keeping a failed
                // callback here used to make reload restart treat the root as healthy.
                state.ipcCallback = callback
                socketListenerStarted(state)
                LOG.info("[socket] IPC listener v1 started via FFI for ${state.root} (binary lacks v2)")
            } else {
                state.ipcCallback = null
                LOG.warn("[socket] Failed to start IPC listener via FFI for ${state.root}; retrying")
                scheduleSocketListenerRetry(state, "bind_failed")
            }
        }
    }

    private fun socketListenerCanStart(state: RootState): Boolean =
        running &&
            !project.isDisposed &&
            !PluginGeneration.retired &&
            !nativeEndpointsQuiesced &&
            rootStates[state.root] === state

    private fun socketListenerStarted(state: RootState) {
        state.listenerFailureCount.set(0)
        state.listenerRetryScheduled.set(false)
    }

    /**
     * A same-version dynamic upgrade can construct its replacement watcher before
     * the retiring generation releases the PID-scoped socket. Treat that bind
     * failure as a transient handoff edge: one retry per root, capped backoff,
     * and lifecycle fences so retired/quiesced generations never resurrect.
     */
    private fun scheduleSocketListenerRetry(state: RootState, reason: String) {
        if (!socketListenerCanStart(state)) return
        if (!state.listenerRetryScheduled.compareAndSet(false, true)) return
        val failureCount = state.listenerFailureCount.incrementAndGet()
        val delayMs = socketListenerRetryDelayMsUtil(failureCount)
        LOG.info(
            "[socket] IPC listener retry scheduled for ${state.root} " +
                "reason=$reason failure_count=$failureCount delay_ms=$delayMs",
        )
        try {
            GenerationWork.schedule(
                {
                    state.listenerRetryScheduled.set(false)
                    if (socketListenerCanStart(state) &&
                        state.ipcCallback == null &&
                        state.ipcCallbackV2 == null
                    ) {
                        startSocketListenerViaFfi(state)
                    }
                },
                delayMs,
                TimeUnit.MILLISECONDS,
            )
        } catch (error: Throwable) {
            state.listenerRetryScheduled.set(false)
            LOG.warn("[socket] failed to schedule IPC listener retry for ${state.root}", error)
        }
    }

    /**
     * #jbmultiprojectroute: the native socket for a root is per IDE *process* and holds
     * exactly one callback -- that of whichever project started the listener last. With
     * two projects open, that project need not be the one with the file open, and its
     * replica manager then has no record of it (measured 2026-10-01: every
     * `editor_replica_reregister` for agent-doc-bugs.md refused `cause=no_replica_manager`).
     * Route each message to the watcher whose project owns its file, so the callback the
     * socket happens to hold no longer decides which project answers.
     */
    private fun dispatchSocketMessage(json: String): Int {
        val owner = extractStringField(json, "file")?.let(::owningWatcherFor) ?: this
        return owner.handleSocketMessageV2(json)
    }

    private fun recordDocumentActivity(filePath: String, reason: String) {
        TurnStateBannerRefresher.getInstance(project).requestRefresh(filePath, reason)
        CrdtReplicaManager.requestRemoteDrain(project, filePath, reason)
    }

    /**
     * Programmatic component maintenance, including an `agent:recap` replacement,
     * must leave an operator who is reading another part of the document on that
     * same text. Snapshot caret offsets and the visual Y of the reading position
     * before the synchronous EDT mutation, map the carets through the replacement,
     * and shift scroll by that Y delta. Restoring the pre-edit logical line, or
     * the pre-edit pixel offset while the viewport also shows the recap, drops
     * the caret into a recap that grew above it.
     */
    private fun <T> preserveOperatorEditorViewState(document: Document, mutation: () -> T): T =
        preserveOperatorEditorViewStateUtil(project, document, mutation)

    private fun <T> preserveOperatorEditorViewState(
        document: Document,
        preparedHunks: List<DocumentHunk>?,
        mutation: () -> T,
    ): T = preserveOperatorEditorViewStateUtil(project, document, preparedHunks, mutation)

    /** A refresh or reload whose change is unknown until it runs. See [preserveOperatorEditorViewStateAcrossReloadUtil]. */
    private fun <T> preserveOperatorEditorViewStateAcrossReload(document: Document, mutation: () -> T): T =
        preserveOperatorEditorViewStateAcrossReloadUtil(project, document, mutation)

    /**
     * Handle a socket IPC message from the FFI listener.
     * Called on the FFI listener thread — dispatches to EDT for Document API operations.
     * Returns true if handled, false on error.
     */
    /**
     * Handle a socket IPC message and return the v2 receipt outcome.
     *
     * Return values match the FFI v2 contract:
     * - 0 → receipt `{"status":"rejected"}` (apply failed)
     * - 1 → receipt `{"status":"applied"}` (apply succeeded with content change)
     * - 3 → receipt `{"status":"deferred"}` (`#netadv5` R2: bounded wait elapsed,
     *   still running; not a refusal)
     * - 4 → receipt `{"status":"deferred","reason":"projection_changed"}`
     *   (the endpoint is live, but this request's projection precondition is stale)
     * - 2 → receipt `{"status":"applied","reason":"already_applied"}` (patch text
     *   already present in live buffer; binary skips file-IPC fallback so a
     *   duplicate response heading cannot land)
     *
     * Plan: tasks/agent-doc/plan-ipc-corruption-and-duplicate-during-typing.md
     * `#ipcpluginalready`.
     */
    private fun handleSocketMessageV2(json: String): Int {
        val type = extractStringField(json, "type") ?: run {
            LOG.warn("[socket] message rejected cause=missing_type")
            return 0
        }

        return when (type) {
            // `ApplyStructuralOp` (CRDT structural ops, `#crdtstructops` Phase C)
            // rides the same node-patch apply path as `ApplyCanonical`: the binary
            // sends only `node_patches` (strike/mark_done) with no canonical
            // content, so `applyPatch` applies just the node ops and publishes the
            // same receipt. A distinct token keeps the intent auditable and leaves
            // room to diverge the handling without a new apply primitive.
            EditorIntent.ApplyCanonical.token, EditorIntent.ApplyStructuralOp.token -> {
                val patch = parsePatchJson(json) ?: return 0
                if (!patch.targetsThisEditor()) {
                    LOG.info("[socket] patch_id ${patch.patchId} targets editor_id ${patch.editorId}; this editor is ${EditorIdentity.id}")
                    return APPLY_FAILED
                }
                if (isAlreadyApplied(patch.patchId)) {
                    LOG.info("[socket] dedup: patch_id ${patch.patchId} already applied — emitting already_applied")
                    return if (writeAlreadyAppliedContentProjection(patch, "socket_precheck")) APPLY_ALREADY_APPLIED else APPLY_FAILED
                }
                val stateGeneration = StateProjectionBridge.recordEditorPatchQueued(patch.file, patch.patchId)
                if (!patch.fullContent.isNullOrEmpty()) {
                    LOG.warn("[socket] full-content IPC is disabled; rejecting patch_id ${patch.patchId} for ${patch.file}")
                    StateProjectionBridge.recordEditorRetryRequested(
                        patch.file,
                        patch.patchId,
                        stateGeneration,
                        "full_content_ipc_disabled",
                    )
                    return APPLY_FAILED
                }
                if (!CrdtReplicaManager.prepareNonOperatorEditorMutationOnWorker(patch.file)) {
                    LOG.warn("[socket] patch retained because native op-capture fencing failed for ${patch.file}")
                    StateProjectionBridge.recordEditorRetryRequested(
                        patch.file,
                        patch.patchId,
                        stateGeneration,
                        "native_op_epoch_fence_failed",
                    )
                    return APPLY_FAILED
                }
                val outcome = try {
                    applyPatch(patch)
                } catch (e: Exception) {
                    LOG.warn("[socket] Failed to apply patch", e)
                    PatchApplyOutcome()
                }
                var applied = outcome.applied
                var wasNoOp = outcome.wasNoOp
                val projectionContent = outcome.projectionContent
                if (applied || wasNoOp) {
                    val content = projectionContent
                    if (content == null || !writeEditorContentProjection(patch.patchId, content, patch.file)) {
                        applied = false
                        wasNoOp = false
                    }
                }
                if (applied) {
                    recordApplied(patch.patchId)
                }
                if (applied || wasNoOp) {
                    StateProjectionBridge.recordEditorPatchApplied(
                        patch.file,
                        patch.patchId,
                        stateGeneration,
                    )
                } else {
                    StateProjectionBridge.recordEditorRetryRequested(
                        patch.file,
                        patch.patchId,
                        stateGeneration,
                        outcome.retryReason,
                    )
                }
                if (applied || wasNoOp) {
                    recordDocumentActivity(patch.file, "socket-patch")
                }
                when {
                    !applied && !wasNoOp -> APPLY_FAILED
                    wasNoOp -> APPLY_ALREADY_APPLIED
                    else -> APPLY_APPLIED
                }
            }
            EditorIntent.Reposition.token -> {
                val file = extractStringField(json, "file") ?: return APPLY_FAILED
                val editorId = extractStringField(json, "editor_id")
                if (!targetsThisEditorId(editorId)) {
                    LOG.info("[socket] reposition targets editor_id ${editorId ?: "-"}; this editor is ${EditorIdentity.id}")
                    return APPLY_FAILED
                }
                val boundaryId = extractStringField(json, "boundary_id")
                val preserveHead = extractBooleanField(json, "preserve_head")
                if (repositionBoundaryViaDocument(file, boundaryId, preserveHead)) {
                    recordDocumentActivity(file, "socket-reposition")
                    APPLY_APPLIED
                } else {
                    APPLY_FAILED
                }
            }
            EditorIntent.RefreshContent.token -> {
                val file = extractStringField(json, "file") ?: return APPLY_FAILED
                val content = extractStringField(json, "content") ?: return APPLY_FAILED
                val expectedHash = extractStringField(json, "expected_content_hash")
                val expectedLen = extractIntField(json, "expected_content_len")
                if (refreshContentViaDocument(file, content, expectedHash, expectedLen)) {
                    recordDocumentActivity(file, "socket-refresh-content")
                    APPLY_APPLIED
                } else {
                    APPLY_FAILED
                }
            }
            EditorIntent.ObserveLazilyCurrent.token -> {
                val file = extractStringField(json, "file") ?: return APPLY_FAILED
                if (TypingTracker.observeLazilyCurrentNow(file)) {
                    recordDocumentActivity(file, "socket-publish-current-document")
                    APPLY_APPLIED
                } else {
                    APPLY_FAILED
                }
            }
            EditorIntent.PersistCurrent.token -> {
                val file = extractStringField(json, "file") ?: return APPLY_FAILED
                val expectedHash =
                    extractStringField(json, "expected_content_hash") ?: return APPLY_FAILED
                val expectedLen = extractIntField(json, "expected_content_len") ?: return APPLY_FAILED
                val persistPending = java.util.concurrent.atomic.AtomicBoolean(false)
                when (
                    CrdtReplicaManager.persistCurrentVisibleRevision(
                        project,
                        file,
                        expectedHash,
                        expectedLen,
                        persistPending,
                    )
                ) {
                    PersistCurrentResult.Applied -> {
                        recordDocumentActivity(file, "socket-persist-current")
                        APPLY_APPLIED
                    }
                    PersistCurrentResult.Deferred ->
                        timeoutAwareReceiptUtil(pending = persistPending.get())
                    PersistCurrentResult.ProjectionChanged -> APPLY_PROJECTION_CHANGED
                    PersistCurrentResult.Rejected -> APPLY_FAILED
                }
            }
            EditorIntent.DeliverCrdtRemote.token -> {
                val file = extractStringField(json, "file")
                val editorId = extractStringField(json, "editor_id")
                val reasonToken = extractStringField(json, "reason")
                // #jbrejectlog: the controller only sees a bare `rejected` receipt,
                // so every refusal names its cause here.
                crdtRemoteAdmissionRejectReasonUtil(file, editorId, EditorIdentity.id)?.let { cause ->
                    LOG.warn(
                        "[socket] deliver_crdt_remote rejected cause=$cause file=${file ?: "-"} " +
                            "reason=${reasonToken ?: "-"} editor_id=${editorId ?: "-"} " +
                            "this_editor_id=${EditorIdentity.id}",
                    )
                    return APPLY_FAILED
                }
                if (file == null) return APPLY_FAILED
                // #jetbrainsreplicaloops: the controller's exhausted-rebuild
                // recovery. Fenced by the canonical hash it names; the replica
                // manager decides on its own worker whether rolling the visible
                // buffer forward is still safe.
                if (shouldRollVisibleForwardForRemoteEventUtil(reasonToken)) {
                    val expectedHash = extractStringField(json, "content_hash")
                    if (expectedHash.isNullOrBlank()) {
                        LOG.warn(
                            "[socket] deliver_crdt_remote rejected cause=missing_content_hash file=$file " +
                                "reason=$reasonToken",
                        )
                        return APPLY_FAILED
                    }
                    val result =
                        CrdtReplicaManager.rollVisibleBufferForward(
                            project,
                            file,
                            expectedHash,
                            "controller-exhausted-replica-rebuilds",
                        )
                    LOG.info(
                        "[crdt-replica] visible roll-forward request " +
                            "outcome=${result.name.lowercase()} " +
                            "file=$file content_hash=$expectedHash",
                    )
                    return when (result) {
                        VisibleRollForwardResult.Applied -> APPLY_APPLIED
                        VisibleRollForwardResult.Deferred -> APPLY_PROJECTION_CHANGED
                        VisibleRollForwardResult.Rejected -> APPLY_FAILED
                    }
                }
                // #editorreplicareregister: a reliable editor can outlive its relay
                // membership. Only this typed recovery event republishes the current
                // editor-owned buffer; routine projection wakeups remain drain-only.
                val reregisterPending = java.util.concurrent.atomic.AtomicBoolean(false)
                val reregistered = if (shouldReregisterForRemoteEventUtil(reasonToken)) {
                    CrdtReplicaManager.refreshOpenDocumentReplicaForRecoveryAndWait(
                        project,
                        file,
                        "crdt-remote-editor-replica-reregister",
                        reregisterPending,
                    )
                } else {
                    true
                }
                if (shouldReregisterForRemoteEventUtil(reasonToken)) {
                    val outcome = when {
                        reregistered -> "attached"
                        reregisterPending.get() -> "deferred"
                        else -> "not_attached"
                    }
                    LOG.info(
                        "[crdt-replica] editor replica rebuild outcome=$outcome " +
                            "file=$file reason=${reasonToken ?: "-"}",
                    )
                }
                // #crdtpushdrain: every controller-published frontier drains urgently.
                // The urgent path falls back to the gated drain when it finds no work,
                // so the no-op backoff still governs speculative polling. Legacy
                // all non-reregister recovery tokens are handled as ordinary projection
                // wakeups and never adopt an editor buffer into controller authority.
                if (shouldUrgentDrainForRemoteEventUtil(reasonToken)) {
                    CrdtReplicaManager.requestUrgentRemoteDrain(
                        project,
                        file,
                        "crdt-remote-${reasonToken ?: "event"}",
                    )
                } else {
                    CrdtReplicaManager.requestRemoteDrain(project, file, "crdt-remote")
                }
                // The urgent/normal branch above already requests the only CRDT drain this
                // controller event needs. Refreshing through recordDocumentActivity here
                // queued a second pull for every delivery signal.
                TurnStateBannerRefresher.getInstance(project).requestRefresh(file, "socket-crdt-remote")
                if (reregistered) {
                    APPLY_APPLIED
                } else if (reregisterPending.get()) {
                    // `#netadv5` R2: the attach is still running past the bounded
                    // wait (slow EDT / remote-dev lag). Slow is not refused.
                    LOG.warn(
                        "[socket] deliver_crdt_remote deferred cause=reregister_attach_pending file=$file " +
                            "reason=${reasonToken ?: "-"}",
                    )
                    APPLY_DEFERRED
                } else {
                    LOG.warn(
                        "[socket] deliver_crdt_remote rejected cause=reregister_not_attached file=$file " +
                            "reason=${reasonToken ?: "-"}",
                    )
                    APPLY_FAILED
                }
            }
            EditorIntent.FreezeForExtract.token -> {
                val filePath = extractStringField(json, "file") ?: return APPLY_FAILED
                val operationId = extractStringField(json, "operation_id") ?: return APPLY_FAILED
                if (freezeForExtract(filePath, operationId)) APPLY_APPLIED else APPLY_FAILED
            }
            EditorIntent.ResumeAfterExtract.token -> {
                val filePath = extractStringField(json, "file") ?: return APPLY_FAILED
                val operationId = extractStringField(json, "operation_id") ?: return APPLY_FAILED
                if (resumeAfterExtract(filePath, operationId)) APPLY_APPLIED else APPLY_FAILED
            }
            EditorIntent.RefreshVcs.token -> {
                recordProjectSurfaceOps("vcs_refresh", "refresh_vcs", "commit_vcs_refresh", "triggered")
                refreshVcs(extractStringField(json, "file"))
                APPLY_APPLIED
            }
            EditorIntent.PromptRestart.token -> {
                val pendingVersion = extractStringField(json, "pending_version") ?: return APPLY_FAILED
                val reason = extractStringField(json, "reason")
                LOG.info(
                    "[socket] prompt_restart received (pending_version=$pendingVersion); " +
                        "scheduling operator dialog",
                )
                if (PluginRestartRequiredNotifier.promptNow(pendingVersion, reason)) {
                    APPLY_APPLIED
                } else {
                    APPLY_FAILED
                }
            }
            EditorIntent.ReloadLibrary.token -> {
                val libVersion = extractStringField(json, "lib_version") ?: "?"
                LOG.info("[socket] reload_library received (lib_version=$libVersion); scheduling generation handoff")
                NativeReloadCoordinator.requestReload(
                    trigger = NATIVE_RELOAD_TRIGGER_IPC,
                    announcedLibVersion = libVersion.takeUnless { it == "?" },
                )
                APPLY_APPLIED
            }
            else -> {
                LOG.warn("[socket] Unknown message type: $type")
                APPLY_FAILED
            }
        }
    }

    /**
     * Make the live buffer immutable before relinquishing its CRDT membership.
     * The frozen-path fence in [CrdtReplicaManager] prevents ordinary open-file
     * observations from immediately registering the still-open tab again.
     */
    private fun freezeForExtract(filePath: String, operationId: String): Boolean {
        val existing = frozenExtracts[filePath]
        if (existing != null) return existing.operationId == operationId
        val state = AtomicReference<FrozenExtract?>()
        ApplicationManager.getApplication().invokeAndWait {
            val file = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeAndWait
            val document = FileDocumentManager.getInstance().getDocument(file) ?: return@invokeAndWait
            val frozen = FrozenExtract(operationId, document.isWritable)
            document.setReadOnly(true)
            state.set(frozen)
        }
        val frozen = state.get() ?: return false
        frozenExtracts[filePath] = frozen
        if (CrdtReplicaManager.freezeOpenDocumentForExtract(project, filePath)) return true
        frozenExtracts.remove(filePath, frozen)
        ApplicationManager.getApplication().invokeAndWait {
            val file = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeAndWait
            FileDocumentManager.getInstance().getDocument(file)?.setReadOnly(!frozen.wasWritable)
        }
        return false
    }

    /** Reload the detached transaction result, synchronously re-register its
     * replica, and only then restore the tab's prior writable state. */
    private fun resumeAfterExtract(filePath: String, operationId: String): Boolean {
        val frozen = frozenExtracts[filePath]
        when (extractResumeDecision(frozen?.operationId, operationId)) {
            ExtractResumeDecision.ALREADY_RESUMED -> return true
            ExtractResumeDecision.REJECT_STALE_OPERATION -> return false
            ExtractResumeDecision.RESUME -> Unit
        }
        checkNotNull(frozen)
        var reloaded = false
        ApplicationManager.getApplication().invokeAndWait {
            val file = LocalFileSystem.getInstance().refreshAndFindFileByPath(filePath)
                ?: return@invokeAndWait
            val manager = FileDocumentManager.getInstance()
            val document = manager.getDocument(file) ?: return@invokeAndWait
            preserveOperatorEditorViewState(document) {
                manager.reloadFromDisk(document)
            }
            reloaded = true
        }
        if (!reloaded) return false
        if (!CrdtReplicaManager.resumeOpenDocumentAfterExtract(project, filePath)) {
            CrdtReplicaManager.freezeOpenDocumentForExtract(project, filePath)
            ApplicationManager.getApplication().invokeAndWait {
                val file = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeAndWait
                FileDocumentManager.getInstance().getDocument(file)?.setReadOnly(true)
            }
            return false
        }
        ApplicationManager.getApplication().invokeAndWait {
            val file = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeAndWait
            FileDocumentManager.getInstance().getDocument(file)?.setReadOnly(!frozen.wasWritable)
        }
        frozenExtracts.remove(filePath, frozen)
        return true
    }

    /**
     * Replace a stale post-commit editor buffer with the committed HEAD content.
     *
     * This is intentionally narrower than generic full-content IPC: it is only
     * used after the binary has restored disk to HEAD for #pcwc, and it carries
     * the stale buffer hash/length that must match before the range edit runs.
     */
    private fun refreshContentViaDocument(
        filePath: String,
        content: String,
        expectedHash: String?,
        expectedLen: Int?,
    ): Boolean {
        if (!CrdtReplicaManager.prepareNonOperatorEditorMutationOnWorker(filePath)) {
            LOG.warn("[socket] refresh_content retained because native op-capture fencing failed for $filePath")
            return false
        }
        var applied = false
        val largeRefresh = AtomicReference<Pair<Document, Long>?>(null)
        ApplicationManager.getApplication().invokeAndWait {
            val targetFile = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeAndWait
            val fdm = FileDocumentManager.getInstance()
            val document = fdm.getDocument(targetFile) ?: return@invokeAndWait
            // #p2j4 / #jbcfdiag — this socket refresh_content path is the IPC reconcile
            // that exists specifically to AVOID a behind-editor disk write; it must not
            // itself arm the File Cache Conflict dialog by refreshing an unsaved buffer.
            // The range edit below replaces only the changed span in the proven-stale buffer.
            // See shouldRefreshVfsBeforeApplyUtil.
            val large = document.textLength >= LARGE_EDITOR_VIEW_CHARS
            if (shouldRefreshVfsBeforeApplyUtil(fdm.isDocumentUnsaved(document))) {
                preserveOperatorEditorViewStateAcrossReload(document) { targetFile.refresh(false, false) }
            }
            if (large) {
                largeRefresh.set(document to document.modificationStamp)
                return@invokeAndWait
            }
            val current = document.text
            if (current == content) {
                LOG.info("[socket] refresh_content no-op: editor already matches committed content for $filePath")
                applied = true
                return@invokeAndWait
            }

            val currentHash = contentHash(current)
            if (!refreshContentPreconditionUtil(current, content, expectedHash, expectedLen)) {
                if (expectedLen != null && current.length != expectedLen) {
                    LOG.warn(
                        "[socket] refresh_content rejected for $filePath: live length ${current.length} != expected stale length $expectedLen",
                    )
                } else if (expectedHash != null && currentHash != expectedHash) {
                    LOG.warn(
                        "[socket] refresh_content rejected for $filePath: live hash ${currentHash.take(12)} != expected stale hash ${expectedHash.take(12)}",
                    )
                } else {
                    LOG.warn("[socket] refresh_content rejected for $filePath: stale-buffer proof failed")
                }
                return@invokeAndWait
            }

            val proof = EditorApplyProof(current, document.modificationStamp)
            WriteCommandAction.runWriteCommandAction(project, "Agent Doc Refresh Content", null, {
                if (!editorApplyProofStillCurrentUtil(proof, document.text, document.modificationStamp)) {
                    LOG.warn("[socket] stale editor generation during refresh_content for $filePath; rejecting")
                    return@runWriteCommandAction
                }
                LOG.info(
                    documentMutationDiagnosticUtil(
                        "refreshContent.postcommit",
                        filePath,
                        expectedHash?.take(12),
                        "socket_refresh_content",
                        current,
                        content,
                        document.modificationStamp,
                        true,
                    ),
                )
                if (LOG.isDebugEnabled) {
                    LOG.debug(
                        "[patch-watcher] minimal-edit target (refresh_content) for $filePath (${content.length} chars):\n$content",
                    )
                }
                CrdtReplicaManager.withAgentAppliedEditorMutation(filePath) {
                    preserveOperatorEditorViewState(document) {
                        applyMinimalDocumentEditUtil(document, proof.content, content)
                    }
                }
                applied = true
            })
        }
        val deferred = largeRefresh.get() ?: return applied
        return refreshLargeContentOffEdt(
            filePath,
            deferred.first,
            deferred.second,
            content,
            expectedHash,
            expectedLen,
        )
    }

    /**
     * Hash, diff, and hunk the committed refresh off the EDT, then apply the
     * prepared hunks. The EDT capture above only recorded the stamp.
     */
    private fun refreshLargeContentOffEdt(
        filePath: String,
        document: Document,
        stamp: Long,
        content: String,
        expectedHash: String?,
        expectedLen: Int?,
    ): Boolean {
        check(!SwingUtilities.isEventDispatchThread()) {
            "document text resolution must not run on the IDEA event-dispatch thread"
        }
        val snapshot = readDocumentSnapshotOffEdt(document) ?: return false
        if (snapshot.stamp != stamp) {
            LOG.warn("[socket] stale editor generation during refresh_content for $filePath; rejecting")
            return false
        }
        val current = snapshot.text
        if (current == content) {
            LOG.info("[socket] refresh_content no-op: editor already matches committed content for $filePath")
            return true
        }
        if (!refreshContentPreconditionUtil(current, content, expectedHash, expectedLen)) {
            LOG.warn("[socket] refresh_content rejected for $filePath: stale-buffer proof failed")
            return false
        }
        val hunks = remoteEditorApplyHunksUtil(current, content)
        val wrote = AtomicBoolean(false)
        ApplicationManager.getApplication().invokeAndWait {
            if (document.modificationStamp != stamp) return@invokeAndWait
            WriteCommandAction.runWriteCommandAction(project, "Agent Doc Refresh Content", null, {
                if (document.modificationStamp != stamp) return@runWriteCommandAction
                CrdtReplicaManager.withAgentAppliedEditorMutation(filePath) {
                    preserveOperatorEditorViewState(document, hunks) {
                        applyPreparedDocumentHunks(document, hunks)
                    }
                }
                wrote.set(true)
            })
        }
        return wrote.get()
    }

    /**
     * Reposition boundary marker in a document via Document API.
     * Used by socket IPC "reposition" messages.
     *
     * Applies immediately on the EDT. The CP/binary owns debounce and retry
     * scheduling before it sends editor IPC.
     */
    private fun repositionBoundaryViaDocument(
        filePath: String,
        boundaryId: String? = null,
        preserveHead: Boolean = false,
    ): Boolean {
        if (!CrdtReplicaManager.prepareNonOperatorEditorMutationOnWorker(filePath)) {
            LOG.warn("[socket] reposition retained because native op-capture fencing failed for $filePath")
            return false
        }
        GenerationWork.invokeLater {
            val reposStart = System.nanoTime()
            val targetFile = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeLater
            val fdm = FileDocumentManager.getInstance()
            val document = fdm.getDocument(targetFile) ?: return@invokeLater
            // #p2j4 / #jbcfdiag — only refresh the VFS when the buffer is clean;
            // a content-bearing refresh against an unsaved buffer arms the platform
            // File Cache Conflict dialog. See shouldRefreshVfsBeforeApplyUtil.
            val large = document.textLength >= LARGE_EDITOR_VIEW_CHARS
            if (shouldRefreshVfsBeforeApplyUtil(fdm.isDocumentUnsaved(document))) {
                preserveOperatorEditorViewStateAcrossReload(document) { targetFile.refresh(false, false) }
            }
            val diskContent = if (large) {
                ""
            } else {
                String(targetFile.contentsToByteArray(), targetFile.charset)
            }
            if (!fdm.isDocumentUnsaved(document)) {
                preserveOperatorEditorViewStateAcrossReload(document) {
                    fdm.reloadFromDisk(document)
                }
            }
            val stamp = document.modificationStamp
            val content = if (large) "" else document.text
            val proof = EditorApplyProof(content, stamp)
            GenerationWork.executeOnPooledThread {
                val liveContent: String
                val liveDisk: String
                if (large) {
                    val snapshot = readDocumentSnapshotOffEdt(document) ?: return@executeOnPooledThread
                    if (snapshot.stamp != stamp) return@executeOnPooledThread
                    liveContent = snapshot.text
                    liveDisk = readVirtualFileTextOffEdt(targetFile) ?: liveContent
                } else {
                    liveContent = content
                    liveDisk = diskContent
                }
                val sourceContent =
                    if (preserveHead && shouldPreferCommittedDiskContentForRepositionUtil(liveContent, liveDisk)) {
                        liveDisk
                    } else {
                        liveContent
                    }
                val result = if (preserveHead) {
                    NativePatching.repositionBoundaryToEndPreserveHead(sourceContent, boundaryId)
                        ?: repositionBoundaryToEnd(sourceContent, "exchange", boundaryId, preserveHead = true)
                } else {
                    NativePatching.repositionBoundaryToEnd(sourceContent, boundaryId)
                        ?: repositionBoundaryToEnd(sourceContent, "exchange", boundaryId)
                } ?: return@executeOnPooledThread
                val hunks = if (large) remoteEditorApplyHunksUtil(liveContent, result) else emptyList()
                GenerationWork.invokeLater {
                    WriteCommandAction.runWriteCommandAction(project, "Agent Doc Reposition", null, {
                        if (large) {
                            if (document.modificationStamp != stamp) {
                                LOG.warn("[patch-watcher] stale editor generation during reposition for $filePath")
                            } else if (result != liveContent) {
                                CrdtReplicaManager.withAgentAppliedEditorMutation(filePath) {
                                    preserveOperatorEditorViewState(document, hunks) {
                                        applyPreparedDocumentHunks(document, hunks)
                                    }
                                }
                            }
                        } else if (
                            result != content &&
                            editorApplyProofStillCurrentUtil(proof, document.text, document.modificationStamp)
                        ) {
                            LOG.info(
                                documentMutationDiagnosticUtil(
                                    "repositionBoundary", filePath, boundaryId, "document_api",
                                    content, result, document.modificationStamp, true,
                                )
                            )
                            // Capture the exact target payload at debug level for
                            // IPC-corruption forensics.
                            if (LOG.isDebugEnabled) {
                                LOG.debug(
                                    "[patch-watcher] minimal-edit target (repositionBoundary) for $filePath boundaryId=$boundaryId (${result.length} chars):\n$result"
                                )
                            }
                            CrdtReplicaManager.withAgentAppliedEditorMutation(filePath) {
                                preserveOperatorEditorViewState(document) {
                                    applyMinimalDocumentEditUtil(document, content, result)
                                }
                            }
                        } else if (result != content) {
                            LOG.warn("[patch-watcher] stale editor generation during reposition for $filePath")
                        }
                    })
                    val reposMs = (System.nanoTime() - reposStart) / 1_000_000
                    if (reposMs > 50) {
                        LOG.info("[perf] repositionBoundary: ${reposMs}ms $filePath")
                    }
                }
            }
        }
        return true
    }

    /**
     * Write the final document content to the derived content projection via FFI.
     * Called after every successful apply so the CLI binary can pair the
     * projection with lazily receipt state instead of a timing heuristic.
     * Keyed by patch_id (not file path) — all path logic lives in Rust.
     */
    private fun writeEditorContentProjection(patchId: String?, content: String, filePath: String? = null): Boolean {
        if (patchId == null) return true
        val root = filePath?.let { resolveRootFor(it) } ?: project.basePath ?: return false
        val lib = AgentDocLib.get() ?: run {
            LOG.warn("[content-projection] FFI unavailable, cannot write content projection for patch_id $patchId")
            return false
        }
        if (filePath != null) {
            try {
                if (lib.agent_doc_editor_content_applied_for_editor_v1(
                    root,
                    patchId,
                    filePath,
                    content,
                    EditorIdentity.id,
                    "jetbrains",
                    patchWatcherPluginVersion(),
                    EDITOR_CAPABILITIES,
                )) {
                    recordEditorSurfaceOps(filePath, "content_projection", "editor_content_applied_for_editor_v1", "write_finalize_ipc", patchId, "ok")
                    return true
                }
                LOG.warn("[content-projection] FFI editor_content_applied_for_editor_v1 returned false for patch_id $patchId")
                recordEditorSurfaceOps(filePath, "content_projection", "editor_content_applied_for_editor_v1", "write_finalize_ipc", patchId, "failed")
                return false
            } catch (_: UnsatisfiedLinkError) {
                LOG.warn("[content-projection] incompatible agent-doc native library: missing agent_doc_editor_content_applied_for_editor_v1; reinstall the plugin/native library")
                recordEditorSurfaceOps(filePath, "content_projection", "editor_content_applied_for_editor_v1", "write_finalize_ipc", patchId, "missing_symbol")
                return false
            } catch (_: NoSuchMethodError) {
                LOG.warn("[content-projection] incompatible agent-doc native library: missing agent_doc_editor_content_applied_for_editor_v1; reinstall the plugin/native library")
                recordEditorSurfaceOps(filePath, "content_projection", "editor_content_applied_for_editor_v1", "write_finalize_ipc", patchId, "missing_symbol")
                return false
            }
        }
        LOG.warn("[content-projection] file path is required for lazily receipt-capable content publication")
        return false
    }

    private fun nodePatchesJson(nodePatches: List<NodePatch>): String {
        return nodePatchesJsonStatic(nodePatches)
    }

    /**
     * Socket patch topology: capture IntelliJ model state on the EDT, compute the
     * native component patch on this listener worker, then return only the
     * generation-fenced minimal edit to the EDT. Native calls are deliberately
     * absent from both EDT closures.
     */
    private fun applyPatch(patch: IpcPatch): PatchApplyOutcome {
        check(!SwingUtilities.isEventDispatchThread()) {
            "socket patch orchestration must run off the IDEA event-dispatch thread"
        }
        val capture = AtomicReference<PatchApplyCapture>(PatchApplyCapture.Rejected())
        ApplicationManager.getApplication().invokeAndWait {
            capture.set(capturePatchApplyOnEdt(patch))
        }
        val captured = resolveCapturedDocumentOffEdt(patch, capture.get())
        val computation = computePatchOnWorker(patch, captured)
        val outcome = AtomicReference(PatchApplyOutcome())
        ApplicationManager.getApplication().invokeAndWait {
            outcome.set(applyComputedPatchOnEdt(patch, captured, computation))
        }
        return outcome.get()
    }

    private fun capturePatchApplyOnEdt(patch: IpcPatch): PatchApplyCapture {
        check(SwingUtilities.isEventDispatchThread()) {
            "editor patch capture must run on the IDEA event-dispatch thread"
        }
        // Re-check under EDT to avoid a TOCTOU race with another socket delivery.
        if (isAlreadyApplied(patch.patchId)) {
            LOG.info("[socket] dedup (EDT): patch_id ${patch.patchId} already applied — emitting already_applied")
            return PatchApplyCapture.AlreadyApplied
        }
        val localFileSystem = LocalFileSystem.getInstance()
        val targetFile =
            localFileSystem.findFileByPath(patch.file)
                ?: localFileSystem.refreshAndFindFileByIoFile(File(patch.file))
        if (targetFile == null) {
            LOG.warn("Target file not found: ${patch.file}")
            return PatchApplyCapture.Rejected()
        }

        // Reload document from disk if it was externally modified
        val fdm = FileDocumentManager.getInstance()
        val document = fdm.getDocument(targetFile)

        // #p2j4 / #jbcfdiag — refresh the VFS from disk only when the document is
        // saved (clean). A content-bearing refresh against an UNSAVED buffer is what
        // arms IntelliJ's memory↔disk "File Cache Conflict" dialog behind the editor;
        // for an unsaved buffer the apply path below reconciles via the Document API
        // (and the unsaved branch deliberately does NOT reload from disk anyway), so
        // the refresh adds no value and only triggers the dialog. See
        // shouldRefreshVfsBeforeApplyUtil.
        if (document == null) {
            targetFile.refresh(false, false)
        } else if (shouldRefreshVfsBeforeApplyUtil(fdm.isDocumentUnsaved(document))) {
            preserveOperatorEditorViewStateAcrossReload(document) { targetFile.refresh(false, false) }
        }

        if (document == null) {
            // Detached/background tabs never receive a whole-buffer write, but
            // the worker may still prove that the response is already present.
            // Disk bytes are read off the EDT by resolveCapturedDocumentOffEdt.
            if (!patch.fullContent.isNullOrEmpty()) {
                LOG.warn("[patch-watcher] full-content IPC is disabled; rejecting patch_id ${patch.patchId} for ${patch.file}")
                return PatchApplyCapture.Rejected()
            }
            return PatchApplyCapture.Detached(
                targetFile,
                "",
                textPending = true,
                fileStamp = targetFile.modificationStamp,
            )
        }

        if (
            IntelliJFileCacheConflictGuard.hasPending(targetFile) { message, error ->
                LOG.warn("[patch-watcher] $message", error)
            }
        ) {
            val proof = fileCacheConflictProof(patch, document, targetFile, fdm)
            recordFileCacheConflictOps(
                patch,
                "blocked",
                "editor_ipc_convergence",
                "apply_patch",
                "write_finalize_ipc",
                proof,
            )
            LOG.warn(
                "[patch-watcher] File Cache Conflict pending for ${patch.file}; rejecting patch without mutating document " +
                    "$proof $UI_OUTCOME_REAL_COMPONENT_CONFLICT"
            )
            refreshVisualHighlightersAfterFileCacheConflict(targetFile, "blocked")
            return PatchApplyCapture.Rejected("file_cache_conflict_pending")
        }

        if (fdm.isDocumentUnsaved(document)) {
            // Document has unsaved changes — don't reload (preserve user edits)
        } else {
            // Reload from disk to pick up boundary changes from agent-doc boundary.
            // A large document tracks carets with range markers instead of
            // copying and diffing the buffer on the EDT.
            preserveOperatorEditorViewStateAcrossReload(document) {
                fdm.reloadFromDisk(document)
            }
        }

        if (!patch.fullContent.isNullOrEmpty()) {
            LOG.warn("[patch-watcher] full-content IPC is disabled; rejecting patch_id ${patch.patchId} for ${patch.file}")
            return PatchApplyCapture.Rejected()
        }
        // Stamp only. The buffer and disk bytes are resolved on the worker so
        // document resolution does not copy or hash the exchange body on the EDT.
        return PatchApplyCapture.Editor(
            targetFile,
            document,
            EditorApplyProof("", document.modificationStamp),
            "",
            null,
            textPending = true,
        )
    }

    /**
     * Fill the captured document and disk text off the EDT.
     *
     * [capturePatchApplyOnEdt] records only the modification stamp. Copying a
     * large exchange body, hashing it for the generation fence, or reading the
     * virtual file stays on this worker.
     */
    private fun resolveCapturedDocumentOffEdt(
        patch: IpcPatch,
        capture: PatchApplyCapture,
    ): PatchApplyCapture {
        check(!SwingUtilities.isEventDispatchThread()) {
            "document text resolution must not run on the IDEA event-dispatch thread"
        }
        return when (capture) {
            is PatchApplyCapture.Rejected, PatchApplyCapture.AlreadyApplied -> capture
            is PatchApplyCapture.Detached -> {
                if (!capture.textPending) {
                    capture
                } else {
                    val text = readVirtualFileTextOffEdt(capture.targetFile)
                    if (text == null) {
                        LOG.warn("Failed to capture VFS content for ${patch.file}")
                        PatchApplyCapture.Rejected()
                    } else {
                        capture.copy(content = text, textPending = false)
                    }
                }
            }
            is PatchApplyCapture.Editor -> {
                if (!capture.textPending) {
                    capture
                } else {
                    val snapshot = readDocumentSnapshotOffEdt(capture.document)
                    if (snapshot == null) {
                        LOG.warn("[patch-watcher] document text resolution missed the read lock for ${patch.file}")
                        PatchApplyCapture.Rejected()
                    } else if (snapshot.stamp != capture.proof.modificationStamp) {
                        LOG.info("[patch-watcher] document changed before text resolution for ${patch.file}; rejecting")
                        PatchApplyCapture.Rejected()
                    } else if (isPatchGenerationSuperseded(patch, snapshot.text)) {
                        LOG.info("[patch-watcher] generation fence: rejecting superseded live-buffer patch for ${patch.file}")
                        PatchApplyCapture.Rejected()
                    } else {
                        capture.copy(
                            proof = EditorApplyProof(snapshot.text, snapshot.stamp),
                            content = snapshot.text,
                            diskContent = readVirtualFileTextOffEdt(capture.targetFile),
                            textPending = false,
                        )
                    }
                }
            }
        }
    }

    private fun computePatchOnWorker(
        patch: IpcPatch,
        capture: PatchApplyCapture,
    ): PatchComputation {
        check(!SwingUtilities.isEventDispatchThread()) {
            "native patch computation must run off the IDEA event-dispatch thread"
        }
        when (capture) {
            is PatchApplyCapture.Rejected -> return PatchComputation.Rejected(capture.retryReason)
            PatchApplyCapture.AlreadyApplied -> return PatchComputation.NoOp()
            is PatchApplyCapture.Detached -> {
                if (!patch.fullContent.isNullOrEmpty()) {
                    LOG.warn("[patch-watcher] VFS full-content IPC is disabled; rejecting patch_id ${patch.patchId} for ${patch.file}")
                    return PatchComputation.Rejected()
                }
                if (patchReplayAlreadyPresentUtil(
                        patch,
                        listOf(capture.content),
                    ) { payload -> NativePatching.patchContentAlreadyCommitted(patch.file, payload) }
                ) {
                    LOG.info("[patch-watcher] dedup: VFS response patch_id ${patch.patchId} already present in disk/committed content — skipping stale replay")
                    return PatchComputation.NoOp(capture.content)
                }
                LOG.warn("[patch-watcher] VFS whole-buffer patch apply is disabled; rejecting patch_id ${patch.patchId} for ${patch.file}")
                return PatchComputation.Rejected()
            }
            is PatchApplyCapture.Editor -> Unit
        }

        capture as PatchApplyCapture.Editor
        val content = capture.content
        var result = content
        if (patchReplayAlreadyPresentUtil(
                patch,
                listOfNotNull(content, capture.diskContent),
            ) { payload -> NativePatching.patchContentAlreadyCommitted(patch.file, payload) }
        ) {
            LOG.info("[patch-watcher] dedup: response patch_id ${patch.patchId} already present in live disk/committed content — skipping stale replay")
            return PatchComputation.NoOp(capture.diskContent ?: content)
        }

        // Apply frontmatter patch first (before component patches)
        if (!patch.frontmatter.isNullOrBlank()) {
            result = NativePatching.mergeFrontmatter(result, patch.frontmatter)
                ?: applyFrontmatterPatchKotlin(result, patch.frontmatter)
        }

        // Converge the queue opening-tag `auto` attribute if requested. A content
        // patch cannot change an opening-tag attribute, so this is the only seam
        // that converges a live buffer's queue tag after a halt
        // (#adoc-queue-ipc-buffer-divergence).
        if (patch.queueAuto != null) {
            result = NativePatching.convergeQueueAuto(result, patch.queueAuto) ?: result
        }

        val nodePatchNativeAvailable = patch.nodePatches.isNotEmpty() && NativePatching.canApplyNodePatches()
        val nodePatchedComponents = patch.nodePatches.map { it.component }.toSet()
        if (nodePatchNativeAvailable) {
            result = NativePatching.applyNodePatches(result, nodePatchesJson(patch.nodePatches)) ?: run {
                LOG.warn("[patch-watcher] native node-patch apply rejected patch_id ${patch.patchId} for ${patch.file}")
                return PatchComputation.Rejected()
            }
        }

        for (p in patch.patches) {
            if (nodePatchNativeAvailable && p.component in nodePatchedComponents) {
                LOG.info("[patch-watcher] skipping legacy component patch for node-patched component ${p.component}")
                continue
            }
            val effectiveBoundaryId = if (p.ensureBoundary && p.boundaryId == null) {
                findBoundaryInComponent(result, p.component)
            } else {
                p.boundaryId
            }
            result = applyComponentPatchNative(result, p.component, p.content, effectiveBoundaryId, p.op)
        }

        // Apply unmatched content to exchange or output component
        if (patch.unmatched.isNotBlank()) {
            val exchangeResult = applyComponentPatchNative(result, "exchange", patch.unmatched)
            result = if (exchangeResult != result) exchangeResult
                else applyComponentPatchNative(result, "output", patch.unmatched)
        }

        // Reposition boundary to end of exchange if requested
        if (patch.repositionBoundary) {
            result = if (patch.preserveHead) {
                NativePatching.repositionBoundaryToEndPreserveHead(result, patch.repositionBoundaryId)
                    ?: repositionBoundaryToEnd(result, "exchange", patch.repositionBoundaryId, preserveHead = true)
                    ?: result
            } else {
                NativePatching.repositionBoundaryToEnd(result, patch.repositionBoundaryId)
                    ?: repositionBoundaryToEnd(result, "exchange", patch.repositionBoundaryId)
                    ?: result
            }
        }

        // Normalize after patches and boundary reposition so prompts typed after
        // the prior boundary are included in the user region seen by the document cell.
        if (patch.normalizePrefixLines.isNotEmpty()) {
            result = normalizeExchangePrefixes(result, patch.normalizePrefixLines)
        }
        result = annotateExchangeHeadingsAgainstBaselineUtil(result, "exchange", content) ?: result
        result = NativePatching.normalizeTemplateStructure(result) ?: run {
            LOG.warn("Patch rejected by native template-structure guard for ${patch.file}")
            return PatchComputation.Rejected()
        }

        if (result == content) {
            LOG.warn("Patch produced no changes for ${patch.file}")
            return PatchComputation.NoOp(content)
        }
        return PatchComputation.Changed(result, remoteEditorApplyHunksUtil(content, result))
    }

    private fun applyComputedPatchOnEdt(
        patch: IpcPatch,
        capture: PatchApplyCapture,
        computation: PatchComputation,
    ): PatchApplyOutcome {
        check(SwingUtilities.isEventDispatchThread()) {
            "computed editor patch apply must run on the IDEA event-dispatch thread"
        }
        if (computation is PatchComputation.Rejected) {
            return PatchApplyOutcome(retryReason = computation.retryReason)
        }
        if (capture is PatchApplyCapture.Rejected) {
            return PatchApplyOutcome()
        }
        if (capture == PatchApplyCapture.AlreadyApplied) {
            val content = currentContentForProjection(patch.file) ?: return PatchApplyOutcome()
            return PatchApplyOutcome(wasNoOp = true, projectionContent = content)
        }
        if (capture is PatchApplyCapture.Detached) {
            if (capture.textPending) {
                LOG.warn("[patch-watcher] detached document text was not resolved off the EDT for ${patch.file}; rejecting")
                return PatchApplyOutcome()
            }
            val fdm = FileDocumentManager.getInstance()
            if (fdm.getCachedDocument(capture.targetFile) != null) {
                LOG.warn("[patch-watcher] detached patch target opened before receipt for ${patch.file}; retrying")
                return PatchApplyOutcome()
            }
            if (capture.targetFile.modificationStamp != capture.fileStamp || computation !is PatchComputation.NoOp) {
                LOG.warn("[patch-watcher] detached patch generation changed before receipt for ${patch.file}; retrying")
                return PatchApplyOutcome()
            }
            return PatchApplyOutcome(
                wasNoOp = true,
                projectionContent = computation.projectionContent ?: capture.content,
            )
        }

        capture as PatchApplyCapture.Editor
        if (capture.textPending) {
            LOG.warn("[patch-watcher] document text was not resolved off the EDT for ${patch.file}; rejecting")
            return PatchApplyOutcome()
        }
        val document = capture.document
        val content = capture.content
        if (document.textLength >= LARGE_EDITOR_VIEW_CHARS) {
            return applyLargeComputedPatchOnEdt(patch, capture, computation, document, content)
        }
        if (!applyProofStillCurrent(capture.proof, document, patch.file, "component patch")) {
            return PatchApplyOutcome()
        }
        if (computation is PatchComputation.NoOp) {
            return PatchApplyOutcome(
                wasNoOp = true,
                projectionContent = computation.projectionContent ?: document.text,
            )
        }
        computation as PatchComputation.Changed
        val result = computation.content
        var wrote = false
        WriteCommandAction.runWriteCommandAction(project, "Agent Doc Patch", null, {
            if (!editorApplyProofStillCurrentUtil(capture.proof, document.text, document.modificationStamp)) {
                LOG.warn("[patch-watcher] stale editor generation during component patch for ${patch.file}; rejecting")
                return@runWriteCommandAction
            }
            LOG.info(
                documentMutationDiagnosticUtil(
                    "applyPatch.component", patch.file, patch.patchId, "document_api",
                    content, result, document.modificationStamp, true,
                )
            )
            // The diagnostic above logs only hashes +
            // lengths. To capture the exact corrupting payload for the IPC
            // duplication family, log the full target payload at debug level
            // (only when `#com.github.btakita.agentdoc` debug logging is on).
            if (LOG.isDebugEnabled) {
                LOG.debug(
                    "[patch-watcher] minimal-edit target (applyPatch.component) for ${patch.file} patchId=${patch.patchId} (${result.length} chars):\n$result"
                )
            }
            CrdtReplicaManager.withAgentAppliedEditorMutation(
                patch.file,
                patchId = patch.patchId,
                postText = result,
            ) {
                preserveOperatorEditorViewState(document) {
                    applyMinimalDocumentEditUtil(document, content, result)
                }
            }
            wrote = true
            LOG.info("Patch applied to ${patch.file} (${result.length - content.length} chars changed)")
        })
        if (!wrote) {
            return PatchApplyOutcome()
        }

        // Note: do NOT call agent_doc_commit here. The plugin committing within the IPC
        // window races with the skill's `agent-doc commit` call, causing the binary commit
        // to be a no-op (FFI already committed). The binary's git::commit handles boundary
        // markers and HEAD repositioning; the FFI commit skips all of that. The preflight
        // sweep (Fix 5) handles missed commits as a backstop for interrupted sessions.
        return PatchApplyOutcome(applied = true, projectionContent = document.text)
    }

    /**
     * Apply a patch whose hunks were already computed off the EDT.
     *
     * The stamp is the generation proof. Comparing or copying the exchange body
     * here would put document resolution back on the UI thread.
     */
    private fun applyLargeComputedPatchOnEdt(
        patch: IpcPatch,
        capture: PatchApplyCapture.Editor,
        computation: PatchComputation,
        document: Document,
        content: String,
    ): PatchApplyOutcome {
        if (document.modificationStamp != capture.proof.modificationStamp) {
            LOG.warn("[patch-watcher] stale editor generation before component patch for ${patch.file}; rejecting patch")
            return PatchApplyOutcome()
        }
        if (computation is PatchComputation.NoOp) {
            return PatchApplyOutcome(
                wasNoOp = true,
                projectionContent = computation.projectionContent ?: content,
            )
        }
        if (computation is PatchComputation.Rejected) {
            return PatchApplyOutcome(retryReason = computation.retryReason)
        }
        computation as PatchComputation.Changed
        val result = computation.content
        var wrote = false
        WriteCommandAction.runWriteCommandAction(project, "Agent Doc Patch", null, {
            if (document.modificationStamp != capture.proof.modificationStamp) {
                LOG.warn("[patch-watcher] stale editor generation during component patch for ${patch.file}; rejecting")
                return@runWriteCommandAction
            }
            CrdtReplicaManager.withAgentAppliedEditorMutation(
                patch.file,
                patchId = patch.patchId,
                postText = result,
            ) {
                preserveOperatorEditorViewState(document, computation.hunks) {
                    applyPreparedDocumentHunks(document, computation.hunks)
                }
            }
            wrote = true
            LOG.info("Patch applied to ${patch.file} (${result.length - content.length} chars changed)")
        })
        if (!wrote) return PatchApplyOutcome()
        return PatchApplyOutcome(applied = true, projectionContent = result)
    }

    private fun patchConflictKey(patch: IpcPatch): String =
        patch.patchId ?: patch.file

    private fun fileCacheConflictProof(
        patch: IpcPatch,
        document: Document,
        targetFile: VirtualFile,
        fdm: FileDocumentManager,
    ): String {
        return "conflict_key=${patchConflictKey(patch)} patch_id=${patch.patchId ?: "-"} " +
            "document_unsaved=${fdm.isDocumentUnsaved(document)} document_stamp=${document.modificationStamp} " +
            "file_stamp=${targetFile.modificationStamp}"
    }

    private fun recordFileCacheConflictOps(
        patch: IpcPatch,
        outcome: String,
        surface: String,
        action: String,
        agentCommand: String,
        proof: String,
    ) {
        val root = resolveRootFor(patch.file) ?: return
        val relativePath = File(patch.file).relativeToOrSelf(File(root)).path
        appendOpsLog(
            root,
            buildFileCacheConflictOpsLogLine(
                timestamp = Instant.ofEpochSecond(Instant.now().epochSecond).toString(),
                relativePath = relativePath,
                outcome = outcome,
                surface = surface,
                action = action,
                agentCommand = agentCommand,
                proof = proof,
            ),
            "[patch-watcher]",
        )
    }

    private fun recordEditorSurfaceOps(
        filePath: String,
        surface: String,
        action: String,
        agentCommand: String,
        patchId: String?,
        status: String,
    ) {
        runNativeSideEffectOffEdt {
            val root = resolveRootFor(filePath) ?: return@runNativeSideEffectOffEdt
            val lib = AgentDocLib.get()
            if (lib == null) {
                LOG.warn("[patch-watcher] cannot record editor surface event: native library unavailable")
                return@runNativeSideEffectOffEdt
            }
            try {
                if (!lib.agent_doc_record_editor_surface_event(
                        root, "jetbrains", filePath, surface, action, agentCommand, patchId, status,
                    )) {
                    LOG.warn("[patch-watcher] native editor surface event rejected: $action status=$status")
                }
            } catch (e: Exception) {
                LOG.warn("[patch-watcher] editor surface event ABI failed: ${e.message}", e)
            }
        }
    }

    private fun recordProjectSurfaceOps(
        surface: String,
        action: String,
        agentCommand: String,
        status: String,
    ) {
        runNativeSideEffectOffEdt {
            val root = project.basePath ?: return@runNativeSideEffectOffEdt
            val lib = AgentDocLib.get()
            if (lib == null) {
                LOG.warn("[patch-watcher] cannot record project surface event: native library unavailable")
                return@runNativeSideEffectOffEdt
            }
            try {
                if (!lib.agent_doc_record_editor_surface_event(
                        root, "jetbrains", ".", surface, action, agentCommand, null, status,
                    )) {
                    LOG.warn("[patch-watcher] native project surface event rejected: $action status=$status")
                }
            } catch (e: Exception) {
                LOG.warn("[patch-watcher] project surface event ABI failed: ${e.message}", e)
            }
        }
    }

    private fun runNativeSideEffectOffEdt(block: () -> Unit) {
        if (SwingUtilities.isEventDispatchThread()) {
            GenerationWork.executeOnPooledThread(block)
        } else {
            block()
        }
    }

    private fun appendOpsLog(root: String, line: String, logPrefix: String) {
        try {
            val agentDocDir = File(root, ".agent-doc")
            if (!agentDocDir.isDirectory) return
            val logsDir = File(agentDocDir, "logs")
            if (!logsDir.isDirectory && !logsDir.mkdirs()) {
                LOG.warn("$logPrefix failed to create ops.log directory at ${logsDir.path}")
                return
            }
            File(logsDir, "ops.log").appendText(line + System.lineSeparator())
        } catch (e: Exception) {
            LOG.warn("$logPrefix failed to append ops.log marker: ${e.message}", e)
        }
    }

    private fun refreshVisualHighlightersAfterFileCacheConflict(targetFile: VirtualFile, outcome: String) {
        try {
            VisualHighlighterManager.getInstance(project).refreshFile(targetFile)
            LOG.info("[patch-watcher] refreshed visual highlighters after File Cache Conflict $outcome for ${targetFile.path}")
        } catch (e: Exception) {
            LOG.warn("[patch-watcher] unable to refresh visual highlighters after File Cache Conflict $outcome for ${targetFile.path}", e)
        }
    }

    private fun applyProofStillCurrent(
        proof: EditorApplyProof,
        document: com.intellij.openapi.editor.Document,
        filePath: String,
        operation: String,
    ): Boolean {
        if (editorApplyProofStillCurrentUtil(proof, document.text, document.modificationStamp)) {
            return true
        }
        LOG.warn("[patch-watcher] stale editor generation before $operation for $filePath; rejecting patch")
        return false
    }

    /**
     * Closed-file VFS patch handling is read-only during realtime cutover.
     * It may accept a stale replay already present on disk/HEAD, but it must not
     * synthesize and write a whole-buffer replacement outside editor convergence.
     */
    /**
     * Apply a component patch, preferring native FFI with Kotlin fallback.
     *
     * The native library handles code block detection, attribute parsing,
     * and mode resolution identically to the CLI — eliminating duplicated logic.
     */
    private fun applyComponentPatchNative(doc: String, component: String, content: String, boundaryId: String? = null, modeOverride: String? = null): String {
        val mode = componentPatchModeOverrideUtil(modeOverride) ?: extractComponentMode(doc, component)
        if (mode == "append" && appendPatchAlreadyPresentUtil(doc, component, content)) {
            LOG.info("Patch dedup: append content already present in $component")
            return doc
        }

        // Boundary marker takes precedence for append mode
        if (mode == "append" && !boundaryId.isNullOrBlank()) {
            val nativeResult = NativePatching.applyComponentPatchWithBoundary(doc, component, content, mode, boundaryId)
            if (nativeResult != null) return nativeResult
            // Kotlin fallback for boundary-based append
            val kotlinResult = applyComponentPatchWithBoundary(doc, component, content, boundaryId)
            if (kotlinResult != null) return kotlinResult
        }

        // When no boundary exists for append mode, insert before the close tag
        // (end-of-exchange). Never use caret-based insertion — it places content
        // at the cursor position which is unpredictable.
        if (mode == "append") {
            val result = applyComponentPatchEndOfExchange(doc, component, content)
            if (result != null) return result
        }

        return NativePatching.applyComponentPatch(doc, component, content, mode)
            ?: applyComponentPatchKotlin(doc, component, content)
    }

    /**
     * Add `❯ ` prefix to specific lines within the exchange component.
     * `#jbshrinkrestarts`: the native `exchange_prefix_repair` derivation; its frozen floor is
     * [normalizeExchangePrefixesUtil].
     */
    private fun normalizeExchangePrefixes(doc: String, lines: List<String>): String =
        ExchangePrefixRepair.repair(doc, lines)

    /**
     * Find a boundary marker UUID inside a component's content.
     * Returns the boundary ID if found, null otherwise.
     */
    private fun findBoundaryInComponent(doc: String, component: String): String? {
        val openPattern = Regex("""<!-- agent:${Regex.escape(component)}(\s[^>]*)? -->""")
        val closeTag = "<!-- /agent:$component -->"
        val boundaryPattern = Regex("""<!-- agent:boundary:([a-z0-9][a-z0-9:-]*) -->""")

        val openMatch = openPattern.find(doc) ?: return null
        val contentStart = openMatch.range.last + 1
        val closeIdx = doc.indexOf(closeTag, contentStart)
        if (closeIdx < 0) return null

        val componentContent = doc.substring(contentStart, closeIdx)
        val boundaryMatch = boundaryPattern.findAll(componentContent).lastOrNull()
        return boundaryMatch?.groupValues?.getOrNull(1)
    }

    /**
     * Extract the patch mode for a component from its inline attributes.
     * Returns "replace" as default if not specified.
     */
    private fun extractComponentMode(doc: String, component: String): String {
        val openPattern = Regex("""<!-- agent:${Regex.escape(component)}(\s[^>]*)? -->""")
        val match = openPattern.find(doc) ?: return defaultMode(component)
        val attrs = match.groupValues.getOrNull(1) ?: return defaultMode(component)
        val patchMatch = Regex("""patch=(\w+)""").find(attrs)
        val modeMatch = Regex("""mode=(\w+)""").find(attrs)
        return patchMatch?.groupValues?.getOrNull(1)
            ?: modeMatch?.groupValues?.getOrNull(1) ?: defaultMode(component)
    }

    /** Built-in default modes matching the Rust binary's `default_mode()`. */
    private fun defaultMode(component: String): String {
        return when (component) {
            "exchange", "findings" -> "append"
            else -> "replace"
        }
    }

    /**
     * Kotlin fallback: merge YAML key/value pairs into the document's frontmatter.
     * Parses the existing frontmatter, updates matching keys, preserves others.
     */
    private fun applyFrontmatterPatchKotlin(doc: String, yamlFields: String): String {
        if (!doc.startsWith("---\n")) return doc

        val endIdx = doc.indexOf("\n---\n", 4)
        if (endIdx < 0) return doc

        val existingYaml = doc.substring(4, endIdx)
        val body = doc.substring(endIdx + 5) // skip \n---\n

        // Parse existing frontmatter as key/value pairs (preserve order)
        val existing = LinkedHashMap<String, String>()
        for (line in existingYaml.lines()) {
            val colonIdx = line.indexOf(':')
            if (colonIdx > 0) {
                val key = line.substring(0, colonIdx).trim()
                val value = line.substring(colonIdx + 1).trim()
                existing[key] = value
            }
        }

        // Merge new fields
        for (line in yamlFields.lines()) {
            val colonIdx = line.indexOf(':')
            if (colonIdx > 0) {
                val key = line.substring(0, colonIdx).trim()
                val value = line.substring(colonIdx + 1).trim()
                if (key.isNotEmpty()) {
                    existing[key] = value
                }
            }
        }

        // Rebuild frontmatter
        val newYaml = existing.entries.joinToString("\n") { "${it.key}: ${it.value}" }
        return "---\n$newYaml\n---\n$body"
    }

    /**
     * Cursor-aware append: insert patch content before the caret position
     * when the caret is inside the target component. This ensures agent
     * responses appear above where the user is typing.
     *
     * Returns null if the caret is NOT inside the component (fall back to normal append).
     */
    private fun applyComponentPatchWithCaret(doc: String, component: String, content: String, caretOffset: Int): String? {
        val (contentStart, closeIdx) = findComponentBounds(doc, component) ?: return null

        // Check if caret is inside this component
        if (caretOffset < contentStart || caretOffset > closeIdx) return null

        // Insert patch content at the line boundary before the caret
        val insertAt = doc.lastIndexOf('\n', caretOffset - 1).let {
            if (it >= contentStart) it + 1 else contentStart
        }

        val before = doc.substring(0, insertAt)
        val after = doc.substring(insertAt)
        return before + content.trimEnd() + "\n" + after
    }

    /**
     * Kotlin fallback for boundary-aware append.
     *
     * Finds `<!-- agent:boundary:ID -->` inside the component and inserts
     * response content at that position, replacing the marker.
     * Returns null if boundary marker is not found.
     */
    private fun applyComponentPatchWithBoundary(doc: String, component: String, content: String, boundaryId: String): String? {
        val (contentStart, closeIdx) = findComponentBounds(doc, component) ?: return null
        val boundaryMarker = "<!-- agent:boundary:$boundaryId -->"

        // Find boundary marker inside component
        val boundaryIdx = doc.indexOf(boundaryMarker, contentStart)
        if (boundaryIdx < 0 || boundaryIdx >= closeIdx) return null

        // Find start of the boundary marker line
        val lineStart = doc.lastIndexOf('\n', boundaryIdx - 1).let {
            if (it >= contentStart) it + 1 else contentStart
        }

        // Find end of the boundary marker line (including trailing newline)
        val markerEnd = boundaryIdx + boundaryMarker.length
        val lineEnd = if (markerEnd < closeIdx && doc.getOrNull(markerEnd) == '\n') markerEnd + 1 else markerEnd

        // Replace the boundary marker with response content + new boundary.
        // The boundary is consumed and re-inserted at end of exchange, matching
        // the binary's post-patch behavior in apply_patches_with_overrides().
        val newBoundaryId = java.util.UUID.randomUUID().toString().substring(0, 8)
        val newBoundary = "<!-- agent:boundary:$newBoundaryId -->"
        val before = doc.substring(0, lineStart)
        val after = doc.substring(lineEnd.coerceAtMost(closeIdx))
        return before + content.trimEnd() + "\n" + newBoundary + "\n" + after
    }

    /**
     * End-of-exchange append: insert content right before the close tag.
     * Used when no boundary marker exists. Inserts a new boundary after
     * the content so future cycles can use boundary-based insertion.
     */
    private fun applyComponentPatchEndOfExchange(doc: String, component: String, content: String): String? {
        val closeIdx = findComponentBounds(doc, component)?.closeIdx ?: return null

        // Insert content + new boundary right before the close tag
        val newBoundaryId = java.util.UUID.randomUUID().toString().substring(0, 8)
        val newBoundary = "<!-- agent:boundary:$newBoundaryId -->"
        val before = doc.substring(0, closeIdx)
        val after = doc.substring(closeIdx)
        val prefix = if (before.endsWith("\n")) "" else "\n"
        return before + prefix + content.trimEnd() + "\n" + newBoundary + "\n" + after
    }

    /**
     * Kotlin fallback: replace content between component markers.
     * Used when native library is unavailable.
     */
    private fun applyComponentPatchKotlin(doc: String, component: String, content: String): String {
        val (contentStart, closeIdx, attrs) = findComponentBounds(doc, component) ?: return doc

        // Check mode from inline attributes: patch= takes precedence, mode= as fallback
        val patchMatch = Regex("""patch=(\w+)""").find(attrs)
        val modeMatch = Regex("""mode=(\w+)""").find(attrs)
        val mode = patchMatch?.groupValues?.getOrNull(1)
            ?: modeMatch?.groupValues?.getOrNull(1) ?: "replace"

        val before = doc.substring(0, contentStart)
        val existingContent = doc.substring(contentStart, closeIdx)
        val after = doc.substring(closeIdx)

        return when (mode) {
            "append" -> before + existingContent.trimEnd() + "\n" + content.trimEnd() + "\n" + after
            "prepend" -> before + "\n" + content.trimEnd() + "\n" + existingContent.trimStart() + after
            else -> before + "\n" + content.trimEnd() + "\n" + after // replace
        }
    }

    /** Debounce window for VCS refresh signals (ms). Multiple commits within this window coalesce into one refresh. */
    private val vcsRefreshAlarm = GenerationWork.newPooledAlarm(this)
    private val pendingVcsRefreshFiles = java.util.concurrent.ConcurrentHashMap.newKeySet<String>()
    private val VCS_REFRESH_DEBOUNCE_MS = 500

    /**
     * Trigger a debounced VCS refresh so git gutter updates after an external commit.
     * Called when `agent-doc commit` writes a `vcs-refresh.signal` file.
     * Multiple signals within 500ms coalesce into a single refresh.
     */
    private fun refreshVcs(filePath: String?) {
        if (filePath.isNullOrBlank()) {
            LOG.debug("[vcs] Ignoring unscoped VCS refresh intent")
            return
        }
        pendingVcsRefreshFiles.add(filePath)
        vcsRefreshAlarm.cancelAllRequests()
        vcsRefreshAlarm.addRequest({
            try {
                val paths = pendingVcsRefreshFiles.toList()
                pendingVcsRefreshFiles.removeAll(paths.toSet())
                val localFileSystem = LocalFileSystem.getInstance()
                val dirtyScope = VcsDirtyScopeManager.getInstance(project)
                var refreshed = 0
                for (path in paths) {
                    val file = localFileSystem.findFileByPath(path) ?: continue
                    dirtyScope.fileDirty(file)
                    refreshed += 1
                }
                LOG.info(
                    "[vcs] Triggered $refreshed targeted VCS dirty-scope refresh(es) " +
                        "after external commit without content VFS refresh",
                )
            } catch (e: Exception) {
                LOG.warn("[vcs] Failed to refresh VCS state", e)
            }
        }, VCS_REFRESH_DEBOUNCE_MS)
    }

    private fun repositionBoundaryToEnd(
        doc: String,
        component: String,
        boundaryId: String? = null,
        preserveHead: Boolean = false,
    ) = repositionBoundaryToEndUtil(doc, component, boundaryId, preserveHead)

    override fun dispose() {
        running = false
        nativeEndpointsQuiesced = true
        // A dynamic plugin reload must not strand an IntelliJ Document in the
        // temporary focused-extract read-only state after this watcher's in-memory
        // operation map disappears. Restore exactly the state captured by the
        // watcher that imposed the freeze before relinquishing the endpoints.
        val frozen = frozenExtracts.entries.toList()
        frozenExtracts.clear()
        val restoreFrozenDocuments = {
            val fileDocumentManager = FileDocumentManager.getInstance()
            val localFileSystem = LocalFileSystem.getInstance()
            for ((filePath, state) in frozen) {
                val file = localFileSystem.findFileByPath(filePath) ?: continue
                fileDocumentManager.getDocument(file)?.setReadOnly(!state.wasWritable)
            }
        }
        if (SwingUtilities.isEventDispatchThread()) restoreFrozenDocuments()
        else ApplicationManager.getApplication().invokeAndWait { restoreFrozenDocuments() }
        val states = rootStates.values.toList()
        rootStates.clear()
        runNativeSideEffectOffEdt {
            val lib = AgentDocLib.get()
            for (state in states) {
                val stopped = try {
                    state.ipcCallback == null && state.ipcCallbackV2 == null ||
                        lib?.agent_doc_stop_ipc_listener(state.root) == 1
                } catch (error: Exception) {
                    LOG.warn("[native] failed to stop listener for ${state.root} during dispose", error)
                    false
                }
                if (stopped) {
                    state.ipcCallback = null
                    state.ipcCallbackV2 = null
                }
            }
        }
    }

    companion object {
        private val LOG = com.intellij.openapi.diagnostic.Logger.getInstance(PatchWatcher::class.java)
        private val instances = mutableMapOf<Project, PatchWatcher>()
        private const val UI_OUTCOME_REAL_COMPONENT_CONFLICT =
            "ui_outcome_contract=ui-outcome-v1 ui_outcome=real_component_conflict ui_outcome_class=blocked next_action=resolve_component_conflict"

        /** The live watcher whose project owns [filePath], deepest base path first. */
        private fun owningWatcherFor(filePath: String): PatchWatcher? {
            val live = synchronized(instances) {
                instances.values.filter { it.running && !it.project.isDisposed }
            }
            val ownerBase = owningBasePathUtil(live.mapNotNull { it.project.basePath }, filePath)
                ?: return null
            return live.firstOrNull { it.project.basePath == ownerBase }
        }

        const val APPLY_FAILED = 0
        const val APPLY_APPLIED = 1
        const val APPLY_ALREADY_APPLIED = 2
        /// `#netadv5` R2: receipt `{"status":"deferred"}`. The plugin's own bounded
        /// wait elapsed while the action is still running; never a refusal.
        const val APPLY_DEFERRED = 3
        const val APPLY_PROJECTION_CHANGED = 4

        /// `#netadv5` R2: the receipt for a `false` result. A bounded wait that
        /// elapsed is "slow, still trying" (deferred); only a real refusal is failed.
        fun timeoutAwareReceiptUtil(pending: Boolean): Int =
            if (pending) APPLY_DEFERRED else APPLY_FAILED

        /** Compute SHA256 hex of content bytes — mirrors debounce::content_hash in the Rust binary. */
        fun contentHash(content: String): String {
            val digest = MessageDigest.getInstance("SHA-256")
            val bytes = digest.digest(content.toByteArray(Charsets.UTF_8))
            return bytes.joinToString("") { "%02x".format(it) }
        }

        fun generationFenceContentHash(content: String): String =
            contentHash(normalizeGenerationFenceContent(content))

        /**
         * Apply-side generation fence (`#late-ipc-patch-plugin-apply-fence`).
         *
         * A queued file patch tagged by the binary
         * ([queue_file_ipc_reposition_boundary] in write.rs) carries a generation
         * token: `cycle_id` (the cycle that produced it), `baseline_hash`
         * (SHA-256 of the live doc the patch targeted), and optionally
         * `baseline_normalized_hash` (the same baseline after transient
         * agent-doc markers are stripped). A LATE applier — this watcher,
         * possibly running minutes after the producing cycle committed — must
         * DROP a patch whose generation is already superseded instead of
         * re-applying it and re-materializing a duplicate `### Re:` block:
         *
         *  - **cycle already committed:** the document's persisted `cycle_state`
         *    advanced the SAME `cycle_id` this patch was produced in to
         *    `committed`. The cycle is closed; replaying its reposition can only
         *    duplicate (mirrors the write-side `try_ipc` `already_committed` guard).
         *  - **baseline drift:** the live doc no longer hashes to `baseline_hash`
         *    or, when provided, `baseline_normalized_hash`. A later cycle rewrote
         *    the doc, so the patch targets a stale baseline. Transient `(HEAD)` /
         *    boundary marker churn is tolerated by the normalized token.
         *
         * Fails OPEN: returns false on any IO/parse error or when the patch
         * carries no generation token, so a legitimate patch is never dropped
         * because state could not be read.
         */
        fun isPatchGenerationSuperseded(patch: IpcPatch, liveContent: String?): Boolean {
            // Baseline drift: live doc moved on from the baseline this patch targeted.
            if ((patch.baselineHash != null || patch.baselineNormalizedHash != null) && liveContent != null) {
                val rawMatches = patch.baselineHash != null && contentHash(liveContent) == patch.baselineHash
                val normalizedMatches = patch.baselineNormalizedHash != null &&
                    generationFenceContentHash(liveContent) == patch.baselineNormalizedHash
                if (!rawMatches && !normalizedMatches) {
                    if (patch.nodePatches.isNotEmpty() && nodePatchTargetsStillCurrent(patch, liveContent)) {
                        LOG.info(
                            "[patch-watcher] generation fence: full document drifted but node patch targets are still current for ${patch.file}",
                        )
                        return false
                    }
                    LOG.info(
                        "[patch-watcher] generation fence: baseline drift (live doc moved on from queued baseline) for ${patch.file}",
                    )
                    return true
                }
            }
            return false
        }

        fun nodePatchTargetsStillCurrent(patch: IpcPatch, liveContent: String): Boolean {
            if (patch.nodePatches.isEmpty()) return false
            val nodePatchedComponents = patch.nodePatches.map { it.component }.toSet()
            if (patch.patches.any { it.component !in nodePatchedComponents }) return false
            if (patch.unmatched.isNotBlank() || !patch.frontmatter.isNullOrBlank() || patch.queueAuto != null) {
                return false
            }
            if (patch.nodePatches.any { it.op != "insert" && it.expectedContent == null }) {
                return false
            }
            return NativePatching.applyNodePatches(liveContent, nodePatchesJsonStatic(patch.nodePatches)) != null
        }

        fun nodePatchesJsonStatic(nodePatches: List<NodePatch>): String {
            val array = com.google.gson.JsonArray()
            for (patch in nodePatches) {
                val obj = com.google.gson.JsonObject()
                obj.addProperty("component", patch.component)
                obj.addProperty("node_key", patch.nodeKey)
                obj.addProperty("op", patch.op)
                patch.content?.let { obj.addProperty("content", it) }
                patch.expectedContent?.let { obj.addProperty("expected_content", it) }
                patch.expectedContentHash?.let { obj.addProperty("expected_content_hash", it) }
                patch.before?.let { obj.addProperty("before", it) }
                patch.after?.let { obj.addProperty("after", it) }
                if (patch.order.isNotEmpty()) {
                    val order = com.google.gson.JsonArray()
                    patch.order.forEach { order.add(it) }
                    obj.add("order", order)
                }
                array.add(obj)
            }
            return array.toString()
        }

        fun getInstance(project: Project): PatchWatcher {
            return synchronized(instances) {
                instances.getOrPut(project) {
                    PatchWatcher(project).also { it.start() }
                }
            }
        }

        fun disposeProject(project: Project) {
            synchronized(instances) { instances.remove(project) }?.dispose()
        }

        internal fun quiesceAllForNativeReload(): Pair<List<PatchWatcher>, Boolean> {
            val watchers = synchronized(instances) { instances.values.toList() }
            val quiesced = watchers.map { it.quiesceNativeEndpointsForReload() }.all { it }
            return watchers to quiesced
        }
    }
}

/** Parsed IPC patch payload. */
data class IpcPatch(
    val file: String,
    val patches: List<ComponentPatch>,
    val unmatched: String,
    val frontmatter: String?,
    val fullContent: String?,
    val repositionBoundary: Boolean = false,
    val repositionBoundaryId: String? = null,
    /** Preserve transient `(HEAD)` response markers during post-commit editor cleanup. */
    val preserveHead: Boolean = false,
    /** Lines whose plain text should be prefixed with `❯ ` in the exchange component. */
    val normalizePrefixLines: List<String> = emptyList(),
    /** UUID identifying this delivery and its Lazily receipt. */
    val patchId: String? = null,
    /** Historical source-buffer proof for disabled fullContent payloads. */
    val expectedContentHash: String? = null,
    val expectedContentLen: Int? = null,
    /**
     * Desired state of the `agent:queue` opening-tag `auto` attribute for queue
     * convergence patches (`#adoc-queue-ipc-buffer-divergence`). `null` means the
     * patch does not converge the queue tag; `true`/`false` converge the live
     * buffer's tag via the `agent_doc_converge_queue_auto` FFI seam — a content
     * patch alone cannot add/remove an opening-tag attribute.
     */
    val queueAuto: Boolean? = null,
    /**
     * Generation token (`#late-ipc-patch-plugin-apply-fence`). The cycle that
     * produced this patch. A LATE applier drops the patch when the document's
     * persisted `cycle_state` already advanced this same cycle to `committed`.
     */
    val cycleId: String? = null,
    /**
     * Generation token (`#late-ipc-patch-plugin-apply-fence`). SHA-256 hex of
     * the live document the patch targeted at queue time
     * (`debounce::content_hash`). A LATE applier drops the patch when the live
     * doc no longer hashes to this value — the doc moved on to a later cycle.
     */
    val baselineHash: String? = null,
    /**
     * Generation token for editor-visible socket convergence. SHA-256 hex of the
     * targeted live document after transient agent-doc markers are stripped.
     */
    val baselineNormalizedHash: String? = null,
    /** Node-keyed mutation plan carried alongside legacy component patches. */
    val nodePatches: List<NodePatch> = emptyList(),
    /** Target editor id for per-editor broadcast patches. */
    val editorId: String? = null,
    /** Originating editor id for echo suppression. */
    val originEditorId: String? = null,
) {
    fun targetsThisEditor(): Boolean {
        return targetsThisEditorId(editorId)
    }
}

private fun targetsThisEditorId(editorId: String?): Boolean {
    return editorId == EditorIdentity.id
}

data class ComponentPatch(
    val component: String,
    val content: String,
    val boundaryId: String? = null,
    val ensureBoundary: Boolean = false,
    val op: String? = null,
    val nodeId: String? = null,
)

data class NodePatch(
    val component: String,
    val nodeKey: String,
    val op: String,
    val content: String? = null,
    val expectedContent: String? = null,
    val expectedContentHash: String? = null,
    val before: String? = null,
    val after: String? = null,
    val order: List<String> = emptyList(),
)

internal data class EditorApplyProof(
    val content: String,
    val modificationStamp: Long,
)

internal data class MinimalDocumentEdit(
    val start: Int,
    val end: Int,
    val replacement: String,
)

internal fun minimalDocumentEditUtil(before: String, after: String): MinimalDocumentEdit? {
    if (before == after) {
        return null
    }

    var prefixLen = 0
    val minLen = minOf(before.length, after.length)
    while (prefixLen < minLen && before[prefixLen] == after[prefixLen]) {
        prefixLen++
    }

    var suffixLen = 0
    while (
        suffixLen < before.length - prefixLen &&
        suffixLen < after.length - prefixLen &&
        before[before.length - 1 - suffixLen] == after[after.length - 1 - suffixLen]
    ) {
        suffixLen++
    }

    return MinimalDocumentEdit(
        start = prefixLen,
        end = before.length - suffixLen,
        replacement = after.substring(prefixLen, after.length - suffixLen),
    )
}

/**
 * Keep a caret that sits outside `[start, end)` on the same character.
 * A caret before [start] is unchanged. A caret at or after [end] shifts by the
 * replacement's length delta, so a taller `agent:recap` above the operator
 * cannot pull the caret up into the recap. A caret inside the span is not
 * outside it; it stays at [start].
 */
internal fun mapOffsetThroughReplacement(
    offset: Int,
    start: Int,
    end: Int,
    replacementLength: Int,
): Int {
    val deleted = (end - start).coerceAtLeast(0)
    val delta = replacementLength - deleted
    return when {
        offset < start -> offset
        offset >= end -> offset + delta
        else -> start
    }
}

/**
 * Which unchanged text keeps its screen position after a replacement.
 * A caret already on screen and outside the span wins. Otherwise the unchanged
 * text at the top of the viewport, then the bottom. A point inside the span is
 * not an anchor: following it would scroll to the start of a recap the viewport
 * merely contained.
 */
internal enum class OperatorViewportAnchor {
    Caret,
    TopLeft,
    Bottom,
    Unchanged,
}

internal fun operatorViewportAnchor(
    caretOffset: Int,
    caretInViewport: Boolean,
    topLeftOffset: Int,
    bottomOffset: Int,
    editStart: Int,
    editEnd: Int,
): OperatorViewportAnchor = operatorViewportAnchor(
    caretOffset,
    caretInViewport,
    topLeftOffset,
    bottomOffset,
) { offset -> offset < editStart || offset >= editEnd }

internal fun operatorViewportAnchor(
    caretOffset: Int,
    caretInViewport: Boolean,
    topLeftOffset: Int,
    bottomOffset: Int,
    outside: (Int) -> Boolean,
): OperatorViewportAnchor {
    return when {
        caretInViewport && outside(caretOffset) -> OperatorViewportAnchor.Caret
        outside(topLeftOffset) -> OperatorViewportAnchor.TopLeft
        outside(bottomOffset) -> OperatorViewportAnchor.Bottom
        else -> OperatorViewportAnchor.Unchanged
    }
}

/** Scroll offset that keeps an anchor's document Y at the same screen position. */
internal fun mapScrollByAnchorDelta(oldScroll: Int, oldY: Int, newY: Int): Int =
    (oldScroll + (newY - oldY)).coerceAtLeast(0)

/**
 * One changed region inside a document that also changed somewhere else.
 * [start, end) is the replaced slice of the text from before the write.
 */
internal data class DocumentHunk(
    val start: Int,
    val end: Int,
    val replacement: String,
)

/**
 * Regions of [before] that differ from [after].
 *
 * An `agent:active` update and a later prompt-prefix repair land in one write.
 * One prefix/suffix span treats the caret between them as inside the edit and
 * snaps it to the first change. Each region maps on its own. A caret inside one
 * region still uses [mapOffsetThroughReplacement]'s single-span rule. The
 * document text is still applied as one [minimalDocumentEditUtil] replacement
 * unless the caller applies [remoteEditorApplyHunksUtil] as separate slices.
 */
internal fun documentChangeHunksUtil(before: String, after: String): List<DocumentHunk> {
    if (before == after) return emptyList()
    val beforeLines = lineSpans(before)
    val afterLines = lineSpans(after)
    val matches = patienceLineMatches(before, after, beforeLines, afterLines)
    val raw = mutableListOf<DocumentHunk>()
    var beforeCursor = 0
    var afterCursor = 0
    for (match in matches) {
        raw.addAll(
            lineGapHunks(
                before,
                after,
                beforeLines,
                beforeCursor,
                match.beforeStart,
                afterLines,
                afterCursor,
                match.afterStart,
            ),
        )
        beforeCursor = match.beforeEnd
        afterCursor = match.afterEnd
    }
    raw.addAll(
        lineGapHunks(
            before,
            after,
            beforeLines,
            beforeCursor,
            beforeLines.size,
            afterLines,
            afterCursor,
            afterLines.size,
        ),
    )
    val tightened = tightenDocumentHunks(before, raw)
    if (tightened.isNotEmpty() && applyDocumentHunks(before, tightened) == after) {
        return tightened
    }
    val single = minimalDocumentEditUtil(before, after) ?: return emptyList()
    return listOf(DocumentHunk(single.start, single.end, single.replacement))
}

/** Apply [hunks] to [before]. A malformed list does not reconstruct [before]. */
internal fun applyDocumentHunks(before: String, hunks: List<DocumentHunk>): String {
    val out = StringBuilder(before.length)
    var cursor = 0
    for (hunk in hunks) {
        if (hunk.start < cursor || hunk.end < hunk.start || hunk.end > before.length) {
            return before + "\u0000"
        }
        out.append(before, cursor, hunk.start)
        out.append(hunk.replacement)
        cursor = hunk.end
    }
    out.append(before, cursor, before.length)
    return out.toString()
}

/**
 * Map [offset] through [hunks] that are already character-tight.
 * A caret before a hunk is unchanged by it. A caret at or after a hunk shifts
 * by that hunk's length delta. A caret inside a hunk stays at that hunk's start.
 */
internal fun mapOffsetThroughReplacement(offset: Int, hunks: List<DocumentHunk>): Int {
    var shift = 0
    for (hunk in hunks) {
        if (offset < hunk.start) return offset + shift
        val deleted = (hunk.end - hunk.start).coerceAtLeast(0)
        if (offset >= hunk.end) {
            shift += hunk.replacement.length - deleted
            continue
        }
        return hunk.start + shift
    }
    return offset + shift
}

/** True when [offset] is outside every changed region, including a pure insertion point. */
internal fun offsetOutsideDocumentHunks(offset: Int, hunks: List<DocumentHunk>): Boolean {
    for (hunk in hunks) {
        if (offset < hunk.start) return true
        if (offset < hunk.end) return false
    }
    return true
}

private data class LineSpan(val start: Int, val endExclusive: Int)

private data class LineMatchRange(
    val beforeStart: Int,
    val beforeEnd: Int,
    val afterStart: Int,
    val afterEnd: Int,
)

private const val LINE_DIFF_SIDE_LIMIT = 600
private const val LINE_DIFF_CELL_LIMIT = 250_000L

private fun lineSpans(text: String): List<LineSpan> {
    if (text.isEmpty()) return emptyList()
    val spans = mutableListOf<LineSpan>()
    var start = 0
    while (start < text.length) {
        val newline = text.indexOf('\n', start)
        val end = if (newline < 0) text.length else newline + 1
        spans.add(LineSpan(start, end))
        start = end
    }
    return spans
}

private fun lineEquals(before: String, beforeLine: LineSpan, after: String, afterLine: LineSpan): Boolean {
    val length = beforeLine.endExclusive - beforeLine.start
    if (length != afterLine.endExclusive - afterLine.start) return false
    return before.regionMatches(beforeLine.start, after, afterLine.start, length)
}

private fun patienceLineMatches(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    afterLines: List<LineSpan>,
): List<LineMatchRange> {
    val anchors = patienceAnchors(before, after, beforeLines, afterLines)
    if (anchors.isEmpty()) return emptyList()
    return expandLineAnchors(before, after, beforeLines, afterLines, anchors)
}

private fun patienceAnchors(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    afterLines: List<LineSpan>,
): List<Pair<Int, Int>> {
    val beforeUnique = uniqueLineIndexes(before, beforeLines)
    val afterUnique = uniqueLineIndexes(after, afterLines)
    val pairs = mutableListOf<Pair<Int, Int>>()
    for ((text, beforeIndex) in beforeUnique) {
        val afterIndex = afterUnique[text] ?: continue
        pairs.add(beforeIndex to afterIndex)
    }
    if (pairs.isEmpty()) return emptyList()
    pairs.sortBy { it.first }
    return longestIncreasingAfterIndex(pairs)
}

private fun uniqueLineIndexes(text: String, lines: List<LineSpan>): Map<String, Int> {
    val counts = mutableMapOf<String, Int>()
    val texts = mutableListOf<String>()
    for (line in lines) {
        val value = text.substring(line.start, line.endExclusive)
        texts.add(value)
        counts[value] = (counts[value] ?: 0) + 1
    }
    val unique = mutableMapOf<String, Int>()
    texts.forEachIndexed { index, value ->
        if (counts[value] == 1) unique[value] = index
    }
    return unique
}

private fun longestIncreasingAfterIndex(pairs: List<Pair<Int, Int>>): List<Pair<Int, Int>> {
    val count = pairs.size
    val tails = IntArray(count)
    val predecessors = IntArray(count) { -1 }
    var length = 0
    for (index in pairs.indices) {
        val afterIndex = pairs[index].second
        var low = 0
        var high = length
        while (low < high) {
            val mid = (low + high) ushr 1
            if (pairs[tails[mid]].second < afterIndex) low = mid + 1 else high = mid
        }
        predecessors[index] = if (low == 0) -1 else tails[low - 1]
        tails[low] = index
        if (low == length) length++
    }
    val chosen = mutableListOf<Pair<Int, Int>>()
    var cursor = if (length == 0) -1 else tails[length - 1]
    while (cursor >= 0) {
        chosen.add(pairs[cursor])
        cursor = predecessors[cursor]
    }
    chosen.reverse()
    return chosen
}

private fun expandLineAnchors(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    afterLines: List<LineSpan>,
    anchors: List<Pair<Int, Int>>,
): List<LineMatchRange> {
    val ranges = anchors.map { (beforeIndex, afterIndex) ->
        intArrayOf(beforeIndex, beforeIndex + 1, afterIndex, afterIndex + 1)
    }
    for (index in ranges.indices) {
        val range = ranges[index]
        val previousBeforeEnd = if (index == 0) 0 else ranges[index - 1][1]
        val previousAfterEnd = if (index == 0) 0 else ranges[index - 1][3]
        while (
            range[0] > previousBeforeEnd &&
            range[2] > previousAfterEnd &&
            lineEquals(before, beforeLines[range[0] - 1], after, afterLines[range[2] - 1])
        ) {
            range[0]--
            range[2]--
        }
        val nextBeforeStart = if (index + 1 < ranges.size) ranges[index + 1][0] else beforeLines.size
        val nextAfterStart = if (index + 1 < ranges.size) ranges[index + 1][2] else afterLines.size
        while (
            range[1] < nextBeforeStart &&
            range[3] < nextAfterStart &&
            lineEquals(before, beforeLines[range[1]], after, afterLines[range[3]])
        ) {
            range[1]++
            range[3]++
        }
    }
    return ranges.map { LineMatchRange(it[0], it[1], it[2], it[3]) }
}

private fun lineGapHunks(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    beforeFrom: Int,
    beforeTo: Int,
    afterLines: List<LineSpan>,
    afterFrom: Int,
    afterTo: Int,
): List<DocumentHunk> {
    if (beforeFrom == beforeTo && afterFrom == afterTo) return emptyList()
    val beforeCount = beforeTo - beforeFrom
    val afterCount = afterTo - afterFrom
    if (
        beforeCount <= LINE_DIFF_SIDE_LIMIT &&
        afterCount <= LINE_DIFF_SIDE_LIMIT &&
        beforeCount.toLong() * afterCount.toLong() <= LINE_DIFF_CELL_LIMIT
    ) {
        return lcsLineHunks(
            before,
            after,
            beforeLines,
            beforeFrom,
            beforeTo,
            afterLines,
            afterFrom,
            afterTo,
        )
    }
    return emitAlignedHunks(
        before,
        after,
        beforeLines,
        beforeFrom,
        beforeTo,
        afterLines,
        afterFrom,
        afterTo,
    )
}

private fun lcsLineHunks(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    beforeFrom: Int,
    beforeTo: Int,
    afterLines: List<LineSpan>,
    afterFrom: Int,
    afterTo: Int,
): List<DocumentHunk> {
    val beforeCount = beforeTo - beforeFrom
    val afterCount = afterTo - afterFrom
    val lcs = Array(beforeCount + 1) { IntArray(afterCount + 1) }
    for (beforeIndex in beforeCount - 1 downTo 0) {
        for (afterIndex in afterCount - 1 downTo 0) {
            lcs[beforeIndex][afterIndex] = if (
                lineEquals(
                    before,
                    beforeLines[beforeFrom + beforeIndex],
                    after,
                    afterLines[afterFrom + afterIndex],
                )
            ) {
                lcs[beforeIndex + 1][afterIndex + 1] + 1
            } else {
                maxOf(lcs[beforeIndex + 1][afterIndex], lcs[beforeIndex][afterIndex + 1])
            }
        }
    }
    val hunks = mutableListOf<DocumentHunk>()
    var beforeIndex = 0
    var afterIndex = 0
    var hunkBeforeStart = -1
    var hunkAfterStart = -1
    fun close(nextBefore: Int, nextAfter: Int) {
        if (hunkBeforeStart < 0) return
        hunks.addAll(
            emitAlignedHunks(
                before,
                after,
                beforeLines,
                beforeFrom + hunkBeforeStart,
                beforeFrom + nextBefore,
                afterLines,
                afterFrom + hunkAfterStart,
                afterFrom + nextAfter,
            ),
        )
        hunkBeforeStart = -1
    }
    while (beforeIndex < beforeCount && afterIndex < afterCount) {
        if (
            lineEquals(
                before,
                beforeLines[beforeFrom + beforeIndex],
                after,
                afterLines[afterFrom + afterIndex],
            )
        ) {
            close(beforeIndex, afterIndex)
            beforeIndex++
            afterIndex++
        } else if (lcs[beforeIndex + 1][afterIndex] >= lcs[beforeIndex][afterIndex + 1]) {
            if (hunkBeforeStart < 0) {
                hunkBeforeStart = beforeIndex
                hunkAfterStart = afterIndex
            }
            beforeIndex++
        } else {
            if (hunkBeforeStart < 0) {
                hunkBeforeStart = beforeIndex
                hunkAfterStart = afterIndex
            }
            afterIndex++
        }
    }
    if (beforeIndex < beforeCount || afterIndex < afterCount) {
        if (hunkBeforeStart < 0) {
            hunkBeforeStart = beforeIndex
            hunkAfterStart = afterIndex
        }
        close(beforeCount, afterCount)
    } else {
        close(beforeIndex, afterIndex)
    }
    return hunks
}

private fun emitAlignedHunks(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    beforeFrom: Int,
    beforeTo: Int,
    afterLines: List<LineSpan>,
    afterFrom: Int,
    afterTo: Int,
): List<DocumentHunk> {
    val beforeCount = beforeTo - beforeFrom
    val afterCount = afterTo - afterFrom
    if (beforeCount > 1 && beforeCount == afterCount) {
        val hunks = mutableListOf<DocumentHunk>()
        for (step in 0 until beforeCount) {
            val hunk = regionDocumentHunk(
                before,
                after,
                beforeLines,
                beforeFrom + step,
                beforeFrom + step + 1,
                afterLines,
                afterFrom + step,
                afterFrom + step + 1,
            )
            if (hunk != null) hunks.add(hunk)
        }
        return hunks
    }
    val hunk = regionDocumentHunk(
        before,
        after,
        beforeLines,
        beforeFrom,
        beforeTo,
        afterLines,
        afterFrom,
        afterTo,
    )
    return if (hunk == null) emptyList() else listOf(hunk)
}

private fun regionDocumentHunk(
    before: String,
    after: String,
    beforeLines: List<LineSpan>,
    beforeFrom: Int,
    beforeTo: Int,
    afterLines: List<LineSpan>,
    afterFrom: Int,
    afterTo: Int,
): DocumentHunk? {
    val start = boundedLineOffset(before.length, beforeLines, beforeFrom)
    val end = boundedLineOffset(before.length, beforeLines, beforeTo)
    val replacementStart = boundedLineOffset(after.length, afterLines, afterFrom)
    val replacementEnd = boundedLineOffset(after.length, afterLines, afterTo)
    if (start == end && replacementStart == replacementEnd) return null
    if (start > end || replacementStart > replacementEnd) return null
    return DocumentHunk(start, end, after.substring(replacementStart, replacementEnd))
}

private fun boundedLineOffset(textLength: Int, lines: List<LineSpan>, index: Int): Int {
    if (lines.isEmpty()) return if (index <= 0) 0 else textLength
    if (index <= 0) return lines.first().start
    if (index >= lines.size) return lines.last().endExclusive
    return lines[index].start
}

private fun tightenDocumentHunks(before: String, hunks: List<DocumentHunk>): List<DocumentHunk> {
    val tight = mutableListOf<DocumentHunk>()
    for (hunk in hunks) {
        if (hunk.start < 0 || hunk.end < hunk.start || hunk.end > before.length) return emptyList()
        val inner = minimalDocumentEditUtil(before.substring(hunk.start, hunk.end), hunk.replacement) ?: continue
        tight.add(
            DocumentHunk(
                start = hunk.start + inner.start,
                end = hunk.start + inner.end,
                replacement = inner.replacement,
            ),
        )
    }
    return tight
}

private data class OperatorCaretOffsets(
    val caret: Int,
    val selectionStart: Int,
    val selectionEnd: Int,
)

private data class OperatorEditorViewState(
    val editor: Editor,
    val carets: List<OperatorCaretOffsets>,
    val horizontalScrollOffset: Int,
    val verticalScrollOffset: Int,
    val primaryCaretOffset: Int,
    val primaryCaretY: Int,
    val caretInViewport: Boolean,
    val topLeftOffset: Int,
    val topLeftY: Int,
    val bottomOffset: Int,
    val bottomY: Int,
)

private data class OperatorViewScroll(
    val editor: Editor,
    val horizontal: Int,
    val vertical: Int,
)

/**
 * A later platform scroll-to-caret (command finish, or [CaretModel.setCaretsAndSelections])
 * must not beat the viewport restored for this document. A newer write wins.
 */
private val operatorViewRestoreGenerations =
    java.util.Collections.synchronizedMap(WeakHashMap<Document, AtomicInteger>())

private val operatorViewLog =
    com.intellij.openapi.diagnostic.Logger.getInstance(PatchWatcher::class.java)

/**
 * Respond, finalize, queue consume, status, refresh, reposition, and CRDT
 * projection all mutate through this helper. Separated edits, including an
 * `agent:active` update beside a later prompt prefix, map as separate regions.
 * The caret stays on the same character outside each region, and the viewport
 * stays on that text's visual Y even when the viewport also contains a region.
 * Restoring carets does not publish the system selection or request focus.
 */
internal fun <T> preserveOperatorEditorViewStateUtil(
    project: Project,
    document: Document,
    mutation: () -> T,
): T = preserveOperatorEditorViewStateUtil(project, document, null, mutation)

internal fun <T> preserveOperatorEditorViewStateUtil(
    project: Project,
    document: Document,
    preparedHunks: List<DocumentHunk>?,
    mutation: () -> T,
): T {
    check(SwingUtilities.isEventDispatchThread()) {
        "operator editor view state must be preserved on the IDEA event-dispatch thread"
    }
    // A million-character session document must not copy or diff the whole
    // buffer on the EDT. Callers that already diffed off the EDT pass those
    // hunks and skip both copies; the caret and viewport restore is the same.
    if (document.textLength >= LARGE_EDITOR_VIEW_CHARS && preparedHunks != null) {
        return preserveLargePreparedOperatorEditorView(project, document, preparedHunks, mutation)
    }
    val before = document.text
    val states = snapshotOperatorEditorViews(project, document)
    return try {
        mutation()
    } finally {
        val after = try {
            document.text
        } catch (e: RuntimeException) {
            operatorViewLog.warn("[patch-watcher] Failed to read document while restoring operator view", e)
            before
        }
        restoreOperatorEditorViews(document, states, documentChangeHunksUtil(before, after))
    }
}

/**
 * Carets, selections, scroll, and the on-screen anchors of every editor of
 * [document]. Every measured offset is inside the visible area, so this reads
 * layout the editor already painted.
 */
private fun snapshotOperatorEditorViews(project: Project, document: Document): List<OperatorEditorViewState> =
    EditorFactory.getInstance().getEditors(document, project).mapNotNull { editor ->
        try {
            val scrolling = editor.scrollingModel
            val visible = scrolling.visibleArea
            val primary = editor.caretModel.primaryCaret
            val caretY = editor.visualLineToY(primary.visualPosition.line)
            val textLengthBefore = document.textLength
            val topLeftOffset = editor.logicalPositionToOffset(
                editor.xyToLogicalPosition(Point(visible.x, visible.y)),
            ).coerceIn(0, textLengthBefore)
            val bottomEdge = visible.y + (visible.height - 1).coerceAtLeast(0)
            val bottomOffset = editor.logicalPositionToOffset(
                editor.xyToLogicalPosition(Point(visible.x, bottomEdge)),
            ).coerceIn(0, textLengthBefore)
            OperatorEditorViewState(
                editor = editor,
                carets = editor.caretModel.allCarets.map { caret ->
                    OperatorCaretOffsets(
                        caret = caret.offset,
                        selectionStart = caret.selectionStart,
                        selectionEnd = caret.selectionEnd,
                    )
                },
                horizontalScrollOffset = scrolling.horizontalScrollOffset,
                verticalScrollOffset = scrolling.verticalScrollOffset,
                primaryCaretOffset = primary.offset,
                primaryCaretY = caretY,
                caretInViewport = visible.height <= 0 ||
                    (caretY + editor.lineHeight > visible.y && caretY < visible.y + visible.height),
                topLeftOffset = topLeftOffset,
                topLeftY = editor.offsetToXY(topLeftOffset).y,
                bottomOffset = bottomOffset,
                bottomY = editor.offsetToXY(bottomOffset).y,
            )
        } catch (e: RuntimeException) {
            operatorViewLog.warn("[patch-watcher] Failed to snapshot operator editor view", e)
            null
        }
    }

/**
 * Put each caret back on its character through [hunks], then scroll so the
 * operator's anchor text keeps its screen Y. An edit above the viewport that
 * grows or shrinks (an `agent:status` or `agent:recap` rewrite) therefore does
 * not move the text, or the caret, the operator is looking at.
 */
private fun restoreOperatorEditorViews(
    document: Document,
    states: List<OperatorEditorViewState>,
    hunks: List<DocumentHunk>,
) {
    val textLength = document.textLength
    val generation = operatorViewRestoreGenerations
        .computeIfAbsent(document) { AtomicInteger() }
        .incrementAndGet()
    val restorations = mutableListOf<OperatorViewScroll>()
    states.forEach { state ->
        if (!state.editor.isDisposed) {
            try {
                val carets = state.carets.map { caret ->
                    OperatorCaretOffsets(
                        caret = mapOffsetThroughReplacement(caret.caret, hunks),
                        selectionStart = mapOffsetThroughReplacement(caret.selectionStart, hunks),
                        selectionEnd = mapOffsetThroughReplacement(caret.selectionEnd, hunks),
                    )
                }.map { caret ->
                    OperatorCaretOffsets(
                        caret = caret.caret.coerceIn(0, textLength),
                        selectionStart = caret.selectionStart.coerceIn(0, textLength),
                        selectionEnd = caret.selectionEnd.coerceIn(0, textLength),
                    )
                }
                // Stop an animated scroll before the caret move. setCaretsAndSelections
                // does not itself scroll; the pixels below are the whole restore.
                state.editor.scrollingModel.disableAnimation()
                if (carets.isNotEmpty()) {
                    // false: do not publish the system selection. That call
                    // takes X11 primary selection and can pull keyboard focus.
                    state.editor.caretModel.setCaretsAndSelections(
                        carets.map { caret ->
                            CaretState(
                                state.editor.offsetToLogicalPosition(caret.caret),
                                state.editor.offsetToLogicalPosition(caret.selectionStart),
                                state.editor.offsetToLogicalPosition(caret.selectionEnd),
                            )
                        },
                        false,
                    )
                }
                val horizontal = state.horizontalScrollOffset
                // Measure the anchor after the caret restore. reloadFromDisk may
                // have cleared the scrollbar; the target is the pre-edit scroll
                // plus the anchor's visual-Y delta, not the post-edit scrollbar.
                val vertical = if (hunks.isEmpty()) {
                    state.verticalScrollOffset.coerceAtLeast(0)
                } else {
                    val anchor = operatorViewportAnchor(
                        caretOffset = state.primaryCaretOffset,
                        caretInViewport = state.caretInViewport,
                        topLeftOffset = state.topLeftOffset,
                        bottomOffset = state.bottomOffset,
                    ) { offset -> offsetOutsideDocumentHunks(offset, hunks) }
                    val (oldY, newY) = when (anchor) {
                        OperatorViewportAnchor.Caret -> {
                            val line = state.editor.caretModel.primaryCaret.visualPosition.line
                            state.primaryCaretY to state.editor.visualLineToY(line)
                        }
                        OperatorViewportAnchor.TopLeft -> {
                            val mapped = mapOffsetThroughReplacement(state.topLeftOffset, hunks)
                                .coerceIn(0, textLength)
                            state.topLeftY to state.editor.offsetToXY(mapped).y
                        }
                        OperatorViewportAnchor.Bottom -> {
                            val mapped = mapOffsetThroughReplacement(state.bottomOffset, hunks)
                                .coerceIn(0, textLength)
                            state.bottomY to state.editor.offsetToXY(mapped).y
                        }
                        OperatorViewportAnchor.Unchanged ->
                            state.verticalScrollOffset to state.verticalScrollOffset
                    }
                    mapScrollByAnchorDelta(state.verticalScrollOffset, oldY, newY)
                }
                state.editor.scrollingModel.scrollHorizontally(horizontal)
                state.editor.scrollingModel.scrollVertically(vertical)
                restorations.add(OperatorViewScroll(state.editor, horizontal, vertical))
            } catch (e: RuntimeException) {
                operatorViewLog.warn("[patch-watcher] Failed to restore operator editor view state", e)
            }
        }
    }
    reapplyOperatorViewportLater(document, generation, restorations)
}

/** A platform scroll-to-caret queued by the command finish must not win over [restorations]. */
private fun reapplyOperatorViewportLater(
    document: Document,
    generation: Int,
    restorations: List<OperatorViewScroll>,
) {
    if (restorations.isEmpty()) return
    GenerationWork.invokeLater {
        if (operatorViewRestoreGenerations[document]?.get() != generation) return@invokeLater
        restorations.forEach { restoration ->
            if (!restoration.editor.isDisposed) {
                try {
                    restoration.editor.scrollingModel.disableAnimation()
                    restoration.editor.scrollingModel.scrollHorizontally(restoration.horizontal)
                    restoration.editor.scrollingModel.scrollVertically(restoration.vertical)
                } catch (e: RuntimeException) {
                    operatorViewLog.warn("[patch-watcher] Failed to reapply operator viewport", e)
                }
            }
        }
    }
}

internal fun applyMinimalDocumentEditUtil(
    document: Document,
    before: String,
    after: String,
): Boolean {
    val edit = minimalDocumentEditUtil(before, after) ?: return false
    document.replaceString(edit.start, edit.end, edit.replacement)
    return document.text == after
}

/**
 * Above this size, measuring visual Y for a caret restore lays out the whole
 * editor on the EDT. Session documents of this size are the ones whose remote
 * CRDT applies were stalling typing.
 */
internal data class DocumentTextSnapshot(val text: String, val stamp: Long)

/**
 * Copy a document on a worker. The EDT must not resolve session text: a large
 * exchange body makes the copy itself stall typing.
 */
internal fun readDocumentSnapshotOffEdt(document: Document): DocumentTextSnapshot? {
    check(!SwingUtilities.isEventDispatchThread()) {
        "document text resolution must not run on the IDEA event-dispatch thread"
    }
    val read = { DocumentTextSnapshot(document.text, document.modificationStamp) }
    val application = ApplicationManager.getApplication()
    if (application.isReadAccessAllowed) return read()
    val applicationEx = application as? ApplicationEx ?: return null
    val snapshot = AtomicReference<DocumentTextSnapshot?>()
    return if (applicationEx.tryRunReadAction { snapshot.set(read()) }) snapshot.get() else null
}

/** Read virtual-file bytes off the EDT. A miss returns null instead of blocking. */
internal fun readVirtualFileTextOffEdt(file: VirtualFile): String? {
    check(!SwingUtilities.isEventDispatchThread()) {
        "document text resolution must not run on the IDEA event-dispatch thread"
    }
    val read = {
        try {
            String(file.contentsToByteArray(), file.charset)
        } catch (_: Exception) {
            null
        }
    }
    val application = ApplicationManager.getApplication()
    if (application.isReadAccessAllowed) return read()
    val applicationEx = application as? ApplicationEx ?: return null
    val text = AtomicReference<String?>()
    return if (applicationEx.tryRunReadAction { text.set(read()) }) text.get() else null
}

internal const val LARGE_EDITOR_VIEW_CHARS = 200_000

/**
 * The largest span, per side, that is applied and caret-mapped as its own
 * regions without line anchoring. Larger spans are split so a change at each
 * end of a long document is not applied as one replacement of everything in
 * between. A span this small is still split into its changed regions
 * ([refineSmallSpanHunksUtil]): one span is not caret-safe when unchanged text,
 * and the operator's caret on it, sits between two changes.
 */
internal const val REMOTE_APPLY_SINGLE_HUNK_CHARS = 8_192

internal fun remoteEditorApplyHunksUtil(before: String, after: String): List<DocumentHunk> {
    val minimal = slidePureEditToLineStartUtil(
        before,
        minimalDocumentEditUtil(before, after) ?: return emptyList(),
    )
    val deleted = minimal.end - minimal.start
    if (
        deleted <= REMOTE_APPLY_SINGLE_HUNK_CHARS &&
        minimal.replacement.length <= REMOTE_APPLY_SINGLE_HUNK_CHARS
    ) {
        return refineSmallSpanHunksUtil(before, minimal)
    }
    // A multi-megabyte session must not index every line into a new String.
    // That copy, then one replaceString of the collapsed span, is what makes
    // IntelliJ reformat every blockquote and rebuild every range marker.
    if (before.length >= LARGE_EDITOR_VIEW_CHARS || after.length >= LARGE_EDITOR_VIEW_CHARS) {
        return largeDocumentIncrementalHunksUtil(before, minimal)
    }
    val split = documentChangeHunksUtil(before, after)
    if (split.isNotEmpty() && applyDocumentHunks(before, split) == after) return split
    return listOf(DocumentHunk(minimal.start, minimal.end, minimal.replacement))
}

/**
 * Caret hijack on a backlog write: the same pure insertion or deletion moved to the start of
 * its line, when the text allows it.
 *
 * The prefix-first [minimalDocumentEditUtil] puts a whole-row insertion after every character
 * the new row shares with the row below it. A backlog mirror row
 * `- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-6] …` inserted above
 * `- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534] …` starts 50 characters into the lower
 * row. A caret in those characters was before the hunk, kept its absolute offset, and ended up
 * on the agent's row. A removed row with a shared prefix pulled the caret to the end of the
 * prefix the same way. Sliding the edit to the line start produces the same text, and every
 * character of the row below is then at or after the edit, so [mapOffsetThroughReplacement]
 * keeps the caret on it.
 *
 * A slide is used only when it reaches a line start. The scan covers at most one line, and
 * an insertion is rotated with index arithmetic, never one string per step.
 */
internal fun slidePureEditToLineStartUtil(before: String, edit: MinimalDocumentEdit): MinimalDocumentEdit {
    fun lineStart(offset: Int) = offset == 0 || before[offset - 1] == '\n'
    if (lineStart(edit.start)) return edit
    val inserted = edit.replacement
    if (edit.start == edit.end) {
        if (inserted.isEmpty()) return edit
        var steps = 0
        while (steps < inserted.length) {
            val offset = edit.start - steps
            if (lineStart(offset)) break
            if (before[offset - 1] != inserted[inserted.length - 1 - steps]) return edit
            steps++
        }
        val start = edit.start - steps
        if (!lineStart(start)) return edit
        return MinimalDocumentEdit(
            start = start,
            end = start,
            replacement = before.substring(start, edit.start) + inserted.substring(0, inserted.length - steps),
        )
    }
    if (inserted.isNotEmpty()) return edit
    var start = edit.start
    var end = edit.end
    while (!lineStart(start)) {
        if (before[start - 1] != before[end - 1]) return edit
        start--
        end--
    }
    return MinimalDocumentEdit(start = start, end = end, replacement = "")
}

/** Line-hash anchors stay off the hot path once a span has more lines than this. */
private const val LARGE_SPAN_LINE_CAP = 40_000

/**
 * Changed regions inside [edit], each at most [REMOTE_APPLY_SINGLE_HUNK_CHARS].
 * Line identity is a hash plus [String.regionMatches], never a per-line copy.
 * A span that is too large to anchor is split into bounded slices that still
 * reconstruct the replacement when applied from the end.
 */
internal fun largeDocumentIncrementalHunksUtil(
    before: String,
    edit: MinimalDocumentEdit,
): List<DocumentHunk> {
    val replacement = edit.replacement
    val oldStarts = lineStartsIn(before, edit.start, edit.end)
    val newStarts = lineStartsIn(replacement, 0, replacement.length)
    if (
        oldStarts.size > LARGE_SPAN_LINE_CAP ||
        newStarts.size > LARGE_SPAN_LINE_CAP ||
        (oldStarts.isEmpty() && newStarts.isEmpty())
    ) {
        return splitOversizedSpanHunksUtil(edit, REMOTE_APPLY_SINGLE_HUNK_CHARS)
    }
    val anchors = verifiedLineAnchors(before, edit.end, oldStarts, replacement, newStarts)
    if (anchors.isEmpty()) {
        return splitOversizedSpanHunksUtil(edit, REMOTE_APPLY_SINGLE_HUNK_CHARS)
    }
    val expanded = expandVerifiedLineAnchors(before, edit.end, oldStarts, replacement, newStarts, anchors)
    val hunks = ArrayList<DocumentHunk>()
    var oldLine = 0
    var newLine = 0
    for (range in expanded) {
        appendSpanHunks(
            hunks,
            before,
            edit.start,
            oldStarts,
            oldLine,
            range[0],
            edit.end,
            replacement,
            newStarts,
            newLine,
            range[2],
        )
        oldLine = range[1]
        newLine = range[3]
    }
    appendSpanHunks(
        hunks,
        before,
        edit.start,
        oldStarts,
        oldLine,
        oldStarts.size,
        edit.end,
        replacement,
        newStarts,
        newLine,
        newStarts.size,
    )
    return hunks
}

/**
 * Caret hijack: the changed regions of [edit], a span of [before] of at most
 * [REMOTE_APPLY_SINGLE_HUNK_CHARS] per side, as absolute hunks. A queue claim
 * that rewrites a row above the operator and adds a row below them is one
 * prefix/suffix span; as one hunk, [mapOffsetThroughReplacement] moved the
 * caret between them to the span start. Diffing only the span keeps this
 * proportional to the change, never to the document. When the split does not
 * reconstruct the replacement, the span stays one hunk.
 */
internal fun refineSmallSpanHunksUtil(before: String, edit: MinimalDocumentEdit): List<DocumentHunk> {
    if (edit.start == edit.end || edit.replacement.isEmpty()) {
        return listOf(DocumentHunk(edit.start, edit.end, edit.replacement))
    }
    val old = before.substring(edit.start, edit.end)
    val split = documentChangeHunksUtil(old, edit.replacement)
    if (split.size <= 1 || applyDocumentHunks(old, split) != edit.replacement) {
        return listOf(DocumentHunk(edit.start, edit.end, edit.replacement))
    }
    return split.map { DocumentHunk(edit.start + it.start, edit.start + it.end, it.replacement) }
}

internal fun splitOversizedSpanHunksUtil(edit: MinimalDocumentEdit, maxChars: Int): List<DocumentHunk> {
    val limit = maxChars.coerceAtLeast(1)
    val oldLen = (edit.end - edit.start).coerceAtLeast(0)
    val newText = edit.replacement
    if (oldLen == 0 && newText.isEmpty()) return emptyList()
    val hunks = ArrayList<DocumentHunk>()
    var oldOff = 0
    var newOff = 0
    while (oldOff < oldLen || newOff < newText.length) {
        val takeOld = minOf(limit, oldLen - oldOff).coerceAtLeast(0)
        val takeNew = minOf(limit, newText.length - newOff).coerceAtLeast(0)
        if (takeOld == 0 && takeNew == 0) break
        hunks.add(
            DocumentHunk(
                start = edit.start + oldOff,
                end = edit.start + oldOff + takeOld,
                replacement = newText.substring(newOff, newOff + takeNew),
            ),
        )
        oldOff += takeOld
        newOff += takeNew
    }
    return hunks
}

private fun lineStartsIn(text: String, from: Int, to: Int): IntArray {
    if (from >= to) return IntArray(0)
    var count = 0
    var index = from
    while (index < to) {
        count++
        if (count > LARGE_SPAN_LINE_CAP) return IntArray(LARGE_SPAN_LINE_CAP + 1)
        val newline = text.indexOf('\n', index)
        index = if (newline < 0 || newline >= to) to else newline + 1
    }
    val starts = IntArray(count)
    var slot = 0
    index = from
    while (index < to) {
        starts[slot++] = index
        val newline = text.indexOf('\n', index)
        index = if (newline < 0 || newline >= to) to else newline + 1
    }
    return starts
}

private fun lineHash(text: String, start: Int, end: Int): Int {
    var hash = 1
    var index = start
    while (index < end) {
        hash = 31 * hash + text[index].code
        index++
    }
    return hash
}

private fun lineEndAt(starts: IntArray, line: Int, limit: Int): Int =
    if (line + 1 < starts.size) starts[line + 1] else limit

private fun linesMatch(
    before: String,
    oldStart: Int,
    oldEnd: Int,
    replacement: String,
    newStart: Int,
    newEnd: Int,
): Boolean {
    val length = oldEnd - oldStart
    return length == newEnd - newStart && before.regionMatches(oldStart, replacement, newStart, length)
}

/** Unique lines present once on each side, in increasing old-line order, verified by text. */
private fun verifiedLineAnchors(
    before: String,
    oldLimit: Int,
    oldStarts: IntArray,
    replacement: String,
    newStarts: IntArray,
): List<Pair<Int, Int>> {
    if (oldStarts.isEmpty() || newStarts.isEmpty()) return emptyList()
    val oldHashes = IntArray(oldStarts.size)
    val newHashes = IntArray(newStarts.size)
    val oldCount = HashMap<Int, Int>(oldStarts.size * 2)
    val newCount = HashMap<Int, Int>(newStarts.size * 2)
    for (line in oldStarts.indices) {
        val hash = lineHash(before, oldStarts[line], lineEndAt(oldStarts, line, oldLimit))
        oldHashes[line] = hash
        oldCount[hash] = (oldCount[hash] ?: 0) + 1
    }
    for (line in newStarts.indices) {
        val hash = lineHash(replacement, newStarts[line], lineEndAt(newStarts, line, replacement.length))
        newHashes[line] = hash
        newCount[hash] = (newCount[hash] ?: 0) + 1
    }
    val newUnique = HashMap<Int, Int>()
    for (line in newStarts.indices) {
        val hash = newHashes[line]
        if (newCount[hash] == 1) newUnique[hash] = line
    }
    val pairs = ArrayList<Pair<Int, Int>>()
    for (line in oldStarts.indices) {
        val hash = oldHashes[line]
        if (oldCount[hash] != 1) continue
        val other = newUnique[hash] ?: continue
        if (
            !linesMatch(
                before,
                oldStarts[line],
                lineEndAt(oldStarts, line, oldLimit),
                replacement,
                newStarts[other],
                lineEndAt(newStarts, other, replacement.length),
            )
        ) {
            continue
        }
        pairs.add(line to other)
    }
    return longestIncreasingNewLine(pairs)
}

private fun longestIncreasingNewLine(pairs: List<Pair<Int, Int>>): List<Pair<Int, Int>> {
    if (pairs.isEmpty()) return emptyList()
    val tails = IntArray(pairs.size)
    val predecessors = IntArray(pairs.size) { -1 }
    var length = 0
    for (index in pairs.indices) {
        val after = pairs[index].second
        var low = 0
        var high = length
        while (low < high) {
            val mid = (low + high) ushr 1
            if (pairs[tails[mid]].second < after) low = mid + 1 else high = mid
        }
        predecessors[index] = if (low == 0) -1 else tails[low - 1]
        tails[low] = index
        if (low == length) length++
    }
    val chosen = ArrayList<Pair<Int, Int>>(length)
    var cursor = if (length == 0) -1 else tails[length - 1]
    while (cursor >= 0) {
        chosen.add(pairs[cursor])
        cursor = predecessors[cursor]
    }
    chosen.reverse()
    return chosen
}

/** Each entry is oldStartLine, oldEndLine, newStartLine, newEndLine. */
private fun expandVerifiedLineAnchors(
    before: String,
    oldLimit: Int,
    oldStarts: IntArray,
    replacement: String,
    newStarts: IntArray,
    anchors: List<Pair<Int, Int>>,
): List<IntArray> {
    val ranges = anchors.map { (oldIndex, newIndex) ->
        intArrayOf(oldIndex, oldIndex + 1, newIndex, newIndex + 1)
    }
    for (index in ranges.indices) {
        val range = ranges[index]
        val previousOldEnd = if (index == 0) 0 else ranges[index - 1][1]
        val previousNewEnd = if (index == 0) 0 else ranges[index - 1][3]
        while (range[0] > previousOldEnd && range[2] > previousNewEnd) {
            val oldLine = range[0] - 1
            val newLine = range[2] - 1
            if (
                !linesMatch(
                    before,
                    oldStarts[oldLine],
                    lineEndAt(oldStarts, oldLine, oldLimit),
                    replacement,
                    newStarts[newLine],
                    lineEndAt(newStarts, newLine, replacement.length),
                )
            ) {
                break
            }
            range[0]--
            range[2]--
        }
        val nextOldStart = if (index + 1 < ranges.size) ranges[index + 1][0] else oldStarts.size
        val nextNewStart = if (index + 1 < ranges.size) ranges[index + 1][2] else newStarts.size
        while (range[1] < nextOldStart && range[3] < nextNewStart) {
            val oldLine = range[1]
            val newLine = range[3]
            if (
                !linesMatch(
                    before,
                    oldStarts[oldLine],
                    lineEndAt(oldStarts, oldLine, oldLimit),
                    replacement,
                    newStarts[newLine],
                    lineEndAt(newStarts, newLine, replacement.length),
                )
            ) {
                break
            }
            range[1]++
            range[3]++
        }
    }
    return ranges
}

private fun appendSpanHunks(
    hunks: MutableList<DocumentHunk>,
    before: String,
    oldBase: Int,
    oldStarts: IntArray,
    oldFromLine: Int,
    oldToLine: Int,
    oldLimit: Int,
    replacement: String,
    newStarts: IntArray,
    newFromLine: Int,
    newToLine: Int,
) {
    if (oldFromLine == oldToLine && newFromLine == newToLine) return
    val oldStart = if (oldFromLine >= oldStarts.size) oldLimit else oldStarts[oldFromLine]
    val oldEnd = if (oldToLine >= oldStarts.size) oldLimit else oldStarts[oldToLine]
    val newStart = if (newFromLine >= newStarts.size) replacement.length else newStarts[newFromLine]
    val newEnd = if (newToLine >= newStarts.size) replacement.length else newStarts[newToLine]
    if (oldStart == oldEnd && newStart == newEnd) return
    val gap = MinimalDocumentEdit(oldStart, oldEnd, replacement.substring(newStart, newEnd))
    // oldBase is the span origin; line starts inside `before` are already absolute.
    if (oldBase < 0) return
    val deleted = gap.end - gap.start
    if (deleted <= REMOTE_APPLY_SINGLE_HUNK_CHARS && gap.replacement.length <= REMOTE_APPLY_SINGLE_HUNK_CHARS) {
        // A gap between verified anchors can still hold unchanged lines that are
        // not unique (blank lines, a bare `- `), and the caret on one of them.
        hunks.addAll(refineSmallSpanHunksUtil(before, gap))
    } else {
        hunks.addAll(splitOversizedSpanHunksUtil(gap, REMOTE_APPLY_SINGLE_HUNK_CHARS))
    }
}

/** What the editor buffer already holds when a coalesced remote apply reaches the EDT. */
internal data class RemoteApplyVisibleMatch(val matchesExpected: Boolean, val matchesTarget: Boolean)

/**
 * `#keystrokeproportional`: compare the visible buffer against the expected
 * baseline and the remote target with at most one scan of [visible]. Both
 * comparisons ran on the EDT for every remote apply: two full passes over a
 * 1 MB `immutableCharSequence`. When the buffer is the expected baseline,
 * whether it is also the target is a property of the two strings alone
 * (`String.equals`, which rejects unequal lengths immediately).
 */
internal fun remoteApplyVisibleMatchUtil(
    expected: String,
    target: String,
    visible: CharSequence,
): RemoteApplyVisibleMatch {
    val matchesExpected = expected.contentEquals(visible)
    val matchesTarget = if (matchesExpected) expected == target else target.contentEquals(visible)
    return RemoteApplyVisibleMatch(matchesExpected, matchesTarget)
}

internal fun applyPreparedDocumentHunks(document: Document, hunks: List<DocumentHunk>) {
    for (hunk in hunks.asReversed()) {
        if (hunk.start == hunk.end && hunk.replacement.isEmpty()) continue
        document.replaceString(hunk.start, hunk.end, hunk.replacement)
    }
}

/**
 * Caret/scroll restore for a large document whose hunks were computed off the EDT.
 *
 * Skips [Document.getText] and [documentChangeHunksUtil]. The caret maps
 * through the prepared hunks, and the viewport keeps the operator's anchor text
 * at the same screen Y, exactly as the small-document path does. Restoring the
 * pre-edit scroll pixel instead moved the visible text, and the caret on it, by
 * the height an `agent:status` rewrite above the viewport gained or lost.
 * Only offsets inside the visible area are measured, so the snapshot reads
 * layout the editor already painted.
 */
private fun <T> preserveLargePreparedOperatorEditorView(
    project: Project,
    document: Document,
    preparedHunks: List<DocumentHunk>,
    mutation: () -> T,
): T {
    val states = snapshotOperatorEditorViews(project, document)
    return try {
        mutation()
    } finally {
        restoreOperatorEditorViews(document, states, preparedHunks)
    }
}

/**
 * Caret/scroll restore around a reload whose change is not known before it
 * runs: `VirtualFile.refresh` or `FileDocumentManager.reloadFromDisk` on a
 * clean buffer whose disk text may differ.
 *
 * Below [LARGE_EDITOR_VIEW_CHARS] this is [preserveOperatorEditorViewStateUtil],
 * which diffs the text before and after. A large document must not copy or diff
 * the buffer on the EDT, and passing empty hunks would put each caret back at
 * its pre-reload absolute offset, so the caret would land N characters off when
 * the reload changed text before it. Each caret and selection is tracked by a
 * [RangeMarker] instead: the document moves the markers with the change, at
 * O(carets) cost. When a marker does not survive (the reload replaced the text
 * around it) that editor's carets are left where the platform's caret model put
 * them, never forced to a stale offset. The viewport keeps the on-screen caret,
 * or else the text at its top-left, at the same screen Y through another marker.
 */
internal fun <T> preserveOperatorEditorViewStateAcrossReloadUtil(
    project: Project,
    document: Document,
    mutation: () -> T,
): T {
    check(SwingUtilities.isEventDispatchThread()) {
        "operator editor view state must be preserved on the IDEA event-dispatch thread"
    }
    if (document.textLength < LARGE_EDITOR_VIEW_CHARS) {
        return preserveOperatorEditorViewStateUtil(project, document, null, mutation)
    }
    val states = EditorFactory.getInstance().getEditors(document, project).mapNotNull { editor ->
        try {
            val scrolling = editor.scrollingModel
            val anchorOffset = reloadViewportAnchorOffset(editor, document.textLength)
            OperatorReloadViewState(
                editor = editor,
                // A reload replaces the whole text. Only a marker that survives an
                // external change is translated through the line diff and kept.
                anchor = (document as? com.intellij.openapi.editor.ex.DocumentEx)
                    ?.createRangeMarker(anchorOffset, anchorOffset, true)
                    ?: document.createRangeMarker(anchorOffset, anchorOffset),
                anchorY = editor.offsetToXY(anchorOffset).y,
                carets = editor.caretModel.allCarets.map { caret ->
                    OperatorCaretMarkers(
                        caret = document.createRangeMarker(caret.offset, caret.offset),
                        selection = if (caret.hasSelection()) {
                            document.createRangeMarker(caret.selectionStart, caret.selectionEnd)
                        } else {
                            null
                        },
                    )
                },
                horizontalScrollOffset = scrolling.horizontalScrollOffset,
                verticalScrollOffset = scrolling.verticalScrollOffset,
            )
        } catch (e: RuntimeException) {
            operatorViewLog.warn("[patch-watcher] Failed to snapshot operator editor view", e)
            null
        }
    }
    return try {
        mutation()
    } finally {
        val textLength = document.textLength
        val generation = operatorViewRestoreGenerations
            .computeIfAbsent(document) { AtomicInteger() }
            .incrementAndGet()
        val restorations = mutableListOf<OperatorViewScroll>()
        states.forEach { state ->
            try {
                if (!state.editor.isDisposed) {
                    val carets = reloadedCaretOffsetsUtil(state.carets, textLength)
                    state.editor.scrollingModel.disableAnimation()
                    if (carets != null && carets.isNotEmpty()) {
                        // false: do not publish the system selection (X11 primary selection
                        // can pull keyboard focus).
                        state.editor.caretModel.setCaretsAndSelections(
                            carets.map { caret ->
                                CaretState(
                                    state.editor.offsetToLogicalPosition(caret.caret),
                                    state.editor.offsetToLogicalPosition(caret.selectionStart),
                                    state.editor.offsetToLogicalPosition(caret.selectionEnd),
                                )
                            },
                            false,
                        )
                    }
                    val horizontal = state.horizontalScrollOffset
                    // Keep the anchor text at its screen Y. A marker the reload did
                    // not keep leaves the pre-reload scroll pixel.
                    val vertical = if (state.anchor.isValid) {
                        val anchor = state.anchor.startOffset.coerceIn(0, textLength)
                        mapScrollByAnchorDelta(
                            state.verticalScrollOffset,
                            state.anchorY,
                            state.editor.offsetToXY(anchor).y,
                        )
                    } else {
                        state.verticalScrollOffset.coerceAtLeast(0)
                    }
                    state.editor.scrollingModel.scrollHorizontally(horizontal)
                    state.editor.scrollingModel.scrollVertically(vertical)
                    restorations.add(OperatorViewScroll(state.editor, horizontal, vertical))
                }
            } catch (e: RuntimeException) {
                operatorViewLog.warn("[patch-watcher] Failed to restore operator editor view state", e)
            } finally {
                state.anchor.dispose()
                state.carets.forEach { it.dispose() }
            }
        }
        reapplyOperatorViewportLater(document, generation, restorations)
    }
}

/**
 * The offset whose screen Y a reload keeps: the primary caret when it is on
 * screen, otherwise the text at the top-left of the viewport.
 */
private fun reloadViewportAnchorOffset(editor: Editor, textLength: Int): Int {
    val visible = editor.scrollingModel.visibleArea
    val primary = editor.caretModel.primaryCaret
    val caretY = editor.visualLineToY(primary.visualPosition.line)
    val caretInViewport = visible.height <= 0 ||
        (caretY + editor.lineHeight > visible.y && caretY < visible.y + visible.height)
    if (caretInViewport) return primary.offset.coerceIn(0, textLength)
    return editor.logicalPositionToOffset(
        editor.xyToLogicalPosition(Point(visible.x, visible.y)),
    ).coerceIn(0, textLength)
}

/** One caret tracked across a reload: its offset and, when it has one, its selection. */
private class OperatorCaretMarkers(val caret: RangeMarker, val selection: RangeMarker?) {
    fun dispose() {
        caret.dispose()
        selection?.dispose()
    }
}

private class OperatorReloadViewState(
    val editor: Editor,
    val anchor: RangeMarker,
    val anchorY: Int,
    val carets: List<OperatorCaretMarkers>,
    val horizontalScrollOffset: Int,
    val verticalScrollOffset: Int,
)

/**
 * Offsets the tracked carets moved to, or null when any marker was invalidated:
 * the caller then keeps the platform's own caret placement for that editor.
 */
private fun reloadedCaretOffsetsUtil(
    carets: List<OperatorCaretMarkers>,
    textLength: Int,
): List<OperatorCaretOffsets>? {
    if (carets.any { !it.caret.isValid || it.selection?.isValid == false }) return null
    return carets.map { tracked ->
        val caret = tracked.caret.startOffset.coerceIn(0, textLength)
        val selection = tracked.selection
        OperatorCaretOffsets(
            caret = caret,
            selectionStart = (selection?.startOffset ?: caret).coerceIn(0, textLength),
            selectionEnd = (selection?.endOffset ?: caret).coerceIn(0, textLength),
        )
    }
}

/**
 * `#p2j4` / `#jbcfdiag` — decide whether a content-bearing `VirtualFile.refresh`
 * is safe to run before applying an agent write.
 *
 * IntelliJ's `FileDocumentManagerImpl` arms its memory↔disk "File Cache Conflict"
 * dialog *during* a VFS refresh: when the on-disk bytes diverge from an **unsaved**
 * in-memory `Document`, the platform's `contentsChanged` handler pops the dialog
 * synchronously. Every agent write path that reconciles the document through the
 * Document API is the authority for an unsaved buffer, so a bare
 * `refresh(false, false)` before that reconcile adds no value when the document is
 * unsaved — it only hands the platform a window to fire the dialog behind the
 * editor (the remaining trigger after IPC-first writes removed the Rust-side
 * behind-editor disk writes).
 *
 * Therefore: refresh the VFS from disk only when the document is **saved** (clean).
 * When the document is unsaved, skip the refresh — the in-memory buffer is the
 * source of truth and the apply path (or `mergeOrReload`) reconciles any disk
 * divergence through the Document API without arming the platform dialog. The
 * `--force-disk` operator escape hatch is a Rust-side flag and is unaffected.
 */
internal fun shouldRefreshVfsBeforeApplyUtil(documentUnsaved: Boolean): Boolean =
    !documentUnsaved

internal fun editorApplyProofStillCurrentUtil(
    proof: EditorApplyProof,
    currentContent: String,
    currentModificationStamp: Long,
): Boolean =
    proof.modificationStamp == currentModificationStamp && proof.content == currentContent

internal fun refreshContentPreconditionUtil(
    currentContent: String,
    targetContent: String,
    expectedHash: String?,
    expectedLen: Int?,
): Boolean {
    if (currentContent == targetContent) {
        return true
    }
    if (expectedLen != null && currentContent.length != expectedLen) {
        return false
    }
    if (expectedHash != null && PatchWatcher.contentHash(currentContent) != expectedHash) {
        return false
    }
    return true
}

/**
 * VFS-path analog of [editorApplyProofStillCurrentUtil] (#ipcfullprompt-recur2).
 *
 * The VFS write path ([PatchWatcher.applyPatchViaVfs]) computes the patched
 * result from a disk read taken at the start of the apply, then writes the whole
 * buffer back via `setBinaryContent`. There is no editor `Document` and therefore
 * no `modificationStamp`, so the guard re-reads disk immediately before the write
 * and confirms it still matches the bytes the result was computed from. If disk
 * changed underneath us (the file was opened + typed into, or another writer ran),
 * the whole-buffer write must fail closed rather than clobber the newer content —
 * leaving the patch file in place for the binary to retry. Returns true when the
 * current disk content still matches the bytes the patch was computed against.
 */
internal fun vfsDiskContentStillCurrentUtil(
    contentAtComputeTime: String,
    currentDiskContent: String,
): Boolean = contentAtComputeTime == currentDiskContent

internal fun sha256HexUtf8(content: String): String =
    MessageDigest.getInstance("SHA-256")
        .digest(content.toByteArray(Charsets.UTF_8))
        .joinToString("") { "%02x".format(it.toInt() and 0xff) }

internal fun fullContentExpectedBufferMatchesUtil(
    currentContent: String,
    expectedHash: String?,
    expectedLen: Int?,
): Boolean {
    if (expectedHash.isNullOrBlank()) return true
    if (expectedLen != null && currentContent.toByteArray(Charsets.UTF_8).size != expectedLen) {
        return false
    }
    return sha256HexUtf8(currentContent) == expectedHash
}

internal fun componentPatchModeOverrideUtil(op: String?): String? =
    when (op?.trim()?.lowercase()) {
        "append", "prepend", "replace" -> op.trim().lowercase()
        else -> null
    }

internal fun findCodeBlockRangesUtil(doc: String): List<Pair<Int, Int>> {
    // Mirror the Rust `component::find_code_ranges` fence handling (#npe1 /
    // #codefencestrip): a real fenced code block is delimited by a matching
    // fence *character* (``` or ~~~) and *length* (>= the opener's run length).
    // The previous naive "every ``` line toggles a block, ~~~ ignored" pairing
    // desynced whenever the fence count went odd (a lone ``` in prose, a
    // backtick run inside a ~~~ block, or a ~~~-only block), which could let a
    // mis-paired range swallow the boundary / `<!-- /agent:exchange -->` region
    // and strip a trailing code fence at the exchange boundary.
    val ranges = mutableListOf<Pair<Int, Int>>()
    var inFence = false
    var fenceChar = '\u0000'
    var fenceLen = 0
    var fenceStart = 0
    var offset = 0

    for (segment in splitInclusiveNewline(doc)) {
        val lineStart = offset
        offset += segment.length
        val lineEnd = offset
        val trimmed = segment.trimEnd('\n', '\r').trimStart()
        val first = trimmed.firstOrNull()
        val runLen = if (first == null) 0 else trimmed.takeWhile { it == first }.length
        val opensOrCloses = (first == '`' || first == '~') && runLen >= 3

        if (!inFence) {
            if (opensOrCloses) {
                inFence = true
                fenceChar = first!!
                fenceLen = runLen
                fenceStart = lineStart
            }
        } else if (first == fenceChar && runLen >= fenceLen && trimmed.drop(runLen).trim().isEmpty()) {
            // Closing fence: include the full closing-fence line in the range.
            inFence = false
            ranges.add(Pair(fenceStart, lineEnd))
        }
    }

    // An unterminated fence runs to end of document (matches CommonMark: the
    // rest of the input is code).
    if (inFence) {
        ranges.add(Pair(fenceStart, doc.length))
    }

    return ranges
}

/** Split `doc` into line segments that each retain their trailing newline. */
private fun splitInclusiveNewline(doc: String): List<String> {
    val segments = mutableListOf<String>()
    var start = 0
    var i = 0
    while (i < doc.length) {
        if (doc[i] == '\n') {
            segments.add(doc.substring(start, i + 1))
            start = i + 1
        }
        i++
    }
    if (start < doc.length) {
        segments.add(doc.substring(start))
    }
    return segments
}

internal fun repositionBoundaryToEndUtil(
    doc: String,
    component: String,
    boundaryId: String? = null,
    preserveHead: Boolean = false,
): String? {
    val (contentStart, closeIdx) = findComponentBounds(doc, component) ?: return null
    val boundaryPattern = Regex("""<!-- agent:boundary:([a-z0-9][a-z0-9:-]*) -->""")

    val componentContent = doc.substring(contentStart, closeIdx)
    val allBoundaries = boundaryPattern.findAll(componentContent).toList()
    if (allBoundaries.isEmpty()) return null

    if (allBoundaries.size == 1) {
        val onlyMatch = allBoundaries[0]
        val boundaryEnd = contentStart + onlyMatch.range.last + 1
        val afterBoundary = doc.substring(boundaryEnd, closeIdx).trim()
        if (afterBoundary.isEmpty()) return null
    }

    val lines = componentContent.split("\n")
    val filteredLines = lines.filter { line ->
        val trimmed = line.trim()
        !(trimmed.startsWith("<!-- agent:boundary:") && trimmed.endsWith(" -->"))
    }
    val filteredContent = filteredLines.joinToString("\n")
    val cleanContent = if (preserveHead) filteredContent else stripTransientHeadMarkers(filteredContent)

    val newBoundaryId = boundaryId ?: java.util.UUID.randomUUID().toString().substring(0, 8)
    val newBoundary = "<!-- agent:boundary:$newBoundaryId -->"
    val before = doc.substring(0, contentStart)
    val after = doc.substring(closeIdx)
    val prefix = if (cleanContent.endsWith("\n")) "" else "\n"
    return before + cleanContent + prefix + newBoundary + "\n" + after
}

internal fun annotateExchangeHeadingsAgainstBaselineUtil(doc: String, component: String, baselineDoc: String): String? {
    val currentRange = findComponentBounds(doc, component) ?: return null
    val baselineRange = findComponentBounds(baselineDoc, component)

    val currentContent = doc.substring(currentRange.contentStart, currentRange.closeIdx)
    val baselineContent = baselineRange?.let { baselineDoc.substring(it.contentStart, it.closeIdx) } ?: ""
    fun normalizeForCompare(value: String): String =
        stripTransientHeadMarkers(value)
            .lines()
            .filterNot { it.trim().startsWith("<!-- agent:boundary:") }
            .joinToString("\n")
    if (normalizeForCompare(currentContent) == normalizeForCompare(baselineContent)) {
        return doc
    }

    val annotated = annotateReHeadingsWithHeadUtil(currentContent, collectReHeadingsUtil(baselineContent))
    if (annotated == currentContent) {
        return doc
    }
    return doc.substring(0, currentRange.contentStart) + annotated + doc.substring(currentRange.closeIdx)
}

internal fun appendPatchAlreadyPresentUtil(doc: String, component: String, content: String): Boolean {
    val range = findComponentBounds(doc, component) ?: return false
    val patch = normalizeAppendPatchContentForCompare(content)
    if (patch.isEmpty()) return false
    val existing = normalizeAppendPatchContentForCompare(doc.substring(range.contentStart, range.closeIdx))
    return existing.contains(patch)
}

internal fun patchReplayAlreadyPresentUtil(
    patch: IpcPatch,
    candidateContents: List<String>,
    committedContentAlreadyPresent: (String) -> Boolean = { false },
): Boolean {
    val payloads = replayResponsePayloads(patch)
    if (payloads.isEmpty()) return false
    return payloads.all { payload ->
        candidateContents.any { content -> appendPatchAlreadyPresentUtil(content, "exchange", payload) } ||
            committedContentAlreadyPresent(payload)
    }
}

private fun replayResponsePayloads(patch: IpcPatch): List<String> {
    val payloads = mutableListOf<String>()
    for (componentPatch in patch.patches) {
        if (componentPatch.component == "exchange" && looksLikeResponseReplayPayload(componentPatch.content)) {
            payloads.add(componentPatch.content)
        }
    }
    if (looksLikeResponseReplayPayload(patch.unmatched)) {
        payloads.add(patch.unmatched)
    }
    return payloads
}

private fun looksLikeResponseReplayPayload(content: String): Boolean {
    val trimmed = content.trim()
    return trimmed.contains("\n### Re:") ||
        trimmed.startsWith("### Re:") ||
        trimmed.contains("\n## Assistant") ||
        trimmed.startsWith("## Assistant")
}

private fun normalizeAppendPatchContentForCompare(content: String): String {
    return stripTransientHeadMarkers(content)
        .split("\n")
        .filterNot {
            val trimmed = it.trim()
            trimmed.startsWith("<!-- agent:boundary:") && trimmed.endsWith(" -->")
        }
        .joinToString("\n")
        .trim()
}

private data class ComponentBounds(val contentStart: Int, val closeIdx: Int, val attrs: String)

private fun findComponentBounds(doc: String, component: String): ComponentBounds? {
    val openPattern = Regex("""<!-- agent:${Regex.escape(component)}(\s[^>]*)? -->""")
    val closeTag = "<!-- /agent:$component -->"
    val codeRanges = findCodeBlockRangesUtil(doc)

    val openMatch = openPattern.findAll(doc).firstOrNull { match ->
        codeRanges.none { range -> match.range.first >= range.first && match.range.first < range.second }
    } ?: return null

    val contentStart = openMatch.range.last + 1
    var searchFrom = contentStart
    var closeIdx: Int
    while (true) {
        closeIdx = doc.indexOf(closeTag, searchFrom)
        if (closeIdx < 0) return null
        if (codeRanges.none { range -> closeIdx >= range.first && closeIdx < range.second }) break
        searchFrom = closeIdx + closeTag.length
    }

    return ComponentBounds(contentStart, closeIdx, openMatch.groupValues[1])
}

private fun normalizeGenerationFenceContent(content: String): String {
    val withoutBoundaries = rustStyleLines(content)
        .filterNot { it.trim().startsWith("<!-- agent:boundary:") }
        .joinToString("\n")
    val withoutHeadMarkers = stripTransientHeadMarkers(withoutBoundaries)
    val withoutGuardMarkers = stripGenerationFenceGuardMarkers(withoutHeadMarkers)
    val withoutPipeline = stripGenerationFencePipelineBlock(withoutGuardMarkers)
    return rustStyleLines(withoutPipeline).joinToString("\n")
}

private fun rustStyleLines(content: String): List<String> {
    val normalized = content.replace("\r\n", "\n").replace('\r', '\n')
    if (normalized.isEmpty()) return emptyList()
    val lines = normalized.split("\n")
    return if (normalized.endsWith("\n")) lines.dropLast(1) else lines
}

private fun stripGenerationFenceGuardMarkers(content: String): String {
    val markers = listOf("<!-- no-pending-capture -->", "<!-- no-pending-done-guard -->")
    val result = mutableListOf<String>()
    for (line in rustStyleLines(content)) {
        if (markers.any { marker -> line.trim() == marker }) {
            continue
        }
        if (markers.any { marker -> line.contains(marker) }) {
            var cleaned = line
            for (marker in markers) {
                cleaned = cleaned.replace(marker, "")
            }
            result.add(cleaned.trimEnd())
        } else {
            result.add(line)
        }
    }
    return result.joinToString("\n")
}

private fun stripGenerationFencePipelineBlock(content: String): String {
    val lines = content.split("\n")
    if (lines.firstOrNull()?.trimEnd() != "---") return content
    val closeIdx = lines.withIndex()
        .drop(1)
        .firstOrNull { it.value.trimEnd() == "---" }
        ?.index ?: return content

    val out = mutableListOf<String>()
    var skipping = false
    for ((index, line) in lines.withIndex()) {
        if (index == 0 || index >= closeIdx) {
            skipping = false
            out.add(line)
            continue
        }
        if (skipping) {
            if (line.startsWith(" ") || line.startsWith("\t")) {
                continue
            }
            skipping = false
        }
        if (line.trimStart().startsWith("agent_doc_pipeline:")) {
            skipping = true
            continue
        }
        out.add(line)
    }
    return out.joinToString("\n")
}

private fun stripTransientHeadMarkers(content: String): String {
    val lines = content.split("\n")
    val result = mutableListOf<String>()
    var inFence = false
    var fenceChar = '\u0000'
    var fenceLen = 0

    for (line in lines) {
        val trimmed = line.trimStart()
        val first = trimmed.firstOrNull()
        val runLen = if (first == null) 0 else trimmed.takeWhile { it == first }.length

        if (!inFence && (first == '`' || first == '~') && runLen >= 3) {
            inFence = true
            fenceChar = first
            fenceLen = runLen
            result.add(line)
            continue
        }
        if (inFence) {
            if (first == fenceChar && runLen >= fenceLen && trimmed.drop(runLen).trim().isEmpty()) {
                inFence = false
            }
            result.add(line)
            continue
        }

        if (line.endsWith(" (HEAD)")) {
            val stripped = line.removeSuffix(" (HEAD)")
            val withoutSuffix = stripped.trimEnd()
            if (Regex("""^\s*#{1,6}\s""").containsMatchIn(line) ||
                (trimmed.startsWith("**") && withoutSuffix.trimStart().endsWith("**"))
            ) {
                result.add(stripped)
                continue
            }
        }
        result.add(line)
    }

    return result.joinToString("\n")
}

private fun stripReHeadingAttributionForCompare(content: String): String {
    val codeRanges = findCodeBlockRangesUtil(content)
    val normalized = mutableListOf<String>()
    var offset = 0

    for (line in content.split("\n")) {
        val inCode = codeRanges.any { range -> offset >= range.first && offset < range.second }
        offset += line.length + 1
        if (inCode) {
            normalized.add(line)
            continue
        }

        val trimmed = line.trimStart()
        val hashCount = trimmed.takeWhile { it == '#' }.length
        if (hashCount in 1..6 && trimmed.getOrNull(hashCount) == ' ') {
            val afterHash = trimmed.drop(hashCount).trimStart()
            if (afterHash.startsWith("Re:")) {
                val dash = line.lastIndexOf(" — ")
                if (dash >= 0) {
                    normalized.add(line.substring(0, dash))
                    continue
                }
            }
        }

        normalized.add(line)
    }

    return normalized.joinToString("\n")
}

private fun normalizeAnsweredPromptPrefixesForCompare(content: String): String {
    val currentRange = findComponentBounds(content, "exchange") ?: return content
    val exchange = content.substring(currentRange.contentStart, currentRange.closeIdx)
    val codeRanges = findCodeBlockRangesUtil(exchange)
    val lines = exchange.split("\n").toMutableList()
    val lineOffsets = IntArray(lines.size)
    var offset = 0

    for (idx in lines.indices) {
        lineOffsets[idx] = offset
        offset += lines[idx].length + 1
    }

    fun inCodeBlock(idx: Int): Boolean =
        codeRanges.any { range -> lineOffsets[idx] >= range.first && lineOffsets[idx] < range.second }

    fun nextMeaningfulLine(afterIdx: Int): String? {
        for (idx in (afterIdx + 1) until lines.size) {
            if (inCodeBlock(idx)) continue
            val trimmed = lines[idx].trim()
            if (trimmed.isEmpty()) continue
            if (trimmed.startsWith("<!-- agent:boundary:")) return null
            if (trimmed.startsWith("<!--")) continue
            return lines[idx]
        }
        return null
    }

    for (idx in lines.indices) {
        if (inCodeBlock(idx)) continue
        val trimmed = lines[idx].trimStart()
        if (!trimmed.startsWith("❯ ")) continue
        val next = nextMeaningfulLine(idx) ?: continue
        if (!next.trimStart().startsWith("### Re:")) continue
        lines[idx] = lines[idx].replaceFirst(Regex("""^(\s*)❯\s"""), "$1")
    }

    return content.substring(0, currentRange.contentStart) + lines.joinToString("\n") + content.substring(currentRange.closeIdx)
}

internal fun shouldPreferCommittedDiskContentForRepositionUtil(editorContent: String, diskContent: String): Boolean {
    if (!outsideComponentContentMatchesExactly(editorContent, diskContent, "exchange")) {
        return false
    }

    fun normalize(content: String): String =
        stripReHeadingAttributionForCompare(
            normalizeAnsweredPromptPrefixesForCompare(stripTransientHeadMarkers(content))
                .lines()
                .filterNot { it.trim().startsWith("<!-- agent:boundary:") }
                .joinToString("\n")
        )

    return normalize(editorContent) == normalize(diskContent)
}

private fun outsideComponentContentMatchesExactly(left: String, right: String, component: String): Boolean {
    val leftRange = findComponentBounds(left, component) ?: return left == right
    val rightRange = findComponentBounds(right, component) ?: return false

    return left.substring(0, leftRange.contentStart) == right.substring(0, rightRange.contentStart) &&
        left.substring(leftRange.closeIdx) == right.substring(rightRange.closeIdx)
}

/** Stable, collision-tolerant content fingerprint for forensic log correlation. */
internal fun documentMutationContentHashUtil(content: String): String =
    "%08x:%d".format(content.hashCode(), content.length)

/**
 * The post-boundary tail of the `exchange` component: everything after the last
 * `<!-- agent:boundary:* -->` marker up to the exchange close. This is the live
 * user-prompt region; comparing it pre/post an editor-visible write reveals prompt
 * duplication (grows) or deletion (shrinks) caused by a whole-buffer mutation.
 */
internal fun postBoundaryExchangeRegionUtil(content: String): String {
    val (contentStart, closeIdx) = findComponentBounds(content, "exchange") ?: return ""
    val body = content.substring(contentStart, closeIdx)
    val lastBoundary = body.lastIndexOf("<!-- agent:boundary:")
    val tailStart = if (lastBoundary < 0) {
        0
    } else {
        val nl = body.indexOf('\n', lastBoundary)
        if (nl < 0) body.length else nl + 1
    }
    return body.substring(tailStart).trim()
}

/**
 * Structured diagnostic for an editor-visible mutation.
 * Logged at every such site so a full-document IPC corruption packet can be
 * reconstructed from `idea.log` without a live debugger — operation, patch id,
 * transport, pre/post fingerprints, and whether the post-boundary user region
 * changed (the corruption/duplication signal). See
 * tasks/agent-doc/plan-full-document-ipc-corruption-typing-prompt.md (#ipcfullprompt-recur).
 */
internal fun documentMutationDiagnosticUtil(
    operation: String,
    file: String,
    patchId: String?,
    transport: String,
    preContent: String,
    postContent: String,
    modStamp: Long,
    idleReached: Boolean,
): String {
    val preRegion = postBoundaryExchangeRegionUtil(preContent)
    val postRegion = postBoundaryExchangeRegionUtil(postContent)
    return "[patch-watcher] document-mutation op=$operation file=$file patch_id=${patchId ?: "-"} " +
        "transport=$transport pre=${documentMutationContentHashUtil(preContent)} " +
        "post=${documentMutationContentHashUtil(postContent)} mod_stamp=$modStamp idle=$idleReached " +
        "pre_user_region_len=${preRegion.length} post_user_region_len=${postRegion.length} " +
        "user_region_changed=${preRegion != postRegion}"
}

internal fun buildFileCacheConflictOpsLogLine(
    timestamp: String,
    relativePath: String,
    outcome: String,
    surface: String,
    action: String,
    agentCommand: String,
    proof: String,
): String {
    val doc = File(relativePath).nameWithoutExtension.ifBlank { "unknown" }
    return "[$timestamp] file_cache_conflict_detected source=jetbrains outcome=$outcome " +
        "surface=$surface action=$action agent_command=$agentCommand file=$relativePath $proof doc=$doc #cyh0"
}

private fun collectReHeadingsUtil(content: String): Set<String> {
    val codeRanges = findCodeBlockRangesUtil(content)
    val headings = linkedSetOf<String>()
    var offset = 0

    for (line in content.split("\n")) {
        val inCode = codeRanges.any { range -> offset >= range.first && offset < range.second }
        if (!inCode) {
            val trimmed = line.trimStart()
            val hashCount = trimmed.takeWhile { it == '#' }.length
            val afterHash = trimmed.drop(hashCount)
            if (hashCount in 1..6 && afterHash.startsWith(' ') && afterHash.trimStart().startsWith("Re:")) {
                headings.add(line.trimStart().trimEnd().removeSuffix(" (HEAD)"))
            }
        }
        offset += line.length + 1
    }

    return headings
}

private fun annotateReHeadingsWithHeadUtil(content: String, baseline: Set<String>): String {
    val codeRanges = findCodeBlockRangesUtil(content)
    val lines = content.split("\n").toMutableList()
    val reIndices = mutableListOf<Int>()
    var offset = 0

    for ((idx, line) in lines.withIndex()) {
        val inCode = codeRanges.any { range -> offset >= range.first && offset < range.second }
        offset += line.length + 1
        if (inCode) continue

        val trimmed = line.trimStart()
        val hashCount = trimmed.takeWhile { it == '#' }.length
        val afterHash = trimmed.drop(hashCount)
        if (hashCount !in 1..6 || !afterHash.startsWith(' ') || !afterHash.trimStart().startsWith("Re:")) {
            continue
        }

        lines[idx] = line.trimEnd().removeSuffix(" (HEAD)")
        reIndices.add(idx)
    }

    val markIndices = reIndices.filter { idx -> !baseline.contains(lines[idx].trimStart().trimEnd()) }
    val finalIndices = if (markIndices.isNotEmpty()) markIndices else reIndices.takeLast(1)
    for (idx in finalIndices) {
        lines[idx] = lines[idx] + " (HEAD)"
    }

    return lines.joinToString("\n")
}

/**
 * Parse IPC patch JSON using Gson (bundled with IntelliJ Platform).
 * Gson handles all JSON escape sequences correctly, eliminating the
 * class of bugs from hand-rolled parsing (e.g., \\n unescape order).
 */
fun parsePatchJson(json: String): IpcPatch? {
    try {
        val root = com.google.gson.JsonParser.parseString(json).asJsonObject

        val file = root.get("file")?.asString ?: return null
        val editorId = root.get("editor_id")?.let { if (it.isJsonNull) null else it.asString }
        val originEditorId = root.get("origin_editor_id")?.let { if (it.isJsonNull) null else it.asString }
        val unmatched = root.get("unmatched")?.asString ?: ""
        val frontmatter = root.get("frontmatter")?.asString
        val fullContent = root.get("fullContent")?.asString

        val patches = mutableListOf<ComponentPatch>()
        val patchesArray = root.getAsJsonArray("patches") ?: return null
        for (elem in patchesArray) {
            val obj = elem.asJsonObject
            val component = obj.get("component")?.asString ?: continue
            val content = obj.get("content")?.asString ?: continue
            val boundaryId = obj.get("boundary_id")?.asString
            val ensureBoundary = obj.get("ensure_boundary")?.asBoolean ?: false
            val op = obj.get("op")?.asString
            val nodeId = obj.get("node_id")?.asString
            patches.add(ComponentPatch(component, content, boundaryId, ensureBoundary, op, nodeId))
        }

        val repositionBoundary = root.get("reposition_boundary")?.asBoolean ?: false
        val repositionBoundaryId = root.get("reposition_boundary_id")?.asString
        val preserveHead = root.get("preserve_head")?.asBoolean ?: false
        val normalizePrefixLines = root.getAsJsonArray("normalize_prefix_lines")
            ?.mapNotNull { it.asString } ?: emptyList()
        val patchId = root.get("patch_id")?.asString
        val expectedContentHash = root.get("expected_content_hash")?.asString
        val expectedContentLen = root.get("expected_content_len")?.asInt
        val queueAuto = root.get("queue_auto")?.let { if (it.isJsonNull) null else it.asBoolean }
        val cycleId = root.get("cycle_id")?.let { if (it.isJsonNull) null else it.asString }
        val baselineHash = root.get("baseline_hash")?.let { if (it.isJsonNull) null else it.asString }
        val baselineNormalizedHash = root.get("baseline_normalized_hash")?.let { if (it.isJsonNull) null else it.asString }
        val nodePatches = root.getAsJsonArray("node_patches")
            ?.mapNotNull { elem ->
                val obj = elem.asJsonObject
                val component = obj.get("component")?.asString ?: return@mapNotNull null
                val nodeKey = obj.get("node_key")?.asString ?: return@mapNotNull null
                val op = obj.get("op")?.asString ?: return@mapNotNull null
                val order = obj.getAsJsonArray("order")?.mapNotNull { it.asString } ?: emptyList()
                NodePatch(
                    component,
                    nodeKey,
                    op,
                    obj.get("content")?.let { if (it.isJsonNull) null else it.asString },
                    obj.get("expected_content")?.let { if (it.isJsonNull) null else it.asString },
                    obj.get("expected_content_hash")?.let { if (it.isJsonNull) null else it.asString },
                    obj.get("before")?.let { if (it.isJsonNull) null else it.asString },
                    obj.get("after")?.let { if (it.isJsonNull) null else it.asString },
                    order,
                )
            } ?: emptyList()
        return IpcPatch(
            file,
            patches,
            unmatched,
            frontmatter,
            fullContent,
            repositionBoundary,
            repositionBoundaryId,
            preserveHead,
            normalizePrefixLines,
            patchId,
            expectedContentHash,
            expectedContentLen,
            queueAuto,
            cycleId,
            baselineHash,
            baselineNormalizedHash,
            nodePatches,
            editorId,
            originEditorId,
        )
    } catch (e: Exception) {
        return null
    }
}

/**
 * Extract a string field from a JSON object string using Gson.
 * Used by handleSocketMessage for lightweight field extraction.
 */
private fun extractStringField(json: String, field: String): String? {
    return try {
        com.google.gson.JsonParser.parseString(json).asJsonObject.get(field)?.asString
    } catch (e: Exception) {
        null
    }
}

private fun extractIntField(json: String, field: String): Int? {
    return try {
        com.google.gson.JsonParser.parseString(json).asJsonObject.get(field)?.asInt
    } catch (e: Exception) {
        null
    }
}

/**
 * Add `❯ ` prefix to specific lines within the exchange component's user region.
 *
 * `#jbshrinkrestarts`: frozen. This is [ExchangePrefixRepair]'s compatibility floor; the live rule
 * is the native `exchange_prefix_repair` derivation. Never extend it or call it from a new site.
 *
 * Uses line-by-line scanning with [String.trimEnd] comparison so trailing whitespace
 * differences between the binary's disk-side payload and IntelliJ's editor buffer
 * (which strips trailing spaces on save) do not silently lose the prefix.
 *
 * Only the region before the LAST boundary marker is normalised; the agent region is left
 * unchanged.  Lines already starting with `❯ ` are left unchanged (idempotent).
 */
internal fun normalizeExchangePrefixesUtil(doc: String, lines: List<String>): String {
    if (lines.isEmpty()) return doc
    val openTag = Regex("""<!-- agent:exchange(\s[^>]*)? -->""")
    val closeTag = "<!-- /agent:exchange -->"
    val boundaryTag = Regex("""<!-- agent:boundary:[a-z0-9][a-z0-9:-]* -->""")

    val openMatch = openTag.find(doc) ?: return doc
    val closeIdx = doc.indexOf(closeTag, openMatch.range.last)
    if (closeIdx < 0) return doc

    val beforeExchange = doc.substring(0, openMatch.range.last + 1)
    val exchangeContent = doc.substring(openMatch.range.last + 1, closeIdx)
    val afterExchange = doc.substring(closeIdx)

    // Only normalize the user-input region (before the LAST boundary marker).
    // Must use the last boundary — historical cycles each leave a marker, so stopping
    // at the first one misclassifies later user-input lines as agent region.
    val boundaryMatch = boundaryTag.findAll(exchangeContent).lastOrNull()
    val userRegionEnd = boundaryMatch?.range?.first ?: exchangeContent.length
    val userRegion = exchangeContent.substring(0, userRegionEnd)
    val agentRegion = exchangeContent.substring(userRegionEnd)

    // Build normalized target set once — trimEnd() absorbs trailing-whitespace divergence.
    val targetLines = lines.filter { it.isNotBlank() }.map { it.trimEnd() }.toSet()

    var inResponseBlock = false
    val normalizedUserRegion = userRegion.split("\n").joinToString("\n") { docLine ->
        val trimmed = docLine.trim()
        when {
            boundaryTag.matches(trimmed) -> {
                inResponseBlock = false
                return@joinToString docLine
            }
            isExchangeResponseHeadingForPrefixRepair(trimmed) -> {
                inResponseBlock = true
                return@joinToString docLine
            }
        }
        val normalized = docLine.trimEnd()
        val isTarget = normalized in targetLines
        if (inResponseBlock) {
            if (startsPromptRunAfterResponseForPrefixRepair(trimmed, isTarget)) {
                inResponseBlock = false
            } else {
                return@joinToString docLine
            }
        }
        when {
            normalized.startsWith("❯ ") -> docLine   // already prefixed — idempotent
            isTarget -> "❯ $docLine" // match — add prefix
            else -> docLine
        }
    }

    return beforeExchange + normalizedUserRegion + agentRegion + afterExchange
}

private fun isExchangeResponseHeadingForPrefixRepair(trimmed: String): Boolean =
    trimmed == "## Assistant" ||
        trimmed.startsWith("### Re:") ||
        trimmed.startsWith("#### Re:") ||
        trimmed.startsWith("##### Re:") ||
        trimmed.startsWith("###### Re:")

private fun startsPromptRunAfterResponseForPrefixRepair(trimmed: String, isTarget: Boolean): Boolean {
    val alreadyPrefixed = trimmed.startsWith("❯ ")
    if (!alreadyPrefixed && !isTarget) return false
    val unprefixed = if (alreadyPrefixed) trimmed.removePrefix("❯ ").trimStart() else trimmed
    if (lineLooksLikePlainResponseAfterPromptForPrefixRepair(unprefixed)) return false
    // Mirror the Rust classifier: a blockquote inside an assistant response is
    // quoted context, not a fresh prompt transition. Otherwise `> Please ...`
    // exits response mode and every subsequent normalization target is
    // corrupted into a `❯` prompt.
    if (unprefixed.startsWith(">")) return false
    if (alreadyPrefixed && !Regex("""^❯\s+([-*+]|\d+[.)])\s+""").containsMatchIn(trimmed)) {
        return true
    }
    val lower = unprefixed.lowercase()
    return lower.startsWith("please ") ||
        lower.contains(" please ") ||
        lower.startsWith("can you ") ||
        lower.startsWith("could you ") ||
        lower.startsWith("would you ") ||
        lower.startsWith("need you to ") ||
        lower == "go" ||
        lower == "continue" ||
        lower.startsWith("/") ||
        lower.startsWith("do #") ||
        lower.startsWith("do [#") ||
        lower.startsWith("fix #") ||
        lower.startsWith("run ") ||
        lower.startsWith("rerun ") ||
        lower.startsWith("build ") ||
        lower.startsWith("test ") ||
        lower.startsWith("commit ") ||
        lower.startsWith("push ") ||
        lower.startsWith("verify ") ||
        lower.startsWith("investigate ")
}

private fun lineLooksLikeFreshPromptAfterResponseForPrefixRepair(trimmed: String): Boolean {
    val lower = trimmed.removePrefix("❯").trim().lowercase()
    return trimmed.startsWith("❯") ||
        trimmed.endsWith("?") ||
        lower == "go" ||
        lower == "continue" ||
        lower.startsWith("do #") ||
        lower.startsWith("do [#") ||
        lower.startsWith("fix #") ||
        lower.startsWith("run ") ||
        lower.startsWith("rerun ") ||
        lower.startsWith("build ") ||
        lower.startsWith("test ") ||
        lower.startsWith("commit ") ||
        lower.startsWith("push ") ||
        lower.startsWith("verify ") ||
        lower.startsWith("investigate ")
}

private fun lineLooksLikePlainResponseAfterPromptForPrefixRepair(trimmed: String): Boolean {
    if (trimmed.isBlank()) return false
    if (lineHasKnownResponseLabelForPrefixRepair(trimmed)) return true
    if (lineLooksLikeFreshPromptAfterResponseForPrefixRepair(trimmed)) return false
    if (
        trimmed.startsWith("- ") ||
        trimmed.startsWith("* ") ||
        trimmed.startsWith("Plan:") ||
        trimmed.startsWith("Verification") ||
        trimmed.startsWith("What changed:") ||
        trimmed.startsWith("Follow-up:") ||
        trimmed.startsWith("Commit / push:") ||
        trimmed.startsWith("Backlog:") ||
        trimmed.startsWith("`#")
    ) {
        return true
    }
    val lower = trimmed.lowercase()
    return lower.startsWith("i updated ") ||
        lower.startsWith("i fixed ") ||
        lower.startsWith("i added ") ||
        lower.startsWith("i implemented ") ||
        lower.startsWith("i left ") ||
        lower.startsWith("updated ") ||
        lower.startsWith("fixed ") ||
        lower.startsWith("added ") ||
        lower.startsWith("implemented ")
}

private fun lineHasKnownResponseLabelForPrefixRepair(line: String): Boolean {
    val normalized = normalizeResponseLabelCandidateForPrefixRepair(line) ?: return false
    return normalized.startsWith("Plan:") ||
        normalized.startsWith("Verification:") ||
        normalized.startsWith("What changed:") ||
        normalized.startsWith("Follow-up:") ||
        normalized.startsWith("Commit / push:") ||
        normalized.startsWith("Backlog:")
}

private fun normalizeResponseLabelCandidateForPrefixRepair(line: String): String? {
    var trimmed = line.trim()
    if (trimmed.isBlank()) return null

    if (trimmed.startsWith("❯")) {
        trimmed = trimmed.removePrefix("❯").trimStart()
    }

    val listMarker = Regex("""^([-*+]|\d+[.)])\s+""").find(trimmed)
    if (listMarker != null) {
        trimmed = trimmed.substring(listMarker.range.last + 1).trimStart()
    }

    trimmed = stripMarkdownEmphasisPairForPrefixRepair(trimmed).trimStart()
    return trimmed.ifBlank { null }
}

private fun stripMarkdownEmphasisPairForPrefixRepair(text: String): String {
    for (marker in listOf("***", "___", "**", "__", "*", "_")) {
        if (!text.startsWith(marker)) continue
        val rest = text.removePrefix(marker)
        val end = rest.indexOf(marker)
        if (end < 0) continue
        val label = rest.substring(0, end)
        val tail = rest.substring(end + marker.length)
        if (label.isNotBlank() && (label.trimEnd().endsWith(":") || tail.trimStart().startsWith(":"))) {
            return label + tail
        }
    }
    return text
}

/**
 * Extract a boolean field from a JSON object string using Gson.
 * Returns false if the field is absent or not a boolean.
 */
internal fun extractBooleanField(json: String, field: String): Boolean {
    return try {
        com.google.gson.JsonParser.parseString(json).asJsonObject.get(field)?.asBoolean ?: false
    } catch (e: Exception) {
        false
    }
}

/**
 * #jbmultiprojectroute: the project base path that owns [filePath] -- the deepest base
 * path containing it, matching [CrdtReplicaManager]'s replica ownership -- or null when
 * no open project contains the file.
 */
internal fun owningBasePathUtil(basePaths: List<String>, filePath: String): String? {
    val file = try {
        File(filePath).absoluteFile.toPath().normalize()
    } catch (_: Exception) {
        return null
    }
    return basePaths
        .filter { base ->
            try {
                file.startsWith(File(base).absoluteFile.toPath().normalize())
            } catch (_: Exception) {
                false
            }
        }
        .maxWithOrNull(compareBy<String> { it.length }.thenBy { it })
}
