package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.AgentDocComponentOutline.ComponentItem
import com.github.btakita.agentdoc.AgentDocComponentOutline.ComponentSpan
import com.github.btakita.agentdoc.AgentDocComponentOutline.ItemKind
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.command.WriteCommandAction
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.EditorFactory
import com.intellij.openapi.editor.ex.DocumentEx
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.project.ProjectManager
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.testFramework.TestApplicationManager
import com.intellij.testFramework.UsefulTestCase
import java.nio.file.Files
import java.util.concurrent.Callable
import java.util.concurrent.TimeUnit

/**
 * Behavior that needs a real IntelliJ document and editor model. Runs in the platform test JVM
 * (`testExplorerTabLayout`) beside [RepoContextTabLayoutTest].
 */
class EditorModelPlatformTest : UsefulTestCase() {
    override fun runInDispatchThread() = true

    /**
     * A reload of a clean large buffer replaces the text without known hunks. Text the reload
     * adds before the caret must move the caret and its selection with the operator's text,
     * not leave them at their pre-reload absolute offsets.
     */
    fun testLargeReloadKeepsCaretAndSelectionOnTheirTextWhenHunksAreUnknown() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val factory = EditorFactory.getInstance()
        val before = largeText()
        assertTrue(before.length >= LARGE_EDITOR_VIEW_CHARS)
        val document = factory.createDocument(before)
        val editor = factory.createEditor(document, project)
        try {
            val target = before.indexOf("line 12000\n")
            editor.caretModel.primaryCaret.moveToOffset(target + 5)
            editor.caretModel.primaryCaret.setSelection(target, target + 5)
            val inserted = "an agent response the reload brought in\n".repeat(3)
            val after = inserted + before

            preserveOperatorEditorViewStateAcrossReloadUtil(project, document) {
                replaceWholeText(project, document, after)
            }

            val caret = editor.caretModel.primaryCaret
            assertEquals(after, document.text)
            assertEquals(target + inserted.length + 5, caret.offset)
            assertEquals(target + inserted.length, caret.selectionStart)
            assertEquals(target + inserted.length + 5, caret.selectionEnd)
            assertEquals("line ", document.getText(com.intellij.openapi.util.TextRange(caret.selectionStart, caret.selectionEnd)))
        } finally {
            factory.releaseEditor(editor)
        }
    }

    /** A reload that changes nothing before the caret leaves it where it was. */
    fun testLargeReloadAfterTheCaretLeavesItInPlace() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val factory = EditorFactory.getInstance()
        val before = largeText()
        val document = factory.createDocument(before)
        val editor = factory.createEditor(document, project)
        try {
            val target = before.indexOf("line 100\n")
            editor.caretModel.primaryCaret.moveToOffset(target)

            preserveOperatorEditorViewStateAcrossReloadUtil(project, document) {
                replaceWholeText(project, document, before + "appended on disk\n")
            }

            assertEquals(target, editor.caretModel.primaryCaret.offset)
        } finally {
            factory.releaseEditor(editor)
        }
    }

    fun testOutlineInstallRestartsOnlyWhenItemCountsChange() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val text = "<!-- agent:exchange -->\n## First\n## Second\n<!-- /agent:exchange -->\n"
        val document = EditorFactory.getInstance().createDocument(text)
        val store = ComponentOutlineStore()
        try {
            val span = spanOf(document.text)
            val first = ComponentItem(ItemKind.HEADING, "First", text.indexOf("## First"))
            val second = ComponentItem(ItemKind.HEADING, "Second", text.indexOf("## Second"))

            assertTrue("first install", store.install(document, listOf(span), listOf(listOf(first))))
            assertFalse("identical outline", store.install(document, listOf(span), listOf(listOf(first))))
            assertTrue(
                "an added item changes the fold count and the structure view",
                store.install(document, listOf(span), listOf(listOf(first, second))),
            )
            assertEquals(listOf(first, second), store.prepared(document).single().items)

            // Typing inside a heading or list row relabels it on every 120 ms refresh; a daemon
            // restart there would re-highlight the whole document per typing pause.
            val renamed = second.copy(label = "Renamed")
            assertFalse(
                "a relabel keeps the count, so no restart",
                store.install(document, listOf(span), listOf(listOf(first, renamed))),
            )
            assertEquals(
                "the relabel is still stored for hover tooltips and the structure view",
                listOf(first, renamed),
                store.prepared(document).single().items,
            )
            val retyped = renamed.copy(kind = ItemKind.LIST_ITEM)
            assertFalse(
                "a kind change with the same count is not a restart either",
                store.install(document, listOf(span), listOf(listOf(first, retyped))),
            )
            assertEquals(listOf(first, retyped), store.prepared(document).single().items)
            assertFalse(
                "an offset alone is not a structural change",
                store.install(
                    document,
                    listOf(span),
                    listOf(listOf(first, renamed.copy(offset = second.offset + 1))),
                ),
            )
            assertEquals(second.offset + 1, store.prepared(document).single().items[1].offset)
            assertTrue(
                "a removed item changes the fold count",
                store.install(document, listOf(span), listOf(listOf(first))),
            )
            assertEquals(listOf(first), store.prepared(document).single().items)
            assertTrue(
                "an item added back changes the fold count again",
                store.install(document, listOf(span), listOf(listOf(first, renamed.copy(offset = second.offset + 1)))),
            )

            val prefix = "moved\n"
            WriteCommandAction.runWriteCommandAction(project) { document.insertString(0, prefix) }
            val prepared = store.prepared(document).single()
            assertEquals(span.openStart + prefix.length, prepared.span.openStart)
            assertEquals(
                "item offsets follow their component between refreshes",
                listOf(first.offset + prefix.length, second.offset + 1 + prefix.length),
                prepared.items.map { it.offset },
            )
        } finally {
            store.clear()
        }
    }

    /**
     * The structure view rebuilds from its own PSI listener, and nothing orders that rebuild after
     * the background refresh that stores the item lists. The stored lists are used only when they
     * were counted at the document's current stamp; otherwise the live text is scanned, so labels,
     * new headings, and navigation offsets are never one edit old.
     */
    fun testStructureViewUsesStoredItemsOnlyAtTheirStamp() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val text = "<!-- agent:exchange -->\n## First\n## Second\n<!-- /agent:exchange -->\n"
        val document = EditorFactory.getInstance().createDocument(text)
        val store = ComponentOutlineStore()
        try {
            val span = spanOf(document.text)
            // Labels the live text does not contain: seeing them proves the stored lists were
            // used and the body was not scanned.
            val stored = listOf(
                ComponentItem(ItemKind.HEADING, "stored first", text.indexOf("## First")),
                ComponentItem(ItemKind.HEADING, "stored second", text.indexOf("## Second")),
            )
            store.install(document, listOf(span), listOf(stored))
            val atStamp = store.current(document)
            assertTrue("lists counted at the current stamp", atStamp.itemsCurrent)
            assertEquals(
                "current lists are used as stored, with no scan",
                listOf("stored first", "stored second"),
                structureLabels(document, atStamp),
            )

            // The operator relabels a heading and adds one. The refresh has not landed yet.
            WriteCommandAction.runWriteCommandAction(project) {
                val second = document.text.indexOf("## Second")
                document.replaceString(second, second + "## Second".length, "## Second edited")
                val close = document.text.indexOf("<!-- /agent:exchange -->")
                document.insertString(close, "## Third\n")
            }
            val stale = store.current(document)
            assertFalse("lists counted before the edit are stale", stale.itemsCurrent)
            assertEquals(
                "folding still reads the stored count until the refresh lands",
                2,
                store.prepared(document).single().items.size,
            )
            val live = AgentDocComponentStructureViewExtension.structure(document.charsSequence, stale)
                .single().items
            assertEquals(listOf("First", "Second edited", "Third"), live.map { it.label })
            assertEquals(
                "navigation offsets come from the live text",
                listOf("## First", "## Second edited", "## Third").map { document.text.indexOf(it) },
                live.map { it.offset },
            )

            // The refresh lands at the new stamp: its lists are used again.
            val refreshed = store.prepared(document).single().span
            val counted = AgentDocComponentOutline.items(document.charsSequence, refreshed, listOf(refreshed))
            store.install(document, listOf(refreshed), listOf(counted.map { it.copy(label = "refreshed " + it.label) }))
            val current = store.current(document)
            assertTrue(current.itemsCurrent)
            assertEquals(
                listOf("refreshed First", "refreshed Second edited", "refreshed Third"),
                structureLabels(document, current),
            )

            // An install with no item lists has no stamp for them, so they never count as current.
            store.remove(document)
            store.install(document, listOf(spanOf(document.text)), items = null)
            assertFalse(store.current(document).itemsCurrent)
            assertEquals(listOf("First", "Second edited", "Third"), structureLabels(document, store.current(document)))
        } finally {
            store.clear()
        }
    }

    private fun structureLabels(document: Document, outline: ComponentOutlineStore.Current): List<String> =
        AgentDocComponentStructureViewExtension.structure(document.charsSequence, outline).single().items.map { it.label }

    /**
     * A session document that is not open has no loaded Document. Explicit user actions classify
     * it from disk off the EDT; the EDT then answers from that classification without reading.
     */
    fun testClosedSessionFileIsClassifiedFromDiskOffTheEdt() {
        TestApplicationManager.getInstance()
        val dir = Files.createTempDirectory("agent-doc-session-files")
        try {
            val sessionPath = dir.resolve("session.md")
            val notePath = dir.resolve("note.md")
            Files.writeString(sessionPath, "---\nagent_doc_session: abc\n---\n<!-- agent:exchange -->\n<!-- /agent:exchange -->\n")
            Files.writeString(notePath, "# Plain note\n")
            val session = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(sessionPath)!!
            val note = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(notePath)!!
            assertNull(FileDocumentManager.getInstance().getCachedDocument(session))

            assertTrue("an unclassified closed file stays selectable", AgentDocSessionFiles.mayBeSessionDocument(session))
            assertTrue(AgentDocSessionFiles.mayBeSessionDocument(note))

            val pool = ApplicationManager.getApplication()
            assertTrue(pool.executeOnPooledThread(Callable { AgentDocSessionFiles.isSessionDocumentOffEdt(session) }).get(30, TimeUnit.SECONDS))
            assertFalse(pool.executeOnPooledThread(Callable { AgentDocSessionFiles.isSessionDocumentOffEdt(note) }).get(30, TimeUnit.SECONDS))

            assertNull("classification does not load the document", FileDocumentManager.getInstance().getCachedDocument(session))
            assertTrue("the EDT answers from the disk classification", AgentDocSessionFiles.isSessionDocument(session))
            assertFalse(AgentDocSessionFiles.isSessionDocument(note))
            assertFalse("a known non-session file is filtered out", AgentDocSessionFiles.mayBeSessionDocument(note))
        } finally {
            dir.toFile().deleteRecursively()
        }
    }

    private fun largeText(): String = buildString {
        var line = 0
        while (length < LARGE_EDITOR_VIEW_CHARS + 10_000) append("line ").append(line++).append('\n')
    }

    /** What `FileDocumentManager.reloadFromDisk` does to a clean buffer. */
    private fun replaceWholeText(project: com.intellij.openapi.project.Project, document: Document, text: String) {
        WriteCommandAction.runWriteCommandAction(project) {
            (document as DocumentEx).replaceText(text, document.modificationStamp + 1)
        }
    }

    private fun spanOf(text: String): ComponentSpan {
        val open = "<!-- agent:exchange -->"
        val close = "<!-- /agent:exchange -->"
        val closeStart = text.indexOf(close)
        return ComponentSpan("exchange", emptyMap(), 0, open.length, closeStart, closeStart + close.length)
    }
}
