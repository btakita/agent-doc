> Extracted from SPEC.md — see [index](../SPEC.md)

# Session Routing

The controller's layout worker readiness is a reactive input. Binding the worker
must activate live desired intent received before sink installation, even when
its value is unchanged. Saved columns are layout recall data, not current intent:
controller startup or recycle must not replay them into the desired Source or
move/focus panes. A fresh editor publication or explicit layout command must
authorize the first layout generation, including when it requests the same saved
columns. Actor hydration alone never authorizes a layout. This prevents an idle
project controller from reclaiming a shared tmux window from a newer layout.
Fresh editor routes require convergence of a layout generation that still
contains the routed document before dispatch. The pane-layout graph owns this
semantic wait across newer passive surface generations; a covering generation
may remain pending or converge without forcing the route RPC to republish.
Await diagnostics still distinguish an unstarted effect, an in-flight effect, a
pending retry, absent state, and operator ownership. A newer generation that
removes the routed document is supersession and fails closed.

Supervisor freshness and replacement are separate controller facts. Freshness
is positive only when the route-owned supervisor PID still maps a linked
executable; staleness is positive only when that PID's `/proc/<pid>/exe` is
unlinked. Titles, version strings, request age, and elapsed wall time are not
replacement authority. A stale supervisor with an active harness-owned turn is
deferred behind its durable safe-boundary request. A stale supervisor observed
idle is submitted once per exact PID to the controller's forced continuation
replacement path. Failed submission is retryable; successful submission stays
claimed so repeated layout observations cannot create a replacement storm.

The retained pane-layout graph is also the width authority. A positive editor
split observation may widen it. A route, escalation, recycle settlement, or
other derived publisher must clamp its publication to
`max(min(retained, observed + gated), asserted, 1)`, or to
`max(retained, asserted, 1)` when no live observation exists. The generation
fence rejects stale publications, and state-plane delay, loss, duplication,
reordering, or reconnect cannot turn derived intent into widening authority.
These guarantees are modeled by `formal/tla/LayoutWidthBound.tla`, which
instances the shared `NetChannel` transport adversary.

## Registry

The controller registry in `.agent-doc/state.db` maps each canonical document
identity to its owning tmux pane, session UUID, supervisor generation, harness,
and lifecycle state. Registry mutations and actor transitions share one SQLite
transaction; no registry JSON is emitted or read. Multiple documents can still
map to the same pane, and the optional window binding supports window-scoped
`claim` and `layout` routing.

