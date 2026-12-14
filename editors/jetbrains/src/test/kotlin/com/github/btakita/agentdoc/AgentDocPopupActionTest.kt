package com.github.btakita.agentdoc

import com.intellij.openapi.actionSystem.AnAction
import com.intellij.openapi.actionSystem.AnActionEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory

class AgentDocPopupActionTest {
    @Test
    fun `primary popup keeps clear session context numbered ninth`() {
        assertEquals(
            listOf(
                "AgentDoc.Submit",
                "AgentDoc.InitSession",
                "AgentDoc.FixDocument",
                "AgentDoc.Claim",
                "AgentDoc.CompactExchange",
                "AgentDoc.ShowSessionStatus",
                "AgentDoc.RestartSupervisorProcess",
                "AgentDoc.RestartAgent",
                "AgentDoc.ClearSessionContext",
                "AgentDoc.ClaimArtifact",
                "AgentDoc.LintDocument",
                "AgentDoc.CancelTurn",
                "AgentDoc.CopySessionDiagnostics",
                "AgentDoc.SyncLayout",
                "AgentDoc.LoadTmuxWindow",
                "AgentDoc.RefreshEnvironment",
                "AgentDoc.Dashboard",
                "AgentDoc.TreeStatus",
                "AgentDoc.QueueView",
            ),
            AgentDocPopupAction.PRIMARY_ACTION_IDS,
        )
        assertEquals("AgentDoc.ClearSessionContext", AgentDocPopupAction.PRIMARY_ACTION_IDS[8])
        assertEquals("AgentDoc.ClaimArtifact", AgentDocPopupAction.PRIMARY_ACTION_IDS[9])
        assertEquals(1, AgentDocPopupAction.PRIMARY_ACTION_IDS.count { it == "AgentDoc.ClearSessionContext" })
        assertFalse(AgentDocPopupAction.OVERFLOW_ACTION_IDS.contains("AgentDoc.ClaimArtifact"))
        assertFalse(AgentDocPopupAction.PRIMARY_ACTION_IDS.contains("AgentDoc.InterruptClearSessionContext"))
        assertFalse(AgentDocPopupAction.PRIMARY_ACTION_IDS.contains("AgentDoc.RunWithJunie"))
        assertFalse(AgentDocPopupAction.PRIMARY_ACTION_IDS.contains("AgentDoc.ForceClaim"))
    }

    @Test
    fun `overflow popup actions keep junie and force claim available`() {
        assertEquals(
            listOf(
                "AgentDoc.StartAgentDoc",
                "AgentDoc.InstallCli",
                "AgentDoc.UpdateChannel",
                "AgentDoc.RunWithJunie",
                "AgentDoc.ForceClaim",
                "AgentDoc.InterruptClearSessionContext",
                // #plugin-cleanup-menu-command: operator session-hygiene commands
                // stay on the same popup, after the numbered block.
                "AgentDoc.ResyncFixSessions",
                "AgentDoc.GcStaleSessions",
                "AgentDoc.StopAgent",
                "AgentDoc.KillSupervisor",
                "AgentDoc.GoToSection",
                "AgentDoc.RepoContextExplorer",
                "AgentDoc.About",
            ),
            AgentDocPopupAction.OVERFLOW_ACTION_IDS,
        )
    }

    private class StubAction(val id: String) : AnAction() {
        override fun actionPerformed(e: AnActionEvent) = Unit
    }

    @Test
    fun `alt space popup lists every action on the first screen`() {
        val source = File("src/main/kotlin/com/github/btakita/agentdoc/AgentDocPopupAction.kt").readText()
        assertFalse("the Alt+Space popup must not nest a More Actions menu", source.contains("More Actions"))
        assertTrue(source.contains("resolve(PRIMARY_ACTION_IDS)"))
        assertTrue(source.contains("resolve(OVERFLOW_ACTION_IDS)"))
    }

    @Test
    fun `popup omits a client-only action the backend did not register`() {
        // GH #375: under Remote Dev the backend builds the popup from its own ActionManager,
        // where the frontend-only AgentDoc.UpdateChannel is not registered. It returned null
        // and DefaultActionGroup.add threw, so the popup never opened.
        val registered = AgentDocPopupAction.OVERFLOW_ACTION_IDS
            .filter { it !in AgentDocPopupAction.CLIENT_ONLY_ACTION_IDS }
            .associateWith(::StubAction)
        val unexpected = mutableListOf<String>()
        val resolved = AgentDocPopupAction.resolveActions(
            AgentDocPopupAction.OVERFLOW_ACTION_IDS,
            registered::get,
        ) { unexpected += it }
        assertEquals(registered.keys.toList(), resolved.map { (it as StubAction).id })
        assertEquals("client-only omission is expected, not reported", emptyList<String>(), unexpected)
    }

    @Test
    fun `popup reports and skips any other unregistered action instead of adding null`() {
        val ids = listOf("AgentDoc.Submit", "AgentDoc.Missing", "AgentDoc.About")
        val registered = mapOf("AgentDoc.Submit" to StubAction("AgentDoc.Submit"), "AgentDoc.About" to StubAction("AgentDoc.About"))
        val unexpected = mutableListOf<String>()
        val resolved = AgentDocPopupAction.resolveActions(ids, registered::get) { unexpected += it }
        assertEquals(listOf("AgentDoc.Submit", "AgentDoc.About"), resolved.map { (it as StubAction).id })
        assertEquals(listOf("AgentDoc.Missing"), unexpected)
    }

