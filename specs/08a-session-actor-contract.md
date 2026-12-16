> Supplement to [08-session-routing.md](08-session-routing.md)

# Session Actor Contract

This file freezes the phase-1 single-owner session actor contract while
documenting the phase-2 durable actor store boundary so later phases preserve
the same semantics.

## Authoritative intent

The normal path should behave as if one per-document session actor owns
authority, even while implementation still spans registry entries, supervisor
state, and session logs.

Authoritative fields:

- `document_id`
- `session_id`
- `generation`
- `pane_id`
- `window_id`
- `harness`
- `state`
- `last_transition`

## Generation semantics

- Generations are monotonic per document session and start at `1`.
- A new generation is created whenever normal-path control explicitly starts a
  new document session owner or rebinds authority to another pane.
- Harness child restarts inside the same owning supervisor do not create a new
ownership generation by themselves. This includes restarts initiated by
`/clear` in any harness (Codex, OpenCode): the supervisor auto-restarts the
child and the actor transitions through `Starting` → `Ready` without ever
entering `WaitingInput` or `Closed`. A harness context clear must leave
exactly one live harness conversation associated with the document. Grok's
`/clear` is an alias of `/new` and starts a second session in the same process
(`#grokclearfork`); the supervisor replaces that child instead of typing the
command. The replacement is still a child restart inside the same owning
supervisor and does not by itself create a new ownership generation.
Route-level clear tracking
(`codex_hook::record_external_prompt_for_file`) is harness-agnostic so that
managed and dispatch-only routes can restart fresh after a tracked `/clear`
for both Codex and OpenCode.
- If that tracked-clear fresh restart is rejected specifically because a
  retained closeout cycle is open, route may request a forced controller-owned
  replacement only after direct pane evidence proves the owner dispatch-ready
  and durable cycle state proves `ResponseCaptured` or `WriteApplied`.
  Replacement is not successful until the authoritative actor publishes a
  generation newer than the controller receipt. A busy pane, another cycle
  phase, an unrelated rejection, or an unavailable supervisor fails closed
  without suggesting that another pane invoke `agent-doc start`.
- A supervisor binary hot-reexec that adopts the same surviving harness child is
a transport replacement, not a child restart or session start. Before
registering its replacement lease it must validate the existing
document/session/pane binding, then preserve the actor generation, state, and
last transition exactly. It emits no `session_start`; binding drift fails closed
without allocating a replacement generation.
- Same-generation lifecycle updates such as prompt readiness, dispatch-busy,
waiting-for-input, blocked, and closed must preserve the authoritative
generation while still updating `state` and `last_transition`.
- Live-pane readiness and auto-trigger verification must preserve ANSI through
  classification. Codex SGR-2 composer suggestions are dynamic idle placeholders
  even when their text is absent from the static phrase list; the same plain
  undecorated line remains protected drafted input.
- Legacy logs without explicit generation markers may infer historical
  generations from repeated `session_start` events for diagnostics, but new
  writes must emit explicit generation metadata.

## Ownership transition logging

Every ownership transition must emit a machine-readable log line with:

- `caller`
- `reason`
- `prior_generation`
- `new_generation`
- `old_pane`
- `new_pane`
- `old_window`
- `new_window`

Canonical event shape:

```text
ownership_transition caller=<caller> reason=<reason> prior_generation=<n> new_generation=<n+1> old_pane=<pane|none> new_pane=<pane> old_window=<window|none> new_window=<window|unknown>
```

Phase-1 callers:

- `start`
- `claim`
- `route`
- `sync`
- `register`

The stable requirement is the field schema, not the complete caller taxonomy.
Later phases may refine caller values without changing the field names.

## Current phase boundary

- `.agent-doc/state.db` is the durable per-project controller state store for
  actor records. The `documents` table carries the authoritative generation,
  pane/window binding, harness, state, and last transition id, while
  `actor_transitions` records each monotonic ownership or lifecycle transition.
