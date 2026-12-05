package com.github.btakita.agentdoc

import java.nio.file.Files
import java.nio.file.Paths
import org.junit.Assert.*
import org.junit.Test

class NormalizeExchangePrefixesTest {

    @Test
    fun `adds prefix to matching line`() {
        val doc = """
<!-- agent:exchange patch=append -->
Some prompt text.
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(doc, listOf("Some prompt text."))
        assertTrue(result.contains("❯ Some prompt text.\n"))
    }

    @Test
    fun `is idempotent when line already has prefix`() {
        val doc = """
<!-- agent:exchange patch=append -->
❯ Some prompt text.
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(doc, listOf("Some prompt text."))
        // Should not double-prefix
        assertFalse(result.contains("❯ ❯ "))
        assertTrue(result.contains("❯ Some prompt text.\n"))
    }

    @Test
    fun `matches when target line has trailing whitespace that buffer stripped`() {
        // Binary sends line with trailing space; editor buffer has stripped version.
        val doc = """
<!-- agent:exchange patch=append -->
deterministic software.
<!-- /agent:exchange -->
""".trimStart()

        // The binary's normalize_prefix_lines contains the line WITH trailing space
        val result = normalizeExchangePrefixesUtil(doc, listOf("deterministic software. "))
        assertTrue("Should prefix despite trailing whitespace mismatch", result.contains("❯ deterministic software.\n"))
    }

    @Test
    fun `matches when buffer line has trailing whitespace`() {
        // Buffer line has trailing space; binary sends clean version.
        val doc = "<!-- agent:exchange patch=append -->\ndeterministic software.  \n<!-- /agent:exchange -->\n"

        val result = normalizeExchangePrefixesUtil(doc, listOf("deterministic software."))
        assertTrue("Should prefix buffer line with trailing whitespace", result.contains("❯ deterministic software.  \n"))
    }

    @Test
    fun `does not prefix line in agent region after boundary`() {
        val doc = """
<!-- agent:exchange patch=append -->
User prompt here.
<!-- agent:boundary:abc12345 -->
### Re: topic — opus-4-6

Agent response referencing: User prompt here.
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(doc, listOf("User prompt here."))
        // User region line gets prefix
        assertTrue(result.contains("❯ User prompt here.\n<!-- agent:boundary:abc12345 -->"))
        // Agent region line must NOT get prefix — count occurrences of the prefix
        val prefixCount = result.split("❯ User prompt here.").size - 1
        assertEquals("Only one prefix should be added", 1, prefixCount)
    }

    @Test
    fun `returns document unchanged when lines list is empty`() {
        val doc = """
<!-- agent:exchange patch=append -->
Some text.
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(doc, emptyList())
        assertEquals(doc, result)
    }

    @Test
    fun `returns document unchanged when no exchange component exists`() {
        val doc = "Just plain text without any components.\n"
        val result = normalizeExchangePrefixesUtil(doc, listOf("Just plain text without any components."))
        assertEquals(doc, result)
    }

    @Test
    fun `append patch dedupe detects replayed exchange response despite head marker`() {
        val doc = """
<!-- agent:exchange patch=append -->
### Re: Duplicate — gpt-5 (HEAD)

Already applied.
<!-- agent:boundary:abc12345 -->
<!-- /agent:exchange -->
""".trimStart()

        assertTrue(
            appendPatchAlreadyPresentUtil(
                doc,
                "exchange",
                "### Re: Duplicate — gpt-5\n\nAlready applied.\n"
            )
        )
    }

    @Test
    fun `append patch dedupe ignores boundary markers`() {
        val doc = """
<!-- agent:exchange patch=append -->
### Re: Duplicate — gpt-5

Already applied.
<!-- agent:boundary:abc12345 -->
<!-- /agent:exchange -->
""".trimStart()

        assertTrue(
            appendPatchAlreadyPresentUtil(
                doc,
                "exchange",
                "### Re: Duplicate — gpt-5\n\nAlready applied.\n<!-- agent:boundary:other -->\n"
            )
        )
    }

    @Test
    fun `patch replay dedupe detects response already present on disk with head marker`() {
        val disk = """
<!-- agent:exchange patch=append -->
### Re: #gsqlwrite — gpt-5 (HEAD)

Committed response.
<!-- agent:boundary:abc12345 -->
<!-- /agent:exchange -->
""".trimStart()
        val patch = IpcPatch(
            file = "/repo/tasks/software/tsift.md",
            patches = listOf(ComponentPatch("exchange", "### Re: #gsqlwrite — gpt-5\n\nCommitted response.\n")),
            unmatched = "",
            frontmatter = null,
            fullContent = null,
        )

        assertTrue(patchReplayAlreadyPresentUtil(patch, listOf(disk)))
    }

    @Test
    fun `patch replay dedupe requires all response payloads to be present`() {
        val disk = """
<!-- agent:exchange patch=append -->
### Re: first — gpt-5

One.
<!-- /agent:exchange -->
""".trimStart()
        val patch = IpcPatch(
            file = "/repo/doc.md",
            patches = listOf(
                ComponentPatch("exchange", "### Re: first — gpt-5\n\nOne.\n"),
                ComponentPatch("exchange", "### Re: second — gpt-5\n\nTwo.\n"),
            ),
            unmatched = "",
            frontmatter = null,
            fullContent = null,
        )

        assertFalse(patchReplayAlreadyPresentUtil(patch, listOf(disk)))
    }

    @Test
    fun `patch replay dedupe can use safe committed proof`() {
        val patch = IpcPatch(
            file = "/repo/doc.md",
            patches = listOf(ComponentPatch("exchange", "### Re: committed — gpt-5\n\nDone.\n")),
            unmatched = "",
            frontmatter = null,
            fullContent = null,
        )

        assertTrue(patchReplayAlreadyPresentUtil(patch, emptyList()) { payload ->
            payload.contains("committed")
        })
    }

