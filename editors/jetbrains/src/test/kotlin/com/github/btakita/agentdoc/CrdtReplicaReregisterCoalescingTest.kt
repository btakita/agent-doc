package com.github.btakita.agentdoc

import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files
import java.nio.file.Path

class CrdtReplicaReregisterCoalescingTest {
    @Test
    fun `ack recovery replaces a replica once per bounded interval`() {
        assertTrue(projectionRecoveryReregisterDueUtil(null, nowMs = 10_000, minIntervalMs = 5_000))
        assertFalse(
            projectionRecoveryReregisterDueUtil(
                lastStartedMs = 10_000,
                nowMs = 10_500,
                minIntervalMs = 5_000,
            ),
        )
        assertTrue(
            projectionRecoveryReregisterDueUtil(
                lastStartedMs = 10_000,
                nowMs = 15_000,
                minIntervalMs = 5_000,
            ),
        )
    }

    @Test
    fun `clock rollback permits recovery instead of suppressing forever`() {
        assertTrue(
            projectionRecoveryReregisterDueUtil(
                lastStartedMs = 10_000,
                nowMs = 9_000,
                minIntervalMs = 5_000,
            ),
        )
    }

    @Test
    fun `a request during an in-flight attach coalesces into it even past the interval`() {
        assertFalse(
            "the running attach is the rebuild the controller asked for",
            projectionRecoveryReregisterDueUtil(
                lastStartedMs = 10_000,
                nowMs = 40_000,
                minIntervalMs = 5_000,
                attachInFlight = true,
            ),
        )
    }

    @Test
    fun `the interval counts from the last completed forced attach`() {
        assertFalse(
            projectionRecoveryReregisterDueUtil(
                lastStartedMs = 10_000,
                nowMs = 31_000,
                minIntervalMs = 5_000,
                lastCompletedMs = 30_000,
            ),
        )
        assertTrue(
            projectionRecoveryReregisterDueUtil(
                lastStartedMs = 10_000,
                nowMs = 35_000,
                minIntervalMs = 5_000,
                lastCompletedMs = 30_000,
            ),
        )
    }

    /**
     * `#idealagreregisterloop`: replays the measured 2026-12-11 shape -- the
     * controller asks for a rebuild every 6 s while one full attach of a large
     * document takes 15 s on the document's serial worker -- and counts the
     * full attaches the gate lets start. The start-only gate queued a new
     * attach for nearly every request, so the worker never drained.
     */
    @Test
    fun `slow attaches do not queue one full re-register per controller request`() {
        fun forcedAttaches(gateSeesAttach: Boolean): Int {
            val attachMs = 15_000L
            var lastStarted: Long? = null
            var lastCompleted: Long? = null
            var workerFreeAt = 0L
            val queuedCompletions = ArrayDeque<Long>()
            var started = 0
            var now = 0L
            while (now <= 120_000L) {
                while (queuedCompletions.isNotEmpty() && queuedCompletions.first() <= now) {
                    lastCompleted = queuedCompletions.removeFirst()
                }
                val due = projectionRecoveryReregisterDueUtil(
                    lastStartedMs = lastStarted,
                    nowMs = now,
                    minIntervalMs = 5_000,
                    attachInFlight = gateSeesAttach && queuedCompletions.isNotEmpty(),
                    lastCompletedMs = if (gateSeesAttach) lastCompleted else null,
                )
                if (due) {
                    started += 1
                    lastStarted = now
                    val begins = maxOf(now, workerFreeAt)
                    workerFreeAt = begins + attachMs
                    queuedCompletions.addLast(workerFreeAt)
                }
                now += 6_000L
            }
            return started
        }

        val startOnly = forcedAttaches(gateSeesAttach = false)
        val coalesced = forcedAttaches(gateSeesAttach = true)
        assertTrue("start-only gate reproduces the loop: $startOnly", startOnly >= 20)
        assertTrue(
            "one attach per attach duration plus the interval, not per request: $coalesced",
            coalesced <= 120_000 / (15_000 + 5_000) + 1,
        )
    }

    @Test
    fun `the recovery gate reads the in-flight attach and its completion`() {
        val source =
            Files.readString(
                Path.of("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            )
        val gate =
            source
                .substringAfter("private fun beginProjectionRecoveryReregister(")
                .substringBefore("override fun documentChanged(")
        assertTrue(gate.contains("attachInFlight = (inFlightAttaches[filePath]?.get() ?: 0) > 0"))
        assertTrue(gate.contains("lastCompletedMs = forcedAttachCompletedAtMs[filePath]"))
        val ensureBody =
            source
                .substringAfter("fun ensureOpenDocumentReplica(")
                .substringBefore("private fun rebindOpenDocumentPath(")
        assertTrue(ensureBody.contains("forcedAttachCompletedAtMs[filePath] = System.currentTimeMillis()"))
    }

    @Test
    fun `typed recovery requires a fresh endpoint and rearms after failure`() {
        val source =
            Files.readString(
                Path.of("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            )
        val ensureBody =
            source
                .substringAfter("fun ensureOpenDocumentReplica(")
                .substringBefore("private fun rebindOpenDocumentPath(")
        val recoveryBody =
            source
                .substringAfter("fun refreshOpenDocumentReplicaForRecoveryAndWait(")
                .substringBefore("private fun runOnEdtNonBlocking(")

        assertTrue(ensureBody.contains("requireFreshRegistration: Boolean = false"))
        assertTrue(ensureBody.contains("forwarder !== previousForwarder"))
        assertTrue(ensureBody.contains("bypassRetainedProjectionHold = requireFreshRegistration"))
        assertTrue(ensureBody.contains("bootstrapFromControllerCanonical = pendingLocalAtRegistration"))
        assertTrue(ensureBody.contains("deferCanonicalProjectionForPendingLocal = pendingLocalAtRegistration"))
        assertTrue(recoveryBody.contains("requireFreshRegistration = true"))
        assertTrue(recoveryBody.contains("projectionRecoveryReregisterStartedAtMs.remove(resolvedFilePath)"))
    }

    @Test
    fun `every native replica incarnation receives a plugin lifetime generation`() {
        val filePath = "/work/tasks/fpe.md"
        val first = EditorIdentity.nextReplicaConnectionIdentity(filePath)
        val second = EditorIdentity.nextReplicaConnectionIdentity(filePath)
        val prefix = "${EditorIdentity.id}:$filePath:refresh-"

        assertNotEquals(
            "a replacement manager must not reuse the retiring manager's client identity",
            first,
            second,
        )
        assertTrue(first.startsWith(prefix))
        assertTrue(second.startsWith(prefix))
        assertTrue(first.removePrefix(prefix).all(Char::isDigit))
        assertTrue(second.removePrefix(prefix).all(Char::isDigit))
    }
}
