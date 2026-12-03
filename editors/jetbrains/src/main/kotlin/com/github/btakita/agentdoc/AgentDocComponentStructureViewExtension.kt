package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.shell.StructureNode
import com.github.btakita.agentdoc.shell.StructureNodeKind
import com.intellij.psi.PsiFile

/**
 * GH #19 phase 7: a session document's components in the Markdown structure view, each with its
 * items (headings, or top-level list items) as children and nested components below it. The
 * shell's `ShellComponentStructureViewExtension` (GH #339 R1) builds the tree elements from these
 * nodes.
 *
 * Contributed as a structure-view extension on the file root, so the Markdown plugin's own
 * heading outline stays intact. The type is `PsiFile` (the Markdown PSI class is not on the
 * compile classpath); [nodes] returns nothing for any file without an installed native outline,
 * which is every non-session file, after a name check.
 */
internal object AgentDocComponentStructureViewExtension {
    fun nodes(file: PsiFile): List<StructureNode> {
        if (!file.name.endsWith(".md")) return emptyList()
        val vFile = file.virtualFile ?: return emptyList()
        val document = file.viewProvider.document ?: return emptyList()
        return structure(document.charsSequence, ComponentOutlineStore.currentFor(file.project, document))
            .map { componentNode(vFile.url, it, it.span.name) }
    }

    /**
     * The component tree for [outline], with exact item labels, kinds, and offsets. Stored item
     * lists are used only when they were counted at the document's current stamp. Otherwise the
     * items are scanned from the live text, as before the lists existed: this rebuild runs on the
     * structure view's own PSI listener, and nothing orders it after the background refresh that
     * stores the lists (that refresh can be late, or retried after a read-lock miss).
     *
     * The scan costs no EDT time. The structure view and the file-structure popup build their
     * trees on `StructureTreeModel`'s invoker, `Invoker.forBackgroundThreadWithReadAction`, in
     * 2024.2 (`StructureViewComponent`, `FileStructurePopup`) and in 2026.2/2026.3, where
     * `BackendStructureTreeService` computes nodes on the same invoker. Folding and gutter
     * tooltips keep reading only the stored counts.
     */
    internal fun structure(
        chars: CharSequence,
        outline: ComponentOutlineStore.Current,
    ): List<AgentDocComponentOutline.ComponentNode> {
        val prepared = outline.prepared
        if (prepared.isEmpty()) return emptyList()
        return AgentDocComponentOutline.structure(
            chars,
            prepared.map { it.span },
            if (outline.itemsCurrent) prepared.associate { it.span to it.items } else null,
        )
    }

    /**
     * [path] is the nesting path (`exchange/inner`): with the file URL it is a key that survives
     * edits shifting offsets.
     */
    private fun componentNode(url: String, node: AgentDocComponentOutline.ComponentNode, path: String): StructureNode {
        val children =
            node.children.map { componentNode(url, it, path + "/" + it.span.name) } +
                node.items.mapIndexed { index, item ->
                    val occurrence = node.items.subList(0, index).count { it.label == item.label }
                    StructureNode(
                        key = key("item", url, path, item.label, occurrence.toString()),
                        presentableText = item.label,
                        locationString = null,
                        kind = when (item.kind) {
                            AgentDocComponentOutline.ItemKind.HEADING -> StructureNodeKind.HEADING
                            AgentDocComponentOutline.ItemKind.LIST_ITEM -> StructureNodeKind.LIST_ITEM
                        },
                        offset = item.offset,
                        children = emptyList(),
                    )
                }
        return StructureNode(
            key = key("component", url, path),
            presentableText = node.presentableText,
            locationString = node.locationString,
            kind = StructureNodeKind.COMPONENT,
            offset = node.span.openStart,
            children = children.sortedBy { it.offset },
        )
    }

    /** NUL-separated: no URL, component path or item label contains one. */
    private fun key(vararg parts: String): String = parts.joinToString("\u0000")
}