    @Test
    fun `single-process popup keeps the client-only action when it is registered`() {
        val all = (AgentDocPopupAction.PRIMARY_ACTION_IDS + AgentDocPopupAction.OVERFLOW_ACTION_IDS)
            .associateWith(::StubAction)
        val resolved = AgentDocPopupAction.resolveActions(AgentDocPopupAction.OVERFLOW_ACTION_IDS, all::get)
        assertEquals(AgentDocPopupAction.OVERFLOW_ACTION_IDS, resolved.map { (it as StubAction).id })
        assertTrue(AgentDocPopupAction.CLIENT_ONLY_ACTION_IDS.all { it in AgentDocPopupAction.OVERFLOW_ACTION_IDS })
    }

    private val pluginXml = File("src/main/resources/META-INF/plugin.xml")

    private fun actionElements(): List<Element> {
        val document = DocumentBuilderFactory.newInstance().newDocumentBuilder().parse(pluginXml)
        val nodes = document.getElementsByTagName("action")
        return (0 until nodes.length).map { nodes.item(it) as Element }
    }

    private fun Element.children(tag: String): List<Element> {
        val nodes = getElementsByTagName(tag)
        return (0 until nodes.length).map { nodes.item(it) as Element }
    }

    private fun Element.keystrokes(keymap: String): List<String> =
        children("keyboard-shortcut")
            .filter { it.getAttribute("keymap") == keymap }
            .map { it.getAttribute("first-keystroke").trim().lowercase().split(Regex("\\s+")).joinToString(" ") }

    private fun Element.defaultKeystrokes(): List<String> = keystrokes("\$default")

    @Test
    fun `every declared agent-doc action is reachable from the popup`() {
        // #gh116: StopAgent and KillSupervisor were declared but never listed.
        val declared = actionElements().map { it.getAttribute("id") }
            .filter { it.startsWith("AgentDoc.") && it != "AgentDoc.Popup" }
        assertTrue("plugin.xml should declare agent-doc actions", declared.size >= 20)
        val listed = AgentDocPopupAction.PRIMARY_ACTION_IDS + AgentDocPopupAction.OVERFLOW_ACTION_IDS
        assertEquals("popup ids must be unique", listed.size, listed.toSet().size)
        assertEquals("declared actions missing from the popup", emptyList<String>(), declared - listed.toSet())
        assertEquals("popup lists undeclared actions", emptyList<String>(), listed - declared.toSet())
    }

    @Test
    fun `no default shortcut uses a keystroke the OS consumes`() {
        // #gh116: Windows consumes alt SPACE (window system menu), alt F4 and
        // alt TAB before the IDE sees them, so such a default is unreachable.
        val reserved = setOf("alt space", "alt f4", "alt tab")
        val offenders = actionElements().flatMap { action ->
            action.defaultKeystrokes().filter { it in reserved }.map { "${action.getAttribute("id")}: $it" }
        }
        assertEquals(emptyList<String>(), offenders)
    }

    @Test
    fun `popup has a cross-platform default shortcut and a menu entry`() {
        val popup = actionElements().single { it.getAttribute("id") == "AgentDoc.Popup" }
        assertEquals(listOf("ctrl shift alt d"), popup.defaultKeystrokes())
        val groups = popup.children("add-to-group").map { it.getAttribute("group-id") }
        assertTrue("popup must be reachable without its shortcut: $groups", "ToolsMenu" in groups)
        assertTrue("popup must be in the editor context menu: $groups", "EditorPopupMenu" in groups)
        val otherDefaults = actionElements()
            .filter { it.getAttribute("id") != "AgentDoc.Popup" }
            .flatMap { it.defaultKeystrokes() }
        assertFalse("popup default collides with another agent-doc default", "ctrl shift alt d" in otherDefaults)
    }

    @Test
    fun `x window manager keymap keeps alt space for the popup`() {
        // `altshiftmenu`: #gh116 removed alt SPACE from every keymap. On Linux
        // under a bare X window manager (the operator runs i3 with a keymap
        // derived from "Default for XWin") Alt+Space reaches the IDE and was the
        // popup's working key, so the Windows fix silently took the menu away.
        val popup = actionElements().single { it.getAttribute("id") == "AgentDoc.Popup" }
        assertEquals(listOf("alt space"), popup.keystrokes("Default for XWin"))

        // The XWin shortcut is added on top of the parent's list only if the
        // `$default` binding was registered first (KeymapImpl copies the parent
        // shortcuts when an action gets its first own shortcut), so XWin keeps
        // Ctrl+Shift+Alt+D too.
        val keymapOrder = popup.children("keyboard-shortcut").map { it.getAttribute("keymap") }
        assertEquals(listOf("\$default", "Default for XWin"), keymapOrder)

        // Keymaps whose platforms consume Alt+Space never carry it:
        // Windows/macOS use $default or Mac keymaps, GNOME opens the window
        // menu, KDE opens KRunner.
        val consuming = listOf("\$default", "Default for GNOME", "Default for KDE", "Mac OS X 10.5+", "Mac OS X")
        val offenders = actionElements().flatMap { action ->
            consuming.flatMap { keymap ->
                action.keystrokes(keymap).filter { it == "alt space" }.map { "${action.getAttribute("id")} [$keymap]" }
            }
        }
        assertEquals(emptyList<String>(), offenders)

        // No other agent-doc action claims Alt+Space in any keymap.
        val others = actionElements()
            .filter { it.getAttribute("id") != "AgentDoc.Popup" }
            .flatMap { action -> action.children("keyboard-shortcut").map { it.getAttribute("first-keystroke").trim().lowercase() } }
        assertFalse("alt space collides with another agent-doc shortcut", others.any { it.split(Regex("\\s+")).joinToString(" ") == "alt space" })
    }
}
