package com.github.btakita.agentdoc

import com.google.gson.JsonObject
import com.intellij.openapi.editor.Document
import com.intellij.openapi.ui.ComboBox
import com.intellij.ui.components.JBCheckBox
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBScrollPane
import com.intellij.util.ui.JBUI
import java.awt.Image
import java.awt.BorderLayout
import javax.swing.JButton
import javax.swing.JPanel
import javax.swing.tree.DefaultMutableTreeNode
import javax.swing.tree.DefaultTreeModel
import javax.swing.tree.TreePath
import javax.swing.tree.TreeSelectionModel

internal enum class DocumentPromptAction(val button: String, val hint: String) {
    EXCHANGE("Ask agent", "Send about this target in Exchange."),
    QUEUE("Queue prompt", "Add to this run under its queue settings."),
    SUBPROMPT("Add subprompt", "Add a child prompt under this row."),
    NAVIGATE("Ask agent", "Navigation only. Select another row to ask."),
}

internal data class DocumentPromptTarget(
    val id: String,
    val selectionKey: String?,
    val label: String,
    val line: Int,
    val depth: Int,
    val action: DocumentPromptAction,
    val task: DocumentPromptTask? = null,
    val endLine: Int? = null,
    val answerText: String? = null,
    val queueIcons: String? = null,
    val editableDraft: String? = null,
) {
    val title: String
        get() = task?.let { "${it.label} · $label" } ?: label

    override fun toString(): String {
        return queueIcons?.let { "$it $title" } ?: title
    }
}

internal data class DocumentPromptTask(
    val requestId: String,
    val state: String,
    val viewLabel: String? = null,
) {
    val label: String
        get() = viewLabel ?: when (state) {
            "running" -> "Working"
            "waiting" -> "Waiting for you"
            "interrupted" -> "Interrupted"
            else -> state.replaceFirstChar { it.uppercase() }
        }
}

internal data class DocumentPromptControl(val label: String, val hint: String, val disabled: Boolean)

internal data class DocumentExplorerView(
    val documentTab: String,
    val repositoryTab: String,
    val followEditorCaret: String,
    val linkedDocuments: String,
    val promptLabel: String,
    val promptActions: Map<DocumentPromptAction, DocumentPromptControl>,
)

internal data class RepoContextDocumentOutline(
    val revision: String,
    val targets: List<DocumentPromptTarget>,
    val links: List<String> = emptyList(),
    val view: DocumentExplorerView? = null,
) {
    fun promptControl(action: DocumentPromptAction): DocumentPromptControl =
        view?.promptActions?.get(action)
            ?: DocumentPromptControl(action.button, action.hint, action == DocumentPromptAction.NAVIGATE)
}

internal data class RepoContextPromptEdit(
    val offset: Int,
    val text: String,
    val action: DocumentPromptAction,
    val replaceEnd: Int? = null,
    val appliedDraft: String? = null,
) {
    fun applyTo(document: Document, stamp: Long) {
        val end = replaceEnd ?: offset
        check(document.modificationStamp == stamp && offset in 0..end && end <= document.textLength) {
            "The session changed. Select the target and try again."
        }
        if (replaceEnd == null) document.insertString(offset, text)
        else document.replaceString(offset, end, text)
    }
}

/**
 * A live outline derive parses the session on a pooled thread. A multi-megabyte
 * document, or a derive that is already running, must not start another one.
 */
internal fun outlineRefreshAdmitsDeriveUtil(sourceChars: Int, deriveInFlight: Boolean): Boolean =
    sourceChars < LARGE_EDITOR_VIEW_CHARS && !deriveInFlight

internal class RepoContextDocumentPrompts(private val native: EditorDerivation = EditorDerivation.Native) {
    fun outline(source: String, filePath: String? = null, projectRoot: String? = null): RepoContextDocumentOutline {
        val output = derive(source) {
            filePath?.let { addProperty("file", it) }
            projectRoot?.let { addProperty("project_root", it) }
        }
        return RepoContextDocumentOutline(
            output.get("revision").asString,
            output.getAsJsonArray("nodes").map { entry ->
                val node = entry.asJsonObject
                DocumentPromptTarget(
                    node.get("id").asString,
                    node.get("selection_key")?.takeUnless { it.isJsonNull }?.asString,
                    node.get("label").asString,
                    node.get("line").asInt,
                    node.get("depth").asInt,
                    action(node),
                    task = node.getAsJsonObject("task")?.let { task ->
                        DocumentPromptTask(
                            task.get("request_id").asString,
                            task.get("state").asString,
                            task.get("label")?.asString,
                        )
                    },
                    endLine = node.get("end_line")?.takeUnless { it.isJsonNull }?.asInt,
                    answerText = node.get("answer_text")?.takeUnless { it.isJsonNull }?.asString,
                    queueIcons = node.get("queue_icons")?.takeUnless { it.isJsonNull }?.asString,
                    editableDraft = node.get("editable_draft")?.takeUnless { it.isJsonNull }?.asString,
                )
            },
            links = output.getAsJsonArray("links")?.map { it.asString }.orEmpty(),
            view = output.getAsJsonObject("view")?.let(::view),
        )
    }

