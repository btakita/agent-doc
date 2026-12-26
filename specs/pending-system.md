---
status: approved
phase: pending-implementation
owner: btakita
---

# Backlog System — Stable IDs, Checkboxes, Gated Lifecycle, Granular Ops

## Status

**Approved.** Design agreed in `tasks/agent-doc/agent-doc-bugs.md` exchange.

Terminology rule: `backlog` is the canonical user-facing name. `pending` remains
only as a legacy component/CLI/module compatibility term. New generated
commands, closeout hints, specs, and runbooks should say `--backlog-*` and
`agent:backlog`. Some older `--pending-*` spellings remain aliases while their
own migrations are active, but tracked-work completion now uses `--done` only.

## Problem

The `agent:backlog` component drifts between cycles. Historical full-replace
backlog blocks (`patch:pending`, later `replace:pending`) were lossy: text drift
and reorder both destroy identity, so `--done 3` (numeric index) is unsafe and
`--done "text"` (exact match) is fragile. Current enforcement rejects outgoing
full-replacement backlog payloads and requires granular tracked-work flags.

Three symptoms observed in practice:

1. **Drift** — items renamed slightly between cycles; the skill loses track of which line it previously saw.
2. **Silent full-replace** — the runbook encourages rewriting the whole component, so one mistake wipes out user edits that landed mid-cycle.
3. **No explicit "done" signal from the user** — the only way a human can mark an item done is to delete the bullet, which looks identical to "accidentally removed" in a diff.

## Design

Four cooperating primitives. Each solves one of the symptoms above.

### 1. Stable hash IDs

Every bullet in `agent:backlog` carries a 4-char base32 hash as a visible prefix:

```
- [ ] [#a3f2] refactor preflight commit path
- [ ] [#b1c4] fix boundary repositioning off-by-one
```

- Generated on first insert (via `--backlog-add`, legacy `--pending-add`)
  unless the caller explicitly
  provides a custom id with canonical `id=<custom> ` syntax; leading
  `[#custom] ` is accepted as compatibility input and normalized to the same
  custom id. Custom ids are non-empty ASCII alphanumeric strings with optional
  hyphens. Lazy backfill still generates IDs.
- **Multiline add ownership (`#componentresidue`):** an add payload's first line
  is the parent item text. Every later line is rendered as an indented
  continuation of that same item, including flush-left fenced prompt or command
  output captured from an operator turn. No add may emit unstructured component
  text that completion/edit/reorder commands cannot address. Backfill may remove
  a complete top-level fenced terminal transcript only when it contains the
  narrow agent-doc invocation signature (`› agent-doc ...` or an absolute
  `.../agent-doc start ...`); the deletion remains audit-logged and incomplete
  fences or ordinary operator prose remain untouched.
- **Mutation-time collision rejection (`#preset-item-id-collision-enforce`):** an
  **explicit** custom id (`id=<id>` / `[#id]`) passed to `--backlog-add` /
  `--backlog-add-after` / `--backlog-add-before` / `--backlog-add-back` /
  `--backlog-add-to` (or legacy `--pending-*` aliases) fails closed when it
  collides with a frontmatter
  `prompt_presets` key or an existing active `agent:backlog` / `agent:review` /
  `agent:icebox` item id, so a new ambiguous `#id` is never written. Auto-id adds
  (no explicit prefix) are never blocked. Dispatch-time enforcement on a
  *pre-existing* collision stays a preflight warning (`preset_item_id_collision`)
  rather than a hard block, to avoid over-blocking live sessions.
- **Cross-document moves preserve identity:** when an operator removes an open
  tracked item from one document and keeps the same normalized id open in
  exactly one other agent-doc document under the same project root, the dropped-
  history guard treats that destination as transfer evidence. Prose/code mentions
  never count, nested projects are excluded, duplicate open destinations fail
  closed as ambiguous, and shared-mode documents still require the ordinary
  `agent_doc_security_review` approval. If no destination contains the id, both
  preflight and session-check continue to reject the disappearance.
- **An inferred id is not an explicit one (`#baretagidcollide`):** only `id=<id>`
  and `[#id]` are explicit requests. A leading bare `#tag` is an *inference* the
  add path makes so `[operator-verify] #someid text` keeps `#someid` instead of
  deriving a slug from the tag's own words. When that inferred id is already
  active, it means the token was a classification tag rather than an id: the add
  keeps the tag in the item text and takes a generated id. It must never fail
  the turn, per the auto-id rule above. Treating the inference as an explicit
  request made a document-wide tag single-use — the first
  `--backlog-add "#agent-doc-bug ..."` claimed the id and every later one failed
  closed. The same degrade applies to `extract_inline_tag_id`.
