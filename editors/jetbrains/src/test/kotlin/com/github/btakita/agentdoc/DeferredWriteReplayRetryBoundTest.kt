package com.github.btakita.agentdoc

import java.nio.file.Files
import java.nio.file.Paths
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

/**
 * `#idedeferredspin` (2026-12-04, 990 KB `sdk-dev.md`): one post-register deferred-write
 * replay took about 90 s on the document's replica lane. The controller canonical moved
 * meanwhile, the compare-and-swap refused the projection
 * (`post-register-projection-unavailable`), and the retry started the same work again with
 * no end. A replay that cannot make progress must stop and say so.
 */
class DeferredWriteReplayRetryBoundTest {
    @Test
    fun `a registration's replay retries are bounded and keep the doubling pace`() {
        assertEquals(100L, deferredWriteReplayRetryDelayMsUtil(1))
        assertEquals(200L, deferredWriteReplayRetryDelayMsUtil(2))
        assertEquals(
            crdtDoublingBackoffMsUtil(DEFERRED_WRITE_REPLAY_MAX_RETRIES),
            deferredWriteReplayRetryDelayMsUtil(DEFERRED_WRITE_REPLAY_MAX_RETRIES),
        )
        assertNull(deferredWriteReplayRetryDelayMsUtil(DEFERRED_WRITE_REPLAY_MAX_RETRIES + 1))
        assertNull(deferredWriteReplayRetryDelayMsUtil(400))
        val budgetMs = (1..DEFERRED_WRITE_REPLAY_MAX_RETRIES).sumOf {
            deferredWriteReplayRetryDelayMsUtil(it)!!
        }
        assertTrue("the whole retry budget stays under a minute: $budgetMs", budgetMs < 60_000L)
    }

    @Test
    fun `an exhausted replay stops before scheduling and a fresh registration resets the budget`() {
        val source = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            ).first { Files.exists(it) },
        )
        val retry = functionBody(source, "private fun scheduleDeferredWriteReplayRetry(")
        val exhausted = retry.indexOf("if (delayMs == null)")
        assertTrue(
            "the retry delay must come from the bounded pace",
            retry.contains("deferredWriteReplayRetryDelayMsUtil(failureCount)") &&
                !retry.contains("crdtDoublingBackoffMsUtil("),
        )
        assertTrue(
            "an exhausted replay must release its retry slot, log, and return before scheduling",
            exhausted >= 0 &&
                exhausted < retry.indexOf(".schedule(") &&
                retry.substring(exhausted, retry.indexOf(".schedule(")).let { stop ->
                    stop.contains("deferredWriteReplayRetryPaths.remove(filePath)") &&
                        stop.contains("log.warn(") &&
                        stop.contains("return")
                },
        )
        val schedule = functionBody(source, "private fun scheduleDeferredWriteReplayAfterRegistration(")
        assertTrue(
            "a fresh registration must reset the failure count before its replay",
            schedule.indexOf("deferredWriteReplayRefusals.clear(filePath)") in
                0 until schedule.indexOf("replayDeferredWriteAfterRegistration("),
        )
    }

    private fun functionBody(source: String, signature: String): String {
        val start = source.indexOf(signature)
        assertTrue("missing function signature: $signature", start >= 0)
        val brace = source.indexOf('{', start)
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
        fail("unterminated function body: $signature")
        error("unreachable")
    }
}
