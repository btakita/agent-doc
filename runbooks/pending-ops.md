# Backlog ops — granular contract

When a template-mode document has an `<!-- agent:backlog -->` (or legacy `<!-- agent:pending -->`) component, the agent mutates it
through **granular flags** on `agent-doc write`. The optional `<!-- agent:review -->` component holds code-complete work waiting for human review. Full-replace via `<!-- replace:backlog -->`
(or `<!-- replace:pending -->`) is **forbidden** in normal response cycles — the
binary rejects those blocks with a clear error. Compatibility note: the binary may normalize one accidental
list-shaped `replace:pending` block internally before capture/replay so the cycle is not stranded,
but agents must still treat that as a recovery backstop rather than a supported authoring path. See `src/agent-doc/specs/pending-system.md`
for the full contract. `pending` remains a legacy compatibility term; new
commands and guidance should use `backlog`.

## Item shape

Backlog, review, and icebox items carry stable IDs and GFM checkboxes:

```
- [ ] [#a3f2] active item
- [x] [#b1c4] user-marked done (commit-required closeouts reap it in the same cycle; preflight / repair also clean up stale completed items)
- [/] [#c9e0] gated — skipped by reaper, waiting on external signal
1. [ ] [#d4e5] explicit top priority
```

Preflight lazy-backfills IDs and checkboxes on any item that lacks them. You do not assign
hashes yourself unless you intentionally use the `id=<custom> ` prefix on add.

If any tracked parent item in a backlog or icebox uses ordered-list style (`1.`, `2.`, `3.`),
the binary treats that component as an ordered tracked surface and renumbers all tracked parent
items sequentially in current item order on render. That keeps explicit priority lists stable
across add/reorder/done/reap operations.

Backlog and icebox sections may also contain markdown headings or blank separator
lines for organization. The granular backlog/icebox ops preserve those non-item lines in
place; they mutate only the actual task bullets.

Nested lists are supported under a backlog/icebox item as indented continuation
lines. Keep the tracked parent marker flush-left (`- ` or `1. `); the binary treats
the indented children as part of that parent item and preserves them through reorder, done,
reap, and transfer. Nested child task lines are canonicalized too: the binary inserts
missing checkboxes and nested ids shaped like `[#parentid-abcd]` so subtask bullets can
be referenced without promoting them to their own flush-left parent items.

## Granular flags

Combine any number of flags in one `agent-doc write` call:

