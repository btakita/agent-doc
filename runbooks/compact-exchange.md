# Compact Exchange

Before selecting archive topics, compaction folds any active captured response that is not yet present in the current document projection into its working model. The controller CAS still uses the actual current projection as the write base. This guarantees that a response retained during a zero-replica gap is archived or kept exactly once instead of being omitted by a later compact target. If another deferred write already exists, Lazily composes the targets by component rather than allowing the newer compact to replace the earlier response lineage.

When Compact Exchange is committing, uncommitted exchange results that are already before the boundary are committed into that same projection first. The settled pre-boundary exchange is recorded on the projection's merge baseline and in git. The commit does not include a half-written prompt after the boundary or unanswered sibling-cell edits. The running turn stays open. Text that was after the boundary stays in the live document and out of the archive, and it is not part of the commit. When that text is still after the boundary at closeout, the boundary is not advanced over it. A concurrent edit inside the exchange cell during convergence still fails closed, except a completed `### Re:` response appended during compact. That response is added to the compaction message, and the post-compact exchange includes it.

`Compact Exchange` owns only the selected `agent:exchange` component. Frontmatter
and every sibling component are outside that operation's conflict domain: the
controller rebases the compacted Exchange cell onto their latest authoritative
values and preserves them verbatim. Only concurrent drift inside the same
Exchange cell may reject or retain the compact target. A completed `### Re:`
response appended during compact is folded onto the compaction message instead
of rejecting the compact. Sibling differences between the compact snapshot and
`HEAD` do not fail the commit landing check. Sibling edits, including
queue/backlog changes and unmarked scratch text outside `agent:exchange`, never
invalidate an Exchange compact and must not be rewritten from its stale base.
They are not the compact's to commit either (`#compactabsorbsedit`): the
committed snapshot and `HEAD` keep frontmatter, prose, and every sibling cell
exactly as the pre-compact snapshot had them, and only the compacted Exchange
cell changes. An operator edit there that no turn has answered yet, such as a
queue row typed just before pressing Compact Exchange, stays live, uncommitted
drift, so the next preflight still diffs it as the operator's edit. Binary-owned
sibling drift that was not yet committed is likewise left to the next `commit`.

The JetBrains action saves only the selected target document before routing the
compact command. It must never call `saveAllDocuments()`: doing so can wake a
retained ACK recovery for an unrelated open session and make a compact request
for document A fail with document B's delivery error. A target-document save is
best-effort because the live editor/CRDT cut remains compact authority.

Steps to compact an agent-doc exchange component when it grows too large.

## When to compact

- User explicitly requests "compact exchange"
- Never auto-compact without user approval
- Auto-compact is off by default. The only way it becomes "active" is an explicit `agent_doc_auto_compact` opt-in in document frontmatter or project `.agent-doc/config.toml`. Without that opt-in, `session_accretion.guidance` emits a gated reminder ("Exchange is large; ask the user before compacting...") instead of an imperative `Run agent-doc compact <FILE>` directive — agents must follow that gate and ask the user before invoking compact.

## Steps

1. **Read the full exchange content** from the document

2. **Read the canonical state surfaces** that must survive compaction:
   - `agent:backlog` / `agent:pending`
   - `agent:run`
   - `agent:icebox`
   - Treat those components as the source of truth for unresolved work. Do not rely on old exchange prose alone when deciding what context must survive.

3. **Summarize** — preserve:
   - Decisions made (with rationale)
   - Key facts and discoveries
   - Open items and pending work
   - The top active backlog items, including gated items that still matter
   - The queue head and any remaining queued prompts when present
   - Iceboxed work that still affects future routing or context
   - **Unanswered user input** — if the exchange contains uncommitted questions or instructions that haven't been responded to, note them as open items in the summary (don't silently drop them)
   - Blocker reasons (`**Blocker**`, `- **Blocker:**`, and a prior `Blocked:` digest line) stay in the summary across a later compact and are not folded into the truncated topic list
   - Use frontmatter `macros` only as optional policy knobs for how much state to mention (for example "include the top 3 backlog items"), not as the source of substantive context
   - Discard verbose back-and-forth, code snippets already committed, exploratory dead-ends

