package com.github.btakita.agentdoc

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files
import java.nio.file.Paths

/**
 * `replicastrandreload`: regressions for the 2026-12-03 install that left
 * `agent-doc-bugs.md` and `sdk-dev.md` attached with no CRDT replica (IDE pid
 * 1955416, idea.log 17:22-17:41).
 */
class NativeReloadReplicaStrandTest {
    private fun source(name: String): String =
        Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/$name"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/$name"),
            ).first { Files.exists(it) },
        )

    /** The 17:26:26 refusal was never retried until an unrelated IDE event 15 minutes later. */
    @Test
    fun `a fail-closed handoff is retried with a bounded backoff`() {
        assertNull(nativeReloadFailClosedRetryDelayMsUtil(0))
        assertEquals(2_000L, nativeReloadFailClosedRetryDelayMsUtil(1))
        assertEquals(4_000L, nativeReloadFailClosedRetryDelayMsUtil(2))
        val delays = (1..NATIVE_RELOAD_FAIL_CLOSED_MAX_RETRIES).map { requireNotNull(nativeReloadFailClosedRetryDelayMsUtil(it)) }
        assertEquals(delays, delays.sorted())
        assertTrue(delays.all { it in 1L..NATIVE_RELOAD_FAIL_CLOSED_MAX_DELAY_MS })
        assertNull(nativeReloadFailClosedRetryDelayMsUtil(NATIVE_RELOAD_FAIL_CLOSED_MAX_RETRIES + 1))

        val once = nativeReloadFailClosedRetryTriggerUtil("mtime")
        assertEquals("fail-closed-retry:mtime", once)
        assertEquals(once, nativeReloadFailClosedRetryTriggerUtil(once))

        val coordinator = source("NativeReloadCoordinator.kt")
        val release = coordinator.indexOf("reloadGate.complete(handoff)\n                        if (failedClosed)")
        assertTrue(
            "the retry must be scheduled after the gate is released, or it coalesces into the failed handoff",
            release >= 0 && coordinator.contains("scheduleFailClosedRetry(trigger, announcedLibVersion)"),
        )
        assertTrue(
            "a refused replica checkpoint must mark the attempt fail-closed",
            coordinator.substringAfter("if (!replicaQuiesce.reloadSafe) {").substringBefore("return@executeOnPooledThread")
                .contains("failedClosed = true"),
        )
        assertTrue(
            "a success resets the retry budget",
            coordinator.substringAfter("is NativeReloadOutcome.Reloaded -> {").substringBefore("}")
                .contains("failClosedAttempts.set(0)"),
        )
    }

    /** "every attached CRDT replica could not be checkpointed" was always ONE busy document. */
    @Test
    fun `the fail-closed line names the one refusing document and why`() {
        val line =
            nativeReloadCaptureRefusedLogLineUtil(
                NativeReloadCaptureRefusal("/p/tasks/triage.md", NativeReloadCaptureRefusal.LANE_BUSY),
                retryDelayMs = 2_000L,
            )
        assertTrue(line, line.contains("blocked_by=/p/tasks/triage.md"))
        assertTrue(line, line.contains("reason=document_lane_busy_past_deadline"))
        assertTrue(line, line.contains("retry_in_ms=2000"))
        assertFalse(line, line.contains("every attached"))
        assertTrue(nativeReloadCaptureRefusedLogLineUtil(null, null).contains("retry=exhausted"))

        val coordinator = source("NativeReloadCoordinator.kt")
        assertFalse(coordinator.contains("every attached CRDT replica could not be"))
        val manager = source("CrdtReplicaManager.kt")
        val capture =
            manager.substringAfter("private fun captureNativeReloadResumeStates(")
                .substringBefore("companion object {")
        assertTrue(capture.contains("NativeReloadCaptureRefusal.LANE_BUSY"))
        assertTrue(capture.contains("NativeReloadCaptureRefusal.DEADLINE_EXPIRED"))
        assertFalse(
            "cancelling a running checkpoint must not interrupt a lane the old generation keeps using",
            capture.contains("cancel(true)"),
        )
    }

    /**
     * The capture pauses every manager. On refusal the paused work must be
     * re-armed, or a dropped local flush leaves `hasPendingLocal` true and every
     * later registration swap is refused.
     */
    @Test
    fun `a refused capture re-arms the local flushes its pause dropped`() {
        val versions = mapOf("/p/b.md" to 7L, "/p/a.md" to 3L)
        assertEquals(
            listOf("/p/a.md" to 3L, "/p/b.md" to 7L),
            nativeReloadPausedFlushRearmUtil(listOf("/p/b.md", "/p/a.md", "/p/gone.md")) { versions[it] },
        )
        assertTrue(nativeReloadPausedFlushRearmUtil(emptyList()) { 1L }.isEmpty())

        val manager = source("CrdtReplicaManager.kt")
        val quiesce =
            manager.substringAfter("internal fun quiesceAllForNativeReload(): NativeReloadReplicaHandoff {")
                .substringBefore("capturedByProject.values.forEach")
        assertTrue(quiesce.contains("activeManager.disposed.set(false)"))
        assertTrue(quiesce.contains("activeManager.resumeAfterRefusedNativeReloadCapture()"))
        assertTrue(quiesce.contains("captureRefusal = refusal"))
        val resume =
            manager.substringAfter("internal fun resumeAfterRefusedNativeReloadCapture() {")
                .substringBefore("/** `replicastrandreload`: set when")
        assertTrue(resume.contains("scheduleLocalEditorFlush(filePath, retryVersion = version)"))
        assertTrue(resume.contains("scheduleUnforwardedOperatorTextRecoveryAfter("))
    }

    /** A modal dialog held the reload gate and parked every re-register IPC handler. */
    @Test
    fun `read-only editor snapshots on the reload and re-register paths ignore modal dialogs`() {
        val helper = source("ModalSafeEdtSnapshot.kt")
        assertTrue(helper.contains("invokeAndWait(snapshot, ModalityState.any())"))

        val liveness = source("ReliableSyncLivenessListener.kt")
        val republish =
            liveness.substringAfter("fun republishOpenDocumentsAfterNativeReload(projects: Iterable<Project>): Int {")
                .substringBefore("fun disposeProject(")
        assertTrue(republish.contains("readOnlyEditorSnapshotOnEdt(capture)"))
        assertFalse(republish.contains("invokeAndWait(capture)"))

        val manager = source("CrdtReplicaManager.kt")
        val restart =
            manager.substringAfter("internal fun restartAfterNativeReload(")
                .substringBefore("fun requestRemoteDrain(")
        assertTrue(restart.contains("readOnlyEditorSnapshotOnEdt(collectTargets)"))
        val reregister =
            manager.substringAfter("fun refreshOpenDocumentReplicaForRecoveryAndWait(")
                .substringBefore("} catch (e: Exception) {")
        assertTrue(reregister.contains("readOnlyEditorSnapshotOnEdt(captureOnEdt)"))
        assertFalse(reregister.contains("invokeAndWait { captureOnEdt() }"))
    }

    /** `attached=0/29` at 17:41:38 was the operator quitting the IDE mid-sweep. */
    @Test
    fun `a restart report taken during IDE shutdown says so`() {
        val report =
            nativeReloadReplicaRestartReport(
                expectedPaths = listOf("/p/a.md", "/p/b.md"),
                attachedPaths = emptyList(),
            )
        val exiting = nativeReloadReplicaRestartReportLineUtil(report, applicationExiting = true)
        assertTrue(exiting, exiting.contains("interrupted by IDE shutdown attached=0/2"))
        assertFalse(exiting, exiting.contains("incomplete"))
        val live = nativeReloadReplicaRestartReportLineUtil(report, applicationExiting = false)
        assertTrue(live, live.contains("replica restart incomplete"))

        val converged =
            nativeReloadReplicaRestartReport(
                expectedPaths = listOf("/p/a.md"),
                attachedPaths = listOf("/p/a.md"),
            )
        assertTrue(nativeReloadReplicaRestartReportLineUtil(converged, applicationExiting = true).contains("converged"))
        assertTrue(source("NativeReloadCoordinator.kt").contains("isExitInProgress"))
    }
}
