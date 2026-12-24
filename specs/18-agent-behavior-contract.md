# Agent Behavior Contract

`#agentbehaviorcontract`

agent-doc owns a behavior contract for the agent. The contract is one catalog.
Every supported harness is judged by that catalog and receives the same
verdict and the same enforcement prompt. Last-mile delivery may differ. The
catalog is expected to grow.

## Catalog

The policy owner is the `agent-doc-behavior-contract` crate. Call sites gather
facts and deliver the checker's result. They do not re-derive on-task,
stay-active, or subagent-liveness. Subagent facts come from the stall watch.
The contract does not classify workers.

| Id | Obligation |
| --- | --- |
| `on-task` | Work the assigned task until it is done or a concrete blocker is reported. Do not switch to other work while it is assigned. |
| `stay-active` | Stay active on the open turn. Do not sit idle, hang, or get stuck for any reason. A blocker is named, with the next step, in the same turn. |
| `subagent-liveness` | When a running subagent is stalled or dead, continue that worker, or release it and dispatch a fresh generation, before any other work. |

A catalog row without a registered check fails closed. Adding an obligation
means adding the row and a check arm that returns a hold or a reason. The
guidance text tells the agent the list is not closed.

The check period is 120 seconds, the same budget as an untouched open cycle
(`STALLED_CYCLE_RESOLVE_SECS`). That budget is the silence threshold. It is
not a reason to kill a live first response, and it is not the idle-supervisor
poll interval.

## Evidence

- An assignment is the open cycle's `queue_task_id` when that value normalizes
  to one task id (a leading `#` is stripped; the id is lowercase letters,
  digits, `-`, and `_`). A sentence is not an assignment.
- Focus is off-task only when the caller supplies a structured focus id that
  normalizes and differs from the assignment. The checker may also be handed
  the prompt text and the queue text; a `#` token in either is not a focus
  id, and call sites do not scrape those tokens out of prompt or queue lines.
  Unknown focus, including a missing id or a value that does not normalize,
  stays on-task.
- `on-task` also fails when an assignment exists and the turn is quiet or
  stuck: the assigned task is not being worked.
- Quiet means the caller proved a turn boundary, nothing is in flight, the
  cycle is open, `updated_at` is set, and the age is past the check period.
  Age alone is not quiet. A live generation that has not reached a boundary
  is not quiet.
- Stuck means the open cycle is stalled before any response capture
  (`stalled_before_response_capture_cycle` at the check period): still
  `PreflightStarted`, no capture, nothing in flight, and older than the
  period. A tool that just ran is progress, so quiet and stuck do not fire
  on that check. A proven other focus still fails `on-task`.
- No assignment and no stuck or quiet proof holds `on-task` and `stay-active`.
  A closed cycle holds both.
- `subagent-liveness` fails when the caller passes one or more workers the
  stall watch (`#subagentstallwatch`) already classified as stalled or dead.
  Each fact's step is that watch's next step. Progressing and unknown workers
  are not facts, so a worker with no transcript and a live owner holds.
  Elapsed time alone is not a violation. An empty step still fails closed.
- A coordinator tool call, in-flight work, or a closed cycle does not clear
  `subagent-liveness`. The worker's own evidence does, by leaving the fact
  list.

When any obligation fails, enforcement is one paragraph. It names every failed
id, names the assigned task when there is one, and tells the agent to resume
that task now: do not switch tasks, do not sit idle, and do not ask to be
reminded. When `subagent-liveness` failed, the paragraph also quotes each
stall-watch step and says to do those steps before any other work, without
asking the operator. The paragraph does not name the harness.

## Where agent-doc checks

1. **Preflight.** Every harness's preflight JSON carries `behavior_contract`:
   the catalog, the guidance, the check period, and `enforcement` when a check
   failed. Preflight itself is work, so quiet-at-boundary does not fire there.
   A stalled open turn still attaches enforcement. `Default` output omits the
   field so older fixtures stay unchanged.
2. **Session-check.** When enforcement is present, session-check prints
   `[session-check] behavior-contract: …` on stderr. The exit code is
   unchanged. A cycle that cannot be loaded holds.
3. **Owner tool boundary.** After the other owner PostToolUse checkpoints, a
   failed check is additional context. A tool call counts as progress for
   `on-task` and `stay-active`. A stalled or dead subagent still fails
   `subagent-liveness`. A subagent tool call stays silent (`#steerowneronly`).
4. **Idle supervisor.** On the existing empty-preflight cadence (only while a
   cycle is open), the watch evaluates the contract. It logs
   `behavior_contract_violation` when the delivery epoch changes. It types the
   prompt only when the pane is at a real turn boundary, no queue head is
   waiting, the document is claimed, and that harness's idle delivery is a
   supervisor trigger. The existing draft guard still refuses a non-empty,
   busy, or unfocused composer. Cursor has no route-owned composer; the check
   is logged and not typed. The check is not part of the empty-preflight
   reclaim probe and does not abandon a cycle.

The same violation is delivered once per check-period epoch, not on every
poll. A later hold clears the epoch so a new violation can be delivered.

Codex receipt is stronger than a composer echo. At a turn boundary, a prompt
the Codex hook ledger has already received is not typed again and is not
submitted again while the composer still shows that text. A refused admission
is logged with the hook's reason and is distinguished from text still awaiting
submission. `no_changes: true` is a completed admission. A wrapped draft that
is only that prompt, and that the ledger has not received, is submitted once,
with Enter and without retyping. A different draft is not typed onto. The two
prompts are not injected into the same composer at once. An empty composer is
a new delivery. A later idle-queue head still submits `agent-doc <FILE>`. A
later stay-active epoch still sends its reminder. A receipt from a head that
was just submitted counts for that head only, so a later head is not skipped.

## Pan-harness conformity

Supported harnesses are `claude`, `codex`, `opencode`, `grok`, and `cursor`.
The same facts produce the same verdicts and the same prompt on each label.
`deliver_behavior_contract` attaches that prompt to the harness's existing
busy and idle steering paths and does not rewrite it. An unknown harness name
uses the Claude delivery path, matching steering. A named idle gap (Cursor)
is a gap, not a silent skip.

Busy delivery is the PostToolUse hook where the harness has one, and poll or
command boundaries (preflight, session-check) where it does not. Idle delivery
is the supervisor trigger where a route-owned pane exists.

## What this does not do

The contract does not release, freeze, or free a worker slot, and it does not
retire an open cycle from the idle watch. A stalled or dead subagent fails
`subagent-liveness`; the agent runs the stall watch's next step. The watch
still does not perform that step. A false empty-composer
boundary can still submit once per epoch, which is the same risk as queue
auto-trigger; the draft guard is the mitigation. Guidance in the contract is
self-contained: an agent in a user project does not need this spec file to
know what to do.
