package com.github.btakita.agentdoc

import com.intellij.openapi.editor.Document
import com.intellij.ui.components.JBTextArea
import com.intellij.ui.treeStructure.Tree
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.awt.Component
import java.awt.Container
import java.awt.Dimension
import java.awt.image.BufferedImage
import java.nio.file.Files
import javax.imageio.ImageIO
import java.lang.reflect.Proxy
import javax.swing.JButton
import javax.swing.JLabel
import javax.swing.JScrollPane
import javax.swing.JViewport
import javax.swing.tree.DefaultMutableTreeNode
import javax.swing.tree.DefaultTreeModel
import javax.swing.SwingUtilities

class RepoContextDocumentTreeTest {
    @Test
    fun `inline prompt stays inside the viewport and the submit button is below the editor`() =
        SwingUtilities.invokeAndWait {
            val composer = RepoContextQuestionComposer {}
            val tree = RepoContextInlinePromptTree(composer)
            val root = DefaultMutableTreeNode()
            val row = DefaultMutableTreeNode("A wide row ".repeat(30))
            root.add(row)
            tree.model = DefaultTreeModel(root)
            tree.isRootVisible = false
            val viewport = JViewport()
            viewport.setSize(320, 240)
            viewport.view = tree
            tree.setSize(1_100, 280)
            tree.putComposerUnder(row)
            tree.doLayout()
            composer.setSubmitLabel("Ask agent")
            composer.doLayout()

            assertTrue(composer.isVisible)
            assertTrue(composer.x + composer.width <= 320)
            assertTrue(composer.submit.y > composer.label.y)
            val editorPane = composer.components.filterIsInstance<JScrollPane>().single()
            assertTrue(composer.submit.y >= editorPane.y + editorPane.height)
            composer.editor.text = "A prompt that needs to wrap inside the narrower viewport. ".repeat(4)
            editorPane.doLayout()
            editorPane.viewport.doLayout()
            assertTrue(
                composer.editor.modelToView2D(composer.editor.document.length).y >
                    composer.editor.modelToView2D(0).y,
            )
            assertTrue(composer.editor.lineWrap && composer.editor.wrapStyleWord)
            assertEquals("Ask agent", composer.submit.text)

            viewport.setSize(220, 240)
            tree.layoutInViewport()
            assertTrue(composer.x + composer.width <= 220)
        }

    @Test
    fun `document labels and saved answers wrap to the viewport and keep their targets`() =
        SwingUtilities.invokeAndWait {
            var opened: DocumentPromptTarget? = null
            val view = RepoContextDocumentTree({}, { opened = it })
            val section = DocumentPromptTarget("section", "section", "Run", 1, 0, DocumentPromptAction.NAVIGATE)
            val queue = DocumentPromptTarget(
                "queue", "queue", "Verify the update in the active IntelliJ IDEA session before continuing.",
                2, 1, DocumentPromptAction.NAVIGATE, queueIcons = "🙋",
            )
            val prompt = DocumentPromptTarget(
                "prompt", "prompt", "Check the document after restarting IntelliJ IDEA.",
                3, 2, DocumentPromptAction.NAVIGATE, task = DocumentPromptTask("receipt", "answered"),
            )
            val body = "Match this token: ${"x".repeat(80)}\nOpen the response from its last line."
            val answer = DocumentPromptTarget("answer", "answer", "Answer", 4, 3, DocumentPromptAction.NAVIGATE, answerText = body)
            view.show(RepoContextDocumentOutline("revision", listOf(section, queue, prompt, answer)))
            val tree = tree(view)
            val viewport = tree.parent as JViewport
            fun size(width: Int) {
                viewport.extentSize = Dimension(width, 320)
                viewport.doLayout()
                tree.doLayout()
            }
            view.selectTarget(answer.id)
            val answerPath = tree.selectionPath
            val promptPath = answerPath.parentPath
            val queuePath = promptPath.parentPath

            size(900)
            val paths = listOf(queuePath, promptPath, answerPath)
            val wide = paths.map(tree::getPathBounds)
            size(200)
            val narrow = paths.map(tree::getPathBounds)
            narrow.zip(wide).forEach { (small, large) ->
                assertEquals(large.x, small.x)
                assertTrue("wrapped width exceeds viewport: $small", small.x + small.width <= 200)
                assertTrue("wrapping did not grow the row: $small, $large", small.height > large.height)
            }
            assertTrue(narrow[0].x < narrow[1].x)

            val queueRow = tree.getRowForPath(queuePath)
            val queueRenderer = tree.cellRenderer.getTreeCellRendererComponent(
                tree, queuePath.lastPathComponent, false, true, false, queueRow, false,
            )
            assertEquals("🙋", children(queueRenderer).filterIsInstance<JLabel>().single().text)
            assertEquals(queue.label, children(queueRenderer).filterIsInstance<JBTextArea>().single().text)
            val answerRow = tree.getRowForPath(answerPath)
            val answerRenderer = tree.cellRenderer.getTreeCellRendererComponent(
                tree, answerPath.lastPathComponent, true, false, true, answerRow, false,
            ) as Container
            answerRenderer.setSize(narrow[2].width, narrow[2].height)
            answerRenderer.doLayout()
            val rendered = children(answerRenderer).filterIsInstance<JBTextArea>().single()
            assertEquals(body, rendered.text)
            val lastLine = rendered.modelToView2D(rendered.document.length)
            assertTrue("last answer line is clipped: $lastLine", lastLine.maxY <= rendered.height)
            assertEquals(answerPath, tree.getPathForLocation(narrow[2].x + 1, narrow[2].y + narrow[2].height - 1))
            assertEquals(answer, view.selection)
            children(view).filterIsInstance<JButton>().single { it.text == "Open in editor" }.doClick()
            assertEquals(answer, opened)

            size(900)
            assertEquals(wide, paths.map(tree::getPathBounds))
            assertEquals(answer, view.selection)
        }