A live supervisor must eventually publish its current process ID, pane/window,
session, and supervisor-instance identity even when its startup publication
collides with a busy state database during a batch recycle. The failed target is
retained in the supervisor's process-scoped reactive graph. Idle-watch ticks
drive an idempotent durable-sink effect with bounded exponential backoff; each
attempt publishes a success/failure receipt back into the graph, and a successful
receipt retires all later attempts. Registry contention therefore cannot leave a
re-exec'd supervisor permanently represented by a dead predecessor or pane shell,
and retry work never blocks the PTY bridge or the startup path (GH #280).

Document-path transitions rekey the same session and pane rather than closing
the actor. If an editor transition event is missed, sync may use the legacy
registry projection only when exactly one same-session entry exists, its old
path is absent, and that pane independently proves old-path ownership. A live
old path, duplicate session rows, or failed ownership proof is ambiguous and
must not be rebound.

The broader single-owner session-actor contract lives in
[08a-session-actor-contract.md](08a-session-actor-contract.md), and the target
single-process control-plane contract lives in
[08b-single-process-control-plane.md](08b-single-process-control-plane.md). In
The controller registry is the binding authority, while the session log carries
append-only ownership-generation provenance.

## Use Cases

| # | Scenario | Command | What Happens |
|---|---|---|---|
| U1 | First session for a document | `agent-doc start plan.md` | Creates tmux pane, launches Claude, registers pane |
| U2 | Submit from JetBrains plugin | Plugin `Ctrl+Shift+Alt+A` | Calls `agent-doc route <file>` → sends to registered pane |
| U3 | Submit from Claude Code | `/agent-doc plan.md` | Skill invocation — diff, respond, write back |
| U4 | Claim file for current session | `/agent-doc claim plan.md` | Skill delegates to `agent-doc claim` → updates the controller binding |
| U5 | Claim after manual Claude start | `/agent-doc claim plan.md` | Fixes stale pane mapping without restarting |
| U6 | Claim multiple files | `/agent-doc claim a.md` then `/agent-doc claim b.md` | Both files route to same pane |
| U7 | Re-claim after reboot | `/agent-doc claim plan.md` | Overrides old pane mapping (last-call-wins) |
| U8 | Pane dies, plugin submits | Plugin `Ctrl+Shift+Alt+A` | `route` detects dead pane → auto-start cascade |
| U9 | Install skill in new project | `agent-doc skill install` | Writes bundled SKILL.md to `.claude/skills/agent-doc/` |
| U10 | Check skill version after upgrade | `agent-doc skill check` | Reports "up to date" or "outdated" |
| U11 | Permission prompt from plugin | PromptPoller polls `prompt --all` | Shows bottom bar with numbered hotkeys in IDE |
| U12 | Claim notification in session | Skill reads `.agent-doc/claims.log` | Prints claim records, truncates log |
| U13 | Clean up dead pane mappings | `agent-doc resync` | Removes stale controller registry rows |

## Claim Semantics

`claim` binds a document to a **tmux pane**, not a Claude session. The pane is the routing target — `route` sends keystrokes to the pane. Claude sessions come and go (restart, resume), but the pane persists. If Claude restarts on the same pane, routing still works without re-claiming.

`claim --new-pane` explicitly provisions a fresh pane in the project's authoritative tmux session and binds the document there. This path never resolves, replaces, or migrates the current pane/window. Normal claim retains last-call-wins for an unoccupied target, while an occupied target already provisions rather than commandeering it.

Last-call-wins: any `claim` overwrites the previous mapping for that document's session UUID.

**Session identity ownership:** A frontmatter session UUID names one document,
not whichever registry row happens to be visited first. The first durable
`DocumentSessionIdentityObserved` event owns the identity; ordering is the
controller's global event sequence with canonical document key as a
deterministic tie-breaker. Start publishes the observation and projects this
fact before pane lookup:

| Projected claim | Start transition |
| --- | --- |
| Unclaimed | Keep the document UUID and register it |
| Owned by this canonical document | Keep the UUID and reuse/rebind this document's actor |
| Owned by another canonical document | Assign this copied document a fresh UUID through document authority, then continue routing |

Registration independently rejects the third state while holding the registry
lock. This is the race fence: no legacy route may create parallel ownership
after projection. For identities created before the typed event existed, the
current registry owner seeds exactly one compatibility observation; all later
decisions use durable event order. Supervisor recycling and registry pruning
therefore cannot change the owner. Session lookup uses that same owner rule, so
an old duplicate cannot select an arbitrary sibling supervisor while it is
being repaired.

A converged document-path transition rewrites both the indexed document hash
and the embedded canonical path of every durable session-identity observation.
The renamed document therefore remains the first durable owner of its UUID;
admission must not misclassify a rename as a copied-document collision.

**Canonical same-document claim reuse:** `claim` must judge "is this pane already mine?" by canonical document identity, not by an incidental caller path. The registry key is a canonical file path, not a session UUID. Re-claiming the same live pane for the same document, including submodule-relative `entry.file` shapes, must remain idempotent and must not provision a duplicate pane.

**Cross-session claim guard:** `claim` may bind to a pane in the operator's current tmux session even when the configured project `tmux_session` points at another still-live session. This is a live-session override, not a config rewrite: the configured value remains unchanged, and it is still the fallback when the current session is not the active `agent-doc` session. Other cross-session claims are invalid unless the configured project session is stale or the user explicitly passes `--force`.

**Fresh-start stale-session rebind:** When `start` falls through to a fresh pane, finds that the configured project session is dead, and therefore registers the document in the caller's current live tmux session instead, it must persist that new session back to `.agent-doc/config.toml`. That keeps later `route` / `claim` resolution aligned with the new binding instead of repeatedly targeting the dead session name.

**Prompt-bearing routed admission projection:** When `route` dispatches to an already-running pane and the document already has prompt-bearing user drift on top of a closed cycle, pane-input acceptance is not sufficient proof of success. Route subscribes to the Project Controller's reactive per-document state and requires a newer projected cycle (`preflight_started` or later) before returning success; if the baseline was already `committed`, that means a newer cycle id, not a same-cycle `commit_already_current` mutation. It does not poll cycle sidecars. Without the newer projection it fails closed instead of silently leaving the prompt stranded in the document. This guard keys off document-body prompt drift only; frontmatter-only metadata edits such as `agent: codex` must not require the admission projection.

**Queued rerun preemption (`#jb-run-preempt-autoloop-priority`):** When `route --dispatch-only` cannot inject a prompt-bearing editor rerun because the authoritative actor is busy and it records that rerun in `agent:run`, the rerun is inserted **ahead of queued active-loop items** so a manual `Run Agent Doc` preempts the loop instead of landing at the tail. Route-owned queue writes must never add `auto`, and must strip a legacy `auto` attribute from any queue tag they touch while preserving other attributes. Those queue writes are editor-visible document mutations: with a JetBrains/VS Code listener active they must converge through component/frontmatter editor IPC (`route_dispatch_queue_writeback ... transport=editor_ipc`) and fail closed if delivery is unproven, instead of writing directly to disk behind the IDE and manufacturing a File Cache Conflict. The post-write barrier requires both the exact visible-editor receipt and the matching editor-native save projection before route creates its snapshot or reports the queue write complete; a visible receipt alone cannot release secondary effects while disk still contains the prior cut. The priority insert lands after any leading queue directive (preset / start fence) and must not supersede a lone active-loop prompt — preempt preserves the queued item (manual prompt first, then the queued item) rather than replacing it, which avoids the data loss the legacy single-prompt supersede risked. The legacy tail-append + lone-prompt supersede behavior remains available to non-priority (`priority=false`) `enqueue_route_dispatch_prompt` callers and is covered by its own tests.

**Turn-in-progress status on the queued path (`#claude-busy-status-during-active-turn`):** when that busy-actor path queues the prompt and returns success, route must surface a visible turn-in-progress status on the owned pane (tmux `display-message`) naming that the live session is busy and the Run Agent Doc was queued and will run when the current turn finishes — explicitly *not* asking the operator to rerun (the prompt already auto-queued). This is status-surfacing only (no hard block): it closes the gap where the queued path returned silently and the session looked idle while a turn was in flight. Hard busy-lease enforcement remains gated on the `#subagent-blocks-session` scope decision.

**Supervisor replacement:** Dispatch waits on the target document's supervisor recycle projection. File-scoped lifecycle RPCs must not collapse into the project-wide compatibility flag: multiple supervisors share one project. Own `Started` blocks until own `Settled`; sibling events do not change readiness. Event ingress updates the existing keyed reactive projection and wakes waiting routes without rereading the durable ledger.

**Route-submit projection:** Before route submits text through a managed, dispatch-only, or direct-pane path, it must publish `RouteSubmitStarted` through the project controller with the document hash, pane id, harness, reason, and submit epoch. Successful completion publishes `RouteSubmitSettled`; accepted-without-dispatch-start proof publishes `RouteSubmitBlocked` for the bounded blocked window. Idle-watch, supervisor queue drains, context-reset clears, pending queue context-clear projections, and orphan visible `/clear` / `/new` drafts must consult the route projection instead of `.agent-doc/route-in-flight` or `.agent-doc/route-submit-blocked` marker files.

**Plain Run pass-through:** An explicit editor
`route --dispatch-only --plain-trigger` is real-time steering, not prompt-bearing
work. Before transport, route must drain an open prior cycle to a terminal
closeout or fail closed; a plain Run may never overtake an unresolved response
or retained component write. Because supervisor recycle/readiness checks can
outlive that first observation, route rechecks cycle ownership at every actual
pane-input edge. An open cycle discovered there — including one that became the
send helper's baseline after a concurrent supervisor auto-trigger — coalesces
the route as successful without injecting a second trigger; a newer completed
cycle likewise proves the operator intent was already served. After that
boundary and the target/startup safety checks, route sends the normalized bare
trigger plus one submit key without retyping it or waiting for dispatch-start
proof. A bounded pane observation can repair a positively identified stranded
draft with a bare submit key. In Codex an exact, non-ghost route draft in the
focused composer with a current `tab to queue message` footer authorizes one
Tab. The route only reports pane acceptance after it observes the empty Codex
composer. A foreign draft, missing queue hint, or unknown composer does not
authorize this queue key. This rule
supersedes the older busy-actor focus-only/refusal behavior for a plain trigger;
prompt-aware routes retain their queueing and acceptance-proof requirements.

**Active-turn refusal names the turn (`#grokreopen`):** A harness whose active
turn does not accept a plain trigger (Grok Build) still reaches the final
pre-submit capture's refusal. The cycle-ownership check cannot see a turn the
supervisor's auto-trigger has just typed but whose preflight has not yet opened
a cycle, so route consults the authoritative actor record at that refusal. When
the record is `busy` on the dispatch pane and its last transition is the
supervisor's own `dispatch`/`auto_trigger_inject`, the pane is running this
document's trigger: a route without its own prompt text coalesces as success
(`route_dispatch_only_document_trigger_already_running`, user outcome
`queued_behind_owner`, marker `already_running=document_trigger`) and reports
that Run Agent Doc is already running, with the turn's start time. Any other
active turn refuses with a message that names the running turn, its busy-since
time when the record proves it, and the operator's two real choices: wait for
the turn to finish, or stop it in the pane (`Ctrl+C` for Grok Build). An
active-turn refusal never tells the operator to "restore an idle prompt".
Dialogs, drafts, and shell substates keep their blocker-specific refusals and
never consult the actor record. The editor's native `route_outcome` derivation
classifies Grok Build active-turn refusals (both wordings) as still running,
names the pane's harness, and gives the coalesced route its own "already
running" summary.

**Automated dispatch never steers (GH #319):** the plain-trigger
busy pass-through above is operator steering, so it is scoped by dispatch
origin, not by the `--plain-trigger` flag alone. Every routed dispatch carries a
typed `AuthoritativeActorDispatchOrigin`: `operator` (editor Run Agent Doc, CLI
route; the default) or `automated_background` (controller-originated recovery —
today the orphan drain, which sets it on its `ControllerEditorRouteInvocation`
and the route runtime scopes it with `DispatchOriginGuard`). When an automated
origin reaches an authoritative actor that is `busy` or `waiting_input` —
including a stale `ready` record that the live active-turn cue downgraded to
`busy` (`route_dispatch_only_ready_actor_active_turn_blocked`) — the dispatch
classifier returns `DeferAutomatedBehindLiveTurn` before the plain-trigger
pass-through is considered. Route then submits nothing, leaves tmux focus and
layout unchanged, logs `route_automated_dispatch_deferred_live_turn ...
action=retry_after_backoff`, and records a route deferral (exit `75`), so the
orphan drain retries after its durable per-document backoff. The same
automated origin also yields to a supervisor that is restarting rather than
gone: an actor that is not dispatch-eligible while its recycle is `InFlight`
defers the first attempt (`reason=supervisor_restarting`,
`#autoclearorphandrain`), so a re-`execve` never lets the drain type the next
item past the replacement idle watch's queue auto-clear. The pre-submit
pane check in the dispatch-only path is a second fence: an automated origin whose
capture classifies as an active-turn plain-trigger submit
(`SubmitPlainTrigger`) defers the same way instead of logging
`route_dispatch_only_plain_trigger_active_turn`. `route_dispatch_only_busy_active_turn_skip_wait`
now carries `origin=` and only means "skip the bounded ready-wait"; what follows
is decided by origin. Operator plain triggers keep the steering pass-through
unchanged, and an automated origin against a `ready`, `starting`, `blocked`,
`closed`, or missing actor keeps its existing handling.

**Authoritative actor dispatch:** When the durable actor store has a healthy authoritative record for the document generation, route must treat that actor pane as the dispatch target and send the bare reopen through supervisor IPC. The actor record's canonical harness id (`claude-code`, `codex`, `opencode`, `default`) is the live-pane transport authority: frontmatter/config may request a switch, and supervisor runtime may report desired/current projection, but route lookup must not rewrite the actor record from either. Until the successful switch path generation-fences and persists the new identity, all pane probes, busy cues, prompt syntax, and submit transport use the recorded harness. Harness compatibility at this boundary is checked against canonical ids rather than raw supervisor binary labels, so a live `claude` supervisor must accept an actor record stored as `claude-code` instead of failing closed on the alias. A cross-harness mismatch is a conflict only when the recorded pane still has a healthy live supervisor and a non-closed actor state; dead panes, closed actors, and unreachable supervisor records are stale authority and must fall through to fresh start/rebind instead of blocking an intentional harness switch such as Codex to Claude. Supervisor-owned command injection must use the same claimed-pane tmux submit path as real operator input instead of writing reopen bytes directly into the child PTY. The IPC payload still carries one canonical single-line submit command, but the actual delivery boundary is the centralized agent-doc tmux submit profile through the authoritative pane so `Run Agent Doc`, `Clear Session Context`, queue-dispatch, and auto-trigger share one real terminal submit method instead of distinct PTY-write semantics. Existing managed-session reroutes must not fall back to direct tmux `send-keys`; they either dispatch through the supervisor socket or fail/recover explicitly. If process argv no longer exposes the document path, a healthy supervisor PID that maps to the registered pane is still a supervisor-owned managed binding; direct pane prompt classification must not downgrade that path to focus-only no-op. The controller `actor_binding` response is typed: `bound` includes the actor record, `not_found` is an explicit absent-binding result, and `ok:true` without data is a controller protocol error rather than a routing fallback. When route does have to type into a non-authoritative fallback pane, the submit contract stays the same: one profile-selected operation, using normalized text plus a named `Enter` key in one tmux `send-keys -t <pane> <text> Enter` operation for Codex, Claude, OpenCode, and default harnesses. JetBrains editor-triggered routes must pass the plugin's durable attempt id into the `agent-doc route` process; route submit observations, route submit issues, route latency, pane snapshots, input-delivery diagnostics, and bounded Enter re-submit proof lines must include that id when present, so a live failure can be correlated from the click ledger to the binary's exact `tmux_text_enter` / `key=Enter` proof without removing tmux-router from pane/session reconciliation. When there is prompt-bearing reroute work and the authoritative actor is still `starting`, route must first wait for the current actor generation to refresh to `ready` with dispatch-ready prompt proof and then fail closed if it remains unready; no managed, dispatch-only, or direct-pane path may inject into a still-starting actor. That fail-closed diagnostic must say to wait and rerun `agent-doc <FILE>`, name `agent-doc start <FILE>` as the stuck-owner recovery, and persist the last observed pane id, generation, actor state, supervisor health/runtime state, prompt-ready status, elapsed wait, and lifecycle transition. A `busy` actor may still accept one supervisor-owned queued reopen for managed reroutes, but dispatch-only reroutes must first observe the current generation return to `ready`; otherwise they fail closed instead of using a direct pane submit during bootstrap or an active turn. Direct pane evidence repairs a stale busy projection (`#snrun`): when a dispatch-only reroute finds the authoritative actor projected `busy` but the live pane proves a dispatch-ready prompt in the current generation, the busy/lease projection is stale — the actor is not actually mid-turn — so route promotes it to `ready` and dispatches via direct pane submit instead of queuing the prompt into `agent:run`. A `busy` projection without that proven ready prompt is left untouched and still fails closed (queues), consistent with the direct-evidence rule that idle direct evidence repairs stale busy while busy direct evidence stays fail-closed. `waiting_input`, `blocked`, and `closed` remain hard stop states for duplicate reopen injection. A plain dispatch-only reopen with no prompt-bearing work (an editor `Run Agent Doc` reopen) against a `busy` actor classifies as focus-only, but it must fail closed with the busy-not-ready diagnostic after focusing the pane instead of returning focus-only success — otherwise the editor caller reports a routed run even though nothing was submitted, and the operator sees no feedback after the full ready-wait timeout (`#jb-run-agent-doc-command-route-miss`). The narrow exception is an already-startable inactive `agent:run` head (marker-side `go`/`start`, a start fence, or legacy `auto`): route sets `queue_active: true`, syncs the snapshot, logs `route_dispatch_only_busy_existing_queue_deferred`, and strips legacy `auto` from the touched tag. Unattended continuation after closeout still requires explicit `go`; `queue_active: true` alone is not enough. Plain inactive queues without an explicit start/go trigger stay inert. A second deferral case (`#jb-busy-reopen-auto-drain-when-idle`) covers a document whose queue is **already actively looping**: when there is no inactive head to activate but `queue_continuation::detect` reports a live go-mode continuation (the running `agent:run` loop is still draining this document), a bare dispatch-only reopen must report **deferred success** (logging `route_dispatch_only_busy_active_auto_loop_deferred`) rather than the busy-not-ready refusal — the operator's `Run Agent Doc` against a self-driving loop catches a brief inter-iteration gap and would otherwise see an error for a session that is in fact making progress; the active loop continues the document, so there is nothing to inject. This deferral only fires on a proven active continuation; a busy actor with a drained/inactive queue still fails closed with the busy refusal. The fail-closed shape logs `route_dispatch_only_authoritative_actor_busy_focus_only_not_dispatched` and carries the same `the authoritative actor is busy did not return to a dispatch-ready prompt` message the editor classifies as a "session still running" notification, surfaced immediately rather than after silent retries (a still-booting `starting` pane stays the only silently-retried shape). The busy ready-wait itself is gated on the live pane (`#jb-run-agent-doc-busy-active-turn-stall`): when a bare dispatch-only reopen with no prompt/queue fallback targets an actor whose pane proves a genuine active turn (a working spinner or `esc to interrupt` busy-proof line), route skips the bounded ready-wait entirely and refuses immediately, logging `route_dispatch_only_busy_active_turn_skip_wait`, because a multi-minute turn cannot reach a dispatch-ready prompt inside that budget and waiting only produces a silent stall before the inevitable refusal. The refusal is then worded as a busy active turn (naming the cue) instead of the misleading cold-start "after waiting Ns" phrasing. A `busy` projection *without* a live active-turn cue (transient or stale) still serves the bounded ready-wait so a turn about to finish is still picked up. After any IPC or auto-trigger dispatch marks the actor `busy`, the next visible idle harness prompt for that same child must drive the supervisor actor state back to `ready`; this ready transition cannot be limited to the first prompt observed after process spawn. In that state, route may refresh the transactional controller registry to match the actor pane, but it must not re-elect ownership from live-owner heuristics, same-file associated panes, or opportunistic registry rebinds.

**Explicit route admission uses the live editor cut (`#explicitrouteadmission`):** the harness `UserPromptSubmit` invocation produced by an explicit `Run Agent Doc` / `agent-doc route` submission is the event that may admit the new turn when the document has live editor authority, even when an abandoned stale cycle left snapshot/HEAD lineage unable to infer pending steering. Preflight has already resolved the controller-owned CRDT cut before it feeds that event into the shared `TurnAdmission` transition. This is one transition in the existing document actor and turn-admission graph, not a second receipt store, polling loop, or document model: the editor buffer remains the text authority, while Git and snapshots remain later closeout/audit inputs. Admission never changes, restores, commits, or re-baselines document bytes; detached-editor, direct CLI, probe, and background admission without the typed hook event follow the ordinary fail-closed `TurnAdmission::RequireCleanCloseout` path.

**Foreground editor-route layout boundary:** `Run Agent Doc` carries the
editor's complete `--col` / `--focus` projection. Before publication, the
controller canonicalizes editor-relative paths. If focus is absent from the
columns, it may materialize focus only into one unique explicit empty-column
placeholder. The controller then publishes exact-visible desired state. Before
dispatch it waits for either tmux convergence or a generation-fenced
`route_focus_ready_structure_pending` receipt that proves the current actor
pane was promoted/focused in the accepted target window; structural reconcile
continues asynchronously after that receipt. A missing layout, zero or
multiple candidate empty slots, or a routed document outside the converged
columns fails closed before desired-state publication or dispatch. Every
foreground `Run Agent Doc` publication is a fresh intent generation, even when
its canonical columns and focus equal the retained desired value. This resets
the observation/effect receipt for that intent so a prior terminal
`operator_owned` projection cannot wedge repeated Run actions; automatic editor
surface observations still coalesce identical values.

**Editor commands name the propagated surface (`surface_layout_reference_v1`):**
`Run Agent Doc` and `Sync Tmux Layout` do not build `--col` arguments from a
click-time read of the editor split; that snapshot was a second source of truth
beside the editor surface Source (`specs/13-state-backbone.md`, "State
Propagation, Not Effect Inference"). The editor first publishes its current
surface through `editor_surface_observe`, exactly like an automatic
observation. Every observe reply carries `capabilities`, and a controller that
lists `surface_layout_reference_v1` resolves a command payload's
`surface_reference = { surface_id, min_sequence }` against its retained surface
Source for the payload's `client_id` (pure derivation in
`agent_doc_editor_surface::surface_layout_reference`):

- `editor_route`: a split of two or more columns becomes `exact` `--col`
  arguments in the surface's column order, labelled with the surface's own
  `column_order`; one column or an unknown split becomes `ensure` with one
  column per visible document and order `unknown`; `--focus` is the surface's
  focused document. These replace `layout_args`, `column_order`, and
  `layout_mode`, and the route then proceeds exactly as below. The surface
  carries only columns that hold a session document, so a split showing no
  markdown document is not a column here and never becomes an empty-column
  placeholder: `[a.md | non-markdown]` derives `ensure` for `a.md`, where the
  `--col` snapshot sent `exact` with an empty placeholder. The automatic
  surface path already derives tmux from that same one-column state.
  `controller_editor_route_surface_reference_resolved` logs the client,
  surface, generation, sequence, mode, and order.
- `sync_tmux_layout`: the payload carries no `columns`, `column_order`, or
  `focus`. The controller takes the surface's columns in the automatic
  `SurfaceIntent::Sync` shape (one comma-joined entry per column), its
  `column_order`, and its focus. When a column contains multiple session-document
  tabs, its focused member is the tmux pane representative even when it is not
  first in that comma-joined entry. This selection preserves the connected
  frontend's authoritative column grouping and left-to-right order; retained
  backend state cannot reorder or reconstruct that vector (GH #343). An unknown split (`columns=[]`)
  is refused as
  `surface_reference_unknown_layout`, and a foreground sync whose focus is in no
  column as `surface_reference_stale_focus`, with the sentences the editor
  used when it made these decisions itself.
  A foreground manual sync (`caller_kind` `manual` or `projection`, and not
  `no_autostart`) of that unknown split, for a focused document with no started
  agent session, does not emit `surface_reference_unknown_layout` (GH #382). A
  started session is an actor record that is not `Closed` and has a pane id.
  The command publishes one unknown-order column containing only that document
  so the existing manual create-and-route boundary can start the session. When
  the command's installation already has a measured forward
  (`jetbrains-rd@<installation>`) that shows the document, those columns replace
  the one-column bootstrap and are published as editor order. The controller
  awaits that forward for at most five seconds only when the command names
  `layout_authority=frontend_measured`; an absent authority does not wait. A
  retained desired snapshot is republished unchanged, including the refusal
  when the focus is absent from it. A started session, a background or
  `no_autostart` sync, an empty focus, and any payload whose columns are not
  empty or that one focus document keep the unknown-layout refusal. The
  plugin's `--col` snapshot fallback makes the same one-document submit only
  for Remote Dev flat evidence; a local unreadable split still refuses before
  publication (GH #154). Flat visible, selected, or open lists are never
  reconstructed into columns.
  `controller_sync_surface_reference_resolved` logs the resolution.

A reference resolves only to a live endpoint whose retained sequence is at
least `min_sequence`; a newer observation from the same client is newer state
and is used as is. A missing client, an unknown or retired endpoint, or an
older Source fails closed (`surface_reference_missing_client|unavailable|
retired|stale`, `controller_surface_reference_refused`) and leaves the retained
layout untouched. A sync payload without `columns` and without a reference
still fails to parse, so a controller that predates the capability cannot
publish an empty layout; the editor sends the reference only after the observe
reply advertised the capability, and otherwise keeps the explicit `--col`
publication (logged with its reason). `agent-doc sync --col ...` and
`agent-doc route` from a terminal are unchanged explicit `editor` publications.

**Route layout mode (GH #111):** the route payload's `layout_mode` says what
its `--col` arguments assert. `exact` is a positive observation of the whole
visible layout and replaces the retained desired layout, including narrowing
it. `ensure` asks only that each named document has a column: the controller
starts from the retained desired columns (the pane layout graph's current
desired value, the same source the `#focusstashescalate` retained-layout
fallback republishes) and keeps them in order. A route whose documents are all
covered is focus-only and never narrows the structural layout. A route column
none of whose documents is covered takes the place of the retained focus
column, then of the rightmost retained column no other route column covers; it
is appended only when the route names more uncovered columns than there are
retained columns left to replace (GH #120). An `ensure` route therefore never
publishes more columns than `max(retained, route)`: appending made its output
its own next input, so every tab switch published `observed_panes + 1` and the
window climbed until a plugin publication collapsed it. When
the field is absent (editors that predate it), two or more columns infer
`exact` and a single column infers `ensure`; an unknown value fails closed
before publication. The JetBrains plugin's `--col` fallback sends `exact` only for a detected
multi-column layout and `ensure` for its undetected single-file fallback; a
surface reference derives the same modes in the controller.
**Zero-column route (GH #373):** a non-`exact` route whose `--col` arguments
name no document (none at all, or only empty placeholders with no `--focus`)
observed no visible layout; the JetBrains `--col` fallback on a Remote Dev
backend sends that shape when it reads no selected editor
(`focused=[<none>]`, flat remote-client evidence). The route itself still
positively names its document, so the controller treats it as the undetected
single-file fallback for that document: one `ensure` column holding the routed
document, focused, logged as `controller_editor_route_layout_undetected
editor_layout_args=N editor_focus=... action=ensure_routed_document`. An
editor `--focus` naming another document is dropped. The route then takes the
same `ensure` merge, GH #120 bound, and unknown-geometry rules below as any
single-file route: focus-only dispatch into an existing live pane, otherwise
the frontend-readiness refusal with its remedy. It never fails with the bare
`editor route requires the exact visible layout before dispatch`, which stays
the refusal of an `exact` route that carries no column.

**Frontend-measured zero-column route (GH #376):** on a modular Remote Dev
backend whose layout the JetBrains Client measures (GH #320 option B), the
backend's own surface defers (`surface_capture_deferred
reason=frontend_measured_layout_authority`), so Run Agent Doc's `--col`
fallback names no document. The measured columns are a separate observation
on the same installation's `jetbrains-rd@<installation>` forward, and may land
after the route (the report measured `columns=2` about one second after the
route had failed). Before the GH #373 fallback, a route whose `--col`
arguments name no document is answered from that measurement: the newest
live forward of the route client's installation whose split is known, ordered
`editor`, and shows the routed document gives the route's columns, order, and
mode exactly as a surface reference does (`controller_editor_route_measured_layout_resolved
client=... surface=... sequence=N waited_ms=N layout_mode=... column_order=editor`).
A forward that does not show the routed document predates the route and is
not used; another installation's forward never answers. When none is retained
and the route names `layout_authority = "frontend_measured"` (the plugin sends
it while `RemoteClientLayoutAuthority` is active), the controller awaits that
forward (`controller_editor_route_measured_layout_awaiting`), woken by the
accepted observation itself and bounded by the route's own `--wait-for-ready`
budget, which GH #110 already spends on layout first. It does not wait when the
routed document already has a live pane
(`controller_editor_route_measured_layout_not_awaited
reason=routed_document_has_live_pane`): the GH #347 focus-only path answers
that route, and the forward orders the layout through its own `Sync`. A route
that gets no measurement within its budget logs
`controller_editor_route_measured_layout_unavailable action=undetected_fallback`
and takes the GH #373 path unchanged. No layout is guessed, and an editor
without the field never waits. The forward that answers the route also
publishes its own surface `Sync` (`publisher=editor_surface`, focus
preserved), so the two would otherwise race for the desired layout: a route
woken first published its fresh intent and was then superseded by that
older-information `Sync` as a newer generation, losing the route's focus and
publisher. A measured endpoint is therefore not consumed until the accepted
observation's own handler has run its consequence: a lookup, with or without
the await, that sees one pending waits for it to settle within the same
budget. The surface `Sync` always lands first and the route's fresh intent is
the newer generation (`publisher=route`, focus on the routed document),
whatever the thread scheduling.
`controller_editor_route_layout_mode` logs the mode, whether it was explicit,
the merge (`exact`, `seeded`, `focus_only`, `replaced:N`, `added:N+replaced:M`,
`dropped:N+replaced:M`) and the route, retained
and published column counts. Every `tmux_layout_effect_state` line carries
`publisher=` (`route`, `plugin_publication`, `escalation`, `editor_surface`,
`command`), `plane_version=`, `columns=`, `retained_columns=` and
`observed_panes=`; a generation that applies fewer columns than the retained
layout it replaced also logs `tmux_layout_effect_state_narrowed`.

**Fresh-controller `ensure` basis (GH #153):** after a controller restart or
handoff, the layout graph may be empty while several supervisor-owned panes are
still live. Before a one-column `ensure` route may seed from itself, the
controller surveys the real `agent-doc` tmux window. Session resolution keeps
an explicit `tmux_session` pin authoritative, then uses a retained layout-effect
pane, and finally uses the live pane IDs from non-closed registered supervisor
actors. The survey accepts only positive, in-project document observations and
preserves their physical pane order; remembered layout columns remain
non-authoritative. Every eligible probe logs
`controller_editor_route_merge_basis`: success is
`source=live_tmux_observation reason=positive_observation` with
`session_source=<tmux_session_pin|layout_effect_pane|registered_supervisor_pane>`
and `columns=N`; fall-through is `source=none` with the explicit survey
`reason=` and `session_source=`. Thus a missing pin or failed probe is
diagnosable, while two registered live panes cannot be replaced by a fresh
one-column seed.

**Fresh-controller focus-escalation basis (GH #166):** a focus-only editor tab
switch carries no columns. When the retained layout graph is empty after a
controller restart or handoff, the focus escalation therefore uses the same
positive live-tmux document survey as a fresh-controller `ensure` route. The
live columns are a merge basis only: if they already contain the selected
document they are republished unchanged, otherwise the selected document
replaces one live column under the GH #106/GH #120 no-growth rule. A missing,
empty, failed, or out-of-project observation still fails closed with
`cause=no_editor_columns`. Every eligible probe logs
`controller_editor_surface_focus_merge_basis`, including its `source=`,
`reason=`, `session_source=`, and successful `columns=N` evidence.

**Layout publisher arbitration (`layoutpublisherarbiter`, GH #120 asks 2-3):**
the route publisher and `plugin_publication` both publish the one retained
desired layout. They were applied last-writer-wins with the loser unlogged, so
which of two disagreeing layouts tmux showed was a function of thread timing
and the window swung between them (the 1 → 3 → 1 class). Every publication is
now arbitrated, under the layout graph's publication lock, against the
generation it would replace (`arbitrate_pane_layout_publication`, a pure
function of publisher, route mode and plane order):

1. *Order is the editor state plane's, not arrival.* Each generation carries a
   `plane_basis`: a plugin publication's is its own plane version; a route's is
   the newest `agent-doc/pane-layout/desired/v1` frame on the plane when the
   route published. Before merging, a route waits (bounded by 500 ms and its
   `--wait-for-ready` budget; `controller_editor_route_plane_catch_up_timed_out`
   on expiry) until the layout graph has seen that frame, so it merges over
   every frame ordered before it. A plugin publication whose plane version is
   above the route's basis is a newer operator observation of the visible split
   and wins (`newer_plane_version`); one at or below it was already on the
   plane when the route published, so the route is the newer intent and the
   frame is refused (`plane_version_predates_route`) and its columns are not
   left in the durable layout memory.
2. *The visible split owns the column count; an `ensure` route does not.* Each
   generation names a `structure_owner`: a plugin publication and an `exact`
   route own the structure they publish; an `ensure` route and a focus
   escalation that keep the count inherit it. An `ensure` route over a
   plugin-owned structure may move focus and put its document in a column
   (`ensure_route_focus_column`), but route columns it cannot place are
   dropped, never appended (merge `dropped:N+replaced:M`,
   `ensure_route_cannot_widen_plugin_split`). The routed document's column is
   placed first, so it is never the one dropped.
3. *An `exact` route is a detected split* — explicit, newer operator intent —
   and replaces a plugin publication it disagrees with (`exact_route_intent`).

Every displaced or refused publication is logged as
`pane_layout_publication_superseded winner=<publisher> loser=<publisher>
reason=<reason>` with both generations, plane bases, column counts and column
sets. A displacement is a column-set change between the two publishers; a focus
move inside the same columns, or a publisher replacing its own generation, is
not one. A route lease's deferred plugin publication is arbitrated and logged
when the lease releases. The width can therefore change only through a newer
plugin publication or an `exact` route, each attributable from one log line.

**Single main-window layout owner (`#crossrootcolumnflip`):** the arbitration
above orders publications *within one controller*. A superproject and a nested
project root with its own `.agent-doc/` each run a project controller, and a
superproject IDE that shows a superproject document beside a submodule
document puts both panes in ONE tmux `agent-doc` window. Each controller's
layout graph is its own arbiter with its own generation counter, so two
controllers projecting into that window resolved as "whichever projects last
wins" (observed 2026-10-09 after an IDE restart: the haiven-dev `editor_route`
published gen 21 `[agent-doc-bugs, contracts]` while the agent-loop
controller's editor-surface churn published gens 32-36 ending
`[agent-doc-bugs, api.md]`, and a column could flip between documents). The
shared window therefore has exactly one layout publisher:
`agent_doc_controller::layout_owner::main_window_layout_owner` names the
controller of the **outermost project root that strictly encloses the
publishing controller's root and contains one of the layout's column
documents**. A controller `editor_route` whose layout names such a document
must not publish that layout itself; it re-addresses it to the owner with the
`editor_route_layout` controller RPC (payload: the canonicalized,
focus-retargeted invocation, the raw `layout_mode`, the routed document, and
the remaining `--wait-for-ready` budget). The owner runs the normal route
publication on its own arbiter (plane catch-up, `exact`/`ensure` merge,
`PaneLayoutClaim::route`, and the GH #110 convergence gates), so the route is
ordered against the owner's editor-surface and plugin publications in one
generation sequence and the later editor observation wins. The delegating
controller logs `controller_editor_route_layout_delegated` (owner root,
columns, focus, reason, observations), mints no `pane_layout_desired_published`
generation, and still runs the route's dispatch, which keeps the
`#routelaterescue` boundary below (no raw stash rescue under a
controller-owned layout). An owner refusal comes back
typed (never as a transport error) and is terminal for the route
(`controller_editor_route_layout_delegation_refused`). The client never
launches the owner: when no owning controller is reachable nothing competes
for the window, so the route publishes locally as before and logs
`controller_editor_route_layout_delegation_failed ... fallback=local_publish`.

**One window, one driver, in the editor's order (`#stalecontrollerhotupdate`):**
delegation orders only layouts that NAME an enclosing root's document. A nested
controller whose layout names only its own documents still projects locally,
and the editor sends its next cross-root frame only to the enclosing
controller, so nothing superseded the nested controller's generation: observed
2026-10-15, the operator switched the editor 2 -> 1 -> 2 panes, haiven-dev's
generation 4 (`[sdk.md, sdk.md]`, a JetBrains split showing one file twice)
re-applied itself 292 times over 33 minutes, stashing agent-loop's pane on every
attempt and collapsing the window back to 1 pane after each "Sync Tmux Panes";
an IDE restart did not help because the stale generation lived in the
controller. The invariants:

- A desired layout names each document at most once
  (`collapse_duplicate_layout_documents`; the first occurrence keeps its
  column; `pane_layout_publication_duplicate_columns_collapsed`).
- One desired generation spends at most `TMUX_EFFECT_RETRY_ATTEMPT_LIMIT` (12)
  tmux effect attempts. The count, the retirement and the window-claim stamp
  live in the layout graph's `TmuxEffectAttemptLedger`, not on the worker
  thread, so a restarted worker never re-applies a retired generation. A
  retirement writes a terminal `Refused` receipt and one
  `tmux_layout_effect_state_retired reason=retry_budget_exhausted|yielded_to_newer_window_claim|editor_surface_forgotten`
  line.
- Every controller that projects into a window stamps it with a
  `WindowLayoutClaim` (tmux window option `@agent_doc_layout_claim`: root,
  generation, publication stamp, editor order). Before each attempt a
  controller whose generation is older than another root's claim yields
  (`window_claim_requires_yield`). "Older" is the editor's own frame order when
  both generations came from the same editor client: the JetBrains plugin
  publishes every frame from one process-wide client with one monotonic
  `(generation, sequence)` counter, whichever controller it targets, so that
  order is independent of which controller got CPU time first. Without it, the
  stamp minted when the generation was PUBLISHED decides (never the first
  projection attempt: a loaded machine could run an older frame's first
  attempt after a newer frame was already projected elsewhere, which is the
  reported "auto syncs back to 1 pane").
- The editor forgets the previous root before publishing to a new one
  (`editor_surface_forget`). A controller told to forget a client retires the
  retained generation that client's frame published, in every navigation lane.
  An identical later frame from that editor mints a fresh generation instead of
  coalescing into the retired one; a budget-exhausted generation does not
  re-arm on an identical frame, which would rebuild the unbounded loop.
- A forget names one `(client, surface)` endpoint (`#focusnosnapshotrestart`).
  The ledger records which editor surface published a generation
  (`note_published_from_surface`), and a surface-scoped forget retires it only
  when it names that surface; a whole-client forget retires it only at or after
  the publishing connection generation (`editor_forget_retires_publication`).
  A generation with no recorded surface keeps the client-wide rule. Observed
  2026-11-05 16:52:12: a restarted IDE published its restored
  `[agent-doc-bugs, sdk-dev]` layout from its `root` surface and, in the same
  delivery, forgot a stale sibling frame `frame-598fb057` of the same client;
  that sibling forget retired the generation the editor was showing.
- A pane whose live owner document belongs to a root that is neither the
  controller's own nor nested beneath it (`pane_owner_is_foreign`) is protected
  from that controller's stash and ignored by its convergence check ONLY while
  another root holds the window claim (`window_layout_driven_by_other_root`,
  `layout_foreign_pane_protected`). When the controller holds the claim, the
  editor's newest frame is its own and the foreign pane is an ordinary extra:
  going from 2 panes to 1 onto a nested-root document must still drop it.
- The claim is stamped on the window the effect and the drift survey drive
  (`#nestedclaimwindow`). An unpinned project (no `tmux_session` in its
  `config.toml`, the usual nested root) resolves that window from its own
  layout-effect or registered supervisor panes, as its survey does
  (`pane_layout_claim_window_id_for_lane`); a navigation lane uses its own
  session only. Observed 2026-10-28: the editor's left split went
  `agent-doc-bugs.md` -> `game-sessions.md` -> `agent-doc-bugs.md` beside
  `sdk-demo.md`. haiven-dev published `[game-sessions.md, sdk-demo.md]` but
  resolved no claim window from its missing pin, so agent-loop's older claim
  stayed on the window; haiven-dev's own sync then protected agent-loop's
  `agent-doc-bugs.md` pane, left three panes in a two-column window, and its
  survey dropped that pane as a foreign extra and logged `synced`.
- A layout pass that leaves a protected foreign pane in a single-row window
  rebalances that row evenly when any pane is narrower than half its even
  share (`#protectedextrasliver`,
  `layout_protected_extra_rebalanced`). tmux-router equalizes two columns by
  resizing the first wanted pane to 50%, which with a third pane in the row
  took every cell from the last column (`[%6 117 | %16 120 | %3 1]`).
  Stacked columns are never flattened.

The reference model is `sim_world::stale_controller_shared_window_model`: both
round trips settle on the editor's newest frame under every seeded delivery
interleaving, and each relaxed policy (no editor order, an unconditional
foreign-pane guard, the pre-fix code) reproduces its own failure.
Delegation is decided per publication and terminates on the owner (no column
root encloses it). A layout of only the controller's own or nested roots (the
superproject showing submodule columns), a sibling root, and a document whose
root cannot be resolved never delegate. Covered by the
`cross_root_main_window_layout_model` SimWorld reference model (every seeded
projection schedule converges to the newest publication with only the owner
writing the window; per-controller routing reproduces the flip) and the
`cross_root_editor_route_*` controller tests.

*A plugin win never licenses backend reconstruction (GH #126, GH #343).* A passive
Remote Dev / Coder backend tab switch publishes focus/liveness only: it has no
columns, cannot supersede the retained structural route, and cannot cause tmux
to stash a pane. Only a newer complete positive frontend vector may supersede
the route by `newer_plane_version`; if that exact vector omits the routed
document, tmux may then stash its pane. A later explicit focus of that document —
Sync Tmux Layout or a tab switch back — refused
`actor_pane_not_visible`/`outside_agent_doc_window` escalates, and the
escalation republishes cached frontend columns unchanged only when they already
contain the document. Otherwise it defers with
`cause=focus_requires_frontend_layout` until a positive frontend snapshot
names the new membership. Tmux observation is a receipt and never supplies a
replacement slot for focus escalation or explicit routing (GH #322; see
`07-session-tmux-commands.md`). A foreground `Run Agent Doc` `ensure` request
with unknown Remote Dev geometry may use a positive live-tmux observation only
to prove that its target document already has a pane, in which case dispatch is
focus-only. Equal observed and requested widths do not prove editor membership
or left-to-right assignment, so a one-for-one or complete-width replacement is
still refused rather than filling tmux slots from an unordered visible set.
Manual `Sync Tmux Layout` likewise refuses unknown geometry with `surface_reference_unknown_layout`
and names `flat_evidence_has_no_column_geometry` for Remote Dev flat evidence,
except the GH #382 session start above: a document with no started agent
session is one unknown-order column (or the installation's measured columns
when they show it), not a reconstruction of the flat selection list.
That flat evidence is the causal boundary from GH #360: the backend knew only an
unordered selected-file set while the missing frontend module was the sole
source of editor column membership and order. Combining the set with live tmux
width would guess both membership and left-to-right assignment, which is why the
route must not enter a structural fallback. After the bounded frontend startup
grace, the condition is reported as `readiness=blocked` with
`readiness_reason=frontend_authority_absent_or_generation_mismatched`; structure
stays unchanged and the backend fallback remains focus-only for an already-live
document. Recovery requires the same modular ZIP generation on both peers,
verification that both report that exact plugin version, and both processes
restarted. Retrying before that readiness invariant holds cannot create the
missing authority.

An explicit foreground `sync_tmux_layout` whose flat evidence would leave the
focused document out of the retained columns, or would leave no authoritative
snapshot, waits up to 5 seconds for an already-published editor-ordered surface
that contains the focus and adopts that vector unchanged (GH #383). It does not
reconstruct columns from the flat visible set or from live tmux widths. If no
such surface is published, the deferral names exactly one of
`frontend_authority_absent`, `frontend_generation_mismatched`, or
`frontend_connected_without_accepted_publication`. The install-and-restart
remedy applies only to an absent frontend and to a retired measured generation
that was not accepted; a connected frontend that has not published reports
`recovery=retry_after_published_layout`. Editor-route refusals keep the
combined `frontend_authority_absent_or_generation_mismatched` readiness token.
Restarting only the Remote Dev backend does not replace a frontend module that
the still-running JetBrains Client/Gateway process already loaded. That client
process must first have the matching plugin installed and must itself restart
before its frontend generation can establish structural authority.
When passive focus escalation cannot use a positive frontend snapshot, its
receipt is `focus_deferred:<cause>` and is terminal for that observation: it is
not retained as a failed effect, and the plugin must not translate it into a
forced Sync Tmux Layout. A successful handoff likewise reports
`focus_escalated_to_structural_layout` rather than the original
`actor_pane_not_visible` refusal. Only a true handoff publication failure keeps
the original actionable refusal (GH #357).
If no frontend publisher connects, the backend and route failure identify it as
unavailable and give the working local/custom-install remedy: install the same
modular plugin ZIP in JetBrains Client/Gateway and the Remote Dev backend,
verify both sides report that exact plugin version, restart both, then retry.

**Cross-document child-route boundary:** A route with no layout columns that is
invoked from explicit live tmux process context inside a pane owned by another
document is background work, not a new editor-surface intent. It may reuse and
dispatch to the target document's already-proven actor or registry pane, but it
must preserve the caller's visible layout and focus: no stash rescue, pane
selection, opportunistic lazy claim, or cold start is allowed. If no existing
target can be proven, the child route fails closed. Ambient tmux active-pane
state is not enough to select this policy, because IDE/plugin routes do not
carry pane-local process identity. This keeps an automatic cross-document
closeout/queue continuation from additively rejoining a hidden target after a
two-pane editor projection has already converged.

**Controller-owned layout boundary (`#routelaterescue`):** A controller
`editor_route` projects and observes the route's layout BEFORE it runs the
route's dispatch. From that point the layout plane is the only tmux topology
writer for the route. If the routed document's pane is back in a stash window
when the route reaches dispatch (after its ready wait), a NEWER explicit layout
publication stashed it. A passive editor-surface publication is not allowed to
create that interval: for a same-root route the local lease spans dispatch, and
for a `#crossrootcolumnflip` route the delegated lease remains in the enclosing
main-window owner until the nested controller reports that dispatch settled.
The owner defers passive focus/layout churn during that lease, projects the
newest deferred publication on release, and lazily expires an abandoned remote
lease after the bounded route deadline plus transport grace. This ordering is
part of the cross-root RPC contract: convergence alone is not permission to
drop the owner's lease, because the child has not sent input yet. Route must
still dispatch in place and log
`route_stash_rescue_skipped ... reason=controller_layout_owns_topology` when an
explicit superseding layout legitimately moved the pane;
it must never raw-`join-pane` the pane back, because that adds a column no
publisher requested, no `tmux_layout_effect_state` records, and no projection
ever reconciles (observed 2026-10-09: a converged two-pane window grew a
silent third column). Standalone CLI routes keep the legacy stash rescue.

**Controller-owned focus boundary (`#focussynccurrent`):** The same boundary
covers focus. Every route focus effect goes through
`route_focus::focus_route_pane`. Under a controller-owned layout the route
never selects a pane (no `select-window`, no `select-pane`): the layout
projection applied the route's focus at convergence, and any later focus belongs
to the newest editor selection, which only the generation-sequenced layout plane
knows. The route logs `route_focus_skipped ... reason=controller_layout_owns_focus`
instead. A route that preserves the caller's surface (background recovery,
cross-document child route) is focus-neutral too; only standalone CLI routes
focus their pane. Observed 2026-10-11: an rpg.md route converged, the editor
switched to sdk.md (newer generation parked the rpg pane in stash), and the rpg
route's direct-pane submit then ran `select_pane` on the stashed pane, switching
the tmux client into `stash` while the editor showed sdk.md.

Claude artifact and IDE-context UI must be distinguished by stable shape rather than session-owned text. A bare `⧉ <label>` attachment line and a leading `[⧉ ...]` chip inside Claude Code's `❯` composer are chrome; labels and paths are arbitrary. Composer projection removes the inline chip before deciding whether the remaining body is empty, a faint placeholder, or real operator text. It accepts both ASCII whitespace and Claude's U+00A0 after `❯`, while preserving any text after the chip as a protected draft. The active artifact picker is blocked only when `Enter to open` and a `claude.ai/code/artifact/...` URL are both visible.

**Owned ready/busy conflict:** When a managed owned pane reaches an internally ready state (`actor=ready`, supervisor runtime actor ready, controller lease ready) but the pane probe still reports `alive-busy` / `prompt_ready=false` from a recoverable stale queued-draft cue, route-owned completion and supervisor idle-queue dispatch must treat that as a bounded ready/busy conflict rather than an unbounded keep-alive. After the same four-poll debounce used by stale-busy idle repair, they emit `owned_pane_ready_busy_conflict` and continue route-owned reap/liveness or queue dispatch as appropriate. Active turn cues, permission prompts, hook-review prompts, shell-search prompts, help screens, and clean-exit prompts remain hard blockers. `agent-doc session status` prints this conflict with a bounded reconcile/clear hint so the operator does not have to infer it from raw ready/busy fields.

**Uncommitted queue head dispatch guard (`#qdispatchloss`):** Route selects an inactive `agent:run` head from the live on-disk document (`std::fs::read_to_string`), but the JetBrains/VS Code plugin may have synced an *uncommitted* operator queue edit to disk before it reaches a git-committed snapshot. Route must never consume/dispatch a head that is not backed by the committed snapshot — doing so moves a possibly half-typed line into the agent prompt and then loses it (the consume never lands in a committed snapshot, so the item disappears and the turn stalls uncommitted). Before surfacing an inactive head for activation/dispatch, `inactive_route_queue_head_in_content` compares the candidate head text against the queue prompt/completed entries in `snapshot::load` (the committed-state proxy): a head absent from a present committed queue — or any head when the committed snapshot has no queue component at all — is treated as "still being edited" and the read fails closed (returns `None`, logging `route_dispatch_uncommitted_head ... reason=head_not_in_committed_snapshot decision=defer`). The activate path therefore no-ops, the operator's edit is left intact on disk for the next cycle, and the bare reopen routes through the normal preflight path, which commits the queue edit first and then dispatches the head from the committed snapshot. This guard is conservative — a missing committed snapshot (untracked scaffold) or an unreadable/unparseable snapshot allows the head (bootstrap escape hatch; cannot prove divergence, so a legitimate drain is never stalled). It applies only to the inactive-activation path; active go-mode continuation heads flow through `queue_continuation::live_continuation_head`, which only sees heads that were committed when the queue activated, so the running auto-loop is unaffected. This is the no-crash sibling of the crash-durability item `#qdurcrash`.

**Unwatched target pane (GH #243):** A process that is not inside a tmux pane (the project controller serving `editor_route`, an IDE helper) has no session of its own, and tmux's ambient "current session" (`display-message -p '#{session_name}'`) is only the most recently used session, which can be one no client is attached to. Every ambient lookup (route `current_tmux_session`, sync `current_tmux_session_name`) goes through `agent_doc_tmux_io::ambient_current_session`: a caller inside a live pane keeps that pane's session; otherwise the ambient session is kept only when a client shows it, and a client-less ambient session yields to the session of the most recently active attached client (`#{client_activity}`), never to an agent-doc navigation lane (`@agent_doc_navigation_lane`, which belongs to one installation). With no attached client anywhere the ambient session is kept. Explicit sessions, document bindings, a live `tmux_session` pin, and per-installation lane retargeting are unchanged; only the unpinned ambient fallback is affected. Observed: after a workspace restart, route-owned panes started in client-less session `0` while the operator's only client was attached to session `1`.

**Layout not synced (GH #434):** an editor route whose layout carried no column geometry still dispatches, but never as a bare success. When the controller substituted the routed document alone (GH #373, the editor named no visible document) or deferred the structural effect and dispatched focus-only into the document's existing pane (GH #347, receipt `layout_deferred_focus_only`), a route that exits 0 appends `agent_doc_editor_surface::route_layout_not_synced_notice`: one `[route] layout-not-synced: <doc> reason=<flat_evidence_has_no_column_geometry|frontend_measurement_not_received|route_column_order_unknown> cause=<editor_observed_no_document|incomplete_frontend_layout_no_authoritative_snapshot>: ...` line, and logs `controller_editor_route_layout_not_synced` with the same reason. The reason names only the route's own evidence: `frontend_measurement_not_received` when the route declared `layout_authority=frontend_measured` (a JetBrains Client frontend is installed and connected, but the controller held no measurement for the route; the authority proves a connected frontend, not a matching build), whose notice gives the reinstall remedy only behind a build-mismatch sign (a lasting `snapshot_refused(INVALID_SCHEMA)`, a backend `snapshot refused ... status=DELIVERY_FAILED ... diagnostic=frontend_authority_absent_or_generation_mismatched` line, or a `[split-surface] frontend/backend plugin mismatch` line), never behind a bare `snapshot_refused(DELIVERY_FAILED)`, which also covers controller delivery timeouts; `flat_evidence_has_no_column_geometry` (with the Remote Dev remedy) when the route named no document and declared no frontend authority, which is the flat Remote Dev fallback; `route_column_order_unknown` when it named its documents in an unknown column order, which a one-sided Remote Dev backend and a local single-split editor both send, so that notice gives the Remote Dev remedy only conditionally. The `route_outcome` derivation reports it as `layout_not_synced_notice`; the route kind is unchanged.

A route that starts a route-owned pane, dispatches into it, or successfully hands an explicit reopen/steering prompt to its live owner reports an off-screen target rather than plain success. `agent_doc_tmux_io::unwatched_pane` is the policy owner: one bounded tmux observation classifies an unattached session, an inactive window in an attached session, or a non-active pane hidden behind a zoomed sibling; an unreadable placement fails quiet rather than inventing a warning. Route logs the applicable `*_target_not_visible` event with `file`, `pane`, `session`, typed `reason`, `window`, and `watched_sessions`, then prints a `[route] pane-not-visible:` notice. An unattached-session notice provides the socket-qualified `tmux attach-session -t <session>` command. An inactive-window or zoom notice names the window and provides an exact `select-window` / `select-pane` reveal command; it does not mutate layout itself, because the editor's newer focus snapshot remains authoritative. The controller's `editor_route` appends the notice to its exit-0 output. The delivery itself stands (`proof_scope=transport_only` is still a delivery); JetBrains raises a warning notification for the notice instead of a silent `[route] SUCCESS`, and VS Code shows the route output. This notice remains the fallback for a genuinely off-screen authoritative target; it must not be produced merely because the main-window owner dropped a cross-root route lease before the child dispatched. Observed 2026-10-13: the authoritative pane `%192` was healthy in the inactive one-row `stash` window of an attached session while the client showed another window, so the earlier session-only check silently treated it as visible.

**One live supervisor pane per document (GH #243 follow-up):** the pane that wins is the controller's authoritative actor pane: it holds the newest actor generation, the queue claims, and the route target, and the controller already refuses writes from any other pane ("pane execution authority rejected before mutation"). Before a foreground route dispatches to that pane (`dispatch_only_send_reopen`, only when the dispatch pane *is* the authoritative actor pane), it retires every other live pane whose process tree proves an `agent-doc start … <doc>` supervisor for the same document, through the same retirement as `start --force` (SIGTERM, SIGKILL after 5s, stop surviving descendants, close the pane), logging `route_duplicate_owner_retired` (or `route_duplicate_owner_left reason=…` / `route_duplicate_owner_retire_failed`). A bare harness pane, a pane without that proof, and background or cross-document routes (which stay topology-neutral) are never touched. Observed: after `start --force` from session `1`, the operator re-attached to session `0`, where the old route-owned pane `%2` stayed alive and visible but every write from it was refused, while the owner `%4`, the route target, and the queue worker ran in the now-unattached session `1`. Retiring the duplicate leaves one pane; when that winner sits in a session no client is attached to, the route's `pane-not-visible` notice names it and its attach command. The route does not move the winner into the watched session itself: tmux topology belongs to the layout plane, whose ambient session resolution prefers an attached session (above).

**Dead fallback session guard:** Route may fall back to the current tmux session or an already-alive harness fallback session, but it must not auto-start a brand-new implicit fallback session such as `"claude"` or `"codex"` just because no explicit target survived resolution. If the only remaining target is a dead implicit fallback name, route fails closed.

**Duplicate-pane guard:** When a document's registry entry is stale but there are still live panes whose process trees or supervisor PID still prove that document, route first computes the full candidate set. It only auto-picks when the winner is unambiguous: a single provable owner overall, or a single owner in the active tmux window while every other candidate is already stashed. Otherwise route fails closed with an ambiguity report and direct inspect/claim/kill commands.

**Supervisor-proven dispatch rebind (`#supervisorprovenrebind`):** A dispatch-only editor reopen may restore a missing actor/registry projection without an operator force-claim only when one live pane is the unique candidate and two independent document-scoped facts agree: the document's supervisor socket reports a PID inside that pane, and the pane process tree names the same canonical document. Session-log, registry-rebind, or process-tree evidence without the supervisor proof remains diagnostic-only. Any redundant candidate, conflicting live registration, missing proof, or dead winner keeps the existing fail-closed/manual-repair behavior. The rebind is persisted through the normal actor-backed `dispatch_bind` transaction before any prompt is submitted.

**No hidden fallback-pane guard:** Standalone route may split beside a visible authoritative anchor or create the first window when no `agent-doc` window exists. A failed split or missing safe anchor remains fail-closed; it never creates a fallback pane. Layout-owned provisioning deliberately creates a detached staging pane before returning its binding to the current layout Effect. It must not split or select the visible window: a superseded startup completing after a two-column reconcile cannot append a third pane. Staging is the requested creation mode, not recovery from a failed visible split.

**Failed fresh-start cleanup guard:** If route creates a new pane, registers it, and later fails closed because a fresh-start admission projection was not observed, cleanup must preserve that pane when it is still the live registered owner for the document. The operator should see the admission-projection failure, not a killed pane.

**Stranded-trigger resubmit on a fresh pane (`#jbtsiftnosub2`):** When a freshly-created route pane produces no reactive admission projection, route classifies the pane from a single capture before deciding. A pane that is back at a dispatch-ready prompt with an *empty* composer is a legitimate idle no-op (empty/halted queue, preflight `no_changes`) and the live idle session is kept. But a pane that is dispatch-ready while the injected trigger is *still visible unsubmitted in the composer* is the JB-created-fresh-pane "prompt added but not submitted" drift — `wait_for_agent_ready` proved a transient ready prompt and the supervisor-IPC inject typed the trigger, but the submit key never registered against the still-initializing composer. This must NOT be kept as a healthy idle no-op (which strands the operator's request forever); route resubmits the stranded draft once with a bare harness submit key (`Enter`) and re-awaits the Project Controller projection. If the resubmit finally starts a document cycle the session is kept; otherwise route records a `FreshStart` startup-miss and fails closed so the miss is visible and recoverable. The composer-pending check strips all whitespace from both the capture and the trigger so a trigger wrapped across terminal columns still matches, and it cannot false-fire because a genuinely-submitted turn clears the composer and projects the new cycle before this branch is reached. Keep `fresh_start_admission_outcome`/`pane_composer_has_pending_trigger` (`agent-doc-controller`) and the route consumer (`agent-doc-route-io` `startup.rs`/`startup_ready.rs`) aligned with this rule.

**Ghost text is not a stranded draft (`#routeghostdraft`):** Direct-pane reopen must derive both exact-trigger and foreign-draft decisions from the harness composer projection, not from trigger-shaped glyphs found in the raw capture. Claude Code can render the previous `/agent-doc <FILE>` command as a faint autosuggestion while its input buffer is empty. Grok Build likewise renders predicted next-prompt text inside its otherwise-empty composer box: terminal-native themes use faint+italic and RGB themes use an explicit light-gray foreground+italic. A bare `Enter` against either ghost is a no-op, so classifying it as a real draft creates an endless admission timeout or a false `submit_or_clear_pane_draft` blocker. ANSI ghost styling therefore projects `ReadyEmpty`: route types and submits the requested trigger normally. Grok's `Tab/→:accept suggestion` controls and context-fraction `[Dashboard]` status row are recognized idle footer chrome; a retained opt-in card above the latest complete composer does not make the empty composer busy, while unknown rows after that composer remain fail-closed. The same visible text without ghost styling is `OperatorDraft` and remains protected. Only `OperatorDraft` may be resubmitted with a bare submit key or protected as foreign operator text. This is a bounded one-shot tmux observation at the dispatch boundary; it reuses the harness projection as the policy owner rather than introducing a second long-lived readiness state.

**Every route composer check reads a styled capture (`#plaincaptureghost`):** `capture-pane -p` strips the faint/italic styling that is the only difference between a ghost suggestion and typed input, so no route check that classifies the composer or matches the trigger/draft against pane text may read a plain capture. This covers the authoritative-actor ready proofs (`#watcherbusyrestart`) and the startup, auto-start and dispatch-start checks: the fresh-start no-cycle outcome (`fresh_start_missing_admission_outcome`), the auto-start dispatch-ready re-verify, the dead-harness-shell prompt proof, the existing-draft check before send (no plain-capture fallback), the direct-pane acceptance poll, the late Enter-resubmit after an unproven dispatch start, the pass-through stranded-draft repair (`#plaincapturepassthrough`), and the Codex/OpenCode dispatch-start pane proofs. Each captures with `capture_pane_with_ansi`; composer classification reads the raw ANSI, and every trigger/draft/content comparison reads `composer_text_without_ghost_suggestions`, which ANSI-strips the capture and drops the faint/italic body of each prompt line whose body renders as ghost text while keeping its prompt glyph and composer frame. A ghost of the trigger therefore reads as an empty, ready composer: a healthy idle fresh pane is kept (not reaped as a genuine miss), an accepted submit is not reported as the trigger still in the input, and no late or pass-through Enter is sent at a suggestion. The same text at normal intensity still reads as a draft. Codex composer fixtures use a frame captured from Codex itself (`#codexghostreadyfixture`) and pin the exact projection: its status row must carry `Context N% used` to be ignorable chrome, because a footer without it becomes the prompt candidate and projects `Absent` for both a ghost and a draft, which a bare not-`ReadyEmpty` assertion cannot tell apart. A source guard in `agent-doc-route-io` (`ready_prompt_proofs_read_an_ansi_capture`) fails if production code in `authoritative_actor.rs`, `startup_ready.rs`, `dispatch_start.rs` or `direct_pane_dispatch.rs` calls the plain `agent_doc_tmux_io::capture_pane`, or if `repair_pass_through_stranded_draft` in `dispatch.rs` does. The other plain captures in `dispatch.rs` read only busy cues or take diagnostic snapshots.

**The Codex composer is not the last row (`#codexfooterrowcomposer`):** Codex paints a status row and a hint row below its composer, and a draft of several rows ends on a row with no `›`. Composer reads must not take the bottom row for the composer. `is_codex_footer_row` names the rows Codex paints, each matched across the whole row (`Context` status, default model and working-directory status, `? for shortcuts`, `⚠ N warnings · f2 to view`, `← for agents`, `tab to queue message`, `N% context left`), so a reader with only pane text still finds the composer. A draft's indented continuation rows resolve to the `›` row above them. A status line is user-configured, so no row list is complete: every guard that holds a pane and would lose a draft on a miss reads at the cursor (`protected_prompt_input_reason_at_cursor`, `running_turn_follow_up_composer_at_cursor`). That covers the direct-pane guard, route-sync steering, Clear Session Context, pane repair, and duplicate retirement.

**The Claude composer ends at its bottom rule (`#agentpanelghostdraft`):** Claude frames its composer between two rules and draws its status lines and, while subagents or shells run, an agents panel (`● main`, `◯ general-purpose …`) below the bottom rule. Once that panel has focus (`↓ to manage`), Claude marks the selected row with the same `❯` its composer uses and moves the terminal cursor onto it, so a read through the cursor used to take `❯ ◯ general-purpose …` for an operator draft and defer Run Agent Doc behind it. A composer read stops at the bottom rule whenever every row below it is chrome Claude draws there (status lines, the permission-mode footer, the `/clear to save` hint, agents-panel rows); any other row below the rule, such as a shell prompt after the harness died or a user-configured status line, leaves the whole capture in play, since only a cursor can bound a composer whose surroundings are unknown. A cursor below the bottom rule, with only that chrome between the rule and the cursor, means the composer does not have focus and keys typed now reach the panel, where `Enter` opens the selected agent. That composer is neither an operator draft nor ready: an empty one projects `Absent`, the pre-dispatch check returns `DeferComposerUnfocused` and queues the trigger in `agent:queue` exactly like a foreign draft (`source=unfocused_composer`), the supervisor's auto-trigger guard refuses with `composer_unfocused`, a running-turn follow-up is `Blocked`, and the last composer read before typing refuses. A real draft in the framed composer stays `OperatorDraft` whichever surface has focus. The supervisor's idle watch reads its own screen, which has no cursor and is rebuilt from the child's output alone, so it can keep a row the pane no longer shows; when that screen shows an occupied composer the watch re-probes the owned pane at its cursor (`NeedsLivePaneEmptyComposer`) and drains a queued head once the live pane shows an empty, focused composer and no turn runs.

**No path types onto a composer it has not read (`#managedipcdraftguard`):** Supervisor IPC inject and the plain-trigger pass-through have no acceptance poll or composer check of their own, so both run one guard immediately before typing: it submits this trigger if it is stranded in an idle composer, and otherwise refuses a draft, an agent-addressed composer, a protected-input reason such as a permission prompt, this trigger held unsubmitted behind a running turn, and a composer it could not read. Nothing is typed on a refusal, and a rerun after the operator submits or clears the draft delivers normally. A draft refuses whether the pane is idle or busy: a running turn takes the draft and the trigger as one queued message, so `DeferForeignDraft` has no busy exception. The controller's dispatch admission already refuses a visibly running turn, so the busy refusal covers a turn that starts after that check. Composer projection reports a draft over a busy cue on every harness, Grok included. A Claude draft of several rows resolves to its `❯` row across continuation and blank rows, only when the composer rule sits directly above that row, which is what tells it from an option menu. `auto_trigger_inject_command` — the restart trigger, the Codex capacity `continue` retry, and idle-queue injects that are not a context clear — runs this decision inside the function, before the dispatch projection and the busy transition ([supervisor.md](supervisor.md)). Its match is the whole draft preview, not a substring, so the word `continue` does not submit a longer operator draft. History recall and an agent-doc composer notice are refused rather than cleared with `C-u`. An empty supervisor screen is a completed read; a failed pane capture refuses. Orchestration queue-command dispatch (`src/queue_dispatch.rs`) runs that same decision before supervisor IPC inject and tmux send-keys (`#queuecommanddraftguard`); it has no child-screen read of its own, so a missing pane is an unread composer and refuses.

**Stranded native context-clear recovery (`#routeclearstranded`):** A dispatch-only reopen may find the harness's exact native context-clear command (`/clear` for Claude Code and Codex, `/new` for OpenCode) visibly parked and unsubmitted in the operator composer. That exact command is a route-safe transition, not foreign operator text: route submits it once with the harness's bare submit key, records the external clear where the harness requires context tracking, and waits for a fresh dispatch-ready prompt before injecting the agent-doc trigger. The final pre-submit fence applies the same recovery even when the earlier startup-ready probe was not required. Recovery is one-shot across both fences; if the command remains visible or readiness cannot be proven within the existing route budget, route fails closed. Any extra non-whitespace text before or after the command remains `OperatorDraft` and must never be cleared, submitted, or concatenated with the trigger.

**Claude prompt-history recall is not operator input (GH #246):** Claude Code renders a recalled shared-history entry as real composer text beneath a `History n/m` label. Route must recognize that label only when it is immediately adjacent to the cursor-scoped Claude composer, clear the recalled entry with `C-u`, verify the recall state left the composer, and then reclassify before injecting the requested trigger. It must never submit a recalled entry, including an `/agent-doc` trigger for another document, and must never offer "submit or clear" as its unblocker. A typed draft without the adjacent history label remains protected as `OperatorDraft`; an old history label elsewhere in scrollback does not authorize clearing it.

When a real foreign draft blocks route, `route_pre_dispatch_draft_observation` and the refusal include the same bounded, secret-redacted draft preview used by composer projection. This makes false-positive draft classification diagnosable without logging raw operator input or credentials.

The same proof requirement applies to an explicit send into an already-running
owner. A readable unrelated draft is not a refusal: route stashes it, delivers
the settled diff the way an empty composer does, proves that steering left the
composer, and restores the draft unsent. If that delivery is proven, route does
not start a second turn and does not record `deferred_for_operator_proof` only
because the draft was present. If the composer guard still refuses the send —
the draft cannot be read, the composer is addressed to a subagent, it is blocked
for another reason, or a Grok blocked wait would cancel on Enter —
`route_sync_steering_not_delivered` records and returns the bounded,
secret-redacted draft preview while leaving the explicit diff durable. A refusal
that only says “unsent draft” is insufficient: it asks for operator proof after
discarding the observation needed to provide it.

The starting-actor wait decision is conjunctive: route continues through `starting`, through restart-bootstrap `busy`, and through `ready` without prompt proof; only `ready` plus dispatch-ready prompt proof plus dispatch eligibility may release the route. If that wait times out, the timeout is keyed by document, pane, and actor generation so repeated editor reroutes produce one `route_authoritative_actor_starting_not_ready` diagnostic for the stuck generation and only coalesced wait telemetry until the actor reaches `ready`, `closed`, or `blocked` or a different pane/generation becomes authoritative. A route-owned `starting_actor_timeout` block is recoverable only by direct dispatch-ready prompt proof on the same pane/generation. Because the timeout record is sticky (`wait_for_authoritative_actor_ready` short-circuits once it is set), route polls the blocked actor's live pane for that proof up to the harness recovery budget before failing closed, so a healthy but slow-starting harness — for example a heavy Codex model that takes several seconds to present its idle composer after a supervisor restart — recovers within the same reroute instead of dead-ending on a single capture. A busy pane never satisfies the dispatch-ready proof (the harness busy cue short-circuits it), so the bounded poll preserves the promote-only-proven-idle invariant. That proof clears the saved timeout and promotes the actor to `ready` before any reopen is submitted.

`routed_reopen` is the FlowCore owner for these decisions. Route may keep tmux,
controller, and supervisor side effects in `route.rs`, but actor binding,
prompt-ready barrier, dispatch authorization, submit, and dispatch-proof
branches must be representable as typed FlowCore outcomes. Prompt-ready
fail-closed branches emit mirror-mode `flow_event flow=routed_reopen
stage=prompt_ready_barrier outcome=failed_closed ...` diagnostics so ops
summary can group route failures by stage instead of relying only on tactical
log strings. The route coordinator imports the pure routed-reopen delivery,
retry-budget, direct-submit outcome, dispatch-only proof policy,
dispatch-start proof, degraded-authority, and prompt-ready-barrier classifiers
from `flow::routed_reopen`; `route.rs` remains the tmux/supervisor/controller
I/O boundary.

**Auto-filed Run Agent Doc route bugs (`#3ygp`):** When route exhausts a bounded
submit or dispatch-start proof path, it must file a session-document backlog item
tagged `#jbrunautobug #agent-doc-bug`. The item records the failure class,
document, stage, pane, best-effort actor generation, editor attempt id, dispatch
proof, saved route-submit diagnostic path, and `ops.log` marker/path. The
symptom key is stable for the same document/stage/failure so repeated JetBrains
`Run Agent Doc` failures append evidence to one active backlog item instead of
creating duplicate work. The existing direct-pane submit recovery still retries
visible drafted triggers through the bounded Enter-resubmit loop before this bug
filing path runs.

**Dead-harness pre-send guard (#1vhn):** the dispatch-ready prompt proof can go
stale between the readiness check and the actual send if the harness crashes or
exits to a bare interactive shell in that window. Before typing the routed
trigger into a pane, the direct-pane send path re-verifies that a live harness
still owns the pane: it fails closed when `#{pane_current_command}` reports a
bare shell (`zsh`/`bash`/`sh`/`fish`/`dash`/`ksh`/`tcsh`/`csh`, with or without a
login `-` prefix) **and** the captured pane shows no harness dispatch-ready
prompt. Both signals are required so a harness that briefly spawns a subshell, or
a momentary `#{pane_current_command}` read while the harness composer is still
the visible prompt, does not trip a false positive. On a dead-harness pane route
refuses the send, logs `route_dispatch_into_dead_shell_blocked ...
reason=harness_exited_to_bare_shell`, and surfaces claim/restart guidance instead
of leaving `agent-doc <FILE>` as un-run text in a shell. This closes the
crash-mid-dispatch race observed when a `/model` switch / restart dropped the
harness to a shell right as "Run Agent Doc" routed the trigger.

A lone prompt glyph is not a harness prompt for this guard (`#runfrontendcrashed`).
Powerlevel10k, starship and pure render the shell prompt as `❯` (or `>`/`›`/`$`),
byte-identical to an empty Claude composer, so with a bare shell in the foreground
the guard accepts only harness-specific evidence
(`HarnessConfig::prompt_proves_harness_over_shell`): a placeholder or footer
composer line, a bare glyph framed by the composer's horizontal rule on the line
above, or the harness's idle status chrome. On 2026-10-10 the bare-glyph match let
the degraded (`supervisor_health=no_socket`) direct-pane fallback type
`/agent-doc <FILE>` into a zsh pane three times after its harness was killed.

## Multi-Session Projects (`ghmultitmux`)

GH #17: one editor may manage panes across several tmux sessions, for example a
session per topic or per project. The project opts in with an allow-list in
`.agent-doc/config.toml`:

```toml
tmux_session = "main"
tmux_sessions = ["main", "research"]
```

An empty or absent `tmux_sessions` is the single-session default. Every rule
below is then a no-op and resolution is exactly the historical order.

**Policy owner.** `agent_doc_sync::TmuxSessionPolicy` is the pure policy, built
from `tmux_sessions` of the `.agent-doc` root that governs the document set
(`sync_scope_root`). `agent_doc_sync_io::sync::tmux_session_config_for_scope`
reads the allow-list and pin from that same configuration. Its scope is the
shared root of the candidate documents or the focused document's root. A
documentless call uses the supplied project or working directory. A request
with documents never consults an unrelated caller's tmux configuration.
`document_tmux_session_binding` reads a document's
`tmux_session:` frontmatter. That binding is honored only in multi-session mode
(`TmuxSessionPolicy::effective_document_binding`).

**Selection.** `select_layout_session_with_policy` walks the shared authority
order used by route, sync, and layout:

1. `Explicit`: the `--window` / context session.
2. `FocusedActor`: the session of the focused document's live pane.
3. `DocumentBinding`: the focused document's binding, else the first bound
   column document's.
4. `CurrentAgentDoc`: the caller's session when it has an `agent-doc` window.
5. `ScopedProject`: the live `tmux_session` pin of the scope root.
6. `Fallback`: ambient auto-detect, and for route the harness fallback name.

A selected session must be in `tmux_sessions`. Ambient authorities
(`CurrentAgentDoc`, `Fallback`) outside the list are skipped. Any other
disallowed authority fails closed with `SessionNotAllowed`, whose message names
the session, the authority that chose it, and the allowed list. No resolution
falls back to a session outside the list.

**Per command.**

- *route*: `resolve_target_session` returns `Result`. A refusal aborts before
  any pane is created or reused.
- *sync*: `resolve_sync_target_session` returns `Result`. After selection,
  `drop_columns_bound_to_other_sessions` removes layout columns whose documents
  are bound to a different session (`cross_session_layout_dropped` in the sync
  log). Those documents keep their panes in their own session, so a sync never
  moves a pane across sessions.
- *start*: `start_session_target` sets the expected session. The binding comes
  first (it must be allowed). Next is the pane's own session when allowed, which
  means no relocation. Last is the allowed pin. A pane in a disallowed session
  with no allowed target fails closed. The dead-pin auto-rebind only rebinds to
  an allowed session. A relocation keeps the pane's visibility class: a
  stashed pane moves into the expected session's `stash` window, never into its
  visible `agent-doc` window (`start_relocation_placement`). `tmux ensure` reuses a live registry pane only from an
  allowed session that matches the binding, and it creates or attaches the
  binding's session before the pin.
- *claim*: the authoritative session follows the same `start_session_target`
  order. A claiming pane in a disallowed session is refused before any file
  mutation, and `--force` does not widen the list.
- *resync*: an unbound pane in any allowed session is correctly placed. A bound
  pane belongs to its binding.
- *controller layout survey*: in multi-session projects the drift survey
  observes the session its layout panes live in before the pin.
- *session set*: refuses a name outside the list and only moves the default pin.
  It never migrates windows out of, or closes, another allowed session.
- *terminal*: an explicit `--session`, the binding, the registry scan, and the
  created default name must all be allowed.

**Navigation lanes** (`#ideriderindependentnav`, `editor_navigation =
"per_installation"`). An installation lane session `<allowed>-<installation>`
derived from an allowed session is itself allowed
(`TmuxSessionPolicy::with_navigation_lanes`), so lanes need no `tmux_sessions`
entry; a document bound to the pin is not "bound to another session" when the
target is one of the pin's lanes. The editor tmux focus-state query, the
pane-layout drift survey, and the target-window fallback derive the session per
lane: the shared lane reads the pin itself, an installation lane reads
`<pin>-<installation>`. A sync for one lane drops every document whose live pane
lives in another lane of the project (`cross_lane_layout_dropped`), both in the
controller before the effect and in the sync body after column memory and after
a passive focus-only expansion, so a pane never changes session through a
passive layout sync. The one exception is an explicit claim (P4): a `manual`
layout publication (`Sync Tmux Layout`, the sync after `Claim Control Session`)
hands a contended document's pane over to the requesting lane, only between
lane sessions agent-doc owns (the pin or a lane session marked
`@agent_doc_navigation_lane` for this root), and republishes the lane it left
passively (`navigation_lane_handoff`, `navigation_lane_handoff_republished`).
The `sync_tmux_layout` controller command naming a `client_id` publishes into
that client's lane, and a supervisor's recycle settle republishes each lane's
own retained layout into that lane (passively under `per_installation`, so it
never hands a pane over); see `specs/07-session-tmux-commands.md` (P6).
Route, start, and claim acting for an installation client (`--client-id`, the
editor route's `client_id`) start a missing pane in that client's lane and use an
existing pane where it lives (P6). An editor route on a document whose pane
lives in another lane publishes no layout and dispatches into that pane in
place, reporting `owned_by_other_lane` with the owning lane
(`#ridernavp6routecontended`, `specs/07-session-tmux-commands.md`).
After a switch back to `shared`, until `agent-doc gc` folds the lanes, a shared
sync never targets a lane session agent-doc created (it arranges the pin
instead, `navigation_lane_stale_target_retargeted`) and adopts a laid-out
document's pane from it into the pin's `stash` before the reconcile
(`navigation_lane_stale_pane_adopted`); see `specs/07-session-tmux-commands.md`
(`#ridernavp6switchback`).

**Deferred.** In shared navigation mode the pane-layout target-window fallback
(`pane_layout_target_window_id`) without an explicit window still reads the
project pin. Editors that pass `--window` are unaffected. Path-glob topic rules (routing by directory without frontmatter) are
not implemented. Nested `.agent-doc` roots already give each sub-project its
own pin and allow-list.

**Coverage.** `src/sim_world.rs` `multi_tmux_session_model` (two sessions,
routing to each, sync within the selected session, fail-closed refusal, an
unchanged single-session default, an exhaustive authority × allow-list sweep,
and an allow-list-ignoring mutation the suite detects). There are also unit
tests in `agent-doc-sync`, `agent-doc-sync-io`, and `agent-doc-controller-io`,
plus `make tmux-ci` route tests on isolated sockets.

## Stash Window Routing

The stash system preserves running Claude sessions when the user switches editor tabs. Panes are moved to a hidden stash window rather than killed, keeping the Claude session alive for later reuse.

**Window-scoped routing:** Each editor split maps to a tmux pane in the primary window (`@0`). When the user switches files, `reconcile()` swaps panes by detaching unwanted ones into the stash and attaching needed ones back.

**Stash lifecycle:**

| Phase | Operation | Detail |
|-------|-----------|--------|
| DETACH | `stash_pane()` | Moves an unwanted pane into the stash window via `tmux join-pane` |
| — | target selection | Targets the LARGEST pane in the stash (by height) to avoid "pane too small" errors |
| — | overflow | If join fails, `break_pane_to_stash()` creates an overflow stash window (also named `"stash"`) |
| ATTACH | `reconcile()` | Joins a stashed pane back into `@0` when needed again |
| RESCUE | `sync` pre-resolution | Rescues same-session stashed panes back to agent-doc window via guarded `join-pane` before layout; cross-session stash rescue fails closed and preserves the live pane in place |

**Discovery:** `find_all_stash_windows()` returns all stash windows — both the primary stash and any overflow windows. All windows named `"stash"` or matching `"stash-*"` (tmux auto-deduplication) are treated as stash windows by `is_stash_window_name()`.

**Invariants:**
- Stashed panes keep running — the Claude session remains alive inside
- Stash windows are named `"stash"` for consistent discovery
- The stash window is resized to 200 rows before join operations to prevent minimum-size failures
- Focus never leaves window `@0` during stash operations (`-d` flags are always set)
- Successful route replacements do not kill older stash panes unless the cleanup path has explicit provenance that the older pane is a throwaway artifact from the current recovery attempt
- Dispatch-only startup-window tmux submits are allowed only after the target pane shows harness-specific dispatch-ready evidence. Codex and OpenCode model/context footers are UI chrome, but bottom idle chrome is accepted as composer-ready when no busy cue, hook-review prompt, protected prompt input, or drafted text is visible. OpenCode's idle splash screen, including `Ask anything...`, build-plan text, command/footer chrome, and cwd/version status, is also a dispatch-ready composer signal even when no standalone `>` glyph is rendered, and OpenCode gets the longer harness-specific redraw/recovery budget before route surfaces a `still booting` refusal.
- The "startup window" is the session log's latest harness **run**, not its latest `<harness>_start` line (GH #321). A supervisor `execve_preserve_child` recycle adopts the live child and logs `supervisor_reexec_adopted_child` after its `<harness>_start` line; that adoption carries the adopted run's facts forward, so a run that already committed a cycle before an upgrade recycle needs no ready probe afterwards. This is what lets a stashed pane, whose 1-row capture can never show a composer, keep taking background dispatches across upgrades exactly as it did before them.
- Claude's `❯ Message @<agent>…` empty-composer placeholder is typed chrome, not operator input; whitespace after the prompt includes U+00A0. It is nevertheless never dispatch-ready for a session trigger: direct and supervisor-owned submit paths must fail closed before transport with `unblocker=clear_pane_agent_addressing`, naming the addressed agent and telling the operator to clear that addressing so the composer targets the session. A route must never report `submit_or_clear_pane_draft` for this chrome or inject a trigger that Claude would silently deliver to the subagent.
- The bounded bottom-of-pane idle-chrome window is measured in **meaningful rows, not raw terminal rows** (`#opencodeharnessswitch`). tmux captures the full pane height, and a full-screen TUI may pad the gap between its composer box and its bottom status line with blank rows — OpenCode's cold-start splash leaves roughly sixteen. Taking raw rows first spends the whole window on that padding and leaves a single chrome line, below the harness `min_chrome` floor, so a genuinely idle pane never becomes dispatch-ready and the auto-trigger records `auto_trigger_timeout harness=<harness> reason=no_prompt_after_30s`. Blank rows are filtered before the window is bounded, and one shared scan serves both readiness and stale-busy-cue suppression so the two cannot drift. OpenCode's `opencode` wordmark, drawn from `█`/`▀`/`▄` block glyphs, is idle box art like the composer rules; a line qualifies only when every non-whitespace character is an art glyph.
- Codex hook-review warnings are blocking UI, not idle chrome. If recent pane output says a hook needs review or asks the operator to open `/hooks`, route/start must fail closed before injection even when a capability-proof line follows the warning.
- Normal route/start/sync/preflight/finalize flows must not kill tmux panes. Pane-kill cleanup is reserved for explicit repair surfaces after the operator has decided which pane is expendable.
- Scoped `agent-doc fix <FILE>` may kill redundant unregistered stash panes for that document, but only after it has already rebound the file to a unique provable winner

**Editor-to-tmux truth table:**

| Editor / session inputs | agent-doc window result | stash result |
|---|---|---|
| Explicit sync `--window` points at session `S` and visible docs reconcile cleanly | Reconcile in `S:agent-doc` even if another tmux session is currently attached | Leave unrelated stash panes untouched |
| No `--window`, project `.agent-doc/config.toml` pins live session `S0`, caller is attached to session `S1` | Reconcile in `S0:agent-doc`; do not inherit `S1` just because it is current | Rescue only stash panes that already belong to `S0`; leave foreign-session stash panes alone |
| No `--window`, project pin missing or dead, caller is attached to live session `S1` | Reconcile in `S1:agent-doc` | Use `S1` stash windows only |
| Visible document already owns a live pane in the target session's stash window | Rescue that pane back into the target `agent-doc` window before provisioning a replacement | The rescued pane leaves stash; no duplicate replacement pane is created |
| Visible columns include a markdown doc plus an empty/non-markdown sibling column | Keep the visible markdown doc in its requested column; remembered sibling panes may fill the empty column only when they do not duplicate a currently visible doc | No stash mutation unless a same-session pane must be rescued back to satisfy the remembered layout |
| Visible docs span multiple project roots | Build per-root registry context, then place each doc in the target session's `agent-doc` window without aliasing two docs onto one pane | Preserve stash panes that still prove ownership inside their own project root; fail closed on ambiguous duplicates |

**Cross-project stash preservation is telemetry, not an error (`#cross-project-stash-pane-condition`).** When nested project roots share one tmux session (e.g. a superproject and its submodule both auto-detect the attached session), the current root's resync stash sweep can encounter a pane that is the live, registered pane of a *different* root. Preserving that pane (skipping the kill) is correct cross-project behavior. The resync sweep records that decision via `ops_log` telemetry (`.agent-doc/logs/ops.log`), **not** stderr, so the benign `registered in its own project root — skipping kill` event does not surface in the route/resync stderr stream that IDE plugins render as an error. Only genuine failures (for example a failed `kill-pane`) stay on stderr. Surfacing this benign class as an IDE notification distinct from real failures is tracked separately under the plugin UX item.
| A needed pane exists only in a foreign tmux session's stash window | Fail closed / log cross-session rescue block; do not silently move it into the current target session | Keep the foreign-session stash pane where it is until an explicit session-targeting action resolves the conflict |

**Commit write contract:** `commit()` always stages a clean snapshot copy (no `(HEAD)`, no stale boundaries) and normalizes the boundary to end-of-exchange. The committed blob and snapshot converge to the same clean shape. The working tree and editor buffer preserve `(HEAD)` annotations so the user can see which response headings are new.

**Snapshot boundary cleanup:** After committing, `commit()` keeps the snapshot in the same clean shape as the committed blob: ALL stale boundaries are stripped, heading-level transient ` (HEAD)` markers are removed, and a single fresh 8-char boundary is inserted at end-of-exchange.

**Working-tree boundary cleanup:** The working tree uses `reposition_boundary_to_end_preserve_head()`, which removes stale boundaries and inserts a fresh one but keeps `(HEAD)` annotations. Preflight classifies `(HEAD)` differences as `boundary_artifact`, so they do not cause false-positive change detection.

**Editor cleanup invariant:** The editor-side reposition helpers (JetBrains and VS Code) must collapse stale boundaries. When the IPC reposition signal includes `preserve_head: true`, the plugin should call `agent_doc_reposition_boundary_to_end_preserve_head_with_id()` for the normal case, but it must not overwrite the just-committed disk response with a stale unsaved buffer that only differs by agent-owned response-heading attribution, already-answered `❯ ` prompt-prefix churn, and/or boundary churn. Boundary-only cleanup must not create a follow-up diff that is only old boundary IDs, stale harness-label headings such as `codex (HEAD)` must not be written back over the committed model attribution, and historical answered prompts must keep their binary-owned prefix in the preserved working tree/editor view.

**Boundary reposition lifecycle:**
1. **Before IPC patch JSON (clean boundary reposition):** All IPC write paths (`run_ipc`, `try_ipc`, and retry re-sends) read the on-disk document and normalize boundaries in memory before extracting `boundary_id` values. This removes ALL stale boundaries and inserts a single fresh one. The repositioned document is used solely to extract `boundary_id` values — never written to disk. This ensures the `boundary_id` points to end-of-exchange (after the user's prompt), not the stale mid-exchange position.
2. During `agent-doc write`: the `reposition_boundary: true` IPC flag tells the plugin to move the boundary after applying the response patch. The plugin should call `agent_doc_reposition_boundary_to_end()` via FFI to ensure identical cleanup logic.
3. During `agent-doc commit`: (a) the snapshot is cleaned via the clean reposition helper, and (b) a standalone IPC signal with `preserve_head: true` is sent when a live listener exists so the plugin preserves `(HEAD)` in the editor buffer. Without a live listener, the working tree is rewritten with the preserve-head variant.
4. If no plugin is active, the file is rewritten locally with `reposition_boundary_to_end_preserve_head()`, preserving `(HEAD)` annotations while removing stale boundaries.

**Terminal editor-intent guard:** Once a document cycle reaches `committed`, editor delivery for that cycle is terminal. Late socket retries and receipts are rejected by `cycle_id`, `intent_id`, generation, and the `state.db` phase. They cannot re-dirty the document, publish a new recovery projection, or run another commit for the closed cycle.

## Pane Lifecycle — Binding Invariant

**The editor-selected document drives pane resolution. It either finds an existing pane that already claims that document, or provisions a new one. It NEVER commandeers another document's pane.**

This is the **Binding invariant** — the foundational rule of pane management.

Automatic `resume_latest` focus recovery is still bounded routing, not an implicit operator restart. Its typed `ProvisionOnly` effect must record the observed missing bound pane before consuming the route-owned recent-session-loss projection. The first isolated loss may recover, but once the persisted crash window reaches its threshold the controller fails closed without pane creation or registry rebind. An explicit `restart-supervisor` recovery uses the operator-owned `WaitForReady` policy, records no automatic loss, and remains available.

### Bounce-Back Suppression

JetBrains (and potentially VS Code) fires spurious `selectionChanged` events in split layouts: after the user selects a file in one split, the IDE re-fires selection for the other split's file ~1 second later. Without suppression, the tmux pane focus bounces back to the previous file, making it appear as if navigation doesn't work.

Both editor plugins track:
- `lastCommandCompletedAt` — timestamp of the last successful focus/sync command
- `focusedFileBeforeLastCommand` — the file that was focused before the command ran

Within a 1.5-second settle window after a command, if a new selection event arrives with the same visible file set and targets the pre-command focused file, it is classified as `BounceBack` and suppressed.

### Resolution Path

When the user navigates to a document in the editor:

1. **Sync fires** — JB plugin sends `agent-doc sync --col <file1> --col <file2> --focus <focused_file>`
2. **Initialization** — `ensure_initialized()` runs for each file in `col_args`:
   - If file is empty (no frontmatter, no content) → auto-scaffold as template with frontmatter + exchange component. The scaffold is written only while the document is still empty (`#q-6d8e84ff9cf4`): a document that got content meanwhile keeps it and gets no scaffold, and a scaffold another writer wrote first is adopted
   - If file has `agent_doc_format` but no `agent_doc_session` → assigns a UUID (see `03-snapshot-system.md`, Session UUID on Initialization)
   - If no snapshot exists → creates snapshot + `git add` + `git commit`
3. **File resolution** — `resolve_file()` reads frontmatter. Files with `agent_doc_session` → `FileResolution::Registered`. Non-`.md` files or files with content but no frontmatter → `Unmanaged`. For mixed-root editor layouts, resolution and later registry write-back must canonicalize each file path and consult the nearest `.agent-doc` ancestor for that file, not the caller's current working directory, so sibling repos in the same IDE window cannot borrow or overwrite each other's pane bindings.
4. **Reconciliation** — `tmux_router::sync` matches the declared layout to tmux panes:
   - Pane exists for this session → **focus it** (Binding found)
   - Pane in stash → **rescue it** (join-pane it back to the agent-doc window without evicting a visible pane). A route that runs inside a controller `editor_route` after its layout converged never performs this rescue (`#routelaterescue`); the accepted frontend snapshot and its tmux effect own topology there.
   - No pane exists → trigger **Provisioning**
5. **Provisioning** — `route::provision_pane()` creates a new tmux pane:
- Serializes concurrent provisioning with per-document and per-session startup flocks before choosing the split target
- Re-checks the registry after the lock is acquired so a concurrent route that already registered this document is reused instead of double-started
- Stages layout-owned starts in a detached window until the current layout places the returned binding; standalone routes split alongside a proven visible anchor
- For nested-project documents sharing that window, accepts a pane from another project as a split-only anchor only when every visible pane's process tree proves a different agent-doc document owner; unknown or same-document ownership stays fail-closed
- Registers the session→pane **Binding** in the controller state transaction
   - Starts Claude asynchronously in the new pane
   - Registers before the launch and never after it: from the launch on, the child `agent-doc start` owns the document's actor generation, so a provision returns the pane it bound without writing the binding again (`#claimpanecasrace`)
   - A waiting (non-provision) route re-validates the fresh pane after the ready wait through the fenced post-launch bind, as does every route path that restarted a supervisor: it writes nothing when the owner's record already names the pane, reclaims a pane a projection rebind moved away (compare-and-swapped on the generation and record revision it decided against, so a supervisor restart or a same-generation owner transition committing in between wins, `#syncbindingfence`), and follows an owner that committed a newer generation for another live pane (`#dispatchrebindaudit`)
   - A pre-dispatch rebind preserves the lifecycle and generation of the matching session and pane, and refreshes physical window and registry metadata. Dispatch stops on matching `Blocked` or `Closed` states, a competing session on the pane, or a live owner or starting-timeout latch on another pane. A permitted replacement binding projects `Ready` at a new generation. Each write is fenced on the observed generation and actor revision (`#predispatchreadyoverwrite`, `#predispatchblockedaudit`, `#syncbindingfence`). Admission needs only the pane/session/generation binding; the controller's `actor_busy_draining` gate reads the owner's real state. A stale `Busy` the route proves idle from pane evidence stays an in-memory promotion: the route writes no lifecycle state and the drain gate accepts no route-supplied idle evidence, because the route does not see the harness turn lease or the post-dispatch grace and a route `Ready` would release the turn's dispatch receipts; the supervisor's `idle_pane_reconcile` heals the record per busy entry and retries an unlanded write, so the drain block is a bounded delay (`#drainbusymask`).
   - The route's `caller=route` lifecycle writes (ready-prompt promotion of a `Starting` actor, starting-timeout recovery, starting-timeout `Blocked`) are compare-and-swapped on the record revision the route decided against, so an owner's same-generation `Busy`/`Ready`/`Closed` committed in between is never overwritten (`#bindingcallersaudit`)

### Cross-Repository Owner Guard (`#cross-repo-owner-guard`)

Nearest-`.agent-doc` resolution alone does **not** isolate sibling repositories when a
nested git submodule carries no local `.agent-doc/`. `find_project_root` walks up to the
nearest ancestor that contains `.agent-doc/`, so a document under a submodule such as
`src/lazily-rs/` (no `.agent-doc/` of its own) collapses up to the **superproject** root —
the same root as a superproject document like `tasks/professional/sampleportal.md`.
The submodule and superproject then share one `.agent-doc/` keyspace (registry, controller
store, supervisor sockets, session logs), and every `.agent-doc`-root equality check
(`pane_assignment_matches_document_root`, `registry_entry_matches_document_root`) compares
`superproject == superproject` and cannot tell a submodule pane apart from a superproject
document. Left unguarded this let a supervisor restart re-attach a submodule agent session
(e.g. a lazily Claude pane) onto a superproject document's pane.

Owner resolution therefore draws the durable project boundary at the **git repository**, not
the nearest `.agent-doc/`. `reject_cross_document_owner_pane` — the single chokepoint that
both the heuristic (`find_live_owner_pane*`) and normal-path (`find_normal_path_owner_pane*`)
resolvers funnel their candidate through — rejects any pane whose working-directory
`git rev-parse --show-toplevel` differs from the document's git toplevel. The comparison is a
strict tightening: an unknown toplevel on either side (git unavailable, non-git tree) is never
treated as foreign, so an ordinary same-repo owner is never spuriously cold-started. This also
closes the bare-foreign-session gap that the `.md`-document cross-document check misses — a raw
`claude`/`codex` pane carries no agent-doc document path in its command line, but its git
repository still identifies it as foreign.

### Refused Queue-Resolution Retry Gate (`#witnessretrygate`)

Route activates a document's `agent:run` before dispatch, and that step must resolve
the **current** document text. While an editor is attached and its replica cannot
answer, `resolve_editor_unavailable_disk_read_fallback` refuses to read disk — disk is a
non-authoritative replica of a live buffer — and bails with one message shaped
`editor is still attached for <path>; <reason> recovery exhausted and disk read authority
is refused`, where `<reason>` is `missing_replica` or `sync_pending`.

`resolve_route_queue_document_content` (`agent-doc-route-io/src/queue_dispatch.rs`) grants
that refusal one bounded retry. Two properties are normative:

- **The retry covers both observation families.** The predicate matches the shared
  `recovery exhausted and disk read authority is refused` tail, not one family's
  spelling. Matching `sync_pending` alone left the entire missing-replica family with no
  retry at all, which is what surfaced a JetBrains `Run Agent Doc` as
  `⚠ agent-doc: route failed: route_queue_activation: failed to resolve current document
  …` on the first refusal.
- **The retry is gated on a proven registration change.** Every missing-replica recovery
  latch in `agent-doc-document-realtime-io` is keyed on the editor replica **liveness
  witness** (`should_pause_editor_replica_self_heal`,
  `claim_terminal_missing_replica_rebuild`). Re-asking against an unchanged witness skips
  the re-registration loop *and* the terminal rebuild and bails on the same refusal, so
  an immediate retry is a provable no-op. `wait_for_editor_replica_liveness_change`
  waits up to `ROUTE_QUEUE_RESOLVE_WITNESS_WAIT` (5s, matching the full
  `DOCUMENT_MODEL_ENSURE_TIMEOUT_MS` window) for a registration to actually land; route
  retries only when it does, and otherwise fails closed immediately. This is the
  `#ensurewindowsize` case seen from the caller: a large document on a busy IDE registers
  *after* the 400ms missing-replica ensure window has already closed.

`<reason>_resolve_retry` records `witness_changed=` and `decision=retry|fail_closed`, so
the ops log distinguishes "waited and something landed" from "waited and nothing did".
An error that is not this refusal never pays the wait.

### Invariants

| Invariant | Enforcement |
|-----------|-------------|
| One document per pane | Registry check in `claim::run()` and transaction-level actor-store handoff that closes and clears displaced cross-document owners |
| A refused queue resolution retries only across a proven replica registration change (`#witnessretrygate`) | `resolve_route_queue_document_content` matches the family-agnostic refusal tail and gates its single retry on `wait_for_editor_replica_liveness_change`; an unchanged witness fails closed rather than re-asking into the same witness-keyed latches |
| A pane never owns a document from a different git repository (`#cross-repo-owner-guard`) | `reject_cross_document_owner_pane` drops any owner candidate whose working directory resolves to a different `git rev-parse --show-toplevel` than the document, so a nested submodule pane cannot be re-attached to a superproject document (and vice versa) |
| Document drives, pane follows | Sync resolves files first, then matches to panes |
| Editor-selected document owns the requested pane | `auto_start` creates new panes when needed; actor-store writes recover stale aliases by making the incoming document authoritative and clearing displaced owners |
| Stashed panes stay alive | `join-pane` moves to stash, doesn't kill |
| Initialization is idempotent | `ensure_initialized()` checks snapshot existence first |

### Terminology (Domain Ontology)

| Term | Definition | Module |
|------|-----------|--------|
| **Binding** | Transactional document→pane association | `claim.rs`, registry state adapters |
| **Reconciliation** | Matching editor layout to tmux layout | `sync.rs` |
| **Provisioning** | Creating a new pane + starting Claude | `route.rs` (`auto_start`) |
| **Initialization** | Assigning UUID + snapshot + git tracking | `snapshot.rs` (`ensure_initialized`) |
