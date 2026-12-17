package com.github.btakita.agentdoc

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files
import java.nio.file.Paths
import java.util.concurrent.TimeUnit

/**
 * A missing-base replica and a multi-megabyte editor update must stay bounded.
 * The 2026-12-15 freeze held 112 splices against a 2,178,185-character shadow
 * and joined that drain on the replica control thread.
 */
class LargeDocumentBoundTest {
    @Test
    fun `a missing-base replica drops an unbounded splice backlog`() {
        val fragments = List(112) { index ->
            CapturedLocalEditorEdit(
                offsetUtf16 = index,
                oldFragment = "x".repeat(1_000),
                newFragment = "y".repeat(1_000),
                projectionEpoch = 1,
                beforeLengthUtf16 = 2_178_185,
            )
        }
        val paged = pageMissingBaseSpliceHoldUtil(2_178_185, fragments)
        assertTrue(paged.paged)
        assertEquals(0, paged.retained.size)
        assertEquals(112, paged.dropped)
        assertEquals(0, capturedFragmentCharsUtil(paged.retained))

        val withinBudget = List(2) {
            CapturedLocalEditorEdit(0, "a", "b", 1, beforeLengthUtf16 = 3)
        }
        val kept = pageMissingBaseSpliceHoldUtil(3, withinBudget)
        assertFalse(kept.paged)
        assertEquals(withinBudget, kept.retained)

        val overflow = List(40) { index ->
            CapturedLocalEditorEdit(index, "ab", "cd", 1, beforeLengthUtf16 = 10)
        }
        val suffix = pageMissingBaseSpliceHoldUtil(10, overflow)
        assertTrue(suffix.paged)
        assertTrue(suffix.retained.size <= MISSING_BASE_SPLICE_LIMIT)
        assertTrue(capturedFragmentCharsUtil(suffix.retained) <= MISSING_BASE_FRAGMENT_CHAR_BUDGET)
        assertTrue(suffix.dropped > 0)
    }

    @Test
    fun `a missing-base page keeps a contiguous suffix when one edit does not fit`() {
        fun small(offset: Int) =
            CapturedLocalEditorEdit(
                offsetUtf16 = offset,
                oldFragment = "a",
                newFragment = "b",
                projectionEpoch = 1,
                beforeLengthUtf16 = 10,
            )
        val fat = CapturedLocalEditorEdit(
            offsetUtf16 = 1,
            oldFragment = "x".repeat(20_000),
            newFragment = "y".repeat(20_000),
            projectionEpoch = 1,
            beforeLengthUtf16 = 10,
        )
        val middle = listOf(small(0), fat, small(2))
        val pagedMiddle = pageMissingBaseSpliceHoldUtil(10, middle)
        assertTrue(pagedMiddle.paged)
        assertEquals(listOf(middle[2]), pagedMiddle.retained)
        assertEquals(2, pagedMiddle.dropped)

        val newest = listOf(small(0), small(1), fat)
        val pagedNewest = pageMissingBaseSpliceHoldUtil(10, newest)
        assertEquals(listOf(newest[0], newest[1]), pagedNewest.retained)
        assertEquals(1, pagedNewest.dropped)
    }

    @Test
    fun `the control thread does not join a multi-megabyte drain`() {
        assertFalse(controlThreadJoinsDocumentDrainUtil(2_178_185))
        assertFalse(controlThreadJoinsDocumentDrainUtil(LARGE_EDITOR_VIEW_CHARS))
        assertTrue(controlThreadJoinsDocumentDrainUtil(LARGE_EDITOR_VIEW_CHARS - 1))

        val source = Files.readString(replicaSource())
        val drain = source.substringAfter("private fun drainRemoteUpdates(")
            .substringBefore("private fun drainRemoteUpdatesFor(")
        val forward = source.substringAfter("private fun forwardLocalEditsFromShadow(")
            .substringBefore("private fun nextNoOpRescheduleBackoffMs(")
        assertTrue(drain.contains("controlThreadJoinsDocumentDrainUtil("))
        assertTrue(drain.indexOf("controlThreadJoinsDocumentDrainUtil(") < drain.indexOf(".get()"))
        assertFalse(drain.contains("paths.mapNotNull"))
        assertTrue(forward.contains("pageMissingBaseSpliceHoldUtil("))
        assertTrue(
            forward.indexOf("pageMissingBaseSpliceHoldUtil(") <
                forward.indexOf("beforeShadow.toString()"),
        )
        assertTrue(forward.contains("recovery=paged-missing-base"))
        assertTrue(forward.contains("retryHold = currentEdits"))
        assertTrue(source.contains("pagedLocalSpliceHolds.remove(filePath)"))
    }