| Flag | Purpose |
|------|---------|
| `--backlog-add "text"` | Add a new item at the beginning of the backlog. Binary assigns the hash unless the text starts with canonical `id=<custom> ` syntax. Leading `[#custom] ` is also accepted as compatibility input. Bare `[#]` and stacked prefixes such as `[#a] [#b] ...` fail closed. Repeat for multiple adds; repeated flags keep caller order at the top of the backlog. Nested sub-items: one multi-line value whose later lines are indented `  - <text>` rows; they become the item's tracked subtasks, and a replay is a no-op (`#nestedtodoadd`). Legacy alias: `--pending-add`. |
| `--done <id>` | Mark `[x]` in tracked work (`agent:backlog` / legacy `agent:pending`, `agent:review`, or `agent:icebox`) — commit-required closeouts reap it in the same persisted cycle. Repeat for multiple ids. `#sdktododone`: an id that names no tracked work but is an `agent:todo` item's own id checks that todo off in place and strikes its `[#id]: ...` queue head. |
| `--backlog-edit "id=new text"` | Rewrite text, preserve hash. Repeat as needed. Legacy alias: `--pending-edit`. |
| `--backlog-clear` | Drop all backlog items. Legacy alias: `--pending-clear`. |
| `--backlog-reorder <id1,id2,...>` | Reorder by id. Missing ids keep their relative order. Legacy alias: `--pending-reorder`. |
| `--backlog-gate <id>` | Move a backlog item to `agent:review` as `[/]`. If `agent:review` is missing, the binary inserts it after the backlog. Legacy alias: `--pending-gate`. |
| `--backlog-ungate <id>` | Move a review item back to `agent:backlog` as `[ ]`. Legacy gated backlog items still ungate in place until migrated. Legacy alias: `--pending-ungate`. |
| `--icebox-add "text"` | Add a parked tracked-work item to `agent:icebox` using the same id/collision/writeback rules as backlog adds. It does not mirror into `agent:run`. |
| `--icebox-add-after <id> "text"` / `--icebox-add-before <id> "text"` / `--icebox-add-back "text"` | Position parked icebox work explicitly without replacing the whole component. |
| `--icebox-edit "id=new text"` | Rewrite an icebox item's text, preserve hash. |
| `--icebox-clear` | Drop all icebox items. |
| `--icebox-reorder <id1,id2,...>` | Reorder icebox items by id. Missing ids keep their relative order. |
| `--review-add "text"` | Add a new `[/]` item directly to `agent:review`; usually prefer `--backlog-gate`. |
| `--review-edit "id=new text"` | Rewrite a review item's text, preserve hash. |
| `--review-resolve <id>` | Resolve a review item: remove it from `agent:review` and archive to `agent:done` (the completion path when the gated work is actually finished). |
| `--todo-add "action"` | `#operatortodo`: append `- [ ] [#id] <action>` to `agent:todo` for something the operator must do. The action must be understandable by itself or visibly point to its detailed decision packet with the source component and `#id`; a leading own-id or unqualified `#id` alone is not context. `#todoids`/`#todoaddidhijack`: the todo's own id is the explicit `id=<id> ` (it always wins over any `#<id>` citation in the action) or a minted one, never the id of open tracked work; `id=<id> ` is refused when an open `agent:review`/`agent:backlog`/`agent:icebox` item owns `<id>` and when `<id>` is resolved work. When the action cites exactly one open tracked item, the todo links to it by appending `(source: agent:<component> [#<id>])`, and a second add without `id=` for an item an open todo already links is a no-op. `#todoaddonsamecycledone`: when the same closeout resolves that item (`--done` / `--review-resolve`), the add never layers on it: it mints one standalone open follow-up (no locator) that the closeout does not auto-complete, and a replay folds into it. Preflight audits and migrates legacy singly linked rows through the authority-safe maintenance path, emitting `legacy_source_unqualified` in `todo_signals`. The binary creates `agent:todo` if the document has none, keeps every existing item, and skips an action already listed. `#nestedtodoadd`: pass one multi-line value to add a subtree of indented bullets. The first line is the item. Each later line is a plain note or a checkbox action, indented according to its nesting. The renderer uses two spaces per level. Dedents must return to an open level. Blank lines, flush-left or non-bullet lines, empty actions, HTML comments, and component markers reject the write. A replay is a no-op. |
| `--todo-done <id>` | `#tododone`: check an `agent:todo` item off (`[x]`) in place in the same closeout that the operator action was finished. Selects by own id (leading `[#id]` or bare `#id`), a cited `#id`, or exact text; idempotent; folds duplicate copies of the item. Never append a second `[x]` copy instead. `#todolink`: the same write strikes the queue row whose work identity is that todo's own id (`do [#id]`, `[#id]`, `[#id]:`), and a completion strike of that row checks the owning todo. A citation, open tracked work, a gated review, a macro, an operator-verdict head, and an `acknowledged;` stays-open strike are not that link. |
| `--todo-edit "id=new text"` | Rewrite an `agent:todo` item's text, keeping its id (bracketed or bare), checkbox state, position, and nested sub-items. Multi-line text (`$'id=new text\n  - <sub-item>'`) replaces the sub-items instead. |
| `--todo-reopen <id>` | Uncheck an `agent:todo` item (`[ ]`) in place. `#todolink`: also restores the linked completion strike. An `acknowledged;` stays-open row stays struck, as does a row whose id is open tracked work, gated review, a macro, or already in `agent:done`. |
| `--todo-remove <id>` | Delete an `agent:todo` item that no longer applies (a finished one uses `--todo-done`). |
| `--review-remove <id>` | Delete a review item by id, clearing **every** entry that shares the id — use for a stale or duplicate review entry (e.g. the identical `[/]` pair an interleaved finalize leaves behind, flagged as `preset_item_id_collision`). |

