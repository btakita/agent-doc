# Planning / Dispatch

Use this runbook immediately after `agent-doc preflight <FILE>`.

## Goal

Turn the diff/preflight signals into an explicit execution contract before repo work starts.

## Command

Run:

```bash
agent-doc plan <FILE>
```

The command emits a structured planning record as JSON.

## Planning Record

- `prompt_targets` — ordered prompts that must be answered this cycle
- `execution_scope` — `normal | plan_backlog_only`; `plan_backlog_only` means the active prompt is a report/planning contract such as `#agent-doc-bug`, so the cycle must create plan/backlog artifacts and must not start repo implementation yet
- `repo_actions` — concrete repo work to complete before response persistence
- `required_commands` — binary/harness commands that must run this cycle
- `pending_mutations` — legacy-named planning field for backlog/review tracked-work mutations that must be resolved before persistence
- `operation_tree` — binary-owned `selected_path_only` tree for the blocker gate and ordered executable phases; follow this path instead of proposing speculative alternatives
- `handoff` — `none | orchestrate | compact | claim | other`
- `blockers` — concrete blockers that mean the cycle should fail closed

## Dispatch Rules

1. Run the planning phase after preflight and before repo work.
2. Execute `required_commands` and respect `handoff` before free-form response generation.
   Use `operation_tree` as the normative ordering: it contains only the selected
   branch, so do not spend context enumerating or exploring paths absent from it.
   A lookup is not only the sentence `<url> merged` (`#lookupinfer`). When `required_commands` includes a lookup-inference sentence, infer which named candidates are lookups and check each one: `agent-doc decision cites <url>` for a GitHub pull or issue, both URLs for `owner/repo#n`, and `agent-doc decision search` for a decision id, stamp, or question. Report every session item `decision cites` lists.
