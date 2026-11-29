package com.github.btakita.agentdoc

import com.google.gson.JsonArray
import com.google.gson.JsonObject
import java.util.UUID
import javax.swing.DefaultListModel
import javax.swing.JList

internal data class GeneratedViewEvent(
    val instance: String,
    val revision: Long,
    val node: String,
    val id: String,
    val kind: String,
    val payload: String?,
    val version: Int = 1,
)

/** Called from a pooled worker because the native generation may reload. */
internal fun deriveGeneratedView(input: JsonObject, native: EditorDerivation = EditorDerivation.Native): JsonObject {
    val response = native.derive("generated_view", input.toString())
        ?: error("Update the Agent Doc native library to use generated views.")
    val decoded = RepoContextModel.decode(response)
    check(decoded.getAsJsonObject("definition") != null && decoded.getAsJsonObject("actions") != null &&
        decoded.getAsJsonObject("bindings") != null) { "The Agent Doc native library could not generate this view." }
    return decoded
}

/** The plugin owns the session binding and the receipt ledger for this rendered panel. */
internal class GeneratedView {
    private var scope: String? = null
    private var instance = UUID.randomUUID().toString()
    private var revision = 0L
    private var current: JsonObject? = null
    private val ledger = mutableMapOf<String, GeneratedViewEvent>()

    fun publish(scope: String, body: JsonObject) {
        if (this.scope != scope) {
            invalidate()
            this.scope = scope
        } else {
            val currentId = current?.getAsJsonObject("definition")?.get("id")?.asString
            check(currentId == null || currentId == body.getAsJsonObject("definition").get("id").asString) {
                "A generated View instance cannot change its definition ID."
            }
        }
        if (body != current) {
            current = body
            revision++
        }
    }

    fun invalidate() {
        instance = UUID.randomUUID().toString()
        scope = null
        current = null
        ledger.clear()
    }

    fun node(id: String): JsonObject? =
        current?.getAsJsonObject("definition")?.getAsJsonObject("nodes")?.getAsJsonObject(id)

    fun children(id: String): List<String> = node(id)?.getAsJsonArray("children")?.map { it.asString }.orEmpty()

    fun event(node: String, kind: String, payload: String? = null, id: String = UUID.randomUUID().toString()) =
        GeneratedViewEvent(instance, revision, node, id, kind, payload)

    enum class Outcome { ACCEPTED, INVALID, WRONG_INSTANCE, DUPLICATE, CONFLICT, STALE, UNAVAILABLE, DENIED }

    fun route(event: GeneratedViewEvent, authorize: (String) -> Boolean): Outcome {
        if (event.version != 1 || event.id.isEmpty() ||
            event.kind !in setOf("activate", "submit", "change") ||
            event.kind == "activate" && event.payload != null) return Outcome.INVALID
        if (event.instance != instance || current == null) return Outcome.WRONG_INSTANCE
        ledger[event.id]?.let { return if (it == event) Outcome.DUPLICATE else Outcome.CONFLICT }
        if (event.revision != revision) return Outcome.STALE
        val node = node(event.node) ?: return Outcome.UNAVAILABLE
        if (node.get("disabled")?.asBoolean == true || node.get("hidden")?.asBoolean == true) return Outcome.UNAVAILABLE
        val action = current?.getAsJsonObject("actions")?.getAsJsonObject(event.node)?.get(event.kind)?.asString
            ?: return Outcome.UNAVAILABLE
        if (!authorize(action)) return Outcome.DENIED
        ledger[event.id] = event
        return Outcome.ACCEPTED
    }

    fun accepts(node: String, kind: String, action: String, payload: String? = null): Boolean =
        route(event(node, kind, payload)) { it == action } == Outcome.ACCEPTED
}

internal fun repoContextRowId(group: String, row: RepoContextLocation): String =
    "$group:" + JsonArray().apply {
        add(row.path.toString())
        add(row.name)
        add(row.line)
        add(row.kind)
    }

internal fun repoContextViewRows(group: String, rows: List<RepoContextLocation>): JsonArray =
    JsonArray().apply {
        rows.distinctBy { repoContextRowId(group, it) }.forEach { row ->
            add(JsonObject().apply {
                addProperty("id", repoContextRowId(group, row))
                addProperty("text", row.name)
            })
        }
    }

/** Swing observes the keyed order without recreating the surrounding input controls. */
internal fun <T> reconcileViewRows(
    list: JList<T>, model: DefaultListModel<T>, rows: List<T>, key: (T) -> String,
) {
    val selected = list.selectedValue?.let(key)
    val desired = rows.distinctBy(key)
    val keys = desired.mapTo(hashSetOf(), key)
    for (index in model.size() - 1 downTo 0) {
        if (key(model[index]) !in keys) model.remove(index)
    }
    for ((index, row) in desired.withIndex()) {
        val id = key(row)
        val existing = (index until model.size()).firstOrNull { key(model[it]) == id }
        when {
            existing == null -> model.add(index, row)
            existing != index -> {
                val prior = model.remove(existing)
                model.add(index, if (prior == row) prior else row)
            }
            model[index] != row -> model.set(index, row)
        }
    }
    val next = desired.indexOfFirst { key(it) == selected }
    if (list.selectedIndex != next) list.selectedIndex = next
}
