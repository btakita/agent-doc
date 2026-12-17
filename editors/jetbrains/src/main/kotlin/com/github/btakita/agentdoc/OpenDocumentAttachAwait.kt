package com.github.btakita.agentdoc

import java.util.concurrent.ExecutionException
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException

internal const val ATTACH_TIMEOUT_PENDING_REASON = "attach-timeout-pending"
internal const val ATTACH_WORKER_FAILED_REASON = "attach-worker-failed"

internal enum class OpenDocumentAttachAwaitKind {
    /** The admitted registration finished. [OpenDocumentAttachAwaitResult.attached] is its outcome. */
    Completed,

    /** The UI budget elapsed and this caller must not keep the thread parked. */
    StillRunning,

    /** The worker failed before reporting an attach outcome. */
    WorkerFailed,
}

internal data class OpenDocumentAttachAwaitResult(
    val kind: OpenDocumentAttachAwaitKind,
    val attached: Boolean = false,
    val failureReason: String? = null,
    val detail: String? = null,
)

/**
 * Wait for an open-document registration that was already admitted.
 *
 * [uiBudgetMs] is a UI-thread budget. A command that sets [joinInFlight] and is
 * not on the UI thread follows that same registration to its real outcome.
 * `attach-timeout-pending` means the registration is still running; it is not a
 * completed refusal for that command.
 */
internal fun awaitOpenDocumentAttach(
    admitted: Future<Boolean>,
    uiBudgetMs: Long,
    onUiThread: Boolean,
    joinInFlight: Boolean,
    attachedNow: () -> Boolean = { false },
    onUiBudgetElapsed: () -> Unit = {},
): OpenDocumentAttachAwaitResult {
    try {
        return completed(admitted.get(uiBudgetMs, TimeUnit.MILLISECONDS))
    } catch (_: TimeoutException) {
        onUiBudgetElapsed()
        if (attachedNow()) return completed(true)
        if (joinInFlight && !onUiThread) return joinAdmittedOpenDocumentAttach(admitted)
        return OpenDocumentAttachAwaitResult(
            kind = OpenDocumentAttachAwaitKind.StillRunning,
            failureReason = ATTACH_TIMEOUT_PENDING_REASON,
        )
    } catch (error: Exception) {
        return workerFailed(error)
    }
}

private fun completed(attached: Boolean) = OpenDocumentAttachAwaitResult(
    kind = OpenDocumentAttachAwaitKind.Completed,
    attached = attached,
)

private fun joinAdmittedOpenDocumentAttach(admitted: Future<Boolean>): OpenDocumentAttachAwaitResult {
    return try {
        completed(admitted.get())
    } catch (error: Exception) {
        workerFailed(error)
    }
}

private fun workerFailed(error: Exception): OpenDocumentAttachAwaitResult {
    if (error is InterruptedException) Thread.currentThread().interrupt()
    val cause = (error as? ExecutionException)?.cause ?: error
    return OpenDocumentAttachAwaitResult(
        kind = OpenDocumentAttachAwaitKind.WorkerFailed,
        failureReason = ATTACH_WORKER_FAILED_REASON,
        detail = cause.message,
    )
}
