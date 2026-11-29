package com.github.btakita.agentdoc

import com.google.gson.GsonBuilder
import com.intellij.openapi.util.SystemInfo
import io.github.lazily.Context
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assume.assumeNotNull
import org.junit.Test
import java.awt.event.ActionEvent
import java.awt.event.InputEvent
import java.awt.event.KeyEvent
import java.nio.file.Files
import java.nio.file.Path
import javax.swing.JLabel
import javax.swing.JTextField
import javax.swing.KeyStroke
import javax.swing.SwingUtilities
import javax.swing.event.DocumentEvent
import javax.swing.event.DocumentListener

class RepoContextRealtimeViewTest {
    private val first = RepoContextLocation(Path.of("first.md"), 1, 2, "First", "heading")
    private val second = RepoContextLocation(Path.of("second.md"), 3, 5, "Second", "heading")
    private val gson = GsonBuilder().serializeNulls().create()

    @Test
    fun `Swing field replays the pinned fixture through committed edits and Enter`() {
        val fixture = repoContextViewFixture("field_change")
        lateinit var field: SwingReplayField
        SwingUtilities.invokeAndWait {
            field = SwingReplayField(fixture)
            field.assertState(fixture, emptyList())
        }

        val steps = fixture.getValue("steps").jsonArray
        assertEquals(listOf("change", "submit", "change"), steps.map { it.jsonObject.string("event") })
        for ((index, raw) in steps.withIndex()) {
            val step = raw.jsonObject
            assertEquals("input", step.string("node"))
            SwingUtilities.invokeAndWait {
                when (step.string("event")) {
                    "change" -> {
                        field.input.selectAll()
                        field.input.replaceSelection(step.string("value"))
                    }
                    // Enter posts this same ActionEvent to the JTextField listeners.
                    "submit" -> field.input.postActionEvent()
                    else -> error("Unexpected replay event")
                }
            }
            SwingUtilities.invokeAndWait {
                assertEquals("One semantic event per Swing edit or Enter", index + 1, field.observations.size)
                val observation = field.observations.last()
                assertEquals(step.string("node"), observation.node)
                assertEquals(step.string("event"), observation.event)
                field.assertState(step, observation.effects)
            }
        }
    }

    @Test
    fun `native Ask shortcut routes one host action across reconnect and rejected replays`() {
        val history = RepoContextViewHistory()
        val view = openRepoContextViewForTest(history)
        SwingUtilities.invokeAndWait { assertNativeRoute(view, history) }
    }

    private fun assertNativeRoute(view: RepoContextRealtimeView, history: RepoContextViewHistory) {
        val question = RepoContextQuestionAction.Source
        fun publish(rows: List<RepoContextLocation>, available: Boolean = true, reconnect: Boolean = false) {
            view.publish(rows, rows, mapOf(question.node to available), reconnect)
        }

        publish(listOf(first))
        assertEquals(1, view.relatedCount())
        var count = 0
        var captured: RepoContextViewEvent? = null
        lateinit var composer: RepoContextQuestionComposer
        composer = RepoContextQuestionComposer {
            captured = dispatchRepoContextQuestion(view, question, composer.editor.text) { count++ }
        }
        val draft = "Sensitive local draft"
        composer.editor.text = draft
        composer.submit.isEnabled = true
        val modifier = if (SystemInfo.isMac) InputEvent.META_DOWN_MASK else InputEvent.CTRL_DOWN_MASK
        val actionKey = composer.editor.inputMap.get(KeyStroke.getKeyStroke(KeyEvent.VK_ENTER, modifier))
        composer.editor.actionMap.get(actionKey)
            .actionPerformed(ActionEvent(composer.editor, ActionEvent.ACTION_PERFORMED, null))
        val accepted = checkNotNull(captured)
        assertEquals(draft, accepted.payload)
        assertEquals(1, count)

        publish(listOf(first, second))
        assertEquals(2, view.relatedCount())
        publish(listOf(first, second), reconnect = true)
        fun dispatch(event: RepoContextViewEvent, authorized: Boolean = true) =
            view.dispatch(event, authorizes = { authorized && it == question.action }) { count++ }.status

        assertEquals(RepoContextRouteStatus.Duplicate, dispatch(accepted))
        val current = view.event(question.node, "submit", draft)
        assertEquals(RepoContextRouteStatus.Stale, dispatch(current.copy(displayedRevision = accepted.displayedRevision)))
        assertEquals(RepoContextRouteStatus.Denied, dispatch(current, authorized = false))
        assertEquals(RepoContextRouteStatus.Conflict, dispatch(accepted.copy(payload = "different")))
        assertEquals(RepoContextRouteStatus.WrongInstance, dispatch(current.copy(instance = "another-explorer")))
        publish(listOf(first, second), available = false)
        assertEquals(RepoContextRouteStatus.Unavailable, dispatch(view.event(question.node, "submit", draft)))
        assertEquals(1, count)

        val entries = (0 until history.size).map(history::getElementAt)
        val routed = entries.filterIsInstance<RepoContextViewObservation.Route>()
        assertEquals(
            listOf(
                RepoContextRouteStatus.Accepted, RepoContextRouteStatus.Duplicate, RepoContextRouteStatus.Stale,
                RepoContextRouteStatus.Denied, RepoContextRouteStatus.Conflict, RepoContextRouteStatus.WrongInstance,
                RepoContextRouteStatus.Unavailable,
            ),
            routed.map { it.outcome.status },
        )
        assertEquals(accepted.displayedRevision, routed[1].displayedRevision)
        assertEquals("ask", routed.first().outcome.action)
        assertFalse(entries.joinToString("\n") { it.details() }.contains(draft))
        val projections = entries.filterIsInstance<RepoContextViewObservation.Projection>()
        assertEquals(
            listOf(
                RepoContextViewObservation.Projection.Kind.Attached, RepoContextViewObservation.Projection.Kind.Graph,
                RepoContextViewObservation.Projection.Kind.Revision, RepoContextViewObservation.Projection.Kind.Attached,
                RepoContextViewObservation.Projection.Kind.Revision,
            ),
            projections.map { it.kind },
        )
        assertEquals(listOf("related-count.text"), projections[1].changedProperties)
        assertEquals(listOf("submit-question.disabled"), projections.last().changedProperties)
    }

