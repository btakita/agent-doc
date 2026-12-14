package com.github.btakita.agentdoc

import com.google.gson.JsonParser
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element

/**
 * `#queueviewpane`: the Queue View tool window shows the native condensed view verbatim; the
 * plugin only parses the answer, sends the lens back as options, and jumps to a row's line.
 */
class QueueViewTest {
    private val json =
        """
        {"text":"2 rows: 1 decide · 1 running\n▾ Decide (1)\n🙋 Y pick the channel   q-aaa\n▾ Running (1)\n🏃 W ship beta   q-bbb\n+1 more\n",
         "lines":[
           {"text":"2 rows: 1 decide · 1 running","kind":"summary"},
           {"text":"▾ Decide (1)","kind":"group"},
           {"text":"🙋 Y pick the channel   q-aaa","kind":"row","line":4,"id":"q-aaa"},
           {"text":"▾ Running (1)","kind":"group"},
           {"text":"🏃 W ship beta   q-bbb","kind":"row","line":9,"id":"q-bbb"},
           {"text":"+1 more","kind":"more"}
         ],
         "states":[{"value":"live","label":"Live rows"},{"value":"decide","label":"Decide"}],
         "group_bys":[{"value":"state","label":"By state"},{"value":"queue","label":"By queue"}],
         "limits":[{"value":"0","label":"All rows"},{"value":"5","label":"5 per group"}]}
        """.trimIndent()

    @Test
    fun `the answer parses into verbatim lines with row targets and lens choices`() {
        val answer = QueueView.parseJson(json)!!
        assertEquals(6, answer.lines.size)
        assertEquals("🙋 Y pick the channel   q-aaa", answer.lines[2].text)
        assertTrue(answer.lines[2].isRow)
        assertEquals(4, answer.lines[2].line)
        assertTrue("a group line is a heading", answer.lines[1].isHeading)
        assertFalse("a group line is not a jump target", answer.lines[1].isRow)
        assertFalse("a +N more line is not a jump target", answer.lines[5].isRow)
        assertNull(answer.lines[5].line)
        assertEquals(listOf("live", "decide"), answer.states.map { it.value })
        assertEquals("By queue", answer.groupBys[1].toString())
        assertEquals(listOf("0", "5"), answer.limits.map { it.value })
        assertTrue(answer.text.startsWith("2 rows: 1 decide"))
    }

    @Test
    fun `an answer that is not a queue view parses to null`() {
        assertNull(QueueView.parseJson("{\"nodes\":[]}"))
        assertNull(QueueView.parseJson("not json"))
    }

    @Test
    fun `the lens becomes native options and omits what the binary defaults`() {
        val defaults = JsonParser.parseString(QueueViewLens().optionsJson(72)).asJsonObject
        assertEquals(setOf("mine", "width"), defaults.keySet())
        assertFalse(defaults.get("mine").asBoolean)
        assertEquals(72, defaults.get("width").asInt)

        val narrowed = JsonParser.parseString(
            QueueViewLens(mine = true, state = "waiting", groupBy = "person", limit = 5).optionsJson(10),
        ).asJsonObject
        assertTrue(narrowed.get("mine").asBoolean)
        assertEquals("waiting", narrowed.getAsJsonArray("states").single().asString)
        assertEquals("person", narrowed.get("group_by").asString)
        assertEquals(5, narrowed.get("limit").asInt)
        assertEquals("the width never goes below the floor", QueueView.MIN_COLUMNS, narrowed.get("width").asInt)
    }

    @Test
    fun `the view is fitted to the columns the list can show`() {
        assertEquals(QueueView.DEFAULT_COLUMNS, QueueView.columns(0, 8))
        assertEquals(50, QueueView.columns(400, 8))
        assertEquals(QueueView.MIN_COLUMNS, QueueView.columns(40, 8))
    }

    @Test
    fun `a refresh keeps the row at the same document line selected`() {
        val lines = QueueView.parseJson(json)!!.lines
        assertEquals(4, QueueView.indexOfLine(lines, 9))
        assertEquals(-1, QueueView.indexOfLine(lines, 5))
        assertEquals(-1, QueueView.indexOfLine(lines, null))
    }

    @Test
    fun `a document without a queue never reaches the native library`() {
        assertEquals(QueueViewResult.NoQueue, QueueView.query("# notes\n", QueueViewLens().optionsJson(60)))
    }

    @Test
    fun `queue view is declared as a shell forwarder, in the menus and the popup`() {
        val document = DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/resources/META-INF/plugin.xml"))
        val nodes = document.getElementsByTagName("action")
        val action = (0 until nodes.length).map { nodes.item(it) as Element }
            .single { it.getAttribute("id") == "AgentDoc.QueueView" }
        assertEquals("com.github.btakita.agentdoc.shell.QueueViewForwarder", action.getAttribute("class"))
        assertEquals("Agent Doc: Queue View", action.getAttribute("text"))
        assertTrue(AgentDocImplGeneration.ACTION_HANDLERS.getValue("AgentDoc.QueueView")() is QueueViewAction)
        val groupNodes = action.getElementsByTagName("add-to-group")
        val groups = (0 until groupNodes.length).map { (groupNodes.item(it) as Element).getAttribute("group-id") }
        assertTrue("queue view must be in the Tools menu: $groups", "ToolsMenu" in groups)
        assertTrue(
            "queue view must be reachable from the Agent Doc popup",
            "AgentDoc.QueueView" in AgentDocPopupAction.PRIMARY_ACTION_IDS,
        )
    }
}
