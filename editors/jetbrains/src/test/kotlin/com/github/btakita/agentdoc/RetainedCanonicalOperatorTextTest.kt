package com.github.btakita.agentdoc

import java.nio.file.Files
import java.nio.file.Paths
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * `#retainedprojectionclobbersoperatortext` — the 2026-08-12 lost prompt.
 *
 * Registration was refused for hours, the operator typed into a buffer that
 * reached nothing, and a compaction computed against disk before those
 * keystrokes was retained and then adopted over them on attach. The prompt
 * existed only in that buffer, so it survived nowhere: not git, not the CRDT,
 * not the compaction archive.
 */
class RetainedCanonicalOperatorTextTest {

    @Test
    fun `fresh controller reseed publishes a proven live buffer instead of temporary empty canonical`() {
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionForAttachUtil(
                deferCanonicalProjectionForPendingLocal = false,
                canonicalProjectionRetained = false,
                retainedReplicaReseedPending = true,
                publishedShadow = "# Session\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n",
                bufferText = "# Session\n\n<!-- agent:queue -->\n- operator prompt\n<!-- /agent:queue -->\n",
                canonicalText = "",
            ),
        )
    }

    @Test
    fun `fresh controller reseed without a settled ancestor publishes the IDE buffer`() {
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionForAttachUtil(
                deferCanonicalProjectionForPendingLocal = false,
                canonicalProjectionRetained = false,
                retainedReplicaReseedPending = true,
                publishedShadow = null,
                bufferText = "# Session\n\noperator text\n",
                canonicalText = "",
            ),
        )
        assertEquals(
            "retained-reseed-missing-settled-shadow",
            retainedRegistrationHoldReasonUtil(
                retainedReplicaReseedPending = true,
                publishedShadow = null,
            ),
        )
        assertEquals(
            "ambiguous-retained-projection",
            retainedRegistrationHoldReasonUtil(
                retainedReplicaReseedPending = false,
                publishedShadow = null,
            ),
        )
    }

    @Test
    fun `restart unsettled attach and native reload accept matching retained reseed`() {
        val retainedReplicaAfterDurablePublication = "# Session\n\noperator-visible text\n"

        assertEquals(
            RetainedRegistrationProjectionAction.ApplyCanonical,
            retainedRegistrationProjectionActionForAttachUtil(
                deferCanonicalProjectionForPendingLocal = false,
                canonicalProjectionRetained = false,
                retainedReplicaReseedPending = true,
                publishedShadow = null,
                bufferText = retainedReplicaAfterDurablePublication,
                canonicalText = retainedReplicaAfterDurablePublication,
            ),
        )
    }

    @Test
    fun `remaining retained projection hold is recorded and surfaced without compact exchange`() {
        val reason = "retained-reseed-missing-settled-shadow"
        assertTrue(retainedProjectionHoldNeedsOperatorSurfaceUtil(reason))
        assertEquals("retained-reseed-missing-settled-shadow", attachFailureStatusToken("$reason: details"))
        assertEquals(
            "Agent Doc could not attach the open editor replica for plan.md. Cause: $reason. " +
                "Repair the detached document. The editor buffer and disk were left unchanged.",
            retainedProjectionHoldMessageUtil("plan.md", reason, "Repair the detached document."),
        )

        val source = Paths.get(
            "src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt",
        ).toFile().readText()
        val failurePath = source
            .substringAfter("private fun recordRegisterFailure")
            .substringBefore("private fun scheduleRegisterRetry")
        assertTrue(failurePath.contains("recordRetainedProjectionHold(filePath, reason, diagnosis)"))
        assertTrue(failurePath.contains("agent_doc_record_editor_surface_event("))
        assertTrue(failurePath.contains("TerminalUtil.notifyError(project, message)"))
    }

    @Test
    fun `missing restart shadow diagnostic never dereferences the absent ancestor`() {
        val source = Paths.get(
            "src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt",
        ).toFile().readText()
        val holdBranch = source
            .substringAfter("RetainedRegistrationProjectionAction.HoldOperatorBuffer ->")
            .substringBefore("RetainedRegistrationProjectionAction.DeferCanonicalProjection")

        assertFalse(holdBranch.contains("publishedShadowAtRegistration!!"))
        assertTrue(holdBranch.contains("retainedRegistrationHoldReasonUtil("))
        assertTrue(holdBranch.indexOf("forwarder.deregister()") < holdBranch.indexOf("recordRegisterFailure("))
    }

    @Test
    fun `fresh controller reseed transition table never adopts temporary canonical`() {
        val facts = listOf<String?>(null, "# settled\n")
        for (pendingLocal in listOf(false, true)) {
            for (publishedShadow in facts) {
                for (bufferText in facts) {
                    val action =
                        retainedRegistrationProjectionActionForAttachUtil(
                            deferCanonicalProjectionForPendingLocal = pendingLocal,
                            canonicalProjectionRetained = false,
                            retainedReplicaReseedPending = true,
                            publishedShadow = publishedShadow,
                            bufferText = bufferText,
                            canonicalText = "",
                        )
                    val expected =
                        when {
                            pendingLocal -> RetainedRegistrationProjectionAction.DeferCanonicalProjection
                            bufferText != null -> RetainedRegistrationProjectionAction.AdoptOperatorBuffer
                            else -> RetainedRegistrationProjectionAction.ApplyCanonical
                        }
                    assertEquals(expected, action)
                    if (bufferText != null) {
                        assertFalse(action == RetainedRegistrationProjectionAction.ApplyCanonical)
                    }
                }
            }
        }
    }

    @Test
    fun `pending captured edits defer a fresh bootstrap even without retained delivery`() {
        assertEquals(
            RetainedRegistrationProjectionAction.DeferCanonicalProjection,
            retainedRegistrationProjectionActionForAttachUtil(
                deferCanonicalProjectionForPendingLocal = true,
                canonicalProjectionRetained = false,
                canonicalCoversRetainedFrontier = null,
                publishedShadow = "old response and queue",
                bufferText = "old response and edited queue",
                canonicalText = "new response and queue",
            ),
        )
    }
    @Test
    fun `first captured local delta defers retained canonical projection`() {
        assertEquals(
            RetainedRegistrationProjectionAction.DeferCanonicalProjection,
            retainedRegistrationProjectionActionForAttachUtil(
                deferCanonicalProjectionForPendingLocal = true,
                canonicalProjectionRetained = true,
                publishedShadow = null,
                bufferText = "# doc\n\noperator deleted the backlog item\n",
                canonicalText = "# doc\n\n- [ ] stale backlog item\n",
            ),
        )
    }

    @Test
    fun `a live buffer is published when retained canonical is its exact shadow`() {
        val shadow = "# doc\n\nlast published state\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = shadow,
                bufferText = "$shadow\ndo the thing I just typed\n",
                canonicalText = shadow,
            ),
        )
    }

    @Test
    fun `three divergent generations publish the authoritative IDE buffer`() {
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = "# doc\n\nlast published state\n",
                bufferText = "# doc\n\nlast published state\n\ndo the thing I just typed\n",
                canonicalText = "# doc\n\na different remote generation\n",
            ),
        )
    }

    @Test
    fun `clean merge availability never outranks the IDE buffer`() {
        // `#editorauth2`: api.md 2026-09-29 15:35 shape. The operator typed after the
        // settled shadow, a handoff moved canonical with an agent write, and the
        // hold had no exit. A clean reconcile publishes both sides; a conflicting
        // or unavailable reconcile still holds; no path adopts canonical over the buffer.
        val shadow = "# doc\n\nlast published state\n"
        val buffer = "${shadow}do the thing I just typed\n"
        val canonical = "# doc\nagent write\n\nlast published state\n"
        for (clean in listOf(true, false, null)) {
            for (retained in listOf(true, false)) {
                assertEquals(
                    "clean=$clean retained=$retained",
                    RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
                    retainedRegistrationProjectionActionForAttachUtil(
                        deferCanonicalProjectionForPendingLocal = false,
                        canonicalProjectionRetained = retained,
                        publishedShadow = shadow,
                        bufferText = buffer,
                        canonicalText = canonical,
                        cleanMergeAvailable = clean,
                    ),
                )
            }
        }
    }

    @Test
    fun `a proven rebase never outranks the IDE buffer`() {
        val shadow = "# doc\n\nFix api.md issue\n"
        val buffer = "${shadow}typed\n"
        val canonical = "$buffer\n### Re: replayed\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = shadow,
                bufferText = buffer,
                canonicalText = canonical,
                canonicalContainsOperatorEdits = true,
                cleanMergeAvailable = true,
            ),
        )
    }

    @Test
    fun `canonical proven to contain the operator edits ends the three-generation hold`() {
        // `#ambiguousholdforever`: the controller ingested the operator's paste,
        // then appended a response beside it. The hold had no exit and refused
        // registration every second for hours; the proof is its exit.
        val shadow = "# doc\n\nFix api.md issue\n"
        val buffer = "$shadow```\npasted log\n```\n"
        val canonical = "$buffer\n### Re: replayed\n"
        for (proof in listOf(true, false, null)) {
            assertEquals(
                RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
                retainedRegistrationProjectionActionForAttachUtil(
                    deferCanonicalProjectionForPendingLocal = false,
                    canonicalProjectionRetained = true,
                    publishedShadow = shadow,
                    bufferText = buffer,
                    canonicalText = canonical,
                    canonicalContainsOperatorEdits = proof,
                ),
            )
        }
    }

    @Test
    fun `single splice batch spans only the changed code points`() {
        val batch = singleSpliceBatchUtil("a🌍 fix bug\n", "a🌍 fix the bug\n")
        assertEquals(listOf(PreparedLocalEditorEdit(7, 0, "the ")), batch.edits)
        assertEquals("a🌍 fix the bug\n", batch.resultingText)
        assertEquals(emptyList<PreparedLocalEditorEdit>(), singleSpliceBatchUtil("same", "same").edits)
        assertEquals(
            listOf(PreparedLocalEditorEdit(1, 2, "")),
            singleSpliceBatchUtil("abcd", "ad").edits,
        )
    }

    private fun reregisterAction(
        shadow: String?,
        buffer: String?,
        canonical: String?,
        containsOperatorEdits: Boolean? = null,
    ) = retainedRegistrationProjectionActionForAttachUtil(
        deferCanonicalProjectionForPendingLocal = false,
        canonicalProjectionRetained = false,
        publishedShadow = shadow,
        bufferText = buffer,
        canonicalText = canonical,
        canonicalContainsOperatorEdits = containsOperatorEdits,
    )

    @Test
    fun `a library-reload re-register publishes text typed while detached instead of overwriting it`() {
        // `#reloadclobbersoperatortext`, tasks/api.md 2026-09-28 23:08:16: the
        // operator typed during the `make install` reload window; canonical was
        // still the settled shadow, and the re-register projected it over the buffer.
        val shadow = "<!-- agent:queue go -->\n- Does PR 591 have a contracts\n<!-- /agent:queue -->\n"
        val buffer = "<!-- agent:queue go -->\n- Does PR 591 have a contracts PR? Also check SDK.\n<!-- /agent:queue -->\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            reregisterAction(shadow = shadow, buffer = buffer, canonical = shadow),
        )
    }

    @Test
    fun `a library-reload re-register still adopts remote writes when the operator typed nothing`() {
        val shadow = "# doc\n\nbefore\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            reregisterAction(shadow = shadow, buffer = shadow, canonical = "# doc\n\nagent response\n"),
        )
    }

    @Test
    fun `a library-reload re-register always preserves a differing IDE buffer`() {
        val shadow = "# doc\n\nbase\n"
        val buffer = "# doc\n\nbase plus operator\n"
        val canonical = "# doc\n\nbase plus agent\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            reregisterAction(shadow = shadow, buffer = buffer, canonical = canonical),
        )
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            reregisterAction(shadow = shadow, buffer = buffer, canonical = canonical, containsOperatorEdits = true),
        )
    }

    @Test
    fun `a restarted IDE buffer remains authoritative without a shadow`() {
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = null,
                bufferText = "# doc\n\nanything at all\n",
                canonicalText = "# doc\n\ncontroller state\n",
            ),
        )
    }

    @Test
    fun `an unacknowledged local shadow cannot authorize an older controller overwrite`() {
        val localText = "# doc\n\noperator edit accepted only by the retiring controller\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = localText,
                bufferText = localText,
                canonicalText = "# doc\n\nolder replacement controller snapshot\n",
            ),
        )
    }

    @Test
    fun `a causally covered settled buffer accepts retained canonical recovery`() {
        val settledBuffer = "# doc\n\nlast controller-accepted editor projection\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                canonicalCoversRetainedFrontier = true,
                publishedShadow = settledBuffer,
                bufferText = settledBuffer,
                canonicalText = "# doc\n\nnewer retained controller projection\n",
            ),
        )
    }

    @Test
    fun `an uncovered settled buffer keeps the ambiguity hold`() {
        val settledBuffer = "# doc\n\nprojection known only to the retiring controller\n"
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                canonicalCoversRetainedFrontier = false,
                publishedShadow = settledBuffer,
                bufferText = settledBuffer,
                canonicalText = "# doc\n\nolder replacement controller projection\n",
            ),
        )
    }

    @Test
    fun `a replacement canonical that catches the live buffer ends the hold`() {
        val liveBuffer = "# doc\n\noperator edit\n"
        assertEquals(
            RetainedRegistrationProjectionAction.ApplyCanonical,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = "# doc\n\nolder settled projection\n",
                bufferText = liveBuffer,
                canonicalText = liveBuffer,
            ),
        )
    }

    @Test
    fun `an ambiguous hold suppresses refresh until explicit recovery supplies evidence`() {
        assertFalse(
            retainedProjectionHoldAllowsRefreshUtil(
                holdActive = true,
                explicitRecoveryRequest = false,
            ),
        )
        assertTrue(
            retainedProjectionHoldAllowsRefreshUtil(
                holdActive = true,
                explicitRecoveryRequest = true,
            ),
        )
        assertTrue(
            retainedProjectionHoldAllowsRefreshUtil(
                holdActive = false,
                explicitRecoveryRequest = false,
            ),
        )
    }

    @Test
    fun `closing a refused projection hold releases authority without publishing the ambiguous cut`() {
        assertFalse(
            closingDocumentHoldRequiresPublicationUtil(
                hasAttachedForwarder = false,
                operatorEvidenceHoldActive = true,
            ),
        )
        assertTrue(
            closingDocumentHoldRequiresPublicationUtil(
                hasAttachedForwarder = true,
                operatorEvidenceHoldActive = true,
            ),
        )
        assertTrue(
            closingDocumentHoldRequiresPublicationUtil(
                hasAttachedForwarder = false,
                operatorEvidenceHoldActive = false,
            ),
        )

        val source =
            Files.readString(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            )
        val close =
            source.substringAfter("    private fun publishClosingDocumentCut(")
                .substringBefore("    private fun clearClosingDocumentState(")
        val held = close.indexOf("closingDocumentHoldRequiresPublicationUtil(")
        val publish = close.indexOf("forwarder.ensureEditorText(closingText)")
        assertTrue(held in 0 until publish)
        assertTrue(close.substring(held, publish).contains("clearRegisterFailure(filePath)"))
        assertTrue(close.substring(held, publish).contains("return@submit true"))
    }

    @Test
    fun `provisional transport registration cannot reset projection retry state`() {
        val source =
            Files.readString(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            )
        val registration =
            source.substringAfter("    private fun forwarderFor(")
                .substringBefore("    /** Complete the causal projection decision")
        val finalization =
            source.substringAfter("    private fun finalizeRegistrationProjection(")
                .substringBefore("    /**", missingDelimiterValue = source)

        assertFalse(registration.contains("clearRegisterFailure(filePath)"))
        assertTrue(finalization.contains("if (committed)"))
        assertTrue(finalization.contains("clearRegisterFailure(filePath)"))
    }

    @Test
    fun `unknown buffer text is not divergence`() {
        // A closed or unreadable document proves nothing, and guessing "diverged"
        // would strand every retained projection behind a document nobody has open.
        assertEquals(
            RetainedRegistrationProjectionAction.ApplyCanonical,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = "# doc\n",
                bufferText = null,
                canonicalText = "# doc\n\ncontroller response\n",
            ),
        )
    }

    // lazily.md 2026-10-01 21:42:17: a reload_library generation handoff left the
    // operator's queue edits quarantined by the controller (projected=false, the
    // settled shadow stayed at the pre-edit canonical). The controller redelivered
    // that pre-edit canonical as a REPLACE; the plugin retained it while the buffer
    // was unsaved, and Run Agent Doc's save made the buffer "clean", so the REPLACE
    // was installed over the edited queue.
    private val settledQueue =
        "# lazily\n\n<!-- agent:queue -->\n- old item\n<!-- /agent:queue -->\n"
    private val editedQueue =
        "# lazily\n\n<!-- agent:queue -->\n- rewritten item\n- new item\n<!-- /agent:queue -->\n"

    @Test
    fun `replace delivery of the settled canonical never clobbers unaccepted operator queue edits`() {
        assertTrue(
            replaceDeliveryWouldClobberUnsettledOperatorTextUtil(
                settledShadow = settledQueue,
                bufferText = editedQueue,
                canonicalText = settledQueue,
            ),
        )
        // The re-register that replaces the REPLACE publishes the buffer: canonical
        // is exactly the settled shadow the operator edited from.
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionForAttachUtil(
                deferCanonicalProjectionForPendingLocal = false,
                canonicalProjectionRetained = false,
                publishedShadow = settledQueue,
                bufferText = editedQueue,
                canonicalText = settledQueue,
            ),
        )
    }

    @Test
    fun `replace delivery still installs when the operator has no unaccepted text`() {
        val compacted = "# lazily\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n"
        // Buffer is the accepted projection: an out-of-band deletion may replace it.
        assertFalse(
            replaceDeliveryWouldClobberUnsettledOperatorTextUtil(settledQueue, settledQueue, compacted),
        )
        // Already converged.
        assertFalse(
            replaceDeliveryWouldClobberUnsettledOperatorTextUtil(settledQueue, editedQueue, editedQueue),
        )
        // Restarted IDE: no settled frontier, historical semantics stand.
        assertFalse(replaceDeliveryWouldClobberUnsettledOperatorTextUtil(null, editedQueue, settledQueue))
        assertFalse(replaceDeliveryWouldClobberUnsettledOperatorTextUtil(settledQueue, null, compacted))
        // Canonical advanced AND the operator typed: still refused; registration
        // decides (containment proof, merge forward, or hold), never this REPLACE.
        assertTrue(replaceDeliveryWouldClobberUnsettledOperatorTextUtil(settledQueue, editedQueue, compacted))
    }

    /**
     * GH #492: a prompt typed while REPLACE deliveries kept arriving lost its
     * captured keystrokes. Each insert was followed by `crdt_rebootstrap_pull
     * action=replace_buffer` and `editor_op_epoch_closed`: the REPLACE closed the
     * operator-op epoch first and only then refused to clobber the unaccepted text.
     * A REPLACE that refuses, defers, or finds the canonical already visible lands
     * nothing, so it must leave the epoch carrying the keystrokes open.
     */
    @Test
    fun `a refused or deferred replace delivery leaves the operator epoch open`() {
        val compacted = "# lazily\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n"
        val refused =
            replaceDeliveryPreflightUtil(
                settledShadow = settledQueue,
                bufferText = editedQueue,
                expectedText = editedQueue,
                replicaText = editedQueue,
                canonicalText = compacted,
            )
        assertEquals(ReplaceDeliveryPreflight.REFUSE_UNSETTLED_OPERATOR_TEXT, refused)
        assertFalse(replaceDeliveryClosesOperatorEpochUtil(refused))

        val deferred =
            replaceDeliveryPreflightUtil(
                settledShadow = null,
                bufferText = editedQueue,
                expectedText = settledQueue,
                replicaText = settledQueue,
                canonicalText = compacted,
            )
        assertEquals(ReplaceDeliveryPreflight.DEFER_DIVERGED, deferred)
        assertFalse(replaceDeliveryClosesOperatorEpochUtil(deferred))

        val visible =
            replaceDeliveryPreflightUtil(settledQueue, compacted, settledQueue, settledQueue, compacted)
        assertEquals(ReplaceDeliveryPreflight.ALREADY_VISIBLE, visible)
        assertFalse(replaceDeliveryClosesOperatorEpochUtil(visible))

        // Control: a replacement that lands still closes the epoch first.
        val applied =
            replaceDeliveryPreflightUtil(settledQueue, settledQueue, settledQueue, settledQueue, compacted)
        assertEquals(ReplaceDeliveryPreflight.APPLY, applied)
        assertTrue(replaceDeliveryClosesOperatorEpochUtil(applied))
        // An unreadable buffer keeps the historical order: close, then the EDT decides.
        assertTrue(
            replaceDeliveryClosesOperatorEpochUtil(
                replaceDeliveryPreflightUtil(settledQueue, null, settledQueue, settledQueue, compacted),
            ),
        )
    }

    @Test
    fun `replace delivery closes the operator epoch only after its preflight allows a projection`() {
        val source =
            Files.readString(
                listOf(
                    Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                    Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                ).first { Files.exists(it) },
            )
        val replace =
            source.substringAfter("    private fun applyReplaceDelivery(")
                .substringBefore("    private fun queueRemoteTextApply(")
        val preflight = replace.indexOf("replaceDeliveryPreflightUtil(")
        val close = replace.indexOf("prepareNonOperatorEditorMutationOnWorker(")
        assertTrue("REPLACE must run its preflight", preflight >= 0)
        assertTrue("the epoch closes after the preflight", close > preflight)
        assertTrue(
            "the epoch closes only when the preflight allows a projection",
            replace.substring(preflight, close).endsWith("epochClosed && !"),
        )
        // A projection the worker did not fence never mutates the buffer.
        val mutation = replace.indexOf("applyMinimalDocumentEditUtil(")
        val fence = replace.lastIndexOf("if (!epochClosed)", mutation)
        assertTrue("an unfenced projection must defer, not mutate", fence in close until mutation)
    }

    @Test
    fun `replace delivery checks the live buffer against the settled shadow before any save gate`() {
        val source =
            Files.readString(
                listOf(
                    Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                    Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                ).first { Files.exists(it) },
            )
        val replace =
            source.substringAfter("    private fun applyReplaceDelivery(")
                .substringBefore("    private fun queueRemoteTextApply(")
        val guard = replace.indexOf("replaceDeliveryWouldClobberUnsettledOperatorTextUtil(")
        assertTrue("REPLACE must consult the settled-shadow guard", guard >= 0)
        assertTrue(replace.substring(guard, guard + 200).contains("settledShadows[filePath]"))
        // Before the clean/unsaved gate: Run Agent Doc's save must not open a path around it.
        assertTrue(guard < replace.indexOf("refreshCleanDocumentBeforeRemoteApply("))
        assertTrue(guard < replace.indexOf("applyMinimalDocumentEditUtil("))
        // The refusal re-registers from the buffer and never retains the canonical
        // for a lazy projection over the operator text.
        val refusal =
            replace.substringAfter("unsettledOperatorBuffer?.let")
                .substringBefore("deferredEditorText?.let")
        assertTrue(refusal.contains("refreshReplicaAfterTransportLoss("))
        assertFalse(refusal.contains("retainedCanonicalProjectionPaths.add("))
        assertTrue(refusal.contains("return false"))
    }

    /**
     * `#steerreplicachurn`: a rebased captured delta forwards on the attached
     * endpoint when it already holds that exact canonical, instead of re-registering
     * a multi-megabyte full bootstrap that races every controller write.
     */
    @Test
    fun `a rebased captured delta reuses an endpoint that already holds canonical`() {
        assertTrue(capturedRebaseCanReuseEndpointUtil("compacted", "compacted", "buffer", "buffer"))
        assertFalse("endpoint behind canonical", capturedRebaseCanReuseEndpointUtil("stale", "compacted", "buffer", "buffer"))
        assertFalse("endpoint detached", capturedRebaseCanReuseEndpointUtil(null, "compacted", "buffer", "buffer"))
        assertFalse("operator typed since the cut", capturedRebaseCanReuseEndpointUtil("compacted", "compacted", "buffer+", "buffer"))

        val manager = Files.readString(
            listOf(
                Paths.get("src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
                Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/CrdtReplicaManager.kt"),
            ).first { Files.exists(it) },
        )
        val recovery = manager
            .substringAfter("private fun rebootstrapCanonicalAndForwardCapturedLocalEdit(")
            .substringBefore("fun requestRemoteDrain(")
        val reuse = recovery.indexOf("capturedRebaseCanReuseEndpointUtil(")
        val reregister = recovery.indexOf("bootstrapFromControllerCanonical = true")
        assertTrue("endpoint reuse must be tried before a full re-register", reuse in 0 until reregister)
    }

    /**
     * `#steerreplicachurn` / `#jetbrainscleanregistrati`: the registration merge is the
     * native captured-splice rebase (which refuses controller-text overlap and holds whole-line
     * anchoring) and nothing else. The char-level `reconcileText` it used to ask first re-anchored
     * a canonical close onto a queue item the operator typed with zero conflicts.
     */
    @Test
    fun `registration merge is only the native captured splice rebase`() {
        val source = { relative: String ->
            Files.readString(
                listOf(
                    Paths.get("src/main/kotlin/com/github/btakita/agentdoc/$relative"),
                    Paths.get("editors/jetbrains/src/main/kotlin/com/github/btakita/agentdoc/$relative"),
                ).first { Files.exists(it) },
            )
        }
        val manager = source("CrdtReplicaManager.kt")
        val merge = manager
            .substringAfter("private fun cleanRegistrationMerge(")
            .substringBefore("private fun finalizeRegistrationProjection(")
        assertTrue(merge.contains("RegistrationSpliceShaping.cleanMerge(shadow, buffer, canonical)"))
        // GH #326 phase 5c: native shapes the splice for the same rebase symbol; the frozen floor
        // is the pre-5c util over the same native rebase.
        val shaping = source("RegistrationSpliceShaping.kt")
            .substringAfter("internal fun cleanMerge(")
            .substringBefore("internal fun frozenOperatorEditsContained(")
        assertTrue(shaping.contains("NativePatching::rebaseCapturedSplices"))
        assertTrue(shaping.contains("Call.REBASE"))
        assertTrue(shaping.contains("cleanRegistrationMergeUtil(shadow, buffer, canonical, frozenRebase)"))
        val util = manager
            .substringAfter("internal fun cleanRegistrationMergeUtil(")
            .substringBefore("internal fun singleSpliceBatchUtil(")
        assertTrue(util.contains("rebase(shadow, canonical, singleSpliceBatchUtil(shadow, buffer))"))
        for (code in listOf(merge, shaping, util.substringAfter("): String? {"))) {
            assertFalse("registration merge must not use the char-level reconcile", code.contains("reconcile"))
        }
        assertFalse(
            "the plugin must not bind the char-level reconcile at all",
            source("NativeLib.kt").contains("reconcile_text") || source("NativeLib.kt").contains("reconcileText"),
        )
    }

    private val queueBase =
        "## Queue\n<!-- agent:queue -->\n- ~~do [#tdc]~~\n- do [#sdkdocs]\n<!-- /agent:queue -->\n"
    private val typedBuffer =
        queueBase.replace(
            "- ~~do [#tdc]~~\n- do [#sdkdocs]\n",
            "- do [#sdkdocs]\n- review [#retryloop]\n- do [#sdkexamples]\n",
        )

    /**
     * `#jetbrainscleanregistrati`: the decision `cleanRegistrationMerge` makes, over a fake
     * native layer. The rebase is asked exactly once, with the one splice from settled shadow to
     * live buffer; its answer is the merge and a refusal is no merge, so registration holds the
     * operator's buffer instead of merging forward. There is no second, char-level attempt.
     */
    @Test
    fun `registration merge answers the native rebase or holds the operator buffer`() {
        val closedKept = queueBase.replace("- do [#sdkdocs]\n", "- do [#sdkdocs] (closed)\n")
        val lineMerged = typedBuffer.replace("- do [#sdkdocs]\n", "- do [#sdkdocs] (closed)\n")
        val calls = mutableListOf<Triple<String, String, PreparedLocalEditorBatch>>()

        val merged =
            cleanRegistrationMergeUtil(queueBase, typedBuffer, closedKept) { base, canonical, batch ->
                calls += Triple(base, canonical, batch)
                PreparedLocalEditorBatch(edits = emptyList(), resultingText = lineMerged)
            }
        assertEquals(lineMerged, merged)
        assertEquals(
            listOf(Triple(queueBase, closedKept, singleSpliceBatchUtil(queueBase, typedBuffer))),
            calls,
        )
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = queueBase,
                bufferText = typedBuffer,
                canonicalText = closedKept,
                cleanMergeAvailable = merged != null,
            ),
        )

        // The deleted-anchor case: canonical closed the struck line the operator deleted, the
        // native rebase refuses, and nothing else is tried. Registration holds the buffer.
        val closedStruck = queueBase.replace("- ~~do [#tdc]~~\n", "- ~~do [#tdc]~~ (closed)\n")
        calls.clear()
        val refused =
            cleanRegistrationMergeUtil(queueBase, typedBuffer, closedStruck) { base, canonical, batch ->
                calls += Triple(base, canonical, batch)
                null
            }
        assertEquals(null, refused)
        assertEquals(1, calls.size)
        assertEquals(
            RetainedRegistrationProjectionAction.AdoptOperatorBuffer,
            retainedRegistrationProjectionActionUtil(
                publishedShadow = queueBase,
                bufferText = typedBuffer,
                canonicalText = closedStruck,
                cleanMergeAvailable = refused != null,
            ),
        )

        // No merge is needed (or possible) without three distinct generations: the native layer
        // is never asked.
        val never: (String, String, PreparedLocalEditorBatch) -> PreparedLocalEditorBatch? = { _, _, _ ->
            throw AssertionError("native rebase asked without three distinct generations")
        }
        for ((shadow, buffer, canonical) in listOf(
            Triple(null, typedBuffer, closedKept),
            Triple(queueBase, null, closedKept),
            Triple(queueBase, typedBuffer, null),
            Triple(queueBase, closedKept, closedKept),
            Triple(queueBase, queueBase, closedKept),
            Triple(queueBase, typedBuffer, queueBase),
        )) {
            assertEquals(null, cleanRegistrationMergeUtil(shadow, buffer, canonical, never))
        }
    }
}
