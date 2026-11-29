package com.github.btakita.agentdoc

import com.google.gson.JsonArray
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import io.github.lazily.Delta
import io.github.lazily.DeltaOp
import io.github.lazily.IpcValue
import io.github.lazily.NodeSnapshot
import io.github.lazily.Snapshot
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Method
import java.util.UUID
import javax.swing.DefaultListModel
import javax.swing.JList

private const val SCALAR_TAG = "lazily.view.scalar.v1"

internal fun repoContextRowId(group: String, row: RepoContextLocation): String =
    "$group:" + JsonArray().apply {
        add(row.path.toString())
        add(row.line)
        add(row.endLine)
        // Source matches use the user's search string as their display name.
        if (row.kind != "source match") add(row.name)
        add(row.kind)
    }.toString()

/** The Swing renderer owns rows and retains the selected key across a list update. */
internal fun setRepoContextRows(
    group: String,
    list: JList<RepoContextLocation>,
    model: DefaultListModel<RepoContextLocation>,
    rows: List<RepoContextLocation>,
) {
    val selected = list.selectedValue?.let { repoContextRowId(group, it) }
    val desired = rows.distinctBy { repoContextRowId(group, it) }
    val keys = desired.map { repoContextRowId(group, it) }.toSet()
    for (index in model.size() - 1 downTo 0) {
        if (repoContextRowId(group, model.get(index)) !in keys) model.remove(index)
    }
    for ((index, row) in desired.withIndex()) {
        val key = repoContextRowId(group, row)
        val existing = (index until model.size()).firstOrNull { repoContextRowId(group, model.get(it)) == key }
        when {
            existing == null -> model.add(index, row)
            existing != index -> {
                val prior = model.remove(existing)
                model.add(index, if (prior == row) prior else row)
            }
            model.get(index) != row -> model.set(index, row)
        }
    }
    list.selectedIndex = desired.indexOfFirst { repoContextRowId(group, it) == selected }
}

internal data class RepoContextViewEvent(
    val instance: String,
    val node: String,
    val event: String,
    val displayedRevision: Long,
    val id: String,
    val payload: String?,
)

internal enum class RepoContextQuestionAction(val node: String, val action: String) {
    Source("submit-question", "ask"),
    Document("submit-document-question", "askDocument"),
}

internal fun dispatchRepoContextQuestion(
    view: RepoContextRealtimeView?,
    question: RepoContextQuestionAction,
    draft: String,
    onAccepted: () -> Unit,
): RepoContextViewEvent? = dispatchRepoContextEvent(view, question.node, "submit", question.action, draft, onAccepted)

/** The released binding uses the same native callbacks when the receiver is unavailable. */
internal fun dispatchRepoContextEvent(
    view: RepoContextRealtimeView?,
    node: String,
    event: String,
    action: String,
    payload: String? = null,
    onAccepted: () -> Unit,
): RepoContextViewEvent? {
    if (view == null) {
        onAccepted()
        return null
    }
    return view.event(node, event, payload).also { request ->
        view.dispatch(request, authorizes = { it == action }, onAccepted)
    }
}

/**
 * Shared Explorer definition backed by the Lazily preview receiver, when the
 * runtime contains it. Stable plugin builds continue using the native controls.
 */
