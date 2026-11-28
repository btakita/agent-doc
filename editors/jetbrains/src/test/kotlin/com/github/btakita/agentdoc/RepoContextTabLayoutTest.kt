package com.github.btakita.agentdoc

import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.DataContext
import com.intellij.openapi.actionSystem.KeyboardShortcut
import com.intellij.openapi.actionSystem.ex.ActionUtil
import com.intellij.openapi.editor.EditorFactory
import com.intellij.openapi.editor.LogicalPosition
import com.intellij.openapi.project.ProjectManager
import com.intellij.testFramework.TestApplicationManager
import com.intellij.testFramework.UsefulTestCase
import com.intellij.ui.tree.ui.DefaultTreeUI
import com.intellij.ui.treeStructure.Tree
import java.awt.Container
import java.awt.event.InputEvent
import java.awt.event.KeyEvent
import javax.swing.JFrame
import javax.swing.KeyStroke
import javax.swing.JPanel
import javax.swing.SwingUtilities
import javax.swing.JViewport

class RepoContextTabLayoutTest : UsefulTestCase() {
    override fun runInDispatchThread() = true

    fun testCaretCheckboxStaysAtRightEdgeBesideBothTabs() {
        TestApplicationManager.getInstance()
        val document = RepoContextDocumentTree({}, {})
        val tabs = createRepoContextTabs(null, testRootDisposable, document, JPanel())
        val strip = tabs.component
        val caret = document.followEditorCaret
        for (width in listOf(340, 520)) {
            strip.setSize(width, 420)
            layoutTree(strip)

            val caretBounds = SwingUtilities.convertRectangle(caret.parent, caret.bounds, strip)
            assertEquals("checkbox uses its preferred width", caret.preferredSize.width, caretBounds.width)
            assertEquals(
                "checkbox reaches the right edge at width $width",
                strip.width - strip.insets.right,
                caretBounds.x + caretBounds.width,
            )
            for (tab in tabs.tabs) {
                val label = requireNotNull(tabs.getTabLabel(tab))
                val tabBounds = SwingUtilities.convertRectangle(label.parent, label.bounds, strip)
                assertTrue(
                    "${tab.text} shares the caret checkbox row: $tabBounds and $caretBounds",
                    tabBounds.maxY > caretBounds.y && caretBounds.maxY > tabBounds.y,
                )
                assertTrue(
                    "${tab.text} sits before the caret checkbox: $tabBounds and $caretBounds",
                    tabBounds.maxX <= caretBounds.x,
                )
            }
        }
    }

    fun testCtrlEnterIsAnIdeShortcutOnThePromptEditor() {
        TestApplicationManager.getInstance()
        var submits = 0
        val composer = RepoContextQuestionComposer { submits++ }
        val stroke = KeyStroke.getKeyStroke(KeyEvent.VK_ENTER, InputEvent.CTRL_DOWN_MASK)
        val action = ActionUtil.getActions(composer.editor).single { candidate ->
            candidate.shortcutSet.shortcuts.any { (it as? KeyboardShortcut)?.firstKeyStroke == stroke }
        }
        val event = AnActionEvent.createFromAnAction(action, null, "DocumentExplorer", DataContext.EMPTY_CONTEXT)

        action.actionPerformed(event)
        assertEquals(0, submits)
        composer.submit.isEnabled = true
        action.actionPerformed(event)
        assertEquals(1, submits)
    }

    fun testDocumentRowsWrapWithIntelliJTreeIndents() {
        TestApplicationManager.getInstance()
        val view = RepoContextDocumentTree({}, {})
        val root = DocumentPromptTarget("root", "root", "Run", 1, 0, DocumentPromptAction.NAVIGATE)
        val parent = DocumentPromptTarget("parent", "parent", "Follow-ups", 2, 1, DocumentPromptAction.NAVIGATE)
        val queue = DocumentPromptTarget(
            "task", "task", "Verify the Explorer in the active JetBrains session after installing the update.",
            3, 2, DocumentPromptAction.NAVIGATE, queueIcons = "🙋",
        )
        view.show(RepoContextDocumentOutline("revision", listOf(root, parent, queue)))
        val pane = view.components.filterIsInstance<javax.swing.JScrollPane>().single()
        val viewport: JViewport = pane.viewport
        val tree = viewport.view as Tree
        tree.setUI(DefaultTreeUI())
        view.selectTarget(queue.id)
        val path = tree.selectionPath

        view.setSize(700, 300)
        layoutTree(view)
        val wide = tree.getPathBounds(path)
        view.setSize(210, 300)
        layoutTree(view)
        val narrow = tree.getPathBounds(path)

        assertEquals(wide.x, narrow.x)
        assertTrue("nested task keeps its tree indent", narrow.x > tree.getPathBounds(path.parentPath).x)
        assertTrue("wrapped bounds fit the viewport: $narrow", narrow.maxX <= viewport.extentSize.width)
        assertTrue("wrapped height grows as the pane narrows: $wide, $narrow", narrow.height > wide.height)
        assertEquals(queue, view.selection)
    }