    @Test
    fun `pasting a clipboard image inserts a Markdown link relative to a nested session`() {
        val root = Files.createTempDirectory("explorer-paste-test")
        try {
            val session = Files.createDirectories(root.resolve("notes")).resolve("session.md")
            Files.writeString(session, "# Session")
            val image = BufferedImage(4, 4, BufferedImage.TYPE_INT_ARGB)
            image.setRGB(0, 0, 0xff1767a6.toInt())
            SwingUtilities.invokeAndWait {
                val composer = RepoContextQuestionComposer(
                    attachImage = { saveExplorerPromptImage(root, session, it) },
                    clipboardImage = { image },
                ) {}
                composer.editor.text = "Use this: "
                composer.editor.caretPosition = composer.editor.text.length
                composer.editor.paste()
                val text = composer.editor.text
                assertTrue(text, text.startsWith("Use this: ![Pasted image](../.agent-doc/explorer-attachments/prompt-"))
                val relative = text.substringAfter("](").removeSuffix(")")
                assertEquals(image.getRGB(0, 0), ImageIO.read(session.parent.resolve(relative).toFile()).getRGB(0, 0))
            }
        } finally {
            root.toFile().deleteRecursively()
        }
    }

    @Test
    fun `prompt splice preserves unsaved editor text and refuses concurrent changes`() {
        val previousEdit = "Draft still in the editor. 🧭\n"
        val buffer = StringBuilder("<!-- agent:exchange -->\n${previousEdit}<!-- /agent:exchange -->\n")
        var stamp = 1L
        val document = Proxy.newProxyInstance(
            Document::class.java.classLoader,
            arrayOf(Document::class.java),
        ) { _, method, arguments ->
            when (method.name) {
                "getModificationStamp" -> stamp
                "getTextLength" -> buffer.length
                "insertString" -> {
                    buffer.insert(arguments[0] as Int, arguments[1] as CharSequence)
                    stamp++
                    null
                }
                "replaceString" -> {
                    buffer.replace(arguments[0] as Int, arguments[1] as Int, arguments[2].toString())
                    stamp++
                    null
                }
                else -> error("Unexpected document operation: ${method.name}")
            }
        } as Document
        val target = buffer.indexOf("<!-- /agent:exchange -->")
        val originalStamp = stamp
        val originalEdit = RepoContextPromptEdit(target, "❯ First question\n", DocumentPromptAction.EXCHANGE)
        originalEdit.applyTo(document, originalStamp)
        assertEquals(
            "<!-- agent:exchange -->\n${previousEdit}❯ First question\n<!-- /agent:exchange -->\n",
            buffer.toString(),
        )
        assertThrows(IllegalStateException::class.java) { originalEdit.applyTo(document, originalStamp) }
        val quote = buffer.indexOf("First question")
        val revision = RepoContextPromptEdit(quote, "Revised question", DocumentPromptAction.NAVIGATE, quote + 14)
        revision.applyTo(document, stamp)
        assertTrue(buffer.toString().contains("❯ Revised question\n"))
        assertThrows(IllegalStateException::class.java) { revision.applyTo(document, originalStamp) }
    }

