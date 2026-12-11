> Supplement to [08-session-routing.md](08-session-routing.md) and
> [08a-session-actor-contract.md](08a-session-actor-contract.md)

# Single Process Control Plane Contract

This file defines the target control-plane architecture for consolidating the
project controller actor, document session actors, and supervisor actors into one
project-scoped process. It preserves the existing one-owner-per-document
semantics while moving mutable coordination state out of ad hoc IPC, JSON
projections, and tmux transcript inference.

## Scope

- One controller process owns one project root. The process may host many
  document actors and many supervisor adapters.
- Agent harnesses remain child processes. Claude Code, Codex, OpenCode, tmux,
  and editor plugins are still external systems.
- IPC remains the boundary between external callers and the controller process:
  CLI commands, editor plugins, and managed panes send requests through the
  controller API instead of mutating session sidecars directly.
- A successful typed controller RPC always includes its `data` field. JSON
  `null` is a present payload and represents a successful absent value for an
  optional result such as `document_state_projection`,
  `document_closeout_projection`, or `turn_admission_projection`; clients must
  deliver it as `Ok(None)`. Omitting
  `data` is a malformed success envelope and remains a diagnosed error.
- In-process consolidation does not make every operation synchronous. The hot
  path validates commands and records durable intent quickly; slow work runs in
  document actors, supervisor adapters, or background workers.
- Every controller-owned request/effect worker, including the async editor
  command worker that executes JetBrains `Run Agent Doc`, inherits the
  controller-local identity and reactive document projection reader. Such a
  worker resolves authority in process; it must not re-enter
  `.agent-doc/controller.sock` and wait on the controller that owns it. VS Code's
  synchronous command-plane Run route has the same invariant through its
  controller request thread. Replaying an entire route after an ambiguous
  timeout is forbidden because pane dispatch may already have occurred.