    fun testOpeningFollowsTheInvokingEditorWhenItsOutlineArrives() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val factory = EditorFactory.getInstance()
        val document = factory.createDocument("Run\nFirst follow-up\nVerify the Explorer")
        val invokingEditor = factory.createEditor(document, project)
        try {
            val run = DocumentPromptTarget("run", "run", "Run", 1, 0, DocumentPromptAction.QUEUE, endLine = 3)
            val first = DocumentPromptTarget("first", "first", "First follow-up", 2, 1, DocumentPromptAction.EXCHANGE)
            val followUp = first.copy(id = "verify", selectionKey = "verify", label = "Verify the Explorer", line = 3)
            val outline = RepoContextDocumentOutline("current", listOf(run, first, followUp))
            lateinit var caretSync: RepoContextCaretSync
            val tree = RepoContextDocumentTree({}, {}, onTreeSelection = { caretSync.cancelOpeningFollow() })
            caretSync = RepoContextCaretSync(
                project, testRootDisposable, canFollow = { false },
                canFollowOnOpen = { tree.followEditorCaret.isSelected }, selectTarget = tree::selectTarget,
            )
            invokingEditor.caretModel.moveToLogicalPosition(LogicalPosition(2, 0))
            caretSync.openAtCaret(invokingEditor)

            tree.show(outline)
            assertEquals(run, tree.selection)
            caretSync.show(document, document.modificationStamp - 1, outline)
            assertEquals(run, tree.selection)
            caretSync.show(document, document.modificationStamp, outline)
            assertEquals(followUp, tree.selection)

            tree.followEditorCaret.isSelected = false
            tree.selectTarget(first.id)
            caretSync.openAtCaret(invokingEditor)
            assertEquals(first, tree.selection)

            tree.followEditorCaret.isSelected = true
            caretSync.clear()
            caretSync.openAtCaret(invokingEditor)
            tree.selectTarget(run.id)
            caretSync.show(document, document.modificationStamp, outline)
            assertEquals(run, tree.selection)
        } finally {
            factory.releaseEditor(invokingEditor)
        }
    }

    fun testStripeReopenFollowsCurrentCaretAndActionKeepsInvokingSplit() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val factory = EditorFactory.getInstance()
        val document = factory.createDocument("Run\nFirst follow-up\nVerify the Explorer")
        val selectedEditor = factory.createEditor(document, project)
        val invokingEditor = factory.createEditor(document, project)
        val frame = JFrame()
        try {
            val run = DocumentPromptTarget("run", "run", "Run", 1, 0, DocumentPromptAction.QUEUE, endLine = 3)
            val first = DocumentPromptTarget("first", "first", "First follow-up", 2, 1, DocumentPromptAction.EXCHANGE)
            val followUp = first.copy(id = "verify", selectionKey = "verify", label = "Verify the Explorer", line = 3)
            val outline = RepoContextDocumentOutline("current", listOf(run, first, followUp))
            val tree = RepoContextDocumentTree({}, {})
            val caretSync = RepoContextCaretSync(
                project, testRootDisposable, canFollow = { false },
                canFollowOnOpen = { tree.followEditorCaret.isSelected }, selectTarget = tree::selectTarget,
            )
            tree.show(outline)
            caretSync.show(document, document.modificationStamp, outline)
            caretSync.observeWindowVisibility(tree) { caretSync.openAtCaret(selectedEditor) }
            frame.contentPane.add(tree)
            frame.setSize(480, 320)

            selectedEditor.caretModel.moveToLogicalPosition(LogicalPosition(1, 0))
            frame.isVisible = true
            assertEquals(first, tree.selection)

            frame.isVisible = false
            selectedEditor.caretModel.moveToLogicalPosition(LogicalPosition(2, 0))
            assertEquals(first, tree.selection)
            frame.isVisible = true
            assertEquals(followUp, tree.selection)

            frame.isVisible = false
            tree.followEditorCaret.isSelected = false
            selectedEditor.caretModel.moveToLogicalPosition(LogicalPosition(1, 0))
            frame.isVisible = true
            assertEquals(followUp, tree.selection)

            frame.isVisible = false
            tree.followEditorCaret.isSelected = true
            caretSync.showFromExplorerAction({ ready ->
                frame.isVisible = true
                assertEquals(followUp, tree.selection)
                ready.run()
            }) { caretSync.openAtCaret(invokingEditor) }
            assertEquals(run, tree.selection)
        } finally {
            frame.dispose()
            factory.releaseEditor(invokingEditor)
            factory.releaseEditor(selectedEditor)
        }
    }

    private fun layoutTree(container: Container) {
        container.doLayout()
        container.components.filterIsInstance<Container>().forEach(::layoutTree)
    }
}