    @Test
    fun `native action fallback invokes its host callback`() {
        var count = 0
        val event = dispatchRepoContextQuestion(null, RepoContextQuestionAction.Source, "Draft") { count++ }
        assertEquals(null, event)
        assertEquals(1, count)
    }

    private inner class SwingReplayField(fixture: JsonObject) {
        private val view = StandaloneViewFixture(fixture.getValue("view"))
        val input = JTextField(fixture.getValue("signals").jsonObject.string("name"))
        private val caption = JLabel()
        val observations = mutableListOf<RepoContextViewObservation.StandaloneReplay>()
        private var pendingChange = false

        init {
            render()
            input.document.addDocumentListener(object : DocumentListener {
                override fun insertUpdate(event: DocumentEvent) = queueChange()
                override fun removeUpdate(event: DocumentEvent) = queueChange()
                override fun changedUpdate(event: DocumentEvent) = Unit
            })
            input.addActionListener { dispatch("submit", JsonNull) }
        }

        private fun queueChange() {
            if (pendingChange) return
            pendingChange = true
            // A replaceSelection can emit a remove and an insert. Dispatch the committed value once.
            SwingUtilities.invokeLater {
                pendingChange = false
                dispatch("change", JsonPrimitive(input.text))
            }
        }

        private fun dispatch(event: String, payload: JsonElement) {
            val effects = view.dispatchJson("input", event, payload)
            observations += RepoContextViewObservation.StandaloneReplay("input", event, effects)
            render()
        }

        private fun render() {
            val expressions = view.expressionsJson()
            caption.text = expressions.getValue("caption.text") as String
            caption.isVisible = expressions.getValue("caption.hidden") == false
        }

        fun assertState(expected: JsonObject, trace: List<Map<String, Any?>>) {
            val expressions = expected.getValue("expressions").jsonObject
            assertEquals(expected.getValue("signals"), json(view.signalsJson()))
            assertEquals(expressions, json(view.expressionsJson()))
            assertEquals(expected.getValue("chart"), json(view.chartJson()))
            assertEquals(expected.getValue("trace"), json(trace))
            assertEquals(expressions.string("caption.text"), caption.text)
            assertEquals(expressions.string("caption.hidden") == "false", caption.isVisible)
        }
    }

    private fun json(value: Any?): JsonElement = Json.parseToJsonElement(gson.toJson(value))
}

/** Use the same evaluator on the preview and the released binding, where View is Kotlin-internal. */
internal class StandaloneViewFixture(definition: JsonElement) {
    private val type = Class.forName("io.github.lazily.View")
    private val view = type.getField("Companion").get(null).let { companion ->
        companion.javaClass.getMethod("install", Context::class.java, JsonElement::class.java)
            .invoke(companion, Context(), definition)
    }

    fun signalsJson(): Any? = type.getMethod("signalsJson").invoke(view)
    fun chartJson(): Any? = type.getMethod("chartJson").invoke(view)

    @Suppress("UNCHECKED_CAST")
    fun expressionsJson(): Map<String, Any?> = type.getMethod("expressionsJson").invoke(view) as Map<String, Any?>

    @Suppress("UNCHECKED_CAST")
    fun dispatchJson(node: String, event: String, payload: JsonElement): List<Map<String, Any?>> =
        type.getMethod("dispatchJson", String::class.java, String::class.java, JsonElement::class.java)
            .invoke(view, node, event, payload) as List<Map<String, Any?>>
}

internal fun repoContextViewFixture(name: String): JsonObject {
    val root = System.getenv("LAZILY_SPEC_DIR")
    if (!System.getenv("AGENT_DOC_LAZILY_KT_DIR").isNullOrBlank()) {
        assertNotNull("Set LAZILY_SPEC_DIR to the pinned View fixture checkout", root)
    }
    assumeNotNull(root)
    val fixture = Path.of(checkNotNull(root), "conformance", "view", "$name.json")
    return Json.parseToJsonElement(Files.readString(fixture)).jsonObject
}

internal fun openRepoContextViewForTest(history: RepoContextViewHistory): RepoContextRealtimeView {
    val view = RepoContextRealtimeView.open(history)
    if (!System.getenv("AGENT_DOC_LAZILY_KT_DIR").isNullOrBlank()) {
        assertNotNull("The candidate must open the real Lazily Realtime View receiver", view)
    }
    assumeNotNull(view)
    return checkNotNull(view)
}

private fun JsonObject.string(key: String) = getValue(key).jsonPrimitive.content
