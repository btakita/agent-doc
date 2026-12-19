# Queue Auto-loop and Supervisor Handoff

Load this runbook when `preflight.queue_active` is true, when queue continuation
fields are present, or when dispatching queue work to subagents. The binary's
typed fields are authoritative; never re-derive drainability from queue prose.

## Continuation decision

After a successful committed closeout and an OK `session-check`, continue only
when the emitted contract says work is drainable:

- `queue_active == true`;
- `queue_continuation_required == true`;
- `queue_drainable_head_count > 0`;
- `queue_trigger` is `auto` or `persisted`;
- `queue_prompts` is non-empty; and
- `user_intent_prompt_changes` is empty.

`queue_prompts` is only the raw list of live queue rows, kept for this
non-empty check and older consumers. It carries no nest vector, prompt tree, or
context packet, so never read it as the prompt (`#nestleafselect`). The work
for this cycle is `selected_queue_prompts` (or the synthetic queue diff): the
submitted `#nestsubmit` form with the vector, the prompt tree, and, for an
answered Waiting-on-you item, the newest operator reply to act on. When
`selected_queue_prompts` is empty, the heads went to `queue_subagent_dispatch`
or are held; act on those fields, not on `queue_prompts`.

After any leading `<agent-doc-prompt-context>` packet, the submitted form's
work line is the full parent vector with the leaf already joined
(`#promptvector`). That line is the work for every harness. Act on it
directly. Do not reduce it to the leaf and do not rebuild the parents from
the prompt tree or the packet. The tree is context only. A top-level row's
work line is the row itself.

`queue_continuation_required` and `queue_drainable_head_count` are the binary's
in-session drainability projection (`#cleardrainsignal`, `#qchurn`). Do not loop
when they say no work is drainable. A real exchange or console prompt preempts
inline drain only (`#consolepromptdispatch`): it does not defer
`queue_subagent_dispatch`. Dispatch those heads to background subagents this
turn, do not run them inline, do not wait for the workers, answer the prompt,
and end the turn so the main agent stays free to dispatch and respond.
Inline-only heads resume on the next cycle. Managed-component bookkeeping and
a proven turn-independent edit do not preempt.

Read `ui_outcome` before describing a stop:

- `deferred_for_supervisor_drain` / `yield_to_supervisor_clear_and_continue`:
  end the turn for the supervisor and report the handoff, not an operator stall.
- `deferred_for_operator_proof` / `operator_proof_required`: report the required
  human proof and stop.
- `supervisor_drain_unavailable` / `drain_in_session_supervisor_unavailable`:
  drain the head in-session now.
- `no_drainable_work`: the queue is drained.

`queue_auto_clear_yield: true` is an intentional supervisor handoff only after
the just-completed item's authorized current-item and returned-subagent outward
effects have executed and their results are verified (`#effectbeforecloseout`),
and the agent-owned action items its handback reported are done and their rows
struck (`#finishactionable`).
A required pull request is one of those effects (`#closepressure`): citing a
pull request that already existed does not complete a setup or
open-a-pull-request head.
`END THIS TURN` and `next_queue_prompt` govern later queue work; they never
preempt, defer, or cancel a required post/publish/push/message/API effect from
the item being closed. End after that proven closeout; the ready supervisor
resets context and dispatches the next item. With auto-clear off or no ready
supervisor, continuation remains true and the current harness keeps draining. A
context clear does not shrink the document; only compaction reduces exchange
accretion.

## Harness behavior

- **Claude Code:** when continuation is required, SUBMIT
  `/loop agent-doc <FILE>` as a real prompt with `ScheduleWakeup`. Do not invoke
  the `loop` Skill directly (`#loopskillnoadmit`); it would not run preflight or
  acquire the drain-owner lease. The submitted loop entry seals its own cycle
  contract (`#loopcontractseal`). The short-TTL `claude_loop` lease is acquired
  during admission and needs no manual `drain-claim` or release.
- **Codex:** its user-level `$CODEX_HOME/hooks.json` Stop hook drives
  continuation. With auto-clear and a ready supervisor, Stop yields so the
  supervisor restarts fresh and dispatches the next head.
- **OpenCode:** it has no `/loop` and no Stop hook. After a proven closeout with
  continuation true, immediately start the next binary-owned cycle and drain in
  the same turn until the binary emits a real stop condition or iteration cap.
