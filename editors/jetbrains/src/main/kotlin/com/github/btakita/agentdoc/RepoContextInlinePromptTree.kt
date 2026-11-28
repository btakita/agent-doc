package com.github.btakita.agentdoc

import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBTextArea
import com.intellij.ui.render.RenderingHelper
import com.intellij.ui.treeStructure.Tree
import com.intellij.ui.tree.ui.DefaultTreeUI
import com.intellij.util.ui.JBUI
import com.intellij.util.ui.tree.TreeUtil
import java.awt.BorderLayout
import java.awt.Component
import java.awt.Dimension
import javax.swing.JComponent
import javax.swing.JLabel
import javax.swing.JPanel
import javax.swing.JViewport
import javax.swing.SwingConstants
import javax.swing.plaf.basic.BasicTreeUI
import javax.swing.tree.DefaultMutableTreeNode
import javax.swing.tree.DefaultTreeCellRenderer
import javax.swing.tree.DefaultTreeModel
import javax.swing.tree.TreeCellRenderer
import javax.swing.tree.TreePath

/** Render document rows and give the live composer its own interactive tree row. */
internal class RepoContextInlinePromptTree(private val composer: JComponent) : Tree() {
    private val promptRow = DefaultMutableTreeNode(null, false)
    private val spacer = JPanel().apply { isOpaque = false }
    private val wrappedRow = WrappedDocumentRow()
    private var rowRightEdge = 0

    init {
        setRowHeight(0)
        val targetRenderer = getCellRenderer() ?: DefaultTreeCellRenderer()
        // Use the Swing setter so the bounds cache and paint delegate see the same renderer.
        setCellRenderer(TreeCellRenderer { tree, value, selected, expanded, leaf, row, hasFocus ->
            if (value === promptRow) {
                spacer.preferredSize = Dimension(1, composer.preferredSize.height + JBUI.scale(4))
                spacer
            } else {
                val standard = targetRenderer.getTreeCellRendererComponent(tree, value, selected, expanded, leaf, row, hasFocus)
                val node = value as? DefaultMutableTreeNode
                val target = node?.userObject as? DocumentPromptTarget
                if (node == null || target == null || rowRightEdge <= 0) return@TreeCellRenderer standard
                val available = (rowRightEdge - rowLeftEdge(node, row)).coerceAtLeast(1)
                if (target.answerText == null && standard.preferredSize.width <= available) return@TreeCellRenderer standard
                wrappedRow.configure(target, standard, available, selected)
            }
        })
        composer.isVisible = false
        add(composer)
    }

    fun putComposerUnder(target: DefaultMutableTreeNode?) {
        val model = model as DefaultTreeModel
        val previous = promptRow.parent as? DefaultMutableTreeNode
        if (previous !== target) {
            if (previous != null) {
                if (previous.root === model.root) model.removeNodeFromParent(promptRow)
                else promptRow.removeFromParent()
            }
            if (target != null) {
                model.insertNodeInto(promptRow, target, 0)
                expandPath(TreePath(target.path))
            }
        }
        if (target == null) composer.isVisible = false
        revalidate()
        repaint()
    }

    // Keep keyboard navigation on document targets. The composer has its own focusable controls.
    override fun setSelectionPath(path: TreePath?) {
        if (path?.lastPathComponent !== promptRow) {
            super.setSelectionPath(path)
            return
        }
        val row = getRowForPath(path)
        val next = if (leadSelectionRow < row) getPathForRow(row + 1) else path.parentPath
        if (next != null) super.setSelectionPath(next)
    }

    override fun doLayout() {
        super.doLayout()
        layoutInViewport()
    }

    override fun getScrollableTracksViewportWidth(): Boolean = true

    private fun rowLeftEdge(node: DefaultMutableTreeNode, row: Int): Int {
        val delegate = ui as? BasicTreeUI ?: return insets.left
        // Ask the IDE painter for its indent without reading row bounds while
        // the layout cache itself is measuring this renderer.
        val indent = if (delegate is DefaultTreeUI && getPathForRow(row)?.lastPathComponent === node) {
            TreeUtil.getNodeRowX(this, row)
        } else {
            -1
        }
        val depth = (node.level + TreeUtil.getDepthOffset(this)).coerceAtLeast(0)
        return insets.left + if (indent >= 0) indent else depth * (delegate.leftChildIndent + delegate.rightChildIndent)
    }

    fun layoutInViewport() {
        val viewport = parent as? JViewport
        val viewportWidth = viewport?.extentSize?.width?.takeIf { it > 0 } ?: width
        val viewportLeft = viewport?.viewPosition?.x ?: 0
        val right = viewportLeft + viewportWidth - RenderingHelper(this).rightMargin - insets.right
        if (right != rowRightEdge) {
            rowRightEdge = right
            // BasicTreeUI's indent setter invalidates its cached variable row sizes.
            (ui as? BasicTreeUI)?.let { it.leftChildIndent = it.leftChildIndent }
            repaint()
        }
        val bounds = if (promptRow.parent == null) null else getPathBounds(TreePath(promptRow.path))
        composer.isVisible = bounds != null
        if (bounds == null) return
        val left = maxOf(bounds.x, viewportLeft)
        composer.setBounds(
            left,
            bounds.y,
            (right - left - JBUI.scale(4)).coerceAtLeast(1),
            composer.preferredSize.height,
        )
    }
}

private class WrappedDocumentRow : JPanel(BorderLayout(JBUI.scale(4), 0)) {
    private val prefix = JBLabel().apply {
        verticalAlignment = SwingConstants.TOP
        border = JBUI.Borders.empty(2, 0)
    }
    private val textArea = JBTextArea().apply {
        isEditable = false
        isFocusable = false
        isOpaque = false
        lineWrap = true
        wrapStyleWord = true
        border = JBUI.Borders.empty(2, 0, 2, 4)
    }

    init {
        add(prefix, BorderLayout.WEST)
        add(textArea, BorderLayout.CENTER)
    }

    fun configure(target: DocumentPromptTarget, standard: Component, available: Int, selected: Boolean): Component {
        val answer = target.answerText
        val defaultRenderer = standard as? DefaultTreeCellRenderer
        isOpaque = selected
        background = defaultRenderer?.backgroundSelectionColor ?: standard.background
        prefix.font = standard.font
        prefix.foreground = standard.foreground
        prefix.icon = (standard as? JLabel)?.icon.takeIf { answer == null }
        prefix.text = target.queueIcons.takeIf { answer == null }.orEmpty()
        prefix.isVisible = prefix.icon != null || prefix.text.isNotEmpty()
        textArea.font = standard.font
        textArea.foreground = standard.foreground
        textArea.text = answer ?: target.title
        getAccessibleContext().accessibleName = answer ?: target.toString()

        val prefixSize = if (prefix.isVisible) prefix.preferredSize else Dimension()
        val gap = if (prefix.isVisible) (layout as BorderLayout).hgap else 0
        textArea.setSize((available - prefixSize.width - gap).coerceAtLeast(1), Short.MAX_VALUE.toInt())
        preferredSize = Dimension(available, maxOf(prefixSize.height, textArea.ui.getPreferredSize(textArea).height))
        return this
    }
}
