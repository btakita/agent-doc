package com.github.btakita.agentdoc

import com.google.gson.JsonArray
import com.google.gson.JsonObject
import com.google.gson.JsonParser

/**
 * `#queueviewpane`: editor presentation of the native condensed queue view
 * (`agent_doc_queue_view_json`).
 *
 * The binary owns every row: its glyph, owner letter, shortened text, id, grouping, the summary
 * and the lens choices. The panel shows each line's `text` verbatim, jumps to a row's 1-based
 * `line`, and sends the lens the operator picked back as options. This file only parses that
 * answer and builds the options; it never derives or words a row.
 */
internal data class QueueViewLine(
    /** The rendered line, shown verbatim in a monospace list. */
    val text: String,
    /** `summary`, `legend`, `group`, `row`, `more` or `note`. */
    val kind: String,
    /** 1-based document line of a `row`; null for every other kind. */
    val line: Int?,
) {
    val isRow: Boolean get() = kind == "row" && line != null
    val isHeading: Boolean get() = kind == "group" || kind == "summary"

    override fun toString(): String = text
}

/** One entry of a lens control: the option value and its label. */
internal data class QueueViewChoice(val value: String, val label: String) {
    override fun toString(): String = label
}

internal data class QueueViewAnswer(
    /** The same text `agent-doc queue view FILE --once` prints. */
    val text: String,
    val lines: List<QueueViewLine>,
    val states: List<QueueViewChoice>,
    val groupBys: List<QueueViewChoice>,
    val limits: List<QueueViewChoice>,
)

/** The lens the panel's controls hold. Blank [state] and [groupBy] mean the binary's default. */
internal data class QueueViewLens(
    val mine: Boolean = false,
    val state: String = "",
    val groupBy: String = "",
    /** Rows per group; 0 shows every row. */
    val limit: Int = 0,
) {
    /** The `agent_doc_queue_view_json` options for this lens at [width] columns. */
    fun optionsJson(width: Int): String {
        val options = JsonObject()
        options.addProperty("mine", mine)
        if (state.isNotBlank()) options.add("states", JsonArray().apply { add(state) })
        if (groupBy.isNotBlank()) options.addProperty("group_by", groupBy)
        if (limit > 0) options.addProperty("limit", limit)
        options.addProperty("width", width.coerceAtLeast(QueueView.MIN_COLUMNS))
        return options.toString()
    }
}

/** The outcome of one native queue-view call. */
internal sealed class QueueViewResult {
    data class Answer(val answer: QueueViewAnswer) : QueueViewResult()

    /** The document has no queue component. */
    data object NoQueue : QueueViewResult()

    /** The document does not parse mid-edit: keep the last view. */
    data object Unparsed : QueueViewResult()

    /** No native library, or one too old to export the symbol. */
    data class Unavailable(val reason: String) : QueueViewResult()
}

internal object QueueView {
    const val TITLE = "Agent Doc Queue"
    const val TOOL_WINDOW_ID = "Agent Doc Queue"
    const val MIN_COLUMNS = 24
    const val DEFAULT_COLUMNS = 60
    const val NO_DOCUMENT_MESSAGE = "Open a markdown document with an agent:queue component."
    const val NO_QUEUE_MESSAGE = "This document has no agent:queue component."
    const val UNPARSED_MESSAGE = "The document does not parse right now; showing the last view."

    private val LOG = com.intellij.openapi.diagnostic.Logger.getInstance(QueueView::class.java)

    /**
     * How many monospace columns fit [pixels] at [charWidth] pixels per column, never fewer than
     * [MIN_COLUMNS]; [DEFAULT_COLUMNS] before the list has a size.
     */
    fun columns(pixels: Int, charWidth: Int): Int =
        if (pixels <= 0 || charWidth <= 0) DEFAULT_COLUMNS else (pixels / charWidth).coerceAtLeast(MIN_COLUMNS)

    /** Ask the native library for the view of [text]. Background thread only (native call). */
    fun query(text: String, optionsJson: String): QueueViewResult {
        if (!text.contains("<!-- agent:queue")) return QueueViewResult.NoQueue
        val lib = AgentDocLib.get() ?: return QueueViewResult.Unavailable("the agent-doc native library is not loaded")
        val ptr =
            try {
                lib.agent_doc_queue_view_json(text, optionsJson)
            } catch (error: UnsatisfiedLinkError) {
                LOG.debug("[native] queue_view_json unavailable: ${error.message}")
                return QueueViewResult.Unavailable(
                    "the loaded agent-doc native library predates the queue view; update agent-doc",
                )
            } catch (error: Throwable) {
                LOG.warn("[native] queue_view_json failed: ${error.message}")
                return QueueViewResult.Unavailable("the native queue-view call failed: ${error.message}")
            } ?: return QueueViewResult.Unparsed
        return try {
            parseJson(ptr.readNativeUtf8())?.let { QueueViewResult.Answer(it) }
                ?: QueueViewResult.Unavailable("the native queue-view answer did not parse")
        } finally {
            lib.agent_doc_free_string(ptr)
        }
    }

    /** Parse the native JSON, or null when it is not a queue-view answer. */
    fun parseJson(raw: String): QueueViewAnswer? =
        try {
            val obj = JsonParser.parseString(raw).asJsonObject
            val text = obj.get("text")?.takeIf { it.isJsonPrimitive }?.asString
            val lines = obj.getAsJsonArray("lines")
            if (text == null || lines == null) {
                null
            } else {
                QueueViewAnswer(
                    text = text,
                    lines = lines.mapNotNull { element ->
                        val line = element.takeIf { it.isJsonObject }?.asJsonObject ?: return@mapNotNull null
                        QueueViewLine(
                            text = line.get("text")?.takeIf { it.isJsonPrimitive }?.asString ?: return@mapNotNull null,
                            kind = line.get("kind")?.takeIf { it.isJsonPrimitive }?.asString.orEmpty(),
                            line = line.get("line")?.takeIf { it.isJsonPrimitive }?.asInt?.takeIf { it >= 1 },
                        )
                    },
                    states = choices(obj.getAsJsonArray("states")),
                    groupBys = choices(obj.getAsJsonArray("group_bys")),
                    limits = choices(obj.getAsJsonArray("limits")),
                )
            }
        } catch (error: Exception) {
            LOG.warn("[native] queue_view_json error: ${error.message}")
            null
        }

    private fun choices(array: JsonArray?): List<QueueViewChoice> =
        array?.mapNotNull { element ->
            val choice = element.takeIf { it.isJsonObject }?.asJsonObject ?: return@mapNotNull null
            val value = choice.get("value")?.takeIf { it.isJsonPrimitive }?.asString ?: return@mapNotNull null
            QueueViewChoice(value, choice.get("label")?.takeIf { it.isJsonPrimitive }?.asString ?: value)
        }.orEmpty()

    /** The row to select after a refresh: the one at the document line selected before it. */
    fun indexOfLine(lines: List<QueueViewLine>, documentLine: Int?): Int =
        if (documentLine == null) -1 else lines.indexOfFirst { it.isRow && it.line == documentLine }
}