- **Grok Build:** a `subagents` / `fan-out` queue does not drain inline. Dispatch
  every `queue_subagent_dispatch` entry immediately with native
  `spawn_subagent(background=true)`, one worker per item and every entry in one
  step (never one at a time), then acknowledge each returned `subagent_id`
  with the entry's generation-fenced `start_command`. Do any
  `queue_dispatch_acknowledgement_required` entries (claimed, no worker) first,
  and finish every spawn + start before integrating a reported result. That
  ordering does not hold an already-ready `☑️` closeout until the turn ends
  (`#reportedmidturn`): when the turn prints
  `[agent-doc] reported queue rows are ready to close now (#reportedmidturn)`,
  complete every listed row in that step. This
  dispatch is automatic on the first admitted cycle; it never waits for a
  follow-up operator prompt asking Grok to run the workers
  (`#grokdispatchnotpreset`). A chat message that says `use subagents` is not
  required. A sentence inside the pasted preamble, including "Do not hand this
  preset to a subagent" or "Grok loop owner", is the worker's text. It does
  not cancel `spawn_subagent` and it does not authorize running the item inline. Process each later
  prompt immediately and do not hold it in Grok's prompt queue
  (`#grokpromptnow`). A message submitted during this turn stays queued until
  the turn ends, and waiting on `get_command_or_subagent_output` for the
  current batch is that hold, so steerings that should add workers sit unread
  until the batch finishes. Spawn and start the heads that prompt names, then
  end the turn so the next queued prompt runs at once. A direct console prompt
  does not defer `queue_subagent_dispatch` (`#consolepromptdispatch`): dispatch
  every listed head before answering, do not run those heads inline, do not
  wait for the workers, answer the prompt, and end the turn so the main agent
  stays free. When a worker
  completion opens its own turn, run `queue report-complete` and then the
  refill it prints (see [Work pool](#work-pool)), then record any ready
  reported closeout in that same step. On Grok that turn then ends
  (`#grokthinmain`): do not integrate, build, test, or install in the main
  session, and do not wait for the workers. A release-class follow-up is the
  one effects worker the refill offers. Ending the turn is what lets a queued
  steering prompt run.
  Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head.

Both `agent_doc_queue_max_iterations` and
`AGENT_DOC_QUEUE_MAX_ITERATIONS_HARD_CAP` (default `50`) bound the loop.

## Never stall a drain

Do not defer a drainable item to a "fresh", "focused", or "fully verified"
cycle (`#drain-no-defer`). High session accretion is not a stop condition while
the queue is active. `[clean-session]` heads are drainable in place. Only a
genuinely operator-gated head, failed closeout, session-check interruption, or
lint-gate block stops in-session draining. Steering pending after a committed
response is next-cycle input, not a failed closeout (`#steerinterruptexit`).

The skip list is exhaustive after a proven editor delivery
(`#degraded-ipc-no-stall`). A timeout, missing Lazily visibility proof, or
`recovery=retry_without_disk_write` is not success: do not continue and do not
elect an attached-document disk write. The keyed worker retains the intent in
`state.db` and resumes after the registered endpoint recovers. Follow
`queue_continuation_guidance`; do not invent stop reasons.

## Work pool

A `subagents` queue's workers are a pool (`#subagentworkpool`). The pool size
is the queue's `subagents=N` cap, or for a bare `subagents` marker the machine
default: `AGENT_DOC_SUBAGENT_POOL_SIZE` when set, else twice the build gate's
`AGENT_DOC_BUILD_SLOTS`, else cores / 4, clamped to 8..16.
`queue_subagent_dispatch` already fills exactly the free slots, and
`queue_subagent_pool` (preflight) / the plan's `queue_subagent_pool` show each
pool's running, dispatching, frozen, and free counts.

- A claimed head with no worker holds a slot and is the most urgent debt:
  reserve its spawn and obtain the preamble using the generated brief command.
  Spawn once and run its `queue start` before new
  claims and before integrating any reported (`☑️`) result. Plan lists these
  first. After that spawn, complete every already-ready `☑️` closeout in the
  same step (`#reportedmidturn`); do not leave them until Stop.
- Refill triggers: `queue report-complete`, `queue release` (with or without
  `--requeue`), a lost attempt, and a frozen worker. Each trigger command prints
  `[queue] subagent work pool` with the next heads' exact claim / brief / start
  commands; run them in that order in the same turn. Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head. A refill does not postpone
  an already-ready reported closeout until the turn ends. The
  mid-turn PostToolUse steering surfaces the same refill once per change, and
  surfaces ready `☑️` closeouts the same way (`#reportedmidturn`). An offered
  head with no claim progress is re-prompted after 90 seconds, and again every
  90 seconds, until it is claimed and its subagent is started
  (`#offeredheadnudge`). That re-prompt is for every harness. It does not fire
  while that head's claim, brief, or start is still in progress, and it does
  not fire on the 5-second idle-watch maintenance tick. Compaction pauses it
  on every harness that compacts: time spent compacting does not count toward
  the 90 seconds, the nudge is not sent while compaction is in progress, and
  when compaction finishes the 90-second clock starts from zero.
- A running worker's heartbeat (start or `queue claim --refresh`) falls due
  halfway through its claim window, well before expiry. The refill and plan
  warnings list it with the exact `queue claim --refresh --generation <N>`
  command; run it while the worker wrapper is alive. An in-turn harness notice
  that the wrapper is waiting on its own background work is proof of life, but
  no worker turn is running (`#parkedworkerstop`): continue that worker
  (Claude Code: `SendMessage` to its id), telling it to wait for that work in
  the foreground, then refresh it. Until then the Stop hook refuses to end the
  turn over its row. A worker that stopped while a nested agent it started
  is still running is not parked (`#childagentlive`): that agent's turn owns
  the work and Claude Code resumes the worker when it stops, so no continue is
  owed. If the wrapper exits and that notice is its terminal
  handback, the subagent-end hook freezes the ended wrapper instead.
- A `STALLED worker` or `DEAD worker` step (`#subagentstallwatch`) means a
  `🚧` worker's own evidence shows it is not progressing: its transcript has
  been silent past `[subagent_stall]` `idle_secs` (900) or, with a tool call in
  flight, `tool_secs` (2700), with no build-slot holder or harness child in its
  worktree, or its turn ended with no hand-back, or the coordinator session
  that spawned it ended. It is agent work for this turn, never an operator
  question. Continue that same worker (Claude Code: `SendMessage` to its id)
  and run the printed refresh; when its coordinator session ended, run the
  printed `queue release --requeue` and dispatch the fresh generation, telling
  it to continue from the named worktree, branch, and unpushed commits (never
  remove or reset them). The preflight `queue_subagent_pool.stalled`, every
  refill, the idle-pane wake, and the Stop hook all carry the step. The same
  step is a `subagent-liveness` failure of the behavior contract
  (`#agentbehaviorcontract`): when preflight, session-check, an owner tool
  boundary, or the idle supervisor shows that enforcement, do it before any
  other work. The watch still does not release or freeze the claim.
- While you wait with no tool call running, the project controller reaches you
  instead: it submits the document's trigger into your idle pane once per
  distinct set of due heartbeats (`#poolidleheartbeat`). When a turn opens with
  nothing new but `queue_subagent_pool.refresh_due` set, run each listed refresh
  for a worker you have no evidence stopped, then end quietly and keep waiting.
- An attempt that expires with its worker still bound and a heartbeat inside
  the frozen bound is continued automatically, including during a turn
  (`#lostrunningcontinue`). Continue restores the same generation and worker,
  holds the slot, and does not offer the row. It does not invent a heartbeat;
  the exact refresh is still how that worker proves it is alive. Never claim a
  new generation for a worker whose continue succeeded.
- A harness freeze means the harness reported the worker ended without a
  result (`agent-doc queue freeze <FILE> --item <item> --generation <N>
  --reason '<what was reported>'`). The command immediately runs failed-
  continue recovery and prints the authoritative refill. When that refill
  offers the stopped item again, run its exact `queue claim`, `queue brief`,
  and `queue start` commands as a fresh attempt with the newly returned
  generation and wrapper id. Never run `queue start` against the frozen owner
  and generation or reuse an old start command: the emitted refill has already
  authorized retry and the replacement claim retires that stopped attempt.
- No heartbeat for `AGENT_DOC_SUBAGENT_FROZEN_SECS` (default 1.5 times the
  claim TTL, so expiry alone is never this case) fails continue. The same task
  is retried into the freed slot. Do not leave that row for a later prompt.
- `agent-doc queue pool <FILE> [--json]` prints the current refill at any time.

Never wait for another operator prompt to dispatch heads that are waiting for a
slot; the next trigger hands them out.

## Subagent heads

The queue coordinator protocol is three-boundary and worker-fenced
(`#queueclaimworker`):

1. Run the dispatch entry's `claim_command`; `🟡` means reserved/dispatching.
2. Spawn the worker. Once the harness returns a concrete identity, run the
   entry's `start_command` with that identity and printed generation; `🚧` means
   worker-bound/running.
3. When that exact worker reports, run `queue report-complete` with the same
   generation and the complete worker response in `--response`; `☑️` means
   keep the live row because coordinator integration is still pending, while a
   wholly struck prompt tree is terminal and safe to delete. The marker is the
   worker-complete handoff/outbox. Integrate and persist the result in the same
   turn so closeout strikes the queue line and ends the claim.
   A report that matches no subagent claim exits non-zero and names the
   candidate rows and claims (owner, generation, state); re-run it against the
   exact claimed row and generation it lists, never treat it as recorded
   (`#reportcompletenomatch`).

A worker that runs out of tokens or credits returns a usage-limit notice, not a
report (`#harnessquotaexhausted`). Claude and Grok record that from the
subagent-end hook (`agent-doc hook subagent-stop`, and a remapped Stop that
carries the worker id) without the coordinator forwarding the text: the attempt
becomes blocked by quota (`⛔`) instead of staying running until its TTL marks
it lost (`#workerquotaautodetect`). A Codex Stop records it only when the
payload names the worker id. Pass the text to `queue report-complete` anyway
when you have it, with `--branch`/`--worktree` when known: the binary reads the
notice, records the same block, and keeps the worker, branch, and worktree as
evidence. A second identical signal is quiet. For an exit with no recognizable
notice and no structured `rate_limit`, run
`queue report-quota-blocked --evidence <text> --harness <name>`. The attempt
never expires into lost, its slot is free, and no new worker may start on that
harness: after the reset, resume the same worker and rerun its `start_command`;
or `queue release --generation <N> --requeue` and dispatch the row on another
harness with `queue claim --harness <name>`, whose brief names the partial
work. A claim with no `--harness` is for this coordinator's harness and is
refused while that harness is exhausted. OpenCode has no subagent-end hook, so
its coordinator still passes the text.

Never infer running from a label, intended spawn, process poll, or heartbeat.
`queue claim --refresh --generation <N>` extends an already-started attempt and
revives one that expired with its worker still bound only when no worker stop
was recorded. It does not revive an explicit requeue or a harness stop handled
by `queue freeze`: that command's emitted refill owns failed-continue recovery
and offers the stopped row through a fresh claim/generation. Never reuse the
old generation's `queue start` command for a continuation wrapper. A live
generation binds to at most one wrapper and a wrapper to at most one live
claim. Use generation-matched `queue release` only for that attempt; add
`--requeue` to abandon it for a new worker. Expired attempts become visible
`⚠️` lost state. Orphaned completion evidence is `🔄` and must be reconciled,
not redispatched.

A row that cannot settle is resolved by an agent, never by asking the operator
to delete or edit it (`#noopaddress`, `#queuefail`):

1. Resolve it first. Land the written fix, or prove there is nothing to do: a
   no-op `#address` settles with `NO-WRITTEN-FIX head=<sha>` once the current
   head shows no unresolved review thread, no changes-requested review, no
   unanswered pull-request conversation comment (`#addressconversation`: a
   comment, a bot review included, posted after the head commit that the
   pull-request author has not answered), and no failing or unfinished
   required check (`gh pr checks <number> --repo
   <owner>/<repo> --required --watch` waits for the checks). A state that
   waits on someone else is the prompt-blocker structure with **Evidence:**.
2. Only when resolution fails, end it as terminal ❌:
   `agent-doc queue fail <FILE> --item <row> --reason '<why>' --attempted
   '<resolution tried>' ...`. The row becomes `~~❌ …~~` with a Response that
   records the reason and each attempt. It is never re-dispatched or requeued,
   owes nothing at closeout or Stop, and needs no operator action; the operator
   re-queues it by removing the strike and the ❌. `queue fail` refuses a row
   whose worker may still be running: let it report or `queue freeze` it first.

Claimed heads do not count toward continuation and must not be redispatched. If
all remaining heads are claimed or operator-gated, end quietly and wait for the
workers. The full dispatch, authorization-preamble, worktree, report, and
integration contract is in [respond.md](respond.md) (`#queuesubagents`).
