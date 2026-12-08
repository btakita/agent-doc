package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.shell.ImplAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.CommonDataKeys
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.editor.ex.EditorEx
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.fileEditor.TextEditor
import com.intellij.openapi.fileEditor.ex.FileEditorManagerEx
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.Messages
import com.intellij.openapi.vfs.VirtualFile

/**
 * Keeps explicit claim mutations from racing an editable IntelliJ buffer.
 *
 * Claim may scaffold an empty document through the external CLI before that document has a CRDT
 * replica. Save the one target document, fail closed if it remains dirty, and temporarily put all
 * of its editor views in viewer mode. The synchronous VFS refresh happens before editing is
 * restored, so IntelliJ observes the CLI write as a clean reload instead of a File Cache Conflict.
 */
internal class ClaimDocumentFence private constructor(
    private val file: VirtualFile,
    private val editorsToRestore: List<EditorEx>,
) {
    companion object {
        fun acquire(project: Project, file: VirtualFile): ClaimDocumentFence {
            val fileDocumentManager = FileDocumentManager.getInstance()
            val document = fileDocumentManager.getDocument(file)
            if (document != null) {
                fileDocumentManager.saveDocument(document)
                check(!fileDocumentManager.isDocumentUnsaved(document)) {
                    "the active document is still unsaved after saveDocument"
                }
            }

            val editorsToRestore = FileEditorManager.getInstance(project)
                .getEditors(file)
                .filterIsInstance<TextEditor>()
                .mapNotNull { it.editor as? EditorEx }
                .filterNot { it.isViewer }
            editorsToRestore.forEach { it.isViewer = true }
            return ClaimDocumentFence(file, editorsToRestore)
        }
    }

    fun release(afterRelease: (() -> Unit)? = null) {
        try {
            if (file.isValid) file.refresh(false, false)
        } finally {
            GenerationWork.invokeLater {
                editorsToRestore.forEach { editor ->
                    if (!editor.isDisposed) editor.isViewer = false
                }
                afterRelease?.invoke()
            }
        }
    }
}

/**
 * Action that claims the focused .md file and syncs the tmux layout.
 *
 * Triggered by Ctrl+Shift+Alt+C (configurable in Keymap settings).
 * 1. Runs `agent-doc claim <file>` on the focused file (adds frontmatter if missing)
 * 2. Runs SyncLayoutAction.syncLayout() to arrange tmux panes
 *
 * The claim step is essential for unclaimed files — it generates the session UUID
 * and scaffolds components. Sync alone can't manage files without session UUIDs.
 *
 * Cross-session reject UX: when the focused pane lives in a tmux session other
 * than the configured project session, `agent-doc claim` exits non-zero and emits
 * a structured `[claim] cross-session-reject ...` marker (claim.rs). Instead of
 * surfacing the raw exit-1 text, this action parses the marker and prompts the
 * user with New Pane in This Session / Force Claim / Switch Project Session / Cancel.
 */
class ClaimAction : ImplAction {

    internal data class PositionEvidence(
        val relativePath: String,
        val layout: LayoutDetector.EditorLayoutEvidence,
    ) {
        fun resolve(): String? {
            val columns = try {
                LayoutDetector.detectEditorLayout(layout)?.columns
            } catch (e: Exception) {
                LOG.warn("[claim] editor column hint unavailable", e)
                null
            } ?: return null
            val index = columns.indexOfFirst { relativePath in it.files }
            return when {
                index < 0 -> null
                index == 0 -> "left"
                index == columns.lastIndex -> "right"
                else -> null
            }
        }
    }

