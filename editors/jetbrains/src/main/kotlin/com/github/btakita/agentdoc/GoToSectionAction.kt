package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.shell.ImplAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.CommonDataKeys
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.editor.ScrollType
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopup
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.util.Disposer
import com.intellij.ui.DocumentAdapter
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTextField
import com.intellij.ui.treeStructure.Tree
import com.intellij.util.ui.JBUI
import java.awt.BorderLayout
import java.awt.FlowLayout
import java.awt.event.ActionEvent
import java.awt.event.InputEvent
import java.awt.event.KeyEvent
import javax.swing.AbstractAction
import javax.swing.JButton
import javax.swing.JComponent
import javax.swing.JPanel
import javax.swing.KeyStroke
import javax.swing.event.DocumentEvent
import javax.swing.tree.DefaultMutableTreeNode
import javax.swing.tree.DefaultTreeModel
import javax.swing.tree.TreePath
import javax.swing.tree.TreeSelectionModel

class GoToSectionAction : ImplAction {
    override fun update(e: AnActionEvent) {
        e.presentation.isEnabledAndVisible = e.getData(CommonDataKeys.EDITOR) != null &&
            e.getData(CommonDataKeys.VIRTUAL_FILE)?.extension.equals("md", ignoreCase = true)
    }

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val editor = e.getData(CommonDataKeys.EDITOR) ?: return
        val document = editor.document
        val snapshot = document.immutableCharSequence
        val stamp = document.modificationStamp
        GenerationWork.executeOnPooledThread {
            val outline = runCatching { RepoContextDocumentPrompts().outline(snapshot.toString()) }
            GenerationWork.invokeLater {
                if (project.isDisposed || editor.isDisposed) return@invokeLater
                outline.fold(
                    onSuccess = { SectionPopup(project, editor, stamp, it.targets).show() },
                    onFailure = { TerminalUtil.notifyError(project, "Go to Section: ${it.message}") },
                )
            }
        }
    }
}