4. **Run `agent-doc compact <FILE> --component exchange --commit`**
- The CLI, JetBrains action, and VS Code action submit one operation to the CP;
they never compute or apply compaction themselves. The CP performs the read,
archive, and canonical CRDT replacement in one controller-owned mutation scope.
This document maintenance request is independent of whether a harness turn is
running or was interrupted; any durable captured response is folded into the
working model as described above. Active editor typing inside the exchange
cell, or in another region such as a half-written queue item, is a separate
admission gate: the request remains in its bounded deferred-typing loop until
it observes a continuous quiet window. Typing that is only inside `agent:run`
does not extend that window. A JetBrains drain that races a newer edit refreshes
the unchanged pending op epoch, so it extends that window instead of exposing a
partial replay to compaction. Starting another Agent Doc turn is neither needed
nor a recovery step for a deferred Compact Exchange request.
Editor delivery, durable settlement, and closeout are derived by the keyed
per-document Lazily projection. A retained target is accepted without a
foreground ACK-recovery request or polling barrier.
- Inside that scope, relay reads/writes and the commit use in-process controller
  state rather than recursively requesting the controller socket. This removes
  the short generic RPC timeout and self-queue deadlock from Compact Exchange.
   - Moves only complete terminal response cells into the ordinary sibling `<document>.exchange-archive.md`; a partial or prompt-only cell stays live and blocks that archive cut. The tracked `<document>.response-index.md` preserves each `[#r-…]` anchor, exact-content checksum, path, and action.
   - When the active captured response is folded into that archive and removed from the compacted document, closeout accepts it only through the response index and exact checksum. Missing, dangling, or unrelated evidence blocks the commit and preserves the retained capture/tombstone.
   - The document, archive, and index are staged in one private Git transaction. Only after a receipt verifies all exact committed blobs may retained response state be collected. Recovery checks retained state, the tracked index/archive, the rebuildable SQLite cache, then checksum-verifies Git trailer candidates; ambiguous deletion offers restore/detach/replace-evidence choices and never overwrites editor authority.
   - Commit messages list sorted affected `Agent-Doc-Response` trailers plus the relative `Agent-Doc-Document`; decision registry callers use the same generic encoder for sorted `Agent-Doc-Decision` trailers. These are lookup accelerators, never authoritative evidence.
   - Replaces exchange content with the supplied summary, or when no custom `--message` is provided, with a default session summary that includes archive pointer plus live backlog/queue/icebox context
- Updates the document baseline only after the Lazily settlement projection
proves the exact canonical target editor-visible or detached-disk authoritative;
there is no CRDT recovery sidecar.
- Closes out through the binary-owned continuation derived from that same
settlement projection and verifies the VCS refresh signal when available.
   - Uses the quiescent CRDT-only convergence path when a replica is attached; component `op:replace` remains only for a reliable legacy endpoint without an attached model, and editor IPC `fullContent` is never used. The guarded direct-write path is only the detached fallback, so a second mutation cannot race the CRDT delivery or the next prompt being drafted and the binary does not write behind a running plugin
   - `#jb-compact-editor-buffer-flush`: the `op:replace` convergence updates only the live editor's in-memory buffer — the plugin does not save. Before the `--commit` selective commit stages the snapshot, the binary asks the editor to flush its buffer to disk (the same `save_document` IPC preflight uses for `live_prompt_drift`) and waits for disk to match the **live compacted target**. That target includes any unresolved post-boundary prompt, while the separate committed snapshot intentionally omits it. Look for `compact_editor_buffer_flush ... transport=save_document` in `ops.log`.
   - `#jb-compact-two-target-lineage`: when live and committed targets differ, closeout never adopts the committed-only target into an already-converged relay. Doing so schedules a whole-buffer editor rebootstrap and lets delayed JetBrains document events replay the pre-compact lineage, resurrecting archived content as uncommitted text. The commit stages/verifies the committed target without changing the live target.
   - `#compacttombgc`: after every live replica proves the compacted visible hash and disk holds that exact live target, closeout requests a fresh CRDT epoch after the commit barrier consumes that proof. If commit repositioning emits a newer canonical delivery, the relay retains the request and settles it on that delivery's final exact visible projection; otherwise it rebuilds immediately. The rebuild discards pre-compaction insert/delete history, rotates lineage, quarantines older-epoch durable deltas, and sends each attached replica through the existing replace-capable rebootstrap even when its editor text already matches. A missing replica proof or moving delivery retains the request without crossing the fence; `--force-disk` cannot request one, and detached documents have no live epoch to rebuild.
   - Compact Exchange and response closeout share the same content-bearing Lazily acknowledgement and deferred-write contract. The compacted editor buffer is the live commit lineage; a committed compact target must not leave the old uncompacted buffer as uncommitted worktree text.