When `--todo-add` creates a missing component, the default opener is `<!-- agent:todo priority -->`. Existing todo markers and their operator-authored attributes remain unchanged.

**Todo synchronization is a mandatory closeout audit (`#todosyncaudit`).**
Preflight emits `todo_sync_required` for every open `agent:todo` row. Inspect
each one against current-cycle evidence and pass `--todo-done <selector>` for
every action that is finished or moot, even when no tracked-work link exists
and the operator did not mention the stale checkbox this turn. Leave a row open
only while a concrete operator action remains. Prefer completion for a valid
historical action; reserve `--todo-remove` for an invalid or cancelled row whose
checked history would mislead. Never infer completion when evidence is
uncertain.

**Stale tracked items (`#decisionstaleaudit`).** A `stale_tracked_item` signal
means an operator decision that was already delivered settles an open todo,
backlog, review, or icebox item. It cites the decision id and the answer. Apply
its suggested flag in this closeout (`--todo-done`, `--done`, or
`--review-resolve`) and cite the decision id in the response, or rewrite the
item as the action the answer asks for. Icebox items are only flagged: decide
what to do with them yourself. Preflight already closed a todo whose own id the
delivered answer settled; it never closes anything else. For the graph kinds
`moot_by_decision`, `built_on_superseded`, and `contradicts_decision`
(`#decisionstalegraph`), either close the item or rewrite it against the
current answer with the cited revision id (`<decision>@<hash>`) kept in its
text, which marks it reconciled.

**Closing pull request (`#prannotate`).** A `closing_pull_request` signal names
an open todo or backlog item and the pull request (or issue) that closes it.
The dependency graph records that pair whichever side appeared first: the pull
request's text cites an item that already exists, or the item is added while
the pull request already exists. Add the URL to the item with `--todo-edit` or
`--backlog-edit` in this closeout. Do not wait for the operator to ask, and do
not check the item off only because the pull request exists. The signal stops
once the item text cites the URL.

**Settled by GitHub state (`#operatorshouldnneed`).** A `stale_tracked_item` signal
with `stale_kind` `upstream_merged` or `upstream_closed` (no `decision`) means
every pull request or issue an open todo, backlog, review, or icebox item
waits on is observed merged or closed. The background maintenance keeps those
observations fresh, so this is the `#audit-stale` check without the operator
asking for it. Verify against the item text: when the artifact was the item's
work, close it in this closeout with the flag the action names, citing the
URL (`upstream_merged` is likely DONE, `upstream_closed` likely MOOT); when it
only unblocked the item, do the remaining work or rewrite the item. Icebox
items are only flagged. The same check covers two more places. A
`stale_queue_head` signal names a live queue head (often a bare pull-request
heading with `%% title %%` notes) whose cited artifacts are all merged or
closed; run the `queue tree-status --line` it names, then strike the head
with the `queue consume --ack-text … --summary …` command it prints (citing
the URL), or close its item when the head is id-backed. A `stale_done_item`
signal (`upstream_unmerged`) names a recent done entry whose every pull
request was closed without merging; when that pull request was the item's
work and nothing else landed it, reopen the item with
`agent-doc backlog <FILE> reopen <id>`.

