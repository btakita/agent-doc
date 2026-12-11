# Tags and opening-marker attributes

This page is the user-facing reference for agent-doc's Markdown comment
protocol. It covers document components, response patch blocks, queue and
status attributes, and the markers written by agent-doc itself.

## Component syntax

A component is a paired HTML comment whose body remains ordinary Markdown:

```markdown
<!-- agent:status -->
Ready.
<!-- /agent:status -->
```

The opening marker is `<!-- agent:NAME [ATTRIBUTES] -->`; the closing marker
is `<!-- /agent:NAME -->`. A name must match
`[a-zA-Z0-9][a-zA-Z0-9-]*`. The close name must match the open name.
Components may nest, but the markers must be balanced and properly nested.
An opening marker may follow any ATX heading on the same line, such as
`## Run <!-- agent:run priority subagents -->` or
`## Queue: Main <!-- agent:run id="main" -->`; the heading text need not match
the tag name and is not part of the component body. Nothing but whitespace may
follow the marker, and closing markers remain standalone.

Opening attributes are separated by whitespace. A value without spaces may be
unquoted; use matching single or double quotes for a value containing spaces:

```markdown
<!-- agent:run id=release preset="#build #publish" -->
<!-- /agent:run -->
```

Marker-shaped text in inline code or a fenced code block is prose, not
protocol. Quote examples in backticks or a code fence.

## Built-in components

These names have built-in semantic behavior. New repeating work should use
`loop`; `queue loop` (and `run loop`) remain compatibility spellings. `pending`
is the legacy alias for `backlog`.