    @Test
    fun `a large document outline is not derived from the whole buffer`() {
        assertFalse(outlineRefreshAdmitsDeriveUtil(LARGE_EDITOR_VIEW_CHARS, deriveInFlight = false))
        assertFalse(outlineRefreshAdmitsDeriveUtil(LARGE_EDITOR_VIEW_CHARS, deriveInFlight = true))
        assertFalse(outlineRefreshAdmitsDeriveUtil(100, deriveInFlight = true))
        assertTrue(outlineRefreshAdmitsDeriveUtil(LARGE_EDITOR_VIEW_CHARS - 1, deriveInFlight = false))

        val source = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/RepoContextExplorerAction.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/RepoContextExplorerAction.kt"),
            ).first { Files.exists(it) },
        )
        val refresh = source.substringAfter("private fun refreshOutline(")
            .substringBefore("private fun openDocumentTarget(")
        assertTrue(
            refresh.indexOf("outlineRefreshAdmitsDeriveUtil(") in 0 until refresh.indexOf("snapshot.toString()"),
        )
    }

    @Test
    fun `large document edits stay incremental and skip the unchanged middle`() {
        val lineCount = 28_000
        val padding = "x".repeat(70)
        val before = buildString(lineCount * 80) {
            repeat(lineCount) { index ->
                append('L')
                append(index.toString().padStart(6, '0'))
                append(' ')
                append(padding)
                append('\n')
            }
        }
        assertTrue(before.length > 2_100_000)
        val firstNewline = before.indexOf('\n')
        val lastNewline = before.lastIndexOf('\n', before.length - 2)
        val after = "HEAD-CHANGED\n" + before.substring(firstNewline + 1, lastNewline + 1) + "TAIL-CHANGED\n"
        val middle = "L014000 "
        val middleAt = before.indexOf(middle)
        assertTrue(middleAt > 0)

        val started = System.nanoTime()
        val hunks = remoteEditorApplyHunksUtil(before, after)
        val elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - started)
        assertTrue("hunk prep scaled with the whole buffer (${elapsedMs}ms)", elapsedMs < 2_000)
        assertTrue(hunks.isNotEmpty())
        assertTrue(hunks.all { it.end - it.start <= REMOTE_APPLY_SINGLE_HUNK_CHARS })
        assertTrue(hunks.all { it.replacement.length <= REMOTE_APPLY_SINGLE_HUNK_CHARS })
        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        assertTrue(
            "unchanged middle was rewritten",
            hunks.none { middleAt in it.start until it.end },
        )

        val insertion = "I".repeat(20_000)
        val at = before.length / 2
        val inserted = before.substring(0, at) + insertion + before.substring(at)
        val insertedHunks = remoteEditorApplyHunksUtil(before, inserted)
        assertTrue(insertedHunks.size > 1)
        assertTrue(insertedHunks.all { it.replacement.length <= REMOTE_APPLY_SINGLE_HUNK_CHARS })
        assertEquals(inserted, applyHunksFromTheEnd(before, insertedHunks))

        val watcher = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            ).first { Files.exists(it) },
        )
        val apply = watcher.substringAfter("internal fun remoteEditorApplyHunksUtil(")
            .substringBefore("private const val LARGE_SPAN_LINE_CAP")
        assertTrue(
            apply.indexOf("largeDocumentIncrementalHunksUtil(") < apply.indexOf("documentChangeHunksUtil("),
        )
    }

    private fun replicaSource() = listOf(
        Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
        Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
    ).first { Files.exists(it) }

    private fun applyHunksFromTheEnd(before: String, hunks: List<DocumentHunk>): String {
        val text = StringBuilder(before)
        for (hunk in hunks.asReversed()) {
            if (hunk.start == hunk.end && hunk.replacement.isEmpty()) continue
            text.replace(hunk.start, hunk.end, hunk.replacement)
        }
        return text.toString()
    }
}
