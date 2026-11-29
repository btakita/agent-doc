package com.github.btakita.agentdoc

import com.intellij.openapi.util.SystemInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeFalse
import org.junit.Test
import java.awt.GraphicsEnvironment
import java.awt.KeyboardFocusManager
import java.awt.event.ActionEvent
import java.awt.event.FocusAdapter
import java.awt.event.FocusEvent
import java.awt.event.InputEvent
import java.awt.event.InputMethodEvent
import java.awt.event.KeyEvent
import java.nio.file.Path
import java.text.AttributedString
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import javax.swing.DefaultListModel
import javax.swing.JFrame
import javax.swing.JList
import javax.swing.JPanel
import javax.swing.KeyStroke
import javax.swing.SwingUtilities
import javax.swing.text.DefaultEditorKit

class RepoContextQuestionComposerTest {
    @Test
    fun `question accepts multiline typing while submission is disabled`() = SwingUtilities.invokeAndWait {
        var submissions = 0
        val composer = RepoContextQuestionComposer { submissions++ }
        val editor = composer.editor
        assertSame(editor, composer.label.labelFor)

        fun type(text: String) {
            editor.actionMap.get(DefaultEditorKit.defaultKeyTypedAction)
                .actionPerformed(ActionEvent(editor, ActionEvent.ACTION_PERFORMED, text))
        }

        fun press(stroke: KeyStroke) {
            editor.actionMap.get(editor.inputMap.get(stroke))
                .actionPerformed(ActionEvent(editor, ActionEvent.ACTION_PERFORMED, null))
        }

        val modifier = if (SystemInfo.isMac) InputEvent.META_DOWN_MASK else InputEvent.CTRL_DOWN_MASK
        val submit = KeyStroke.getKeyStroke(KeyEvent.VK_ENTER, modifier)
        type("First line")
        press(KeyStroke.getKeyStroke(KeyEvent.VK_ENTER, 0))
        type("Second line")
        press(submit)
        assertEquals("First line\nSecond line", editor.text)
        assertEquals(0, submissions)

        composer.submit.isEnabled = true
        press(submit)
        assertEquals(1, submissions)
        composer.submit.isEnabled = false
        type(" edited")
        assertEquals("First line\nSecond line edited", editor.text)
    }

    @Test
    fun `submission clears only the unchanged draft`() = SwingUtilities.invokeAndWait {
        val composer = RepoContextQuestionComposer {}
        val capturedDraft = "  Original question  "
        composer.editor.text = "$capturedDraft\nNew details"
        composer.clearSubmittedDraft(capturedDraft)
        assertEquals("$capturedDraft\nNew details", composer.editor.text)

        composer.editor.text = capturedDraft
        composer.clearSubmittedDraft(capturedDraft)
        assertEquals("", composer.editor.text)
    }

    @Test
    fun `Ask and keyed row updates preserve the composing draft and caret`() = SwingUtilities.invokeAndWait {
        var submissions = 0
        val composer = RepoContextQuestionComposer { submissions++ }
        val editor = composer.editor
        val first = RepoContextLocation(Path.of("one.md"), 1, 1, "One", "heading")
        val second = RepoContextLocation(Path.of("two.md"), 2, 2, "Two", "heading")
        val model = DefaultListModel<RepoContextLocation>()
        val list = JList(model)
        val draft = "draft question"
        editor.text = draft
        editor.select(2, 7)
        val document = editor.document
        composer.submit.isEnabled = true
        fun composition(committed: Int) {
            val event = InputMethodEvent(
                editor, InputMethodEvent.INPUT_METHOD_TEXT_CHANGED,
                AttributedString("かな").iterator, committed, null, null,
            )
            editor.inputMethodListeners.forEach { it.inputMethodTextChanged(event) }
        }

        composition(0)
        setRepoContextRows("results", list, model, listOf(first, second))
        list.selectedIndex = 0
        setRepoContextRows("results", list, model, listOf(second.copy(), first.copy()))
        composer.submit.doClick(0)
        composer.clearSubmittedDraft(draft)
        assertSame(first, list.selectedValue)
        assertSame(second, model.get(0))
        assertSame(document, editor.document)
        assertEquals(draft, editor.text)
        assertEquals(2, editor.selectionStart)
        assertEquals(7, editor.selectionEnd)
        assertEquals(0, submissions)

        composition(2)
        composer.submit.doClick(0)
        assertEquals(1, submissions)
    }

    @Test
    fun `visible composer keeps focus while Explorer rows update`() {
        assumeFalse(GraphicsEnvironment.isHeadless())
        val focused = CountDownLatch(1)
        lateinit var composer: RepoContextQuestionComposer
        lateinit var window: JFrame
        val model = DefaultListModel<RepoContextLocation>()
        val list = JList(model)
        val first = RepoContextLocation(Path.of("one.md"), 1, 1, "One", "heading")
        val second = RepoContextLocation(Path.of("two.md"), 2, 2, "Two", "heading")
        SwingUtilities.invokeAndWait {
            composer = RepoContextQuestionComposer {}
            composer.editor.text = "saved draft"
            composer.editor.addFocusListener(object : FocusAdapter() {
                override fun focusGained(event: FocusEvent) = focused.countDown()
            })
            window = JFrame("Explorer focus test")
            window.contentPane = JPanel().apply { add(composer); add(list) }
            window.pack()
            window.isVisible = true
            composer.editor.requestFocusInWindow()
            setRepoContextRows("results", list, model, listOf(first))
        }
        try {
            assertTrue("Expected the composer to receive window focus", focused.await(5, TimeUnit.SECONDS))
            SwingUtilities.invokeAndWait {
                composer.editor.caretPosition = 4
                setRepoContextRows("results", list, model, listOf(second, first))
                assertSame(composer.editor, KeyboardFocusManager.getCurrentKeyboardFocusManager().focusOwner)
                assertEquals(4, composer.editor.caretPosition)
                assertEquals("saved draft", composer.editor.text)
            }
        } finally {
            SwingUtilities.invokeAndWait { window.dispose() }
        }
    }
}
