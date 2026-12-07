package com.github.btakita.agentdoc

import java.util.concurrent.atomic.AtomicLong

internal data class PreparedReplicaSpliceBatch(
    val edits: List<PreparedLocalEditorEdit>,
    val resultingShadow: ReplicaShadow,
) {
    fun toTextBatch() = PreparedLocalEditorBatch(edits, resultingShadow.toString())
}

internal fun PreparedLocalEditorBatch.toReplicaBatch() =
    PreparedReplicaSpliceBatch(edits, ReplicaShadow(resultingText))

/** String boundary for registration and native recovery, whose wire batches include full text. */
internal fun prepareLocalEditorEditsUtil(
    before: String,
    edits: List<CapturedLocalEditorEdit>,
): PreparedLocalEditorBatch? =
    prepareLocalEditorEditsUtil(ReplicaShadow(before), edits)?.toTextBatch()

/**
 * Validate captured UTF-16 ranges and translate them to CRDT code-point edits.
 * IntelliJ can report the two halves of a supplementary character in separate
 * events. Coalesce a run that passes through an invalid UTF-16 cut so every
 * splice we publish is representable as UTF-8. An incomplete run stays queued.
 */
internal fun prepareLocalEditorEditsUtil(
    before: ReplicaShadow,
    edits: List<CapturedLocalEditorEdit>,
): PreparedReplicaSpliceBatch? {
    if (!before.wellFormedUtf16) return null
    var current = before
    var anchorUtf16 = before.length
    var anchorCodePoints = before.codePointCount(0, anchorUtf16)
    var precedingScalarCut: ReplicaShadow? = null
    val prepared = ArrayList<PreparedLocalEditorEdit>(edits.size)
    for (edit in edits) {
        val start = edit.offsetUtf16
        val length = current.length
        // `#splicebaselength`: the splice must address the captured document length.
        if (edit.beforeLengthUtf16 >= 0 && edit.beforeLengthUtf16 != length) return null
        if (start !in 0..length || edit.oldFragment.length > length - start) return null
        if (!current.regionMatches(start, edit.oldFragment)) return null
        val end = start + edit.oldFragment.length
        val next = current.replace(start, end, edit.newFragment)
        if (
            precedingScalarCut != null ||
            current.splitsSurrogatePair(start) ||
            (start != end && current.splitsSurrogatePair(end)) ||
            !isWellFormedUtf16(edit.newFragment)
        ) {
            val preceding = precedingScalarCut ?: current
            current = next
            if (!next.wellFormedUtf16) {
                precedingScalarCut = preceding
                continue
            }
            precedingScalarCut = null
            val splice =
                singleSpliceCapturedEditUtil(preceding.toString(), next.toString(), edit.projectionEpoch) ?: continue
            val offset = preceding.codePointCount(0, splice.offsetUtf16)
            prepared.add(
                PreparedLocalEditorEdit(
                    offsetCodePoints = offset,
                    deleteCodePoints = splice.oldFragment.codePointCount(0, splice.oldFragment.length),
                    insert = splice.newFragment,
                ),
            )
            anchorUtf16 = splice.offsetUtf16 + splice.newFragment.length
            anchorCodePoints = offset + splice.newFragment.codePointCount(0, splice.newFragment.length)
            continue
        }
        val offsetCodePoints =
            if (start >= anchorUtf16) {
                anchorCodePoints + current.codePointCount(anchorUtf16, start)
            } else {
                anchorCodePoints - current.codePointCount(start, anchorUtf16)
            }
        prepared.add(
            PreparedLocalEditorEdit(
                offsetCodePoints = offsetCodePoints,
                deleteCodePoints = edit.oldFragment.codePointCount(0, edit.oldFragment.length),
                insert = edit.newFragment,
            ),
        )
        current = next
        anchorUtf16 = start + edit.newFragment.length
        anchorCodePoints = offsetCodePoints + edit.newFragment.codePointCount(0, edit.newFragment.length)
    }
    return if (precedingScalarCut == null) PreparedReplicaSpliceBatch(prepared, current) else null
}

/** Number of UTF-16 code units inspected to build piece indexes. */
internal val surrogatePairScannedUtf16 = AtomicLong()

internal class SurrogateIndex(val pairs: IntArray, val unpaired: IntArray)

internal fun scanSurrogateIndex(text: String): SurrogateIndex {
    surrogatePairScannedUtf16.addAndGet(text.length.toLong())
    var starts = NO_PAIRS
    var count = 0
    var unpaired = NO_PAIRS
    var unpairedCount = 0
    var i = 0
    val last = text.length - 1
    while (i <= last) {
        val unit = text[i]
        if (Character.isHighSurrogate(unit) && i < last && Character.isLowSurrogate(text[i + 1])) {
            if (count == starts.size) starts = starts.copyOf(maxOf(8, count * 2))
            starts[count++] = i
            i += 2
        } else {
            if (Character.isSurrogate(unit)) {
                if (unpairedCount == unpaired.size) unpaired = unpaired.copyOf(maxOf(8, unpairedCount * 2))
                unpaired[unpairedCount++] = i
            }
            i++
        }
    }
    return SurrogateIndex(
        if (count == starts.size) starts else starts.copyOf(count),
        if (unpairedCount == unpaired.size) unpaired else unpaired.copyOf(unpairedCount),
    )
}

private val NO_PAIRS = IntArray(0)