- If that exact compacted target remains retained in canonical CRDT authority and asynchronous editor recovery was accepted, the controller keeps delivery single-flight in the background for a bounded settlement window. The initiating CLI request reports this as a successful accepted `retained_pending` result (exit 0), never as content "now in HEAD"; its diagnostic says the compact is in editor delivery, will commit automatically after delivery settles, and must not be rerun. Force-disk and controller recycling are neither required nor authorized by the delay alone.
- The controller returns the existing continuation as `already_pending` for every repeated request while that compact target is pending, so editor actions cannot compose a second compact write. Only this foreign/repeated outcome carries the bounded-timeout rerun guidance. Only the identity-matched delivery receipt and verified commit may return `committed`. If settlement still cannot complete after 30 seconds, an identity-fenced timeout receipt releases that continuation so the operator can rerun Compact Exchange without restarting the editor. A late timeout cannot retire a newer continuation. Both pending diagnostics include the continuation identity and requested commit mode; each names the recovery appropriate to its ownership.
- The retained compact continuation owns preflight and `session-check` admission until identity-matched settlement or supersession. A committed response plus a partially saved compact projection remains a compact deferral; queue/backlog drift in that partial disk image is not sufficient to classify a fresh unanswered edit or open a new response cycle.
   - `#jb-compact-commit-stale-relay-canonical`: when the compaction writes through the **stale-lease disk-authority path** (`crdt_cp_write_disk_authority_stale_lease`, `live_editors == 0` under a phantom editor lease), disk + snapshot become compacted but the lazily relay canonical can remain frozen at the pre-compact text. Before commit, compact repairs that stale fallback to the **live** compacted target. A differing canonical with a registered live editor is concurrent operator drift and fails closed instead of being overwritten; the post-commit HEAD check still verifies the committed target.
   - `#cp-commit`: when a live editor owns the document, the CLI is a non-authoritative relay replica and the commit is delegated to the CP controller — the authoritative owner of the converged relay canonical — which commits IN-PROCESS where its canonical is authority. This is what lets `Compact Exchange` land from a session with the document open in the IDE instead of failing closed with `editor is the current authority ... was not used as commit authority`. `commit_with_outcome` calls `commit_document_via_controller`: headless returns `Ok(None)` (local commit as before); an editor-attached document with a reachable controller sends the `commit_document` RPC (`handle_commit_document_rpc` flushes editor ops into the canonical, then commits via the `ProjectControllerRuntimeEffects::commit_document` port). Delegation is skipped under `--force-disk` and only targets an already-running controller; any error falls through to the local commit. Look for `controller_commit_document ... barrier_ready=` in `ops.log`.
   - `#cp-commit-local-read`: once the controller-owned commit crosses that relay barrier, current-document reads use the controller's in-process canonical instead of queuing socket requests back into the same controller. The normal authority resolver remains the fallback if the local relay is unexpectedly unavailable.
   - The JetBrains `Compact Exchange` action immediately overlays `⟳ agent-doc: Compacting Exchange` on the editor-top turn banner and keeps it visible until the asynchronous command completes. Operation tokens prevent an older completion callback from hiding a newer action.
   - If JetBrains reports a stale live buffer/stale file cache, or an active listener cannot prove the editor patch, compact fails closed before replacing the document or advancing the snapshot. Look for `visible_write_deferred_live_buffer_changed source=compact_exchange_direct_write` or `compact_writeback ... transport=blocked reason=... action=refuse_external_disk_write`, resolve the IDE buffer/listener by saving, discarding, reloading, or retrying the plugin path, then rerun the same compact command.
   - If a live template/CRDT session already has a bare `compact exchange` user directive in the diff, later write-back also forces `agent:exchange` replacement semantics so the checkpoint summary cannot silently append over old exchange content
   - Pass `--message "summary text"` to include a custom summary instead of the binary default session summary

See [jb-cache-conflict.md](jb-cache-conflict.md) for the JetBrains File Cache Conflict split between normal response IPC recovery, Compact Exchange editor convergence, and the no-listener guarded direct-write fallback.