3. If `handoff=orchestrate`, use the emitted `agent-doc orchestrate ...` command instead of manually simulating the batch.
4. If `handoff=compact`, follow the emitted compact/restart instruction and stop before normal repo work or response finalization. `handoff=compact` requires an explicit prompt or document compaction request; advisory session-accretion signals such as repeated no-op closeout churn must not force this handoff.
5. If `execution_scope=plan_backlog_only`, do not start repo implementation, tests, builds, installs, commits, or pushes from this cycle even if the raw prompt contained imperative wording. Capture the plan and backlog items first, then wait for a later `do #id ...` turn to authorize implementation.
6. Otherwise, execute `repo_actions` before `finalize` / `write --commit`.
7. Resolve `pending_mutations` in the same cycle so backlog/review tracked-work state does not drift.
8. Under `<!-- agent:run subagents -->` (alias `fan-out`, `=N` cap), dispatch the cycle contract's `queue_subagent_dispatch` items instead of draining them. The list covers every `subagents` queue whose `after=` predecessors are empty, including a later queue whose sibling is still claimed, not only the claim-blind selected queue. An earlier inline queue that still has owner-available work keeps later queues off the list. A paused earlier queue does not: `pause` (a legacy marker `stop` included) still leaves the other runs in that turn. Hook-driven entrypoints receive the list from preflight; connected entrypoints receive the equivalent list from `agent_doc_plan`, including when the document diff is empty. Claim, spawn, and start every independent entry in that list in the same dispatch pass before waiting or integrating; sharing a repository or write scope affects serial integration, never worker start order. Subagent heads always start in parallel (`#subagentsalwaysparallel`): `parallelizable` is true exactly when subagent dispatch is enabled, regardless of head count, shared repo, or write scope; only `after=` (per-item ordering: the dependent is held out of the list) serializes them. For each item, finish its `claim_command` successfully and confirm the durable Claimed/🟡 projection. Run `brief_command` with that generation, then launch one background subagent in its own worktree outside the IDE-watched project (agent-doc uses the paired layout `#worktreetmuxrouterskew`: `<parent>/<label>/agent-doc` beside a private detached `<parent>/<label>/tmux-router`, never a checkout directly under `~/worktrees`, because that resolves `../tmux-router` to the shared `~/worktrees/tmux-router` checkout, which must not be refreshed or moved), with the entry's `authorization.subagent_prompt_preamble` pasted verbatim at the top of its prompt (`#waypostauthorization`; `agent-doc queue brief <FILE> --item <...>` re-prints it). Run `start_command` with the returned worker identity as the immediate next action, before other coordinator work, so the marker advances to Running/🚧. Keep the main agent responsive while workers run: it owns operator conversation, steering delivery, durable claim/document reconciliation, serial integration, verification, authorized coordinator-owned effects, and closeout; a worker never self-claims or self-closes the session queue. On Grok Build (`#grokthinmain`) the main agent only dispatches, records reports, and ends the turn: integration, verification, build, and install run on workers, and at most one release-class effects worker is in flight. That preamble also carries the `[#subagent-operator-request-<unique-id>]` blocking-question/permission handback protocol. A request packet is not completion: preserve its exact request, context, recommendation, and choices in `agent:exchange`, ask from the main session, record the concrete operator action with `--todo-add`, and return the answer to the same worker without treating chat text as a permission grant; check that TODO with `--todo-done` when the answer and worker result complete it. Integrate their work serially; that includes heads with the same repo `write_scope`. Before closeout, compare each handback with its item and resolved macro actions: a prepared artifact is not completion while an authorized post/publish/push/message/API effect remains, and queue auto-clear never preempts that effect (`#effectbeforecloseout`). `parallelizable: false` only means the work has no subagent intent and drains inline one item at a time. An entry with a `launch_command` is a worker on another harness (a row's or stage's `agent=`, `#agentownagent`): never spawn it natively and never run its `start_command`. After its claim, run the launch in the background (Claude Code: Bash `run_in_background`; otherwise add `--detach`); it starts the worker as an interactive TUI in its own detached tmux session, binds it, and reports its report file itself. Attach the entry's `watch_command` (`agent-doc queue watch <FILE> --item <ITEM>`) to `Monitor` so each worker state change and its exit arrive as notifications; the operator can attach to the printed `tmux attach -t =adw-<item>-g<N>` session. A watch that exits `stopped` or `report_owed` leaves a frozen claim for refill or an owed report to integrate. Grok Build uses its native `spawn_subagent` tool with `background=true`, once per dispatch item, and passes each returned `subagent_id` to that item's `start_command`; it does not wait for another operator prompt (`#grokdispatchnotpreset`). A later chat message that says `use subagents` is not required. A sentence inside the pasted preamble, including "Do not hand this preset to a subagent" or "Grok loop owner", is the worker's text. It does not cancel the spawn and it does not authorize running the item inline. Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head. Process each prompt immediately and do not hold it in Grok's prompt queue (`#grokpromptnow`): do not wait on `get_command_or_subagent_output` for the current batch, because that leaves steerings that add workers unread until the batch finishes. Spawn and start the heads this prompt names, then end the turn so the next queued prompt runs at once. If `queue_dispatch_acknowledgement_required` is non-empty, a prior claim never reached the worker-bound state: run the entry's exact `start_command` with the returned worker id when spawn succeeded, or use `release_command` before any handoff. Once reserved, a missing worker ID must be reconciled with the harness. A confirmed no-launch receipt can be recorded with `queue release --requeue --spawn-failed <reason>` for the same generation. Harnesses that genuinely lack an in-session subagent tool fall back to `agent-doc orchestrate <FILE> --mode parallel` over those items under the same claims. Before any successful terminal boundary, reconcile the full document-wide queue: eligible pending, claimed-but-unstarted, lost, and reported rows require coordinator action; only running, explicitly operator-gated, or terminal rows permit a yield, and running/blocked rows are not document completion. Queues without the `subagents` attribute stay coordinator-inline: the main agent executes those rows itself and owns their lifecycle reconciliation; it must not native-spawn them. The claim, `--refresh` heartbeat, request-handback harness matrix, integration, single `make install`, and release-then-close order is in `respond.md` (`#queuesubagents`).
   Before presenting a worker packet, apply `#agentownedproceduralchoice` from
   `respond.md`: `leave-tracked` / `review` / `address` and other lifecycle,
   placement, or worker-continuation choices for already-authorized work are
   agent-owned. Derive them from the item, prompt tree, macros, evidence, and
   completion state and resume the worker. Only genuinely operator-owned input
   becomes an exchange question and TODO.
   A child-role capability block is coordinator work, not an operator request
   (`#harnessactionfallback`). Require the worker's exact blocked action,
   inputs/target, harness block, and prepared artifact; the main session performs
   the action under the existing authorization, obtains any exact main-session
   harness approval, verifies the receipt, and returns it to the worker. Keep the
   row live until that effect is verified. Ask the operator only when the main
   session also lacks authorization, capability, or genuinely operator-owned input.
9. If `blockers` is non-empty, surface the blocker and stop instead of freelancing around it.
   A turn the binary's preflight already sealed never reports the `No changes` blocker: plan reads the open cycle, recovers the free-text queue head preflight selected, and otherwise returns `task_class: preflight_sealed` with no blocker — execute the preflight contract (`#plansealedturn`, GH #68 §1).

## Notes

- The current implementation is intentionally deterministic: it reuses the same binary-owned diff classifiers that preflight already depends on.
- The point of the phase is the contract boundary, not hidden model improvisation.
- If the schema needs richer semantics later, keep the same record shape so the skill contract stays stable.