- `.agent-doc/state.db` is the only actor and registry authority. Route, start,
  and sync ask the project controller for the actor binding; no actor JSON
  projection or compatibility reader participates in normal or recovery paths.
- Editor layout memory is controller state too. Sync reads and writes the
remembered column layout through `.agent-doc/state.db` `layout_states` rows.
No legacy layout file is imported or emitted.
- Actor-record `harness` values use canonical ids rather than raw binary names:
  `claude` normalizes to `claude-code`, `codex` stays `codex`, and empty values
  collapse to `default`. Normal-path route/start/sync checks must compare
  against that canonical identity so harness aliases do not strand a healthy
  authoritative actor. A different canonical harness blocks only while the
  existing record still has live, healthy, non-closed supervisor authority; stale
  cross-harness records may be replaced by a fresh start.
- The generation-fenced actor record is the transport authority for its owned
  pane. Frontmatter/config chooses the desired harness and supervisor runtime
  reports are advisory switch state; neither may rewrite the recorded harness
  during route lookup. Until the successful switch path persists the new actor
  identity, route probes and submits with the recorded harness protocol. This
  prevents a desired Claude projection from sending Claude input to a live
  Codex actor (and applies symmetrically to OpenCode).
- Every successful harness child establishment, including initial spawn and
  recycle adoption, must persist the normalized actual child identity to the
  generation-fenced actor record. This replaces a launch-time `default` guess
  for documents without `agent:` only after the concrete child exists; failed
  spawns cannot claim transport authority.
- Store updates must be monotonic and fail closed on generation regressions; a
  stale writer must not overwrite a newer generation.
- Same-generation state transitions must also fail closed when the caller's
  `session_id` or `pane_id` no longer matches the authoritative record.
- Controller IPC must be resilient to stalled peers. Server-side request reads
  and client-side response reads are bounded, each accepted client is handled
  independently, and readiness checks must release any idle controller stream
  before issuing a real RPC.
- A controller response deadline must not silently discard a typed state event.
  State-event publication may reconnect and retry exactly once because the
  stable event id makes ingress idempotent; a second deadline remains a caller-
  visible error. The retry is recorded as
  `controller_state_event_deadline_retry`. Operational summaries group the
  existing 5.0s expiry-bearing record kinds into the high-severity
  `project controller deadline pressure` cluster, while the 0.8s model-pressure
  recorder remains excluded from that critical family. Model-pressure cooldown
  persistence may refresh during a continuous episode, but emits
  `controller_model_pressure_recorded` only when a new episode begins.
- The generic 5.0s response deadline is an external-client hang guard, not a
  budget that controller-owned work is expected to consume. A first
  `controller_state_event_deadline_retry` is expected recovery for the one
  idempotent state-event replay; `controller_crdt_current_text_read_unavailable`
  and `retained_write_settlement_local_fallback` identify conservative read or
  settlement fallbacks. `document_model_controller_lookup_error` uses an
  embedded relay when one exists and otherwise remains a real unavailable-read
  error. In contrast, a controller request thread or spawned controller worker
  must carry controller-local identity and its reactive document reader, so it
  never calls its own socket and never turns this deadline into an operator
  `Run Agent Doc` failure.
- Controller lazy launch must not trust a stale `current_exe()` path after a
  local binary replacement. If that path no longer exists, launch and bootstrap
  identity resolution fall back to the invoked command or `agent-doc` on `PATH`;
  only then may the client fail closed with the missing path in the diagnostic.
- The phase-3 supervisor path reports these actor transitions through the
  project controller IPC, not by independently rewriting actor files:
  `start_session`, `register_supervisor`, `prompt_ready`, `ipc_inject` /
  `auto_trigger_inject` busy dispatch, clean-exit `waiting_input`,
  `supervisor_halted`, and final `closed`.
- Lifecycle updates must include the caller's session id, pane id, and
  generation. The controller rejects stale lifecycle reports when any of those
  fields no longer match the authoritative actor record, and it updates
  `supervisor_leases` with the latest runtime state while preserving the
  registered supervisor pid/socket across state-only reports.
