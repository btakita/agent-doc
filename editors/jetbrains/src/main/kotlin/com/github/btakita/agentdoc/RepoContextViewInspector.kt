package com.github.btakita.agentdoc

import com.google.gson.GsonBuilder
import com.intellij.openapi.Disposable
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBList
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTextArea
import com.intellij.util.ui.JBUI
import java.awt.BorderLayout
import javax.swing.AbstractListModel
import javax.swing.JComponent
import javax.swing.JPanel
import javax.swing.ListModel
import javax.swing.ListSelectionModel

internal enum class RepoContextRouteStatus(val label: String) {
    Accepted("Accepted"),
    Stale("Stale"),
    Duplicate("Duplicate"),
    Unavailable("Unavailable"),
    Denied("Denied"),
    Conflict("Conflict"),
    WrongInstance("Wrong instance"),
}

internal data class RepoContextRouteOutcome(val status: RepoContextRouteStatus, val action: String? = null)

internal sealed interface RepoContextViewObservation {
    fun summary(): String
    fun details(): String

    data class Route(
        val node: String,
        val event: String,
        val displayedRevision: Long,
        val outcome: RepoContextRouteOutcome,
    ) : RepoContextViewObservation {
        override fun summary() = "$node · $event · ${outcome.status.label}"

        override fun details() = buildString {
            appendLine("Node: $node")
            appendLine("Event: $event")
            appendLine("Displayed revision: $displayedRevision")
            append("Receiver outcome: ${outcome.status.label}")
            outcome.action?.let { append("\nRouted action: $it") }
        }
    }

    data class Projection(
        val revision: Long,
        val epoch: Long,
        val kind: Kind,
        val changedProperties: List<String>,
    ) : RepoContextViewObservation {
        enum class Kind { Revision, Graph, Attached }

        override fun summary(): String = when (kind) {
            Kind.Graph -> "Projection · Graph epoch $epoch"
            Kind.Revision -> "Projection · Revision $revision"
            Kind.Attached -> "Projection · Attached at revision $revision"
        }

        override fun details() = buildString {
            appendLine("Revision: $revision")
            appendLine("Graph epoch: $epoch")
            if (changedProperties.isNotEmpty()) {
                append("Changed properties:\n")
                append(changedProperties.joinToString("\n"))
            }
        }.trimEnd()
    }

    /** Ordered effects from a standalone evaluator replay. Live Explorer observations use Route and Projection. */
    data class StandaloneReplay(
        val node: String,
        val event: String,
        val effects: List<Map<String, Any?>>,
    ) : RepoContextViewObservation {
        override fun summary() = "$node · $event · ${effects.size} effects"

        override fun details() = if (effects.isEmpty()) "No effects" else effects.joinToString("\n") { gson.toJson(it) }

        companion object {
            private val gson = GsonBuilder().serializeNulls().create()
        }
    }
}

/** Swing events, receiver updates, and the inspector share the panel's EDT lifetime. */
internal class RepoContextViewHistory(private val capacity: Int = 100) :
    AbstractListModel<RepoContextViewObservation>(), Disposable {
    private val entries = ArrayDeque<RepoContextViewObservation>()
    private var disposed = false

    init {
        require(capacity > 0)
    }

    override fun getSize(): Int = entries.size

    override fun getElementAt(index: Int): RepoContextViewObservation = entries[index]

    fun record(observation: RepoContextViewObservation) {
        if (disposed) return
        if (entries.size == capacity) {
            entries.removeFirst()
            fireIntervalRemoved(this, 0, 0)
        }
        entries.addLast(observation)
        fireIntervalAdded(this, entries.lastIndex, entries.lastIndex)
    }

    override fun dispose() {
        disposed = true
        val lastIndex = entries.lastIndex
        entries.clear()
        if (lastIndex >= 0) fireIntervalRemoved(this, 0, lastIndex)
    }
}

internal class RepoContextViewInspector(history: ListModel<RepoContextViewObservation>) :
    JPanel(BorderLayout(JBUI.scale(4), JBUI.scale(4))) {
    internal val rows = JBList(history).apply {
        selectionMode = ListSelectionModel.SINGLE_SELECTION
        visibleRowCount = 4
        accessibleContext.accessibleName = "View event history"
        emptyText.text = "No View events recorded."
        setCellRenderer { list, observation, _, selected, _ ->
            JBLabel(observation.summary()).apply {
                isOpaque = true
                border = JBUI.Borders.empty(2, 4)
                foreground = if (selected) list.selectionForeground else list.foreground
                background = if (selected) list.selectionBackground else list.background
            }
        }
    }
    internal val details = JBTextArea(3, 20).apply {
        isEditable = false
        lineWrap = true
        wrapStyleWord = true
        accessibleContext.accessibleName = "View event details"
    }

    init {
        add(JBScrollPane(rows), BorderLayout.NORTH)
        add(JBScrollPane(details), BorderLayout.CENTER)
        rows.addListSelectionListener { event ->
            if (!event.valueIsAdjusting) {
                details.text = rows.selectedValue?.details().orEmpty()
                details.caretPosition = 0
            }
        }
    }

    fun setOpen(open: Boolean) {
        isVisible = open
        if (open && rows.selectedIndex < 0) rows.selectedIndex = rows.model.size - 1
        (parent as? JComponent)?.revalidate()
    }
}