    @Test
    fun `a new response keeps the selected tracked item available for another question`() = SwingUtilities.invokeAndWait {
        val view = RepoContextDocumentTree({}, {})
        val root = DocumentPromptTarget("document", "document", "Document", 1, 0, DocumentPromptAction.EXCHANGE)
        val before = DocumentPromptTarget("18:old", "tracked:beta", "[#beta] Review next action", 2, 1, DocumentPromptAction.EXCHANGE)
        val after = before.copy(id = "77:new", line = 6)
        view.show(RepoContextDocumentOutline("before", listOf(root, before)))
        view.selectTarget(before.id)
        assertEquals(before, view.selection)

        view.show(RepoContextDocumentOutline("after", listOf(root, after)))
        assertEquals(after, view.selection)

        view.show(RepoContextDocumentOutline("ambiguous", listOf(root, after.copy(selectionKey = null))))
        assertNull(view.selection)
    }

    @Test
    fun `inline composer follows the selected row and keeps drafts through refreshes`() = SwingUtilities.invokeAndWait {
        val view = RepoContextDocumentTree({}, {})
        val alpha = DocumentPromptTarget("old-alpha", "tracked:alpha", "Repeated title", 1, 0, DocumentPromptAction.EXCHANGE)
        val beta = DocumentPromptTarget("old-beta", "tracked:beta", "Repeated title", 2, 0, DocumentPromptAction.SUBPROMPT)
        val navigation = DocumentPromptTarget("read", "tracked:read", "A status row", 3, 0, DocumentPromptAction.NAVIGATE)
        view.show(RepoContextDocumentOutline("before", listOf(alpha, beta, navigation)), "session-a")
        val tree = tree(view).apply { setSize(360, 500) }
        val composer = view.question
        view.selectTarget(beta.id)
        tree.doLayout()
        val betaBounds = tree.getPathBounds(tree.selectionPath)
        assertTrue(composer.isVisible)
        assertTrue(composer.y >= betaBounds.y + betaBounds.height)
        assertTrue(composer.x > betaBounds.x)
        composer.editor.text = "Beta keeps its draft."
        composer.editor.caretPosition = 5

        val refreshedBeta = beta.copy(id = "new-beta", line = 6)
        view.show(RepoContextDocumentOutline("after", listOf(alpha, refreshedBeta, navigation)), "session-a")
        tree.doLayout()
        assertEquals(refreshedBeta, view.selection)
        assertEquals("Beta keeps its draft.", composer.editor.text)
        assertEquals(5, composer.editor.caretPosition)

        val composerPath = tree.getPathForRow(tree.getRowForPath(tree.selectionPath) + 1)
        tree.selectionPath = composerPath
        assertEquals(navigation, view.selection)
        view.selectTarget(alpha.id)
        assertEquals("", composer.editor.text)
        composer.editor.text = "Alpha keeps its own draft."
        view.selectTarget(navigation.id)
        tree.doLayout()
        assertFalse(composer.isVisible)
        view.selectTarget(refreshedBeta.id)
        assertEquals("Beta keeps its draft.", composer.editor.text)
        view.selectTarget(alpha.id)
        assertEquals("Alpha keeps its own draft.", composer.editor.text)

        view.show(RepoContextDocumentOutline("after", listOf(alpha, refreshedBeta, navigation)), "session-b")
        assertEquals("", composer.editor.text)
        view.show(RepoContextDocumentOutline("after", listOf(alpha, refreshedBeta, navigation)), "session-a")
        assertEquals("Alpha keeps its own draft.", composer.editor.text)
    }

