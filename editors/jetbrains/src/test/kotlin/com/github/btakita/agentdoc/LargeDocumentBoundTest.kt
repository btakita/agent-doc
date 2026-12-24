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

    /**
     * GH #590: the operator deleted duplicate claimed merge-request title rows
     * (21 splices) and left an unmarked prompt. The replica's shadow was large
     * and lacked the edits' base, so the batch was dropped (`retained=0`) and
     * Run Agent Doc's save queued File Cache Conflict. The cleanup and the
     * prompt must be kept, and that save must not queue again.
     */
    @Test
    fun `a bounded queue cleanup on a large missing base keeps the prompt`() {
        val mark = "<!-- agent-doc:pr-title -->"
        val title = "fix(queue): keep a struck pull-request title comment inert"
        val duplicate = "  - 🟡 [#subagent:mr#1] %% $title %% $mark\n" + "x".repeat(900)
        val prompt = "check the merge request title once"
        val shadowChars = LARGE_EDITOR_VIEW_CHARS + 50_000
        val deletions = List(20) { index ->
            CapturedLocalEditorEdit(
                offsetUtf16 = 1_000 + index,
                oldFragment = duplicate,
                newFragment = "",
                projectionEpoch = 1,
                beforeLengthUtf16 = shadowChars - 21,
            )
        }
        val promptSplice = CapturedLocalEditorEdit(
            offsetUtf16 = 8_000,
            oldFragment = "",
            newFragment = "  - $prompt\n",
            projectionEpoch = 1,
            beforeLengthUtf16 = shadowChars - 21,
        )
        val edits = deletions + promptSplice
        assertEquals(21, edits.size)
        assertTrue(capturedFragmentCharsUtil(edits) > MISSING_BASE_FRAGMENT_CHAR_BUDGET)
        assertTrue(localEditorSpliceBaseLengthMismatchUtil(shadowChars, edits))

        val paged = pageMissingBaseSpliceHoldUtil(shadowChars, edits)

        assertFalse(paged.paged)
        assertEquals(0, paged.dropped)
        assertEquals(edits, paged.retained)

        val keptTitle = "  - %% $title %% $mark\n"
        val memory = sessionQueue(keptTitle + "  - $prompt\n")
        val disk = sessionQueue(keptTitle + duplicate + duplicate)
        assertTrue(reloadWouldDropUnmarkedOperatorPrompt(memory, disk))
        assertFalse(reloadWouldDropUnmarkedOperatorPrompt(memory, memory))
        assertTrue(memory.contains(keptTitle))
        assertEquals(1, memory.split(mark).size - 1)
        assertTrue(memory.contains("  - $prompt\n"))
        assertFalse(memory.contains("🟡"))

        // The measured second conflict: documentStamp=300968 oldFileStamp=288969.
        assertTrue(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = false,
                documentUnsaved = true,
                documentStamp = 300968,
                oldFileStamp = 288969,
                keepMemoryChanges = false,
            ),
        )
        assertFalse(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = false,
                documentUnsaved = true,
                documentStamp = 300968,
                oldFileStamp = 288969,
                keepMemoryChanges = true,
            ),
        )
    }

    private fun sessionQueue(body: String): String =
        "---\nagent_doc_format: session\n---\n## main\n$body"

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

    /**
     * Caret hijack: a queue write that changes two places within one small prefix/suffix span
     * (a finished tree's line above the operator and the operator's own row) left the caret, on
     * unchanged text between them, inside a single hunk. The restore moved it to the span start,
     * mid-line in the older tree, and the operator's Enter split that line.
     */
    @Test
    fun `a two-site write inside one small span keeps a caret between the sites on its character`() {
        val before = largeQueueSession()
        val typed = "- operator row being typed, still typing"
        val caret = before.indexOf(typed) + typed.length
        val after = before
            .replace("todo: tracked_work_missing_todo_backlink approved", "todo: tracked_work_missing_todo_backlink (approved)")
            .replace("- 📥 [#q-row19] pending row 19\n", "- 🚧 [#subagent:row19#1] pending row 19\n")
            .replace("<!-- /agent:worktrees -->", "- worktree row19\n<!-- /agent:worktrees -->")
        val minimal = minimalDocumentEditUtil(before, after)!!
        assertTrue(minimal.end - minimal.start <= REMOTE_APPLY_SINGLE_HUNK_CHARS)
        assertTrue(caret in minimal.start until minimal.end)

        val hunks = remoteEditorApplyHunksUtil(before, after)

        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        assertEquals(after.indexOf(typed) + typed.length, mapOffsetThroughReplacement(caret, hunks))
        assertTrue(offsetOutsideDocumentHunks(caret, hunks))
    }

    /**
     * The same write inside one line gap of a large span. The operator has just started a row
     * (`- `); that line and the blank lines around it are not unique, so they are no anchor and
     * the gap between the claimed row above and the follow-up row below held the caret.
     */
    @Test
    fun `a two-site write inside one line gap keeps a caret between the sites on its character`() {
        val before = largeQueueSession().replace(
            "\n- operator row being typed, still typing\n\n",
            "\n- \n\n",
        )
        val caret = before.indexOf("\n\n- \n\n") + "\n\n- ".length
        val after = before
            .replace("- 📥 [#q-row19] pending row 19\n", "- 🚧 [#subagent:row19#1] pending row 19\n")
            .replace("\n\n<!-- /agent:run -->", "\n\n- 📥 follow-up row\n<!-- /agent:run -->")
            .replace("<!-- agent:boundary:cursorhijack -->", "### Re: row 19\n\nreport\n\n<!-- agent:boundary:cursorhijack -->")
        val minimal = minimalDocumentEditUtil(before, after)!!
        assertTrue(minimal.end - minimal.start > REMOTE_APPLY_SINGLE_HUNK_CHARS)

        val hunks = remoteEditorApplyHunksUtil(before, after)

        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        assertEquals(after.indexOf("\n\n- \n\n") + "\n\n- ".length, mapOffsetThroughReplacement(caret, hunks))
        assertTrue(offsetOutsideDocumentHunks(caret, hunks))
    }

    /**
     * Caret hijack on a backlog write (sdk-dev.md, 2026-12-21): the backlog mirror inserts
     * `- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-6] …` directly above
     * `- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534] …`. The prefix-first minimal edit
     * starts after the long shared prefix, mid-line in the row below. A caret in that prefix
     * was before the hunk, kept its absolute offset, and ended up on the new agent row.
     */
    @Test
    fun `a backlog row inserted above a row with the same prefix keeps the caret on that row`() {
        val operatorRow = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534] [#q-2694a889830b] follow-up: rewards guides"
        val before = largeQueueSession().replace(
            "\n- operator row being typed, still typing\n\n",
            "\n$operatorRow\n- ### 🔒 [#q-2694a889830b] follow-up: human: decide signup steps\n\n",
        )
        val agentRow = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-6] [#q-10eb41830a02] follow-up: verify anchor\n"
        val after = before.replace("\n$operatorRow\n", "\n$agentRow$operatorRow\n")
        val rowStart = before.indexOf("\n$operatorRow\n") + 1
        val shared = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534".length
        val minimal = minimalDocumentEditUtil(before, after)!!
        assertEquals(rowStart + shared, minimal.start)

        val hunks = remoteEditorApplyHunksUtil(before, after)

        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        val afterRowStart = after.indexOf("\n$operatorRow\n") + 1
        for (column in listOf(0, 1, 6, shared - 1, shared, shared + 3, operatorRow.length)) {
            assertEquals(
                "caret at column $column of the operator's row",
                afterRowStart + column,
                mapOffsetThroughReplacement(rowStart + column, hunks),
            )
        }
    }

    /** The same write in `agent:backlog`: a new `- [ ] [#…]` item above an existing one. */
    @Test
    fun `a backlog item added above another item keeps a caret at the line start on its item`() {
        val existing = "- [ ] [#wait-pr535] Run queue row once its outside dependency resolves."
        val before = largeQueueSession().replace(
            "<!-- /agent:worktrees -->\n",
            "<!-- /agent:worktrees -->\n\n## Backlog <!-- agent:backlog priority queue=\"main\" -->\n" +
                "- [ ] [#wait-pr534-5] Run queue row: close coverage gaps.\n$existing\n<!-- /agent:backlog -->\n",
        )
        val added = "- [ ] [#wait-pr534-6] Run queue row: verify the deployed anchor.\n"
        val after = before.replace("\n$existing\n", "\n$added$existing\n")
        val itemStart = before.indexOf("\n$existing\n") + 1

        val hunks = remoteEditorApplyHunksUtil(before, after)

        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        val afterItemStart = after.indexOf("\n$existing\n") + 1
        for (column in 0..existing.length) {
            assertEquals(
                "caret at column $column of the existing item",
                afterItemStart + column,
                mapOffsetThroughReplacement(itemStart + column, hunks),
            )
        }
    }

    /** Removing a mirrored row above a row with the same prefix keeps the caret column. */
    @Test
    fun `a removed row above a row with the same prefix keeps the caret on its character`() {
        val removed = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-6] follow-up: verify anchor\n"
        val operatorRow = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534] follow-up: rewards guides"
        val before = largeQueueSession().replace(
            "\n- operator row being typed, still typing\n\n",
            "\n$removed$operatorRow\n\n",
        )
        val after = before.replace("\n$removed$operatorRow\n", "\n$operatorRow\n")
        val rowStart = before.indexOf("\n$operatorRow\n") + 1

        val hunks = remoteEditorApplyHunksUtil(before, after)

        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        val afterRowStart = after.indexOf("\n$operatorRow\n") + 1
        for (column in 0..operatorRow.length) {
            assertEquals(
                "caret at column $column of the operator's row",
                afterRowStart + column,
                mapOffsetThroughReplacement(rowStart + column, hunks),
            )
        }
    }

    private fun largeQueueSession(): String = buildString {
        append("---\nagent_doc_session: cursor-hijack\n---\n\n")
        append("## Run <!-- agent:run id=\"main\" subagents go -->\n")
        append("- 🗑️ [#q-closed] finished tree\n")
        append("  - `[preflight] todo: tracked_work_missing_todo_backlink approved: Free-text queue head`\n")
        for (i in 0 until 20) append("- 📥 [#q-row").append(i).append("] pending row ").append(i).append('\n')
        append("\n- operator row being typed, still typing\n\n")
        append("<!-- /agent:run -->\n\n## Worktrees <!-- agent:worktrees -->\n<!-- /agent:worktrees -->\n\n")
        append("## Exchange <!-- agent:exchange patch=append -->\n")
        var line = 0
        while (length < LARGE_EDITOR_VIEW_CHARS + 50_000) {
            append("exchange line ").append(line++).append(" body text\n")
            if (line % 500 == 0) append("\n- \n\n")
        }
        append("<!-- agent:boundary:cursorhijack -->\n<!-- /agent:exchange -->\n")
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
