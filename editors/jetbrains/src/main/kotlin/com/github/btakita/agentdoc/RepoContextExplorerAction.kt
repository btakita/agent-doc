package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.shell.ImplAction
import com.google.gson.JsonObject
import com.intellij.ide.util.PropertiesComponent
import com.intellij.openapi.Disposable
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.actionSystem.CommonDataKeys
import com.intellij.openapi.application.ReadAction
import com.intellij.openapi.command.WriteCommandAction
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.editor.event.DocumentEvent
import com.intellij.openapi.editor.event.DocumentListener
import com.intellij.openapi.fileChooser.FileChooser
import com.intellij.openapi.fileChooser.FileChooserDescriptor
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.fileEditor.FileEditorManagerEvent
import com.intellij.openapi.fileEditor.FileEditorManagerListener
import com.intellij.openapi.util.Disposer
import com.intellij.openapi.fileEditor.OpenFileDescriptor
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.ComboBox
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.openapi.vfs.VirtualFileManager
import com.intellij.openapi.vfs.newvfs.BulkFileListener
import com.intellij.openapi.vfs.newvfs.events.VFileEvent
import com.intellij.openapi.wm.ToolWindowAnchor
import com.intellij.openapi.wm.ToolWindowManager
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiManager
import com.intellij.psi.PsiRecursiveElementWalkingVisitor
import com.intellij.ui.ColoredListCellRenderer
import com.intellij.ui.JBSplitter
import com.intellij.ui.SimpleTextAttributes
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBList
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTextArea
import com.intellij.ui.components.JBTextField
import com.intellij.ui.content.ContentFactory
import com.intellij.ui.tabs.JBTabs
import com.intellij.ui.tabs.JBTabsFactory
import com.intellij.ui.tabs.TabInfo
import com.intellij.ui.tabs.TabsListener
import com.intellij.util.ui.JBFont
import com.intellij.util.ui.JBUI
import java.awt.BorderLayout
import java.awt.FlowLayout
import java.awt.Image
import java.awt.KeyboardFocusManager
import java.awt.LayoutManager
import java.io.File
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import javax.swing.BoxLayout
import javax.swing.DefaultListModel
import javax.swing.JButton
import javax.swing.JComponent
import javax.swing.JList
import javax.swing.JPanel
import javax.swing.ListSelectionModel

/** Shell-forwarded action, available through Find Action and the Agent Doc Tools menu. */
class RepoContextExplorerAction : ImplAction {
    @Suppress("DEPRECATION") // The overload ties the registration to the plugin's project service.
    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val editor = e.getData(CommonDataKeys.EDITOR) ?: FileEditorManager.getInstance(project).selectedTextEditor
        val manager = ToolWindowManager.getInstance(project)
        val parent = project.getService(ProjectPluginLifecycleService::class.java)
        val window = manager.getToolWindow(TOOL_WINDOW_ID) ?: manager.registerToolWindow(
            TOOL_WINDOW_ID, false, ToolWindowAnchor.RIGHT, parent,
        )
        window.setTitle(TITLE)
        window.setStripeTitle(TITLE)
        val panel = if (window.contentManager.contentCount == 0) {
            val basePath = project.basePath ?: return
            val panel = RepoContextExplorerPanel(project, Path.of(basePath))
            val content = ContentFactory.getInstance().createContent(panel, "", false)
            content.setDisposer(panel)
            window.contentManager.addContent(content)
            panel
        } else {
            window.contentManager.selectedContent?.component as? RepoContextExplorerPanel
        }
        if (panel == null) window.show()
        else panel.showFromExplorerAction(editor, window::show)
    }

    override fun update(e: AnActionEvent) {
        e.presentation.isEnabledAndVisible = e.project?.basePath != null
    }

    companion object {
        internal const val TITLE = "Document Explorer"
        private const val TOOL_WINDOW_ID = "Document Context Explorer"
    }
}

private data class SourceFingerprint(val hash: String, val lines: Int)
private data class SourceSelection(
    val anchor: RepoContextLocation,
    val source: VirtualFile,
    val fingerprint: SourceFingerprint,
    val related: List<RepoContextLocation>,
)
private data class SubmittedQuestion(val id: String, val session: VirtualFile, val queued: Boolean = false)
private data class CurrentAnswer(val response: RepoContextAnswer, val stamp: Long)
private data class CurrentOutline(val session: VirtualFile, val stamp: Long, val outline: RepoContextDocumentOutline)

internal open class RepoContextTypography(layout: LayoutManager) : JPanel(layout) {
    private var textComponents: List<JComponent>? = null

    protected fun useCompactFont(vararg components: JComponent) {
        textComponents = components.asList()
        refreshFont()
    }

    override fun updateUI() {
        super.updateUI()
        refreshFont()
    }

    private fun refreshFont() {
        val components = textComponents ?: return
        // Keep the local font when Swing subsequently updates the child delegates.
        val uiFont = JBFont.regular()
        val font = uiFont.deriveFont(uiFont.size2D * 0.7f)
        components.forEach { it.font = font }
    }
}

internal class RepoContextLocationRenderer : ColoredListCellRenderer<RepoContextLocation>() {
    override fun customizeCellRenderer(
        list: JList<out RepoContextLocation>,
        value: RepoContextLocation?,
        index: Int,
        selected: Boolean,
        hasFocus: Boolean,
    ) {
        font = list.font
        setIpad(JBUI.insets(2, 6))
        append(value?.toString().orEmpty(), SimpleTextAttributes.REGULAR_ATTRIBUTES)
    }
}

private const val FOLLOW_EDITOR_CARET_KEY = "agentDoc.documentContextExplorer.followEditorCaret"

