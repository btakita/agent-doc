package com.github.btakita.agentdoc

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ModalityState
import javax.swing.SwingUtilities

/**
 * `replicastrandreload`: run a READ-ONLY editor-state snapshot on the EDT
 * without waiting for an open modal dialog to close.
 *
 * `invokeAndWait(runnable)` from a pooled thread uses the non-modal state, so
 * the runnable waits until every modal dialog is dismissed. Measured
 * 2026-12-03 (IDE pid 1955416): an IDE feedback-survey dialog stayed open from
 * about 17:26 to 17:41. The native reload coordinator's liveness republish
 * blocked inside such a capture and held the application reload gate the whole
 * time (no retry could start), and every `editor_replica_reregister` IPC
 * handler blocked in its document capture until the native listener hit its
 * 64-handler cap and reset every new connection: `reregister=not_delivered`,
 * `reregister-editor` answered `delivery_failed_to_all:1`, and the missing
 * replicas of `agent-doc-bugs.md` and `sdk-dev.md` could not be rebuilt. Both
 * completed at 17:41:11, one second after the dialog was submitted.
 *
 * [ModalityState.any] is reserved for runnables that do not modify PSI, VFS or
 * documents; every caller here only reads open files, documents and their text.
 * Writes keep the default modality.
 */
internal fun readOnlyEditorSnapshotOnEdt(snapshot: () -> Unit) {
    if (SwingUtilities.isEventDispatchThread()) {
        snapshot()
    } else {
        ApplicationManager.getApplication().invokeAndWait(snapshot, ModalityState.any())
    }
}
