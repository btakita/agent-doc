# Respond / pending detail

Detail for SKILL.md Workflow **step 1 (Respond)**, **step 1b (Update pending)**,
and **step 1c (Record operator TODOs)**. The spine in SKILL.md keeps the
reconcile-oldest-first rule, the `### Re:` header + model-attribution format,
and the pending granular-flags-only rule. This runbook carries the rest.

## Step 1 — Respond

- Address the user's changes naturally in the console; that response is the
  document response.
- **Lead queue closeouts with an actionable summary (`#queueresponsesummary`).**
  Start the consolidated report for queue work with one substantive paragraph
  labelled `**Outcome:**`, `**Current state:**`, `**Blocked:**`,
  `**Blocker:**`, or `**Next action:**`. State the outcome/current state and,
  when applicable, the blocker or required next action in complete sentences.
  This lead is the deterministic source for a completed row's default
  `response="summary"` projection; do not put essential action after it. A
  blocking operator-request packet remains separate and canonical so the
  binary can append its complete request and every choice to that summary.
- **Make every terminal queue leaf self-contained (`#adrollupsummaryscope`).** Give
  each queue prompt its own substantive outcome/current-state paragraph and
  explicit next step. Do not use one cumulative rollup as several rows' summary;
  `agent:exchange` is archival and cannot be the only place that explains
  whether a tree is safe to delete. A completed leaf must say either that it is
  safe to delete or that more work remains. When work remains, keep a tracked
  action in the live tree with its worktree, branch, required next action, and
  integration target. Do not terminalize a dirty isolated worktree: require a
  scoped commit first, keep a blocking operator request when commit authority is
  missing, then retain integration work until a haiven-dev PR or an agent-doc
  named integration-branch receipt exists.
- **Write short, structured response trees (`#responsetreeshape`).** Avoid
  walls of text:
  - Shape: prefer `Label: value` lines (`Status: pushed`, `CI: green`) and
    short one-fact statements over paragraphs.
  - Prose: break a longer explanation into a subtree of short bullets under one
    headline, instead of one long line. The binary does the same for a worker
    hand-back: a long Summary or prose section keeps its first sentence as the
    headline and puts each later sentence in a child bullet, without changing
    any words.
  - Completion: make every subtree say whether it is complete, e.g. a final
    `State: complete` / `State: waiting on <owner>` line, or `none` for an
    empty list.
  - Depth: prefer several top-level trees over one deeply nested tree. Two
    levels below a row is usually enough.
  - Operator replies: when the operator answers inside a subtree, open a new
    top-level follow-up tree for it instead of nesting the answer deeper.
    Chain it to its origin by id, in the follow-up title form
    `[#<origin>] follow-up: <short title>`, so the chain of top-level trees
    reads in order. The binary does this itself for a stable plain reply under
    a struck row's response (`#nestedreplyfollowup`): it moves the reply to a
    top-level `[#<origin>] follow-up: <reply>` row and leaves a
    `↪ [#q-…]` link in its place. Work that row, not the link; a reply that a
    claim holds, or that is still being typed, stays nested.