internal class RepoContextRealtimeView private constructor(
    private val runtime: Any,
    private val eventCompanion: Any,
    private val parseEvent: Method,
    private val routeEvent: Method,
    private val attach: Method,
    private val replace: Method,
    private val delta: Method,
    private val signals: Method,
    private val acceptedType: Class<*>,
    private val acceptedAction: Method,
    private val template: JsonObject,
    private val instance: String,
    private val history: RepoContextViewHistory,
) {
    private var definition: JsonObject? = null
    private var revision = 1L
    private var epoch = 0L
    private var count = 0

    fun publish(
        results: List<RepoContextLocation>,
        related: List<RepoContextLocation>,
        enabled: Map<String, Boolean>,
        reconnect: Boolean = false,
    ) {
        val candidate = template.deepCopy()
        val nodes = candidate.getAsJsonObject("definition").getAsJsonObject("nodes")
        val actions = candidate.getAsJsonObject("actions")
        for ((node, available) in enabled) {
            nodes.getAsJsonObject(node).addProperty("disabled", !available)
        }
        for ((group, values, action) in listOf(Triple("results", results, "select"), Triple("related", related, "openLink"))) {
            val children = JsonArray()
            for (row in values.distinctBy { repoContextRowId(group, it) }) {
                val key = repoContextRowId(group, row)
                children.add(key)
                nodes.add(key, JsonObject().apply {
                    addProperty("role", "button")
                    addProperty("text", row.name)
                })
                actions.add(key, JsonObject().apply { addProperty("activate", action) })
            }
            nodes.getAsJsonObject(group).add("children", children)
        }
        val bodyChanged = candidate != definition
        val binding = candidate.getAsJsonObject("bindings").get("relatedCount").asLong
        val updatedCount = related.distinctBy { repoContextRowId("related", it) }.size
        val payload = updatedCount.toString().encodeToByteArray()
        if (definition != null && count != updatedCount) {
            val nextEpoch = epoch + 1
            requireApplied(delta.call(runtime, Delta(epoch, nextEpoch, listOf(DeltaOp.CellSet(binding, IpcValue.Inline(payload))))))
            epoch = nextEpoch
            count = updatedCount
            recordProjection(RepoContextViewObservation.Projection.Kind.Graph, listOf("related-count.text"))
        }
        if (definition == null || bodyChanged || reconnect) {
            val prior = definition
            val nextRevision = if (prior != null && bodyChanged) revision + 1 else revision
            val frame = candidate.deepCopy().apply {
                addProperty("version", 1)
                addProperty("view_instance", instance)
                addProperty("revision", nextRevision)
            }.toString().let(Json::parseToJsonElement)
            val attaching = prior == null || reconnect
            val result = if (attaching) {
                val snapshot = Snapshot(epoch, listOf(NodeSnapshot.payload(binding, SCALAR_TAG, payload)), roots = listOf(binding))
                attach.call(runtime, frame, snapshot)
            } else {
                replace.call(runtime, frame)
            }
            requireApplied(result)
            revision = nextRevision
            count = updatedCount
            definition = candidate
            val kind = if (attaching) RepoContextViewObservation.Projection.Kind.Attached
                else RepoContextViewObservation.Projection.Kind.Revision
            recordProjection(kind, changedProperties(prior, candidate))
        }
    }

    fun relatedCount(): Int =
        ((signals.call(runtime) as Map<*, *>)["relatedCount"] as Number).toInt()

    fun event(node: String, event: String, payload: String? = null): RepoContextViewEvent =
        RepoContextViewEvent(instance, node, event, revision, UUID.randomUUID().toString(), payload)

    fun dispatch(
        event: RepoContextViewEvent,
        authorizes: (String) -> Boolean,
        onAccepted: () -> Unit,
    ): RepoContextRouteOutcome {
        val frame = JsonObject().apply {
            addProperty("version", 1)
            addProperty("view_instance", event.instance)
            addProperty("displayed_revision", event.displayedRevision)
            addProperty("node_id", event.node)
            addProperty("event_id", event.id)
            addProperty("event", event.event)
            addProperty("payload", event.payload)
        }.toString().let(Json::parseToJsonElement)
        val request = checkNotNull(parseEvent.call(eventCompanion, frame))
        val authorize: (String, Any) -> Boolean = { name, _ -> authorizes(name) }
        val result = checkNotNull(routeEvent.call(runtime, request, authorize))
        val outcome = if (acceptedType.isInstance(result)) {
            RepoContextRouteOutcome(RepoContextRouteStatus.Accepted, acceptedAction.call(result) as String)
        } else {
            RepoContextRouteOutcome(RepoContextRouteStatus.valueOf(result.javaClass.simpleName))
        }
        history.record(RepoContextViewObservation.Route(event.node, event.event, event.displayedRevision, outcome))
        if (outcome.status == RepoContextRouteStatus.Accepted) onAccepted()
        return outcome
    }

    private fun requireApplied(result: Any?) {
        check((result as? Enum<*>)?.name == "APPLIED") { "Explorer View projection was not applied: $result" }
    }

    private fun recordProjection(kind: RepoContextViewObservation.Projection.Kind, changes: List<String>) {
        history.record(RepoContextViewObservation.Projection(revision, epoch, kind, changes))
    }

    private fun changedProperties(before: JsonObject?, after: JsonObject): List<String> = buildList {
        val oldNodes = before?.getAsJsonObject("definition")?.getAsJsonObject("nodes")
        val newNodes = after.getAsJsonObject("definition").getAsJsonObject("nodes")
        for (id in (oldNodes?.keySet().orEmpty() + newNodes.keySet()).sorted()) {
            val old = oldNodes?.getAsJsonObject(id)
            val new = newNodes.getAsJsonObject(id)
            when {
                old == null -> add("$id added")
                new == null -> add("$id removed")
                else -> for (property in (old.keySet() + new.keySet()).sorted()) {
                    if (old.get(property) != new.get(property)) add("$id.$property")
                }
            }
        }
    }

    companion object {
        fun open(history: RepoContextViewHistory): RepoContextRealtimeView? {
            val receiver = try {
                Class.forName("io.github.lazily.RealtimeView")
            } catch (_: ClassNotFoundException) {
                return null // The released dependency does not yet ship the preview.
            }
            val event = Class.forName("io.github.lazily.ViewEvent")
            val acceptedType = Class.forName("io.github.lazily.ViewEventResult\$Accepted")
            val companion = event.getField("Companion").get(null)
            val instance = UUID.randomUUID().toString()
            val template = checkNotNull(javaClass.getResourceAsStream("/repoContextView.json")) {
                "The shared Explorer View is missing from the plugin resources."
            }.bufferedReader().use { JsonParser.parseReader(it).asJsonObject }
            return RepoContextRealtimeView(
                receiver.getConstructor(String::class.java).newInstance(instance),
                companion,
                companion.javaClass.getMethod("fromJson", JsonElement::class.java),
                receiver.getMethod("routeEvent", event, Function2::class.java),
                receiver.getMethod("attach", JsonElement::class.java, Snapshot::class.java),
                receiver.getMethod("replace", JsonElement::class.java),
                receiver.getMethod("applyDelta", Delta::class.java),
                receiver.getMethod("getSignals"),
                acceptedType,
                acceptedType.getMethod("getAction"),
                template,
                instance,
                history,
            )
        }
    }
}

private fun Method.call(receiver: Any, vararg args: Any): Any? =
    try {
        invoke(receiver, *args)
    } catch (error: InvocationTargetException) {
        throw error.targetException
    }
