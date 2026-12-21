package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.AgentDocComponentOutline.ComponentItem
import com.github.btakita.agentdoc.AgentDocComponentOutline.ComponentSpan
import com.github.btakita.agentdoc.AgentDocComponentOutline.ItemKind
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.command.WriteCommandAction
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.editor.EditorFactory
import com.intellij.openapi.editor.HighlighterColors
import com.intellij.openapi.editor.colors.EditorColorsManager
import com.intellij.openapi.editor.ex.DocumentEx
import com.intellij.openapi.editor.ex.EditorEx
import com.intellij.openapi.editor.ex.util.EmptyEditorHighlighter
import com.intellij.openapi.editor.ex.util.LexerEditorHighlighter
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileTypes.SyntaxHighlighter
import com.intellij.openapi.project.Project
import com.intellij.openapi.project.ProjectManager
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.testFramework.TestApplicationManager
import com.intellij.testFramework.UsefulTestCase
import java.awt.Dimension
import java.io.File
import java.net.URLClassLoader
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
     * `#q-0f1fb52c0822`: an `agent:status` write above the operator in a large session document
     * keeps the caret on its character and the caret's screen row. The large-document path used
     * to put back the pre-edit scroll pixel, so a status that grew or shrank above the viewport
     * moved the visible text, and the caret on it, by that height.
     */
    fun testLargeStatusWriteKeepsCaretAndItsScreenRow() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val before = largeStatusSession(statusParagraphs = 120)
        val grown = before
            .replace("<!-- status:sync -->\n", "📤 Queue handoff: 1 reported item.\n<!-- status:sync -->\n")
            .replace("Status paragraph 119 ", "Status paragraph 119 changed " + "y".repeat(900) + " ")
        val shrunk = largeStatusSession(statusParagraphs = 90)
        assertTrue(before.length >= LARGE_EDITOR_VIEW_CHARS)
        for (after in listOf(grown, shrunk)) {
            val hunks = remoteEditorApplyHunksUtil(before, after)
            for (anchor in listOf("- queue row 20 ", "exchange line 300 ")) {
                withFileBackedEditor(project, before) { document, editor ->
                    val caretAt = before.indexOf(anchor) + 3
                    editor.caretModel.moveToOffset(caretAt)
                    editor.scrollingModel.scrollToCaret(com.intellij.openapi.editor.ScrollType.CENTER)
                    val screenRow = caretScreenY(editor)

                    installCheapHighlighterForLargeRemoteApply(project, document)
                    runRemoteUpdateCommand(project, document) {
                        preserveOperatorEditorViewStateUtil(project, document, hunks) {
                            applyPreparedDocumentHunks(document, hunks)
                        }
                    }

                    assertEquals(after, document.text)
                    assertEquals(after.indexOf(anchor) + 3, editor.caretModel.offset)
                    assertEquals("caret screen row for $anchor", screenRow, caretScreenY(editor))
                }
            }
        }
    }

    /** A caret reading the status itself stays on its character between the rewritten lines. */
    fun testLargeStatusWriteKeepsACaretInsideTheStatusOnItsCharacter() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val before = largeStatusSession(statusParagraphs = 120)
        val after = before
            .replace("<!-- status:sync -->\n", "📤 Queue handoff: 1 reported item.\n<!-- status:sync -->\n")
            .replace("Status paragraph 119 ", "Status paragraph 119 changed ")
        val hunks = remoteEditorApplyHunksUtil(before, after)
        withFileBackedEditor(project, before) { document, editor ->
            val anchor = "Status paragraph 60 "
            editor.caretModel.moveToOffset(before.indexOf(anchor) + 3)
            editor.scrollingModel.scrollToCaret(com.intellij.openapi.editor.ScrollType.CENTER)
            val screenRow = caretScreenY(editor)

            runRemoteUpdateCommand(project, document) {
                preserveOperatorEditorViewStateUtil(project, document, hunks) {
                    applyPreparedDocumentHunks(document, hunks)
                }
            }

            assertEquals(after.indexOf(anchor) + 3, editor.caretModel.offset)
            assertEquals(screenRow, caretScreenY(editor))
        }
    }

    /** A clean large buffer reloaded with a taller status keeps the caret's screen row too. */
    fun testLargeReloadWithATallerStatusKeepsTheCaretScreenRow() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val before = largeStatusSession(statusParagraphs = 90)
        val after = largeStatusSession(statusParagraphs = 120)
        withFileBackedEditor(project, before) { document, editor ->
            val anchor = "- queue row 20 "
            editor.caretModel.moveToOffset(before.indexOf(anchor) + 3)
            editor.scrollingModel.scrollToCaret(com.intellij.openapi.editor.ScrollType.CENTER)
            val screenRow = caretScreenY(editor)

            preserveOperatorEditorViewStateAcrossReloadUtil(project, document) {
                replaceWholeText(project, document, after)
            }
            com.intellij.testFramework.PlatformTestUtil.dispatchAllEventsInIdeEventQueue()

            assertEquals(after.indexOf(anchor) + 3, editor.caretModel.offset)
            assertEquals(screenRow, caretScreenY(editor))
        }
    }

    /**
     * Caret hijack: a queue claim/start write rewrites a row ABOVE the operator inside the same
     * `agent:run` and appends to `agent:exchange` below them, in one write. The operator is
     * typing a new row at the bottom of `agent:run`. The caret must stay on the character it was
     * on, whichever path installs the write: prepared hunks or a whole-text reload.
     */
    fun testQueueClaimAboveTheCaretWithAnExchangeAppendKeepsTheCaretOnItsCharacter() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val before = largeQueueSession()
        assertTrue(before.length >= LARGE_EDITOR_VIEW_CHARS)
        val typed = "- operator typing a new row"
        val writes = queueClaimWrites(before)
        for ((label, after) in writes) {
            val expected = after.indexOf(typed) + typed.length
            val hunks = remoteEditorApplyHunksUtil(before, after)
            assertEquals(after, applyDocumentHunks(before, hunks))
            withFileBackedEditor(project, before) { document, editor ->
                editor.caretModel.moveToOffset(before.indexOf(typed) + typed.length)
                editor.scrollingModel.scrollToCaret(com.intellij.openapi.editor.ScrollType.CENTER)
                runRemoteUpdateCommand(project, document) {
                    preserveOperatorEditorViewStateUtil(project, document, hunks) {
                        applyPreparedDocumentHunks(document, hunks)
                    }
                }
                assertEquals(after, document.text)
                assertEquals("prepared hunks: $label", expected, editor.caretModel.offset)
            }
            withFileBackedEditor(project, before) { document, editor ->
                editor.caretModel.moveToOffset(before.indexOf(typed) + typed.length)
                editor.scrollingModel.scrollToCaret(com.intellij.openapi.editor.ScrollType.CENTER)
                preserveOperatorEditorViewStateAcrossReloadUtil(project, document) {
                    replaceWholeText(project, document, after)
                }
                com.intellij.testFramework.PlatformTestUtil.dispatchAllEventsInIdeEventQueue()
                assertEquals(after, document.text)
                assertEquals("reload: $label", expected, editor.caretModel.offset)
            }
        }
    }

    /**
     * Caret hijack on a backlog write (sdk-dev.md, 2026-12-21): the backlog mirror inserts a
     * `⛔ [#wait-pr534-6]` row directly above the `⛔ [#wait-pr534]` row the operator's caret is
     * on, and the two rows share a 50-character prefix. On a file-backed editor the caret, at the
     * start of its row or inside the shared prefix, must stay on its row.
     */
    fun testBacklogMirrorRowInsertedAboveTheCaretRowKeepsTheCaretOnItsRow() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val operatorRow = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534] [#q-2694a889830b] follow-up: rewards guides"
        val before = largeQueueSession().replace(
            "\n- operator typing a new row\n\n",
            "\n$operatorRow\n- ### 🔒 [#q-2694a889830b] follow-up: human: decide signup steps\n\n",
        )
        assertTrue(before.length >= LARGE_EDITOR_VIEW_CHARS)
        val agentRow = "- ### ⛔ ⟦blocked by until-pr-merged⟧ [#wait-pr534-6] [#q-10eb41830a02] follow-up: verify anchor\n"
        val after = before.replace("\n$operatorRow\n", "\n$agentRow$operatorRow\n")
        val rowStart = before.indexOf("\n$operatorRow\n") + 1
        val afterRowStart = after.indexOf("\n$operatorRow\n") + 1
        val hunks = remoteEditorApplyHunksUtil(before, after)
        assertEquals(after, applyDocumentHunks(before, hunks))
        for (column in listOf(0, 20, 49)) {
            withFileBackedEditor(project, before) { document, editor ->
                editor.caretModel.moveToOffset(rowStart + column)
                editor.scrollingModel.scrollToCaret(com.intellij.openapi.editor.ScrollType.CENTER)
                runRemoteUpdateCommand(project, document) {
                    preserveOperatorEditorViewStateUtil(project, document, hunks) {
                        applyPreparedDocumentHunks(document, hunks)
                    }
                }
                assertEquals(after, document.text)
                assertEquals("caret at column $column", afterRowStart + column, editor.caretModel.offset)
            }
        }
    }

    /** Each queue write the coordinator makes while the operator types a new row below it. */
    private fun queueClaimWrites(before: String): List<Pair<String, String>> {
        val exchangeClose = "<!-- agent:boundary:cursorhijack -->\n<!-- /agent:exchange -->"
        val append = "### Re: claimed row 12\n\n" + "worker report line\n".repeat(80) + "\n"
        val claimed = before
            .replace("- 📥 [#q-row12] pending row 12\n", "- ⏳ [#q-row12] pending row 12 (claimed by worker-1 at 12:35)\n")
        val shrunk = before
            .replace("- 📥 [#q-row12] pending row 12\n", "")
            .replace("- 📥 [#q-row13] pending row 13\n", "")
        return listOf(
            "claim grows a row" to claimed.replace(exchangeClose, append + exchangeClose),
            "claim removes rows" to shrunk.replace(exchangeClose, append + exchangeClose),
            "claim only" to claimed,
            // One small prefix/suffix span holds the caret: a finished tree's line above and a
            // follow-up row below the operator (the 2026-12-20 12:36 split at `todo: `).
            "two sites around the caret" to before
                .replace(
                    "  - closed child 3 todo: tracked_work_missing_todo_backlink\n",
                    "  - closed child 3 todo: (approved) tracked_work_missing_todo_backlink\n",
                )
                .replace("\n\n<!-- /agent:run -->", "\n\n- 📥 [#q-follow] follow-up row\n<!-- /agent:run -->"),
            "claim and follow-up around the caret" to claimed
                .replace("\n\n<!-- /agent:run -->", "\n\n- 📥 [#q-follow] follow-up row\n<!-- /agent:run -->")
                .replace(exchangeClose, append + exchangeClose),
            "row rewrite in a closed tree" to before.replace(
                "  - closed child 3 todo: tracked_work_missing_todo_backlink\n",
                "  - closed child 3 todo: tracked_work_missing_todo_backlink approved: yes\n",
            ).replace(exchangeClose, append + exchangeClose),
        )
    }

    private fun largeQueueSession(): String = buildString {
        append("---\nagent_doc_session: cursor-hijack\n---\n\n")
        append("## Status <!-- agent:status patch=replace -->\nidle\n<!-- /agent:status -->\n\n")
        append("## Run <!-- agent:run id=\"main\" subagents go -->\n")
        append("- 🗑️ [#q-closed] finished tree\n")
        for (i in 0 until 6) append("  - closed child ").append(i).append(" todo: tracked_work_missing_todo_backlink\n")
        for (i in 0 until 20) append("- 📥 [#q-row").append(i).append("] pending row ").append(i).append('\n')
        append("\n- operator typing a new row\n\n")
        append("<!-- /agent:run -->\n\n## Exchange <!-- agent:exchange patch=append -->\n")
        var line = 0
        while (length < LARGE_EDITOR_VIEW_CHARS + 50_000) append("exchange line ").append(line++).append(" body text\n")
        append("<!-- agent:boundary:cursorhijack -->\n<!-- /agent:exchange -->\n")
    }

    private fun largeStatusSession(statusParagraphs: Int): String = buildString {
        append("---\nagent_doc_session: status-caret\n---\n\n")
        append("## Status <!-- agent:status patch=replace sync=\"##sync-release\" -->\n\n<!-- status:sync -->\n")
        for (i in 0 until statusParagraphs) {
            append("Status paragraph ").append(i).append(' ').append("x".repeat(400)).append("\n\n")
        }
        append("<!-- /status:sync -->\n<!-- /agent:status -->\n\n")
        append("## Run <!-- agent:run id=\"main\" -->\n")
        for (i in 0 until 40) append("- queue row ").append(i).append(" operator text\n")
        append("<!-- /agent:run -->\n\n## Exchange <!-- agent:exchange -->\n")
        var line = 0
        while (length < LARGE_EDITOR_VIEW_CHARS + 50_000) append("exchange line ").append(line++).append(" body text\n")
        append("<!-- /agent:exchange -->\n")
    }

    private fun withFileBackedEditor(project: Project, text: String, block: (Document, Editor) -> Unit) {
        val dir = Files.createTempDirectory("agent-doc-status-caret")
        try {
            val path = dir.resolve("session.md")
            Files.writeString(path, text)
            val file = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(path)
                ?: error("VFS did not see $path")
            val document = FileDocumentManager.getInstance().getDocument(file)
                ?: error("no document for ${file.path}")
            val editor = EditorFactory.getInstance().createEditor(document, project, file, false)
            try {
                prepareVisibleEditor(editor, softWraps = true)
                installMarkdownHighlighter(editor)
                block(document, editor)
            } finally {
                EditorFactory.getInstance().releaseEditor(editor)
            }
        } finally {
            dir.toFile().deleteRecursively()
        }
    }

    /** What CrdtReplicaManager's remote apply runs: one undoable command, then the queued EDT work. */
    private fun runRemoteUpdateCommand(project: Project, document: Document, body: () -> Unit) {
        com.intellij.openapi.command.CommandProcessor.getInstance().executeCommand(
            project,
            { ApplicationManager.getApplication().runWriteAction { body() } },
            "Agent Doc CRDT Remote Update",
            null,
            com.intellij.openapi.command.UndoConfirmationPolicy.DEFAULT,
            document,
        )
        com.intellij.testFramework.PlatformTestUtil.dispatchAllEventsInIdeEventQueue()
    }

    private fun caretScreenY(editor: Editor): Int =
        editor.visualLineToY(editor.caretModel.visualPosition.line) - editor.scrollingModel.verticalScrollOffset

    fun testComponentCloseHintIsInlineAndOnlyReplacedWhenItsLabelChanges() {
        TestApplicationManager.getInstance()
        val factory = EditorFactory.getInstance()
        val text = "<!-- agent:run id=first -->\n<!-- /agent:run -->\n"
        val document = factory.createDocument(text)
        val editor = factory.createEditor(document, ProjectManager.getInstance().defaultProject)
        try {
            val close = NativePatching.VisualToken(
                "component_close",
                text.indexOf("<!-- /agent:run"),
                text.length - 1,
                "agent:run id=\"first\"",
            )
            fun hints() = editor.inlayModel.getInlineElementsInRange(close.end, close.end)

            ComponentCloseHints.refresh(editor, listOf(close))
            val first = hints().single()
            ComponentCloseHints.refresh(editor, listOf(close))
            assertSame(first, hints().single())
            assertEquals(text, document.text)

            ComponentCloseHints.refresh(editor, listOf(close.copy(openingContext = "agent:run id=\"updated\"")))
            assertFalse(first.isValid)
            assertEquals(1, hints().size)

            ComponentCloseHints.refresh(editor, listOf(close.copy(openingContext = null)))
            assertEmpty(hints())
        } finally {
            ComponentCloseHints.clear(editor)
            factory.releaseEditor(editor)
        }
    }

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
     * `#outlinepinsdocument` (2026-12-11): an installed outline must not keep its document alive.
     * Its range markers strongly reference the document; held as the value of a weak-keyed map
     * they pinned the key, so every session document the visual refresh ever parsed stayed
     * reachable with its text and PSI (5,000 outline entries, 16 GB heap 90 % full).
     */
    fun testInstalledOutlineDoesNotPinItsDocument() {
        TestApplicationManager.getInstance()
        val store = ComponentOutlineStore()
        try {
            val dropped = installOutlineOnUnreachableDocument(store)
            var collected = false
            for (attempt in 0 until 100) {
                System.gc()
                if (dropped.get() == null) {
                    collected = true
                    break
                }
                // Allocation pressure helps a lazy collector clear the weak reference.
                @Suppress("UNUSED_VARIABLE")
                val pressure = ByteArray(1 shl 20)
                Thread.sleep(10)
            }
            assertTrue("a document nothing else references is collected despite its outline", collected)

            // A live document still holds its outline, and clear() releases it.
            val text = "<!-- agent:exchange -->\n## A\n<!-- /agent:exchange -->\n"
            val live = EditorFactory.getInstance().createDocument(text)
            assertTrue(store.install(live, listOf(spanOf(text)), listOf(emptyList())))
            assertTrue(store.holds(live))
            assertEquals(1, store.spans(live).size)
            store.clear()
            assertFalse("clear releases the outline", store.holds(live))
            assertTrue(store.spans(live).isEmpty())
        } finally {
            store.clear()
        }
    }

    private fun installOutlineOnUnreachableDocument(
        store: ComponentOutlineStore,
    ): java.lang.ref.WeakReference<Document> {
        val text = "<!-- agent:exchange -->\n## First\n<!-- /agent:exchange -->\n"
        val document = EditorFactory.getInstance().createDocument(text)
        assertTrue(store.install(document, listOf(spanOf(text)), listOf(emptyList())))
        assertTrue(store.holds(document))
        return java.lang.ref.WeakReference(document)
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

    /**
     * Threshold phases of one remote apply on a synthetic ~1.34M-character Markdown
     * session, plus the same edit under an empty highlighter, bulk update, and
     * soft wraps off. Timings are recorded; they are not a wall-clock budget.
     */
    fun testSyntheticLargeMarkdownRemoteApplyPhases() {
        TestApplicationManager.getInstance()
        val project = ProjectManager.getInstance().defaultProject
        val before = syntheticLargeMarkdown()
        val insertAt = lineStartNear(before, (before.length * 0.40).toInt())
        val insertion = remoteApplyInsertion()
        val after = before.substring(0, insertAt) + insertion + before.substring(insertAt)
        val hunks = remoteEditorApplyHunksUtil(before, after)
        assertTrue(before.length >= LARGE_EDITOR_VIEW_CHARS)
        assertTrue(hunks.isNotEmpty())
        assertEquals(after, applyDocumentHunks(before, hunks))
        val caretAt = lineStartNear(before, (before.length * 0.70).toInt())
        val report = StringBuilder()
        val failures = mutableListOf<Throwable>()
        val dir = Files.createTempDirectory("agent-doc-remote-apply-edt")
        try {
            report.append("chars=").append(before.length)
            report.append(" insert_at=").append(insertAt)
            report.append(" insertion_chars=").append(insertion.length)
            report.append(" hunks=").append(hunks.size)
            report.append(" caret_at=").append(caretAt)
            report.append('\n')
            val path = dir.resolve("session.md")
            Files.writeString(path, before)
            val file = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(path)
                ?: error("VFS did not see $path")
            val document = FileDocumentManager.getInstance().getDocument(file)
                ?: error("no document for ${file.path}")
            recordPhase(report, failures, "production") {
                timeFileBackedApply(project, file, document, before, after, hunks, caretAt)
            }
            recordPhase(report, failures, "empty-highlighter") {
                timeInMemoryApply(project, before, after, hunks, caretAt, ApplyProbe.EMPTY_HIGHLIGHTER)
            }
            recordPhase(report, failures, "cheap-highlighter") {
                timeCheapHighlighterApply(project, dir, before, after, hunks, caretAt)
            }
            recordPhase(report, failures, "bulk-update") {
                timeInMemoryApply(project, before, after, hunks, caretAt, ApplyProbe.BULK)
            }
            recordPhase(report, failures, "soft-wraps-off") {
                timeInMemoryApply(project, before, after, hunks, caretAt, ApplyProbe.SOFT_WRAPS_OFF)
            }
            if (markdownMutationMs > 50 && cheapMutationMs >= 0 && cheapMutationMs * 3 >= markdownMutationMs) {
                failures.add(
                    AssertionError(
                        "cheap highlighter mutation ${cheapMutationMs}ms should be well under markdown lexer mutation ${markdownMutationMs}ms",
                    ),
                )
            }
            if (failures.isNotEmpty()) {
                throw AssertionError(report.toString(), failures.first())
            }
        } finally {
            val out = File("build/remote-apply-phases.txt")
            out.parentFile?.mkdirs()
            out.writeText(report.toString())
            dir.toFile().deleteRecursively()
        }
    }

    private fun recordPhase(
        report: StringBuilder,
        failures: MutableList<Throwable>,
        name: String,
        block: () -> String,
    ) {
        try {
            report.append(block())
            if (!report.endsWith("\n")) report.append('\n')
        } catch (error: Throwable) {
            report.append(name).append(" ERROR ")
                .append(error.javaClass.simpleName).append(": ").append(error.message).append('\n')
            failures.add(error)
        }
    }

    private fun timeFileBackedApply(
        project: Project,
        file: VirtualFile,
        document: Document,
        before: String,
        after: String,
        hunks: List<DocumentHunk>,
        caretAt: Int,
    ): String {
        val factory = EditorFactory.getInstance()
        val editor = factory.createEditor(document, project, file, false)
        try {
            prepareVisibleEditor(editor, softWraps = true)
            editor.caretModel.moveToOffset(caretAt)
            val highlighterNote = installMarkdownHighlighter(editor)
            assertTrue("markdown lexer must be on the test classpath: $highlighterNote", highlighterNote.startsWith("markdown "))
            val vfsStarted = System.nanoTime()
            file.refresh(false, false)
            val vfsNanos = System.nanoTime() - vfsStarted
            val baselineStarted = System.nanoTime()
            val match = remoteApplyVisibleMatchUtil(before, after, document.immutableCharSequence)
            val baselineNanos = System.nanoTime() - baselineStarted
            assertTrue(match.matchesExpected)
            assertFalse(match.matchesTarget)
            val logicalStarted = System.nanoTime()
            editor.offsetToLogicalPosition(caretAt)
            val logicalMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - logicalStarted)
            val lineStarted = System.nanoTime()
            document.getLineNumber(caretAt)
            val lineMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - lineStarted)
            val timed = timePreserveApply(project, document, hunks, bulk = false)
            val phases = remoteApplyPhaseMillis(vfsNanos, baselineNanos, timed.mutationNanos, timed.viewNanos)
            markdownMutationMs = phases.documentMutation
            assertEquals(after, document.text)
            assertEquals(mapOffsetThroughReplacement(caretAt, hunks), editor.caretModel.offset)
            return "production file_type=${file.fileType.name} $highlighterNote " +
                "dominant=${phases.dominant()} vfs_ms=${phases.vfsRefresh} baseline_ms=${phases.baselineValidation} " +
                "mutation_ms=${phases.documentMutation} view_ms=${phases.viewRestoration} " +
                "logical_position_ms=$logicalMs line_number_ms=$lineMs caret=${editor.caretModel.offset}\n"
        } finally {
            factory.releaseEditor(editor)
        }
    }

    private fun timeInMemoryApply(
        project: Project,
        before: String,
        after: String,
        hunks: List<DocumentHunk>,
        caretAt: Int,
        probe: ApplyProbe,
    ): String {
        val factory = EditorFactory.getInstance()
        val document = factory.createDocument(before)
        val editor = factory.createEditor(document, project)
        try {
            prepareVisibleEditor(editor, softWraps = probe != ApplyProbe.SOFT_WRAPS_OFF)
            editor.caretModel.moveToOffset(caretAt)
            val highlighterNote = if (probe == ApplyProbe.EMPTY_HIGHLIGHTER) {
                installEmptyHighlighter(editor)
            } else {
                installMarkdownHighlighter(editor)
            }
            if (probe != ApplyProbe.EMPTY_HIGHLIGHTER) {
                assertTrue("markdown lexer must be on the test classpath: $highlighterNote", highlighterNote.startsWith("markdown "))
            }
            val timed = timePreserveApply(project, document, hunks, bulk = probe == ApplyProbe.BULK)
            val phases = remoteApplyPhaseMillis(0, 0, timed.mutationNanos, timed.viewNanos)
            assertEquals(after, document.text)
            assertEquals(mapOffsetThroughReplacement(caretAt, hunks), editor.caretModel.offset)
            return "${probe.name.lowercase()} $highlighterNote dominant=${phases.dominant()} " +
                "mutation_ms=${phases.documentMutation} view_ms=${phases.viewRestoration} " +
                "bulk_finish_ms=${timed.bulkFinishMs} caret=${editor.caretModel.offset}\n"
        } finally {
            factory.releaseEditor(editor)
        }
    }

    private fun timeCheapHighlighterApply(
        project: Project,
        dir: java.nio.file.Path,
        before: String,
        after: String,
        hunks: List<DocumentHunk>,
        caretAt: Int,
    ): String {
        val path = dir.resolve("session-cheap.md")
        Files.writeString(path, before)
        val file = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(path)
            ?: error("VFS did not see $path")
        val document = FileDocumentManager.getInstance().getDocument(file)
            ?: error("no document for ${file.path}")
        val factory = EditorFactory.getInstance()
        val editor = factory.createEditor(document, project, file, false)
        try {
            prepareVisibleEditor(editor, softWraps = true)
            editor.caretModel.moveToOffset(caretAt)
            val installed = installMarkdownHighlighter(editor)
            assertTrue(installed.startsWith("markdown "))
            installCheapHighlighterForLargeRemoteApply(project, document)
            assertTrue(editor.highlighter is EmptyEditorHighlighter)
            val timed = timePreserveApply(project, document, hunks, bulk = false)
            val phases = remoteApplyPhaseMillis(0, 0, timed.mutationNanos, timed.viewNanos)
            cheapMutationMs = phases.documentMutation
            assertEquals(after, document.text)
            assertEquals(mapOffsetThroughReplacement(caretAt, hunks), editor.caretModel.offset)
            return "cheap-highlighter mutation_ms=${phases.documentMutation} view_ms=${phases.viewRestoration} " +
                "highlighter=${editor.highlighter.javaClass.name} caret=${editor.caretModel.offset}\n"
        } finally {
            factory.releaseEditor(editor)
        }
    }

    private fun timePreserveApply(
        project: Project,
        document: Document,
        hunks: List<DocumentHunk>,
        bulk: Boolean,
    ): ApplyTiming {
        var mutationNanos = 0L
        var bulkFinishNanos = 0L
        val preserveStarted = System.nanoTime()
        WriteCommandAction.runWriteCommandAction(project) {
            if (bulk) document.setInBulkUpdate(true)
            try {
                preserveOperatorEditorViewStateUtil(project, document, hunks) {
                    val mutationStarted = System.nanoTime()
                    applyPreparedDocumentHunks(document, hunks)
                    mutationNanos += System.nanoTime() - mutationStarted
                }
            } finally {
                if (bulk) {
                    val finishStarted = System.nanoTime()
                    document.setInBulkUpdate(false)
                    bulkFinishNanos = System.nanoTime() - finishStarted
                }
            }
        }
        val viewNanos = (System.nanoTime() - preserveStarted) - mutationNanos - bulkFinishNanos
        return ApplyTiming(mutationNanos, viewNanos, TimeUnit.NANOSECONDS.toMillis(bulkFinishNanos))
    }

    private fun prepareVisibleEditor(editor: Editor, softWraps: Boolean) {
        editor.settings.isUseSoftWraps = softWraps
        editor.component.setSize(Dimension(960, 700))
    }

    private fun installEmptyHighlighter(editor: Editor): String {
        val editorEx = editor as EditorEx
        val started = System.nanoTime()
        editorEx.highlighter = EmptyEditorHighlighter(
            EditorColorsManager.getInstance().globalScheme,
            HighlighterColors.TEXT,
        )
        val ms = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - started)
        return "empty initial_ms=$ms highlighter=${editorEx.highlighter.javaClass.name}"
    }

    /** Install the Markdown lexer when the sandbox did not select it for this editor. */
    private fun installMarkdownHighlighter(editor: Editor): String {
        val editorEx = editor as EditorEx
        val currentSyntax = (editorEx.highlighter as? LexerEditorHighlighter)?.syntaxHighlighter?.javaClass?.name
        if (currentSyntax?.contains("Markdown") == true) {
            return "markdown already highlighter=${editorEx.highlighter.javaClass.name} syntax=$currentSyntax"
        }
        val syntaxClass = try {
            markdownSyntaxClass()
        } catch (error: Throwable) {
            return "markdown-load ${error.javaClass.simpleName}: ${error.message} jar=${System.getProperty("agentdoc.markdown.jar")} highlighter=${editorEx.highlighter.javaClass.name}"
        } ?: return "missing markdown jar property=${System.getProperty("agentdoc.markdown.jar")} highlighter=${editorEx.highlighter.javaClass.name} syntax=$currentSyntax"
        val syntax = try {
            syntaxClass.getDeclaredConstructor().newInstance() as SyntaxHighlighter
        } catch (error: Throwable) {
            return "markdown-init ${error.javaClass.simpleName}: ${error.message} highlighter=${editorEx.highlighter.javaClass.name}"
        }
        val highlighter = LexerEditorHighlighter(syntax, EditorColorsManager.getInstance().globalScheme)
        val started = System.nanoTime()
        try {
            editorEx.highlighter = highlighter
        } catch (error: Throwable) {
            return "markdown-set ${error.javaClass.simpleName}: ${error.message}"
        }
        val ms = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - started)
        return "markdown initial_lex_ms=$ms highlighter=${editorEx.highlighter.javaClass.name} syntax=${syntax.javaClass.name}"
    }

    private fun markdownSyntaxClass(): Class<*>? {
        markdownSyntax?.let { return it }
        try {
            markdownSyntax = Class.forName("org.intellij.plugins.markdown.highlighting.MarkdownSyntaxHighlighter")
            return markdownSyntax
        } catch (_: ClassNotFoundException) {
            // The optional markdown plugin is not on this test classloader.
        }
        val jar = markdownJar() ?: return null
        if (markdownLoader == null) {
            markdownLoader = URLClassLoader(arrayOf(jar.toURI().toURL()), javaClass.classLoader)
        }
        markdownSyntax = Class.forName(
            "org.intellij.plugins.markdown.highlighting.MarkdownSyntaxHighlighter",
            true,
            markdownLoader,
        )
        return markdownSyntax
    }

    private fun markdownJar(): File? {
        val configured = System.getProperty("agentdoc.markdown.jar")?.let(::File)?.takeIf { it.isFile }
        if (configured != null) return configured
        val fromDocument = com.intellij.openapi.editor.Document::class.java.protectionDomain.codeSource?.location
            ?: return null
        val home = File(fromDocument.toURI()).parentFile?.parentFile ?: return null
        return File(home, "plugins/markdown/lib/markdown.jar").takeIf { it.isFile }
    }

    private fun syntheticLargeMarkdown(): String = buildString(1_360_000) {
        append("---\nagent_doc_session: synthetic-remote-apply\nagent_doc_format: 1\n---\n\n")
        append("# Synthetic session\n\n")
        var section = 0
        while (length < 1_344_788) {
            append("## Section ").append(section).append("\n\n")
            append("The operator caret stays put while a remote apply inserts one short exchange.\n\n")
            if (section % 15 == 0) {
                append("- open item ").append(section).append('\n')
                append("- done item ").append(section).append("\n\n")
            }
            section++
        }
    }

    private fun remoteApplyInsertion(): String {
        val line = "remote-apply-line\n"
        return buildString(689) {
            append("<!-- agent:exchange -->\n")
            while (length + line.length + 28 < 689) append(line)
            append("<!-- /agent:exchange -->\n")
        }
    }

    private fun lineStartNear(text: String, index: Int): Int {
        val snapped = text.lastIndexOf('\n', index.coerceIn(0, text.lastIndex))
        return if (snapped < 0) 0 else snapped + 1
    }

    private enum class ApplyProbe { EMPTY_HIGHLIGHTER, BULK, SOFT_WRAPS_OFF }

    private data class ApplyTiming(val mutationNanos: Long, val viewNanos: Long, val bulkFinishMs: Long)

    private var markdownMutationMs = -1L
    private var cheapMutationMs = -1L

    private companion object {
        // One loader per JVM: a second loader re-runs the Markdown highlighter's
        // static initializer, which fails once the first registered it.
        var markdownSyntax: Class<*>? = null
        var markdownLoader: URLClassLoader? = null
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