    @Test
    fun `editor apply proof rejects content or generation drift`() {
        val proof = EditorApplyProof("before", 7L)

        assertTrue(editorApplyProofStillCurrentUtil(proof, "before", 7L))
        assertFalse(editorApplyProofStillCurrentUtil(proof, "after", 7L))
        assertFalse(editorApplyProofStillCurrentUtil(proof, "before", 8L))
    }

    @Test
    fun `minimal document edit narrows replacement to changed span`() {
        assertNull(minimalDocumentEditUtil("same", "same"))
        assertEquals(
            MinimalDocumentEdit(start = 6, end = 10, replacement = "BETA"),
            minimalDocumentEditUtil("alpha beta gamma", "alpha BETA gamma"),
        )
        assertEquals(
            MinimalDocumentEdit(start = 6, end = 6, replacement = "beta "),
            minimalDocumentEditUtil("alpha gamma", "alpha beta gamma"),
        )
        assertEquals(
            MinimalDocumentEdit(start = 6, end = 11, replacement = ""),
            minimalDocumentEditUtil("alpha beta gamma", "alpha gamma"),
        )
    }

    @Test
    fun `full content source buffer proof rejects live editor drift`() {
        val before = "before"
        val hash = sha256HexUtf8(before)
        val len = before.toByteArray(Charsets.UTF_8).size

        assertTrue(fullContentExpectedBufferMatchesUtil(before, hash, len))
        assertFalse(fullContentExpectedBufferMatchesUtil("before\nlive prompt", hash, len))
        assertFalse(fullContentExpectedBufferMatchesUtil(before, hash, len + 1))
    }

    @Test
    fun `component patch op override accepts known modes`() {
        assertEquals("replace", componentPatchModeOverrideUtil(" REPLACE "))
        assertEquals("append", componentPatchModeOverrideUtil("append"))
        assertEquals("prepend", componentPatchModeOverrideUtil("Prepend"))
        assertNull(componentPatchModeOverrideUtil(null))
        assertNull(componentPatchModeOverrideUtil("delete"))
    }

    @Test
    fun `component patch op override is wired into document apply path`() {
        val sourcePath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val source = Files.readString(sourcePath)

        assertTrue(source.contains("componentPatchModeOverrideUtil(modeOverride) ?: extractComponentMode(doc, component)"))
        assertTrue(source.contains("applyComponentPatchNative(result, p.component, p.content, effectiveBoundaryId, p.op)"))
        assertTrue(source.contains("VFS whole-buffer patch apply is disabled"))
    }

    @Test
    fun `plugin rejects full content and reconnect repair paths`() {
        val sourcePath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val source = Files.readString(sourcePath)
        assertTrue(source.contains("full-content IPC is disabled"))
        assertFalse(source.contains("EditorIntent.SaveDocument"))
        assertFalse(source.contains("save_document"))
        assertFalse(source.contains("document.setText(patch.fullContent)"))
        assertFalse(source.contains("setBinaryContent(patch.fullContent"))
        assertFalse(source.contains("setBinaryContent("))
        assertFalse(source.contains("saveDocument("))
        assertFalse(source.contains("applyReconnectReread("))
        assertFalse(source.contains("Agent Doc Reconnect Reread"))
        assertFalse(source.contains("re-read disk/HEAD into stale buffer"))
        assertFalse(source.contains("agent_doc_reconnect_buffer_decision"))
        assertFalse(source.contains("reread_disk repair is disabled"))
    }

    @Test
    fun `cycle 1779845677327 full content fixture is rejected before visible writes`() {
        val json = """
            {
              "file": "/repo/tasks/agent-doc/agent-doc-bugs2.md",
              "patches": [],
              "unmatched": "",
              "patch_id": "cycle-1779845677327",
              "fullContent": "<!-- agent:exchange -->\n❯ do [#liveipcrace]\n<!-- /agent:exchange -->\n\n###\n\n<!--\nThe duplicate content corrupting document and duplicate prompt issues happened yet again.\n#spec-test-build-install-commit-push\n---\ndispatch #spec-test-build-install-commit-push\n-->\n"
            }
        """.trimIndent()
        val patch = requireNotNull(parsePatchJson(json))
        val sourcePath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val source = Files.readString(sourcePath)
        val socketFullContentGuard = source.indexOf("if (!patch.fullContent.isNullOrEmpty())")
        val socketApplyStart = source.indexOf(
            "ApplicationManager.getApplication().invokeAndWait",
            if (socketFullContentGuard >= 0) socketFullContentGuard else 0,
        )
        val fileFullContentGuard = source.indexOf("[patch-watcher] full-content IPC is disabled; deleting stale/foreign patch file")
        val fileApplyStart = source.indexOf(
            "GenerationWork.invokeLater",
            if (fileFullContentGuard >= 0) fileFullContentGuard else 0,
        )
        val fullContent = requireNotNull(patch.fullContent)

        assertEquals("cycle-1779845677327", patch.patchId)
        assertTrue(fullContent.contains("#spec-test-build-install-commit-push"))
        assertTrue(fullContent.contains("dispatch #spec-test-build-install-commit-push"))
        assertTrue(socketFullContentGuard >= 0 && socketApplyStart > socketFullContentGuard)
        assertTrue(fileFullContentGuard < 0)
        assertFalse(source.contains("awaitIdleBeforeDocumentMutation("))
        assertFalse(source.contains("document.setText(patch.fullContent)"))
        assertFalse(source.contains("setBinaryContent(patch.fullContent"))
        assertFalse(source.contains("setBinaryContent("))
    }

