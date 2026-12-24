package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.shell.ImplAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.CommonDataKeys
import com.intellij.openapi.application.ReadAction
import com.intellij.openapi.editor.Document
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.Disposer
import com.intellij.openapi.vfs.VirtualFile

/**
 * Action that routes the active document through the Project Controller editor_route RPC.
 *
 * Triggered by Ctrl+Shift+Alt+A (configurable in Keymap settings). Only enabled when the active
 * editor has a .md file open.
 *
 * Saves the active document and routes immediately. Manual Run stays intentionally stateless so the
 * editor does not try to infer whether the tmux session is "already running" or otherwise
 * mid-recovery.
 */
class SubmitAction : ImplAction {

    companion object {
        private val LOG =
            com.intellij.openapi.diagnostic.Logger.getInstance(SubmitAction::class.java)
    }

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val file = e.getData(CommonDataKeys.VIRTUAL_FILE) ?: return
        submit(project, file)
    }

    internal fun submit(project: Project, file: VirtualFile) {
        LOG.warn("[run] actionPerformed: ${file.name}")
        val fileDocumentManager = FileDocumentManager.getInstance()
        val document = ReadAction.compute<Document?, RuntimeException> { fileDocumentManager.getDocument(file) }
        val saveStage =
            if (document == null) {
                "document_not_loaded"
            } else {
                // IntelliJ Local History can throw an AssertionError while saving
                // a valid document when its private store is corrupt. Saving is
                // best-effort for dispatch; log the failure and continue.
                // GH #590: this save refreshes a stale disk stamp before it writes.
                // That refresh is not a save event, so an unsaved queue cleanup
                // plus a pending prompt queues File Cache Conflict and the reload
                // veto refuses to drop the prompt. Keep memory for this save only.
                val keepMemory = Disposer.newDisposable("agent-doc run keep-memory")
                try {
                    installVisiblePersistKeepMemory(
                        fileDocumentManager,
                        keepMemory,
                    ) { message, error ->
                        LOG.warn("[run] $message", error)
                    }
                    fileDocumentManager.saveDocument(document)
                    "active_document_saved"
                } catch (failure: Throwable) {
                    LOG.warn(
                        "[run] saveDocument failed; continuing dispatch: ${failure.message}",
                        failure,
                    )
                    "active_document_save_failed"
                } finally {
                    Disposer.dispose(keepMemory)
                }
            }

        GenerationWork.executeOnPooledThread {
            if (project.isDisposed || !file.isValid) return@executeOnPooledThread
            val resolved =
                try {
                    TerminalUtil.resolveProject(project, file)
                } catch (failure: Throwable) {
                    LOG.warn("[run] project resolution failed for ${file.path}", failure)
                    return@executeOnPooledThread
                }
            val (cwd, relativePath) = resolved
            val attempt =
                RunAgentDocAttemptLedger.begin(
                    cwd = cwd,
                    relativePath = relativePath,
                    filePath = file.path,
                    focusedFile = file.path,
                )
            attempt.recordIfCurrent(saveStage)
            GenerationWork.invokeLater {
                if (project.isDisposed || !file.isValid) {
                    attempt.finishIfCurrent(
                        "document_unavailable",
                        error = "project disposed or file invalid",
                    )
                    return@invokeLater
                }
                if (!attempt.isCurrent()) return@invokeLater
                attempt.recordIfCurrent("route_start_agent_doc")
                IdeTerminalCoordinator.startInPane(
                    project = project,
                    cwd = cwd,
                    relativePath = relativePath,
                    onReady = {
                        LOG.warn("[run] invoking sendToTerminal after agent-doc start: ${file.name}")
                        TerminalUtil.sendToTerminal(
                            project,
                            file,
                            attempt = attempt,
                            resolved = resolved,
                        )
                        TurnStateBannerRefresher.getInstance(project).requestRefresh(file, "run-agent-doc")
                    },
                    onFailure = { detail ->
                        attempt.finishIfCurrent("route_start_agent_doc_failed", error = detail)
                        TerminalUtil.notifyError(project, "Failed to start Agent Doc: $detail")
                    },
                )
            }
        }
    }

    override fun update(e: AnActionEvent) {
        val file = e.getData(CommonDataKeys.VIRTUAL_FILE)
        e.presentation.isEnabledAndVisible = file != null && file.extension?.lowercase() == "md"
    }
}
