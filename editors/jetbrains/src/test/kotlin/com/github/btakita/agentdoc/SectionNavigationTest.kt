package com.github.btakita.agentdoc

import org.junit.Assert.assertEquals
import org.junit.Test

class SectionNavigationTest {
    @Test
    fun `the document tree preserves hierarchy when projected depths skip a level`() {
        val sections = listOf(
            target("Document", 0),
            target("Queue", 1),
            target("Nested work", 3),
            target("Review", 2),
            target("Backlog", 1),
            target("Follow up", 2),
        )

        assertEquals(listOf(null, 0, 1, 1, 0, 4), sectionParents(sections))
    }

    private fun target(label: String, depth: Int): DocumentPromptTarget =
        DocumentPromptTarget(label, null, label, 1, depth, DocumentPromptAction.NAVIGATE)
}