    @Test
    fun `running prompt opens for revision and keeps unsent work across a conflict`() = SwingUtilities.invokeAndWait {
        val view = RepoContextDocumentTree({}, {})
        val root = DocumentPromptTarget("document", "document", "Document", 1, 0, DocumentPromptAction.EXCHANGE)
        val running = DocumentPromptTarget(
            "task-old", "queue:old", "Review", 2, 1, DocumentPromptAction.NAVIGATE,
            task = DocumentPromptTask("receipt", "running"), editableDraft = "First version.",
        )
        view.show(RepoContextDocumentOutline("rev1", listOf(root, running)), "file")
        view.selectTarget(running.id)
        assertEquals("First version.", view.question.editor.text)
        assertEquals("Update prompt", view.promptControl?.label)

        view.question.editor.text = "Unsent change."
        val newer = running.copy(id = "task-new", selectionKey = "queue:new", editableDraft = "Changed elsewhere.")
        view.show(RepoContextDocumentOutline("rev2", listOf(root, newer)), "file")
        assertEquals(newer, view.selection)
        assertEquals("Unsent change.", view.question.editor.text)
        assertEquals("Reload prompt", view.promptControl?.label)
        view.reloadPromptRevision()
        assertEquals("Changed elsewhere.", view.question.editor.text)
        assertEquals("Changed elsewhere.", view.promptRevisionBase)

        view.question.editor.text = "More typing while the update was prepared."
        view.acceptPromptRevision("Sent text.", "Sent text.")
        val applied = newer.copy(editableDraft = "Sent text.")
        view.show(RepoContextDocumentOutline("rev3", listOf(root, applied)), "file")
        assertEquals("More typing while the update was prepared.", view.question.editor.text)
        assertEquals("Sent text.", view.promptRevisionBase)
        assertEquals("Update prompt", view.promptControl?.label)
    }

    @Test
    fun `document tree lowers the native Lazily view controls`() = SwingUtilities.invokeAndWait {
        val native = EditorDerivation { derivation, _ ->
            assertEquals("document_prompts", derivation)
            """
            {
                "revision": "revision",
                "nodes": [
                    {"id":"root","label":"Root","line":1,"depth":0,"action":"queue"},
                    {"id":"child","label":"Child","line":2,"depth":1,"action":"navigate",
                     "task":{"request_id":"receipt","state":"waiting","label":"Waiting for you"}}
                ],
                "view": {
                    "document_tab":"Document", "repository_tab":"Repository",
                    "follow_editor_caret":"Follow current line", "linked_documents":"Links",
                    "prompt_label":"New prompt", "prompt_actions":{
                        "queue":{"label":"Add prompt","hint":"Add here","disabled":false},
                        "navigate":{"label":"Navigation only","hint":"Open only","disabled":true}
                    }
                }
            }
            """.trimIndent()
        }
        val outline = RepoContextDocumentPrompts(native).outline("# Root")
        val explorer = RepoContextDocumentTree({}, {})
        explorer.show(outline)
        assertEquals("Follow current line", explorer.followEditorCaret.text)
        assertEquals("New prompt", explorer.question.label.text)
        assertEquals(DocumentPromptControl("Add prompt", "Add here", false), explorer.promptControl)
        assertEquals("Waiting for you", outline.targets.last().task?.label)
        explorer.selectTarget("child")
        assertTrue(explorer.promptControl!!.disabled)
        assertFalse(explorer.question.isVisible)
    }

    @Test
    fun `turning off caret following keeps manual tree navigation available`() = SwingUtilities.invokeAndWait {
        var opened: DocumentPromptTarget? = null
        val view = RepoContextDocumentTree({}, { opened = it })
        val root = DocumentPromptTarget("document", "document", "Document", 1, 0, DocumentPromptAction.EXCHANGE)
        val target = DocumentPromptTarget("target", "tracked:target", "Review", 4, 1, DocumentPromptAction.EXCHANGE)
        view.show(RepoContextDocumentOutline("revision", listOf(root, target)))

        assertTrue(view.followEditorCaret.isSelected)
        view.followEditorCaret.doClick()
        assertFalse(view.followEditorCaret.isSelected)
        assertEquals(root, view.selection)

        val tree = tree(view)
        tree.selectionPath = (0 until tree.rowCount).map(tree::getPathForRow)
            .single { it.lastPathComponent.toString() == target.label }
        assertEquals(target, view.selection)
        children(view).filterIsInstance<JButton>().single { it.text == "Open in editor" }.doClick()
        assertEquals(target, opened)
    }

