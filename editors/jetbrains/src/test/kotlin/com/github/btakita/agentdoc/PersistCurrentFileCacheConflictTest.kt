package com.github.btakita.agentdoc

import com.intellij.openapi.Disposable
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files
import java.nio.file.Paths

/**
 * GH #461: `saveDocument` refreshes a stale disk stamp before writing. That
 * refresh is not a save event, so an unsaved document queues File Cache
 * Conflict and the save is vetoed. The measured stamps were document 149907
 * and file 149465, with the visible bytes already equal to the expected
 * revision. Keeping memory across that one save must not queue.
 */
class PersistCurrentFileCacheConflictTest {
    @Test
    fun `measured pre-save refresh queues unless memory is kept`() {
        assertTrue(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = false,
                documentUnsaved = true,
                documentStamp = 149907,
                oldFileStamp = 149465,
                keepMemoryChanges = false,
            ),
        )
        assertFalse(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = false,
                documentUnsaved = true,
                documentStamp = 149907,
                oldFileStamp = 149465,
                keepMemoryChanges = true,
            ),
        )
    }

    @Test
    fun `a real save event or a saved document does not queue`() {
        assertFalse(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = true,
                documentUnsaved = true,
                documentStamp = 149907,
                oldFileStamp = 149465,
                keepMemoryChanges = false,
            ),
        )
        assertFalse(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = false,
                documentUnsaved = false,
                documentStamp = 149907,
                oldFileStamp = 149465,
                keepMemoryChanges = false,
            ),
        )
        assertFalse(
            preSaveRefreshQueuesFileCacheConflict(
                eventFromSave = false,
                documentUnsaved = true,
                documentStamp = 149465,
                oldFileStamp = 149465,
                keepMemoryChanges = false,
            ),
        )
    }

    @Test
    fun `keep memory is installed for the save and names that resolution`() {
        val manager = RecordingConflictManager()
        val parent = TestParent()

        assertTrue(installVisiblePersistKeepMemory(manager, parent) { _, _ -> })
        assertEquals(VISIBLE_PERSIST_KEEP_MEMORY_RESOLUTION, manager.resolution)
        assertSame(parent, manager.parent)
    }

    @Test
    fun `a platform without the override still reports that it was not installed`() {
        var warned = false
        assertFalse(installVisiblePersistKeepMemory(Any(), TestParent()) { _, _ -> warned = true })
        assertFalse(warned)
        assertNull(findVisiblePersistKeepMemoryOverride(Any::class.java))
    }

    @Test
    fun `an override that throws does not queue and warns once`() {
        var warnings = 0
        val manager = ThrowingConflictManager()
        assertFalse(installVisiblePersistKeepMemory(manager, TestParent()) { _, _ -> warnings++ })
        assertFalse(installVisiblePersistKeepMemory(manager, TestParent()) { _, _ -> warnings++ })
        assertEquals(1, warnings)
    }

    @Test
    fun `persist current keeps memory around the single document save`() {
        val manager = readPluginSource("CrdtReplicaManager.kt")
        val body = manager
            .substringAfter("private fun persistCurrentVisibleRevision(")
            .substringBefore("private fun projectNativeSaveReceipt(")
        val install = body.indexOf("installVisiblePersistKeepMemory(")
        val save = body.indexOf("saveDocument(document)")
        val release = body.indexOf("Disposer.dispose(keepMemory)")

        assertTrue(install >= 0)
        assertTrue(save > install)
        assertTrue(release > save)
        assertTrue(body.contains("agent-doc persist-current keep-memory"))
        assertFalse(body.contains("reloadFromDisk("))
        assertTrue(body.indexOf("visibleHash.equals(expectedContentHash") < install)
        assertTrue(body.indexOf("replicaText != visibleText") < install)
    }

    private fun readPluginSource(name: String): String {
        val path = listOf(
            Paths.get("src/main/kotlin/com/github/btakita/agentdoc/$name"),
            Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/$name"),
        ).first { Files.exists(it) }
        return Files.readString(path)
    }
}

private class TestParent : Disposable {
    override fun dispose() = Unit
}

private class RecordingConflictManager {
    var resolution: String? = null
    var parent: Disposable? = null

    @Suppress("unused")
    fun overrideConflictResolution(resolution: Resolution, parent: Disposable) {
        this.resolution = resolution.name
        this.parent = parent
    }

    enum class Resolution { ASK, MERGE, KEEP_MEMORY_CHANGES }
}

private class ThrowingConflictManager {
    @Suppress("unused")
    fun overrideConflictResolution(
        @Suppress("UNUSED_PARAMETER") resolution: Resolution,
        @Suppress("UNUSED_PARAMETER") parent: Disposable,
    ): Unit = throw IllegalStateException("resolver refused")

    enum class Resolution { KEEP_MEMORY_CHANGES }
}
