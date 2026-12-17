package com.github.btakita.agentdoc

import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class OpenDocumentAttachAwaitTest {
    @Test
    fun `off-ui compact gate joins in-flight registration and does not return attach-timeout-pending`() {
        val release = CountDownLatch(1)
        val admitted = scriptedFuture(release) { true }
        val gate = Executors.newSingleThreadExecutor()
        try {
            val result = gate.submit<OpenDocumentAttachAwaitResult> {
                awaitOpenDocumentAttach(
                    admitted = admitted,
                    uiBudgetMs = 750,
                    onUiThread = false,
                    joinInFlight = true,
                    attachedNow = { false },
                )
            }
            assertTrue(
                "the command must enter the in-flight join after the UI budget",
                admitted.unboundedGetEntered.await(2, TimeUnit.SECONDS),
            )
            assertFalse(
                "the gate must not return while registration is still running",
                result.isDone,
            )
            assertFalse(admitted.isDone)

            release.countDown()
            val outcome = result.get(2, TimeUnit.SECONDS)
            assertEquals(OpenDocumentAttachAwaitKind.Completed, outcome.kind)
            assertTrue(outcome.attached)
            assertNull(outcome.failureReason)
        } finally {
            release.countDown()
            gate.shutdownNow()
        }
    }

    @Test
    fun `a joined registration that fails is not reported as attached or still running`() {
        val release = CountDownLatch(1)
        val admitted = scriptedFuture(release) { false }
        val gate = Executors.newSingleThreadExecutor()
        try {
            val result = gate.submit<OpenDocumentAttachAwaitResult> {
                awaitOpenDocumentAttach(
                    admitted = admitted,
                    uiBudgetMs = 750,
                    onUiThread = false,
                    joinInFlight = true,
                )
            }
            assertTrue(admitted.unboundedGetEntered.await(2, TimeUnit.SECONDS))
            assertFalse(result.isDone)
            release.countDown()
            val outcome = result.get(2, TimeUnit.SECONDS)
            assertEquals(OpenDocumentAttachAwaitKind.Completed, outcome.kind)
            assertFalse(
                "a finished registration that did not attach must not start Compact Exchange",
                outcome.attached,
            )
            assertNull(outcome.failureReason)
        } finally {
            release.countDown()
            gate.shutdownNow()
        }
    }

    @Test
    fun `a joined registration that throws keeps the worker failure`() {
        val release = CountDownLatch(1)
        val admitted = scriptedFuture(release) { error("controller register failed") }
        val gate = Executors.newSingleThreadExecutor()
        try {
            val result = gate.submit<OpenDocumentAttachAwaitResult> {
                awaitOpenDocumentAttach(
                    admitted = admitted,
                    uiBudgetMs = 750,
                    onUiThread = false,
                    joinInFlight = true,
                )
            }
            assertTrue(admitted.unboundedGetEntered.await(2, TimeUnit.SECONDS))
            release.countDown()
            val outcome = result.get(2, TimeUnit.SECONDS)
            assertEquals(OpenDocumentAttachAwaitKind.WorkerFailed, outcome.kind)
            assertFalse(outcome.attached)
            assertEquals(ATTACH_WORKER_FAILED_REASON, outcome.failureReason)
            assertEquals("controller register failed", outcome.detail)
        } finally {
            release.countDown()
            gate.shutdownNow()
        }
    }

    @Test
    fun `ui budget returns before a blocked registration finishes`() {
        val started = CountDownLatch(1)
        val release = CountDownLatch(1)
        val executor = Executors.newSingleThreadExecutor()
        try {
            val admitted = executor.submit<Boolean> {
                started.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                true
            }
            assertTrue(started.await(1, TimeUnit.SECONDS))
            val began = System.nanoTime()
            val outcome = awaitOpenDocumentAttach(
                admitted = admitted,
                uiBudgetMs = 80,
                onUiThread = true,
                joinInFlight = true,
            )
            val elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - began)
            assertEquals(OpenDocumentAttachAwaitKind.StillRunning, outcome.kind)
            assertEquals(ATTACH_TIMEOUT_PENDING_REASON, outcome.failureReason)
            assertFalse(outcome.attached)
            assertFalse(admitted.isDone)
            assertTrue("UI await blocked for ${elapsedMs}ms", elapsedMs < 1_000)
        } finally {
            release.countDown()
            executor.shutdownNow()
        }
    }

    @Test
    fun `ui thread does not join an in-flight registration`() {
        val release = CountDownLatch(1)
        val admitted = scriptedFuture(release) { true }
        try {
            val outcome = awaitOpenDocumentAttach(
                admitted = admitted,
                uiBudgetMs = 750,
                onUiThread = true,
                joinInFlight = true,
                attachedNow = { false },
            )
            assertEquals(OpenDocumentAttachAwaitKind.StillRunning, outcome.kind)
            assertEquals(ATTACH_TIMEOUT_PENDING_REASON, outcome.failureReason)
            assertFalse(outcome.attached)
            assertFalse(
                "the UI thread must not join the in-flight registration",
                admitted.unboundedGetEntered.await(50, TimeUnit.MILLISECONDS),
            )
            assertFalse(admitted.isDone)
        } finally {
            release.countDown()
        }
    }

    @Test
    fun `callers that do not opt in still receive the deferred receipt`() {
        val release = CountDownLatch(1)
        val admitted = scriptedFuture(release) { true }
        try {
            val outcome = awaitOpenDocumentAttach(
                admitted = admitted,
                uiBudgetMs = 750,
                onUiThread = false,
                joinInFlight = false,
            )
            assertEquals(OpenDocumentAttachAwaitKind.StillRunning, outcome.kind)
            assertEquals(ATTACH_TIMEOUT_PENDING_REASON, outcome.failureReason)
            assertFalse(admitted.unboundedGetEntered.await(50, TimeUnit.MILLISECONDS))
        } finally {
            release.countDown()
        }
    }

    @Test
    fun `an attach that lands during the UI budget is success without a second wait`() {
        val release = CountDownLatch(1)
        val admitted = scriptedFuture(release) { true }
        try {
            val outcome = awaitOpenDocumentAttach(
                admitted = admitted,
                uiBudgetMs = 750,
                onUiThread = false,
                joinInFlight = true,
                attachedNow = { true },
            )
            assertEquals(OpenDocumentAttachAwaitKind.Completed, outcome.kind)
            assertTrue(outcome.attached)
            assertNull(outcome.failureReason)
            assertFalse(admitted.unboundedGetEntered.await(50, TimeUnit.MILLISECONDS))
        } finally {
            release.countDown()
        }
    }

    @Test
    fun `compact exchange joins the in-flight attach off the UI thread`() {
        val action = Files.readString(Path.of("src/main/kotlin/com/github/btakita/agentdoc/CompactExchangeAction.kt"))
        val pooled = action.substringAfter("GenerationWork.executeOnPooledThread {")
            .substringBefore("GenerationWork.invokeLater {")
        assertTrue(pooled.contains("joinInFlightAfterUiBudget = true"))
        assertTrue(pooled.contains("await = true"))
        assertTrue(
            pooled.indexOf("joinInFlightAfterUiBudget = true") >
                pooled.indexOf("ensureReplicaForOpenDocument("),
        )
        val edt = action.substringAfter("GenerationWork.invokeLater {")
            .substringAfter("GenerationWork.invokeLater {")
        assertFalse(edt.contains("ensureReplicaForOpenDocument("))
        assertFalse(edt.contains("joinInFlightAfterUiBudget"))

        val manager = Files.readString(Path.of("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"))
        val ensure = functionBody(manager, "fun ensureOpenDocumentReplica(")
        assertTrue(ensure.contains("joinInFlightAfterUiBudget: Boolean = false"))
        assertTrue(ensure.contains("awaitOpenDocumentAttach("))
        assertTrue(ensure.contains("onUiThread = SwingUtilities.isEventDispatchThread()"))
        assertTrue(ensure.contains("joinInFlight = joinInFlightAfterUiBudget"))
        val completed = ensure.substringAfter("OpenDocumentAttachAwaitKind.Completed ->")
            .substringBefore("OpenDocumentAttachAwaitKind.StillRunning ->")
        val stillRunning = ensure.substringAfter("OpenDocumentAttachAwaitKind.StillRunning ->")
            .substringBefore("OpenDocumentAttachAwaitKind.WorkerFailed ->")
        assertFalse(completed.contains("attachFailureReasons[filePath] = ATTACH_TIMEOUT_PENDING_REASON"))
        assertTrue(completed.contains("attachFailureReasons.remove(filePath)"))
        assertTrue(stillRunning.contains("attachFailureReasons[filePath] = ATTACH_TIMEOUT_PENDING_REASON"))
        assertTrue(ensure.contains("documentWorkers.forDocument(filePath).submit<Boolean> { trackedAttach() }"))
    }

    private fun functionBody(source: String, signature: String): String {
        val start = source.indexOf(signature)
        assertTrue("missing function signature: $signature", start >= 0)
        val brace = source.indexOf('{', start)
        assertTrue("missing function body: $signature", brace >= 0)
        var depth = 0
        for (index in brace until source.length) {
            when (source[index]) {
                '{' -> depth++
                '}' -> {
                    depth--
                    if (depth == 0) return source.substring(start, index + 1)
                }
            }
        }
        error("unterminated function body: $signature")
    }

    private fun scriptedFuture(
        release: CountDownLatch,
        outcome: () -> Boolean,
    ): ScriptedAttachFuture = ScriptedAttachFuture(release, outcome)
}

/**
 * The bounded `get` always reports that the UI budget elapsed. The unbounded
 * `get` is the in-flight join and blocks until [release].
 */
private class ScriptedAttachFuture(
    private val release: CountDownLatch,
    private val outcome: () -> Boolean,
) : Future<Boolean> {
    val unboundedGetEntered = CountDownLatch(1)
    private val finished = AtomicBoolean(false)

    override fun cancel(mayInterruptIfRunning: Boolean): Boolean = false

    override fun isCancelled(): Boolean = false

    override fun isDone(): Boolean = finished.get()

    override fun get(): Boolean {
        unboundedGetEntered.countDown()
        check(release.await(5, TimeUnit.SECONDS)) { "registration was not released" }
        return try {
            outcome()
        } finally {
            finished.set(true)
        }
    }

    override fun get(timeout: Long, unit: TimeUnit): Boolean {
        throw TimeoutException("ui budget")
    }
}
