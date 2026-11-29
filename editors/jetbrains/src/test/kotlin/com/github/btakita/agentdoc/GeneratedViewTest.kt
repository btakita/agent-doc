package com.github.btakita.agentdoc

import com.google.gson.JsonArray
import com.google.gson.JsonObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertSame
import org.junit.Test
import java.awt.event.InputMethodEvent
import java.text.AttributedString
import javax.swing.DefaultListModel
import javax.swing.JList
import javax.swing.SwingUtilities

class GeneratedViewTest {
    @Test
    fun `a keyed update retains the composer caret and selection and one click routes once`() = SwingUtilities.invokeAndWait {
        val panel = GeneratedView()
        var runs = 0
        lateinit var submitted: GeneratedViewEvent
        val composer = RepoContextQuestionComposer {
            submitted = panel.event("submit", "submit", "draft text")
            if (panel.route(submitted) { it == "ask" } == GeneratedView.Outcome.ACCEPTED) runs++
        }
        composer.submit.isEnabled = true
        val field = composer.editor
        field.text = "draft text"
        field.select(2, 5)
        val rows = DefaultListModel<String>()
        val list = JList(rows)
        panel.publish("sample.md", body("first", "second"))
        reconcileViewRows(list, rows, panel.children("rows")) { it }
        list.selectedIndex = 1

        val composing = InputMethodEvent(field, InputMethodEvent.INPUT_METHOD_TEXT_CHANGED,
            AttributedString("x").iterator, 0, null, null)
        field.inputMethodListeners.forEach { it.inputMethodTextChanged(composing) }
        panel.publish("sample.md", body("second", "third", "first"))
        reconcileViewRows(list, rows, panel.children("rows")) { it }

        assertEquals(listOf("second", "third", "first"), (0 until rows.size()).map(rows::get))
        assertEquals("second", list.selectedValue)
        assertSame(field, composer.editor)
        assertEquals("draft text", field.text)
        assertEquals(2, field.selectionStart)
        assertEquals(5, field.selectionEnd)
        composer.submit.doClick(0)
        assertEquals(0, runs)

        val commit = InputMethodEvent(field, InputMethodEvent.INPUT_METHOD_TEXT_CHANGED, null, 0, null, null)
        field.inputMethodListeners.forEach { it.inputMethodTextChanged(commit) }
        composer.submit.doClick(0)
        assertEquals(1, runs)
        panel.publish("sample.md", body("second"))
        assertEquals(GeneratedView.Outcome.DUPLICATE, panel.route(submitted) { error("replayed") })
        assertEquals(GeneratedView.Outcome.CONFLICT, panel.route(submitted.copy(payload = "edited")) { error("conflict") })
        assertEquals(1, runs)
    }

    @Test
    fun `session switches retire displayed actions`() {
        val panel = GeneratedView()
        panel.publish("first.md", body("first"))
        val first = panel.event("submit", "submit", "draft", "receipt")
        assertEquals(GeneratedView.Outcome.ACCEPTED, panel.route(first) { it == "ask" })
        panel.publish("second.md", body("first"))
        assertNotEquals(first.instance, panel.event("submit", "submit").instance)
        assertEquals(GeneratedView.Outcome.WRONG_INSTANCE, panel.route(first) { error("wrong session") })
        assertFalse(panel.accepts("first", "activate", "ask"))
    }

    private fun body(vararg rows: String): JsonObject = JsonObject().apply {
        add("definition", JsonObject().apply {
            addProperty("id", "example")
            add("nodes", JsonObject().apply {
                add("rows", JsonObject().apply {
                    add("children", JsonArray().apply { rows.forEach(::add) })
                })
                add("submit", JsonObject())
            })
        })
        add("actions", JsonObject().apply {
            add("submit", JsonObject().apply { addProperty("submit", "ask") })
        })
        add("bindings", JsonObject())
    }
}
