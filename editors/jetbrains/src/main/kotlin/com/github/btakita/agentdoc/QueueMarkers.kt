package com.github.btakita.agentdoc

/**
 * `#treestatusquery`: the cheap pre-check every native queue query runs before it crosses
 * into the library. Port of `agent_doc_element::element::may_contain_queue_component`.
 *
 * Every public marker spelling projects to the internal `queue` component: `agent:run` (what new
 * documents use), the legacy `agent:queue`, and `agent:loop`. A false answer means the text cannot
 * hold a queue; a true answer is only a maybe, and the native parser decides. Checking the legacy
 * `<!-- agent:queue` bytes alone made Tree Status, Queue View and the queue gutter skip every
 * `agent:run` document.
 */
internal object QueueMarkers {
    /** Same order and spellings as `QUEUE_MARKER_NAMES` in agent-doc-element. */
    val NAMES: List<String> = listOf("run", "queue", "loop")

    fun mayContainQueue(text: CharSequence): Boolean = NAMES.any { text.contains("agent:$it") }
}
