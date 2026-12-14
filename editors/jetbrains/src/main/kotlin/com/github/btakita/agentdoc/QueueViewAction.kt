package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.shell.ImplAction
import com.intellij.ide.util.PropertiesComponent
import com.intellij.openapi.Disposable
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.CommonDataKeys
import com.intellij.openapi.editor.event.DocumentEvent
import com.intellij.openapi.editor.event.DocumentListener
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.fileEditor.FileEditorManagerEvent
import com.intellij.openapi.fileEditor.FileEditorManagerListener
import com.intellij.openapi.fileEditor.OpenFileDescriptor
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.ComboBox
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.openapi.wm.ToolWindowAnchor
import com.intellij.openapi.wm.ToolWindowManager
import com.intellij.ui.ColoredListCellRenderer
import com.intellij.ui.SimpleTextAttributes
import com.intellij.ui.components.JBCheckBox
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBList
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.content.ContentFactory
import com.intellij.util.ui.JBFont
import com.intellij.util.ui.JBUI
import java.awt.BorderLayout
import java.awt.FlowLayout
import java.awt.Font
import java.awt.event.ComponentAdapter
import java.awt.event.ComponentEvent
import java.awt.event.KeyAdapter
import java.awt.event.KeyEvent
import java.awt.event.MouseAdapter
import java.awt.event.MouseEvent
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import javax.swing.DefaultComboBoxModel
import javax.swing.DefaultListModel
import javax.swing.JList
import javax.swing.JPanel
import javax.swing.ListSelectionModel

/**
 * `#queueviewpane`: "Agent Doc: Queue View" opens the condensed queue view of the current
 * markdown document in a tool window: one short row per live queue row, grouped, with the lens
 * controls of `agent-doc queue view` (mine, state, group by, limit). The view follows the
 * selected markdown editor and its unsaved buffer, and a click on a row jumps to it.
 */
class QueueViewAction : ImplAction {
    @Suppress("DEPRECATION") // The overload ties the registration to the plugin's project service.
    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val manager = ToolWindowManager.getInstance(project)
        val parent = project.getService(ProjectPluginLifecycleService::class.java)
        val window = manager.getToolWindow(QueueView.TOOL_WINDOW_ID) ?: manager.registerToolWindow(
            QueueView.TOOL_WINDOW_ID, false, ToolWindowAnchor.RIGHT, parent,
        )
        window.setTitle(QueueView.TITLE)
        window.setStripeTitle(QueueView.TITLE)
        val panel = if (window.contentManager.contentCount == 0) {
            val panel = QueueViewPanel(project)
            val content = ContentFactory.getInstance().createContent(panel, "", false)
            content.setDisposer(panel)
            window.contentManager.addContent(content)
            panel
        } else {
            window.contentManager.selectedContent?.component as? QueueViewPanel
        }
        panel?.follow(e.getData(CommonDataKeys.VIRTUAL_FILE))
        window.show()
    }

    override fun update(e: AnActionEvent) {
        e.presentation.isEnabledAndVisible = e.project != null
    }
}

private const val LENS_MINE_KEY = "agentDoc.queueView.mine"
private const val LENS_STATE_KEY = "agentDoc.queueView.state"
private const val LENS_GROUP_BY_KEY = "agentDoc.queueView.groupBy"
private const val LENS_LIMIT_KEY = "agentDoc.queueView.limit"
private const val REFRESH_DEBOUNCE_MS = 150L

internal class QueueViewLineRenderer : ColoredListCellRenderer<QueueViewLine>() {
    override fun customizeCellRenderer(
        list: JList<out QueueViewLine>,
        value: QueueViewLine?,
        index: Int,
        selected: Boolean,
        hasFocus: Boolean,
    ) {
        font = list.font
        val attributes = when {
            value == null -> SimpleTextAttributes.REGULAR_ATTRIBUTES
            value.isHeading -> SimpleTextAttributes.REGULAR_BOLD_ATTRIBUTES
            value.isRow -> SimpleTextAttributes.REGULAR_ATTRIBUTES
            else -> SimpleTextAttributes.GRAYED_ATTRIBUTES
        }
        append(value?.text.orEmpty(), attributes)
    }
}

