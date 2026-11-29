package com.github.btakita.agentdoc

import com.google.gson.JsonObject
import com.intellij.ui.components.JBList
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTextArea
import com.intellij.util.ui.JBUI
import java.awt.BorderLayout
import javax.swing.DefaultListModel
import javax.swing.JButton
import javax.swing.ListSelectionModel

internal class RepoContextDiffReview(
    private val onRefresh: () -> Unit,
    private val onOpen: (String) -> Unit,
) : RepoContextTypography(BorderLayout(JBUI.scale(5), JBUI.scale(5))) {
    private val view = GeneratedView()
    private val model = DefaultListModel<String>()
    private val files = JBList(model).apply {
        selectionMode = ListSelectionModel.SINGLE_SELECTION
        accessibleContext.accessibleName = "Changed files"
    }
    private val preview = JBTextArea().apply {
        isEditable = false
        accessibleContext.accessibleName = "Diff preview"
    }
    private val refresh = JButton("Refresh changes").apply {
        isEnabled = false
        addActionListener {
            if (view.accepts("refresh-diff", "activate", "refreshDiff")) onRefresh()
        }
    }
    private var reconcilingRows = false

    init {
        add(refresh, BorderLayout.NORTH)
        add(com.intellij.ui.JBSplitter(false, .28f).apply {
            firstComponent = JBScrollPane(files)
            secondComponent = JBScrollPane(preview)
        }, BorderLayout.CENTER)
        useCompactFont(refresh, files)
        files.addListSelectionListener { event ->
            if (!event.valueIsAdjusting && !reconcilingRows) {
                val path = files.selectedValue ?: return@addListSelectionListener
                if (view.accepts("diff-file:$path", "activate", "openDiff")) onOpen(path)
            }
        }
    }

    fun reset() {
        view.invalidate()
        refresh.isEnabled = false
        reconcilingRows = true
        try {
            model.clear()
        } finally {
            reconcilingRows = false
        }
        preview.text = ""
    }

    fun show(scope: String, body: JsonObject) {
        view.publish(scope, body)
        reconcilingRows = true
        try {
            val rows = view.children("diff-files").map { id -> view.node(id)!!.get("text").asString }
            reconcileViewRows(files, model, rows) { it }
        } finally {
            reconcilingRows = false
        }
        view.node("refresh-diff")?.let { control ->
            refresh.text = control.get("text").asString
            refresh.isEnabled = control.get("disabled")?.asBoolean != true
        }
        val text = view.node("diff-preview")?.get("text")?.asString.orEmpty()
        if (preview.text != text) {
            preview.text = text
            preview.caretPosition = 0
        }
    }
}