- Supervisor register/heartbeat reports for a newer session/generation may
  replace the actor record only when the current actor is `Closed`, the pane is
  unchanged, the reported generation is newer, and the report proves it comes
  from the same existing supervisor lease by PID or socket. This lets a
  same-supervisor Codex/OpenCode child restart clear closed state immediately
  without weakening stale session/pane/generation rejection for live actors.
- `prompt_visible_once` remains a child-lifecycle fact for restart heuristics, but
  prompt-driven `busy -> ready` recovery must fire after every later routed or
  auto-trigger dispatch that returns the same child to an idle prompt; it is not
  a spawn-only one-shot transition.
- The dispatch-ready wait barrier must repair a stale busy projection without
  waiting out the full `--wait-for-ready` timeout
  (`#run-agent-doc-busy-ready-deadlock`, `#snrun`). When the authoritative actor
  is projected `Busy` but the live pane proves a current-generation dispatch-ready
  prompt, the wait loop resolves to `Ready` on the first poll that proves the
  prompt and dispatches immediately, rather than spinning to the deadline and only
  then applying the post-wait `busy_projection_repaired_by_ready_prompt` promotion.
  Editor `Run Agent Doc` passes `--wait-for-ready 60`, so the prior
  spin-then-repair behavior blocked dispatch for ~60s (and sometimes fell through
  to focus-only with no dispatch) on a pane whose busy projection was already
  stale — an operator-visible deadlock. A `Busy` projection without a proven ready
  prompt still stays fail-closed (keeps waiting, then queues), per the
  direct-evidence rule.
- The phase-4 route path now consumes the authoritative actor binding through
  project controller IPC. Before submitting a managed or dispatch-only reopen
  into an actor-owned pane, route records a controller `dispatch` attempt for
  the current session id, pane id, generation, and command kind. Stale
  session/pane/generation requests fail closed before pane input is submitted,
  while accepted dispatches record the stage (`ready`, `busy_queue`, or
  `waiting_input_recovery`) in `dispatch_attempts`. A `starting` actor is not a
  dispatch stage: route must wait for it to report `ready`, then fail closed if
  it remains `starting` instead of sending tmux or supervisor input into the
  startup window.
- Accepted actor input is not enough proof that a routed prompt was submitted.
  The route layer records `route_submit_observation` for direct tmux submit and
  supervisor-backed dispatch-start proof checks. When the submitted trigger is
  still visible after the acceptance window, it logs `route_submit_issue
  issue=prompt_not_submitted`; when Codex hook tracking or OpenCode pane-state
  tracking requires dispatch proof but only acceptance is observed, it logs
  `route_submit_issue issue=accepted_without_dispatch_start_proof`.