private class QueueViewPanel(private val project: Project) : JPanel(BorderLayout()), Disposable {
    private val properties = PropertiesComponent.getInstance(project)
    private val mine = JBCheckBox("Mine", properties.getBoolean(LENS_MINE_KEY, false)).apply {
        toolTipText = "Only the rows that wait on you"
    }
    private val state = ComboBox<QueueViewChoice>().apply { toolTipText = "Which rows to show" }
    private val groupBy = ComboBox<QueueViewChoice>().apply { toolTipText = "How to group the rows" }
    private val limit = ComboBox<QueueViewChoice>().apply { toolTipText = "Rows shown per group" }
    private val status = JBLabel(QueueView.NO_DOCUMENT_MESSAGE)
    private val model = DefaultListModel<QueueViewLine>()
    private val rows = JBList(model).apply {
        selectionMode = ListSelectionModel.SINGLE_SELECTION
        cellRenderer = QueueViewLineRenderer()
        val base = JBFont.regular()
        font = Font(Font.MONOSPACED, Font.PLAIN, base.size)
        emptyText.text = QueueView.NO_DOCUMENT_MESSAGE
    }
    private val scroll = JBScrollPane(rows)

    private var file: VirtualFile? = null
    private var lens = QueueViewLens(
        mine = mine.isSelected,
        state = properties.getValue(LENS_STATE_KEY, ""),
        groupBy = properties.getValue(LENS_GROUP_BY_KEY, ""),
        limit = properties.getInt(LENS_LIMIT_KEY, 0),
    )
    private var revision = 0L
    private var pending: Future<*>? = null
    private var applyingChoices = false
    private var disposed = false

    init {
        val controls = JPanel(FlowLayout(FlowLayout.LEFT, JBUI.scale(6), JBUI.scale(2))).apply {
            add(mine)
            add(state)
            add(groupBy)
            add(limit)
        }
        add(controls, BorderLayout.NORTH)
        add(scroll, BorderLayout.CENTER)
        add(status.apply { border = JBUI.Borders.empty(2, 6) }, BorderLayout.SOUTH)

        mine.addActionListener { lensChanged() }
        state.addActionListener { lensChanged() }
        groupBy.addActionListener { lensChanged() }
        limit.addActionListener { lensChanged() }
        rows.addMouseListener(object : MouseAdapter() {
            override fun mouseClicked(event: MouseEvent) {
                val index = rows.locationToIndex(event.point)
                if (index >= 0 && rows.getCellBounds(index, index)?.contains(event.point) == true) open(model[index])
            }
        })
        rows.addKeyListener(object : KeyAdapter() {
            override fun keyPressed(event: KeyEvent) {
                if (event.keyCode == KeyEvent.VK_ENTER) rows.selectedValue?.let(::open)
            }
        })
        scroll.viewport.addComponentListener(object : ComponentAdapter() {
            override fun componentResized(event: ComponentEvent) = scheduleRefresh()
        })
        GenerationListeners.subscribe(project, FileEditorManagerListener.FILE_EDITOR_MANAGER, object : FileEditorManagerListener {
            override fun selectionChanged(event: FileEditorManagerEvent) = follow(event.newFile)
        }, this)
        GenerationListeners.addDocumentListener(object : DocumentListener {
            override fun documentChanged(event: DocumentEvent) {
                val document = event.document
                GenerationWork.invokeLater {
                    if (disposed) return@invokeLater
                    val current = file ?: return@invokeLater
                    if (FileDocumentManager.getInstance().getFile(document) == current) scheduleRefresh()
                }
            }
        }, this)
        follow(FileEditorManager.getInstance(project).selectedTextEditor?.virtualFile)
    }

    /** Show [candidate] when it is a markdown file; any other selection keeps the current view. */
    fun follow(candidate: VirtualFile?) {
        if (disposed || candidate == null || candidate.extension?.lowercase() != "md") {
            if (file == null) scheduleRefresh()
            return
        }
        if (candidate != file) {
            file = candidate
            model.clear()
        }
        scheduleRefresh()
    }