| Component | Ownership and purpose |
|---|---|
| `agent:exchange` | Shared conversation history and the normal response destination. Changes can start a turn. Template responses append by default. |
| `agent:run` | Binary-managed runnable prompt queue. Queue item syntax, claims, dependencies, scheduling, and consumption apply. |
| `agent:loop` | Repeating runnable prompt queue. It implies an unbounded loop; add `loop=N` for a finite number of passes. Legacy `agent:queue loop` and `agent:run loop` markers behave identically. |
| `agent:backlog` | Granular tracked-work source. Use backlog operations instead of replacing its whole body. |
| `agent:pending` | Legacy alias for `agent:backlog`. |
| `agent:review` | Granular tracked work waiting at an external or operator review gate. |
| `agent:icebox` | Granular tracked work parked outside the runnable backlog. |
| `agent:done` | Completed-work archive, inline or redirected with `archive`. |
| `agent:status` | Current status projection. It may contain ordinary status prose and protected binary-owned operational lines. |
| `agent:recap` | This turn's recap. While the turn is in progress the previous turn's recap stays beside it, and until this turn's recap is written the current section shows the turn's status. Committing the turn removes the previous one; a status-only current section restores the previous recap. Content changes do not start a turn, and the text is never read as a prompt or a queue row. See [`agent:recap`](#agentrecap) below. |
| `agent:active` | Binary-owned, read-only index of started, unclosed queue work rendered from the claim ledger, release receipts, and lineage (never from queue markers), grouped as **Running**, **Lost**, and **Needs integration** (with each entry's age); backlog/review/icebox locations of a listed item appear as sources. Preflight replaces its full body; do not author rows here. Legacy `agent:open-items` markers are migrated to this component. |
| `agent:signals` | Realtime signal definitions/readings reconciled by the signal subsystem. |
| `agent:todo` | Operator-owned informational checklist. It is not runnable work and is never promoted to the queue. |
| `agent:notes` | Operator-owned informational context. Content-only edits do not start a turn. |
| `agent:rules` | Operator-owned rules for every admitted turn. A list is one rule per item; free text is included as written. Multiple blocks compose in file order from every ancestor `.agent-doc/project.md`, farthest first, then the session. A `principle [#id]: <statement>` item is a first principle instead (see below). Content-only edits do not start a turn. |

`agent:model` is a supported preflight control component rather than a
registry-owned work component. Its trimmed body may be a tier
(`auto`, `low`, `med`, or `high`) or a model name known to the active harness.

### `agent:recap`

`agent:recap` sits directly below `agent:status`. The agent writes this turn's
recap through the closeout, beside the response. While the turn is in progress
the section also shows the previous turn's recap. Committing the turn removes
the previous one, so the completed document keeps only this turn's recap:

```markdown
<!-- patch:exchange -->
### Re: topic — model · timestamp

The full response.
<!-- /patch:exchange -->
<!-- patch:recap -->
The cycle is committed, and nothing you need to read changed.
<!-- /patch:recap -->
```

While the turn is in progress the previous turn stays first, labeled
`Previous turn`, and this turn's recap is placed under it, labeled
`Current turn`. Until this turn's recap is written, that current section shows
the turn's status inside `<!-- recap-status -->`. Commit removes the previous
turn and the labels. A current section that is still only turn status restores
the previous recap instead of keeping the status. A `patch=`
value on the marker or in project configuration cannot append a history of
committed recaps. When a response has several `patch:recap` blocks, the last
non-blank one wins. That block is this turn's recap.

A document that predates the component gains it the first time a closeout
carries a recap, in the canonical slot directly below `agent:status`. An
agent-authored template closeout requires a non-blank recap and is refused
before capture without one, leaving the previous recap in place. Binary-owned
replay still lands without a recap and prints an advisory on stderr. A recap
that strays from the format also prints an advisory and still lands.

Every harness writes the same format, defined in
[`runbooks/recap.md`](../../runbooks/recap.md).

### `agent:rules`

`agent:rules` supplies context for each admitted turn. The body may be a
markdown list, free text, or both. Each top-level list item (`- `, `* `,
`+ `, `1. `, `1) `, indented by at most three spaces) is one rule.
Continuation lines belong to that item only when they are indented deeper
than the marker; a later column-0 paragraph is a new free-text rule. Free
text, including its blank lines, is one rule as written. Code fences are not
split into rules. Item ids are not required and are ordinary text.

Several `agent:rules` blocks may appear in one file. Preflight composes every
body in each existing `.agent-doc/project.md`, farthest ancestor first and in
file order within that file, then every body in the session document, in file
order. A nested `.git` does not hide an ancestor project file. Session rules
add to project rules.
The composed list is `agent_rules` on the cycle contract, with
`agent_rules_guidance` when the list is non-empty. A content-only edit does
not start a turn. A real exchange or queue turn still includes the current
rules.

#### First principles

An item whose first line reads `principle [#id]: <statement>` is an operator
first principle, the top of the decision hierarchy (principles, standing
decisions, decisions, items). Indented `rationale:` and `scope:` lines are
optional:

```markdown
<!-- agent:rules -->
- principle [#no-reask]: Never re-ask an answered question.
  rationale: It spends operator attention twice.
<!-- /agent:rules -->
```

Principles come from the global file `~/.config/agent-doc/principles.md`
(principles only), every ancestor `.agent-doc/project.md`, and the session
document. They reach the cycle contract as `principles` (with
`principles_guidance`), not as `agent_rules`. Scope is where the principle is
written (`global`, `project`, `document`); a nearer principle with the same id
replaces a farther one. A principle-shaped item with no valid id or no
statement stays an ordinary rule, and preflight warns about it. When the
principles settle a question, the agent decides without asking and cites them
as `[#id]`; otherwise it asks once, naming the principles that bear on it and
the answer they recommend.

An item whose first line reads `fact [#id]: <statement>` is a fact, a premise
that derivations rest on. It stays an ordinary `agent_rules` entry. When a
principle or fact is reworded or removed, the next turn's cycle contract lists
it in `premise_changes` with every conclusion derived from it: the agent
re-derives unreviewed conclusions and asks the operator about confirmed ones.
Reflowing a statement's whitespace is not a change.

Names such as `input`, `output`, `findings`, `log`, and `architecture` are
conventional generic patch slots. Any syntactically valid unregistered
`agent:NAME` is parsed as a component, remains a turn trigger by default, and
uses the unknown-element fallback: preserve its operator-visible content and
do not apply built-in semantic item mutations. `agent-doc patch` and a
matching response patch can still address it. A plugin may register richer
semantics later.

## Common component attributes

| Attribute | Where | Values and behavior |
|---|---|---|
| `patch` | Patchable components | `replace`, `append`, or `prepend`. For template response application, the inline value overrides project component configuration. `exchange` and `findings` default to `append`; other names default to `replace`. |
| `mode` | Patchable components | Compatibility alias for `patch`. If both appear, `patch` wins. |
| `max_lines` | Patchable components | Non-negative integer. After template patching, retain only the last `N` lines; `0` or absence means unlimited. |
| `priority` | `backlog`, `pending`, `icebox`, `review`, `todo`, `queue` | Bare flag enabling component-level priority ordering. Item-level `priority=1` through `priority=9` is separate item syntax. |
| `archive` | `done` | Bare `archive` writes to `<document-stem>.done.md` beside the document. `archive=PATH` selects a project-contained path ending in `.done.md`. |

`patch=replace` controls how a response patch changes a component. It does not
grant ownership of status text, enable status synchronization, or make a
component binary-managed.

The parser also recognizes `timestamp`, `transfer-source`, and `broken` as
compatibility/reserved component keys. They have no public opening-marker
behavior in the current component patch pipeline. Timestamping is configured
with `timestamp = true` under `[components.NAME]` in
`.agent-doc/config.toml`; do not rely on an opening-marker `timestamp` key.

## Status synchronization

`agent:status` can carry a standing instruction that asks the active agent to
keep a fact or summary current:

```markdown
<!-- agent:status sync="keep the last published release and publication time current" interval=5m -->
Current release: v0.35.523, published 2026-10-19 07:59:51 UTC.
<!-- /agent:status -->
```

`sync` is evaluated at preflight and added to the active turn's prompt. On
Claude Code and Codex, the owner-only `Stop` hook re-surfaces it once after the
turn's queue and persistence obligations settle, so a fact that changed during
the turn is checked against its current authoritative source before handoff.
That final check is bounded by the harness recursion guard: an unchanged answer
makes no write, while a changed answer uses `status set` plus `commit`; the next
Stop passes through. The owner-only `PostToolUse` hook can also re-surface the
instruction no sooner than the configured `interval` after preflight and at
most once per following interval. This is a throttled prompt checkpoint, not a
timer,
background job, queue item, direct document write, or promise that external
facts were verified.
It cannot interrupt one continuously running tool call; once overdue, the next
completed owner tool call surfaces the reminder immediately.
The reminder is additive to normal mid-turn steering, and concurrent hooks
publish tool-boundary observations to the controller-owned Lazily graph. Its
cycle-and-cadence-keyed Computed derives the due edge, and the controller
atomically records the receipt that consumes that edge. SQLite is not a live
timing or arbitration authority. The instruction should explicitly request
verification when it depends on an external source.

Periodic mid-turn checkpoints default to off. With `sync` but no `interval`,
the instruction is still checked at preflight and final Stop, but the
`PostToolUse` hook publishes an explicit disarm fact and injects no repeated
checkpoint. A valued `interval` opts in. It accepts a unitless number of seconds
or a compound duration using
`s`, `m`, `h`, and `d`, such as `5m`, `1h30m`, or `1d`. It is valid on
`agent:status` only when `sync` is present. Bare, blank, duplicate, malformed,
overflowing, and sub-minute values fail closed. The one-minute floor prevents a
configuration intended to save tokens from instead amplifying prompt traffic.
(`agent:run interval=...` retains its independent schedule semantics.) Editing
the interval during an open cycle recalculates the generation-keyed due edge
from that cycle's start.

During an open turn, the reminder names the safe focused command explicitly:
`agent-doc status set <FILE> --text "<current result>"`. It updates only status,
attributes that component delta to the agent baseline, and does not capture,
seal, append a response, mutate the queue, or commit the active cycle.
At the final Stop checkpoint the response transaction is already closed, so a
changed result is followed by `agent-doc commit <FILE>`; an unchanged result is
silent and leaves the document untouched.

`sync` requires a non-empty instruction. Synchronization is additive by
default (`sync-mode="additive"` is the explicit spelling). The agent upserts
exactly one neutral managed block, delimited by `<!-- status:sync -->` and
`<!-- /status:sync -->`, while preserving every byte outside that block.
Repeated turns update the block rather than accumulating duplicate copies.
Pass only the result as `--text`; if the text carries its own
`<!-- status:sync -->` block, agent-doc parses it as the whole status body and
replaces the managed block instead of nesting it. A duplicate or malformed
managed block fails closed at preflight, which names the binary-owned repair
`agent-doc status repair <FILE>`; any status write also folds such a structure
back to one block.

## Inline place

`<!-- agent:place id="step-1" -->` holds one inline prompt. The prompt is the body before a nested `place:out` block; a quoted `prompt` attribute is used only when that body is empty. `mode=once` (the default) is answered when the prompt is new or the operator edits the prompt body. `mode=sync` follows the status-sync contract for that place, including editor-undo resync, and accepts `interval` only in that mode. Write the answer with `agent-doc place set <FILE> --id <id> --text "<answer>"`, which replaces only the bytes inside `place:out`. A missing or duplicated block is repaired with `agent-doc place repair <FILE>`. The binary does not invent the answer, and writing the output does not by itself start another turn.

For explicit ordinary-prose replacement, opt into the destructive mode:

```markdown
<!-- agent:status sync="show only the current published release" sync-mode="replace" -->
<!-- /agent:status -->
```

`sync-mode="replace"` updates the managed block and removes ordinary status
prose. It preserves the `📤 Queue handoff:` projection (and migrates its legacy `📥` spelling), the
`🔴 (restart/recycle your supervisor)` stale marker, and warning paragraphs
whose prefixes are `[agent-doc sync]`, `[agent-doc merge]`,
`[agent-doc repair]`, `[sync]`, `[merge]`, or `[repair]`. The opening marker
and all of its attributes remain byte-identical through either mode. An empty
or unknown `sync-mode` value fails closed and leaves the status body unchanged.

In a document with an `agent:run`, `agent:loop`, or `agent:queue` section,
every status write keeps one binary-owned `Queue markers: …` legend line as the
last paragraph of the status body (see
[Queue Markers](../guide/queue-markers.md#queue-markers)), and preflight and
`queue sync` upgrade an older generated line in place. `queue-legend=off`
on the status marker hides it; `queue-legend` also accepts `on`, `true`/`false`,
`yes`/`no`, and `1`/`0`.

## Queue attributes

`agent:run` and `agent:loop` accept the full queue vocabulary. Legacy
`agent:queue` does too as a compatibility alias.

`subagents` and `priority` together look like this in the session document.
The guide run is `<!-- agent:run id="guide" subagents priority -->`. A later
run uses the same pair and waits with `after=guide`. agent-doc 0.35.596
projected the markers: nested leaves stay pending, and the publish head is
blocked behind the sample it quotes.

![Session document showing subagents priority on agent:run](../images/subagents-priority-document.png)

| Attribute | Values and behavior |
|---|---|
| `id` | Unique queue ID. It begins with an ASCII letter or digit and continues with letters, digits, `.`, `_`, or `-`. An explicit `id=` always wins. A single unkeyed queue is `default`. Without ids, a document's one `agent:run` and one `agent:loop` are the queues `run` and `loop` (named by kind, never by heading, and never written back). Two id-less queues of one kind are ambiguous: commands refuse them with the lines to fix, and maintenance assigns them stable `queue-N` IDs. |
| `after` | Comma-separated predecessor queue IDs. All predecessors must drain before this queue becomes ready. Missing IDs, self-dependencies, empty entries, and cycles fail closed. |
| `start`, `go` | Bare, one-shot activation controls. `go` is the normal continuous-drain spelling; `start` is its start-trigger alias. |
| `pause` | Bare operator hold. The legacy marker spelling `stop` is read as `pause`. |
| `auto` | Deprecated bare activation flag retained for compatibility. Prefer the default running state, `go`, or frontmatter `queue: go`. Binary-owned rewrites remove it. |
| `clear` | Bare positive declaration of the default fresh-context policy. Direct queues clear once per completed turn; `subagents`/`fan-out` queues clear at the next safe idle boundary after in-flight claims settle. Omission remains enabled for compatibility. |
| `disable-auto-clear` | Legacy opt-out. Bare or truthy disables the fresh-context reset; `false`, `0`, `no`, or `off` leaves it enabled. When both spellings appear, this opt-out wins. |
| `macro` | One or more whitespace-separated macro references. Quote a multi-reference value. `macro="#name: <text>"` defines `#name` inline with `<text>` verbatim through the end of the value. `macro="sample-docs: #check: #push"` supplies `sample-docs` as context and resolves each named macro in order, unless the literal `sample-docs:` macro is defined. Other free text fails closed. `macro=""` explicitly selects no component default. |
| `preset`, `presets` | Permanent aliases of `macro` (`#presetattralias`). The same nonempty value on several spellings is one value; different nonempty values fail closed and apply none of them. |
| `subagents`, `fan-out` | Bare dispatches every eligible head to subagents; `=N` sets a positive concurrency cap. If both aliases appear, the most restrictive valid cap wins. On `agent:exchange`, only the bare form is valid because one prompt is dispatched at a time. |
| `model` | Optional model override for subagents dispatched from this queue. It takes precedence over structured macro metadata and frontmatter `subagent_model`. |
| `effort` | Optional reasoning-effort override for subagents dispatched from this queue. It takes precedence over structured macro metadata and frontmatter `subagent_effort`. |
| `agent` | Optional harness (`claude`, `codex`, `grok`, or `opencode`) for subagents dispatched from this queue (`#stageagentharness`). A ` |>` stage's own `agent=`, then a row's own trailing `agent=` (`- #review agent=codex`, `#agentownagent`), win over it; it takes precedence over structured macro `agent:` and frontmatter `subagent_agent`. An unknown, unsupported or uninstalled harness refuses the claim instead of falling back, and the row is parked as `⛔ ⟦agent=<name> unavailable⟧` until the harness is available. A worker on another harness than the coordinator's runs in its own agent through `agent-doc queue launch` (an interactive TUI in its own detached tmux session), followed with `agent-doc queue watch`. |
| `priority` | Bare priority ordering, as described above. |
| `interval` | Schedule interval: a bare integer in seconds or a compound duration such as `30s`, `5m`, `1h30m`, or `1d`. Values below the scheduler floor are clamped with a warning. |
| `time` | One or more comma-separated local times in `HH:MM` form. It may be combined with `interval`; the earlier next deadline wins. |
| `loop` | Implied by `agent:loop`; retained as a compatibility attribute on `agent:queue` / `agent:run`. Bare repeats passes without limit; `loop=N` runs a positive number of passes. Without `interval` or `time`, the scheduler floor separates passes. |

`start`, `go`, `pause`, `stop`, `auto`, `clear`, `disable-auto-clear`, and bare
`subagents`/`fan-out` are flags, not `key=true` settings. Queue maintenance
canonicalizes boolean-serialized forms when it safely can.

The prompt attributes `macro` (aliases `preset`, `presets`), bare `subagents`, and bare
`fan-out` also apply to `agent:exchange`. Valued `subagents=N` and `fan-out=N`
are queue-only.

## Backlog-to-queue synchronization

`agent:backlog` and legacy `agent:pending` accept `queue`:

| Form | Behavior |
|---|---|
| bare `queue` | Append active id-backed backlog work when the document has one queue. With multiple queues, surface each item to the main agent for an explicit placement decision. |
| `queue="queue-id"` | Append active id-backed backlog work to the matching `agent:queue`, `agent:run`, or `agent:loop` with `id=queue-id`, independent of scheduler selection. |
| `queue=append` | Explicit append mode. |
| `queue=prepend` | Add new mirrored work before existing queue entries. |
| `queue=sync` | Reconcile the id-backed mirror, including removal of stale mirrored IDs; preserve operator-authored free-text queue entries. |

The synchronization runs at queue activation boundaries. `queue` on
`agent:icebox` or `agent:review` is ignored with a warning; move work to the
backlog or enqueue it explicitly. The sync-mode words `append`, `prepend`, and
`sync` are reserved and therefore cannot also be queue ids in this attribute.

## Response patch tags

An agent response uses a different namespace so response directives cannot be
confused with document structure:

```markdown
<!-- patch:exchange -->
### Re: topic — model · timestamp

Response text.
<!-- /patch:exchange -->
```

`<!-- patch:NAME --> ... <!-- /patch:NAME -->` targets the matching
`agent:NAME` component. `NAME` is not a fixed allowlist: it must identify a
component in the destination document. A missing target is routed to the
exchange/output overflow path rather than silently discarded. `patch:todo` and
`patch:recap` are the exceptions and create a missing `agent:todo` or
`agent:recap` slot. Strict template closeout requires a closed `patch:exchange`
containing a `### Re:` heading; `patch:recap` is optional.

Tracked-work body replacement uses the deliberately narrower form
`<!-- replace:NAME --> ... <!-- /replace:NAME -->`. It accepts `backlog`, the
legacy `pending` alias, `review`, and `icebox`. `patch:pending` is rejected;
use `replace:pending` while migrating an old document, or canonicalize the
component to `backlog`.

Patch openers currently have no behavior-changing attributes. Attribute text
is parsed for compatibility (including historical `transfer-source` metadata),
but `mode` and `max_lines` on a `patch:*` opener do not override the target
component. Put patch mechanics on the target `agent:*` opener or in project
component configuration.

Open and close prefixes and names must match. Unclosed patch blocks are
malformed closeout input. Patch-looking text in code ranges remains prose.
The retired `agent:patch:*` spelling is accepted only by a narrow retained
response replay repair; never author it.

## Binary-managed and internal markers

Do not author or retain these as configuration:

| Marker | Purpose |
|---|---|
| `<!-- agent:boundary:ID -->` | Standalone append/IPC insertion anchor, normally at the end of `agent:exchange`. It has no close marker. agent-doc removes stale anchors and writes a fresh short hexadecimal ID, optionally followed by a summary slug. |
| `<!-- status:sync --> ... <!-- /status:sync -->` | The one binary-managed synchronized-status block inside `agent:status`. Author `sync` on the component opener; do not add or duplicate this block manually. |
| `<!-- status:open-items --> ... <!-- /status:open-items -->` | Legacy open-items cell. Preflight migrates it out of `agent:status` into `agent:active`; do not author or retain it. |
| `agent:salient-response` | Paired, cycle-keyed non-final checkpoint nested in `agent:exchange`; its opener carries `cycle="ID"`. Final response insertion removes it. |
| `agent:referral` | Paired pointer generated by `transfer --referral`; its opener records `src`, `component`, and `created`. |
| `agent:landability-probe`, `agent:scaffold` | In-memory validation wrappers. They must not be persisted as user document structure. |

The binary also writes lifecycle glyphs and item annotations inside managed
component bodies. Those are item syntax, not opening-marker attributes.

## Validation and fail-closed behavior

- Unknown or misplaced opening-marker attributes are preserved and ignored,
  with a component-specific warning. Strict lint mode may elevate warnings.
  Two exceptions are repaired by preflight queue maintenance: a legacy
  `subagent` on a queue or exchange marker becomes `subagents`, and `go` /
  `start` / `macro` (or its `preset` / `presets` aliases) on `agent:active`
  move onto the document's one queue marker. With no single provable target
  queue (several queues, a stopped queue, or a conflicting macro) the marker is
  left unchanged and the warning asks which queue should carry them.
- Malformed attribute syntax and empty required values block a write. Bare
  flags are valid only where this reference says they are.
- Invalid queue graph identities/dependencies and invalid status `sync-mode` or `interval`
  values fail closed. An invalid schedule holds the affected queue; sibling
  queues remain independent.
- An unknown component name is different from an unknown attribute: a valid
  unregistered component is preserved through the unknown-element fallback,
  while an attribute typo never silently acquires behavior.
- Component, boundary, and response marker scanners ignore code ranges. A raw
  protocol marker in ordinary response prose can make the response unlandable;
  quote it as code.