private class SectionPopup(
    private val project: Project,
    private val editor: Editor,
    private val stamp: Long,
    private val targets: List<DocumentPromptTarget>,
) {
    private val parents = sectionParents(targets)
    private val filter = JBTextField().apply {
        emptyText.text = "Filter document sections"
        accessibleContext.accessibleName = "Filter document sections"
    }
    private val tree = Tree().apply {
        isRootVisible = false
        showsRootHandles = true
        selectionModel.selectionMode = TreeSelectionModel.SINGLE_TREE_SELECTION
        accessibleContext.accessibleName = "Document sections"
    }
    private val start = JButton("Go to Start").apply { addActionListener { jump(false) } }
    private val end = JButton("Go to End").apply {
        toolTipText = "Shift+Enter"
        addActionListener { jump(true) }
    }
    private val content = JPanel(BorderLayout(0, JBUI.scale(6))).apply {
        border = JBUI.Borders.empty(8)
        preferredSize = JBUI.size(680, 440)
        add(filter, BorderLayout.NORTH)
        add(JBScrollPane(tree), BorderLayout.CENTER)
        add(JPanel(FlowLayout(FlowLayout.TRAILING)).apply {
            add(start)
            add(end)
        }, BorderLayout.SOUTH)
    }
    private val popup: JBPopup = JBPopupFactory.getInstance()
        .createComponentPopupBuilder(content, filter)
        .setTitle("Agent Doc: Go to Section")
        .setRequestFocus(true)
        .setResizable(true)
        .setCancelKeyEnabled(false)
        .createPopup()

    private fun selected(): DocumentPromptTarget? =
        (tree.lastSelectedPathComponent as? DefaultMutableTreeNode)?.userObject as? DocumentPromptTarget

    fun show() {
        filter.document.addDocumentListener(object : DocumentAdapter() {
            override fun textChanged(e: DocumentEvent) = refresh()
        })
        tree.addTreeSelectionListener { updateButtons() }
        bind(filter, KeyEvent.VK_DOWN) { move(1) }
        bind(filter, KeyEvent.VK_UP) { move(-1) }
        for (component in listOf(filter, tree)) {
            bind(component, KeyEvent.VK_ENTER) { jump(false) }
            bind(component, KeyEvent.VK_ENTER, InputEvent.SHIFT_DOWN_MASK) { jump(true) }
        }
        for (component in listOf(filter, tree, start, end)) {
            bind(component, KeyEvent.VK_ESCAPE, callback = ::escape)
        }
        refresh()
        Disposer.register(project.getService(ProjectPluginLifecycleService::class.java), popup)
        popup.showInBestPositionFor(editor)
    }

    private fun escape() {
        if (filter.text.isEmpty() && selected() == null) {
            popup.cancel()
            return
        }
        filter.text = ""
        tree.clearSelection()
        filter.requestFocusInWindow()
    }

    private fun refresh() {
        val query = filter.text.trim()
        val matches = targets.map { it.label.contains(query, ignoreCase = true) }
        val visible = matches.toBooleanArray()
        for (index in targets.indices.reversed()) {
            val parent = parents[index]
            if (visible[index] && parent != null) visible[parent] = true
        }

        val root = DefaultMutableTreeNode()
        val nodes = arrayOfNulls<DefaultMutableTreeNode>(targets.size)
        for ((index, target) in targets.withIndex()) {
            if (!visible[index]) continue
            val node = DefaultMutableTreeNode(target)
            nodes[index] = node
            val parent = parents[index]?.let { nodes[it] } ?: root
            parent.add(node)
        }
        tree.model = DefaultTreeModel(root)
        if (query.isEmpty()) {
            for (child in root.children()) {
                tree.expandPath(TreePath((child as DefaultMutableTreeNode).path))
            }
        } else {
            for (node in nodes.filterNotNull()) {
                if (node.childCount > 0) tree.expandPath(TreePath(node.path))
            }
            val firstMatch = matches.indexOf(true)
            if (firstMatch >= 0) {
                val path = TreePath(checkNotNull(nodes[firstMatch]).path)
                tree.selectionPath = path
                tree.scrollPathToVisible(path)
            }
        }
        updateButtons()
    }

    private fun move(offset: Int) {
        if (tree.rowCount == 0) return
        val current = tree.leadSelectionRow
        val next = when {
            current >= 0 -> (current + offset).coerceIn(0, tree.rowCount - 1)
            offset < 0 -> tree.rowCount - 1
            else -> 0
        }
        tree.setSelectionRow(next)
        tree.scrollRowToVisible(next)
    }

    private fun updateButtons() {
        val target = selected()
        start.isEnabled = target != null
        end.isEnabled = target?.endLine?.let { it > target.line } == true
    }

    private fun jump(toEnd: Boolean) {
        val target = selected() ?: return
        val line = (if (toEnd) target.endLine ?: target.line else target.line) - 1
        popup.cancel()
        if (project.isDisposed || editor.isDisposed) return
        val document = editor.document
        if (document.modificationStamp != stamp || line !in 0 until document.lineCount) {
            TerminalUtil.showHint(project, "The document changed. Open Go to Section again.")
            return
        }
        val offset = if (toEnd) document.getLineEndOffset(line) else document.getLineStartOffset(line)
        val folding = editor.foldingModel
        val collapsed = folding.allFoldRegions.filter { !it.isExpanded && offset in it.startOffset until it.endOffset }
        if (collapsed.isNotEmpty()) folding.runBatchFoldingOperation { collapsed.forEach { it.isExpanded = true } }
        editor.selectionModel.removeSelection()
        editor.caretModel.moveToOffset(offset)
        editor.scrollingModel.scrollToCaret(ScrollType.CENTER)
    }

    private fun bind(
        component: JComponent,
        key: Int,
        modifiers: Int = 0,
        callback: () -> Unit,
    ) {
        val stroke = KeyStroke.getKeyStroke(key, modifiers)
        component.getInputMap(JComponent.WHEN_FOCUSED).put(stroke, stroke)
        component.actionMap.put(stroke, object : AbstractAction() {
            override fun actionPerformed(e: ActionEvent) = callback()
        })
    }
}

internal fun sectionParents(targets: List<DocumentPromptTarget>): List<Int?> {
    val stack = mutableListOf<Int>()
    return targets.mapIndexed { index, target ->
        while (stack.lastOrNull()?.let { targets[it].depth >= target.depth } == true) {
            stack.removeAt(stack.lastIndex)
        }
        stack.lastOrNull().also { stack.add(index) }
    }
}
