package com.github.btakita.agentdoc

import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ReadAction
import com.intellij.openapi.application.ex.ApplicationEx
import com.intellij.openapi.command.CommandProcessor
import com.intellij.openapi.command.UndoConfirmationPolicy
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.EditorFactory
import com.intellij.openapi.editor.HighlighterColors
import com.intellij.openapi.editor.colors.EditorColorsManager
import com.intellij.openapi.editor.ex.EditorEx
import com.intellij.openapi.editor.ex.util.EmptyEditorHighlighter
import com.intellij.openapi.editor.ex.util.LexerEditorHighlighter
import com.intellij.openapi.editor.event.DocumentEvent
import com.intellij.openapi.editor.event.DocumentListener
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileDocumentManagerListener
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.Disposer
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.openapi.vfs.VirtualFileManager
import com.intellij.openapi.vfs.newvfs.BulkFileListener
import com.intellij.openapi.vfs.newvfs.events.VFileContentChangeEvent
import com.intellij.openapi.vfs.newvfs.events.VFileEvent
import io.github.lazily.IngressOutcome
import io.github.lazily.MergePolicy
import io.github.lazily.ThreadSafeContext
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import javax.swing.SwingUtilities

private const val CRDT_LISTENER_WARN_MS = 10L
private const val CRDT_WORKER_WARN_MS = 100L

/**
 * GH #65: off-EDT CRDT work (replica workers, native calls, socket transport) routinely
 * takes 100-400 ms and blocks nothing the user sees. Warning at the per-call 50/100 ms
 * thresholds put every keystroke batch into `idea.log` at WARN (13% of the log, forcing
 * rotation). Off the EDT only a genuine stall warns; the full per-delta timing stays at
 * DEBUG (`Help > Diagnostic Tools > Debug Log Settings` → `#com.github.btakita.agentdoc`).
 */
internal const val CRDT_OFF_EDT_WARN_FLOOR_MS = 1_000L

internal enum class PersistCurrentResult {
    Applied,
    Deferred,
    ProjectionChanged,
    Rejected,
}

/**
 * Whether a `[crdt-perf]` timing line is a warning. On the EDT the caller's threshold
 * stands, because any UI-thread stall is user-visible; off the EDT it is raised to
 * [CRDT_OFF_EDT_WARN_FLOOR_MS].
 */
internal fun crdtPerfWarns(elapsedMs: Long, warnMs: Long, onEdt: Boolean): Boolean =
    elapsedMs >= if (onEdt) warnMs else maxOf(warnMs, CRDT_OFF_EDT_WARN_FLOOR_MS)
private const val NATIVE_RELOAD_WORKER_TIMEOUT_MS = 5_000L

/**
 * GH #276: how long a native-reload restart waits, after awaiting every document
 * once, for registrations that outlived their 750 ms attach wait. The reload gate is
 * held throughout, so it is bounded; a path still converging after it is reported
 * `pending`, never `failed`. The measured late attaches landed 0.03-3.2 s after their
 * wait elapsed.
 */
internal const val NATIVE_RELOAD_REPLICA_SETTLE_MS = 3_000L
internal const val NATIVE_RELOAD_REPLICA_SETTLE_POLL_MS = 25L

/**
 * GH #294: total state machine for an awaited native-reload registration.
 *
 * Let A mean attached, E mean eligible for automatic retry, and C mean an attach
 * is in flight or a retry timer is armed. Exactly one result holds:
 *
 *   Attached      = A
 *   Converging    = !A && E && C
 *   RetryRequired = !A && E && !C
 *   Terminal      = !A && !E
 *
 * Keeping this decision pure makes it impossible for a `not_attached` log line
 * to claim a retry that the state machine neither observes nor requests.
 */
internal enum class NativeReloadRegistrationState {
    Attached,
    Converging,
    RetryRequired,
    Terminal,
}

internal fun nativeReloadRegistrationStateUtil(
    attached: Boolean,
    retryEligible: Boolean,
    attachInFlight: Boolean,
    retryScheduled: Boolean,
): NativeReloadRegistrationState =
    when {
        attached -> NativeReloadRegistrationState.Attached
        !retryEligible -> NativeReloadRegistrationState.Terminal
        attachInFlight || retryScheduled -> NativeReloadRegistrationState.Converging
        else -> NativeReloadRegistrationState.RetryRequired
    }

internal fun nativeReloadRemainingWaitMillis(deadlineNanos: Long, nowNanos: Long): Long? {
    val remainingNanos = deadlineNanos - nowNanos
    if (remainingNanos <= 0L) return null
    return TimeUnit.NANOSECONDS.toMillis(remainingNanos).coerceAtLeast(1L)
}

internal data class NativeReloadCheckpointTarget<T>(
    val forwarder: T?,
    val followedReplacement: Boolean,
)

/**
 * Resolve the authoritative replica at the serialized checkpoint boundary.
 * A live replacement is safe to checkpoint; a missing or detached replacement
 * keeps the native reload fail-closed.
 */
internal fun <T> nativeReloadCheckpointTarget(
    snapshottedForwarder: T,
    currentForwarder: T?,
    isAttached: (T) -> Boolean,
): NativeReloadCheckpointTarget<T> {
    if (currentForwarder == null || !isAttached(currentForwarder)) {
        return NativeReloadCheckpointTarget(null, false)
    }
    return NativeReloadCheckpointTarget(
        forwarder = currentForwarder,
        followedReplacement = currentForwarder !== snapshottedForwarder,
    )
}

internal data class NativeReloadReplicaRestartReport(
    val expected: Int,
    val attached: Int,
    val failedPaths: List<String>,
    val liveProjects: Int,
    /**
     * GH #276: unattached paths whose registration is still converging -- the awaited
     * attach outlived its bounded wait and is still running, or a register retry is
     * armed. They are not attached yet, but nothing about them has failed.
     */
    val pendingPaths: List<String> = emptyList(),
) {
    val converged: Boolean
        get() = expected > 0 && expected == attached && failedPaths.isEmpty() && pendingPaths.isEmpty()

    /** Every expected path without an attached replica: failed first, then pending. */
    val unattachedPaths: List<String>
        get() = failedPaths + pendingPaths
}

internal data class NativeReloadReplicaHandoff(
    val projectDocuments: Map<Project, Set<String>>,
    val reloadSafe: Boolean,
    /**
     * `#steerreplicachurn`: whether the quiesce disposed the replica managers.
     * A capture that missed its deadline returns before disposing anything; the
     * live replicas must then be left alone, not re-registered.
     */
    val replicasTornDown: Boolean = true,
    /** `replicastrandreload`: the one document whose checkpoint refused the handoff. */
    val captureRefusal: NativeReloadCaptureRefusal? = null,
)

/**
 * `replicastrandreload`: why a native-generation checkpoint refused the handoff.
 *
 * The capture is all-or-nothing, so ONE document decides it. The old log line
 * said "every attached CRDT replica could not be checkpointed", which read as a
 * wholesale failure; on 2026-12-03 it was always one large document
 * (`triage.md`, 232k chars; `autotrader.md`, 1.4M chars) whose lane was still
 * running a controller-requested forced re-register (8-13 s) when the shared
 * 5 s capture deadline expired.
 */
internal data class NativeReloadCaptureRefusal(
    val filePath: String,
    val reason: String,
) {
    companion object {
        /** The shared deadline expired before this document's checkpoint was awaited. */
        const val DEADLINE_EXPIRED = "deadline_expired"
        /** This document's lane was still busy (e.g. a forced re-register) at the deadline. */
        const val LANE_BUSY = "document_lane_busy_past_deadline"
        /** The checkpoint task threw. */
        const val CHECKPOINT_ERROR = "checkpoint_error"
        /** The lane ran the checkpoint but no attached forwarder produced state. */
        const val NO_RESUME_STATE = "no_resume_state"
        /** The checkpoint wait was interrupted. */
        const val INTERRUPTED = "interrupted"
    }
}

/** `replicastrandreload`: the fail-closed line names the refusing document and its reason. */
internal fun nativeReloadCaptureRefusedLogLineUtil(
    refusal: NativeReloadCaptureRefusal?,
    retryDelayMs: Long?,
): String {
    val blocker =
        refusal?.let { " blocked_by=${it.filePath} reason=${it.reason}" }
            ?: " blocked_by=unknown"
    val retry = retryDelayMs?.let { " retry_in_ms=$it" } ?: " retry=exhausted"
    return "[native] reload failed closed; a CRDT replica checkpoint was unavailable, so the old " +
        "generation and every live replica were retained$blocker$retry"
}

/**
 * `#steerreplicachurn`: whether a native-reload attempt must rebuild the CRDT
 * replicas. Only a quiesce that actually disposed the managers requires it; a
 * quiesce that threw is treated as having disposed them, the conservative case.
 * Rebuilding replicas that were never torn down force-refreshed every open
 * document's registration on each failed-closed reload attempt.
 */
/**
 * `replicastrandreload`: the paused local flushes a refused native-reload
 * capture must re-arm, each at its current version. A path without a version
 * counter has no flush owed (its counter is removed exactly when its pending
 * marker is cleared).
 */
internal fun nativeReloadPausedFlushRearmUtil(
    pendingPaths: Collection<String>,
    versionOf: (String) -> Long?,
): List<Pair<String, Long>> =
    pendingPaths.toSortedSet().mapNotNull { path -> versionOf(path)?.let { path to it } }

internal fun nativeReloadReplicaRestartRequiredUtil(
    replicaQuiesceAttempted: Boolean,
    handoff: NativeReloadReplicaHandoff?,
): Boolean = replicaQuiesceAttempted && (handoff?.replicasTornDown ?: true)

internal fun nativeReloadReplicaRestartReport(
    expectedPaths: Collection<String>,
    attachedPaths: Collection<String>,
    liveProjects: Int = 0,
    pendingPaths: Collection<String> = emptyList(),
): NativeReloadReplicaRestartReport {
    val expected = expectedPaths.toSortedSet()
    val attached = attachedPaths.toSet()
    val pending = pendingPaths.toSet()
    val unattached = expected.filterNot(attached::contains)
    return NativeReloadReplicaRestartReport(
        expected = expected.size,
        attached = expected.count(attached::contains),
        failedPaths = unattached.filterNot(pending::contains),
        liveProjects = liveProjects,
        pendingPaths = unattached.filter(pending::contains),
    )
}

/**
 * GH #276: the native-reload restart report, taken from the replicas' state when it
 * is reported rather than from each awaited attach's bounded answer.
 *
 * The restart awaits each document's registration for at most the ordinary 750 ms
 * attach wait. A registration that outlives that wait keeps running (or its retry
 * fires) and attaches seconds later, often while the restart is still awaiting the
 * remaining documents -- yet the old report counted only the awaited answers, so a
 * reload whose 30 replicas had all attached logged `attached=26/30 failed=<4 paths>`.
 *
 * This recounts every expected path through [isAttached] at report time, then waits
 * at most [settleMillis] for the paths that are still converging ([isPending]: the
 * attach is in flight or a register retry is armed). It stops as soon as every path
 * is attached, or when two consecutive polls find unattached paths with nothing
 * converging (a retry firing hands off from its timer to its attach through one
 * editor-thread hop, so one poll can land between the two). What remains is reported
 * as `pending` when it is still converging and `failed` only when nothing will retry it.
 */
internal fun settledNativeReloadReplicaRestartReport(
    expectedPaths: Collection<String>,
    isAttached: (String) -> Boolean,
    isPending: (String) -> Boolean,
    settleMillis: Long,
    liveProjects: Int = 0,
    pollMillis: Long = NATIVE_RELOAD_REPLICA_SETTLE_POLL_MS,
    nowNanos: () -> Long = System::nanoTime,
    sleepMillis: (Long) -> Unit = { Thread.sleep(it) },
): NativeReloadReplicaRestartReport {
    val expected = expectedPaths.toSortedSet()
    val deadlineNanos = nowNanos() + TimeUnit.MILLISECONDS.toNanos(settleMillis.coerceAtLeast(0L))
    var idlePolls = 0
    while (true) {
        val attached = expected.filter(isAttached)
        val unattached = expected.filterNot(attached::contains)
        val pending = unattached.filter(isPending)
        idlePolls = if (pending.isEmpty()) idlePolls + 1 else 0
        val remainingMs = nativeReloadRemainingWaitMillis(deadlineNanos, nowNanos())
        if (unattached.isEmpty() || idlePolls >= 2 || remainingMs == null) {
            return nativeReloadReplicaRestartReport(
                expectedPaths = expected,
                attachedPaths = attached,
                liveProjects = liveProjects,
                pendingPaths = pending,
            )
        }
        try {
            sleepMillis(minOf(pollMillis.coerceAtLeast(1L), remainingMs))
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            return nativeReloadReplicaRestartReport(
                expectedPaths = expected,
                attachedPaths = expected.filter(isAttached),
                liveProjects = liveProjects,
                pendingPaths = expected.filter { !isAttached(it) && isPending(it) },
            )
        }
    }
}

/**
 * A native handoff must retain every replica it deregistered as a restart target.
 * The live editor observation may add a document opened during the handoff, but an
 * empty/lossy Remote Dev observation can never erase the known pre-handoff set.
 */
internal fun nativeReloadReplicaRestartPaths(
    handoffPaths: Collection<String>,
    observedPaths: Collection<String>,
): List<String> = (handoffPaths + observedPaths).toSortedSet().toList()

/**
 * Merge per-project replica restart reports into one whole-IDE report.
 *
 * A dynamic plugin load reattaches every open project at once, so the receipt the
 * package installer reads has to describe the IDE, not one project.
 */
internal fun mergeReplicaRestartReports(
    reports: List<NativeReloadReplicaRestartReport>,
): NativeReloadReplicaRestartReport =
    NativeReloadReplicaRestartReport(
        expected = reports.sumOf { it.expected },
        attached = reports.sumOf { it.attached },
        failedPaths = reports.flatMap { it.failedPaths },
        liveProjects = reports.sumOf { it.liveProjects },
        pendingPaths = reports.flatMap { it.pendingPaths },
    )

/**
 * `#jbupgradereattach`: one-line, classloader-safe receipt for the package installer.
 *
 * This is a receipt, never a verdict. The upgrade verdict is already decided by the
 * time it is produced -- the replacement bytes are installed and a fresh descriptor of
 * the expected version is live. Pending paths stay last in the text so a path
 * containing `:` cannot be mistaken for another field.
 */
internal fun dynamicLoadReattachReceipt(report: NativeReloadReplicaRestartReport): String {
    val documents = "documents=${report.attached}/${report.expected}"
    if (report.expected == 0) {
        return "$documents:state=no-open-documents:live_projects=${report.liveProjects}"
    }
    val unattached = report.unattachedPaths
    if (unattached.isEmpty()) return documents
    val pending = unattached.joinToString(",") { path ->
        path.replace('\n', ' ').replace('\r', ' ')
    }
    return "$documents:pending=$pending"
}
private const val CRDT_EDT_WARN_MS = 50L

/** Threshold-only `[crdt-perf]` phases of one `remote-apply-edt` callback. */
internal const val REMOTE_APPLY_PHASE_VFS_REFRESH = "remote-apply-vfs-refresh"
internal const val REMOTE_APPLY_PHASE_BASELINE = "remote-apply-baseline"
internal const val REMOTE_APPLY_PHASE_MUTATION = "remote-apply-mutation"
internal const val REMOTE_APPLY_PHASE_VIEW = "remote-apply-view-restore"

/**
 * Elapsed milliseconds for the four UI-thread phases of one remote document apply.
 * A phase is worth a warning only when it crosses the EDT threshold; the total
 * callback line stays separate.
 */
internal data class RemoteApplyPhaseMillis(
    val vfsRefresh: Long,
    val baselineValidation: Long,
    val documentMutation: Long,
    val viewRestoration: Long,
) {
    fun dominant(): String {
        val ranked = listOf(
            REMOTE_APPLY_PHASE_VFS_REFRESH to vfsRefresh,
            REMOTE_APPLY_PHASE_BASELINE to baselineValidation,
            REMOTE_APPLY_PHASE_MUTATION to documentMutation,
            REMOTE_APPLY_PHASE_VIEW to viewRestoration,
        )
        return ranked.maxBy { it.second }.first
    }
}

internal fun remoteApplyPhaseMillis(
    vfsRefreshNanos: Long,
    baselineValidationNanos: Long,
    documentMutationNanos: Long,
    viewRestorationNanos: Long,
): RemoteApplyPhaseMillis = RemoteApplyPhaseMillis(
    vfsRefresh = TimeUnit.NANOSECONDS.toMillis(vfsRefreshNanos),
    baselineValidation = TimeUnit.NANOSECONDS.toMillis(baselineValidationNanos),
    documentMutation = TimeUnit.NANOSECONDS.toMillis(documentMutationNanos),
    viewRestoration = TimeUnit.NANOSECONDS.toMillis(viewRestorationNanos),
)
private const val CRDT_AWAIT_ATTACH_TIMEOUT_MS = 750L
private const val EDITOR_CAPTURE_CUT_ATTEMPTS = 20
private const val EDITOR_CAPTURE_CUT_RETRY_MS = 5L
private const val UNFORWARDED_OPERATOR_TEXT_CONFIRM_MS = 1_000L
private const val DYNAMIC_PLUGIN_ATTACH_RECEIPT_TIMEOUT_MS = 15_000L
private const val CRDT_AWAIT_CLOSE_PUBLISH_TIMEOUT_MS = 2_000L
private const val CRDT_AWAIT_PERSIST_CURRENT_TIMEOUT_MS = 5_000L
private const val CRDT_REGISTER_FAILURE_BASE_BACKOFF_MS = 1_000L
private const val CRDT_REGISTER_FAILURE_MAX_BACKOFF_MS = 30_000L
// A human typing burst should become one ordered durable CRDT publication,
// rather than paying push + broadcast + projection round trips per character.
internal const val LOCAL_EDITOR_FLUSH_QUIET_MS = 250L
private const val LOCAL_EDITOR_RETRY_BASE_MS = 250L
private const val LOCAL_EDITOR_RETRY_MAX_MS = 30_000L
private const val CRDT_DRAIN_NOOP_RESCHEDULE_BASE_BACKOFF_MS = 100L

/**
 * `#ctrlkillreregister` Tier 3: minimum gap between whole-editor missing-replica
 * pulls. A controller kill makes every open document report transport loss at once,
 * and one pull already answers for all of them.
 */
private const val PEER_REPLICA_PULL_MIN_INTERVAL_MS = 5_000L
// `#crdt-drain-idle-quiet`: back off work that arrived while a no-op drain was
// already running. The resume callback must consume that retained work without
// manufacturing another drain-all request; doing so turns one overlap into a
// permanent workspace-wide socket polling loop.
private const val CRDT_DRAIN_NOOP_RESCHEDULE_MAX_BACKOFF_MS = 30_000L
private const val CRDT_IDLE_WORKER_WARN_MS = 1_000L
private const val CRDT_DRAIN_BACKOFF_REASON = "backoff-resume"
private const val PROJECTION_RECOVERY_REREGISTER_MIN_INTERVAL_MS = 5_000L
// Delivery routability is a component-level fact, not merely an IDE-process
// fact. Refresh from the same serialized executor that pulls/applies/ACKs CRDT
// deliveries: if that worker stalls, this heartbeat stalls too and Rust stops
// targeting it while continuing to protect its possibly-unsaved buffer.

private data class RemoteEditorEffectToken(
    val generation: Long,
    val endpoint: CrdtReplicaForwarder,
)

internal fun remoteEditorEffectTokenCurrentUtil(
    tokenGeneration: Long,
    liveGeneration: Long?,
    endpointMatches: Boolean,
    endpointBacked: Boolean,
): Boolean =
    liveGeneration == tokenGeneration &&
        endpointMatches &&
        endpointBacked

/** A retained delivery frontier owns the retry cadence. File-watcher and editor
 * events may add work while backoff is active, but must not bypass that gate
 * and hammer the controller with the same unresolved projection. */
internal fun shouldStartRemoteDrainUtil(backoffScheduled: Boolean): Boolean = !backoffScheduled

/**
 * `#crdtpushdrain`: a controller-published CRDT remote event is positive evidence
 * that the CP already holds a frontier for this document, so it must bypass the
 * speculative no-op drain backoff instead of being suppressed by it.
 *
 * The no-op backoff (see [scheduleRemoteDrainAfterBackoff]) exists to stop a
 * *self-driven* drain spin when there is nothing to pull; on an idle document it
 * climbs to [CRDT_DRAIN_NOOP_RESCHEDULE_MAX_BACKOFF_MS]. That is exactly the state a
 * document sits in when the operator triggers Compact Exchange, so every
 * controller projection event drains eagerly. The controller's keyed retained
 * Lazily projection provides the coalescing boundary.
 */
internal fun shouldUrgentDrainForRemoteEventUtil(@Suppress("UNUSED_PARAMETER") reasonToken: String?): Boolean = true

/** A registration refused because the owning controller names another generation's endpoint. */
internal fun registerFailureNeedsLivenessRepublishUtil(reason: String?): Boolean =
    reason?.contains("replica_register_stale_editor_endpoint") == true

/** A copied session identity cannot become valid by retrying the same path. */
internal fun terminalReplicaRegistrationRefusalUtil(reason: String?): Boolean =
    reason == "controller_refused: duplicate_session_identity"

internal const val STALE_ENDPOINT_REGISTER_RETRY_MS = 1_000L

/**
 * #jbrejectlog: name why a `deliver_crdt_remote` event is refused before any
 * replica work runs, or null when it is admitted. The receipt the controller
 * sees is a bare `rejected`, so the plugin log is the only place this can be read.
 */
internal fun crdtRemoteAdmissionRejectReasonUtil(
    file: String?,
    editorId: String?,
    thisEditorId: String,
): String? = when {
    file == null -> "missing_file"
    editorId == null -> "missing_editor_id"
    editorId != thisEditorId -> "editor_id_mismatch"
    else -> null
}

/**
 * #jbrejectlog: name which piece of editor state a recovery re-register could
 * not capture, or null when everything it needs is present.
 */
internal fun replicaRecoveryCaptureMissReasonUtil(
    projectDisposed: Boolean,
    managerPresent: Boolean,
    filePresent: Boolean,
    documentPresent: Boolean,
): String? = when {
    projectDisposed -> "project_disposed"
    !managerPresent -> "no_replica_manager"
    !filePresent -> "file_not_found"
    !documentPresent -> "no_document"
    else -> null
}

/**
 * GH #297: whether a recovery capture miss is a terminal refusal.
 *
 * A live project can temporarily have no replica manager while the native reload
 * coordinator swaps generations and rebuilds the managers. The editor still owns
 * the open document in that interval, so answering `rejected` would falsely prove
 * that the endpoint stopped serving it. Report that one shape as `deferred`; the
 * controller's bounded retry loop remains the owner of the retry. Other capture
 * misses are stable editor facts and remain terminal rejections.
 */
internal fun replicaRecoveryCaptureMissIsDeferredUtil(cause: String?): Boolean =
    cause == "no_replica_manager"

/**
 * #jbmanagerbyfile: which replica manager serves a file-scoped request. The manager
 * already holding the file's replica wins; then [preferred] (the requesting project's
 * own manager); otherwise null, and the caller falls back to project ownership.
 */
internal fun <M> selectReplicaManagerUtil(
    candidates: List<M>,
    preferred: M?,
    holdsReplica: (M) -> Boolean,
): M? {
    if (preferred != null && holdsReplica(preferred)) return preferred
    return candidates.firstOrNull(holdsReplica) ?: preferred
}

/** Only the controller's typed missing-membership recovery may republish editor state. */
internal fun shouldReregisterForRemoteEventUtil(reasonToken: String?): Boolean =
    reasonToken == "editor_replica_reregister"

/**
 * `#jetbrainsreplicaloops`: the controller spent its replica-rebuild budget on
 * one retained native save that this editor keeps refusing, so the visible
 * buffer, not the replica, diverges. This typed event is the only thing that
 * licenses rolling that buffer forward onto controller canonical in place.
 */
internal fun shouldRollVisibleForwardForRemoteEventUtil(reasonToken: String?): Boolean =
    reasonToken == VISIBLE_ROLL_FORWARD_REASON_TOKEN

internal const val VISIBLE_ROLL_FORWARD_REASON_TOKEN = "editor_visible_roll_forward"

/** What one controller roll-forward request does, decided from exact hashes. */
internal enum class VisibleRollForwardDecision(val token: String) {
    /** Publish the visible buffer onto the fenced canonical. */
    RollForward("roll_forward"),
    /** The replica already holds the visible cut; only its publish receipt is missing. */
    RepublishPending("republish_pending"),
    /** Canonical already is the visible buffer: nothing to roll forward. */
    AlreadyConverged("already_converged"),
    /** Canonical is no longer the content the controller proved exhausted. */
    CanonicalMoved("canonical_moved"),
    /** The replica has not caught up with that canonical yet; drain first. */
    ReplicaBehind("replica_behind_canonical"),
    /** A remote apply is mutating the buffer right now. */
    RemoteApplyInFlight("remote_apply_in_flight"),
    /** No consistent read-locked cut of the visible buffer was available. */
    VisibleUnavailable("visible_unavailable"),
    /** The operator's buffer fails the template-structure guard; it stays held. */
    VisibleStructureInvalid("visible_structure_invalid"),
    /**
     * `#acceptedwriterollforward`: the controller's op record names the visible buffer as a
     * stale copy of writes the binary already accepted. Publishing it would delete them, so the
     * fenced canonical is projected onto the buffer instead.
     */
    VisibleLacksAcceptedWrites("visible_lacks_accepted_writes"),
}

/**
 * What the synchronous socket receipt may claim about a visible roll-forward.
 *
 * `Applied` means the serialized document lane proved the exact visible cut is
 * canonical and projected. Publishing the cut into a local replica is not that
 * proof: the controller can still retain the older canonical while the remote
 * drain is pending. `Deferred` means the request was safe to retry but did not
 * cross that boundary. In particular, merely scheduling work or publishing a
 * local CRDT update is never `Applied`: the controller spends its bounded
 * per-content attempt only after the editor has completed the decision.
 */
internal enum class VisibleRollForwardResult {
    Applied,
    Deferred,
    Rejected,
}

/**
 * `#jetbrainsreplicaloops`: the in-place roll-forward is safe only for the exact
 * canonical the controller named (a stale request describes a state that has
 * moved), only from a replica that holds that canonical (the single splice is
 * computed against it), only from a complete visible cut, and only when that
 * cut is a well-formed document. Every other case declines and leaves the
 * buffer exactly as the operator left it.
 */
internal fun visibleRollForwardDecisionUtil(
    expectedCanonicalHash: String,
    canonicalHash: String?,
    replicaHash: String?,
    visibleHash: String?,
    visibleStructureExact: Boolean,
    remoteApplyInFlight: Boolean,
    visibleIsAcceptedAncestor: Boolean = false,
): VisibleRollForwardDecision = when {
    visibleHash == null -> VisibleRollForwardDecision.VisibleUnavailable
    canonicalHash == visibleHash && replicaHash == visibleHash -> VisibleRollForwardDecision.AlreadyConverged
    canonicalHash == visibleHash -> VisibleRollForwardDecision.ReplicaBehind
    canonicalHash == null || !canonicalHash.equals(expectedCanonicalHash, ignoreCase = true) ->
        VisibleRollForwardDecision.CanonicalMoved
    remoteApplyInFlight -> VisibleRollForwardDecision.RemoteApplyInFlight
    replicaHash == visibleHash -> VisibleRollForwardDecision.RepublishPending
    replicaHash != canonicalHash -> VisibleRollForwardDecision.ReplicaBehind
    visibleIsAcceptedAncestor -> VisibleRollForwardDecision.VisibleLacksAcceptedWrites
    !visibleStructureExact -> VisibleRollForwardDecision.VisibleStructureInvalid
    else -> VisibleRollForwardDecision.RollForward
}

/**
 * Whether a recovery re-register may start now, or a recent/running one already
 * answers the request.
 *
 * `#idealagreregisterloop`: the interval used to run from the START of the last
 * forced re-register only. A full re-register of a 2.4 MB session document took
 * 10-40 s in the IDE (a 15.8 MB bootstrap plus a whole-graph projection), so the
 * 5 s window had expired long before that attach finished. Every controller
 * request that arrived meanwhile passed the gate and queued ANOTHER full attach
 * on the document's serial worker; each of those new members could not ack while
 * its own attach ran, so the controller released it and asked again. Measured
 * 2026-12-11 on `tasks/sdk/sdk-dev.md`: 89 forced attaches in one hour, run
 * back-to-back (14:37:42-14:39:19 was eight consecutive 10-20 s attaches), about
 * 1300 s of attach work per hour inside the IDE process.
 *
 * An attach already queued or running IS the rebuild the controller asked for,
 * so a request that arrives while one is in flight coalesces into it, and the
 * interval counts from whichever of the last start or the last successful
 * completion is later. The controller still owns the retry: a coalesced request
 * answers `deferred`, and it asks again only if the member still does not
 * converge.
 */
internal fun projectionRecoveryReregisterDueUtil(
    lastStartedMs: Long?,
    nowMs: Long,
    minIntervalMs: Long = PROJECTION_RECOVERY_REREGISTER_MIN_INTERVAL_MS,
    attachInFlight: Boolean = false,
    lastCompletedMs: Long? = null,
): Boolean {
    if (attachInFlight) return false
    val last = listOfNotNull(lastStartedMs, lastCompletedMs).maxOrNull()
    return last == null ||
        nowMs < last ||
        nowMs - last >= minIntervalMs
}

@Suppress("UNUSED_PARAMETER")
internal fun shouldProjectVisibleRemoteDeliveryUtil(
    editorText: String?,
    targetText: String,
    diskPersisted: Boolean,
): Boolean = editorText == targetText

internal enum class RemotePersistReconciliation {
    Persisted,
    PersistedEditorNormalization,
    RollbackToBefore,
    PreserveAdvancedEditor,
}

/**
 * A failed save is transactional only while both observable planes still prove
 * the attempted mutation. Roll back when the editor remains at the remote
 * target and disk remains at the exact pre-apply text; otherwise preserve the
 * advanced plane and fail closed.
 */
internal fun remotePersistReconciliationUtil(
    beforeText: String,
    targetText: String,
    editorAfterSave: String,
    diskAfterSave: String?,
): RemotePersistReconciliation = when {
    editorAfterSave == targetText && diskAfterSave == targetText ->
        RemotePersistReconciliation.Persisted
    editorAfterSave == targetText && diskAfterSave == beforeText ->
        RemotePersistReconciliation.RollbackToBefore
    diskAfterSave != null && editorAfterSave == diskAfterSave ->
        RemotePersistReconciliation.PersistedEditorNormalization
    else -> RemotePersistReconciliation.PreserveAdvancedEditor
}

internal data class ReplicaRegistrationRetryProjection(
    val failureCount: Int,
    val retryAfterMs: Long,
    val backoffMs: Long,
)

/**
 * `#implementlazilyowned` (plan step 7): the registration retry projection of the
 * [refusalCount]-th refused registration, where the count is the Lazily failure ledger's attempt
 * number ([EffectFailureLedger]). Only the pace curve is the plugin's.
 */
internal fun nextReplicaRegistrationRetryProjection(
    refusalCount: Int,
    nowMs: Long,
    baseBackoffMs: Long = CRDT_REGISTER_FAILURE_BASE_BACKOFF_MS,
    maxBackoffMs: Long = CRDT_REGISTER_FAILURE_MAX_BACKOFF_MS,
): ReplicaRegistrationRetryProjection {
    val failureCount = refusalCount.coerceIn(1, 16)
    val step = (failureCount - 1).coerceAtLeast(0).coerceAtMost(15)
    val multiplier = 1L shl step
    val backoffMs =
        if (baseBackoffMs >= maxBackoffMs || baseBackoffMs > Long.MAX_VALUE / multiplier) {
            maxBackoffMs
        } else {
            (baseBackoffMs * multiplier).coerceAtMost(maxBackoffMs)
        }
    return ReplicaRegistrationRetryProjection(
        failureCount = failureCount,
        retryAfterMs = nowMs + backoffMs,
        backoffMs = backoffMs,
    )
}

internal fun replicaRegistrationAttemptDueUtil(
    projection: ReplicaRegistrationRetryProjection?,
    nowMs: Long,
): Boolean = projection == null || nowMs >= projection.retryAfterMs

/**
 * The surfaced-hold dedup key. A hold logged beside a live replica and a
 * hold with no attached replica are different operator facts, so the second still notifies.
 */
internal fun surfacedAttachFailureKeyUtil(reason: String, liveReplicaAttached: Boolean): String =
    if (liveReplicaAttached) "live_replica_attached:$reason" else reason

internal fun shouldSurfaceRegisterFailureUtil(
    failureCount: Int,
    needsOperatorSurface: Boolean,
    surfacedReason: String?,
    reason: String,
): Boolean =
    failureCount == 1 &&
        needsOperatorSurface &&
        surfacedReason != reason

private data class RemotePersistOutcome(
    val diskPersisted: Boolean,
    val editorTextForProjection: String?,
    val editorNormalizedText: String? = null,
)

internal enum class TemplateStructureProjectionState {
    Exact,
    RepairRequired,
    Invalid,
}

internal fun templateStructureProjectionStateUtil(
    text: String,
    normalized: String?,
): TemplateStructureProjectionState = when {
    normalized == null -> TemplateStructureProjectionState.Invalid
    normalized == text -> TemplateStructureProjectionState.Exact
    else -> TemplateStructureProjectionState.RepairRequired
}

internal fun remoteReplaceStructureAcceptedUtil(
    remoteState: TemplateStructureProjectionState,
): Boolean = remoteState == TemplateStructureProjectionState.Exact

internal enum class RemoteTemplateProjectionDecision {
    QueueRemote,
    RecoverEditorBaseline,
    RetryFailClosed,
}

internal fun remoteTemplateProjectionDecisionUtil(
    remoteState: TemplateStructureProjectionState,
    editorState: TemplateStructureProjectionState?,
    editorMatchesExpected: Boolean,
    recoveryInFlight: Boolean,
): RemoteTemplateProjectionDecision = when {
    remoteState == TemplateStructureProjectionState.Exact ->
        RemoteTemplateProjectionDecision.QueueRemote
    !recoveryInFlight &&
        editorState == TemplateStructureProjectionState.Exact &&
        editorMatchesExpected ->
        RemoteTemplateProjectionDecision.RecoverEditorBaseline
    else -> RemoteTemplateProjectionDecision.RetryFailClosed
}

internal enum class ReplicaBaselineDecision {
    ApplyRemote,
    ApplyRemoteRepair,
    ProjectRemoteTarget,
    RebootstrapVisibleRemoteTarget,
    ReplayRemoteTarget,
    RealignShadow,
    RetryFailClosed,
}

internal fun matchingRemoteTargetGenerationUtil(
    updates: List<ReplicaRemoteUpdate>,
    contentHash: String?,
): Long? =
    contentHash?.let { targetHash ->
        updates
            .asSequence()
            .filter { it.expectedContentHash == targetHash }
            .maxOfOrNull { it.generation }
    }

/**
 * The visible editor is the operator-authoritative plane. A save or a stale
 * native replica must never turn that text into a second logical mutation or
 * project an older replica snapshot over it.
 */
internal fun replicaBaselineDecisionUtil(
    editorState: TemplateStructureProjectionState?,
    editorMatchesExpected: Boolean,
    replicaMatchesExpected: Boolean,
    replicaMatchesEditor: Boolean,
    editorMatchesRemoteTarget: Boolean,
    replicaMatchesRemoteTarget: Boolean,
    recoveryInFlight: Boolean,
    canonicalProjectionRetained: Boolean = false,
): ReplicaBaselineDecision = when {
    recoveryInFlight ->
        ReplicaBaselineDecision.RetryFailClosed
    editorMatchesRemoteTarget && replicaMatchesEditor ->
        ReplicaBaselineDecision.ProjectRemoteTarget
    editorMatchesRemoteTarget ->
        ReplicaBaselineDecision.RebootstrapVisibleRemoteTarget
    canonicalProjectionRetained && replicaMatchesRemoteTarget ->
        ReplicaBaselineDecision.ReplayRemoteTarget
    canonicalProjectionRetained && replicaMatchesExpected ->
        ReplicaBaselineDecision.ApplyRemote
    canonicalProjectionRetained ->
        ReplicaBaselineDecision.RetryFailClosed
    editorMatchesExpected && replicaMatchesRemoteTarget ->
        ReplicaBaselineDecision.ReplayRemoteTarget
    editorState != TemplateStructureProjectionState.Exact && editorMatchesExpected ->
        ReplicaBaselineDecision.ApplyRemoteRepair
    editorState != TemplateStructureProjectionState.Exact ->
        ReplicaBaselineDecision.RetryFailClosed
    editorMatchesExpected && replicaMatchesExpected -> ReplicaBaselineDecision.ApplyRemote
    replicaMatchesEditor -> ReplicaBaselineDecision.RealignShadow
    else -> ReplicaBaselineDecision.RetryFailClosed
}

internal enum class LocalReplicaBaselineDecision {
    ForwardLocal,
    RebootstrapCanonicalThenForward,
}

/**
 * `#steerreplicachurn`: a captured local delta rebased onto [canonicalText] may
 * be forwarded on the endpoint that is already attached exactly when that
 * endpoint's replica text IS that canonical generation and the operator has not
 * typed since the captured cut. Otherwise recovery re-registers from canonical.
 */
internal fun capturedRebaseCanReuseEndpointUtil(
    endpointReplicaText: String?,
    canonicalText: String,
    visibleEditorText: String?,
    capturedVisibleText: String,
): Boolean = endpointReplicaText == canonicalText && visibleEditorText == capturedVisibleText

internal fun localReplicaBaselineDecisionUtil(
    replicaShadow: ReplicaShadow?,
    capturedBase: ReplicaShadow,
): LocalReplicaBaselineDecision =
    if (replicaShadow?.matches(capturedBase) == true) {
        LocalReplicaBaselineDecision.ForwardLocal
    } else {
        LocalReplicaBaselineDecision.RebootstrapCanonicalThenForward
    }

/**
 * `#captureddeltalivelock`: how many local-flush retries an unacknowledged local
 * delta waits for its controller receipt before recovery falls back to the
 * canonical rebase of the whole captured burst. With the retry backoff this is
 * roughly half a minute.
 */
internal const val UNDURABLE_LOCAL_FORWARD_SETTLE_ATTEMPTS = 8

/** `#captureddeltalivelock`: the outcome of settling an unacknowledged local delta. */
internal sealed interface UndurableLocalForwardSettlement {
    /** The checkpoint no longer describes the retained burst; forward that burst unchanged. */
    data object NotApplicable : UndurableLocalForwardSettlement

    /** Canonical does not carry the delta yet; retain the whole burst and retry. */
    data object Pending : UndurableLocalForwardSettlement

    /**
     * The bounded wait expired without proof. Fall back to rebasing the whole
     * burst from the retained shadow, which is the correct base when the
     * controller really never received the delta.
     */
    data object Abandoned : UndurableLocalForwardSettlement

    /**
     * Canonical carries the delta. The shadow advances to [settledShadow] (the
     * text the delta produced) and only [remaining], the splices typed after it,
     * are still owed.
     */
    data class Settled(
        val settledShadow: String,
        val remaining: List<CapturedLocalEditorEdit>,
    ) : UndurableLocalForwardSettlement
}

/**
 * `#captureddeltalivelock`: decide what an unacknowledged local delta means for
 * the retained captured burst.
 *
 * Live 2026-10-15 (agent-doc-bugs.md, load average ~115): the replica applied a
 * 61-splice burst and published it, the durable push timed out client-side, and
 * the controller ingested the frame five seconds later. The manager kept the
 * shadow at the pre-burst text and re-queued the burst, the operator kept
 * typing behind it, and every retry rebased `shadow -> burst + later typing`
 * onto a canonical that already held the burst. The rebase correctly refused
 * ("canonical already carries captured operator text"), so the
 * stale-native-baseline recovery repeated every 30 s for 54 minutes, and the
 * response written later was never projected into the visible buffer.
 *
 * The checkpoint records exactly which captured splices the replica applied.
 * Once canonical provably carries them ([canonicalCarriesCheckpoint]), the shadow
 * is that burst's result and only the later splices are rebased. Proof is
 * required, never assumed, so a delta the controller truly lost is still
 * rebased from the original shadow. The wait is bounded by
 * [UNDURABLE_LOCAL_FORWARD_SETTLE_ATTEMPTS].
 */
internal fun undurableLocalForwardSettlementUtil(
    checkpointShadow: String,
    checkpointCapturedEdits: List<CapturedLocalEditorEdit>,
    checkpointResultText: String,
    checkpointEpoch: Long,
    currentEpoch: Long,
    shadow: String?,
    capturedEdits: List<CapturedLocalEditorEdit>,
    attempts: Int,
    canonicalCarriesCheckpoint: () -> Boolean,
): UndurableLocalForwardSettlement {
    val owed = checkpointCapturedEdits.size
    if (
        shadow != checkpointShadow ||
        currentEpoch != checkpointEpoch ||
        capturedEdits.size < owed ||
        capturedEdits.subList(0, owed) != checkpointCapturedEdits
    ) {
        return UndurableLocalForwardSettlement.NotApplicable
    }
    if (canonicalCarriesCheckpoint()) {
        return UndurableLocalForwardSettlement.Settled(checkpointResultText, capturedEdits.drop(owed))
    }
    return if (attempts + 1 >= UNDURABLE_LOCAL_FORWARD_SETTLE_ATTEMPTS) {
        UndurableLocalForwardSettlement.Abandoned
    } else {
        UndurableLocalForwardSettlement.Pending
    }
}

/**
 * The doubling pace shared by the deferred-write replay, template-guard recovery, and no-op
 * drain retries: `failureCount` 1 waits [CRDT_DRAIN_NOOP_RESCHEDULE_BASE_BACKOFF_MS], each later
 * one doubles, capped at [CRDT_DRAIN_NOOP_RESCHEDULE_MAX_BACKOFF_MS].
 */
internal fun crdtDoublingBackoffMsUtil(failureCount: Int): Long {
    val shifted = 1L shl minOf(failureCount.coerceAtLeast(1) - 1, 12)
    return minOf(
        CRDT_DRAIN_NOOP_RESCHEDULE_BASE_BACKOFF_MS * shifted,
        CRDT_DRAIN_NOOP_RESCHEDULE_MAX_BACKOFF_MS,
    )
}

/**
 * `#idedeferredspin`: timer-driven retries one registration's deferred-write replay gets.
 *
 * Each replay attempt runs the native post-register projection on the document's lane. On
 * 2026-12-04 (`sdk-dev.md`, 990 KB) one attempt took about 90 s, so by the time it returned
 * the controller canonical had moved past the editor cut it was computed against, the
 * compare-and-swap refused it (`post-register-projection-unavailable`), and the retry started
 * the same work again with no end. The retained intent is durable in the controller, so
 * stopping loses nothing: the next registration of the document gets a fresh budget.
 * Eight doubling retries span about 25 s.
 */
internal const val DEFERRED_WRITE_REPLAY_MAX_RETRIES = 8

/**
 * Delay before deferred-write replay retry [failureCount], or `null` once the
 * registration's [DEFERRED_WRITE_REPLAY_MAX_RETRIES] are spent and the replay must stop.
 */
internal fun deferredWriteReplayRetryDelayMsUtil(failureCount: Int): Long? =
    if (failureCount > DEFERRED_WRITE_REPLAY_MAX_RETRIES) {
        null
    } else {
        crdtDoublingBackoffMsUtil(failureCount)
    }

internal fun localEditorRetryDelayMsUtil(failureCount: Int): Long {
    val exponent = (failureCount.coerceAtLeast(1) - 1).coerceAtMost(12)
    return (LOCAL_EDITOR_RETRY_BASE_MS * (1L shl exponent))
        .coerceAtMost(LOCAL_EDITOR_RETRY_MAX_MS)
}

internal data class CapturedLocalEditorEdit(
    val offsetUtf16: Int,
    val oldFragment: String,
    val newFragment: String,
    val projectionEpoch: Long,
    /**
     * `#splicebaselength`: the UTF-16 length of the IntelliJ Document immediately
     * before this splice, or -1 when unknown (synthesised splices from older
     * call sites). A pure insertion carries no range text to mismatch, so its
     * offset alone cannot prove it is being replayed against the text it was
     * typed into. The pre-edit length can: a shadow that lacks text the editor
     * holds (a response the editor applied but the replica never received) has
     * a different length, and the splice is refused instead of landing that many
     * characters away from where the operator typed it.
     */
    val beforeLengthUtf16: Int = -1,
    /**
     * `#agentpatchlineage`: the agent patch (IPC `patch_id`) most recently applied
     * to this Document before the splice was typed, or null when none is known.
     * The splice's base therefore includes that patch's text. If the shadow does
     * not, the splice is rebased past exactly that patch or held — never replayed
     * at shifted offsets.
     */
    val agentLineage: String? = null,
    /**
     * Bounded focus/caret evidence captured with the exact IntelliJ DocumentEvent. It is retained
     * through retries so the durable local-delta receipt can distinguish a selection-shaped edit
     * from a one-character insertion without guessing that either one was corruption.
     */
    val inputEvidence: EditorInputEvidence? = null,
)

internal fun editorInputReceiptUtil(
    edits: List<CapturedLocalEditorEdit>,
    fragmentHash: (String) -> String,
): String? {
    val evidenced = edits.filter { it.inputEvidence != null }
    if (evidenced.isEmpty()) return null
    return evidenced.joinToString(separator = ";", prefix = "input_events=", limit = 16, truncated = ";more") { edit ->
        val evidence = edit.inputEvidence!!
        val oldLength = edit.oldFragment.length
        val newLength = edit.newFragment.length
        "${evidence.eventId}:shape=${editorInputEditShapeUtil(oldLength, newLength).wireName}" +
            ",range=${edit.offsetUtf16}..${edit.offsetUtf16 + oldLength}" +
            ",old_chars=$oldLength,new_chars=$newLength" +
            ",old_hash=${fragmentHash(edit.oldFragment)},new_hash=${fragmentHash(edit.newFragment)}" +
            ",epoch=${edit.projectionEpoch},lineage=${edit.agentLineage ?: "none"}" +
            ",focus=${evidence.editorFocused},focus_owner=${evidence.focusOwnerClass}" +
            ",writable=${evidence.documentWritable}" +
            ",post_caret=${evidence.postCaretOffset}" +
            ",post_selection=${evidence.postSelectionStart}..${evidence.postSelectionEnd}" +
            ",dispatch=${evidence.dispatchEventClass}:${evidence.dispatchEventId}" +
            ",modifiers=${evidence.dispatchModifiers}"
    }
}

/**
 * `#agentpatchlineage`: identity of the last agent-applied (non-operator)
 * mutation of a Document: the IPC patch id and the exact text it produced.
 */
internal data class AgentMutationLineage(
    val patchId: String,
    val postTextHash: String,
    val postLength: Int,
)

internal fun agentLineageTextHashUtil(text: String): String =
    java.security.MessageDigest.getInstance("SHA-256")
        .digest(text.toByteArray(Charsets.UTF_8))
        .joinToString("") { "%02x".format(it) }

/**
 * `#agentpatchlineage`: rebase operator splices typed AFTER agent patch
 * [lineage] onto a [shadow] that never received that patch.
 *
 * Live 2026-10-09 (contracts.md): a socket patch put a 668-char response into
 * the IntelliJ Document, but neither the shadow nor the replica received it.
 * The operator then typed a queue line; its pure-insert splices validated
 * against the response-less shadow (no range text to mismatch) and landed 769
 * chars further down, inside a backlog item, in the replica and the canonical.
 *
 * [visible] is a read-locked editor cut and [edits] are every splice captured
 * up to that cut (oldest first). Undoing them from [visible] must reproduce the
 * exact text [lineage] produced; the difference between that text and [shadow]
 * is then the missing agent patch `P`. Each operator splice is transformed
 * through `P`: entirely before it keeps its offset, entirely after it shifts by
 * `P`'s length change, and one that overlaps `P` cannot be rebased. Answers the
 * batch that applies ONLY the operator's splices to [shadow] — the agent text
 * stays the controller's to fold (`#appliedresponsefold`), so nothing is
 * inserted twice — or null when lineage cannot be proven (the caller holds the
 * splices and waits for the missing base).
 */
internal fun rebaseOperatorEditsPastAgentPatchUtil(
    shadow: String,
    visible: String,
    edits: List<CapturedLocalEditorEdit>,
    lineage: AgentMutationLineage?,
): PreparedLocalEditorBatch? {
    if (lineage == null || edits.isEmpty()) return null
    if (edits.any { it.agentLineage != lineage.patchId }) return null
    var base = visible
    for (edit in edits.asReversed()) {
        base = reconstructLocalEditorBaseTextUtil(base, edit) ?: return null
    }
    if (base.length != lineage.postLength || agentLineageTextHashUtil(base) != lineage.postTextHash) {
        return null
    }
    val patch = singleSpliceCapturedEditUtil(shadow, base, 0L) ?: return null
    var patchOffset = patch.offsetUtf16
    val patchInsertLength = patch.newFragment.length
    val patchDelta = patch.newFragment.length - patch.oldFragment.length
    var shadowLength = shadow.length
    val rebased = ArrayList<CapturedLocalEditorEdit>(edits.size)
    for (edit in edits) {
        val start = edit.offsetUtf16
        val end = start + edit.oldFragment.length
        val patchEnd = patchOffset + patchInsertLength
        val offset =
            when {
                end <= patchOffset -> {
                    patchOffset += edit.newFragment.length - edit.oldFragment.length
                    start
                }
                start >= patchEnd -> start - patchDelta
                else -> return null
            }
        rebased.add(
            edit.copy(
                offsetUtf16 = offset,
                beforeLengthUtf16 = shadowLength,
            ),
        )
        shadowLength += edit.newFragment.length - edit.oldFragment.length
    }
    val batch = prepareLocalEditorEditsUtil(shadow, rebased) ?: return null
    // Proof: the agent patch re-applied over the rebased operator text must
    // reproduce the visible editor text exactly.
    val operatorText = batch.resultingText
    val patchedEnd = patchOffset + patch.oldFragment.length
    if (patchedEnd > operatorText.length ||
        operatorText.substring(patchOffset, patchedEnd) != patch.oldFragment
    ) {
        return null
    }
    val withPatch = operatorText.substring(0, patchOffset) + patch.newFragment + operatorText.substring(patchedEnd)
    return batch.takeIf { withPatch == visible }
}

/**
 * `#splicebaselength`: true when [edits] were captured against a document whose
 * length differs from [before] at the point each splice applies. The batch then
 * cannot be replayed onto [before] by offset; the caller must roll the visible
 * editor text forward instead (editor text is the base).
 */
internal fun localEditorSpliceBaseLengthMismatchUtil(
    before: String,
    edits: List<CapturedLocalEditorEdit>,
): Boolean = localEditorSpliceBaseLengthMismatchUtil(before.length, edits)

/**
 * Length-only form. The await-missing-base path must not materialize a
 * multi-megabyte shadow just to learn that the captured base does not match.
 */
internal fun localEditorSpliceBaseLengthMismatchUtil(
    beforeLength: Int,
    edits: List<CapturedLocalEditorEdit>,
): Boolean {
    var length = beforeLength
    for (edit in edits) {
        if (edit.beforeLengthUtf16 >= 0 && edit.beforeLengthUtf16 != length) return true
        length += edit.newFragment.length - edit.oldFragment.length
    }
    return false
}

/** Splices kept while a missing base is unresolved. Above this, the backlog is paged. */
internal const val MISSING_BASE_SPLICE_LIMIT = 32

/** Fragment text kept for a missing-base retry. A larger payload is dropped, not replayed. */
internal const val MISSING_BASE_FRAGMENT_CHAR_BUDGET = 16_384

internal data class PagedMissingBaseHold(
    val retained: List<CapturedLocalEditorEdit>,
    val dropped: Int,
    val paged: Boolean,
)

internal fun capturedFragmentCharsUtil(edits: List<CapturedLocalEditorEdit>): Int {
    var total = 0L
    for (edit in edits) {
        total += edit.oldFragment.length.toLong() + edit.newFragment.length.toLong()
        if (total >= Int.MAX_VALUE) return Int.MAX_VALUE
    }
    return total.toInt()
}

/**
 * `#agentpatchlineage`: a missing base must not pin an unbounded splice backlog
 * or join a multi-megabyte drain on the control thread. A batch within
 * [MISSING_BASE_SPLICE_LIMIT] is kept even when the shadow is large, including
 * when its fragments exceed [MISSING_BASE_FRAGMENT_CHAR_BUDGET]: GH #590 dropped
 * 21 queue-cleanup splices (`retained=0`) and Run Agent Doc then saved against
 * a replica that lacked them. Only an unbounded backlog on a large shadow is
 * dropped. A smaller document over the budget keeps a bounded suffix.
 */
internal fun pageMissingBaseSpliceHoldUtil(
    shadowChars: Int,
    edits: List<CapturedLocalEditorEdit>,
): PagedMissingBaseHold {
    val fragments = capturedFragmentCharsUtil(edits)
    if (
        edits.size <= MISSING_BASE_SPLICE_LIMIT &&
        (fragments <= MISSING_BASE_FRAGMENT_CHAR_BUDGET || shadowChars >= LARGE_EDITOR_VIEW_CHARS)
    ) {
        return PagedMissingBaseHold(edits, dropped = 0, paged = false)
    }
    if (shadowChars >= LARGE_EDITOR_VIEW_CHARS) {
        return PagedMissingBaseHold(emptyList(), dropped = edits.size, paged = true)
    }
    var budget = MISSING_BASE_FRAGMENT_CHAR_BUDGET
    val kept = ArrayList<CapturedLocalEditorEdit>()
    for (edit in edits.asReversed()) {
        if (kept.size >= MISSING_BASE_SPLICE_LIMIT) break
        val cost = edit.oldFragment.length + edit.newFragment.length
        if (cost > budget) {
            // Drop a newest edit that does not fit. Once a newer edit is kept,
            // stop so the hold stays a contiguous suffix.
            if (kept.isNotEmpty()) break
            continue
        }
        budget -= cost
        kept.add(edit)
    }
    kept.reverse()
    return PagedMissingBaseHold(kept, dropped = edits.size - kept.size, paged = true)
}

/**
 * The replica control thread records `remote-drain`. It must not wait on a
 * document worker while that worker scans a multi-megabyte buffer.
 */
internal fun controlThreadJoinsDocumentDrainUtil(documentChars: Int): Boolean =
    documentChars < LARGE_EDITOR_VIEW_CHARS

/**
 * Reconstruct the exact editor cut that preceded the first observed local
 * splice. JetBrains delivers [DocumentEvent] after mutating the document, so a
 * newly-opened session document can receive operator input before its CRDT
 * shadow/registration exists. Treating that post-edit buffer as the bootstrap
 * loses the splice and lets the retained controller text overwrite it.
 */
internal fun reconstructLocalEditorBaseTextUtil(
    after: String,
    edit: CapturedLocalEditorEdit,
): String? {
    val start = edit.offsetUtf16
    val end = start + edit.newFragment.length
    if (start < 0 || start > after.length || end > after.length) return null
    if (after.substring(start, end) != edit.newFragment) return null
    return after.substring(0, start) + edit.oldFragment + after.substring(end)
}

internal data class PreparedLocalEditorEdit(
    val offsetCodePoints: Int,
    val deleteCodePoints: Int,
    val insert: String,
)

internal data class PreparedLocalEditorBatch(
    val edits: List<PreparedLocalEditorEdit>,
    val resultingText: String,
)

internal data class ReconstructedLocalEditorBatch(
    val capturedBaseText: String,
    val batch: PreparedLocalEditorBatch,
)

/**
 * Recover the exact base of a captured operator burst from a consistent visible-editor cut.
 *
 * `#agentpatchlineage` normally rebases a burst whose base is absent from the replica by using
 * the recorded agent patch. That lineage is process-local, however, so an IDE/plugin restart can
 * leave exact DocumentEvents whose pre-edit length differs from the restored shadow with no patch
 * id. Holding those events forever strands the operator's corrected text in the editor and makes
 * controller commands keep reporting an obsolete parse error (`#devtmuxfeedback`).
 *
 * Undoing the events newest-first proves the precise buffer they were typed into. Replaying them
 * against that recovered base proves a batch containing operator edits only; callers must rebase
 * that batch onto controller canonical, never apply it directly to the stale shadow.
 */
internal fun reconstructCapturedLocalEditorBatchUtil(
    visible: String,
    edits: List<CapturedLocalEditorEdit>,
): ReconstructedLocalEditorBatch? {
    if (edits.isEmpty()) return null
    var base = visible
    for (edit in edits.asReversed()) {
        base = reconstructLocalEditorBaseTextUtil(base, edit) ?: return null
    }
    val batch = prepareLocalEditorEditsUtil(base, edits) ?: return null
    if (batch.resultingText != visible) return null
    return ReconstructedLocalEditorBatch(base, batch)
}

/**
 * `#captureddeltalivelock`: a captured burst [forwarder] applied from [shadowText]
 * whose durable publish was not acknowledged. [capturedEdits] is the exact
 * prefix of the retained burst those splices came from.
 */
private class UndurableLocalForward(
    val forwarder: CrdtReplicaForwarder,
    val shadowText: String,
    val capturedEdits: List<CapturedLocalEditorEdit>,
    val batch: PreparedLocalEditorBatch,
    val projectionEpoch: Long,
)

private enum class LocalEditorForwardResult {
    Applied,
    Fenced,
    Retry,
}

/**
 * The captured splice batches still owed to the replica: only those taken in the
 * current projection epoch. A whole-buffer publication (`PublishOperatorBuffer`,
 * `MergeForward`) advances the epoch because the published buffer already
 * contains every earlier splice (`#subsumedsplicereplay`).
 *
 * Live 2026-09-30 on infra.md: re-register published the whole buffer, typing
 * included, from its settled shadow; the same 18 keystrokes were still queued as
 * a splice batch and were forwarded again onto the re-registered replica. Pure
 * inserts carry no range text to mismatch, so the replay passed validation and
 * the operator's text landed twice.
 */
internal fun currentEpochCapturedEditsUtil(
    edits: List<CapturedLocalEditorEdit>,
    currentEpoch: Long,
): List<CapturedLocalEditorEdit> = edits.filter { it.projectionEpoch == currentEpoch }

/**
 * The captured splices a whole-buffer publication did NOT subsume.
 *
 * `retainedtargetdropsedit` (live 2026-10-01, a session document): a re-register
 * published the operator buffer `S` (shadow + one typed newline). While the
 * 322 KB publication delta was in flight the operator pasted a 99-byte queue
 * line. The fence then advanced the projection epoch, retiring EVERY captured
 * splice — the paste too, although `S` never contained it. The very next splice
 * (deleting the paste's trailing newline, offset 7482) was forwarded from the
 * shadow `S`; `S[7482]` also happened to be a newline (the blank line before
 * `## Review`), so its range check passed and the replica deleted the wrong
 * line. Canonical, replica and every later retained persistence target became
 * `468b48…` (no paste, one blank line missing) while the editor showed
 * `8849a8…`; the editor refused every exact-target save until a controller
 * restart.
 *
 * Answer exactly the suffix of [captured] typed after the [published] cut, by
 * undoing captured splices from the newest backwards from [visible] (an atomic
 * snapshot with [captured]) until the text equals [published]. Every kept splice
 * is re-stamped to [epoch]. When the walk cannot prove a cut, a single splice
 * `published -> visible` stands in for the raced edits; it is exact text, only
 * less granular. Never null: the operator's visible text is always owed.
 */
internal fun capturedEditsOwedAfterPublishedCutUtil(
    published: String,
    visible: String,
    captured: List<CapturedLocalEditorEdit>,
    epoch: Long,
): List<CapturedLocalEditorEdit> {
    var text = visible
    var undone = 0
    while (true) {
        if (text == published) {
            val owed = captured.takeLast(undone).map { it.copy(projectionEpoch = epoch) }
            if (owed.isEmpty() || prepareLocalEditorEditsUtil(published, owed)?.resultingText == visible) {
                return owed
            }
            break
        }
        if (undone == captured.size) break
        text = reconstructLocalEditorBaseTextUtil(text, captured[captured.size - 1 - undone]) ?: break
        undone++
    }
    return listOfNotNull(singleSpliceCapturedEditUtil(published, visible, epoch))
}

/**
 * One UTF-16 splice turning [before] into [after] (common prefix/suffix), never
 * splitting a surrogate pair; null when they are equal.
 */
internal fun singleSpliceCapturedEditUtil(
    before: String,
    after: String,
    epoch: Long,
): CapturedLocalEditorEdit? {
    if (before == after) return null
    var prefix = 0
    val maxPrefix = minOf(before.length, after.length)
    while (prefix < maxPrefix && before[prefix] == after[prefix]) prefix++
    if (prefix > 0 && Character.isHighSurrogate(before[prefix - 1])) prefix--
    var suffix = 0
    while (
        suffix < before.length - prefix &&
        suffix < after.length - prefix &&
        before[before.length - 1 - suffix] == after[after.length - 1 - suffix]
    ) {
        suffix++
    }
    if (suffix > 0 && Character.isLowSurrogate(before[before.length - suffix])) suffix--
    return CapturedLocalEditorEdit(
        offsetUtf16 = prefix,
        oldFragment = before.substring(prefix, before.length - suffix),
        newFragment = after.substring(prefix, after.length - suffix),
        projectionEpoch = epoch,
        beforeLengthUtf16 = before.length,
    )
}

/**
 * `retainedtargetdropsedit` self-heal: the replica is missing operator text when
 * the shadow is exactly the replica, no captured splice is outstanding, and the
 * visible buffer still differs from the shadow. That is a lost splice: nothing
 * else moves the visible buffer without either a captured splice or a remote
 * apply, which callers exclude. Answer the splice that rolls the visible text
 * forward onto the replica (editor text is the base), or null when the capture
 * chain is intact.
 */
internal fun unforwardedOperatorTextSpliceUtil(
    shadow: String?,
    replica: String?,
    visible: String?,
    captured: List<CapturedLocalEditorEdit>,
    epoch: Long,
): CapturedLocalEditorEdit? {
    if (shadow == null || replica == null || visible == null) return null
    if (shadow != replica || captured.isNotEmpty()) return null
    return singleSpliceCapturedEditUtil(shadow, visible, epoch)
}

internal fun pullDeliveryRequestsReplicaRefreshUtil(delivery: ReplicaPullDelivery): Boolean =
    delivery is ReplicaPullDelivery.Unavailable

/**
 * `#divergentapplyreregister`: minimum gap between immediate re-registers of one
 * document after its replica refused a delivery as a divergent CRDT history
 * (FFI -4). One re-register installs a full bootstrap in the controller's
 * current history, so a second refusal inside the window means the controller
 * keeps encoding against another history; re-registering again would only
 * repeat a full-bootstrap round trip. Inside the window the refusal falls back
 * to the controller's own path (redelivery budget, then lineage retirement and
 * a `missing_replica` pull refusal).
 */
internal const val DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS = 30_000L

/**
 * Whether a divergent-history re-register is allowed now. Pure on purpose: the
 * loop guard is asserted by calling it, not by scanning source.
 *
 * @param lastAttemptMs epoch millis of the previous divergent-history re-register
 *   attempt for this document, or `null` when there has been none.
 */
internal fun divergentHistoryReregisterDueUtil(nowMs: Long, lastAttemptMs: Long?): Boolean =
    lastAttemptMs == null ||
        // A clock rollback permits the re-register instead of suppressing it until
        // the wall clock catches up with the stamp.
        nowMs < lastAttemptMs ||
        nowMs - lastAttemptMs >= DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS

/**
 * Count only work that advanced a pulled remote frontier toward a visible receipt.
 *
 * A pull can return the same retained update indefinitely while the editor baseline
 * guard refuses to apply it. Treating the number of *fetched* updates as progress
 * bypasses [scheduleRemoteDrainAfterBackoff] and turns that safe retry into a tight
 * controller/IDE feedback loop. The serialized drain attempt has made useful progress
 * only after it accepted the baseline and either queued or synchronously recovered the
 * visible editor projection.
 */
internal fun remoteDrainProgressCountUtil(
    baselineAccepted: Boolean,
    peerUpdateCount: Int,
    visibleProjectionAdvanced: Boolean,
): Int =
    if (baselineAccepted && visibleProjectionAdvanced) peerUpdateCount else 0

private data class PendingRemoteEditorApply(
    val filePath: String,
    val expectedText: String,
    val targetText: String,
    val effectToken: RemoteEditorEffectToken,
    val hunks: List<DocumentHunk>,
)

private data class RemoteEditorApplyOutcome(
    val diskPersisted: Boolean,
    val editorText: String?,
    val editorNormalizedText: String? = null,
    val fileCacheConflictDeferred: Boolean = false,
)

private enum class RemoteTextApplyDisposition {
    Queued,
    Recovered,
    RetryFailClosed,
}

/**
 * Oldest baseline + newest converged text. Full visible-state projection makes
 * the final text itself the cumulative delivery proof.
 */
private val REMOTE_EDITOR_APPLY_MERGE = MergePolicy(
    name = "RemoteEditorApply",
    merge = { old: PendingRemoteEditorApply, latest: PendingRemoteEditorApply ->
        val expected = old.expectedText
        val target = latest.targetText
        latest.copy(
            expectedText = expected,
            hunks = remoteEditorApplyHunksUtil(expected, target),
        )
    },
    commutative = false,
    idempotent = true,
)

/**
 * Production editor-as-CRDT-replica wiring (`#crdtauth5`, realtime phase 3).
 *
 * The manager is intentionally thin: local edits are forwarded to [CrdtReplicaForwarder],
 * remote updates are pulled from the CP document model, and document mutation uses the same
 * minimal-edit helper as IPC patches. Remote delivery projects only into editor memory; IntelliJ's
 * ordinary save lifecycle or an explicit generation-fenced `persist_current` intent owns disk
 * persistence. This keeps a status projection from racing an operator edit through a second save
 * plane.
 */
class CrdtReplicaManager(private val project: Project) : Disposable, DocumentListener {
    private val log = com.intellij.openapi.diagnostic.Logger.getInstance(CrdtReplicaManager::class.java)
    // Project-wide scheduling owns fan-out/backoff only. Every operation that
    // reads or mutates one replica runs on that document's serialized lane.
    private val executor = GenerationWork.newSingleThreadScheduledExecutor("agent-doc-crdt-replica-control")
    private val documentWorkers = DocumentReplicaWorkers()
    private val forwarders = ConcurrentHashMap<String, CrdtReplicaForwarder>()
    /** Paths held detached by a receipt-bearing focused-extract transaction. */
    private val extractFrozenPaths = ConcurrentHashMap.newKeySet<String>()
    // Every document ownership chart joins the manager's project-lifetime graph.
    // This keeps cross-thread projections composable instead of creating a
    // private reactive island per open editor.
    private val ownershipContext = ThreadSafeContext()
    private val templateValidation =
        TemplateValidationPlane(
            ownershipContext,
            NativePatching::inspectTemplateStructure,
            ::contentHash,
        )
    private val fileCacheConflicts = FileCacheConflictPlane(ownershipContext)
    private val shadows = ConcurrentHashMap<String, ReplicaShadow>()
    // Unlike [shadows], this frontier advances only after the controller
    // acknowledges the complete visible projection. A local CRDT mutation can
    // update the editing baseline while its controller is retiring or its
    // durable lineage is stale; treating that local baseline as settled lets a
    // replacement controller project an older snapshot over operator text.
    private val settledShadows = ConcurrentHashMap<String, ReplicaShadow>()
    // `#restartadoptscanonical`: the durable copy of [settledShadows]. An IDE restart used to
    // discard the settled ancestor while the controller hub survived, so registration adopted the
    // surviving canonical over operator text. Written whenever the settled shadow advances, read
    // once at registration when memory holds none.
    private val settledShadowStore: SettledShadowStore = SettledShadowStore.Default
    private val applyingRemote = ConcurrentHashMap.newKeySet<String>()
    // #opcapturedormant: `beforeFileContentReload` and `fileContentReloaded` are two
    // separate callbacks with no `finally` between them, so a reload that is vetoed,
    // cancelled, or fails mid-write never posts its completion. A bare path set then
    // strands the path forever, `isApplyingNonOperatorMutation` stays true for the
    // life of the manager, and EVERY later operator keystroke is misclassified as a
    // projection — silencing both op capture and local-splice forwarding. Store the
    // reload start instead so the window is bounded and self-healing.
    private val fileContentReloadingPaths = ConcurrentHashMap<String, Long>()
    private val pendingLocalEdits = ConcurrentHashMap<String, AtomicInteger>()
    private val localEditorFlushVersions = ConcurrentHashMap<String, AtomicLong>()
    private val localEditorFlushTasks = ConcurrentHashMap<String, ScheduledFuture<*>>()
    // `#implementlazilyowned` (plan step 7): every editor retry family's refusal count is the
    // Lazily failure ledger's attempt number (`agent_doc_effect_cas::failure_ledger`, FFI); the
    // manager keeps only each family's pace curve and timer.
    private val localEditorFlushRefusals = EffectFailureLedger("crdt.local-editor-flush")
    private val replicaRegistrationRefusals = EffectFailureLedger("crdt.replica-registration")
    private val templateGuardRecoveryRefusals = EffectFailureLedger("crdt.template-guard-recovery")
    private val deferredWriteReplayRefusals = EffectFailureLedger("crdt.deferred-write-replay")
    private val undurableLocalForwardWaits = EffectFailureLedger("crdt.undurable-local-forward")
    private val pendingLocalEditorEdits =
        ConcurrentHashMap<String, MutableList<CapturedLocalEditorEdit>>()
    private val undurableLocalForwards = ConcurrentHashMap<String, UndurableLocalForward>()
    private val remoteEditorEffectGenerations = ConcurrentHashMap<String, AtomicLong>()

    /** Latest published remote-editor effect generation for [filePath], or `-1`. */
    internal fun remoteEditorEffectGeneration(filePath: String): Long =
        remoteEditorEffectGenerations[filePath]?.get() ?: -1L
    private val localEditorFlushPendingPaths = ConcurrentHashMap.newKeySet<String>()
    private val drainQueued = AtomicBoolean(false)
    private val drainAllRequested = AtomicBoolean(false)
    private val drainRequestedPaths = ConcurrentHashMap.newKeySet<String>()
    /** Large-document drains run on the document worker; the control thread does not join them. */
    private val detachedLargeDrains = ConcurrentHashMap.newKeySet<String>()

    /** Suffix kept when a missing-base splice batch is paged. Keyed by file so flushes do not share a hold. */
    private val pagedLocalSpliceHolds = ConcurrentHashMap<String, List<CapturedLocalEditorEdit>>()
    private val registerRetryProjections =
        ConcurrentHashMap<String, ReplicaRegistrationRetryProjection>()
    private val registerRetryTasks = ConcurrentHashMap<String, ScheduledFuture<*>>()
    private val projectionRecoveryReregisterStartedAtMs = ConcurrentHashMap<String, Long>()
    /** `#idealagreregisterloop`: when the last forced attach for a path finished attached. */
    private val forcedAttachCompletedAtMs = ConcurrentHashMap<String, Long>()
    private val divergentHistoryReregisterAtMs = ConcurrentHashMap<String, Long>()
    private val consecutiveNoOpReschedules = AtomicInteger(0)
    private val remoteDrainBackoffScheduled = AtomicBoolean(false)
    private val remoteEditorApplies =
        KeyedCoalescingRelay<String, PendingRemoteEditorApply>(REMOTE_EDITOR_APPLY_MERGE)
    private val remoteEditorApplyScheduled = AtomicBoolean(false)
    private val remoteEditorApplyPaths = ConcurrentHashMap.newKeySet<String>()
    private val unforwardedOperatorTextObservations = ConcurrentHashMap<String, String>()
    private val retainedCanonicalProjectionPaths = ConcurrentHashMap.newKeySet<String>()
    private val retainedProjectionHoldPaths = ConcurrentHashMap.newKeySet<String>()
    private val templateGuardRecoveryPaths = ConcurrentHashMap.newKeySet<String>()
    private val templateGuardRecoveryRetryPaths = ConcurrentHashMap.newKeySet<String>()
    private val deferredWriteReplayRetryPaths = ConcurrentHashMap.newKeySet<String>()
    // `#ctrlkillreregister` Tier 3: transport loss is reported per document, but a
    // dead controller strands every document at once. One pull answers for all of
    // them, so the second and third file to notice must not each start their own.
    private val lastPeerReplicaPullAtMs = AtomicLong(0)
    private val disposed = AtomicBoolean(false)

    fun start() {
        GenerationListeners.addDocumentListener(this, this)
        GenerationListeners.subscribe(
            FileDocumentManagerListener.TOPIC,
            object : FileDocumentManagerListener {
                override fun beforeFileContentReload(file: VirtualFile, document: Document) {
                    val filePath = file.path
                    if (!file.name.endsWith(".md") || managerForFilePath(filePath) !== this@CrdtReplicaManager) {
                        return
                    }
                    fileContentReloadingPaths[filePath] = System.currentTimeMillis()
                    advanceNonOperatorMutationEpoch(filePath)
                }

                override fun fileContentReloaded(file: VirtualFile, document: Document) {
                    fileContentReloadingPaths.remove(file.path)
                }
            },
            this,
        )
        GenerationListeners.subscribe(
            VirtualFileManager.VFS_CHANGES,
            object : BulkFileListener {
                override fun after(events: List<VFileEvent>) {
                    val contentChanges = events.filterIsInstance<VFileContentChangeEvent>()
                    contentChanges
                        .asSequence()
                        .map { it.file.path }
                        .filter { it.endsWith(".md") && managerForFilePath(it) === this@CrdtReplicaManager }
                        .distinct()
                        .forEach(::projectNativeSaveReceipt)
                    contentChanges
                        .asSequence()
                        .filter { event ->
                            val path = event.file.path
                            path.endsWith(".md") && managerForFilePath(path) === this@CrdtReplicaManager
                        }
                        .distinctBy { it.file.path }
                        .forEach(::noteQueuedFileCacheConflict)
                }
            },
            this,
        )
    }

    override fun dispose() {
        disposed.set(true)
        executor.shutdownNow()
        documentWorkers.shutdownNow()
        localEditorFlushTasks.clear()
        localEditorFlushVersions.clear()
        localEditorFlushRefusals.clearAll()
        undurableLocalForwardWaits.clearAll()
        pendingLocalEditorEdits.clear()
        undurableLocalForwards.clear()
        localEditorFlushPendingPaths.clear()
        pendingLocalEdits.clear()
        fileContentReloadingPaths.clear()
        remoteEditorApplies.clear()
        remoteEditorApplyPaths.clear()
        unforwardedOperatorTextObservations.clear()
        retainedCanonicalProjectionPaths.clear()
        retainedProjectionHoldPaths.clear()
        remoteEditorEffectGenerations.clear()
        templateGuardRecoveryPaths.clear()
        templateGuardRecoveryRetryPaths.clear()
        templateGuardRecoveryRefusals.clearAll()
        deferredWriteReplayRetryPaths.clear()
        deferredWriteReplayRefusals.clearAll()
        drainRequestedPaths.clear()
        detachedLargeDrains.clear()
        replicaRegistrationRefusals.clearAll()
        registerRetryProjections.clear()
        registerRetryTasks.values.forEach { it.cancel(false) }
        registerRetryTasks.clear()
        projectionRecoveryReregisterStartedAtMs.clear()
        forcedAttachCompletedAtMs.clear()
        forwarders.values.forEach { it.deregister() }
        forwarders.clear()
        extractFrozenPaths.clear()
        shadows.clear()
        settledShadows.clear()
        // `#shadowstorecost`: settles persist in the background; a closing project (or an
        // unloading plugin, which disposes every project first) writes its last settled shadow now,
        // before a restart can need it.
        settledShadowStore.flush()
        templateValidation.clear()
        fileCacheConflicts.clear()
    }

    private fun awaitWorkerTermination(timeoutMs: Long): Boolean {
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)
        val controlStopped = try {
            executor.awaitTermination(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            false
        }
        if (!controlStopped) return false
        val remaining = deadline - System.nanoTime()
        return remaining > 0L &&
            documentWorkers.awaitTermination(TimeUnit.NANOSECONDS.toMillis(remaining).coerceAtLeast(1L))
    }

    /**
     * Claim the next Tier 3 pull window, or report that a recent pull already covers
     * this caller. Reuses [projectionRecoveryReregisterDueUtil]'s interval rule; only the
     * window differs, because one pull is authoritative for every document.
     */
    private fun beginPeerReplicaPull(): Boolean {
        val nowMs = System.currentTimeMillis()
        val lastMs = lastPeerReplicaPullAtMs.get()
        if (!projectionRecoveryReregisterDueUtil(
                lastStartedMs = lastMs.takeIf { it > 0L },
                nowMs = nowMs,
                minIntervalMs = PEER_REPLICA_PULL_MIN_INTERVAL_MS,
            )
        ) {
            return false
        }
        return lastPeerReplicaPullAtMs.compareAndSet(lastMs, nowMs)
    }

    private fun beginProjectionRecoveryReregister(filePath: String): Boolean {
        val nowMs = System.currentTimeMillis()
        var due = false
        projectionRecoveryReregisterStartedAtMs.compute(filePath) { _, lastStartedMs ->
            if (
                projectionRecoveryReregisterDueUtil(
                    lastStartedMs = lastStartedMs,
                    nowMs = nowMs,
                    attachInFlight = (inFlightAttaches[filePath]?.get() ?: 0) > 0,
                    lastCompletedMs = forcedAttachCompletedAtMs[filePath],
                )
            ) {
                due = true
                nowMs
            } else {
                lastStartedMs
            }
        }
        return due
    }

    override fun documentChanged(event: DocumentEvent) {
        if (disposed.get()) return
        val started = System.nanoTime()
        var loggedFilePath: String? = null
        try {
            val file = FileDocumentManager.getInstance().getFile(event.document) ?: return
            if (!file.name.endsWith(".md")) return
            suppressStickyLinesForLargeMarkdown(file)
            val filePath = file.path
            loggedFilePath = filePath
            if (managerForFilePath(filePath) !== this) return
            if (!CrdtReplicaManager.isOperatorDocumentEvent(filePath, event)) {
                advanceNonOperatorMutationEpoch(filePath)
                // A remote CRDT apply mutates the IntelliJ Document before its
                // visible-content projection reaches this worker. Replacing
                // the replica from this listener would run ahead of that projection,
                // retire its retained frontier, and make the controller deliver
                // the same canonical edit again. The remote apply path updates
                // the shadow and schedules its own post-projection drain.
                if (CrdtReplicaManager.isApplyingRemote(filePath)) return
                // `liveeditorwatcher`: a VFS reload (for example after `git reset`)
                // mutates every IN-MEMORY Document, not only open tabs. It may
                // refresh an attached replica, but must never adopt a document no
                // editor surface shows: that path registered ~70 fixtures, specs,
                // and runbooks and projected controller canonical over them.
                if (!nonOperatorEditorEventMayAdoptUtil(
                        hasAttachedForwarder = forwarders[filePath]?.attached == true,
                        shownOnEditorSurface = EditorOpenFileSurface.find(project, filePath) != null,
                    )
                ) return
                // A clean File Cache Conflict reload may be the operator
                // accepting a Lazily-retained external disk candidate. Resolve
                // on the worker; exact CAS/rebootstrap rules keep ordinary
                // remote CRDT applies as no-ops here.
                ensureOpenDocumentReplica(filePath, event.document, forceRefresh = true)
                requestRemoteDrain(filePath, "non-operator-editor-event")
                return
            }
            val projectionEpoch = nonOperatorMutationEpoch(filePath)
            val newFragment = event.newFragment.toString()
            val oldFragment = event.oldFragment.toString()
            if (newFragment.isEmpty() && oldFragment.isEmpty()) return
            val edit =
                CapturedLocalEditorEdit(
                    offsetUtf16 = event.offset,
                    oldFragment = oldFragment,
                    newFragment = newFragment,
                    projectionEpoch = projectionEpoch,
                    // DocumentEvent arrives after the mutation: recover the
                    // pre-edit length the offset was taken against.
                    // O(1) length read, never a copy of the editor text.
                    beforeLengthUtf16 =
                        event.document.let { it.textLength } - newFragment.length + oldFragment.length,
                    agentLineage = agentMutationLineages[filePath]?.patchId,
                    inputEvidence = EditorInputEvidenceCapture.capture(project, event.document),
                )
            if (!shadows.containsKey(filePath)) {
                val visibleText = tryReadDocumentText(event.document) ?: return
                val beforeText = reconstructLocalEditorBaseTextUtil(visibleText, edit)
                if (beforeText == null) {
                    log.warn(
                        "[crdt-replica] first local splice could not reconstruct its base for $filePath; " +
                            "leaving the operator buffer untouched",
                    )
                    return
                }
                // Install the pre-edit base synchronously before another EDT
                // event arrives. The serialized worker will register from this
                // cut and forward this deletion/insertion as a real local delta.
                shadows.putIfAbsent(filePath, ReplicaShadow(beforeText))
            }
            recordLocalEditorEdit(filePath, edit)
            scheduleLocalEditorFlush(filePath)
        } finally {
            loggedFilePath?.let { logSlow("documentChanged-listener", it, started, warnMs = CRDT_LISTENER_WARN_MS) }
        }
    }

    /**
     * Keep at most one running and one latest queued splice flush per document.
     *
     * A native/controller round trip can be slower than typing. Enqueuing every
     * DocumentEvent then makes a one-second operation repeat once per character.
     * Exact event splices accumulate for one transport batch. The retained
     * version owns one pending-local fence for the whole burst; a superseded
     * task never clears that fence out from under its successor.
     */
    private fun scheduleLocalEditorFlush(
        filePath: String,
        retryVersion: Long? = null,
    ) {
        val versionCounter =
            localEditorFlushVersions.computeIfAbsent(filePath) { AtomicLong(0L) }
        val version = retryVersion ?: versionCounter.incrementAndGet()
        if (retryVersion == null && localEditorFlushPendingPaths.add(filePath)) {
            markLocalPending(filePath)
        }
        val retryFailureCount = localEditorFlushRefusals.count(filePath)
        val delayMs =
            if (retryVersion == null && retryFailureCount == 0) {
                LOCAL_EDITOR_FLUSH_QUIET_MS
            } else {
                localEditorRetryDelayMsUtil(retryFailureCount)
            }
        lateinit var scheduled: ScheduledFuture<*>
        try {
            scheduled =
                documentWorkers.forDocument(filePath).schedule(
                    Runnable {
                        if (disposed.get() || versionCounter.get() != version) {
                            return@Runnable
                        }
                        val workerStarted = System.nanoTime()
                        val capturedEdits = drainLocalEditorEdits(filePath)
                        // `#captureddeltalivelock`: the splices still owed after an
                        // unacknowledged delta settles; a retry retains only these.
                        var retainedEdits = capturedEdits
                        var retrySplices = false
                        try {
                            val owedEdits = settleUndurableLocalForward(filePath, capturedEdits)
                            if (owedEdits == null) {
                                retrySplices = true
                            } else {
                                retainedEdits = owedEdits
                                val outcome =
                                    forwardLocalEditsFromShadow(
                                        filePath,
                                        owedEdits,
                                    )
                                if (outcome == LocalEditorForwardResult.Retry) {
                                    pagedLocalSpliceHolds.remove(filePath)?.let { retainedEdits = it }
                                    retrySplices = true
                                }
                            }
                        } catch (error: Exception) {
                            retrySplices = true
                            log.warn(
                                "[crdt-replica] local editor splice flush failed for $filePath: ${error.message}",
                                error,
                            )
                        } finally {
                    if (retrySplices) {
                        prependLocalEditorEdits(filePath, retainedEdits)
                        localEditorFlushRefusals.recordFailure(filePath, "local-editor-splice-retry")
                    } else {
                        localEditorFlushRefusals.clear(filePath)
                    }
                            if (versionCounter.get() == version) {
                                if (retrySplices && !disposed.get()) {
                            scheduleLocalEditorFlush(
                                filePath,
                                retryVersion = version,
                            )
                                } else {
                                    localEditorFlushTasks.remove(filePath, scheduled)
                                    localEditorFlushVersions.remove(filePath, versionCounter)
                                    if (localEditorFlushPendingPaths.remove(filePath)) {
                                        clearLocalPending(filePath)
                                    }
                                    logSlow(
                                    "local-delta-worker",
                                    filePath,
                                    workerStarted,
                                    details = "splices=${capturedEdits.size}",
                                    )
                                    requestRemoteDrain(filePath, "local-delta")
                                }
                            }
                        }
                    },
                    delayMs,
                    TimeUnit.MILLISECONDS,
                )
            localEditorFlushTasks.put(filePath, scheduled)?.cancel(false)
        } catch (error: RejectedExecutionException) {
            if (versionCounter.get() == version) {
                localEditorFlushVersions.remove(filePath, versionCounter)
                localEditorFlushRefusals.clear(filePath)
                if (localEditorFlushPendingPaths.remove(filePath)) {
                    clearLocalPending(filePath)
                }
            }
            if (!disposed.get()) {
                log.warn("[crdt-replica] local editor flush scheduling rejected for $filePath", error)
            }
        }
    }

    private fun recordLocalEditorEdit(filePath: String, edit: CapturedLocalEditorEdit) {
        pendingLocalEditorEdits.compute(filePath) { _, existing ->
            (existing ?: mutableListOf()).also { it.add(edit) }
        }
    }

    private fun drainLocalEditorEdits(filePath: String): List<CapturedLocalEditorEdit> {
        var drained: List<CapturedLocalEditorEdit> = emptyList()
        pendingLocalEditorEdits.compute(filePath) { _, existing ->
            if (existing != null) drained = existing.toList()
            null
        }
        return drained
    }

    private fun prependLocalEditorEdits(
        filePath: String,
        edits: List<CapturedLocalEditorEdit>,
    ) {
        if (edits.isEmpty()) return
        pendingLocalEditorEdits.compute(filePath) { _, existing ->
            mutableListOf<CapturedLocalEditorEdit>().also { retained ->
                retained.addAll(edits)
                if (existing != null) retained.addAll(existing)
            }
        }
    }

    fun ensureOpenDocumentReplica(
        filePath: String,
        document: Document,
        editorText: String? = null,
        await: Boolean = false,
        forceRefresh: Boolean = false,
        requireFreshRegistration: Boolean = false,
        // `#netadv5` R2: told when the bounded await elapsed with the attach still
        // running, so the caller can answer "slow, still trying" instead of "refused".
        onAwaitTimeout: (() -> Unit)? = null,
        // Off the UI thread, follow the admitted registration instead of treating
        // the 750ms budget as a refusal while it is still running.
        joinInFlightAfterUiBudget: Boolean = false,
    ): Boolean {
        if (extractFrozenPaths.contains(filePath)) return false
        // GH #300: project-internal state can contain a byte-for-byte copy of a
        // session document. Path identity is the primary admission rule and must
        // run before the attached-forwarder fast path, otherwise a stale hub can
        // grandfather a sidecar back into authority after an IDE restart.
        if (!isAgentDocUserDocumentPathUtil(filePath)) {
            attachFailureReasons[filePath] = "internal_agent_doc_path"
            return false
        }
        // TypingTracker reports the Lazily current-document projection after
        // each coalesced edit burst. Once this document already owns a live
        // replica, that observation must not enqueue another attach, normalize
        // the whole markdown document, or overwrite the incremental shadow with
        // a future editor cut. The latter used to advance the shadow past queued
        // DocumentEvents and manufacture the stale-baseline recovery loop.
        if (!forceRefresh && forwarders[filePath]?.attached == true) {
            return true
        }
        val attach = attach@{
            if (extractFrozenPaths.contains(filePath)) return@attach false
            val started = System.nanoTime()
            var chars = -1
            try {
                val text = editorText ?: tryReadDocumentText(document)
                    ?: run {
                        attachFailureReasons[filePath] = "editor-text-unavailable"
                        return@attach false
                    }
                chars = text.length
                // `#replicarefusalstorm` (the editor half). The controller refuses a
                // non-agent-doc markdown file terminally and cheaply, and its comment
                // names this as the durable stop: "the editor only registering
                // agent-doc documents". Until now the editor registered every `.md`
                // it opened and retried the refusal on an 8s backoff forever —
                // measured 2026-08-12 at ~150 retries per file per 20 minutes across
                // four plain markdown files.
                //
                // No sticky state: the test runs on the CURRENT text every time, so a
                // plain file that later gains `<!-- agent:` markers registers on the
                // next observation without anything to invalidate.
                if (!isAgentDocDocumentTextUtil(text)) {
                    // Recorded so an operator-facing command can say WHY, but
                    // deliberately NOT through `recordRegisterFailure`: that arms a
                    // retry, and there is nothing here to converge on.
                    recordNotAgentDocDocument(filePath)
                    return@attach false
                }
                // Registration always opens the controller bootstrap. An existing
                // editor buffer is a downstream consumer until subsequent DocumentEvent
                // deltas prove new operator intent.
                val registrationText = text
                if (!NativePatching.isAvailable()) {
                    log.warn(
                        "[crdt-replica] open-document replica registration deferred for ${File(filePath).name}; " +
                            "native FFI unavailable",
                    )
                    recordRegisterFailure(filePath, "native-ffi-unavailable")
                    return@attach false
                }
                chars = registrationText.length
                val previousForwarder = forwarders[filePath]
                val pendingLocalAtRegistration =
                    requireFreshRegistration && hasPendingLocal(filePath)
                val forwarder = forwarderFor(
                    filePath,
                    registrationText,
                    bypassRegisterBackoff = forceRefresh,
                    replaceCached = forceRefresh,
                    expectedEditorTextAtSwap = if (forceRefresh) registrationText else null,
                    // A typed missing-membership repair is already bounded by the
                    // controller. It must attempt a real registration even when a
                    // prior three-generation hold armed the ordinary retry gate.
                    bypassRetainedProjectionHold = requireFreshRegistration,
                    // If operator splices are queued, install an exact canonical
                    // endpoint without projecting it over the editor. The serialized
                    // local worker retains the shadow-relative splice batch and rebases
                    // it onto this endpoint next; no whole-buffer adoption occurs.
                    allowPendingLocalAtSwap = pendingLocalAtRegistration,
                    bootstrapFromControllerCanonical = pendingLocalAtRegistration,
                    deferCanonicalProjectionForPendingLocal = pendingLocalAtRegistration,
                )
                val attached =
                    forwarder != null &&
                        forwarder.attached &&
                        (!requireFreshRegistration || forwarder !== previousForwarder)
                attached.also {
                    if (attached) {
                        // Queue retained semantic replay behind this registration task.
                        // In await mode the caller can therefore observe registration
                        // before any native reconstruction or EDT mutation begins.
                        scheduleDeferredWriteReplayAfterRegistration(
                            filePath,
                            document,
                            forwarder!!,
                        )
                        requestRemoteDrain(filePath, "open-document")
                    }
                }
            } catch (e: Exception) {
                log.debug("[crdt-replica] open-document attach skipped for $filePath: ${e.message}")
                recordRegisterFailure(filePath, "attach-exception")
                false
            } finally {
                logSlow("open-document-attach", filePath, started, details = "chars=$chars force_refresh=$forceRefresh")
            }
        }
        // GH #276: count the attach as in flight from submission until it finishes, so a
        // receipt taken while it is queued or running reads "still converging", not
        // "failed". An awaited attach routinely outlives its bounded wait below.
        val inFlight = inFlightAttaches.computeIfAbsent(filePath) { AtomicInteger() }
        val trackedAttach: () -> Boolean = {
            try {
                attach().also { attached ->
                    // `#idealagreregisterloop`: a recovery request that the controller
                    // issued while this attach ran is answered by it.
                    if (forceRefresh && attached) {
                        forcedAttachCompletedAtMs[filePath] = System.currentTimeMillis()
                    }
                }
            } finally {
                inFlight.decrementAndGet()
            }
        }
        inFlight.incrementAndGet()
        if (await) {
            val submitted = try {
                documentWorkers.forDocument(filePath).submit<Boolean> { trackedAttach() }
            } catch (rejected: RejectedExecutionException) {
                inFlight.decrementAndGet()
                throw rejected
            }
            val onUiThread = SwingUtilities.isEventDispatchThread()
            val joinOffUiThread = joinInFlightAfterUiBudget && !onUiThread
            val budgetElapsed = AtomicBoolean(false)
            val awaited = awaitOpenDocumentAttach(
                admitted = submitted,
                uiBudgetMs = CRDT_AWAIT_ATTACH_TIMEOUT_MS,
                onUiThread = onUiThread,
                joinInFlight = joinInFlightAfterUiBudget,
                attachedNow = { forwarders[filePath]?.attached == true },
                onUiBudgetElapsed = {
                    budgetElapsed.set(true)
                    onAwaitTimeout?.invoke()
                    if (!joinOffUiThread) {
                        log.warn(
                            "[crdt-replica] open-document attach timed out for $filePath after " +
                                "${CRDT_AWAIT_ATTACH_TIMEOUT_MS}ms (attach still running; receipt=deferred)",
                        )
                    }
                },
            )
            if (
                joinOffUiThread &&
                budgetElapsed.get() &&
                awaited.kind == OpenDocumentAttachAwaitKind.Completed
            ) {
                log.info(
                    "[crdt-replica] open-document attach exceeded ${CRDT_AWAIT_ATTACH_TIMEOUT_MS}ms for " +
                        "$filePath; registration finished off the UI thread (attached=${awaited.attached})",
                )
            }
            return when (awaited.kind) {
                OpenDocumentAttachAwaitKind.Completed -> {
                    // The registration finished. A UI-budget "still running" mark from
                    // this wait, or from an overlapping short wait, is no longer true.
                    if (attachFailureReasons[filePath] == ATTACH_TIMEOUT_PENDING_REASON) {
                        attachFailureReasons.remove(filePath)
                    }
                    awaited.attached
                }
                OpenDocumentAttachAwaitKind.StillRunning -> {
                    attachFailureReasons[filePath] = ATTACH_TIMEOUT_PENDING_REASON
                    false
                }
                OpenDocumentAttachAwaitKind.WorkerFailed -> {
                    log.debug(
                        "[crdt-replica] open-document attach failed for $filePath: ${awaited.detail}",
                    )
                    attachFailureReasons[filePath] = ATTACH_WORKER_FAILED_REASON
                    false
                }
            }
        }
        try {
            documentWorkers.forDocument(filePath).execute { trackedAttach() }
        } catch (rejected: RejectedExecutionException) {
            inFlight.decrementAndGet()
            throw rejected
        }
        return true
    }

    private fun rebindOpenDocumentPath(
        oldPath: String,
        newPath: String,
        document: Document,
        editorText: String,
    ): Boolean {
        if (oldPath == newPath) {
            return ensureOpenDocumentReplica(
                newPath,
                document,
                editorText = editorText,
                await = true,
                forceRefresh = false,
            )
        }
        return try {
            documentWorkers.forDocument(newPath).submit<Boolean> {
                val existingNew = forwarders[newPath]
                val oldForwarder = forwarders[oldPath]
                val activeNew =
                    if (existingNew?.attached == true) {
                        existingNew
                    } else {
                        val root = resolveProjectRoot(newPath) ?: return@submit false
                        val resume = oldForwarder?.captureResumeState()
                        val replacement =
                            CrdtReplicaForwarder(
                                filePath = newPath,
                                identity = EditorIdentity.nextReplicaConnectionIdentity(newPath),
                                node = NativeReplicaNode(),
                                transport = CpSocketReplicaTransport(root),
                                ownershipContext = ownershipContext,
                                resumeState = resume,
                            )
                        if (!replacement.register()) {
                            recordRegisterFailure(newPath, "path-transition-register")
                            return@submit false
                        }
                    val raced = forwarders.putIfAbsent(newPath, replacement)
                        if (raced != null) {
                            replacement.deregister()
                            raced
                    } else {
                        retainCanonicalProjectionAfterRegistration(newPath, replacement)
                        replacement
                        }
            }

            if (!activeNew.attached) return@submit false
            retainCanonicalProjectionAfterRegistration(newPath, activeNew)
            clearRegisterFailure(newPath)
                scheduleDeferredWriteReplayAfterRegistration(
                    newPath,
                    document,
                    activeNew,
                )

                if (oldForwarder != null && forwarders.remove(oldPath, oldForwarder)) {
                    oldForwarder.deregister()
                }
                shadows.remove(oldPath)
                localEditorFlushTasks.remove(oldPath)?.cancel(false)
                localEditorFlushVersions.remove(oldPath)
                pendingLocalEditorEdits.remove(oldPath)
                undurableLocalForwards.remove(oldPath)
                undurableLocalForwardWaits.clear(oldPath)
                localEditorFlushRefusals.clear(oldPath)
                if (localEditorFlushPendingPaths.remove(oldPath)) {
                    clearLocalPending(oldPath)
                }
                pendingLocalEdits.remove(oldPath)
                remoteEditorEffectGenerations.remove(oldPath)
                drainRequestedPaths.remove(oldPath)
                replicaRegistrationRefusals.clear(oldPath)
                registerRetryProjections.remove(oldPath)
                registerRetryTasks.remove(oldPath)?.cancel(false)
                projectionRecoveryReregisterStartedAtMs.remove(oldPath)
                forcedAttachCompletedAtMs.remove(oldPath)
                remoteEditorApplyPaths.remove(oldPath)
                unforwardedOperatorTextObservations.remove(oldPath)
                retainedCanonicalProjectionPaths.remove(oldPath)
                templateGuardRecoveryPaths.remove(oldPath)
                templateGuardRecoveryRetryPaths.remove(oldPath)
                templateGuardRecoveryRefusals.clear(oldPath)
                deferredWriteReplayRetryPaths.remove(oldPath)
                deferredWriteReplayRefusals.clear(oldPath)
                nonOperatorMutationEpochs.remove(oldPath)?.let { oldEpoch ->
                    nonOperatorMutationEpochs
                        .computeIfAbsent(newPath) { AtomicLong(0L) }
                        .updateAndGet { current -> maxOf(current, oldEpoch.get()) }
                }
                TypingTracker.rekeyDocumentPath(oldPath, newPath, document)
                requestRemoteDrain(newPath, "document-path-transition")
                true
            }.get(CRDT_AWAIT_CLOSE_PUBLISH_TIMEOUT_MS, TimeUnit.MILLISECONDS)
        } catch (error: Exception) {
            log.warn(
                "[crdt-replica] path transition rebind deferred $oldPath → $newPath: ${error.message}",
            )
            false
        }
    }

    private fun scheduleDeferredWriteReplayAfterRegistration(
        filePath: String,
        document: Document,
        forwarder: CrdtReplicaForwarder,
    ) {
        try {
            documentWorkers.forDocument(filePath).execute {
                if (disposed.get() || forwarders[filePath] !== forwarder) {
                    return@execute
                }
                // `#idedeferredspin`: a fresh registration is new evidence, so its
                // replay gets a fresh bounded retry budget.
                deferredWriteReplayRefusals.clear(filePath)
            replayDeferredWriteAfterRegistration(
                filePath,
                document,
                forwarder,
            )
        }
        } catch (error: RejectedExecutionException) {
            if (!disposed.get()) {
                log.warn(
                    "[crdt-replica] deferred write replay scheduling rejected for $filePath",
                    error,
                )
            }
        }
    }

    private fun replayDeferredWriteAfterRegistration(
        filePath: String,
        document: Document,
        forwarder: CrdtReplicaForwarder,
    ): Boolean {
        if (forwarders[filePath] !== forwarder) return false
        val publishedEditorCut = tryReadDocumentText(document)
        if (
            publishedEditorCut == null ||
            hasPendingLocal(filePath) ||
            shadows[filePath]?.matches(publishedEditorCut) != true
        ) {
            if (publishedEditorCut != null && !hasPendingLocal(filePath)) {
                scheduleUnforwardedOperatorTextRecovery(filePath, "post-register-replay-replica-raced")
            }
            scheduleDeferredWriteReplayRetry(
                filePath,
                document,
                forwarder,
                "post-register-replay-replica-raced",
            )
            return false
        }
        if (!NativePatching.projectDeferredWritePostRegister(filePath, publishedEditorCut)) {
            scheduleDeferredWriteReplayRetry(
                filePath,
                document,
                forwarder,
                "post-register-projection-unavailable",
            )
            return false
        }
        deferredWriteReplayRetryPaths.remove(filePath)
        deferredWriteReplayRefusals.clear(filePath)
        // FFI only wakes/projects the retained semantic intent into the
        // controller-owned CRDT authority. The ordinary remote-delivery path
        // below is the sole owner of editor mutation and persistence.
        requestUrgentRemoteDrain(filePath, "post-register-projected-intent")
        log.info(
            "[crdt-replica] projected deferred write after exact editor registration for $filePath; " +
                "baseline_hash=${contentHash(publishedEditorCut)} editor_mutation=remote_delivery_only",
        )
        return true
    }

    private fun scheduleDeferredWriteReplayRetry(
        filePath: String,
        document: Document,
        forwarder: CrdtReplicaForwarder,
        reason: String,
    ) {
        if (!deferredWriteReplayRetryPaths.add(filePath)) return
        val failureCount = deferredWriteReplayRefusals.recordFailure(filePath, reason)
        val delayMs = deferredWriteReplayRetryDelayMsUtil(failureCount)
        if (delayMs == null) {
            // `#idedeferredspin`: a replay that cannot make progress stops and says so
            // instead of re-running the native projection forever.
            deferredWriteReplayRetryPaths.remove(filePath)
            log.warn(
                "[crdt-replica] deferred write replay stopped for ${File(filePath).name}; " +
                    "reason=$reason failures=$failureCount max_retries=$DEFERRED_WRITE_REPLAY_MAX_RETRIES " +
                    "retained_intent=durable_in_controller editor_mutation=none " +
                    "resume=next_registration (#idedeferredspin)",
            )
            return
        }
        log.info(
            "[crdt-replica] deferred write replay retry scheduled for ${File(filePath).name}; " +
                "reason=$reason delay_ms=$delayMs failures=$failureCount",
        )
        documentWorkers.forDocument(filePath).schedule(
            {
                deferredWriteReplayRetryPaths.remove(filePath)
                if (!disposed.get() && forwarders[filePath] === forwarder) {
                    replayDeferredWriteAfterRegistration(filePath, document, forwarder)
                }
            },
            delayMs,
            TimeUnit.MILLISECONDS,
        )
    }

    /**
     * Publish the exact closing editor cut through the same serialized Lazily
     * replica worker as every preceding local delta, then retire that replica.
     * The reliable-sync close fact is emitted only after this returns true, so
     * the controller can hand authority to disk without losing a last unsaved
     * deletion that was still waiting behind the debounce worker.
     */
    private fun publishClosingDocumentCut(filePath: String, document: Document): Boolean {
        return try {
            documentWorkers.forDocument(filePath).submit<Boolean> {
                val attachedForwarder = forwarders[filePath]?.takeIf { it.attached }
                if (
                    !closingDocumentHoldRequiresPublicationUtil(
                        hasAttachedForwarder = attachedForwarder != null,
                        operatorEvidenceHoldActive = retainedProjectionHoldPaths.contains(filePath),
                    )
                ) {
                    // Closing the tab is the operator-evidence boundary named by
                    // the hold diagnosis. The refused replica never acquired
                    // authority, so publishing this ambiguous buffer would choose
                    // a side of the conflict. Release liveness unchanged and let
                    // detached repair reconcile disk/controller state instead.
                    clearRegisterFailure(filePath)
                    clearClosingDocumentState(filePath)
                    return@submit true
                }
                if (
                    !closingDocumentCutRequiresTextUtil(
                        hasAttachedForwarder = attachedForwarder != null,
                        knownNotAgentDocDocument =
                            attachFailureReasons[filePath] == "not_agent_doc_document",
                    )
                ) {
                    // GH #298: a plain document was classified before close and
                    // never acquired editor authority. Do not require another
                    // IntelliJ read permit merely to prove that fact again.
                    clearClosingDocumentState(filePath)
                    return@submit true
                }

                // Closing is already running on a dedicated document worker and
                // cannot safely abandon an agent-doc final cut because a write
                // action happened to be pending. Wait for read access here instead
                // of using the best-effort reader used by routine observations.
                val closingText = ReadAction.compute<String, RuntimeException> { document.text }
                if (!closingDocumentCutRequiresReplicaUtil(closingText, attachedForwarder != null)) {
                    // GH #287: plain markdown never acquired editor authority, so
                    // there is no final cut to publish. Treat that expected absence
                    // as a successful no-op and let TypingTracker emit the ordinary
                    // close hint and forget any unsynced-local-edit bookkeeping.
                    recordNotAgentDocDocument(filePath)
                    clearClosingDocumentState(filePath)
                    return@submit true
                }
                val forwarder = attachedForwarder ?: forwarderFor(filePath, closingText) ?: return@submit false
                if (
                    closingCutPublishesBufferUtil(
                        closingText = closingText,
                        replicaText = forwarder.replicaText(),
                        canonicalContentHash = forwarder.canonicalContentHash,
                        binaryAttributedAncestorHashes = forwarder.binaryAttributedAncestorHashes,
                        contentHash = ::contentHash,
                    )
                ) {
                    forwarder.ensureEditorText(closingText)
                } else {
                    // `#acceptedwriterollforward`: the op record names the closing buffer as a
                    // stale copy of writes the binary already accepted (a registration's
                    // roll-forward projection had not landed when the tab closed). It holds
                    // nothing canonical lacks; publishing it would delete those writes.
                    log.info(
                        "[crdt-replica] closing cut of ${File(filePath).name} is a stale copy of accepted writes; " +
                            "keeping canonical instead of publishing it; " +
                            "buffer_hash=${contentHash(closingText)} " +
                            "canonical_hash=${forwarder.canonicalContentHash ?: "unknown"} (#acceptedwriterollforward)",
                    )
                }
                shadows[filePath] = ReplicaShadow(closingText)
                clearLocalPending(filePath)
                if (forwarders.remove(filePath, forwarder)) {
                    forwarder.deregister()
                }
                templateValidation.remove(filePath)
                fileCacheConflicts.remove(filePath)
                true
            // Closing the editor removes the only replica that can settle this
            // cut. Do not apply the ordinary short RPC budget here: a large
            // document can legitimately spend several seconds broadcasting
            // its final update, and returning early would let this queued task
            // deregister the replica after the caller had retained authority.
            // This runs on the content-report worker, never the EDT, so wait for
            // the serialized resolver to finish before emitting the close fact.
            }.get()
        } catch (e: Exception) {
            log.warn("[crdt-replica] closing editor cut publish failed for $filePath: ${e.message}")
            false
        }
    }

    private fun clearClosingDocumentState(filePath: String) {
        clearLocalPending(filePath)
        templateValidation.remove(filePath)
        fileCacheConflicts.remove(filePath)
    }

    /** Retire [checkpoint] and receipt its Lazily-ledgered settle wait. */
    private fun retireUndurableLocalForward(filePath: String, checkpoint: UndurableLocalForward) {
        if (undurableLocalForwards.remove(filePath, checkpoint)) undurableLocalForwardWaits.clear(filePath)
    }

    /**
     * `#captureddeltalivelock`: settle a local delta the replica applied whose
     * durable publish was not acknowledged, before the retained burst is
     * forwarded again. Answers the captured splices still owed (all of
     * [capturedEdits] when no checkpoint applies), or null to retain the whole
     * burst and retry. See [undurableLocalForwardSettlementUtil].
     */
    private fun settleUndurableLocalForward(
        filePath: String,
        capturedEdits: List<CapturedLocalEditorEdit>,
    ): List<CapturedLocalEditorEdit>? {
        val checkpoint = undurableLocalForwards[filePath] ?: return capturedEdits
        val settlement =
            undurableLocalForwardSettlementUtil(
                checkpointShadow = checkpoint.shadowText,
                checkpointCapturedEdits = checkpoint.capturedEdits,
                checkpointResultText = checkpoint.batch.resultingText,
                checkpointEpoch = checkpoint.projectionEpoch,
                currentEpoch = nonOperatorMutationEpoch(filePath),
                shadow = shadows[filePath]?.toString(),
                capturedEdits = capturedEdits,
                attempts = undurableLocalForwardWaits.count(filePath),
                canonicalCarriesCheckpoint = { canonicalCarriesUndurableLocalForward(filePath, checkpoint) },
            )
        return when (settlement) {
            UndurableLocalForwardSettlement.NotApplicable -> {
                retireUndurableLocalForward(filePath, checkpoint)
                capturedEdits
            }

            UndurableLocalForwardSettlement.Pending -> {
                undurableLocalForwardWaits.recordFailure(filePath, "undurable-local-delta-unsettled")
                requestRemoteDrain(filePath, "undurable-local-delta-retry")
                null
            }

            UndurableLocalForwardSettlement.Abandoned -> {
                val attempts = undurableLocalForwardWaits.count(filePath) + 1
                retireUndurableLocalForward(filePath, checkpoint)
                log.warn(
                    "[crdt-replica] unacknowledged local delta for ${File(filePath).name} was not carried by " +
                        "canonical after $attempts attempts; " +
                        "shadow_hash=${contentHash(checkpoint.shadowText)} " +
                        "delta_hash=${contentHash(checkpoint.batch.resultingText)} " +
                        "recovery=undurable-local-delta-unsettled (rebasing the whole captured burst)",
                )
                capturedEdits
            }

            is UndurableLocalForwardSettlement.Settled -> {
                retireUndurableLocalForward(filePath, checkpoint)
                val settledShadow = settlement.settledShadow
                shadows[filePath] = ReplicaShadow(settledShadow)
                log.warn(
                    "[crdt-replica] controller canonical carries the unacknowledged local delta for " +
                        "${File(filePath).name}; advancing the native baseline. " +
                        "shadow_hash=${contentHash(checkpoint.shadowText)} " +
                        "settled_hash=${contentHash(settledShadow)} " +
                        "remaining_splices=${settlement.remaining.size} recovery=undurable-local-delta-settled",
                )
                val current = forwarders[filePath]
                if (current?.replicaText() != settledShadow) {
                    // Canonical advanced past the delta (a response, say). The
                    // remaining splices rebase from the settled baseline; the
                    // ordinary remote delivery then projects the replica.
                    retainedCanonicalProjectionPaths.add(filePath)
                    requestRemoteDrain(filePath, "undurable-local-delta-settled")
                } else if (
                    settlement.remaining.isEmpty() &&
                    runCatching { projectSettledVisibleState(filePath, current, settledShadow) }.getOrDefault(false)
                        .not()
                ) {
                    requestRemoteDrain(filePath, "local-visible-projection-retry")
                }
                settlement.remaining
            }
        }
    }

    /**
     * `#captureddeltalivelock`: true when controller canonical provably carries
     * [checkpoint]'s splices. The holding endpoint, while still attached,
     * re-sends the identical CRDT ops first; that publish result is not trusted
     * alone, only the canonical text is.
     */
    private fun canonicalCarriesUndurableLocalForward(
        filePath: String,
        checkpoint: UndurableLocalForward,
    ): Boolean {
        val current = forwarders[filePath]
        if (current === checkpoint.forwarder && current.holdsUndurableLocalEdits) {
            current.republishUndurableLocalEdits()
        }
        val root = resolveProjectRoot(filePath) ?: return false
        val canonical = CpSocketReplicaTransport(root).currentCanonicalText(filePath) ?: return false
        if (canonical == checkpoint.batch.resultingText) return true
        return NativePatching.capturedSplicesContained(checkpoint.shadowText, canonical, checkpoint.batch) == true
    }


    private fun finishPagedHold(
        filePath: String,
        hold: List<CapturedLocalEditorEdit>?,
    ): LocalEditorForwardResult {
        if (hold != null) {
            pagedLocalSpliceHolds[filePath] = hold
        } else {
            pagedLocalSpliceHolds.remove(filePath)
        }
        return LocalEditorForwardResult.Retry
    }

    private fun forwardLocalEditsFromShadow(
        filePath: String,
        capturedEdits: List<CapturedLocalEditorEdit>,
    ): LocalEditorForwardResult {
        val started = System.nanoTime()
        var retryHold: List<CapturedLocalEditorEdit>? = null
        if (capturedEdits.isEmpty()) return LocalEditorForwardResult.Applied
        val currentEpoch = nonOperatorMutationEpoch(filePath)
        var currentEdits = currentEpochCapturedEditsUtil(capturedEdits, currentEpoch)
        if (currentEdits.isEmpty()) {
            log.debug(
                "[crdt-replica] dropped stale operator splice batch for $filePath after a newer non-operator projection",
            )
            requestRemoteDrain(filePath, "stale-operator-event-fenced")
            return LocalEditorForwardResult.Fenced
        }
        val beforeShadow = shadows[filePath] ?: return finishPagedHold(filePath, retryHold)
        var direct = prepareLocalEditorEditsUtil(beforeShadow, currentEdits)
        if (
            direct == null &&
            localEditorSpliceBaseLengthMismatchUtil(beforeShadow.length, currentEdits)
        ) {
            val paged = pageMissingBaseSpliceHoldUtil(beforeShadow.length, currentEdits)
            if (paged.paged && paged.retained.isEmpty()) {
                // The base already contains text this replica lacks. Drop the
                // backlog instead of retaining it and draining the whole buffer
                // on the control thread. Do not materialize the shadow.
                log.warn(
                    "[crdt-replica] paged local splices for ${File(filePath).name}: their base includes text the " +
                        "replica lacks; shadow_chars=${beforeShadow.length} splices=${currentEdits.size} " +
                        "retained=0 dropped=${paged.dropped} recovery=paged-missing-base (#agentpatchlineage)",
                )
                return LocalEditorForwardResult.Fenced
            }
            if (paged.paged) {
                // A smaller document keeps the bounded suffix. The dropped prefix
                // is not forwarded and is not put back on the retry hold.
                log.warn(
                    "[crdt-replica] paged local splices for ${File(filePath).name}: kept a bounded suffix; " +
                        "shadow_chars=${beforeShadow.length} splices=${currentEdits.size} " +
                        "retained=${paged.retained.size} dropped=${paged.dropped} " +
                        "recovery=paged-missing-base-suffix (#agentpatchlineage)",
                )
                currentEdits = paged.retained
                retryHold = currentEdits
                direct = prepareLocalEditorEditsUtil(beforeShadow, currentEdits)
            }
        }
        val beforeText by lazy(LazyThreadSafetyMode.NONE) { beforeShadow.toString() }
        var rebasedPastAgentPatch = false
        var reconstructedMissingBase: String? = null
        val batch =
            direct
                ?: rebaseSplicesPastMissingAgentPatch(filePath, beforeText, currentEdits)
                    ?.also { rebasedPastAgentPatch = true }
                    ?.toReplicaBatch()
                ?: reconstructSplicesFromVisibleCut(filePath, beforeText, currentEdits)
                    ?.also { reconstructedMissingBase = it.capturedBaseText }
                    ?.batch
                    ?.toReplicaBatch()
                ?: run {
                    log.debug(
                        "[crdt-replica] retained local splice batch for $filePath because its exact shadow range no longer matches",
                    )
                    requestRemoteDrain(filePath, "captured-local-splice-baseline-mismatch")
                    return finishPagedHold(filePath, retryHold)
                }
        if (currentEpoch != nonOperatorMutationEpoch(filePath)) {
            requestRemoteDrain(filePath, "stale-operator-event-fenced")
            return LocalEditorForwardResult.Fenced
        }
        val editorShadow = batch.resultingShadow
        val editorText by lazy(LazyThreadSafetyMode.NONE) { editorShadow.toString() }
        // GH #282: TypingTracker can reach the splice worker before the ordinary
        // open-document attach observes this file. A plain markdown buffer has no
        // replica to converge, so retaining this batch as Retry would run both the
        // local worker and controller registration forever. Advance the local
        // shadow and finish this event terminally. A later edit that adds an
        // agent-doc marker is reclassified from its current text and can attach.
        if (forwarders[filePath]?.attached != true && !isAgentDocDocumentTextUtil(editorText)) {
            recordNotAgentDocDocument(filePath)
            shadows[filePath] = editorShadow
            return LocalEditorForwardResult.Fenced
        }
        val forwarder =
            forwarderFor(
                filePath = filePath,
                initialEditorShadow = beforeShadow,
                deferCanonicalProjectionForPendingLocal = true,
            )
        if (forwarder == null) {
            shadows[filePath] = beforeShadow
            return finishPagedHold(filePath, retryHold)
        }
        val replicaShadow = forwarder.replicaShadow()
        val baselineMatches = localReplicaBaselineDecisionUtil(replicaShadow, beforeShadow) ==
            LocalReplicaBaselineDecision.ForwardLocal
        // `#captureddeltalivelock`: the endpoint that applied this burst's splices
        // without a durable receipt, if any.
        var undurableHolder: CrdtReplicaForwarder? = null
        val forwarded =
            when {
                reconstructedMissingBase != null ->
                    rebootstrapCanonicalAndForwardCapturedLocalEdit(
                        filePath = filePath,
                        capturedBaseText = reconstructedMissingBase!!,
                        visibleEditorText = editorText,
                        staleForwarder = forwarder,
                        batch = batch.toTextBatch(),
                    )
                baselineMatches -> {
                    currentEpoch == nonOperatorMutationEpoch(filePath) &&
                        forwarder.forwardLocalEdits(batch).also { durable ->
                            if (!durable && forwarder.holdsUndurableLocalEdits) undurableHolder = forwarder
                        }
                }
                else ->
                    rebootstrapCanonicalAndForwardCapturedLocalEdit(
                        filePath = filePath,
                        capturedBaseText = beforeText,
                        visibleEditorText = editorText,
                        staleForwarder = forwarder,
                        batch = batch.toTextBatch(),
                        onUndurableForward = { holder -> undurableHolder = holder },
                    )
            }
        if (!forwarded) {
            // Retain the exact captured base. Advancing the shadow before the
            // delta reaches a canonical replica loses the only safe rebase
            // proof and turns the next retry into whole-editor adoption.
            shadows[filePath] = beforeShadow
            undurableHolder?.let { holder ->
                // `#captureddeltalivelock`: the replica applied this burst but the
                // controller receipt was lost or refused. Record exactly which
                // splices it holds so the retry settles them by canonical proof
                // instead of rebasing them (plus later typing) over a canonical
                // that may already carry them.
                undurableLocalForwardWaits.clear(filePath)
                undurableLocalForwards[filePath] =
                    UndurableLocalForward(
                        forwarder = holder,
                        shadowText = beforeText,
                        capturedEdits = capturedEdits,
                        batch = batch.toTextBatch(),
                        projectionEpoch = currentEpoch,
                    )
                log.warn(
                    "[crdt-replica] local delta reached the replica without a durable receipt for " +
                        "${File(filePath).name}; shadow_hash=${contentHash(beforeText)} " +
                        "delta_hash=${contentHash(editorText)} splices=${batch.edits.size} " +
                        "recovery=settle-undurable-local-delta",
                )
            }
            if (!baselineMatches) {
                retainedCanonicalProjectionPaths.add(filePath)
                log.warn(
                    "[crdt-replica] local delta found a stale native baseline for ${File(filePath).name}; " +
                        "shadow_hash=${contentHash(beforeText)} " +
                        "replica_hash=${replicaShadow?.contentHash ?: "missing"} " +
                        "recovery=canonical-rebootstrap-captured-local-delta",
                )
            }
            requestRemoteDrain(filePath, "captured-local-delta-retry")
            return finishPagedHold(filePath, retryHold)
        }
        shadows[filePath] = editorShadow
        if (forwarders[filePath]?.replicaShadow()?.matches(editorShadow) != true) {
            retainedCanonicalProjectionPaths.add(filePath)
            requestRemoteDrain(filePath, "rebased-local-splices-projection")
        }
        if (rebasedPastAgentPatch) {
            // `#agentpatchlineage`: the editor still shows the agent patch the
            // replica lacks, so the operator-only text is not the visible state.
            // The controller folds that patch from its own receipt; the remote
            // apply then re-aligns the shadow with the editor.
            requestRemoteDrain(filePath, "rebased-past-agent-patch")
        } else if (!projectSettledVisibleState(filePath, forwarders[filePath]!!, editorShadow)) {
            requestRemoteDrain(filePath, "local-visible-projection-retry")
        }
        val inputReceipt = editorInputReceiptUtil(currentEdits, ::contentHash)
        logSlow(
            "forward-local-delta",
            filePath,
            started,
            details =
                buildString {
                    append("splices=${batch.edits.size} before_chars=${beforeShadow.length} after_chars=${editorShadow.length}")
                    inputReceipt?.let { append(" receipt=durable ").append(it) }
                },
        )
        inputReceipt?.let { receipt ->
            val containsLargeReplacement =
                currentEdits.any { edit ->
                    edit.inputEvidence != null &&
                        editorInputEditShapeUtil(edit.oldFragment.length, edit.newFragment.length) ==
                        EditorInputEditShape.Replacement &&
                        edit.oldFragment.length >= 128
                }
            if (containsLargeReplacement) {
                log.info(
                    "[crdt-replica] local editor replacement receipt file=${File(filePath).name} " +
                        "receipt=durable $receipt classification=operator-edit-observed",
                )
            }
        }
        return LocalEditorForwardResult.Applied
    }

    /**
     * Last-resort recovery for exact editor events whose missing base predates the in-memory agent
     * lineage. A newer pending event means [visible] is beyond [edits], so wait for the next
     * coalesced flush instead of consuming or widening that newer edit.
     */
    private fun reconstructSplicesFromVisibleCut(
        filePath: String,
        beforeText: String,
        edits: List<CapturedLocalEditorEdit>,
    ): ReconstructedLocalEditorBatch? {
        if (!localEditorSpliceBaseLengthMismatchUtil(beforeText, edits)) return null
        val recovered =
            withEditorCaptureCut(filePath) { visible ->
                if (pendingLocalEditorEdits[filePath].orEmpty().isNotEmpty()) return@withEditorCaptureCut null
                reconstructCapturedLocalEditorBatchUtil(visible, edits)
            }
        if (recovered == null) return null
        log.warn(
            "[crdt-replica] reconstructed the missing editor base for ${File(filePath).name}; " +
                "shadow_chars=${beforeText.length} captured_base_chars=${recovered.capturedBaseText.length} " +
                "operator_splices=${recovered.batch.edits.size} " +
                "recovery=canonical-rebootstrap-reconstructed-local-delta (#devtmuxfeedback)",
        )
        return recovered
    }

    /**
     * `#agentpatchlineage`: the captured splices address a document of a
     * different length than the shadow (`#splicebaselength`), so replaying them
     * by offset would land them in the wrong place. When their lineage proves
     * the only missing base is one agent patch, rebase them past it; otherwise
     * answer null so the caller holds them and drains for the missing base.
     */
    private fun rebaseSplicesPastMissingAgentPatch(
        filePath: String,
        beforeText: String,
        edits: List<CapturedLocalEditorEdit>,
    ): PreparedLocalEditorBatch? {
        if (!localEditorSpliceBaseLengthMismatchUtil(beforeText, edits)) return null
        val lineage = agentMutationLineages[filePath]
        val batch =
            withEditorCaptureCut(filePath) { visible ->
                // Every splice captured up to this read-locked cut is in
                // `visible`; rebase them together so none is applied twice.
                val all = edits + pendingLocalEditorEdits[filePath].orEmpty()
                rebaseOperatorEditsPastAgentPatchUtil(beforeText, visible, all, lineage)
                    ?.also {
                        pendingLocalEditorEdits.remove(filePath)
                        // The next burst is typed into `visible`: same patch
                        // lineage, newer post-patch cut.
                        agentMutationLineages[filePath] =
                            AgentMutationLineage(
                                lineage!!.patchId,
                                agentLineageTextHashUtil(visible),
                                visible.length,
                            )
                    }
            }
        if (batch == null) {
            log.warn(
                "[crdt-replica] held local splices for ${File(filePath).name}: their base includes text the " +
                    "replica lacks; shadow_chars=${beforeText.length} splices=${edits.size} " +
                    "agent_lineage=${edits.lastOrNull()?.agentLineage ?: "-"} " +
                    "known_patch=${lineage?.patchId ?: "-"} recovery=await-missing-base (#agentpatchlineage)",
            )
            return null
        }
        log.warn(
            "[crdt-replica] rebased operator splices past unreplicated agent patch ${lineage?.patchId} for " +
                "${File(filePath).name}; shadow_chars=${beforeText.length} " +
                "operator_splices=${batch.edits.size} (#agentpatchlineage)",
        )
        return batch
    }

    private fun rebootstrapCanonicalAndForwardCapturedLocalEdit(
        filePath: String,
        capturedBaseText: String,
        visibleEditorText: String,
        staleForwarder: CrdtReplicaForwarder,
        batch: PreparedLocalEditorBatch,
        onUndurableForward: (CrdtReplicaForwarder) -> Unit = {},
    ): Boolean {
        if (forwarders[filePath] !== staleForwarder) return false
        val root = resolveProjectRoot(filePath) ?: return false
        val canonical = CpSocketReplicaTransport(root).currentCanonicalText(filePath) ?: return false
        val rebased = NativePatching.rebaseCapturedSplices(capturedBaseText, canonical, batch) ?: return false
        if (
            capturedRebaseCanReuseEndpointUtil(
                endpointReplicaText = staleForwarder.replicaText(),
                canonicalText = canonical,
                visibleEditorText = editorBufferText(filePath),
                capturedVisibleText = visibleEditorText,
            )
        ) {
            // `#steerreplicachurn`: the endpoint already holds this exact
            // canonical generation (it received the controller's update while
            // the operator's burst waited). Forward the rebased splices on it.
            // Re-registering from a full bootstrap (6.4 MB for sdk.md, 12 s)
            // raced every controller write, failed promotion, and churned the
            // replica the controller was waiting on.
            return forwarders[filePath] === staleForwarder &&
                staleForwarder.forwardLocalEdits(rebased).also { durable ->
                    if (!durable && staleForwarder.holdsUndurableLocalEdits) onUndurableForward(staleForwarder)
                }
        }
        val replacement =
            forwarderFor(
                filePath = filePath,
                bypassRegisterBackoff = true,
                replaceCached = true,
                expectedEditorTextAtSwap = visibleEditorText,
                allowPendingLocalAtSwap = true,
                bootstrapFromControllerCanonical = true,
                expectedCanonicalTextAtSwap = canonical,
                deferCanonicalProjectionForPendingLocal = true,
            )
        if (replacement == null || replacement === staleForwarder) return false
        if (
            editorBufferText(filePath) != visibleEditorText ||
            replacement.replicaText() != canonical
        ) {
            return false
        }
        return replacement.forwardLocalEdits(rebased).also { durable ->
            if (!durable && replacement.holdsUndurableLocalEdits) onUndurableForward(replacement)
        }
    }

    fun requestRemoteDrain(filePath: String? = null, reason: String = "event") {
        if (filePath == null) {
            drainAllRequested.set(true)
        } else {
            drainRequestedPaths.add(filePath)
        }
        queueRemoteDrain(reason)
    }

    /** Queue retained drain flags without creating new work. */
    private fun queueRemoteDrain(reason: String) {
        if (!shouldStartRemoteDrainUtil(remoteDrainBackoffScheduled.get())) return
        if (!drainQueued.compareAndSet(false, true)) return
        if (!shouldStartRemoteDrainUtil(remoteDrainBackoffScheduled.get())) {
            drainQueued.set(false)
            return
        }
        executor.execute {
            var appliedTotal = 0
            try {
                appliedTotal = drainRemoteUpdates(reason)
            } catch (e: Exception) {
                log.debug("[crdt-replica] remote drain skipped: ${e.message}")
            } finally {
                val moreWorkRequested = drainAllRequested.get() || drainRequestedPaths.isNotEmpty()
                if (moreWorkRequested && appliedTotal == 0) {
                    // #crdt-drain-backoff: when a drain cycle applied zero useful
                    // updates (notably when the CP socket is unavailable and every
                    // pullDelivery returns empty deltas), delay the reschedule with
                    // exponential backoff instead of re-executing immediately. A
                    // tight no-op spin generated ~70MB/min of logs and froze the IDE.
                    val delayMs = nextNoOpRescheduleBackoffMs()
                    log.debug("[crdt-replica] no-op drain cycle; backing off reschedule by ${delayMs}ms (consecutive=${consecutiveNoOpReschedules.get()})")
                    // Publish the backoff gate before releasing drainQueued so an
                    // external CRDT event cannot win the gap and start immediately.
                    scheduleRemoteDrainAfterBackoff(delayMs)
                    drainQueued.set(false)
                } else if (moreWorkRequested) {
                    consecutiveNoOpReschedules.set(0)
                    drainQueued.set(false)
                    queueRemoteDrain("rescheduled")
                } else {
                    consecutiveNoOpReschedules.set(0)
                    drainQueued.set(false)
                    // Close the request-vs-release race: a request can arrive after the
                    // moreWorkRequested snapshot but before drainQueued is released.
                    if (drainAllRequested.get() || drainRequestedPaths.isNotEmpty()) {
                        queueRemoteDrain("handoff")
                    }
                }
            }
        }
    }

    /**
     * Foreground delivery recovery for a controller write that is already
     * retained in the existing replica's delivery frontier. This deliberately
     * bypasses only the background no-op drain timer: it neither clears that
     * timer nor replaces the replica. Re-registering from the visible editor
     * here would publish the pre-delivery buffer back into canonical and undo
     * the controller write before the editor had a chance to apply it.
     */
    fun requestUrgentRemoteDrain(filePath: String, reason: String) {
        documentWorkers.forDocument(filePath).execute {
            val forwarder = forwarders[filePath] ?: return@execute
            var applied = 0
            try {
                applied = drainRemoteUpdatesFor(filePath, forwarder)
            } catch (e: Exception) {
                log.debug("[crdt-replica] urgent remote drain skipped for $filePath: ${e.message}")
            } finally {
                log.debug(
                    "[crdt-replica] urgent remote drain completed for ${File(filePath).name}; " +
                        "reason=$reason applied=$applied",
                )
                if (applied == 0 && !disposed.get()) {
                    requestRemoteDrain(filePath, "$reason-follow-up")
                } else if (applied > 0) {
                    // #crdtpushdrain: useful work proves the document is live again,
                    // so the escalated no-op backoff is stale. Without this reset the
                    // gate stays parked at its previous (up to 30s) delay and the
                    // *next* controller push is suppressed all over again.
                    consecutiveNoOpReschedules.set(0)
                }
            }
        }
    }

    private fun nextNoOpRescheduleBackoffMs(): Long {
        return crdtDoublingBackoffMsUtil(consecutiveNoOpReschedules.incrementAndGet())
    }

    private fun scheduleRemoteDrainAfterBackoff(delayMs: Long, retryFilePath: String? = null) {
        if (retryFilePath != null) drainRequestedPaths.add(retryFilePath)
        if (!remoteDrainBackoffScheduled.compareAndSet(false, true)) return
        executor.schedule(
            {
                remoteDrainBackoffScheduled.set(false)
                if (!disposed.get()) queueRemoteDrain(CRDT_DRAIN_BACKOFF_REASON)
            },
            delayMs,
            TimeUnit.MILLISECONDS,
        )
    }

    private fun drainRemoteUpdates(reason: String): Int {
        val started = System.nanoTime()
        val drainAll = drainAllRequested.getAndSet(false)
        val paths = if (drainAll) {
            // Every currently requested path is already covered by this all-replica
            // snapshot. Leaving those flags behind rearms the no-op backoff forever.
            drainRequestedPaths.clear()
            forwarders.keys().toList()
        } else {
            drainRequestedPaths.toList().also { drained ->
                drained.forEach { drainRequestedPaths.remove(it) }
            }
        }
        if (paths.isEmpty()) return 0
        log.debug("[crdt-replica] draining ${paths.size} replica(s) via $reason")
        val joined = ArrayList<Pair<String, java.util.concurrent.Future<Int>>>()
        for (filePath in paths) {
            val forwarder = forwarders[filePath] ?: continue
            val documentChars = shadows[filePath]?.length ?: 0
            if (!controlThreadJoinsDocumentDrainUtil(documentChars)) {
                if (!detachedLargeDrains.add(filePath)) {
                    drainRequestedPaths.add(filePath)
                    continue
                }
                documentWorkers.forDocument(filePath).execute {
                    var applied = 0
                    try {
                        if (forwarders[filePath] === forwarder && !disposed.get()) {
                            applied = drainRemoteUpdatesFor(filePath, forwarder)
                        }
                    } catch (e: Exception) {
                        log.debug("[crdt-replica] document drain skipped for $filePath: ${e.message}")
                    } finally {
                        detachedLargeDrains.remove(filePath)
                        if (applied > 0 && !disposed.get()) {
                            requestRemoteDrain(filePath, "large-doc-drain-progress")
                        }
                    }
                }
                continue
            }
            joined.add(
                filePath to
                    documentWorkers.forDocument(filePath).submit<Int> {
                        if (forwarders[filePath] !== forwarder) {
                            0
                        } else {
                            drainRemoteUpdatesFor(filePath, forwarder)
                        }
                    },
            )
        }
        var appliedTotal = 0
        for ((filePath, drain) in joined) {
            try {
                appliedTotal += drain.get()
            } catch (e: Exception) {
                log.debug("[crdt-replica] document drain skipped for $filePath: ${e.message}")
            }
        }
        logSlow(
            "remote-drain",
            paths.firstOrNull() ?: "(none)",
            started,
            warnMs = if (appliedTotal == 0) CRDT_IDLE_WORKER_WARN_MS else CRDT_WORKER_WARN_MS,
            details = "paths=${paths.size} reason=$reason drain_all=$drainAll applied_total=$appliedTotal",
        )
        return appliedTotal
    }

    private fun drainRemoteUpdatesFor(filePath: String, forwarder: CrdtReplicaForwarder): Int {
        val started = System.nanoTime()
        var updateCount = 0
        var selfEchoCount = 0
        var peerUpdateCount = 0
        var queuedForEditor = false
        var deliveryKind = "deltas"
        var usefulWork = 0
        if (hasPendingLocal(filePath) || remoteEditorApplyPaths.contains(filePath)) return 0
        try {
            val expectedShadow = shadows[filePath] ?: return 0
            val expectedText by lazy(LazyThreadSafetyMode.NONE) { expectedShadow.toString() }
            // D2: a replace delivery (out-of-band deletion re-bootstrap) installs
            // the corrected canonical only when the editor buffer still matches
            // the local replica baseline; normal deltas are merged into the native
            // replica first, then applied to the editor in one EDT command.
            val delivery = forwarder.pullRemoteDelivery()
            if (pullDeliveryRequestsReplicaRefreshUtil(delivery)) {
                val reason = (delivery as ReplicaPullDelivery.Unavailable).reason
                refreshReplicaAfterTransportLoss(filePath, forwarder, expectedText, reason)
                return usefulWork
            }
            if (delivery is ReplicaPullDelivery.Replace) {
                deliveryKind = "replace"
            queuedForEditor = applyReplaceDelivery(filePath, forwarder, expectedText, delivery.text)
                usefulWork += if (queuedForEditor) 1 else 0
                return usefulWork
            }
            val updates = (delivery as ReplicaPullDelivery.Deltas).updates
            updateCount = updates.size
            if (forwarder.historyDivergent) {
                // `#divergentapplyreregister`: an earlier drain deferred or
                // suppressed this replica's re-register. The mark outlives the
                // refused delivery, so retry even when nothing is pending now;
                // applying anything to this replica would still be wrong.
                deliveryKind = "divergent"
                if (reregisterAfterDivergentHistory(filePath, forwarder, expectedText)) usefulWork = 1
                return usefulWork
            }
            if (updates.isEmpty()) {
                if (retainedCanonicalProjectionPaths.contains(filePath)) {
                    val canonical = forwarder.replicaText()
                    if (canonical != null && canonical != expectedText) {
                        queueRemoteTextApply(filePath, expectedText, canonical, forwarder, emptyList())
                    }
                }
                return usefulWork
            }

            val baselineAccepted = editorReplicaBaselineMatches(filePath, forwarder, expectedText, updates)
            if (!baselineAccepted) {
                return remoteDrainProgressCountUtil(
                    baselineAccepted = false,
                    peerUpdateCount = updateCount,
                    visibleProjectionAdvanced = false,
                )
            }
            val appliedRemoteUpdates = mutableListOf<ReplicaRemoteUpdate>()
            var converged: String? = null
            var visibleProjectionAdvanced = false
            for (update in updates) {
                if (hasPendingLocal(filePath)) break
                if (!shouldApplyRemoteCrdtUpdateUtil(update, forwarder.clientId)) {
                    selfEchoCount++
                    val visibleText = editorBufferText(filePath) ?: expectedText
                    if (!projectSettledVisibleState(filePath, forwarder, visibleText)) {
                        requestRemoteDrain(filePath, "self-echo-projection-retry")
                    }
                    continue
                }
                peerUpdateCount++
                converged = forwarder.applyRemoteUpdate(update.update) ?: break
                appliedRemoteUpdates.add(update)
            }
            if (forwarder.historyDivergent) {
                // `#divergentapplyreregister`: never project a replica that holds
                // another CRDT history, even the updates it applied before the
                // refusal; re-register from the buffer now instead of waiting
                // out the controller's redelivery budget.
                deliveryKind = "divergent"
                if (reregisterAfterDivergentHistory(filePath, forwarder, expectedText)) usefulWork = 1
                return usefulWork
            }

            val targetText = converged
            if (targetText != null && appliedRemoteUpdates.isNotEmpty() && !hasPendingLocal(filePath)) {
                val projectionExpectedText =
                    if (
                        retainedCanonicalProjectionPaths.contains(filePath) &&
                        !TypingTracker.hasUnsyncedOperatorEdits(filePath)
                    ) {
                        editorBufferText(filePath) ?: expectedText
                    } else {
                        expectedText
                    }
                when (
                    queueRemoteTextApply(
                        filePath,
                        projectionExpectedText,
                        targetText,
                        forwarder,
                        appliedRemoteUpdates,
                    )
                ) {
                    RemoteTextApplyDisposition.Queued -> {
                        queuedForEditor = true
                        visibleProjectionAdvanced = true
                    }
                    RemoteTextApplyDisposition.Recovered -> visibleProjectionAdvanced = true
                    RemoteTextApplyDisposition.RetryFailClosed -> {
                        editorBufferText(filePath)?.let { current -> shadows[filePath] = ReplicaShadow(current) }
                    }
                }
            }
            usefulWork = remoteDrainProgressCountUtil(
                baselineAccepted = true,
                peerUpdateCount = peerUpdateCount,
                visibleProjectionAdvanced = visibleProjectionAdvanced,
            )
        } finally {
            logSlow(
                "remote-drain-file",
                filePath,
                started,
                warnMs = if (usefulWork == 0) CRDT_IDLE_WORKER_WARN_MS else CRDT_WORKER_WARN_MS,
                details = "delivery=$deliveryKind updates=$updateCount peer=$peerUpdateCount self=$selfEchoCount queued=$queuedForEditor",
            )
        }
        return usefulWork
    }

    /**
     * D2 — apply a REPLACE delivery: install the corrected canonical text into the
     * buffer wholesale (an out-of-band deletion the additive CRDT delta cannot
     * express), then re-bootstrap the local replica node so later deltas are
     * relative to the corrected state. Never clobbers editor-buffer text that
     * has advanced past the local replica baseline; in that case the buffer is
     * published back through the relay and the replacement is dropped.
     */
    private fun applyReplaceDelivery(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
        expectedText: String,
        canonical: String,
    ): Boolean {
        val remoteState =
            templateStructureState(
                filePath,
                canonical,
                TemplateValidationPlane.Lane.RemoteCandidate,
                "replace-remote",
            )
        if (!remoteReplaceStructureAcceptedUtil(remoteState)) {
            recoverRejectedRemoteCanonical(
                filePath = filePath,
                expectedText = expectedText,
                remoteText = canonical,
                staleForwarder = forwarder,
                remoteState = remoteState,
            )
            return false
        }
        if (hasPendingLocal(filePath)) return false
        val started = System.nanoTime()
        var installed = false
        var deferredEditorText: String? = null
        var unsettledOperatorBuffer: String? = null
        val replicaText = forwarder.replicaText()
        val largeReplace =
            canonical.length >= LARGE_EDITOR_VIEW_CHARS || expectedText.length >= LARGE_EDITOR_VIEW_CHARS
        // Hunks are ready before the EDT so a large replace is not one whole-buffer
        // replaceString (that reformat walks every blockquote and every range marker).
        val replaceHunks =
            if (largeReplace) remoteEditorApplyHunksUtil(expectedText, canonical) else emptyList()
        // GH #492: decide on the live buffer BEFORE closing the operator-op
        // epoch. Closing it is the causal fence for a projection that will land;
        // a REPLACE the buffer refuses (unaccepted operator text) or defers
        // (divergence) lands nothing, and closing the epoch anyway discarded the
        // captured keystrokes of every prompt typed while REPLACEs kept arriving
        // (`crdt_rebootstrap_pull action=replace_buffer` then
        // `editor_op_epoch_closed` after each insert).
        val preflightBuffer = editorBufferText(filePath)
        val preflight =
            replaceDeliveryPreflightUtil(
                settledShadow = (settledShadows[filePath] ?: nativeReloadSettledShadows[filePath])?.toString(),
                bufferText = preflightBuffer,
                expectedText = expectedText,
                replicaText = replicaText,
                canonicalText = canonical,
            )
        when (preflight) {
            ReplaceDeliveryPreflight.REFUSE_UNSETTLED_OPERATOR_TEXT -> unsettledOperatorBuffer = preflightBuffer
            ReplaceDeliveryPreflight.DEFER_DIVERGED -> deferredEditorText = preflightBuffer
            ReplaceDeliveryPreflight.APPLY, ReplaceDeliveryPreflight.ALREADY_VISIBLE -> Unit
        }
        val epochClosed = replaceDeliveryClosesOperatorEpochUtil(preflight)
        if (epochClosed && !prepareNonOperatorEditorMutationOnWorker(filePath)) {
            log.warn("[crdt-replica] replace delivery retained because native op-capture fencing failed for $filePath")
            scheduleTemplateGuardRecoveryRetry(filePath, "replace-delivery-op-epoch")
            return false
        }
        try {
            if (unsettledOperatorBuffer == null && deferredEditorText == null) ApplicationManager.getApplication().invokeAndWait {
                val edtStarted = System.nanoTime()
                try {
                    val targetFile = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return@invokeAndWait
                    val document = FileDocumentManager.getInstance().getDocument(targetFile) ?: return@invokeAndWait
                    // The REPLACE analogue of the re-register operator-text hold:
                    // decide on the live buffer BEFORE the clean/unsaved gate. Run
                    // Agent Doc saves the document first, so a REPLACE retained while
                    // the buffer was unsaved used to pass every later gate (shadow ==
                    // buffer == local replica, because the operator's keystrokes are
                    // local CRDT ops) and wipe text the controller never accepted
                    // (lazily.md 2026-10-01 21:42:17: queue edits reverted on Run).
                    val liveBuffer = document.text
                    if (
                        replaceDeliveryWouldClobberUnsettledOperatorTextUtil(
                            settledShadow = (settledShadows[filePath] ?: nativeReloadSettledShadows[filePath])?.toString(),
                            bufferText = liveBuffer,
                            canonicalText = canonical,
                        )
                    ) {
                        unsettledOperatorBuffer = liveBuffer
                        return@invokeAndWait
                    }
                    if (!refreshCleanDocumentBeforeRemoteApply(filePath, targetFile, document)) {
                        deferredEditorText = document.text
                        return@invokeAndWait
                    }
                    val before = document.text
                    if (before == canonical) {
                        shadows[filePath] = ReplicaShadow(canonical)
                        installed = persistRemoteCrdtTextIfSafe(
                            filePath,
                            document,
                            expectedText,
                            canonical,
                            before,
                        ).diskPersisted
                        return@invokeAndWait
                    }
                    if (hasPendingLocal(filePath)) return@invokeAndWait
                    if (!remoteCrdtReplaceStillCurrentUtil(expectedText, before, replicaText)) {
                        val editorHash = contentHash(before)
                        val expectedHash = contentHash(expectedText)
                        val replicaHash = replicaText?.let(::contentHash) ?: "missing"
                        log.warn(
                            "[crdt-replica] replace delivery observed non-operator editor divergence for $filePath: " +
                                "editor_hash=$editorHash expected_hash=$expectedHash replica_hash=$replicaHash canonical_hash=${contentHash(canonical)}"
                        )
                        deferredEditorText = before
                        return@invokeAndWait
                    }
                    if (!remoteCrdtDiskCanPersistUtil(expectedText, canonical, readRawDiskText(filePath))) {
                        log.warn(
                            "[crdt-replica] replace delivery rejected because disk contains novel external text for $filePath; " +
                                "expected_hash=${contentHash(expectedText)} canonical_hash=${contentHash(canonical)}"
                        )
                        return@invokeAndWait
                    }
                    if (!epochClosed) {
                        // GH #492: the worker saw the canonical already visible and
                        // left the operator epoch open. A buffer that moved since is
                        // never overwritten without its causal fence; retain the
                        // canonical for the lazy projection instead.
                        deferredEditorText = before
                        return@invokeAndWait
                    }
                    advanceNonOperatorMutationEpoch(filePath)
                    applyingRemote.add(filePath)
                    try {
                        runUndoableRemoteUpdateCommand(document) {
                            if (largeReplace && replaceHunks.isNotEmpty()) {
                                installCheapHighlighterForLargeRemoteApply(project, document)
                                preserveOperatorEditorViewStateUtil(project, document, replaceHunks) {
                                    applyPreparedDocumentHunks(document, replaceHunks)
                                }
                            } else {
                                preserveOperatorEditorViewStateUtil(project, document) {
                                    applyMinimalDocumentEditUtil(document, before, canonical)
                                }
                            }
                        }
                        shadows[filePath] = ReplicaShadow(canonical)
                        installed = persistRemoteCrdtTextIfSafe(
                            filePath,
                            document,
                            expectedText,
                            canonical,
                            before,
                        ).diskPersisted
                        if (installed) {
                            log.info("[crdt-replica] applied and saved REPLACE re-bootstrap for $filePath (${canonical.length} chars)")
                        } else {
                            scheduleTemplateGuardRecoveryRetry(
                                filePath,
                                "replace-delivery-persist-rollback",
                            )
                        }
                    } finally {
                        applyingRemote.remove(filePath)
                    }
                } finally {
                    logSlow("replace-apply-edt", filePath, edtStarted, warnMs = CRDT_EDT_WARN_MS, details = "target_chars=${canonical.length}")
                }
            }
        } finally {
            logSlow("replace-apply-total", filePath, started, details = "target_chars=${canonical.length} installed=$installed deferred=${deferredEditorText != null}")
        }
        unsettledOperatorBuffer?.let { bufferText ->
            // The canonical in a REPLACE wholesale-replaces the local replica, so
            // the operator ops it lacks would be destroyed, not merged. Re-register
            // from the live buffer instead. Registration publishes the exact
            // readable IDE buffer; causal proofs remain diagnostic and retained
            // controller work replays later through the editor-owned path.
            log.warn(
                "[crdt-replica] REPLACE refused: the live buffer holds operator text the controller never " +
                    "accepted for $filePath; re-registering from the buffer instead of projecting canonical over it. " +
                    "buffer_hash=${contentHash(bufferText)} " +
                    "settled_hash=${(settledShadows[filePath] ?: nativeReloadSettledShadows[filePath])?.contentHash ?: "missing"} " +
                    "canonical_hash=${contentHash(canonical)}",
            )
            retainedCanonicalProjectionPaths.remove(filePath)
            refreshReplicaAfterTransportLoss(
                filePath,
                forwarder,
                bufferText,
                "replace-delivery-unsettled-operator-text",
            )
            return false
        }
        deferredEditorText?.let { editorText ->
            log.warn(
                "[crdt-replica] CP replace retained while the live editor diverges for $filePath; " +
                    "editor_hash=${contentHash(editorText)} canonical_hash=${contentHash(canonical)}",
            )
            retainedCanonicalProjectionPaths.add(filePath)
            requestRemoteDrain(filePath, "replace-delivery-lazy-canonical-projection")
            return false
        }
        if (installed) {
            // Re-open from the canonical bootstrap. Editing the divergent local
            // CRDT until its *text* matches would mint replacement ops and merge
            // them back into a canonical that already contains the response,
            // potentially duplicating content. A true rebootstrap discards the
            // divergent lineage and also retires its stale pending delivery.
            if (forwarders[filePath] === forwarder) {
                val reattached = forwarderFor(
                    filePath,
                    canonical,
                    bypassRegisterBackoff = true,
                    expectedEditorTextAtSwap = canonical,
                )
                if (reattached == null) {
                    log.warn("[crdt-replica] canonical re-bootstrap could not reattach ${File(filePath).name}; the normal attach path will retry")
                }
            }
        }
        return installed
    }

    private fun queueRemoteTextApply(
        filePath: String,
        expectedText: String,
        converged: String,
        forwarder: CrdtReplicaForwarder,
        updates: List<ReplicaRemoteUpdate>,
    ): RemoteTextApplyDisposition {
        // `#emptycanonicaldeadlock`: an empty canonical is never projected over a
        // non-empty buffer. Route it like a malformed remote: the unchanged exact
        // editor baseline rebuilds canonical, or the buffer is held untouched.
        if (emptyCanonicalWouldClobberBufferUtil(converged, editorBufferText(filePath) ?: expectedText)) {
            log.warn(
                "[crdt-replica] refusing to project an EMPTY canonical over the non-empty buffer of " +
                    "${File(filePath).name}; expected_hash=${contentHash(expectedText)} (#emptycanonicaldeadlock)",
            )
            return recoverRejectedRemoteCanonical(
                filePath = filePath,
                expectedText = expectedText,
                remoteText = converged,
                staleForwarder = forwarder,
                remoteState = TemplateStructureProjectionState.Invalid,
            )
        }
        val remoteState =
            templateStructureState(
                filePath,
                converged,
                TemplateValidationPlane.Lane.RemoteCandidate,
                "remote",
            )
        if (remoteState != TemplateStructureProjectionState.Exact) {
            return recoverRejectedRemoteCanonical(
                filePath = filePath,
                expectedText = expectedText,
                remoteText = converged,
                staleForwarder = forwarder,
                remoteState = remoteState,
            )
        }
        // Retain authority before the native op-capture fence. That fence may
        // time out behind a compact/write RPC, but the already-pulled canonical
        // target must still block request-full-state and stale-baseline adoption.
        retainedCanonicalProjectionPaths.add(filePath)
        if (!prepareNonOperatorEditorMutationOnWorker(filePath)) {
            log.warn("[crdt-replica] remote editor apply retained because native op-capture fencing failed for $filePath")
            scheduleTemplateGuardRecoveryRetry(filePath, "remote-editor-apply-op-epoch")
            return RemoteTextApplyDisposition.RetryFailClosed
        }
        remoteEditorApplyPaths.add(filePath)
        val effectCounter =
            remoteEditorEffectGenerations
                .computeIfAbsent(filePath) { AtomicLong(0L) }
        val effectGeneration = effectCounter.get() + 1L
        val outcome = remoteEditorApplies.ingress(
            filePath,
            PendingRemoteEditorApply(
                filePath = filePath,
                expectedText = expectedText,
                targetText = converged,
                effectToken =
                    RemoteEditorEffectToken(
                        generation = effectGeneration,
                        endpoint = forwarder,
                    ),
                hunks = remoteEditorApplyHunksUtil(expectedText, converged),
            ),
        )
        if (outcome != IngressOutcome.Blocked && outcome != IngressOutcome.Dropped) {
            effectCounter.set(effectGeneration)
        }
        log.debug(
            "[crdt-replica] remote editor apply ${outcome.name.lowercase()} for ${File(filePath).name}; " +
                "pending_keys=${remoteEditorApplies.pendingKeyCount()} updates=${updates.size}",
        )
        scheduleRemoteEditorApply()
        return if (outcome != IngressOutcome.Blocked && outcome != IngressOutcome.Dropped) {
            RemoteTextApplyDisposition.Queued
        } else {
            scheduleTemplateGuardRecoveryRetry(filePath, "remote-editor-apply-${outcome.name.lowercase()}")
            RemoteTextApplyDisposition.RetryFailClosed
        }
    }

    private fun recoverRejectedRemoteCanonical(
        filePath: String,
        expectedText: String,
        remoteText: String,
        staleForwarder: CrdtReplicaForwarder,
        remoteState: TemplateStructureProjectionState,
    ): RemoteTextApplyDisposition {
        retainedCanonicalProjectionPaths.add(filePath)
        val editorText = editorBufferText(filePath)
        val editorState =
            editorText?.let {
                templateStructureState(
                    filePath,
                    it,
                    TemplateValidationPlane.Lane.Editor,
                    "template-guard-recovery-editor",
                )
            }
        val decision =
            remoteTemplateProjectionDecisionUtil(
                remoteState = remoteState,
                editorState = editorState,
                editorMatchesExpected = editorText == expectedText,
                recoveryInFlight = templateGuardRecoveryPaths.contains(filePath),
            )
        if (decision != RemoteTemplateProjectionDecision.RecoverEditorBaseline || editorText == null) {
            log.warn(
                "[crdt-replica] rejected malformed remote projection for ${File(filePath).name}; " +
                    "remote_state=$remoteState editor_state=$editorState " +
                    "expected_hash=${contentHash(expectedText)} remote_hash=${contentHash(remoteText)} " +
                    "recovery=bounded-template-guard-retry",
            )
            scheduleTemplateGuardRecoveryRetry(filePath, "template-guard-rejected-remote")
            return RemoteTextApplyDisposition.RetryFailClosed
        }
        if (!templateGuardRecoveryPaths.add(filePath)) {
            scheduleTemplateGuardRecoveryRetry(filePath, "template-guard-recovery-in-flight")
            return RemoteTextApplyDisposition.RetryFailClosed
        }
        try {
            val replacement =
                forwarderFor(
                    filePath = filePath,
                    initialEditorText = editorText,
                    bypassRegisterBackoff = true,
                    replaceCached = true,
                    expectedEditorTextAtSwap = editorText,
                    bootstrapFromControllerCanonical = true,
                )
            if (replacement == null || replacement === staleForwarder) {
                scheduleTemplateGuardRecoveryRetry(filePath, "template-guard-reregister")
                return RemoteTextApplyDisposition.RetryFailClosed
            }
            // `#acceptedwriterollforward`: the replacement's registration may already have rolled
            // writes the binary accepted forward onto this exact buffer under the op record, and
            // queued that fenced projection. Republishing the editor baseline here would delete
            // them from canonical again; keep the roll-forward unless the template guard rejects it.
            val replacementText = replacement.replicaText()
            val baseline =
                templateGuardRecoveryBaselineUtil(
                    editorText = editorText,
                    replicaText = replacementText,
                    acceptedWriteRollForwardTarget = replacement.acceptedWriteRollForwardTarget,
                    replicaStructureExact =
                        replacementText?.let {
                            templateStructureState(
                                filePath,
                                it,
                                TemplateValidationPlane.Lane.RemoteCandidate,
                                "template-guard-recovery-roll-forward",
                            ) == TemplateStructureProjectionState.Exact
                        } ?: false,
                )
            if (baseline == TemplateGuardRecoveryBaseline.KeepAcceptedWriteRollForward) {
                clearTemplateGuardRecoveryBackoff(filePath)
                log.warn(
                    "[crdt-replica] rejected malformed remote projection for ${File(filePath).name}; " +
                        "the re-registered replica rolled accepted writes forward onto the editor baseline, " +
                        "keeping them instead of republishing the baseline; " +
                        "editor_hash=${contentHash(editorText)} canonical_hash=${replacementText?.let(::contentHash)} " +
                        "rejected_hash=${contentHash(remoteText)} (#acceptedwriterollforward)",
                )
                requestRemoteDrain(filePath, "template-guard-accepted-write-roll-forward")
                return RemoteTextApplyDisposition.Recovered
            }
            replacement.ensureEditorText(editorText)
            if (replacement.replicaText() != editorText || editorBufferText(filePath) != editorText) {
                scheduleTemplateGuardRecoveryRetry(filePath, "template-guard-editor-adopt")
                return RemoteTextApplyDisposition.RetryFailClosed
            }
            shadows[filePath] = ReplicaShadow(editorText)
            retainedCanonicalProjectionPaths.remove(filePath)
            clearTemplateGuardRecoveryBackoff(filePath)
            if (!projectSettledVisibleState(filePath, replacement, editorText)) {
                scheduleTemplateGuardRecoveryRetry(filePath, "template-guard-visible-proof")
            }
            log.warn(
                "[crdt-replica] rejected malformed remote projection and rebuilt canonical from " +
                    "the unchanged exact editor baseline for ${File(filePath).name}; " +
                    "editor_hash=${contentHash(editorText)} rejected_hash=${contentHash(remoteText)}",
            )
            requestRemoteDrain(filePath, "template-guard-editor-baseline-rebuilt")
            return RemoteTextApplyDisposition.Recovered
        } finally {
            if (!templateGuardRecoveryRetryPaths.contains(filePath)) {
                templateGuardRecoveryPaths.remove(filePath)
            }
        }
    }

    private fun scheduleTemplateGuardRecoveryRetry(filePath: String, reason: String) {
        if (!templateGuardRecoveryRetryPaths.add(filePath)) return
        templateGuardRecoveryPaths.add(filePath)
        val failureCount = templateGuardRecoveryRefusals.recordFailure(filePath, reason)
        val delayMs = crdtDoublingBackoffMsUtil(failureCount)
        log.debug(
            "[crdt-replica] template-guard recovery retry scheduled for ${File(filePath).name}; " +
                "reason=$reason delay_ms=$delayMs failures=$failureCount",
        )
        documentWorkers.forDocument(filePath).schedule(
            {
                templateGuardRecoveryRetryPaths.remove(filePath)
                templateGuardRecoveryPaths.remove(filePath)
                if (!disposed.get()) requestRemoteDrain(filePath, "template-guard-retry")
            },
            delayMs,
            TimeUnit.MILLISECONDS,
        )
    }

    private fun clearTemplateGuardRecoveryBackoff(filePath: String) {
        templateGuardRecoveryRefusals.clear(filePath)
        templateGuardRecoveryRetryPaths.remove(filePath)
    }

    private fun scheduleRemoteEditorApply() {
        if (disposed.get() || project.isDisposed) return
        if (!remoteEditorApplyScheduled.compareAndSet(false, true)) return
        try {
            GenerationWork.invokeLater {
                try {
                    if (disposed.get() || project.isDisposed) {
                        remoteEditorApplies.clear()
                    } else {
                        remoteEditorApplies.drainOne()?.second?.let(::applyRemoteTextOnEdt)
                    }
                } finally {
                    remoteEditorApplyScheduled.set(false)
                    if (remoteEditorApplies.hasPending()) scheduleRemoteEditorApply()
                }
            }
        } catch (e: RuntimeException) {
            remoteEditorApplyScheduled.set(false)
            throw e
        }
    }

    private fun applyRemoteTextOnEdt(pending: PendingRemoteEditorApply) {
        val started = System.nanoTime()
        var vfsNanos = 0L
        var baselineNanos = 0L
        var mutationNanos = 0L
        var viewNanos = 0L
        fun phases() = remoteApplyPhaseMillis(vfsNanos, baselineNanos, mutationNanos, viewNanos)
        fun finish(outcome: RemoteEditorApplyOutcome) {
            logRemoteApplyPhases(pending.filePath, phases())
            completeRemoteEditorApply(pending, outcome, started)
        }
        val liveEffectGeneration = remoteEditorEffectGenerations[pending.filePath]?.get()
        if (
            !remoteEditorEffectTokenCurrentUtil(
                tokenGeneration = pending.effectToken.generation,
                liveGeneration = liveEffectGeneration,
                endpointMatches = forwarders[pending.filePath] === pending.effectToken.endpoint,
                endpointBacked = pending.effectToken.endpoint.attached,
            )
        ) {
            log.warn(
                "[crdt-replica] remote editor effect refused for ${pending.filePath}; " +
                    "reason=retired_or_superseded_or_model_less " +
                    "token_generation=${pending.effectToken.generation} live_generation=$liveEffectGeneration",
            )
            return finish(RemoteEditorApplyOutcome(false, null))
        }
        val outcome = try {
            val targetFile = LocalFileSystem.getInstance().findFileByPath(pending.filePath)
                ?: return finish(RemoteEditorApplyOutcome(false, null))
            val document = FileDocumentManager.getInstance().getDocument(targetFile)
                ?: return finish(RemoteEditorApplyOutcome(false, null))
            val baselineStarted = System.nanoTime()
            val conflictDecision =
                fileCacheConflicts.observe(
                    pending.filePath,
                    pending =
                        IntelliJFileCacheConflictGuard.hasPending(targetFile) { message, error ->
                            log.warn("[crdt-replica] $message", error)
                        },
                    diskWitness = targetFile.modificationStamp,
                )
            if (conflictDecision.deferMutation) {
                baselineNanos += System.nanoTime() - baselineStarted
                if (conflictDecision.newlyPendingEdge) {
                    log.warn(
                        "[crdt-replica] File Cache Conflict pending for ${pending.filePath}; " +
                            "dropping the stale remote payload without mutating editor or disk",
                    )
                }
                return finish(
                    RemoteEditorApplyOutcome(
                        diskPersisted = false,
                        editorText = document.text,
                        fileCacheConflictDeferred = true,
                    ),
                )
            }
            baselineNanos += System.nanoTime() - baselineStarted
            suppressStickyLinesForLargeMarkdown(targetFile)
            val fileDocumentManager = FileDocumentManager.getInstance()
            val documentWasUnsaved = fileDocumentManager.isDocumentUnsaved(document)
            val vfsStarted = System.nanoTime()
            val refreshed =
                documentWasUnsaved ||
                    refreshCleanDocumentBeforeRemoteApply(pending.filePath, targetFile, document)
            vfsNanos += System.nanoTime() - vfsStarted
            if (!refreshed) {
                return finish(RemoteEditorApplyOutcome(false, document.text))
            }
            val matchStarted = System.nanoTime()
            val (matchesExpected, matchesTarget) =
                remoteApplyVisibleMatchUtil(
                    pending.expectedText,
                    pending.targetText,
                    document.immutableCharSequence,
                )
            // Copy the buffer only when it is not the expected baseline. The empty
            // canonical guard still sees that text as `before`.
            val before = if (matchesExpected) pending.expectedText else document.text
            if (emptyCanonicalWouldClobberBufferUtil(pending.targetText, before)) {
                baselineNanos += System.nanoTime() - matchStarted
                // `#emptycanonicaldeadlock`: the last line of defence at the actual
                // mutation, whatever queued it. The buffer and disk stay as they are.
                log.warn(
                    "[crdt-replica] refused an EMPTY remote projection over the non-empty buffer of " +
                        "${pending.filePath}; editor_hash=${contentHash(before)} (#emptycanonicaldeadlock)",
                )
                return finish(RemoteEditorApplyOutcome(false, before))
            }
            if (matchesTarget) {
                baselineNanos += System.nanoTime() - matchStarted
                shadows[pending.filePath] = ReplicaShadow(pending.targetText)
                RemoteEditorApplyOutcome(false, pending.targetText)
            } else if (hasPendingLocal(pending.filePath)) {
                baselineNanos += System.nanoTime() - matchStarted
                RemoteEditorApplyOutcome(false, before)
            } else if (!matchesExpected) {
                baselineNanos += System.nanoTime() - matchStarted
                log.warn("[crdt-replica] stale coalesced remote update rejected for ${pending.filePath}; editor text advanced before apply")
                RemoteEditorApplyOutcome(false, before)
            } else {
                baselineNanos += System.nanoTime() - matchStarted
                log.debug(
                    "[crdt-replica] projecting remote delta into editor memory for ${pending.filePath}; " +
                        "durable_sink=crdt_canonical disk_write=deferred hunks=${pending.hunks.size}",
                )
                // Before replaceString. A markdown lexer with no restartable state
                // relexes the whole buffer inside the document listener.
                installCheapHighlighterForLargeRemoteApply(project, document)
                advanceNonOperatorMutationEpoch(pending.filePath)
                applyingRemote.add(pending.filePath)
                try {
                    runUndoableRemoteUpdateCommand(document) {
                        val largePrepared =
                            document.textLength >= LARGE_EDITOR_VIEW_CHARS && pending.hunks.isNotEmpty()
                        val preserveStarted = System.nanoTime()
                        if (largePrepared) {
                            preserveOperatorEditorViewStateUtil(project, document, pending.hunks) {
                                val mutationStarted = System.nanoTime()
                                applyPreparedDocumentHunks(document, pending.hunks)
                                mutationNanos += System.nanoTime() - mutationStarted
                            }
                        } else {
                            preserveOperatorEditorViewStateUtil(project, document) {
                                val mutationStarted = System.nanoTime()
                                applyMinimalDocumentEditUtil(document, pending.expectedText, pending.targetText)
                                mutationNanos += System.nanoTime() - mutationStarted
                            }
                        }
                        viewNanos += (System.nanoTime() - preserveStarted) - mutationNanos
                        shadows[pending.filePath] = ReplicaShadow(pending.targetText)
                    }
                    RemoteEditorApplyOutcome(false, pending.targetText)
                } finally {
                    applyingRemote.remove(pending.filePath)
                }
            }
        } catch (e: RuntimeException) {
            log.warn("[crdt-replica] coalesced remote editor apply failed for ${pending.filePath}", e)
            RemoteEditorApplyOutcome(false, null)
        }
        finish(outcome)
    }

    private fun readRawDiskText(filePath: String): String? =
        try {
            File(filePath).readText()
        } catch (e: Exception) {
            log.warn("[crdt-replica] raw disk read failed for $filePath: ${e.message}")
            null
        }

    /**
     * Synchronize the target file's VFS stamp before a remote CRDT edit is
     * installed. IntelliJ resolves save conflicts by modification
     * stamp, not by comparing the bytes that [readRawDiskText] validated. An
     * external agent-doc write can therefore leave a clean Document with a
     * stale VirtualFile stamp; editing before refreshing can arm the File Cache
     * Conflict dialog when IntelliJ's ordinary save lifecycle next runs.
     *
     * Refreshing an unsaved Document is the inverse hazard: it immediately asks
     * IntelliJ to choose between operator memory and disk. Delta deliveries skip
     * this helper for unsaved buffers and always project only into the Document.
     * Replace deliveries still fail closed here because they do not carry merge
     * semantics.
     */
    private fun refreshCleanDocumentBeforeRemoteApply(
        filePath: String,
        targetFile: VirtualFile,
        document: Document,
    ): Boolean {
        val fileDocumentManager = FileDocumentManager.getInstance()
        if (!shouldRefreshVfsBeforeApplyUtil(fileDocumentManager.isDocumentUnsaved(document))) {
            log.debug("[crdt-replica] remote apply deferred before VFS refresh because the editor is unsaved for $filePath")
            return false
        }
        preserveOperatorEditorViewStateAcrossReloadUtil(project, document) {
            targetFile.refresh(false, false)
        }
        if (fileDocumentManager.isDocumentUnsaved(document)) {
            log.warn("[crdt-replica] remote apply deferred because the editor became unsaved during the clean VFS refresh for $filePath")
            return false
        }
        return true
    }

    private fun persistRemoteCrdtTextIfSafe(
        filePath: String,
        document: Document,
        expectedText: String,
        targetText: String,
        beforeText: String,
    ): RemotePersistOutcome {
        val diskText = readRawDiskText(filePath)
        if (!remoteCrdtDiskCanPersistUtil(expectedText, targetText, diskText)) {
            return reconcileRemotePersistence(
                filePath,
                document,
                beforeText,
                targetText,
                diskText,
            )
        }
        return try {
            val fileDocumentManager = FileDocumentManager.getInstance()
            fileDocumentManager.saveDocument(document)
            val diskAfterSave = readRawDiskText(filePath)
            val outcome = reconcileRemotePersistence(
                filePath,
                document,
                beforeText,
                targetText,
                diskAfterSave,
            )
            if (
                outcome.diskPersisted &&
                fileDocumentManager.isDocumentUnsaved(document)
            ) {
                log.debug(
                    "[crdt-replica] remote editor apply reached exact disk bytes while IntelliJ save state still lagged for $filePath",
                )
            }
            outcome
        } catch (failure: Throwable) {
            if (!recoverableRemoteDocumentSaveFailureUtil(failure)) throw failure
            log.warn("[crdt-replica] remote editor apply save failed for $filePath", failure)
            reconcileRemotePersistence(
                filePath,
                document,
                beforeText,
                targetText,
                readRawDiskText(filePath),
            )
        }
    }

    /** Save the exact already-visible replica revision through IntelliJ without
     * replacing the Document. Every observation is repeated after the native
     * save so an operator edit or endpoint swap retires the receipt. */
    private fun persistCurrentVisibleRevision(
        filePath: String,
        expectedContentHash: String,
        expectedContentLen: Int,
    ): PersistCurrentResult {
        fun notApplied(
            reason: String,
            detail: String = "",
            result: PersistCurrentResult = PersistCurrentResult.Rejected,
        ): PersistCurrentResult {
            val disposition =
                if (result == PersistCurrentResult.ProjectionChanged) "deferred" else "rejected"
            log.warn(
                "[crdt-replica] native persist-current $disposition reason=$reason file=$filePath " +
                    "expected_hash=$expectedContentHash expected_len=$expectedContentLen$detail",
            )
            return result
        }

        if (disposed.get()) return notApplied("manager_disposed")
        val forwarder = forwarders[filePath] ?: return notApplied("forwarder_missing")
        if (!forwarder.attached) return notApplied("forwarder_detached")
        val targetFile = LocalFileSystem.getInstance().findFileByPath(filePath)
            ?: return notApplied("virtual_file_missing")
        val document = FileDocumentManager.getInstance().getDocument(targetFile)
            ?: return notApplied("document_missing")
        val visibleText = document.text
        val visibleLen = visibleText.toByteArray(Charsets.UTF_8).size
        val visibleHash = contentHash(visibleText)
        val replicaText = forwarder.replicaText()
        val replicaHash = replicaText?.let { contentHash(it) } ?: "missing"
        if (visibleLen != expectedContentLen) {
            requestUrgentRemoteDrain(filePath, "persist-current-visible-length-mismatch")
            scheduleUnforwardedOperatorTextRecovery(filePath, "persist-current-deferred-visible-length-mismatch")
            return notApplied(
                "visible_length_mismatch",
                " visible_hash=$visibleHash visible_len=$visibleLen replica_hash=$replicaHash",
                PersistCurrentResult.ProjectionChanged,
            )
        }
        if (!visibleHash.equals(expectedContentHash, ignoreCase = true)) {
            requestUrgentRemoteDrain(filePath, "persist-current-visible-hash-mismatch")
            scheduleUnforwardedOperatorTextRecovery(filePath, "persist-current-deferred-visible-hash-mismatch")
            return notApplied(
                "visible_hash_mismatch",
                " visible_hash=$visibleHash visible_len=$visibleLen replica_hash=$replicaHash",
                PersistCurrentResult.ProjectionChanged,
            )
        }
        if (replicaText != visibleText) {
            requestUrgentRemoteDrain(filePath, "persist-current-visible-mismatch")
            scheduleUnforwardedOperatorTextRecovery(filePath, "persist-current-deferred-visible-mismatch")
            return notApplied(
                "replica_visible_mismatch",
                " visible_hash=$visibleHash visible_len=$visibleLen replica_hash=$replicaHash",
                PersistCurrentResult.ProjectionChanged,
            )
        }
        return try {
            // saveDocument refreshes a stale disk stamp before it writes. That
            // refresh is not a save event, so an unsaved document whose stamp
            // differs queues File Cache Conflict and the save is vetoed even
            // though these visible bytes already match the expected revision.
            // Keep memory for this save only; disposing releases the override.
            val keepMemory = Disposer.newDisposable("agent-doc persist-current keep-memory")
            try {
                installVisiblePersistKeepMemory(
                    FileDocumentManager.getInstance(),
                    keepMemory,
                ) { message, error ->
                    log.warn("[crdt-replica] $message", error)
                }
                FileDocumentManager.getInstance().saveDocument(document)
            } finally {
                Disposer.dispose(keepMemory)
            }
            val diskText = readRawDiskText(filePath)
            val exact =
                forwarders[filePath] === forwarder &&
                forwarder.attached &&
                document.text == visibleText &&
                forwarder.replicaText() == visibleText &&
                diskText == visibleText
            if (!exact) {
                requestUrgentRemoteDrain(filePath, "persist-current-post-save-mismatch")
                return notApplied(
                    "post_save_projection_mismatch",
                    " visible_hash=${contentHash(document.text)} " +
                        "replica_hash=${forwarder.replicaText()?.let { contentHash(it) } ?: "missing"} " +
                        "disk_hash=${diskText?.let { contentHash(it) } ?: "missing"}",
                    PersistCurrentResult.ProjectionChanged,
                )
            }
            documentWorkers.forDocument(filePath).execute {
                if (
                    !disposed.get() &&
                    forwarders[filePath] === forwarder &&
                    forwarder.attached &&
                    editorBufferText(filePath) == visibleText &&
                    forwarder.replicaText() == visibleText &&
                    readRawDiskText(filePath) == visibleText &&
                            !projectSettledVisibleState(filePath, forwarder, visibleText, true)
                ) {
                    requestRemoteDrain(filePath, "persist-current-receipt-retry")
                }
            }
            PersistCurrentResult.Applied
        } catch (failure: Throwable) {
            if (!recoverableRemoteDocumentSaveFailureUtil(failure)) throw failure
            log.warn("[crdt-replica] native persist-current failed for $filePath", failure)
            PersistCurrentResult.Rejected
        }
    }

    /**
     * A native save may return before IntelliJ's File Cache Conflict UI is
     * resolved. Treat the later VFS write as the completion edge, but publish a
     * persistence receipt only when disk, the live editor, and the same replica
     * generation still contain identical bytes. The editor remains authority;
     * an external disk value is never loaded or merged here.
     */
    private fun projectNativeSaveReceipt(filePath: String) {
        val forwarder = forwarders[filePath] ?: return
        if (!forwarder.attached) return
        val visibleText = editorBufferText(filePath) ?: return
        try {
            documentWorkers.forDocument(filePath).execute {
                if (
                    disposed.get() ||
                    forwarders[filePath] !== forwarder ||
                    !forwarder.attached ||
                    editorBufferText(filePath) != visibleText ||
                    forwarder.replicaText() != visibleText ||
                    readRawDiskText(filePath) != visibleText
                ) {
                    return@execute
                }
                if (!projectSettledVisibleState(filePath, forwarder, visibleText, true)) {
                    requestRemoteDrain(filePath, "native-save-receipt-retry")
                }
            }
        } catch (_: RejectedExecutionException) {
            // Disposal owns the lane; no stale receipt may escape afterward.
        }
    }

    /**
     * The resolver queues a conflict before the dialog and logs that queue
     * without the phrase `File Cache Conflict`. Record the phrase once per
     * newly queued edge so an idea.log search can find it. The stack is the
     * observation site, not a dialog choice the platform did not record.
     */
    private fun noteQueuedFileCacheConflict(event: VFileContentChangeEvent) {
        val file = event.file
        val probed = IntelliJFileCacheConflictGuard.probe(file) { message, error ->
            log.warn("[crdt-replica] $message", error)
        }
        val decision = fileCacheConflicts.observe(
            file.path,
            pending = probed.pending,
            diskWitness = file.modificationStamp,
        )
        if (!decision.newlyPendingEdge) return
        val documentStamp = try {
            FileDocumentManager.getInstance().getCachedDocument(file)?.modificationStamp
        } catch (_: RuntimeException) {
            null
        }
        log.warn(
            fileCacheConflictQueuedIdeaLogLine(
                filePath = file.path,
                probe = probed.method ?: "unresolved",
                documentStamp = documentStamp,
                oldFileStamp = event.oldModificationStamp,
            ),
            Throwable("File Cache Conflict queued"),
        )
    }

    private fun reconcileRemotePersistence(
        filePath: String,
        document: Document,
        beforeText: String,
        targetText: String,
        diskAfterSave: String?,
    ): RemotePersistOutcome {
        return when (
            remotePersistReconciliationUtil(
                beforeText,
                targetText,
                document.text,
                diskAfterSave,
            )
        ) {
            RemotePersistReconciliation.Persisted -> {
                shadows[filePath] = ReplicaShadow(targetText)
                RemotePersistOutcome(true, targetText)
            }
            RemotePersistReconciliation.PersistedEditorNormalization -> {
                val normalizedText = document.text
                shadows[filePath] = ReplicaShadow(normalizedText)
                log.info(
                    "[crdt-replica] editor save normalized a remote projection for $filePath; " +
                        "target_hash=${contentHash(targetText)} normalized_hash=${contentHash(normalizedText)} " +
                        "disk_hash=${diskAfterSave?.let(::contentHash) ?: "missing"} " +
                        "recovery=project_normalized_editor_text",
                )
                RemotePersistOutcome(
                    diskPersisted = true,
                    editorTextForProjection = normalizedText,
                    editorNormalizedText = normalizedText,
                )
            }
            RemotePersistReconciliation.RollbackToBefore -> {
                log.warn(
                    "[crdt-replica] remote editor apply did not persist; rolling the exact attempted projection back for $filePath: " +
                        "before_hash=${contentHash(beforeText)} target_hash=${contentHash(targetText)} " +
                        "editor_hash=${contentHash(document.text)} disk_hash=${diskAfterSave?.let(::contentHash) ?: "missing"}",
                )
                if (document.text == targetText) {
                    runUndoableRemoteUpdateCommand(document) {
                        preserveOperatorEditorViewStateUtil(project, document) {
                            applyMinimalDocumentEditUtil(document, targetText, beforeText)
                        }
                    }
                }
                shadows[filePath] = ReplicaShadow(beforeText)
                if (document.text == beforeText && diskAfterSave == beforeText) {
                    preserveOperatorEditorViewStateUtil(project, document) {
                        FileDocumentManager.getInstance().reloadFromDisk(document)
                    }
                }
                RemotePersistOutcome(false, beforeText)
            }
            RemotePersistReconciliation.PreserveAdvancedEditor -> {
                val editorText = document.text
                shadows[filePath] = ReplicaShadow(editorText)
                log.warn(
                    "[crdt-replica] remote editor persistence diverged from both exact planes; preserving the advanced editor and withholding disk-persisted projection for $filePath: " +
                        "before_hash=${contentHash(beforeText)} target_hash=${contentHash(targetText)} " +
                        "editor_hash=${contentHash(editorText)} disk_hash=${diskAfterSave?.let(::contentHash) ?: "missing"} " +
                        "document_unsaved=${FileDocumentManager.getInstance().isDocumentUnsaved(document)} " +
                        "pending_local=${hasPendingLocal(filePath)}",
                )
                RemotePersistOutcome(false, null)
            }
        }
    }

    private fun completeRemoteEditorApply(
        pending: PendingRemoteEditorApply,
        outcome: RemoteEditorApplyOutcome,
        started: Long,
    ) {
        val projectionVisible =
            !outcome.fileCacheConflictDeferred &&
                shouldProjectVisibleRemoteDeliveryUtil(
                    outcome.editorText,
                    pending.targetText,
                    outcome.diskPersisted,
                )
        logSlow(
            "remote-apply-edt",
            pending.filePath,
            started,
            warnMs = CRDT_EDT_WARN_MS,
            details = "target_chars=${pending.targetText.length} visible=$projectionVisible disk_persisted=${outcome.diskPersisted}",
        )
        if (disposed.get()) return
        try {
            documentWorkers.forDocument(pending.filePath).execute {
                var projectionPublished = false
                try {
                    val normalizedText = outcome.editorNormalizedText
                    if (normalizedText != null) {
                        retainedCanonicalProjectionPaths.add(pending.filePath)
                        log.info(
                            "[crdt-replica] editor normalization retained for controller reprojection for " +
                                "${File(pending.filePath).name}; normalized_hash=${contentHash(normalizedText)}",
                        )
                    }
                    projectionPublished =
                        projectionVisible &&
                            outcome.editorText?.let { visibleText ->
                            projectSettledVisibleState(
                                pending.filePath,
                                pending.effectToken.endpoint,
                                visibleText,
                                outcome.diskPersisted,
                            )
                            } == true
                    log.debug(
                        "[crdt-replica] remote editor apply completed for ${File(pending.filePath).name}; " +
                            "visible=$projectionVisible disk_persisted=${outcome.diskPersisted} projection_published=$projectionPublished",
                    )
                    if (!projectionPublished && projectionVisible) {
                        requestRemoteDrain(
                            pending.filePath,
                            "remote-editor-state-projection-retry",
                        )
                    }
                } finally {
                    remoteEditorApplyPaths.remove(pending.filePath)
                    if (outcome.fileCacheConflictDeferred) {
                        // The current remote payload was derived before IntelliJ's
                        // operator-owned conflict decision. Do not retain or poll it;
                        // the next real editor/VFS/controller edge will pull current
                        // canonical state after the conflict clears.
                        retainedCanonicalProjectionPaths.remove(pending.filePath)
                    } else if (projectionPublished && outcome.editorNormalizedText == null) {
                        retainedCanonicalProjectionPaths.remove(pending.filePath)
                        consecutiveNoOpReschedules.set(0)
                    } else if (outcome.editorNormalizedText != null) {
                        requestRemoteDrain(
                            pending.filePath,
                            "remote-editor-normalization-canonical-reproject",
                        )
                    } else {
                        val delayMs = nextNoOpRescheduleBackoffMs()
                        log.debug(
                            "[crdt-replica] remote editor projection not yet visible for ${File(pending.filePath).name}; " +
                                "backing off retry by ${delayMs}ms",
                        )
                        scheduleRemoteDrainAfterBackoff(delayMs, pending.filePath)
                    }
                }
            }
        } catch (_: RejectedExecutionException) {
            remoteEditorApplyPaths.remove(pending.filePath)
            if (projectionVisible) {
                retainedCanonicalProjectionPaths.remove(pending.filePath)
            }
        }
    }

    private fun editorReplicaBaselineMatches(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
        expectedText: String,
        updates: List<ReplicaRemoteUpdate>,
    ): Boolean {
        val editorText = editorBufferText(filePath) ?: return false
        val replicaText = forwarder.replicaText()
        val editorState =
            templateStructureState(
                filePath,
                editorText,
                TemplateValidationPlane.Lane.Editor,
                "editor-baseline",
            )
        val editorHash = contentHash(editorText)
        val replicaHash = replicaText?.let(::contentHash)
        val editorRemoteGeneration = matchingRemoteTargetGenerationUtil(updates, editorHash)
        val replicaRemoteGeneration = matchingRemoteTargetGenerationUtil(updates, replicaHash)
        val canonicalProjectionRetained = retainedCanonicalProjectionPaths.contains(filePath)
        val recoveryInFlight = templateGuardRecoveryPaths.contains(filePath)
        val decision = replicaBaselineDecisionUtil(
            editorState = editorState,
            editorMatchesExpected = editorText == expectedText,
            replicaMatchesExpected = replicaText == expectedText,
            replicaMatchesEditor = replicaText == editorText,
            editorMatchesRemoteTarget = editorRemoteGeneration != null,
            replicaMatchesRemoteTarget = replicaRemoteGeneration != null,
            recoveryInFlight = recoveryInFlight,
            canonicalProjectionRetained = canonicalProjectionRetained,
        )
        if (
            decision == ReplicaBaselineDecision.ApplyRemote ||
            decision == ReplicaBaselineDecision.ApplyRemoteRepair
        ) {
            if (decision == ReplicaBaselineDecision.ApplyRemoteRepair) {
                log.warn(
                    "[crdt-replica] applying a structurally exact remote correction over the exact expected editor baseline for $filePath: " +
                        "editor_state=$editorState editor_hash=${contentHash(editorText)} expected_hash=${contentHash(expectedText)}",
                )
            }
            return true
        }
        val expectedHash = contentHash(expectedText)
        val visibleReplicaHash = replicaHash ?: "missing"
        if (
            decision == ReplicaBaselineDecision.ProjectRemoteTarget &&
            editorRemoteGeneration != null
        ) {
            shadows[filePath] = ReplicaShadow(editorText)
                    if (!projectSettledVisibleState(filePath, forwarder, editorText)) {
                        requestRemoteDrain(filePath, "already-visible-state-projection-retry")
                    }
            log.info(
                "[crdt-replica] projected an already-visible remote target for $filePath: " +
                    "editor_hash=$editorHash generation=$editorRemoteGeneration",
            )
            return false
        }
        if (
            decision == ReplicaBaselineDecision.RebootstrapVisibleRemoteTarget &&
            editorRemoteGeneration != null
        ) {
            val replacement = forwarderFor(
                filePath = filePath,
                initialEditorText = editorText,
                bypassRegisterBackoff = true,
                replaceCached = true,
                expectedEditorTextAtSwap = editorText,
                bootstrapFromControllerCanonical = true,
                expectedCanonicalTextAtSwap = editorText,
            )
            if (replacement == null || replacement === forwarder) {
                scheduleTemplateGuardRecoveryRetry(
                    filePath,
                    "visible-target-canonical-rebootstrap-retry",
                )
                return false
            }
            val replacementText = replacement.replicaText()
            if (replacementText != editorText) {
                retainedCanonicalProjectionPaths.add(filePath)
                log.info(
                    "[crdt-replica] visible remote target advanced during canonical rebootstrap for $filePath: " +
                        "editor_hash=$editorHash replacement_hash=${replacementText?.let(::contentHash) ?: "missing"} " +
                        "generation=$editorRemoteGeneration",
                )
                scheduleTemplateGuardRecoveryRetry(filePath, "visible-target-canonical-advanced")
                return false
            }
            shadows[filePath] = ReplicaShadow(editorText)
                    if (!projectSettledVisibleState(filePath, replacement, editorText)) {
                        retainedCanonicalProjectionPaths.add(filePath)
                        scheduleTemplateGuardRecoveryRetry(filePath, "visible-target-projection-retry")
                        return false
            }
            retainedCanonicalProjectionPaths.remove(filePath)
            log.info(
                "[crdt-replica] acknowledged an exact visible remote target after canonical replica rebootstrap for $filePath: " +
                    "editor_hash=$editorHash generation=$editorRemoteGeneration",
            )
            return false
        }
        if (
            decision == ReplicaBaselineDecision.ReplayRemoteTarget &&
            replicaText != null &&
            replicaRemoteGeneration != null
        ) {
            val replayedUpdates =
                updates.filter { it.generation <= replicaRemoteGeneration }
            val replayExpectedText =
                if (
                    canonicalProjectionRetained &&
                    !TypingTracker.hasUnsyncedOperatorEdits(filePath)
                ) {
                    editorText
                } else {
                    expectedText
                }
            log.info(
                "[crdt-replica] replaying a native remote target over its exact editor baseline for $filePath: " +
                    "editor_hash=$editorHash replica_hash=$visibleReplicaHash generation=$replicaRemoteGeneration " +
                    "retained_canonical=$canonicalProjectionRetained",
            )
            queueRemoteTextApply(
                filePath,
                replayExpectedText,
                replicaText,
                forwarder,
                replayedUpdates,
            )
            return false
        }
        if (decision == ReplicaBaselineDecision.RealignShadow) {
            log.warn(
                "[crdt-replica] incoming update deferred after shadow realignment for $filePath: " +
                    "editor_hash=$editorHash expected_hash=$expectedHash replica_hash=$visibleReplicaHash"
            )
            shadows[filePath] = ReplicaShadow(editorText)
            requestRemoteDrain(filePath, "shadow-realigned")
            return false
        }
        if (decision == ReplicaBaselineDecision.RetryFailClosed && recoveryInFlight) {
            scheduleTemplateGuardRecoveryRetry(filePath, "baseline-recovery-in-flight")
            return false
        }
        log.warn(
            "[crdt-replica] incoming update retained for lazy canonical projection because the baselines diverged for $filePath: " +
                "editor_state=$editorState editor_hash=$editorHash expected_hash=$expectedHash replica_hash=$visibleReplicaHash",
        )
        retainedCanonicalProjectionPaths.add(filePath)
        requestRemoteDrain(filePath, "baseline-diverged-lazy-canonical-projection")
        return false
    }

    private fun editorBufferText(filePath: String): String? {
        val targetFile = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return null
        val application = ApplicationManager.getApplication()
        if (application.isReadAccessAllowed) {
            return FileDocumentManager.getInstance().getDocument(targetFile)?.text
        }
        if (SwingUtilities.isEventDispatchThread()) {
            // `#edt-no-implicit-read`: take the read action explicitly; the EDT
            // does not imply read access on modern IntelliJ platforms. Workers
            // still use the non-blocking attempt below.
            return ReadAction.compute<String?, RuntimeException> {
                FileDocumentManager.getInstance().getDocument(targetFile)?.text
            }
        }
        val applicationEx = application as? ApplicationEx ?: return null
        val text = AtomicReference<String?>()
        return if (
            applicationEx.tryRunReadAction {
                text.set(FileDocumentManager.getInstance().getDocument(targetFile)?.text)
            }
        ) {
            text.get()
        } else {
            null
        }
    }

    /**
     * Native/replica workers must never queue indefinitely behind IDEA's
     * write-intent permit: they use ApplicationEx's immediate read attempt and let
     * their retained event retry when a writer has priority.
     *
     * `#edt-no-implicit-read`: an EDT caller does **not** already own safe editor
     * access. Older platforms gave the EDT an implicit read lock, which is why
     * `isEventDispatchThread()` used to stand in for one; modern platforms require
     * an explicit read (or write-intent) action and assert otherwise. An EDT caller
     * therefore takes a real read action here — blocking is correct on the EDT
     * because write actions also run there, so no writer can hold the lock.
     */
    private fun tryReadDocumentText(document: Document): String? {
        val application = ApplicationManager.getApplication()
        if (application.isReadAccessAllowed) {
            return document.text
        }
        if (SwingUtilities.isEventDispatchThread()) {
            return ReadAction.compute<String?, RuntimeException> { document.text }
        }
        val applicationEx = application as? ApplicationEx ?: return null
        val text = AtomicReference<String?>()
        return if (applicationEx.tryRunReadAction { text.set(document.text) }) {
            text.get()
        } else {
            null
        }
    }

    private fun contentHash(text: String): String =
        java.security.MessageDigest.getInstance("SHA-256")
            .digest(text.toByteArray(Charsets.UTF_8))
            .joinToString("") { "%02x".format(it) }

    private fun templateStructureState(
        filePath: String,
        text: String,
        lane: TemplateValidationPlane.Lane,
        source: String,
    ): TemplateStructureProjectionState {
        val started = System.nanoTime()
        return try {
            val projection = templateValidation.publish(filePath, lane, text)
            projection.state.also { state ->
                if (state != TemplateStructureProjectionState.Exact) {
                    val diagnostic = projection.diagnostic
                        ?.replace('\n', ' ')
                        ?.replace('\r', ' ')
                        ?.take(512)
                        ?: "normalization_changed_visible_structure"
                    log.warn(
                        "[crdt-replica] $source text rejected by template-structure guard for $filePath; " +
                            "state=$state lane=$lane revision_hash=${contentHash(text)} " +
                            "guard_diagnostic=$diagnostic",
                    )
                }
            }
        } finally {
            logSlow(
                "template-validation-computed",
                filePath,
                started,
                details = "source=$source lane=$lane target_chars=${text.length}",
            )
        }
    }

    private fun runUndoableRemoteUpdateCommand(document: Document, body: () -> Unit) {
        CommandProcessor.getInstance().executeCommand(
            project,
            {
                ApplicationManager.getApplication().runWriteAction {
                    body()
                }
            },
            "Agent Doc CRDT Remote Update",
            null,
            UndoConfirmationPolicy.DEFAULT,
            document,
        )
    }

    private fun forwarderFor(
        filePath: String,
        initialEditorText: String? = null,
        bypassRegisterBackoff: Boolean = false,
        replaceCached: Boolean = bypassRegisterBackoff,
        expectedEditorTextAtSwap: String? = null,
        allowPendingLocalAtSwap: Boolean = false,
        bootstrapFromControllerCanonical: Boolean = false,
        expectedCanonicalTextAtSwap: String? = null,
        deferCanonicalProjectionForPendingLocal: Boolean = false,
        bypassRetainedProjectionHold: Boolean = false,
        initialEditorShadow: ReplicaShadow? = null,
    ): CrdtReplicaForwarder? {
        if (!isAgentDocUserDocumentPathUtil(filePath)) {
            attachFailureReasons[filePath] = "internal_agent_doc_path"
            return null
        }
        val cached = forwarders[filePath]
        val initialText by lazy(LazyThreadSafetyMode.NONE) {
            initialEditorText ?: initialEditorShadow?.toString()
        }
        // GH #282: every registration entry point must share the open-document
        // eligibility guard. In particular, local-edit forwarding reaches this
        // helper directly. A controller refusal for plain markdown is terminal for
        // the current text and must never arm registration backoff.
        if (
            cached?.attached != true &&
            initialText?.let { !isAgentDocDocumentTextUtil(it) } == true
        ) {
            recordNotAgentDocDocument(filePath)
            return null
        }
        // A three-generation reconciliation hold is waiting for operator
        // evidence, not time. Only the controller's typed, bounded recovery
        // request may probe it; ordinary refresh/typing events and timers must
        // not turn the fail-closed decision into a register/deregister storm.
        val retainedProjectionHeld = retainedProjectionHoldPaths.contains(filePath)
        if (!retainedProjectionHoldAllowsRefreshUtil(retainedProjectionHeld, bypassRetainedProjectionHold)) {
            return cached
        }
        if (bypassRegisterBackoff) {
            // Bypass only the retry deadline. The existing projection remains
            // authoritative until transport registration and retained-state
            // reconciliation both commit below.
        } else if (!replaceCached) {
            cached?.let { return it }
        }
        if (!bypassRegisterBackoff && !shouldAttemptRegister(filePath)) return cached
        if (
            expectedEditorTextAtSwap != null &&
            (editorBufferText(filePath) != expectedEditorTextAtSwap ||
                (!allowPendingLocalAtSwap && hasPendingLocal(filePath)))
        ) return cached
        val root = resolveProjectRoot(filePath) ?: return null
        // Allocate from the plugin-lifetime epoch even for an initial attach.
        // CrdtReplicaManager is recreated during native reload, so an instance-local
        // counter (or the bare editor/path identity) can collide with a retiring
        // manager whose deregistration is still in flight.
        val identity = EditorIdentity.nextReplicaConnectionIdentity(filePath)
        // `#ackedreplicabase`: the cached replica's text, read on both sides of the
        // state capture, is the ancestor the controller's frontier answer is about.
        val cachedReplicaTextBeforeCapture =
            if (bootstrapFromControllerCanonical) null else cached?.replicaText()
        val cachedResumeState =
            if (bootstrapFromControllerCanonical) null else cached?.captureResumeState()
        val cachedReplicaTextAfterCapture = cachedResumeState?.let { cached?.replicaText() }
        val retainedResumeState =
            if (bootstrapFromControllerCanonical) {
                null
            } else {
                cachedResumeState ?: nativeReloadResumeStates[filePath]
            }
        val forwarder = CrdtReplicaForwarder(
            filePath = filePath,
            identity = identity,
            node = NativeReplicaNode(),
            transport = CpSocketReplicaTransport(root),
            ownershipContext = ownershipContext,
            resumeState = retainedResumeState,
            expectedCanonicalHash = expectedCanonicalTextAtSwap?.let(::contentHash),
            // Registration is not commitment. Keep the prior relay membership
            // alive until every live-buffer and retained-projection check below
            // has accepted this candidate.
            provisionalReplacement = replaceCached && cached != null,
        )
        if (!forwarder.register()) {
            val failureReason = forwarder.lastRegisterFailureReason ?: "controller-register"
            if (terminalReplicaRegistrationRefusalUtil(failureReason)) {
                // GH #349: retrying cannot change which path owns this durable
                // session identity. Retaining a previously attached endpoint
                // would also let the copied path keep forwarding after the
                // controller refused its next registration.
                recordTerminalRegisterRefusal(filePath, failureReason)
                if (cached != null && forwarders.remove(filePath, cached)) {
                    cached.deregister()
                }
                return null
            }
            recordRegisterFailure(filePath, failureReason)
            attachFailureReasons[filePath] = failureReason
            if (cached != null) {
                log.warn("[crdt-replica] replacement register failed for ${File(filePath).name}; retained cached forwarder")
            }
            return null
        }
        if (
            expectedCanonicalTextAtSwap != null &&
            forwarder.replicaText() != expectedCanonicalTextAtSwap
        ) {
            // The captured operator delta is only meaningful relative to its
            // exact base. Keep the cached endpoint and retry; never derive a
            // replacement edit from a different controller generation.
            forwarder.deregister()
            return null
        }
        val publishedShadowAtRegistration =
            (settledShadows[filePath] ?: nativeReloadSettledShadows[filePath])?.toString() ?: restorePersistedSettledShadow(filePath)
        val bufferTextAtRegistration = editorBufferText(filePath) ?: initialText
        val canonicalTextAtRegistration = forwarder.replicaText()
        // `#acceptedwriterollforward`: the controller's op record of its own binary-authored
        // writes (`#attachauthorattribution`), checked by content hash. It is the one proof that
        // a differing buffer is a stale copy of writes the binary already accepted (an
        // `--ack-text` strike, a `status set` payload), so those writes roll forward onto the
        // buffer instead of a republished buffer deleting them (agent-doc-bugs.md, ops.log
        // 2026-11-24 02:17Z). The clean merge is computed only when the shadow is attributed.
        val rollForward =
            acceptedWriteRollForwardFactsUtil(
                publishedShadow = publishedShadowAtRegistration,
                bufferText = bufferTextAtRegistration,
                canonicalText = canonicalTextAtRegistration,
                canonicalContentHash = forwarder.canonicalContentHash,
                binaryAttributedAncestorHashes = forwarder.binaryAttributedAncestorHashes,
                contentHash = ::contentHash,
                merge = { base, buffer, canonical -> cleanRegistrationMerge(base, buffer, canonical) },
            )
        if (rollForward.bufferAttributed || rollForward.shadowAttributed) {
            log.info(
                "[crdt-replica] registration attributed the canonical difference of ${File(filePath).name} " +
                    "to writes agent-doc already accepted; buffer_attributed=${rollForward.bufferAttributed} " +
                    "shadow_attributed=${rollForward.shadowAttributed} clean_merge=${rollForward.cleanMergeAvailable} " +
                    "buffer_hash=${bufferTextAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                    "canonical_hash=${forwarder.canonicalContentHash ?: "unknown"} " +
                    "attributed_ancestors=${forwarder.binaryAttributedAncestorHashes.size} (#acceptedwriterollforward)",
            )
        }
        // GH #326 phase 5: the facts are captured here, in the same order as before; which
        // direction they imply is the native `registration_projection` derivation
        // ([RegistrationProjection], frozen floor when no native generation answers). Executing
        // the answer, and the order of its effects, stays below.
        val registrationProjection =
            RegistrationProjection.decide(
                RegistrationProjection.Observation(
                    deferCanonicalProjectionForPendingLocal = deferCanonicalProjectionForPendingLocal,
                    canonicalProjectionRetained = forwarder.canonicalProjectionRetained,
                    retainedReplicaReseedPending = forwarder.retainedReplicaReseedPending,
                    canonicalCoversRetainedFrontier = forwarder.canonicalCoversRetainedFrontier,
                    publishedShadow = publishedShadowAtRegistration,
                    bufferText = bufferTextAtRegistration,
                    canonicalText = canonicalTextAtRegistration,
                    // `#idebufferauthority`: containment and disk proofs are
                    // diagnostics, not authority. Do not pay their
                    // whole-document cost on registration. The op-record
                    // attribution (`#acceptedwriterollforward`) is the exception.
                    cleanMergeAvailable = rollForward.cleanMergeAvailable,
                    canonicalContainsOperatorEdits = null,
                    diskText = null,
                    attachHeldForOperator = retainedProjectionHoldPaths.contains(filePath),
                    bufferIsBinaryAttributedAncestor = rollForward.bufferAttributed.takeIf { it },
                    shadowIsBinaryAttributedAncestor = rollForward.shadowAttributed.takeIf { it },
                ),
            )
        val retainedProjectionAction = registrationProjection.action
        if (forwarder.canonicalProjectionRetained || forwarder.retainedReplicaReseedPending) {
            // `#idebufferauthority`: retained controller state survives an IDE
            // restart, but it is still only a projection. The readable live
            // buffer wins every mismatch, including after restart.
            when (retainedProjectionAction) {
                RetainedRegistrationProjectionAction.ApplyCanonical -> {
                    retainedCanonicalProjectionPaths.add(filePath)
                    log.info(
                        "[crdt-replica] registration retained the controller canonical projection for " +
                            "${File(filePath).name}; canonical_hash=${forwarder.canonicalContentHash ?: "unknown"}",
                    )
                }

                RetainedRegistrationProjectionAction.PublishOperatorBuffer -> {
                    log.warn(
                        "[crdt-replica] registration retained the exact published shadow for " +
                            "${File(filePath).name} while the live buffer holds unpublished operator text; " +
                            "publishing the buffer from that proven base. " +
                            "shadow_hash=${publishedShadowAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "buffer_hash=${bufferTextAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "canonical_hash=${forwarder.canonicalContentHash ?: "unknown"}",
                    )
                    retainedCanonicalProjectionPaths.remove(filePath)
                }

                RetainedRegistrationProjectionAction.HoldOperatorBuffer -> {
                    // There is no proven rebase: either three distinct generations
                    // exist, or an IDE restart discarded the settled shadow needed
                    // to compare the live editor with the retained canonical. Refuse
                    // before the swap; this registration may not choose a generation
                    // by overwriting another.
                    //
                    // `#emptycanonicaldeadlock`: `canonical_hash` is the controller's
                    // REGISTER-time answer, which for a fresh-controller reseed is the
                    // empty hub before this editor's retained replica published into it
                    // (the 2026-11-04 fpe.md hold printed e3b0c442..., sha256("")).
                    // `replica_hash` is the canonical this decision actually compared.
                    log.warn(
                        "[crdt-replica] refusing ambiguous retained projection for ${File(filePath).name}; " +
                            "the live operator buffer was not derived from this canonical generation. " +
                            "shadow_hash=${publishedShadowAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "buffer_hash=${bufferTextAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "canonical_hash=${forwarder.canonicalContentHash ?: "unknown"} " +
                            "replica_hash=${canonicalTextAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "reseed=${forwarder.retainedReplicaReseedPending}",
                    )
                    forwarder.deregister()
                    retainedProjectionHoldPaths.add(filePath)
                    recordRegisterFailure(
                        filePath,
                        registrationProjection.holdReason
                            ?: retainedRegistrationHoldReasonUtil(
                                retainedReplicaReseedPending = forwarder.retainedReplicaReseedPending,
                                publishedShadow = publishedShadowAtRegistration,
                            ),
                    )
                    return cached
                }

                RetainedRegistrationProjectionAction.DeferCanonicalProjection -> {
                    log.info(
                        "[crdt-replica] deferred retained controller projection for ${File(filePath).name}; " +
                            "a captured local delta owns the visible buffer",
                    )
                }

                RetainedRegistrationProjectionAction.AdoptOperatorBuffer -> {
                    logAdoptOperatorBuffer(filePath, forwarder, bufferTextAtRegistration, canonicalTextAtRegistration)
                    retainedCanonicalProjectionPaths.remove(filePath)
                }

                RetainedRegistrationProjectionAction.MergeForward -> {
                    log.warn(
                        "[crdt-replica] registration merging the live operator buffer forward onto the " +
                            "controller canonical for ${File(filePath).name}; " +
                            "shadow_hash=${publishedShadowAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "buffer_hash=${bufferTextAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                            "canonical_hash=${forwarder.canonicalContentHash ?: "unknown"}",
                    )
                    retainedCanonicalProjectionPaths.remove(filePath)
                }
            }
        } else if (retainedProjectionAction == RetainedRegistrationProjectionAction.HoldOperatorBuffer) {
            // `#reloadclobbersoperatortext`: the ordinary re-register analogue of the
            // retained ambiguity hold. The buffer stays exactly as the operator left it.
            log.warn(
                "[crdt-replica] refusing re-register projection for ${File(filePath).name}; " +
                    "the live buffer holds operator text typed after its settled shadow. " +
                    "shadow_hash=${publishedShadowAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                    "buffer_hash=${bufferTextAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                    "canonical_hash=${forwarder.canonicalContentHash ?: "unknown"}",
            )
            forwarder.deregister()
            retainedProjectionHoldPaths.add(filePath)
            recordRegisterFailure(
                filePath,
                registrationProjection.holdReason ?: RegistrationProjection.AMBIGUOUS_REREGISTER_PROJECTION,
            )
            return cached
        } else if (retainedProjectionAction == RetainedRegistrationProjectionAction.AdoptOperatorBuffer) {
            logAdoptOperatorBuffer(filePath, forwarder, bufferTextAtRegistration, canonicalTextAtRegistration)
            retainedCanonicalProjectionPaths.remove(filePath)
        } else if (retainedProjectionAction == RetainedRegistrationProjectionAction.PublishOperatorBuffer) {
            log.warn(
                "[crdt-replica] re-register found unpublished operator text for ${File(filePath).name}; " +
                    "publishing the buffer from its settled shadow instead of projecting canonical over it. " +
                    "shadow_hash=${publishedShadowAtRegistration?.let(::contentHash) ?: "unavailable"} " +
                    "buffer_hash=${bufferTextAtRegistration?.let(::contentHash) ?: "unavailable"}",
            )
        }
        // `#resumefrontierlostonfailedattach`: the retained native frontier is
        // released only when this registration commits (see
        // [releaseRetainedResumeStateOnCommitUtil] at each commit point below).
        // Releasing it here, before the swap checks, lost it to any attempt that
        // then refused: every later registration sent no state vector, the
        // controller answered `canonical_covers_retained_frontier = unknown`,
        // and a buffer still equal to its settled shadow held forever
        // (agent-doc-bugs.md, 2026-10-26 14:36-14:59, 20+ refusals).
        val commitRegistration = { committed: CrdtReplicaForwarder ->
            releaseRetainedResumeStateOnCommitUtil(
                nativeReloadResumeStates,
                filePath,
                bootstrapFromControllerCanonical,
                retainedResumeState,
            )
            committed
        }
        if (
            expectedEditorTextAtSwap != null &&
            (editorBufferText(filePath) != expectedEditorTextAtSwap ||
                (!allowPendingLocalAtSwap && hasPendingLocal(filePath)))
        ) {
            // Registration can block while the operator keeps typing. Reject
            // the captured editor cut before swapping the endpoint; the
            // still-authoritative cached forwarder will drain those local
            // deltas and a later refresh can retry from a fresh cut.
            log.info(
                "[crdt-replica] registration swap refused for ${File(filePath).name}; " +
                    "the live buffer moved or a local delta is pending; " +
                    "retained_frontier=${if (retainedResumeState != null) "kept" else "none"}",
            )
            forwarder.deregister()
            return null
        }
        if (
            expectedEditorTextAtSwap != null &&
            (editorBufferText(filePath) != expectedEditorTextAtSwap ||
                (!allowPendingLocalAtSwap && hasPendingLocal(filePath)))
        ) {
            // Recheck at the actual swap so a raced local delta keeps the cached
            // forwarder authoritative until the serialized local-delta worker
            // has drained it.
            forwarder.deregister()
            return null
        }
        if (replaceCached && cached != null) {
            if (forwarders.replace(filePath, cached, forwarder)) {
                log.info(
                    "[crdt-replica] atomically replaced cached forwarder for ${File(filePath).name}",
                )
                if (
                    !finalizeRegistrationProjection(
                        filePath = filePath,
                        forwarder = forwarder,
                        action = retainedProjectionAction,
                        publishedShadow = publishedShadowAtRegistration,
                        bufferText = bufferTextAtRegistration,
                        mergeBase = publishedShadowAtRegistration,
                        canonicalText = canonicalTextAtRegistration,
                    )
                ) {
                    forwarders.replace(filePath, forwarder, cached)
                    forwarder.deregister()
                    return cached
                }
                if (!forwarder.promoteReplacement()) {
                    // The controller canonical moved after bootstrap, or the
                    // provisional candidate disappeared. Restore the still-live
                    // predecessor and retry from a fresh cut.
                    forwarders.replace(filePath, forwarder, cached)
                    forwarder.deregister()
                    recordRegisterFailure(filePath, "replacement-promotion")
                    return cached
                }
                cached.deregister()
                return commitRegistration(forwarder)
            }
            // The manager worker is serialized, but preserve a concurrently
            // installed winner without sending a false document-close event.
            forwarder.deregister()
            return forwarders[filePath]
        }
        val existing = forwarders.putIfAbsent(filePath, forwarder)
        if (existing != null) {
            forwarder.deregister()
            return existing
        }
        log.info("[crdt-replica] attached ${File(filePath).name} as $identity")
        if (
            !finalizeRegistrationProjection(
                filePath = filePath,
                forwarder = forwarder,
                action = retainedProjectionAction,
                publishedShadow = publishedShadowAtRegistration,
                bufferText = bufferTextAtRegistration,
                mergeBase = publishedShadowAtRegistration,
                canonicalText = canonicalTextAtRegistration,
            )
        ) {
            forwarders.remove(filePath, forwarder)
            forwarder.deregister()
            return null
        }
        return commitRegistration(forwarder)
    }

    /**
     * `#editorauth2`: the clean three-way merge of a registration's generations,
     * or null when any is missing, they need no merge, the native library is
     * unavailable, or the merge refuses (those stay held, never overwritten).
     * GH #326 phase 5c: native shapes the splice ([RegistrationSpliceShaping.cleanMerge]);
     * the frozen floor is [cleanRegistrationMergeUtil].
     */
    private fun cleanRegistrationMerge(shadow: String?, buffer: String?, canonical: String?): String? =
        RegistrationSpliceShaping.cleanMerge(shadow, buffer, canonical)

    /** `#idebufferauthority`: the decision record for [RetainedRegistrationProjectionAction.AdoptOperatorBuffer]. */
    private fun logAdoptOperatorBuffer(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
        bufferText: String?,
        canonicalText: String?,
    ) {
        log.warn(
            "[crdt-replica] registration publishing the authoritative live IDE buffer for ${File(filePath).name}; " +
                "controller_projection_empty=${canonicalText?.isEmpty()} reseed=${forwarder.retainedReplicaReseedPending} " +
                "buffer_hash=${bufferText?.let(::contentHash) ?: "unavailable"} " +
                "projection_hash=${canonicalText?.let(::contentHash) ?: "unavailable"} (#idebufferauthority)",
        )
    }

    /** Complete the causal projection decision only after this endpoint owns the map slot. */
    private fun finalizeRegistrationProjection(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
        action: RetainedRegistrationProjectionAction,
        publishedShadow: String?,
        bufferText: String?,
        mergeBase: String? = publishedShadow,
        canonicalText: String? = null,
    ): Boolean {
        val committed =
            when (action) {
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer -> {
                // `#idebufferauthority`: recheck at the publication edge that the
                // operator did not type and the controller projection did not
                // move; then publish the exact captured IDE buffer.
                if (
                    bufferText == null ||
                    editorBufferText(filePath) != bufferText ||
                    forwarder.replicaText() != canonicalText
                ) {
                    log.warn(
                        "[crdt-replica] operator buffer adoption raced for ${File(filePath).name}; " +
                            "leaving the operator buffer untouched and retrying registration",
                    )
                    false
                } else if (!forwarder.ensureEditorText(bufferText) || forwarder.replicaText() != bufferText) {
                    false
                } else {
                    shadows[filePath] = ReplicaShadow(bufferText)
                    fenceCapturedEditsSubsumedByPublishedBuffer(
                        filePath,
                        bufferText,
                        "adopt-operator-buffer",
                    )
                    retainedCanonicalProjectionPaths.remove(filePath)
                    if (!projectSettledVisibleState(filePath, forwarder, bufferText)) {
                        requestRemoteDrain(filePath, "registration-operator-buffer-adoption-retry")
                    }
                    log.warn(
                        "[crdt-replica] published the authoritative live IDE buffer into the controller projection for ${File(filePath).name}; " +
                            "buffer_hash=${contentHash(bufferText)} " +
                            "replaced_hash=${canonicalText?.let(::contentHash) ?: "unavailable"} " +
                            "driver=ide-buffer-authority (#idebufferauthority)",
                    )
                    true
                }
            }

            RetainedRegistrationProjectionAction.ApplyCanonical -> {
                if (
                    bufferText != null &&
                    bufferText != canonicalText &&
                    (editorBufferText(filePath) != bufferText || forwarder.replicaText() != canonicalText)
                ) {
                    // `#acceptedwriterollforward`: the op record proved exactly `bufferText` is a
                    // stale copy of accepted writes. A keystroke since then is not in that proof,
                    // and a canonical that moved is not the one it was proven against.
                    log.warn(
                        "[crdt-replica] accepted-write roll-forward raced for ${File(filePath).name}; " +
                            "leaving the operator buffer untouched and retrying registration",
                    )
                    false
                } else if (mergeBase != publishedShadow && editorBufferText(filePath) != bufferText) {
                    // `#ackedreplicabase`: adoption was proven lossless for exactly
                    // `bufferText`; a keystroke since then is not in that proof.
                    log.warn(
                        "[crdt-replica] acknowledged-base adoption raced for ${File(filePath).name}; " +
                            "leaving the operator buffer untouched and retrying registration",
                    )
                    false
                } else {
                    if (bufferText != null && bufferText != canonicalText) {
                        // `#acceptedwriterollforward`: only the op-record proof licenses this
                        // projection over a readable differing buffer; record it for the callers
                        // that run after registration (template-guard recovery).
                        forwarder.acceptedWriteRollForwardTarget = canonicalText
                    }
                    retainCanonicalProjectionAfterRegistration(filePath, forwarder)
                    true
                }
            }

            RetainedRegistrationProjectionAction.PublishOperatorBuffer -> {
                // Recheck all three facts at the publication edge. Registration
                // may block while the operator continues typing; only the exact
                // captured buffer may be emitted from the exact captured base.
                if (
                    publishedShadow == null ||
                    bufferText == null ||
                    (settledShadows[filePath] ?: nativeReloadSettledShadows[filePath])?.toString() !=
                        publishedShadow ||
                    editorBufferText(filePath) != bufferText ||
                    (!forwarder.retainedReplicaReseedPending &&
                        forwarder.replicaText() != publishedShadow)
                ) {
                    log.warn(
                        "[crdt-replica] retained projection publication raced for ${File(filePath).name}; " +
                            "leaving the operator buffer untouched and retrying registration",
                    )
                    false
                } else {
                    if (!forwarder.ensureEditorText(bufferText) || forwarder.replicaText() != bufferText) {
                        false
                    } else {
                        shadows[filePath] = ReplicaShadow(bufferText)
                        fenceCapturedEditsSubsumedByPublishedBuffer(
                            filePath,
                            bufferText,
                            "publish-operator-buffer",
                        )
                        retainedCanonicalProjectionPaths.remove(filePath)
                    if (!projectSettledVisibleState(filePath, forwarder, bufferText)) {
                        requestRemoteDrain(filePath, "registration-operator-buffer-projection-retry")
                        }
                        log.info(
                            "[crdt-replica] published retained live buffer for ${File(filePath).name}; " +
                                "buffer_hash=${contentHash(bufferText)} driver=proven-shadow-local-delta",
                        )
                        true
                    }
                }
            }

            RetainedRegistrationProjectionAction.HoldOperatorBuffer -> false

            RetainedRegistrationProjectionAction.DeferCanonicalProjection -> true

            RetainedRegistrationProjectionAction.MergeForward -> {
                // Recheck the captured generations at the publication edge, then
                // recompute the merge from exactly those bytes.
                val canonical = forwarder.replicaText()
                val merged =
                    if (
                        publishedShadow == null ||
                        bufferText == null ||
                        canonical == null ||
                        (settledShadows[filePath] ?: nativeReloadSettledShadows[filePath])?.toString() !=
                            publishedShadow ||
                        editorBufferText(filePath) != bufferText
                    ) {
                        null
                    } else {
                        // `#ackedreplicabase`: from the ancestor the decision proved it from.
                        registrationMergeFromBaseUtil(mergeBase, bufferText, canonical) { base, buffer, current ->
                            cleanRegistrationMerge(base, buffer, current)
                        }
                    }
                if (merged == null || !forwarder.ensureEditorText(merged) || forwarder.replicaText() != merged) {
                    log.warn(
                        "[crdt-replica] registration merge-forward raced for ${File(filePath).name}; " +
                            "leaving the operator buffer untouched and retrying registration",
                    )
                    false
                } else {
                    // `#acceptedwriterollforward`: see the ApplyCanonical branch.
                    forwarder.acceptedWriteRollForwardTarget = merged
                    fenceEveryCapturedEdit(filePath, "registration-merge-forward")
                    retainedCanonicalProjectionPaths.remove(filePath)
                    // The replica now holds the merge and has published it; project
                    // it into the buffer through the generation-fenced apply, which
                    // refuses if the operator typed since `bufferText`.
                    queueRemoteTextApply(filePath, bufferText!!, merged, forwarder, emptyList())
                    log.info(
                        "[crdt-replica] merged live buffer forward for ${File(filePath).name}; " +
                            "merged_hash=${contentHash(merged)} driver=registration-merge-forward",
                    )
                    true
                }
            }
        }
        if (committed) {
            // A controller transport registration is provisional until its
            // retained projection has committed. Clearing earlier resets an
            // ambiguous hold to failure_count=1 and recreates a one-second
            // register/deregister/pull loop.
            clearRegisterFailure(filePath)
        }
        return committed
    }

    /**
     * Apply a controller projection only when the IDE buffer was unreadable or
     * byte-identical at the registration decision, or when the controller's op
     * record proved the buffer a stale copy of writes the binary already accepted
     * (`#acceptedwriterollforward`; the publication edge rechecked that exact
     * buffer). Any other readable mismatch selected AdoptOperatorBuffer.
     */
    private fun retainCanonicalProjectionAfterRegistration(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
    ) {
        val canonical = forwarder.replicaText() ?: return
        shadows[filePath] = ReplicaShadow(canonical)
        val visibleText = editorBufferText(filePath)
        if (visibleText == null) {
            retainedCanonicalProjectionPaths.add(filePath)
            requestRemoteDrain(filePath, "registration-visible-observation-pending")
            return
        }
        if (visibleText == canonical) {
            // Registration proves which canonical generation the replacement
            // replica opened, but not what the IDE buffer currently displays.
            // Publish the exact post-swap view so the controller can discharge
            // this generation's delivery receipt.
            if (!projectSettledVisibleState(filePath, forwarder, visibleText)) {
                requestRemoteDrain(filePath, "registration-visible-projection-retry")
            }
            return
        }
        retainedCanonicalProjectionPaths.add(filePath)
        log.info(
            "[crdt-replica] projecting controller bootstrap into ${File(filePath).name}; " +
            "editor_hash=${contentHash(visibleText)} canonical_hash=${contentHash(canonical)} " +
                "driver=lazy-controller-canonical-projection",
        )
        queueRemoteTextApply(
            filePath = filePath,
        expectedText = visibleText,
            converged = canonical,
            forwarder = forwarder,
            updates = emptyList(),
        )
    }

    /** Record the causal frontier only after the controller accepts visibility. */
    private fun projectSettledVisibleState(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
        visibleText: String,
        diskPersisted: Boolean = false,
    ): Boolean = projectSettledVisibleState(filePath, forwarder, ReplicaShadow(visibleText), diskPersisted)

    private fun projectSettledVisibleState(
        filePath: String,
        forwarder: CrdtReplicaForwarder,
        visibleShadow: ReplicaShadow,
        diskPersisted: Boolean = false,
    ): Boolean {
        val projected = forwarder.projectVisibleState(visibleShadow, diskPersisted)
        if (projected) {
            settledShadows[filePath] = visibleShadow
            nativeReloadSettledShadows.remove(filePath)
            // `#restartadoptscanonical`: the same proof, durable across an IDE restart. No I/O
            // here (`#shadowstorecost`): the store writes in the background and flushes on dispose.
            settledShadowStore.save(filePath, visibleShadow)
        }
        return projected
    }

    /**
     * `#restartadoptscanonical`: the settled shadow a previous run of this IDE proved, restored
     * into [settledShadows] so the publication-edge rechecks compare against the same ancestor the
     * registration decided from. Null when no valid record exists: registration then has no
     * settled ancestor, and the rules hold a differing buffer instead of adopting canonical.
     * Registration workers only (it reads a file).
     */
    private fun restorePersistedSettledShadow(filePath: String): String? {
        val restored = ReplicaShadow(settledShadowStore.load(filePath) ?: return null)
        val winner = settledShadows.putIfAbsent(filePath, restored) ?: restored
        log.info(
            "[crdt-replica] restored the persisted settled shadow for ${File(filePath).name}; " +
                "settled_hash=${winner.contentHash} (#restartadoptscanonical)",
        )
        return winner.toString()
    }

    private fun refreshReplicaAfterTransportLoss(
        filePath: String,
        staleForwarder: CrdtReplicaForwarder,
        editorText: String,
        reason: String,
    ) {
        if (forwarders[filePath] !== staleForwarder) return
        val replacement = forwarderFor(
            filePath = filePath,
            initialEditorText = editorText,
            bypassRegisterBackoff = false,
            replaceCached = true,
            expectedEditorTextAtSwap = editorText,
        )
        if (replacement != null && replacement !== staleForwarder) {
            log.info(
                "[crdt-replica] controller transport recovered for ${File(filePath).name}; " +
                    "reason=$reason",
            )
            requestRemoteDrain(filePath, "controller-transport-reregistered")
            // `#ctrlkillreregister` Tier 3: this file recovered by noticing its own
            // loss, but a controller that lost its hub stranded every registration
            // this editor holds — including documents nothing is currently draining,
            // which would otherwise wait for an operator to touch them. Ask once,
            // about ourselves, and repair the rest now.
            pullMissingReplicas(project, "controller-transport-recovered")
        } else {
            log.debug(
                "[crdt-replica] controller transport unavailable for ${File(filePath).name}; " +
                    "reason=$reason",
            )
        }
    }

    /**
     * `#divergentapplyreregister`: the replica refused a delivery encoded against
     * another CRDT history (FFI -4, `#replicapositiondrift`). Re-register from the
     * buffer immediately, mirroring the Zed sidecar, instead of letting the
     * refused delivery sit until the controller's redelivery budget retires the
     * member (~25 s of a stale editor).
     *
     * The registration installs a full bootstrap from the controller canonical:
     * the divergent replica's state names op ids of a retired history and is
     * never offered as a resume. The buffer stays authoritative through the
     * ordinary registration decision (adopt, merge forward, or hold), and the
     * swap is fenced on the buffer still matching [editorText].
     *
     * Loop guard: at most one such re-register per document per
     * [DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS]. The window is stamped only
     * when a registration is actually attempted, so a cheap refusal (the operator
     * typed since the pull) never spends it.
     */
    private fun reregisterAfterDivergentHistory(
        filePath: String,
        staleForwarder: CrdtReplicaForwarder,
        editorText: String,
    ): Boolean {
        if (forwarders[filePath] !== staleForwarder) return false
        val fileName = File(filePath).name
        if (hasPendingLocal(filePath) || editorBufferText(filePath) != editorText) {
            log.info(
                "[crdt-replica] divergent-history re-register deferred for $fileName; " +
                    "reason=editor_not_stable (#divergentapplyreregister)",
            )
            requestRemoteDrain(filePath, "divergent-history-editor-not-stable")
            return false
        }
        val now = System.currentTimeMillis()
        val lastAttemptMs = divergentHistoryReregisterAtMs[filePath]
        if (!divergentHistoryReregisterDueUtil(now, lastAttemptMs)) {
            log.warn(
                "[crdt-replica] divergent-history re-register suppressed for $fileName; " +
                    "since_last_ms=${now - (lastAttemptMs ?: now)} " +
                    "min_interval_ms=$DIVERGENT_HISTORY_REREGISTER_MIN_INTERVAL_MS " +
                    "fallback=controller_lineage_retirement (#divergentapplyreregister)",
            )
            return false
        }
        divergentHistoryReregisterAtMs[filePath] = now
        val replacement = forwarderFor(
            filePath = filePath,
            initialEditorText = editorText,
            bypassRegisterBackoff = false,
            replaceCached = true,
            expectedEditorTextAtSwap = editorText,
            bootstrapFromControllerCanonical = true,
        )
        if (replacement != null && replacement !== staleForwarder) {
            log.info(
                "[crdt-replica] re-registered $fileName from the buffer after a divergent-history " +
                    "delivery (#divergentapplyreregister)",
            )
            requestRemoteDrain(filePath, "divergent-history-reregistered")
            return true
        }
        log.warn(
            "[crdt-replica] divergent-history re-register did not commit for $fileName; " +
                "reason=${attachFailureReasons[filePath] ?: "swap_refused"} (#divergentapplyreregister)",
        )
        return false
    }

    private fun shouldAttemptRegister(filePath: String): Boolean {
        val projection = registerRetryProjections[filePath] ?: return true
        val now = System.currentTimeMillis()
        if (replicaRegistrationAttemptDueUtil(projection, now)) return true
        log.debug(
            "[crdt-replica] register skipped for $filePath; " +
                "retry_after_ms=${projection.retryAfterMs - now}",
        )
        return false
    }

    private fun recordRegisterFailure(filePath: String, reason: String = "controller-register"): Boolean {
        // Registration is the source of truth for operator-facing attach
        // diagnostics. Retry state used to remember the backoff but discard the
        // cause, so Compact Exchange could only say "could not be attached".
        attachFailureReasons[filePath] = reason
        val now = System.currentTimeMillis()
        val projection =
            nextReplicaRegistrationRetryProjection(
                replicaRegistrationRefusals.recordFailure(filePath, reason),
                now,
            )
        registerRetryProjections[filePath] = projection
        log.warn(
            "[crdt-replica] register failed for ${File(filePath).name}; " +
                "reason=$reason failure_count=${projection.failureCount} " +
                "retry_backoff_ms=${projection.backoffMs}",
        )
        // `#rundocdispatchrobust`: a retired generation's retry loop re-registered
        // src/haiven-dev documents every 30s under its retired identity after the
        // 2026-09-29 18:12:38 reload. Only the live generation retries.
        if (PluginGeneration.retired) return false
        // Check the live replica first. A refused
        // replacement registration leaves the cached forwarder attached and syncing
        // (agent-doc-bugs.md, 2026-10-28 12:57:53, `live_editors=1`); telling the
        // operator to close the tab and run `agent-doc repair` would detach it.
        val liveReplicaAttached = forwarders[filePath]?.attached == true
        // GH #326 phase 5b: what the reason means (surface the hold, republish liveness,
        // the ops-log token, the notification) is the native `attach_failure_diagnosis`
        // derivation. Every caller records a failure off the EDT, so it is asked here.
        val diagnosis = AttachFailureDiagnosis.diagnose(reason, File(filePath).name, liveReplicaAttached)
        // A hold logged beside a live replica must not consume the notification a
        // later hold with no attached replica owes the operator.
        val surfaceKey = surfacedAttachFailureKeyUtil(reason, liveReplicaAttached)
        var shouldSurface = false
        surfacedAttachFailureReasons.compute(filePath) { _, surfacedReason ->
            if (shouldSurfaceRegisterFailureUtil(
                    failureCount = projection.failureCount,
                    needsOperatorSurface = diagnosis.needsOperatorSurface,
                    surfacedReason = surfacedReason,
                    reason = surfaceKey,
                )) {
                shouldSurface = true
                surfaceKey
            } else {
                surfacedReason
            }
        }
        if (shouldSurface) {
            recordRetainedProjectionHold(filePath, reason, diagnosis)
        }
        if (diagnosis.needsLivenessRepublish) {
            // The owning controller never received this generation's open report, so it
            // still names another generation as the live endpoint. Republish before
            // applying the retry disposition so independent diagnosis fields compose.
            ReliableSyncLivenessListener.republishDocument(project, filePath)
        }
        if (diagnosis.retryDisposition == AttachFailureDiagnosis.RetryDisposition.AwaitOperatorEvidence) {
            // The diagnosis names the event that can change this answer. Keep
            // the hold and its reason visible, but disarm every time-driven
            // retry surface so IDEA and agent-doc remain idle until then.
            replicaRegistrationRefusals.clear(filePath)
            registerRetryProjections.remove(filePath)
            registerRetryTasks.remove(filePath)?.cancel(false)
            log.warn(
                "[crdt-replica] register retry paused for ${File(filePath).name}; " +
                    "reason=$reason retry=await_operator_evidence",
            )
            return false
        }
        if (diagnosis.needsLivenessRepublish) {
            // Retry promptly instead of waiting out a backoff that cannot
            // change the stale-endpoint answer.
            return scheduleRegisterRetry(filePath, minOf(projection.backoffMs, STALE_ENDPOINT_REGISTER_RETRY_MS))
        }
        return scheduleRegisterRetry(filePath, projection.backoffMs)
    }

    /**
     * GH #326 phase 5b: record a register failure observed on the EDT on the replica control
     * worker instead, so the attach-failure diagnosis (a native derivation) and the hold's ops-log
     * event never run on the EDT. Each EDT caller observes the failure as the last effect of its
     * turn, so the handoff keeps the order of effects. A caller already off the EDT records inline.
     */
    private fun recordRegisterFailureOffEdt(filePath: String, reason: String) {
        if (!SwingUtilities.isEventDispatchThread()) {
            recordRegisterFailure(filePath, reason)
            return
        }
        try {
            executor.execute { recordRegisterFailure(filePath, reason) }
        } catch (rejected: RejectedExecutionException) {
            // The manager is disposing. Keep the failure state; the diagnosis takes its frozen
            // floor on the EDT, and no retry is scheduled for a disposed manager.
            recordRegisterFailure(filePath, reason)
        }
    }

    /** Record a text-terminal classification without leaving either retry loop armed. */
    private fun recordNotAgentDocDocument(filePath: String) {
        recordTerminalRegisterRefusal(filePath, "not_agent_doc_document")
    }

    private fun recordTerminalRegisterRefusal(filePath: String, reason: String) {
        retainedProjectionHoldPaths.remove(filePath)
        surfacedAttachFailureReasons.remove(filePath)
        replicaRegistrationRefusals.clear(filePath)
        registerRetryProjections.remove(filePath)
        registerRetryTasks.remove(filePath)?.cancel(false)
        attachFailureReasons[filePath] = reason
    }

    /** Persist and surface a fail-closed attach hold without waiting for an editor action. */
    private fun recordRetainedProjectionHold(
        filePath: String,
        reason: String,
        diagnosis: AttachFailureDiagnosis.Diagnosis,
    ) {
        val root = resolveProjectRoot(filePath)
        if (root == null) {
            log.warn("[crdt-replica] cannot record retained projection hold: project root unavailable; reason=$reason")
        } else {
            val lib = AgentDocLib.get()
            if (lib == null) {
                log.warn("[crdt-replica] cannot record retained projection hold: native library unavailable; reason=$reason")
            } else {
                val status = "attach_refused_${diagnosis.statusToken}"
                try {
                    if (!lib.agent_doc_record_editor_surface_event(
                            root,
                            "jetbrains",
                            filePath,
                            "replica_registration",
                            "replica_attach",
                            "automatic_attach",
                            null,
                            status,
                        )) {
                        log.warn("[crdt-replica] retained projection hold event rejected: status=$status")
                    }
                } catch (t: Throwable) {
                    log.warn("[crdt-replica] retained projection hold event ABI failed: ${t.message}", t)
                }
            }
        }

        // A diagnosis asked with a file name always carries its message.
        val message = diagnosis.holdMessage ?: AttachFailureDiagnosis.frozenHoldMessage(File(filePath).name, reason)
        if (diagnosis.holdNotification == AttachFailureDiagnosis.HoldNotification.LogOnly) {
            // Only a replacement attach was refused; the
            // attached replica keeps syncing, so there is nothing for the operator to do.
            log.info("[crdt-replica] replacement attach hold logged without notification: $message")
            return
        }
        GenerationWork.invokeLater {
            if (!project.isDisposed) TerminalUtil.notifyError(project, message)
        }
    }

    private fun clearRegisterFailure(filePath: String) {
        attachFailureReasons.remove(filePath)
        retainedProjectionHoldPaths.remove(filePath)
        surfacedAttachFailureReasons.remove(filePath)
        replicaRegistrationRefusals.clear(filePath)
        registerRetryProjections.remove(filePath)
        registerRetryTasks.remove(filePath)?.cancel(false)
    }

    /**
     * Retain desired open-document registration across controller/native startup
     * races. The VFS event is only the observation edge; this keyed retry owns
     * convergence until the open document has an attached replica.
     */
    private fun scheduleRegisterRetry(filePath: String, delayMs: Long): Boolean {
        if (disposed.get() || PluginGeneration.retired) return false
        val scheduled = registerRetryTasks.compute(filePath) { _, existing ->
            if (existing != null && !existing.isDone) {
                existing
            } else {
                executor.schedule(
                    {
                        registerRetryTasks.remove(filePath)
                        if (
                            PluginGeneration.retired ||
                            disposed.get() ||
                            project.isDisposed ||
                        (forwarders[filePath]?.attached == true &&
                            !retainedProjectionHoldPaths.contains(filePath))
                        ) {
                            return@schedule
                        }
                        runOnEdtNonBlocking {
                            if (disposed.get() || project.isDisposed) return@runOnEdtNonBlocking
                            val file =
                                EditorOpenFileSurface.find(project, filePath)
                                    ?: LocalFileSystem.getInstance().findFileByPath(filePath)
                            if (file == null) {
                                recordRegisterFailureOffEdt(filePath, "editor-file-unavailable")
                                return@runOnEdtNonBlocking
                            }
                            val document =
                                FileDocumentManager.getInstance().getDocument(file)
                            if (document == null) {
                                recordRegisterFailureOffEdt(filePath, "editor-document-unavailable")
                                return@runOnEdtNonBlocking
                            }
                    ensureOpenDocumentReplica(
                        file.path,
                        document,
                        await = false,
                        forceRefresh = retainedProjectionHoldPaths.contains(filePath),
                    )
                        }
                    },
                    delayMs,
                    TimeUnit.MILLISECONDS,
                )
            }
        }
        return scheduled != null && !scheduled.isDone
    }

    /**
     * A whole buffer was just published from the exact captured cut, so every
     * splice captured before it is already in the replica and must not replay
     * (`#subsumedsplicereplay`). A splice typed WHILE the publication was in
     * flight is not in it, though, and retiring it too (the old blanket epoch
     * advance) dropped the operator's text and let the next splice validate
     * against a shadow that lacked it (`retainedtargetdropsedit`).
     *
     * Under one read action — no DocumentEvent can interleave, because they are
     * delivered inside write actions — keep exactly the captured suffix the
     * published cut does not contain, re-stamped to the current epoch. Edits are
     * then forwarded from the published buffer like any other batch.
     */
    private fun fenceCapturedEditsSubsumedByPublishedBuffer(
        filePath: String,
        publishedText: String,
        reason: String,
    ) {
        var owedCount = -1
        val fenced =
            withEditorCaptureCut(filePath) { visible ->
                val epoch = nonOperatorMutationEpoch(filePath)
                pendingLocalEditorEdits.compute(filePath) { _, existing ->
                    val owed =
                        capturedEditsOwedAfterPublishedCutUtil(
                            published = publishedText,
                            visible = visible,
                            captured = existing.orEmpty(),
                            epoch = epoch,
                        )
                    owedCount = owed.size
                    owed.takeIf { it.isNotEmpty() }?.toMutableList()
                }
                true
            } == true
        if (!fenced) {
            // No consistent cut was readable (a write action kept the read lock
            // busy). Fall back to retiring every captured splice; the
            // unforwarded-text self-heal rolls any raced keystroke forward from
            // the editor once the buffer is observable again.
            val epoch = advanceNonOperatorMutationEpoch(filePath)
            log.warn(
                "[crdt-replica] fenced every captured splice for ${File(filePath).name} without a " +
                    "consistent editor cut; epoch=$epoch reason=$reason recovery=unforwarded-operator-text",
            )
            scheduleUnforwardedOperatorTextRecovery(filePath, "publication-fence-without-cut")
            return
        }
        if (owedCount > 0) {
            log.warn(
                "[crdt-replica] kept $owedCount splice(s) typed during the buffer publication for " +
                    "${File(filePath).name}; published_hash=${contentHash(publishedText)} reason=$reason",
            )
            scheduleLocalEditorFlush(filePath)
        } else {
            log.info(
                "[crdt-replica] fenced splices subsumed by the published buffer for ${File(filePath).name}; " +
                    "reason=$reason",
            )
        }
    }

    /**
     * Merge-forward publishes `merge(shadow, buffer, canonical)`, not the buffer,
     * and projects it back through the generation-fenced remote apply, which
     * refuses if the operator typed since the captured buffer. Raced splices are
     * relative to that buffer, not to the replica, so they cannot be forwarded
     * here; retire them all and let the refused apply re-register from the buffer.
     */
    private fun fenceEveryCapturedEdit(filePath: String, reason: String) {
        val epoch = advanceNonOperatorMutationEpoch(filePath)
        log.info(
            "[crdt-replica] fenced splices subsumed by the published buffer for ${File(filePath).name}; " +
                "epoch=$epoch reason=$reason",
        )
    }

    /**
     * Run [block] with the live editor text under a read action, so the text and
     * [pendingLocalEditorEdits] form one consistent cut. Non-blocking attempts
     * only: a worker must never wait on the read lock while the EDT may be
     * waiting on this worker.
     *
     * `#capturecutreadaction`: the Document lookup itself
     * (`FileDocumentManager.getDocument`) is a model read that asserts read
     * access, so it belongs INSIDE the read action together with the text read.
     * Resolving it before the read action threw `Read access is allowed from
     * inside read-action only` on the replica executor (registration →
     * `finalizeRegistrationProjection` → `fenceCapturedEditsSubsumedByPublishedBuffer`).
     */
    private fun <T> withEditorCaptureCut(filePath: String, block: (String) -> T): T? {
        val targetFile = LocalFileSystem.getInstance().findFileByPath(filePath) ?: return null
        val readCut: () -> T? = {
            FileDocumentManager.getInstance().getDocument(targetFile)?.let { document -> block(document.text) }
        }
        val application = ApplicationManager.getApplication()
        if (application.isReadAccessAllowed) return readCut()
        if (SwingUtilities.isEventDispatchThread()) {
            return ReadAction.compute<T?, RuntimeException> { readCut() }
        }
        val applicationEx = application as? ApplicationEx ?: return null
        val result = AtomicReference<T?>()
        repeat(EDITOR_CAPTURE_CUT_ATTEMPTS) { attempt ->
            if (applicationEx.tryRunReadAction { result.set(readCut()) }) {
                return result.get()
            }
            if (attempt + 1 < EDITOR_CAPTURE_CUT_ATTEMPTS) {
                try {
                    Thread.sleep(EDITOR_CAPTURE_CUT_RETRY_MS)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    return null
                }
            }
        }
        return null
    }

    /**
     * `#jetbrainsreplicaloops`: the controller's exhausted-rebuild recovery, done
     * in place. Before, a replica looping on a stale-baseline local delta
     * (`recovery=canonical-rebootstrap-captured-local-delta`) with every native
     * save refused (`visible_length_mismatch`) was only broken by a controller
     * recycle, whose fresh-controller retained reseed published this exact
     * buffer and re-applied the captured response on top (sdk.md,
     * 2026-10-16T06:05Z). The same roll-forward now runs on the controller's
     * request without the recycle: the operator's visible text is the base and
     * becomes canonical as one bounded splice from the fenced canonical; the
     * controller's retained transition re-applies the pending write on top of
     * it. Nothing here writes controller text into the buffer, except when the
     * controller's op record names the visible cut as a stale copy of writes the
     * binary already accepted (`#acceptedwriterollforward`): the fenced canonical
     * is then projected through the generation-fenced remote apply.
     */
    private fun rollVisibleBufferForward(
        filePath: String,
        expectedCanonicalHash: String,
        reason: String,
    ): VisibleRollForwardResult {
        val name = File(filePath).name
        val forwarder = forwarders[filePath]
        val root = resolveProjectRoot(filePath)
        if (forwarder == null || !forwarder.attached || root == null) {
            log.warn(
                "[crdt-replica] visible roll-forward declined for $name; decision=no_attached_replica " +
                    "expected_canonical_hash=$expectedCanonicalHash reason=$reason (#jetbrainsreplicaloops)",
            )
            return VisibleRollForwardResult.Deferred
        }
        val canonical = CpSocketReplicaTransport(root).currentCanonicalText(filePath)
        val replica = forwarder.replicaText()
        // The complete visible buffer under one read action: the text the
        // operator can see, including every keystroke a captured batch holds.
        val visible = withEditorCaptureCut(filePath) { it }
        val visibleExact =
            visible?.let {
                templateStructureState(filePath, it, TemplateValidationPlane.Lane.Editor, "visible-roll-forward") ==
                    TemplateStructureProjectionState.Exact
            } ?: false
        val decision =
            visibleRollForwardDecisionUtil(
                expectedCanonicalHash = expectedCanonicalHash,
                canonicalHash = canonical?.let(::contentHash),
                replicaHash = replica?.let(::contentHash),
                visibleHash = visible?.let(::contentHash),
                visibleStructureExact = visibleExact,
                remoteApplyInFlight = isApplyingRemote(filePath) || remoteEditorApplyPaths.contains(filePath),
                // `#acceptedwriterollforward`: the op record (proven against this exact canonical)
                // names the visible buffer as a stale copy of writes the binary already accepted.
                visibleIsAcceptedAncestor =
                    bufferIsBinaryAttributedAncestorUtil(
                        visible,
                        canonical,
                        forwarder.canonicalContentHash,
                        forwarder.binaryAttributedAncestorHashes,
                        ::contentHash,
                    ),
            )
        when (decision) {
            VisibleRollForwardDecision.RollForward,
            VisibleRollForwardDecision.RepublishPending -> Unit
            VisibleRollForwardDecision.VisibleLacksAcceptedWrites -> {
                // The buffer holds nothing canonical lacks. Roll the accepted writes onto it
                // through the generation-fenced remote apply (it refuses if the operator types
                // first); the controller's next request then finds the buffer converged.
                log.warn(
                    "[crdt-replica] visible roll-forward declined for $name; decision=${decision.token} " +
                        "expected_canonical_hash=$expectedCanonicalHash " +
                        "buffer_hash=${visible?.let(::contentHash) ?: "unavailable"} reason=$reason " +
                        "recovery=project_accepted_writes (#acceptedwriterollforward)",
                )
                retainCanonicalProjectionAfterRegistration(filePath, forwarder)
                return VisibleRollForwardResult.Deferred
            }
            VisibleRollForwardDecision.AlreadyConverged -> {
                log.info(
                    "[crdt-replica] visible roll-forward not needed for $name; decision=${decision.token} " +
                        "reason=$reason (#jetbrainsreplicaloops)",
                )
                requestUrgentRemoteDrain(filePath, "visible-roll-forward-converged")
                return VisibleRollForwardResult.Applied
            }
            else -> {
                val recovery =
                    if (decision == VisibleRollForwardDecision.VisibleStructureInvalid) {
                        "admin_recycle"
                    } else {
                        "await_next_controller_request"
                    }
                log.warn(
                    "[crdt-replica] visible roll-forward declined for $name; decision=${decision.token} " +
                        "expected_canonical_hash=$expectedCanonicalHash " +
                        "canonical_hash=${canonical?.let(::contentHash) ?: "unavailable"} " +
                        "replica_hash=${replica?.let(::contentHash) ?: "missing"} " +
                        "buffer_hash=${visible?.let(::contentHash) ?: "unavailable"} reason=$reason " +
                        "recovery=$recovery (#jetbrainsreplicaloops)",
                )
                if (decision == VisibleRollForwardDecision.ReplicaBehind) {
                    requestUrgentRemoteDrain(filePath, "visible-roll-forward-replica-behind")
                }
                return if (decision == VisibleRollForwardDecision.VisibleStructureInvalid) {
                    VisibleRollForwardResult.Rejected
                } else {
                    VisibleRollForwardResult.Deferred
                }
            }
        }
        val visibleText = visible!!
        val published =
            if (decision == VisibleRollForwardDecision.RepublishPending) {
                forwarder.republishUndurableLocalEdits()
            } else {
                forwarders[filePath] === forwarder && forwarder.ensureEditorText(visibleText)
            }
        if (forwarders[filePath] !== forwarder || forwarder.replicaText() != visibleText) {
            log.warn(
                "[crdt-replica] visible roll-forward publication failed for $name; the buffer is untouched " +
                    "and the controller's next request retries; reason=$reason (#jetbrainsreplicaloops)",
            )
            requestRemoteDrain(filePath, "visible-roll-forward-retry")
            return VisibleRollForwardResult.Deferred
        }
        // The replica now holds exactly the visible cut. Re-base local
        // bookkeeping on it: the quarantined stale-baseline batch is subsumed,
        // and anything typed after the cut is kept and forwarded from it.
        shadows[filePath] = ReplicaShadow(visibleText)
        undurableLocalForwards.remove(filePath)
        undurableLocalForwardWaits.clear(filePath)
        unforwardedOperatorTextObservations.remove(filePath)
        retainedCanonicalProjectionPaths.remove(filePath)
        fenceCapturedEditsSubsumedByPublishedBuffer(filePath, visibleText, "visible-roll-forward")
        val canonicalAfter = CpSocketReplicaTransport(root).currentCanonicalText(filePath)
        val settled =
            canonicalAfter == visibleText && projectSettledVisibleState(filePath, forwarder, visibleText)
        if (!settled) {
            // Canonical kept controller text the buffer merely lacked (the
            // relay's component isolation, or the retained write re-applied
            // on top). Projecting the bare cut would only force a whole-buffer
            // rebootstrap; drain that delta into the now-unblocked buffer.
            requestUrgentRemoteDrain(filePath, "visible-roll-forward-drain")
        }
        log.warn(
            "[crdt-replica] rolled the visible operator buffer forward in place for $name; " +
                "decision=${decision.token} expected_canonical_hash=$expectedCanonicalHash " +
                "buffer_hash=${contentHash(visibleText)} " +
                "canonical_hash=${canonicalAfter?.let(::contentHash) ?: "unavailable"} published=$published " +
                "settled=$settled reason=$reason recovery=editor_visible_roll_forward (#jetbrainsreplicaloops)",
        )
        // A socket `applied` receipt is a convergence proof, not a receipt for
        // having queued the local publication.  The measured Hook-stop wedge
        // returned Applied here with `settled=false`, canonical still equal to
        // the retained response, and the visible buffer already ahead.  That
        // false proof let closeout resume while every native save continued to
        // answer projection_changed.  Keep the request retryable until the
        // canonical/visible projection itself is settled; the controller owns
        // the bounded retry and terminal operator recovery.
        return if (settled) VisibleRollForwardResult.Applied else VisibleRollForwardResult.Deferred
    }

    /**
     * `retainedtargetdropsedit` self-heal. A replica that lost an operator splice
     * never converges by itself: the controller keeps asking the editor to save
     * the replica's text, the editor rightly refuses because its visible buffer
     * holds more, and nothing reconciles until a controller restart reseeds from
     * the editor. When the capture chain is provably broken (shadow == replica,
     * no splice outstanding, no remote apply in flight, buffer != shadow) and the
     * same divergence is observed twice, roll the visible text forward onto the
     * replica as a local splice — operator-visible text is authoritative.
     */
    private fun scheduleUnforwardedOperatorTextRecovery(filePath: String, reason: String) {
        try {
            documentWorkers.forDocument(filePath).execute {
                if (!disposed.get()) recoverUnforwardedOperatorText(filePath, reason)
            }
        } catch (error: RejectedExecutionException) {
            if (!disposed.get()) {
                log.warn("[crdt-replica] unforwarded-text recovery scheduling rejected for $filePath", error)
            }
        }
    }

    private fun recoverUnforwardedOperatorText(filePath: String, reason: String) {
        val forwarder = forwarders[filePath]
        if (
            forwarder == null ||
            !forwarder.attached ||
            hasPendingLocal(filePath) ||
            isApplyingRemote(filePath) ||
            remoteEditorApplyPaths.contains(filePath) ||
            retainedCanonicalProjectionPaths.contains(filePath) ||
            retainedProjectionHoldPaths.contains(filePath)
        ) {
            unforwardedOperatorTextObservations.remove(filePath)
            return
        }
        val shadow = shadows[filePath]
        val replica = forwarder.replicaShadow()
        var recovered: CapturedLocalEditorEdit? = null
        withEditorCaptureCut(filePath) { visible ->
            if (shadow?.matches(visible) == true) {
                unforwardedOperatorTextObservations.remove(filePath)
                return@withEditorCaptureCut
            }
            val epoch = nonOperatorMutationEpoch(filePath)
            val splice =
                unforwardedOperatorTextSpliceUtil(
                    shadow = shadow?.toString(),
                    replica = replica?.toString(),
                    visible = visible,
                    captured = pendingLocalEditorEdits[filePath].orEmpty(),
                    epoch = epoch,
                )
            if (
                splice != null &&
                splice.oldFragment.length + splice.newFragment.length > MISSING_BASE_FRAGMENT_CHAR_BUDGET
            ) {
                log.warn(
                    "[crdt-replica] refused an oversized unforwarded splice for ${File(filePath).name}; " +
                        "shadow_chars=${shadow?.length ?: 0} removed_chars=${splice.oldFragment.length} " +
                        "inserted_chars=${splice.newFragment.length} recovery=paged-missing-base (#agentpatchlineage)",
                )
                unforwardedOperatorTextObservations.remove(filePath)
                return@withEditorCaptureCut
            }
            if (splice == null) {
                unforwardedOperatorTextObservations.remove(filePath)
                return@withEditorCaptureCut
            }
            val observation = "${shadow!!.contentHash}:${contentHash(visible)}:$epoch"
            if (unforwardedOperatorTextObservations.put(filePath, observation) != observation) {
                // First sighting: a remote apply or registration may still be
                // settling. Look again shortly; act only on a stable divergence.
                return@withEditorCaptureCut
            }
            unforwardedOperatorTextObservations.remove(filePath)
            pendingLocalEditorEdits.compute(filePath) { _, existing ->
                (existing ?: mutableListOf()).also { it.add(splice) }
            }
            recovered = splice
        }
        val splice = recovered
        if (splice == null) {
            if (unforwardedOperatorTextObservations.containsKey(filePath)) {
                scheduleUnforwardedOperatorTextRecoveryAfter(filePath, reason)
            }
            return
        }
        log.warn(
            "[crdt-replica] rolled unforwarded operator text forward onto the replica for " +
                "${File(filePath).name}; replica_hash=${replica!!.contentHash} " +
                "removed_chars=${splice.oldFragment.length} inserted_chars=${splice.newFragment.length} " +
                "reason=$reason recovery=editor-text-authoritative",
        )
        scheduleLocalEditorFlush(filePath)
    }

    private fun scheduleUnforwardedOperatorTextRecoveryAfter(filePath: String, reason: String) {
        try {
            documentWorkers.forDocument(filePath).schedule(
                Runnable {
                    if (!disposed.get()) recoverUnforwardedOperatorText(filePath, reason)
                },
                UNFORWARDED_OPERATOR_TEXT_CONFIRM_MS,
                TimeUnit.MILLISECONDS,
            )
        } catch (error: RejectedExecutionException) {
            if (!disposed.get()) {
                log.warn("[crdt-replica] unforwarded-text recovery confirm rejected for $filePath", error)
            }
        }
    }

    private fun markLocalPending(filePath: String) {
        pendingLocalEdits.computeIfAbsent(filePath) { AtomicInteger(0) }.incrementAndGet()
    }

    private fun clearLocalPending(filePath: String) {
        val counter = pendingLocalEdits[filePath] ?: return
        if (counter.decrementAndGet() <= 0) {
            pendingLocalEdits.remove(filePath, counter)
        }
    }

    private fun hasPendingLocal(filePath: String): Boolean =
        (pendingLocalEdits[filePath]?.get() ?: 0) > 0

    private fun resolveProjectRoot(filePath: String): String? {
        val start = File(filePath).absoluteFile.parentFile ?: return null
        val policy = ProjectRoots.processPolicy
        return policy.find(start)?.absolutePath ?: project.basePath?.takeIf {
            val candidate = File(it)
            File(candidate, ".agent-doc").isDirectory && policy.allowsFallback(start, candidate)
        }
    }

    private fun logSlow(
        operation: String,
        filePath: String,
        startedNanos: Long,
        warnMs: Long = CRDT_WORKER_WARN_MS,
        details: String = "",
    ) {
        logElapsed(operation, filePath, System.nanoTime() - startedNanos, warnMs, details)
    }

    /**
     * Same threshold as [logSlow]. Phases under [CRDT_EDT_WARN_MS] stay at DEBUG
     * so a fast apply does not write four extra WARN lines.
     */
    private fun logRemoteApplyPhases(filePath: String, phases: RemoteApplyPhaseMillis) {
        val dominant = phases.dominant()
        logElapsed(
            REMOTE_APPLY_PHASE_VFS_REFRESH,
            filePath,
            TimeUnit.MILLISECONDS.toNanos(phases.vfsRefresh),
            CRDT_EDT_WARN_MS,
            "dominant=$dominant",
        )
        logElapsed(
            REMOTE_APPLY_PHASE_BASELINE,
            filePath,
            TimeUnit.MILLISECONDS.toNanos(phases.baselineValidation),
            CRDT_EDT_WARN_MS,
            "dominant=$dominant",
        )
        logElapsed(
            REMOTE_APPLY_PHASE_MUTATION,
            filePath,
            TimeUnit.MILLISECONDS.toNanos(phases.documentMutation),
            CRDT_EDT_WARN_MS,
            "dominant=$dominant",
        )
        logElapsed(
            REMOTE_APPLY_PHASE_VIEW,
            filePath,
            TimeUnit.MILLISECONDS.toNanos(phases.viewRestoration),
            CRDT_EDT_WARN_MS,
            "dominant=$dominant",
        )
    }

    private fun logElapsed(
        operation: String,
        filePath: String,
        elapsedNanos: Long,
        warnMs: Long,
        details: String = "",
    ) {
        val elapsedMs = TimeUnit.NANOSECONDS.toMillis(elapsedNanos)
        val suffix = if (details.isBlank()) "" else " $details"
        val name = if (filePath == "(none)") filePath else File(filePath).name
        val message = "[crdt-perf] $operation file=$name elapsed_ms=$elapsedMs thread=${Thread.currentThread().name}$suffix"
        if (crdtPerfWarns(elapsedMs, warnMs, SwingUtilities.isEventDispatchThread())) {
            log.warn(message)
        } else {
            log.debug(message)
        }
    }

    /**
     * Serialize a native-generation checkpoint behind each document lane's
     * accepted work. Returning null is a hard refusal to unload the generation:
     * an attached replica without encoded state cannot be reconstructed exactly.
     */
    /**
     * `replicastrandreload`: put a manager back in service after a refused
     * native-reload capture paused it.
     *
     * The capture marks every manager disposed so no work races the checkpoint.
     * When the capture refuses, the managers revive, but the pause already
     * dropped two kinds of work: a local-delta flush that ran inside the pause
     * returned without clearing its pending marker (so `hasPendingLocal` stayed
     * true and every later registration swap was refused: "the live buffer moved
     * or a local delta is pending"), and `documentChanged` ignored the operator
     * keystrokes typed during the pause. Re-arm each pending flush at its current
     * version, then roll any unforwarded editor text forward through the same
     * confirmed recovery that already guards publication fences.
     */
    internal fun resumeAfterRefusedNativeReloadCapture() {
        if (disposed.get()) return
        val rearm =
            nativeReloadPausedFlushRearmUtil(
                pendingPaths = localEditorFlushPendingPaths.toList(),
                versionOf = { localEditorFlushVersions[it]?.get() },
            )
        rearm.forEach { (filePath, version) ->
            scheduleLocalEditorFlush(filePath, retryVersion = version)
        }
        forwarders.entries
            .filter { (_, forwarder) -> forwarder.attached }
            .forEach { (filePath, _) ->
                scheduleUnforwardedOperatorTextRecoveryAfter(filePath, "native-reload-capture-refused")
            }
        if (rearm.isNotEmpty()) {
            log.info(
                "[crdt-replica] native reload capture refused; re-armed ${rearm.size} paused local " +
                    "flush(es) and scheduled unforwarded-text recovery",
            )
        }
    }

    /** `replicastrandreload`: set when [captureNativeReloadResumeStates] refuses. */
    @Volatile private var nativeReloadCaptureRefusal: NativeReloadCaptureRefusal? = null

    private fun captureNativeReloadResumeStates(
        deadlineNanos: Long,
    ): Map<String, ReplicaResumeState>? {
        nativeReloadCaptureRefusal = null
        val pending =
            forwarders.entries
                .filter { (_, forwarder) -> forwarder.attached }
                .associate { (filePath, forwarder) ->
                    filePath to documentWorkers.forDocument(filePath).submit<ReplicaResumeState?> {
                        // GH #281: a projection-recovery re-register can finish on this
                        // document lane before the checkpoint task runs. That replacement
                        // is now the authoritative live replica, so checkpoint it instead
                        // of permanently failing the native reload on stale identity.
                        val target = nativeReloadCheckpointTarget(
                            snapshottedForwarder = forwarder,
                            currentForwarder = forwarders[filePath],
                            isAttached = { it.attached },
                        )
                        if (target.followedReplacement) {
                            log.info(
                                "[crdt-replica] native reload checkpoint following live forwarder " +
                                    "replacement for ${File(filePath).name}",
                            )
                        }
                        target.forwarder?.captureResumeState()
                    }
                }
        val captured = LinkedHashMap<String, ReplicaResumeState>()
        for ((filePath, future) in pending) {
            val remainingMs =
                nativeReloadRemainingWaitMillis(deadlineNanos, System.nanoTime())
            if (remainingMs == null) {
                // `replicastrandreload`: cancel without interrupting. A checkpoint that
                // is already running belongs to a lane the old generation keeps using;
                // an interrupt there could close a live controller socket
                // (`ClosedByInterruptException`) under a replica that stays in service.
                pending.values.forEach { it.cancel(false) }
                nativeReloadCaptureRefusal =
                    NativeReloadCaptureRefusal(filePath, NativeReloadCaptureRefusal.DEADLINE_EXPIRED)
                log.warn(
                    "[crdt-replica] native reload checkpoint timed out before ${File(filePath).name}; " +
                        "retaining old generation",
                )
                return null
            }
            var refusalReason = NativeReloadCaptureRefusal.NO_RESUME_STATE
            val state =
                try {
                    future.get(remainingMs, TimeUnit.MILLISECONDS)
                } catch (_: TimeoutException) {
                    refusalReason = NativeReloadCaptureRefusal.LANE_BUSY
                    null
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    refusalReason = NativeReloadCaptureRefusal.INTERRUPTED
                    null
                } catch (error: Exception) {
                    refusalReason = NativeReloadCaptureRefusal.CHECKPOINT_ERROR
                    log.warn(
                        "[crdt-replica] native reload checkpoint failed for ${File(filePath).name}",
                        error,
                    )
                    null
                }
            if (state == null) {
                pending.values.forEach { it.cancel(false) }
                nativeReloadCaptureRefusal = NativeReloadCaptureRefusal(filePath, refusalReason)
                log.warn(
                    "[crdt-replica] native reload checkpoint unavailable for ${File(filePath).name}; " +
                        "reason=$refusalReason retaining old generation",
                )
                return null
            }
            captured[filePath] = state
        }
        return captured
    }

    companion object {
        private val instances = ConcurrentHashMap<Project, CrdtReplicaManager>()
        private val applyingAgentMutations = ConcurrentHashMap.newKeySet<String>()
        /** `#agentpatchlineage`: last agent-applied mutation per document. */
        private val agentMutationLineages = ConcurrentHashMap<String, AgentMutationLineage>()
        private val nonOperatorMutationEpochs = ConcurrentHashMap<String, AtomicLong>()
        private val nativeReloadResumeStates =
            ConcurrentHashMap<String, ReplicaResumeState>()
        private val nativeReloadSettledShadows = ConcurrentHashMap<String, ReplicaShadow>()

        fun getInstance(project: Project): CrdtReplicaManager {
            // `#pluginunloadresurrect`: a retired classloader must not start a
            // manager; it would register replicas under a retired identity.
            check(!PluginGeneration.retired) {
                "agent-doc plugin generation was unloaded; refusing to start a CRDT replica manager"
            }
            return instances.getOrPut(project) {
                CrdtReplicaManager(project).also { it.start() }
            }
        }

        fun disposeProject(project: Project) {
            instances.remove(project)?.dispose()
        }

        internal fun quiesceAllForNativeReload(): NativeReloadReplicaHandoff {
            val managers = instances.entries.map { (project, manager) -> project to manager }
            managers.forEach { (_, manager) -> manager.disposed.set(true) }

            // Capture on each document's serialized lane BEFORE stopping or disposing
            // anything. The previous aggregate `if (quiesced)` capture skipped every
            // document when one busy lane missed the worker deadline, but disposal
            // dropped all replicas anyway. A native generation may now be retired only
            // after every attached forwarder has a JVM-owned encoded checkpoint.
            val captureDeadlineNanos =
                System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(NATIVE_RELOAD_WORKER_TIMEOUT_MS)
            val capturedByProject = LinkedHashMap<Project, Map<String, ReplicaResumeState>>()
            for ((project, manager) in managers) {
                val captured = manager.captureNativeReloadResumeStates(captureDeadlineNanos)
                if (captured == null) {
                    val refusal = manager.nativeReloadCaptureRefusal
                    managers.forEach { (_, activeManager) ->
                        activeManager.disposed.set(false)
                        activeManager.resumeAfterRefusedNativeReloadCapture()
                    }
                    return NativeReloadReplicaHandoff(
                        emptyMap(),
                        reloadSafe = false,
                        replicasTornDown = false,
                        captureRefusal = refusal,
                    )
                }
                capturedByProject[project] = captured
            }

            capturedByProject.values.forEach { captured ->
                captured.forEach { (filePath, state) ->
                    nativeReloadResumeStates[filePath] = state
                }
            }
            managers.forEach { (project, manager) ->
                manager.settledShadows.forEach { (filePath, settled) ->
                    nativeReloadSettledShadows[filePath] = settled
                }
                instances.remove(project, manager)
                manager.executor.shutdownNow()
                manager.documentWorkers.shutdownNow()
            }
            // One native handoff owns one bounded outage. Giving every project
            // its own five-second wait made the no-manager interval grow with
            // the number of open projects (seven minutes in a live workspace).
            val deadlineNanos = System.nanoTime() +
                TimeUnit.MILLISECONDS.toNanos(NATIVE_RELOAD_WORKER_TIMEOUT_MS)
            val quiesced = managers.all { (_, manager) ->
                val remainingMs = nativeReloadRemainingWaitMillis(
                    deadlineNanos,
                    System.nanoTime(),
                ) ?: return@all false
                manager.awaitWorkerTermination(remainingMs)
            }
            managers.forEach { (_, manager) -> manager.dispose() }
            return NativeReloadReplicaHandoff(
                projectDocuments = capturedByProject.mapValues { (_, captured) -> captured.keys },
                reloadSafe = quiesced,
            )
        }

        internal fun restartAfterNativeReload(
            handoff: NativeReloadReplicaHandoff,
            liveProjects: Collection<Project> = emptyList(),
        ): NativeReloadReplicaRestartReport {
            val targets = linkedMapOf<String, Pair<CrdtReplicaManager, Document>>()
            val expectedPaths = linkedSetOf<String>()
            val managersByPath = linkedMapOf<String, CrdtReplicaManager>()
            // GH #326 phase 5b: the EDT only reads editor state. A target whose document is
            // unavailable is recorded after the collection, in collection order and before any
            // registration is awaited, on this thread, so its diagnosis never runs on the EDT.
            val unavailableTargets = mutableListOf<Pair<CrdtReplicaManager, String>>()
            val collectTargets = {
                (handoff.projectDocuments.keys + liveProjects)
                    .distinct()
                    .filterNot { it.isDisposed }
                    .forEach { project ->
                        val manager = getInstance(project)
                        val fileDocumentManager = FileDocumentManager.getInstance()
                        val observedDocuments = EditorOpenFileSurface.snapshot(project)
                            .asSequence()
                            .filter { it.name.endsWith(".md") }
                            .mapNotNull { file ->
                                val document = fileDocumentManager.getDocument(file) ?: return@mapNotNull null
                                if (isAgentDocDocumentTextUtil(document.text)) file.path to document else null
                            }
                            .toMap(linkedMapOf())
                        val handoffPaths = handoff.projectDocuments[project].orEmpty()
                        val projectExpected = nativeReloadReplicaRestartPaths(
                            handoffPaths = handoffPaths,
                            observedPaths = observedDocuments.keys,
                        )
                        expectedPaths.addAll(projectExpected)
                        projectExpected.forEach { filePath -> managersByPath.putIfAbsent(filePath, manager) }
                        projectExpected.forEach { filePath ->
                            val document = observedDocuments[filePath]
                                ?: LocalFileSystem.getInstance().findFileByPath(filePath)
                                    ?.let(fileDocumentManager::getDocument)
                            if (document == null) {
                                unavailableTargets.add(manager to filePath)
                            } else {
                                targets.putIfAbsent(filePath, manager to document)
                            }
                        }
                    }
            }
            // `replicastrandreload`: the EDT only reads editor state here, so a modal
            // dialog must not hold the native reload gate (see readOnlyEditorSnapshotOnEdt).
            readOnlyEditorSnapshotOnEdt(collectTargets)
            unavailableTargets.forEach { (manager, filePath) ->
                manager.log.warn(
                    "[crdt-replica] native-generation re-register outcome=editor_document_unavailable " +
                        "file=$filePath retry=scheduled",
                )
                manager.recordRegisterFailureOffEdt(filePath, "native-reload-document-unavailable")
            }
            // The manager that awaits a path's registration is the one whose state answers for it.
            targets.forEach { (filePath, target) -> managersByPath[filePath] = target.first }

            val awaitedNotAttached = linkedSetOf<String>()
            targets.forEach { (filePath, target) ->
                val (manager, document) = target
                manager.log.info(
                    "[crdt-replica] awaiting native-generation re-register for ${File(filePath).name}",
                )
                if (
                    manager.ensureOpenDocumentReplica(
                        filePath,
                        document,
                        await = true,
                        forceRefresh = true,
                    )
                ) {
                    manager.log.info(
                        "[crdt-replica] native-generation re-register outcome=attached file=$filePath",
                    )
                } else {
                    when (manager.nativeReloadRegistrationState(filePath)) {
                        NativeReloadRegistrationState.Attached -> {
                            manager.log.info(
                                "[crdt-replica] native-generation re-register " +
                                    "outcome=attached_after_wait file=$filePath",
                            )
                        }

                        NativeReloadRegistrationState.Converging -> {
                            awaitedNotAttached.add(filePath)
                            manager.log.warn(
                                "[crdt-replica] native-generation re-register outcome=not_attached " +
                                    "file=$filePath retry=already_converging",
                            )
                        }

                        NativeReloadRegistrationState.RetryRequired -> {
                            awaitedNotAttached.add(filePath)
                            val reason = manager.attachFailureReasons[filePath]
                                ?: "native-reload-not-attached"
                            val retryScheduled = manager.recordRegisterFailure(filePath, reason)
                            manager.log.warn(
                                "[crdt-replica] native-generation re-register outcome=not_attached " +
                                    "file=$filePath retry=${if (retryScheduled) "scheduled" else "not_scheduled"} " +
                                    "reason=$reason",
                            )
                        }

                        NativeReloadRegistrationState.Terminal -> {
                            awaitedNotAttached.add(filePath)
                            val reason = manager.attachFailureReasons[filePath]
                                ?: "native-reload-terminal"
                            manager.log.warn(
                                "[crdt-replica] native-generation re-register outcome=not_attached " +
                                    "file=$filePath retry=not_scheduled reason=$reason",
                            )
                        }
                    }
                }
            }
            // GH #276: report the replicas' state now, not each awaited attach's bounded
            // answer. A registration that outlived its 750 ms wait keeps running and
            // usually attaches while later documents are still being awaited; the old
            // report counted it failed (`attached=26/30` after all 30 had attached).
            val report = settledNativeReloadReplicaRestartReport(
                expectedPaths = expectedPaths,
                isAttached = { path -> managersByPath[path]?.nativeReloadReplicaAttached(path) == true },
                isPending = { path -> managersByPath[path]?.nativeReloadRegistrationConverging(path) == true },
                settleMillis = NATIVE_RELOAD_REPLICA_SETTLE_MS,
                liveProjects = (handoff.projectDocuments.keys + liveProjects)
                    .distinct()
                    .count { !it.isDisposed },
            )
            awaitedNotAttached
                .filter { path -> managersByPath[path]?.nativeReloadReplicaAttached(path) == true }
                .forEach { path ->
                    managersByPath[path]?.log?.info(
                        "[crdt-replica] native-generation re-register outcome=attached_after_wait file=$path",
                    )
                }
            return report
        }

        fun requestRemoteDrain(project: Project, filePath: String? = null, reason: String = "event") {
            val manager = filePath?.let { managerForFile(project, it) } ?: instances[project]
            manager?.requestRemoteDrain(filePath, reason)
        }

        fun requestUrgentRemoteDrain(project: Project, filePath: String, reason: String) {
            managerForFile(project, filePath)?.requestUrgentRemoteDrain(filePath, reason)
        }

        /**
         * `#jetbrainsreplicaloops`: run the controller-licensed in-place
         * visible roll-forward on the document's serialized worker and return
         * only after the editor has decided it. Scheduling alone is not an
         * acknowledgement: a retryable decline returns [VisibleRollForwardResult.Deferred]
         * so the controller refunds this bounded attempt.
         */
        internal fun rollVisibleBufferForward(
            project: Project,
            filePath: String,
            expectedCanonicalHash: String,
            reason: String,
        ): VisibleRollForwardResult {
            val manager = managerForFile(project, filePath) ?: return VisibleRollForwardResult.Rejected
            if (SwingUtilities.isEventDispatchThread()) {
                manager.log.warn(
                    "[crdt-replica] visible roll-forward rejected reason=edt_cannot_wait_for_document_lane " +
                        "file=$filePath expected_hash=$expectedCanonicalHash",
                )
                return VisibleRollForwardResult.Rejected
            }
            return try {
                manager.documentWorkers.forDocument(filePath).submit<VisibleRollForwardResult> {
                    if (manager.disposed.get()) {
                        VisibleRollForwardResult.Deferred
                    } else {
                        manager.rollVisibleBufferForward(filePath, expectedCanonicalHash, reason)
                    }
                }.get(CRDT_AWAIT_PERSIST_CURRENT_TIMEOUT_MS, TimeUnit.MILLISECONDS)
            } catch (_: TimeoutException) {
                manager.log.warn(
                    "[crdt-replica] visible roll-forward deferred reason=document_lane_timeout " +
                        "file=$filePath expected_hash=$expectedCanonicalHash " +
                        "timeout_ms=$CRDT_AWAIT_PERSIST_CURRENT_TIMEOUT_MS",
                )
                VisibleRollForwardResult.Deferred
            } catch (_: RejectedExecutionException) {
                manager.log.warn(
                    "[crdt-replica] visible roll-forward rejected reason=document_lane_unavailable " +
                        "file=$filePath expected_hash=$expectedCanonicalHash",
                )
                VisibleRollForwardResult.Rejected
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
                manager.log.warn(
                    "[crdt-replica] visible roll-forward deferred reason=document_lane_interrupted " +
                        "file=$filePath expected_hash=$expectedCanonicalHash",
                )
                VisibleRollForwardResult.Deferred
            } catch (failure: RuntimeException) {
                manager.log.warn(
                    "[crdt-replica] visible roll-forward rejected reason=document_lane_failure " +
                        "file=$filePath expected_hash=$expectedCanonicalHash",
                    failure,
                )
                VisibleRollForwardResult.Rejected
            }
        }

        /**
         * #jbmanagerbyfile: the replica manager that serves [filePath] for a request that
         * arrived through [project]'s socket handler. The native socket is per IDE process,
         * so the handler's project need not be the one holding the file's replica -- with
         * two projects open, keying by the handler's project answered every
         * `persist_current` and `editor_replica_reregister` with a silent `false`
         * (2026-10-01: the retained save for agent-doc-bugs.md was refused for epochs 7-33,
         * and preflight refused every later cycle). Prefer the manager that holds the
         * file's replica, then the project's own manager, then the deepest owning project.
         */
        private fun managerForFile(project: Project, filePath: String): CrdtReplicaManager? {
            val projectManager = if (project.isDisposed) null else instances[project]
            val live = instances.values.filter { !it.disposed.get() }
            val chosen = selectReplicaManagerUtil(
                candidates = live,
                preferred = projectManager?.takeUnless { it.disposed.get() },
                holdsReplica = { it.forwarders.containsKey(filePath) },
            ) ?: managerForFilePath(filePath)
            if (chosen != null && chosen !== projectManager) {
                chosen.log.info(
                    "[crdt-replica] routed $filePath to the manager holding its replica " +
                        "(project=${chosen.project.name}, via=${project.name})",
                )
            }
            return chosen
        }

        internal fun persistCurrentVisibleRevision(
            project: Project,
            filePath: String,
            expectedContentHash: String,
            expectedContentLen: Int,
            // `#netadv5` R2: set when the result is `Deferred` because the
            // document-lane wait timed out. The submitted save is not cancelled
            // and may still land, so the receipt is never a definitive refusal.
            pendingOut: AtomicBoolean? = null,
        ): PersistCurrentResult {
            val manager = managerForFile(project, filePath) ?: run {
                com.intellij.openapi.diagnostic.Logger.getInstance(CrdtReplicaManager::class.java).warn(
                    "[crdt-replica] native persist-current rejected reason=no_replica_manager " +
                        "file=$filePath expected_hash=$expectedContentHash expected_len=$expectedContentLen",
                )
                return PersistCurrentResult.Rejected
            }
            if (SwingUtilities.isEventDispatchThread()) {
                manager.log.warn(
                    "[crdt-replica] native persist-current rejected reason=edt_cannot_wait_for_document_lane " +
                        "file=$filePath expected_hash=$expectedContentHash expected_len=$expectedContentLen",
                )
                return PersistCurrentResult.Rejected
            }
            return try {
                // Native save is an operation on the same per-document lane as
                // accepted local and remote CRDT updates. FIFO submission makes
                // the save observe every update accepted before this command.
                manager.documentWorkers.forDocument(filePath).submit<PersistCurrentResult> {
                    val result = AtomicReference(PersistCurrentResult.Rejected)
                    ApplicationManager.getApplication().invokeAndWait {
                        result.set(
                            manager.persistCurrentVisibleRevision(
                                filePath,
                                expectedContentHash,
                                expectedContentLen,
                            ),
                        )
                    }
                    result.get()
                }.get(CRDT_AWAIT_PERSIST_CURRENT_TIMEOUT_MS, TimeUnit.MILLISECONDS)
            } catch (_: TimeoutException) {
                pendingOut?.set(true)
                manager.log.warn(
                    "[crdt-replica] native persist-current deferred reason=document_lane_timeout " +
                        "file=$filePath expected_hash=$expectedContentHash expected_len=$expectedContentLen " +
                        "timeout_ms=$CRDT_AWAIT_PERSIST_CURRENT_TIMEOUT_MS",
                )
                PersistCurrentResult.Deferred
            } catch (_: RejectedExecutionException) {
                manager.log.warn(
                    "[crdt-replica] native persist-current rejected reason=document_lane_unavailable " +
                        "file=$filePath expected_hash=$expectedContentHash expected_len=$expectedContentLen",
                )
                PersistCurrentResult.Rejected
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
                manager.log.warn(
                    "[crdt-replica] native persist-current rejected reason=document_lane_interrupted " +
                        "file=$filePath expected_hash=$expectedContentHash expected_len=$expectedContentLen",
                )
                PersistCurrentResult.Rejected
            } catch (failure: RuntimeException) {
                manager.log.warn(
                    "[crdt-replica] native persist-current rejected reason=document_lane_failure " +
                        "file=$filePath expected_hash=$expectedContentHash expected_len=$expectedContentLen",
                    failure,
                )
                PersistCurrentResult.Rejected
            }
        }

        /**
         * `#ctrlkillreregister` Tier 3 — ask the controller which of this editor's
         * registrations it holds no replica for, and rebuild exactly those.
         *
         * Replaces the blind "force-refresh every open markdown document" sweep at
         * startup and after a transport recovery. The sweep was both too much and too
         * little: it drops and rebuilds healthy CRDT baselines (the lossiest thing
         * this manager can do), while still missing a registration whose document is
         * not currently open in a tab.
         *
         * `held` is deliberately EMPTY. This editor's own forwarder map is the wrong
         * evidence: after a controller kill the forwarders still look live here, and
         * passing them as held would suppress precisely the documents that need
         * repair. The controller subtracts what its process-local hub can actually
         * serve, which is the only fact that separates "registered" from "registered
         * and backed". Re-register storms are already bounded by
         * [beginProjectionRecoveryReregister]'s coalescing window.
         *
         * A null answer means the question could not be asked (old cdylib, controller
         * unreachable). Only then does this fall back to the compatibility sweep, so
         * an editor is never left stranded by the pull's own unavailability.
         */
        fun pullMissingReplicas(project: Project, reason: String) {
            val manager = instances[project] ?: return
            val root = project.basePath ?: return
            if (!manager.beginPeerReplicaPull()) {
                manager.log.debug("[crdt-replica] coalesced peer replica pull; reason=$reason")
                return
            }
            GenerationWork.executeOnPooledThread {
                if (project.isDisposed) return@executeOnPooledThread
                val pid = ProcessHandle.current().pid()
                val json = PeerReplicaPull.missingRegistrationsJson(root, pid, emptyList())
                val paths = PeerReplicaPull.rebuildPaths(json, pid)
                if (paths == null) {
                    manager.log.info(
                        "[crdt-replica] peer replica pull unavailable; reason=$reason " +
                            "recovery=controller_tier1_fan_out",
                    )
                    forceRefreshOpenDocumentReplicas(project, "$reason-pull-unavailable")
                    return@executeOnPooledThread
                }
                if (paths.isEmpty()) {
                    manager.log.info("[crdt-replica] peer replica pull found nothing to rebuild; reason=$reason")
                    return@executeOnPooledThread
                }
                manager.log.info(
                    "[crdt-replica] peer replica pull names ${paths.size} stranded registration(s); reason=$reason",
                )
                paths.forEach { filePath ->
                    forceRefreshOpenDocumentReplica(project, filePath, "$reason-peer-replica-pull")
                }
            }
        }

        /**
         * Observe every currently open markdown document without replacing a
         * healthy replica. Missing registrations retain their own bounded retry.
         */
        fun ensureOpenDocumentReplicas(project: Project, reason: String) {
            runOnEdtNonBlocking {
                if (project.isDisposed) return@runOnEdtNonBlocking
                val manager = instances[project] ?: return@runOnEdtNonBlocking
                val fileDocumentManager = FileDocumentManager.getInstance()
                EditorOpenFileSurface.snapshot(project)
                    .asSequence()
                    .filter { it.name.endsWith(".md") }
                    .forEach { file ->
                        val document = fileDocumentManager.getDocument(file) ?: return@forEach
                        manager.log.debug(
                            "[crdt-replica] ensuring open-document registration for ${file.name}; reason=$reason",
                        )
                        manager.ensureOpenDocumentReplica(
                            file.path,
                            document,
                            await = false,
                            forceRefresh = false,
                        )
                    }
            }
        }

        /**
         * Reattach every open agent-doc document and report which replicas the controller
         * accepted. Dynamic plugin load keeps editor tabs open, so
         * [ProjectManagerListener.projectOpened] is never replayed for the replacement
         * classloader and the package installer asks for this receipt afterwards.
         *
         * `#jbupgradereattach`: the report is a receipt, not a verdict on the upgrade.
         * A pending path is not evidence that the replacement failed -- it means one
         * document has not re-registered with the controller that owns ITS OWN project
         * root. That convergence is gated by facts this upgrade does not own: whether the
         * other project's controller is live, the terminal non-agent-doc refusal, and the
         * per-document register backoff that `forceRefresh = false` deliberately honors.
         * So a document can stay pending for the entire wait while the plugin bytes are
         * correct and live, and each pending path keeps its own bounded retry armed.
         * Raising here aborted `make install` after the replacement had already landed.
         */
        internal fun ensureOpenDocumentReplicasAndWait(
            project: Project,
            reason: String,
        ): NativeReloadReplicaRestartReport {
            check(!SwingUtilities.isEventDispatchThread()) {
                "open-document replica receipts must be awaited off the EDT"
            }
            val manager = instances[project]
                ?: throw IllegalStateException("CRDT replica manager was not initialized")
            val targets = mutableListOf<Triple<String, Document, String>>()
            ApplicationManager.getApplication().invokeAndWait {
                if (project.isDisposed) return@invokeAndWait
                val fileDocumentManager = FileDocumentManager.getInstance()
                EditorOpenFileSurface.snapshot(project)
                    .asSequence()
                    .filter { it.name.endsWith(".md") }
                    .forEach { file ->
                        val document = fileDocumentManager.getDocument(file) ?: return@forEach
                        val text = document.text
                        if (isAgentDocDocumentTextUtil(text)) {
                            targets.add(Triple(file.path, document, text))
                        }
                    }
            }
            val attachedPaths = linkedSetOf<String>()
            targets.forEach { (filePath, document, text) ->
                manager.log.info(
                    "[crdt-replica] awaiting dynamic-plugin-load registration for ${File(filePath).name}; reason=$reason",
                )
                val accepted = manager.ensureOpenDocumentReplica(
                        filePath,
                        document,
                        editorText = text,
                        await = true,
                        forceRefresh = false,
                    )
                if (!accepted) {
                    // The ordinary 750ms request timeout protects interactive recovery,
                    // but a large controller bootstrap can legitimately outlive it. The
                    // original task remains queued and publishes the authoritative
                    // `attached` receipt; wait for that task instead of submitting a
                    // duplicate registration or falsely failing the package upgrade.
                    val deadline = System.nanoTime() +
                        TimeUnit.MILLISECONDS.toNanos(DYNAMIC_PLUGIN_ATTACH_RECEIPT_TIMEOUT_MS)
                    while (
                        manager.forwarders[filePath]?.attached != true &&
                        System.nanoTime() < deadline
                    ) {
                        try {
                            Thread.sleep(25L)
                        } catch (_: InterruptedException) {
                            Thread.currentThread().interrupt()
                            break
                        }
                    }
                }
                if (manager.forwarders[filePath]?.attached == true) {
                    attachedPaths.add(filePath)
                }
            }
            return nativeReloadReplicaRestartReport(
                targets.map { it.first },
                attachedPaths,
                liveProjects = if (project.isDisposed) 0 else 1,
            )
        }

        fun ensureOpenDocumentReplica(project: Project, filePath: String, reason: String) {
            runOnEdtNonBlocking {
                if (project.isDisposed) return@runOnEdtNonBlocking
                val manager = instances[project] ?: return@runOnEdtNonBlocking
                val file =
                    EditorOpenFileSurface.find(project, filePath)
                        ?: return@runOnEdtNonBlocking
                val document =
                    FileDocumentManager.getInstance().getDocument(file)
                        ?: return@runOnEdtNonBlocking
                manager.log.debug(
                    "[crdt-replica] ensuring open-document registration for ${file.name}; reason=$reason",
                )
                manager.ensureOpenDocumentReplica(
                    file.path,
                    document,
                    await = false,
                    forceRefresh = false,
                )
            }
        }

        /**
         * Fence automatic re-registration and synchronously relinquish this
         * document's CRDT membership. The caller has already persisted the exact
         * visible revision; a true result means detach was completed or admitted.
         * The CLI independently waits for detached liveness before writing.
         */
        fun freezeOpenDocumentForExtract(project: Project, filePath: String): Boolean {
            if (project.isDisposed) return false
            val manager = instances[project] ?: return false
            manager.extractFrozenPaths.add(filePath)
            return try {
                manager.documentWorkers.forDocument(filePath).submit<Boolean> {
                    val forwarder = manager.forwarders.remove(filePath)
                    forwarder?.deregister()
                    forwarder == null || !forwarder.attached
                }.get(CRDT_AWAIT_ATTACH_TIMEOUT_MS, TimeUnit.MILLISECONDS)
            } catch (_: TimeoutException) {
                // The serialized detach was admitted and is still running. Keep
                // the tab read-only and the registration fence armed; the CLI
                // independently waits for liveness to disappear before writing.
                manager.log.warn(
                    "[crdt-replica] focused-extract freeze still pending for $filePath",
                )
                true
            } catch (error: Exception) {
                manager.extractFrozenPaths.remove(filePath)
                manager.log.warn("[crdt-replica] focused-extract freeze failed for $filePath", error)
                false
            }
        }

        /** Remove the registration fence and synchronously attach the reloaded
         * editor document to current controller authority. */
        fun resumeOpenDocumentAfterExtract(project: Project, filePath: String): Boolean {
            if (project.isDisposed) return false
            val manager = instances[project] ?: return false
            manager.extractFrozenPaths.remove(filePath)
            val documentRef = AtomicReference<Document?>()
            val capture = {
                val file = LocalFileSystem.getInstance().findFileByPath(filePath)
                documentRef.set(file?.let { FileDocumentManager.getInstance().getDocument(it) })
            }
            if (SwingUtilities.isEventDispatchThread()) capture()
            else ApplicationManager.getApplication().invokeAndWait { capture() }
            val document = documentRef.get() ?: return false
            val attached = manager.ensureOpenDocumentReplica(
                filePath,
                document,
                await = true,
                forceRefresh = true,
                requireFreshRegistration = true,
            )
            if (attached) return true

            // The ordinary editor receipt wait is intentionally short (750 ms),
            // while a controller bootstrap for a large session document routinely
            // takes longer. The attach was already admitted to this document's
            // serialized worker, so treating that bounded wait as a refusal makes
            // PatchWatcher re-arm the freeze while the same attach later succeeds.
            // Wait for the admitted task's authoritative outcome before deciding
            // whether the tab must remain frozen.
            val deadline = System.nanoTime() +
                TimeUnit.MILLISECONDS.toNanos(DYNAMIC_PLUGIN_ATTACH_RECEIPT_TIMEOUT_MS)
            while (
                manager.inFlightAttaches[filePath]?.get()?.let { it > 0 } == true &&
                System.nanoTime() < deadline
            ) {
                if (manager.forwarders[filePath]?.attached == true) return true
                try {
                    Thread.sleep(25L)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    break
                }
            }
            return manager.forwarders[filePath]?.attached == true
        }

        fun rebindOpenDocumentPath(
            project: Project,
            oldPath: String,
            newPath: String,
        ): Boolean {
            if (project.isDisposed) return false
            val manager = instances[project] ?: return false
            val documentRef = AtomicReference<Document?>()
            val textRef = AtomicReference<String?>()
            val capture = {
                val file =
                    EditorOpenFileSurface.find(project, newPath)
                        ?: LocalFileSystem.getInstance().findFileByPath(newPath)
                val document = file?.let { FileDocumentManager.getInstance().getDocument(it) }
                documentRef.set(document)
                textRef.set(document?.text)
            }
            if (SwingUtilities.isEventDispatchThread()) {
                capture()
            } else {
                ApplicationManager.getApplication().invokeAndWait { capture() }
            }
            val document = documentRef.get() ?: return false
            val editorText = textRef.get() ?: return false
            return manager.rebindOpenDocumentPath(oldPath, newPath, document, editorText)
        }

        fun forceRefreshOpenDocumentReplicas(project: Project, reason: String) {
            runOnEdtNonBlocking {
                if (project.isDisposed) return@runOnEdtNonBlocking
                val manager = instances[project] ?: return@runOnEdtNonBlocking
                val fileDocumentManager = FileDocumentManager.getInstance()
                val openDocuments =
                    EditorOpenFileSurface.snapshot(project)
                        .asSequence()
                        .filter { it.name.endsWith(".md") }
                        .mapNotNull { file ->
                            fileDocumentManager.getDocument(file)?.let { document ->
                                Triple(file.path, file.name, document)
                            }
                        }
                        .toList()
                GenerationWork.executeOnPooledThread {
                    if (project.isDisposed) return@executeOnPooledThread
                    openDocuments.forEach { (filePath, fileName, document) ->
                        manager.log.info("[crdt-replica] forcing open-document re-register for $fileName reason=$reason")
                        manager.ensureOpenDocumentReplica(
                            filePath,
                            document,
                            await = false,
                            forceRefresh = true,
                        )
                    }
                }
            }
        }

        /**
         * Apply an agent-authored mutation to the Document. `#agentpatchlineage`:
         * when [patchId] and [postText] identify the patch, later operator splices
         * record it as their base lineage; an unidentified agent mutation clears
         * the lineage, so splices typed after it can only be held, never rebased.
         */
        fun <T> withAgentAppliedEditorMutation(
            filePath: String,
            patchId: String? = null,
            postText: String? = null,
            block: () -> T,
        ): T {
            advanceNonOperatorMutationEpoch(filePath)
            applyingAgentMutations.add(filePath)
            return try {
                block()
            } finally {
                applyingAgentMutations.remove(filePath)
                if (patchId != null && postText != null) {
                    agentMutationLineages[filePath] =
                        AgentMutationLineage(patchId, agentLineageTextHashUtil(postText), postText.length)
                } else {
                    agentMutationLineages.remove(filePath)
                }
            }
        }

        /**
         * Close the Rust-owned operator-op epoch before an editor projection is
         * handed to the EDT. The native generation proxy deliberately rejects
         * calls from the event-dispatch thread, so this durable transition and
         * the local editor mutation are a two-stage handoff.
         *
         * This operation is idempotent. Returning false keeps the projection
         * retained for retry instead of applying text without its causal fence.
         */
        fun prepareNonOperatorEditorMutationOnWorker(filePath: String): Boolean {
            check(!javax.swing.SwingUtilities.isEventDispatchThread()) {
                "native op-capture fencing must complete before dispatching an editor mutation to the EDT"
            }
            val lib = AgentDocLib.get() ?: return true
            return lib.agent_doc_clear_editor_op_epoch(filePath) == 1
        }

        fun forceRefreshOpenDocumentReplica(project: Project, filePath: String, reason: String) {
            runOnEdtNonBlocking {
                if (project.isDisposed) return@runOnEdtNonBlocking
                val manager = instances[project] ?: return@runOnEdtNonBlocking
                val file =
                    LocalFileSystem.getInstance().findFileByPath(filePath)
                        ?: return@runOnEdtNonBlocking
                val document =
                    FileDocumentManager.getInstance().getDocument(file)
                        ?: return@runOnEdtNonBlocking
                val resolvedFilePath = file.path
                val fileName = file.name
                GenerationWork.executeOnPooledThread {
                    if (project.isDisposed) return@executeOnPooledThread
                    if (!manager.beginProjectionRecoveryReregister(resolvedFilePath)) {
                        manager.log.info(
                            "[crdt-replica] coalesced projection-recovery re-register for $fileName reason=$reason",
                        )
                        manager.requestUrgentRemoteDrain(
                            resolvedFilePath,
                            "projection-recovery-reregister-coalesced",
                        )
                        return@executeOnPooledThread
                    }
                    manager.log.info(
                        "[crdt-replica] forcing projection-recovery re-register for $fileName reason=$reason",
                    )
                    manager.ensureOpenDocumentReplica(
                        resolvedFilePath,
                        document,
                        await = false,
                        forceRefresh = true,
                    )
                }
            }
        }

        /**
         * Re-register one editor-owned replica and return only after the native
         * controller accepted the replacement member.
         *
         * The typed `editor_replica_reregister` IPC uses its reply as a recovery
         * receipt. The ordinary refresh entrypoint above intentionally remains
         * asynchronous for controller wakeups and native-generation handoff, but
         * returning from this method before [ensureOpenDocumentReplica] completed
         * would let the controller spend its bounded observation window against
         * work that had only been queued.
         */
        fun refreshOpenDocumentReplicaForRecoveryAndWait(
            project: Project,
            filePath: String,
            reason: String,
            // `#netadv5` R2: set when `false` means "slow, still trying" (attach
            // still running past the bounded wait, or a re-register already in
            // flight) rather than "this editor cannot attach".
            pendingOut: AtomicBoolean? = null,
        ): Boolean {
            var captured: Triple<CrdtReplicaManager, String, Document>? = null
            var captureMiss: String? = null
            val captureOnEdt = {
                val disposed = project.isDisposed
                val manager = if (disposed) null else managerForFile(project, filePath)
                val file = if (disposed) null else LocalFileSystem.getInstance().findFileByPath(filePath)
                val document = file?.let { FileDocumentManager.getInstance().getDocument(it) }
                captureMiss = replicaRecoveryCaptureMissReasonUtil(
                    projectDisposed = disposed,
                    managerPresent = manager != null,
                    filePresent = file != null,
                    documentPresent = document != null,
                )
                if (manager != null && file != null && document != null) {
                    captured = Triple(manager, file.path, document)
                }
            }

            try {
                // `replicastrandreload`: the typed `editor_replica_reregister` IPC
                // handler waits here. A non-modal wait parked every handler behind an
                // open modal dialog until the native listener's handler cap reset all
                // new connections; this capture only reads editor state.
                readOnlyEditorSnapshotOnEdt(captureOnEdt)
            } catch (e: Exception) {
                instances[project]?.log?.warn(
                    "[crdt-replica] recovery re-register could not capture editor state for $filePath reason=$reason",
                    e,
                )
                return false
            }

            val (manager, resolvedFilePath, document) = captured ?: run {
                val cause = captureMiss ?: "capture_not_run"
                val deferred = replicaRecoveryCaptureMissIsDeferredUtil(cause)
                if (deferred) pendingOut?.set(true)
                // #jbrejectlog: with no manager there is no manager log, so this
                // miss used to return a bare rejected receipt and log nothing.
                // GH #297: manager absence during a native generation handoff is
                // retryable and must not manufacture a not-serving proof.
                val receipt = if (deferred) "deferred" else "not_attached"
                val disposition = if (deferred) "deferred" else "rejected"
                com.intellij.openapi.diagnostic.Logger.getInstance(CrdtReplicaManager::class.java).warn(
                    "[crdt-replica] recovery re-register $disposition for $filePath reason=$reason " +
                        "cause=$cause receipt=$receipt",
                )
                return false
            }
            val fileName = File(resolvedFilePath).name
            if (!manager.beginProjectionRecoveryReregister(resolvedFilePath)) {
                manager.log.info(
                    "[crdt-replica] coalesced projection-recovery re-register for $fileName reason=$reason receipt=deferred",
                )
                pendingOut?.set(true)
                return false
            }
            manager.log.info(
                "[crdt-replica] forcing projection-recovery re-register for $fileName reason=$reason receipt=awaiting_attach",
            )
            val attached = manager.ensureOpenDocumentReplica(
                resolvedFilePath,
                document,
                await = true,
                forceRefresh = true,
                requireFreshRegistration = true,
                onAwaitTimeout = { pendingOut?.set(true) },
            )
            if (!attached) {
                // The controller owns a bounded retry loop. A failed attempt must
                // release the editor-side cooldown so the next controller attempt
                // can perform work instead of receiving a coalesced false negative.
                manager.projectionRecoveryReregisterStartedAtMs.remove(resolvedFilePath)
                manager.log.warn(
                    "[crdt-replica] projection-recovery re-register failed for $fileName reason=$reason receipt=not_attached",
                )
            }
            return attached
        }

        private fun runOnEdtNonBlocking(block: () -> Unit) {
            if (javax.swing.SwingUtilities.isEventDispatchThread()) {
                block()
            } else {
                GenerationWork.invokeLater(block)
            }
        }

        fun ensureReplicaForOpenDocument(
            filePath: String,
            document: Document,
            editorText: String? = null,
            await: Boolean = false,
            forceRefresh: Boolean = false,
            joinInFlightAfterUiBudget: Boolean = false,
        ): Boolean {
            val manager = managerForFilePath(filePath)
                ?: return false
            return manager.ensureOpenDocumentReplica(
                filePath,
                document,
                editorText,
                await,
                forceRefresh,
                joinInFlightAfterUiBudget = joinInFlightAfterUiBudget,
            )
        }

        /**
         * Project-aware attach used by operator actions after a native-generation
         * handoff. Reload temporarily removes every manager; once the handoff is
         * complete it is safe to recreate the current project's manager instead
         * of misreporting that the open editor has no owning controller.
         */
        fun ensureReplicaForOpenDocument(
            project: Project,
            filePath: String,
            document: Document,
            editorText: String? = null,
            await: Boolean = false,
            forceRefresh: Boolean = false,
            joinInFlightAfterUiBudget: Boolean = false,
        ): Boolean {
            if (project.isDisposed) return false
            val manager = managerForFilePath(filePath)
                ?: getInstance(project).takeIf { it.ownsFilePath(filePath) }
                ?: return false
            return manager.ensureOpenDocumentReplica(
                filePath,
                document,
                editorText,
                await,
                forceRefresh,
                joinInFlightAfterUiBudget = joinInFlightAfterUiBudget,
            )
        }

        fun publishClosingDocumentCut(filePath: String, document: Document): Boolean {
            // GH #298: a path outside every open project cannot have acquired a
            // project-owned replica. Its absent final cut is therefore a successful
            // no-op, not a reason for TypingTracker to retain imaginary authority.
            val manager = managerForFilePath(filePath) ?: return true
            return manager.publishClosingDocumentCut(filePath, document)
        }

        fun isApplyingRemote(filePath: String): Boolean =
            instances.values.any { it.applyingRemote.contains(filePath) }

        private fun isReloadingFileContent(filePath: String): Boolean {
            val nowMs = System.currentTimeMillis()
            var reloading = false
            for (instance in instances.values) {
                val startedAtMs = instance.fileContentReloadingPaths[filePath] ?: continue
                if (fileContentReloadInProgressUtil(startedAtMs, nowMs, FILE_CONTENT_RELOAD_BOUND_MS)) {
                    reloading = true
                } else {
                    // A reload that never posted its completion callback. Drop the
                    // marker so operator classification recovers, and say so once.
                    instance.fileContentReloadingPaths.remove(filePath)
                    instance.log.warn(
                        "[crdt-replica] file-content reload marker for $filePath expired after " +
                            "${nowMs - startedAtMs}ms without fileContentReloaded; " +
                            "restoring operator edit classification (#opcapturedormant)",
                    )
                }
            }
            return reloading
        }

        /**
         * #ensurereregister: true when some open project already holds a CRDT
         * replica (forwarder) for [filePath].
         *
         * This guard prevents needless endpoint replacement while a live
         * consumer is already projecting the controller bootstrap. When there
         * is no forwarder, registration reconstructs that downstream consumer
         * without promoting its editor buffer to whole-document authority.
         */
        fun hasOpenDocumentReplica(filePath: String): Boolean =
            instances.values.any { it.forwarders.containsKey(filePath) }

        /**
         * Why the most recent replica attach for [filePath] was refused, or `null`
         * when the last attempt succeeded or none has run (`#replicarefusalreason`).
         *
         * Operator-facing commands gate on `ensureReplicaForOpenDocument` returning
         * false. Reporting only that fact sends the operator to the controller,
         * which is typically healthy — the actual cause lives here.
         */
        fun lastAttachFailureReason(filePath: String): String? =
            instances.values.firstNotNullOfOrNull { it.attachFailureReasons[filePath] }

        /**
         * A one-line operator remedy for [reason], or `null` when there is no
         * specific advice beyond the reason itself.
         *
         * `detached_authority` on a *registration* means the controller saw no
         * live editor PID for the request. Registration is what establishes editor
         * authority, so the controller does not refuse it for lacking authority —
         * it refuses when the request carries no live PID, which is what a plugin
         * generation loaded before that field existed sends. The IDE keeps the
         * generation it started with, so the installed jar can read current on disk
         * while the loaded one is not: only an IDE restart replaces it. This is the
         * same conclusion the controller reaches in its refusal-storm advisory.
         */
        fun attachFailureRemedy(reason: String): String? = when {
            reason.contains("detached_authority") ->
                "Restart the IDE. The controller saw no live editor PID on the registration, which is " +
                    "what a plugin generation loaded before the current install sends. Reloading the " +
                    "native library or recycling the controller cannot replace a loaded plugin generation."
            reason.contains("socket_unavailable") ->
                "No project controller is listening for that document's project root; start or recycle it."
            reason.contains("not_agent_doc_document") ->
                "That file is not an agent-doc session document: it needs agent-doc frontmatter " +
                    "(agent_doc_* fields) or a [documents] include match in .agent-doc/config.toml; " +
                    "<!-- agent: markers in the body do not opt it in."
            reason.contains("retained-reseed-missing-settled-shadow") ->
                "The restarted editor has no settled ancestor from which it can safely seed the retained " +
                    "controller projection. Copy any unsaved text, close this editor tab, run `agent-doc repair " +
                    "<file>` while it is detached, and reopen it; restarting the editor again cannot create that ancestor."
            reason.contains("ambiguous-retained-projection") ||
                reason.contains("ambiguous-reregister-projection") ->
                "The editor buffer and controller canonical have diverged from their last settled ancestor. " +
                    "Copy any unsaved text, close this editor tab, run `agent-doc repair <file>` while it is detached, " +
                    "and reopen it."
            reason.contains(ATTACH_TIMEOUT_PENDING_REASON) ->
                "Registration is still running; wait for the next editor status update before retrying."
            reason.contains("native-ffi-unavailable") ->
                "Inspect About Agent Doc or the IDE log for the executable and library that failed to load. " +
                    "Fix or remove that incompatible install so PATH resolves to the intended agent-doc; the native " +
                    "loader retries automatically. `agent-doc admin reload-lib` cannot reach this editor until FFI loads."
            reason.contains("native-handoff-timeout") ->
                "The native-generation handoff did not finish within the editor action budget. Wait for reload to " +
                    "settle, then run `agent-doc admin reload-lib` once before retrying."
            reason.contains("attach-exception") || reason.contains("attach-worker-failed") ->
                "Inspect the IDE log and the `editor_surface_event` attach-refused entry in `.agent-doc/logs/ops.log`, " +
                    "then repair the named cause before retrying."
            reason.contains("unknown-attach-refusal") || reason.contains("controller-register") ->
                "Run `agent-doc admin inspect <file> --json` and compare editor_replica.live_editors with live_replicas."
            else -> null
        }

        fun isApplyingNonOperatorMutation(filePath: String): Boolean =
            applyingAgentMutations.contains(filePath) ||
                isApplyingRemote(filePath) ||
                isReloadingFileContent(filePath)

        /**
         * The live op-capture epoch generation for [filePath], or `-1` when none.
         *
         * `#opcaptureliveread`: a captured operator burst is replayable only while
         * its path is still at the epoch it was captured in — every remote/agent
         * projection closes the epoch first (`agent_doc_clear_editor_op_epoch`). The
         * op-capture proof receipt states this generation so a burst that was
         * recorded against a retired epoch is readable in `ops.log` rather than
         * inferred from the absence of a refusal.
         */
        fun liveOpCaptureEpochGeneration(filePath: String): Long =
            managerForFilePath(filePath)?.remoteEditorEffectGeneration(filePath) ?: -1L

        fun isOperatorDocumentEvent(filePath: String, event: DocumentEvent): Boolean =
            isOperatorDocumentEventUtil(
                nonOperatorMutation = isApplyingNonOperatorMutation(filePath),
                wholeTextReplaced = event.isWholeTextReplaced,
                documentUnsaved =
                    FileDocumentManager.getInstance().isDocumentUnsaved(event.document),
            )

        private fun managerForFilePath(filePath: String): CrdtReplicaManager? =
            instances.values
                .filter { it.ownsFilePath(filePath) }
                .maxWithOrNull(
                    compareBy<CrdtReplicaManager> { it.project.basePath?.length ?: 0 }
                        .thenBy { it.project.basePath.orEmpty() },
                )

        private fun nonOperatorMutationEpoch(filePath: String): Long =
            nonOperatorMutationEpochs[filePath]?.get() ?: 0L

        private fun advanceNonOperatorMutationEpoch(filePath: String): Long {
            return nonOperatorMutationEpochs
                .computeIfAbsent(filePath) { AtomicLong(0L) }
                .incrementAndGet()
        }
    }

    /** Last refusal reason per document path; cleared on a successful register. */
    private val attachFailureReasons = java.util.concurrent.ConcurrentHashMap<String, String>()

    /**
     * Last operator-facing hold reason surfaced in the current refusal episode.
     *
     * An operator-evidence pause deliberately clears the retry projection, so a later explicit
     * recovery attempt starts again at failure count one. Keep notification memory separate from
     * that retry state; success, tab close, or terminal reclassification clears the episode.
     */
    private val surfacedAttachFailureReasons = java.util.concurrent.ConcurrentHashMap<String, String>()

    /**
     * GH #276: open-document attaches submitted to a document worker and not yet
     * finished, per path. While one is queued or running -- typically an awaited attach
     * that outlived its bounded wait, or a register retry's attach -- the document's
     * registration is still converging rather than failed.
     */
    private val inFlightAttaches = java.util.concurrent.ConcurrentHashMap<String, AtomicInteger>()

    /** GH #276: whether [filePath] holds an attached replica right now. */
    internal fun nativeReloadReplicaAttached(filePath: String): Boolean =
        forwarders[filePath]?.attached == true

    /**
     * GH #276: whether [filePath]'s registration is still converging -- an awaited attach
     * that outlived its wait is still running, or a register retry is armed. A path for
     * which neither holds has nothing left that could attach it.
     */
    internal fun nativeReloadRegistrationConverging(filePath: String): Boolean {
        if (disposed.get() || PluginGeneration.retired) return false
        if ((inFlightAttaches[filePath]?.get() ?: 0) > 0) return true
        return registerRetryTasks[filePath]?.isDone == false
    }

    private fun nativeReloadRegistrationState(filePath: String): NativeReloadRegistrationState =
        nativeReloadRegistrationStateUtil(
            attached = forwarders[filePath]?.attached == true,
            retryEligible =
                !disposed.get() &&
                    !PluginGeneration.retired &&
                    !extractFrozenPaths.contains(filePath) &&
                    !retainedProjectionHoldPaths.contains(filePath) &&
                    attachFailureReasons[filePath] != "not_agent_doc_document",
            attachInFlight = (inFlightAttaches[filePath]?.get() ?: 0) > 0,
            retryScheduled = registerRetryTasks[filePath]?.isDone == false,
        )

    private fun ownsFilePath(filePath: String): Boolean {
        val base = project.basePath ?: return false
        return try {
            File(filePath).absoluteFile.toPath().startsWith(File(base).absoluteFile.toPath())
        } catch (_: Exception) {
            false
        }
    }
}

private const val MARKDOWN_STICKY_LANGUAGE_ID = "Markdown"
private val stickyCheckedPaths = ConcurrentHashMap.newKeySet<String>()
private val markdownStickyOwned = AtomicBoolean(false)

/**
 * A huge agent-doc markdown file makes IntelliJ's sticky-lines pass walk every
 * header in the PSI tree while holding the read lock, so typing cannot take the
 * write lock. Markdown sticky lines are a display aid; turn them off once.
 * The running IDE build is newer than this module's compile SDK, so the switch
 * is invoked reflectively and is a no-op where the platform does not have it.
 */
/**
 * A large agent-doc Markdown buffer's lexer has no restartable initial state, so
 * [com.intellij.openapi.editor.Document.replaceString] relexes the whole file on
 * the UI thread. An empty highlighter keeps the mutation proportional to the edit.
 * Highlighting stays off for that editor; restoring the lexer would relex again.
 */
internal fun shouldInstallCheapHighlighterForLargeMarkdownUtil(
    chars: Int,
    markdownFile: Boolean,
    agentDocDocument: Boolean,
    highlighterIsMarkdownLexer: Boolean,
): Boolean =
    markdownFile &&
        agentDocDocument &&
        chars >= LARGE_EDITOR_VIEW_CHARS &&
        highlighterIsMarkdownLexer

internal fun installCheapHighlighterForLargeRemoteApply(project: Project, document: Document) {
    try {
        val file = FileDocumentManager.getInstance().getFile(document) ?: return
        if (!file.name.endsWith(".md")) return
        if (document.textLength < LARGE_EDITOR_VIEW_CHARS) return
        val editors = EditorFactory.getInstance().getEditors(document, project)
        if (editors.isEmpty()) return
        val scheme = EditorColorsManager.getInstance().globalScheme
        var agentDoc: Boolean? = null
        for (editor in editors) {
            val editorEx = editor as? EditorEx ?: continue
            val highlighter = editorEx.highlighter
            val markdownLexer = highlighter is LexerEditorHighlighter &&
                highlighter.syntaxHighlighter?.javaClass?.name?.contains("Markdown") == true
            if (agentDoc == null && markdownLexer) {
                agentDoc = isAgentDocDocumentTextUtil(document.immutableCharSequence)
            }
            if (!shouldInstallCheapHighlighterForLargeMarkdownUtil(
                    document.textLength,
                    markdownFile = true,
                    agentDocDocument = agentDoc == true,
                    highlighterIsMarkdownLexer = markdownLexer,
                )
            ) {
                continue
            }
            editorEx.highlighter = EmptyEditorHighlighter(scheme, HighlighterColors.TEXT)
            com.intellij.openapi.diagnostic.Logger.getInstance(CrdtReplicaManager::class.java).warn(
                "[crdt-perf] remote-apply-highlighter file=${file.name} replaced=${highlighter.javaClass.simpleName} " +
                    "with=EmptyEditorHighlighter chars=${document.textLength} " +
                    "reason=markdown lexer relexes the whole buffer on the UI thread",
            )
        }
    } catch (error: RuntimeException) {
        if (error.javaClass.name.endsWith("ProcessCanceledException")) throw error
    }
}

internal fun shouldSuppressMarkdownStickyLinesUtil(
    chars: Int,
    markdownFile: Boolean,
    agentDocDocument: Boolean,
    alreadyDisabled: Boolean,
): Boolean =
    markdownFile &&
        agentDocDocument &&
        chars >= LARGE_EDITOR_VIEW_CHARS &&
        !alreadyDisabled

internal fun suppressStickyLinesForLargeMarkdown(file: VirtualFile) {
    try {
        if (markdownStickyOwned.get()) return
        if (!file.name.endsWith(".md")) return
        val document = FileDocumentManager.getInstance().getCachedDocument(file)
            ?: FileDocumentManager.getInstance().getDocument(file)
            ?: return
        if (document.textLength < LARGE_EDITOR_VIEW_CHARS) return
        if (!stickyCheckedPaths.add(file.path)) return
        val agentDoc = isAgentDocDocumentTextUtil(document.immutableCharSequence)
        val alreadyDisabled = markdownStickyLinesAlreadyDisabled()
        if (!shouldSuppressMarkdownStickyLinesUtil(
                document.textLength,
                markdownFile = true,
                agentDocDocument = agentDoc,
                alreadyDisabled = alreadyDisabled,
            )
        ) {
            return
        }
        if (setMarkdownStickyLinesShown(false)) {
            markdownStickyOwned.set(true)
            com.intellij.openapi.diagnostic.Logger.getInstance(CrdtReplicaManager::class.java).warn(
                "[crdt-perf] disabled Markdown sticky lines while ${file.name} is ${document.textLength} chars; " +
                    "the sticky-lines pass walks the whole PSI tree under the read lock",
            )
        }
    } catch (error: RuntimeException) {
        if (error.javaClass.name.endsWith("ProcessCanceledException")) throw error
    }
}

private fun markdownStickyLinesAlreadyDisabled(): Boolean {
    return try {
        val settings = editorSettingsExternalizable() ?: return false
        val getter = settings.javaClass.methods.firstOrNull {
            it.name == "getDisabledStickyLines" && it.parameterCount == 0
        } ?: return false
        val disabled = getter.invoke(settings) as? Iterable<*> ?: return false
        disabled.any { it?.toString().equals(MARKDOWN_STICKY_LANGUAGE_ID, ignoreCase = true) }
    } catch (_: Throwable) {
        false
    }
}

private fun setMarkdownStickyLinesShown(shown: Boolean): Boolean {
    return try {
        val settings = editorSettingsExternalizable() ?: return false
        val setter = settings.javaClass.methods.firstOrNull { method ->
            method.name == "setStickyLinesShownFor" &&
                method.parameterCount == 2 &&
                method.parameterTypes[0] == String::class.java
        } ?: return false
        setter.invoke(settings, MARKDOWN_STICKY_LANGUAGE_ID, shown) == true
    } catch (_: Throwable) {
        false
    }
}

private fun editorSettingsExternalizable(): Any? {
    return try {
        val cls = Class.forName("com.intellij.openapi.editor.ex.EditorSettingsExternalizable")
        cls.getMethod("getInstance").invoke(null)
    } catch (_: Throwable) {
        null
    }
}

/**
 * Whether [text] is an agent-doc session document.
 *
 * Mirrors the controller's `is_agent_doc_document`: a session document carries
 * `agent_doc_*` frontmatter or an `<!-- agent:` component marker. A README,
 * CONTRIBUTING, plan note, or draft has neither, never attaches an editor
 * authority, and is refused terminally — so registering one is work that cannot
 * succeed. Kept as a plain content test, deliberately identical to the
 * controller's, so the two ends cannot disagree about what a session document is.
 */
internal fun isAgentDocDocumentTextUtil(text: CharSequence): Boolean =
    text.contains("agent_doc_session") ||
        text.contains("agent_doc_format") ||
        text.contains("agent_doc_write") ||
        text.contains("<!-- agent:")

/**
 * Whether a non-operator Document mutation may (re)register a replica
 * (`liveeditorwatcher`). Refreshing an attached replica is always allowed; adopting
 * an unattached document requires that an editor surface currently shows it.
 */
internal fun nonOperatorEditorEventMayAdoptUtil(
    hasAttachedForwarder: Boolean,
    shownOnEditorSurface: Boolean,
): Boolean = hasAttachedForwarder || shownOnEditorSurface

/**
 * Project-internal `.agent-doc/` paths are state/artifacts, never user documents.
 * Neither are installed harness skill copies (`#strayskillroot`): their runbooks
 * carry `<!-- agent:` markers as documentation, and registering one lazily
 * launched a controller for the skill folder.
 */
internal fun isAgentDocUserDocumentPathUtil(filePath: String): Boolean =
    try {
        File(filePath).toPath().normalize().none { component -> component.toString() == ".agent-doc" } &&
            !ProjectRoots.isWithinHarnessSkillInstallDir(File(filePath))
    } catch (_: Exception) {
        false
    }

/** Whether a closing editor has a replica-backed final cut that must settle. */
internal fun closingDocumentCutRequiresReplicaUtil(
    closingText: CharSequence,
    hasAttachedForwarder: Boolean,
): Boolean = hasAttachedForwarder || isAgentDocDocumentTextUtil(closingText)

/**
 * Whether close settlement must read the current editor buffer.
 *
 * An attached replica always needs its exact final cut. Without one, a path already
 * classified terminally as plain markdown never acquired editor authority, so close
 * can succeed without contending for an IntelliJ read permit (GH #298).
 */
internal fun closingDocumentCutRequiresTextUtil(
    hasAttachedForwarder: Boolean,
    knownNotAgentDocDocument: Boolean,
): Boolean = hasAttachedForwarder || !knownNotAgentDocDocument

/**
 * A projection hold refused the candidate replica before it acquired editor
 * authority. An explicit tab close therefore releases liveness without trying
 * to publish the same ambiguous buffer that caused the refusal.
 */
internal fun closingDocumentHoldRequiresPublicationUtil(
    hasAttachedForwarder: Boolean,
    operatorEvidenceHoldActive: Boolean,
): Boolean = hasAttachedForwarder || !operatorEvidenceHoldActive

/**
 * Registration direction when an IDE buffer meets a controller projection.
 *
 * `#idebufferauthority`: [bufferText] is what the operator can currently see and
 * is authoritative whenever it can be read. The controller copy is a projection,
 * not a competing whole-document authority. Shadows, containment, disk
 * equality, and restart history may diagnose the mismatch; none licenses
 * replacing a differing readable IDE buffer. The controller's op record of its
 * own binary-authored writes is the exception (`#acceptedwriterollforward`):
 * when it names the buffer (or its shadow) as a stale copy of writes the binary
 * already accepted, those writes roll forward onto the buffer.
 */
internal enum class RetainedRegistrationProjectionAction {
    ApplyCanonical,
    PublishOperatorBuffer,
    HoldOperatorBuffer,
    DeferCanonicalProjection,
    /**
     * `#acceptedwriterollforward`: the operator typed past a settled shadow the
     * controller's op record attributes, and the clean merge from that shadow
     * keeps both the operator's edits and the binary's accepted writes. Without
     * that proof the execution adapter maps it to [AdoptOperatorBuffer].
     */
    MergeForward,
    /**
     * `#idebufferauthority`: publish the exact readable IDE buffer through the
     * replacement endpoint. No shadow, attribution, or disk proof is required.
     */
    AdoptOperatorBuffer,
}

/**
 * `#resumefrontierlostonfailedattach`: release a registration's retained native
 * resume state, called only once that registration has committed (its endpoint
 * owns the forwarder slot and its projection finalized). A canonical bootstrap
 * supersedes any retained frontier for the path; otherwise only the exact state
 * this registration consumed is released, so a newer capture survives. An
 * attempt that held, raced the operator, or failed promotion keeps the state, so
 * the next registration can still prove `canonical_covers_retained_frontier`.
 */
internal fun <V : Any> releaseRetainedResumeStateOnCommitUtil(
    states: java.util.concurrent.ConcurrentMap<String, V>,
    filePath: String,
    bootstrapFromControllerCanonical: Boolean,
    retainedResumeState: V?,
) {
    if (bootstrapFromControllerCanonical) {
        states.remove(filePath)
    } else if (retainedResumeState != null) {
        states.remove(filePath, retainedResumeState)
    }
}

/**
 * Name the causal proof missing from a retained-registration hold.
 *
 * A full editor restart intentionally loses the JVM-local settled shadow. The
 * fresh controller reseed path must not dereference that absent shadow while
 * formatting diagnostics (which previously threw after registration and left
 * a transient member behind), and it deserves a different remedy from an
 * ordinary three-generation conflict.
 */
internal fun retainedRegistrationHoldReasonUtil(
    retainedReplicaReseedPending: Boolean,
    publishedShadow: String?,
): String =
    if (retainedReplicaReseedPending && publishedShadow == null) {
        "retained-reseed-missing-settled-shadow"
    } else {
        "ambiguous-retained-projection"
    }

internal fun retainedRegistrationProjectionActionForAttachUtil(
    deferCanonicalProjectionForPendingLocal: Boolean,
    canonicalProjectionRetained: Boolean,
    retainedReplicaReseedPending: Boolean = false,
    canonicalCoversRetainedFrontier: Boolean? = null,
    publishedShadow: String?,
    bufferText: String?,
    canonicalText: String?,
    canonicalContainsOperatorEdits: Boolean? = null,
    cleanMergeAvailable: Boolean? = null,
): RetainedRegistrationProjectionAction =
    if (deferCanonicalProjectionForPendingLocal) {
        RetainedRegistrationProjectionAction.DeferCanonicalProjection
    } else if (bufferText != null && canonicalText != bufferText) {
        RetainedRegistrationProjectionAction.AdoptOperatorBuffer
    } else {
        RetainedRegistrationProjectionAction.ApplyCanonical
    }

/**
 * Frozen decision floor for older native libraries. Keep the same IDE-authority
 * invariant as the native derivation.
 */
internal fun retainedRegistrationProjectionActionUtil(
    canonicalCoversRetainedFrontier: Boolean? = null,
    publishedShadow: String?,
    bufferText: String?,
    canonicalText: String?,
    canonicalContainsOperatorEdits: Boolean? = null,
    cleanMergeAvailable: Boolean? = null,
): RetainedRegistrationProjectionAction =
    when {
        bufferText != null && canonicalText != bufferText ->
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer
        else -> RetainedRegistrationProjectionAction.ApplyCanonical
    }

internal fun retainedProjectionHoldNeedsOperatorSurfaceUtil(reason: String): Boolean =
    reason.contains("retained-reseed-missing-settled-shadow") ||
        reason.contains("ambiguous-retained-projection") ||
        reason.contains("ambiguous-reregister-projection")

internal fun retainedProjectionHoldMessageUtil(fileName: String, reason: String, remedy: String?): String =
    buildString {
        append("Agent Doc could not attach the open editor replica for $fileName. Cause: $reason.")
        if (remedy != null) append(" $remedy")
        append(" The editor buffer and disk were left unchanged.")
    }

internal fun attachFailureStatusToken(reason: String): String =
    reason
        .substringBefore(':')
        .lowercase()
        .replace(Regex("[^a-z0-9_-]+"), "_")
        .trim('_')
        .ifEmpty { "unknown" }

private val BINARY_OWNED_BOUNDARY_LINE =
    Regex("""(?m)^[ \t]*<!-- agent:boundary:[a-z0-9][a-z0-9:-]* -->[ \t]*(?:\r?\n|$)""")
private val BINARY_OWNED_HEAD_SUFFIX = Regex("""(?m)^(#{1,6} .*?) \(HEAD\)[ \t]*$""")

/**
 * `#ambiguousholdforever2`: [text] with the markers agent-doc alone writes removed: boundary
 * marker lines and the transient ` (HEAD)` heading suffix. Their placement differs between a
 * controller disk projection and canonical without any operator having typed, so they are never
 * operator edits for a containment proof.
 *
 * GH #326 phase 5c: frozen floor. Native `registration_operator_text` applies this rule now; this
 * copy shapes the proof only for a library that does not advertise the `registration` input. Never
 * change it; change the native rule and `registration_splice_shaping.json` instead.
 */
internal fun withoutBinaryOwnedMarkersUtil(text: String): String =
    text.replace(BINARY_OWNED_BOUNDARY_LINE, "").replace(BINARY_OWNED_HEAD_SUFFIX, "$1")

/**
 * `#editorauth2`: the clean three-way merge of a registration's generations (the settled
 * [shadow], the live [buffer], the controller [canonical]), or null when any is missing, they
 * need no merge, or [rebase] (the native captured-splice rebase) refuses.
 *
 * `#jetbrainscleanregistrati`: the merge is the captured-splice rebase of the one splice from
 * shadow to buffer, and nothing else. It used to ask the char-level `conflict_reconcile` first
 * (`NativePatching.reconcileText`), which diffs by character with no line anchoring: an operator
 * who deleted the struck `- ~~do [#tdc]~~` and typed new items while canonical closed the kept
 * `- do [#sdkdocs]` got `- do [#sdkexamples] (closed)` back with zero conflicts, and registration
 * merged that forward over the operator's text. The rebase holds whole-line anchoring
 * (`#mergecapturedsplice`): it answers only the line-granular merge, and refuses any canonical
 * change whose anchor line the operator deleted or rewrote. A refusal is null here, so the
 * registration decision holds the operator's buffer exactly as typed (never adopts a merge over
 * it) and the existing recovery settles it.
 *
 * `#steerreplicachurn`: the rebase also merges the case where canonical already holds the first
 * part of a prompt the operator kept typing (its push was ingested but the receipt was lost),
 * inserting only what canonical lacks.
 *
 * GH #326 phase 5c: frozen floor of [RegistrationSpliceShaping.cleanMerge], which asks native to
 * shape the splice. Never extend it.
 */
internal fun cleanRegistrationMergeUtil(
    shadow: String?,
    buffer: String?,
    canonical: String?,
    rebase: (base: String, canonical: String, batch: PreparedLocalEditorBatch) -> PreparedLocalEditorBatch?,
): String? {
    if (shadow == null || buffer == null || canonical == null) return null
    if (buffer == canonical || buffer == shadow || canonical == shadow) return null
    return rebase(shadow, canonical, singleSpliceBatchUtil(shadow, buffer))?.resultingText
}

/**
 * `#ackedreplicabase`: the cached endpoint's replica text, as a proven common ancestor of the
 * live buffer and the controller canonical a replacement registration bootstrapped from, or
 * null when it is not one.
 *
 * The settled shadow advances only when the controller accepts a visible projection, and a
 * projection is deferred on every keystroke (`visible_length_mismatch`), so an operator who keeps
 * typing never settles it. Their typing still reaches the controller: the cached replica applies
 * each burst and pushes it durably. Measured 2026-10-28 12:57 on agent-doc-bugs.md: the shadow
 * was 38 s old, canonical held all but the operator's last keystroke plus an undelivered
 * resume-id write, and the containment proof and the line merge, both computed from that stale
 * shadow, saw canonical's copy of the typing as a conflicting change of the same span. The
 * registration held `ambiguous-retained-projection` although the two sides touched different
 * lines.
 *
 * The cached replica text is the ancestor that matters: [canonicalCoversRetainedFrontier] is the
 * controller's answer for the state vector captured from the same replica, so every operation in
 * that text is in canonical. It is accepted only when the text read before and after the state
 * capture agree (a burst applied in between would make them describe different frontiers), and
 * only when the resume state came from the cached endpoint (a library-reload resume state has no
 * text beside it).
 */
internal fun acknowledgedReplicaBaseUtil(
    resumeStateFromCachedEndpoint: Boolean,
    cachedTextBeforeCapture: String?,
    cachedTextAfterCapture: String?,
    canonicalCoversRetainedFrontier: Boolean?,
): String? =
    cachedTextBeforeCapture?.takeIf {
        resumeStateFromCachedEndpoint &&
            canonicalCoversRetainedFrontier == true &&
            it == cachedTextAfterCapture
    }

/**
 * `#ackedreplicabase`: the clean merge of [buffer] onto [canonical] from the proven ancestor
 * [base], or null. When canonical has not moved past the ancestor, the merge is the buffer itself
 * (publishing it loses nothing); otherwise it is [merge] (the native captured-splice rebase, with
 * its line anchoring and refusals).
 */
internal fun registrationMergeFromBaseUtil(
    base: String?,
    buffer: String?,
    canonical: String?,
    merge: (base: String, buffer: String, canonical: String) -> String?,
): String? {
    if (base == null || buffer == null || canonical == null) return null
    if (buffer == canonical || buffer == base) return null
    if (canonical == base) return buffer
    return merge(base, buffer, canonical)
}

/**
 * `#attachauthorattribution`: true when [bufferText] is a canonical generation from which only
 * agent-doc's own recorded binary-authored writes lead to [canonicalText].
 *
 * After the 2026-11-05 IDE restart a replica attach held `ambiguous-retained-projection` although
 * every canonical-vs-buffer difference was a queue marker projection agent-doc wrote itself while no
 * replica was attached. The proof is the controller's op record
 * ([CrdtReplicaForwarder.binaryAttributedAncestorHashes], proven against [canonicalContentHash]),
 * never a reading of the text: a buffer whose hash is not listed, a canonical the list was not
 * proven against, or a missing text is unattributed, and the hold rules are unchanged.
 */
internal fun bufferIsBinaryAttributedAncestorUtil(
    bufferText: String?,
    canonicalText: String?,
    canonicalContentHash: String?,
    binaryAttributedAncestorHashes: List<String>,
    contentHash: (String) -> String,
): Boolean {
    if (bufferText == null || canonicalText == null || canonicalContentHash == null) return false
    if (bufferText == canonicalText || binaryAttributedAncestorHashes.isEmpty()) return false
    if (contentHash(canonicalText) != canonicalContentHash) return false
    return contentHash(bufferText) in binaryAttributedAncestorHashes
}

/** `#acceptedwriterollforward`: the op-record facts one registration reports. */
internal data class AcceptedWriteRollForwardFacts(
    val bufferAttributed: Boolean,
    val shadowAttributed: Boolean,
    /** The clean merge from the attributed shadow; null unless [shadowAttributed]. */
    val cleanMergeAvailable: Boolean?,
)

/**
 * `#acceptedwriterollforward`: whether the controller's op record names the buffer, or else the
 * settled shadow, as a generation from which only agent-doc's own binary-authored writes lead to
 * the canonical ([bufferIsBinaryAttributedAncestorUtil]). The clean merge from the shadow is
 * asked of [merge] only when the shadow is attributed and the buffer moved past it.
 */
internal fun acceptedWriteRollForwardFactsUtil(
    publishedShadow: String?,
    bufferText: String?,
    canonicalText: String?,
    canonicalContentHash: String?,
    binaryAttributedAncestorHashes: List<String>,
    contentHash: (String) -> String,
    merge: (base: String, buffer: String, canonical: String) -> String?,
): AcceptedWriteRollForwardFacts {
    val none = AcceptedWriteRollForwardFacts(bufferAttributed = false, shadowAttributed = false, cleanMergeAvailable = null)
    if (bufferText == null || canonicalText == null || bufferText == canonicalText) return none
    if (binaryAttributedAncestorHashes.isEmpty()) return none
    if (bufferIsBinaryAttributedAncestorUtil(bufferText, canonicalText, canonicalContentHash, binaryAttributedAncestorHashes, contentHash)) {
        return AcceptedWriteRollForwardFacts(bufferAttributed = true, shadowAttributed = false, cleanMergeAvailable = null)
    }
    if (
        publishedShadow == null ||
        publishedShadow == bufferText ||
        !bufferIsBinaryAttributedAncestorUtil(publishedShadow, canonicalText, canonicalContentHash, binaryAttributedAncestorHashes, contentHash)
    ) {
        return none
    }
    val merged = registrationMergeFromBaseUtil(publishedShadow, bufferText, canonicalText, merge)
    return AcceptedWriteRollForwardFacts(bufferAttributed = false, shadowAttributed = true, cleanMergeAvailable = merged != null)
}

/** `#acceptedwriterollforward`: what template-guard recovery does after its replacement registers. */
internal enum class TemplateGuardRecoveryBaseline {
    /** Publish the unchanged exact editor baseline as canonical (the historical recovery). */
    PublishEditorBaseline,
    /** The registration rolled accepted writes forward onto that baseline; keep them. */
    KeepAcceptedWriteRollForward,
}

/**
 * `#acceptedwriterollforward`: template-guard recovery re-registers a replacement replica from the
 * unchanged exact editor baseline. That registration may answer `apply_canonical` /
 * `merge_forward` under the controller's op record and queue the fenced projection of writes the
 * binary already accepted; [acceptedWriteRollForwardTarget] is what it rolled forward. Republishing
 * the baseline would delete those writes, so they are kept while the replica still holds exactly
 * that target and the template guard accepts it. A malformed or empty target, a replica that moved
 * past it, or no recorded roll-forward publishes the baseline as before.
 */
internal fun templateGuardRecoveryBaselineUtil(
    editorText: String,
    replicaText: String?,
    acceptedWriteRollForwardTarget: String?,
    replicaStructureExact: Boolean,
): TemplateGuardRecoveryBaseline =
    if (
        replicaText != null &&
        replicaText.isNotEmpty() &&
        replicaText != editorText &&
        replicaText == acceptedWriteRollForwardTarget &&
        replicaStructureExact
    ) {
        TemplateGuardRecoveryBaseline.KeepAcceptedWriteRollForward
    } else {
        TemplateGuardRecoveryBaseline.PublishEditorBaseline
    }

/**
 * `#acceptedwriterollforward`: whether closing a tab publishes its buffer as the final cut. Not
 * when the controller's op record (proven against the replica's canonical) names the closing
 * buffer as a stale copy of writes the binary already accepted: it holds nothing canonical lacks,
 * and the alignment splice would delete those writes. Every unproven buffer is published as before.
 */
internal fun closingCutPublishesBufferUtil(
    closingText: String,
    replicaText: String?,
    canonicalContentHash: String?,
    binaryAttributedAncestorHashes: List<String>,
    contentHash: (String) -> String,
): Boolean =
    !bufferIsBinaryAttributedAncestorUtil(
        closingText,
        replicaText,
        canonicalContentHash,
        binaryAttributedAncestorHashes,
        contentHash,
    )

/** The causal facts registration reports, and the ancestor they were proven from. */
internal data class RegistrationCausalProof(
    val canonicalContainsOperatorEdits: Boolean?,
    val cleanMergeAvailable: Boolean,
    /** The ancestor a [RetainedRegistrationProjectionAction.MergeForward] recomputes from. */
    val mergeBase: String?,
)

/**
 * `#ackedreplicabase`: registration's containment proof and clean merge, from the settled shadow
 * first and then, only when that proves nothing, from the acknowledged replica text
 * ([acknowledgedReplicaBaseUtil]).
 *
 * Both are sound from any true common ancestor of the buffer and canonical: a buffer equal to the
 * acknowledged text holds nothing canonical's causal past lacks, and an operator edit made since
 * that text is either already in canonical (containment) or merges beside canonical's own
 * changes (the rebase), or the registration still holds. The settled shadow keeps priority so
 * every decision it already proved is unchanged.
 */
internal fun registrationCausalProofUtil(
    publishedShadow: String?,
    bufferText: String?,
    canonicalText: String?,
    acknowledgedBase: String?,
    shadowContained: Boolean?,
    contained: (base: String, buffer: String, canonical: String) -> Boolean,
    merge: (base: String, buffer: String, canonical: String) -> String?,
): RegistrationCausalProof {
    val shadowMerge =
        if (publishedShadow != null && bufferText != null && canonicalText != null) {
            merge(publishedShadow, bufferText, canonicalText)
        } else {
            null
        }
    val fromShadow = RegistrationCausalProof(shadowContained, shadowMerge != null, publishedShadow)
    if (shadowContained == true || shadowMerge != null) return fromShadow
    if (
        // No settled shadow (a restarted IDE) keeps its historical adoption untouched.
        publishedShadow == null ||
        acknowledgedBase == null ||
        acknowledgedBase == publishedShadow ||
        bufferText == null ||
        canonicalText == null ||
        bufferText == canonicalText
    ) {
        return fromShadow
    }
    if (bufferText == acknowledgedBase) {
        return RegistrationCausalProof(true, false, acknowledgedBase)
    }
    val ackContained =
        canonicalText != acknowledgedBase && contained(acknowledgedBase, bufferText, canonicalText)
    val ackMerge = registrationMergeFromBaseUtil(acknowledgedBase, bufferText, canonicalText, merge)
    return if (ackContained || ackMerge != null) {
        RegistrationCausalProof(ackContained, ackMerge != null, acknowledgedBase)
    } else {
        fromShadow
    }
}

/**
 * One splice turning [before] into [after]: the common code-point prefix and suffix stay.
 *
 * GH #326 phase 5c: registration's containment proof and clean merge ask native to shape this
 * splice (`single_splice`); this copy is their frozen floor. The forwarder's replica alignment
 * also uses it.
 */
internal fun singleSpliceBatchUtil(before: String, after: String): PreparedLocalEditorBatch {
    val old = before.codePoints().toArray()
    val new = after.codePoints().toArray()
    var prefix = 0
    while (prefix < old.size && prefix < new.size && old[prefix] == new[prefix]) prefix++
    var suffix = 0
    while (
        suffix < old.size - prefix &&
        suffix < new.size - prefix &&
        old[old.size - 1 - suffix] == new[new.size - 1 - suffix]
    ) {
        suffix++
    }
    val insert = String(new, prefix, new.size - prefix - suffix)
    val edits =
        if (old.size - prefix - suffix == 0 && insert.isEmpty()) {
            emptyList()
        } else {
            listOf(PreparedLocalEditorEdit(prefix, old.size - prefix - suffix, insert))
        }
    return PreparedLocalEditorBatch(edits = edits, resultingText = after)
}

internal fun retainedCanonicalWouldClobberOperatorTextUtil(
    publishedShadow: String?,
    bufferText: String?,
): Boolean = publishedShadow != null && bufferText != null && publishedShadow != bufferText

internal fun retainedProjectionHoldAllowsRefreshUtil(
    holdActive: Boolean,
    explicitRecoveryRequest: Boolean,
): Boolean = !holdActive || explicitRecoveryRequest

internal fun shouldApplyRemoteCrdtUpdateUtil(update: ReplicaRemoteUpdate, clientId: Long): Boolean =
    update.origin != clientId

/**
 * Upper bound on how long a `beforeFileContentReload` marker may stand.
 *
 * A file-content reload is a synchronous EDT operation; it completes in
 * milliseconds. Anything older than this never posted `fileContentReloaded`.
 */
internal const val FILE_CONTENT_RELOAD_BOUND_MS = 5_000L

/**
 * True while a file-content reload started at [startedAtMs] is still plausibly
 * in flight (`#opcapturedormant`).
 *
 * A clock that moved backwards must not extend the window indefinitely either, so
 * a negative elapsed time expires the marker.
 */
internal fun fileContentReloadInProgressUtil(
    startedAtMs: Long,
    nowMs: Long,
    boundMs: Long,
): Boolean {
    val elapsedMs = nowMs - startedAtMs
    return elapsedMs in 0..boundMs
}

internal fun isOperatorDocumentEventUtil(
    nonOperatorMutation: Boolean,
    wholeTextReplaced: Boolean,
    documentUnsaved: Boolean,
): Boolean = !nonOperatorMutation && !wholeTextReplaced && documentUnsaved

internal fun remoteCrdtApplyStillCurrentUtil(
    expectedText: String,
    currentText: String,
    targetText: String,
): Boolean =
    currentText == expectedText || currentText == targetText

internal fun remoteCrdtDiskCanPersistUtil(
    expectedText: String,
    targetText: String,
    diskText: String?,
): Boolean = diskText == expectedText || diskText == targetText

/**
 * IntelliJ's document save boundary normally reports failures as runtime
 * exceptions, but a corrupt Local History record store can throw an
 * [AssertionError] from inside `FileDocumentManager.saveDocument`. Both leave
 * the editor and disk available for the ordinary exact-plane reconciliation.
 * Other VM/linkage errors remain fatal and must not be swallowed.
 */
internal fun recoverableRemoteDocumentSaveFailureUtil(failure: Throwable): Boolean =
    failure is RuntimeException || failure is AssertionError

/**
 * A REPLACE delivery installs [canonicalText] wholesale and re-bootstraps the
 * local replica, so any operator text the canonical lacks is destroyed rather
 * than merged. The incremental editing shadow cannot detect this: an operator
 * keystroke is a local CRDT op, so shadow, buffer and local replica all agree
 * on text the controller may have quarantined. Only the settled shadow (the
 * last projection the controller acknowledged) separates operator text the
 * controller has seen from text it never accepted.
 *
 * True when the live buffer moved past its settled shadow and the canonical is
 * not that buffer. Without a settled shadow (a restarted IDE) this is false and
 * the historical replace semantics stand.
 */
internal fun replaceDeliveryWouldClobberUnsettledOperatorTextUtil(
    settledShadow: String?,
    bufferText: String?,
    canonicalText: String,
): Boolean =
    settledShadow != null &&
        bufferText != null &&
        bufferText != settledShadow &&
        bufferText != canonicalText

/** What a REPLACE delivery will do to the live buffer, decided before the operator epoch closes (GH #492). */
internal enum class ReplaceDeliveryPreflight {
    /** The replacement may land (or the buffer is unreadable and the EDT decides): close the epoch first. */
    APPLY,

    /** The buffer already shows the canonical; nothing is projected, so the epoch stays open. */
    ALREADY_VISIBLE,

    /** The buffer holds operator text the controller never accepted; re-register from it instead. */
    REFUSE_UNSETTLED_OPERATOR_TEXT,

    /** The buffer diverged from the replica baseline; retain the canonical for the lazy projection. */
    DEFER_DIVERGED,
}

/**
 * GH #492: the same gates [applyReplaceDelivery] applies on the EDT, evaluated on
 * the worker so the operator-op epoch closes only for a replacement that can land.
 * The live document lost a prompt this way: every keystroke was followed by a
 * REPLACE the buffer refused, and each refusal had already cleared the epoch that
 * carried the keystrokes.
 */
internal fun replaceDeliveryPreflightUtil(
    settledShadow: String?,
    bufferText: String?,
    expectedText: String,
    replicaText: String?,
    canonicalText: String,
): ReplaceDeliveryPreflight =
    when {
        bufferText == null -> ReplaceDeliveryPreflight.APPLY
        replaceDeliveryWouldClobberUnsettledOperatorTextUtil(settledShadow, bufferText, canonicalText) ->
            ReplaceDeliveryPreflight.REFUSE_UNSETTLED_OPERATOR_TEXT
        bufferText == canonicalText -> ReplaceDeliveryPreflight.ALREADY_VISIBLE
        !remoteCrdtReplaceStillCurrentUtil(expectedText, bufferText, replicaText) ->
            ReplaceDeliveryPreflight.DEFER_DIVERGED
        else -> ReplaceDeliveryPreflight.APPLY
    }

/** Whether a REPLACE with this [preflight] closes the operator-op epoch before projecting (GH #492). */
internal fun replaceDeliveryClosesOperatorEpochUtil(preflight: ReplaceDeliveryPreflight): Boolean =
    preflight == ReplaceDeliveryPreflight.APPLY

internal fun remoteCrdtReplaceStillCurrentUtil(
    expectedText: String,
    currentText: String,
    replicaText: String?,
): Boolean =
    currentText == expectedText && replicaText == expectedText
