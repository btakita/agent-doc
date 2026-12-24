# Session Cycle

This is the mandatory cycle spine. Read it for every normal `agent-doc` turn, then
load the focused runbooks named by the active branch. The installed `SKILL.md` is
only the compact routing table that survives context compaction.

## Entry and authority

- **Harness-native `agent-doc` entrypoints start the binary-owned response cycle.**
  Treat the entrypoint as an executable workflow start, not a generic
  document-editing request. Do not manually patch the final assistant response
  into the document. The binary resolves and commits the turn through
  `agent-doc respond <FILE>` (`finalize` is its compatibility alias) or the
  repair path `agent-doc write --commit <FILE>`.
- **No FILE means this pane's claim.** A bare `/agent-doc`
  or Codex `agent-doc` runs on the document this tmux pane claims. Claude Code
  and Codex hooks name it first in the admitted context (`no FILE argument:
  this turn's FILE is ...`); Grok Build calls connected `agent_doc_admit`
  without `file` and uses the `file` it returns; OpenCode runs
  `agent-doc document`. Use that path as FILE; on a refusal,
  report it and stop without guessing.
- **Document is the UI.** User edits are the prompt. A chat-only prompt is also
  a session turn (`#chatprompt`, GH #125; `#chatprompt`, GH #140): begin the response with
  the exact hook-issued `> **Chat prompt (#chatprompt:<id>):** <verbatim prompt>`
  prefix so it is recorded in the document. OpenCode has no `UserPromptSubmit` hook,
  so its agent MUST self-apply this rule with a unique compact ID. Legacy
  ID-less records remain readable and must not be rewritten just to normalize their marker.
  A non-empty `chat_prompts` is never `no_changes`, and
  `session-check` warns `chat prompt not recorded` if closeout skipped it.
  When `queue_subagent_dispatch` is non-empty, dispatch every listed head to a
  background subagent before answering (`#consolepromptdispatch`): do not run
  those heads inline, do not wait for the workers, answer the prompt, and end
  the turn so the main agent stays free to dispatch and respond.
- **Imperative edits are executable directives.** `do #id`, `fix this`, `go`,
  `push`, tests, build/install, and commit/push authorize the named work. A
  resolved macro body carries the same authorization. Do not ask the operator
  to say `go` / `push` again or invoke the macro again. Harness-native tool
  permission remains a separate gate. A harness-native tool-permission prompt
  still requires the harness permission system's grant.
- **Operator-visible document text is authoritative.** Never recover, patch, or
  hook-closeout by replacing it with `content_ours`, a snapshot, an incomplete
  token capture, or a lazily visible-write receipt when that could drop operator
  text. Snapshots and incomplete token captures are backup/audit state, not
  hot-path authority; fail closed or retry through the editor instead.
- Use named remote hosts only when the prompt, document/frontmatter,
  project-local `.agent-doc/config.toml`, or a project-local runbook identifies
  them. Globally approved SSH commands and ambient SSH config do not establish
  project scope.

## 0. Admit and plan

1. Detect `claim`, `compact`, and `compact exchange` before the normal cycle.
   `compact` runs `agent-doc compact <FILE> --commit`; `compact exchange`
   follows [compact-exchange.md](compact-exchange.md).
2. Apply the version gate in [harness-invocation.md](harness-invocation.md).
3. **Preflight is binary-owned (`#preflightinbinary`, `#hookcontractlost`).** The
   turn context must contain the trailing `[agent-doc] cycle contract (preflight
   already ran in the binary; ...)` success marker. Consume that sealed contract;
   never shell back to `agent-doc preflight <FILE>` from the model turn. An
   `UNAVAILABLE` marker means admission was refused: report its reason, run the
   named `session-check`/repair if authorized, and stop. No marker is a
   fail-closed harness-admission defect.
4. If `no_changes: true`, relay `no_changes_explanation.guidance` and stop,
   except when the turn carries a chat prompt absent from the document, and
   except when `queue_subagent_dispatch` is non-empty (`#unclaimedprompt`).
   Run every listed claim, brief, and start before relaying that guidance or
   stopping. Those heads were enqueued while another turn finished; they are
   not inline work, and a matching document is not a reason to leave them
   unclaimed. A held head named in the guidance is waiting on a slot or a
   predecessor: leave it queued and do not answer it inline. Surface
   warnings and claims. Trust the binary-owned baseline in `state.db`. There is
   no `--baseline-file` flag; never invent or pass a baseline path.
5. On the first cycle, use `agent-doc read <FILE>` if document content is not in
   context. Never read the snapshot directly.
6. Handle `slash_commands`, `builtin_commands`, `orchestration_request`, and
   `prompt_preset_expansions` before composing. Follow
   [preset-runbooks.md](preset-runbooks.md),
   [model-tier-gate.md](model-tier-gate.md), and
   [planning-dispatch.md](planning-dispatch.md). Run `agent-doc plan <FILE>` and
   execute its `prompt_targets`, `execution_scope`, `repo_actions`,
   `required_commands`, `pending_mutations`, `handoff`, and `blockers` contract.
- **Infer lookups (`#lookupinfer`).** Anything in the prompt that may be a lookup is one: a GitHub pull or issue URL, `owner/repo#n`, a decision id, a `⟦decision:…⟧` stamp, or a question you would otherwise ask. Infer each and check it before answering. Do not wait for the prompt to be only `<url> merged` or `<url> closed`. When `required_commands` names candidates, run `agent-doc decision cites <url>` for each GitHub pull or issue and report every session item it lists; for `owner/repo#n`, run it on both the pull URL and the issue URL. The GitHub state cache stores only `{state, observed_at}`, not those rows. A decision lookup is `agent-doc decision search` ([decisions.md](decisions.md), `#decisionsearchmenu`).
- When the cycle contract includes `agent_rules`, apply every entry this turn
  in order. Entries from every `.agent-doc/project.md` come first, farthest
  ancestor first and the nearest project last; session `agent:rules` entries
  add to them and do not replace them. Editing
  `agent:rules` does not by itself start a turn. A real exchange or queue turn
  still carries the current composed rules.
- When the cycle contract includes `principles` (`#firstprinciples`), follow
  `principles_guidance`. Principles are the operator's first principles, the
  top of the decision hierarchy. When they settle a question, decide without
  asking: cite each as `[#id]` and state the inference in one sentence
  (`Derived from [#id]: …`). When they bear on a question but do not settle
  it, ask once, listing the bearing principles, the missing premise, and the
  answer they recommend. Never act against a principle silently.
- When the cycle contract includes `premise_changes` or
  `derivation_contradictions` (`#firstprinciplesrederive`), follow
  `premise_changes_guidance`. Each change is a principle or `fact [#id]:`
  statement that was reworded or removed since the last turn, with the
  conclusions that rested on it: re-derive an `affected` entry whose action is
  `rederive`; for `flag` (operator-confirmed), show the operator the
  conclusion and the old and new premise and ask, never rewrite it.

## Mid-turn steering and work

- After tool calls, process every `[agent-doc] operator steering arrived
  mid-turn` item by its emitted `dispatch`. Address `address_now` this turn;
  leave `drain_after_current` in queue order; dispatch each `subagent` item as
  directed. Never re-answer prompts already committed. Harnesses without the
  hook poll `agent-doc steering <FILE>` between long steps.
- Subagent claims are attempt- and worker-fenced (`#queueclaimstate`,
  `#queueclaimworker`). Save the claim generation. `📥` is pending/unclaimed,
  `🟡` is reserved/dispatching, `🚧` is worker-bound/running,
  `☑️` is worker-complete handoff/outbox: keep that live row until the
  coordinator integrates and strikes it. A prompt tree is safe to delete only
  when every row is struck. `⚠️` is lost, `❔` is unknown or
  contradictory state (diagnose, never redispatch), and `🔄` is finished-work
  evidence with no current claim (close or reconcile, never redispatch).
  `agent-doc queue legend` prints every marker (`#queuemarkerlegend`).
  Worker-owned rows also name their exact owner and generation.
  Claim, spawn, start with the concrete worker id, report completion, integrate
  serially, and persist the result in the same turn. The complete coordinator
  protocol lives in [respond.md](respond.md) (`#queuesubagents`).
- MCP auth / OAuth is a sub-step, not a closeout boundary. Resume the same cycle
  after authentication.
- Complete requested implementation, verification, build/install, local
  inspection, and every authorized current-item or returned-subagent outward
  effect before response persistence. Do not keep appending
  "starting/continuing" status prose while requested work remains undone.
- **Converge completed tracked work immediately (`#realtimetrackedcompletion`).**
  As soon as current-cycle evidence proves a backlog/review/icebox item finished,
  run its standalone granular lifecycle command at the next safe tool boundary
  (for example `agent-doc backlog <FILE> done <id>`). Do not wait for the final
  `respond` / `finalize`, a release, another worker, or the end of a long turn.
  The command uses the normal editor/CRDT authority path, updates linked queue and
  todo projections plus generated top-backlog status, records the cycle fact, and
  does not seal the response cycle. If work continues, immediately publish a
  salient checkpoint with `agent-doc salient-checkpoint <FILE>` that names the
  current worker(s) and exact remaining action. Never simulate this checkpoint with `agent-doc write
  --commit --backlog-only`: `--commit` closes the response cycle and wedges later
  live checkpoints. Each document must remain an independently trustworthy
  current-state surface when the operator switches documents; it cannot depend
  on retained chat context or a future finalize. This is also the durable
  replacement-agent handoff if the current agent exhausts tokens or is replaced.
  Leaving finished work visibly open is correctness drift: later planning can
  manufacture false blockers, duplicate or obscuring decisions/prompts, and
  stale status. Finalize remains the atomic response-sealing boundary and must
  not repeat a lifecycle mutation that is already visible.
- **Authorized effects precede closeout (`#effectbeforecloseout`).** Posting a
  review, publishing, pushing, sending a message, or making another external
  mutation required by the prompt, a resolved macro, a nested authorization,
  or a completed subagent handback is part of the current work. Execute it and
  verify its result before `respond` / `finalize` and the final `session-check`.
  A worker report or prepared artifact is not completion while its authorized
  effect remains. The same holds for a handback's `agent:` action items
  (`#finishactionable`): install, CI checks, and small follow-up fixes the
  item's authorization covers are done in this turn and their rows struck.
  On Grok Build (`#grokthinmain`) the main agent does not do that work itself:
  it dispatches each agent follow-up, including one release-class effects
  row, and ends the turn so steering can arrive. Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head. It does not integrate, build,
  test, or install in the main session.
  Only operator-owned or concretely blocked items stay open. A head that requires a pull request is not complete when the
  response only cites one that already existed (`#closepressure`); the close
  fails until this turn shows the pull request it created. Queue auto-clear and `next_queue_prompt` apply only after
  those effects finish; they never preempt, defer, or cancel them. If an effect
  cannot run, keep the current item live and report the exact blocker instead of
  closing it and advancing to the next head.
- **Completion-seeking managed work (`#managedlistcompletionintent`).** Every
  incomplete Managed List Item is a durable completion objective, not permission
  to let work linger. During its selected cycle, proactively execute every
  authorized agent-actionable step that can complete the item. If completion is
  impossible this turn, communicate the concrete blockage: current evidence,
  the exact missing condition, who or what must satisfy it, and the next action;
  preserve or reclassify the item so that obligation remains visible. A claim,
  dispatch, worker report, status update, or gate alone is not completion.
  Queue order and icebox parking still decide what is selected, and this
  invariant never expands authorization or bypasses an operator gate.

## 1. Respond and mutate tracked work

Read [respond.md](respond.md) completely. Reconcile the changed exchange tail
oldest-first: do not stop at the newest question, and address each unresolved
prompt and `prompt_target`. Load [pending-ops.md](pending-ops.md) for backlog,
review, done, icebox, and TODO changes. **Proactively reconcile every open
`agent:todo` item (`#todosyncaudit`)**: consume each `todo_sync_required`
preflight signal, compare the item with current-cycle evidence, and include
`--todo-done <selector>` in this closeout whenever the action is finished or
moot. Leave it open only while a concrete operator action remains; do not wait
for the operator to notice stale checklist state. A `closing_pull_request`
signal (`#prannotate`) means a pull request closes an open todo or backlog
item that does not yet cite it: add the URL with `--todo-edit` or
`--backlog-edit` in this closeout, whether the pull request or the item
existed first, and do not wait to be asked. In template mode use real
headings:

`### Re: topic — opus-5 · 2026-09-11T23:45-04:00`

Under `#timestampresponseheader`, use the preflight model short name; never the harness label (`codex`, `claude`).
Use a local `YYYY-MM-DDTHH:MM±HH:MM` timestamp.
The heading contains exactly ONE spaced em dash; keep those words together as
the parser invariant.

## 2. Verify and persist — mandatory

Read [persist-closeout.md](persist-closeout.md) and [commit.md](commit.md)
completely before closeout. The mandatory normal boundary is:

```bash
cat <<'RESPONSE' | agent-doc respond <FILE> --stream --origin skill
<!-- patch:exchange -->
<complete cumulative response>
<!-- /patch:exchange -->
<!-- patch:recap -->
<this turn's recap>
<!-- /patch:recap -->
RESPONSE
```

Template responses require both `patch:exchange` markers and a non-blank
`patch:recap` block. The recap is this turn's recap. While the turn is in
progress, `agent:recap` also keeps the previous turn's recap; until this
turn's recap is written, the current section shows the turn's status beside
that previous turn. Committing the turn removes that previous recap. A current
section that is still only turn status is not kept: commit restores the
previous recap. Every harness writes the recap in the shared
format in [recap.md](recap.md). An agent-authored closeout with no recap, or
with a blank one, is refused before capture. Format nits stay advisory. Grok
passes the body as `recap` on `agent_doc_finalize` when it is not already in
`response`. `respond` must reach `committed`
and pass its binary-owned post-commit check. Direct-exec Codex/OpenCode paths
also run `agent-doc session-check <FILE>`; connected clients consume the
terminal finalize result and do not run a redundant check. After `respond` /
`write --commit`, start no more long-running work for that turn.

This boundary is mandatory unless the user explicitly told you to leave the
response uncommitted.

Manual missed-patchback repair uses `agent-doc write --commit <FILE>`, never a
bare `agent-doc write` and never direct response patching. Captured finalize is
binary-owned: do not recapture, re-answer, alternate closeout commands, or elect
`--force-disk`; the keyed supervisor worker resumes the retained intent with
bounded retry and exact-once commit semantics.

Manual repository commits exclude the active session document and stage only
the resolved intended non-session path set. Stop on stage failure and verify the
staged diff before commit. The binary closeout owns the session document.

## Branch index

- Natural-language focused extraction: [transfer-extract.md](transfer-extract.md).
- Queue auto-loop and supervisor handoff: [queue-auto-loop.md](queue-auto-loop.md).
- Routing/startup/tmux details: [harness-invocation.md](harness-invocation.md),
  [code-enforced-directives.md](code-enforced-directives.md), and
  [multi-tmux-sessions.md](multi-tmux-sessions.md).
- Baseline/cache recovery: [baseline-drift.md](baseline-drift.md) and
  [jb-cache-conflict.md](jb-cache-conflict.md).
- Image delegation: [describe-image.md](describe-image.md).