- A panic while handling one controller request is answered, not dropped. The
  request handler runs under a panic boundary that converts the unwind into an
  ordinary `ok: false` error envelope naming the command and the request's
  document (``project controller request `<command>` for document <file>
  panicked: <message>``), then poisons and stops that controller generation.
  A panic in a detached controller-owned effect worker likewise poisons the
  generation instead of restarting the effect against a possibly corrupted
  reactive graph; the next client launches a clean controller. A dropped
  connection (`closed connection without a response`) is reserved for a
  controller that actually went away, which clients classify as a retryable
  transport drop; a request panic is a deterministic failure of that request
  and must not be retried as one (GH #264, GH #354).

### Public API version negotiation

The local socket's `api` command uses its public protocol version independently
of the running build. A request with `"command": "api"`, `"api": "agent-doc/v1"`,
and `"op": "api.capabilities"` returns the supported operations, the project's
root, and the running controller's binary version. A caller may omit
`binary_version` or send a different build version. An unsupported API version
returns `api_version_unsupported` even when the build versions match.

The public command currently serves only the read-only capabilities operation.
It refuses unknown operations with `api_operation_unsupported` and malformed
requests with `invalid_request`. Internal RPCs retain their existing
build-identity checks, including the separately scoped closeout-owner release
exception. Future API write operations must construct their own typed commands
inside the controller after validating the public request.

### Bootstrap publication is adoptable before status hydration (GH #146)

The project socket is the controller launch publication edge. A launch-claim
waiter first adopts a stable, identity-compatible controller status when one is
available. If the claim wait expires after a competing launcher has published
the socket but before that controller can return a complete status receipt, the
waiter adopts the connected socket and lets the caller's real RPC observe the
domain result. It must not launch a duplicate controller or replace the real
document-level refusal with `controller launch already in progress` / address
collision noise. An active status that is explicitly non-adoptable remains
fail-closed; socket-only adoption applies only while status is not yet ready.

## In-process actors

- The dispatch actor is the only admission point for mutating commands. It
  validates document path, session id, pane id, generation, command kind, and
  queue policy, then returns a receipt or a typed rejection without waiting on
  projection files or long harness operations.
- The store actor is the only writer for authoritative durable state. It owns a
  single SQLite connection in WAL mode and serializes transactions for actor
  state, lifecycle transitions, dispatch attempts, queue state, projection
  status, admin operations, and crash-recovery markers.
- Any compatibility call path that opens an independent SQLite connection for
  an actor-record compare-and-swap must reserve the writer slot before reading
  the prior generation (`BEGIN IMMEDIATE`). Concurrent session starts then wait
  through the configured busy timeout instead of deadlocking a deferred
  read-to-write upgrade with `SQLITE_BUSY`.
- A session actor exists for each live document generation. It owns closeout
  cycle state, active queue head selection, response/pending mutation ordering,
  and document-level command serialization.
- A supervisor adapter exists for each managed harness child. It owns child
  process state, PTY/stdin delivery, readiness evidence, restart/clear control,
  and heartbeat reporting for that child.
- Projection workers emit cold recovery files and diagnostics from committed
  controller state. They never establish ownership and never block command
  admission.
- State-event append holds the project ingress mutex only for the durable
  append. Once this process has initialized `state.db`, that hot path opens a
  configured connection without whole-ledger row convergence or retention;
  ordinary controller reads continue to own that maintenance outside the
  serialized ingress lane. A large ledger therefore cannot turn one retention
  pass into project-wide admission latency, and a caller deadline does not
  authorize an immediate duplicate append while the first request continues.

### Queue scheduler (`#queueschedule`)

The controller runs **one** queue scheduler per process for every scheduled
`agent:run` (document format: `02-document-format.md` §2.5 Queue schedule).

- **One loop, deadline-sleeping.** A single thread
  (`agent-doc-queue-scheduler`) parks on a condvar until the earliest wake
  across every `(document, queue_id)` schedule, a graph change, or a 300 s
  ceiling. There is no per-schedule timer and no busy polling: wakeups track
  distinct deadlines, not schedules. A wake that dispatched nothing parks at
  least 1 s; a schedule is dispatched at most once per second, and a schedule whose tick is in
  flight is excluded from the earliest wake, so a wedged or buggy worker cannot
  spin the loop.
- **Background worker.** The loop never reads a document, touches `state.db`,
  or writes the queue. It hands each due schedule to one worker thread
  (`agent-doc-queue-schedule-worker`), which loads the document, applies the
  pure transition (`agent_doc_queue::queue_schedule`), and commits it in a
  `BEGIN IMMEDIATE` read-modify-write of that queue's row. The default queue
  retains the legacy `queue_schedule` state kind; identified queues use
  `queue_schedule:<queue_id>`. A tick only
  opens a pass window; the heads drain through the ordinary drain paths.
  Every durable row records its proven owner queue id. The rolling-upgrade
  bridge adopts a document-global legacy row only for a single-queue document;
  a multi-queue split has no provable successor and discards it. Any older keyed
  row without that proof in a multi-queue document is restarted from the keyed
  queue's current heads before scheduling. Thus legacy sibling counters cannot
  gate or exhaust the queue, and a sibling roster cannot make later ticks stay
  `skipped_busy` or restore work into the wrong queue.
  Completed `loop` passes restore their items through the binary-owned queue
  write path (the live CRDT replica while an editor holds the document) via the
  `ProjectControllerRuntimeEffects::restore_queue_loop_items` port. The port
  carries the exact authoritative queue cut that proved completion as the
  compare-and-swap base; the writer re-reads current authority after transport
  acceptance and refuses success until every roster identity is visibly live.
- **Lazily state.** Scheduler state lives in a Lazily graph
  (`QueueScheduleGraph`): `Source` maps for each `(document, queue_id)` parsed
  spec, durable state, and in-flight mark; one `Computed` for the earliest wake;
  one `Effect` on that `Computed` that notifies the parked loop. No observers.
- **Project timers.** The same loop serves named project timers
  (`QueueScheduleGraph::arm_timer`, a `Source` of next deadlines that joins
  the earliest wake). A due timer is disarmed and handed to the worker, which
  runs it on a short-lived thread and re-arms it with the next deadline, so a
  run never overlaps itself or holds a queue tick; a timer is dispatched at
  most once per second. The one timer today is each project's scheduled
  GitHub upstream-state refresh (`#operatorshouldnneed`, see SPEC.md), through
  the `ProjectControllerRuntimeEffects::refresh_upstream_state` port.
- **Realtime ingress.** Every relay-hub operation publishes a per-document
  queue-region change key (a hash of the `agent:run` region, plus a schedule
  hint) into a Lazily `Source`; an `Effect` enqueues a worker refresh when a
  region changes, so typing outside the queue never reaches the scheduler. The
  commit frontier and watch-daemon disk signals enqueue refreshes for detached
  documents. On start the controller hydrates every document with a durable
  schedule-state row. A document refresh reconciles all of its queues; invalid
  schedule syntax removes only that queue from the runnable graph and holds it
  fail-closed. Therefore transitions for `(D, Q1)` neither gate nor replay
  `(D, Q2)` when `Q1 != Q2`.
- **Process-lifetime recovery.** The process-global handle is a replaceable
  scheduler slot, not a write-once worker handle. It retains the known scheduled
  document set and the worker/loop thread liveness handles. A finished thread or
  a failed refresh-channel send stops the stale loop, starts one replacement,
  and re-enqueues the complete known set before returning a typed recovery
  receipt. If replacement or its enqueue fails, the caller receives the error;
  realtime ingress logs it and controller RPC/frontier callers propagate it.
  Thus a disconnected worker cannot leave a permanently initialized but dead
  scheduler, and no `mpsc::Sender::send` failure is discarded.
- **Exactly-once across controllers.** The durable row is the authority: a
  deadline at or before `last_fired_due_secs` is never fired again, and a pass
  completion sets `passes_completed = max(passes_completed, pass)`. A handoff
  predecessor and successor running side by side, or a restarted controller,
  therefore neither refire a tick nor double-count a pass. A missed-tick gap
  (suspend, hot update) coalesces into one tick.

## Cross-process Lazily state plane

- Editor plugins and other external peers publish Lazily `Snapshot`/`Delta`
  messages through generic `state_plane_publish` transport RPC and consume them
  through cursor-based `state_plane_subscribe`. RPC moves bytes; it does not
  become the domain command model or directly invoke tmux/editor effects.
- Every channel frame carries a producer id, producer epoch, optional delta base
  epoch, and controller plane version. A new producer must claim a channel with a
  covering keyed `Snapshot`; deltas must name the current producer and exact base
  epoch. Duplicate frames are idempotent, delivery to projection sinks is
  at-least-once, and cold subscribers receive the retained covering snapshot plus
  applicable deltas.
- The generic retained history is controller-lifetime state. A domain projection
  that must survive controller replacement commits its desired state to
  `.agent-doc/state.db` before running effects. An accepted durable projection
  retries independently until it commits or a newer plane version supersedes it.
- The first domain is pane layout:
  `agent-doc/pane-layout/desired/v1` carries the editor's desired columns/window/
  focus and `agent-doc/pane-layout/status/v1` carries the controller's derived
  desired/observed/effect state of the shared navigation lane. In
  `per_installation` navigation, each installation lane publishes its own status
  on `agent-doc/pane-layout/status/v1/lane/<installation>`, and a
  `state_plane_subscribe` naming its `client_id` reads its own lane's channel
  (see `specs/07-session-tmux-commands.md`). Tmux reconciliation is a retained Lazily effect:
  desired generation and actor bindings form the exact input key. Drift or an
  effect failure derives stable `retry_pending` and retires the worker until a
  desired-layout or actor-binding projection changes. The controller does not
  synchronously re-observe tmux from its IPC accept loop and does not retry tmux
  on a timer. Matching columns are not terminal proof when focus is present:
  the effect receipt must also prove the final input-revision-fenced pane
  selection. Desired publication is last-write-wins: an identical value retains
  its generation for coalescible automatic/background observations, while each
  foreground command creates a fresh intent generation and resets its observed
  and effect-receipt inputs. Pending stale input revisions collapse to the newest
  value, and supersession is checked before and immediately after an unavoidable
  in-flight structural effect. A focus-only change reuses the latest
  structurally converged file-to-pane assignment only when its actor bindings
  still match, selects the pane first, and does not serialize behind another
  full layout reconciliation. The detached effect worker is unwind-fenced: an
  effect panic releases its active lease, a newer revision already retained at
  the boundary transfers to one replacement worker, and the failed revision is
  not hot-looped. A later editor selection must therefore be able to start
  reconciliation without requiring a controller restart.
- Plugins publish desired pane state and subscribe to status; they do not retry
  imperative tmux operations. Status `phase` is a closed enum. `reason_code` is a
  stable enum and `reason_detail` is optional diagnostic text, so clients never
  parse control flow from prose.
- Version 1 uses Lazily's canonical JSON envelope and typed JSON node payloads,
  pinned by Rust/Kotlin conformance tests. Protobuf is an optional future node
  payload codec when generated bindings across enough independent runtimes
  justify it; the state plane and Lazily graph are not coupled to protobuf.
- Lock order (`#stateplanesubscriber`): the shared reactive context (the
  process scope's `ThreadSafeContext`) is the outer lock and a channel's
  `change_lock` is the inner one. Publication Effects run inside the context
  and take `change_lock` to make notify + sleep atomic, so a subscriber reads
  the channel history before taking `change_lock`, and nothing on the state
  plane enters the context while holding it. Debug builds enforce the order:
  every `change_lock` acquisition goes through `ChannelChangeLock`, every
  context entry goes through `ControllerStatePlaneGraph::reactive_ctx`, and an
  entry while the thread holds a channel lock panics. The checker exists
  because Lazily runs Effects outside its state lock: an inverted subscriber
  usually stalls publication briefly instead of deadlocking, so a race-shaped
  test cannot see it.

## State authority

- `.agent-doc/state.db` is the authoritative store for actor records,
generations, dispatch attempts, queue heads, queue controls, queue
backpressure, document cycles, pending backlog mutations, supervisor leases,
admin operations, and projection diagnostics.
- Concurrent controller/status opens initialize that authority through one
  bounded SQLite lock-retry policy. `SQLITE_BUSY`/`SQLITE_LOCKED` during schema
  bootstrap retries against the same database image; every other error and a
  lock that outlives the deadline fail closed, and no retry may replace or
  quarantine the authoritative ledger.
- Schema initialization transactionally retires state-event variants removed
from the strict backbone ABI before any ledger projection. The migration is
  recorded in `state_schema_migrations`; it deletes redundant retired rows and
  does not add a legacy deserializer or runtime compatibility branch.
- `.agent-doc/proof-ledger/<document-hash>.jsonl` is the append-only operation
proof ledger for mirror-mode cutover rows until those proofs move behind the
store actor. Each row is keyed by `operation_id` plus `content_hash` and covers
queue heads, response captures, patch writes, actor generations, and terminal
proofs. Consumed, deferred, retried, and superseded operations append new rows;
existing rows are never rewritten.
- Actor bindings, layout memory, per-command markers, and transport state live
in `.agent-doc/state.db`; session logs and `ops.log` are append-only diagnostics.
Normal route, start, sync, clear, restart, and queue-dispatch paths must not treat logs as write
authorities once the controller record exists.
- Each `ops.log` and `cycles.jsonl` record is assembled with its terminating
  newline before it is submitted to the append descriptor. The writer uses one
  `write_all` call per logical record so concurrent process or thread writers
  cannot interleave another record between the body and its newline.
- The pure route-owned lifecycle policy distinguishes a dispatching new session,
  a provision-only editor-layout session, and supervisor reentry. An effective
  **pause** blocks only the dispatching new-session transition; a drain is bound
  to its existing actor generation/target and cannot block creation of a fresh
  owner. Route provisioning
  and the spawned start process must apply the same typed decision so a pause race
  cannot dispatch work, while an idle structural owner can still converge the
  desired pane layout and quiesce its reconciliation effect.
- A newly spawned provision-only route-owned child gets one complete orphan-check
  observation interval before an inherited terminal cycle may classify it as
  stale. The immediate first observation races child attachment: it can reap the
  fresh pane before the editor's right-tab surface/focus transaction is admitted.
  After that bounded grace, the ordinary terminal-cycle orphan rule applies.
- The in-memory actor map is a write-through cache of SQLite state. A successful
  mutation updates memory and commits one SQLite transaction before reporting an
  accepted state-changing result.
- The first in-memory implementation may use the controller-local standard
  `BTreeMap` snapshot. `lazily-rs` remains an implementation candidate for
  indexed/lazy map maintenance, but it must preserve the same synchronous
  write-through contract: accepted mutations update the live memory authority
  only after the SQLite transaction commits, and failed commits must leave the
  memory snapshot unchanged.
- Cold recovery-projection failures are recorded as projection diagnostics with
  source generation, intended projection hash, error, and retry status. They
  must not roll back or weaken authoritative actor state.
- Registry binding updates are controller-backed once an actor row exists: the
  same transaction derives the binding from SQLite and can recreate a missing
registry entry from the actor row, and removes stale same-pane entries
  that conflict with a live controller actor.
- Session actor closeout persists the selected queue head, response/cycle
terminal state, and tracked-work mutations as one controller transaction
after strict closeout checks pass. Failed closeout must leave those controller
rows unadvanced.
- `cycle_state_machine::CyclePhaseMachine` is the pure transition authority for
  `CycleEvent` phase changes (`StartPreflight`, `ResponseCaptured`,
  `WriteApplied`, `Committed`, `Abandoned`, and recovery rewinds). The session
  actor records every accepted transition transactionally in `state.db` before
  reporting success. Startup recovery reduces that ledger; it does not replay a
  second filesystem cycle journal.

## Workflow state kernel

Cross-cutting route, queue, closeout, and editor-write policy is represented as
one pure workflow-state kernel. Runtime paths gather evidence once, pass it to
the kernel, and receive a typed transition:

- evidence kind: stale supervisor, queue drainability, captured response, or
live buffer;
- decision enum: the policy outcome, such as recycle the stale supervisor,
dispatch/defer a queue head, append/replay/retire a captured response, or
apply/request-save/defer an editor-visible write;
- allowed mutation: the only mutation the caller may perform for that decision,
such as `ReexecSupervisor`, `InjectQueueDrainTrigger`,
`ReplayCapturedResponse`, `RetireCapture`, or `RequestEditorSave`;
- required proof: the proof the caller must have before performing the mutation,
such as turn-boundary, queue-head identity, response-body hash, capture record,
supersession proof, live-buffer hash/provenance, or editor-idle proof.

The first implementation is mirror-mode in `agent_doc_workflow`: existing
route, idle-queue, closeout, and write paths still gather evidence and perform
I/O, but the transition rows are now typed and unit-covered. Later controller
cutover work must replace ad hoc guard branching with calls to this kernel
before adding more route-edge guards.

## Workflow invariant catalog

`agent_doc_workflow::invariants` owns the machine-readable invariant catalog
used by doctor/autofix work. Catalog entries have stable ids, severity,
declared fact sources, an `ok_predicate`, disproof markers, safe remediation,
operator-gated remediation, and SimWorld/regression coverage. Orchestration
doctor/autofix commands consume the focused catalog directly. The initial
catalog covers:

- `queue_continuation`
- `stale_supervisor`
- `closeout_commit`
- `editor_convergence`
- `generation_redirect`
- `parent_gitlink`

The catalog is data-only and serializable as
`workflow-invariant-catalog-v1`; runtime diagnosis must evaluate these fields
instead of scraping prose from session docs or specs.

`agent-doc doctor <FILE>` is the diagnostic surface for that catalog.
It gathers optional preflight/session-check JSON, live `session-check`
inspection, cycle state, recent `ops.log` markers, best-effort controller actor
freshness, git/snapshot state, parent gitlink state, and editor sidecar presence.
Each invariant reports one typed outcome: `ok`, `recoverable`, `operator`, or
`blocked`, plus exact repair commands or operator actions. Missing required fact
sources are `blocked` with the command needed to gather the evidence; detected
safe repairs are `recoverable`.

The process exit status reports the overall outcome (the most severe invariant
outcome) so scripts and CI can act on it without parsing the report:

| Exit | Outcome | Meaning |
|------|---------|---------|
| 0 | `ok` | every invariant holds |
| 3 | `recoverable` | a catalog-safe repair command exists (`repair:` lines, `agent-doc autofix <FILE> --apply`) |
| 4 | `operator` | a person must act on the printed `operator:` steps |
| 5 | `blocked` | required evidence is missing; gather it with the printed command |
| 1 | — | the doctor itself failed (unreadable document, bad `--preflight-json`); no report |

The statuses rank with severity and avoid `1` (a doctor failure) and `2` (CLI
usage errors), so a diagnosis is never mistaken for a crash. The full report
(text, or JSON with `--json`) is printed on stdout for every outcome, and a
non-`ok` outcome adds no `Error:` line or dogfood fix prompt: the command ran
correctly and found the workflow unhealthy. The mapping lives once in
`WorkflowDoctorOutcome::exit_code` (`agent-doc-workflow`); the CLI entry point
recognizes the completed diagnosis by `workflow_doctor_exit_status`
(`agent-doc-workflow-io`).

Every invariant must be well-defined for a brand-new session document: after
`agent-doc init`, a document with no `agent:queue` component, no snapshot, no
cycle state, and no registered controller actor reports `outcome=ok`, not
`blocked` for evidence that cannot exist yet.

- `queue_continuation`: doctor parses the document's own queue topology. With
  no preflight capture, zero `agent:queue` components is `ok` — no queue means
  no continuation obligation. Any queue component (even an empty one) still
  requires the preflight facts and stays `blocked` without them, and an
  unparseable queue topology is unknown evidence, never proof of an absent
  queue. A supplied preflight capture outranks the document projection.
- `closeout_commit`: `NoSnapshot` together with absent cycle state means no
  cycle has run, so a passing session-check is `ok` with no repair command. A
  missing snapshot beside existing cycle state stays `recoverable`.
- `generation_redirect`: an available controller inspection that returns no
  actor record for the document is `ok` (no generation exists to supersede);
  an unavailable inspection stays `blocked`.

`agent-doc autofix <FILE>` consumes the doctor report and catalog remediation
classes to build an invariant-keyed repair plan. The command records
`workflow_autofix:<invariant>:<hash>` proof rows in the append-only proof ledger
so repeated symptoms de-duplicate by invariant id and fingerprint before they
create more queue/backlog work. `--apply` executes only whitelisted safe repairs
whose catalog proof is present; destructive, shell-compound, git-commit,
generation-reroute, queue-drain, and editor-conflict actions stay gated with an
operator/manual command instead of being auto-run.

`agent-doc autofix` exits with the status of the outcome that remains after
plan/apply, using the doctor's table above (0 ok, 3 recoverable, 4 operator,
5 blocked; 1 = autofix itself failed), so a script can tell a repaired
workflow from one that still needs work without parsing the plan:

- A plan that ran no repair command — no `--apply`, a `--dry-run` plan, or an
  `--apply` whose steps were all duplicate, gated, blocked, or not whitelisted
  for execution — reports the diagnosed outcome as it stands.
- An `--apply` that ran a repair command (it executed or failed) diagnoses the
  workflow again and reports that outcome, so a successful repair command that
  left the invariant broken still exits non-zero. The re-diagnosis reuses the
  supplied `--preflight-json` / `--session-check-json` captures.

The report carries both: `doctor_outcome` (what the plan was built from) and
`outcome` (what remains; autofix schema v2). The status reuses the doctor's
mechanism — `WorkflowDoctorOutcome::exit_code` through the typed
`WorkflowDoctorUnhealthy` result — rather than a second code table, and a
non-`ok` outcome adds no `Error:` line or dogfood fix prompt.

## Document write and watch authority

The store actor owns `.agent-doc/state.db` as the single durable-state writer.
This section extends that authority to the **session `.md` document file on disk**
and its **filesystem watch**, which today are split across the binary write
paths, the supervisor idle/file-watch path, and the editor plugin WatchService
with only a per-operation advisory `flock` between them. That split is the
structural root of the "File Cache Conflict" / IPC-drift / supervisor self-race
family (the binary disk fallback and the supervisor both write; the plugin
WatchService and the binary both watch and both write; drift is inferred from an
mtime heuristic rather than positively attributed). Consolidating it removes the
race class instead of papering over each symptom.

- **Single disk writer.** The session actor for a document generation is the only
  writer of that `.md` on disk. All `write`/`stream`/`finalize`/repair disk
  writes and all supervisor idle-queue/file-watch writes are submitted to that
  session actor and serialized through **one in-process ordered write queue**.
  Submissions carry their `OpActor` provenance and the turn/operation scope. The
  cross-process advisory `flock` remains a backstop against a foreign process,
  not the primary serializer; within the controller process, ordering is the
  write queue's responsibility. This eliminates the supervisor self-race where a
  route-owned supervisor write and an agent finalize write interleave on the same
  pane ("could not drain the active closeout" / exit 75).
- **Write-applied continuation.** A captured finalize operation that has reached
  durable `write_applied` is already materialized. Supervisor recovery must
  continue that exact cycle/capture/response identity through retained editor
  delivery, snapshot, and commit; it must not re-enter response capture or
  reconstruct the mutation command after pending response intent has cleared.
  `response_captured` may replay its captured mutation plan, while
  `write_applied` and `committed` use only the closeout continuation effect.
  Routine stale-supervisor recycle is diagnostic input to that continuation,
  not an exclusion gate: recycle defers while the cycle is open, so captured
  closeout must run first and create the safe closed-cycle boundary at which
  recycle becomes eligible. Already-admitted context reset/clear settlement or
  process re-exec remains mutually exclusive with closeout. This partial order
  forbids the circular state in which closeout waits for routine recycle while
  routine recycle waits for closeout.
- **Missing editor-replica transition.** When reliable editor liveness says the
  document is attached but relay membership is absent, the controller publishes
  the typed `editor_replica_reregister` event for that exact file. Receipt owns a
  forced registration from the current editor buffer before the ordinary CRDT
  drain; `canonical_projection` and every other delivery reason remain
  drain-only, except the hash-fenced `editor_visible_roll_forward` exhaustion
  recovery (`#jetbrainsreplicaloops`, see
  [Real-Time Workflow Authority](14-realtime-workflow.md)), which publishes the
  visible buffer onto the exact canonical it names and never re-registers. A changed relay-membership/liveness witness is the progress edge
  that re-arms bounded recovery, after which the same captured closeout continues
  through native editor persistence. Disk forcing, response recapture, and
  supervisor recycle are not substitutes for this editor-owned transition.
  For one editor PID, the current reliable-liveness endpoint is authoritative:
  event signaling must omit any older CRDT-registry endpoint from a retired
  plugin classloader with that same PID. Successful registration of a new
  classloader identity must also retire every older membership for the same
  document and PID before delivery convergence is evaluated; otherwise the
  unreachable predecessor remains a required ACK and strands the retained
  projection. A provisional in-classloader replacement keeps its predecessor
  only until exact canonical promotion, which performs the same retirement.
  CRDT-only endpoints belonging to other PIDs remain routable so a missed
  liveness-journal registration cannot strand their delivery.
  A non-controller process MUST incrementally refresh its process-local liveness
  projection from the durable journal before selecting each re-registration
  route; cold-miss hydration alone is insufficient because a supervisor may
  outlive several editor backends. A refreshed zero-route result is a distinct
  terminal outcome at that liveness witness and MUST NOT spend the remaining
  bounded retry attempts. Likewise, `ENOENT` from a PID-scoped editor socket is
  definitive only when OS liveness also proves that PID is gone; `ENOENT` for a
  live process remains retryable across listener replacement.
- **Completed controller promotion is a one-way process fact.** Once a handoff
  replacement observes durable `Stable`/public-path state and the temporary
  listener has been renamed onto the public socket, it retires its local
  replacement marker permanently. A later outgoing handoff may temporarily
  remove that public pathname, but cannot resurrect replacement identity or
  trigger the orphaned-replacement watchdog against the established controller.
- **A preparing successor is not a stale duplicate.** Duplicate-controller
  cleanup must protect the same-project process whose command line names the
  current authoritative pid as `previous_controller_pid`, the next controller
  generation, and `Preparing` handoff state. Every other same-project duplicate
  remains eligible for verified reaping. This identity check is made again at
  the signal boundary because an adoption status snapshot may predate the
  concurrent handoff launch.
- **Handoff launch failure is observable and bounded by process lifetime.** The
  launcher records the replacement pid and appends its stderr to
  `.agent-doc/logs/controller-stderr.log`; a launcher that owns the child handle
  also records its eventual exit status in `ops.log`. The ready-socket wait
  fails as soon as that child exits rather than consuming the whole handoff
  timeout. If promotion aborts while the child is still alive, the handoff guard
  requests graceful shutdown and then reaps that exact verified pid; every
  SIGTERM/SIGKILL attempt is recorded with pid and generation.
- **Admission release is not persistence proof.** A live replica that exhausts
  the bounded pull-without-ACK or silence budget may stop blocking new work, but
  that availability decision does not prove its editor buffer contains the
  canonical cut. Retained closeout, native save, and commit require every live
  member's pending queue to be visibly projected. Crossing the admission budget
  publishes one typed `editor_replica_reregister` recovery edge; only the
  resulting registration/projection receipt can advance persistence. The editor
  answers that edge with at most one forced registration per document at a
  time: a request that arrives while a registration of that document is queued
  or running, or within the minimum interval after the later of the last
  forced start and its successful completion, coalesces into it and is answered
  `deferred` (`#idealagreregisterloop`). The controller keeps the retry; it asks
  again only while the member still has not converged. Starting a new full
  registration per request let a slow registration (10-40 s for a 2.4 MB
  document) queue one more behind it for every request, and each new member
  then could not acknowledge in time either.
- **Capture recovery outlives its relay intent.** A captured response remains the
  closeout authority after a superseded deferred-write projection is retired.
  Therefore every successful live-editor registration publishes the pinned
  captured-finalize wake when that document still owns a capture; the wake is not
  conditional on a separate pending relay intent.
- **Single filesystem watcher.** The controller owns one filesystem watcher per
  live document and feeds its events to the session actor. Editor plugins
  (JetBrains WatchService, VS Code file watcher) are demoted to **read-only
  buffer-state reporting**: they report buffer content, version, and dirty state
  through the existing typing/digest FFI and never autonomously reconcile or
  write the document. A single watch authority removes the two-watchers/two-
  writers conflict the editor surfaces as a memory-vs-disk "File Cache Conflict".
  Native event delivery is preferred, but a native `MaxFilesWatch` observation
  moves the watcher and all of its registered paths to bounded polling. Linux
  accounts inotify capacity per user, so moving the JetBrains JNA bindings to a
  helper process cannot recover quota. Those bindings allocate no filesystem
  watcher; process isolation is a separate crash/ABI design decision, not an
  inotify recovery.
- **Write provenance.** Every controller/session-actor disk write is stamped with
  a write-provenance generation id plus its `OpActor`, durably recorded alongside
  the write (provenance sidecar or extended live-buffer digest). This is enforced
  uniformly: both agent-doc document-write paths — the IPC/finalize/queue
  `write.rs::atomic_write` and the direct-run `run.rs::atomic_write` — stamp through
  the one shared `record_document_write_provenance` recorder (`#ipc-drift-writeprovenance`),
  so no document-write path can land a foreign-looking change unattributed. The visible-write
  reconcile guard (`live_buffer_diverges_from_content` / `guard_visible_write_reconcile`)
  attributes a foreign disk change to the controller/supervisor by
  **reading that provenance**, not by inferring foreign-vs-unsaved-edit from the
  `LIVE_BUFFER_STALE_SKEW_MS` mtime skew. The mtime heuristic may remain only as a
  shadow-mode fallback during migration. Provenance builds on the existing
  `OpActor`/`OpSource`/`CausalClock` op-log substrate.
- **Thin editor apply/ack shim.** The FFI socket listener and the editor plugin
  are reduced to an EDT apply+ack shim: receive a patch, apply it via the editor
  Document API, send an early `accepted`/`pending` ack on receipt (before the
  idle-wait apply window), then a terminal ack. The shim performs no independent
  reconcile and no disk write; the controller's session actor remains the sole
  disk-write authority and a genuinely degraded session routes through the
  file-IPC patch queue (plugin still applies via Document API) rather than a raw
  disk write that would manufacture a File Cache Conflict.
- **Repair receipt canonicalization.** A binary-authored component repair is
  applied downstream without publishing a programmatic editor delta upstream.
  Once the exact content-bearing receipt arrives, the write path projects that
  repaired target through the controller canonical compare-and-swap using the
  retained pre-repair canonical cut, then validates the receipt and permits disk
  settlement. If an operator delta advances canonical state first, the CAS fails
  closed and the captured operation remains retained; editor visibility alone
  never replaces canonical state.
- **Compact CRDT wire with rolling compatibility.** Replica bootstrap, deltas,
  relay frames, and the existing string FFI seam carry a UTF-8-safe compact
  envelope (`ADCR1:` + base64 of zstd-compressed MessagePack operations). Readers
  continue to accept legacy JSON so an update retained before a binary/plugin
  upgrade can land afterwards. The compact form is required because per-character
  insert/tombstone operations can otherwise expand a modest Markdown document
  into tens of megabytes of controller JSON and starve the ACK read that proves
  delivery.
- **Foreground proof reads outrank idle observations.** A current-text read used
  to prove response delivery has a five-second controller budget; the idle
  revision probe keeps the 750 ms budget. Controller pressure markers are
  cooldown-coalesced: while more than half of the existing cooldown remains, a
  retry neither rewrites the marker nor emits another pressure log entry.

Migration follows the same gate ladder as the rest of this contract (shadow →
dual-write → read-switch → authority → removal); each gate carries a rollback
flag and must not lose committed controller rows. Behavior changes here must
never be landed in the same cycle that persists a live session response through
the write path being changed.

The document-write authority cutover is **complete**. It is applied at the
single `write::atomic_write` chokepoint for editor-visible documents
(`.agent-doc/` sidecar and snapshot writes are never routed). Both same-process
document writers reach that one chokepoint: the IPC/finalize/queue
`write.rs::atomic_write` directly, and the direct-run `run.rs::atomic_write` by
delegating to `write::atomic_write_pub`. Route-owned queued rerun writes are the
one separate editor-visible mutation family; they must call the shared
`converge_document_or_disk` gate before saving the matching snapshot, so a live
IDE listener receives component/frontmatter IPC instead of a direct disk write.
There is no parallel direct-disk writer that bypasses the queue.

Every editor-visible document write now routes through the session actor's
single ordered write queue (`write_queue::serialized_atomic_write`)
unconditionally; a write already executing on the session-actor owner thread
(`write_authority::within_owner_scope`) takes the raw path to avoid re-entering
its own blocking mailbox. The cross-process advisory `flock` remains only a
foreign-process backstop. This removes the in-process supervisor/finalize
interleave at the root.

A serialized CLI mutation that has already advanced canonical CRDT authority
does not fail merely because its lazy editor-delivery projection was pending in
the first receipt. The serialized caller subscribes to that exact target's
delivery transition through the established bounded projection deadline. If the
editor acknowledges the target, the same call continues through native-save and
disk proof, awaiting the exact asynchronous disk receipt within the same bounded
projection deadline. If the editor cut advances before that exact proof, or the
target remains unacknowledged, the original durable intent stays retained and
the command fails closed without a disk write, recapture, or substitution of the
newer editor cut for the captured target.

This shipped through the `AGENT_DOC_WRITE_AUTHORITY` rollback flag ladder
(`off → shadow → dual-write → authority → removed`). At the removal rung the
flag, the `WriteAuthorityGate` enum, and the bare-`atomic_write` `off` bypass
were deleted, so routing is now unconditional — there is no rollback flag.
The companion supervisor-host cutover (retiring the out-of-process `agent-doc
start` host in favor of the in-process adapter `supervisor::in_process`, and the
WatchService read-only demotion) is likewise complete; see the filesystem-watch
authority note below.

The editor-plugin filesystem delivery watcher (`#dsqa`/`#pcp7`) is removed.
Plugins receive typed `EditorIntent` values only through the PID-scoped
controller socket and publish accepted/visible receipts through Lazily. There
is no read-only compatibility watcher, startup scan, or second delivery owner.
This removes the race in which an asynchronous file consumer could mutate the
buffer between closeout observation and commit.

Routing a write through the queue re-enters `atomic_write` on the session-actor
owner thread; the thread-local owner-scope re-entrancy guard
(`write_authority::owner_scope_guard`, installed by
`write_queue::run_serialized`) keeps that inner write on the raw path so a routed
write cannot deadlock the document's blocking mailbox. Rolling a gate back is
unsetting the env (or setting `off`), which returns the previous write authority
without losing any committed state. Because the gate is keyed off an env var and
default-`off`, advancing it is an out-of-cycle operator action — never landed by
an agent response cycle persisting through this same `write.rs` path.

Deterministic SimWorld coverage for this authority must model at least:

- a supervisor idle/file-watch write and an agent finalize write submitted
  concurrently for one document, serialized deterministically through the single
  write queue, with finalize never observing a half-applied supervisor write;
- a foreign-supervisor disk write positively attributed by write provenance, and
  a genuine unsaved editor edit (editor ahead of disk) that is NOT misclassified
  as a foreign write and does not fail closed (`live_prompt_drift_after_preflight`);
- a single watcher event stream driving typing/idle classification with no
  duplicate-watcher reconcile race;
- an early-ack decoupling sender liveness from apply latency, and a degraded
  session that routes through file-IPC instead of a raw disk write.

Live IntelliJ/VS Code coverage remains a smoke layer for the editor buffer-report
and apply/ack boundary; the serialization and provenance matrix belongs in
deterministic tests.

## Lifecycle invariants

- A document has at most one non-closed authoritative actor generation at a
  time.
- Generation changes are compare-and-swap guarded by document id and prior
  generation. A stale caller cannot replace a newer generation.
- Same-generation lifecycle updates are compare-and-swap guarded by document id,
  session id, pane id, and generation. A stale supervisor adapter or CLI request
  cannot mark a different owner ready, busy, blocked, or closed.
- Same-generation writes exist and are routine: lifecycle transitions
  (`Starting`/`Ready`/`Busy`/`WaitingInput`/`Closed`), a binding projection onto
  the pane the record already names, the supervisor's harness writeback, stale
  and dead-pane closes, registry prune, and cross-document pane eviction
  within an actor store transaction all commit at the current generation.
  Each of these writes inserts an `actor_transitions` row and
  points `documents.last_transition_id` at it, so that id (`ActorRevision`) is
  the record's write identity (`#syncbindingfence`). Route and sync window corrections
  advance this identity while preserving the last lifecycle transition. A
  lifecycle update to the same binding carries forward the durable window
  (`#predispatchblockedaudit`). A binding writer that
  decides from one read of the actor record and writes later is fenced on BOTH
  the generation and the revision it read
  (`state_store::store_actor_record_fenced_tx`): an owner's same-generation
  `Busy` landing between the decision and the write fails the write with the
  same `generation compare-and-swap failed` error as a generation bump, and the
  writer re-decides against the newer record. The writer's store is the
  document's own (its project's, or for a document with no `.agent-doc`
  ancestor its canonical parent's), never the caller's cwd; a fence read in one
  store says nothing about another (`#syncnorootfallback`). The one write that does not move
  the revision is tmux-router's `update_window_for_entry`, which rewrites only
  `window_id` of a non-closed row: a physical fact that changes no ownership
  decision. Any new writer that changes a row's pane, session, state, or
  generation must go through a transition-inserting path; the
  `every_actor_write_moves_the_revision_and_a_stale_revision_fence_fails` test
  pins the existing paths.
- Controller sweeps that close or delete an actor they judged stale follow the
  same rule (`#controllerclosefence`): the stale-`Starting` close, the
  dead-pane/idle close, the `start_session` stale-alias close, and the
  `#actorprune` delete each decide from one read of
  the record and its `ActorRevision`
  (`state_store::load_actor_record_with_revision_from_db`) and write fenced on
  both (`store_actor_record_fenced_tx`, `delete_actor_document_fenced_tx`). The
  enumeration snapshot only selects candidates; it is never the decision. A
  same-generation commit between the decision and the write (the agent coming
  up `Starting`→`Ready`, an owner's `Busy`, another sweep's close, a start
  re-opening a pruned document) fails the write with the generation
  compare-and-swap error, and the sweep re-reads and re-decides against the
  newer record, at most three times per record before leaving it to the next
  sweep. A now-`Ready` or live actor is therefore kept, not closed as stale; a
  start whose alias came up live in that window is refused; an alias that
  already left the pane is neither re-closed nor counted. Each lost fence logs
  `<caller>_..._fence_lost ... (#controllerclosefence)`. Operator-directed
  writes (`admin reap`/`handoff`, fenced on the operator's observed generation)
  and an owner's own lifecycle, harness, and placement writes are not sweeps and
  keep their generation fence.
- Lazily owns the actor-generation effect (`#implementlazilyowned`). Every
  fenced actor write (store, lifecycle store, `#actorprune` delete) is one
  `lazily::EffectCasCore` epoch whose expected authority is the decision's
  `ActorGenerationAuthority` (generation + `ActorRevision`);
  `agent_doc_sqlite::ledger_cas::ActorGenerationWrite` is its
  `CompareAndApply` adapter, comparing and writing in one IMMEDIATE
  transaction. A moved authority is `Superseded`, writes zero rows, and
  surfaces as the typed `ActorGenerationSuperseded` whose rendering keeps the
  `generation compare-and-swap failed` text (the one classifier is
  `ledger_cas::actor_generation_superseded`, which also recognizes that text
  across the controller IPC channel); a generation regression or SQLite failure
  is a rejection. A writer that re-decides (the controller sweeps, the
  start_session alias close, the post-launch / pre-dispatch / recovered-owner
  binds, start's same-owner generation race) runs through
  `ledger_cas::drive_actor_generation_decisions`: each decision is the next
  epoch, a supersession re-decides from a fresh read until the writer's cap
  (three for sweeps, four for binds, one plus two for start), and no caller
  loops on its own. A route lifecycle write and a window refresh take one
  decision: their supersession is final.
- Lazily owns cross-process owner leases (`#implementlazilyowned`, family 2a).
  The queue drain owner (`queue_drain`), the predecessor-drain slot
  (`predecessor_drain_lease`), and the controller's orphan-drain dispatch slot
  (`queue_orphan_drain_backoff`) are durable owner claims
  (`agent_doc_sqlite::owner_lease_claim`): a `lazily::EffectCasCore` persisted
  in `state.db` and transitioned inside one IMMEDIATE transaction. One grant is
  one epoch with the plan `[Grant, Release]`; its retained `Release` step is the
  ownership. A different holder's grant supersedes it, the same holder's grant
  renews the backend row, and a release completes only the current holder's
  epoch, so a superseded holder never clears its successor. A backoff slot
  admits a grant only once the previous dispatch's interval has elapsed; a
  refused admission writes nothing. `OwnerLeaseWrite` is the `CompareAndApply`
  adapter: it compares the backend row's holder with the epoch's expected
  holder and writes or clears the row only on a match. The backend rows keep
  their scopes, so heartbeat readers (orphan drain, pool heartbeat, idle watch)
  are unchanged.
- Lazily owns a closeout owner's client-side tenure (`#implementlazilyowned`,
  family 2b). The controller's command-plane owner actor still decides each
  closeout-owner claim from the projection; the client side of a claimed
  owner is Lazily's. The capability is minted with one claimed
  `lazily::EffectCasCore` tenure
  (`project_controller::closeout_owner_tenure::CloseoutOwnerTenure`). An
  answered refresh naming another owner (heartbeat `HeldByOther`, a
  mismatched acquisition, or an unreceipted `CycleSuperseded`) records the
  tenure `Superseded`, and every borrow refuses its next durable effect.
  This replaces the shared `lease_lost` `AtomicBool`. Releasing the guard
  receipts the tenure, so a late loss report changes nothing. The
  closeout-owner claim's transport resend (`#netadv3` F4) is one Lazily epoch:
  each send is a claimed attempt, a transport error is `Retryable` and is
  re-claimed after the unchanged backoff, any answer is the receipt, and the
  third failure is a rejection. The turn-fenced frontmatter marks carry the
  expected `TerminalTurnAuthority` into `ledger_cas::append_if_terminal_turn`
  and never degrade to the local path.
- A lifecycle transition decided from projection evidence is fenced on the
  revision too (`#bindingcallersaudit`). The route's `caller=route` lifecycle
  writes (promoting a `Starting` actor it saw at a ready prompt, recovering a
  starting-timeout `Blocked`, marking a `Starting` actor `Blocked` after its
  ready wait timed out) read the record with its revision, write nothing when
  the record no longer matches the one they decided against (same session,
  pane, generation, state, and last transition), and otherwise send the
  revision as `LifecycleRequest::expected_revision`. It travels in the
  `mark_lifecycle` request's structured `diagnostic_payload`
  (`{"expected_last_transition_id": N}`); the controller refuses a mismatch
  before its sequence admission records the request's stamp, and the store
  transaction re-checks it atomically
  (`state_store::store_actor_lifecycle_record_fenced_tx`). A `Ready` landing
  over an owner's same-generation `Busy` would otherwise also release that
  running turn's dispatch receipt. The owner's own transitions (supervisor,
  `start`, the `session` operator commands) keep the generation-only fence:
  they are the evidence, not a decision about it. Within a generation,
  `Closed` is terminal for lifecycle updates. The controller refuses a
  non-closed update to a closed actor before sequence admission, and the
  existing store transaction checks the same rule before any write or
  dispatch receipt settlement. This covers a close committed after the
  controller observed the actor. Explicit binding and generation replacement
  remain separate transitions. A controller that predates the route revision
  payload ignores it and applies the generation-only fence.
- Every accepted command receives a durable dispatch receipt before external
  side effects such as tmux input, supervisor stdin, response write-back, or
  projection emission.
- Queue-head selection and backlog item completion are committed in the same
  closeout transaction as response/cycle terminal state whenever a `do #id`
  item is completed. A response must not claim tracked work was captured or
  completed without the matching backlog mutation in the same committed cycle.
- Actor state transitions are append-only facts in `actor_transitions`; current
  rows are materialized views over those facts for fast reads.
- Navigation-lane cleanup is controller-owned reactive state, not a caller's
  chore (`#ridernavp6gc`, see
  [Session tmux commands](07-session-tmux-commands.md)). The editor surface
  graph publishes the editor installations live on the project into
  `NavigationLaneReconcileGraph` (controller `ProcessScope`) whenever a surface
  joins or retires; a `Computed` derives the lane reconcile request from the
  controller's navigation mode (fixed for its lifetime) and the seen and live
  installation sets, and an `Effect` hands each new request to one worker that
  runs the reconcile and publishes a receipt back into the graph. A retired
  installation is the only liveness evidence that lets the controller close a
  lane; an installation it never saw is treated as live, and `agent-doc gc`
  remains the operator sweep for those.

## Controller process lifecycle

`#supthrash`. The invariants above govern document actors; this section governs
the controller PROCESSES that host them. Model:
`formal/tla/ControllerLifecycle.tla` (checked by `make tla`, with one wedge
config per guard). Pure decisions: `agent_doc_controller::recycle`
(`idle_controller_should_retire`, `live_owned_document_count`,
`HandoffRetryBackoff`); handoff socket naming: `agent_doc_controller::paths`.

State machine, per project root (`launch_mode = lazy`):

```text
            first client (lazy launch)
  Absent ─────────────────────────────▶ Stable(current binary)
    ▲                                     │  install replaces the binary
    │ retire: Idle ∧ quiet ≥ 30 min       ▼
    ├──────────────────────────────── Stale(superseded binary)
    │ retire: Idle ∧ quiet ≥ 60 s         │
    │                                     │ ¬Idle ∧ may_attempt(now)
    │                                     ▼
    │                                 HandingOff ── promoted ──▶ Stable (successor)
    │                                     │
    │                                     │ failed: variant += 1
    │                                     ├── RetryAfter(min(5 s·2ⁿ⁻¹, 10 min)) ─▶ Stale
    │                                     └── Abandon (permanent ∨ n = 6) ─▶ Stable*(keeps
    │                                                 serving; target declined)
    └──────────────── retire (idle tick) ◀──────────────────────────────────┘
```

`Idle(root) ≜ live_editor_endpoints = 0 ∧ open_supervisors = 0 ∧
active_clients = 0 ∧ live_owned_documents = 0`, where
`live_owned_documents` counts actor rows whose state is not `closed`
(`None`, an unreadable store, is never idle). A `managed` controller belongs to
its launcher and never self-retires.

Invariants:

- **L1 — one public controller per root.** Only a promoted controller owns
  `<root>/.agent-doc/controller.sock`; a replacement serves on its private
  handoff socket until promotion renames it over the public path (existing
  `#stuckhandoff2` watchdog and handoff tests).
- **L2 — idle roots are reclaimed in bounded time.** A lazy controller whose
  root is `Idle` reaches `Absent` within the quiet window plus one probe interval
  (60 s), on a stale binary OR on the current one. `closed` actor rows are
  history and never count as ownership. Violated before `#supthrash`: `$HOME`
  reached controller generation 175 and `agent-loop/.agent-doc` generation 361 —
  every install handed an idle controller off to another idle controller because
  their `closed` rows counted as owned documents, and nothing retired a
  current-binary controller at all.
- **L3 — never retire in use.** No retire edge fires while any conjunct of
  `Idle` is false; an in-flight RPC blocks before any evidence is probed.
- **L4 — every retry loop has a variant.** A failed self-handoff advances
  `(target identity, consecutive_failures)`: each failure doubles the delay
  (capped at 10 min) and the count is bounded by 6, after which — or immediately
  for a permanent failure such as a `sun_path` overflow — the controller abandons
  the request, declines the current on-disk identity, and keeps serving. A
  success, a further install, or an explicit operator request resets it.
  Violated before `#supthrash`: 104,411 failed handoffs in six days on
  `editors/jetbrains`, and one spawned-and-immediately-dead replacement process
  every ~5 s on `monsterrodholders-dev`.
- **L5 — a handoff socket fits whenever the public socket fits.** The private
  socket is `controller-handoff-<pid>-<gen>.sock` when that fits `sun_path`,
  otherwise the same-directory compact `h<pid:5 base36><gen base36>.sock`, which
  for every Linux pid and generation < 36⁴ is no longer than `controller.sock`.
  `agent-doc gc` reaps both forms by embedded pid.

- **L6 — a pending client is served without waiting out the idle tick
  (`#flakyreceipthelpers` accept wake).** The serve loop accepts nonblockingly so its idle
  tick can run maintenance at a fixed `CONNECT_POLL` (50 ms) cadence, but the
  wait between ticks polls the listener fd and returns as soon as a client is
  pending; a listener in an error state falls back to the plain sleep, so the
  loop cannot spin. Maintenance keeps its cadence under a connection burst: a
  wake that arrives before the next tick is due serves the client and waits out
  only the tick's remainder. Violated before: the wait was an unconditional
  `sleep(CONNECT_POLL)`, so every RPC paid up to 50 ms of accept latency twice
  (`connect_or_launch`'s `status` probe opens its own connection), closeout
  phases measured as exact multiples of ~100 ms, and a four-invocation
  `finalize_integration` test took 64 s unloaded (6.8 s after) and approached
  the 180 s nextest ceiling under load. The in-process test actor
  (`start_state_actor_for_tests`) uses the same wait.
- **L7 — a cross-project sweep never initializes another project's ledger
  (`#flakyreceipthelpers` foreign bootstrap read).** `reap_orphaned_preparing_controllers_all_projects`
  (every preflight's auto-gc) reads each foreign root's controller bootstrap
  through a read-only open (`read_foreign_bootstrap` /
  `load_controller_bootstrap_json_read_only`) that never creates, migrates, or
  runs retention on that root's `state.db`; a missing database or bootstrap
  table reads as no bootstrap. Only an actual reap may touch the foreign root.
  Violated before: the sweep used `open_state_db`, whose first open in each
  process runs the full `state_events` retention pass, so every short-lived CLI
  in any project ran retention over every root that had a `preparing`
  controller (one ledger was 380 MB), and a test project's CLI wrote the
  operator's real ledgers.
- **L8 — a controller closes only descriptors it proved it inherited
  (`#statedbfdclobber`).** `main` first calls
  `agent_doc_controller_io::inherited_fds::capture_process_entry_fds()`, before
  it starts a thread or opens a file. That call records each descriptor above
  stderr with the device and inode it names, and reopens a closed fd 0-2 onto
  `/dev/null`. `controller serve` then closes only snapshot entries that still
  name the same file. The snapshot is consumed, so no entry is closed twice.
  Without a snapshot, nothing is closed. Stdio is never closed. Violated
  before: `run_serve` listed `/proc/self/fd` and closed everything above
  stderr. With `AGENT_DOC_LOG` set, that list held the debug-log file that
  `init_tracing` had already opened and given to the `tracing_appender`
  worker thread, which is why every controller logged
  `controller_serve_inherited_fds_closed count=1`. SQLite's next open reused
  that number. When the worker ran late (under load), its queued
  `agent-doc tracing initialized (filter: debug)` line landed at offset 0 of
  `state.db`, and every later open failed with `file is not a database`. This
  hit the operator's real ledger twice during controller replacement, and it
  caused the `complete_idle_queue_slash_command_head_consumes_and_commits`
  flake (2/300 under load). In that test, the debug log was 0 bytes and the
  first 104 bytes of `state.db` were the tracing line. Regression:
  `inherited_fds::tests` replays the interleaving in a fresh process, with a
  negative control that runs the old policy and reproduces the production
  bytes.
- **L9 — a launcher marks descriptors close-on-exec, never closes them before
  exec (`#execfailpipe`).** The detached controller launch
  (`close_inherited_fds_on_exec`, used by `launch_detached_at` and
  `launch_detached_via_helper`) starts a new session in `pre_exec` and then
  marks every descriptor above stderr `FD_CLOEXEC`, through
  `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)` on Linux 5.11+ and an `fcntl`
  loop below the fd limit elsewhere. A successful `execve` still drops every
  launcher descriptor, so a descriptor an editor leaked without `CLOEXEC`
  never reaches the controller. A failed `execve` leaves std's own
  exec-failure pipe open, so `spawn()` returns the real errno and the
  launch-ENOENT retry (`#ctrlrespawnenoent`) runs while `make install`
  replaces the binary. Violated before: the hook closed every descriptor from
  3 up to the fd limit, which included that pipe. An exec of a missing or
  non-executable binary returned `Ok(child)`, the child aborted writing to the
  dead pipe (SIGABRT, core dumped), and the retry loop never retried. A
  launch that raced an install looked like a controller that started and
  died. Regression: `project_controller::rpc::tests` checks that ENOENT and
  EACCES come back as spawn errors, drives the retry loop through the real
  hook against a binary that appears on the second attempt, and checks that a
  non-`CLOEXEC` sentinel descriptor reaches `sh` without the hook (negative
  control) and does not reach it with the hook or with the `fcntl` fallback.

Known open hazard (not changed by `#supthrash`): a route-owned supervisor on a
superseded binary defers its re-exec until a turn boundary
(`supervisor_binary_stale_recycle_deferred reason=await_turn_boundary`). If the
turn never closes, the deferral is unbounded — a supervisor on 0.35.460 was
observed still deferring on 2026-10-10. Bounding it requires a turn-level
timeout and is tracked separately.

## Dispatch API

The dispatch actor exposes a small real-time API:

- `SubmitCommand`: validate and enqueue prompt-bearing work, operator commands,
  queue continuations, closeout repair, or projection repair.
- `QueryActor`: return the authoritative actor record, generation, state,
  supervisor lease summary, queue head, and recent failed guard.
- `QueryDispatch`: return receipt status, stage, accepted/rejected reason,
  target actor, and proof requirements.
- `QueueControl`: pause, resume, reorder, promote, gate, or drain document queue
  work through the same queue transaction path used by closeout.
- `AdminControl`: restart supervisor adapter, close stale actor, force handoff,
  clear projection errors, or run scoped doctor/repair operations.

Dispatch results are typed as `Rejected`, `Accepted`, `Queued`, `Running`,
`Completed`, or `Blocked`. A pane-input acceptance is not a completed dispatch;
proof scope must still distinguish accepted-only delivery from dispatch-start
proof. The current controller authorization API persists each dispatch decision
as a `dispatch_attempts` receipt before returning: responses include
`receipt_id`, `status`, `stage`, `accepted_stage`/`failed_stage`, `proof_scope`,
and `dispatch_start_proven`. Rejected and blocked decisions must also commit
their receipt before the caller sees the rejection.
Queue-blocked dispatches also attach non-sensitive proof fields to the receipt
diagnostic payload and route error: active queue head byte count/hash and, when
the caller names a harness, the harness trigger byte count/hash. The controller
must not persist raw prompt text for this proof path.

A receipt is promoted to `Running` when its turn is **observed to start**, and
only a started turn is consumed by the next actor `Ready`; an unobserved receipt
is held for a bounded pre-turn grace so a lost trigger cannot wedge the
coalescing gate. Turn start has two independent observations, and the second is
authoritative for routes the first cannot see:

- the actor lifecycle edge — a `Busy` transition whose `caller` is `dispatch`.
  Only the two supervisor-side dispatch paths emit it (the idle-watch auto
  trigger and the supervisor IPC inject). It is a diagnostic label, not a
  receipt.
- **the turn's own preflight.** `#preflightinbinary` runs preflight in the binary
  for the arriving prompt, so a `preflight_started` cycle IS the dispatched turn
  starting, on every harness and every route. The route dispatch paths submit
  directly to a pane and never transition the actor, so before this observation
  existed their receipts were never promoted and every one of them waited out the
  full pre-turn grace.

The two are additive and idempotent: whichever is observed first promotes, and a
promotion with nothing open is a no-op. Neither may release a receipt whose turn
has not been observed — "the actor is idle" covers pre-turn idle as well as
post-turn idle, and collapsing them releases a receipt before its own turn runs.

## Admin API

The admin API is controller-backed and sufficient to manage the actor pool
without direct sidecar edits:

- list actors by project, document, state, harness, pane, generation, and age;
- inspect one actor with current lifecycle state, supervisor lease, queue head,
  dispatch receipts, projection lag, and last transition;
- `admin list`, both dashboard projections, and `admin inspect` expose a
  `supervisor_pid` only from the supervisor lease whose document and generation
  match the actor row. A session-registry pane/controller PID is never labeled
  as a supervisor PID; for a stable actor generation all three views agree on
  the lease PID (or all omit it when no matching lease exists). Formally, for
  actor key `(d, g)`, `ListPid(d,g) = DashboardPid(d,g) =
  InspectLease(d,g).supervisor_pid`, and every term is derived from the lease
  selected by `document_id = d AND generation = g`;
- list and inspect supervisor adapters, child PIDs, sockets, readiness evidence,
  proof gates, and recent restart/clear attempts;
- pause/resume queue draining for a document or project;
- close or reap stale actors with a typed reason and compare-and-swap guard;
- force a manual handoff only when the caller provides the observed generation
  and the command records supersession provenance;
- trigger projection repair or doctor checks without changing actor ownership;
- stream controller health, projection lag, and dispatch metrics for editor
status surfaces.

The controller exposes `admin_operation` as the durable receipt target for
admin-class commands such as `start`, `sync`, `session status`, `repair`,
`preflight`, and `write`/`finalize` as they migrate off sidecar-first paths. The
request records an operation kind, optional document id, typed status, and
diagnostic payload in `admin_operations`, then returns the receipt id to the
caller.

## SupervisorHandoff State Machine

A true red/green supervisor replacement must be owned by the project controller
as a `SupervisorHandoff` state machine. The existing route-owned supervisor
`execve` hot reload remains the default restart path because it preserves the
live child and pty without cross-process fd transfer. The handoff state machine
only applies when CP starts a separate replacement supervisor process.

States:

- `Idle`: no handoff is active.
- `LaunchingStandby`: CP launches a fresh supervisor on a private socket.
- `ProbingStandby`: CP verifies standby freshness, capabilities, and health.
- `AwaitTurnBoundary`: standby is healthy but fenced; old supervisor is still
  authoritative until `prompt_visible && !turn_active`.
- `PromotingLease`: CP compare-and-swap promotes the supervisor lease and
  generation at the turn boundary.
- `TransferringOwnership`: promotion committed; the new supervisor may adopt
  child/pty ownership.
- `StoppingOld`: ownership transferred; CP stops the old supervisor generation.
- `Complete`: the new supervisor owns the lease and child.
- `RollingBack`: pre-promotion failure or abort; terminate standby and keep the
  old supervisor active.
- `BlockedPostPromotion`: promotion committed but ownership transfer or stop
  failed; require repair instead of automatic rollback.

Transitions:

- `Idle` + `RequestAccepted` -> `LaunchingStandby`, action `LaunchStandby`.
- `LaunchingStandby` + `StandbyStarted` -> `ProbingStandby`, action
  `ProbeStandby`.
- `ProbingStandby` + `StandbyHealthy` -> `AwaitTurnBoundary`, action
  `WaitTurnBoundary`.
- `AwaitTurnBoundary` + `TurnBoundaryReached` -> `PromotingLease`, action
  `PromoteLease`.
- `PromotingLease` + `PromotionCommitted` -> `TransferringOwnership`, action
  `TransferChildOwnership`.
- `TransferringOwnership` + `OwnershipTransferred` -> `StoppingOld`, action
  `StopOldSupervisor`.
- `StoppingOld` + `OldSupervisorStopped` -> `Complete`, action
  `CompleteHandoff`.
- Any pre-promotion standby failure, failed promotion, or abort -> `RollingBack`,
  action `RollbackStandby`.
- `RollingBack` + `RollbackComplete` -> `Idle`.
- Any post-promotion standby failure or abort -> `BlockedPostPromotion`, action
  `EscalateRepair`.

Invariants:

- The old supervisor remains the only authoritative child/pty/session-socket
  owner through `PromotingLease`.
- The supervised pane identity is stable across replacement. The standby/new
  supervisor must inherit the active actor record's `pane_id`; it must not
  rediscover the controller caller's current pane or bind a fresh pane unless an
  explicit attach/new-pane actor transition is part of the handoff.
- A standby supervisor must not read/write the child pty, dispatch queue work,
  heartbeat as the active lease, or write the session document before
  `PromotionCommitted`.
- CP promotion is compare-and-swap guarded by document id, observed old
  generation, standby generation, and private standby socket identity.
- Automatic rollback is allowed only before lease promotion. After promotion,
  ambiguous ownership is repair-only so two supervisors cannot race the same
  child or session state.

Controller queue state is stored in SQLite rather than loose marker files:

- `queue_heads`: document id, queue name, actor generation when known, head id,
  prompt text, state, priority, selected timestamp, and updated timestamp;
- `queue_controls`: document/project scope, paused/resumed/draining state,
  operator reason, linked admin operation receipt id, actor generation, drain
  target item id, lease expiry, and updated timestamp. A drain remains effective
  past its nominal lease while its target is present or its same-generation
  actor is live. At an idle boundary it retires when the lease expires; actor
  generation replacement retires it immediately. Legacy rows with no structured
  target/generation migrate through the same conservative rule (live actor keeps
  the fence, idle expired row is stale). A pause has no lease and survives
  restart/generation replacement until explicit resume;
- `queue_backpressure`: document id, actor generation when known, rejected or
  blocked command kind, capacity class (`queue_full`, `queue_paused`,
  `actor_busy_draining`, etc.), reason, linked dispatch receipt id, and
  timestamp.

Actor inspection responses include the current queue head/control state and
recent typed queue backpressure receipts, alongside dispatch/admin receipts and
projection diagnostics. Queue-control inspection returns the retained audit
state plus `effective` and an explicit effectiveness reason (for example
`drain_generation_superseded` or `legacy_drain_lease_expired_at_idle`), so a
stale drain is visible without being mistaken for an admission fence. They also
join reliable-sync editor liveness with the
controller relay hub as `editor_replica`: `detached`, `attached`,
`registration_missing`, `orphaned_replica`, or `membership_mismatch`, plus both
counts and a remedy for unhealthy states. Actor `state=ready`, controller binary
freshness, and `projection_lag=false` are not evidence that an open editor has a
write-capable replica. Text output must show the same status and counts as JSON.

Editor integrations use the same controller contract through the C ABI
`agent_doc_admin_inspect_json`, `agent_doc_admin_queue_control_json`,
`agent_doc_admin_reap_json`, `agent_doc_admin_handoff_json`, and
`agent_doc_admin_repair_projection_json` wrappers. Each wrapper returns an
`FfiJsonResult` containing the same JSON inspection or typed admin receipt
envelope as the CLI `--json` form; null or empty optional string arguments mean
"not supplied", and optional generation guards use `-1` for "none". Editor
plugins must not infer ownership or mutate sidecars around these wrappers.

`agent-doc admin dashboard` surfaces controller inspection diagnostics in
addition to fleet list/detect rows. Text and JSON dashboard output include the
effective queue control state, the latest typed queue pressure class, and
projection lag per actor. Queue pressure and projection lag flag the row so
operators and editor status surfaces can distinguish backpressure/projection
problems from generic busy-pane failures.

The first controller-backed mutating CLI surface is:

- `agent-doc admin inspect <document|--session <id>|--pane <pane>> [--json]`;
- `agent-doc admin queue pause|resume [document|--project-root <root>]`;
- `agent-doc admin queue drain <document> [--until-id <id>]`;
- `agent-doc admin reap <document|--session <id>|--pane <pane>>
  --observed-generation <n> --reason <text>`;
- `agent-doc admin reap --all-stale [--idle-for <Ns|Nm|Nh|Nd>]
  [--reason <text>]` closes dead-pane actors and, when the explicit idle policy
  is supplied, actors whose newest actor transition or document write is older
  than the threshold. The age predicate is independent of tmux availability,
  so parked live panes can be reclaimed without a hand-built PID list. Before
  closing an idle live-pane actor it drives the existing verified supervisor
  self-kill/force-kill path; a refused self-ancestor or failed kill keeps the
  actor open rather than allowing the supervisor heartbeat to recreate it;
- `agent-doc admin handoff <document> --to-pane <pane>
  --observed-generation <n> --reason <text>`;
- `agent-doc admin repair-projection [document] --projection all|actors|sessions|layout`.

Document-scoped mutating operations that target an existing actor require the
caller's observed generation. Missing or stale generations return an
`admin_operations` receipt with `status=rejected`, `failed_stage`, and the
current generation; they do not mutate queue controls, actor bindings, or
projections.

`agent-doc controller status` must expose the controller-owned runtime shape in
its `control_plane` JSON field. That field identifies the project-scoped
single-process model, the controller IPC external boundary, `.agent-doc/state.db`
state authority, compatibility-only projection authority, and role snapshots for
the dispatch actor, store actor, per-document session actors, supervisor
adapters, and projection workers. Store role snapshots include per-category
SQLite counts for actor documents, lifecycle transitions, supervisor leases,
dispatch receipts, queue heads, queue controls, queue backpressure, document
cycles, tracked-work mutations, projection diagnostics, admin operations,
crash-recovery markers, and layout state.
`agent-doc controller status` and `agent-doc admin inspect --json` must also
include a `freshness` object that compares running controller/supervisor binary
inodes against the installed agent-doc binary inode when the platform exposes
that proof. `admin inspect` includes the route-owned supervisor process when the
target actor has a supervisor lease. Non-JSON inspect output summarizes the same
state as `freshness=controller:<state>,supervisor:<state>`.

Every controller RPC request stamps the caller's complete binary identity as
skew-safe optional JSON metadata. A `stale_controller_replacement` shutdown is
accepted only when that identity is directionally newer than the controller's
bootstrap identity: a higher dotted release version, or a later executable
mtime for a same-version reinstall. An older caller adopts a newer controller.
The controller must not judge replacement freshness only from its own
process-local executable, because that identity necessarily still matches the
old bootstrap and would otherwise refuse every legitimate installed successor.

Supervisor auto-install (`AGENT_DOC_SUPERVISOR_AUTO_INSTALL` /
`agent_doc_supervisor_auto_install`) is a dogfood-only lifecycle policy. The
idle supervisor may run `make install` only when the served document is an
agent-doc dogfood session document: a document inside the agent-doc source checkout, under
`tasks/agent-doc/`, or one of the legacy agent-doc task documents. A sibling
project session in the same superproject, such as
`tasks/professional/sampleportal.md` or `tasks/software/lazily-rs.md`,
must not resolve `src/agent-doc` as its auto-install crate root even when the
env/frontmatter/project auto-install knob is truthy.

Read-only admin calls may be served from the in-memory snapshot when the result
includes the snapshot generation/version. Mutating admin calls must enter through
the dispatch actor and produce receipts.

## Crash and restart

- Startup rebuilds the in-memory actor map from SQLite, not from JSON
  projections.
- Open dispatch receipts are reconciled before accepting new work. Receipts with
  no external side-effect proof may be retried idempotently; receipts with
  ambiguous side-effect proof become `Blocked` with a repair action instead of
  being replayed blindly. Once the exact `dispatch_receipt_reconcile` crash
  marker is durable, terminal accepted-only/start-unproven receipt rows are
  deleted in bounded batches. The marker remains the audit record, and later
  controller generations must not replay or recreate the compacted receipt.
- Supervisor leases carry heartbeat timestamps and child identity. A live child
  with a matching fresh lease may be reattached; a stale lease is closed or
  marked blocked according to the same startup/ready guards used by route.
- Projection workers resume from the newest committed generation and coalesce
  redundant writes. Projection lag is diagnostic; it is not actor authority.
- If the controller crashes after committing state but before emitting JSON or
  logs, restart must emit the missing projections from committed SQLite state.
- If the controller crashes before committing a response closeout, the durable
  response capture and cycle state decide repair, and the queue/backlog state
  must remain unadvanced.
- On controller generation restart, startup runs a bounded recovery sweep before
  accepting new requests: it reloads actor memory from SQLite, reconciles fresh
  supervisor leases as reattached or stale, records retryable/blocked dispatch
  receipt recovery markers based on side-effect proof scope, emits
  cold recovery projections only when explicitly requested, and records open
  closeout cycles as preserved without advancing queue or backlog rows.

## Backpressure

- Dispatch queues are bounded per document and per project.
- Prompt-bearing work for a busy document is queued ahead of lower-priority
  automatic backlog work when it is an explicit user/editor dispatch.
- Background projection/log/metric workers use coalescing queues so slow I/O
  cannot make route/start/session-clear wait on JSON or ops-log writes.
- When queues are full, the controller returns a typed backpressure rejection
  with the actor id, queue depth, oldest receipt age, and the admin command that
  can pause, inspect, or drain the work.
- When a durable queue control pauses a document or project, dispatch must return
  `Blocked` with `failed_stage=queue_paused`, persist the dispatch receipt, and
  add a `queue_backpressure` row before any external input is sent. When a
  document is draining and the actor is not ready, dispatch must return
  `failed_stage=actor_busy_draining` through the same receipt/backpressure path.
  "Ready" is the durable actor record, written by the owner: the gate accepts
  no route-supplied pane evidence, and a stale `Busy` drains once the
  supervisor's `idle_pane_reconcile` lands (`#drainbusymask`).
- Controller dispatch admission also observes the authoritative pane's
  harness-specific active-turn cue before creating an accepted receipt. A live
  cue returns `Blocked` with `failed_stage=actor_turn_busy`; its age never makes
  it safe. This controller-owned fence is the final check before route input,
  so a stale `Ready` projection cannot inject into a long-running turn even if a
  route-side probe raced it.
- An explicit operator reopen (`managed_reopen` or `dispatch_only_reopen`,
  Run Agent Doc) that meets a live owner-turn cue is the exception
  (`#steercoalesce`). The controller accepts that invocation as one steering
  request (`accepted_stage=operator_steering`, `result_status=completed`, no
  trigger) instead of `actor_turn_busy`. A later operator reopen, while that
  receipt is still the latest unfailed dispatch for the generation, coalesces:
  the RPC succeeds with `accepted_stage=operator_steering_coalesced` and an
  audit row `failed_stage=steering_coalesced`, and route must not type a second
  trigger. Permission prompts and any other non-turn blocker stay
  `actor_turn_busy`. Automated command kinds stay `actor_turn_busy` too. The
  steering row is `completed`, so it does not pin in-flight trigger
  backpressure after the pane is idle.
- Agent-prompt items for that same running turn (a hookless pool refill
  paste) and the steering prompt are one follow-up (`#steercoalesce`). The
  first composer submit is the compact steering reference. A later pool
  snapshot or steering diff updates that reference's payload and does not
  Enter another queue row while the reference is unconsumed. Claimed-row
  cancellation is unchanged.
- When current Codex pane input is in history search, dispatch refuses with `unblocker=cancel_pane_history_search` and directs the operator to press Escape in the pane before retrying Run Agent Doc. The history-search outcome takes precedence over the busy-disregard annotation. When an existing route explicitly allows interrupt recovery, current pane evidence can authorize one Escape followed by a readiness probe.
- When the session document records `dispatch=actor_turn_busy` in `<!-- agent-doc:blocker-disregard ... -->` (`#blockerdisregard`) and the pane reason does not contain a permission prompt, a live `actor_turn_busy` cue still returns `Blocked` and still does not inject, but its user-facing outcome is `queued_behind_owner` / `wait_for_owner_turn_to_drain` (the same fields as `actor_busy_draining`) instead of `resume_or_clear_queue_control`. Permission prompts, current history search, a deliberate `queue_paused` pause, and `actor_turn_observation_unavailable` keep their own outcomes.
- That pane observation is bounded and load-aware (`#recoverableautoretry`,
  `#ctlprobeloadbudget`). Only a tmux *timeout* is re-read (any other capture
  error is an answer and fails closed at once), at most three reads, each read
  doubling the previous budget: 250ms -> 500ms -> 1s on an unloaded host. The
  budget scales linearly with the measured per-core 1-minute load average
  (`getloadavg` / available CPUs) when that exceeds 1.0, up to 4x, and the sum
  of every read's budget never exceeds a hard 3s ceiling, charged from granted
  budgets rather than a wall clock, so a wedged tmux server still fails closed
  inside the 5s dispatch RPC deadline. Load changes only how long the
  controller waits for tmux; it never changes what a capture means: a live-turn
  cue still refuses with `actor_turn_busy`, and a pane that every read failed
  to capture still refuses with `actor_turn_observation_unavailable` (the
  ops log records `controller_dispatch_pane_capture_unavailable` with the load
  sample and budget). An unavailable sample keeps the unloaded budget.
- Every pane observation that reached tmux leaves one ops-log line, so the 4x
  scale and the 3s ceiling are tuned from measured latency, not a model
  (`#ctlprobelatencytelemetry`). A read that came back, whether the pane proved
  idle or busy, logs `controller_dispatch_pane_capture_read`; the refusal above
  carries the same fields: `load_avg_1m`, `online_cpus`, `load_scale_permille`,
  the granted `base_ms` / `cap_ms` / `total_ms`, `reads` (timed-out reads
  included), `last_read_ms`, and `elapsed_ms`. The timings are wall time around
  each read: they include spawning the tmux client and the bounded capture's
  5ms poll, so a read reports a floor near 5ms, and `elapsed_ms` may exceed
  `total_ms` because the ceiling is charged from granted budgets. `elapsed_ms`
  is what the 5s dispatch RPC deadline actually pays.
- A redundant in-flight re-dispatch (an identical dispatch for the same cycle is
  already accepted and unconsumed) is coalesced: the controller records the
  `coalesced_in_flight` receipt and suppresses the re-send so the routed trigger is
  never piled into the busy pane. Because the requested work is already in flight,
  this is a benign dedup, not a failure — route callers must recognise the coalesce
  (it carries the stable `failed_stage=coalesced_in_flight` marker across the IPC
  boundary), skip the re-send, and report deduped-success on the already-running
  dispatch pane rather than surfacing an exit-1 to the operator (`#qflood2`). An
  explicit operator dispatch is never coalesced with an in-flight trigger
  receipt. Pending live-turn steering is the separate `#steercoalesce` fold
  above, not this in-flight dedup.

## Migration gates

- Shadow mode writes the SQLite controller state beside existing JSON behavior
  and reports drift.
- Dual-write mode treats SQLite writes as required while still emitting JSON
  projections for compatibility.
- Read-switch mode makes route/start/sync/operator commands read SQLite first
  and JSON only as a projection fallback when no controller record exists.
- Authority mode removes JSON fallback from normal ownership decisions and
  leaves JSON for compatibility and diagnostics only.
- Removal mode deletes obsolete direct JSON writers after SimWorld, CLI, and
  live tmux coverage prove the controller path for all supported harnesses.

Every gate must have a rollback flag that returns the previous read authority
without losing committed controller rows.

## Verification obligations

Deterministic SimWorld coverage must model at least:

- concurrent route/start/sync/clear commands racing on the same document;
- stale session id, pane id, and generation rejection;
- busy actor queueing and queue-head promotion;
- response closeout plus backlog completion in one transaction;
- controller crash before and after SQLite commit;
- projection lag and projection write failure;
- supervisor heartbeat loss and reattach;
- admin handoff, stale actor reap, queue pause/resume, and projection repair;
- Codex, Claude Code, and OpenCode dispatch proof differences;
- concurrent supervisor and finalize disk writes serialized through the single
  document write queue, with provenance-attributed foreign writes and a genuine
  unsaved editor edit that is not misclassified (see Document write and watch
  authority).

CLI integration coverage must prove the same controller API is used by `route`,
`start`, `sync`, `session status`, `session clear`, `session restart`, `repair`,
`preflight`, and `write/finalize` closeout paths. Live tmux coverage remains a
small smoke layer for the external pane boundary; the state-machine and
concurrency matrix belongs in deterministic tests.
