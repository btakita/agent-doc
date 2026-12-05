package com.github.btakita.agentdoc

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files
import java.nio.file.Paths

/** `#keystrokeproportional`: the whole-document visual pass waits for a pause on plain prose typing. */
class VisualHighlighterRefreshDeferralTest {
    @Test
    fun `only letters digits and spaces on one line are plain prose`() {
        assertTrue(plainTextVisualEditUtil("", "a"))
        assertTrue(plainTextVisualEditUtil("x", ""))
        assertTrue(plainTextVisualEditUtil("teh", "the quick 42"))
        assertTrue(plainTextVisualEditUtil("", "é"))
        for (markup in listOf("\n", "<", ">", "-", "*", "_", "#", "`", "[", "]", "⟦", "⟧", "~", ":", "!", ".", "\t")) {
            assertFalse("'$markup' can start or end a visual token", plainTextVisualEditUtil("", markup))
            assertFalse("deleting '$markup' can end a visual token", plainTextVisualEditUtil(markup, ""))
        }
        assertFalse(plainTextVisualEditUtil("", "a".repeat(PLAIN_TEXT_VISUAL_EDIT_MAX_CHARS + 1)))
    }

    @Test
    fun `only a large document with plain edits defers, and never past the bound`() {
        val large = LARGE_EDITOR_VIEW_CHARS
        assertEquals(VISUAL_REFRESH_PLAIN_TEXT_DELAY_MS, visualRefreshDelayMsUtil(large, true, 0))
        assertEquals(VISUAL_REFRESH_DELAY_MS, visualRefreshDelayMsUtil(large - 1, true, 0))
        assertEquals(VISUAL_REFRESH_DELAY_MS, visualRefreshDelayMsUtil(large, false, 0))
        assertEquals(
            VISUAL_REFRESH_DELAY_MS,
            visualRefreshDelayMsUtil(
                large,
                true,
                VISUAL_REFRESH_MAX_DEFER_MS - VISUAL_REFRESH_PLAIN_TEXT_DELAY_MS + 1,
            ),
        )
    }

    /**
     * Mirrors the manager's debounce: each edit cancels the pending pass and schedules a new one
     * after the policy's delay; a pass that fires closes the edit window.
     */
    private fun passesFor(keystrokes: List<Pair<Long, Boolean>>, documentLength: Int): List<Long> {
        val passes = mutableListOf<Long>()
        var pendingAt: Long? = null
        var window: Pair<Boolean, Long>? = null
        for ((at, plain) in keystrokes) {
            pendingAt?.let { if (it <= at) { passes += it; window = null } }
            val prior = window
            val current = if (prior == null) plain to at else (prior.first && plain) to prior.second
            window = current
            pendingAt = at + visualRefreshDelayMsUtil(documentLength, current.first, at - current.second)
        }
        pendingAt?.let { passes += it }
        return passes
    }

    @Test
    fun `steady prose typing on a 1 MB document runs a bounded number of whole-document passes`() {
        // 30 keystrokes, 200 ms apart: every gap is longer than the 120 ms debounce, so the
        // old policy ran the whole-document pass after every keystroke.
        val typing = (0 until 30).map { it * 200L to true }
        assertEquals(30, typing.size)
        val passes = passesFor(typing, documentLength = 1_000_000)
        assertTrue("prose typing must not refresh per keystroke: ${passes.size} passes", passes.size <= 5)
        // Highlights are never more than the bound behind the last refresh.
        (listOf(0L) + passes).zipWithNext().forEach { (prior, next) ->
            assertTrue(next - prior <= VISUAL_REFRESH_MAX_DEFER_MS + VISUAL_REFRESH_DELAY_MS)
        }
        assertEquals(29 * 200L + VISUAL_REFRESH_PLAIN_TEXT_DELAY_MS, passes.last())

        // A small document and a markup edit keep the normal debounce.
        assertEquals(30, passesFor(typing, documentLength = 10_000).size)
        val markup = typing.toMutableList().also { it[10] = it[10].first to false }
        assertTrue(passesFor(markup, 1_000_000).contains(10 * 200L + VISUAL_REFRESH_DELAY_MS))
    }

    @Test
    fun `the manager schedules document edits through the deferral policy`() {
        val source =
            Files.readString(Paths.get("src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"))
        val listener = source.substringAfter("override fun documentChanged(event: DocumentEvent) {").substringBefore("}, this)")
        assertTrue(listener.contains("plainTextVisualEditUtil(event.oldFragment, event.newFragment)"))
        assertTrue(listener.contains("visualRefreshDelayMsUtil("))
        assertTrue(source.contains("}, delayMs, TimeUnit.MILLISECONDS)"))
        assertTrue(source.contains("editsSinceVisualPass.remove(document)"))
    }
}