    companion object {
        private val LOG = Logger.getInstance(ClaimAction::class.java)

        internal const val CLAIM_PROCESS_TIMEOUT_MS = 30_000L

        /** Stable marker prefix emitted by `agent-doc claim` on a cross-session reject. */
        const val CROSS_SESSION_REJECT_MARKER = "[claim] cross-session-reject"

        /** Parsed cross-session-reject signal from `agent-doc claim` stderr. */
        data class CrossSessionReject(
            val paneId: String,
            val paneSession: String,
            val configured: String,
        )

        /**
         * Parse the structured cross-session-reject marker emitted by
         * `agent-doc claim` (claim.rs `cross_session_reject_marker`). Returns null
         * when the output carries no such marker or is missing a field. Field
         * order in the marker is stable (`pane_id`, `pane_session`, `configured`)
         * but this parser is order-independent.
         */
        fun parseCrossSessionReject(output: String): CrossSessionReject? {
            val line = output.lineSequence()
                .firstOrNull { it.contains(CROSS_SESSION_REJECT_MARKER) } ?: return null
            val fields = line.substringAfter(CROSS_SESSION_REJECT_MARKER)
                .trim()
                .split(Regex("\\s+"))
                .mapNotNull { tok ->
                    val eq = tok.indexOf('=')
                    if (eq <= 0) null else tok.substring(0, eq) to tok.substring(eq + 1)
                }
                .toMap()
            val paneId = fields["pane_id"] ?: return null
            val paneSession = fields["pane_session"] ?: return null
            val configured = fields["configured"] ?: return null
            return CrossSessionReject(paneId, paneSession, configured)
        }

        internal fun shouldSyncLayoutAfterClaim(exitCode: Int): Boolean = exitCode == 0

        internal const val CONTROL_SESSION_DIALOG_TITLE = "Claim Control Session — Cross-Session"

        /** Capture the focused editor split on the EDT for the claim worker. */
        internal fun captureEditorPosition(project: Project, file: VirtualFile): PositionEvidence? {
            val managerEx = FileEditorManagerEx.getInstanceEx(project)
            if (managerEx.windows.size <= 1) return null
            val layout = LayoutDetector.captureEditorLayoutEvidence(project) ?: return null
            return PositionEvidence(TerminalUtil.relativePath(project, file), layout)
        }

        /**
         * `clientId` (`#ideriderindependentnav` P6) names this IDE's navigation lane: with
         * `editor_navigation = "per_installation"` a pane the claim provisions lives in this
         * IDE's own lane session. The binary must be at least as new as this plugin.
         */
        internal fun buildClaimCommand(
            agentDoc: String,
            relativePath: String,
            position: String?,
            force: Boolean,
            newPane: Boolean,
            clientId: String? = null,
        ): List<String> {
            val cmd = mutableListOf(agentDoc, "claim", relativePath)
            when {
                newPane -> cmd.add("--new-pane")
                force -> cmd.add("--force")
            }
            if (!newPane && position != null) cmd.addAll(listOf("--position", position))
            clientId?.takeIf { it.isNotBlank() }?.let { cmd.addAll(listOf("--client-id", it)) }
            return cmd
        }
    }

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val file = e.getData(CommonDataKeys.VIRTUAL_FILE) ?: return

        val (cwd, relativePath) = TerminalUtil.resolveProject(project, file)
        // Without --position, claim falls back to the last active tmux pane (wrong).
        val positionEvidence = captureEditorPosition(project, file)