    fun edit(source: String, revision: String, target: String, draft: String, receipt: String): RepoContextPromptEdit {
        val output = derive(source) {
            add("submission", JsonObject().apply {
                addProperty("revision", revision)
                addProperty("target", target)
                addProperty("draft", draft)
                addProperty("request_id", receipt)
            })
        }
        return promptEdit(output)
    }

    fun revise(
        source: String,
        filePath: String,
        revision: String,
        target: String,
        receipt: String,
        previousDraft: String,
        draft: String,
    ): RepoContextPromptEdit {
        val output = derive(source) {
            addProperty("file", filePath)
            add("prompt_revision", JsonObject().apply {
                addProperty("revision", revision)
                addProperty("target", target)
                addProperty("request_id", receipt)
                addProperty("previous_draft", previousDraft)
                addProperty("draft", draft)
            })
        }
        return promptEdit(output)
    }

    private fun promptEdit(output: JsonObject) = RepoContextPromptEdit(
        output.get("offset").asInt, output.get("text").asString, action(output),
        output.get("replace_end")?.asInt, output.get("applied_draft")?.asString,
    )

    fun workerAnswer(source: String, receipt: String): RepoContextAnswer? {
        val output = derive(source) { addProperty("answer", receipt) }
        return output.get("offset")?.asInt?.let { offset -> RepoContextAnswer(offset, output.get("text").asString) }
    }

    private fun derive(source: String, fields: JsonObject.() -> Unit = {}): JsonObject {
        val input = JsonObject().apply {
            addProperty("source", source)
            fields()
        }
        val output = native.derive("document_prompts", input.toString())
            ?: error("The loaded Agent Doc native library does not support the document prompt tree.")
        if (output == "null") return JsonObject()
        val json = RepoContextModel.decode(output)
        json.get("error")?.let { error(it.asString) }
        return json
    }

    private fun view(json: JsonObject): DocumentExplorerView = DocumentExplorerView(
        documentTab = json.get("document_tab").asString,
        repositoryTab = json.get("repository_tab").asString,
        followEditorCaret = json.get("follow_editor_caret").asString,
        linkedDocuments = json.get("linked_documents").asString,
        promptLabel = json.get("prompt_label").asString,
        promptActions = json.getAsJsonObject("prompt_actions").entrySet().associate { (id, value) ->
            val control = value.asJsonObject
            action(id) to DocumentPromptControl(
                control.get("label").asString,
                control.get("hint").asString,
                control.get("disabled").asBoolean,
            )
        },
    )

    private fun action(json: JsonObject): DocumentPromptAction = action(json.get("action").asString)

    private fun action(name: String): DocumentPromptAction = when (name) {
        "exchange" -> DocumentPromptAction.EXCHANGE
        "queue" -> DocumentPromptAction.QUEUE
        "subprompt" -> DocumentPromptAction.SUBPROMPT
        "navigate" -> DocumentPromptAction.NAVIGATE
        else -> error("Unknown document prompt action: $name")
    }
}