- The explicit editor `--dispatch-only --plain-trigger` path can return
  transport-only proof. It types the normalized trigger once, then checks the
  composer for a stranded draft without waiting for dispatch-start proof. A
  busy Codex composer holding the exact routed draft can receive a single
  native Tab when its current footer advertises that queue action. The empty
  Codex composer after Tab proves pane acceptance, and an unconfirmed queue
  attempt fails without sending more keys. This exception does not apply
  to prompt-aware reruns, fresh-start recovery, or queued document work.
  It is also operator-only (GH #319): an `automated_background`
  dispatch origin (the controller orphan drain) against a `busy` or
  `waiting_input` actor defers (`DeferAutomatedBehindLiveTurn`) and retries after
  its backoff instead of typing the plain trigger into the live turn.
- A prompt-aware dispatch-only reopen whose starting pane contains exactly the
  route's own unsubmitted agent-doc trigger may send one bare harness submit key,
  then must await the controller turn-admission projection. Missing projection
  fails closed without another submit. If Codex instead identifies that exact
  trigger as current queued input behind an active turn, the trigger has already
  crossed the pane-input boundary: route coalesces the request as accepted and
  sends no additional bytes or submit key. A trigger plus operator text, a trigger
  for another document, or any other composer draft remains operator-owned and
  must not be submitted or coalesced by this recovery
  (`#dispatchonlyresubmitwiring`).
- Direct-pane submit profiles get bounded bare submit-key re-submits
(`#jbcodexsubmit` / `#jbclaudesubmit`). Codex, Claude, OpenCode, and default
tmux submits send normalized text plus a named `Enter` key in one
`send-keys -t <pane> <text> Enter` operation. An empty first capture is not
itself acceptance proof: route waits for stable empty input so delayed Codex
composer paint/input can still become visible. When a submit times out with the
trigger visibly drafted, route sends up to three separate named `Enter` keys and
re-polls the acceptance window after each one, recording
`route_submit_resubmit ... action=submit_key key=Enter
result=accepted|still_visible attempt=N`. If Codex later has only
accepted-without-dispatch-start proof and the same trigger is visibly drafted,
route sends one late submit-key retry, records
`route_submit_late_resubmit ... cause=dispatch_start_unproven_prompt_visible`,
and rechecks dispatch-start proof. If the exact same routed trigger is already
visible in the composer before route sends anything, or if the visible
`agent-doc <relative-path>` draft resolves to the same file suffix as the routed
absolute-path trigger, route takes the same bounded submit-key path first instead
of appending another trigger; a later idle prompt below the trigger classifies it
as stale scrollback, not active draft input. This recovery never sends Enter
after the trigger disappears and remains capped on a genuinely stuck pane. A
successful full-trigger transport is an irreversible injection boundary: neither
an empty capture nor missing dispatch-start proof establishes that it had no side
effect, so route never sends the full payload again. Only the exact visible draft
can authorize the bounded bare-`Enter` recovery described above.
- Repeated dispatches are queue-first once a document actor is already busy.
  Route must first try to drain an open binary-owned closeout (`repair` /
  strict commit / `session-check`) so an idle console can accept the reroute
  immediately after the prior cycle is closed. The drain must reap completed
  tracked items across **all** surfaces (backlog, review, icebox) via full
  pending maintenance — not just the backlog-focused repair sub-step — so a
  deployed/completed `[x]` item left in review or icebox does not leave
  `session-check` interrupted and force the operator into a manual retry. If that drain is blocked, or if a
  dispatch-only reroute still cannot prove the authoritative actor is
  dispatch-ready, route must not inject a duplicate trigger. It appends the
  pending prompt-bearing request to `agent:run`, creates the component when
  missing, sets `queue_active: true`, adds the `auto` queue attribute, and syncs
  the snapshot to that visible queue state. This makes the queued work
  inspectable and lets the normal Stop-hook/auto-queue path continue it after
  the current committed closeout, without hidden one-shot route state.
- The phase-5 sync/focus path also consumes that authoritative actor binding
  through the controller when the actor pane is still alive: sync
  rescues/reconciles layout around the actor-owned pane and focus selects it
and fails closed when that binding cannot be proven.
- The phase-6 operator surface is actor-backed as well: `session status`,
  `history`, `attach`, `restart`, `clear`, and `doctor` read or mutate the same
  authoritative record and supervisor IPC path instead of inventing separate
  tmux-only heuristics in the CLI or plugins.
- Operator commands must use the project controller as their actor boundary:
  status/history read controller-owned SQLite rows for the actor, transitions,
  supervisor lease, recent command attempts, and projection diagnostics; attach
creates the manual handoff generation through controller IPC; restart and clear record an
  `operator_<state>` acceptance or stage-specific rejection before touching the
  supervisor socket or tmux input.
- Operator clear/restart must add a second startup-window guard after
  controller acceptance and before any pane input or supervisor mutation. If
  the actor record, matching supervisor runtime, legacy session-scoped
  supervisor runtime, or matching supervisor lease is still `starting`, clear
  may proceed only with direct dispatch-ready composer evidence, while restart
  may proceed with either dispatch-ready composer evidence or the harness
  clean-exit restart prompt. Both commands must fail closed when the session
  document changed after the last committed response cycle, so a post-commit
  prompt edit cannot race a newly starting owned pane.
- Operator diagnostics must preserve the failed stage. Missing actors,
  blocked/closed actor states, stale projections, and recent failed operator
  attempts are durable controller diagnostics that editor plugins can display
  without scraping tmux state.
- `agent-doc gc`, plus normal `preflight`, `start`, and `sync` maintenance,
  may close a stale `starting` actor after one hour unless a live supervisor PID
  still has a fresh heartbeat for the same document generation. A live PID with
  a stale heartbeat is stuck startup state, not proof that boot is still making
progress. The controller transaction remains authoritative for that transition.
- The phase-7 repair boundary is now explicit: normal `sync` may capture
  diagnostics and fail closed on stash/window or closeout drift, but it does
  not run hidden layout rescue or closeout replay anymore. Those mutations live
  behind explicit repair surfaces such as `agent-doc repair <FILE>` and
  `agent-doc session doctor <FILE> --repair`.
- The phase-8 normal-path cleanup is now in place: route/start/sync no longer
  re-elect ownership from latest-open session logs, `registry_rebind`
  successors, or generic same-file process-tree scans. Those sources still
  matter for diagnostics and explicit repair, but they cannot silently reclaim
  authority away from the actor-backed path. A narrow dispatch-only recovery is
  permitted when the actor/registry projection is missing, exactly one live
  pane remains, and both the document-scoped supervisor socket PID and that
  pane's process tree prove the same canonical document. That recovery writes a
  normal `dispatch_bind` actor transition before submitting input; competing
  panes or either proof missing still fail closed.
- Phase-9 verification must keep explicit regression coverage for generation
  monotonicity; phase-4 authoritative route-state handling (`ready` direct
  dispatch, `starting` / `busy` optimistic queueing, `waiting_input`
  fresh-restart recovery, and `blocked` / `closed` fail-closed rejection);
  stale session/pane rejection; blocked mixed-root layout preservation; and
  plugin operator surfaces that display exact session status, route
  `session clear` through the actor-backed command path, and preserve
  stage-specific dispatch failures in a durable diagnostics surface.
- Pane bindings and actor lifecycle state share the controller transaction.
  No compatibility JSON is emitted or read; state-store failures fail closed
  with durable diagnostics instead of creating a second mutable source.
- Session logs and `ops.log` are transition provenance outputs. The controller
  persists actor state first, then emits projection/log diagnostics from that
  committed state.
- Startup-miss, route, sync, and closeout recovery may read those logs, but
  they must not infer authority from multiple competing mutable sources once a
  newer generation is recorded.
- Dispatch-only degraded authoritative actor path: when the supervisor socket is
  unhealthy (Restartable, Halted, Unreachable, NoSocket) or actor_state is
  missing, and the authoritative actor pane still matches the registered
  dispatch pane or live owner binding, `route --dispatch-only` must keep that
  pane as the bounded recovery target instead of forcing the operator through a
  manual `agent-doc start <FILE>` rebind. Route logs
  `route_dispatch_only_authoritative_degraded_direct_pane`, including
  supervisor health and runtime actor state, records the controller dispatch
  attempt, and then uses the same direct-pane readiness, blocker, and proof
  checks as other editor reroutes before submitting. If those checks do not
  prove an idle prompt or dispatch-start proof where required, the route still
  fails closed before or after submit at the typed guard that failed. The pure
  degraded authority decision, runtime guard, degraded direct-submit log shape,
  authoritative actor ready-wait facts, delivery-action mode, retry budgets,
  direct-submit outcome, proof policy, and dispatch-start proof classifiers live
  in `flow::routed_reopen`; route-specific wrappers only map
  supervisor/controller facts into those FlowCore types and perform the
  tmux/supervisor/controller side effects. Pure unit tests must cover all
  supervisor health variants, matching/non-matching pane bindings,
  authoritative actor actions, retry budgets, and proof typing so degraded
  authority cannot bypass readiness or required dispatch-start proof.
