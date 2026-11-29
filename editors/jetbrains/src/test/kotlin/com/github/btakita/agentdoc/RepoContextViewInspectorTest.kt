package com.github.btakita.agentdoc

import com.intellij.openapi.util.Disposer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertSame
import org.junit.Test
import java.nio.file.Path
import javax.swing.SwingUtilities

class RepoContextViewInspectorTest {
    @Test
    fun `opening inspector and selecting an older row preserve the draft and host action count`() {
        val history = RepoContextViewHistory()
        val view = openRepoContextViewForTest(history)
        SwingUtilities.invokeAndWait {
            val question = RepoContextQuestionAction.Document
            val source = RepoContextLocation(Path.of("file.kt"), 3, 3, "private-search-text", "source match")
            view.publish(listOf(source), emptyList(), mapOf(question.node to true))
            var actions = 0
            lateinit var composer: RepoContextQuestionComposer
            composer = RepoContextQuestionComposer {
                dispatchRepoContextQuestion(view, question, composer.editor.text) { actions++ }
            }
            composer.submit.isEnabled = true
            composer.editor.text = "private-submitted-draft"
            composer.submit.doClick(0)
            view.publish(listOf(source), emptyList(), mapOf(question.node to false))

            val localDraft = "Updated draft after submitting"
            composer.editor.text = localDraft
            composer.editor.select(2, 9)
            val inspector = RepoContextViewInspector(history)
            inspector.setOpen(true)
            assertEquals(2, inspector.rows.selectedIndex)
            inspector.rows.selectedIndex = 1

            assertFalse(inspector.details.isEditable)
            assertEquals(
                "Node: submit-document-question\nEvent: submit\nDisplayed revision: 1\n" +
                    "Receiver outcome: Accepted\nRouted action: askDocument",
                inspector.details.text,
            )
            assertEquals(localDraft, composer.editor.text)
            assertEquals(2, composer.editor.selectionStart)
            assertEquals(9, composer.editor.selectionEnd)
            assertEquals(1, actions)
            assertEquals(3, history.size)
            val details = (0 until history.size).joinToString("\n") { history.getElementAt(it).details() }
            assertFalse(details.contains("private-submitted-draft"))
            assertFalse(details.contains("private-search-text"))
        }
    }

    @Test
    fun `history keeps the newest entries and clears when its Explorer owner is disposed`() = SwingUtilities.invokeAndWait {
        val owner = Disposer.newDisposable()
        val history = RepoContextViewHistory(capacity = 2)
        Disposer.register(owner, history)
        val inspector = RepoContextViewInspector(history)
        val first = route(RepoContextRouteStatus.Accepted)
        val second = route(RepoContextRouteStatus.Duplicate)
        val third = route(RepoContextRouteStatus.Unavailable)

        try {
            history.record(first)
            history.record(second)
            inspector.setOpen(true)
            inspector.rows.selectedIndex = 0
            history.record(third)
            assertEquals(2, history.size)
            assertSame(second, history.getElementAt(0))
            assertSame(third, history.getElementAt(1))
            inspector.rows.selectedIndex = 1
            assertEquals(third.details(), inspector.details.text)
        } finally {
            Disposer.dispose(owner)
        }
        assertEquals(0, history.size)
        assertEquals("", inspector.details.text)
        history.record(first)
        assertEquals(0, history.size)
    }

    @Test
    fun `standalone history displays each evaluator set and send in order`() {
        val fixture = repoContextViewFixture("batch_send")
        val view = StandaloneViewFixture(fixture.getValue("view"))
        val step = fixture.getValue("steps").jsonArray.single().jsonObject
        val node = step.getValue("node").jsonPrimitive.content
        val event = step.getValue("event").jsonPrimitive.content
        val effects = view.dispatchJson(node, event, step["value"] ?: JsonNull)
        val replay = RepoContextViewObservation.StandaloneReplay(node, event, effects)

        assertEquals(listOf("set", "send"), replay.effects.map { it["op"] })
        assertEquals(step.getValue("trace").jsonArray.toList(), replay.details().lines().map(Json::parseToJsonElement))
    }

    private fun route(status: RepoContextRouteStatus) = RepoContextViewObservation.Route(
        "submit-question", "submit", 1, RepoContextRouteOutcome(status),
    )
}