An `operator_reported_merge` signal (`#mergereport`) means a queue row reads
`<pull URL> merged` (or a bare `merged` child sits under that pull request's
`### <url>` heading). Admission reconcile records the merge in the GitHub
state cache at once, which releases `until=pr:merged` / `after=` rows. The
action lists every live queue, backlog, todo, and review row the pull request
concerns, by line. Address each one this turn: run what the merge unblocks,
strike or close what it finished (cite the URL), and update what still has
work. Then strike the report line. For rows in other documents or a nested
project, run `agent-doc decision cites <url>`. If the action says the cache
observed the pull request open or closed, check `gh pr view` and ask the
operator before treating it as merged.

A `🙋` `[operator-verify]` row that asks a person to approve or merge a named
pull request is not that signal (`#prverify`). Admission reconcile strikes it
from the same cache: merged is done, closed unmerged is moot. Do not spend a
turn re-checking that pull request, and do not unstrike the row.

Finalize also auto-dedupes identical same-id review entries during closeout maintenance, so an interleaved-finalize duplicate collapses without an explicit flag; distinct items that merely share an id are preserved so the ambiguity warning still surfaces.

**Complete over gate — keep `agent:review` small (target < 10).** The default
outcome of a turn is `--done`: finish the implementation, tests, build/install,
and verification this cycle and reap the item. `agent:review` (gated `[/]`) and
`--backlog-gate` / `--review-add` are for **exceptional** work only — genuinely
blocked on something this turn cannot do (a required live editor/pane verify, an
external approval, a CI/billing outage) — and the item text must name exactly
what unblocks it. Do not gate to "track for later" what you could finish now, to
record a hypothesis, or to avoid effort; that is what produces an unreadable
50-item review backlog. Real-but-unblocked follow-up goes to `agent:backlog` as
an **actionable** item, never to `agent:review`. When a gated review item's
blocking condition is stale or already satisfied, resolve it: `--done <id>` if
the work is in fact complete, otherwise `--backlog-ungate <id>` (plus
`--backlog-edit` when its text changed) so the same id returns to actionable
work. An `[operator-verify]` tag alone never justifies `agent:review`: retain the
tag on a backlog item when operator proof is part of its eventual acceptance but
agent-executable steps remain. Do not use `--review-edit` to describe new
executable next steps after a blocker clears; ungate the item instead. Prefer
automated completion detection (a log/state check the binary can evaluate) over
a human-gated review item wherever the signal exists.

`--done <id>` is the tracked-work completion flag. New guidance, plans, and
recovery hints must not emit removed completion-alias spellings.

Use `--icebox-add*`, `--icebox-edit`, `--icebox-clear`, and
`--icebox-reorder` for parked future work. Do not rewrite `agent:icebox` with
`replace:icebox` in normal response cycles; icebox follows the same
operator-preserving tracked-work mutation discipline as backlog, except parked
icebox items do not mirror into `agent:run`.

`review_done_guard` is an optional frontmatter/project guard. Default `off`
preserves existing behavior. With `warn`, `--done <id>` emits a warning when the
item is still in backlog or icebox instead of `agent:review`. With `strict` (or
alias `error`), that `--done` fails until the cycle first gates the item through
`--backlog-gate <id>`.

Completed/reaped items are archived under canonical `agent:done`. To keep a
long-running session document small, use
`<!-- agent:done archive=path/to/session.done.md -->`; the target must be
repo-relative, stay inside the repo, and end with `.done.md`. Legacy
`agent:backlog-done` and `agent:pending-done` components are not accepted as
archive aliases; run `agent-doc migrate` to rewrite them.

## Custom IDs

When you need a stable human-chosen identifier, start the add text with
canonical `id=<custom> ` syntax:

```bash
agent-doc backlog plan.md add "id=spec1 write rollout spec"
agent-doc write plan.md --backlog-add "id=fix42 add regression test"
```

Rules:
- `custom` is a non-empty ASCII alphanumeric string; hyphens are allowed.
- `id=#spec1 ...` is also accepted; the leading `#` is stripped.
- Leading `[#spec1] ...` is accepted as compatibility input and normalized to the
  same custom id, but `id=<custom> ` remains the preferred form for agents.