- **Todo ids share the reserved identity namespace (`#todoidreservation`, GH
  #306):** auto-id and free-text queue admission reserve every own id in
  `agent:todo`, as well as tracked-work, done-history, and prompt-preset ids. A
  mid-line `[#id]` that cites any reserved identity remains verbatim prose and
  the promoted backlog item receives a fresh id; admission must never strip the
  citation or create a second open meaning for the cited id.
- **A replayed add is the same mutation (`#respondcloseoutbacklog`):** an add's
  identity is the `(id, text)` it resolves to before collision handling — the
  explicit `id=` / `[#id]` id, else the inferred leading bare `#tag`. When an
  active tracked-work item already carries that id AND that text (up to
  whitespace), the add is a no-op that reports the existing id
  (`backlog::add_already_satisfied`, enforced in `op_add` itself and logged as
  `backlog_add_already_satisfied ... id=#<id>`). The `#baretagidcollide` degrade
  applies only when the taken id carries DIFFERENT text. Without this, a
  closeout whose tracked-work half was applied twice — the retained foreground
  write and the captured-finalize resume replaying the same plan — filed every
  bare-tag add again under a coined id with the given id left in the text
  (observed 2026-10-11: 4 adds became 8 backlog items and 8 queue heads). The
  resume's `drop_already_applied_mutations` uses the same witness for the add
  family, logging `captured_finalize_resume_tracked_work_already_applied
  dropped=backlog-add:#<id>`.
- **Mutations validate before the response is published (`#prmergeguardpr`):**
  closeout runs the tracked-work mutation envelope twice. The first pass is a
  dry run — the identical mutation code executed against virtual document
  content inside `with_pending_write_transaction_dry_run`, with every buffered
  document/archive target discarded and no cycle state, queue projection, or
  snapshot checkpoint recorded. It runs **before** the response cell is written,
  so a rejectable flag set (an explicit id colliding per the rule above, a
  malformed `id=text` pair, a `--done` naming an absent item) fails the turn with
  nothing applied. Without it, a mutation-validation error alone could split the
  closeout transaction after the response was already durable, leaving the
  operator reading a response that claims an item is done beside a backlog that
  still shows it open, recoverable only by a manual owning-pane commit. The
  second pass applies and publishes the envelope as before. A tracked-work
  failure that survives the dry run is a delivery/projection failure, and its
  error distinguishes "response landed, mutations pending" from "whole write
  pending" so the two recovery paths are not confused.
- Stable across reorders, text edits, and cycles.
- Visible in rendered markdown (like a GitHub issue number) — no hidden state.
- Opaque: the hash is not meaningful, just unique within the component.

Hash generation: `base32(blake3(text + doc_id + monotonic_counter))[:4]`. Collision handling: on collision within the component, extend to 5 chars and retry; documented ceiling at 8 chars.

### 2. GFM task-list checkboxes with review lifecycle state

Every bullet carries a GFM-style checkbox that encodes a three-state lifecycle:

```
- [ ] [#a3f2] open — not started or in progress
- [/] [#b1c4] review — code-complete, awaiting release / telemetry / human review
- [x] [#c9e0] done — reaped next preflight cycle
```

**Lifecycle diagram:**

```
┌─────┐   --backlog-gate     ┌─────┐   --done     ┌─────┐
│ [ ] │ ───────────────────► │ [/] │ ───────────────────► │ [x] │ ──► (reaped)
│backlog                     │review                     │ done│
└─────┘                      └─────┘                      └─────┘
   ▲                            │
   │     --backlog-ungate       │
   └────────────────────────────┘

Direct path (no gating needed):
[ ] ──── --done ────► [x] ──► (reaped)
```

**State and container semantics:**

| State | Char | Meaning | Reaped? |
|-------|------|---------|---------|
| `Open` | `[ ]` | active work or not started | No |
| `Gated` | `[/]` | code-complete, awaiting external gate or human review | **No** |
| `Done` | `[x]` | fully complete; user or agent signals reap | Yes (next preflight) |

`agent:backlog` holds open work, `agent:review` holds gated review work, and
`agent:icebox` holds parked tracked work. An item's list is derived from its
state (`#managedlistnodrift`): preflight renders the tracked lists through
`agent_doc_work_projection::tracked_lists::project_tracked_lists`, which moves a
gated `[/]` (or typed `[/type]`) item found in `agent:backlog`, verbatim with its
continuation lines, to the end of `agent:review`, and reports a stable id that
names more than one open item across backlog, review, and icebox without merging
them. Done `[x]` items are archived into `agent:done` by pending maintenance as
before. `agent-doc queue repair-managed-state` runs the same projection, and
`session-check` reports the first backlog/review/icebox line that differs from
it, each duplicate id, and any done item not yet archived. Only a document with
no `agent:review` component keeps gated items in its backlog; preflight then
reports `legacy_gated_in_backlog` and `agent-doc migrate` creates the review
component and moves them.

The `legacy_gated_in_backlog` warning (now only for documents without `agent:review`) is budget-aware (`#review-migrate-gated`).
`agent-doc migrate` only MOVES gated items, so on a document with a long legacy
tail it can satisfy the component-placement rule while pushing `agent:review`
past the 10-item legibility target the instruction surfaces state — asking the
agent to trade one rule for another, every cycle, with no way to satisfy both.
When `review_count + legacy_gated_in_backlog_count` would exceed that target the
warning therefore states the review count the migration would produce, names the
target it would break, and recommends triage first (`--backlog-ungate <id>` for a
stale gate, `--done <id>` for one already satisfied, migrate only what is
genuinely blocked) instead of repeating the bare command. At or below the target
the migration is simply correct and the warning stays short.

**Why three states instead of a prose suffix:**

- **Machine-readable.** Preflight emits `backlog_gated_count`, `review_count`, and `review_gated_count`; release workflow can query gated items programmatically.
- **Prevents accidental reap.** A `[/]` item is explicitly not reapable — releasing v0.32.5 cannot prematurely erase `#a002` just because its prose said "landed."
- **Matches observed reality.** `code-landed ≠ done` is how the agent-doc project is actually run. Encoding it in the data model stops every response cycle from re-explaining "why isn't this checked."

**Gate name is free-text prose, not structured:**

```
- [/] [#id] text — gate: v0.32.5
- [/] [#id] text — awaiting normalize_threshold_exceeded telemetry
```

Gate names live in the bullet text suffix. No parser support for a structured gate field (YAGNI — revisit only if we want programmatic queries by gate).

**Why GFM `[ ]` / `[/]` / `[x]` and not unicode checkboxes or a prose suffix:**

- Standard GFM syntax for `[ ]` / `[x]`; `[/]` is recognized by Obsidian and Logseq as "in progress" so muscle memory maps.
- Renders natively in GitHub, VS Code, JetBrains, Obsidian (though `[/]` shows as literal text in stock GFM renderers — acceptable cost, agent-doc docs live in editors).
- User can toggle in GFM-aware editors.
- Grep-friendly (`- \[/\]`, `- \[x\]`).
- Monospace-safe; unicode `☑`/`☒` break alignment in some fonts.
- Three single-char states keep visual density tight vs. two-checkbox `[x][ ]` or suffix conventions.

### 3. Lazy backfill in preflight

Preflight is the single lazy-backfill and reap path. Structural migrations that
move legacy gated backlog items into `agent:review` live in `agent-doc migrate`.

On every preflight run:

1. Scan tracked-work components (`agent:backlog` / legacy `agent:pending`,
   `agent:review`, and `agent:icebox`) for list items.
2. For each bullet:
   - Content-less bullet (no description text **and** no continuation, e.g. a
     stray `- [ ]` or an id-only `- [ ] [#hash]`) → **drop it**. Backfill must
     never mint a hash id for an empty line, because that manufactures a phantom
     tracked item whose description "disappeared" (`#icebox-empty-item-phantom-id`).
     Dropping also self-heals an already-cemented id-only empty item. A bullet
     with empty header text but a real indented continuation is **not**
     content-less and is preserved.
   - No hash prefix → generate and insert a hash.
   - No checkbox → insert `- [ ] ` before the hash.
   - Legacy `[~]` task markers are normalized to open `[ ]` while preserving
     any following `[#id]`. Backfill must never prepend a fresh `[ ] [#new]`
     ahead of an existing `[~] [#id]` line.
3. Reap `- [x]` bullets **only**:
   - If a completed item still lacks an id (legacy/manual form such as `- [x] shipped` or `- [x] [#] shipped`), backfill its hash first, then reap/archive that canonicalized item in the same pass. Reap must never silently drop a done line that cannot be referenced in the archive or logs.
   - Remove the line from the component.
   - `[ ]` and `[/]` are never auto-reaped. `[/]` explicitly survives forever until an operator moves it to `[x]`. No TTL on gated state — the operator owns the gate.
   - Append an archive entry to canonical `agent:done`. If the component does not
     already exist, create a visible `## Done` section after the
     tracked work components first, then append the entry. If the opening marker
     uses `archive=<project-relative>.done.md`, append to that external markdown
     file instead and create it when missing. This unprefixed form preserves the
     original project-relative contract. `archive=document:<relative>.done.md`
     resolves from the session document directory; `archive=project:<relative>.done.md`
     is the explicit spelling of the legacy behavior. A bare `archive` flag
     defaults to `<document-basename>.done.md` beside the session document.
     Existing inline `agent:done` content is moved into the external file, after
     which the local component remains only as the routing marker. Preflight
     and closeout do this even if the document has no live tracked-work
     section or newly completed item. The current document supplies the
     entries and archive target, and the commit snapshot receives that
     routing marker. Retries suppress duplicates even if previously migrated
     entries are interleaved with other entries by timestamp. Parent-directory
     segments are allowed only while the resolved target remains inside the
     project. Absolute paths, outside-project targets, and non-`.done.md` targets
     fail closed before active tracked work is mutated.
     Legacy `agent:backlog-done` and `agent:pending-done` components are not
     accepted as archive aliases; run `agent-doc migrate` to rewrite them to
     `agent:done`. Completed tracked work must remain grep-visible in either the
     session document or its explicit external done archive instead of
     disappearing from live tracked work without a local record.
   - Persistence invariant: the reap must land in both the working tree document and the snapshot that the commit boundary stages. If preflight cannot persist that synchronized reap safely, it must fail closed instead of continuing with completed tracked-work items still present in backlog, review, or icebox.
   - Snapshot-sync invariant (`#pending-gate-snapshot-desync`): closeout tracked-work maintenance must re-sync the snapshot's tracked-work surfaces to the working-tree document whenever they diverge — even when maintenance itself performed no reap or backfill. The historical failure was a write phase that persisted `--backlog-gate` / `--backlog-edit` / `--review-add` mutations to the document but saved a stale agent-owned `content_ours` snapshot before those mutations, so without the re-sync the snapshot lagged, the commit staged `snapshot == HEAD`, and the mutation was stranded as uncommitted post-commit drift (`--done` avoided this only because reap already triggered a snapshot rewrite). Current closeout must snapshot the verified source-of-truth tracked-work state, not a stale `content_ours` image. Reorder detection still compares the file against the **cycle-start** snapshot, not the re-synced one, so a same-cycle reorder is not masked.
- The standalone `agent-doc backlog <file> reap` command follows the same
  visibility rule for direct maintenance: it removes completed items from live
  tracked work, creates `agent:done` when needed, and appends each removed item
  there or to its explicit `archive=...done.md` target instead of silently
  deleting it.
- Realtime lifecycle convergence invariant (`#realtimetrackedcompletion`): once
  execution evidence proves a tracked item complete during a long-running turn,
  the agent invokes the matching standalone granular command (for example
  `agent-doc backlog <file> done <id>`) at the next safe tool boundary. That
  editor-authoritative operation marks the row complete, updates linked
  queue/todo and generated status projections, and records the open cycle's
  completion fact without sealing the response cycle. If execution continues,
  the same open cycle accepts a salient checkpoint naming current workers and
  the exact remaining action; a committing backlog-only write is not a valid
  substitute. Terminal `respond` remains the atomic response-placement boundary,
  but it is not the sole lifecycle-truth boundary and must not replay an
  already-visible completion. Each document is an independently trustworthy,
  durable handoff surface even when the operator switches documents or the agent
  exhausts tokens and is replaced; no hidden chat context is required to resume.
  Deferring proven completion until turn end is correctness drift: downstream
  planning can derive false blockers, duplicate or obscuring decisions/prompts,
  and stale status from the open row.
- A standalone completion survives a concurrent writer (`#q-a1916b38ef89`).
  Detached queue maintenance may rewrite the document after `backlog done` read
  it. When the detached write is refused because the document moved, nothing was
  written, so the command reads the new document and derives the completion
  again, review guard included. The concurrent write is kept, an item the other
  writer already completed is not completed twice, and an item it deleted is
  reported as not found. The command tries at most 8 times, then fails, naming
  the operation and stating that nothing was written. Any other write error is
  returned at once, because its outcome is unknown. The success receipt prints
  only after the write lands. Detached writes through the document authority, and
  queue maintenance, hold the document's replacement lock
  (`.agent-doc/locks/<hash>.replace`) across the last comparison and the rename.
  Two writers therefore cannot both compare the same old document and overwrite
  each other, and a reader never sees an empty document. The lock covers only
  those two steps and waits at most 10 seconds.
- Every other standalone tracked-work command that writes the document follows
  the same rule (`#q-0a15e6278919`): `agent-doc backlog|icebox <file>` `add`,
  `add-gated`, `upsert`, `remove`, `reap`, `backfill`, `reopen`, `requeue`,
  `edit`, `clear`, `reorder`, `resolve-gate`, `set-gate-type`, `set-verify`,
  `set-attr` and `unset-attr`, and `agent-doc review` `ungate-tasks`, `set-attr`
  and `unset-attr`. `backlog_cmd::run_standalone` is the one entry that applies
  it. `list` and `keep-unqueued` do not write the document. Deriving again must
  not do what one sequential run would not have done:
  - `edit`, `remove`, `clear` and the update half of `upsert` discard text. A
    later attempt may discard only what the first attempt was going to. If the
    other writer reworded the item, added an item to the list being cleared, or
    added a new match for `remove --contains`, the command fails, names that text
    and writes nothing. A state change alone does not stop an `edit`, which keeps
    it. An item that is already gone satisfies `remove`.
  - `add` derives its id again against the new document. A refused write inserted
    nothing, so the item is added once. An explicit id that now carries the same
    text is satisfied; one that carries other text is refused. The read-back
    compares with the document the add landed on.
  - `reap` and `reopen` also change an external `agent:done archive=` file, which
    publishes before the document. When the document write loses, the archive is
    put back before the next attempt or the failure. If something else changed the
    archive in between, it is left alone and the command fails without retrying.
  - `set-verify` keeps the time the command started, so a marker logged between
    two attempts still counts.
  - Stderr receipts, ops-log records of a change and the ids `resolve-gate`
    prints on stdout are emitted once, after the write lands.
- The project-wide `agent-doc resolve-gate <type> [--scope <dir>]` follows the
  same rule for each document (`#q-7c5335b746df`). It finds documents by the
  gates in their files on disk, so a gate that exists only in unsaved editor
  text is not found. It then reads and writes each found document as
  `agent-doc backlog <file> resolve-gate` does: through the live editor when one
  is attached, compared before the write, and derived again when another writer
  wins. A document that cannot be read or written does not stop the others. The
  command then exits non-zero and names each such document with its reason. A
  gate is reported as resolved, and counted, only after its write landed.
  Running the command again is safe.
- The standalone `agent-doc backlog <file> reopen <id> [--queue]` command is
  the only supported completed-history reversal. It atomically removes every
  same-id entry from inline or external `agent:done`, restores the newest
  archived text and continuation to open backlog state under the original id,
  and, with `--queue`, replaces any same-id struck queue history with exactly
  one live directive. Ordinary backlog add/sync remains monotonic and must not
  resurrect an archived id implicitly.
- Same-cycle resurrection invariant: once a cycle reaps a tracked `[#id]`, closeout must fail closed if that same id reappears in live tracked work before commit. Do not silently treat the stale rewrite as generic local drift.
- Same-cycle completion invariant: when preflight/repair reap a user-authored `[x]` tracked item directly from the document, that id counts as intentionally resolved for the current cycle's history-replay guards even if no explicit `--done <id>` flag was recorded. Do not restore the older `[ ]` or `[/]` history entry just because the completion came from a manual document edit.
- Operator-deletion invariant: removing an open backlog row from the visible
  document is authoritative when captured editor operations reproduce that cut
  exactly, or when the row was already absent at command entry while no
  response cycle was open and committed history still retained it. Preflight
  and session-check log that provenance and continue. A disappearance first
  observed during an open response cycle, or one already absent from committed
  history without completion/transfer proof, remains an interruption; this
  preserves accidental-loss protection without permanently restoring work the
  operator deliberately deleted.
- External archive invariant: preflight and session-check must treat IDs found
in the `agent:done archive=...done.md` target as completed-history proof for
backlog replay and as known identifiers for the coined-ID guard after inline
history is reaped. Invalid archive targets fail closed instead of being ignored.
Every completed-history reader locates the archive through the writer's
resolver (`done_archive::resolve_done_archive_target`), never by joining the raw
attribute onto a root: a bare `archive` is `<document-basename>.done.md` beside
the document, and `document:` / `project:` prefixes select the anchor. Readers
take the union of the declared target and the sibling `<stem>.done.md`
candidates walking up to the project root. Preflight's done-id and done-text
sets — which feed done-mirror suppression, the backlog-to-queue sync exclusion,
and the preflight done-strike — read through
`done_archive::read_done_archive_sources` (GH #325; a raw `root.join(value)`
read the project root directory for a bare `archive` and the literal
`<root>/document:x.done.md` for an anchored value, so every externally archived
item looked never done). `agent-doc queue recover-lost` reads its
id-coverage text through the same `read_done_archive_sources` (it had joined the
raw value onto the document directory, so an id archived through a
project-relative, bare, or `document:`/`project:` value was reported lost and
offered for restore); an invalid declared target fails the audit rather than
under-reporting coverage. A file at `<document dir>/<project-relative path of the
resolved archive>`, left by 0.35.521–0.35.523's document-relative resolution of
unprefixed values, is not completed history: preflight names it once in a
`[preflight] done archive:` advisory and a `legacy_done_archive_advisory`
ops-log line (one-time marker under `.agent-doc/advisories/`) and never moves,
deletes, or reads it as history.
- Shadow-scan scope invariant (GH #275): the shadow-backlog guard (preflight
  refusal, session-check INTERRUPTED) flags an open `- [ ] [#id]` row outside
  the live `agent:backlog` only where a drifted backlog row can hide: stray
  prose, HTML comments, and non-component sections. It skips by component every
  surface whose rows are not backlog copies: tracked work (`backlog`, `review`,
  `icebox`), the `exchange` transcript, the `queue` (directive heads cite ids),
  and the operator-owned `agent:todo` checklist, whose leading `[#id]` is the
  todo item's own id (`#operatortodo`). The skip is structural and must not
  depend on whether a row also carries an inline code span; the same row shape
  outside those components is still flagged. Otherwise every `--todo-add`
  closeout interrupts its own session check and refuses every later preflight.
- Registered-preset invariant (`#coinedpresetid`): a name registered in
  `prompt_presets:` frontmatter is a known identifier for the coined-ID guard.
  It resolves to its preset body, so naming it in prose is a reference, never an
  invented id — a response explaining where `#actionable-review` was matched
  must not be told to file a backlog item for it. Frontmatter is not a
  component, so the component scan cannot see it; both guard sites (the
  `PreToolUse` block and the post-commit session-check warning) must read the
  one shared predicate rather than each deriving preset names for itself, and a
  hashed key (`'#a-b'`) and an unhashed one (`release-check`) both resolve to
  the tag a response would write. An unregistered id still coins.
- Commit-message source invariant (`#hookstalemsgfile`): the `PreToolUse`
  guard scans the message a `git commit` will RECORD, not a proxy for it. The
  hook runs before the command, so a `-F`/`--file` path the same command writes
  first (heredoc, here-string, `echo`/`printf` or `tee` redirect, or a pipe into
  `-F -`) is scanned as that written body, never as the stale file still on
  disk; a path the command writes with output the guard cannot know is not
  read at all. Relative message paths resolve against the harness `cwd`, then
  any preceding literal `cd`, then `git -C`. Segments split quote-aware, so a
  heredoc body and a multi-line `-m` stay whole. Anything unresolvable (a shell
  variable, a `cd` to an unknown place) contributes nothing: the guard fails
  open rather than approximating the message with surrounding command text.
- Same-write reap invariant (`#reappersistcrosscycle`): a closeout that COMMITS
  archives the items it marks in the SAME write that marks them. It must not
  leave `[x]` with the `agent:done` move owed, and in particular a RETAINED
  response write does not license deferring it. Deferring produced a state the
  three commands read differently — `session-check` reported INTERRUPTED (which
  the auto-loop skip list treats as a reason to stop the drain), `repair
  --apply-recovery` called the same document clean, and `commit` refused — for a
  document that was merely mid-archive. Reaping under a retained write is safe on
  each mechanism it touches: the external `agent:done` archive is staged into the
  same pending-write transaction (a direct atomic write only when no transaction
  is open) and its append is idempotent on an entry already present, and the
  commit baseline is checkpointed from the branch's own target either way, so
  this changes what that target contains rather than whether one is written. The
  session-check guard stays strict: an `[x]` surviving a closeout is still an
  interruption, including one this cycle recorded, because the writer is now
  responsible for not producing it. A write with no commit to carry the archive
  (`write --pending-only` without `--commit`) still defers, and its queue strike
  is owned separately (`#donequeuestrike`).
- Committing closeout reaps completed residue (`#reportcompletereap`): a
  checked `[x]` row that a standalone `agent-doc backlog <FILE> done <id>`
  (`#realtimetrackedcompletion`) or a non-committing `--done` left in tracked
  work is archived by the next committing closeout in that closeout's own
  tracked-work transaction. A committing `--done <id>` on such a row reaps it
  instead of reporting it already resolved, and the same reap sweeps every
  other checked row still listed. A committing closeout with no `--done` id
  reaps the residue the same way, and its commit baseline is checkpointed
  from the reaped target, so neither the working tree nor HEAD keeps the
  `[x]` row that session-check reports as completed tracked work. With an
  external `agent:done archive=` file the reap appends each row to that file
  in the same tracked-work transaction (the archive write publishes before the
  document, so a failed archive write keeps the row), and the commit that
  drops a checked row HEAD listed appends any row the archive still lacks
  before staging, so the removal and its archive entry land in one commit
  whatever removed the row.
- No-partial-reap invariant: if a completed tracked item is followed by malformed flush-left spill such as pasted command/diff transcript lines, reap/archive the whole logical block with that parent item. Do not delete only the tracked parent line and leave orphan prose behind in the live backlog.
- No-partial-remove invariant: direct tracked-item removal follows the same logical-block boundary as reaping. It removes malformed flush-left spill through the next tracked item or structural heading/component boundary, while preserving that later structural postlude.
- No-partial-move invariant: moving a tracked item between components (including legacy gated backlog migration into `agent:review`) follows the same logical-block boundary as removal and reaping. Malformed flush-left spill moves with its parent item so a later done/reap cannot leave orphan prose in the source component; blank separators, nested indented continuations, and structural headings/comments remain intact.
4. Commit the rewritten component as part of the existing boundary-maintenance commit.

**Migration of existing items:** `agent-doc migrate` is deterministic only: it
moves already-explicit `[/]` items from `agent:backlog` into `agent:review` and
inserts the review block when missing. It does not auto-classify prose such as
"landed", "shipped", or "awaiting release"; those remain `[ ]` until touched
manually via `--backlog-gate` (legacy `--pending-gate`).

A doc that never gets opened again never migrates — fine, because IDs only matter when the skill/runbook is actively managing the list.

**Concurrent-open edge case:** Two sessions open the same doc before either commits backfill. Both assign different hashes to the same bullet. CRDT merge picks one. Acceptable — IDs are opaque and bullet text is unchanged.

### 4. Granular write-command surface

The skill/runbook **never** writes a full `replace:backlog`, `replace:icebox`,
or `replace:pending` block. Full-replace is
forbidden for tracked-work lists. All mutations go through explicit flags on
`agent-doc write` / `agent-doc finalize`:

| Flag | Legacy alias | Behavior |
|------|--------------|----------|
| `--backlog-add "text"` | `--pending-add` | Add new item at the beginning of the backlog. Binary assigns hash and `[ ]` unless the text starts with canonical `id=<custom> ` syntax. Leading `[#custom] ` is accepted as compatibility input. When repeated in one command, all added items are inserted as one ordered batch: the first flag appears above the second, and the full batch appears above existing backlog items. |
| `--backlog-add-to <file> "text"` | `--pending-add-to` | Add a new `[ ]` item to another document's backlog. The target file must exist and contain an `agent:backlog` / legacy `agent:pending` component; missing targets fail closed instead of falling back to the current document. Repeated pairs are grouped per target and preserve caller order at the top of each target backlog. |
| `--backlog-add-after <id> "text"` | `--pending-add-after` | `#ah0s`: insert a new `[ ]` item immediately **after** an existing backlog item, by id. Repeatable `ID TEXT` pairs; chaining `--backlog-add-after A "B" --backlog-add-after B "C"` builds A->B->C deterministically (no follow-up `--backlog-reorder`). Errors if the anchor id is absent. Applied after the front-insert default so an anchor added earlier in the same cycle resolves. |
| `--backlog-add-before <id> "text"` | `--pending-add-before` | `#ah0s`: symmetric counterpart — insert immediately **before** the anchor item. |
| `--backlog-add-back "text"` | `--pending-add-back`, `--backlog-append`, `--pending-append` | `#ah0s`: insert at the **end** of the backlog list (before any trailing text), for low-priority captures that should not jump the head. Repeatable. |
| `--icebox-add "text"` | none | Add a parked tracked-work item at the beginning of `agent:icebox` using the same id, checkbox, collision, and writeback rules as backlog adds. Icebox adds do not mirror into `agent:run`. |
| `--icebox-add-after <id> "text"` | none | Insert a parked item immediately after an existing icebox item. |
| `--icebox-add-before <id> "text"` | none | Insert a parked item immediately before an existing icebox item. |
| `--icebox-add-back "text"` | `--icebox-append` | Insert a parked item at the end of `agent:icebox`. |
| `--icebox-edit "id=new text"` | none | Rewrite parked item text, **preserve hash and state**. Multiline edits replace the item's entire continuation block; lines after the first must be indented continuation content, not new flush-left parent items. The `agent-doc icebox <file> edit <id> <text>` subcommand is the equivalent CLI form. |
| `--icebox-clear` | none | Remove all icebox items and non-structural orphan spill, preserving blank separators and structural headings/comments. |
| `--icebox-reorder <id1,id2,...>` | none | Reorder parked icebox items by ID. Missing IDs keep their relative order after the listed prefix. |

The backlog is a **priority-ordered pool with id-based consumption** (`--done` / `--backlog-gate` reference `#id`, never position) — not a stack or queue (FIFO execution discipline lives in `agent:run`). So `--backlog-add` stays the cheap front-insert default for single captures, and the explicit-position flags above make ordered insertion unambiguous when position matters, instead of relying on argv direction.
| `--done <id>` | none | Mark `[x]` in tracked work (`agent:backlog` / legacy `agent:pending`, `agent:review`, or `agent:icebox`) — commit-required closeouts reap it in the same persisted cycle, while preflight / repair also clean up stale completed items. Valid from any state (`[ ]` or `[/]`). If the id is already present in canonical `agent:done` or the current cycle's resolved-id ledger, treat it as an idempotent resolution warning rather than a fatal missing-id error. |
| `--backlog-gate <id>` | `--pending-gate` | Move a backlog item to `agent:review` as `[/]` — code-complete, awaiting review/gate. Valid from `[ ]`. No-op if already in `agent:review`. Error if source is `[x]`. |
| `--backlog-set-gate-type <id>=<type>` | `--pending-set-gate-type` | Set a typed gate on a gated item in `agent:review` or a legacy in-place gated backlog. A closeout may combine this with `--backlog-gate <id>`; the type assignment follows the same transaction's move into review. |
| `--backlog-ungate <id>` | `--pending-ungate` | Move an `agent:review` item back to backlog as `[ ]` — review failed or its blocker cleared while executable work remains, so the same id is active again. Legacy gated backlog items still ungate in place until migrated. Error if source is `[ ]` or `[x]`. |
| `--backlog-edit <id> "new text"` | `--pending-edit` | Rewrite text, **preserve hash and state**. Multiline edits replace the item's entire continuation block; lines after the first must be indented continuation content, not new flush-left parent items. |
| `--backlog-clear` | `--pending-clear` | Remove all backlog items and non-structural orphan spill (including stale prose and fenced transcript residue), while preserving blank separators and structural headings/comments. |
| `--backlog-reorder <id1,id2,...>` | `--pending-reorder` | Reorder backlog items by ID. Missing IDs keep their relative order after the listed prefix. |
| `--review-add "text"` | none | Add a new `[/]` item directly to `agent:review`. Rare; normal code-complete flow should use `--backlog-gate`. |
| `--review-edit <id> "new text"` | none | Rewrite text in `agent:review`, preserving hash and state. |
| `--review-resolve <id>` | none | Resolve an `agent:review` item: remove it and archive to `agent:done`. The completion path for finished gated work. Errors if no review component or no matching id. |
| `--todo-add "action"` | none | `#operatortodo`: append `- [ ] [#<id>] <action>` to the operator-owned `agent:todo` checklist (repeatable). `#todoids`/`#todoaddidhijack`: the own id is the explicit `id=<id> ` or a minted one, never an open tracked item's id; an action citing exactly one open `agent:review`/`agent:backlog`/`agent:icebox` item links to it with `(source: agent:<component> [#<id>])` (a no-op when an open todo already links it); an explicit id an open item owns, or naming resolved work, is rejected ([§2 todo id discipline](02-document-format.md)). `#todoaddonsamecycledone`: evaluated against the tracked state from before the same closeout's `--done` / `--review-resolve`, but never layered on an item that closeout resolves: it mints one standalone follow-up (no locator, no fold) that the closeout's auto-done and `#tododone` advisory leave open. The `⟦todo-follow-up:<id>,…⟧` annotation preserves context for later preflight link checks. Creates the component when the document has none (an empty `## Todo` section directly after the last `agent:run`; else after `agent:backlog`/`agent:pending`, `agent:exchange`, or at the end of the document; `agent:review` is never an anchor). Never rewrites, reorders, or removes an existing line; an action already present in any checkbox state (ignoring the binary-owned source locator) is a no-op, so replays never duplicate or resurrect a todo. `#nestedtodoadd`: one multi-line value adds the item with a subtree of indented notes and checkbox rows. The first line determines the add's root identity, linking, and dedupe. A replay keeps the existing subtree and reports any differences. A malformed line or unavailable child id rejects the mutation (see [§2 nested Todo sub-items](02-document-format.md)). Counts as a closeout mutation (captured in the replayable mutation plan) but adds no tracked-work id, so its rows are outside the shadow-backlog scan (GH #275). |
| `--todo-done <selector>` | none | `#tododone`: check an `agent:todo` item off (`[ ]`/`[/]` → `[x]`) in place, in the same closeout that the operator action was finished (repeatable). Selector: the item's own `[#id]`; else the single item citing `#id` (open items preferred); else exact action text. Idempotent; folds duplicate copies of the item (`#tododupdone`). Errors on no match or an ambiguous selector. `#todolink`: the same write strikes the queue row whose work identity is that own id, and a completion strike of that row checks the owning todo. |
| `--todo-edit "<selector>=<text>"` | none | Rewrite an `agent:todo` item's action, keeping its id, checkbox state, and position (repeatable). Re-applying the same text is a no-op. |
| `--todo-reopen <selector>` | none | Uncheck an `agent:todo` item (`[x]`/`[/]` → `[ ]`) in place (repeatable, idempotent). `#todolink`: restores the linked completion strike, leaving an `acknowledged;` stays-open row and a row for done or still-open tracked work struck. |
| `--todo-remove <selector>` | none | Delete an `agent:todo` item that no longer applies, with its deeper-indented continuation lines (repeatable). Errors on no match; a resume drops a remove whose item is already gone. |
| `--review-remove <id>` | none | Delete an `agent:review` item by id, removing **every** entry sharing the id. For stale/duplicate review entries (e.g. the identical `[/]` pair an interleaved finalize leaves behind, flagged `preset_item_id_collision`) that cannot be deduped via an ambiguous edit-by-id. Errors if no review component or no matching id. |

`agent:review` is reserved for a true external gate: no agent-executable step can
run until the named review, approval, or live proof arrives. `[operator-verify]`
is metadata and does not itself establish that state. If an item still contains
agent-executable steps, it belongs in `agent:backlog` and may retain
`[operator-verify]`; if a review blocker clears while work remains, closeout must
use `--backlog-ungate <id>` (and `--backlog-edit` as needed) rather than leaving
the new next steps behind `--review-edit`.

Closeout pending-maintenance (commit-required `finalize` / `write --commit`) also auto-dedupes **identical** same-id review entries (same id, state, gate type, text, continuation) to a single representative; distinct items sharing an id are left intact so the `preset_item_id_collision` ambiguity warning still surfaces.

For every id-based backlog flag except `--backlog-add`, the binary normalizes
the id by trimming whitespace, stripping one optional leading `#`, and
lowercasing before lookup. `--done 4qja` and `--done #4QJA`
must therefore resolve the same tracked item.
`--done` is the only tracked-work completion flag; generated plans and closeout
guidance must not emit removed completion-alias spellings.

**Tracked-work → Todo backlinks (`#trackedworktodobacklinks`).** Every open
backlog/icebox item MUST resolve to at least one existing Todo. Source text may
carry explicit many-to-many `(todos: [#todo-id] ...)` metadata
when the relation cannot be resolved from same-id Todo layering or a canonical
Todo `(source: ...)` locator. Id-backed queue heads inherit their source link;
free-text heads acquire a stable source through normal backlog surrogate-id
coining/mirroring. A direct id-backed Todo head is also valid. If promotion is
held, the free-text head is explicitly flagged. A preset-invocation head (its
leading token is an effective document or project preset that no open tracked
item carries) is exempt: it is not tracked work (GH #381). `--done`
and `--review-resolve` retain this metadata in done/archive text and check an
open Todo only when every linked source is terminal. Checking a linked Todo
while a source is open emits the normal operator-prerequisite signal so a gated
source can be explicitly ungated; the backlink itself never mutates source
lifecycle state. Plain `#id` citations do not create an edge.

Preflight emits `tracked_work_missing_todo_backlink` for every open
backlog/icebox item whose edge resolves to no actual Todo (including dangling
`todos` ids), and for every unpromoted free-text or orphan-id queue head. For
migration, legacy same-id Todo layering and canonical Todo-side source locators
remain valid; existing missing rows are flagged rather than auto-created or
rejected because their operator action cannot be inferred. Terminal legacy
rows are not retroactively audited.

`review_done_guard` is a frontmatter/project guard for review-then-done
projects. Default `off` keeps direct backlog-to-done closeouts valid. `warn`
prints a warning when `--done <id>` resolves an item outside `agent:review`;
`strict` (alias `error`) fails that mutation until the same cycle first runs
`--backlog-gate <id>` (legacy alias: `--pending-gate <id>`).

**Plan-backed item rule:** when a backlog bullet depends on a dedicated plan
document, the operator must create that plan file before adding the backlog
item, and the backlog text must include the concrete plan-file path. The
backlog entry is the durable pointer; it should not require later archaeology to
discover which `plan-*.md` file was intended.

**Preset target authority:** prompt-preset text such as `#agent-doc-bug` may
name a cross-document backlog target. When the target path starts with a known
project directory name, such as
`agent-loop/tasks/agent-doc/agent-doc-bugs2.md`, preflight resolves it against
that project root even if the current session document lives in a nested
project with its own `.agent-doc` tree. If the path could match multiple
existing task trees, or if a project-prefixed target does not exist, preflight
fails closed before any backlog item can be written. Preflight output includes
the resolved `explicit_backlog_targets` paths for operator verification.

**Declaration-chain order:** when multiple prompt-bearing changes in one cycle
each invoke `#agent-doc-bug`, `agent-doc plan` treats them as one ordered batch.
The `pending_mutations` entries and repeated `--backlog-add-to` placeholders
must follow declaration order so the first declared bug remains above later
bugs after insertion. The internal field name remains `pending_mutations` for
compatibility; generated command placeholders are canonical `--backlog-add-to`.
If an agent intentionally changes priority, the closeout
must say so explicitly instead of relying on reversed insertion side effects.

**State transition matrix:**

| From \ Op | `--done` | `--backlog-gate` | `--backlog-ungate` |
|-----------|------------------|------------------|--------------------|
| `[ ]` Open  | → `[x]` Done     | → `[/]` Gated    | error              |
| `[/]` Gated | → `[x]` Done     | no-op (log)      | → `[ ]` Open       |
| `[x]` Done  | no-op (log)      | error            | error              |

**Explicitly rejected:** `--backlog-replace` / `--pending-replace`. Every transformation it could express is a sequence of `add` / `done` / `edit` / `reorder`, and the sequence preserves IDs where replace would churn them. Adding it would re-enable the full-replace pattern this spec is trying to eliminate.

### 5. Reorder detection in preflight

Preflight becomes reorder-aware:

1. Extract ordered `[#id]` list from the snapshot's backlog component.
2. Extract same from current document.
3. If ID set unchanged but order differs → **user reordered**. Preflight rewrites the snapshot to match, commits, and emits `backlog_reordered: true` in the JSON output.
4. If the ID set also changed → apply adds/removes (lazy backfill + `[x]` reap) first, then compare remaining IDs' order.
5. When `backlog_reordered: true`, the skill MUST NOT reorder the component in the current cycle — user intent wins for at least one cycle.

### 6. Enforcement

Invert the current rule:

- **Before:** outgoing full-replacement backlog payloads were tolerated during
  migration.
- **After:** presence of `replace:pending` in the outgoing write payload → error.

`agent-doc write` validates this at parse time. The only way to mutate backlog is via the granular flags.

**#25ag rename (v0.32.4):** The block syntax was renamed from `patch:pending` to `replace:pending`. The `replace:` prefix signals full-replacement semantics explicitly and is the canonical form. The migration window has ended: `patch:pending`, `--allow-patch-pending`, and `AGENT_DOC_ALLOW_PATCH_PENDING=1` are no longer accepted. Canonical names: `replace:pending` + `--allow-replace-pending` + `AGENT_DOC_ALLOW_REPLACE_PENDING=1`.

**Thread-safety fix (#envvar1):** The CLI dispatcher no longer uses `unsafe { env::set_var() }` to propagate `--allow-replace-pending` and backlog-add state to downstream write functions. A `WriteFlags` struct is threaded explicitly through the call chain. Env var reads are retained as a backwards-compat fallback for external scripts that set them before invoking `agent-doc write`.

**Component attribute deprecation (v0.33.15):** The `patch=replace` (and legacy `mode=replace`) attribute on `<!-- agent:backlog -->` / `<!-- agent:pending -->` opening tags is deprecated. The backlog component defaults to `replace` mode via the built-in default in `template::default_mode()`, and the binary owns all backlog mutations through `--backlog-*` flags (legacy `--pending-*` aliases) — making the inline attribute redundant. Existing documents are normalized automatically: the write path strips `patch=` and `mode=` from backlog component tags and emits a deprecation warning. New scaffolds omit the attribute.

## Schema — fully-migrated example

```markdown
<!-- agent:backlog -->
### Active
- [ ] [#a3f2] implement --backlog-reorder
- [ ] [#b1c4] rewrite runbook to forbid replace:pending

### Gated
- [/] [#eg0w] per-file CommitLock + freshness gate — gate: v0.32.5 release
- [/] [#a002] normalize_user_prompts safety rail — awaiting large-drift telemetry trip

### Done
- [x] [#c9e0] fix boundary repositioning
<!-- /agent:backlog -->
```

After next preflight: `#c9e0` is reaped, `- [x]` line is removed, commit rolls forward. `#eg0w` and `#a002` remain untouched — they stay `[/]` until an operator explicitly promotes them to `[x]`.

**Header preservation:** `agent:backlog` and `agent:icebox` may contain ordinary markdown headings or blank lines between item groups for organization. Granular tracked-work mutations (`add`, `done`, `edit`, `clear`, `reorder`, `gate`, `ungate`, reap/backfill) must preserve those non-item lines in place. Reordering operates on the item slots only; it does not delete or auto-synthesize headings.

**Fenced transcript cleanup (`#backlogfencedlogcleanup`):** Lazy backfill removes a complete top-level fenced terminal transcript whose content contains the `› agent-doc ...` invocation prompt. This is captured session output rather than tracked work. Ordinary fenced prose, indented item continuations, and unmatched fences are preserved; cleanup fails closed unless the matching fence and transcript signature are both present.

**Ordered parent-item support:** A backlog or icebox may use flush-left ordered parent entries (`1. ...`, `2. ...`) instead of unordered `- ...` bullets. When any tracked parent entry in a component uses ordered style, the binary canonicalizes all tracked parent entries in that component as a single sequential ordered list in current item order. Adds, reorders, done/reap transitions, and selective transfers therefore renumber tracked parents instead of preserving stale ordinals.

**Priority ordering (`#backlog-priority-attribute`, `#reviewpriority`):** A backlog, icebox, or review marker may carry a bare `priority` attribute (`<!-- agent:backlog priority -->`, `<!-- agent:review priority -->`). When present, `run_pending_maintenance` stable-sorts that component's tracked items each cycle by their per-item `priority=<1..9>` token (`1` = highest, sorts first; `9` = lowest numbered). An item with no valid `priority=` token ranks below every numbered item and keeps its authored relative order under the stable sort. The token may appear anywhere in the item text (e.g. `- [ ] [#id] priority=2 do the thing`). The sort preserves non-item segments (headings, blank lines) at their positions and is idempotent. Paired with the backlog→queue sync `queue` attribute (see `specs/07-orchestration-commands.md`), a `priority`-sorted backlog yields a prioritized `agent:run`; if the queue-tagged backlog source also carries `priority`, preflight immediately applies the queue priority/auto-DAG recompute to synced prompts and annotates automatically promoted prompts with `:round_pushpin:`. `agent:icebox priority` still sorts parked work, but `agent:icebox queue` does not auto-populate the active queue. `agent:review priority` sorts gated review work the same way (gate state such as `[/]` / `[/release]` and item text travel with the item); a review component without the attribute keeps its authored order even when its items carry `priority=` tokens. Review mirrors icebox here, with one further narrowing: `queue` is not accepted on `agent:review`, and review items do not contribute ranks to `agent:run priority` ordering, because review holds gated work awaiting an external gate rather than queue-drainable heads (the queue rank map reads open items only, and review items are gated). A `priority` attribute on the `agent:run` marker additionally stable-sorts the queue's `do [#id]` prompts by their source item's priority (covering append-built or manually edited queues). Pure logic: `pending::sort_by_priority` / `pending::item_priority_rank` and `queue::sort_prompts_by_priority`.

Canonical new-document, transfer/focused-extract, and notify-created backlog components use `<!-- agent:backlog priority queue -->` by default. This opts new backlog work into both priority ordering and backlog-to-queue mirroring; existing backlog markers remain backward compatible and are never upgraded merely by being read.

**Same-cycle actionable backlog queue sync (`#pendingaddqueuesync`, `#backlogqueuepopulation`):** `--backlog-add*` and `--backlog-ungate` mutations are applied during finalize/write, after preflight's ordinary backlog→queue sync has already run. Successful mutations record normalized ids in `cycle_state.pending_actionable_ids` (separate from `pending_added_ids`, which remains new-add/ops-proof evidence). In an active go-mode queue whose `agent:backlog` carries a recognized `queue` attribute, closeout insert-only mirrors exactly those actionable ids into `agent:run` after current-head consumption and before commit. The new block is ordered by hard `after=#id` dependencies, then priority; existing queue bytes remain unchanged. Done/already-queued/deferred ids are skipped, and plain persisted-active queues without go retain the amplification guard. Mutation scoping is deliberate: reconciling every open backlog id here would resurrect unrelated queue entries the operator deleted. The "already queued" decision reads the live authority's current text (disk only when the document is detached or no authority answers `Current`): the mirror runs once per closeout owner — the foreground closeout and the captured-finalize resume — and a disk projection that lagged a retained delivery made the second run re-add a head the authority already held, which the queue-maintenance CAS rebase then kept beside the live one (`#respondcloseoutbacklog`).

**Marker-attribute mutation (`#bkqattrcli`):** `agent-doc backlog <FILE> set-attr <attr> [value]` and `unset-attr <attr>` are the CLI route to a tracked-work component's marker attributes (`agent-doc icebox` accepts the same actions, and `agent-doc review set-attr <FILE> <attr> [value]` / `review unset-attr <FILE> <attr>` address `agent:review`). Attributes live in the marker span (`Component.open_start..open_end`), not in component content, so no content command could ever reach them: `add` mirrors into `agent:run` only when the `agent:backlog` marker carries `queue`, `--backlog-queue-placement` and `queue sync` are both gated on that attribute, `patch` replaces content only, and `migrate` only STRIPS deprecated attributes. That left hand-editing the marker as the sole route — unavailable exactly when it matters, because a raw disk edit to a document held by a live editor becomes a disk candidate the agent must never resolve. `set-attr`/`unset-attr` splice the rewritten marker through the same editor-converging write path as `backlog add`, leaving component bodies and every other marker byte untouched, and `unset-attr` of an absent attribute is a no-op rather than an error.

The accepted set is deliberately closed: `queue` and `priority` on `agent:backlog`, `priority` on `agent:icebox` and `agent:review` (`queue` is excluded on both because neither parked icebox work nor gated review work ever auto-populates `agent:run`). `priority` is a bare flag; a value is refused. An unrecognized attribute parses but is ignored, so accepting one would look like it worked and change nothing — the silent-failure class this command exists to remove. A `queue` value is validated against the owning `BacklogQueueSyncMode` parser (`sync`, `append`, `prepend`, or the bare flag), so `queue=<garbage>` is refused at the command boundary instead of sitting in the document while preflight only warns and nothing mirrors.

**Unmirrorable capture is reported, not silent (`#bkqattrcli`):** the backlog→queue mirror distinguishes a document that can NEVER mirror from one with nothing to mirror this pass. `MirrorRefusal::BacklogNotOptedIn` — the `agent:backlog` marker carries no `queue` attribute — is a configuration defect, so closeout names it on stderr with the `set-attr` command that fixes it and records `closeout_queue_mirror_refused ids=<n> reason=backlog_not_opted_in`. Previously this was an unreported early return, so "add these to backlog + queue" landed only its backlog half and the cycle reported success. The other refusals (`NoQueueComponent`, `NoQueueableIds`, `AlreadyQueued`) are ordinary no-ops and stay quiet, or the report would be noise on every clean cycle.

**Manual priority pin (`#queue-manual-priority-override`):** Any queue item may be prefixed with a pin marker (`- __prioritized__ do [#id]` or `- __prioritized__ <free text>`). Under a `priority`-attributed `agent:run`, `queue::sort_prompts_by_priority` treats an **operator** pin as **position-locked** (`#queue-operator-pin-position-lock`): the `priority` attribute never moves an operator-pinned prompt — it stays at the exact slot where the operator placed it, and the unpinned / agent-pinned prompts reorder *around* it (filling only the slots not held by an operator pin). This is the operator's stated requirement: "if I add an item to a certain position with a `:pushpin:`, it remains there." A pin is sticky — it persists across the per-turn recompute because it lives in the document text — and is released simply by deleting the marker, after which the item rejoins the rank-ordered remainder. If an operator manually moves an existing live prompt to a new position in a priority queue, preflight treats that movement as an authored priority override and annotates the moved prompt with the canonical operator pin `:pushpin:` before the priority/auto-DAG recompute (`queue::annotate_operator_priority_reorders`), locking it at that new position. The `sort_prompts_by_dag` path — active only when `after=#id` edges exist — applies the same position-lock (`#queue-operator-pin-position-lock-dag`): operator pins keep their document slots while the movable (agent-pin/unpinned) prompts reorder around them to satisfy the edges, and the blocker-outranks-pin exception still holds (if anchoring would violate a dependency, the dependency wins and the plain dependency topo is used).

**Two pin tiers (`#queue-agent-vs-operator-pin-tier`):** the marker is a markdown-emphasis wrap of the word `prioritized`, so it renders distinctly in the editor and is released by deleting it. The two emphasis tiers have different effects on the `priority` recompute:

- **operator** pin (position-locked) — markdown **strong** emphasis on `pin`/`prioritized` (`**pin**`, `__pin__`, `**prioritized**`, `__prioritized__`), the `:pin:` / `:pushpin:` shortcodes, or the literal 📌 emoji. The `priority` attribute never moves it; it is the operator's explicit "freeze here" marker.
- **agent** pin (floats above unpinned, never above an operator pin's slot) — markdown *italic* emphasis on `pin`/`prioritized` (`*pin*`, `_pin_`, `*prioritized*`, `_prioritized_`), the `:round_pushpin:` shortcode, or the literal 📍 emoji. The agent uses it to surface auto-promoted prompts; it sorts ahead of the unpinned tail among the slots not held by an operator pin.

Both asterisk and underscore spellings of each emphasis level are accepted (markdown treats them identically), and the pushpin shortcodes/emoji alias the operator / agent markers, so toggling spelling does not change the tier.

**Auto-dag dependency ordering (`#queue-auto-dag-priority`):** an item may declare hard dependencies with an `after=#id` token in its text (repeatable, comma lists accepted: `after=#a,#b`), meaning the named ids must be ordered *before* this item. When any dependency edge is resolvable among the queue prompts, `queue::sort_prompts_by_dag` orders the queue by a priority-weighted topological sort (Kahn's algorithm). **Operator pins are position-locked here too (`#queue-operator-pin-position-lock-dag`)**, matching `sort_prompts_by_priority`: an operator pin keeps its exact document slot while the movable (agent-pin/unpinned) prompts are topologically ordered — agent pin before unpinned, then priority rank, then document order — and fill the remaining slots around the anchored pins. **A blocker still outranks a pin** (the operator's stated exception): if anchoring an operator pin to its slot would violate a dependency edge, the binary falls back to the plain dependency topo so the dependency is never broken. An edge-free queue is ordered exactly as the plain pin+priority sort (`sort_prompts_by_priority`). A dependency cycle is broken by emitting the remaining prompts in priority order (never dropped). Dependencies declared on a backlog item propagate to its synced `do [#id]` queue prompt, and inline `after=` tokens on a queue prompt are also honored. An upstream reference in the list (a URL, or the `owner/repo#N` short form) is not an id and adds no DAG edge; it is a typed condition (`#untilcondition`). Pure logic: `queue::sort_prompts_by_dag`, `pending::item_after_deps` / `pending::active_item_after_deps`. Plan: `tasks/agent-doc/plan-queue-auto-dag-priority.md`. Deferred: a rich graph-visualization projection and incremental (non-recompute) DAG maintenance. The sort key is `(tier, rank)` with `tier` ∈ {0 operator, 1 agent, 2 unpinned}; rank only orders the unpinned tail. The agent may add an italic pin to items it prioritizes; the operator overrides by deleting it or adding their own strong pin. Open question deferred by the operator: whether an agent pin may be placed *above* an operator pin — for now, no. Marker constants + detectors: `queue::PRIORITIZED_MARKERS` / `queue::AGENT_PRIORITIZED_MARKERS`, `queue::is_prioritized` / `queue::is_agent_prioritized`.

**Nested queue execution (`#queuenest`, `#f1s3`, `#nestedsubprompts`):** the queue's top level remains an unordered list whose item content begins with a binary-owned `### ` navigation heading. Queue maintenance prepends a missing heading and relocates legacy strike-inside headings to the front (`- ### ~~…~~`); the heading precedes emoji lifecycle markers, routing tags, and all other content, and does not participate in work identity. Nested list rows do not receive navigation headings. Groups of independent work dispatch their leaves. When an explicit tracked do row has only unordered prose children, it owns their text and is the executable entry. A child with its own tracked command, ordered scheduling, or an existing attempt retains the group and its independent leaves. Admitting a nested free-text leaf replaces that leaf in place with `do [#id]` (`#freetextqueue`); it does not flatten or duplicate the row. Indented `-` children form unordered groups, while sibling `1.`, `2.`, ... children compile at ingress into the same canonical dependency projection used by explicit `after=` metadata. Ordered group subtrees connect their leaf frontiers: every entry leaf in a later sibling depends on every terminal leaf in the preceding sibling. The parser and renderer preserve indentation and exact ordered markers, operator reordering re-derives edges, and priority/DAG maintenance never flattens the tree. A selected leaf is echoed as its nest vector `root parent: parent: item` (`#nestvector`). Submission includes the authored text of bare tracked references on that path, the original queue address, and the complete prompt tree (`#nestsubmit`). A written question and its direct, unnumbered yes/no reply stay in the queue as one prompt path during free-text admission. The same rule applies under `agent:loop`, `agent:review`, `agent:backlog`, `agent:icebox`, `agent:github`, `agent:gitlab`, and `agent:jira`. Claims, `--item`, strikes, lifecycle markers, and steering target the leaf. A blocker on a parent cannot hold a descendant leaf.

**Live nesting:** When a seen or offered prompt gains executable children, the next work-pool checkpoint derives dispatch from the current editor revision. It offers the leaves without waiting for a disk save or the prose steering debounce. Lifecycle projection renders the structural parent without a marker. If a worker had already bound to the old parent, the same generation can still report against its original identity. Unrelated queue closeout preserves this binding while the parent exists as context, even after its leaves settle. Leaf dispatch proceeds independently. `queue claims` exposes the exact retained response, and `queue lineage` exposes its repository evidence.

**Inert list comments:** In every list-backed component (`agent:run`, `agent:loop`, `agent:queue`, `agent:backlog`, `agent:review`, and `agent:icebox`), a leaf whose entire trimmed item payload uses either the alternate Markdown comment form `- [//]: # (comment)` or an Obsidian comment is annotation, not work. Obsidian comments may be the single-line form `- %%comment%%` or a balanced multiline child whose list-item payload is only the opening `%%` and whose more-indented body ends at a more-indented `%%` delimiter. The whole leaf is inert even when nested inside a group: the binary preserves the authored bytes, including indentation and multiline response prose, but excludes them from typed list items, executable prompts, orchestration tasks, and tracked-work checkbox/id canonicalization. When every descendant of a queue item is an ordinary complete list comment, the item is not a claimable head and does not receive the pending outbox marker (`📥`, `#commentonlyoutbox`). Those notes do not make it a context group, so settlement does not strike the heading or synthesize a follow-up child. A real prompt descendant keeps the ordinary group rule, and an item with no children stays executable. The exact single-line `%% parked %%` child is the explicit hold: it keeps its parent out of executable-head and subagent-dispatch projections until the operator removes or changes that comment, while preserving the authored parent tree. Claim projection may still show `📥` on that held parent so a stale running glyph clears; the row stays unclaimable. A pull-request URL is a second exception when every descendant is a list comment (`#prurlcommentnote`): those comments are notes, not completion of the pull request and not a prompt to act on it. The row stays the bare navigation heading (`- ### https://github.com/<owner>/<repo>/pull/<n>`), with no strikethrough and no generated queue id, and it is excluded from executable-head, dispatch, stable-id admission, and answered-head strike. A real prompt child under that URL is unchanged, and a pull-request URL with no children remains executable. A leaf that merely contains comment syntax alongside other text, an unbalanced opener, or a closing delimiter outside the item's indentation remains ordinary list content. A pull-request queue tree (a top-level head whose whole work text is one GitHub pull-request or GitLab merge-request URL, with at least one child) may carry one binary-owned status comment child, `%% <status> %%` with status `merged`, `closed`, `draft`, `changes requested`, `review requested`, `unresolved threads`, `approved`, `review required` or `open` (`#prstatusmarker`, see SPEC.md): it is an ordinary inert list comment, kept equal to the request's observed workflow status and rewritten in place, never added to a childless URL head or a claimed one. The same tree also carries one `%% <branch-name> %%` child for the head branch, placed before the status comment and rewritten in place when the branch changes. It also carries the request title as the first direct child, `%% <title> %% <!-- agent-doc:pr-title -->`, rewritten in place when the title changes. A hand-placed `%% <title> %%` with the same text is left as the operator wrote it.

**Comment leaves and blank subitems (`#commentleaf`, `#blanksubitem`):** an empty Obsidian comment child (`%% %%`, `%%%%`) and a blank subitem (an indented list marker with no text: `  - `, or `  -` once an editor strips the trailing space) are comment leaves. The operator leaves one under any queue row as a placeholder for agent-doc to fill, for example under a pull-request URL whose title, branch, and status comments the binary writes (`#prstatusmarker`). A comment leaf is not work. The queue keeps its exact bytes where the operator put it, through parse, render, runtime projection (claim, seen, and pending glyphs on any row), retained rebase, and merge. A parent whose only descendants are comment leaves and other list comments is held like a comment-only row (`#commentonlyoutbox`): it is not claimed, not run, and not admitted a queue id; a pull-request URL with only those children is a navigation heading (`#prurlcommentnote`). The pull-request marker writer treats the leaf as the first non-comment child, so the title, branch, and status comments go above it and the leaf stays last. A leaf is a hold only while the operator's document holds it: an agent-side copy the operator never had, or has deleted, is not written back. A top-level empty marker (`- ` left by pressing Enter after a row) is still an editor placeholder, not a leaf, and the queue drops it.

**Scheduling precondition (`#backlog-not-before`):** an open backlog/icebox item may carry a `not-before=YYYY-MM-DD` token in its text declaring an earliest eligibility date. While the system clock's UTC date is *before* that threshold the item is **held out of the backlog→queue sync** (`pending::active_item_ids`, `active_item_priorities`, and `active_enqueue_item_ids` all exclude it), so a `queue`-attributed backlog does not enqueue work scheduled for the future — an explicit `:inbox_tray:`/`/enqueue` marker does not override an unmet date. On or after the threshold date the item becomes eligible and syncs like any other open item. The item stays a normal open `[ ]` entry in the backlog the whole time (it is a soft schedule, not a `[/]` gate, and it is not auto-gated). The token must start at a word boundary and parse as a strict `YYYY-MM-DD`; a malformed value is ignored (treated as no precondition rather than silently held). Day arithmetic uses a proleptic-Gregorian `days_from_civil` so no date dependency is required. Pure logic: `pending::item_not_before_day` / `pending::item_precondition_unmet` / `pending::today_civil_day`.

**Typed long-running condition (`#untilcondition`):** an open tracked item (backlog/pending, review, or todo) may wait on a condition the controller observes with no model turn. It is written as an `until=<kind>:<args>` token in the item text (word boundary as for `after=`; the value runs to the next whitespace, trailing `)`, `,`, `;`, `.` dropped), or as a stays-open clause `(stays open: until <kind>:<args>)` whose body states a vocabulary kind after the word `until` (up to the first `;`; prose such as `blocked until the vendor ships` is not a condition). A token or clause inside inline code is prose about the syntax and is ignored. The vocabulary: `time:<iso>` (`YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM[:SS]` with optional `Z` or `±HH:MM`; no offset means UTC) is true once the clock reaches the instant; `pr:merged <pull URL>` is true once the upstream observation cache (`.agent-doc/state/github-upstream-state.json`, `#operatorshouldnneed`) records the pull request merged; `issue:closed <issue URL>` is true once it records the issue closed. In the token form the URL follows the verb after `:` (`until=pr:merged:https://github.com/o/r/pull/461`). The URL joins the existing watch set because it is cited by an open item, so no new poller runs; while the condition is pending the scheduled refresh re-polls it every `GATING_OPEN_TTL_SECS` (120 s) instead of the audit TTL (`#untilcondition`, `07-orchestration-commands.md`). It is the item's trigger, not its completion evidence: a URL an item names only inside a condition never makes the `stale_tracked_item` / `stale_queue_head` signals call the item likely DONE or MOOT and records no `closes` (`#prannotate`) edge; the same URL cited elsewhere in the item text still counts (`02-document-format.md`, `#operatorshouldnneed`). Three probe kinds read observations the scheduled upstream refresh records for pending conditions (`agent_doc_preflight_io::until_probe`): `issue:comment-after <issue or pull URL> <iso>` is true once the newest conversation comment was created strictly after the instant (token form `until=issue:comment-after:<url>@<iso>`; a pull URL is canonicalized to its issue URL); `ci:green <owner>/<repo>@<ref>` is true once the combined check status (`statusCheckRollup`) of the commit `<ref>` resolves to is `SUCCESS` (pending, failure, no checks, or an unresolved ref are false; token form `until=ci:green:<owner>/<repo>@<ref>`); `release:asset <owner>/<repo>@<tag> <glob>` (or a `https://github.com/<owner>/<repo>/releases/tag/<tag>` URL in place of `<owner>/<repo>@<tag>`) is true once the release tagged `<tag>` has an asset whose name matches the shell glob (`*`, `?`, case-sensitive; token form `until=release:asset:<owner>/<repo>@<tag>:<glob>`). The repository is required: a bare `release:asset <tag> <glob>` is malformed. Any other kind (`pr:approved`, `deploy:done`, …) is unsupported and a supported kind with bad arguments is malformed: both fail closed (the row stays blocked, labelled `until-unsupported` / `until-malformed`) and preflight warns `until_condition_invalid` with the reason and the supported vocabulary. Every condition on an item must hold. A worker's `BLOCKED-BEHIND` hand-back may write the condition (`#externalblockerhandback`). A live agent queue row's own well-formed `until=` token gates that row too, keyed by its gate id (leading tracked `[#id]`, else its stable id or trailing `[#q-…]`); on a queue row a malformed or unsupported token is prose, not a gate (`#untilcondition`). An `after=` list may name an upstream artifact instead of an `#id`, on a tracked item or a queue row: `after=<pull URL>` reads as `pr:merged <pull URL>` and `after=<issue URL>` as `issue:closed <issue URL>`, with the same key, met marker, polling, blocker label and gating as the `until=` token, and the order tree draws it as an `after` edge. Any other reference there (the `owner/repo#N` short form, which does not say pull request or issue, or another URL) is malformed on a queue row too, because `after=` is never prose: it fails closed and preflight warns `until_condition_invalid`; it never becomes a fake id such as `https`. `after=#id` is unchanged. Semantics are in `07-orchestration-commands.md` (`#untilcondition`).

**Nested checklist support:** A tracked backlog/icebox item is the flush-left tracked parent line (`- ...` or `1. ...`) plus any following indented continuation lines (nested lists, dependency notes, indented paragraphs, etc.) up to the next flush-left tracked item or other non-indented structural content. Those continuation lines move with the parent item during reorder/transfer, survive backfill/edit/done transitions, and are reaped together with the parent when it reaches `[x]`.

Indented child task lines are canonicalized when they look like list items: the binary inserts missing checkboxes and nested ids shaped like `[#parentid-abcd]`, where `parentid` is the owning flush-left tracked item's id and `abcd` is a generated suffix. Those nested ids stay subordinate to the parent continuation block — they are not independent reorder/done targets unless the child is promoted to its own flush-left tracked entry.

**Adding an item with nested sub-items (`#nestedtodoadd`):** every tracked-work add flag takes one multi-line value whose later lines are the item's nested sub-items, one indented `  - <text>` row each (`--backlog-add $'id=pmsync Sync PM state\n  - GitHub issues\n  - Jira tickets'`; likewise `--backlog-add-gated`/`-after`/`-before`/`-back`/`-to` and the `--icebox-add*` flags). The backlog and icebox flags file the lines as the item's continuation, which canonicalization turns into tracked subtasks (`  - [ ] [#pmsync-abcd] GitHub issues`). A replay compares nested list lines with their checkbox and leading own id stripped (`backlog::nested_line_identity`), so a replayed add, auto id or explicit id, is a no-op even after canonicalization or an operator check-off of a subtask. Before this, an auto-id replay filed the item a second time and an explicit-id replay failed `#preset-item-id-collision-enforce`. `--todo-add` also accepts a subtree of indented bullets, including several levels and independently selectable checkbox rows ([§2 nested Todo sub-items](02-document-format.md)).

**Plan range across queue sections (`#nestsubmit`):** A plan's dispatch batch ranges across every `agent:run` and `agent:loop` in document order, including sections defined after another run. Each head's submitted prompt tree and origin queue id come from the section that contains that head, so a later section's subprompts and follow-ups are not attached to the earlier selected queue.

## Implementation plan

1. **Rust — commands** (`src/write.rs`, `src/pending.rs`):
   - `--backlog-add <text>` (supports canonical `id=<custom> ` syntax and compatibility `[#custom] ` input)
   - `--backlog-add-to <file> <text>` for explicit cross-document backlog targets
   - `--done <id>`
   - `--backlog-gate <id>` (Gated lifecycle; legacy `--pending-gate`)
   - `--backlog-ungate <id>` (Gated lifecycle; legacy `--pending-ungate`)
   - `--backlog-edit <id> <text>`
   - `--backlog-clear`
   - `--backlog-reorder <ids>`
   - `PendingState` enum: `Open | Gated | Done`. Parser accepts `[ ] | [/] | [x]`; renderer emits the reverse.
   - Hash generation helper in `src/pending.rs`.
   - State transition validation (see matrix above) enforced at the `backlog_cmd` layer.
   - Enforcement: reject `replace:pending` blocks in parsed patches.

2. **Rust — preflight** (`src/preflight.rs`):
   - Lazy backfill: assign missing hash IDs.
   - Lazy backfill: insert missing `[ ]` checkboxes (never `[/]` — gated state is always explicit).
   - Reap: remove `- [x]` lines only. `[/]` is skipped unconditionally.
   - Reorder detect: diff ID order, emit `backlog_reordered` flag in JSON.
   - Emit `backlog_gated_count` alongside existing counts in preflight JSON.

3. **Skill — runbook** (`.claude/skills/agent-doc/SKILL.md` §1b):
   - Document `--backlog-gate` / `--backlog-ungate` alongside existing granular flags.
   - Guidance: when agent lands code that cannot ship immediately (awaiting release, telemetry, field validation), call `--backlog-gate <id>` instead of leaving `[ ]` with prose "awaiting X".
   - Respect `backlog_reordered: true` — do not reorder this cycle.
   - For plan-backed work, create the plan file first and include its path in
     the backlog item text in the same cycle.

4. **Release discipline:**
   - `Gated` lifecycle ships in its own release (**v0.32.6**), NOT bundled with the `#eg0w` CommitLock release (v0.32.5). Reason: the CommitLock fix gets clean field validation first; mixing gated-state into the same release confuses the field-test signal.
   - Post-v0.32.6 release, retag `#a002`, `#64mb`, `#eg0w` to `[/]` by hand — nice closed loop validating the new workflow on its own implementation.

5. **Feedback memory:**
   - Update `feedback_pending_patch_every_cycle.md` to reflect the new invariant.
   - Or replace with `feedback_pending_granular_ops.md`.

## Migration

No explicit migration command. First preflight after upgrade lazy-backfills. Docs stuck on the old schema self-heal on next open.

## Open questions

- Should `--done` reap immediately, or only mark `[x]` and let preflight reap on the next cycle? Default: mark-only (preflight is the single reap path). Add `--reap` flag later if needed.
- `agent:done` is the canonical completed/reaped archive component. `agent:backlog-done` and `agent:pending-done` are not accepted as aliases; migration rewrites both to the canonical marker.
- Should the hash prefix be rendered-visible or hidden behind a comment? Visible — transparency wins, and grep-ability is too useful to lose.
- Reorder flag scope: one cycle, or persistent until user signals otherwise? One cycle — simpler invariant, lower risk of the skill getting stuck refusing to reorder.
