> Extracted from [07-commands.md](07-commands.md)

# Core Commands

This file covers the lower-churn command surface that is not primarily about tmux/session routing, response closeout, or orchestration.

All commands that name an existing markdown session document perform one
fail-open, 250 ms supervisor `pid` query at command entry. A stale-binary result
automatically schedules the document owner for idempotent safe-boundary recycle;
commands do not wait for the recycle and never interrupt an active turn.

Stale-supervisor warnings (`#stalewarnscheduled`, GH #235) are shown only
through one recycle-status-aware formatter
(`agent_doc_controller::status::stale_supervisor_warning_for_display`). When the
document's recycle request is `requested` — scheduled by this command or
already outstanding in the state ledger — the warning states that the recycle
is scheduled and tells the operator not to run `agent-doc admin recycle` or
`restart-supervisor`; it never carries the manual remedy. When no recycle is
scheduled, or the request was skipped or refused, the manual remedy stays.

"Scheduled" is bounded (GH #494). A request counts as scheduled only while the
document's FIRST unconsumed request is younger than the consumption bound
(`STALE_RECYCLE_CONSUME_BOUND_SECS`, 120 s, the GH #136 bound), or while the
owner pane holds a live turn (the recycle correctly waits for that turn's
boundary). Re-requests from later commands never reset that age. Past the
bound at an idle harness the request is overdue: the recycle status carries
`overdue_secs=<age> blocker=<reason> …`, logged once per scheduling as
`stale_supervisor_recycle_overdue`, and the warning stops saying no action is
needed. It names the blocker and the manual remedy instead:

- `blocker=agent_doc_cycle_open turn=<cycle> phase=<phase> captured=<bool>` —
  the document cycle is still open, read from the same durable cycle
  projection the supervisor's safe-boundary gate reads
  (`supervisor_recycle_deferred_cycle_open reason=agent_doc_cycle_open`). A
  terminal (committed or abandoned) cycle never holds the boundary and is
  never named. For an unanswered `preflight_started` cycle the remedy is
  `agent-doc session cancel-turn <FILE>`, which retires it at an idle harness
  (see § cancel). For any other open phase it is `agent-doc session-check
  <FILE>`, which names that phase's resolver.
- `blocker=request_unconsumed` — no open cycle explains the deferral (for
  example a supervisor that predates the recycle protocol never consumes a
  request). The remedy is `agent-doc admin kill-supervisor <FILE>` from
  another pane, then `agent-doc start <FILE>` on the installed build.

Observed 2026-12-09 to 2026-12-14: a supervisor kept a five-day-old build
because an orphaned empty preflight held its recycle gate, and every warning
said "already scheduled, no operator action is needed" until it was killed by
hand.

Read-only reporters (session-check's report, the editor route diagnostic)
read the outstanding request and never schedule one. One process prints at
most one stale-supervisor line per supervisor within 60 s: a line already
shown by the CLI-entry check or by a turn-stage check suppresses the same
supervisor's line in the session-check report that follows (logged as
`stale_supervisor_warning_deduped`). Raw message builders stay private to the
controller crates; a workspace source-shape test enforces that no other path
shows a raw remedy. The shared stale-supervisor freshness probe reads the
controller's lightweight `handoff_status` receipt because it needs only the
serving pid and binary identity. Full operator `status` diagnostics — duplicate
process discovery, durable-store counts, and control-plane category snapshots —
remain reserved for explicit status commands and actual recovery transitions.

## admin issue

`agent-doc admin issue --title <TEXT> [--body <TEXT>|--body-file <PATH|->]
--handling <human-only|agent-assisted> [--label <LABEL>...] [--dry-run]
[--json]` files a GitHub issue in the fixed `btakita/agent-doc` repository.

- `admin issue` is the package-maintainer action. Its repository is not
  configurable and every issue carries a visible handling policy plus the
  machine-readable `agent-doc-admin-issue` marker.
- `--handling` is required. `human-only` forbids autonomous-agent dispatch;
  `agent-assisted` permits agents to investigate or implement under human
  review. The command does not create repository labels or infer policy from a
  label.
- The body may be inline, loaded from a file, or read from stdin with
  `--body-file -`. `--dry-run` never invokes `gh`; with `--json`, it emits the
  exact repository, title, body, labels, and handling value that would be sent.
- Filing uses the authenticated GitHub CLI and feeds the body through stdin.
  The command returns the created issue URL, or a structured result with
  `--json`.
- The top-level `agent-doc issue` name remains unimplemented and reserved for a
  future caller-repository action; it is not an alias for this repo-locked
  admin command.

## run

`agent-doc [run] <FILE> [-b] [--agent NAME] [--model MODEL] [--dry-run] [--no-git]`

- Inside a supported harness process (Codex, Claude Code, or OpenCode), bare `agent-doc <FILE>` is a harness-native alias for `agent-doc run <FILE>`. In a normal shell with no supported harness environment, bare `agent-doc <FILE>` must fail immediately before opening a run cycle, explain that the bare form is harness-native, and direct the operator to an explicit subcommand such as `agent-doc run <FILE>`, `agent-doc route <FILE>`, or `agent-doc start <FILE>`.
- `run` computes the diff, resolves document mode from frontmatter, sends the prompt to the configured backend, durably captures the final parsed response, applies the response through the matching write path, updates the resume/session id, records `write_applied`, and then runs the same strict closeout helper used by `finalize`.
- `#queue-context-reset`: after a clean active queue item closeout, an automatic continuation must inspect session accretion before launching the next prompt. If the document is at `warn`/`block` accretion or the exchange was recently compacted without a later tracked context clear, direct `run` must start the next backend call from a fresh agent session (ignore the current `resume` for that dispatch, then persist the returned new session id). In Codex Stop-hook continuation, queue auto-clear (`#bgclearpolicy`, on by default and positively declared by bare queue attribute `clear`; legacy `disable-auto-clear` turns it off) hands the item boundary to a ready supervisor: the hook allows the stop (`codex_stop_queue_continuation_yield ... result=supervisor_auto_clear`) and the supervisor restarts Codex fresh at the idle boundary, then dispatches the next head. Subagent queues wait until claims have settled and the pane reaches that safe idle boundary. With auto-clear off, or with no ready supervisor (or an overdue earlier hand-off, logged as `codex_stop_queue_auto_clear_kept_in_pane`), the hook keeps the next head in the current owner turn and only records when an accretion/threshold reset would have been requested; that reason never resets the session by itself, and only an explicit operator clear, an explicit queued slash command, or queue auto-clear may. That record is an `ops.log` diagnostic only: the continuation payload the operator sees is identical to the no-reset case (`#codexstopterse`). A context reset does not reduce accretion: `block` measures the exchange size, which only compaction reduces.
- `#clearcodex`: the Codex Stop-hook continuation clear decision must be observable in `.agent-doc/logs/ops.log`. Whenever the project is opted into `agent_doc_queue_context_reset`, each Codex continuation emits the canonical `[s760] clear-decision optIn=… threshold=… pct=… clear=…` line plus a `[clearcodex] codex-continuation optIn=true reason=… clear_instructed=false background_clear_suppressed=…` companion that records the effective reset reason without authorizing a background clear. Codex context percentage is read from the latest matching `~/.codex/sessions/**/rollout-*.jsonl` `token_count` event (`last_token_usage` plus `model_context_window`); if no readable event exists, the ctx% gate logs `pct=none clear=false` and fails safe. When the numeric Codex pct crosses the configured threshold, or when accretion/compaction would require fresh context, and the queue continues in pane (auto-clear off or no ready supervisor), the hook emits `codex_background_context_clear_suppressed ... result=in_pane_continuation`; the accretion/threshold reason never by itself returns control to the supervisor (queue auto-clear is the only supervisor hand-off, and it restarts Codex rather than sending `/clear`); the reset reason is never echoed into the Stop payload (`#codexstopterse`). Route-in-flight, active-turn, pending-clear, and one-clear-per-head gates remain mandatory for explicit clear sources. When the project is not opted in, the continuation stays silent (no marker, no pre-emptive clear). This gives the operator structured hook-path log proof to confirm or deny that a queue-turn clear was suppressed without re-deriving it. The `s760_clear_decision_clear_true` gate verifier accepts only a real anchored `^[<timestamp>] [s760] clear-decision ...` line (the bracketed `<timestamp>` may be a bare epoch or an ISO-8601 UTC stamp, `#opslogts`) with `optIn=true`, `pct >= threshold`, and `clear=true`; quoted prose in queue-diff logs is not proof.
- The direct invocation cycle is represented by `flow::session_cycle`: prompt-target extraction, plan/backlog-only scope selection, pending-mutation finalize requirements, and the required `finalize` command shape are derived from one typed contract that `preflight` and `plan` share.
- `finalize` / `write --commit` must reject stale snapshot/CRDT reset drift before applying granular `--backlog-*`, `--review-*`, `--icebox-*`, or `--status` mutations. A closeout that cannot safely place the exchange response must not still mutate backlog/review/icebox/status state, because that creates active queue work without the response/proof that explains it.
- After its pre-commit repair step, `run` rechecks the diff before child-agent dispatch. If the repair consumed the whole diff because the response patchback was already committed and no new assistant response body was supplied, `run` must fail before invoking the configured backend and point the operator to `agent-doc write --commit <FILE>`.
- Raw `commit` continues to refuse editor-authored typed-component drift when the staged snapshot already matches `HEAD`, because that drift is an unanswered prompt. Direct `run` consumes the refusal's typed `UnansweredEditPending` verdict as permission to answer that exact real diff without pre-committing it; synthetic queue prompts and every other refusal remain fail-closed.
- `#runchildresumesowner`: the `UnansweredEditPending` remedy is rendered by the project controller, which cannot see the caller's harness, so it must name both audiences and put the in-harness move first: from inside a running harness turn (a `/agent-doc` skill closeout, `--origin skill`, or a subagent of that session) the turn ENDS and the next `/agent-doc <FILE>` cycle answers the edit; it must explicitly forbid `agent-doc <FILE>` / `agent-doc run <FILE>` from inside a harness turn, and offer `agent-doc run <FILE>` only from a plain shell with no live harness session on the document. It must never again read as an unconditional "run `agent-doc <FILE>`".
- `#runchildresumesowner`: `run` (bare `agent-doc <FILE>` included) and `stream` must refuse to launch a headless harness child that would resume a conversation live in the calling process tree. The proof is the harness's own session-id export for the resumed slot (`CLAUDE_CODE_SESSION_ID` for the `claude` resume slot, which every non-Codex/OpenCode/Grok agent resumes; `CODEX_THREAD_ID` for `codex`; `GROK_SESSION_ID` for `grok`; OpenCode exports none and is never guessed) equal to the document's resume id for that harness. A subagent inherits its coordinator's export, so it is refused the same way. `run` checks the disk frontmatter before any diff, pre-commit, snapshot, normalization, supervisor recycle, or cycle effect, and re-checks the exact resolved resume id before dispatch; it logs `run_refused_live_session_resume` and fails with a diagnostic naming the live session, the env var, and the in-turn recovery (`agent-doc respond <FILE>` / `write --commit`, or end the turn). A fresh-session run (no resume id, or the queue context reset) never conflicts.
- The direct-run template merge must not send `CrdtDoc::encode_state()` (plain document text) to the controller's `crdt_disk_projection_reconcile`, which takes the live replica's encoded text ops: every such call failed with `decode legacy JSON text ops: invalid number at line 1 column 2`, and a replica minted from text would only duplicate the document under the additive reconcile. The merge reads live authority through `direct_run_current_document_content` instead.
- The pre- and post-repair closeout-drift gates share the same fresh-prompt exemption. A proven route/queue snapshot commit boundary recovers before that exemption because it belongs to the prior dispatch; the live prompt belongs to the next response cycle. If repair reaps completed backlog state into the snapshot while preserving that prompt only in the visible document, the maintenance remains pending for the response transaction and is not misclassified as orphaned closeout drift. A live prompt does not suppress the narrow inline-boundary-fragmentation repair: that transformation preserves the complete prompt and crosses the normal authority-fenced write before broad template normalization is gated.
- `#codex-owned-pane-prompt-miss`: when a Codex-owned pane re-invokes `agent-doc <FILE>` for the document it already owns **and** an unresolved exchange prompt is still pending, `run` must fail closed *before* pre-commit and before `start_run_cycle`. The diagnostic must name the unresolved prompt and the in-pane recovery path (answer it in this owner pane's current turn, then persist with `agent-doc finalize <FILE>` or `agent-doc write --commit <FILE>`) and must tell the operator not to re-run the same direct command from the same pane. Because the early guard bails before pre-commit, the prompt stays uncommitted and executable rather than being baselined into `HEAD`. The detector is a strict subset of the recursive same-pane case, so non-recursive runs are unaffected.
- `#hook-owned-cycle-reentry`: a harness `UserPromptSubmit` hook that re-enters preflight for a cycle just opened by the same owner pane must identify its harness from the hook entry point, not ambient subprocess variables. Pane and harness must still both match the authoritative actor before the fresh uncaptured cycle can be preserved; foreign-pane and harness-handoff recovery remains fail-closed.
- `#preflightoverrunphase` (GH #78): a `UserPromptSubmit` admission that exceeds its budget must name the **measured** cause, never a fixed guess. Preflight marks each top-level step with `progress::enter(<phase>)` on a per-run handle the hook installs on the worker thread, so concurrent runs never share a record. On overrun, the refusal names the phase still running and how long it had run, lists the completed phases costliest first, names an accepted `agent-doc admin inspect <FILE>` invocation (the bare form is rejected without a target), and states that the abandoned worker stops when the hook process exits, so it cannot race the next trigger. The same breakdown goes to stderr and ops.log as `preflight_admission_overrun ... running=<phase>:<ms> completed=<label>:<ms>/<n>x ...`.
- `#codex-owned-pane-auto-queue-stuck`: when a Codex-owned pane re-invokes `agent-doc <FILE>` for the document it already owns **and** a ready active go-mode queue head remains (no unresolved exchange prompt — the prompt-miss guard above takes precedence), `run` must also fail closed *before* pre-commit / `start_run_cycle` via `queue_continuation::detect` + `owned_pane_queue_handoff_diagnostic`. The diagnostic names the live head (and id), the in-owner-turn `finalize` / `write --commit` recovery, and warns against re-running the same direct command. Bailing early keeps the queue head live and avoids the pre-commit queue/boundary drift the late recursive guard would otherwise leave behind.
- `#recguard-wedge-escape`: the `#codex-owned-pane-auto-queue-stuck` guard fails closed correctly, but in a self-driving go-mode `agent:run` loop with no operator watching, a busy owner pane that re-invokes `agent-doc <FILE>` **mid-turn** (Option B `#codex-self-reinvoke-prevent` only redirects the *Stop-hook* continuation, not a mid-turn re-run) can trip the same guard on the same head every cycle — an unbounded retry storm. `run` tracks the count of *consecutive* owner-pane self-invocation guard fires for the same head (`recguard_wedge`, keyed on the head text; a different head resets the count, and consuming a head in `write` clears it). Once the count reaches `WEDGE_THRESHOLD` (3), `run` breaks the dead-loop: it halts the runaway queue (`frontmatter::merge_queue_hold` → `queue: pause`, `#queuestopremove`), clears the counter, logs `recursive_self_invocation_wedge_halt` (file, head id, count), and bails with an escalated diagnostic naming the wedge and the one recovery action that actually advances the head (answer in the owner turn + `finalize` then delete the `queue: pause` line, or `agent-doc start <FILE>` and trigger from outside the owner pane). The head stays live and no snapshot/queue drift is committed. Healthy loops that self-invoke at most twice in a row never escalate.
- `#recursion-guard-wedge-escape`: the `start` entry (`agent-doc start <FILE>` and the bare `agent-doc <FILE>` start path) must apply the same recursive self-owned-pane guard as `run`. When `start` is invoked inside the Codex pane that already owns the document (`run::recursive_codex_start_invocation_diagnostic`, a Codex-only owner-pane self-invocation), it must fail closed *before* relocating panes or spawning a replacement owner — otherwise it loops re-injecting `agent-doc <FILE>` into the owner pane (the self-owned-pane recursion wedge with no clean operator escape). The guard fires unconditionally (even under `--force`, since the deadlock is inherent to same-pane nesting; `--force` only governs cross-pane stale-registration reuse), logs `start_recursive_self_owned_pane_refused` (file, pane, session id), and bails with an out-of-pane recovery path: reconcile a possibly stale-busy actor with `agent-doc session status <FILE>`, then if the pane is genuinely wedged run `agent-doc session interrupt-clear <FILE>` from a different pane, escalating to `agent-doc session interrupt-clear <FILE> --force` when normal interrupt/clear cannot settle. The force path is the explicit destructive hatch: it closes the actor when possible, removes the sessions registry projection, signals the supervisor/child PIDs, kills the owner pane, removes the supervisor socket, writes clear cooldown, and reclaims an empty orphaned preflight cycle in one command. Never re-run `agent-doc start <FILE>` from the wedged pane. The detector requires `detect_harness() == "codex"`, so it only fires inside a live Codex agent that owns the doc and never blocks a legitimate same-pane restart from a bare shell after the supervisor exits.
- `#routequeuesyncpending`: route queue enqueue and activation may repeat current-document resolution once when an attached editor exhausts `sync_pending` recovery and consequently refuses disk-read authority. The second bounded observation window lets asynchronous replica re-registration and retained-intent replay converge; a second exhaustion or any unrelated resolver error still fails closed, and the route must never descend to disk while the editor remains authoritative. Queue recovery also treats the cosmetic `🚧` marker as presentation state when comparing `do [#id]` identities, so an abandoned prompt mirrored as `- 🚧 do [#id]` remains eligible for binary-owned commit recovery.
- The late recursive same-pane deadlock guard (`#recguard-abandon`) still applies for a genuine non-queue, non-prompt dispatchable diff in the owner pane: it abandons the empty `preflight_started` cycle as terminal so the owner session is not wedged. `session-check` is the backstop — an abandoned `recursive_direct_invocation_blocked` cycle whose document still carries an unresolved exchange prompt with no later response is reported as a missed-prompt recovery, not accepted as terminal closeout.
- `#codex-owned-pane-prompt-miss-followups` (structured result): `preflight` emits a typed `owned_pane_self_invocation` field (file, current pane, session id, actor generation/state, `kind` = `unresolved_prompt` | `active_queue_head`, work excerpt, optional head id, and the exact persistence command) whenever the document is a Codex owner-pane self-invocation with unresolved exchange work. An unresolved exchange prompt (derived from the cycle's prompt-target diff so it survives the post-commit boundary) takes precedence over an active auto-queue head. Codex guidance reads this to drive an in-pane response cycle instead of only reading the run-time bail diagnostic. The field is null for non-owner panes, non-Codex harnesses, and documents with no unresolved exchange work.
- `#queue-continuation-buries-prompt`: `unresolved_exchange_prompt` (the snapshot-independent detector that backs the `session-check` queue-continuation guard and the `run`-path precedence) must not treat a **queue-continuation** response heading (`### Re: do [#id]` / `### Re: re [#id]`, any h-level) as answering a preceding **free-text** user prompt — that response answered a queue/backlog item, not the prompt. A free-text exchange prompt followed only by queue-continuation responses stays unresolved, so a queue continuation (including a concurrent second actor draining `agent:run auto`) cannot advance the boundary past an unanswered user prompt and bury it in the snapshot (the JB "agent-doc ignored my previous prompt" failure). The tail scan stops at the first response heading so a queue-continuation's own response body is never mistaken for prompt text; a genuine free-text `### Re:` answer still resolves the prompt (no false positives).
- After opening the response `preflight_started` cycle, `run` emits parent-visible heartbeat stderr during long child-agent waits every `AGENT_DOC_RUN_HEARTBEAT_SECS` seconds, defaulting to 30. In a tmux pane owned by a Codex/OpenCode parent harness with terminal stderr, routine run/diff/commit stderr is redirected to `.agent-doc/logs/run-stderr.log` unless verbose input diagnostics are enabled, so progress output cannot paint over the foreground TUI. Each heartbeat preserves the open phase while updating the cycle state's `updated_at` and `last_event` with the current phase, elapsed time, timeout budget, and agent name.
- If the pending diff contains executable directives such as `do #id`, `run tests`, `build + install`, `commit + push`, `go`, or imperative pending-item prose, status-only or meta-only agent replies are invalid. The response must contain either concrete execution evidence or a concrete blocker. A narrow prose blocker with no execution evidence and no `#promptpressure` review structure does not satisfy the contract; the review structure does. Execution evidence does not replace a required pull request (`#closepressure`): a setup or open-a-pull-request head stays open until the response shows a pull request this turn created.
- If the diff contains a bare `compact exchange` request, `run` must fail closed and direct the caller to `agent-doc compact <FILE> --commit`.
- Once a cycle records `committed`, later repair bookkeeping must not rewind the persisted cycle state to `response_captured` or `write_applied`.


## Linked architecture contracts

An explicit `agent-doc run <SESSION>` can resolve topical architecture contracts
before submitting the existing session queue. A project opts in through
`.agent-doc/architecture.toml`. Use one entry per stable ID and one edit target
per session. Paths are project-relative Markdown files. Each input is another
registered ID. Track the index with the contract documents so a fresh checkout
can resolve them. Use `git add -f .agent-doc/architecture.toml` if the project
ignores `.agent-doc/`.

```toml
[[contracts]]
id = "editor-delivery.visible-receipt"
document = "editor-delivery.md"
session = "editor-session.md"

[[contracts]]
id = "queue-completion.consume-visible-receipt"
document = "queue-completion.md"
session = "queue-session.md"
inputs = ["editor-delivery.visible-receipt"]
```

Each document identifies the contract in an ATX heading with
`<!-- contract: ID -->`. For example, put the first heading below in
`editor-delivery.md` and the second in `queue-completion.md`.

```markdown
## Visible receipt <!-- contract: editor-delivery.visible-receipt -->

Purpose: Confirm the editor has displayed the new response.

Output: A visible receipt for the published response generation. The receipt
is emitted after the response becomes visible.
```

```markdown
## Consume visible receipt <!-- contract: queue-completion.consume-visible-receipt -->

Purpose: Decide when a claimed queue row can close.

Input: A visible receipt from `editor-delivery.visible-receipt`.

Invariant: Only a receipt for the active queue generation permits closeout.
```

Initialize `editor-session.md` and `queue-session.md` with `agent-doc init`.
Put a review or revision prompt in the queue session's Run queue and run:

```sh
agent-doc architecture resolve queue-session.md
agent-doc run queue-session.md --dry-run
agent-doc architecture impact editor-session.md editor-delivery.visible-receipt
```

The preview shows the target, input paths, headings and content hashes, and
declared consumers of the target. Missing and ambiguous IDs stop resolution
before the agent is started. A dispatched run receives those sections as
reference material and records the resolution alongside its cycle ID in the
project's operations log. Run either session explicitly to act on its own
contract. Impact follows the declared direct input links and starts no sessions.

After reviewing a proposed replacement, save its Markdown body to
`replacement.md` and apply it using the revision from that run's preview:

```sh
agent-doc architecture apply queue-session.md \
  --revision <revision> --body-file replacement.md
```

The command re-reads the current target and every declared input so a revision
prepared against an older contract is refused. Resolve and review the current
sections before preparing a new replacement. Apply replaces the body up to
the next heading, preserving the contract heading, ID, and adjacent sections.
Keep headings out of the replacement body. The write uses the ordinary
document authority and expected-current check for the target.

To move the producer contract, rename or move `editor-delivery.md`, update the
index's `document` for that entry, and keep its ID marker. Renaming the heading
keeps the same ID. Resolving the queue session then shows the producer's new
location, and impact still reports `queue-completion.consume-visible-receipt`
as its consumer. For example, a proposal to add an editor instance ID to the
receipt goes to the queue contract's session for review of what it accepts.

## Versioned requirements topics

A [requirements topic](../docs/topics/steering-handoff.md) is a Git-tracked
Markdown document with schema 1 YAML frontmatter and an optional prose body.
Records have stable IDs and kinds. Requirements are identified separately from
their revisions. An iteration captures the question, baseline, and check.
Observations preserve the outcome for each candidate. Links identify which
behavior each observation supports or contradicts.

```sh
agent-doc requirements validate docs/topics/steering-handoff.md
agent-doc requirements current docs/topics/steering-handoff.md
agent-doc requirements history docs/topics/steering-handoff.md
agent-doc requirements explain docs/topics/steering-handoff.md reference-delivery-v2
agent-doc requirements match docs/topics/steering-handoff.md result-crosses-ownership
```

These commands emit JSON. Validation checks record and pattern IDs, link
endpoint kinds, linear accepted ancestry, observation provenance, and
references to decisions, regression functions, and architecture contract
markers. Evidence paths are relative to the Git checkout. A current revision
requires an accepted record in the existing decision registry, an observation,
a regression, and an implementation contract. A revision with no acceptance
link can still appear in history. `explain` shows the selected record, its
incoming and outgoing links, and the resolved evidence attached to its direct
neighbors.

A pattern defines typed roles and the links required among them. Matching joins
actual links and returns each binding with the links that support it. A new
match has status `proposed`. To record a reviewed connection, use
`agent-doc decision plan` and `agent-doc decision apply` to record the decision,
then add a `reviews` entry with the pattern ID, the exact role-to-record
bindings, and the registry decision ID. To accept a requirement revision,
create a decision record, link it with `accepts`, and add the supporting
observation, regression, and contract links.

Prepare a full Markdown proposal and review its diff. Add a new revision or
pattern ID when behavior changes. Existing records, links, patterns, and
review entries are preserved as history.

```sh
agent-doc requirements preview docs/topics/steering-handoff.md proposal.md
agent-doc requirements apply docs/topics/steering-handoff.md proposal.md \
  --base-revision <base_revision> --proposal-revision <proposal_revision>
```

Apply checks both revisions printed by preview and validates the proposal
again. The document write queue checks the exact base under editor or disk
authority before writing. A changed base or proposal requires a fresh preview.
Commit the topic and corresponding decisions together after review.

## compact

`agent-doc compact <FILE> [--component NAME] [--keep N] [--message TEXT|-] [--tag NAME|skip] [--commit]`

- `--lint off|warn|strict` overrides the dialect lint gate mode exactly like
  `agent-doc write --lint` (CLI > frontmatter `agent_doc_lint_dialect` >
  `.agent-doc/config.toml` `[lint] dialect` > default `warn`). The CLI forwards
  it to the controller as the optional `lint` field of the compact invocation;
  an absent field resolves the mode as before. The mandatory integrity gate is
  never bypassed by `--lint off` (GH #227).

- A component compact has a component-scoped compare-and-swap boundary. For
  `--component exchange`, only the attributes and content of `agent:exchange`
  participate in drift detection. Frontmatter and all sibling components are
  rebased from the latest authoritative document and preserved verbatim; their
  changes are irrelevant to whether the Exchange compact can converge. Drift
  within `agent:exchange` remains fail-closed, except a pure append of a
  completed `### Re:` response, which is folded onto the compaction message.
- Template-mode full exchange compaction must split the component at the live `agent:boundary` marker. Content before the boundary is archiveable and may be summarized; content after the boundary is unresolved live prompt drift and must remain visible in the working tree while staying out of the archive body, compact summary digest, saved snapshot, and closeout commit.
- Uncommitted exchange results already before the boundary are committed into the turn's document projection before they are archived. The commit uses the current projection as its source and compare-and-swap base: it records the settled pre-boundary exchange on that projection's merge baseline and in git, and it does not include a half-written prompt after the boundary or unanswered sibling-cell edits. An active captured response that is not yet in the projection is folded into the compaction working model once. The running turn stays open. Text that was after the boundary stays in the live document and out of the archive, and it is not part of the commit. When that text is still after the boundary at closeout, the boundary is not advanced over it. A concurrent edit inside the exchange cell during convergence still fails closed, except a pure append of a completed `### Re:` response, which is appended to the compaction message and kept in the post-compact exchange.
- Compact Exchange admission waits for editor quiescence only for edits that can touch the exchange cell or another non-`agent:run` region, including a half-written queue item. Typing that is only inside `agent:run` does not defer exchange compaction.
- Template-mode partial exchange compaction follows the same unresolved-tail rule when keeping recent `### Re:` sections.
- Exchange compaction moves only complete terminal response cells, never a
  partial prompt/response cell, into the ordinary sibling
  `<document>.exchange-archive.md`. It maintains the tracked
  `<document>.response-index.md`, whose `[#r-…]` locators bind archive path,
  stable anchor, content checksum, and last action. A prompt-only exchange is
  not archiveable and remains live.
- The live document, sibling archive, and response index are one selective Git
  transaction. Retained response bodies/tombstones are GC-eligible only after a
  receipt verifies all three exact blobs in the resulting commit. Commit or
  receipt failure retains them. Response or decision-evidence references may
  not be orphaned by compact or `session-check`.
- `#respindexorphan`: a queue strike that nests a worker hand-back or stopped
  row as a structured `**Response [#r-…]**` projection (exact `Timestamp` and
  `Summary` children) mints an id no exchange cell owns. While present, that
  projection is its own response evidence, so any number of them never fail
  the orphan guard. The commit that records a projection also indexes it
  (archive cell plus `action="indexed"` locator) in the same Git transaction,
  so backlinks keep resolving after the operator deletes the tree.
  `agent-doc repair <FILE> --session-check-heal` indexes every such projection
  already committed in `HEAD` (no single-id limit, no history walk) unless
  current authority rewrote its summary.
- Recovery order is retained state, tracked response index/archive, rebuildable
  SQLite response-location cache, then checksum-verified Git trailer
  candidates. Ambiguous deletion returns structured restore, detach-reference,
  and replace-evidence choices without changing editor authority. Git history
  is never a normal lookup path.
- `--commit` closes compacted state through the normal binary-owned commit path. It commits only the compacted snapshot state; any unresolved post-boundary prompt left visible remains the next prompt-bearing diff for a later `agent-doc <FILE>` cycle.
- Controller-local compact continuation facts must pass through the same typed
  admission and deduplication boundary as external events and enter the existing
  document graph before publication returns. Compact replies must not wait for
  whole-project ledger rehydration to make a retained continuation visible.
- The initiating command treats its typed `retained_pending` outcome as accepted
  asynchronous work and exits successfully after printing the continuation note;
  only a repeated/foreign `already_pending` request exits nonzero. Neither outcome
  claims that the compact is already in HEAD.
- Editor-visible compact text still requires an exact native-save receipt. Both
  pending delivery and an already-visible retained target keep the latest-durable
  save effect active until the write settles; visibility alone must not strand
  the compact continuation before snapshot and commit. A semantically rebased
  visible target saves that exact current text without emitting another CRDT write.
- When a retained captured-response write overlaps exchange compaction, the
  response is materialized if the current compact target references an archive
  containing that exact response. Retained-response settlement must use that
  archive proof before classifying lineage or replaying a missing response, so
  it neither strands the compact continuation nor restores archived text into
  the live exchange. Missing, out-of-scope, or unrelated archives fail closed.
- The controller must carry that intentional split as two targets through the whole transaction. Editor-buffer flush and relay fallback repair use the live target (including unresolved input); snapshot staging and post-commit HEAD verification use the committed target. Closeout must not force a whole-buffer relay rebootstrap when the live target is already converged, and must fail closed instead of overwriting a concurrent live-editor change.
- If compact reaches the pre-write barrier while an earlier editor delivery is retained, it may subsume that pending projection only when the typed retained state and the relay's exact canonical text prove the same base used to derive the compact successor. The successor still requires normal CRDT compare-and-swap and editor-delivery settlement. Relay drift, detached authority, and unrelated errors remain fail-closed, and this state must not prescribe `commit` or `write --commit` because no response cycle owns the earlier projection.
- The retry guidance for that pre-write-only refusal names the compact mutation:
  retry the same compact after editor convergence. It must not fall through to
  generic response-cycle recovery guidance or suggest a forced disk write.
- An exchange whose archiveable body is nothing but one rendered compact
  summary (the `### Session Summary` heading, its `*Compacted. ...*` archive
  pointer, the `Compacted content:` header and `- ` digest bullets) is already
  compacted: compact is a no-op there, like an empty component, and writes no
  archive (`#compactsummaryonly`). Re-compacting it would only archive the
  summary into a summary whose digest is a pointer to a pointer. Any other text
  before the boundary is real content and still compacts.

## init

Two modes:

- `agent-doc init` initializes the project-level `.agent-doc/` directories and installs bundled skill content.
- `agent-doc init <FILE> [TITLE] [--agent NAME]` scaffolds a new session document and lazily runs project init first when needed.
- `agent-doc init <FILE> [TITLE] [--agent NAME] --artifact <ARTIFACT.md>` scaffolds an artifact session. Repeat `--artifact` to aim one control session at more than one file. `<FILE>` is one normal template control session (`agent_doc_format: template`, `<!-- agent:run -->`, and `<!-- agent:exchange -->`) whose queue names each artifact path and no other work. Each artifact is ordinary markdown: no `agent:*` marker, no `agent_doc_format`, and no `## Draft`. The worker edits that whole file. The binary keeps writing inside the session elements. There is no `agent:artifact` element. `--mode append` cannot be combined with `--artifact`. Omitting `--mode` still writes the template session. The command fails if the session file already exists, if an artifact path is the session file, if the same path is repeated, if an artifact path is not `.md`, or if an existing artifact is already an agent-doc session (`agent_doc_session:`, `agent_doc_format:`, or an `<!-- agent:` marker). An existing ordinary markdown artifact is left byte for byte. A missing artifact is still created as ordinary markdown. With one artifact and no title, the title comes from that file. With several artifacts and no title, the title is `Untitled Session`.
- `agent-doc artifact bind <SESSION.md> <ARTIFACT.md>...` binds those paths on an existing template session. Each new path is one top-level `- [ ]` row appended to `agent:run` (the `id="main"` run, when several runs exist). Other queue rows stay. A path that is already bound stays one row. A missing `.md` file is created as ordinary markdown. An existing file is not rewritten, and a file that is itself a control session is refused. Bind does not commit.
- `agent-doc artifact unbind <SESSION.md> <ARTIFACT.md>...` removes each matching top-level `agent:run` row and the nested lines under it. A claim glyph or a generated `[#q-…]` on that row still matches the path. The markdown file is left in place. A path that is not bound fails the command with no write. Unbind does not commit. `agent:loop` is not a bind target.
- Closeout still commits the control file only. An artifact file is not committed merely because the session turn ended.
- Project init reports only installs it made: the skill installer prints the
  real harness and path. When no harness is detected from the calling shell
  (the generic `.agent/skills/` target, which no harness reads on its own), init
  prints the `agent-doc skill install --harness <claude|codex|grok|opencode>` /
  `--all` command to run. It never claims a `.claude/skills` install it did not
  make. Its next steps name the first-document command, the three ways to run a
  turn, that `.agent-doc/` is local state to ignore in git, and the README
  `#getting-started` link.

## Top-level help

`agent-doc --help` ends with a short `Getting started:` block (project init,
skill install, plugin install, first document, first turn) and the README
`#getting-started` link, so a new user is not left with only the full command
list. The block, the README "Getting started" section, and the book Quick Start
teach the same commands; `tests/test_cli.rs` runs the README and Quick Start
commands in order on a clean temporary project (network and agent commands are
parse-checked with `--help`) and pins the help block against the README.

## install

`agent-doc install [--editor jetbrains|vscode] [--skip-prereqs] [--skip-plugins]`

- Verifies `tmux` and the configured agent CLI are present unless skipped.
  A tmux client with no running server ("no server running", or "error
  connecting to <socket> (No such file or directory)") is `ok`: that is the
  normal state of a fresh machine and agent-doc starts a server on first use.
  Only a handshake failure against a server that exists reports `BROKEN` with
  the `tmux_bin` hint.
- When `codex` is on PATH and its `codex features list` has a `code_mode_host`
  row, also checks for the Codex code-mode host (`codex-code-mode-host`, the
  executable Codex runs every `exec` tool cell in). It is looked for beside the
  native `codex` (the canonicalized PATH entry, or the npm package's
  `vendor/<triple>/bin` when that entry is the `codex.js` launcher), then on
  PATH. Found nowhere reports `codex ... BROKEN` with a reinstall hint: a bare
  `codex` binary outside a complete Codex package cannot run tools (GH #411).
  A launcher whose native binary cannot be located reports "not verified", never
  `BROKEN`. agent-doc does not spawn the host itself; this is a diagnosis only.
  The same probe stops the Codex Stop hook from requesting another dispatch
  while the host is missing (GH #459, `#codexcodemodehost`).
- Installs editor plugins either for the requested editor or for auto-detected editors.
- Local source installs inside the `agent-loop` workspace must resolve sibling crates without ad hoc Cargo patch flags.

## diff

`agent-doc diff <FILE>` prints the unified diff between the saved snapshot and the current document.

## read

`agent-doc read <FILE> [--component NAME]` prints the current authoritative
document content, or the body of one named template component. An unknown
component name is an operator usage error on both attached and detached
documents: it exits unsuccessfully with the document's valid component names
and never emits the dogfood `ACTIONABLE_AGENT_DOC_FIX_PROMPT` terminal-failure
banner.

## response-toc

`agent-doc response-toc <FILE> [--id BACKLOG_ID] [--query TEXT] [--limit N] [--json]`

- Lists lightweight locators for current live `### Re:` sections plus matching archived response sections for the same document.
- `--id` accepts either `restoc` or `#restoc` and filters both live and archived entries.
- `--query` matches normalized heading/body text.
- Output locators are stable enough for follow-up `response-fetch` calls, for example `live:3` or `archive:.agent-doc/archives/hash.md#2`.

## response-fetch

`agent-doc response-fetch <FILE> --locator LOCATOR [--before N] [--after N] [--json]`

- Loads the exact live or archived response section referenced by a `response-toc` locator.
- `--before` / `--after` include adjacent response sections from the same source so agents can pull bounded neighboring context on demand instead of rereading whole exchanges or archives.
- Archive fetches read from the derived archive index; callers do not need to open sqlite directly.

## archive-index

`agent-doc archive-index <FILE> [--rebuild]`

- Builds or refreshes the derived sqlite compacted-turn and response-location index at `.agent-doc/archive-index.db`.
- The index is rebuildable from archive Markdown and tracked response indexes;
  sibling archive Markdown plus its tracked checksum index remain canonical.
- `--rebuild` drops all derived rows and recreates them from the archive corpus.

## archive-search

`agent-doc archive-search <FILE> [--query TEXT] [--id BACKLOG_ID] [--session SESSION_ID] [--limit N] [--json] [--rebuild]`

- Queries indexed compacted-turn chunks rather than rereading archive markdown manually.
- Results are ranked to prefer the current document, exact `#id` matches, and recent archives.
- `--id` accepts either `sqlarcidx` or `#sqlarcidx`.
- `--rebuild` refreshes the derived index before search.

## memory

`agent-doc memory index <FILE> [--db PATH] [--json]`

`agent-doc memory search <FILE> --query TEXT [--db PATH] [--limit N] [--json] [--rebuild]`

- `memory index` writes first-class agent-doc session memory events into `<project>/.tsift/memory.db` by default.
- Indexed surfaces are current `agent:backlog`, `agent:review`, `agent:icebox`, `agent:done` (including repo-relative `.done.md` archives), and live exchange `### Re:` response sections.
- `memory search` searches indexed events plus the current document's parsed tracked work so dedupe/review checks can detect already-tracked or already-fixed items before a full agent cycle.
- The implementation uses the shared `tsift-memory` library crate directly. The heavy codebase index remains in the tsift CLI and is not part of the per-cycle hot path.
- `--rebuild` indexes the current document before searching; `--json` emits the same report fields used by automation.

## reset

`agent-doc reset <FILE>` clears the saved session id and document-keyed recovery rows in `state.db`. `agent-doc reset --from-current <FILE>` clears the saved session id and rebuilds the typed baseline plus CRDT recovery checkpoint in `state.db` from Lazily current markdown. It never imports a file-sidecar candidate into live authority.

`agent-doc reset --from-current --preserve-session <FILE>` refreshes the typed baseline and recovery checkpoint while leaving frontmatter and the active `state.db` transaction intact. The retained response intent is rebased semantically onto the operator-approved current markdown; no capture or baseline file is written.

## status set

`agent-doc status set <FILE> --text "<current result>" [--force-disk]` performs a focused `agent:status` update independently of response writeback. It uses editor-aware convergence by default, applies the component's additive or replace `sync-mode`, and attributes the landed status-only delta to the agent document baseline. It never captures or appends a response, seals or commits the active cycle, or mutates queue state. `--force-disk` is the explicit recovery/headless transport override. `--text` is the result only; when it carries its own `<!-- status:sync -->` block it is parsed as a full status body and the block is replaced, never nested (see `specs/02-document-format.md` § Structured status-sync writes).

## status repair

`agent-doc status repair <FILE> [--force-disk]` is the binary-owned recovery for the `agent:status` shape preflight refuses as `duplicate or nested status:sync blocks` (or an unclosed/orphaned delimiter). It folds the structure into exactly one managed block — keeping the latest innermost sync payload, moving free-form prose that leaked inside a wrapping block back outside without duplicating lines the outside prose already has, and dropping superseded payloads and orphaned delimiters — and leaves every byte outside `agent:status` unchanged. A well-formed document is a no-op (no write). It lands like `status set`: editor-aware convergence by default (safe while an editor holds the document), the status delta attributed to the agent baseline, and no capture, seal, commit, or queue mutation.

## place set

`agent-doc place set <FILE> --id <id> --text "<answer>" [--force-disk]` replaces only the bytes inside the `place:out` block of that `agent:place`. It uses editor-aware convergence by default, attributes the landed delta to the agent document baseline, and records the prompt hash it answered. It never captures or appends a response, seals or commits the active cycle, or mutates queue state. `--text` is the answer only and must not contain comment delimiters. Repeating the same answer is a no-op write. `--force-disk` is the explicit recovery/headless transport override.

## place repair

`agent-doc place repair <FILE> [--force-disk]` is the binary-owned recovery for the `agent:place` shape preflight refuses as a missing, unclosed, duplicated, or orphaned `place:out`. It folds each place into exactly one block, keeping the latest payload, and leaves every byte outside those places unchanged. A well-formed document is a no-op (no write). Nested `agent:place` regions are not unnested. It lands like `place set` except it does not record an answer: editor-aware convergence by default, the delta attributed to the agent baseline, and no capture, seal, commit, or queue mutation.

## clean

`agent-doc clean <FILE>` squashes all `agent-doc:` commits for the file into one via `git reset --soft`.

## skill

`agent-doc skill install [--harness HARNESS | --all] [--root DIR] [--reload MODE]`

- Every target-selection path reports whether its installed `SKILL.md` content changed: auto-detected harness, explicit `--harness`, explicit `--root`, Grok, and `--all`.
- When the selected install changes at least one skill and `--reload restart` is present, stdout includes `SKILL_RELOAD=restart`; any other explicit reload mode emits `SKILL_RELOAD=compact`.
- An already-current install emits no reload signal. Runbook, OKF, hook, and config reconciliation still runs idempotently but does not by itself require the agent to reload skill instructions.

## gc

`agent-doc gc [--root DIR] [--dry-run] [--database-only | --retired-stores]`

- `--database-only` skips file scanning, actor cleanup, and supervisor effects. It reports allocated/free bytes and ledger row counts, runs the existing superseded-history retention on database open, and reclaims sufficiently fragmented free pages. It preserves live recovery facts, queues, and session documents. Pairing it with `--dry-run` uses a read-only SQLite connection without schema initialization or retention; a missing database remains absent. Reported free bytes are reusable pages, not a promise that every byte will be returned to disk.

- `--retired-stores` (`#livebuffergc`) uses an explicit allowlist of retired `.agent-doc/` stores.
  - `live-buffer/` held editor text before the Lazily/CP CRDT became the live text authority in 0.34.160.
  - `patches/` delivered file-watcher patches and signals before PID-scoped IPC and typed Lazily delivery.
  - `plugin-owner/` held editor leases before live replica registration provided ownership and liveness.
  - `ack-content/` held editor content acknowledgements before typed Lazily receipts.
  - `op-capture/` held captured editor operations before typed Lazily editor-op epochs.
- With `--dry-run`, the command lists each store's path, file count, bytes, and last write. Removal is scoped to the allowlisted directories directly under `<root>/.agent-doc/`. A symlink at `.agent-doc/` or a store root is refused and left in place, as is a store root that is not a directory. Removal unlinks symlinks inside a store and preserves their targets. It continues past entries it cannot delete, prints `[gc] retired store <name>: failed to remove <path>: <error>` for each, and exits non-zero when any entry was left. Plain `agent-doc gc` and `agent-doc gc --dry-run` report retired stores and print the `--retired-stores` commands. Preflight auto-GC skips retired stores. For a `$HOME/.agent-doc` lazy root use `agent-doc gc --root ~ --retired-stores --dry-run`.

- Garbage-collects legacy snapshot residue, locks, hooks, repair diagnostics, sockets, and dead transactional rows under `.agent-doc/`.
- The orphaned-socket cleanup keeps sockets whose supervisor PID is alive or whose socket still answers.
- Stale `starting` actor records older than one hour are closed unless a live supervisor PID still has a fresh supervisor heartbeat proving the actor is booting; this updates the controller SQLite store transactionally. A live PID with a stale heartbeat is treated as stuck startup state.
- A controller wedged in handoff `Preparing`/`Promoted` past the seconds-scale stuck-handoff threshold (`AGENT_DOC_STALE_PREPARING_CONTROLLER_SECS`, default 45s) is terminated (#kqr6 / #sjwm / #stuckhandoff). Unlike the stale-`starting` actor cleanup — which closes a projection record and cannot stop a live process — this kills the live wedged `controller serve` process (verified by `/proc` cmdline and never self) so it stops racing the IDE listener on `ipc.sock`, then supersedes the bootstrap with `Failed` so the next bind promotes a clean controller and the `1002 → 1004 → 1006` respawn loop cannot continue. Before promotion, the process-local `outgoing_handoff_in_flight` owner suppresses this watchdog only while the recorded handoff is fresh; a blocked background worker cannot keep a build-skew/no-replica controller in `Preparing` forever. After promotion, the process-local drain deadline protects legitimate accepted work while the matching pid+generation `predecessor_drain_lease` protects it from external reapers; neither reuses the 45s pre-promotion clock. A promoted controller's immutable argv can still say `--handoff-state preparing`; that argv is discovery evidence only. While the authoritative bootstrap records a fresh replacement handoff, orphan scanning uses its handoff start time rather than the predecessor's process age and cannot reap the healthy predecessor/replacement transition. A process's age is measured from its kernel start time (`/proc/<pid>/stat` `starttime` plus `/proc/stat` `btime`), never from the `/proc/<pid>` directory mtime, which procfs stamps at inode instantiation and which made every controller look freshly launched (GH #263); an unreadable start time counts as age 0, so a controller whose age cannot be proven is kept, never reaped on age alone. It logs `stale_preparing_controller_reaped pid=… generation=… age_secs=… caller=…`. The same reaper runs as a self-heal step at controller bind (`connect_or_launch`) before any handoff/promote, and is exposed for operators as `agent-doc admin reap-stale-controllers [--dry-run]` (replacing the manual `pkill -f 'controller serve … --handoff-state preparing'`). `--dry-run` reports without killing.
- A detached controller serving a test-style temporary project root (`.tmp*`
  directly under `/tmp`, `/var/tmp`, or `/dev/shm`) exits after 60 seconds with
  no active or newly accepted clients. The classifier is deliberately narrow;
  persistent project roots and live clients are never reaped by this idle rule.
- Prunes accumulated pre-mutation recovery tags (`#x8aw`): keeps the newest `KEEP_RECOVERY_TAGS` (20) `agent-doc/<doc>/pre-auto-run-N` and `pre-compact-N` tags **per `<doc>/<slug>` series**, deleting older ones. One tag is created per queue auto-run / compaction, so without pruning they grow unbounded over a document's life. Best-effort: a non-git root or git failure is a no-op. `--dry-run` reports the deletions without applying them.
- Reconciles per-installation navigation lane sessions with the project's `editor_navigation`
  (`#ideriderindependentnav` P5; see [Session tmux commands](07-session-tmux-commands.md)): under
  `shared` it folds each document pane of a lane session agent-doc created back into the project
  session's `stash` window and closes the emptied lane; under either mode it closes a lane
  session with no document pane, no busy pane, and no attached client. Sessions without the
  `@agent_doc_navigation_lane` mark for this root are never touched. Prints
  `[gc] navigation lane <session>: ...` per planned action; `--dry-run` changes nothing. A
  project without a `tmux_session` pin skips this step without reading tmux. The project
  controller also runs this reconcile on its own when an editor installation retires and at its
  start under `shared` (`#ridernavp6gc`), so `gc` is only needed for lanes of installations the
  running controller never saw.
- `preflight` runs the full orphan-file GC automatically at most once per day via a coordination throttle in `.agent-doc/state.db`; `preflight`, `start`, and `sync` still run the lightweight stale-`starting` actor cleanup every cycle.

## checkpoint

`agent-doc checkpoint <FILE> [--restore TAG] [--diff TAG]`

- Guided recovery for the pre-mutation checkpoint tags created by `compact` (`pre-compact-N`) and the queue auto-run (`pre-auto-run-N`, `#misfire-recovery-snapshot`). Named `checkpoint` because `recover` is already a `repair` alias for orphaned-response recovery, a distinct concern (`#kc5e`).
- Default (no flags): lists the document's checkpoint tags newest-first (commit date, then ordinal) with short SHA, date, and subject, plus the inspect/restore command hints.
- `--diff TAG`: prints `git diff <TAG> -- <FILE>` so the operator can see what changed since the checkpoint.
- `--restore TAG`: runs `git checkout <TAG> -- <FILE>`, restoring **only** that document from the checkpoint (other files untouched), then prompts the operator to review and commit. Surgical and non-destructive to unrelated files — it never resets the whole tree.
- A document with no checkpoint tags prints guidance rather than erroring.

## preflight

`agent-doc preflight <FILE>` emits non-blocking `warnings[]` in its JSON contract. When frontmatter `agent:` is set and differs from the active harness detected from Claude Code, Codex, or OpenCode environment markers after alias normalization, preflight emits `code: "harness_mismatch"` and keeps running; the skill surfaces the warning and continues with the active harness attribution and closeout path.

When `agent_doc_format: template` selects strict component-patch closeout, preflight emits a structured `response_contract` naming `--template`, the matching `<!-- patch:exchange -->` / `<!-- /patch:exchange -->` envelope, `plain_stdin_allowed: false`, and `recap` (`opening_marker`, `closing_marker`, `format_runbook`, and `required: true`) naming the turn's `patch:recap` block and its shared format (`#agentrecap`); it also prints the same requirement as a concise diagnostic before the JSON. Inline/append documents omit this field. This is an early instruction contract: an agent-authored `write --commit` / `finalize` refuses a missing or blank `patch:recap` before capture, and still rejects markerless strict-template input before capture or mutation. Binary-owned replay of an already captured response does not consult `required` and still lands without a recap. Format findings stay advisory.

When the active document lives in (or beside) an `agent-doc` source checkout, preflight also emits `code: "stale_install"` if any installed/built artifact (`~/.cargo/bin/agent-doc`, the lib-installed `~/.cargo/bin/libagent_doc-*.so` cdylib, or the freshest built binary/cdylib from `target/release` and `target/local-install/release-local`) predates the newest buildable source-file mtime by more than a 300-second grace window (`#install-stale-guard`). The warning distinguishes a committed gap from newer uncommitted source edits, but remains advisory in both cases: an unrelated document session surfaces it and continues without rebuilding, while the cycle that owns development/release of the agent-doc source tree owns `make install` and the supervisor owns the safe recycle. This prevents concurrent source-tree development from stalling an otherwise independent queue drain while still identifying committed fixes that are not yet active. The check is best-effort and silently no-ops when no `agent-doc` source repo is locatable (for example a prebuilt or PyPI install); the source repo is found at the document's git root or its `src/agent-doc` submodule.

Preflight also emits `code: "agent_doc_runtime_state_tracked"` when git tracks agent-doc runtime state under the document project's `.agent-doc/` (`#trackedagentdocstate`): the SQLite store and its sidecars (`*.db`, `*.db-wal`, `*.db-shm`, `*.db.lock`), logs (`*.log`, rotated `*.log.<date>`, `*.jsonl`), `*.lock`, `*.sock`, `*.json`, `*.stamp`, `*.pid`, and any file inside a runtime-only directory such as `logs/`, `locks/`, `crdt/`, `snapshots/`, `patches/`, or `supervisor/`. Intentionally tracked configuration and notes (`project.md`, `config.toml`, `components.toml`, hand-written Markdown such as `live-repro/*.md`) never warn. The message names up to three tracked runtime paths, tells the operator to `git rm -r --cached` them (files stay on disk), ignore `.agent-doc/`, and back up `.agent-doc/` in other checkouts before they pull the untracking commit, because that pull deletes their copies. The check runs one `git ls-files -- .agent-doc` from the project root and is fail-open: no project root, no repository, or a git error yields no warning.

Before preflight performs document-mutating recovery, commit, pending maintenance, or duplicate-residue cleanup, it waits for the shared editor typing indicator to become idle. The recorded cycle baseline is captured from the same stable visible content used for diff computation, not from an earlier pre-debounce cleanup projection. It is binary-owned cycle state; preflight emits no `baseline_file` path and no command accepts one.

`agent-doc preflight --probe <FILE>` runs the same inspection (recovery, commit, queue analysis, diff, JSON output) but is a **pure inspection probe**: it never opens a `preflight_started` cycle (`#preflight-probe-side-effect-free`). The default (dispatch/response-bound) preflight opens that cycle so the upcoming response is bound to it; a diagnostic probe is not response-bound, and an open `preflight_started` cycle left by a probe is exactly the state that later wedges `session-check`. Use `--probe` for diagnostic/recursive-guard inspection so the probe leaves no open cycle behind (a terminal `committed`/`abandoned` cycle from the idempotent commit step is still acceptable). Internal response-bound callers such as `orchestrate` keep the default cycle-opening behavior.

A response-bound preflight invoked from the authoritative actor's own pane may re-enter its existing fresh `preflight_started` cycle (`#preflightinbinary`) instead of treating that cycle as interrupted. This exception requires both pane and live harness to match the generation-fenced actor record, and the cycle must remain uncaptured and younger than the stalled-cycle deadline. Registry-only, desired-harness, non-owner, stale, and response-captured cycles receive no exception and continue through fail-closed recovery. This ordering lets a same-owner sibling queue edit be classified against the active turn scope without abandoning or falsely committing the response that is still running.

## audit-docs

`agent-doc audit-docs [--root DIR]`

- Audits instruction files such as `CLAUDE.md`, `AGENTS.md`, `README.md`, and `SKILL.md` for path accuracy, actionable content, and line budget.
- Discovery prunes heavy skip directories before descent so audit time is spent on real instruction surfaces.
- Generated agent-doc instruction surfaces are audited as release artifacts: if a root `AGENTS.md`, `.codex/AGENTS.md`, `.opencode/skills/agent-doc/SKILL.md`, or `.claude/skills/agent-doc/SKILL.md` still carries the agent-doc managed frontmatter/sections, it must match the content rendered by the running binary. Without `--root`, a submodule checkout audits the git superproject install root used by normal release installs **and** the submodule checkout itself: `skill install` resolves to the superproject, so submodule-local copies such as `src/agent-doc/.claude/skills/agent-doc/SKILL.md` are otherwise never content-checked (`#skillinstallstalemirror`). With explicit `--root DIR`, generated surfaces are checked under `DIR` exactly. Custom root instruction files that do not look agent-doc-managed remain user-owned and are not rewritten or failed for content mismatch.
- Installed runbook bundles are audited against the running binary (`#skillinstallstalemirror`). In a managed harness runbook directory (`.claude/skills/agent-doc/runbooks/`, `.opencode/…`, `.codex/skills/agent-doc/runbooks/`, `.cursor/rules/runbooks/`) a stale file, a missing file, and unbundled Markdown all block. A surviving retired `.codex/runbooks/` mirror blocks until `skill install` migrates it away. A directory listed in `skill_runbook_mirrors` is shared with project-owned runbooks, so it blocks on a stale or missing bundled file only and never on extra Markdown.
- `make check-fast` is the affected-scope iteration tier; it follows changed Rust packages through their transitive reverse dependents and dispatches relevant non-Rust checks, but never produces release proof.
- Both tiers compile the Rust workspace once per edit: one `cargo build --workspace --all-targets` resolves features exactly as nextest's workspace test build does and uplifts `target/debug/agent-doc` and the cdylib; nextest, the batched controller-heavy binaries (`scripts/run-batched-tests`, one libtest process per binary, binaries run concurrently), `sim-medium`, `sim-net`, `cross-editor-simworld`, and `check`'s `audit-docs` select from that build instead of re-resolving features with `-p` or a root-only invocation. `check-fast` selects affected packages with a nextest filterset over the same build, so the following `make check` reuses its artifacts.
- `make tla` skips only when a passing run's content receipt matches: every byte under `formal/tla/`, `scripts/run_tla.sh`, `java -version`, and the JVM option variables. Receipts live in the user cache (`$XDG_CACHE_HOME/agent-doc/check-receipts/`, shared by worktrees, content-addressed like sccache; `AGENT_DOC_CHECK_RECEIPT_DIR` overrides it); `AGENT_DOC_TLA_FORCE=1` reruns. `scripts/run_tla.sh --fingerprint` prints the fingerprint: CI caches the receipt directory under exactly that key, so a PR that changes no model skips the sweep, and the nightly `tla-nightly.yml` forces every check (`#citlareceipt`). A run executes its TLC checks concurrently (`TLA_JOBS`, default `nproc/4` capped at 8), each with a private `java.io.tmpdir`, metadir, and log, and judges every verdict with the same pass / must-violate rules as the serial run.
- `make check`'s `clippy` step lints every workspace member: `cargo clippy --workspace --all-targets --all-features -- -D warnings`. The workspace has no `default-members`, so dropping `--workspace` would lint only the root `agent-doc` package; `check-fast` lints only the affected packages and is not a substitute.
- `make check` runs `audit-docs` once after integration and release-version projection and records a worktree-local content/toolchain receipt. `make release` first runs cheap version/editor-parity checks, then reuses independently recorded full-suite and tmux-CI receipts only when repository paths/bytes and toolchains still match; staging, committing, or tagging identical bytes does not invalidate proof. An audit reachable only from `precommit` therefore cannot gate a release.
- Release coordinators integrate every completed claimed queue fix ready at the pre-version batch boundary, then run one version/check/install train. `make release` times and reports `tag-publish-handoff` independently from `local-install-full`; it runs the full-profile install once, after the tag push, and preserves a successful publish outcome even when that local install fails.
- Filesystem mtime freshness is advisory for agent-doc audits. Source-only changes may print `Mtime advisory` rows for broad prose or instruction files, but they must not fail the command unless a content-based check also reports blocking drift.

## ops summary

`agent-doc ops summary [--project-root DIR] [--limit N] [--json]`

- Reads `.agent-doc/logs/ops.log` and groups high-signal operational events by document path and session id when the log line provides them.
- The tracked event families are `ipc_write_consumed`, `commit_success`, `commit_noop`, `route_dispatch_start_proven`, `route_submit_issue`, `post_commit_user_follow_up`, `post_commit_local_drift`, `session_clear_active_pane_allowed`, `session_clear_protected_input_guard_refused`, legacy `session_clear_live_busy_guard_bypassed` / `session_clear_live_busy_guard_refused`, current `session_clear_live_busy_guard_blocked`, `route_authoritative_actor_starting_not_ready`, route/start replay lines (`route_starting_actor_timeout_coalesced`, `route_cycle_start_missing*`, `ipc_socket_sidecar_timeout`, `run_preflight_timeout`), closeout/capture drift lines (`interrupted_cycle_detected`, `late_fallback_patch_rejected`, `stale_snapshot_reset_drift_blocked`, `commit_blocked_missing_captured_response`, `session_check_commit_boundary_recovered`), dispatch-only route lines with `proof_scope=accepted_only`, `sync_latency` entries with `status=over_budget`, Codex manifest warning storms, SQLite count markers, session-review guardrails, cross-harness correlation markers, and FlowCore `flow_event` lines. FlowCore lines are grouped first by known high-signal flow/stage/outcome buckets, then by a generic `flow <flow> <stage> <outcome>` bucket so newly typed route/write/commit/session/orchestration events stay visible before a named bucket exists.
- The report also emits ranked `bug_clusters`. Each cluster carries severity, count, latest timestamp, example lines, and correlation keys gathered from `file`, `session` / `session_id`, `cycle` / `cycle_id` / `capture_id`, and Codex/Claude thread markers. Closeout/capture drift, route/start replay gaps, Codex warning storms, SQLite correlation counts, cross-harness markers, session-review guardrails, and working-tree drift are clustered separately so repeated expected no-op closeouts do not bury actionable failures.
- Follow-up prompt drift after an already-committed response is expected operator activity, not anomalous local drift. Human and JSON summaries must bucket `post_commit_user_follow_up`, `post_commit_local_drift kind=user_follow_up`, and `commit_noop drift_kind=user_follow_up` separately from `working_tree_edits` drift/noops so routine reruns do not hide real dirty-working-tree anomalies.
- Already-current no-op closeouts with `commit_noop drift_kind=none` are expected closeout confirmations, not actionable drift. Protected-input clear refusals are expected fail-closed operator guardrails and must be bucketed separately from busy-clear failures or other actionable session problems.
- `--limit` scans only the trailing N log lines, defaulting to a bounded recent tail; `--limit 0` scans the full log.
- Human output is optimized for quick operator review. `--json` emits the same buckets for editor plugins or dashboards.

`agent-doc ops diagnose [--project-root DIR] [--file FILE] [--cycle-id ID] [--patch-id ID] [--session-id ID] [--limit N] [--json]`

- Requires at least one correlation key from `--cycle-id`, `--patch-id`, `--session-id`, or `--file`.
- Gathers a source-grouped diagnosis report from `.agent-doc/logs/ops.log`, the `state.db` event/projection ledger, harness session logs, editor/plugin debug logs, Codex hook records, hook payloads, and controller actor/session state. Large recovery projections may be summarized as cold evidence, but live state is never inferred from a file transport.
- Text log sources match by path or line content and obey the same `--limit` tail contract as `ops summary`; `--limit 0` scans full text files.
- JSON sources are redacted before output, large payload fields are summarized instead of dumped, and `--json` emits the structured source/match report for editor plugins or reproducible bug attachments.

## prompt

`agent-doc prompt <FILE>`

- Detects active permission prompts from Claude Code and OpenCode panes by scanning the captured pane footer.
- Supports Claude Code bracketed legacy options, Claude Code numbered-list options, and OpenCode horizontal `Allow once` / `Allow always` / `Reject` permission rows.
- `prompt --answer` uses Claude Code's vertical Up/Down movement for Claude prompts and OpenCode's Tab/BackTab selector movement for OpenCode permission prompts. OpenCode prompt detection captures panes with ANSI attributes so the currently highlighted option is read from the TUI state before navigation; plain-text captures are not sufficient because they lose the highlight. Selecting OpenCode `Allow always` also sends the follow-up confirmation Enter because OpenCode opens a second `Always allow` confirmation prompt before persisting that choice.
- `--answer N` selects an option by one-based position in the parsed `options` array, not by the option's displayed TUI label number, then presses Enter.
- `--all` polls every live session and serializes prompt fields flat on each entry: `session_id`, `file`, `cwd`, `active`, optional `question`, optional `options`, and optional 0-based `selected`. Editor integrations must answer from the entry's `cwd` so prompts owned by submodule or sibling project roots do not run against the wrong registry.

## skill

`agent-doc skill install` writes the bundled skill into the current project, and `agent-doc skill check` compares the installed copy to the bundled version.

- The installed skill always renders `agent-doc-version` from the running binary version. Installed copies are the installer's output, never a `release-version` sed target: stamping a new version into a copy whose body was never regenerated makes a stale install look current to every version-marker reader (`#skillinstallstalemirror`). `release-version` projects the version into bundled skill *sources* only and then invokes the installer.
- `--root DIR` installs into an explicit root. Bare root resolution prefers the git superproject, so a submodule-local install (for example `src/agent-doc/.claude/skills/agent-doc/SKILL.md` in a dogfooding checkout) is unreachable without it; `make install` and `make install-full` run both the bare and the `--root .` install.
- Runbook install targets: the four managed harness directories are exclusive (unbundled Markdown is reaped), directories listed in the project `skill_runbook_mirrors` config are refreshed in place but never created and never reaped, and the retired `.codex/runbooks/` mirror is migrated away.
- Harness-specific reload flows must use explicit `--harness` selection rather than environment guessing.
- **One owner for the project hook set (`#nestedhookdrift`).** `required_claude_project_hooks` in `src/skill.rs` is the single list of agent-doc hooks a project `.claude/settings.json` must carry: `UserPromptSubmit` preflight (timeout 120s, raised to fit a larger admission budget) and `turn-status active`, `PostToolUse` steering (10s), `Stop` claude-stop (15s) and `turn-status idle`, `PreToolUse` coined-id, `SessionStart` `turn-status idle`, and `PreCompact` `agent-doc hook pre-compact` (15s, `#autohandoff`). Every writer goes through `ensure_claude_hooks_in_settings`: additive and idempotent, operator hooks and keys keep their bytes and order (the tree is parsed order-preserving), a missing hook is appended at the end of its event, only agent-doc's own entries get a raise-only timeout repair, and the file is written only on a real change, with each added or updated hook logged. A file that already wires an agent-doc hook is always repaired. The FIRST install (creating a missing file, or adding hooks to one that wires none) needs `.agent-doc/` in that directory AND a session document there (agent-doc frontmatter, a `[documents] include` match, or `auto_session_for_all_md`): preflight and `start` require their own document to live in the directory, the known-project fan-out runs a bounded scan (hidden, `_`-prefixed, build-output and nested-repo directories skipped), and only an explicit `skill install` or `skill hooks --fix --root DIR` installs without one, because `.agent-doc/` state alone appears in every repo a controller or fixture ever touched. A reconcile never writes inside a `.agent-doc/`, `.claude/`, or `.git/` directory, and never writes the Claude user layer (`$HOME` / `$CLAUDE_CONFIG_DIR`, guard only) or, in a test process, outside the runtime scope. Reconcile call sites: preflight admission (`UserPromptSubmit`, both the session's settings and the document's own git working-tree root, so a submodule gets its own file; a read+parse no-op when nothing is missing), `agent-doc start`, `make install` / `make install-full`, and `agent-doc upgrade` (`skill hooks --fix --known-projects`, run by the upgraded image). This file serves Claude Code and Grok Build (which loads Claude-format hooks from the git root's `.claude/settings.json`); agent-doc never writes `.grok/hooks/*.json`, which Grok would run a second time.
- `agent-doc skill hooks [--fix] [--root DIR]... [--known-projects]` is the drift check: read-only by default, it names each missing or stale hook per project with the exact fix command (`agent-doc skill hooks --fix --root DIR`) and exits 1 on drift. `--known-projects` covers roots served by a live project controller plus the current superproject's `.agent-doc` submodules; checkouts outside both are not guessed at and must be named with `--root`. The controller registry is the process table, so each candidate must be a git working-tree root outside any state directory and outside temp / test-fixture directories (`$TMPDIR`, `/tmp`, `/var/tmp`, a `.tmp*` component); every skipped candidate is logged with its reason.
- Harness installs refresh a managed root `AGENTS.md` mirror when it still looks generated, so `.codex/AGENTS.md` and the root mirror cannot drift across `agent-doc-version` bumps. Custom root `AGENTS.md` files are opt-in and must be preserved.
- Generated Claude, Codex, and generic hot-path instruction surfaces must stay compact: the shared source template is budgeted at 140 lines, and rendered harness-specific surfaces are budgeted at 150 lines. Rare recovery detail belongs in bundled runbooks rather than the always-loaded skill body.

## document

`agent-doc document [--pane <ID>] [--json]` prints the session document the current tmux pane claims: the FILE the no-argument harness entrypoint runs on.

- **No-argument entrypoint.** `/agent-doc` with no FILE (Claude Code, Grok Build, OpenCode) and a plain `agent-doc` message with no FILE (Codex) run the normal session cycle on the document the current tmux pane claimed (`agent-doc claim <FILE>`). The FILE form is unchanged and always wins: an explicit FILE is never replaced by the pane's claim.
- **One binary-owned resolver.** `agent_doc_session_registry_io::pane_document::resolve_pane_document(cwd, pane)` is the only answer to "which document does this pane claim". The pane is `--pane`, else `$TMUX_PANE` (or the controller's typed pane override); tmux's ambient "current pane" is never consulted, so a process outside the pane cannot borrow another pane's claim. The registry is the project root's `.agent-doc/state.db` above `cwd`; a missing registry is read as "no claim" and is never created by the lookup. Entries are compared by canonical document key, so two spellings of one document count as one claim.
- **Fails closed, never guesses.** Exactly one claimed, existing document resolves. Each other case is a typed refusal with a stable `kind` and a remedy naming the explicit-FILE form: `not_in_tmux` (no pane id), `no_project_root`, `registry_unreadable`, `unclaimed` (also names `agent-doc claim <FILE>`), `ambiguous` (the pane is bound to several documents; all are listed and none is chosen), and `claimed_file_missing`. The command prints the document (relative to the working directory when under it, else absolute) and exits 0, or exits 1 with the refusal; `--json` prints `{ok, pane, document, path}` or `{ok:false, pane, kind, reason}`.
- **Hook admission seals the resolved file.** The Claude Code (`hook preflight-user-prompt-submit`) and Codex (`hook codex-user-prompt-submit`) `UserPromptSubmit` hooks recognize a prompt whose first line is exactly `/agent-doc` or `agent-doc` (`bare_agent_doc_trigger`; a `/loop` wrapper is not accepted, the queue auto-loop re-enters with the FILE the contract named). Before session tracking and before the Codex same-turn repeat check, the hook resolves `$TMUX_PANE` with the same resolver and rewrites the prompt into the ordinary `<FILE>` trigger, preserving the harness spelling and any following prompt body (`with_resolved_document`). Session binding, admission, the same-turn repeat identity, and the Stop hook therefore all see one canonical prompt naming the resolved document. The admitted context begins with `[agent-doc] no FILE argument: this turn's FILE is `<FILE>` ...`, before the contract, so the contract marker stays the trailing seal. A resolved path that cannot round-trip as a trigger argument (whitespace, non-`.md`) is refused rather than admitted.
- **Refusal is named, not silent.** A single-line bare trigger whose pane claim does not resolve emits the `cycle contract UNAVAILABLE` marker with `document: (none: ...)`, the refusal reason, and a remedy that forbids guessing a document, shelling `agent-doc preflight` or `agent-doc <FILE>`, running `agent-doc claim` on the operator's behalf, or writing any document. No session is bound and no cycle opens. A multi-line prompt whose first line is the bare command and whose pane does not resolve is pasted content and is left alone (`#pastetriggeradmit`).
- **Connected admission resolves the same claim.** Grok Build admits through the connected MCP tools rather than a `UserPromptSubmit` hook. `agent_doc_admit` called without `file` (or with a blank one) admits the document the MCP server's pane claims, through the same resolver, and returns it as `file` with `resolved_from_pane` and the same `no FILE argument: this turn's FILE is ...` `notice`; the agent uses that `file` for plan, read and finalize. An explicit `file` always wins. A pane that does not resolve is a tool error naming the refusal kind, and nothing is admitted.
- **Direct-exec harnesses.** OpenCode's `/agent-doc` command template expands a missing argument to a plain `agent-doc` prompt and has no admission hook, so its installed skill runs `agent-doc document` first and uses the printed path as FILE, stopping on a refusal.

## outline

`agent-doc outline <FILE> [--json]` reports markdown heading structure, line counts, and approximate token counts.

## build-slot

`agent-doc build-slot [--slots N] [--dir DIR] [--nice N] -- <command...>` runs one heavy build or test command while holding one of the machine's shared build slots, and exits with that command's status (128 + signal when a signal ended it) (`#buildconcurrencygate`). On 2026-11-05 a `subagents` queue dispatched 20 workers whose concurrent `make check` runs drove load to ~100 on 32 cores, causing wall-clock test flakes, a 12.3 s IDE start past the plugin's 10 s kill, and Lazily actor timeouts that failed a closeout.

- **Sizing (pure, `agent_doc_queue::build_slot`).** The base count is `--slots`, else `AGENT_DOC_BUILD_SLOTS`, else one slot per 8 cores (minimum 1). While the one-minute load average exceeds the core count, the open slots are `floor(base * cores / load1)`, never below 1, re-read on every poll, so load the gate does not control slows queued commands without stopping them.
- **Slots.** Slots are `flock(2)` files `slot1..slotN` in one per-user directory shared by every worktree and session: `--dir`, else `AGENT_DOC_BUILD_SLOT_DIR`, else `$XDG_RUNTIME_DIR/agent-doc/build-slots`, else `/tmp/agent-doc-build-slots-<uid>` (never `TMPDIR`, which a harness may make per-session). The kernel releases a slot when the holding process exits for any reason; on Linux the command gets SIGTERM if the gate process dies first. A holder records `pid <pid> in <cwd>: <command>` in its slot file.
- **Waiting.** Waiters queue FIFO on `gate.lock`; only the gate holder polls the slots (every 2 s). The first wait prints `[agent-doc build-slot] all N build slots are busy ...` with each slot's recorded holder; acquisition prints `slot i/N acquired after Ns`. A missing command after `--` is a usage error.
- **Priority.** The command runs `--nice` (default 10) lower than the gate; `--nice 0` keeps its priority.
- **Idle build cgroup (`#buildcgroupidle`).** On Linux the gate first moves itself, after it holds a slot, into a transient systemd user scope `agent-doc-build-<pid>.scope` inside `agent_doc_build.slice` (created on demand over `busctl --user` with `CPUWeight=idle` and `MemoryHigh` = `AGENT_DOC_BUILD_MEMORY_HIGH`, default 50% of RAM). The command and its descendants inherit the cgroup: they use every idle core but yield the CPU to any other cgroup that wants it, which a niceness cannot do across the per-pane and per-session cgroups systemd creates. A gate already inside the slice reuses it.
- **Interactive core reservation (`#buildcpureserve`).** The slice also gets `AllowedCPUs`: every online CPU except the N physical cores the firmware ranks highest (`cpufreq/amd_pstate_prefcore_ranking`, else `acpi_cppc/highest_perf`; ties go to the lowest CPU id), each with all of its SMT threads. N is `AGENT_DOC_BUILD_RESERVE_CORES`, else one eighth of the physical cores (minimum one once there are two), and the build always keeps at least one core; `0` sends an empty set, which clears an older reservation on the live slice. The gate logs `CPUs <list> reserved for interactive work`. systemd accepts `AllowedCPUs` on any slice, but the kernel enforces it only when the user manager has the cpuset controller delegated (the GitHub runner's does not). When the moved process can still run on a reserved CPU, the child and its descendants get a CPU mask without the reserved CPUs instead, and the log adds `(by CPU affinity: the cgroup does not enforce AllowedCPUs)`; `scripts/build-priority.py` reports `reserved_cpus=<list>(affinity)`. If the caller's mask holds only reserved CPUs, it is left unchanged. The idle weight alone holds only against cgroups that meet the slice inside the user manager (tmux panes, terminals). The IDE runs in the graphical session scope, which meets the build one level higher, at `user-<uid>.slice`, where both sides are ordinary entities. Measured 2026-12-20: a nice-9 thread there got 10% of a CPU against one "idle" build thread.
- **No transparent huge pages (`#buildthpoff`).** On Linux the command runs with `PR_SET_THP_DISABLE`, which every descendant inherits across `fork` and keeps across `execve`; the gate keeps its own setting. With THP `enabled=always` and `defrag=defer+madvise`, every failed huge-page fault wakes `kswapd`, which reclaims by global LRU and pushed the IDE's pages into zram while a build ran. `AGENT_DOC_BUILD_THP=keep` or `AGENT_DOC_BUILD_PRIORITY=normal` keeps THP.
- **CPU affinity (fallback).** When the idle cgroup is unavailable (no systemd user manager, as in a container, or the move is refused), or with `AGENT_DOC_BUILD_PRIORITY=legacy`, the child and its descendants inherit a restricted CPU mask instead. The lowest one eighth of the caller's allowed logical CPU IDs (rounded down, minimum one) are reserved for interactive work when the mask has more than one CPU. A child of an already restricted build reuses that mask. `AGENT_DOC_BUILD_PRIORITY=normal` skips both. If setting affinity is unavailable, the command can still run.
- **Nesting.** The command runs with `AGENT_DOC_BUILD_SLOT_HELD=i/N`. A `build-slot` that inherits it runs its command directly inside the parent's slot instead of waiting on it (which would deadlock at one slot).
- **Not a document command.** It skips the upgrade check, config load, and supervisor freshness probe.
- **Worker brief.** Every queue-subagent preamble and exchange-subagent guidance names `agent-doc build-slot -- <command...>` as a coordinator rule. The gate bounds concurrent heavy verification, not dispatch; a dispatch pool sizes from the same host count (`agent_doc_queue_io::build_slot::host_base_build_slots`).

## principles

`agent-doc principles <FILE> [--json]` lists the operator first principles in scope for a document, the `fact [#id]:` premises in scope (`#firstprinciplesfactlist`), and the warnings their authoring produces (`#firstprincipleslist`). See [Document Format: First principles](02-document-format.md#first-principles-firstprinciples).

- **Same composition as the cycle contract.** It composes with the function preflight uses, `agent_doc_preflight_command_io::composed_rules_and_principles`: the global principles file, every ancestor `.agent-doc/project.md` (farthest first), then the document, with the nearest scope winning. What it lists is what the next cycle contract carries as `principles`; its warnings are the `principle_*` and `fact_*` preflight warnings.
- **Facts from the same layers.** The same composition reads the fact items with the reader premise change detection uses (`agent_doc_principles::rederive::compose_facts`, see [Document Format: Premise changes](02-document-format.md#premise-changes-firstprinciplesrederive)): every ancestor `.agent-doc/project.md` and the document, nearest wins and lists the replaced sources in `overrides`. A second fact with one id in one file is `fact_duplicate_id` (the first applies); a fact in the global principles file is `fact_in_global_file` and is ignored; a fact-shaped item with no valid id or no statement is `fact_malformed` and is not a premise (`#factmalformedwarning`). The document text is the current authoritative projection, the same read `agent-doc lint` uses.
- **Output.** Text lists each principle as `[#id] <scope>: <statement>` with its rationale, `source`, and each overridden source, then the warnings as `<code>: <message> (<source>)`. Each fact follows as `[#id] <scope>: <statement>` with its `source` and each overridden source. With no principle or no fact in scope it says where to write one. `--json` prints `{file, principles, facts, warnings}`: `principles` uses the cycle-contract shape (`id`, `statement`, optional `rationale`, `scope`, `source`, optional `overrides`), each fact is `{id, statement, scope, source, overrides?}`, and each warning is `{code, message, source}`.
- **Read-only, never failing on warnings.** Principle and fact problems never fail admission, so they never change the exit status here.
- **`agent-doc lint` runs the same checks.** After the lint gate it prints each principle and fact warning on stderr as `<source>: warning: <message> [<code>]`, under a header naming the listing command. They are warnings in every lint mode and never block; the gate's own findings decide the exit status.

## board

`agent-doc board [ROOT] [--json] [--dag] [--all] [--no-submodules]` renders one severity-ordered fleet **work** view: the queue and backlog of every session document across a superproject and its submodules, grouped into one section per project.

It is the complement of `admin dashboard`, not a replacement: `admin dashboard` answers "which controllers are alive", `board` answers "where is the work, and what is not moving". Both may be open at once.

- **Root discovery** climbs to the outermost working tree with `git rev-parse --show-superproject-working-tree`, then takes every `.gitmodules` path that exists and carries its own `.agent-doc/`. Each such root is its own section, so `src/sample-service`, `src/sample-app`, and `src/sample-portal` never share a section with the superproject. `--no-submodules` restricts the board to the given root; a root with no session documents produces no section.
- **Document discovery** per root is the durable session registry plus a bounded filesystem scan. The scan never descends into another board root, a hidden directory, a leading-underscore aside/quarantine directory, or `node_modules` / `target` / `dist` / `build` / `vendor` / `tmp`, and it skips `*.done.md` archives. A document therefore belongs to exactly one project section.
- **States are severity-ordered, worst first**: `BLOCKED` (an auto-DAG item is blocked on a decision), `STALLED` (a drainable queue head with no live actor), `OPERATOR` (only operator-gated heads remain), `DRAINING` (a live actor is draining), `READY` (open work, nothing queued), `CLEAR` (nothing open; hidden unless `--all`). The first three count as needing attention; both rows within a section and sections themselves sort by worst state.
- **The load-bearing signal is `STALLED`**: the queue says there is agent-drainable work and no live actor is draining it. Everything else on the board is ordered under that.
- **Columns** are `state`, `document`, `queue` (drainable, or `drainable+deferred`, or `stopped` for a parked queue), `backlog`, `review`, `auto-dag` (the per-document lane rollup), `actor`, and `needs` (one phrase naming why an attention row needs a person). `--dag` appends the per-project auto-DAG lane rollup.
- **Read-only.** `board` never writes a document, claims a pane, or mutates controller state, and a project that fails to load degrades to a missing section rather than aborting the board.
- `--json` emits the whole board under the stable `agent-doc-fleet-board-v1` contract version. Classification, ordering, and rendering are pure and live in `agent_doc_work_graph::fleet_board`; discovery and parsing live in the binary.

## dashboard

`agent-doc dashboard [ROOT] [--json] [--write [PATH]] [--watch] [--interval-ms N] [--all] [--no-submodules]` renders the Agent Doc dashboard (`gvqv`): the `board` work view composed with the controller/supervisor liveness of `admin dashboard`, as one markdown document. (`dashboard` was previously an alias of `board`; it now prints that board plus liveness.)

- **Sections**: a one-line summary (documents needing attention, project controllers running, actors and flagged actors), `Needs attention` (every `BLOCKED` / `STALLED` / `OPERATOR` row with its reason), `Work board` (the `board` table per project, document cells linked relative to the file), and `Controllers and supervisors` (per project: live `controller serve` pids from one `/proc` scan, then the `admin list` actor rows with pane liveness, supervisor pid, and `admin detect` finding kinds). Per-actor `controller inspect` diagnostics are deliberately omitted so a refresh never round-trips through controller RPC.
- **Scope** follows `board`: the superproject fan-out by default, the given root only with `--no-submodules`.
- Without `--write` the markdown (or the `agent-doc-dashboard-v1` JSON model with `--json`) goes to stdout.
- **`--write [PATH]`** writes the projection atomically (temp file + rename) to PATH, default `.agent-doc/dashboard.md` under the project root. It refuses to replace an existing file that is not a dashboard projection. A rewrite whose body (everything but the `_Last change:` stamp) is unchanged writes nothing, so an open editor reloads only on a real change.
- **Live updates are controller-owned.** Writing the default path arms the project controller: it re-renders after any controller state change (state event or memory refresh), debounced 500 ms, plus a 5 s poll for operator edits that never reach the controller, with renders spaced at least 1 s apart. An absent file costs one `stat` per poll; deleting it disarms the refresh. Document facts are memoized by `(mtime, len)`, so a warm refresh re-parses only changed documents. The projection's first line, `<!-- agent-doc-dashboard v1 scope=fleet|project all=true|false -->`, records the render parameters the controller re-renders with. `--watch` keeps the invoking process re-rendering instead (for a custom PATH, or with no controller running).
- **Never a session document.** The projection has no frontmatter, contains no `<!-- agent:` marker and no `agent_doc_*` token (free text is escaped; such links are percent-encoded), lives under the gitignored `.agent-doc/` by default, and its first-line marker makes `is_agent_doc_document`, the `board` / `serve` scans, and therefore the cross-document sweep and editor tab sync reject it even under `auto_session_for_all_md` or a `**/*.md` include glob.
- Editor plugins expose it as the **Dashboard** action (`editors/SPEC.md` § 6c).

## explore

`agent-doc explore FILE` opens the Document Explorer in an interactive terminal. It uses the same Lazily View outline, task labels, and prompt controls as the browser and JetBrains. The preview reads the current authoritative document, including unsaved edits when an editor owns it.

- The source preview shows the breadcrumb from the document through the selected row. The selected source is followed by its linked responses from Exchange, in document order. Response text wraps to the preview width.
- The outline has focus when the Explorer opens. Use Tab or Shift+Tab to switch between the outline and source preview. The footer names the focused pane.
- Up and Down or `j` and `k` move by one item in the outline or one line in the preview. Page Up and Page Down page the focused pane. Home and End move to its start or end. The Explorer refreshes when a detached document is saved or the controller observes a live editor revision, including before it reaches disk. Press `r` for a manual refresh. An open draft review keeps the captured revision until you leave review or press Ctrl+R.
- In the outline, Left jumps to the parent and Right jumps to the first child. Ctrl+Up and Ctrl+Down jump between siblings under the same parent.
- Press Alt+Left or Alt+Right to revisit earlier or later selections in either pane. A new selection clears the forward history. History lasts until the Explorer closes, and refreshing drops entries for rows that can no longer be identified.
- Press `/` to search the focused pane for text, ignoring case. Search matches outline labels or lines in the preview, including related responses. Press Enter to jump to the next match or Escape to cancel. Press `n` and `N` to repeat forward and backward, wrapping at the ends.
- Press `[` to shrink the outline and grow the source preview, or `]` to grow the outline and shrink the preview. The Explorer remembers separate sizes for side-by-side and stacked layouts while it is open. Press `=` to reset both layouts.
- The outline highlights Markdown and Agent Doc syntax in its labels, including headings, component names, and tracked IDs. The source pane also highlights links, emphasis, strikethrough, code, scratch comments, prompts, and queue-report annotations. Inline code and code blocks use a single code color. A nonempty `NO_COLOR` or `TERM=dumb` displays both panes without syntax styling.
- Press Enter or `p` on a promptable item to edit a temporary Markdown draft in `VISUAL` or `EDITOR`. The fallback is `vi` on Unix and `notepad.exe` on Windows. Write your prompt above or below the quoted source row. Explorer keeps your text and removes the marked reference block before review and submission. After saving and closing the editor, review the draft and press Ctrl+S to send it. Page Up and Page Down scroll the draft, Enter or `p` reopens the editor, and Escape returns to the outline with the draft intact. A failed or canceled editor keeps the previous draft. If the document changes while you edit or review, use Ctrl+R to refresh before retrying.
- Prompt submission uses the browser Explorer's revision-bound operator-edit transaction. An active session can admit a saved prompt. Otherwise the command dispatches to the existing owner or starts the configured standalone agent.
- Submitted prompts appear under their target in the outline. The preview shows the question when you select a prompt. When its response arrives in Exchange, press Enter on the prompt or select its Answer child to read the response. Answer text wraps to the preview width. Switch to the preview with Tab, then use Page Up and Page Down to read long replies.
- Press `q` from either pane or Ctrl+C to leave the Explorer.

## serve

`agent-doc serve [FILE_OR_DIR] [--port 7333] [--host 127.0.0.1] [--auth-token T] [--read-only-token T] [--tls-cert C --tls-key K] [--allow-run]` serves the Document Explorer with a browser editor and a document prompt tree for one session document or a project's session list. The editor paints the same Markdown and Agent Doc syntax colors as `explore`: headings, emphasis, links, code, scratch comments, component markers, tracked ids, prompts, and queue-report annotations. `POST /api/highlight` returns that highlighting for the posted text and does not read or write a document. The route table and module contracts live in `src/serve.rs`.

- **Binding and auth.** Loopback by default. A non-loopback bind requires bearer auth: an edit token and a read-only viewer token are generated and printed unless supplied. A read-only token can read but `POST /save` answers `403`. `--tls-cert`/`--tls-key` serve HTTPS.
- **Reads.** `GET /doc[/<path-or-hash>]` returns the current document text with an `ETag` naming that exact cut. A live editor's canonical text is authoritative. Disk supplies the detached cut, and unavailable editor authority returns `503`. `GET /api/projection` reads the same authority. `GET /events` emits `ready`, `doc-changed` when a disk projection advances, `agent-response`, and `doc-error`. `GET /board` and `GET /api/board` are the per-project work board. `GET /fleet` and `GET /api/fleet` are the same board across every project a running controller serves (read-only `/proc` scan, cached 30 seconds). `GET /tree` and `GET /api/queue-tree/<doc>` are one document's queue tree; each row's `queue_id` is the claim join key (`queue-id:q-…`, `id:…`, or `text:…`), and `claims` on that response use the same key. A `<doc>` outside this server is served only when it is an agent-doc file under a project with a running controller. Neither endpoint writes the claim database.
- **Revisioned browser saves.** Send the original `ETag` as `X-Agent-Doc-Base-Revision` alongside the new full text in `POST /save[/<path-or-hash>]`. The server keeps a bounded cache of cuts read or saved through that server, scoped to their canonical document paths. A missing revision returns `428`. An expired or mismatched revision, overlapping edits on the same base lines, or an authority change during save returns `409`. The browser preserves its draft on a refusal.
- **Persistence.** The document write actor merges independent edits against the latest authoritative text and gates persistence on that exact cut. A detached save rechecks authority and content before atomic replacement. A live save goes through the controller's exact CRDT compare-and-swap and waits for editor-visible delivery and its native disk save. An unconfirmed native save leaves the canonical edit visible to the editor and reports that Git commit was withheld. A newer editor cut requires a fresh merge.
- **Commit.** A ready open cycle closes through `agent-doc write --commit --origin serve` and surfaces its stderr on failure. Otherwise, the private-index Git transaction rechecks the authority, persisted disk cut, and cycle at staging and ref update, then commits only the document. The response contains the resulting text, revision, new short HEAD, and `commit_mode` (`git` or `agent-doc write --commit`). The browser uses that text and revision as its next edit base.
- **Caret following.** The tab row shows **Follow editor caret** when Document is selected. The option starts on and is remembered for this browser origin. Turn it off to keep the selected tree row when the editor caret moves. Select a row manually or double-click it to jump to its source in either mode.
- **Linked documents.** The Document tab lists existing, linked Markdown files within the served project. Open another session in the Explorer or preview an ordinary Markdown file read-only. The preview endpoint verifies the link against the source session's current authoritative text.
- **Document prompts.** Start `agent-doc serve SESSION.md --allow-run` and open the edit URL it prints. The browser and JetBrains lower the same Lazily View projection into their native controls. The projection defines ordered tree rows, task labels, the tab and prompt labels, and prompt availability. Editor focus, caret preferences, and authorized writes use the host’s existing paths. Selecting a run or a runnable row adds a prompt or subprompt. Other promptable targets place a question in Exchange with the selected item's context. The document write actor checks the exact revision before placement, and the prompt stays an operator edit for normal admission. A session with an owner uses ordinary routing. A standalone session uses the configured `agent-doc run` backend. `--allow-run` requires a loopback bind and generates an edit token when one is absent. The prompt endpoint requires that token in its Authorization header.

## upgrade

`lib-path` is a machine-only native bootstrap query: it prints exactly the
existing platform library path on stdout and skips startup update checks and
notices on both streams. Failure diagnostics remain on stderr. JetBrains must
read only stdout for this protocol and inherit stderr separately, including
when an older binary emits an upgrade notice. Rejected candidates report the
exit code, stdout candidate, and existence check.

`version [--json]` reports the running binary's build identity: `version`, the
IPC `build_id` (`<version>+<source digest>`, the identity the handshake
compares), the `executable` path, the sibling native `library` that `lib-path`
would print (or `null`), and `expected_plugins.{jetbrains,jetbrains_262,vscode,zed}`, the
editor package generations this build was compiled against (`null` when that
manifest was absent at build time). JetBrains has two packages per release:
`jetbrains` is the classic ZIP (builds 242-261.*) and `jetbrains_262` the one
modular ZIP (builds 262 through 263.*). The binary report also lists
`installed_plugins`: each IDE data directory's on-disk agent-doc JetBrains
plugin, the generation this build expects for that IDE's platform build, and
whether they match (`current`), so a 263 IDE running the release-paired
modular plugin is never reported against the classic version (GH #434). `--json` emits it under the
`agent-doc-build-info-v1` contract; the text form starts with the same
`agent-doc <version>` line as `--version`. Like `lib-path`, it skips startup
update checks and notices. The native library exposes the same report through
`agent_doc_build_info_json()` (`component = "native_library"`, no paths), so an
editor's "About Agent Doc" action can prove whether the CLI and the loaded
library are one build (`editors/SPEC.md` section 6b).

Release artifacts ship the platform cdylib beside the binary
(`libagent_doc.so` / `.dylib` / `agent_doc.dll` in each release archive, and in
the wheel's `.data/scripts/` so `pip install` lands it in the same `bin/`).
`lib-path` resolves the library as a sibling of the executable, so a package
install that omitted it could only run the editor plugins in the degraded
file-based-IPC mode (GH #52). The missing-library remedy branches on how the
binary was installed: a Cargo build tree is told to `cargo build --release`, and
a package install is pointed at a release asset or `agent-doc lib-install
--source <dir>` rather than at a toolchain it does not have.

`lib-install` refuses a library whose embedded IPC build id
(`<version>+<source digest>`) differs from the binary it pairs with — the
installing binary itself, or for `self-install` the binary it just built
(`#installbuildskew`). The handshake rejects every peer on a different build
id, and the editor's `reload_library` recovery loads the installed library, so
a skewed pair can never converge: every editor intent stays refused until the
next install. Because the id is a digest of the working tree, `make install`,
`make install-full` and `self-install` build the binary and the library in one
cargo invocation (one build-script run) before installing either; two
invocations let a concurrent edit of the shared tree land between them.

`lib-install`'s controller fan-out never starts a controller for a project
root nobody has open (`#installworktreecontrollers`). Running controllers are
found by walking `/proc`, which also finds idle subagent worktrees and dev roots
left behind by earlier sessions; recycling those launched a replacement each
time, and the `reload_library` status query launched one wherever the socket did
not answer, so idle roots kept a controller forever. A root counts as in use
only with a listening PID-scoped editor socket or an open `agent-doc start`
supervisor serving a document in it. Idle roots are skipped by the recycle
(`install_fanout_recycle_skipped reason=idle_project_root` in their `ops.log`)
and are reached by `reload_library` through an already-running controller only
(`reload_library_idle_root_skipped` when none answers). No in-use root may
end a fan-out as a silent `skipped` (`#stalecontrollerhotupdate`): a recycle
request that fails in transport is retried once after 500 ms, and every root
that still was not recycled gets `controller_recycle_fanout_unrecycled
fanout=install_fanout|live_plugin_update|all_projects outcome=declined|failed
attempts=N detail=...` in its own `ops.log` (a failure is also printed to the
installer's stderr). `declined` is the controller answering that it already
runs the installed binary, or no controller socket answering. A declined
recycle never repairs controller state other than the binary: the 2026-10-15
haiven-dev controller that "survived" a hot update ran the current binary
(launched by that update's `live_plugin_update` recycle) and was wedged on a
stale pane-layout generation, which the bounded projection retry and the
editor-ordered window claim now stop without any recycle
(`specs/08-session-routing.md`, "One window, one driver"). A controller on a
replaced binary whose root is idle, that owns no documents, and that has had no
client for 60s retires instead of handing off
(`controller_idle_root_retired_instead_of_handoff`). Test fixtures that launch a
controller own a `ProjectControllerReaper` from `agent-doc-test-support`, which
terminates every controller rooted under the fixture directory when it drops,
including during a panic. It identifies controllers from `/proc` command lines,
so it reports a forked-but-not-exec'd child (whose command line is its parent's,
byte for byte: `/bin/sh` = dash forks before every external command, as does a
`( ... )` subshell) as the same controller rather than a second one, while still
terminating that fork image with it (`#reaperciflake`). A controller rooted anywhere inside a
`<temp>/.tmpXXXX` directory (for example `<temp>/.tmpXXXX/project`) shuts itself
down after 60s without a client, so a test process killed before its `TempDir`
dropped no longer leaks one.

Production `/proc` discovery applies the same fork-image rule
(`#controllerforkimage`). A controller's `Command::spawn` child shows the
controller's command line until it execs, and so does a dash fork, so a scan
that matches command lines could see one controller (or supervisor) twice.
Every scan that counts or targets processes names one pid per process image:
`project_controller_pids` and its callers (the stale-duplicate reaper and the
`status` `stale_duplicate_pids` it reports, the per-project orphaned-preparing
reaper, the editor-liveness "is any controller running" check, the dashboard),
the cross-project scan behind the orphaned-preparing sweep and the dashboard
(`controller_serve_pids`), `controller_project_roots` and
`open_supervisor_documents` (so an excluded process's own fork image cannot put
its root or document back), and `supervisor_pid_for_doc` (so a supervisor
asking about its own document never sees a foreign owner, and the verified
kill aims at the supervisor, not a short-lived child). Without the rule the
stale-duplicate reaper SIGTERMed the authoritative controller's spawn child and
the orphaned-preparing reaper treated the bootstrap-owned controller's child as
an orphan. Paths whose goal is that nothing serving a root survives — reaping a
removed project root's controllers and `controller restart` (`force_restart_controller`)
— use `project_controller_pids_including_fork_images` and terminate fork images
too, so a persistent one never leaks.

Every `lib-install` writes a new `libagent_doc-<version>.so` beside the binary
and swaps the unversioned symlink onto it, so the directory used to grow by one
library per install with nothing ever reaping the predecessors
(`#gclibsoninstall`, GH #58). A successful `lib-install` now sweeps its own
target directory: it removes every versioned library that is neither the current
symlink target nor held by a live PID lock, and removes `\*.pid.<pid>` locks
whose PID is no longer alive — an indefinitely-trusted dead lock would otherwise
make its version look held forever once that PID is reused. The sweep is
best-effort and never fails an install that already succeeded. The same policy
is reachable on demand as `agent-doc gc-libs`, and `agent-doc gc-libs --dry-run`
reports what it would remove, and why (superseded by the current library, or not
the installed library — in either case with no live holder), without deleting
anything.

Every tag publishes six hosted targets on demand: three Linux targets, Windows,
and both Darwin architectures. The workflow creates or reuses one public GitHub
prerelease before those jobs start. Each successful target uploads its archive
and an archive-specific `.sha256` sidecar immediately; matrix `fail-fast` is
disabled, so one failed target neither cancels its siblings nor withholds their
assets. Those partial assets remain reachable by their tag URLs, while the
prerelease stays out of GitHub's stable `latest` release feed.
Same-tag workflow runs are serialized, and every upload uses stable asset names
with `--clobber`, making both “Re-run failed jobs” and a complete rerun
idempotent. The standard macOS runners are included for this public repository,
so each Darwin archive contains its binary and `.dylib`.

A failed matrix leg intentionally keeps the Actions run red; it does not cancel
or block successful legs' direct uploads. This preserves GitHub's precise
“Re-run failed jobs” affordance instead of falsely declaring a partial release
complete. That retry rebuilds and clobbers only the missing platform asset, then
runs the previously skipped finalizer and downstream PyPI/Homebrew jobs. A full
rerun is safe too because same-tag runs serialize and every durable asset name is
stable.

`SHA256SUMS` remains the six-platform completion marker rather than becoming a
partial manifest. A final job downloads all six public archives and sidecars,
verifies each pair, uploads `SHA256SUMS`, and only then promotes the prerelease
to the stable latest release. Thus a partial release is useful for direct
platform downloads without being mistaken for a complete release by the PyPI
bootstrap, Homebrew automation, or stable upgrade clients. In particular, this
keeps clients through v0.35.546, which require the aggregate `SHA256SUMS`, from
discovering a sidecar-only release they cannot install (GH #369). Editor packages
follow the same early-publication rule with their separate
`EDITOR-PACKAGES.sha256` manifest; failure to build them still blocks final
completion, not already published platform archives.

New clients do not make every target wait for that aggregate promotion. After
the editor-package job has verified the classic, 262, and 263 JetBrains ZIPs,
both readiness transitions request a serialized promotion: the platform upload
requests its target, and the editor upload requests every platform already
present. Thus a target advances as soon as its archive and the editor set are
both ready, without waiting for unrelated matrix legs. A final fan-in repeats
the same operation idempotently as a retry backstop. The promotion updates that
target's rolling `agent-doc-target-stable-v1` pointer. Each pointer
is a strict JSON manifest plus a `.sha256` sidecar and binds the versioned archive
digest and the digest of the same release's complete editor-package manifest.
Promotion is serialized across tags; an older rerun cannot roll a pointer back.
Every participant in that shared concurrency group opts into the maximum pending
queue. `cancel-in-progress: false` alone leaves GitHub's default single pending
slot in place, where a later per-target request can evict the release's final
fan-in before it starts; queued promotion requests must wait instead of cancelling
one another.
The two rolling assets are uploaded JSON-first, so the unavoidable intermediate
state is checksum-mismatched and clients fail closed until the sidecar lands.
The manual `Promote or roll back target stable channel` workflow re-verifies both artifact
sets and takes the same lock before explicitly permitting a lower pointer.
This is a forward-compatible rollout: clients predating the target-channel
resolver keep consuming the unchanged global `latest` plus `SHA256SUMS` path;
per-target readiness begins helping an installation after it receives a release
containing the resolver.
Readiness dispatch is intentionally strict: duplicate requests are harmless and
serialize idempotently, but an Actions permission, workflow lookup, or dispatch
API failure reds the source release job. The final fan-in covers readiness races;
it must not hide a broken promotion control plane.

`make release-macos-assets TAG=v<version>` remains a manual repair path for a
legacy or failed Darwin upload. `make release-macos-coverage-check` names any
published release that dropped either Darwin archive, counting a half-shipped
pair as a drop.

`agent-doc upgrade` resolves the stable pointer for its exact published Unix
target (including GNU versus musl) and upgrades through that verified prebuilt
archive. A valid equal or lower pointer is a no-op, which makes target rollback
authoritative without downgrading an already installed binary. Missing,
malformed, mismatched, or changing channel evidence fails closed; a channel-led
upgrade never falls through to unpinned PyPI. Windows retains the legacy global
stable/PyPI/manual behavior until a detached helper can replace an in-use `.exe`
with tested rollback semantics. The global stable feed exposes a tag
only after the aggregate `SHA256SUMS` completion marker exists, preserving the
upgrade path for older clients (GH #369). A current client verifies the channel
manifest sidecar, its bound editor-manifest digest, the selected archive's
release sidecar, and the channel-bound archive digest; it does not parse or trust
the aggregate manifest for those checks (GH #363). The
aggregate manifest remains the completion gate for PyPI and Homebrew. If a newer
release is found but neither the verified GitHub
archive nor an eligible PyPI fallback can be installed, the one-shot command
exits non-zero and leaves the current binary and plugins unchanged. The agent-doc
Rust workspace is private and is not a crates.io upgrade source. The one-shot path
also reconciles every already-installed JetBrains and VS Code-family plugin to
the latest release (GH #107) — after a successful binary upgrade, and also when
the binary is already current, so a workspace skewed by an earlier binary-only
upgrade is repaired by re-running it. A release can split one fix across the
binary and the plugin, so a failed plugin reconciliation exits non-zero and says
the release is not fully installed; it never reports success over a skew. When
the binary upgrade itself fails, plugins are left alone rather than moved ahead
of the binary.

If the one-shot command cannot resolve the latest release at all (a network or
TLS failure such as `UnknownIssuer` while fetching the channel manifest or its
checksum sidecar, or malformed channel evidence), it exits non-zero and names
the installed version, before touching the binary or any plugin (GH #581).
Only a resolved equal or lower pointer reports "already on the latest
version" and exits 0, so automation can tell a failed lookup from a current
install. `--auto` keeps treating a failed lookup as transient and retries on
the next poll.

The printed `install.sh` recovery path follows the same platform-pair contract:
it selects GNU versus musl from the active Linux x86_64 loader and verifies the
archive-specific `.sha256` sidecar before extraction. An absent or mismatched
sidecar fails closed without replacing the installed binary (GH #363). It
installs the archive's native library (`libagent_doc.so`, `libagent_doc.dylib`,
or `agent_doc.dll`) beside the binary, copied to a temporary name in the install
directory and renamed into place so an IDE holding the previous library keeps
its inode; `lib-path` resolves the library as the executable's sibling, so an
installer that dropped it left every editor plugin in degraded file-based IPC.
It ends with next-step commands and the README `#getting-started` link.
`scripts/test-install-script.py` pins both the library and the next steps.

`agent-doc upgrade --auto [--interval-seconds N]` is a foreground release watcher.
It checks immediately and then polls every 900 seconds by default; the interval
floor is 60 seconds. One recoverable per-user PID lock prevents concurrent
watchers. When a new release appears, it upgrades the binary and reconciles every
already-installed JetBrains and VS Code-family plugin, but never installs a plugin
into a newly discovered IDE. Binary and plugin failures are independent and retry
on the next poll. The watcher records the effective binary and reconciled release
in memory so the old process that replaced its own executable does not reinstall
the same release forever.

PyPI publishes one small universal bootstrap wheel for every completed `v*` tag
(`#pypislim`; this superseded the earlier `#pypicadence` milestone gate). The
PyPI workflow is started by the Release workflow, never raced against it
(`#pypireleaseworkflow`): `release.yml`'s `pypi` job needs the finalization job
that verifies every independently uploaded platform asset and publishes
`SHA256SUMS`, then dispatches `pypi.yml` on the tag
(`gh workflow run pypi.yml --ref <tag>`). PyPI previously ran on its own tag
push and polled a fixed 30 minutes for `SHA256SUMS`, so a Release whose builds
ran longer (v0.35.485, ~33 minutes) left that version unpublished. The publish
job therefore checks readiness once and fails closed — no wall-clock wait: the
ref must be a `v*` tag, `SHA256SUMS` must name exactly the six platform
archives, each must be a release asset, and GitHub's per-asset digest must
match the manifest where reported. Uploads use `skip-existing`, a
hand-published `v*` release (`release: published`, which GitHub never raises for
the token-created Release) may also start it, and any tag can be re-published
with `gh workflow run pypi.yml --ref <tag>`. After publishing, the workflow
asserts the tagged version is installable from PyPI's simple index and runs the
pinned native release, so drift fails loudly.

The runtime version warning cache lives at `~/.cache/agent-doc/version-cache.json`.

## plugin

`agent-doc plugin install|update|list <EDITOR>`

- Supports JetBrains and VS Code, and the bridge-tier clients `nvim` (alias
  `neovim`), `vim` and `emacs`. The bridge-tier clients are not downloaded:
  the binary carries every packaged file of `editors/<kind>/`, and
  `editors/EDITOR-API.md` §4.1 owns their targets, the
  `agent-doc-package.json` manifest, `--dry-run`, `--local`, `--plugins-dir`,
  the refusal of a symlinked or foreign target, `plugin list`, and the
  `plugin update` / `agent-doc upgrade` refresh. The rest of this section is
  about JetBrains and VS Code.
- Pulls assets from GitHub Releases, preferring signed assets when available.
  Published asset names are versioned (`agent-doc-jetbrains-0.2.392.zip`), so the
  signed preference matches the complete versioned package shape rather than an
  exact unversioned filename that no release has ever carried (GH #55).
  Selection must not depend on the order the API returns assets in. JetBrains
  install/update derives the platform branch from the versioned IDE data root:
  builds 242–261 select `agent-doc-jetbrains-<version>.zip`, builds 262 and 263
  select the one modular `agent-doc-jetbrains-262-<version>.zip`
  (`#jbdocdrift`), and an unprovable or unsupported
  target fails before any installed tree is replaced. `--local --all-installed`
  applies the same policy independently to every existing installation.
  A release install, `plugin update`, or `agent-doc upgrade` reconcile keeps
  an installed update number above the release asset only when it is the
  generation the running binary pairs with on that IDE line; any other higher
  number is an unreleased build and is replaced with the asset, with a
  warning and `replaced_unreleased=` in `plugin_upgrade_summary` naming the
  replaced build, never an `unchanged` verdict (GH #392).
  Release-version projection compares each package's recorded
  `pluginSourceDigest`. When a new agent-doc release has byte-identical plugin
  sources, it retains that package's `pluginVersion`, updates only the
  `pluginReleaseVersion` ownership metadata, and reconciliation reports the
  already-running generation as unchanged without replacing files or requiring
  a restart (GH #295). The digest excludes `src/test/` inputs that Gradle
  compiles for verification but does not package; test-only edits therefore do
  not force a new generation or IDE restart (GH #340). Only a changed packaged
  runtime source/build-input digest receives a fresh update version.
  When a live IDE owns a 262 or 263 target, the modular package exposes no safe
  restart-free dynamic upgrade entry point. Exact-262 has no synchronous
  classloader-retirement receipt, and a backend attach cannot atomically replace
  the frontend in a separate JetBrains Client JVM (GH #290). Exact-263 has live
  platform evidence: on split-mode IU 263.7031.23, a filtered attach bridge
  reached `DynamicPlugins`; it computed Agent Doc's removal, then rejected the
  state because the plugin remained included in the module graph, and
  `unloadPlugin` returned false (GH #299). The upgrader classes already ship in
  `agent.doc.backend.jar`, so adding a root manifest entry does not bypass these
  boundaries. The installer skips the attach, replaces the files, and reports
  restart-required naming the applicable blocker
  (`declined_by=modular_package`), not a legacy-package or upgrader failure.
  That loss is permanent on the build (GH #277), so it is reported like the
  GH #108 decline: the permanent-loss NOTE (once per process), the summary
  line "restart-free upgrade is unavailable on this build", and
  `restart_free_unavailable=true` in `plugin_upgrade_summary`. The NOTE and the
  summary also say the restart can wait for a convenient moment: routes stay
  admitted while the IDE's native endpoint answers with this binary's build
  (GH #267), native saves stay admitted at or above the native-save protocol
  floor (GH #236), the new plugin's own changes load only at the restart, and a
  `plugin_bytes_superseded` route refusal is answered with
  `agent-doc admin reload-lib`, then a restart if that reload is refused.
  Every dynamic-upgrade decision and non-empty reconciliation summary is an
  auditable `ops.log` record when the command runs inside an agent-doc project.
  Failure to resolve that project or append the record is never silent: the CLI
  prints a `WARNING:` containing the complete verdict and the logging failure,
  so a package replacement cannot leave no explanation of its outcome (GH #299).
- `agent-doc admin reregister-editor <FILE>` asks every reachable live editor
  replica for that document to re-register and publish its retained frontier.
  This is the editor-preserving recovery for a drifted captured-response
  baseline: it does not unload the native generation, replace the visible
  buffer from disk, clear session state, or resubmit the response. The command
  prints found/notified counts and exits nonzero when no live replica accepted
  the request, directing the operator to reopen the tab or restart the editor.
  A successful re-registration publishes the ordinary captured-finalize wake.
- `agent-doc upgrade` discovers JetBrains product roots for ordinary IDEs plus
  JetBrains Client/Gateway. Windows uses `%APPDATA%\JetBrains` for plugin trees
  and `%LOCALAPPDATA%\JetBrains` for system/action-script state, even when
  `HOME` is absent. Reconciliation is machine-local evidence: an all-current
  result says only that targets visible to this process match. For modular
  Remote Dev targets it explicitly says that a Client/Gateway on another
  machine was neither verified nor updated and directs the operator to install
  the matching ZIP there (or use Marketplace synchronization) before restarting
  both peers (GH #371). When no Client/Gateway plugins directory was reconciled
  locally, the summary prints the exact steps for that peer: the release
  download URL of `agent-doc-jetbrains-262-<version>.zip`, quitting the Client,
  the per-OS Client plugins directory, deleting the `agent-doc-jetbrains`,
  `agent-doc-jetbrains-262` and older `agent-doc-jetbrains-263` folders,
  extracting the ZIP, trusting the release key, and the Client `idea.log` line
  that proves the new build loaded. A Coder or SSH environment makes the
  headline say the Client was not updated (GH #435). The modular backend is the
  version check: the first snapshot of each Client lease compares the
  frontend's activation-receipt shell digest (or its lower negotiated schema)
  with its own, and on a split logs `[split-surface] frontend/backend plugin
  mismatch` and shows a warning in the Client. That warning and log line name
  the backend's exact `agent-doc-jetbrains-262-<v>.zip` (no `<version>`
  placeholder, which the HTML notification rendered as an empty tag).
- A JetBrains Client started by Toolbox or Gateway for an `IntelliJIdea2026.3`
  backend loads its plugins from the Client's `PathManager.getPluginsPath()`,
  which is that IDE's plugins path plus `frontend`: Windows
  `%APPDATA%\JetBrains\IntelliJIdea2026.3\plugins\frontend`, macOS
  `~/Library/Application Support/JetBrains/IntelliJIdea2026.3/plugins/frontend`,
  Linux `~/.local/share/JetBrains/IntelliJIdea2026.3/frontend` (IntelliJ's
  Linux plugins path is the data directory itself, with no `plugins` segment).
  A standalone Client's directory is `JetBrainsClient<YYYY.N>/plugins`
  (Linux: `JetBrainsClient<YYYY.N>`). Discovery reconciles
  `<IDE data dir>/plugins/frontend` and `<IDE data dir>/frontend` as Client
  targets when they hold an Agent Doc tree, labelled
  `IntelliJIdea2026.3/plugins/frontend` or `IntelliJIdea2026.3/frontend`; the
  Linux data root's own plugins stay a target beside it. So `agent-doc upgrade`
  run on the Client machine installs the same modular ZIP there. The Client
  steps printed on a backend name that directory per OS using the reconciled
  backend's data directory name; when several modular backend IDEs were
  reconciled, they name each and keep the `<IDE><YYYY.N>` placeholder in the
  paths. For every Client target (thin-client `frontend` directory or
  `JetBrainsClient`/Gateway roots) the upgrade also adds the release asset
  `jetbrains-frontend-release-ed25519.pub` (verified against the GitHub asset
  digest and parsed as an Ed25519 X.509 public key) to
  `.agent-doc-frontend-release/trusted-ed25519-public-keys` in that plugins
  directory, the Client's `PathManager.getPluginsPath()`, keeping any keys
  already there. It does so even when the Client already has the current
  package. Without that key the Client logs `[frontend-impl] refused: ... not
  configured on the JetBrains Client host` and the backend refuses snapshots
  with `frontend_authority_absent_or_generation_mismatched` (GH #439). A
  backend plugins directory never receives the key; backend metadata still
  cannot add a signer to the Client.
- A live IDE counts as owning a JetBrains install target only when it loads
  plugins from that target (GH #238). Ownership is decided from process
  evidence BEFORE any package-level refusal, strongest first: an agent-doc
  plugin jar the process maps (`/proc/<pid>/maps`) under the target; an explicit
  `-Didea.plugins.path=`; its data directory name (`-Didea.paths.selector=` or
  the IDE home's `product-info.json` `dataDirectoryName`, never the install
  directory name, which a RemoteDev dist can misstate) compared with the
  target's data directory; an agent-doc jar mapped from another root. A pid
  proven to load from elsewhere is excluded (logged as
  `plugin_dynamic_upgrade live_pid_not_owner`); a pid with no conclusive
  evidence stays a possible owner. With no possible owner the write is a plain
  install ("no live IDE held it, so its next start loads it"): no restart
  verdict, and any restart-required marker is cleared. `--no-dynamic` scopes its
  live-pid check the same way. A live 263 IDE on `IntelliJIdea2026.3` therefore
  never makes an exact-262 install into the idle `IntelliJIdea2026.2` "replaced
  under a live IDE".
- Downloaded editor packages are verified before they are extracted or handed to
  the editor CLI (`#editorpkgdigest`, GH #55). The expected digest comes from the
  release's `EDITOR-PACKAGES.sha256` manifest, and from GitHub's per-asset
  `digest` field when the release predates that manifest. A declared digest that
  disagrees with the downloaded bytes refuses the install; a release that
  publishes neither installs with an explicit warning, so `plugin update`'s
  fallback walk can still reach an older asset. `SHA256SUMS` stays
  platform-archives-only — the PyPI bootstrap launcher parses exactly that
  manifest.
- A downloaded editor package keeps its release asset's extension in its
  temporary file name. `code --install-extension <path>` treats only a path
  ending in `.vsix` as a package; an extensionless temp path is read as a
  marketplace extension ID and the install fails with "Extension '<path>' not
  found" after a verified download.
- VS Code-family installs resolve the editor CLI (`cursor`, `codium`, `code`)
  BEFORE downloading, and report an absent CLI as a missing prerequisite with
  install guidance (GH #57). Detection returning a candidate it has just proven
  absent is a defect: the resulting `No such file or directory` reads as if the
  vsix were missing.
- JetBrains install/update treats the restart-free dynamic upgrade as an
  optimization, never the update itself (GH #63). The upgrader's JVM resolves
  from the target IDE first (the process executable when it is `java`, else a
  `jbr/bin/java` beside an ancestor of it), then `JAVA_HOME`, then `PATH`; an
  unresolved JVM names every candidate tried. When the dynamic upgrade fails
  for any reason (no JVM, attach refused, a platform signature the upgrader
  cannot call), or `--no-dynamic` (alias `--restart-required`) skips it under a
  live IDE, the package is still replaced on disk (directory removed and
  rewritten, so the live IDE keeps its old inodes) and the command succeeds
  with a restart-the-IDE warning naming the reason.
- A JetBrains upgrade staged for the next IDE start can never remove the
  installed plugin without installing its replacement (`#jbstagebackup`,
  following GH #115 and `#jbpluginvanish`). IntelliJ's pending-install executor
  (`StartupActionScriptManager.executeActionScript`, verified on 2024.2, 2025.2
  and 2026.1 builds) runs `action.script` in order, STOPS at the first command
  that throws, and deletes the script either way; it has no conditional
  command. The platform's own `delete:<plugin dir>` + `unzip:<package>` block
  therefore destroyed the plugin whenever the unzip failed at restart (package
  vanished, unreadable, disk full). The staged block is instead:
  1. `unzip:<package>:<probe>` — `<probe>` is `.agent-doc-jetbrains-probe-<v>+<nonce>`,
     a hidden sibling of the IDE plugins directory (same filesystem, never
     scanned as a plugin). A missing, corrupt or unextractable package throws
     here and aborts the script before anything touches the installed plugin;
  2. `delete:<probe>` — frees the space the probe used, so the real extraction
     fits wherever the probe did;
  3. `delete:<plugin dir>`, `unzip:<package>:<plugins>`, `delete:<package>`.
  The staging verifies the saved script holds exactly one probe unzip, before
  exactly one plugin-dir delete, before exactly one install unzip. There is no
  unguarded fallback (`#jbstagefallback`): on a build whose
  `StartupActionScriptManager` `DeleteCommand`/`UnzipCommand` classes are not
  constructible, the staging is refused before `action.script` is read or
  written (prior stagings stay as they were) instead of calling
  `PluginInstaller.installAfterRestart`, which would write the platform's
  unguarded delete-then-unzip block. The refusal (`restart required: refusing
  to stage ...`) is the upgrader's failure, so the launcher takes the
  failed-dynamic-upgrade path above: the package is replaced on disk and the
  command reports restart-required, with manual guidance to restart the IDE and
  rerun the install or install the package from disk. Before the launcher
  receives a platform-specific package, the installer re-roots its temporary
  copy to the canonical `agent-doc-jetbrains/` tree (GH #248). Thus the stager's
  verified archive and final unzip both replace that tree even when the
  published package is rooted at `agent-doc-jetbrains-262/` (or, for the
  retired exact-263 package, `agent-doc-jetbrains-263/`).
  Rationale: a durable backup copy of the package would only cover the
  "package vanished" cause and only if something restored it before the
  restart; ordering the probe first closes the vanish AND full-disk causes at
  the moment they matter, using the executor's own abort semantics, with no
  extra state for agent-doc to keep alive.
- Preflight repairs stagings instead of only warning (`#jbstagebackup`):
  for each plugins directory whose install lock is free (a running install
  purges doomed stagings itself), a doomed staging — its package gone — is
  purged from a text-format `action.script` and reported once as
  `jetbrains_plugin_staging_repaired`; leftover `.agent-doc-jetbrains-probe-*`
  directories (a restart whose probe aborted) are removed; and agent-doc staged
  packages older than 10 minutes in an IDE whose `plugins/action.script` no
  longer exists are removed as orphans (nothing can unzip them). A package a
  pending script still names is never deleted. Current IntelliJ builds save
  `action.script` as a Java-serialized command array, which these text-format
  readers cannot parse (they leave it untouched, by design); the guarded block
  above is what protects those IDEs.
- JetBrains install/update success reports the installed plugin package version
  from the extracted plugin JAR, matching `plugin list`, rather than reporting the
  enclosing agent-doc release tag.
- An exhausted GitHub API rate limit reports the wait (`resets in 12m 3s`)
  alongside the raw epoch, not the epoch alone (GH #57).

## rename

`agent-doc rename <OLD_PATH> <NEW_PATH>`

- Transactionally rekeys typed state events and their embedded document hashes,
  retires old-path editor acknowledgement cursors, and updates the durable
  session registry.
- Filesystem sidecars remain untouched write-only crash state. Neither the
  explicit command nor auto-migration scans or imports them.
- Auto-migration through `ensure_initialized` handles the common rename path
  from session-registry identity; `rename` is the explicit old/new-path form.

## watch

`agent-doc watch [--stop] [--status] [--debounce MS] [--max-cycles N]`

- Watches registered session files and re-submits them when they change.
- CRDT/reactive documents use zero debounce.
- Busy documents are skipped so the watch daemon cannot race the live write path.

## history

`agent-doc history <FILE>` lists exchange history from git.

`agent-doc history <FILE> --restore <COMMIT>` prepends a historical exchange back into the current exchange component.

- The restore writes only over the text it read (`compared_rewrite::rewrite`, `#q-05743df60840`). When another writer changed the document in between, it derives the restore again from the new document, at most 8 times. It only adds text, so nothing that arrived meanwhile is discarded, including text typed into an exchange that was empty when the command read it.
- The baseline is checkpointed only after the write lands, as [described below](#convert-exchange-and-mode-writes-q-05743df60840).

## notify

`agent-doc notify <FILE> [MESSAGE] [--source SOURCE] [--affects TEXT] [--no-commit] [--backlog-add ITEM]... [--backlog-add-gated ITEM]... [--no-create-backlog]`

- Adds a `> **[NOTIFY from <source>]** (<timestamp>)` blockquote to the exchange of another document, and items to its backlog. `MESSAGE` is optional when an item is given.
- A missing backlog is created, unless `--no-create-backlog` is given or the recipient's `[receive]` policy refuses it ([security](10-security.md)).
- The blockquote, the created backlog and the items land in one write, `compared_rewrite::rewrite` (`#q-05743df60840`). A refused command, for example because the document has no exchange, has written none of them.
- The write goes through the recipient's document authority, so an open editor keeps its unsaved text. When the editor or another notifier changed the document in between, the command derives everything again from the new document, at most 8 times, then fails and states that nothing was written.
- Notifiers of one document run one at a time, from the read to the commit (`.agent-doc/locks/<hash>.notify`; a notifier waits up to 60 seconds, then fails with nothing written). A commit drops a blockquote that is in the document and not in the baseline, so without this one notifier could delete the message of another. An item that two of them send is added once, and only one backlog is created.
- An item that cannot be added is reported as a no-op. If it could be added at the first read and no longer can, because another writer took its id, the command fails and writes nothing.
- The timestamp is evaluated once per command. The baseline is checkpointed, and the document is committed, only after the write lands. Text that arrived meanwhile stays a diff, unless its writer checkpointed it: then the notification is added to that newer baseline ([shared rules](#convert-exchange-and-mode-writes-q-05743df60840)), so the commit does not take a concurrent response back out of `HEAD`. If the message cannot be added to the newer baseline, the command fails without a commit and says that the message is in the document.

## transfer

`agent-doc transfer <SOURCE> <TARGET> <COMPONENT> [--bypass-claim] [--items ...] [--referral]`

- Full transfer moves an entire component, optionally carrying backlog and icebox context too.
- Selective `--items` transfer operates on backlog/icebox parent items keyed by `[#id]` and moves the full tracked block, including indented continuation lines.
- `--bypass-claim` is the explicit cross-pane override.
- `--referral` leaves the source content in place and inserts a structured pointer in the target instead of moving content.
- Move safety (`#q-c7b00371a243`), also for `extract` without selectors:
  - Both documents are read and written through their editor when one is attached. Each write lands only over the text it was derived from, and is derived again when another writer wins.
  - The target is written first. The source is cut only after the target file on disk holds the text, so at every failure point at least one document holds it.
  - The cut removes only the exact text that was moved. Text added to the source in between stays. Text edited in between is not removed, and the command exits non-zero.
  - An error raised once the target may hold a copy names both documents and says whether running the command again is safe.
  - Running the command again after a partial failure recognizes the copy in the target, by its content and its annotation or item ids, and only cuts the source.
  - When another writer changed a document in between, only the move enters its snapshot, so the other change still reaches the next preflight. When the two changes touch, the snapshot stays as it was.
  - Source and target must be different documents. A transfer with nothing to move does not create the target.

## extract

`agent-doc extract <SOURCE> <TARGET> [--component NAME]`

- Moves the last exchange entry from the source into the target's matching component and updates both documents' snapshots. The entry starts at the last line that begins with `### Re:`. The move safety rules under `transfer` apply.
- Does not auto-claim or start the target. Use `agent-doc claim <TARGET> --new-pane` when the extracted document should get its own routing pane.

## export

`agent-doc export <FILE> [--output DIR] [--force]`

`agent-doc export --check <DIR>`

- Writes a directory another person can copy without cloning the repository.
- The directory contains the session document and the tracked archive siblings that belong to it: `<stem>.done.md`, `<stem>.exchange-archive.md`, `<stem>.exchange-archive-YYYY-MM.md`, and `<stem>.response-index.md` beside the document, plus a `.done.md` file named by `agent:done archive=`.
- Does not copy `.agent-doc/`, `.tsift/`, linked documents, or any other repository file.
- Copies the saved session bytes unchanged. It does not create local runtime state for the recipient.
- `agent-doc-session-export.json` records each relative path with its length and SHA-256.
- `--check` verifies those sums and rejects a path that leaves the directory or a file the manifest does not list.
- `--force` replaces an unchanged session-export directory whose manifest still verifies. Use a new output directory to preserve edits or project files in a previously opened package.
- The recipient checks the package before initializing it. They use the package directory as the project root, run `git init` and `agent-doc init` there, then pass the recorded document path to `agent-doc run`.

## backlog

`agent-doc backlog <FILE> <ACTION>`

- Canonical surface for tracked work. `agent-doc pending` remains a deprecated alias only.
- Supports add/edit/done/reopen/reorder/prune/list/gate operations against the canonical `agent:backlog` component.
- `backlog <FILE> reopen <ID>` is the explicit inverse of reap: it removes all
  same-id entries from canonical inline or external `agent:done`, restores the
  newest entry as an open item with the same id/text/continuation, and publishes
  the archive plus session document in one tracked-work transaction.
  `--queue` also removes a same-id struck directive and prepends one live
  `do [#ID]` directive without rewriting unrelated queue bytes.
- `backlog <FILE> requeue <ID>...` and `backlog <FILE> keep-unqueued <ID>...`
  repair the `#queue-clear-unrun-items` session-check finding (GH #129), a
  runnable queue head dropped while its backlog item stayed open. `requeue`
  appends one live `do [#ID]` per open id that has no live queue entry, through
  the tracked-work transaction; `keep-unqueued` records the ids as kept open on
  the last cycle's state, writing no document, when the operator removed the
  head on purpose. Both refuse an id that is not open backlog work. Neither
  needs an admitted cycle, so both stay legal after a preflight
  admission-deadline refusal, which forbids a response write but names these
  repairs as permitted; the finding clears without `write --commit`.
- The `#queue-clear-unrun-items` guard treats a head as removed only when its
  `#id` is gone from every live (unstruck) queue line (`#releasevssnapshot`).
  A head the directive grammar cannot read but whose `#id` is still on a live
  line, such as a lifecycle marker mid-edit (`⏭️` backspaced to a bare `⏭`
  glued onto `do`) or an annotation (`[#id]: note`), is neither lost nor proven
  removed. The guard reads the live editor buffer, so an operator editing a
  recorded head while `session-check` ran made it report the head "silently
  dropped" (haiven-dev `tasks/sdk.md` 2026-10-11, `#cligenport`: the buffer was
  4 bytes shorter than the committed `- ⏭️ do [#cligenport]`, then 3 more as
  the marker went; the `queue release` just before was unrelated).
- `--backlog-edit` is the keep-open flag (`#editnorequeue`): it narrows a
  backlog item and never strikes or re-arms its queue head. On an id whose
  head is already struck, neither the write nor the next preflight's
  backlog→queue mirror adds a live head back; only `backlog reopen --queue`
  or `backlog requeue` re-arms a struck head.
- Non-item separator lines and headings inside backlog/icebox must be preserved during mutation.
- Flush-left parent items are the tracked units; indented nested lists travel with the parent during edit/reorder/reap/transfer.
- `backlog <FILE> set-attr <ATTR> [VALUE]` / `unset-attr <ATTR>` mutate the
  component's MARKER attributes rather than its content (`#bkqattrcli`), through the
  same editor-converging write path as `add`. Accepted: `queue` and `priority` on
  `agent:backlog`, `priority` on `agent:icebox` and `agent:review` (the latter via
  `review set-attr <FILE> priority` / `review unset-attr <FILE> priority`); a
  `queue` value must be a recognized sync mode. An unrecognized attribute is refused because it would parse
  and then be ignored. See `specs/pending-system.md`.

## component attr

`agent-doc component attr <FILE> --component <NAME> [--id <ID>] [--occurrence <N>] [--set KEY[=VALUE]]... [--remove KEY]... [--dry-run]`

- `#componentattr`: the general route to ANY component's opening-marker
  attributes. Observed on haiven-dev `tasks/sdk/sdk-dev.md` (2026-12-20):
  `## Active <!-- agent:active priority preset=#sdk-release-goal go -->` carried
  queue-only attributes that do nothing on `agent:active`; the document had two
  queues, so queue maintenance (`marker_attr_reconcile`) could not move them, and
  `queue attr` / `backlog set-attr` only reach queue and tracked-work markers, so
  the session could only tell the operator to hand-edit a live document.
- Target: `--component` takes the name with or without `agent:`; public aliases
  canonicalize (`run`/`queue`/`loop` → queue, `open-items` → active). `--id`
  narrows to the component whose `id` attribute matches; `--occurrence N`
  (1-based) picks among the matches. No match, an out-of-range occurrence, or
  several matches without `--occurrence` refuse before any write; the ambiguous
  refusal lists each candidate's `--occurrence N`, line, and marker.
- A queue component resolves by `--id` through the canonical queue graph and
  delegates to the `queue attr` planner (`#queue-id-attr-edit`), so queue
  vocabulary, graph, and schedule validation keep one owner; with several queues
  and no `--id` it refuses and lists the ids. `--occurrence` is refused for a queue.
- `--set KEY` writes a bare flag, `--set KEY=VALUE` a valued attribute (replaced
  in place when present); `--remove KEY` drops the token whether it is a bare
  flag or valued. A key mutated twice in one call refuses. Removing an absent key
  and setting an equal value are successful no-ops (`already satisfied`).
- Validation is the successor itself: it must parse with the identical component
  sequence (names, ids, order), and it must not introduce any new
  `misplaced_component_attr` issue (`component_attrs::component_attr_warning`),
  so a set that the component would ignore — a queue-only flag on `agent:active`,
  an unknown key, a status-only attribute elsewhere — refuses instead of landing
  ignored text. Only the selected opening marker changes; every other byte is
  preserved.
- Write path: planned from the queue writers' current document authority while
  holding the queue-edit lease, then submitted as the exact source/target pair to
  `QueueCommandEffects::converge_document_or_disk`, so an attached editor
  receives it through the CRDT compare-and-swap path and a newer authority cut is
  merged or refused at the shared write-policy boundary, never overwritten. Ops
  log: `component_attr_applied component=<name> line=<n> source_hash=… target_hash=…`.
  `--dry-run` reads the same authority, prints the before/after marker, and
  writes nothing.
- Fix hints: the `misplaced_component_attr` preflight warning names this command
  with the document path. The `agent:active` question (several queues, no queue,
  a stopped queue, or a conflicting preset) prints both
  `agent-doc queue attr <FILE> --id <QUEUE_ID> --set ...` to move the attributes
  and `agent-doc component attr <FILE> --component active --remove ...` to drop
  them; a queue-only or prompt-component attribute on another component prints
  the matching `--remove` command (with `--occurrence N` when the name repeats).
  Values a shell would expand (`#`, spaces) are single-quoted.

## boundary

`agent-doc boundary <FILE> [COMPONENT]`

- Inserts a transient `agent:boundary` marker into the working-tree document and signals the editor so the next IPC write can use a current insertion point.
- It must not update the saved snapshot, stage files, or create a git commit. The marker is setup state, not a response closeout boundary.
- A later preflight/commit may normalize marker-only working-tree churn as already committed, but standalone boundary insertion must never become the snapshot basis for a boundary-only commit.

- The marker is written only over the text that was read (`#q-05743df60840`). When another writer changed the document in between, the marker is placed again in the new document, at most 8 times. The printed id is the one that landed.

## terminal

`agent-doc terminal <FILE> [--session NAME]`

- Opens an external terminal that attaches to the target tmux session, but only when another attached client does not already exist.
- The terminal command comes from user config or `$TERMINAL`.
- The session probe and terminal launch use the same configured tmux binary and
  named socket selected by `AGENT_DOC_TMUX_SOCKET`. Quoted terminal arguments
  and the tmux arguments substituted for `{tmux_command}` retain their boundaries.
- The target session comes from the **document's** store (`project_store_for_doc`: its
  `.agent-doc` project, or a rootless document's canonical parent), never the process cwd's
  (`#cwdfallbackrest`): an explicit `--session`, else the store's multi-session document binding,
  else a live pane in the store's registry, else the store's `tmux_session` pin, else `"0"`. A
  store that does not exist yet has no registry and no pin, and reading it creates nothing.

## env

`agent-doc env [--json]`

- Captures process environment and tmux availability once, then delegates to the
  pure terminal-host classifier shared with editor integrations.
- Coder detection uses `CODER=true` and the `CODER_WORKSPACE_*` identity
  variables. It never reads or reports `CODER_AGENT_TOKEN`.
- IDE integrations provide authoritative observations through
  `AGENT_DOC_JETBRAINS_PRODUCT_MODE=backend` or
  `AGENT_DOC_VSCODE_REMOTE_NAME=<vscode.env.remoteName>`; VS Code remote names
  are extension-defined and remain opaque.
- `--json` reports the input classification, resolved host, and the reason for
that resolution. A host without tmux fails closed with workspace-image
guidance.

## tmux ensure

`agent-doc tmux ensure <FILE> [--session NAME] [--ide-terminal [--client-id ID]] [--json]`

- Ensures one detached tmux session exists for the document and is safe to call
  repeatedly. An already-live registry target wins so the command never starts
  a second session for a document that is already owned.
- For a cold document, session resolution is explicit `--session`, then project
  `tmux_session`, then `0`.
- Multi-session projects (`tmux_sessions` non-empty, GH #17): the document's
  `tmux_session:` frontmatter binding is used before the project pin (resolution
  `document_binding`). A live registry target is reused only from an allowed
  session that matches the binding. An explicit `--session`, the binding, or the
  resolved name outside the allow-list fails closed.
- Human output reports the session, pane, attach command, creation state,
  resolved terminal host and reason, and whether a tmux client is already
  attached. `--json` additionally reports `terminal_host`,
  `terminal_host_reason`, `auto_start_tmux`, the session-resolution source, and
  any registered document pane. `--ide-terminal` is a typed observation from an
  IDE integration, not a host override.
- Navigation lanes (`#ideriderindependentnav` P3): `--client-id` (requires
  `--ide-terminal`) is the editor's surface client id
  (`<family>@<installation>-pid:<pid>`). With `editor_navigation =
  "per_installation"`, a `tmux_session` pin, and an installation-scoped client,
  the project session is ensured as usual and the receipt then targets that
  installation's own lane session `<pin>-<installation>` (resolution
  `navigation_lane`, `created` when this call provisioned it): the lane session is
  provisioned on first use exactly as the controller's first driving layout does
  (`agent-doc` + `stash`, `@agent_doc_navigation_lane` mark; an unmarked
  same-named session fails closed), the attach command targets it, and a
  registered document pane is reported only when it already lives in it. In
  `shared` mode, for an unscoped client (VS Code), or without a pin the receipt is
  the shared one byte for byte.
- The receipt is the sole plugin policy input. Plugins focus an already-matching
  terminal, reuse or create an IDE terminal only for a detached session whose
  resolved host is `ide`, and perform no presentation for `external` or `none`.
- `agent-doc start <FILE>` uses the same operation outside tmux, provisions a
  pane when necessary, and re-executes the original lifecycle flags inside that
  pane as the pane's own process, never typed into its shell
  (`specs/07-session-tmux-commands.md` § start). `agent-doc start <FILE> --client-id ID` (`#ideriderindependentnav` P6)
  provisions that pane in the client's own navigation lane session under the
  same lane conditions as `--client-id` above; a document with a live pane
  anywhere reuses it where it lives. A host without tmux fails closed with workspace-image guidance from the
  shared terminal-host classifier.

## migrate

`agent-doc migrate [FILES...] [--all] [--dry-run]`

- Migrates deprecated `agent:pending` markers to the canonical `agent:backlog` markers and strips deprecated backlog tag attributes.
- Skips fenced code blocks and inline code.

## convert, exchange and mode writes (`#q-05743df60840`)

`agent-doc convert <FILE> ...`, `agent-doc exchange remove|move|add-response|add-prompt <FILE> ...` and `agent-doc mode <FILE> --set <MODE>`

- `compared_rewrite::rewrite` is the one document write of these commands and of [`patch`](07-closeout-commands.md#patch). It reads the document through its authority, derives the new text, and writes only over the text it read.
- A write that loses to a change made in between has written nothing. The command derives its change again from the new document, at most 8 times, then fails and states that nothing was written. Any other write error is returned at once.
- Deriving again is safe for `convert`, `mode --set`, `exchange move`, `exchange add-response` and `exchange add-prompt`: they keep all document text or only add to it. `convert` also keeps the frontmatter lines it does not change, comments included.
- `exchange remove` discards text. A later attempt removes only the text the first attempt read; if a progress node was rewritten in between, the command fails and writes nothing.
- [`dogfood set`](06-config.md) uses the same write. It stops when the policy itself changed after its first read. It does not checkpoint a baseline.
- `queue handoff --all` adds its packet once, also when another handoff added the same packet first.
- The baseline is checkpointed only after the write lands, so a refused write leaves it alone. It takes the command's change over the text the command first read. Text that arrived during the command is in the document and stays a diff, so a prompt typed meanwhile is still answered.
- **A baseline that another command recorded while this one ran is kept (`#q-e6af1a5b0ab5`).** This holds for `convert`, `exchange`, `history --restore`, `notify` and `patch`. `mode --set` and `dogfood set` record no baseline.
  - The command adds its change to the newer baseline. A prompt that the newer baseline leaves out stays out.
  - The newer baseline stays as it is when it already holds the change, when the change is no longer in the document, when the change would discard text the command had not read, or when the baseline was cleared. A change that is left out this way stays a diff.
  - The state ledger accepts the result only over the baseline it was derived from (`agent_doc_snapshot_io::advance_document_baseline`). When another checkpoint lands first, the command decides again, at most 8 times, then fails, says that the document was written, and leaves the newest baseline alone.

## dedupe

`agent-doc dedupe <FILE>`

- Removes consecutive duplicate `### Re:` response blocks and updates the snapshot.
- Two blocks are duplicates when their `response_block_signature` matches (`#dupemoduloecho`): copies that differ only by a binary-owned `> **Queue prompt:**` echo block, `❯ ` prompt prefixes, boundary / `(HEAD)` markers or blank lines are one response. When one copy has `❯`-prefixed body lines, that copy is the one removed; otherwise the later copy is. When the removed copy holds the document's only boundary markers, its last marker (the exchange's trailing boundary) survives; at most one is carried over. This is the editor-aware removal path the committed-text integrity refusal and the `duplicate_committed_response` recovery name (`#closeoutduplicatedcommit`).
- Also deletes the stale queued patch file so a plugin restart cannot replay the removed duplicate.
- The normal template write/finalize path runs the same consecutive-response dedupe before saving snapshots, CRDT state, or disk content. Sidecar-normalization and IPC dedupe repair must prove editor delivery before saving; otherwise the write fails closed with retry state intact. `session-check` fails closed if a duplicate survives closeout instead of reporting success.
- Active stream IPC timeout leaves the queued patch/pending response for retry and does not perform a local write or commit, so `dedupe` is not a cleanup mechanism for that timeout shape.

## cancel

`agent-doc cancel <FILE>`

- `preflight_started` with no capture is also the normal state while the harness is generating its first response. Therefore this diagnostic command does not itself claim that the run was canceled; it protects the cycle and directs callers to `agent-doc session cancel-turn <FILE>`.
- `#cancel-orphans-preflight-cycle`: only a caller that has successfully canceled/interrupted the harness run may use the immediate reclaim authority. `session cancel-turn`, successful session clear, and the editor cancel callback use that authority; generic closeout recovery and `agent-doc cancel` do not.
- GH #494: `session cancel-turn` at an idle harness never sends an interrupt, but it no longer leaves an unanswered preflight behind. When the document's open cycle is a captureless `preflight_started` cycle that owed no tracked-work maintenance, it captures the bound pane twice, 250 ms apart, and requires a structurally empty dispatch-ready composer in both (the `StableDispatchReadyPane` proof below). Only then does it ask for `cancel_preflight_cycle_after_stable_dispatch_ready_pane`, which still reads the turn fence, refuses a live lease, and abandons under the controller's atomic cycle + actor CAS. An unproven pane, a capture, or a refused CAS leaves the cycle intact, and the command says which (`cancel_turn_noop … orphaned_preflight=<cycle>:<abandoned|pane_not_proven_idle|protected|none>`). Before, the two remedies pointed at each other: `agent-doc cancel` said to cancel the harness run first, and `cancel-turn` said there was no active turn. An orphaned preflight whose harness turn ended without a turn-end receipt (a normal `Stop` is not one) therefore had no non-destructive remedy at all.
- `#duplicatepreflightunblock`: after a bounded wait for the closeout projection, the route may observe `OwnerReleased`. The release also occurs before any response writer has taken ownership, while the harness can still be working. Reclaim therefore requires a terminal receipt from the authoritative harness pane, or an explicit run cancellation. Elapsed time and a missing active lease preserve the original cycle. Response captures are still protected from empty-cycle cancellation.
- `#runctrlclaude`: a third reclaim authority, `HarnessTurnEnded` (`cancel_preflight_cycle_after_harness_turn_end`, ops-log `proof=harness_turn_ended`), needs no stall deadline. It holds when the authoritative actor's pane has **no** fresh turn-active lease **and** a harness turn-end receipt (`SessionStart` for `/clear`, startup or resume, or a settled interrupt record; see `specs/15-turn-lifecycle.md` § Harness turn-end receipts) is **strictly** newer than the cycle's `updated_at`. The reclaim reads the same turn fence as the owner-release path and abandons only while that fence is unchanged. The route closeout drain's first `cancel_empty_preflight` step binds to it (before, that step bound to the unproven entry point and refused by construction). The idle supervisor's `#gh179` probe tries it before the owner-release + stall fallback. So an operator who interrupts a turn and then `/clear`s gets the next route dispatched at once, instead of a `replay_safe [open_empty_preflight]` block whose only unblocker was `session cancel-turn`. A refusal logs `cancel_preflight_cycle_protected ... reason=harness_turn_ended_not_proven turn_live=<bool> turn_ended_at=<secs|none> cycle_updated_at=<secs>`. It stays fail-closed: with a live lease, no receipt, a receipt from before the cycle's last re-entry, or a receipt in the same second, the cycle is protected.
- `#grokclearroute`: a fourth reclaim authority, `StableDispatchReadyPane` (`cancel_preflight_cycle_after_stable_dispatch_ready_pane`, ops-log `proof=stable_dispatch_ready_pane`), covers a manual interrupt + `/clear` in a passive-lifecycle harness that cannot publish the receipt above. It is route-only direct evidence: the exact authoritative pane must first project a structurally empty dispatch-ready composer, then remain free of the harness's busy cue in a second capture 250ms later. A prior Ready transition is insufficient. The proof is evaluated lazily only for an exact empty `preflight_started` cycle after the receipt path refuses, so ordinary routes pay no extra capture delay. It needs no stall deadline and no turn-end receipt, but it still reads the authoritative turn fence, refuses when that fence reports a live lease, and asks the controller to abandon only under the existing atomic cycle + actor-binding + inactive-turn CAS. A concurrent prompt, actor rebind, or cycle advance wins that CAS and leaves the cycle protected. Successful route recovery logs `route_dispatch_drain_empty_preflight_cancelled_after_stable_dispatch_ready_pane`. The route drain may use this proof for a capture-less `preflight_started` cycle whose `had_pending_mutations` flag is only bookkeeping (an in-progress recap or ops-proof reap) when tracked-work maintenance was not required at preflight. The unproven cancel and the owner-release cancel stay limited to an exact empty preflight (`is_empty_preflight`). Drafts, unknown screens, one-frame idle redraws, cycles with a capture or response hash, cycles that still owe tracked-work maintenance, and live owner turns retain the ordinary fail-closed path.
- Fail-safe: even with run-cancel authority, the binary abandons the open cycle **only** when it is still `preflight_started` **and** owns no response capture. A cycle that advanced past preflight (`response_captured` / `write_applied` / `committed`) or already captured a response is left intact. Logs `cancel_preflight_cycle_abandoned` on abandon and `cancel_preflight_cycle_protected ... reason=run_cancel_not_proven` when generic recovery refuses.
- Exposed to editor plugins via the `agent_doc_cancel_preflight_cycle(file_path) -> i32` FFI export (1 = abandoned, 0 = nothing reclaimed / protected, -1 = error). The editor's "cancel run" action calls this only after canceling the run. Plan: `tasks/agent-doc/plan-cancel-orphans-preflight-cycle.md`.