- Bare `[#] ...` is invalid in active add-time paths. Omit it to get a generated
  id, or use `id=<custom> ...` / `[#custom] ...` for an explicit id.
- Stacked leading prefixes such as `[#spec1] [#spec2] ...` or
  `id=spec1 [#spec2] ...` are invalid. Use exactly one leading custom-id prefix.
- The custom id must be unique within active backlog, review, and icebox work.
- The remainder after the prefix becomes the item text.

## Reorder flag

If preflight returns `backlog_reordered: true`, the user just expressed a
priority by reordering items. **Do NOT reorder this cycle** -- respect the
user's intent for at least one cycle.

## Default ordering

New backlog items go at the **beginning** of the list. When adding multiple new
items in one cycle, preserve the order you presented them in so the first
recommended next step stays first.

That default expresses priority, not mere recency (#lzfollowupqueueorder). During
an active queue drain, first compare a discovered follow-up with the existing
head. If it is genuinely more urgent or more relevant, the normal prepend is
correct. If it is only adjacent, equal priority, or lower priority, use
`--backlog-add ... --backlog-queue-placement append`: the backlog capture still
happens in this cycle, while the queue mirror preserves the operator's existing
next item instead of turning every discovery into a depth-first detour.

Exception: if you are later adding a follow-on step from an ordered batch that
is already partially represented in backlog, place the new item next to its
predecessor rather than prepending it above earlier steps. `#ah0s` makes this
first-class -- prefer the explicit-position flags over a prepend +
`--backlog-reorder`:

```bash
# Insert directly after an existing item (no reorder pass needed):
agent-doc write plan.md --backlog-add-after step2 "id=step3 [recommended] Add step 3"

# Chain to build an ordered sub-sequence A -> B -> C deterministically:
agent-doc write plan.md \
  --backlog-add-after stepA "id=stepB Add B" \
  --backlog-add-after stepB "id=stepC Add C"

# Low-priority capture that should not jump the head (tail insert):
agent-doc write plan.md --backlog-add-back "[recommended] Nice-to-have cleanup"
```

`--backlog-add` stays the cheap front-insert default;
`--backlog-add-after <id>`, `--backlog-add-before <id>`, and
`--backlog-add-back` (alias `--backlog-append`; legacy alias
`--pending-append`) set position explicitly. The backlog is a priority-ordered
pool with id-based consumption (not a stack/queue), so position is author
intent, not argv order. The older prepend + `--backlog-reorder` pattern still
works:

```bash
agent-doc write plan.md \
  --backlog-add "id=step3 [recommended] Add step 3" \
  --backlog-reorder gkke,9pw9,step3
```

That keeps the ordered batch stable when Step 1 / Step 2 already exist and you
are only promoting Step 3 in a later cycle. If the predecessor is not already in
backlog, fall back to the normal front-insertion rule.

### Queue mirror order (`#queuemirrororder`)

The `agent:run` mirror follows the backlog anchor, not the placement edge. An
id filed with `--backlog-add-after <X>` lands directly after `#X`'s live queue
head; only an id with no already-queued predecessor -- every plain
`--backlog-add`, which prepends to the backlog head -- uses
`--backlog-queue-placement` (default `prepend`, the `#queueatcreate` head
default). Before this, an anchored item was prepended, landing *before* the very
id it was filed after -- inverting the pair exactly when the anchor was chosen
because order matters.

This is intentionally asymmetric. `--backlog-add-before` and
`--backlog-add-after` already state the item's priority relative to a live
anchor, so their queue mirror follows that anchor and ignores
`--backlog-queue-placement`. Only an unanchored plain add needs the caller to
choose `prepend` versus `append`. Do not use an anchored flag merely to evade
that urgency decision: name an anchor only when adjacency itself is part of the
intended order.

To fix an order that is already in the queue, use `--backlog-reorder`: it
cascades into the mirror, permuting only the named live heads among the slots
they already occupy, so operator free-text lines, struck entries, and unnamed
heads keep their exact positions (`#qauthorder`). `agent-doc queue sync` cannot
do this -- it skips ids already present (`reason: already_in_queue`) and is
therefore append-only. Do **not** reach for `--done` / `--backlog-gate` to move
an item: both assert something false about its state.

A write whose only mutation is an ordering or text/metadata edit is exempt from
the imperative-directive evidence guard -- it has no command output or commit to
cite, and the applied mutation is the evidence.

## Plan-backed backlog items

If a backlog item points at a dedicated plan document, create the plan file
first, then add the backlog item in the same cycle and include that exact plan
file path in the item text. Do not create a vague backlog bullet like "write
the plan" and only later decide which file it refers to.

Preferred shape:

```bash
agent-doc write plan.md \
  --backlog-add "id=spec2 [recommended] Draft follow-up rollout plan in tasks/agent-doc/plan-spec2-rollout.md"
```

That keeps the backlog self-describing: the backlog line already tells the next
cycle which concrete plan file exists and should be opened.

For multi-phase implementation plans, prefer one flush-left backlog item per
actionable phase with a stable custom id (for example `#crdtrespfx1`,
`#crdtrespfx2`) instead of one parent id that gets repeatedly
`--backlog-gate`d after partial progress. The parent plan file can remain the
overview, but queue entries and closeouts should target the concrete phase ids.
Use `--backlog-gate` when that specific phase is code-complete and waiting on
review or an external signal, not merely because later phases in the same plan
remain open.

If the document is being used collaboratively, treat that cross-document read as
a security boundary. Shared docs should carry both
`agent_doc_collaboration: shared` and an auditable
`agent_doc_security_review: <review-id>` before a `do #id` cycle follows a
plan path into another `.md` file.

## What to decide each cycle

- **Do not batch completed state until closeout (`#realtimetrackedcompletion`).**
  When evidence proves an item finished, run the corresponding standalone
  granular command at the next safe tool boundary, for example
  `agent-doc backlog <FILE> done <id>`. This immediately marks the item complete
  and reconciles its linked queue/todo and generated status projections through
  editor authority without sealing the response cycle; ordinary maintenance
  later archives the checked row to `agent:done`. If the turn continues, follow
  it with a salient checkpoint naming current workers and the exact remaining
  action. Never use a committing backlog-only write for this mid-turn checkpoint:
  it closes the response cycle. A later final `respond` keeps response placement
  atomic and omits that already-applied lifecycle mutation.
  Waiting for a release, another worker, or turn end leaves document state behind
  execution state; that drift causes false blockers, duplicate or obscuring
  decisions/prompts, and stale status. Because the operator moves between
  documents and agents can be replaced, every document must carry this durable
  handoff state without relying on hidden chat context.
- Items completed during this response → standalone `agent-doc backlog <FILE>
  done <id>` immediately; use final `--done <id>` only when completion is first
  proven while composing the closeout.
- New items discovered → `--backlog-add "text"`
- **Agent-proposed forward actions** → `--backlog-add "text"` for each concrete
  follow-up that should be tracked across cycles.
- **Unaccepted recommendations** → `--backlog-add "[recommended] text"` so the
  item is visibly provisional until the user opts in.
- **Existing `do #id` work that completed this cycle** → project its lifecycle
  outcome immediately with the matching standalone granular command whether the
  item lived in the live backlog or the icebox. Session-doc closeouts still fail
  before commit when a response clearly completes `#id` but no earlier realtime
  mutation and no matching closeout mutation exists. If the item is
  code-complete but blocked on an external gate, prefer
  `--backlog-gate <id>` instead of leaving it silently open.
- **`do [#id]` / `do #id` directives are closeout-gated regardless of response
  wording** (`#do-id-closeout-open-backlog`). When the prompt directive names a
  tracked id that is open in `agent:backlog` at preflight, the cycle records an
  `expect_done_or_gate` obligation for that id. A successful closeout — even one
  that only clears the queue or updates status without a "completed #id" heading
  — fails closed if the id is still `[ ]` in `agent:backlog` and no `--done`,
  `--backlog-gate`, or kept-open edit (`--backlog-edit "id=... (stays open: ...)"`)
  was recorded this cycle. Resolve every `do [#id]` target with exactly one
  lifecycle outcome: `--done <id>`, `--backlog-gate <id>` (code-complete,
  awaiting review/external validation), an explicit kept-open edit, or set
  `pending_done_guard: off` for the document when the item must stay open.
- **"Review-gated" is not "blocked but still actionable"**
  (`#blocked-closeout-followup-capture`). `--backlog-gate <id>` is for work that
  is *implementation-complete* and only waiting on review/external validation —
  no further agent execution step is needed. If a `do [#id]` cycle instead
  reports the target is blocked / still needs future action (e.g. "next steps to
  complete", "must remove/expire …", "awaiting approval before …") and gates the
  id out of `agent:backlog`, closeout fails closed: the document then explains
  the blocker while the active backlog no longer drives the remaining work.
  Resolve it one of these ways:
  - keep the same id open with the narrowed next action —
    `--backlog-edit "<id>=<remaining next step>"`;
  - split a new actionable follow-up —
    `--backlog-add-after <id> "<new-id>=<concrete next step>"` (or any
    `--backlog-add*`);
  - for a genuine review-only gate, state it explicitly in the response: an
    "no additional backlog follow-up is needed because …" phrase satisfies the
    guard, as does a `<!-- no-blocked-followup-guard -->` marker.
- If completed ids are also contiguous head entries in an active `agent:run`,
  the standalone done operation reconciles the linked queue/todo projections
  immediately. Do not repeat those ids on closeout merely to consume the batch;
  final closeout still stops before the first unresolved queued prompt.
- **Multiple free-text heads answered in one cycle → `agent-doc queue consume <FILE> --count <N>` (`#multi-head-consume-one-per-finalize`).** The free-text strike consumes only ONE head per finalize (the head current at that cycle's preflight). When a single cycle answers several free-text heads — most often because the operator added queue items mid-turn and your response addressed all of them — the trailing answered heads stay queued and re-serve on the next auto-loop, producing duplicate-response churn. Drain them explicitly with `queue consume --count <N>` (you assert the leading N free-text heads are answered, the same explicit contract `--done <id>` gives an id-backed head), then close out normally. The count is one atomic editor-authority transaction: agent-doc plans the leading free-text prefix once and writes once, stopping before an id-backed head; it does not re-resolve the same head between asynchronous ACKs. There is intentionally no automatic head→response matcher: an answered free-text head the operator added this cycle is structurally identical to an unanswered one they added, so auto-striking would risk deleting a genuinely unanswered prompt. **Prefer prevention:** in a normal drain, answer only the current head per cycle and let the auto-loop drain subsequent heads one at a time; reach for `queue consume` only after an unavoidable batch answer. `queue consume` is scoped to free-text heads — a leading id-backed (`do [#id]` / `[#id]` / `#id` / `#preset`) head bails with `--done` guidance so it is never desynced from its backlog item.
- **One exact row answered → `agent-doc queue consume <FILE> --ack-text '<row>' --summary '<what was done, and where>'` (`#ackresponse`).** Every struck answer row carries a short response tree (Summary, State, Guidance). A worker's completion cell supplies it for a reported row; otherwise the `--summary` text becomes it. Without `--summary`, a strike that would leave its row bare is refused with no change, so name the work (commit, file, or exchange entry) in one or two sentences.
- Any response ending with a forward-looking question ("Ready to X?", "Should we A or
  B first?", "Shall I capture Y as a spec?") MUST capture each concrete next-step
  option in the same cycle unless the options are explicitly mutually exclusive and
  still awaiting user choice. The proposal dies if the user doesn't reply immediately;
  capturing it preserves continuity across cycles.
- Reword an existing item → `--backlog-edit "id=new text"`
- Reprioritize (only when `backlog_reordered` is NOT true) → `--backlog-reorder`
- Block an item on external signal → `--backlog-gate <id>`

## Example — multi-flag cycle

Add one, mark two done, reword another:

```bash
cat <<'RESPONSE' | agent-doc respond <FILE> --stream --origin skill \
  --backlog-add "integration test for --backlog-reorder" \
  --done a3f2 --done b1c4 \
  --backlog-edit "c9e0=refactor preflight: use single exit point"
<response body -- patch:exchange allowed, replace:pending forbidden>
RESPONSE
```

## Review triage (`#review-list-query`)

When a long-running document's `agent:review` grows unmanageable, triage it
token-efficiently instead of reading the whole component:

- `agent-doc review list <FILE>` — one compact line per gated item: `#id [gate-type]
  summary #tags`, plus a `→ NEXT: …` line when the item carries a `NEXT:` annotation.
- Filters: `--gate-type <t>`, `--tag <#foo>` (bare `foo` accepted), `--has-next`
  (only actionable, NEXT-annotated items), `--no-next` (the stale set to split or
  drop), `--json` (structured output for programmatic triage).
- `agent-doc review ungate-tasks <FILE>` — drive gated items back into the backlog
  pipeline by adding one ungate follow-up task per gated review item (idempotent).
- `agent-doc review set-attr <FILE> priority` (`unset-attr` to remove) — mark
  `<!-- agent:review priority -->` so preflight stable-sorts gated review items by
  their `priority=<1..9>` token (1 first, unranked last), like backlog/icebox.
  `queue` is refused on review.
- `agent-doc component attr <FILE> --component <NAME> [--id ID] [--occurrence N]
  [--set KEY[=VALUE]]... [--remove KEY]... [--dry-run]` — edit the opening-marker
  attributes of ANY component (`#componentattr`), e.g. drop a misplaced
  `preset=#goal go` from `<!-- agent:active ... -->` with `--component active
  --remove preset --remove go`. Never hand-edit a marker: ambiguous targets
  refuse and list `--occurrence N`; a set the component would ignore refuses; a
  queue component delegates to `queue attr` by `--id`. Preflight's
  `misplaced_component_attr` warning prints the exact command.

Annotate gated items with a token-efficient `[<gate-type|blocked:reason>] <summary>.
NEXT: (1)… (2)…` so `review list --has-next` surfaces exactly what is actionable.

## Standalone CLI exit status (`#binaryownedcli`)

Standalone `agent-doc backlog|icebox|review <FILE> ...` and `agent-doc queue ...`
writes on a document with a live editor may be retained while the editor's
delivery projection converges. The command waits for that convergence itself
(bounded, default 30s) and then:

- **exit 0** — applied and visible. A `converged after Nms` notice is informational.
- **exit 75** — `[agent-doc] deferred (exit 75): [status=retained_write_deferred] ...`.
  The write is durable and becomes visible on its own. This is NOT a failure:
  do not re-run the command (an `add` would apply twice), do not force disk or
  `admin recycle`, and do not file a defect; `agent-doc read <FILE>` shows the
  change once the editor converges.
- **exit 1** — a real failure (`Error: ...`, and the dogfood fix prompt on an
  opted-in document). Follow the recovery that error names.

## Escape hatch

`--allow-replace-pending` (hidden flag, or `AGENT_DOC_ALLOW_REPLACE_PENDING=1`) permits
`<!-- replace:pending -->` blocks. Only use during compaction, migration, or tests. Never in
a normal response cycle.
