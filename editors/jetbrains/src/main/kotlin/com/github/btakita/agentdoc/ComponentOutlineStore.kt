package com.github.btakita.agentdoc

import com.github.btakita.agentdoc.AgentDocComponentOutline.ComponentItem
import com.github.btakita.agentdoc.AgentDocComponentOutline.ComponentSpan
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.RangeMarker
import com.intellij.openapi.project.Project
import com.intellij.util.containers.CollectionFactory

/**
 * Per-project cache of native component boundaries for open session documents (GH #19).
 *
 * The native parse runs on [VisualHighlighterManager]'s debounced background refresh, never in a
 * folding/line-marker/structure callback: those run inside read actions (some on the EDT), and a
 * native call queued behind CRDT work would block typing (`editors/PLUGIN-SPEC.md` §9.11). Each
 * span is kept as two [RangeMarker]s, so between refreshes the boundaries track edits exactly and
 * every callback reads current offsets from memory.
 *
 * Owned by the generation's [VisualHighlighterManager]; documents are weak keys, and [clear]
 * releases every marker on project disposal/plugin unload.
 */
class ComponentOutlineStore {
    /** One component plus the items already counted off the EDT. */
    data class Prepared(val span: ComponentSpan, val items: List<ComponentItem>)

    /**
     * [prepared] plus whether its item lists were counted at the document's current stamp. The
     * spans always track edits through their markers; the item labels, kinds, and offsets are
     * exact only when [itemsCurrent] is true.
     */
    class Current(val prepared: List<Prepared>, val itemsCurrent: Boolean)

    private class Entry(
        val name: String,
        val attrs: Map<String, String>,
        val open: RangeMarker,
        val close: RangeMarker,
    )

    /**
     * Item lists parallel to [Outline.entries], counted from the text at [stamp]. Offsets are
     * relative to each entry's open marker, so they move with the component. Replaced as a whole,
     * never mutated, so a reader sees one consistent generation.
     */
    private class Items(val stamp: Long, val lists: List<List<ComponentItem>>)

    /** Outline resolved at one document stamp: the line-marker pass asks once per leaf. */
    private class Resolved(val stamp: Long, val items: Items, val prepared: List<Prepared>)

    private class Outline(val entries: List<Entry>, items: Items) {
        @Volatile var items: Items = items
        @Volatile var resolved: Resolved? = null
    }

    private val entries = CollectionFactory.createConcurrentWeakMap<Document, Outline>()

    /**
     * Current component spans of [document], or empty when it is not a session document or no
     * native outline has been installed yet. Caller holds read access. Markers invalidated by an
     * edit that removed a marker are dropped until the next refresh replaces them.
     */
    fun spans(document: Document): List<ComponentSpan> = prepared(document).map { it.span }

    /**
     * Spans plus the item lists counted on the background refresh. Folding and tooltips read this
     * instead of scanning a component body on the EDT; they use only the item counts. The lists
     * can be one edit old (see [current]).
     */
    fun prepared(document: Document): List<Prepared> = resolve(document)?.prepared.orEmpty()

    /**
     * [prepared] plus whether the item lists were counted at the document's current stamp. The
     * structure view needs exact labels and offsets: it uses the stored lists only when they are
     * current and otherwise scans the live text.
     */
    fun current(document: Document): Current {
        val resolved = resolve(document) ?: return Current(emptyList(), itemsCurrent = false)
        return Current(resolved.prepared, itemsCurrent = resolved.items.stamp == resolved.stamp)
    }

    private fun resolve(document: Document): Resolved? {
        val outline = entries[document] ?: return null
        val stamp = document.modificationStamp
        val items = outline.items
        outline.resolved?.let { if (it.stamp == stamp && it.items === items) return it }
        val chars = document.charsSequence
        val prepared = outline.entries.mapIndexedNotNull { index, entry ->
            val span = spanOf(entry, chars) ?: return@mapIndexedNotNull null
            Prepared(span, absoluteItems(items.lists.getOrElse(index) { emptyList() }, span))
        }
        return Resolved(stamp, items, prepared).also { outline.resolved = it }
    }

