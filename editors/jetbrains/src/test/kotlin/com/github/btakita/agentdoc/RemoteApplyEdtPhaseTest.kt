package com.github.btakita.agentdoc

import java.nio.file.Files
import java.nio.file.Paths
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Threshold gate and exact-baseline / conflict order for `remote-apply-edt`.
 * String timings of the off-EDT hunk prep are recorded, not budgeted.
 */
class RemoteApplyEdtPhaseTest {
    @Test
    fun `edt phases warn only at the edt threshold`() {
        assertFalse(crdtPerfWarns(49, CRDT_EDT_THRESHOLD_MS, onEdt = true))
        assertTrue(crdtPerfWarns(CRDT_EDT_THRESHOLD_MS, CRDT_EDT_THRESHOLD_MS, onEdt = true))
        assertFalse(crdtPerfWarns(CRDT_EDT_THRESHOLD_MS, CRDT_EDT_THRESHOLD_MS, onEdt = false))
        assertTrue(crdtPerfWarns(CRDT_OFF_EDT_WARN_FLOOR_MS, CRDT_EDT_THRESHOLD_MS, onEdt = false))

        val phases = remoteApplyPhaseMillis(
            vfsRefreshNanos = 999_999,
            baselineValidationNanos = 2_000_000,
            documentMutationNanos = 50_000_000,
            viewRestorationNanos = 3_000_000,
        )
        assertEquals(0, phases.vfsRefresh)
        assertEquals(2, phases.baselineValidation)
        assertEquals(50, phases.documentMutation)
        assertEquals(3, phases.viewRestoration)
        assertEquals(REMOTE_APPLY_PHASE_MUTATION, phases.dominant())
        assertEquals(
            REMOTE_APPLY_PHASE_VFS_REFRESH,
            remoteApplyPhaseMillis(5, 1, 1, 1).dominant(),
        )
    }

    @Test
    fun `remote apply keeps conflict deferral and the exact baseline ahead of mutation`() {
        val source = Files.readString(replicaSource())
        val body = source.substringAfter("private fun applyRemoteTextOnEdt(")
            .substringBefore("\n    private fun ")
        assertTrue(body.contains("logRemoteApplyPhases("))
        assertTrue(body.indexOf("logRemoteApplyPhases(") < body.indexOf("completeRemoteEditorApply("))
        assertTrue(body.contains("remoteApplyVisibleMatchUtil("))
        assertFalse(body.contains("pending.targetText.contentEquals(visible)"))
        assertTrue(body.indexOf("deferMutation") < body.indexOf("applyPreparedDocumentHunks"))
        assertTrue(body.indexOf("emptyCanonicalWouldClobberBufferUtil(") < body.indexOf("applyPreparedDocumentHunks"))
        assertTrue(body.indexOf("refreshCleanDocumentBeforeRemoteApply(") < body.indexOf("applyPreparedDocumentHunks"))
        assertTrue(body.indexOf("!matchesExpected") < body.indexOf("applyPreparedDocumentHunks"))
        assertTrue(body.indexOf("installCheapHighlighterForLargeRemoteApply(") < body.indexOf("applyPreparedDocumentHunks"))
        assertTrue(body.contains("hasPendingLocal(pending.filePath)"))
        assertTrue(source.contains("\"$REMOTE_APPLY_PHASE_VFS_REFRESH\""))
        assertTrue(source.contains("\"$REMOTE_APPLY_PHASE_BASELINE\""))
        assertTrue(source.contains("\"$REMOTE_APPLY_PHASE_MUTATION\""))
        assertTrue(source.contains("\"$REMOTE_APPLY_PHASE_VIEW\""))
        val elapsed = source.substringAfter("private fun logElapsed(").substringBefore("\n    private fun ")
        assertTrue(elapsed.contains("crdtPerfWarns(elapsedMs, warnMs, SwingUtilities.isEventDispatchThread())"))
        val phases = source.substringAfter("private fun logRemoteApplyPhases(").substringBefore("private fun logElapsed(")
        assertTrue(phases.contains("CRDT_EDT_WARN_MS"))
    }