- **Native choice prompts are document-visible (`#choicecheckpoint`).** Before
  invoking a harness-native choice UI (Claude Code `AskUserQuestion`, Codex
  `request_user_input`, or the active harness's equivalent), materialize the
  exact public prompt in `agent:exchange`:

  ```bash
  cat <<'JSON' | agent-doc choice-checkpoint <FILE>
  {
    "context": "The user-visible facts and tradeoff that make this decision necessary.",
    "question": "Which option should the agent use?",
    "choices": [
      {"label": "First (Recommended)", "description": "Recommended because <current evidence or tradeoff>; effect of the first choice."},
      {"label": "Second", "description": "Effect of the second choice."}
    ]
  }
  JSON
  ```

  The native UI MUST present the same question, labels, descriptions, ordering,
  and recommendation marker. Include an automatically added free-form/Other
  choice in the checkpoint when the harness shows one. `context` is a concise
  operator-facing summary of relevant facts and tradeoffs, not analysis,
  scratch work, hidden chain-of-thought, or tool output. The command accepts
  only single-line bounded fields, 2–5 uniquely labelled choices, and no HTML
  comments; it Markdown-escapes every value before using the existing
  controller/CRDT salient-response path. Therefore the live record is visibly
  assistant-authored, is not a new operator prompt, is not answer evidence, and
  cannot consume queue/backlog work or commit the cycle. If no native choice UI
  exists, write the same checkpoint before yielding the question in the
  harness's ordinary final channel.
  A choice labelled `(Recommended)` must begin its description with
  `Recommended because <contextual reason>` and name the current evidence or
  tradeoff that makes it preferable. A bare effect, or a tautology such as
  `Recommended because it is recommended`, is invalid. The same rule applies to
  `choices:` in a blocking subagent operator-request packet. Existing committed
  packets remain readable; the gate applies when a new response/checkpoint is
  written.

  **A recommendation belongs in the structure, not only in prose
  (`#recommendationinrow`).** The queue row is built from the packet, so
  `My recommendation: X` beside a packet never reaches the operator's
  `**Choices:**` block. When you recommend one offered choice, write it in the
  packet, above `choices:`, as one row naming the choice's exact label:

  ```md
  - *recommendation:*
    - **Leave them out**: The responses stay in the saved receipts, and the next repair removes restored cells again.
  - *choices:*
    - **Restore the 22**: after install, run `--apply` with those keys.
    - **Leave them out**: apply nothing; the responses stay in the receipts.
  ```

  The row renders as `**Recommendation:** **<label>** — <reason>` directly above
  `**Choices:**`, and the named choice row gains ` — **Recommended**`. A
  coordinator recommending on a worker's packet adds this one field and leaves
  the rest verbatim. A choice labelled `(Recommended)` with a
  `Recommended because <reason>` description renders the same row; use one form
  per packet. The write refuses a `recommendation:` that is not exactly
  `**<offered label>**: <reason>`, names no offered choice, contradicts a
  `(Recommended)` label, or gives no concrete reason. Omit the field when you
  recommend nothing; the row then renders without either addition.

  **A packet's context explains its choices (`#choicecontextinrow`).** The
  row built from the packet is answered without opening the exchange, so a
  term in a choice needs its meaning in `context:`. For `Use #4 and request
  review`, the context names the repository and says what `#4` does. The
  context renders as `**Context:** <bullets>` above the `**Recommendation:**`
  and `**Choices:**` rows of the response row, the `**Closed by:**`
  back-reference, and the Waiting-on-you tree. On a row with a blocking request
  a `**Deferred…**` lead never becomes the `**Summary:**`; the request does.

  Once the operator answers, retain a compact decision record in the cumulative
  final response: the context, question, choices presented, and selected/free-
  form answer. A record with no request packet states its recommendation as
  `- **Recommendation:** **<label>**: <reason>`. Final response application removes the non-final checkpoint; the
  decision record preserves what the operator saw and chose. Do not close or
  abandon the response cycle merely because the native UI paused the turn.
- Reconcile the changed exchange tail oldest-first. Do not stop at the newest
  question; answer or group each unresolved prompt in that tail and each
  unresolved `prompt_target`; treat `content_edit` items as user corrections.
- **Canonical cross-tree authorization choices (`#canonical-cross-tree-choice`).**
  When the same authorization question gates two or more prompt trees, represent
  it once, as one top-level structured choice response with one stable request
  id. The canonical block must name the complete shared scope and contain exactly
  two canned choices:

  ```markdown
  - **Request [#authorization-request]**: Authorize <exact action> for <affected prompt trees>?
    - **Choices:**
      - **Yes, I authorize <exact action for affected prompt trees>**: Proceed only within that scope.
      - **No, I do not authorize <exact action for affected prompt trees>**: Do not perform that action.
  ```

  Operator freeform input is always available, so do not add `Other`, `Custom`,
  a blank third choice, or another canned option merely to expose it. Under
  every affected prompt tree, write only
  `**Reference**: [#authorization-request]`. That reference is inert metadata:
  it carries no independent Yes/No state and does not become an executable child
  or authorize anything by itself. Never duplicate the canonical `**Choices:**` block
  beneath a referenced tree. If scopes differ in any action, target,
  repository, or outward effect, they are not one choice: emit separate
  canonical requests with separately scoped labels.
- **Chat-originated prompts are session turns (`#chatprompt`, GH #125).** When the
  operator types the prompt into the harness chat (Claude Code, Codex, OpenCode)
  instead of editing the document — including a bare `macros` key such
  as `#upgrade` — the document has no diff for it by construction. Record it:
  begin the `patch:exchange` response with the prompt verbatim using the exact
  hook-issued record prefix, `> **Chat prompt (#chatprompt:<id>):** <prompt>`
  (multi-line prompts continue on `>` lines; steering never reads that record
  back as operator input). Every prompt gets its own compact surrogate ID; old
  ID-less `(#chatprompt)` records remain valid and are not rewritten. Then do the
  work, and persist through `agent-doc respond <FILE>` /
  `agent-doc write --commit <FILE>` with its queue/backlog mutations, exactly
  like a document-originated turn. This works on a pure chat turn too (no
  `agent-doc <FILE>` trigger, no open cycle): `respond` reopens a fresh cycle
  from HEAD (`cycle ... was already committed; auto-reopened a fresh cycle` is
  that path, not an error). The `UserPromptSubmit` hook marks such a prompt in
  a document-bound session with `[agent-doc] chat prompt for session document
  <FILE>` (plus the resolved `macro` body) and keeps it in a
  per-session ledger. The next admitted `agent-doc <FILE>` cycle **carries**
  every prompt the document still does not record: the contract lists them in
  `chat_prompts` and `user_intent_prompt_changes`, reports `no_changes: false`
  (`diff_type: "chat_prompt"` when nothing else changed), and is preceded by an
  `[agent-doc] unrecorded chat prompt(s) for this document` notice. Record and
  answer them in that cycle. A closeout that commits without the record makes
  `session-check` warn `chat prompt not recorded (#chatprompt)` with the repair
  (a warning, not a failure): pipe a response that begins with the record line
  through `agent-doc respond <FILE>`. When `queue_subagent_dispatch` is
  non-empty, dispatch every listed head to its own background subagent before
  answering that prompt (`#consolepromptdispatch`): do not execute those heads
  inline and do not wait for the workers. Answer the prompt and end the turn
  so the main agent stays free to dispatch and respond. Inline-only heads
  resume on the next cycle.
- **Informational components stay informational (`#notes-not-a-prompt`).** Content
  in `agent:notes` remains available as context when another exchange/queue
  prompt starts the turn, but it is not itself a prompt or completion target.
  Do not answer, strike, clear, or otherwise mutate a note merely because its
  prose looks imperative or ends in a question. Modify notes only when an
  explicit exchange/queue prompt asks for that notes edit. This keeps completed
  queue lifecycle separate from persistent operator-owned context.
- **Realtime steering (`#realtime-steering-verbatim`):** a document is realtime —
  the operator may add a prompt WHILE your turn is running. Every item the
  operator adds must be addressed and worked on, never committed-and-ignored. When
  the operator steers after your response committed, `session-check` (and the
  `respond` / `finalize` / `write --commit` terminal report) prints
  `[session-check] steering pending: …` and exits `0` (`#steerinterruptexit`):
  pending steering is **not** a failed closeout or an interruption, and your prior
  response is already in HEAD. A nested leaf's work is its `prompt` line:
  the full parent vector with the leaf already joined (`#promptvector`).
  `row` is the visible line and the prompt tree is context. Act on `prompt`
  directly; do not reduce it to `row` or rebuild the parents from the tree.
  An item with no `prompt` line is listed on its `verbatim` line. Each item
  carries its `dispatch`; handle it per the dispatch rules below — an `address_now` prompt is
  the next cycle's input (`agent-doc <FILE>` admits it; Claude Code re-enters with
  `/loop agent-doc <FILE>`, and the Stop hook holds the final answer once for it
  unless a ready supervisor's steering wake will submit the trigger). Do NOT
  re-run respond/finalize on the prior response, do NOT `--force-disk` (it
  clobbers the operator's live edits), and do NOT re-answer a prompt already
  committed in HEAD. Genuine integrity failures still exit nonzero as
  `INTERRUPTED`.
- **Mid-turn steering (`#midturn-steering`):** steering no longer waits for
  closeout. After every tool call the PostToolUse hook (Claude Code, Codex)
  hands the running turn new operator edits as `[agent-doc] operator steering
  arrived mid-turn`, each item with a typed `dispatch`. A nested leaf's work
  is its `prompt` line, the full parent vector (`#promptvector`); act on that
  line directly and do not reduce it to `row` or rebuild the parents from the
  prompt tree. An item with no `prompt` line is handled from its `verbatim`
  line. Edits pass the
  typing gate first (`#steeringtypinggate`, shared with preflight admission):
  a line ending in an article or function word (`… publish the`), an
  unbalanced backtick, quote, or bracket, or a dangling `,` `:` `+` is held;
  finished-looking text (terminal punctuation, a closed `[#id]`, a URL)
  settles after half the quiet window (`agent_doc_steering_debounce_ms`,
  default 2500) and anything else after the full window. A hard max-hold
  (`agent_doc_steering_max_hold_ms` in `.agent-doc/config.toml`, default
  45000) releases a stuck item anyway, marked `possibly_partial: true`: act
  only on its unambiguous part and re-read it before relying on its ending.
  Each item is surfaced exactly once; a re-edit before delivery replaces the
  held version.
  - `address_now`: a new exchange prompt, an edit/removal of the queue item
    this turn is executing (shown as `previous` → `prompt` or `verbatim`), or an ordinary
    queue item marked `sent=explicit`. Address it in the current turn: adjust the
    in-progress work, or stop/wrap up for a removal.
  - `drain_after_current`: a passively observed new or edited queue item. It runs
    in operator queue order AFTER the current item closes. Acknowledge it; do
    not interrupt, interleave, or start it now.
  - `forward_to_owner` (`#claimedsteerwake`): a queue item a worker already
    claimed; `owner=subagent:<label>` names it. For an edit, FORWARD
    `previous` and the current work line (`prompt` and `row`, or `verbatim`)
    to that running subagent (for example with
    SendMessage). When the queue-owning session is a different harness, that
    native send does not reach it (`#crossagenthandoff`): record the request
    with `agent-doc queue control <FILE> --item <ITEM> --owner <OWNER>
    --generation <N> --worker <WORKER> --from-harness <THIS> --owner-harness
    <OWNER-HARNESS> --message <REQUEST>`, and that session reads it with
    `agent-doc queue control <FILE> --list`. Same-harness delivery stays on
    SendMessage or `send_subagent_message` and is not stored. When the
    coordinator runs low on context, or the operator says `handoff to
    <harness>`, `agent-doc queue handoff --all <FILE> [--to <harness>]`
    records every running claim from its start receipt, lineage, and `git
    worktree list`, and writes each `queue resume` command into
    `agent:exchange` (`#autohandoff`). On Grok Build,
    call `send_subagent_message` now with
    `subagent_id` equal to the steering `worker=` id (never `parent`),
    `delivery` `steer`, and a `message` that contains `previous` and the
    current work line (`prompt` and `row` for a nested leaf, otherwise
    `verbatim`) so the worker sees the edit, including the nested `push` or
    `publish` authorization below. That tool is absent until `[features]
    active_agent_messages` or `GROK_ACTIVE_AGENT_MESSAGES` is set. A nested
    child that says `push` or `publish` (ignore a trailing `⟦effect:N⟧`, a
    struck child, and a negation such as `do not push`) is operator
    authorization to do that action now
    (`#nestedoutwardauth`): tell the owner it is not a question, not a chat
    reply, and not blocked by a macro or skill that says to wait.
    `publish` on a review posts it as a plain comment unless the line says
    approve. Never dispatch a new subagent for it and never re-claim it:
    the claim follows its line through an in-place edit, whether an appended
    note or a corrected URL or wording (`#claimfollowedit`), and the worker
    can still `--refresh` / `release` by the text it was handed. A rejected send
    or missing `send_subagent_message` tool leaves the worker and claim intact.
    Preserve the verbatim operator answer in the queue and report the delivery
    result. If the harness confirms that the exact worker stopped, exited,
    or no longer exists, run the rendered generation-fenced `queue release ...
    --generation <N> --requeue` command (`#staleownersteer`). The edited row is
    then dispatchable under a fresh generation. An edit of a
    claimed head also wakes an idle coordinator. A different row typed over a
    claimed one is not an edit: it arrives as `cancel_claimed` for the old row
    plus ordinary new work for the new one (`#krwr`).
  - Worker interruption requires an explicit operator instruction for the
    exact attempt or the binary's `cancel_claimed` dispatch with
    `cancellation=operator_removed`. An approval, merge, green check, or other
    external status does not cancel an independent review. Leave the reviewer
    running and forward relevant evidence through the normal steering path.
    `cancel_claimed_pending` is a read-only observation. Keep the worker and
    claim intact until the binary applies the cancellation.
  - `cancel_claimed` (`#queue-removal-cancels`): the operator deleted a queue
    row with a durable active claim. The binary has tombstoned the exact identity and
    `generation=` and retired pending completion delivery; stale replay cannot
    resurrect/integrate it, and a same-text re-add is a fresh generation. If the
    exact `worker=` is still alive, use the harness interrupt primitive at the
    nearest safe consistency boundary. Without a bound worker ID, acknowledge
    the tombstone and leave other workers running. Best judgment
    governs only shutdown mechanics. Preserve the worker's branch, worktree, and
    commits; stop further implementation, tests, integration, publication,
    release, and external issue closure. Then run the rendered generation-fenced
    `agent-doc queue release` command. Report effects that already crossed an
    irreversible boundary; do not try to undo them, close out the removed row, or
    requeue it. The binary reports the owner/worker contract but cannot itself
    kill a harness subagent.
  - `degraded_claim_mismatch` (`#queue-removal-cancels`, `#struckdeletenosteer`, `#struckdeletelowpri`):
    a deleted row looked struck/terminal in Markdown. When that row or a nested
    child still has a live claim or an unclosed, non-integrated receipt, this
    dispatch is high-priority steering: it is sent before spawn-first, once per
    owning attempt, and it wakes the agent. Preserve and fence that work. Do not
    interrupt, release, integrate, apply, or publish it, and do not infer
    terminality from strikethrough. A struck deletion whose row and children have
    no such ownership is not a steering token and does not preempt spawn-first.
    The agent is told once, after the pool snapshot, as a low-priority notice
    (`#struckdeletelowpri`). No worker action is required to restore, release,
    or requeue those rows. When the deleted rows are a queue tree, the same
    notice prompts you (`#deletetreeaffects`): check whether it is a blocker
    for, or otherwise affects, any other open item. If it does, check whether
    the deleted item was complete or moot, and update the affected open items.
    Do that after spawn-first. `queue delete-tree --apply` prints the same
    prompt.
  - `transient_removed` (`#transientdeletenotice`): the operator deleted a queue
    row that was still in a transient state (`📥` `🟡` `🚧` `☑️` `⚠️` `⚠️🟡`
    `⚠️🚧` `⚠️☑️` `🔄` `❔`, including a `🙋` prefix such as `🙋☑️`). `☑️` means
    the worker is done and the row is still live. This is high-priority
    steering, separate from deleting an already-struck row, and it is not
    `#struckdeletelowpri`. `👀`, `⛔`, `⏭️`, `⏳`, a bare unmarked row, and an
    already-struck row do not use this dispatch. A claimed removal stays
    `cancel_claimed`; the current item stays `address_now`. Do not integrate,
    strike, requeue, or treat the deletion as presentation cleanup. If a
    worker is still alive on the row, interrupt that attempt and preserve its
    artifacts. If the worker already finished, stop closeout.
  - `persist_reported` (`#reportedrelease`): a queue item whose worker already
    reported and whose claim you released; `owner=` names that worker. Its
    answer is only in your context. Persist it now with the closeout that
    strikes the line (the `> **Queue prompt:**` echo, or `--done <id>`). Never
    dispatch a new subagent for it and never re-claim it.
  - `queue_mode_changed` (`#queuemodesteer`): the operator added or removed
    `subagents` / `fan-out` / `=N` (or a queue macro that resolves to
    subagents) on a queue marker mid-turn. The header carries `queue=<id>
    subagents=on|off`; `verbatim` is the marker line. On: re-run `agent-doc
    plan <FILE>` (its dispatch list is derived from the current document) and
    claim, spawn, and start every unstarted head of that queue in parallel now.
    The head you were executing inline hands off only if it has produced no
    outward effect yet (no commit, push, file edit outside scratch, message,
    API call, or document write); otherwise finish it inline and skip its
    dispatch entry, whose Reserve step starts with `Hand-off check`. Never run a
    head both ways and never redo work. Off: stop claiming new heads from that
    queue; running workers continue to completion and close out as usual; the
    remaining heads drain inline in operator order.
  - `sent=explicit` (`#claimedsteerwake`): the operator pressed Run Agent Doc
    (`agent-doc route`), which flushes all pending steering at once past the
    typing gate. Treat those items as final. Explicitly sent ordinary queue
    work is upgraded from `drain_after_current` to `address_now`; claimed-owner
    forwarding and subagent dispatch retain their stronger routing.
  - `subagent`: a queue item with subagent intent (`#subagents` on the line, a
    macro expanding to "run … in subagents", or such a macro at queue or cycle
    scope). Spawn a background subagent for it immediately, one per item; when it
    touches a repo give it its own worktree outside the IDE-watched project and
    never run two subagents against one repo checkout. Keep working the current
    item yourself and record the dispatch in your response.
  OpenCode, Grok Build, Cursor, and other hook-less harnesses poll
  `agent-doc steering <FILE>` (`--json` for the typed form) between
  long-running steps; that poll is their delivery channel, so it advances. To
  inspect steering without consuming it (an operator, a monitor, another
  agent), always use `agent-doc steering --peek <FILE>`.
  After closeout (`#steeringafterclose`) the hook keeps reporting new edits,
  framed as next-cycle queue work, while the same harness turn runs (for
  example while you wait on subagents). When the turn ends and the pane is
  idle, the route-owned supervisor wakes it (`#steeringwake`): settled,
  unsurfaced, unclaimed steering becomes an idle-drain subject and the
  supervisor submits `agent-doc <FILE>` through the same guarded dispatch as a
  queue head (harness prompt-ready proof, never into a busy turn, drain-owner
  lease, convergence gate), once per steering set (a durable receipt fences
  it). The wake reads without consuming, so the woken turn still receives the
  items through preflight, the hook, or the boundary report. Items a worker
  claimed (`agent-doc queue claim`) never wake the session, but an edit of a
  claimed item's text does (`forward_to_owner`) when it is an edit of the
  same row (same tracked id, or similar/contained text); the exact
  owner/generation remains registered. Deleting a claimed row wakes it with
  `cancel_claimed`, including when a different row is added in its place: a
  replacement is new, unclaimed work, never an edit (`#krwr`).
  Steering goes only to the
  turn that owns the document: a subagent's tool calls neither receive nor
  consume it (`#steerowneronly`). Cursor has no
  route-owned pane, so it is never woken; it receives steering at its next
  agent-doc command.
  Steering does not depend on the hook (`#closeout-steering`): whatever no hook
  delivered is appended to the `respond` / `write --commit` terminal output and
  the post-commit `session-check` as `[agent-doc] operator steering arrived
  during this turn and was not yet surfaced` (once), and `agent-doc steering`
  keeps reporting it after the cycle closes. A `subagent` item there is a
  dispatch-now directive with its claim command; handle it before ending the
  turn or scheduling the next re-entry. The next preflight lists new
  subagent-intent queue items under `queue_subagent_dispatch` (never in
  `selected_queue_prompts`): run each `claim_command`, dispatch it, then run
  its `start_command` with the returned worker identity and printed generation.
- **Exchange subagents coordinator.** Under `<!-- agent:exchange subagents -->`
  (alias `fan-out`), preflight lists each new exchange prompt under
  `exchange_subagent_dispatch`. Dispatch every listed prompt immediately, one
  background subagent per prompt and a dedicated worktree for repository work.
  Exchange prompts have no queue claim/release lifecycle and no preamble, so
  the coordinator puts the scratch-isolation and live-tmux isolation rules (the
  `exchange_subagent_dispatch_guidance` text) in each subagent prompt itself. The parent retains
  the response cycle: review the worker result, answer the exchange prompt, and
  perform the normal binary-owned closeout.
- **Queue subagents coordinator (`#queuesubagents`).** Under
  `<!-- agent:run subagents -->` (alias `fan-out`; bare dispatches every
  eligible head and `=N` caps concurrent claims), the in-session agent is the
  coordinator, and `queue_subagent_dispatch` is the list to dispatch THIS cycle.
  A direct console or exchange prompt does not defer this list
  (`#consolepromptdispatch`): dispatch every entry before answering that prompt,
  do not run the entries inline, do not wait for the workers, then answer and
  end the turn so the main agent stays free to dispatch and respond. Preflight
  recomputes it every cycle, so a missed claim is offered again. Heads held by
  the cap or by a still-queued `after=` / ordered-list predecessor are already
  excluded from the loop; do not drain them inline. Lines tagged `[inline]` or
  `[operator-verify]` drain in queue order as usual. Never run a dispatch
  item yourself, even a small one: an inline answer does not close it. The
  closeout, the preflight catch-up, and the session-check residue guard all
  keep an echoed dispatch item without a worker claim queued, warn
  `queue_subagent_inline_answer_refused`, and offer it for dispatch again
  (`#subagentinlineveto`). If this harness cannot spawn a subagent, leave the
  item queued and write a `**Deferred:** no subagent available` line for it.
  If you judge an item blocked, name it and the blocker in the response
  instead of skipping it silently. For each dispatch item:
  1. Run its `claim_command` (`agent-doc queue claim <FILE> --item <...> --owner subagent:<label>`).
     Dispatch only after the command succeeds: success includes projecting the
     claimed row's visible `🟡` marker through the current editor/CRDT authority.
     This means reserved/dispatching, not running.
  2. Run the entry's `brief_command` with the generation printed by the claim.
     It reserves one native launch. Paste its `authorization.subagent_prompt_preamble` VERBATIM
     at the top of the subagent's Agent prompt (`#waypostauthorization`). The binary
     resolved it from the document: the verbatim item, the backlog text a
     `do [#id]` head names, and the queue/item macro bodies (for example
     `macro="#spec-test-build-install-commit-push"` → "update spec + tests.
     build + install for local testing. commit + push"), scoped to that one
     item, plus the coordinator rules (own worktree, never `make install` or a
     release, never touch the session document, scratch isolation). Never paraphrase or extend it. When
     `authorization.status` is `unresolved_preset`, the queue names a macro
     frontmatter does not define; the preamble already tells the subagent that
     no authorization beyond the item text was resolved, so do not add any.
     `conflicting_preset_attrs` means the marker's macro attribute spellings
     (`macro=`, with aliases `preset=` and `presets=`) disagree: no spelling is
     authorization, so do not pick one.
     A repeat reservation requires reconciliation through the harness for that
     generation. Bind a confirmed worker with `start_command`. Release with
     `--requeue --spawn-failed <reason>` only after the harness proves no launch.
     `agent-doc queue brief <FILE> --item <...>` inspects authorization.
  3. Dispatch one background subagent per item. When it touches a repo, give it
     its own git worktree OUTSIDE the IDE-watched project, and never run two subagents in
     one checkout. agent-doc worktree setup is the paired layout
     (`#worktreetmuxrouterskew`): `<parent>/<label>/agent-doc` beside a private
     detached `<parent>/<label>/tmux-router` at the revision this tree builds
     against. Never place that checkout directly under `~/worktrees`:
     `../tmux-router` (and a nested crate's `../../tmux-router`) would resolve
     to the shared `~/worktrees/tmux-router` checkout, which is stale against
     main. Do not refresh or move that shared checkout. Heads that `agent-doc plan` gives the same repo
     `write_scope` still get separate worktrees, but they are integrated one at a
     time. Claim, spawn, and start EVERY independent entry from this cycle's
     dispatch list before waiting for a result or beginning serial integration.
     Subagent heads always start in parallel (`#subagentsalwaysparallel`): the
     plan's `parallelizable` is true exactly when subagent dispatch is enabled
     (a queue/run with `subagents`, alias `fan-out` or `=N`; an item with its own
     `#subagents`; or a macro at item, queue, or cycle scope that expands to
     subagents), whatever the number of heads this turn (the operator may steer a
     new prompt in mid-turn) and even when heads share a repo or `write_scope`.
     It is false only for work with no subagent intent, which drains inline in
     the main session one item at a time. Only `after=` serializes subagent
     heads: it is per-item ordering, and the dependent is simply absent from
     `queue_subagent_dispatch` until its prerequisite closes.
     After the spawn succeeds and returns its concrete worker identity, run the
     entry's `start_command` (`agent-doc queue start <FILE> --item <...>
     --owner subagent:<label> --generation <N> --worker-id <WORKER>`). This
     generation-fenced acknowledgement is the only `🟡` → `🚧` transition.
     Never infer running from a label, claim, process poll, or intended spawn;
     if spawn fails, leave the attempt `🟡` and release/requeue it. A claim
     generation binds to at most one worker and one worker binds to at most one
     live claim in the document; a stale generation or conflicting binding is
     refused without mutation.

     On Grok Build, use native `spawn_subagent` with `background=true` for one
     native background worker per dispatch item. Start each claim immediately
     with the returned `subagent_id`; do not wait for another operator prompt
     and do not substitute `agent-doc orchestrate` while that tool is available.
     `queue_subagent_dispatch` is the explicit request to call `spawn_subagent`
     (`#grokdispatchnotpreset`). A later chat message that says `use subagents`
     is not required. A sentence inside the pasted preamble, including "Do not
     hand this preset to a subagent" or "Grok loop owner", is the worker's
     text. It does not cancel the spawn and it does not authorize running the
     item inline.
     Process prompts immediately and do not hold them in Grok's prompt queue
     (`#grokpromptnow`). A message submitted during this turn stays queued until
     the turn ends, and a blocking `get_command_or_subagent_output` on the
     current batch is that hold, so steerings that should add subagents sit
     unread until the batch finishes. Spawn and start this prompt's heads, then
     end the turn so the next queued prompt runs at once. Do not wait out the
     batch. A worker completion is its own turn: integrate that result, preserve
     the generation fence through report-complete and closeout, and spawn the
     printed refill before any further wait.
  4. First classify a `[#subagent-operator-request-<unique-id>] subagent operator
     request` by who owns the missing input (`#agentownedproceduralchoice`). A
     packet whose choices only control how agents continue or classify
     already-authorized work is NOT an operator request. This includes
     `leave-tracked` / `review` / `address`, queue/review/todo placement, which
     worker continues, and whether incomplete work stays open. Resolve those
     choices from the queue item, prompt tree, resolved macros, current
     evidence, and completion state; resume the worker with that derived
     disposition instead of adding a question to `agent:exchange` or
     `agent:todo`. Continue the concrete authorized objective while actionable
     work remains; use a genuine review/external gate only when execution is
     complete; otherwise keep the item tracked with its concrete blocker.

     Child-role capability blocks (`#harnessactionfallback`) are coordinator
     work, not operator requests. When the worker's harness blocks an action
     because that subagent role lacks a tool or capability available to the
     main session, require the exact blocked action, all inputs and target
     scope, the exact harness block, and any prepared artifact. Keep the row
     live; do not add an exchange question or TODO. The coordinator must execute
     the exact already-authorized action from the main session, invoke the
     main-session harness approval UI when that exact call requires it, verify
     the receipt, and return the receipt to the same worker when continuation
     is available. Only route an operator packet when authorization or genuinely
     operator-owned input is missing, or when the main session also cannot
     perform or present the action.

     A valid operator-owned packet changes product behavior or scope, needs an
     external fact the agents cannot know, requests an outward action absent
     from current authorization, or requires the harness permission UI. Treat
     that packet as a blocking handback, not worker completion. Copy it verbatim
     into `agent:exchange` so the exact request, why it is needed, target/scope,
     risk or effect, and every offered choice remain visible. Present that same
     request from the coordinator's main harness session, then send the
     operator's answer verbatim to the same worker when continuation is
     available. For this operator-owned class, do not infer an answer from the
     task, choose on the operator's behalf, or convert a chat reply into a tool
     permission: a protected action may be retried only after the harness
     permission system grants that exact action. The closeout derives a
     same-packet-id todo and projects
     `🙋 [#request-id]` onto the originating `queue_item`. If supplying the todo
     explicitly, use `id=<request-id> ...`. When the operator's answer and the
     worker's result complete it, use `--todo-done <request-id>` in that
     completion closeout; do not leave a stale open TODO or queue annotation.

     Harness transport is capability-specific:

     - Claude Code natively passes foreground and background tool-permission
       prompts to the main session, but removes `AskUserQuestion` from
       subagents. Use `SendMessage`/`SubagentHandback` for the packet when
       available and the completed-result handback otherwise; native permission
       UI remains the grant authority.
     - Codex subagents use `send_message` to deliver the packet to the parent and
       `followup_task` to resume after the answer. If messaging is unavailable,
       return the packet as the final handback. The Codex approval UI, not an
       inter-agent message, authorizes a protected tool call.
     - Grok Build documents child-summary return to the parent but no portable
       mid-run question channel. Stop and return the packet in the summary; the
       coordinator asks and redispatches or resumes only if the running harness
       exposes a supported continuation.
     - OpenCode background children notify the parent with their result, and the
       built-in `general` subagent denies questions by default. Return the packet
       as the child result; after the coordinator asks, continue the same child
       session ID when available. Child permissions remain independent.
  5. While a subagent runs past a cycle, keep its claim alive with
     `agent-doc queue claim <FILE> --item <...> --owner subagent:<label> --refresh --generation <N>`
     using the generation printed by the original claim. Refresh is only a
     heartbeat for an already bound `🚧` worker; it never starts a `🟡` attempt.
     Under the
     attribute, an expired attempt becomes `⚠️` lost and is offered for dispatch
     again with a new generation, never drained inline.
  6. A subagent commits and pushes its own branch, fast-forward only by default.
     Verbatim operator authorization that explicitly names another target branch
     or explicitly requires a force push overrides only that default; the worker
     executes exactly the named scope and uses the `[#subagent-operator-request-<unique-id>]` protocol for
     any harness-native permission gate.
     It never runs `make install`, a release build, a version bump, a tag, or a
     release. Concurrent subagents share the coordinator's scratchpad, so a
     subagent passes its commit message through `git commit -F -` (a stdin
     heredoc) or a file inside its own worktree, never a fixed file in a shared
     scratchpad or `/tmp`, and puts other temp files in its own worktree or a
     unique `mktemp` path (one subagent's commit once carried a sibling's
     message).
  7. As soon as a subagent reports back, run
     `agent-doc queue report-complete <FILE> --item <...> --generation <N> --prose-only --response '<worker response>'`
     for prose-only work. For repository work replace `--prose-only` with explicit
     `--source-repo`, `--source-sha`, `--sink-repo`, and designated `--sink-ref`.
     If `--item`/`--generation` match no subagent claim, the command exits
     non-zero and lists the candidate rows and claims; the worker result is not
     recorded until a report against one of those exact attempts succeeds
     (`#reportcompletenomatch`).
     `--prose-only` records a durable `prose_only` lineage declaration; it is
     the only way an attempt with no repository facts closes as prose
     (`#reportedcloseoutfacts`). A worker that committed, pushed, or left
     changes anywhere is repository work even when it recorded nothing:
     never declare it prose-only.
     Pass the worker's complete handback verbatim; an empty response is refused,
     and there is no placeholder-only completion mode. Keep its labelled
     sections and line breaks, never flatten it onto one line: report-complete
     renders **Summary**, **What changed**, **Verification**, **Action items**,
     **Notes**, and **Next actions** into the response structure and queues each
     Action items bullet as a follow-up row right after the originating head, or
     after the top-level row that holds a nested head, so do not add those rows
     again with `queue follow-up` (`#workerresponsestructure`). Each row reads
     `[#<origin-id>] follow-up: <item>` (`#followupshorttitle`): the origin's
     id, never a quote of its text, and a follow-up of a follow-up names only
     its immediate origin. When you add a follow-up row yourself, write that
     form; `queue follow-up` rewrites an item given in the old `follow up on
     an action item from …` form. A bullet
     labelled `human (<who>):` or `operator:`, or an unlabelled one that names
     an approval, an admin or org-owner setting, or an operator decision,
     becomes an `[operator-verify]` row that waits on the operator (`⏳`): no
     agent dispatches it and it does not hold the turn open
     (`#humanfollowupowner`). The tag names who does the action, not who
     strikes the row: once the operator confirms the action is done (a reply
     under the row, a chat message) or current evidence shows it done, strike
     the row yourself with `agent-doc queue consume <FILE> --ack-text '<row>'
     --summary '<the confirmation, quoted or cited>'`, and never tell the
     operator that only they can strike it (`#operatorverifystrike`). Every
     other row is
     agent work for this turn: the report line lists those rows under
     `#finishactionable`, and the coordinator does each one now under the
     originating item's authorization (inline, or by dispatching its row in
     this same turn when it is a substantial new task). On Grok Build
     (`#grokthinmain`) dispatching is the whole main-agent action: spawn the
     row, including one release-class effects worker, do not run its body, and
     end the turn so steering can arrive. Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head. Do not integrate, build, test, or
     install in the main session. Otherwise the coordinator verifies it, and
     strikes its row with `agent-doc queue consume <FILE> --ack-text '<row>'
     --summary '<what was done, and where>'`: the summary becomes the struck
     row's short response tree (Summary, State, Guidance) when no worker
     hand-back supplies one, and a strike that would leave the row bare is
     refused (`#ackresponse`). The same command closes a finished row that
     has rows nested under it, including an `[operator-verify]` row the
     operator has done: it first lifts the open follow-up and
     `[operator-verify]` rows under it to the row's own level, then strikes
     only that row. When other open rows (running work, an operator's
     sub-prompt) keep it open, the refusal names each one: close those first,
     and never ask the operator to strike or delete the row
     (`#parentstrike`). Follow-ups never nest under another follow-up or
     `[operator-verify]` row; self-repair lifts any that do. A follow-up row
     about one pull request sits under that pull request's heading row in its
     queue: placement writes it there and self-repair moves existing ones, so
     never move such a row back to the top level (`#prgroup`). Never end the turn, hand the tree back, or write
     "More work remains" over an open agent row; leave one open only with its
     concrete blocker recorded on the row. "More work remains" is only for
     operator-owned or genuinely blocked work. When that
     placement is refused, the report line prints one exact `queue follow-up`
     command on its own line, with the real origin and each unplaced item
     already filled in; run that line as printed
     (`#handbackrefusedcommandexact`). Notes never
     become rows. Bullets under the older **Open items** label are not queued
     either, because that label does not say which are work: when the report
     line says they were held for triage, read them and queue only the work with
     `queue follow-up` (`#handbackopenitemstriage`). When the row is struck,
     its queue tree keeps only the salient part of the hand-back (Summary lead,
     action items still held only there, State, Guidance) and a `**Details:**`
     row pointing at the full hand-back in `agent:exchange`; do not paste What
     changed or Verification back under the row (`#handbackrowstructure`). A
     struck row's Guidance is one short indicator, re-rendered whenever the
     tree changes (`#guidancescope`, `#treefinish`): the root says
     `🗑️ Safe to delete this tree.` or `🔒 Keep: N open — <row>.`, and a
     finished nested row says `✅ Done.`. The rows carry the same glyphs
     (`#treetopglyph`): `🗑️` on the top-most row of each subtree you can
     delete whole (inside its strike, `~~🗑️ …~~`), and `🔒` on the top-level
     row of a kept tree that has such a subtree, so cut at the `🗑️` rows.
     They are binary-owned projection; do not type or remove them.
     Do the cut yourself instead of handing it to the operator
     (`#inerttreestrike`): `agent-doc queue delete-tree <FILE> --line <N>
     --apply` deletes exactly the subtrees `queue tree-status --line <N>`
     lists as Deletable. A row the queue never runs because its only children
     are `%% … %%` notes (a PR or issue URL heading) closes with
     `agent-doc queue consume <FILE> --ack-text '<row>' --summary '<MERGED|CLOSED|MOOT: evidence>'`
     (`queue tree-status` lists such headings whose PR the background check
     saw merged or closed under **Settled upstream**, with that exact command;
     verify first, a merge can mean unblocked rather than done, `#operatorshouldnneed`),
     and an extra copy of a `do [#id]` head in another queue goes with
     `agent-doc queue prune-duplicates <FILE> --apply` (add
     `--keep-copy <id>@<queue>` when it reports one unresolved); neither
     closes the backlog item. When no row in a tree holds work
     (rows struck, delegated to a top-level follow-up row, or cleanup asks
     self-repair already did), agent-doc strikes the whole tree from the root
     down on the next sync; it never strikes an open operator row or a row a
     live worker claims, so do not strike such a tree by hand.
     To change ONE line of a queue tree (a stale `%% … %%` note, one row's
     text), use `agent-doc queue edit <FILE> --row <ID> --find '<old line>'
     --text '<new line>'` (or `--line <N> --expect '<old line>'`, `--delete`)
     instead of hand-editing or superseding rows (`#patchruncomponent`);
     `agent-doc patch <FILE> run --id <QUEUE_ID>` replaces the whole queue.
     A response tree with work left lists it under `**Remaining:**`, one
     `owner: short imperative` line each, recomputed on every sync; when
     nothing is left its State is `Complete.` and its Guidance says the tree
     can be deleted (`#guidancescope`). Read that list instead of the whole
     tree, and resolve an operator action item by striking its answer row.
     An answer the operator writes under a Remaining entry (such as
     `#justdoit`) stays under it: the entry turns `⏳` while the answer row is
     open and `✅` once it is struck with a `Complete.` response (or none),
     and the tally counts it done (`#answeredentry`). One answer speaks for
     every copy of the entry: the nested response that owns the item and
     each enclosing response that lists it flip together, so no tally in the
     tree still counts it as yours.
     Its Guidance opens with a done tally (`✅ 11/11 done.`, `🙋 3/4 done, 1
     yours.`, `⏳ 5/9 done, 1 yours.`); `Waiting on operator input.` means only
     the operator's entries are left (`#donetrack`).
     The binary-owned `## Loose ends` digest (`agent:loose-ends`, above
     `## Active`) lists every unresolved row of the document, one line each
     with its id, under Decide, Do, Waiting on others, Blocked, and Running,
     re-rendered on every preflight and `queue sync` (`#looseends`); read it
     for what is open and quote its ids in a recap. It and the tree's 🔒/🗑️
     Guidance are the open-work signal: queue headings carry no open-work
     count (`#looseends`). Preflight removes an old count token such
     as `(2 decisions, 1 action)` from a heading; never write one back.
     A `human (<who>)` row
     naming someone other than the operator is a third-party wait
     (`#thirdpartywait`): it rests bare (no `🙋`), sits under Waiting on
     others, and is not the operator's to answer, so do not report it as
     theirs. agent-doc repairs its own queue artifacts
     (extra struck copies of a row, a response tree copied under a second
     row, a retired claim label such as `[#subagent:x#1]` left in row text)
     on every sync, logged in ops.log (`#selfrepaircleanup`): do not write an
     `operator:` action item asking someone to delete or clean those, and do
     not queue one by hand.
     A handback without those labels is recorded verbatim.
     Before treating the handback as complete, compare it with the queue item,
     resolved macros, nested authorization, and any effect named by the worker.
     A prepared review or other artifact is not complete while an authorized
     post/publish/push/message/API effect remains (`#effectbeforecloseout`). A
     head that requires a pull request is not complete when the hand-back only
     cites one that already existed (`#closepressure`). Have
     the still-running worker execute it, or execute the coordinator-owned
     effect with the returned artifact, and verify the effect result before
     response persistence and the final `session-check`. Never let queue
     auto-clear or `next_queue_prompt` move past that effect. If it cannot run,
     keep the item live and record the exact blocker.
     A short acknowledgement such as “completed” may remain as a legitimate
     receipt, but it is not proof that the complete child result reached the
     root-authored `agent:exchange` response (`#subagent-response-exchange-gap`).
     Before handoff or terminal success, reconcile every reported child against
     `queue_sync_payload`: include each `recovered_response` in the root response
     exactly once. `response_evidence=consolidated_exchange` means the full
     history-attested result is already present outside binary completion cells
     and must not be replayed. A named `missing_response_debt` (missing,
     ambiguous, or unsupported stable history) blocks clean closeout; preserve
     the row and surface that concrete blocker instead of redispatching it.
     The exact generation fence prevents a late result from mutating a reclaimed
     item and changes its marker to `☑️` (worker-complete handoff/outbox, awaiting integration; keep the live row until the coordinator strikes it).
     `☑️` is not an end-of-turn timer: as soon as the coordinator integrates
     the result and verifies the queue item's authorized delivery boundary
     (for example PR delivery versus target-branch delivery), strike it in the
     current turn. Apply that immediate closeout to every verified reported
     row already available; do not leave the rest until final status or a
     later cycle. When PostToolUse, `agent-doc steering`, or a queue command
     prints `[agent-doc] reported queue rows are ready to close now (#reportedmidturn)`,
     run every listed closeout in that step, before other long work and before
     the turn ends. At the next safe admission boundary, any still-open
     `Reported` attempt or reported-release receipt blocks fresh subagent
     dispatch. Let already-running atomic operations and workers finish, keep
     later dispatch candidates out of the inline drain loop, and resume fresh
     dispatch only after the reported debt closes or its concrete blocker is
     recorded. A publication annotation alone is not proof. For an agent-doc
     project, a worker commit must be reachable from the named integration
     branch (or `main` when that is the designated sink); for a PR-delivered
     project, the exact commit must be present on the PR branch. A side
     worktree, local worker branch, pushed side branch, or handback that merely
     says "done" is not terminal completion. If reachability/delivery cannot be
     verified, keep the row live and put the exact next integration command,
     conflict, or external blocker in the response structure. Never describe
     that state as done. For repository work, record the verified edge before
     closeout with `agent-doc queue lineage-record <FILE> --item <ITEM>
     --generation <N> --event integrated --repo <REPO> --source-sha <WORKER_SHA>
     --integration-sha <SINK_SHA> --sink-ref <INTEGRATION_OR_PR_REF>
     --method <merge|fast-forward|cherry-pick|rebase>`; the command verifies the
     mapping and that `<SINK_SHA>` remains reachable from the named sink ref.
     When you resolved a conflict while integrating, the patch ids differ and
     `cherry-pick`/`rebase` refuse: record `--method conflict-resolved
     --resolves <WORKER_SHA>` instead (the sink commit must touch every file
     the worker commit touched). While verification of the merged tree (for
     example `make check`) is still running, record the integration in flight
     so the Stop hook waits on the `☑️` row instead of refusing it
     (`#integrationinflight`): `agent-doc queue lineage-record <FILE> --item
     <ITEM> --generation <N> --event integrating --source-sha <WORKER_SHA>
     --integration-sha <CANDIDATE_SHA> --verification '<COMMAND>' [--repo
     <INTEGRATION_WORKTREE>]`. It is bound to that generation and source,
     expires after `--deadline-secs` (default 3600), and is not integration
     proof: `--event integrated` supersedes it once the push lands. If the
     verification fails first, record the same receipt again with
     `--deadline-secs 1`, so the row owes its integration again. A generated
     `Reconcile the reported work, then complete the parent item.` row follows
     its parent item (`#reconcilerowverify`): record receipts on the parent
     item, never claim or dispatch that row, and close both with one
     `queue consume` of the parent item.
     You do not have to derive these closeouts by hand (`#reportedcloseout`):
     `agent-doc queue claims <FILE>` gives every reported attempt a
     `reported_closeout` (the exact ordered verify / lineage-record / consume
     commands for its recorded facts) whose first step is its
     `next_action_argv`, and `agent-doc plan <FILE>` lists them in
     `required_commands` with each closeout's `readiness`. An open question
     never blocks unrelated work (`#questionsneverblock`): the plan lists new
     claim/spawn steps first (`phase.queue_dispatch`), then the closeouts you
     can run this turn (`readiness: coordinator`, `phase.reported_closeout`),
     then one packet entry per closeout only the operator can answer
     (`readiness: operator_request`, `phase.operator_requests`). None of them
     is a prerequisite for the others: claim, spawn, and drain every
     independent head as planned. Only the reported item itself and work
     declared `after=` it wait. A closeout whose operator request is already
     open in `agent:todo` (`readiness: awaiting_operator`) adds no command.
     When a fact is missing or a choice
     is open, `next_action_argv` is absent and `reported_closeout.decision`
     names the question; steps tagged with an `alternative` belong to one
     choice, so run only the chosen branch. A `missing_facts` closeout always
     includes the steps that record the fact: `lineage-record --event
     committed` with the worker's `--source-repo`, `--source-sha`,
     `--sink-repo`, `--sink-ref` (`<placeholder>` values are unknowns to fill,
     and such steps are `concrete: false`), or `lineage-record --event
     prose-only` when the worker changed no repository. A non-fast-forward
     sink gets explicit `cherry_pick` and `merge` branches instead of a push
     that would be refused, and a source sharing no history with its sink
     (`sink_mismatch`) asks which sink is right. When the decision has
     `requires_operator: true`, or the worker's report does not settle it,
     present `reported_closeout.operator_request_packet` verbatim in the
     response, once; finalize records it as the ordinary `🙋` operator wait.
     Until that request is open, a closeout report keeps
     `queue_continuation_required: true` with `reported_closeout_required:
     true` (`#reportedcloseoutstall`): an owed reported closeout never ends a
     turn as complete. Presenting the packet satisfies that, not holding
     dispatch, and the Claude Stop hook stops reminding about a recorded
     result whose request is open.
     `other` is not a mechanically verifiable integration method. For an
     id-backed row whose tracked item must remain open, run
     `agent-doc queue consume <FILE> --ack-id <id>` immediately.
     This closeout is valid because the worker has Reported evidence. Never use
     `--ack-id` as a completion shortcut for an undispatched runnable row: the
     only non-reported exception is one unique, top-level bare `[#id]`
     correction head outside a `subagents` / `fan-out` queue.
     The binary appends immediate, deduplicated completion feedback to `agent:exchange` through
     its cross-process document owner and editor/CRDT authority while leaving
     the claim active; the worker never edits the session document. The
     feedback is a structurally complete, N−1-inert response cell whose
     heading names the worker and item and whose quoted body is the worker's
     actual response. A binary digest binds that body to the completion marker,
     so edited prose loses completion authority. It is binary-owned feedback,
     not your response: never
     hand-commit, edit, or replay it — the next preflight's document-only
     auto-commit (or your closeout) lands it, however many workers reported.
     A binary-owned `agent-doc commit` (for example the final status-sync
     checkpoint's, after `agent-doc status set`) lands pending cells with its
     own change, so run it as prescribed.
     If an earlier v0.34 binary wrote
     bodyless completion headings, migrate those exact artifacts with
     `agent-doc queue repair-completion-feedback <FILE>`; this does not replay
     the committed closeout or change cycle/claim state. Then
     integrate the work serially: rebase or
     cherry-pick each onto main, run the macro's verification, run ONE
     `make install` per integrated batch, and push. Then persist the result in
     THIS turn with the closeout that strikes the item: `--done <id>` for an
     `#id` head, or open the response with the verbatim
     `> **Queue prompt:** <line>` echo for a free-text head (a `### Re:`
     heading alone leaves the line queued). For a parent with nested
     sub-prompts the echo is the whole head, one quoted line per row:
     `> **Queue prompt:** <parent>` then `>   - <child>` for every child.
     A child that begins with `Include #subagent:` is release context, not a
     sub-prompt (`#ftstrike`, `#nestedechostrike`). Echoing the parent with
     those include lines does not strike the row while any named include is
     still open (a live queue row owned by `subagent:<label>`). When every
     named include is done, that same echo strikes the parent and its include
     lines together.
     When an `#id` row's work is finished but its tracked item must stay open
     (a Todo that waits on an operator check, where `--done` would resolve
     it), close the ☑️ row with
     `agent-doc queue consume <FILE> --ack-id <id>` instead; it ends the
     reported attempt, keeps the item open, and refuses a claimed, running or
     lost attempt (`#nestedechostrike`). The struck row keeps saying the item
     is open: `~~do [#id]~~ — auto-struck: acknowledged; backlog #id stays
     open: <reason>`, where the reason is the item's own `(stays open: ...)`
     clause (`#ackstrikeopenbacklog`). `--ack-id` refuses and leaves the row
     unstruck when that clause is missing (`#acknoreason`), so record
     `(stays open: <reason>)` on the open item before acknowledging. Use
     `--ack-id` only when the item really stays open: when the worker's or the
     operator's answer resolves it (for example "no livestream" answers the
     check its parent asked for), close the item with `--done <id>` (or
     `agent-doc backlog <FILE> done <id>`) and close the parent item or
     waiting row the same answer resolves, instead of acknowledging the head
     only. That closeout also ends the claim,
     and the same queue-strike successor retires the matching binary completion
     cell; unmatched worker reports remain visible. Thus the integrated response
     replaces its temporary “awaiting integration” notice instead of leaving a
     stale `agent-doc-subagent-completion` marker beside it. No release is needed
     first (`#claimstrike`). A bare
     `agent-doc queue release <FILE> --item <...> --generation <N>` records that the worker
     reported (`#reportedrelease`): the line stays queued, is never offered to
     a new worker, steering routes it `dispatch=persist_reported`, and the
     Codex Stop hook blocks until it is persisted, so release only when
     integration must finish before you can answer, and persist before the
     turn ends. When the closeout response itself prints a subagent report, it
     still prints the consolidated report in that same `agent:exchange`
     response, and the subagent report stays in it. A closeout that prints
     only the subagent report is refused (`#consolidatedreport`). For abandoned, failed, or requeued work run
     `agent-doc queue release <FILE> --item <...> --generation <N> --requeue`: no report is
     recorded and the line is dispatchable to a new worker again.
  Harnesses that genuinely lack an in-session subagent tool claim the same
  items and fall back to
  `agent-doc orchestrate <FILE> --mode parallel --task "<item>" ...` over the
  dispatch items. If neither path exists, leave them queued and record
  `**Deferred:** no subagent available`; never silently change delegated work
  into inline work. Only after the project-wide sync view shows no eligible
  pending, claimed-but-unstarted, lost, reported, or unknown row, and no live
  transient queue row (`📥` `🟡` `🚧` `☑️` `⚠️` `⚠️🟡` `⚠️🚧` `⚠️☑️` `🔄` `❔`)
  that is agent-actionable now, end the turn quietly. Two kinds of transient
  row are quiescent and do not hold the turn (`#stopquiescentrows`): an
  operator-owned `🙋` row (`🙋📥`, `🙋☑️`, the `🙋` part of `🙋🚧`) once its
  operator-request packet is in `agent:exchange` and its `agent:todo` action
  is open, and a `🟡`/`🚧` row whose claim is heartbeat-fresh (a dispatch
  inside its acknowledgement grace, or a running worker whose last start or
  `queue claim --refresh` is inside the bound). The Stop hook then ends the
  turn and logs `state=waiting_on_claims` (or `waiting_on_operator`). Those
  rows stay live: never strike, prune, or clear them; the operator's answer
  or the worker's report re-enters them. A `🚧` with no fresh claim, an
  unacknowledged `🟡`, and `⚠️🚧` are not quiet waits: refresh a live worker's
  heartbeat, finish it, or continue the lost generation and retry it in this
  turn if continue fails. A frozen `🚧` whose continue already failed
  authorizes a new generation in the same turn (`#transientcloseout`). A
  drainable `📥`, a `☑️` awaiting integration, `🔄`, and `❔` keep blocking a
  genuine turn end; a `📥` that a closed `agent:loop` window holds back is not
  due and does not. The Claude/Grok Stop hook refuses each distinct debt set
  at least once per turn. A recursive Stop over exactly the same refused set
  ends the turn only when none of the rows is `📥`, `🚧`, `⚠️🚧`, or `☑️`.
  The binary finishes a mechanical `☑️` first (the worker response is written
  and the row is struck); a `☑️` that is still visible keeps the turn open
  (`state=reported_open`). `📥`, `🚧`, and `⚠️🚧` keep the turn open
  (`state=inbox_or_running`), except a `📥` that a live claim already holds
  but whose claim marker never projected: it is named and released like a
  dispatch-held row (`#stopunprojectedclaim`). A `☑️` or `⚠️☑️` whose durable
  claim is a running worker that owes no hand-back (it was continued and its
  claim refreshed) is a stale marker, not a report: the refusal names
  `agent-doc queue repair-projection <FILE>`; never stop, freeze, or
  redispatch that worker to clear it (`#stalereportedmarker`). A bare `🚧`
  (no `[#owner#generation]`) that no claim in the ledger and no open cycle's
  selection backs is an orphan marker, typically an inline head answered
  with a `**Deferred:**` note: the refusal names the same repaint, which
  shows `📥` (or `⛔` while a gate holds it); never claim, start, or rewrite
  the row by hand to clear it (`#orphanrunningmarker`). Neither hold is unbounded:
  after 3 consecutive refusals of the same set, the next recursive Stop ends
  the turn with `state=refusal_bound` and a `systemMessage` naming the rows,
  which stay live (`#stoploopcap`). Any other unchanged set logs
  `state=unchanged_debts` and names the rows left live to the operator in a
  `systemMessage` (`#stophookactiveguard`). A closed cycle that captured no
  response still consults this gate before it allows, and does not order
  `/loop` while those rows owe a transition (`#stopnoresponserun`). When no owed
  row can move in this turn, name each one and why in the final answer rather
  than ending on the same refusal again; the rows stay live for the next turn. Explicitly dependency/cap-held rows that are not in that
  set may wait, and subagent completion notifications resume the loop without
  polling or a scheduled re-entry.
- If session-accretion supplies bounded context, use the included `### Re:`
  blocks as prompt-position anchors, not proof that older turns are absent.
- Execute from the planning record. If `execution_scope=plan_backlog_only`, stay
  in plan/backlog capture mode. Otherwise complete the requested repo work before
  persistence or stop on a blocker. Do not keep appending "starting/continuing"
  status prose while the requested work remains undone.

**Draining a free-text queue head — quote it (`#qdeferstrike`).** When you answer a
free-text queue prompt (including one carrying a trailing binary-owned
`[#q-<stable>]`), quote its work text verbatim as a
`> **Queue prompt:**` blockquote at the top of your response. The position-
independent strike (`#ftstrike` / `strike_answered_free_text_queue_heads`) matches
the head's prose against your response's **blockquote** region — a `### Re:` heading
alone is normally not enough, so a heading-only answer leaves the head queued and
the loop churns re-answering it forever. The narrow historical-recovery exception
is a heading that repeats the head's same long underscore-delimited code identifier;
ordinary prose topics, filenames, and short symbols do not qualify. This matters
most when the free-text head sits
*behind* a deferred `[operator-verify]`/`[focused-cycle]` id-head: the leading
consume stops at that deferred id-head, so the **only** path that can strike the
free-text item is the blockquote-matched `#ftstrike`. `do [#id]` heads are
different — they strike by id via `--done <id>` regardless of position and need no
quote.

Preserve any authored semantic ID and any existing q-ID exactly. Do not invent,
move, or rewrite `[#q-…]` yourself: preflight admits missing IDs only from the
current editor-authoritative document through CAS. The q-ID is correlation
metadata, not a `--done` target. A generated `- **Related:** [#id] …` row is inert
and non-ordering; do not treat it like `after=`. Explicit operator bullets nested
beneath generated Response/Choices/Next-action/Action/Related metadata remain
ordinary queue prompts and must be answered normally.

Lead with the outcome and any action the operator needs to take. Give ordered
steps and unordered findings their own Markdown list items. Put details under
the item they qualify as indented subitems. Keep the explanation brief and
retain the evidence needed to verify the outcome.

When a queue response contains a terse salient fact the operator should not
miss in the larger exchange, include it as its own `%% response <snippet> %%`
line in the response. Keep the snippet short and lookup-oriented. Closeout
copies that marker beneath the exact completed queue leaf, adds one compact
bracketed response id (`[#r-<hash>]`) there and once in the exchange response,
keeps the composite response-node identity internal, and adds child comments for
path-like artifacts named in inline code. Do not manually add the response-id
or artifact children; those are binary-owned (`#queueresponselookups`).

**Nested tree leaves (`#nestvector`).** A nested leaf that is its own head —
indented under group labels, not a `#nestedsubprompts` child folded into its
parent — is quoted as the whole nest vector, from the root parent down to the
item: `> **Queue prompt:** root parent: parent: item`. The same vector is the
submitted lineage for `agent:run`, `agent:loop`, `agent:review`,
`agent:backlog`, `agent:icebox`, `agent:github`, `agent:gitlab`, and
`agent:jira`. An id-backed ancestor is its `#id` (`[#vscodecodersmoke]` →
`#vscodecodersmoke`); a free-text ancestor is that row's line; the leaf stays
the item text, including a `do [#id]` line.
A free-text head that owns nested sub-prompts stays the multiline quote
(`> **Queue prompt:** parent` then `>   - child`), not a colon vector. The vector
answers the leaf, not its ancestors. Closeout rewrites a bare leaf quote into
the vector. The prompt submitted for that leaf is that vector plus the entire prompt
tree (`#nestsubmit`): a synthetic queue diff, a plan queue prompt, a direct
run's active-queue diff, and a subagent's submitted prompt. The tree is
context from the parsed queue AST, including a sibling branch that is not on
the lineage path. Read the prompt from `selected_queue_prompts`, never from
the raw `queue_prompts` row list. An answered Waiting-on-you item stays the
work identity, and its submitted prompt names the newest live operator reply
on an `Operator reply to act on` line after the vector (marked
`(latest reply)` in the tree). Act on that reply; earlier replies are context
(`#nestleafselect`). Mid-turn steering for a nested row prints the work as
`prompt: <vector>` and `row: <leaf>`, then the same tree. Act on the `prompt`
line directly. Walk that context as a requirements checklist, but complete
only the selected executable leaf: validate that the leaf's requested outcome
and verification requirements are actually met before reporting it done. If
they are not, state the concrete deferral and leave the leaf live. Once every
leaf has independently passed that check and been struck, the binary strikes
the context parents too; a resolved decision keeps its `[#request-id]` as
provenance while losing the stale `🙋` gate. An example lineage is
`https://github.com/haiven-dev/haiven-api/pull/758: #rebase`. Claims and `--item` use that vector when the leaf is not a tracked directive,
so the same bare `#tag` under another parent is different work
(`#nestlistlineage`). The dispatch list shows the leaf when its text is unique,
and the vector when the same leaf is live under another parent. A short
`--item` leaf that names one live row still claims that row. A short leaf that
names several rows is not a refusal and does not drop any row: `queue claim`
binds the first unclaimed row by its parent lineage, and each other row stays
live for its own `root: …: item`. The subagent
authorization carries the vector either way.
A quote of either the vector or the leaf still answers that leaf. The work
every harness executes is the full prompt vector (`#promptvector`): the
parents are already joined to the leaf. Act on that text directly. Do not
reduce it to the leaf and do not rebuild the parents from the prompt tree.
The tree is context only. Do not quote the tree as the queue prompt. An echo
of the vector or the leaf still answers that leaf; an echo of the tree does
not. A nested child that begins with
`Include #subagent:` is release context for that quote, not a sub-prompt: the
quote does not strike the row while any named include is still an open queue
row (`#ftstrike`, `#nestedechostrike`).

**Quoting a free-text head you are NOT finishing this cycle (`#deferstrike`).** The
quote alone reads as "answered" and strikes the head. To keep it queued, follow the
`> **Queue prompt:**` quote with a paragraph that opens with the bold lead
`**Deferred:**` (any `**Deferred…**` lead, such as `**Deferred, not done:**`,
counts) and says what it waits for. Plain phrasing such as "not done yet", "keep
this head open", "dispatched to a subagent" or "waits for" in the quote's paragraph
is also read as a deferral, but the bold lead is the contract.

**Claimed heads (`#claimstrike`).** A worker claim (`agent-doc queue claim <FILE>
--item "<head>" --owner subagent:<label>`) says who owns the work; it does not keep
a quoted head queued. When a subagent finishes a claimed free-text head and you echo
it as `> **Queue prompt:**` with no deferral, finalize strikes the head and releases
its claim in the same closeout, and preflight's residue strike does the same for an
echo already committed. You do not need `agent-doc queue release` first. While the
worker is still running, quote the head only with a `**Deferred:**` paragraph (or do
not quote it): the claim stays, and the pre-write gate does not demand evidence for a
claimed head this cycle selected. `do [#id]` heads complete by `--done <id>` whether
or not they are claimed.

That exact echo is the **only** evidence a claimed head accepts
(`#ftstrikeclaimedmention`). A status response may name claimed heads freely:
mentioning a claimed head, quoting its macro body, putting it in a
`### Re:` heading, or quoting it without the `**Queue prompt:**` label strikes
nothing. The closeout's leading-head consume never takes a claimed head on the
closeout alone, and the binary never inserts its own `> **Queue prompt:**` echo for
one. Separately, a macro head such as `#gh-fix <url>` is answered by its expanded
macro body only when the response also contains the head's own argument (the URL),
so one quote of a shared macro body never answers every head that uses the macro.

**Annotated `#id` heads are operator steering — answer the annotation (`#qheadannotation`).**
The canonical backlog-mirror head is `do [#id]`. When the operator appends their own
text to it — `do [#id]: can the *.h files be generated too?`, `[#id] and keep the old
API` — that text is a directive for the **current** turn in its own right, not
decoration, and it applies whether it was there at preflight or typed onto the head
mid-turn. Preflight surfaces it as `queue_head_annotations: [{id, annotation_verbatim}]`
with `queue_head_annotation_guidance`. Do the backlog item **and** answer the
annotation in the same response, quoting it as:

```markdown
> **Operator note:** can the *.h files be generated too?

<your answer>
```

Quoting the whole head in the `> **Queue prompt:**` echo is **not** an answer (that
is exactly how the sdk.md question was consumed unanswered on 2026-10-02). An
id-completing closeout (`--done <id>`) checks the live head: if its annotation has
no `> **Operator note:**` quote followed by answer prose, the pre-write gate fails
closed and nothing is captured — add the answer and retry. If an annotation only
appears after the response was captured, the consume does not drop it: the head is
consumed by id and the annotation is re-queued verbatim as its own free-text line
right after it. A bare `[#id]: note` (no `do`) is inert prose, i.e. an ordinary
free-text head answered through the `#qdeferstrike` quote above.

**Deferring an annotated head (`#annotateddeferstrike`).** Deferral does not waive
the annotation answer. For an annotated head you are not finishing this cycle
(`do [#id]: note`, `[#id]: note`, or a free-text head carrying an operator note),
write the three parts in this order, each its own paragraph:

```markdown
> **Queue prompt:** do [#id]: Test yourself

> **Operator note:** Test yourself

**Deferred:** dispatched to a subagent (claim `subagent:label`); it reports back with ...
```

The `**Deferred:**` paragraph is both the answer prose for the operator note and
the deferral of the head: the deferral scan skips `> **Operator note:**` quotes
that follow the echo, so the head stays queued and its claim stays held. A
deferred id-backed head is then consumed only by an explicit `--done <id>` (or
`--pending-gate`/`--review-resolve`); its `### Re: #id` heading or the prompt
diff no longer completes it. Without the `**Deferred:**` lead the same shape
reads as answered and the head is consumed.

A queue head that references one or more registered `#preset` names is a macro
head, not ordinary free text, including composable forms such as `#gh-fix URL`.
Address every resolved macro expansion supplied by preflight. The closeout gate
matches response evidence against those expansions, so a literal `#preset` or
`[#preset]` queue-head quote is optional.

**Goal-like review macros close on their terminal condition, not on one phase
effect (`#reviewloopterminal`).** When a resolved macro owns a review → fix →
fresh-review loop, posting one review does not complete the queue row. If that
review has any actionable finding:

1. Keep the coordinator-owned macro row live. Put `**Deferred:**` immediately
   after its queue-prompt echo and state the next dependency; the binary also
   treats explicit non-clean/actionable-review prose as a fail-closed deferral.
2. Materialize the fixer as an immediate dependent effect with
   `agent-doc queue follow-up <FILE> --id <origin-queue-id> --after <origin-head>
   --item "<fixer-preset invocation>"`. Claim, spawn, and start that new row in
   the same coordinator cycle under the normal subagent protocol. Do not leave
   the dependency only in response prose or backlog.
3. After the fixer publishes, fetch the new exact remote head and dispatch a
   fresh independent reviewer. A review of the old head, or a review by the
   fixer, cannot satisfy the macro.
4. Close the original row only when the macro's latest terminal check is a
   fresh independent review of the unchanged current remote head with zero
   actionable findings and every other terminal gate the macro names is clear.

The goal/macro must identify the fixer macro and its required arguments. If it
does not, keep the row deferred and ask for that missing contract instead of
inventing an effect.

**A `/goal` macro that declares final states closes only on one
(`#goalpresetterminal`).** When the resolved macro (document or
`.agent-doc/project.md`) is a `/goal` whose body says "Your final message must
begin with exactly one of these lines:" followed by list entries such as
`` - `REVIEW-CLEAN ...` `` and `` - `BLOCKED ...` ``, the binary derives those
tokens and enforces them; this replaces steps 2–3 above for that row:

1. `agent-doc queue report-complete` checks the worker's hand-back. If it does
   not begin with a declared final state, the binary records the hand-back,
   requeues the exact attempt, and keeps the SAME row open; no completion cell
   is written and no follow-up row is added. Claim, spawn, and start that same
   row again in this coordinator cycle. Its `queue brief` / dispatch
   authorization carries the previous hand-back (delivery worktree and
   remaining findings) under "Prior goal-loop attempt" as data, not
   authorization.
2. Closeout, the preflight catch-up strike, and the session-check residue gate
   strike the row only when the latest response cell for its echo carries a line
   that begins with a declared final state (`REVIEW-CLEAN <url> base=<sha>
   head=<sha> cycles=<n>`, or `BLOCKED <action> ...`). Restate the worker's
   final-state line in that cell. A posted review, a pushed fix, or prose such
   as "looks clean" keeps the row live. `**Deferred:**` and the other deferral
   guards still veto a final-state line.

**An unfinished prompt stays open (`#promptpressure`).** A hand-back that does
not finish the prompt is not done. A prose blocker in `agent:exchange` does not
complete it: `queue report-complete` requeues the same row, and the next worker
must finish the prompt or return only the review structure. A real blocker is
that structure, hoisted to the front of `agent:review`, which the default
template places ahead of `agent:exchange`:

```
<!-- agent-doc:prompt-blocker -->
- [/] [#<id>] <incomplete work, one line>
  - **Complete by:** <exact step that finishes the work>
  - **Prompt:** <exact one-line queue prompt>
<!-- /agent-doc:prompt-blocker -->
```

The incomplete work and how to finish it are the review item. Do not bury them
in exchange prose. While the item is open the row stays visible and is not
dispatched; claim refuses it. Mark the review item done to release the row,
then finish the prompt.

**A required pull request is created before close (`#closepressure`).** A queue
head that says to open or create a pull request, or that starts with `Setup` /
`Set up` and names a workflow, pull request, or merge, is not done when the
response cites a pull request that already existed. Closeout fails and the row
stays open until the response shows the pull request this turn opened.
`**Deferred:**` and the review structure above remain the ways to leave it
unfinished on purpose.

An in-progress marker on a free-text head records selection, not completion
(`#bugautostruck`). It never replaces the exact `> **Queue prompt:**` evidence.
If the response does not actually quote and answer that head, closeout must leave
it active even when the marker was added earlier in the cycle.
When a selected head enters the live queue after the pre-turn baseline, durable
cycle-state selection plus an exact current-response quote and answer prose
allows the same atomic closeout to consume it. The visible marker alone is not
authority. This prevents the next Stop hook
from reopening work the just-committed response demonstrably completed; neither
the marker nor macro-expansion wording is sufficient by itself.

**Already-complete or backlog-tracked free-text heads auto-strike (`#qftbklgstrike`).**
Separately from the exchange-answer strike above, preflight queue maintenance
auto-strikes a live free-text head when a deterministic scorer proves the work is
already captured elsewhere — either it is already complete (a matching `agent:done`
item) or a backlog item already addresses it (a matching active `agent:backlog`
item) — even with no exchange answer for it. The head is struck in place and
annotated `— auto-struck: completed by #<id>` or `— auto-struck: tracked by backlog
#<id>`; it is never deleted. The match must clear a conservative threshold (a near
restatement of the tracked item), so an unrelated operator prompt is never struck:
you do not need to do anything to trigger or avoid this — a genuinely unanswered,
unrelated head always survives. id-backed heads are unaffected (they strike by id).
An operator reply is never a candidate (`#strucknoresponse`): a nested row (typed
under a queue or decision row), a question, or a short decision answer such as
`Apache-2.0` gets a response, never a completion strike. A done match must be an
item of this document's own done list or archive whose own line states the head.
Every strike writes an abbreviated `**Response [#r-…]**` tree (Summary, State)
under the struck row, so no strike is bare. `session-check` warns
`struck operator prompt has no response (#strucknoresponse)` for a struck reply or
struck question that nothing answers, naming its line: answer it in the cycle (a
response under the row), or tell the operator to un-strike it. Never un-strike or
rewrite operator text yourself to clear the warning. Queue sync first
attaches the completion cell that names a struck question as that row's
Summary (`#struckquestionprose`). A question is a sentence-ending `?`,
including when more prose follows it. A struck question that a completion
cell names, but that no single cell answers (several different bodies),
stays bare so a later sync can still project the answer. A single-line
struck question that nothing names gets a response that says the strike does
not decide it and has no State line, plus an exchange record for that
response id (`#strucknoresponse`). When a completion later names a question
that already has that generated gap, sync removes the gap (only when nothing
is nested in it) and projects the answer. That sync-written answer has no
Timestamp row, and the generated Guidance of the rows above it (a live
reported parent included) is re-rendered from the tree. A live row's Guidance
is re-rendered only when all of it is generated, so text the operator typed
after it stays.

The `#ftstrike` pass is **conservative about in-flight edits (`#qstrikeexplain`)**: it
strikes a free-text head only when that head was present in the stable pre-turn
baseline (the preflight baseline), or durable cycle state proves preflight
selected that exact head and the current response exactly echoes and answers it.
A head that first appeared in the live buffer *this* turn — a line the operator
is still typing — is **never** same-cycle struck merely because it has a visible
marker or fuzzy-matches a quoted prompt; it defers to the cycle that
actually answers it (editor-wins, consistent with `#queue-user-edit-overwrite`). So
quoting a queue head you did not intend to drain cannot strike a line the operator
is mid-authoring.

**Response header format (template mode):** use `### Re: topic` markdown headers —
**not** bold (`**Re:**`). The `(HEAD)` boundary marker requires real headings. Use
h4–h6 for sub-sections within a response.

**Model attribution and timestamp (`#timestampresponseheader`):** always append the
resolved model short name and the response timestamp after a spaced em dash,
joined to each other by a spaced middle dot:
`### Re: topic — opus-5 · 2026-09-11T23:45-04:00`. Use `preflight.agent_model` if
non-null (from frontmatter); otherwise use your own model identity. Never use the
harness label (`codex`, `claude`) as the model name, and never omit it. The
timestamp is local time with its UTC offset, `YYYY-MM-DDTHH:MM±HH:MM`, taken when
you begin composing the response; if you genuinely cannot resolve a clock, emit the
model alone (`### Re: topic — opus-5`) rather than a dangling separator.
The agent authors this attribution from the preflight contract; the production
write path preserves the complete heading through
`agent_doc_template::response_materialization::canonicalize_strict_closeout_response_heading`.

**The heading must contain exactly ONE spaced em dash.** That is why the timestamp
joins the model with ` · ` instead of a second ` — `. Four parsers read this
heading and they do not agree on which dash bounds the attribution: three take the
FIRST (`response_prompt_target_from_re_heading`,
`queue_response::response_heading_topic`, `response_replay::normalize_replay_topic`)
while `transient_markers::strip_re_heading_attribution` takes the LAST via
`rfind(" — ")`. A second em dash leaves the model name behind on the strip path,
and because that strip backs `normalize_post_commit_re_heading_drift` — the
comparison that lets an attributed heading match an unattributed one — the residue
reads as permanent heading drift on every committed response. The format is owned by
`agent_doc_turn::response_text::response_heading`; the cross-parser property is
pinned by `a_timestamped_heading_reads_the_same_through_every_parser`.

**Response checkpoints and sealing:** stream incomplete progress only to the
harness console. A standalone conclusion that remains useful before closeout may
be written with `agent-doc salient-checkpoint <FILE>`. The binary structurally
validates the complete Markdown body and upserts one cycle-scoped
`Live response (not final)` node. It is not answer evidence and does not consume
queue/backlog work or commit. After each complete `### Re:` section (balanced
fences and component markers), the harness may persist the cumulative response
with `agent-doc response-checkpoint <FILE>`. The binary replaces the
uncommitted response tail in Lazily; it does not consume queue/backlog work or
commit. A final response removes any live-response node for the cycle.
Turn-end `agent-doc respond` asks the binary to resolve those closeout mutations
and commit exactly once (`finalize` remains an alias). See
[streaming-checkpoints.md](streaming-checkpoints.md).

**`#agent-doc-bug` plan proof:** if the prompt contract requires a plan, create
the plan file before closeout and cite every plan path. If
`execution_scope=plan_backlog_only`, create plan/backlog items and explain the
deferred implementation boundary instead of editing code.

## Step 1b — Update backlog (template mode)

Mutate `<!-- agent:backlog -->` (or legacy `agent:pending`) only through granular
`agent-doc write` flags: `--backlog-add`, `--done <id>`, `--backlog-edit
"id=text"`, `--backlog-reorder`, `--backlog-gate`, `--backlog-ungate`,
`--review-add`, `--review-edit`. Full-replace via `<!-- patch:backlog -->` /
`<!-- patch:review -->` is rejected; see [pending-ops.md](pending-ops.md). For
`<!-- agent:icebox -->`, use granular `--icebox-add*` flags.

Completed/reaped items live under canonical `<!-- agent:done -->`; legacy
`agent:backlog-done` and `agent:pending-done` tags require `agent-doc migrate`.

**Backlog capture rule:** if the response creates concrete follow-up work, add it
to `agent:backlog` in the same cycle. Before choosing placement, compare its
urgency with the existing queue head (#lzfollowupqueueorder):

- Plain `--backlog-add` deliberately prepends. Use that default when the new
  follow-up is more urgent or more task-relevant than the work already queued.
- During an active drain, a merely adjacent, equal-priority, or lower-priority
  follow-up must not preempt the existing head. Keep the cheap add operation, but
  pass `--backlog-queue-placement append` so the queue mirror puts it after the
  work the operator already ordered.
- When extending an ordered batch, use `--backlog-add-after <id>` or
  `--backlog-add-before <id>`. Those explicit anchors determine both backlog and
  queue-mirror order; `--backlog-queue-placement` applies only to an unanchored
  plain add and does not override them.

If the item is only a recommendation, include `[recommended]`.

**Cross-document backlog rule:** if a macro or user instruction names
another backlog file, add the item to that target with `--backlog-add-to
<target-file> "<item>"` on the final `agent-doc respond` command. Do not satisfy
an explicit target by running `--backlog-add` against the current session
document. If the target is missing or lacks a backlog component, stop on the
binary error and report the blocker.

**Plan-backed backlog items:** create the plan file first and include that exact
plan file path in the backlog text. For multi-phase implementation work, prefer
one backlog ID per actionable phase (for example `#crdtrespfx1`, `#crdtrespfx2`)
instead of one parent ID that gets repeatedly `--backlog-gate`d after partial
progress; keep the parent plan file as context, but queue and close out concrete
phase IDs.

**`do #id` closeout rule:** when the user directs `do #id ...`, record the backlog
outcome before persistence: `--done <id>` if completed, `--backlog-gate <id>` if
code-complete but awaiting review/external validation, or explain concretely why
it stays open. `session-check` enforces the `pending_done_guard`; projects may opt
into `review_done_guard` when review must precede done.

**Complete over gate.** Default to `--done` — finish the work this cycle. Gating
to `agent:review` is exceptional, only for work genuinely blocked on something the
turn cannot do (live editor/pane verify, external approval, CI outage), and the
item must name what unblocks it. `[operator-verify]` is metadata, not proof of a
gate: an item with remaining agent-executable steps belongs in `agent:backlog` and
may retain the tag. When a review gate clears but work remains, use
`--backlog-ungate <id>` (and `--backlog-edit` if needed), not `--review-edit`, so
the same id becomes actionable again. Unblocked follow-up goes to `agent:backlog`,
not `agent:review`. Keep `agent:review` small (target < 10); convert stale/satisfied
gated items to `--done` or actionable backlog items rather than letting them
accumulate. See [pending-ops.md](pending-ops.md) for the full review-discipline
rule.

## Step 1c — Reconcile and record operator TODOs (template mode, `#operatortodo`, `#todosyncaudit`)

`agent:todo` records concrete actions that the operator, rather than the agent,
must perform. When the work creates one, add one brief checklist item
in the same cycle. Start with the action and keep only the context needed to act:

- Prefer a compact reference to an existing `agent:review` or `agent:backlog`
  `#id` over restating that tracked item's description.
- A draft file path is a valid reference. Publishing an unpublished draft is the
  canonical example: `- [ ] Publish draft docs/launch-note.md`.
- A reference does not change ownership or scheduling. Agent-runnable work stays
  in `agent:backlog`; a human gate stays in `agent:review`; `agent:todo` only
  records the operator action.

**Audit every open todo every cycle.** Preflight emits one
`todo_sync_required` signal per open item, including standalone prose with no
tracked-work link. Compare each item with the document, this cycle's results,
and any authoritative external receipt already in scope. If the action is
finished or moot, include `--todo-done <selector>` in this same closeout. A
moot item is completed, not silently left open; use `--todo-remove` only when
the item was invalid or cancelled and preserving it as checked history would be
misleading. Leave an item open only when a concrete operator action still
remains. This is proactive reconciliation: do not wait for the operator to
check the box or mention the stale item, and do not limit the audit to
`linked_work_resolved` / `cited_work_resolved` signals. When evidence is
uncertain, preserve the open item rather than guessing.

**Annotate the pull request that closes the item (`#prannotate`).** When you
open a pull request for an open `agent:todo` or `agent:backlog` item, or you
add that item while the pull request already exists, put the pull request URL
on the item in the same closeout (`--todo-edit` or `--backlog-edit`). Do not
wait for the operator to ask, and do not check the item off only because the
pull request exists. Preflight repeats a `closing_pull_request` signal, naming
the item and the URL, until the item text cites that URL.

Record it with the closeout flag `--todo-add "<action>"` (repeatable), for
example `agent-doc write --commit <FILE> --todo-add "Verify [#gate1] in a live pane"`.
The binary appends `- [ ] [#<id>] <action>`, creates `agent:todo` when the
document has none (right below `agent:backlog`), keeps every existing checklist
item, and skips an action that is already listed. A missing `agent:todo`
component is never a reason to skip the TODO.

**Todo ids (`#todoids`, `#todoaddidhijack`).** Every todo you add carries an
own id that is its OWN identity: your explicit `id=<id> ` always wins, else the
binary mints one. A todo never takes the id of an open `agent:review`,
`agent:backlog`, or `agent:icebox` item, and a `#<id>` citation in the action stays a
reference. To surface a decision on a tracked item, cite its id in the action:
when the action cites exactly one open tracked item the binary links the todo
to it with the canonical source locator — the example above becomes
`- [ ] [#t1a2] Verify [#gate1] in a live pane (source: agent:review [#gate1])`
— so checking the box reports the prerequisite done and resolving the item
checks the todo off. A second add without `id=` for an item an open todo
already links is a no-op (edit it with `--todo-edit` instead). `id=<id> ` is
refused when an open tracked item already owns `<id>` (pick a new todo id and
cite the item) and when `<id>` is already resolved. Prefer
`--todo-add` over `patch:todo` for new items because it expresses the identity
directly. A strict closeout still assigns an own id to an id-less `patch:todo`
row before commit (`#todoidcloseout`); the committed row never waits for the
next preflight. Preflight audits explicit and implicit
legacy rows that identify exactly one open tracked source, reports them as
`legacy_source_unqualified` in `todo_signals`, and appends the canonical source
locator through the live-editor/detached-disk authority path behind the typing
gate (`#todocontextmigration`).

**The operator finishes a todo by checking its box.** `- [x]` in the editor is
the done signal; no agent turn is needed and no agent write may undo it (a
`patch:todo` carrying the item open keeps it checked; only `--todo-reopen`
unchecks). Preflight reconciles it in `todo_signals`:

- `operator_done_review_open` — the operator checked the todo for an open
  review gate: read any operator note, then resolve the gate this cycle
  (`--review-resolve <id>`) or record the follow-up. The binary never resolves
  a gate from a checkbox.
- `operator_done_backlog_open` — the operator prerequisite for a backlog item
  is done; treat it as unblocked (`--backlog-ungate <id>` when gated).
- `operator_done_icebox_open` — the operator made the decision a todo
  surfaced for a parked icebox item: read any operator note, then act on it
  this cycle (`--done <id>` to drop it, move it into active work, or record
  the follow-up). The binary never moves or closes parked work from a
  checkbox.
- `linked_work_resolved` — the todo's own id is resolved work; the next
  closeout with tracked-work flags checks it off automatically
  (`[todo] auto-done`); also include `--todo-done <id>` now so this closeout
  expresses the reconciliation explicitly.
- `cited_work_resolved` — every tracked item the todo cites is resolved; check
  it off with `--todo-done` only if the operator action itself is finished.
  These are never auto-completed.

**Mark it complete when it is finished or moot (`#tododone`,
`#realtimetrackedcompletion`).** When evidence proves a tracked item finished,
run its standalone lifecycle command at the next safe tool boundary instead of
waiting for the final closeout; `agent-doc backlog <FILE> done <id>` also
reconciles the linked todo. When a standalone operator action becomes done or
moot without a tracked-work transition, include `--todo-done <id>` in the next
available tracked-work-only checkpoint or closeout. The selector is the item's
own `[#id]`, a `#id` the item cites (`... (#gate1)`), or its exact text, so
operator-written items without an id work too. The binary flips `[ ]` to `[x]`
in place (position, id, and text kept; a repeat is a no-op) and folds any
duplicate copy of the item. Never complete a todo by appending a second
`- [x] ...` line — that leaves the open original behind. Related flags:
`--todo-edit "id=new text"` (keeps id/state/position, e.g. to add a completion
note), `--todo-reopen <id>`, and `--todo-remove <id>` for an item that no longer
applies. Checked items stay in `agent:todo` for the operator to prune.

`<!-- patch:todo -->` also works and also creates a missing component, but it is
a guarded replacement: reproduce every existing checklist item plus the brief
new or updated item. Never use it to prune operator TODOs; the write path
rejects any replacement that lowers the checklist-item count.

When a closeout opens an `agent:review` gate that `agent:todo` does not mention,
the write prints `[todo] advisory (#operatortodo)`. If that gate waits on the
operator, add the TODO next cycle (`--backlog-only --todo-add ...` for a
tracked-work-only closeout); a gate waiting on CI or a third party needs none.
A response that presents a blocking `[#subagent-operator-request-<unique-id>]`
packet owes a same-id todo (`#wayposttodo`). The binary derives it from the
packet's `request:` and choices unless `--todo-add` already supplies
`id=<request-id>`, and links its `queue_item` with `🙋 [#request-id]`
(`[todo] blocking operator request packet (#packettodo)`).
Preserve the canonical shape when copying the packet into exchange: the bare
marker line, emphasized-key list fields, the `queue_item`, `request`, and
`context` values as a nested list beneath their key bullet (the context as
short one-fact bullets), any `recommendation:` row, and choices nested below
`- *choices:*`. The parser
keeps historical inline-value and plain-key packets readable.
Every operator ask in the response needs its own todo: an explicit request
(`Say \`post\``, `needs your ok`), an unpublished draft path, and each item of
a bolded residual-work list (`**Still stale:**`, `**Also stale:**`,
`**Not done:**`, `**Still open:**`, `**Open:**`, `**Remaining:**`). Add one
`--todo-add` per ask that `agent:todo` does not already hold; one add does not
cover a whole list. Otherwise the write prints `[todo] advisory (#operatortodo):
this closeout response leaves N operator actions pending ...` quoting each ask
no todo matches (GH #318); record them next cycle.
When a realtime or closeout mutation resolves work (`backlog ... done`, `--done`,
`--review-resolve`), an OPEN todo that owns that id is checked off in the same
mutation (`[todo] auto-done`); one that
only cites it gets `[todo] advisory (#tododone)` with the exact `--todo-done`
command — if the operator action is finished, run it next cycle.

**Queue heads that name a todo (`#sdktododone`).** When the operator queues a
todo's own id (`[#tdrename]: rename to sdk-dev`, `[#tdgo]: go ahead`) and you
finish that work, close with `--done <id>`: it checks the todo off in place
and strikes the head in one transaction. Never hand-patch the box. When the
head only asks a question about a decision todo, answer it and leave the todo
open; do not pass `--done` for it. A todo's own id is its leading `[#id]` or
bare `#id`; `--todo-edit` keeps either spelling.

**Id-less todo rows get ids after preflight (`#todoidbackfill`).** A row the
operator typed by hand, or one an older write left without an id, gets an own
id from the background reconcile the next preflight dispatches (ops.log
`todo_id_assigned`), or at the next strict closeout. A row citing
exactly one open review/backlog/icebox id reuses that id. When the operator reports
the action done, close the row by that id (`--todo-done <id>`); never append a
checked copy.