    private fun tree(view: RepoContextDocumentTree): Tree =
        view.components.asSequence().flatMap(::children).filterIsInstance<Tree>().single()

    @Test
    fun `working task reveals its parent and rerenders status without a document edit`() = SwingUtilities.invokeAndWait {
        val view = RepoContextDocumentTree({}, {})
        val root = DocumentPromptTarget("document", "document", "Document", 1, 0, DocumentPromptAction.EXCHANGE)
        val parent = DocumentPromptTarget("target", "tracked:beta", "Review", 2, 1, DocumentPromptAction.EXCHANGE)
        fun task(state: String) =
            DocumentPromptTarget("task", "task", "Check the change", 4, 2, DocumentPromptAction.NAVIGATE, DocumentPromptTask("receipt", state))
        view.show(RepoContextDocumentOutline("same-revision", listOf(root, parent, task("submitted"))))
        val tree = tree(view)
        fun taskLabel(): String = (0 until tree.rowCount).asSequence()
            .map { tree.getPathForRow(it).lastPathComponent.toString() }
            .single { it.endsWith(" · Check the change") }
        view.selectTarget(parent.id)

        view.show(RepoContextDocumentOutline("same-revision", listOf(root, parent, task("running"))))
        assertEquals(parent, view.selection)
        assertEquals("Working · Check the change", taskLabel())

        view.show(RepoContextDocumentOutline("same-revision", listOf(root, parent, task("answered"))))
        assertEquals(parent, view.selection)
        assertEquals("Answered · Check the change", taskLabel())
    }

    @Test
    fun `a newly saved answer appears verbatim under its prompt and opens its response`() = SwingUtilities.invokeAndWait {
        val native = EditorDerivation { _, _ ->
            """
            {
                "revision": "answered",
                "nodes": [
                    {"id":"document","selection_key":"document","label":"Document","line":1,"depth":0,"action":"exchange"},
                    {"id":"prompt","selection_key":"prompt","label":"Check it","line":2,"depth":1,"action":"navigate",
                     "task":{"request_id":"receipt","state":"answered"}},
                    {"id":"answer","selection_key":"answer","label":"Answer","line":6,"depth":2,"action":"navigate",
                     "answer_text":"The instructions are in the ticket.\n\n<example>Open the description.</example>"}
                ]
            }
            """.trimIndent()
        }
        var opened: DocumentPromptTarget? = null
        val view = RepoContextDocumentTree({}, { opened = it })
        val answered = RepoContextDocumentPrompts(native).outline("source")
        val (root, prompt, answer) = answered.targets
        val running = prompt.copy(task = prompt.task?.copy(state = "running"))
        view.show(RepoContextDocumentOutline("running", listOf(root, running)))
        view.selectTarget(root.id)
        view.show(answered)

        val tree = tree(view).apply {
            setSize(600, 500)
            doLayout()
        }
        val row = (0 until tree.rowCount).single { tree.getPathForRow(it).lastPathComponent.toString() == "Answer" }
        val path = tree.getPathForRow(row)
        assertEquals("Answered · Check it", path.parentPath.lastPathComponent.toString())
        val renderer = tree.cellRenderer.getTreeCellRendererComponent(tree, path.lastPathComponent, false, false, true, row, false)
        assertEquals(
            "The instructions are in the ticket.\n\n<example>Open the description.</example>",
            children(renderer).filterIsInstance<JBTextArea>().single().text,
        )
        val answerHeight = tree.getPathBounds(path).height
        val promptHeight = tree.getPathBounds(path.parentPath).height
        assertTrue("Answer height $answerHeight should exceed prompt height $promptHeight", answerHeight > promptHeight)
        assertEquals(root, view.selection)
        tree.selectionPath = path
        assertEquals(answer, view.selection)
        assertFalse(view.question.isVisible)
        children(view).filterIsInstance<JButton>().single { it.text == "Open in editor" }.doClick()
        assertEquals(answer, opened)
    }

    private fun children(component: Component): Sequence<Component> = sequence {
        yield(component)
        if (component is Container) for (child in component.components) yieldAll(children(child))
    }
}