internal class RepoContextDocumentTree(
    private val onSelection: () -> Unit,
    onOpen: (DocumentPromptTarget) -> Unit,
    onSubmit: () -> Unit = {},
    onOpenLink: (String) -> Unit = {},
    onTreeSelection: () -> Unit = {},
    attachImage: ((Image) -> String?)? = null,
) : RepoContextTypography(BorderLayout(0, JBUI.scale(4))) {
    val question = RepoContextQuestionComposer(attachImage = attachImage, onSubmit = onSubmit)
    val followEditorCaret = JBCheckBox("Follow editor caret", true)
    private val tree = RepoContextInlinePromptTree(question).apply {
        isRootVisible = false
        accessibleContext.accessibleName = "Session document"
        selectionModel.selectionMode = TreeSelectionModel.SINGLE_TREE_SELECTION
    }
    private val hint = JBLabel("Choose an Agent Doc session.")
    private val open = JButton("Open in editor").apply {
        isEnabled = false
        addActionListener { selection?.let(onOpen) }
    }
    private val linkedDocuments = ComboBox<String>().apply {
        preferredSize = JBUI.size(180, preferredSize.height)
        accessibleContext.accessibleName = "Linked documents"
    }
    private val openLink = JButton("Open link").apply {
        addActionListener { (linkedDocuments.selectedItem as? String)?.let(onOpenLink) }
    }
    private val linksLabel = JBLabel("Linked documents").apply { labelFor = linkedDocuments }
    private val links = JPanel(BorderLayout(JBUI.scale(4), 0)).apply {
        add(linksLabel, BorderLayout.WEST)
        add(linkedDocuments, BorderLayout.CENTER)
        add(openLink, BorderLayout.EAST)
        isVisible = false
    }
    private var revision: RepoContextDocumentOutline? = null
    private var scope = ""
    private var replacingModel = false
    private var draftKey: DraftKey? = null
    private val drafts = mutableMapOf<DraftKey, Draft>()
    var promptRevisionBase: String? = null
        private set
    private var targetBranches = emptyMap<String, DefaultMutableTreeNode>()

    val selection: DocumentPromptTarget?
        get() = selectedBranch()?.userObject as? DocumentPromptTarget
    val isEditingPrompt: Boolean
        get() = question.editor.isFocusOwner

    val promptControl: DocumentPromptControl?
        get() {
            val target = selection ?: return null
            if (target.editableDraft == null) return revision?.promptControl(target.action)
            return if (promptRevisionNeedsReload) {
                DocumentPromptControl("Reload prompt", "The submitted prompt changed. Copy your edits before reloading its current text.", false)
            } else {
                DocumentPromptControl("Update prompt", "Apply this edit to steer the current turn.", false)
            }
        }

    val promptRevisionNeedsReload: Boolean
        get() = selection?.editableDraft?.let { it != promptRevisionBase } == true

    init {
        add(links, BorderLayout.NORTH)
        add(JBScrollPane(tree).apply {
            horizontalScrollBarPolicy = JBScrollPane.HORIZONTAL_SCROLLBAR_NEVER
            viewport.addChangeListener { tree.layoutInViewport() }
        }, BorderLayout.CENTER)
        add(JPanel(BorderLayout(JBUI.scale(4), 0)).apply {
            add(hint, BorderLayout.CENTER)
            add(open, BorderLayout.EAST)
        }, BorderLayout.SOUTH)
        useCompactFont(
            tree, hint, open, question.label, question.editor, question.submit,
            followEditorCaret, linksLabel, linkedDocuments, openLink,
        )
        tree.model = DefaultTreeModel(DefaultMutableTreeNode())
        tree.addTreeSelectionListener {
            if (!replacingModel) {
                onTreeSelection()
                updateSelection()
            }
        }
    }

    private data class DraftKey(val session: String, val target: String, val revision: String?)
    private data class Draft(val text: String, val base: String?)

    fun reloadPromptRevision() {
        val current = selection?.editableDraft ?: return
        promptRevisionBase = current
        question.editor.text = current
        onSelection()
    }

    fun acceptPromptRevision(sent: String, applied: String) {
        promptRevisionBase = applied
        if (question.editor.text == sent) question.editor.text = applied
    }

    private fun selectedBranch(): DefaultMutableTreeNode? =
        tree.lastSelectedPathComponent as? DefaultMutableTreeNode

    fun selectTarget(targetId: String) {
        val branch = targetBranches[targetId] ?: return
        val path = TreePath(branch.path)
        if (tree.selectionPath == path) return
        tree.selectionPath = path
        tree.scrollPathToVisible(path)
    }

    private fun updateSelection() {
        val branch = selectedBranch()
        val selected = branch?.userObject as? DocumentPromptTarget
        val promptTarget = selected?.takeIf {
            it.editableDraft != null || revision?.promptControl(it.action)?.disabled == false
        }
        val nextKey = promptTarget?.let { target ->
            if (target.editableDraft != null && target.task != null) {
                DraftKey(scope, "edit:${target.task.requestId}", null)
            } else {
                DraftKey(scope, target.selectionKey ?: target.id, if (target.selectionKey == null) revision?.revision else null)
            }
        }
        if (nextKey != draftKey) {
            draftKey?.let { previous ->
                val text = question.editor.text
                if (text == (promptRevisionBase ?: "")) drafts.remove(previous)
                else drafts[previous] = Draft(text, promptRevisionBase)
            }
            draftKey = nextKey
            val saved = nextKey?.let(drafts::get)
            promptRevisionBase = saved?.base ?: promptTarget?.editableDraft
            question.editor.text = saved?.text ?: promptRevisionBase.orEmpty()
        } else if (promptRevisionBase != null && question.editor.text == promptRevisionBase) {
            promptRevisionBase = promptTarget?.editableDraft
            question.editor.text = promptRevisionBase.orEmpty()
        }
        tree.putComposerUnder(branch.takeIf { promptTarget != null })
        open.isEnabled = selected != null
        hint.text = promptControl?.hint ?: "Select a document section or item."
        onSelection()
    }

    fun clear(message: String) {
        showLinks(emptyList())
        revision = null
        targetBranches = emptyMap()
        replacingModel = true
        tree.model = DefaultTreeModel(DefaultMutableTreeNode())
        replacingModel = false
        updateSelection()
        hint.text = message
    }

    private fun showLinks(paths: List<String>) {
        val selected = linkedDocuments.selectedItem as? String
        linkedDocuments.removeAllItems()
        paths.forEach { linkedDocuments.addItem(it) }
        if (selected != null && selected in paths) linkedDocuments.selectedItem = selected
        links.isVisible = paths.isNotEmpty()
    }

    fun show(outline: RepoContextDocumentOutline, draftScope: String = "") {
        if (outline == revision && draftScope == scope) return
        val sameSession = draftScope == scope
        val previousTargets = if (sameSession) revision?.targets.orEmpty() else emptyList()
        val previouslyWorking = previousTargets
            .mapNotNull { it.task?.takeIf { task -> task.state == "running" }?.requestId }
            .toSet()
        val previousTargetIds = previousTargets.mapTo(mutableSetOf()) { it.id }
        val previous = (tree.model.root as DefaultMutableTreeNode)
        val expanded = tree.getExpandedDescendants(TreePath(previous.path))?.toList()
            ?.mapNotNull { path ->
                ((path.lastPathComponent as? DefaultMutableTreeNode)?.userObject as? DocumentPromptTarget)?.selectionKey
            }.orEmpty()
        val selected = selection?.selectionKey.takeIf { sameSession }
        val selectedReceipt = selection?.task?.requestId.takeIf { sameSession }
        val initial = revision == null || !sameSession
        val focused = question.editor.isFocusOwner
        val previousDraft = draftKey
        val root = DefaultMutableTreeNode()
        val lineage = mutableListOf<Pair<Int, DefaultMutableTreeNode>>()
        val nodes = mutableMapOf<String, DefaultMutableTreeNode>()
        val branches = mutableMapOf<String, DefaultMutableTreeNode>()
        val newWorking = mutableListOf<DefaultMutableTreeNode>()
        val newAnswers = mutableListOf<DefaultMutableTreeNode>()
        for (target in outline.targets) {
            while (lineage.isNotEmpty() && lineage.last().first >= target.depth) lineage.removeLast()
            val branch = DefaultMutableTreeNode(target)
            (lineage.lastOrNull()?.second ?: root).add(branch)
            lineage.add(target.depth to branch)
            target.selectionKey?.let { nodes[it] = branch }
            branches[target.id] = branch
            if (target.task?.let { it.state == "running" && it.requestId !in previouslyWorking } == true) {
                newWorking.add(branch)
            }
            if (target.answerText != null && target.id !in previousTargetIds) newAnswers.add(branch)
        }
        if (outline.links != revision?.links || !sameSession) showLinks(outline.links)
        revision = outline
        outline.view?.let { view ->
            followEditorCaret.text = view.followEditorCaret
            linksLabel.text = view.linkedDocuments
            linkedDocuments.accessibleContext.accessibleName = view.linkedDocuments
            question.label.text = view.promptLabel
        }
        scope = draftScope
        targetBranches = branches
        replacingModel = true
        tree.model = DefaultTreeModel(root)
        tree.expandPath(TreePath(root.path))
        for (id in expanded) nodes[id]?.let { tree.expandPath(TreePath(it.path)) }
        val first = if (root.childCount > 0) root.getChildAt(0) as DefaultMutableTreeNode else null
        if (first != null) tree.expandPath(TreePath(first.path))
        for (branch in newWorking) tree.expandPath(TreePath(branch.path).parentPath)
        if (!initial) for (branch in newAnswers) tree.expandPath(TreePath(branch.path).parentPath)
        val current = nodes[selected]
            ?: selectedReceipt?.let { receipt ->
                branches.values.singleOrNull { branch ->
                    (branch.userObject as? DocumentPromptTarget)?.task?.requestId == receipt
                }
            }
            ?: first.takeIf { initial }
        current?.let { tree.selectionPath = TreePath(it.path) }
        replacingModel = false
        updateSelection()
        if (focused && draftKey != null && draftKey == previousDraft && !question.editor.isFocusOwner) {
            question.editor.requestFocusInWindow()
        }
        if (outline.targets.isEmpty()) hint.text = "No document sections are available."
    }
}