    @Test
    fun `plugin rejects file cache conflict writes before mutating document`() {
        val sourcePath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val source = Files.readString(sourcePath)

        assertTrue(source.contains("IntelliJFileCacheConflictGuard.hasPending(targetFile)"))
        assertTrue(source.contains("PatchApplyCapture.Rejected(\"file_cache_conflict_pending\")"))
        assertTrue(source.contains("ui_outcome=real_component_conflict"))
        assertTrue(source.contains("File Cache Conflict pending for") && source.contains("rejecting patch without mutating document"))
        assertTrue(source.contains("recordFileCacheConflictOps("))
        assertTrue(source.contains("\"editor_ipc_convergence\""))
        assertTrue(source.contains("\"write_finalize_ipc\""))
        assertFalse(source.contains("memoryDiskConflictDeferredPatchIds"))
        assertFalse(source.contains("markPatchDeferredForMemoryDiskConflict"))
        assertFalse(source.contains("wasPatchDeferredForMemoryDiskConflict"))
        assertFalse(source.contains("clearPatchDeferredForMemoryDiskConflict"))
        assertFalse(source.contains("memoryDiskConflictCancelLikelyUtil"))
        assertFalse(source.contains("File Cache Conflict kept memory changes"))
        assertFalse(source.contains("File Cache Conflict pending\")"))
    }

    @Test
    fun `file cache conflict ops marker identifies action command and surface`() {
        val line = buildFileCacheConflictOpsLogLine(
            timestamp = "2026-06-24T12:34:56Z",
            relativePath = "tasks/agent-doc/agent-doc-bugs2.md",
            outcome = "pending",
            surface = "editor_ipc_convergence",
            action = "apply_patch",
            agentCommand = "write_finalize_ipc",
            proof = "conflict_key=patch-1 patch_id=patch-1 document_unsaved=true document_stamp=10 file_stamp=20",
        )

        assertEquals(
            "[2026-06-24T12:34:56Z] file_cache_conflict_detected source=jetbrains outcome=pending " +
                "surface=editor_ipc_convergence action=apply_patch agent_command=write_finalize_ipc " +
                "file=tasks/agent-doc/agent-doc-bugs2.md conflict_key=patch-1 patch_id=patch-1 " +
                "document_unsaved=true document_stamp=10 file_stamp=20 doc=agent-doc-bugs2 #cyh0",
            line,
        )
    }