internal fun createRepoContextTabs(
    project: Project?,
    disposable: Disposable,
    documentTree: RepoContextDocumentTree,
    repository: JComponent,
    review: JComponent? = null,
): JBTabs = JBTabsFactory.createTabs(project, disposable).apply {
    presentation.setSideComponentVertical(false).setSideComponentOnTabs(true)
    val documentTabControls = JPanel(BorderLayout()).apply {
        isOpaque = false
        add(documentTree.followEditorCaret, BorderLayout.EAST)
    }
    addTab(TabInfo(documentTree).setText("Document").setSideComponent(documentTabControls))
    addTab(TabInfo(repository).setText("Repository"))
    review?.let { addTab(TabInfo(it).setText("Diff Review")) }
}

private class RepoContextExplorerPanel(private val project: Project, private val projectPath: Path) :
    RepoContextTypography(BorderLayout(JBUI.scale(8), JBUI.scale(8))), Disposable {

    private val mode = ComboBox(RepoContextMode.entries.toTypedArray())
    private val query = JBTextField()
    private val search = JButton("Search")
    private val cancel = JButton("Cancel")
    private val status = JBLabel()
    private val resultsModel = DefaultListModel<RepoContextLocation>()
    private val results = JBList(resultsModel)
    private val relatedModel = DefaultListModel<RepoContextLocation>()
    private val related = JBList(relatedModel)
    private val sourceLabel = JBLabel("Select a search result.")
    private val relatedStatus = JBLabel().apply { isVisible = false }
    private val openSource = JButton("Open source")
    private val openRelated = JButton("Open related source")
    private val chooseSession = JButton("Choose session")
    private val sessionLabel = JBLabel("No session selected.")
    private val documentTree = RepoContextDocumentTree(
        ::updateControls, ::openDocumentTarget, ::submitDocumentQuestion, ::openLinkedDocument,
        onTreeSelection = { caretSync.cancelOpeningFollow() },
        attachImage = ::attachPromptImage,
    )
    private val diffReview = RepoContextDiffReview(
        onRefresh = { refreshReview() },
        onOpen = { path -> refreshReview(path) },
    )
    private val repository = repositoryPanel()
    private val tabs = createRepoContextTabs(project, this, documentTree, repository, diffReview)
    private val documentPrompts = RepoContextDocumentPrompts()
    private val question = RepoContextQuestionComposer(submitBelow = false, onSubmit = ::submitSourceQuestion)
    private val answer = JBTextArea(7, 20).apply {
        isEditable = false
        lineWrap = true
        wrapStyleWord = true
        margin = JBUI.insets(4, 6)
        emptyText.text = "A matching response appears here."
    }
    private val answerLabel = JBLabel("Response").apply { labelFor = answer }
    private val openAnswer = JButton("Open response")

    private var root: Path? = null
    private var selection: SourceSelection? = null
    private var session: VirtualFile? = FileEditorManager.getInstance(project).selectedFiles
        .firstOrNull(AgentDocSessionFiles::isSessionDocument)
    private var pinnedSession = false
    private var currentOutline: CurrentOutline? = null
    private var observedPromptTurn: Pair<String, TurnStateBridge.TurnStatePresentation>? = null
    private var outlineWork: Future<*>? = null
    private val outlineDeriveInFlight = java.util.concurrent.atomic.AtomicBoolean(false)
    private var outlineRevision = 0L
    private var request: SubmittedQuestion? = null
    private var matchingAnswer: CurrentAnswer? = null
    private var background: Future<*>? = null
    private var submitting = false
    private var relatedWork: Future<*>? = null
    private val repositoryView = GeneratedView()
    private var resultsItems = emptyList<RepoContextLocation>()
    private var relatedItems = emptyList<RepoContextLocation>()
    private var repositoryEvidence: Pair<String, JsonObject>? = null
    private var repositoryWork: Future<*>? = null
    private var reconcilingRows = false
    private var reviewWork: Future<*>? = null
    private var reviewRevision = 0L
    private var reviewedPath: String? = null
    private var reviewRoot: Path? = null
    private var taskRevision = 0L
    private var answerWork: Future<*>? = null
    @Volatile private var disposed = false
    private val caretSync: RepoContextCaretSync = RepoContextCaretSync(project, this, canFollow = {
        canFollowCaret() && documentTree.isShowing &&
            KeyboardFocusManager.getCurrentKeyboardFocusManager().focusOwner
                ?.let(documentTree::isAncestorOf) != true
    }, canFollowOnOpen = ::canFollowCaret, selectTarget = documentTree::selectTarget)

    init {
        border = JBUI.Borders.empty(8)
        query.emptyText.text = "Symbol, function, or type"
        mode.addActionListener {
            query.emptyText.text = if (mode.selectedItem == RepoContextMode.DOCS) "Heading or Markdown path"
                else "Symbol, function, or type"
            clearSelection()
            resultsItems = emptyList()
            status.text = "Enter a search."
            updateControls()
        }
        results.selectionMode = ListSelectionModel.SINGLE_SELECTION
        results.cellRenderer = RepoContextLocationRenderer()
        related.selectionMode = ListSelectionModel.SINGLE_SELECTION
        related.cellRenderer = RepoContextLocationRenderer()
        add(buttonRow(chooseSession, sessionLabel), BorderLayout.NORTH)
        val preferences = PropertiesComponent.getInstance(project)
        documentTree.followEditorCaret.apply {
            isSelected = preferences.getBoolean(FOLLOW_EDITOR_CARET_KEY, true)
            addActionListener {
                preferences.setValue(FOLLOW_EDITOR_CARET_KEY, isSelected, true)
                if (!isSelected) caretSync.cancelOpeningFollow()
            }
        }
        tabs.addListener(object : TabsListener {
            override fun selectionChanged(oldSelection: TabInfo?, newSelection: TabInfo?) {
                if (newSelection?.component !== documentTree) caretSync.cancelOpeningFollow()
                if (newSelection?.component === documentTree && background != null && !submitting) {
                    cancelTask()
                    status.text = ""
                }
                if (newSelection?.component === diffReview) refreshReview()
                caretSync.followSelectedEditor()
                updateControls()
            }
        }, this)
        add(tabs.component, BorderLayout.CENTER)
        add(JPanel().apply {
            layout = BoxLayout(this, BoxLayout.Y_AXIS)
            add(question)
            add(answerLabel)
            add(JBScrollPane(answer))
            add(buttonRow(openAnswer))
            add(status)
        }, BorderLayout.SOUTH)
        useCompactFont(
            mode, query, search, cancel, status, results, related, sourceLabel, relatedStatus, openSource, openRelated,
            chooseSession, sessionLabel, question.label, question.editor, question.submit, answerLabel, answer, openAnswer,
        )
        search.addActionListener { search() }
        cancel.addActionListener {
            cancelTask()
            status.text = "Cancelled."
            updateControls()
        }
        query.addActionListener { search() }
        results.addListSelectionListener { event ->
            if (!event.valueIsAdjusting && !reconcilingRows) {
                val row = results.selectedValue ?: return@addListSelectionListener
                val id = repoContextRowId("results", row)
                if (background == null && row in resultsItems && repositoryView.accepts(id, "activate", "select")) {
                    clearSelection()
                    select(row)
                }
            }
        }
        related.addListSelectionListener { if (!it.valueIsAdjusting && !reconcilingRows) updateControls() }
        openSource.addActionListener {
            if (background == null && repositoryView.accepts("open-source", "activate", "openSource")) {
                selection?.anchor?.let(::open)
            }
        }
        openRelated.addActionListener {
            related.selectedValue?.let { row ->
                if (background == null && row in relatedItems &&
                    repositoryView.accepts(repoContextRowId("related", row), "activate", "openLink")) open(row)
            }
        }
        chooseSession.addActionListener {
            if (background == null && repositoryView.accepts("choose-session", "activate", "chooseSession")) chooseSession()
        }
        GenerationListeners.subscribe(project, FileEditorManagerListener.FILE_EDITOR_MANAGER, object : FileEditorManagerListener {
            override fun selectionChanged(event: FileEditorManagerEvent) {
                val file = event.newFile ?: return
                if (!pinnedSession && AgentDocSessionFiles.isSessionDocument(file)) setSession(file)
            }
        }, this)
        openAnswer.addActionListener {
            if (tabs.selectedInfo?.component === repository &&
                !repositoryView.accepts("open-answer", "activate", "openAnswer")) return@addActionListener
            val submitted = request ?: return@addActionListener
            if (submitted.session != session) return@addActionListener
            val response = matchingAnswer ?: return@addActionListener
            val document = FileDocumentManager.getInstance().getCachedDocument(submitted.session)
            if (document?.modificationStamp != response.stamp) return@addActionListener
            OpenFileDescriptor(project, submitted.session, response.response.offset).navigate(true)
        }
        GenerationListeners.addDocumentListener(object : DocumentListener {
            override fun documentChanged(event: DocumentEvent) {
                val document = event.document
                GenerationWork.invokeLater {
                    if (disposed) return@invokeLater
                    val file = FileDocumentManager.getInstance().getFile(document)
                    if (file != null && file == session) refreshOutline(document)
                    val submitted = request
                    if (submitted != null && file == submitted.session) refreshAnswer(document, submitted)
                }
            }
        }, this)
        GenerationListeners.subscribe(project, VirtualFileManager.VFS_CHANGES, object : BulkFileListener {
            override fun after(events: List<VFileEvent>) {
                val scope = reviewRoot?.toString() ?: projectPath.toString()
                if (tabs.selectedInfo?.component === diffReview &&
                    events.any { it.path.startsWith("$scope/") }) refreshReview()
            }
        }, this)
        val turnState = TurnStateBannerRefresher.getInstance(project)
        Disposer.register(this, turnState.addListener {
            val file = session ?: return@addListener
            val observed = file.path to turnState.cachedPresentationFor(file.path)
            if (observed != observedPromptTurn) {
                observedPromptTurn = observed
                refreshOutline()
            }
        })
        caretSync.observeWindowVisibility(this) {
            followOpeningEditor(FileEditorManager.getInstance(project).selectedTextEditor)
        }
        refreshOutline()
    }

    private fun repositoryPanel() = JPanel(BorderLayout(0, JBUI.scale(5))).apply {
        add(JPanel(BorderLayout(JBUI.scale(6), 0)).apply {
            add(mode, BorderLayout.WEST)
            add(query, BorderLayout.CENTER)
            add(buttonRow(search, cancel), BorderLayout.EAST)
        }, BorderLayout.NORTH)
        add(JBSplitter(true, 0.45f).apply {
            firstComponent = JBScrollPane(results)
            secondComponent = JPanel(BorderLayout(0, JBUI.scale(5))).apply {
                add(JPanel().apply {
                    layout = BoxLayout(this, BoxLayout.Y_AXIS)
                    add(sourceLabel)
                    add(buttonRow(openSource, openRelated))
                    add(relatedStatus)
                }, BorderLayout.NORTH)
                add(JBScrollPane(related), BorderLayout.CENTER)
            }
        }, BorderLayout.CENTER)
    }

    private fun buttonRow(vararg components: java.awt.Component) = JPanel(FlowLayout(FlowLayout.LEFT, JBUI.scale(4), 0))
        .apply { components.forEach(::add) }

    private fun updateControls() {
        val idle = background == null
        search.isEnabled = idle
        cancel.isVisible = !idle
        mode.isEnabled = idle
        results.isEnabled = idle
        related.isEnabled = idle
        openSource.isEnabled = idle && selection != null
        openRelated.isEnabled = idle && related.selectedValue != null
        chooseSession.isEnabled = idle
        val documentSelected = tabs.selectedInfo?.component == documentTree
        val promptControl = documentTree.promptControl
        val repositorySelected = tabs.selectedInfo?.component === repository
        question.isVisible = repositorySelected
        question.submit.isEnabled = repositorySelected && idle && selection != null
        documentTree.question.setSubmitLabel(promptControl?.label ?: "Ask agent")
        documentTree.question.submit.isEnabled = documentSelected && idle && currentOutline != null &&
            promptControl?.disabled == false
        openAnswer.isEnabled = matchingAnswer != null && request?.session == session
        sessionLabel.text = session?.name ?: "No session selected."
        publishRepositoryView()
    }

    private fun publishRepositoryView() {
        val scope = session?.url.orEmpty()
        val resultsSnapshot = resultsItems
        val relatedSnapshot = relatedItems
        val evidence = scope to JsonObject().apply {
            addProperty("panel", "explorer")
            add("results", repoContextViewRows("results", resultsSnapshot))
            add("related", repoContextViewRows("related", relatedSnapshot))
            addProperty("selection", selection != null)
            addProperty("session", session != null)
            addProperty("answer", matchingAnswer != null && request?.session == session)
        }
        if (repositoryEvidence == evidence) return
        repositoryEvidence = evidence
        repositoryWork?.cancel(false)
        repositoryWork = GenerationWork.executeOnPooledThread {
            val projection = runCatching { deriveGeneratedView(evidence.second) }
            GenerationWork.invokeLater {
                if (disposed || project.isDisposed || repositoryEvidence !== evidence) return@invokeLater
                projection.onSuccess { body ->
                    repositoryView.publish(scope, body)
                    repositoryView.node("question")?.get("text")?.asString?.let { question.label.text = it }
                    repositoryView.node("submit-question")?.get("text")?.asString?.let(question::setSubmitLabel)
                    reconcilingRows = true
                    try {
                        val resultsById = resultsSnapshot.associateBy { repoContextRowId("results", it) }
                        val relatedById = relatedSnapshot.associateBy { repoContextRowId("related", it) }
                        reconcileViewRows(results, resultsModel,
                            repositoryView.children("results").mapNotNull(resultsById::get)) { repoContextRowId("results", it) }
                        reconcileViewRows(related, relatedModel,
                            repositoryView.children("related").mapNotNull(relatedById::get)) { repoContextRowId("related", it) }
                    } finally {
                        reconcilingRows = false
                    }
                    openRelated.isEnabled = background == null && related.selectedValue != null
                }.onFailure { error ->
                    status.text = error.message ?: "The generated Explorer view is unavailable."
                }
            }
        }
    }

    private fun refreshReview(path: String? = null) {
        val file = session ?: return
        if (path != null) reviewedPath = path
        val requested = reviewedPath
        val revision = ++reviewRevision
        reviewWork?.cancel(false)
        reviewWork = GenerationWork.schedule({
            val outcome = runCatching {
                val repository = gitRoot(Path.of(file.path).parent)
                val command = listOf("git", "--literal-pathspecs", "diff", "--no-ext-diff", "--no-textconv", "--no-renames")
                val changes = run(command + listOf("--name-only", "-z", "HEAD", "--"), repository, trimOutput = false)
                val selected = requested?.takeIf { it in changes.split('\u0000') }
                val patch = selected?.let {
                    val diff = run(command + listOf("HEAD", "--", it), repository, trimOutput = false)
                    if (diff.length > 128_000) diff.take(128_000) + "\n…" else diff
                } ?: if (changes.isEmpty()) "No tracked changes." else null
                val body = deriveGeneratedView(JsonObject().apply {
                    addProperty("panel", "diff_review")
                    addProperty("session", true)
                    addProperty("changes", changes)
                    patch?.let { addProperty("preview", it) }
                })
                Triple(repository, selected, body)
            }
            GenerationWork.invokeLater {
                if (disposed || project.isDisposed || reviewRevision != revision || session != file) return@invokeLater
                outcome.onSuccess { (repository, selected, body) ->
                    reviewRoot = repository
                    reviewedPath = selected
                    diffReview.show(file.url, body)
                }.onFailure { error ->
                    status.text = error.message ?: "Could not read repository changes."
                }
            }
        }, 150, TimeUnit.MILLISECONDS)
    }

    private fun cancelTask() {
        taskRevision++
        background?.cancel(true)
        background = null
        submitting = false
    }

    private fun <T> runTask(loading: String, task: () -> T, submission: Boolean = false, success: (T) -> Unit) {
        if (background != null || disposed) return
        status.text = loading
        val revision = ++taskRevision
        submitting = submission
        background = GenerationWork.executeOnPooledThread {
            val outcome = runCatching(task)
            GenerationWork.invokeLater {
                if (disposed || project.isDisposed || taskRevision != revision) return@invokeLater
                background = null
                submitting = false
                outcome.fold(
                    { value -> runCatching { success(value) }.onFailure { status.text = it.message ?: "Explorer failed." } },
                    { error -> status.text = error.message ?: "Explorer failed." },
                )
                updateControls()
            }
        }
        updateControls()
    }

    private fun search() {
        if (background != null) return
        val text = query.text.trim()
        if (text.isEmpty() || text.length > 256) {
            status.text = "Enter a search between 1 and 256 characters."
            return
        }
        val selectedMode = mode.selectedItem as RepoContextMode
        val payload = JsonObject().apply {
            addProperty("mode", selectedMode.name.lowercase())
            addProperty("query", text)
        }.toString()
        if (!repositoryView.accepts("search", "submit", "search", payload)) return
        runTask("Searching…", {
            val repo = gitRoot(projectPath)
            val found = if (selectedMode == RepoContextMode.DOCS && RepoContextModel.isMarkdown(text)) {
                val file = checkedFile(repo, text)
                outline(repo, file, "24")
            } else {
                val filters = if (selectedMode == RepoContextMode.DOCS) listOf("--lang", "markdown", "--kind", "heading")
                    else emptyList()
                val json = tsift(repo, listOf("search", "--json", "--limit", "24", "--no-tagpath", "--path",
                    repo.toString()) + filters + listOf("--", text))
                val symbols = RepoContextModel.anchors(json, repo, selectedMode)
                if (symbols.isEmpty() && selectedMode == RepoContextMode.CODE) RepoContextModel.codeMatches(json, repo, text)
                else symbols
            }
            repo to found
        }) { (repo, found) ->
            val selected = results.selectedValue?.let { repoContextRowId("results", it) }
            if (root != repo || found.none { repoContextRowId("results", it) == selected }) clearSelection()
            root = repo
            resultsItems = found
            status.text = if (found.isEmpty()) "No results." else "${found.size} results."
        }
    }

    private fun select(anchor: RepoContextLocation) {
        val repo = root ?: return
        runTask("Reading source…", {
            val file = checkedFile(repo, anchor.path.toString())
            val virtual = virtualFile(file)
            val before = fingerprint(file, virtual)
            val (current, links) = if (anchor.kind == "heading") {
                val heading = outline(repo, file, "100").firstOrNull { it.name == anchor.name && it.line == anchor.line }
                    ?: error("The heading changed. Search again.")
                heading to emptyList()
            } else if (anchor.kind == "source match") {
                anchor to emptyList()
            } else {
                val info = tsift(repo, listOf("explain", "--json", "--no-tagpath", "--limit", "6", "--path",
                    repo.toString(), "--", anchor.name))
                val symbol = RepoContextModel.definitions(info, repo).firstOrNull {
                    it.path == anchor.path && it.name == anchor.name && it.kind == anchor.kind && it.line == anchor.line
                } ?: error("The symbol changed. Search again.")
                symbol to RepoContextModel.callSites(info, repo, symbol)
            }
            check(current.endLine <= before.lines && fingerprint(file, virtual) == before) {
                "The source changed while loading. Search again."
            }
            SourceSelection(current, virtual, before, links)
        }) { selected ->
            selection = selected
            sourceLabel.text = "${selected.anchor.path}:${selected.anchor.line}–${selected.anchor.endLine}"
            relatedItems = selected.related
            status.text = if (selected.related.isEmpty()) "Source selected." else "${selected.related.size} related locations."
            if (selected.anchor.kind == "heading") loadMarkdownLinks(repo, selected)
        }
    }

    private fun clearSelection() {
        relatedWork?.cancel(true)
        relatedWork = null
        selection = null
        relatedStatus.isVisible = false
        relatedItems = emptyList()
        sourceLabel.text = "Select a search result."
    }

    private fun loadMarkdownLinks(repo: Path, selected: SourceSelection) {
        relatedStatus.text = "Finding related locations…"
        relatedStatus.toolTipText = null
        relatedStatus.isVisible = true
        relatedWork = GenerationWork.executeOnPooledThread {
            streamRepoContextLinks(
                { outgoingLinks(repo, selected.source, selected.anchor) },
                { backlinks(repo, selected.source) },
            ) { locations, error, done ->
                publishRelated(selected, locations, error, done)
            }
        }
    }

    private fun publishRelated(
        selected: SourceSelection,
        locations: List<RepoContextLocation>,
        error: Throwable?,
        done: Boolean,
    ) {
        GenerationWork.invokeLater {
            if (disposed || project.isDisposed || selection !== selected) return@invokeLater
            relatedItems = (relatedItems + locations).distinctBy { repoContextRowId("related", it) }.take(20)
            if (done) {
                relatedWork = null
                relatedStatus.isVisible = error != null
                relatedStatus.text = "Some related locations are unavailable."
                relatedStatus.toolTipText = error?.message
            }
            updateControls()
        }
    }

    private fun open(location: RepoContextLocation) {
        val repo = root ?: return
        runTask("Opening source…", { virtualFile(checkedFile(repo, location.path.toString())) }) { file ->
            val doc = FileDocumentManager.getInstance().getDocument(file) ?: error("The file cannot be opened.")
            check(location.line <= doc.lineCount) { "The source location changed. Search again." }
            OpenFileDescriptor(project, file, location.line - 1, 0).navigate(true)
            status.text = "Opened ${location.path}:${location.line}."
        }
    }

    /**
     * A session document that is not open has no loaded Document, and the chooser filter runs on
     * the EDT, where reading the file is not allowed. The filter therefore hides only Markdown
     * files already known not to be session documents; the chosen file is read and classified off
     * the EDT before it becomes the session, and a rejection is reported instead of ignored.
     */
    private fun chooseSession(then: (VirtualFile) -> Unit = {}) {
        val descriptor = FileChooserDescriptor(true, false, false, false, false, false).apply {
            title = "Choose an Agent Doc Session"
            withFileFilter { it.isDirectory || AgentDocSessionFiles.mayBeSessionDocument(it) }
        }
        val file = FileChooser.chooseFile(descriptor, project, session) ?: return
        status.text = "Checking ${file.name}…"
        AgentDocSessionFiles.classifyOffEdt(file) { isSession ->
            if (disposed || project.isDisposed) return@classifyOffEdt
            if (!isSession) {
                status.text = "${file.name} is not an Agent Doc session document."
                return@classifyOffEdt
            }
            status.text = ""
            pinnedSession = true
            setSession(file)
            then(file)
        }
    }

    private fun setSession(file: VirtualFile) {
        if (session == file) return
        session = file
        request = null
        matchingAnswer = null
        answer.text = ""
        repositoryView.invalidate()
        reviewedPath = null
        reviewRevision++
        reviewWork?.cancel(false)
        reviewRoot = null
        diffReview.reset()
        if (tabs.selectedInfo?.component === diffReview) refreshReview()
        caretSync.clear()
        documentTree.clear("Reading the session document…")
        refreshOutline()
    }

    private fun canFollowCaret(): Boolean =
        documentTree.followEditorCaret.isSelected && !disposed && !submitting &&
            tabs.selectedInfo?.component === documentTree && !documentTree.isEditingPrompt

    fun showFromExplorerAction(editor: Editor?, show: (Runnable) -> Unit) {
        caretSync.showFromExplorerAction(show) { followOpeningEditor(editor) }
    }

    private fun followOpeningEditor(editor: Editor?) {
        if (!canFollowCaret() || editor == null || editor.isDisposed || editor.project !== project) return
        val file = FileDocumentManager.getInstance().getFile(editor.document) ?: return
        if (!pinnedSession && file != session && AgentDocSessionFiles.isSessionDocument(file)) setSession(file)
        if (file == session) caretSync.openAtCaret(editor)
    }

    private fun refreshOutline(document: Document? = session?.let(::readDocument)) {
        outlineWork?.cancel(false)
        val revision = ++outlineRevision
        val file = session
        if (file == null || document == null) {
            currentOutline = null
            caretSync.clear()
            documentTree.clear("Choose an Agent Doc session.")
            updateControls()
            return
        }
        if (!outlineRefreshAdmitsDeriveUtil(document.textLength, outlineDeriveInFlight.get())) {
            if (document.textLength >= LARGE_EDITOR_VIEW_CHARS) {
                currentOutline = null
                caretSync.clear()
                documentTree.clear("This session is too large for a live outline.")
                updateControls()
            }
            return
        }
        currentOutline = null
        val snapshot = document.immutableCharSequence
        val stamp = document.modificationStamp
        outlineWork = GenerationWork.schedule({
            if (!outlineDeriveInFlight.compareAndSet(false, true)) return@schedule
            try {
                val projection = runCatching {
                    documentPrompts.outline(snapshot.toString(), file.path, projectPath.toString())
                }
                GenerationWork.invokeLater {
                    if (disposed || project.isDisposed || outlineRevision != revision ||
                        session != file || document.modificationStamp != stamp) return@invokeLater
                    projection.onSuccess { outline ->
                        currentOutline = CurrentOutline(file, stamp, outline)
                        outline.view?.let { view ->
                            tabs.tabs[0].setText(view.documentTab)
                            tabs.tabs[1].setText(view.repositoryTab)
                        }
                        documentTree.show(outline, file.url)
                        caretSync.show(document, stamp, outline)
                    }.onFailure { error ->
                        caretSync.clear()
                        documentTree.clear(error.message ?: "Could not read this session document.")
                    }
                    updateControls()
                }
            } finally {
                outlineDeriveInFlight.set(false)
            }
        }, 125, TimeUnit.MILLISECONDS)
        updateControls()
    }

    private fun openDocumentTarget(target: DocumentPromptTarget) {
        val projection = currentOutline ?: return
        val document = readDocument(projection.session) ?: return
        if (document.modificationStamp != projection.stamp) return
        caretSync.openFromTree(target.line) {
            OpenFileDescriptor(project, projection.session, target.line - 1, 0).navigate(true)
        }
    }

    private fun openLinkedDocument(path: String) {
        val outline = currentOutline ?: return
        if (path !in outline.outline.links || readDocument(outline.session)?.modificationStamp != outline.stamp) return
        val file = LocalFileSystem.getInstance().findFileByNioFile(projectPath.resolve(path)) ?: return
        OpenFileDescriptor(project, file).navigate(true)
        // A linked document that was not open has no loaded Document yet. Classify it off the
        // EDT, then switch only if the operator has not moved to another session meanwhile.
        AgentDocSessionFiles.classifyOffEdt(file) { isSession ->
            if (isSession && !disposed && !project.isDisposed && session == outline.session) setSession(file)
        }
    }

    private fun attachPromptImage(image: Image): String? {
        val file = session
        if (file == null || !file.isInLocalFileSystem) {
            status.text = "Choose a local Agent Doc session before pasting an image."
            return null
        }
        return runCatching { saveExplorerPromptImage(projectPath, Path.of(file.path), image) }
            .onFailure { status.text = it.message ?: "Could not attach the clipboard image." }
            .getOrNull()
    }

    private fun questionText(draft: String): String? {
        if (background != null || disposed) return null
        val text = draft.trim()
        if (text.isEmpty() || text.length > 1_500) {
            status.text = "Enter a prompt between 1 and 1500 characters."
            return null
        }
        return text
    }

    private fun submitDocumentQuestion() {
        val composer = documentTree.question
        val target = documentTree.selection ?: return
        val projection = currentOutline ?: return
        val file = projection.session
        val document = readDocument(file) ?: return
        val snapshot = ReadAction.compute<CharSequence?, RuntimeException> {
            if (document.modificationStamp == projection.stamp) document.immutableCharSequence else null
        }
        if (snapshot == null) {
            status.text = "The session changed. Select the target and try again."
            refreshOutline(document)
            return
        }
        if (documentTree.promptRevisionNeedsReload) {
            documentTree.reloadPromptRevision()
            return
        }
        val draft = composer.editor.text
        questionText(draft) ?: return
        val previousDraft = documentTree.promptRevisionBase
        val submitted = SubmittedQuestion(
            if (previousDraft == null) UUID.randomUUID().toString().replace("-", "")
            else target.task?.requestId ?: return,
            file,
            if (previousDraft == null) target.action != DocumentPromptAction.EXCHANGE
            else target.selectionKey?.startsWith("queue:") == true,
        )
        runTask("Preparing the prompt…", {
            if (previousDraft == null) {
                documentPrompts.edit(snapshot.toString(), projection.outline.revision, target.id, draft, submitted.id)
            } else {
                documentPrompts.revise(
                    snapshot.toString(), file.path, projection.outline.revision,
                    target.id, submitted.id, previousDraft, draft,
                )
            }
        }, submission = true) { edit ->
            check(session == file && documentTree.selection?.id == target.id) {
                "The prompt target changed. Select it and try again."
            }
            check(edit.action == target.action) { "The prompt action changed. Select it and try again." }
            val applied = if (previousDraft == null) null else
                checkNotNull(edit.appliedDraft) { "The prompt edit did not return its new text." }
            WriteCommandAction.runWriteCommandAction(project, Runnable { edit.applyTo(document, projection.stamp) })
            if (applied == null) composer.clearSubmittedDraft(draft) else {
                documentTree.acceptPromptRevision(draft, applied)
                refreshOutline(document)
            }
            sendQuestion(submitted)
            if (applied != null) status.text = "Updated the running prompt."
        }
    }

    private fun submitSourceQuestion() {
        val draft = question.editor.text
        val text = questionText(draft) ?: return
        val selected = selection ?: return
        val repo = root ?: return
        if (!repositoryView.accepts("submit-question", "submit", "ask", text)) return
        val current = session
        if (current != null) {
            submitSourceQuestion(draft, text, selected, repo, current)
            return
        }
        chooseSession { chosen ->
            if (selection === selected && root == repo && question.editor.text == draft) {
                submitSourceQuestion(draft, text, selected, repo, chosen)
            }
        }
    }

    private fun submitSourceQuestion(
        draft: String,
        text: String,
        selected: SourceSelection,
        repo: Path,
        selectedSession: VirtualFile,
    ) {
        runTask("Checking the selected revision…", {
            check(checkedFile(repo, selectedSession.path).toString() == selectedSession.path) {
                "The session is outside this repository."
            }
            val file = checkedFile(repo, selected.anchor.path.toString())
            check(fingerprint(file, selected.source) == selected.fingerprint) {
                "The selected source changed. Search again before asking."
            }
        }, submission = true) {
            check(!isUnsaved(selected.source)) { "Save the source and search again before asking." }
            val doc = readDocument(selectedSession) ?: error("The session cannot be opened.")
            check(AgentDocSessionFiles.isSessionDocument(selectedSession)) {
                "Choose an Agent Doc session in this repository."
            }
            val snapshot = doc.text
            val exchange = exchange(snapshot) ?: error("The session does not have one native exchange component.")
            val submitted = SubmittedQuestion(UUID.randomUUID().toString().replace("-", ""), selectedSession)
            val prompt = RepoContextModel.question(selected.anchor, selected.fingerprint.hash, text, submitted.id)
            WriteCommandAction.runWriteCommandAction(project, Runnable {
                check(doc.text == snapshot) { "The session changed. Try again." }
                doc.insertString(exchange.closeStart, RepoContextModel.insertion(snapshot, exchange, prompt))
            })
            question.clearSubmittedDraft(draft)
            sendQuestion(submitted)
        }
    }

    private fun sendQuestion(submitted: SubmittedQuestion) {
        request = submitted
        matchingAnswer = null
        answer.text = if (submitted.queued) "Waiting for the queue to run this prompt." else "Waiting for the matching response."
        status.text = if (submitted.queued) "Prompt added to the queue." else "Prompt added to ${submitted.session.name}."
        SubmitAction().submit(project, submitted.session)
    }

    private fun refreshAnswer(doc: Document, submitted: SubmittedQuestion) {
        val snapshot = doc.text
        val revision = doc.modificationStamp
        answerWork?.cancel(false)
        answerWork = GenerationWork.executeOnPooledThread {
            val response = exchange(snapshot)?.let {
                RepoContextModel.answer(snapshot, it, submitted.id)
                    ?: if (submitted.queued) documentPrompts.workerAnswer(snapshot, submitted.id) else null
            }
            GenerationWork.invokeLater {
                if (disposed || project.isDisposed || request != submitted || doc.modificationStamp != revision) {
                    return@invokeLater
                }
                matchingAnswer = response?.let { CurrentAnswer(it, revision) }
                answer.text = response?.text ?: "Waiting for the matching response in ${submitted.session.name}."
                answer.caretPosition = 0
                updateControls()
            }
        }
    }

    private fun exchange(snapshot: String): AgentDocComponentOutline.ComponentSpan? =
        NativePatching.componentSpansOrNull(snapshot)?.singleOrNull { it.name == "exchange" }

    private fun outline(repo: Path, file: Path, limit: String): List<RepoContextLocation> =
        RepoContextModel.anchors(tsift(repo, listOf("markdown-ast", "--json", "--max-items", limit, "--path",
            repo.toString(), "--", file.toString())), repo, RepoContextMode.DOCS, file)

    private fun outgoingLinks(repo: Path, file: VirtualFile, heading: RepoContextLocation): List<RepoContextLocation> =
        resolvedLinks(file).mapNotNull { (line, target) ->
            val path = RepoContextModel.pathInRepo(repo, target.path)
            if (path == null || line !in heading.line..heading.endLine) null
            else RepoContextLocation(repo.relativize(path), 1, 1, "Links to ${repo.relativize(path)}", "Link")
        }

    private fun backlinks(repo: Path, file: VirtualFile): List<RepoContextLocation> {
        val source = checkedFile(repo, file.path)
        val candidates = tsift(repo, listOf("search", "--json", "--exact", "--lang", "markdown", "--no-tagpath",
            "--limit", "8", "--path", repo.toString(), "--", source.fileName.toString()))
        return RepoContextModel.markdownFiles(candidates, repo).mapNotNull { candidate ->
            if (candidate == source) return@mapNotNull null
            val referrer = LocalFileSystem.getInstance().findFileByNioFile(candidate) ?: return@mapNotNull null
            val line = resolvedLinks(referrer).firstOrNull { (_, target) -> target == file }?.first ?: return@mapNotNull null
            val path = repo.relativize(candidate)
            RepoContextLocation(path, line, line, "Links from $path", "Backlink")
        }
    }

    private fun resolvedLinks(file: VirtualFile): List<Pair<Int, VirtualFile>> = ReadAction.compute<List<Pair<Int, VirtualFile>>, RuntimeException> {
        val psi = PsiManager.getInstance(project).findFile(file) ?: return@compute emptyList()
        val document = FileDocumentManager.getInstance().getDocument(file) ?: return@compute emptyList()
        val links = mutableSetOf<Pair<Int, VirtualFile>>()
        if (psi.language.id.equals("Markdown", ignoreCase = true)) {
            psi.accept(object : PsiRecursiveElementWalkingVisitor() {
                override fun visitElement(element: PsiElement) {
                    for (reference in element.references) {
                        val target = reference.resolve()?.containingFile?.virtualFile ?: continue
                        if (target != file) {
                            val offset = element.textRange.startOffset + reference.rangeInElement.startOffset
                            links += (document.getLineNumber(offset) + 1) to target
                        }
                    }
                    super.visitElement(element)
                }
            })
        }
        links.toList()
    }

    override fun dispose() {
        disposed = true
        background?.cancel(true)
        relatedWork?.cancel(true)
        answerWork?.cancel(false)
        outlineWork?.cancel(false)
        repositoryWork?.cancel(false)
        reviewWork?.cancel(false)
    }

    companion object {
        private const val MAX_SOURCE = 4 * 1024 * 1024
        private const val TSIFT_TIMEOUT_MS = 45_000L

        private fun virtualFile(path: Path): VirtualFile =
            LocalFileSystem.getInstance().refreshAndFindFileByNioFile(path) ?: error("The source file is unavailable.")

        private fun readDocument(file: VirtualFile): Document? = ReadAction.compute<Document?, RuntimeException> {
            FileDocumentManager.getInstance().getDocument(file)
        }

        private fun isUnsaved(file: VirtualFile): Boolean = ReadAction.compute<Boolean, RuntimeException> {
            val manager = FileDocumentManager.getInstance()
            manager.getCachedDocument(file)?.let(manager::isDocumentUnsaved) == true
        }

        private fun fingerprint(path: Path, file: VirtualFile): SourceFingerprint {
            check(!isUnsaved(file)) { "Save the source file before selecting its context." }
            val bytes = Files.newInputStream(path).use { it.readNBytes(MAX_SOURCE + 1) }
            check(bytes.size <= MAX_SOURCE) { "The selected source exceeds 4 MiB." }
            val hash = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
            return SourceFingerprint(hash, bytes.count { it == '\n'.code.toByte() } + 1)
        }

        private fun gitRoot(dir: Path): Path =
            Path.of(run(listOf("git", "rev-parse", "--show-toplevel"), dir)).toRealPath()

        private fun checkedFile(root: Path, path: String): Path {
            val candidate = RepoContextModel.pathInRepo(root, path)?.toRealPath()
                ?: error("The source is outside this repository.")
            check(candidate.startsWith(root) && Files.isRegularFile(candidate) && gitRoot(candidate.parent) == root) {
                "The source is outside this repository."
            }
            return candidate
        }

        private fun tsift(root: Path, args: List<String>): JsonObject {
            val home = Path.of(System.getProperty("user.home"))
            val candidates = System.getenv("PATH").orEmpty().split(File.pathSeparator)
                .filter { it.isNotBlank() }.map { File(it, "tsift") } +
                listOf(".cargo/bin", ".local/bin", "bin").map { home.resolve(it).resolve("tsift").toFile() }
            val binary = candidates.firstOrNull { it.isFile && it.canExecute() }
                ?: error("tsift is not available on the IDE host.")
            return RepoContextModel.decode(run(listOf(binary.path) + args, root, TSIFT_TIMEOUT_MS))
        }

        // These read-only, operator-triggered queries are bounded one-shot CLI observations.
        // The editor, change listener, and normal SubmitAction own the live document lifecycle.
        private fun run(command: List<String>, root: Path, timeoutMs: Long = 10_000, trimOutput: Boolean = true): String {
            val result = SyncLayoutAction.runCommandWithTimeout(command, root.toString(),
                timeoutMs = timeoutMs, captureStderrSeparately = true, trimOutput = trimOutput)
            check(result.exitCode == 0) {
                if (result.timedOut) "${command.first()} timed out." else
                    result.errorOutput.take(240).ifBlank { "${command.first()} failed (${result.exitCode})." }
            }
            return result.output
        }
    }
}
