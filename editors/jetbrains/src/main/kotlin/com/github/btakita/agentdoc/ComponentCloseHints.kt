package com.github.btakita.agentdoc

import com.intellij.codeInsight.hints.presentation.PresentationFactory
import com.intellij.codeInsight.hints.presentation.PresentationRenderer
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.editor.Inlay

/** Renders native opening-tag labels without changing the document or its highlighters. */
internal object ComponentCloseHints {
    private val key = GenerationKeys.create<Map<Inlay<PresentationRenderer>, String>>("agent-doc.visual.component-close-hints")

    fun refresh(editor: Editor, tokens: List<NativePatching.VisualToken>) {
        val desired = HashMap<Int, String>()
        for (token in tokens) {
            if (token.kind != "component_close" || token.end <= token.start || token.end > editor.document.textLength) continue
            token.openingContext?.let { desired[token.end] = it }
        }

        val retained = HashMap<Inlay<PresentationRenderer>, String>()
        for ((inlay, label) in editor.getUserData(key).orEmpty()) {
            if (inlay.isValid && desired[inlay.offset] == label) {
                desired.remove(inlay.offset)
                retained[inlay] = label
            } else if (inlay.isValid) {
                inlay.dispose()
            }
        }
        if (desired.isNotEmpty()) {
            // Both the renderer and its presentation are platform objects, so
            // they do not retain a retired plugin implementation generation.
            val factory = PresentationFactory(editor)
            for ((offset, label) in desired) {
                val renderer = PresentationRenderer(factory.smallTextWithoutBackground("  $label"))
                val inlay = editor.inlayModel.addInlineElement(offset, true, renderer) ?: continue
                retained[inlay] = label
            }
        }
        editor.putUserData(key, retained.takeIf { it.isNotEmpty() })
    }

    fun clear(editor: Editor) {
        val tracked = editor.getUserData(key).orEmpty()
        editor.putUserData(key, null)
        for (inlay in tracked.keys) {
            if (inlay.isValid) inlay.dispose()
        }
    }
}