        launchClaim(
            project,
            file,
            cwd,
            relativePath,
            { positionEvidence?.resolve() },
            force = false,
            newPane = false,
            allowCrossSessionPrompt = true,
        )
    }

    internal fun launchClaim(
        project: Project,
        file: VirtualFile,
        cwd: String,
        relativePath: String,
        resolvePosition: () -> String?,
        force: Boolean,
        newPane: Boolean,
        allowCrossSessionPrompt: Boolean,
        dialogTitle: String = CONTROL_SESSION_DIALOG_TITLE,
    ) {
        val fence = try {
            ClaimDocumentFence.acquire(project, file)
        } catch (failure: Throwable) {
            TerminalUtil.notifyError(
                project,
                "Claim was not started because IDEA could not save the active document: ${failure.message}",
            )
            return
        }

        GenerationWork.executeOnPooledThread {
            var pendingReject: Pair<CrossSessionReject, String?>? = null
            try {
                val position = resolvePosition()
                TmuxPaneFocusSync.recordCurrentTmuxFocus(project)
                val agentDoc = TerminalUtil.resolveAgentDoc(cwd)
                val (exitCode, output) = runClaim(
                    cwd, agentDoc, relativePath, position, force, newPane,
                )
                if (exitCode == 0) {
                    TerminalUtil.showHint(project, output.ifEmpty { "Claimed $relativePath" })
                    SyncLayoutAction.syncLayout(project, notify = false, noAutostart = false)
                } else {
                    val reject = parseCrossSessionReject(output)
                    if (allowCrossSessionPrompt && reject != null) {
                        pendingReject = reject to position
                    } else {
                        TerminalUtil.notifyError(project, "Claim failed (exit $exitCode):\n$output")
                    }
                }
            } catch (ex: Exception) {
                TerminalUtil.notifyError(project, "Failed to run agent-doc claim: ${ex.message}")
            } finally {
                val recovery = pendingReject
                fence.release {
                    if (recovery != null) {
                        val (reject, position) = recovery
                        val agentDoc = TerminalUtil.resolveAgentDoc(cwd)
                        promptCrossSessionChoice(
                            project,
                            file,
                            cwd,
                            agentDoc,
                            relativePath,
                            position,
                            reject,
                            dialogTitle,
                        )
                    }
                }
            }
        }
    }

    /** Run `agent-doc claim <rel> [--force] [--position P]`; returns (exitCode, merged output). */
    private fun runClaim(
        cwd: String,
        agentDoc: String,
        relativePath: String,
        position: String?,
        force: Boolean,
        newPane: Boolean,
    ): Pair<Int, String> {
        val cmd = buildClaimCommand(
            agentDoc,
            relativePath,
            position,
            force,
            newPane,
            CpRouteClient.navigationClientId,
        )
        LOG.debug("claim: ${cmd.joinToString(" ")}")
        val result = SyncLayoutAction.runCommandWithTimeout(cmd, cwd, CLAIM_PROCESS_TIMEOUT_MS)
        val output = if (result.timedOut) {
            listOf(result.output, "Claim timed out after ${CLAIM_PROCESS_TIMEOUT_MS / 1_000} seconds")
                .filter { it.isNotEmpty() }
                .joinToString("\n")
        } else {
            result.output
        }
        return result.exitCode to output
    }

    /** Run `agent-doc session set <session>`; returns (exitCode, merged output). */
    private fun runSessionSet(cwd: String, agentDoc: String, session: String): Pair<Int, String> {
        val result = SyncLayoutAction.runCommandWithTimeout(
            listOf(agentDoc, "session", "set", session),
            cwd,
            CLAIM_PROCESS_TIMEOUT_MS,
        )
        return result.exitCode to result.output
    }

    /** Show the cross-session recovery dialog on the EDT and dispatch the chosen recovery. */
    private fun promptCrossSessionChoice(
        project: Project,
        file: VirtualFile,
        cwd: String,
        agentDoc: String,
        relativePath: String,
        position: String?,
        reject: CrossSessionReject,
        dialogTitle: String,
    ) {
        GenerationWork.invokeLater {
            val choice = Messages.showDialog(
                project,
                "Pane ${reject.paneId} is in tmux session '${reject.paneSession}', but this project's " +
                    "configured session is '${reject.configured}'.\n\nHow do you want to claim it?",
                dialogTitle,
                arrayOf("New Pane in This Session", "Force Claim", "Switch Project Session", "Cancel"),
                0,
                Messages.getQuestionIcon(),
            )
            when (choice) {
                0 -> runClaimChoice(
                    project, file, cwd, agentDoc, relativePath, position,
                    switchTo = null, force = false, newPane = true, dialogTitle = dialogTitle,
                )
                1 -> runClaimChoice(
                    project, file, cwd, agentDoc, relativePath, position,
                    switchTo = null, force = true, newPane = false, dialogTitle = dialogTitle,
                )
                2 -> runClaimChoice(
                    project, file, cwd, agentDoc, relativePath, position,
                    switchTo = reject.paneSession, force = false, newPane = false,
                    dialogTitle = dialogTitle,
                )
                else -> { /* Cancel — leave the file unclaimed, no mutation */ }
            }
        }
    }

    /**
     * Off-EDT: optionally switch the project session, then (re-)claim. `force`
     * re-runs claim with `--force`; `switchTo` first runs `session set` so the
     * configured session matches the pane before a normal claim.
     */
    private fun runClaimChoice(
        project: Project,
        file: VirtualFile,
        cwd: String,
        agentDoc: String,
        relativePath: String,
        position: String?,
        switchTo: String?,
        force: Boolean,
        newPane: Boolean,
        dialogTitle: String,
    ) {
        if (switchTo != null) {
            GenerationWork.executeOnPooledThread {
                val (setExit, setOut) = runSessionSet(cwd, agentDoc, switchTo)
                GenerationWork.invokeLater {
                    if (setExit != 0) {
                        TerminalUtil.notifyError(
                            project,
                            "Switch project session failed (exit $setExit):\n$setOut",
                        )
                    } else {
                        launchClaim(
                            project,
                            file,
                            cwd,
                            relativePath,
                            { position },
                            force,
                            newPane,
                            allowCrossSessionPrompt = false,
                            dialogTitle,
                        )
                    }
                }
            }
            return
        }
        launchClaim(
            project,
            file,
            cwd,
            relativePath,
            { position },
            force,
            newPane,
            allowCrossSessionPrompt = false,
            dialogTitle,
        )
    }

    override fun update(e: AnActionEvent) {
        val file = e.getData(CommonDataKeys.VIRTUAL_FILE)
        e.presentation.isEnabledAndVisible =
            file != null && file.extension?.lowercase() == "md"
    }
}
