package com.github.btakita.agentdoc

import com.intellij.openapi.actionSystem.CustomShortcutSet
import com.intellij.openapi.actionSystem.KeyboardShortcut
import com.intellij.openapi.project.DumbAwareAction
import com.intellij.openapi.util.SystemInfo
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTextArea
import com.intellij.util.ui.JBUI
import java.awt.BorderLayout
import java.awt.Image
import java.awt.Toolkit
import java.awt.datatransfer.DataFlavor
import java.awt.event.InputEvent
import java.awt.event.InputMethodEvent
import java.awt.event.InputMethodListener
import java.awt.event.KeyEvent
import java.awt.image.BufferedImage
import java.nio.file.Files
import java.nio.file.Path
import javax.imageio.ImageIO
import javax.swing.AbstractAction
import javax.swing.ImageIcon
import javax.swing.JButton
import javax.swing.JPanel
import javax.swing.KeyStroke
import javax.swing.ScrollPaneConstants

internal class RepoContextQuestionComposer(
    attachImage: ((Image) -> String?)? = null,
    clipboardImage: () -> Image? = {
        runCatching { Toolkit.getDefaultToolkit().systemClipboard.getData(DataFlavor.imageFlavor) as? Image }
            .getOrNull()
    },
    private val submitBelow: Boolean = true,
    onSubmit: () -> Unit,
) : JPanel(BorderLayout(JBUI.scale(5), JBUI.scale(2))) {
    private var composing = false
    val editor = object : JBTextArea(3, 20) {
        override fun paste() {
            val image = if (isEnabled && isEditable && attachImage != null) clipboardImage() else null
            if (image == null) super.paste()
            else attachImage?.invoke(image)?.let(::replaceSelection)
        }
    }.apply {
        lineWrap = true
        wrapStyleWord = true
        margin = JBUI.insets(4, 6)
        emptyText.text = "Draft a prompt."
    }
    val label = JBLabel("Prompt").apply { labelFor = editor }
    val submit = JButton("Ask about selection").apply {
        isEnabled = false
        addActionListener { if (!composing) onSubmit() }
    }
    private var submitLabel = submit.text

    init {
        editor.addInputMethodListener(object : InputMethodListener {
            override fun inputMethodTextChanged(event: InputMethodEvent) {
                val text = event.text
                composing = text != null && event.committedCharacterCount < text.endIndex - text.beginIndex
            }

            override fun caretPositionChanged(event: InputMethodEvent) = Unit
        })
        add(label, BorderLayout.NORTH)
        add(JBScrollPane(editor).apply {
            horizontalScrollBarPolicy = ScrollPaneConstants.HORIZONTAL_SCROLLBAR_NEVER
        }, BorderLayout.CENTER)
        add(submit, if (submitBelow) BorderLayout.SOUTH else BorderLayout.EAST)

        val shortcuts = buildList {
            add(KeyStroke.getKeyStroke(KeyEvent.VK_ENTER, InputEvent.CTRL_DOWN_MASK))
            if (SystemInfo.isMac) add(KeyStroke.getKeyStroke(KeyEvent.VK_ENTER, InputEvent.META_DOWN_MASK))
        }
        for (shortcut in shortcuts) editor.getInputMap(WHEN_FOCUSED).put(shortcut, "agentDoc.submitPrompt")
        editor.actionMap.put("agentDoc.submitPrompt", object : AbstractAction() {
            override fun actionPerformed(event: java.awt.event.ActionEvent) = submit.doClick(0)
        })
        // The IDE's keymap can intercept Ctrl+Enter before a Swing text area's input map.
        DumbAwareAction.create { submit.doClick(0) }
            .registerCustomShortcutSet(CustomShortcutSet(*shortcuts.map { KeyboardShortcut(it, null) }.toTypedArray()), editor)
    }

    fun setSubmitLabel(text: String) {
        if (submitLabel == text) return
        submitLabel = text
        submit.accessibleContext.accessibleName = text
        updateSubmitWrap()
    }

    override fun doLayout() {
        updateSubmitWrap()
        super.doLayout()
    }

    private fun updateSubmitWrap() {
        val available = width - submit.insets.left - submit.insets.right
        val text = if (submitBelow && available > 0 && submit.getFontMetrics(submit.font).stringWidth(submitLabel) > available) {
            val escaped = submitLabel.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
            "<html><div style='width:${available}px;text-align:center'>${escaped}</div></html>"
        } else {
            submitLabel
        }
        if (submit.text != text) submit.text = text
    }

    fun clearSubmittedDraft(draft: String) {
        if (!composing && editor.text == draft) editor.text = ""
    }
}

/** Store the image locally and link to it from the session's normal Markdown prompt. */
internal fun saveExplorerPromptImage(projectRoot: Path, session: Path, image: Image): String {
    val root = projectRoot.toRealPath()
    val document = session.toRealPath()
    require(document.startsWith(root)) { "The session is outside this project." }
    val runtimeDirectory = Files.createDirectories(root.resolve(".agent-doc")).toRealPath()
    require(runtimeDirectory.startsWith(root)) { "The image attachment directory is outside this project." }
    val attachmentDirectory = Files.createDirectories(runtimeDirectory.resolve("explorer-attachments")).toRealPath()
    require(attachmentDirectory.startsWith(root)) { "The image attachment directory is outside this project." }

    val icon = ImageIcon(image)
    val width = icon.iconWidth
    val height = icon.iconHeight
    require(width > 0 && height > 0 && width.toLong() * height <= 16_000_000) {
        "The clipboard image is invalid or too large."
    }
    val buffered = if (image is BufferedImage) image else BufferedImage(width, height, BufferedImage.TYPE_INT_ARGB).also {
        val graphics = it.createGraphics()
        try {
            graphics.drawImage(icon.image, 0, 0, null)
        } finally {
            graphics.dispose()
        }
    }
    val attachment = Files.createTempFile(attachmentDirectory, "prompt-", ".png")
    try {
        check(ImageIO.write(buffered, "png", attachment.toFile())) { "Could not encode the clipboard image." }
    } catch (error: Exception) {
        Files.deleteIfExists(attachment)
        throw error
    }
    val relative = document.parent.relativize(attachment).joinToString("/")
    return "![Pasted image](${relative})"
}