    /**
     * Install a fresh native outline for [document] (EDT, document at the parsed stamp). Returns
     * true when the visible structure changed, i.e. folding/markers need a daemon restart; an
     * outline that matches what the markers already track is a no-op. [items] is parallel to
     * [spans]. When the spans match, the new item lists are always stored, but this returns true
     * only when a component's item count changed: fold placeholders and gutter tooltips show
     * counts, and a stale fold placeholder is the only daemon-built output an item change can
     * leave behind. A relabel, a kind change, or an offset move with the same count returns false,
     * because the restart would re-highlight the whole file on every typing pause inside a heading
     * or list row (`#keepidesnappy`) without changing anything the daemon draws. Tooltips read
     * [prepared] on hover, so they see the stored lists without a restart. Nothing orders this
     * install before the structure view's own PSI-listener rebuild: that rebuild can run first, and
     * this refresh can be late or retried. The structure view therefore reads [current] and scans
     * the live text whenever the stored lists were counted at an older stamp. The lists stored here
     * are stamped with the document's stamp at install, which is the parsed stamp (the caller
     * checks it), or left at an unknown stamp when [items] is null. Stored offsets follow the
     * component's open marker.
     */
    fun install(
        document: Document,
        spans: List<ComponentSpan>,
        items: List<List<ComponentItem>>? = null,
    ): Boolean {
        val current = prepared(document)
        if (spans == current.map { it.span } && (spans.isNotEmpty() || entries.containsKey(document))) {
            var itemCountChanged = false
            if (items != null) {
                val outline = entries[document]
                if (outline != null) {
                    val chars = document.charsSequence
                    val old = outline.items
                    var index = 0
                    val lists = outline.entries.mapIndexed { entryIndex, entry ->
                        val previous = old.lists.getOrElse(entryIndex) { emptyList() }
                        // An invalid entry is not in [spans] and never shown; keep its old list.
                        val span = spanOf(entry, chars) ?: return@mapIndexed previous
                        val next = items.getOrElse(index++) { emptyList() }
                        if (previous.size != next.size) itemCountChanged = true
                        relativeItems(next, span)
                    }
                    outline.items = Items(document.modificationStamp, lists)
                    outline.resolved = null
                }
            }
            return itemCountChanged
        }
        val previous = entries[document]?.entries
        val replacement = spans.map { span ->
            Entry(
                span.name,
                span.attrs,
                document.createRangeMarker(span.openStart, span.openEnd),
                document.createRangeMarker(span.closeStart, span.closeEnd),
            )
        }
        val replacementItems = Items(
            if (items != null) document.modificationStamp else UNKNOWN_STAMP,
            spans.mapIndexed { index, span -> relativeItems(items?.getOrElse(index) { emptyList() } ?: emptyList(), span) },
        )
        if (replacement.isEmpty()) {
            entries.remove(document)
        } else {
            entries[document] = Outline(replacement, replacementItems)
        }
        previous?.forEach { dispose(it) }
        return previous != null || replacement.isNotEmpty()
    }

    private fun relativeItems(items: List<ComponentItem>, span: ComponentSpan): List<ComponentItem> =
        items.map { it.copy(offset = it.offset - span.openStart) }

    private fun absoluteItems(items: List<ComponentItem>, span: ComponentSpan): List<ComponentItem> =
        items.map { it.copy(offset = (span.openStart + it.offset).coerceIn(span.openStart, span.closeEnd)) }

    private fun spanOf(entry: Entry, chars: CharSequence): ComponentSpan? {
        if (!entry.open.isValid || !entry.close.isValid) return null
        val span = ComponentSpan(
            entry.name,
            entry.attrs,
            entry.open.startOffset,
            entry.open.endOffset,
            entry.close.startOffset,
            entry.close.endOffset,
        )
        return span.takeIf {
            it.openStart < it.openEnd && it.openEnd <= it.closeStart && it.closeStart < it.closeEnd &&
                it.closeEnd <= chars.length && chars.startsWith("<!--", it.openStart)
        }
    }

    /** Forget [document]: it stopped being a session document. Returns true when it had spans. */
    fun remove(document: Document): Boolean {
        val previous = entries.remove(document)?.entries ?: return false
        previous.forEach { dispose(it) }
        return true
    }

    fun clear() {
        val all = entries.values.toList()
        entries.clear()
        all.forEach { outline -> outline.entries.forEach { dispose(it) } }
    }

    private fun dispose(entry: Entry) {
        entry.open.dispose()
        entry.close.dispose()
    }

    companion object {
        /** No real document has this stamp: item lists stored without a parsed stamp. */
        private const val UNKNOWN_STAMP = Long.MIN_VALUE

        /** Spans for [document] in [project]'s live generation; empty when none is attached. */
        fun spansFor(project: Project, document: Document): List<ComponentSpan> =
            VisualHighlighterManager.peek(project)?.componentOutlines?.spans(document).orEmpty()

        fun preparedFor(project: Project, document: Document): List<Prepared> =
            VisualHighlighterManager.peek(project)?.componentOutlines?.prepared(document).orEmpty()

        fun currentFor(project: Project, document: Document): Current =
            VisualHighlighterManager.peek(project)?.componentOutlines?.current(document)
                ?: Current(emptyList(), itemsCurrent = false)
    }
}