    @Test
    fun `editor surface ops route through shared native ffi`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val nativeLibPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/NativeLib.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/NativeLib.kt"),
        ).first { Files.exists(it) }
        val watcher = Files.readString(patchWatcherPath)
        val nativeLib = Files.readString(nativeLibPath)

        assertTrue(nativeLib.contains("fun agent_doc_record_editor_surface_event("))
        assertTrue(watcher.contains("lib.agent_doc_record_editor_surface_event("))
        assertTrue(watcher.contains("root, \"jetbrains\", filePath"))
        assertTrue(watcher.contains("root, \"jetbrains\", \".\""))
        assertFalse(watcher.contains("buildEditorSurfaceOpsLogLine("))
    }

    @Test
    fun `file cache conflict path refreshes visual highlighters`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val visualHighlighterPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)
        val visualHighlighter = Files.readString(visualHighlighterPath)

        val conflict = patchWatcher.indexOf("IntelliJFileCacheConflictGuard.hasPending(targetFile)")
        val conflictRefresh = patchWatcher.indexOf("refreshVisualHighlightersAfterFileCacheConflict(targetFile, \"blocked\")")

        assertTrue(visualHighlighter.contains("fun refreshFile(file: VirtualFile)"))
        assertTrue(conflict >= 0 && conflictRefresh > conflict)
        assertTrue(patchWatcher.contains("VisualHighlighterManager.getInstance(project).refreshFile(targetFile)"))
    }

    @Test
    fun `minimal document edit only reports success after target text is present`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)
        val helperStart = patchWatcher.indexOf("internal fun applyMinimalDocumentEditUtil(")
        val helperEnd = patchWatcher.indexOf("/**", helperStart)
        val helper = patchWatcher.substring(helperStart, helperEnd)

        val replaceIdx = helper.indexOf("document.replaceString(edit.start, edit.end, edit.replacement)")
        val postApplyProofIdx = helper.indexOf("return document.text == after")

        assertTrue(replaceIdx >= 0)
        assertTrue(
            "minimal edit helper must verify the post-apply buffer before recording receipt",
            postApplyProofIdx > replaceIdx,
        )
    }

    @Test
    fun `recap component maintenance preserves operator caret selection and viewport`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)
        val helper = patchWatcher
            .substringAfter("internal fun <T> preserveOperatorEditorViewStateUtil(")
            .substringBefore("internal fun applyMinimalDocumentEditUtil(")
        val apply = patchWatcher
            .substringAfter("private fun applyComputedPatchOnEdt(")
            .substringBefore("private fun patchConflictKey(")
        val capture = patchWatcher
            .substringAfter("private fun capturePatchApplyOnEdt(")
            .substringBefore("private fun computePatchOnWorker(")

        assertTrue(helper.contains("EditorFactory.getInstance().getEditors(document, project)"))
        assertTrue(helper.contains("caret.offset"))
        assertTrue(helper.contains("mapOffsetThroughReplacement("))
        assertTrue(helper.contains("operatorViewportAnchor("))
        assertTrue(helper.contains("mapScrollByAnchorDelta("))
        assertFalse(helper.contains("mapVerticalScrollThroughReplacement("))
        assertTrue(helper.contains("visualLineToY("))
        assertTrue(helper.contains("offsetToXY("))
        val animation = helper.indexOf("scrollingModel.disableAnimation()")
        val restoreCarets = helper.indexOf("setCaretsAndSelections(")
        assertTrue(animation >= 0 && restoreCarets >= 0 && animation < restoreCarets)
        assertTrue(helper.contains("setCaretsAndSelections("))
        assertTrue(helper.contains("false,"))
        assertFalse(helper.contains("requestFocus"))
        assertFalse(helper.contains("caretsAndSelections.toList()"))
        assertTrue(helper.contains("invokeLater"))
        assertTrue(helper.indexOf("return try") < helper.indexOf("finally"))
        assertTrue(
            patchWatcher.contains(
                "preserveOperatorEditorViewStateUtil(project, document, mutation)",
            ),
        )
        assertTrue(
            "component patches, including agent:recap, must preserve the operator view around the range edit",
            apply.contains("preserveOperatorEditorViewState(document) {\n                    applyMinimalDocumentEditUtil"),
        )
        assertTrue(
            "the clean-buffer reload that precedes recap application must preserve the same operator view",
            capture.contains("preserveOperatorEditorViewStateAcrossReload(document) {\n                fdm.reloadFromDisk(document)"),
        )
    }

    @Test
    fun `recap replacement leaves a caret outside the section on the same character`() {
        val before = listOf(
            "<!-- agent:status -->",
            "ok",
            "<!-- /agent:status -->",
            "",
            "<!-- agent:recap -->",
            "old recap",
            "<!-- /agent:recap -->",
            "",
            "<!-- agent:queue -->",
            "operator is reading this",
            "<!-- /agent:queue -->",
            "",
        ).joinToString("\n")
        val after = before.replace("old recap", "new recap\nwith more lines")
        val edit = minimalDocumentEditUtil(before, after)
        assertNotNull(edit)
        val replacement = edit!!
        val outside = before.indexOf("operator is reading this")
        assertTrue(outside > before.indexOf("<!-- /agent:recap -->"))
        val mapped = mapOffsetThroughReplacement(
            outside,
            replacement.start,
            replacement.end,
            replacement.replacement.length,
        )
        assertEquals(
            "operator is reading this",
            after.substring(mapped, mapped + "operator is reading this".length),
        )

        val above = before.indexOf("ok")
        assertTrue(above < before.indexOf("<!-- agent:recap -->"))
        val mappedAbove = mapOffsetThroughReplacement(
            above,
            replacement.start,
            replacement.end,
            replacement.replacement.length,
        )
        assertEquals(above, mappedAbove)
        assertEquals("ok", after.substring(mappedAbove, mappedAbove + 2))

        val boundary = replacement.end
        val mappedBoundary = mapOffsetThroughReplacement(
            boundary,
            replacement.start,
            replacement.end,
            replacement.replacement.length,
        )
        assertEquals(before[boundary], after[mappedBoundary])

        assertEquals(
            "a caret on screen below the recap anchors scroll even when the viewport also contains the recap",
            OperatorViewportAnchor.Caret,
            operatorViewportAnchor(
                caretOffset = outside,
                caretInViewport = true,
                topLeftOffset = replacement.start,
                bottomOffset = outside,
                editStart = replacement.start,
                editEnd = replacement.end,
            ),
        )
        assertEquals(
            "a caret above the edit that is off screen leaves the viewport anchored on its own text",
            OperatorViewportAnchor.TopLeft,
            operatorViewportAnchor(
                caretOffset = above,
                caretInViewport = false,
                topLeftOffset = outside,
                bottomOffset = before.length,
                editStart = replacement.start,
                editEnd = replacement.end,
            ),
        )
        assertEquals(
            "a viewport whose top is inside the recap keeps the unchanged text at the bottom",
            OperatorViewportAnchor.Bottom,
            operatorViewportAnchor(
                caretOffset = outside,
                caretInViewport = false,
                topLeftOffset = replacement.start,
                bottomOffset = outside,
                editStart = replacement.start,
                editEnd = replacement.end,
            ),
        )
        assertEquals(
            "visible text that is the replacement itself is not followed to the span start",
            OperatorViewportAnchor.Unchanged,
            operatorViewportAnchor(
                caretOffset = replacement.start,
                caretInViewport = true,
                topLeftOffset = replacement.start,
                bottomOffset = replacement.start,
                editStart = replacement.start,
                editEnd = replacement.end,
            ),
        )
        assertEquals(1200, mapScrollByAnchorDelta(800, 1000, 1400))
        assertEquals(400, mapScrollByAnchorDelta(400, 80, 80))
        assertEquals(0, mapScrollByAnchorDelta(10, 50, 0))
    }

    @Test
    fun `separated agent active and prompt edits keep the caret between them`() {
        val patchWatcher = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            ).first { Files.exists(it) },
        )
        val helper = patchWatcher
            .substringAfter("internal fun <T> preserveOperatorEditorViewStateUtil(")
            .substringBefore("internal fun applyMinimalDocumentEditUtil(")
        assertTrue(helper.contains("documentChangeHunksUtil("))
        assertTrue(helper.contains("mapOffsetThroughReplacement("))
        assertTrue(helper.contains("offsetOutsideDocumentHunks("))
        assertTrue(helper.contains("operatorViewportAnchor("))
        assertFalse(helper.contains("mapVerticalScrollThroughReplacement("))

        val before = listOf(
            "<!-- agent:active -->",
            "old item",
            "<!-- /agent:active -->",
            "",
            "middle reading",
            "",
            "prompt one",
            "",
            "",
            "prompt two",
            "",
        ).joinToString("\n")
        val after = listOf(
            "<!-- agent:active -->",
            "new item",
            "another line",
            "<!-- /agent:active -->",
            "",
            "middle reading",
            "",
            "❯ prompt one",
            "",
            "",
            "❯ prompt two",
            "",
        ).joinToString("\n")
        val hunks = documentChangeHunksUtil(before, after)
        assertEquals(after, applyDocumentHunks(before, hunks))
        assertTrue("separated edits must stay separate regions", hunks.size >= 2)

        val middle = before.indexOf("middle reading")
        val mappedMiddle = mapOffsetThroughReplacement(middle, hunks)
        assertEquals("middle reading", after.substring(mappedMiddle, mappedMiddle + "middle reading".length))
        val collapsed = minimalDocumentEditUtil(before, after)
        assertNotNull(collapsed)
        val snapped = mapOffsetThroughReplacement(
            middle,
            collapsed!!.start,
            collapsed.end,
            collapsed.replacement.length,
        )
        assertTrue(snapped < middle)
        assertNotEquals(snapped, mappedMiddle)

        val onSecondPrompt = before.indexOf("prompt two")
        val mappedPrompt = mapOffsetThroughReplacement(onSecondPrompt, hunks)
        assertEquals("prompt two", after.substring(mappedPrompt, mappedPrompt + "prompt two".length))
        val insidePrompt = before.indexOf("rompt two")
        val mappedInsidePrompt = mapOffsetThroughReplacement(insidePrompt, hunks)
        assertEquals("rompt two", after.substring(mappedInsidePrompt, mappedInsidePrompt + "rompt two".length))

        val betweenPrompts = before.indexOf("\n\n\nprompt two") + 1
        val mappedBetween = mapOffsetThroughReplacement(betweenPrompts, hunks)
        assertTrue(after.substring(mappedBetween).startsWith("\n\n❯ prompt two"))

        val insideActive = before.indexOf("old item") + 1
        assertFalse(offsetOutsideDocumentHunks(insideActive, hunks))
        assertEquals(before.indexOf("old item"), mapOffsetThroughReplacement(insideActive, hunks))
        assertTrue(offsetOutsideDocumentHunks(middle, hunks))
        assertEquals(
            OperatorViewportAnchor.Caret,
            operatorViewportAnchor(
                caretOffset = middle,
                caretInViewport = true,
                topLeftOffset = before.indexOf("old item"),
                bottomOffset = middle,
            ) { offset -> offsetOutsideDocumentHunks(offset, hunks) },
        )
        assertEquals(
            OperatorViewportAnchor.Bottom,
            operatorViewportAnchor(
                caretOffset = middle,
                caretInViewport = false,
                topLeftOffset = before.indexOf("old item"),
                bottomOffset = middle,
            ) { offset -> offsetOutsideDocumentHunks(offset, hunks) },
        )
    }

    @Test
    fun `one replaced region still parks an inside caret at that region's start`() {
        val before = listOf(
            "<!-- agent:status -->",
            "ok",
            "<!-- /agent:status -->",
            "",
            "<!-- agent:recap -->",
            "old recap",
            "<!-- /agent:recap -->",
            "",
            "<!-- agent:queue -->",
            "operator is reading this",
            "<!-- /agent:queue -->",
            "",
        ).joinToString("\n")
        val after = before.replace("old recap", "new recap\nwith more lines")
        val edit = minimalDocumentEditUtil(before, after)
        assertNotNull(edit)
        val replacement = edit!!
        val hunks = documentChangeHunksUtil(before, after)
        assertEquals(after, applyDocumentHunks(before, hunks))
        val inside = before.indexOf("old recap") + 2
        val outside = before.indexOf("operator is reading this")
        val above = before.indexOf("ok")
        assertEquals(
            mapOffsetThroughReplacement(inside, replacement.start, replacement.end, replacement.replacement.length),
            mapOffsetThroughReplacement(inside, hunks),
        )
        assertEquals(
            mapOffsetThroughReplacement(outside, replacement.start, replacement.end, replacement.replacement.length),
            mapOffsetThroughReplacement(outside, hunks),
        )
        assertEquals(
            mapOffsetThroughReplacement(above, replacement.start, replacement.end, replacement.replacement.length),
            mapOffsetThroughReplacement(above, hunks),
        )
        assertEquals(
            mapOffsetThroughReplacement(
                replacement.end,
                replacement.start,
                replacement.end,
                replacement.replacement.length,
            ),
            mapOffsetThroughReplacement(replacement.end, hunks),
        )
        assertFalse(offsetOutsideDocumentHunks(inside, hunks))
        assertTrue(offsetOutsideDocumentHunks(outside, hunks))
    }

    @Test
    fun `respond finalize queue status and crdt writes preserve caret and viewport`() {
        val patchWatcher = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            ).first { Files.exists(it) },
        )
        val refresh = patchWatcher
            .substringAfter("private fun refreshContentViaDocument")
            .substringBefore("private fun repositionBoundaryViaDocument")
        val reposition = patchWatcher
            .substringAfter("private fun repositionBoundaryViaDocument")
            .substringBefore("private fun nodePatchesJson(")
        val resume = patchWatcher
            .substringAfter("private fun resumeAfterExtract(")
            .substringBefore("private fun refreshContentViaDocument(")
        assertTrue(callPreservesView(refresh, "applyMinimalDocumentEditUtil("))
        assertTrue(callPreservesView(refresh, "targetFile.refresh(false, false)"))
        assertTrue(callPreservesView(reposition, "applyMinimalDocumentEditUtil("))
        assertTrue(callPreservesView(reposition, "fdm.reloadFromDisk(document)"))
        assertTrue(callPreservesView(reposition, "targetFile.refresh(false, false)"))
        assertTrue(callPreservesView(resume, "manager.reloadFromDisk(document)"))

        val manager = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            ).first { Files.exists(it) },
        )
        val replace = manager
            .substringAfter("private fun applyReplaceDelivery(")
            .substringBefore("private fun queueRemoteTextApply(")
        val remote = manager
            .substringAfter("private fun applyRemoteTextOnEdt(")
            .substringBefore("private fun readRawDiskText(")
        val reconcile = manager
            .substringAfter("private fun reconcileRemotePersistence(")
            .substringBefore("private fun completeRemoteEditorApply(")
        val cleanRefresh = manager
            .substringAfter("private fun refreshCleanDocumentBeforeRemoteApply(")
            .substringBefore("private fun persistRemoteCrdtTextIfSafe(")
        assertTrue(callPreservesView(replace, "applyMinimalDocumentEditUtil("))
        assertTrue(callPreservesView(remote, "applyMinimalDocumentEditUtil("))
        assertTrue(callPreservesView(reconcile, "applyMinimalDocumentEditUtil("))
        assertTrue(callPreservesView(reconcile, "reloadFromDisk(document)"))
        assertTrue(callPreservesView(cleanRefresh, "targetFile.refresh(false, false)"))
        assertFalse(replace.contains("requestFocus"))
        assertFalse(remote.contains("requestFocus"))
    }

    private fun callPreservesView(body: String, call: String): Boolean {
        val at = body.indexOf(call)
        if (at < 0) return false
        val preserve = body.lastIndexOf("preserveOperatorEditorViewState", at)
        return preserve >= 0 && preserve < at
    }

    @Test
    fun `cold opened markdown files refresh visual highlighters`() {
        val visualHighlighterPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"),
        ).first { Files.exists(it) }
        val visualHighlighter = Files.readString(visualHighlighterPath)

        assertTrue(visualHighlighter.contains("FileEditorManagerListener.FILE_EDITOR_MANAGER"))
        assertTrue(visualHighlighter.contains("override fun fileOpened(source: FileEditorManager, file: VirtualFile)"))
        assertTrue(visualHighlighter.contains("override fun selectionChanged(event: FileEditorManagerEvent)"))
        assertTrue(visualHighlighter.contains("private fun refreshMarkdownFileAfterEditorEvent(file: VirtualFile)"))
        assertTrue(visualHighlighter.contains("GenerationWork.invokeLater"))
        assertTrue(visualHighlighter.contains("refreshFile(file)"))
    }

    @Test
    fun `component body inherits editor foreground and a visible neutral background`() {
        val visualHighlighterPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/VisualHighlighterManager.kt"),
        ).first { Files.exists(it) }
        val visualHighlighter = Files.readString(visualHighlighterPath)
        val componentBodyBranch = visualHighlighter
            .substringAfter("\"component_body\" ->")
            .substringBefore("\"scratch_comment_body\"")

        assertTrue(componentBodyBranch.contains("baseAttrs(null).apply"))
        assertTrue(componentBodyBranch.contains("componentBodyBackground("))
        assertTrue(componentBodyBranch.contains("editor.colorsScheme.defaultForeground"))
        assertFalse(componentBodyBranch.contains("mutedBackground"))
        assertFalse(componentBodyBranch.contains("foregroundColor ="))
        assertFalse(componentBodyBranch.contains("DefaultLanguageHighlighterColors.METADATA)?.foregroundColor,"))
    }

    @Test
    fun `file patch success publishes immutable content from the worker before acknowledgement`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)

        assertTrue(patchWatcher.contains("private fun writeEditorContentProjection(patchId: String?, content: String, filePath: String? = null): Boolean"))
        assertTrue(patchWatcher.contains("FFI unavailable, cannot write content projection"))
        assertTrue(patchWatcher.contains("PatchApplyOutcome(applied = true, projectionContent = document.text)"))
        assertTrue(patchWatcher.contains("val projectionContent = outcome.projectionContent"))
        assertTrue(patchWatcher.contains("!writeEditorContentProjection(patch.patchId, content, patch.file)"))
        assertTrue(patchWatcher.contains("applyMinimalDocumentEditUtil(document, content, result)"))
        assertFalse(patchWatcher.contains("document.setText(result)"))
        assertFalse(patchWatcher.contains("setBinaryContent("))

        assertTrue(patchWatcher.contains("private fun handleSocketMessageV2"))
        assertTrue(patchWatcher.contains("PersistCurrentResult.ProjectionChanged -> APPLY_PROJECTION_CHANGED"))
        assertTrue(patchWatcher.contains("const val APPLY_PROJECTION_CHANGED = 4"))
        assertTrue(patchWatcher.contains("StateProjectionBridge.recordEditorPatchApplied"))
        assertFalse(patchWatcher.contains("processPatchFile"))
        assertFalse(patchWatcher.contains(".agent-doc/patches"))
    }

    @Test
    fun `already applied socket dedup publishes content projection before receipt`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)

        assertTrue(patchWatcher.contains("private fun writeAlreadyAppliedContentProjection(patch: IpcPatch, source: String): Boolean"))
        assertTrue(patchWatcher.contains("currentContentForProjection(patch.file)"))
        assertTrue(patchWatcher.contains("agent_doc_editor_content_applied_for_editor_v1"))
        assertTrue(patchWatcher.contains("editor_content_applied_for_editor_v1"))

        val socketPatch = patchWatcher
            .substringAfter("\"patch\" -> {")
            .substringBefore("\"reposition\" -> {")
        val socketPrecheck = socketPatch.indexOf("isAlreadyApplied(patch.patchId)")
        val socketProjection = socketPatch.indexOf("writeAlreadyAppliedContentProjection(patch, \"socket_precheck\")")
        val socketAlreadyApplied = socketPatch.indexOf("APPLY_ALREADY_APPLIED", socketProjection)
        assertTrue("socket dedup must publish content projection before already_applied", socketPrecheck >= 0 && socketPrecheck < socketProjection && socketProjection < socketAlreadyApplied)

        assertFalse(patchWatcher.contains("file_precheck"))
        assertFalse(patchWatcher.contains("patchFile.delete()"))
    }

    @Test
    fun `socket patch requires explicit Lazily editor targeting before receipt`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)
        val socketBranch = patchWatcher
            .substringAfter("\"patch\" -> {")
            .substringBefore("when {")

        val target = socketBranch.indexOf("if (!patch.targetsThisEditor())")
        val queued = socketBranch.indexOf("StateProjectionBridge.recordEditorPatchQueued")
        val apply = socketBranch.indexOf("applyPatch(patch)")
        val ack = socketBranch.indexOf("StateProjectionBridge.recordEditorPatchApplied")

        assertTrue("socket IPC must reject foreign/untargeted delivery before queueing", target >= 0 && target < queued)
        assertTrue("socket IPC must reject foreign/untargeted delivery before applying", target >= 0 && target < apply)
        assertTrue("socket IPC must reject foreign/untargeted delivery before recording receipt", target >= 0 && target < ack)
        assertFalse("plugin-owner compatibility must be absent", patchWatcher.contains("plugin_owner"))
    }

    @Test
    fun `socket reposition honors targeted editor identity before mutating`() {
        val patchWatcherPath = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/PatchWatcher.kt"),
        ).first { Files.exists(it) }
        val patchWatcher = Files.readString(patchWatcherPath)
        val repositionBranch = patchWatcher
            .substringAfter("\"reposition\" -> {")
            .substringBefore("\"refresh_content\" -> {")

        val file = repositionBranch.indexOf("val file = extractStringField(json, \"file\")")
        val editorId = repositionBranch.indexOf("val editorId = extractStringField(json, \"editor_id\")")
        val targetGuard = repositionBranch.indexOf("targetsThisEditorId(editorId)")
        val mutate = repositionBranch.indexOf("repositionBoundaryViaDocument(file, boundaryId, preserveHead)")

        assertTrue("socket reposition must parse the target file", file >= 0)
        assertTrue("socket reposition must parse editor_id", editorId > file)
        assertTrue("socket reposition must reject foreign editor_id before mutating", targetGuard > editorId && targetGuard < mutate)
    }

    @Test
    fun `handles line at very start of user region`() {
        // First line of the user region (no leading newline before it)
        val doc = "<!-- agent:exchange patch=append -->\nFirst line.\nSecond line.\n<!-- /agent:exchange -->\n"

        val result = normalizeExchangePrefixesUtil(doc, listOf("First line."))
        assertTrue(result.contains("❯ First line.\n"))
        // Second line should be unchanged
        assertTrue(result.contains("Second line.\n"))
        assertFalse(result.contains("❯ Second line."))
    }

    @Test
    fun `skips blank lines in target list`() {
        val doc = "<!-- agent:exchange patch=append -->\n\nSome text.\n<!-- /agent:exchange -->\n"
        // Blank lines in the target list must not cause a prefix on blank lines
        val result = normalizeExchangePrefixesUtil(doc, listOf("", "  ", "Some text."))
        assertFalse("Blank lines in doc must not gain prefix", result.contains("❯ \n"))
        assertTrue(result.contains("❯ Some text.\n"))
    }

    @Test
    fun `uses last boundary marker as user-region end`() {
        // Real-world shape: binary inserts fresh boundary at END of exchange (after user prompt).
        // A stale boundary from the prior cycle sits between the old response and the new prompt.
        // Using the LAST boundary puts the user prompt in userRegion → gets prefix.
        // If the FIRST boundary were used, the user prompt would be in agentRegion → no prefix.
        val doc = """
<!-- agent:exchange patch=append -->
### Re: earlier — opus-4-6

Response one.
<!-- agent:boundary:aaa11111 -->
New user prompt.
<!-- agent:boundary:bbb22222 -->
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(doc, listOf("New user prompt."))
        assertTrue(result.contains("❯ New user prompt.\n"))
        // Agent response before the first boundary must NOT be prefixed
        assertFalse(result.contains("❯ Response one."))
    }

    @Test
    fun `reposition before normalization repairs prompt typed after stale boundary`() {
        val doc = """
<!-- agent:exchange patch=append -->
### Re: earlier — gpt-5

Response one.
<!-- agent:boundary:aaa11111 -->
do [#sidecarfallbackstill]. spec-test-build-install-commit-push
<!-- /agent:exchange -->
""".trimStart()

        val normalizedBeforeReposition = normalizeExchangePrefixesUtil(
            doc,
            listOf("do [#sidecarfallbackstill]. spec-test-build-install-commit-push")
        )
        assertFalse(
            "Prompt after the stale boundary is not in the user region until boundary cleanup",
            normalizedBeforeReposition.contains("❯ do [#sidecarfallbackstill]")
        )

        val repositioned = repositionBoundaryToEndUtil(doc, "exchange", "bbb22222")
        assertNotNull(repositioned)
        val result = normalizeExchangePrefixesUtil(
            repositioned!!,
            listOf("do [#sidecarfallbackstill]. spec-test-build-install-commit-push")
        )

        assertTrue(result.contains("❯ do [#sidecarfallbackstill]. spec-test-build-install-commit-push\n"))
        assertTrue(result.contains("<!-- agent:boundary:bbb22222 -->"))
    }

    @Test
    fun `does not prefix assistant verification list before latest boundary`() {
        val doc = """
<!-- agent:exchange patch=append -->
### Re: previous — gpt-5

Implemented.

Verification:
- Passed focused tests:
  - `cargo test normalize_prefix`
- `cargo test` is still red on a pre-existing failure.
<!-- agent:boundary:aaa11111 -->
New user prompt.
<!-- agent:boundary:bbb22222 -->
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(
            doc,
            listOf(
                "- Passed focused tests:",
                "  - `cargo test normalize_prefix`",
                "- `cargo test` is still red on a pre-existing failure.",
                "New user prompt."
            )
        )

        assertTrue(result.contains("Verification:\n- Passed focused tests:\n  - `cargo test normalize_prefix`\n- `cargo test` is still red on a pre-existing failure."))
        assertTrue(result.contains("❯ New user prompt.\n"))
        assertFalse(result.contains("❯ - Passed focused tests:"))
        assertFalse(result.contains("❯   - `cargo test normalize_prefix`"))
        assertFalse(result.contains("❯ - `cargo test` is still red on a pre-existing failure."))
    }

    @Test
    fun `does not treat prefixed markdown response labels as fresh prompts`() {
        val doc = """
            <!-- agent:exchange patch=append -->
            ### Re: previous — gpt-5

Implemented.

❯ **Verification:** Both redirects confirmed via `curl`.
❯ **Commit / push:**
- `abc1234` pushed.
do #next. spec-test-build-install-commit-push
<!-- agent:boundary:bbb22222 -->
<!-- /agent:exchange -->
""".trimStart()

        val result = normalizeExchangePrefixesUtil(
            doc,
            listOf(
                "**Verification:** Both redirects confirmed via `curl`.",
                "**Commit / push:**",
                "- `abc1234` pushed.",
                "do #next. spec-test-build-install-commit-push"
            )
        )

        assertTrue(result.contains("❯ **Verification:** Both redirects confirmed via `curl`.\n"))
        assertTrue(result.contains("❯ **Commit / push:**\n- `abc1234` pushed."))
        assertFalse(result.contains("❯ - `abc1234` pushed."))
        assertTrue(result.contains("❯ do #next. spec-test-build-install-commit-push\n"))
    }

    @Test
    fun `does not reclassify quoted response targets as prompts`() {
        val doc = """
            <!-- agent:exchange patch=append -->
            ### Re: Response (HEAD)

            > Please install the model.

            Installed the model in the backend.

            > Can the rust FPE engine be directly embedded in the backend?

            Yes. The Go backend can call the embedded Rust library.
            The separate ONNX path remains optional.
            <!-- agent:boundary:c1b2f576:haiven-dev -->
            <!-- /agent:exchange -->
        """.trimIndent()
        val targets = listOf(
            "> Please install the model.",
            "Installed the model in the backend.",
            "> Can the rust FPE engine be directly embedded in the backend?",
            "Yes. The Go backend can call the embedded Rust library.",
            "The separate ONNX path remains optional.",
        )

        assertEquals(doc, normalizeExchangePrefixesUtil(doc, targets))
    }

    @Test
    fun `remote apply keeps a short single site edit as one hunk`() {
        val before = "alpha\nbeta\ngamma\n"
        val after = "alpha\nbeta!\ngamma\n"
        val hunks = remoteEditorApplyHunksUtil(before, after)
        assertEquals(1, hunks.size)
        assertTrue(hunks[0].replacement.length <= REMOTE_APPLY_SINGLE_HUNK_CHARS)
        assertEquals(after, applyDocumentHunks(before, hunks))
        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        assertEquals(emptyList<DocumentHunk>(), remoteEditorApplyHunksUtil(before, before))
    }

    @Test
    fun `remote apply splits distant edits whose collapsed span exceeds one slice`() {
        val gap = (1..2000).joinToString("\n") { "unique line $it" }
        val before = "HEAD\n$gap\nTAIL\n"
        val after = "HEAD!\n$gap\nTAIL!\n"
        val collapsed = minimalDocumentEditUtil(before, after)
        assertNotNull(collapsed)
        val span = collapsed!!.end - collapsed.start
        assertTrue(span > REMOTE_APPLY_SINGLE_HUNK_CHARS)
        val hunks = remoteEditorApplyHunksUtil(before, after)
        assertTrue("distant edits stay separate slices", hunks.size >= 2)
        assertTrue(hunks.all { it.replacement.length < 100 })
        assertEquals(after, applyDocumentHunks(before, hunks))
        assertEquals(after, applyHunksFromTheEnd(before, hunks))
        val middle = before.indexOf("unique line 1000")
        val mapped = mapOffsetThroughReplacement(middle, hunks)
        assertEquals("unique line 1000", after.substring(mapped, mapped + "unique line 1000".length))
    }

    /** A visible buffer that counts every character the comparison reads. */
    private class CountingCharSequence(private val text: String) : CharSequence {
        var reads = 0L
        override val length: Int get() = text.length
        override fun get(index: Int): Char {
            reads++
            return text[index]
        }
        override fun subSequence(startIndex: Int, endIndex: Int): CharSequence =
            text.subSequence(startIndex, endIndex)
        override fun toString(): String = text
    }

    @Test
    fun `remote apply reads a 1 MB visible buffer at most once`() {
        // `#keystrokeproportional`: the EDT compared the visible buffer against
        // both the expected baseline and the target, two full passes per apply.
        val expected = "operator prose line\n".repeat(52_000)
        // Same length, differing only in the last line: a second comparison
        // against the visible buffer would read it all again.
        val target = expected.dropLast("line\n".length) + "LINE\n"
        assertTrue(expected.length > 1_000_000)

        val atBaseline = CountingCharSequence(expected)
        assertEquals(
            RemoteApplyVisibleMatch(matchesExpected = true, matchesTarget = false),
            remoteApplyVisibleMatchUtil(expected, target, atBaseline),
        )
        assertTrue(
            "the baseline buffer is scanned once, not once per candidate (${atBaseline.reads} reads)",
            atBaseline.reads <= expected.length,
        )

        val atTarget = CountingCharSequence(target)
        assertEquals(
            RemoteApplyVisibleMatch(matchesExpected = false, matchesTarget = true),
            remoteApplyVisibleMatchUtil(expected, target, atTarget),
        )
        val advanced = CountingCharSequence(expected + "typed")
        assertEquals(
            RemoteApplyVisibleMatch(matchesExpected = false, matchesTarget = false),
            remoteApplyVisibleMatchUtil(expected, target, advanced),
        )
        assertEquals(
            RemoteApplyVisibleMatch(matchesExpected = true, matchesTarget = true),
            remoteApplyVisibleMatchUtil(expected, expected, CountingCharSequence(expected)),
        )
        val source =
            Files.readString(Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"))
        val edt = source.substringAfter("    private fun applyRemoteTextOnEdt(").substringBefore("\n    private fun ")
        assertTrue(edt.contains("remoteApplyVisibleMatchUtil("))
        assertFalse(edt.contains("pending.targetText.contentEquals(visible)"))
    }

    @Test
    fun `markdown sticky lines are suppressed only for a large agent-doc markdown file`() {
        assertFalse(
            shouldSuppressMarkdownStickyLinesUtil(
                chars = LARGE_EDITOR_VIEW_CHARS - 1,
                markdownFile = true,
                agentDocDocument = true,
                alreadyDisabled = false,
            ),
        )
        assertTrue(
            shouldSuppressMarkdownStickyLinesUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = true,
                agentDocDocument = true,
                alreadyDisabled = false,
            ),
        )
        assertFalse(
            shouldSuppressMarkdownStickyLinesUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = false,
                agentDocDocument = true,
                alreadyDisabled = false,
            ),
        )
        assertFalse(
            shouldSuppressMarkdownStickyLinesUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = true,
                agentDocDocument = false,
                alreadyDisabled = false,
            ),
        )
        assertFalse(
            shouldSuppressMarkdownStickyLinesUtil(
                chars = LARGE_EDITOR_VIEW_CHARS,
                markdownFile = true,
                agentDocDocument = true,
                alreadyDisabled = true,
            ),
        )
    }

    private fun applyHunksFromTheEnd(before: String, hunks: List<DocumentHunk>): String {
        val text = StringBuilder(before)
        for (hunk in hunks.asReversed()) {
            if (hunk.start == hunk.end && hunk.replacement.isEmpty()) continue
            text.replace(hunk.start, hunk.end, hunk.replacement)
        }
        return text.toString()
    }
}