    private fun lensChanged() {
        if (applyingChoices) return
        lens = QueueViewLens(
            mine = mine.isSelected,
            state = (state.selectedItem as? QueueViewChoice)?.value ?: lens.state,
            groupBy = (groupBy.selectedItem as? QueueViewChoice)?.value ?: lens.groupBy,
            limit = (limit.selectedItem as? QueueViewChoice)?.value?.toIntOrNull() ?: lens.limit,
        )
        properties.setValue(LENS_MINE_KEY, lens.mine, false)
        properties.setValue(LENS_STATE_KEY, lens.state, "")
        properties.setValue(LENS_GROUP_BY_KEY, lens.groupBy, "")
        properties.setValue(LENS_LIMIT_KEY, lens.limit, 0)
        scheduleRefresh()
    }

    private fun scheduleRefresh() {
        if (disposed) return
        val expected = ++revision
        pending?.cancel(false)
        val current = file
        val document = current?.let { FileDocumentManager.getInstance().getDocument(it) }
        if (current == null || document == null) {
            model.clear()
            status.text = QueueView.NO_DOCUMENT_MESSAGE
            return
        }
        val columns = QueueView.columns(
            scroll.viewport.extentSize.width - JBUI.scale(12),
            rows.getFontMetrics(rows.font).charWidth('m'),
        )
        val options = lens.optionsJson(columns)
        pending = GenerationWork.schedule({
            // Read the buffer when the debounce fires, so a burst of typing costs one native call.
            val snapshot = com.intellij.openapi.application.ReadAction.compute<String, RuntimeException> {
                document.immutableCharSequence.toString()
            }
            val result = QueueView.query(snapshot, options)
            GenerationWork.invokeLater {
                if (disposed || project.isDisposed || revision != expected || file != current) return@invokeLater
                show(current, result)
            }
        }, REFRESH_DEBOUNCE_MS, TimeUnit.MILLISECONDS)
    }

    private fun show(current: VirtualFile, result: QueueViewResult) {
        when (result) {
            is QueueViewResult.Answer -> {
                val selectedLine = rows.selectedValue?.line
                model.clear()
                result.answer.lines.forEach(model::addElement)
                val index = QueueView.indexOfLine(result.answer.lines, selectedLine)
                if (index >= 0) rows.selectedIndex = index
                applyChoices(result.answer)
                status.text = current.name
            }
            QueueViewResult.NoQueue -> {
                model.clear()
                status.text = "${current.name}: ${QueueView.NO_QUEUE_MESSAGE}"
            }
            QueueViewResult.Unparsed -> status.text = "${current.name}: ${QueueView.UNPARSED_MESSAGE}"
            is QueueViewResult.Unavailable -> {
                model.clear()
                status.text = "Queue view unavailable: ${result.reason}."
            }
        }
    }

    /** Fill the lens controls from the binary's choice lists, keeping the operator's lens selected. */
    private fun applyChoices(answer: QueueViewAnswer) {
        applyingChoices = true
        try {
            fill(state, answer.states, lens.state)
            fill(groupBy, answer.groupBys, lens.groupBy)
            fill(limit, answer.limits, lens.limit.toString())
        } finally {
            applyingChoices = false
        }
    }

    private fun fill(combo: ComboBox<QueueViewChoice>, choices: List<QueueViewChoice>, selected: String) {
        val current = (0 until combo.itemCount).map { combo.getItemAt(it) }
        if (current != choices) combo.model = DefaultComboBoxModel(choices.toTypedArray())
        // A blank lens value is the binary's default, which it lists first.
        combo.selectedItem = choices.firstOrNull { it.value == selected } ?: choices.firstOrNull()
    }

    private fun open(line: QueueViewLine) {
        val current = file ?: return
        val target = line.line?.takeIf { line.isRow } ?: return
        if (!current.isValid) return
        OpenFileDescriptor(project, current, target - 1, 0).navigate(true)
    }

    override fun dispose() {
        disposed = true
        pending?.cancel(false)
    }
}