    @Test
    fun `only a large agent-doc markdown lexer is replaced`() {
        assertTrue(
            shouldInstallCheapHighlighterForLargeMarkdownUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = true,
                agentDocDocument = true,
                highlighterIsMarkdownLexer = true,
            ),
        )
        assertFalse(
            shouldInstallCheapHighlighterForLargeMarkdownUtil(
                chars = LARGE_EDITOR_VIEW_CHARS - 1,
                markdownFile = true,
                agentDocDocument = true,
                highlighterIsMarkdownLexer = true,
            ),
        )
        assertFalse(
            shouldInstallCheapHighlighterForLargeMarkdownUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = true,
                agentDocDocument = false,
                highlighterIsMarkdownLexer = true,
            ),
        )
        assertFalse(
            shouldInstallCheapHighlighterForLargeMarkdownUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = false,
                agentDocDocument = true,
                highlighterIsMarkdownLexer = true,
            ),
        )
        assertFalse(
            shouldInstallCheapHighlighterForLargeMarkdownUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = true,
                agentDocDocument = true,
                highlighterIsMarkdownLexer = false,
            ),
        )
    }

    @Test
    fun `large markdown fixture baseline and hunk prep stay exact`() {
        val before = syntheticLargeMarkdown()
        val insertAt = lineStartNear(before, (before.length * 0.40).toInt())
        val insertion = remoteApplyInsertion()
        val after = before.substring(0, insertAt) + insertion + before.substring(insertAt)
        assertTrue(before.length >= 1_340_000)
        assertFalse(emptyCanonicalWouldClobberBufferUtil(after, before))
        assertTrue(emptyCanonicalWouldClobberBufferUtil("", before))

        val baselineStarted = System.nanoTime()
        val match = remoteApplyVisibleMatchUtil(before, after, before)
        val baselineMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - baselineStarted)
        assertTrue(match.matchesExpected)
        assertFalse(match.matchesTarget)
        val stale = remoteApplyVisibleMatchUtil("not-the-buffer", after, before)
        assertFalse(stale.matchesExpected)
        assertFalse(stale.matchesTarget)

        val hunkStarted = System.nanoTime()
        val hunks = remoteEditorApplyHunksUtil(before, after)
        val hunkMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - hunkStarted)
        assertEquals(after, applyDocumentHunks(before, hunks))
        assertEquals(1, hunks.size)
        assertTrue(hunks.single().end - hunks.single().start <= REMOTE_APPLY_SINGLE_HUNK_CHARS)

        val out = Paths.get("build/remote-apply-string-phases.txt")
        Files.createDirectories(out.parent)
        Files.writeString(
            out,
            "chars=${before.length} insertion_chars=${insertion.length} baseline_ms=$baselineMs hunk_ms=$hunkMs hunks=${hunks.size}\n",
        )
    }

    private fun replicaSource() = listOf(
        Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
        Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
    ).first { Files.exists(it) }

    private fun syntheticLargeMarkdown(): String = buildString(1_360_000) {
        append("---\nagent_doc_session: synthetic-remote-apply\nagent_doc_format: 1\n---\n\n")
        append("# Synthetic session\n\n")
        var section = 0
        while (length < 1_344_788) {
            append("## Section ").append(section).append("\n\n")
            append("The operator caret stays put while a remote apply inserts one short exchange.\n\n")
            if (section % 15 == 0) {
                append("- open item ").append(section).append('\n')
                append("- done item ").append(section).append("\n\n")
            }
            section++
        }
    }

    private fun remoteApplyInsertion(): String {
        val line = "remote-apply-line\n"
        return buildString(689) {
            append("<!-- agent:exchange -->\n")
            while (length + line.length + 28 < 689) append(line)
            append("<!-- /agent:exchange -->\n")
        }
    }

    private fun lineStartNear(text: String, index: Int): Int {
        val snapped = text.lastIndexOf('\n', index.coerceIn(0, text.lastIndex))
        return if (snapped < 0) 0 else snapped + 1
    }

    private companion object {
        const val CRDT_EDT_THRESHOLD_MS = 50L
    }
}
