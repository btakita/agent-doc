> Extracted from SPEC.md — see [index](../SPEC.md)

# Document Format

## Session Document

### Heading hierarchy

A session document may have one document-title H1 (`# Session: …`). New empty
Markdown documents scaffold that title from the filename. Existing documents
without an H1 remain valid: maintenance does not invent a title or rewrite
operator-authored headings merely to backfill hierarchy.

Managed top-level components are H2 sections (`## Status`, `## Run`,
`## Exchange`, and so on). An assistant response cell inside `agent:exchange`
is an H3 section whose canonical heading starts with `### Re:`. Component
sections are not promoted to H1, and response cells are not promoted to H2.

At the assistant-owned response-capture boundary, agent-doc normalizes
`## Re:` and deeper `#### Re:` through `###### Re:` variants to `### Re:`
outside Markdown code fences. This is a generated-response repair, not a
document-wide migration: agent-doc does not scan and rewrite an existing H2
that the operator may have authored.

Frontmatter fields:
- `agent_doc_session`: Document/routing UUID — permanent identifier for tmux pane routing. Legacy alias: `session` (read but not written).
- `agent_doc_format`: Document format — `inline` (canonical), `template` (default: `template`). `append` accepted as backward-compat alias for `inline`.
- `agent_doc_write`: Write strategy — `merge` or `crdt` (default: `crdt`).
- `agent_doc_mode`: **Deprecated.** Single field mapping: `append` → format=append, `template` → format=template, `stream` → format=template+write=crdt. Explicit `agent_doc_format`/`agent_doc_write` take precedence. Legacy aliases: `mode`, `response_mode`.
- `agent`: Agent backend name (overrides config default)
- `model`: Model override (passed to agent backend). Overridden by harness-specific fields when present.
- `claude_model`: Per-harness model override for Claude Code sessions. Takes precedence over `model` when running under Claude Code. The short alias `opus` is **deferred**: agent-doc passes it through verbatim as `claude --model opus` so Claude Code resolves its current latest opus, and response attribution is self-stamped by the running agent rather than a pinned version. Explicit concrete ids (e.g. `claude-opus-4-8`) pass through unchanged for users who want to pin a version.
- `codex_model`: Per-harness model override for Codex sessions. Takes precedence over `model` when running under Codex.
- `opencode_model`: Per-harness model override for OpenCode sessions. Takes precedence over `model` when running under OpenCode.
- `subagent_model`: Default model override for queue-dispatched subagents. A selected queue's `model=` attribute, then applicable structured preset metadata, takes precedence.
- `subagent_effort`: Default reasoning-effort override for queue-dispatched subagents. A selected queue's `effort=` attribute, then applicable structured preset metadata, takes precedence.
- `subagent_agent`: Default harness for queue-dispatched subagents (`#stageagentharness`): `claude` or `codex`. A ` |>` stage's or queue row's own `agent=`, the selected queue's `agent=` attribute, then applicable structured preset `agent:` take precedence. Unset keeps the coordinator's own harness.
- `branch`: Reserved for branch tracking
- `terminal_host`: Terminal presentation override — `auto`, `ide`, `external`, or `none`. Resolution then falls back to project and global `[terminal].host`; it does not name the tmux session.
- `agent_args`: Additional CLI arguments for the active agent process (space-separated string)
- `claude_args`: Additional CLI arguments for the `claude` process (space-separated string, see §6.1)
- `codex_args`: Additional CLI arguments for the `codex` process (space-separated string, see §6.1)
- `opencode_args`: Additional CLI arguments for the `opencode` process (space-separated string, see §6.1)

All fields are optional and default to null. Resolution: explicit `agent_doc_format`/`agent_doc_write` > deprecated `agent_doc_mode` > defaults (template + crdt). The body alternates `## User` and `## Assistant` blocks (append format) or uses named components (template format).

## Frontmatter Parsing

Delimited by `---\n` at file start and closing `\n---\n`. If absent, all fields default to null and entire content is the body.

### Project preset defaults

An optional `.agent-doc/project.md` supplies project-wide prompt preset defaults
using the same YAML frontmatter syntax as a session document. Only its
`macros` map (including the `prompt_presets` and `presets` aliases) is
inherited from frontmatter. Other frontmatter fields are inert for session documents; project
routing, session identity, harness choice, and write policy remain
document-local. `agent:rules` blocks in every ancestor `.agent-doc/project.md`
are a separate inherited body surface, described below.

Project preset resolution is a read-time overlay, not template expansion or
synchronization:

1. Starting from the session document, use the established nearest
   `.agent-doc/` project-root walk. If no project root or no
   `.agent-doc/project.md` exists, preserve the document's current behavior.
2. Parse the project file's frontmatter and use its resolved presets as
   defaults. A present but unreadable project file or malformed frontmatter is
   an error; silently ignoring it would make authorization depend on which
   resolver happened to run.
3. Overlay every declaration from the session document. A local declaration
   with the same name wins, including a null/in-progress or malformed local
   value: declaration itself shadows the inherited default and prevents an
   older project authorization from resurfacing while the operator edits it.
   Within either file, the existing alias rule still applies:
   `macros` wins over `prompt_presets`, which wins over `presets`, on a
   same-file name collision.
4. Resolve consumers from the effective overlay on every read. Changes to
   `.agent-doc/project.md` therefore apply to existing project documents
   without rewriting them. Ordinary parse/write and closeout paths serialize
   only the session document's local frontmatter; inherited presets are never
   copied into it.

Structured inherited presets retain their project-relative runbook semantics.
Frontmatter inheritance is intentionally limited to presets; sharing more
frontmatter requires a separate field-by-field contract rather than implicitly
inheriting every key.

`agent:rules` in every `.agent-doc/project.md` is a separate inherited body
surface. Preflight walks from the nearest project root through its
ceiling-bounded ancestors, the same walk as project preset defaults, and does
not stop at a nested `.git`. It composes every `agent:rules` body in each
existing project file, farthest ancestor first and in file order within that
file, then every `agent:rules` body in the session document, in file order, and
injects the result as `agent_rules` on the cycle contract
(`agent_rules_guidance` accompanies a non-empty list). Session rules add to
project rules; they do not replace them. When the session document is one of
those project files, that file is read once, as the session. A missing project
file is skipped. A markdown list is one rule per item. Free text is one rule
as written. Several blocks are allowed in any of these files. A content-only
edit does not start a turn. A readable project file whose component markers do
not parse contributes no rules and does not by itself fail admission. Preset
resolution still fail-closes when that same file cannot be read or its
frontmatter is malformed.

### First principles (`#firstprinciples`)

A principle is the top layer of the decision hierarchy: principles, then
standing decisions, then decisions, then tracked items. It is an
`agent:rules` list item (or free-text rule) whose first line reads
`principle [#id]: <statement>` (`principle` in any case; `#id` without
brackets is accepted). The id uses ASCII letters, digits, `-`, `_` and `.`,
starting with a letter or digit. Indented continuation lines may carry a
`rationale:` (later lines extend it) and a `scope:` (`global`, `project`, or
`document`; `session` means `document`); continuation lines before the first
field extend the statement. A field line may start with `- `.

```markdown
<!-- agent:rules -->
- principle [#editor-authority]: Editor-visible operator text is authoritative.
  rationale: The operator reads and edits the editor buffer; disk can lag.
- Run the focused test before the full suite.
<!-- /agent:rules -->
```

Preflight reads principles from three layers, farthest first: the global
principles file `~/.config/agent-doc/principles.md` (or under
`$XDG_CONFIG_HOME`; its `agent:rules` blocks hold principles only, and a plain
rule there is reported and ignored), every ancestor `.agent-doc/project.md`
(the same walk as `agent_rules`), and the session document. The effective
scope is where a principle is written (`global`, `project`, `document`); a
declared `scope:` that disagrees is a `principle_scope_mismatch` warning that
names where to move it, and the binary never copies a principle between
files. A nearer principle with the same id replaces the farther one in place
and lists the replaced sources in `overrides`; a second principle with one id
in the same file is a `principle_duplicate_id` warning and the first applies.
A rule that starts like a principle (`principle` followed by `[#id]`, `#id`,
`[id]`, or `:`) but has no valid id or no statement stays an ordinary
`agent_rules` entry with a `principle_malformed` warning, so nothing the
operator wrote is dropped (`#principlemissinghashwarning` covers `[id]`, the
missing `#`). Prose that merely opens with the word ("Principle of least
surprise applies.") is not reported. Principle items are not also
`agent_rules` entries.

The composed list is `principles` on the cycle contract (`id`, `statement`,
optional `rationale`, `scope`, `source`, optional `overrides`), with
`principles_guidance` when the list is non-empty: decide without asking when
the principles settle a question, citing each as `[#id]` with a one-sentence
inference; otherwise ask once, listing the bearing principles, the missing
premise, and the answer they recommend; never act against a principle
silently. Content-only edits of principles do not start a turn. Principle
problems are preflight warnings and never fail admission.
`agent-doc principles <FILE> [--json]` lists the composed principles and
their warnings without running a cycle, and `agent-doc lint` prints the same
warnings (`#firstprincipleslist`, see
[Core Commands: principles](07-core-commands.md#principles)).

The global file is the hook for an operator philosophy repository: the
binary reads only that file and never reads a philosophy repository itself,
so an operator who keeps values elsewhere (for example `axiology.md`)
generates or symlinks the global file from it.

The pure model lives in crate `agent-doc-principles`. Its `derivation`
module models derivations for the decision graph: a derivation links premises
(principles, standing decisions, decisions, and facts) through a stated
inference to a conclusion (a decision's answer), with status
`operator_confirmed`, `agent_derived_unreviewed`, or `rejected` (rejecting a
step never rejects its premises). It answers "why was this decided" as a
cycle-safe chain through derived premises, lists every live conclusion a
changed premise reaches (unreviewed derivations are re-derived; confirmed
ones are flagged for the operator, never rewritten), and flags live
derivations of one decision that reach different answers (same premises: an
inference is wrong; different premises: the premises conflict). `agent-doc
decision why` prints the chain for a decision (`#firstprincipleswhy`,
[§16](16-mutable-decisions.md)), including the steps `agent-doc decision
derive` stores in the decision-graph tables (`#firstprinciplesstore`).

#### Premise changes (`#firstprinciplesrederive`)

A fact is an `agent:rules` item whose first line reads
`fact [#id]: <statement>` (`fact` in any case; `#id` without brackets is
accepted; continuation lines extend the statement). Facts are premises such
as "credentials are JWS". They are read from every ancestor
`.agent-doc/project.md` and the session document (not the global principles
file); a nearer fact with the same id replaces a farther one and lists the
replaced sources in `overrides`. A second fact with one id in the same file is
a `fact_duplicate_id` preflight warning and the first applies; a fact written
in the global principles file is a `fact_in_global_file` warning and is
ignored. A fact item stays in `agent_rules` as written. An item that starts
like a fact (`fact` followed by `[#id]`, `#id`, `[id]`, or `:`) but has no
valid id or no statement is a `fact_malformed` warning
(`#factmalformedwarning`): it stays an ordinary `agent_rules` entry and is not
a premise, or is ignored in the global principles file. Prose that merely
opens with the word ("Fact checking comes first.") is not reported.
`agent-doc principles`
lists the facts in scope beside the principles, and `agent-doc lint` prints
the fact warnings beside the principle warnings (`#firstprinciplesfactlist`).

Every preflight takes a SHA-256 digest of each principle's and fact's
statement in scope for the document (whitespace runs collapse first, so
reflowing a statement is not a change) and compares the digests with the ones
in the project `state.db` (`premise_statement_hashes`, per document). A
premise whose digest differs is `changed`; one that is gone is `removed`. A
new premise, or one that only moved to another file, is not a change. The
first pass for a document records a baseline and reports nothing.

Each change reaches the cycle contract as a `premise_changes` entry:
`premise` (`kind` `principle` or `fact`, `id`), `change`,
`previous_statement`, `statement` (absent when removed), `source`, and
`affected`: every live derivation (the steps stored by `agent-doc decision
derive`, `#firstprinciplesstore`, with the reviews the document shows
applied) that rested on the premise, directly or
through a derived decision, with action `rederive` (an unreviewed agent
derivation: derive it again from the current premises) or `flag` (an
operator-confirmed derivation: show the operator, never rewrite it).
`derivation_contradictions` carries `Graph::contradictions()` (live
derivations of one decision reaching different answers, `same_premises` or
`different_premises`). `premise_changes_guidance` is present when either list
is non-empty.

The stored digests advance only when a turn starts (a preflight that is not a
probe and has document changes or selected queue prompts). A principle edited
on its own starts no turn, so its change is reported again on the next turn
that runs instead of being spent on a contract nobody acts on. Until
derivations have a durable store, `affected` is empty and there are no
contradictions; the premise changes themselves are still reported.

## Components

Documents can contain named, re-renderable regions called components:

```html
<!-- agent:status -->
content here
<!-- /agent:status -->
```

Marker format: `<!-- agent:{name} -->` (open) and `<!-- /agent:{name} -->` (close). Names must match `[a-zA-Z0-9][a-zA-Z0-9-]*`. Components are patched via `agent-doc patch`.

An opening marker may share a line with any ATX heading, for example
`## Run <!-- agent:run priority subagents -->` or
`## Queue: Main <!-- agent:run id="main" subagents priority go -->`.
This holds for every component kind, and the heading
text need not match the tag name. The rule stays strict:

- The prefix is an ATX heading and nothing else: up to three spaces of
  indentation (no tabs), one to six `#`, a space or tab, then any heading text,
  which may be empty (`## <!-- agent:run -->`). `##Queue`, `####### Queue`,
  list items, blockquotes, and other prose before a marker are not headings.
- The heading text holds no other HTML comment (`<!--` or `-->`) and leaves no
  inline code span or double-quoted span open at the marker. An open span would
  make the element parser treat the marker as prose while a line scanner still
  saw an opener, so such a prefix is refused for all of them.
- Only whitespace may follow the marker on its line.
- Only opening markers qualify. A closing marker after a heading
  (`## Done <!-- /agent:run -->`) is `non_standalone_component_marker:/agent:run:close:lineN`.
- A marker line inside fenced or indented code is content, heading or not
  (`#fencedmarkerscan`).
- The heading text is never part of the component body: the body starts after
  the opener, and the heading stays verbatim on its line through parse, the
  template-structure guard, merge, and commit.

Through 0.35.554 the heading text had to equal the tag name (`## Run` with
`agent:run`). On 2026-10-26 the JetBrains template-structure guard refused every
save of a document carrying `## Queue: Main <!-- agent:run id="main" ... -->`
363 times as `non_standalone_component_marker:agent:run:open:line836`, so the
editor and disk diverged until the operator split the line. Other prose welded
before or after a marker remains structural corruption.
One predicate owns this heading-anchor rule
(`agent_doc_element::element::component_heading_prefix_matches_tag`), and
every opener scanner calls it: the element parser, the structural-corruption
gate, the markdown-AST overlay (`agent_doc_markdown_ast::overlay::parse_open_marker_line`)
that `respond`, queue consumption, and node-keyed mutations resolve
components through, the document-cell merge body scan, and the CRDT relay's
marker-line removal guard (`#markerlineedit`). The JetBrains plugins'
template-structure guard calls the same Rust rule through the
`agent_doc_normalize_template_structure` FFI, so it keeps no Kotlin copy. A heading-anchored
opener therefore exists for all of them or for none: `respond` must never
report ``component `queue` was not found`` for a document whose
`read --component`, `patch`, and `lint` accept that component (GH #374).
Line scanners that match raw tag names and then look a component up in the
overlay map the raw name through `overlay::projected_component_name` first
(`run` and `loop` project to `queue`), so an `agent:run` component merges by
node identity exactly like `agent:queue` instead of being dropped.
The same holds for `--backlog-add` (GH #378). Its same-cycle backlog→queue
mirror has one target, `agent_doc_queue::backlog_sync::mirror_queue_component`
(the first non-repeating `agent:run`, never an `agent:loop`), and every step of
that mirror reads that same component: the `go`-mode gate, the pre/post id diff,
and the recovery-baseline adoption that the closeout commits from. Reading the
first `queue` component instead picks a sibling `agent:loop` above the run,
which silently dropped the mirror (or committed the backlog row without its
queue row) whether or not the openers are heading-anchored. The controller's
queue-completion projection, which every `commit_document` derives, resolves
components through the overlay, so a heading-anchored `agent:run` whose
heading text does not name the tag is found there too, and a document with no
runnable component projects no completed queue heads rather than failing the
commit with ``component `queue` was not found``.

**A component ends only at its own close (`#componentownclose`).** Each
`<!-- agent:NAME ... -->` opener's span ends at the next unmatched
`<!-- /agent:NAME -->` with the same raw name. A close that names a different
component never ends the open one, and the open one never extends past it into
a sibling. An opener with no close, a close that names another component
(`opened 'agent:loop' but closed '/agent:todo'`), and a close with no opener
are all component parse failures
(`agent_doc_element::element::component_parse_failure`). Every path that
rewrites, merges, or adopts a document fails closed on a parse failure. It never
guesses a span:

- The strict element parser returns the error with both marker lines. Every
  span rewrite built on it (the loop restore, queue writes, `patch`) refuses.
- The markdown-AST overlay finishes a component left open by a foreign close as
  dangling at that close. Rows after a sibling's close are never collected as
  its items.
- `agent_doc_merge::merge` refuses when the operator side, the agent side, or
  the engine's result has a parse failure (`MergePlan::structure_refusal`). It
  then sets `fell_back` and hands back the operator text unchanged. The span
  merge would otherwise pair the opener with end-of-document, buffer every
  following component as its body, and re-emit a sibling after them.
  Preflight admission logs `component_structure_refused` and proceeds on the
  authority.
- Document authority never moves to a structurally invalid buffer. A fresh
  controller's retained editor reseed (after a recycle) stays behind its
  reseed fence while the reseeded text has a parse failure. The text is not
  readable as current text and does not pass the commit barrier, so retained
  persistence, snapshots, and commits cannot adopt it. The hub keeps absorbing
  the editor's ops, so the reseed
  completes on the first op after the operator repairs the markers.
- A running controller applies the same fence to a live editor update that
  removes a marker and breaks the pairing (`#replica-structure-guard`). The
  relay does not restore the last valid text over the editor, push it back to
  the editor, or force the editor to reproject. The hub keeps the operator's
  ops, so the editor buffer and the relay hold the same text. While the
  canonical still fails to parse, it is fenced
  (`RelayHub::component_structure_refusal`). It is not current text and does
  not pass the commit barrier. The last valid revision therefore stays the
  persisted, snapshotted, and committed one. The first op that leaves the
  markers paired releases the fence, and that op is adopted as ordinary current
  text. The fence is carried across a controller handoff in the retained
  canonical projection. On 2026-10-26, after the reseed fix, an
  already-running controller still reverted the incident edit (gap 2).
- A controller applies the same fence to disk text it adopts without an editor
  update (gap 3). A cold controller start with no editor handover (no hub, no
  retained projection, and no retained editor frontier) seeds the relay from
  disk, unless the predecessor recorded an unsaved canonical against disk that
  is still that baseline (`#unsavedcanonicalcarry`). That carried cut is not
  judged as a new disk adoption and is not written back to disk. A disk seed
  judges its text against the last valid revision: the durable
  snapshot, else `HEAD:<doc>`. The first one whose markers pair is used.
  An out-of-band disk rebuild at the commit barrier (`#staleinmem`) judges the
  disk text against the pre-rebuild canonical instead. When the disk text fails
  to parse and lost a marker line that the revision had (the same lost-marker
  test as the live guard), the hub keeps the disk bytes and fences them. The
  editor bootstraps exactly what it shows, and disk is never rewritten. The
  fenced text is not current text and does not pass the commit barrier, so the
  last valid revision stays the snapshotted and committed one. The editor op or
  disk restore that pairs the markers again releases the fence. Disk text that
  is as broken as every valid revision it could be judged against, or that
  lost no marker line, is adopted as before and logged
  `crdt_disk_seed_component_structure_unfenced`. A fence there would wedge a
  document the operator did not break.
- Each refusal is surfaced to the operator at ingest, with the markers, lines,
  and repair. ops.log gets `crdt_replica_reseed_structural_refused`, or
  `crdt_replica_update_component_structure_fenced` plus
  `crdt_replica_update_component_markers_removed` for a live update, or
  `crdt_disk_seed_component_structure_fenced` (with `source=` and
  `baseline=snapshot|head|pre_rebuild_canonical`) for adopted disk text. A
  repair logs `crdt_replica_reseed_structural_cleared`,
  `crdt_replica_update_component_markers_repaired`, or
  `crdt_disk_component_markers_repaired`. The binary also
  writes `.agent-doc/state/editor-route-errors/<doc>.txt`, which the JetBrains
  plugin shows as the editor's `⚠ agent-doc:` status. Promotion clears it.
  agent-doc never reverts the operator's text to repair it. The editor buffer
  stays authoritative, and the guidance points to the marker lines or to
  `git show HEAD:./<doc>`.
- An editor edit that removes a marker is also warned about at edit time,
  before its captured ops are recorded (gap 1 of the todo-collapse fix). The
  editor-op path (`agent_doc_record_editor_ops_json`) carries only offsets and
  lengths, so nothing downstream of it can see that a deleted range held a
  marker. While the editor replica is detached, for example across an install
  recycle, no relay update carries the edit either. The JetBrains plugin
  therefore passes each burst's attested pre-text and resulting buffer to
  `agent_doc_check_editor_ops_component_markers`. That check applies the live
  fence's own predicate (`agent_doc_crdt_relay_io::edit_removed_component_marker`:
  a new `parse_error:` in a sound document, caused by a deleted marker line) and
  writes the same `⚠ agent-doc:` diagnostic, logging
  `editor_ops_component_markers_removed`. A burst that turns a document whose
  markers do not pair into one whose markers do clears it
  (`editor_ops_component_markers_repaired`). The plugin re-renders the status
  label from the last controller frame and raises one Event Log warning per
  break. The check only warns: the editor text is never changed, and the burst
  is still recorded.

On 2026-10-26 one editor transaction in `agent-doc-bugs.md` deleted 4,596
bytes. The span ran from just after the loop's Watch row up to
`<!-- /agent:todo -->`, and it took `<!-- /agent:loop -->`, `## Todo`,
`<!-- agent:todo -->`, and six todo items. The IDE autosaved the result. An
install recycle then started a fresh controller, and the re-registered editor's
reseed promoted that buffer to canonical (`retained_persistence_applied ...
proof=exact_disk`). The reseed happened even though the durable ingest was
`StructuralQuarantined`. The regression fixture
`agent_doc_element::sibling_span_fixture` replays that shape in both opener
spellings for the parser, overlay, merge, loop restore, preflight admission,
relay hub, and the recycle and re-registration sequence.

The document-cell merge pairs each component across base, agent, and operator
by **component identity**, never by name alone: the projected name, the
effective `id=`, and the occurrence among that side's components with the same
name and effective id. The effective id is the explicit `id=` value (a bare
`id`, an empty value, or `true` is no id); a runnable component without one
takes its canonical queue id from the shared identity rule
(`#idlessqueueidentity`, below): a lone unkeyed queue has the legacy queue
identity `default`, so `<!-- agent:run -->` and
`<!-- agent:run id=default -->` are one component, and the document's one
id-less `agent:run` / one id-less `agent:loop` pair as `run` / `loop` wherever
the operator moves them. Any other unkeyed component (a kind-ambiguous queue,
or a non-queue component) has no id and pairs by document-order occurrence
among the unkeyed components of its name. Pairing is exact: a component is never merged against
a same-name component with a different id, and one with no counterpart is
classified on its own side (operator-only components keep their operator
items; agent-only components are carried over). Each operator opener resolves
to the overlay component that starts on that line, so in a document with
`agent:run id="main"` and `agent:loop id=issues` each queue's items merge
against their own queue's items, including when the operator reorders the
queues, and an item id shared by both queues stays two independent nodes.
Before, the merge took the first component of the projected name on every
side, so the second queue was merged against the first one's items.

**Fenced markers are content for every line scanner (`#fencedmarkerscan`).**
A component marker line that starts inside fenced or indented code is
content, never an opener or a closer. Line scanners that walk component
markers (the Markdown-AST overlay's `components`, the document-cell merge's
body scan, its exchange-note injector, and its exchange-turn scan) classify
marker lines through one shared rule, `overlay::ComponentMarkerScan`, instead
of keeping their own opener/closer recognizers. So a queue row followed by a
pasted report whose fence holds a bare `<!-- agent:run priority subagents -->`,
a heading-anchored `## Run <!-- agent:run ... -->`, or a bare
`<!-- /agent:run -->` line stays in the one queue the element parser and
overlay see, on both sides of the fence. The merge rebuilds a non-exchange
component by splicing each operator item node at its own source span (a
multiline queue prompt included) and keeping every other operator line
verbatim. Before, a fenced `<!-- /agent:run -->` line ended the operator's
queue early in the merge scan, so the merged item set (with the agent's
strike) was emitted there and the operator's remaining lines, including the
unstruck copy of the row, were passed through again; a fenced
`<!-- agent:queue -->` example in prose opened a component that swallowed the
real queue after it; and a multiline queue prompt was emitted twice.

**A queue row's node id is its work identity (`#queuerowworkidentity`).**
The Markdown-AST overlay derives an item's id from the row's work text:
`agent_doc_element_queue::strip_attempt_projection_prefix` first removes the
leading binary-owned attempt projection (lifecycle markers such as `☑️`,
`🔄`, `📥`, `❔`, pins, the `[#<owner>#<generation>]` owner annotation and
its legacy `⟦…⟧` spellings, and the bare `🙋` glyph), and the id is the first
`[#id]` of the remainder, else the content hash of the remainder. That helper
and `strip_priority_markers` share one projection-token grammar. So a claimed
`☑️ [#subagent:x#1] do [#foo]`, each lifecycle re-projection of it, and its
bare or struck `~~do [#foo]~~` copy are one node `foo`. An admitted executable
free-text row carries a trailing binary-owned `[#q-<stable>]`, so its bare,
claimed, moved, struck, retried, compacted, and report-state-projected copies
remain one node. A legacy row that has not reached authoritative admission still
uses the old content identity on reads. `Item::text`, `raw`, `kind`, and the strike/pin flags are
unchanged; only the identity moved. Before, the first `[#...]` token of a
claimed row was its owner tag, so the claimed row and its struck copy were
different nodes in the document-cell merge, and an editor copy carrying
another marker survived beside the struck row or replaced it. The merge then
treats the projection as binary-owned, not operator-authored: an operator copy
that differs from base only in the projection (same work text, strike, and
pin flags) leaves the node unchanged, so the agent's strike, removal, or newer
projection stands. An unstruck operator copy that still carries a projection
and names the same work as a struck row is a stale pre-strike projection, so
the struck row (or the agent's drop of it) stands. An operator who un-strikes
a row writes the bare work text, and an edit of the work text is an operator
edit; both still win.

Compatibility: overlay ids are a pure function of the current text. Every
merge, node-keyed mutation, and event diff recomputes them on all sides with
one binary, and the persisted overlay projection stores markdown, not ids. A
row without a leading projection keys exactly as before. A row with one now
keys as its bare and struck forms already did, so the claim and strike phases
no longer change a node's key. The per-cell CRDT's `list_item_key` already
skipped owner annotations and stripped lifecycle markers, so persisted cell
keys (`queue:0:id:<id>`, `queue:0:txt:<work text>`) do not change and
replicas need no migration. A node patch addressed to an old owner-tag key
fails closed with `NodeNotFound`.

A binary-generated response row is one row of the tree it hangs under, so its
per-cell key is `gen:<enclosing key>:<label>`, where the label is the row's
bold lead (`State:`, `Response [#r-…]`) and excludes its value
(`#responsewrapperlossrootcause`). A generated row never takes identity from
its text or from an `[#id]` it mentions: one response repeats its `**Response**`,
`**Timestamp:**` and `**Closed by:**` rows under each row it closes, every
completed tree says `**State:** Complete.`, and a `**Guidance:**` row can name an
open parent. As ordinal duplicates of one key, an agent-added tree read as a
replayed copy the operator omitted, and a rebase dropped every row but a unique
`**Summary:**`. The rekeying applies only to the generated ranges
`response_row_child_ranges` and `response_details_child_ranges` report, so
operator text beneath a generated choice or action keeps its own key and stays
queue work. These keys are derived on all three sides by one binary, so
replicas need no migration. A strike still publishes that rebased live
target and a separate snapshot projection. When those two disagree on the
queue lines the strike itself added or removed, closeout logs
`strike_snapshot_target_diverged` (`#stricksnapshotdivergence`) and still
publishes both cuts. An operator row the snapshot never held, and a snapshot
whose queue body already matches the published live queue, stay quiet.

The `gen:<enclosing key>:<label>` scoping of generated response rows also
covers every other binary-rendered tree in a list component
(`#waitingonyoukeys`): Waiting-on-you packet reply rows (`**Next:**`,
`**Response:**`, `**Question:**`, `**Action:**`, … ending in `▫️`), a
Waiting-on-you item head (`gen:<root key>:wait:id:<id>`, or its text without
the `⟦…⟧` counts), Status rows, generated response-structure rows including
`<!-- agent-doc:response-detail -->` hand-back sections and their detail rows,
and the `**Complete by:**`/`**Prompt:**`/`**Evidence:**` fields of a review
prompt blocker. A `status?` query under a row keys as `txt:status?@<enclosing
key>`. A label repeated inside one scope (two `**Action:**` rows under one
`**Next actions:**`) keys by its rendered row, then by occurrence. Before this,
packet rows quoting an item's source text took its `[#id]`, the same id the
operator's `do [#id]` head carries, and every packet repeated `**Question:**`
and `**Next actions:**`, so the keyed queue reconcile declined on every cut of
a document with a Waiting-on-you tree and the queue fell to the line-diff
merge.

Generated response structures append after the owning row's complete existing
descendant subtree. Materialization must not insert a response immediately
after the parent line and thereby move operator-authored children below it.
During a concurrent rebase, live operator children remain the order spine and
an agent-only `gen:` subtree is placed at the end of its enclosing live subtree;
ordinary non-generated child weaving is unchanged.

Operator list rows are not position-counted `:duplicate:N` identities
(`#duplicateordinalshift`). A same-key row inserted ahead keeps the earlier rows
on the identity they already had; the inserted row is the new one. A second
byte-identical operator prompt, including a prompt whose text is `yes`, is kept
(`#identicalpromptdedupe`). Agent response headings still use `:duplicate:N`
when two responses share a heading, and that keying stays lossless. An agent
replay copy beyond the operator's count is still removed on the next merge
over the operator cut.

`agent:run` is the canonical runnable-work component. The former
`agent:queue` spelling remains a backward-compatible alias with identical queue
semantics, attributes, node identity, and mutation behavior. Agent Doc accepts
and preserves either spelling in an existing document, but every newly created
component and scaffold uses `agent:run`.

**Inline attributes:** Open markers support inline attribute overrides: `<!-- agent:name patch=append -->`. `mode=` is accepted as a backward-compatible alias; `patch=` takes precedence if both are present. `max_lines=N` trims component content to the last N lines after patching (0 or absent = unlimited). Precedence chain: inline attribute > `.agent-doc/components.toml` > built-in default (`replace` for patch, unlimited for max_lines).

**Attribute validation (preflight):** Recognized attribute keys are `patch`, `mode`, `max_lines`, `archive`, `transfer-source`, `timestamp`, `broken`, the status-only `sync`, `sync-mode`, and `queue-legend` (`#queuemarkerlegend`), the queue-only `auto`, `start`, `go`, `stop`, `id`, `after`, `clear`, `keep`, and legacy `disable-auto-clear`, the queue schedule attributes `time` and `loop`, and the overloaded `interval` attribute on `agent:run` or a synchronized `agent:status` (`#queueschedule`; an invalid queue schedule value is a non-blocking warning and is dropped, see §2.5 Queue schedule), the prompt-component `preset`, `subagents`, and `fan-out` on `agent:run` or `agent:exchange`, the backlog/pending-only `queue` (see §2.5 backlog→queue sync), and the backlog/icebox/review/todo/queue `priority` ordering attribute (`#backlog-priority-attribute`, `#reviewpriority`; per-item priority lives in `priority=<1..9>` item tokens). Preflight emits a non-blocking `misplaced_component_attr` warning when a queue-only attribute appears on a non-`queue` component (e.g. `<!-- agent:backlog auto -->`), when `interval` appears outside `agent:run`, a synchronized `agent:status`, or an `agent:place` whose `mode` is `sync`, when a prompt-component attribute appears outside `agent:run`/`agent:exchange`, when a status-only attribute appears outside `agent:status`, when `sync-mode` or status `interval` has no nonempty `sync` instruction, when the backlog `queue` sync attribute carries an unrecognized mode (e.g. `<!-- agent:backlog queue=nope -->`; valid: bare `queue` = append, `sync`, `append`, `prepend`), when `queue` appears on `agent:icebox`, or when an unrecognized key appears on any component (e.g. the typo `auot`). A misplaced recognized bare token is preserved and ignored, so the tagpath lint adapter applies the same warning-only verdict rather than reclassifying it as a malformed value attribute. Other malformed attributes remain blocking, and an opening-marker finding that closeout does not rewrite must fail the pre-write gate before response mutation. The attribute is never mutated by this check and the warning exists so a misplaced/misspelled attribute is surfaced instead of silently tolerated. Two marker shapes have one provable meaning, so preflight queue maintenance repairs them in its own binary-owned authority write (and mirrors the same rewrite into the document baseline) instead of asking the operator to hand-edit the live document: (1) the compatibility spelling `subagent` on `agent:run`/`agent:queue`/`agent:loop` (with a valid value) or a bare `subagent` on `agent:exchange` is renamed in place to canonical `subagents`, keeping its value and position (when both spellings are present with the same value the alias is dropped; different values are left for the warning); (2) the queue start control `go` (alias `start`) and the prompt default `macro` (permanent aliases `preset`, `presets`; the operator's spelling is kept) written on `agent:active`, where they do nothing, move onto the document's one queue marker, or are simply removed from `agent:active` when that queue already carries the same control or macro. The move is refused, leaving the document unchanged, when the target is not provable: the document has no queue marker or several queue markers, the one queue is marked `stop`/`pause`, the one queue already carries a different `macro`/`preset` value (including an explicit empty one), or the `agent:active` value is empty or its spellings disagree. In that case the `misplaced_component_attr` warning carries one precise operator question naming the attributes, the reason, and (for several queues) every queue id, in place of the generic per-key misplaced-attribute text. Owner: `agent_doc_queue::marker_attr_reconcile`. This closes `#backlog-auto-marker-misfire`, where `auto`/`auot` on the backlog marker had previously been parsed and ignored without feedback. A legacy/manual queue can activate from `<!-- agent:run auto -->` (see §2.5), but binary-owned route writes must never add `auto` and should strip it from touched queue tags; the `queue` attribute on a backlog/pending component only populates `agent:run` (`#backlog-queue-sync-attr`), it does not start the loop. Icebox work must be moved to backlog, placed in `agent:run` manually, or marked with a per-item enqueue token before it can run.

**Persistent status synchronization.** `<!-- agent:status sync="Keep the published release current" interval=5m -->` is an operator instruction that preflight emits on every cycle as the structured `status_sync` contract. Claude Code and Codex also re-surface it once at the owner turn's final `Stop` boundary, after queue and response-persistence obligations have settled, because preflight cannot prove that a fact which changes during the turn is current at handoff. The final checkpoint reads the live editor-authoritative document cut, is bounded by the harness `stop_hook_active` recursion bit, and tells the agent to make no write when the answer is unchanged. If it changed after the response transaction closed, the agent uses `agent-doc status set <FILE> --text "<current result>"` followed by `agent-doc commit <FILE>` so the focused correction is durable; That commit lands the status delta even while binary-owned `queue report-complete` cells are pending in `agent:exchange`: it commits those cells with it, as the preflight document-only auto-commit would, instead of refusing them as an uncommitted response (`#statussynccommitrefusal`, `specs/07-closeout-commands.md` § commit). The recursive Stop then passes through without asking again. Periodic **mid-turn** checkpoints default to off: `sync` without `interval` is still checked at preflight and final Stop, but repeated owner-tool prompt injection stays disabled. When `interval` has a value, an open owner turn additionally re-surfaces the contract no sooner than that interval after preflight and at most once per following interval, so a long-running turn can reconsider status without paying per-tool prompt cost. This is hook-driven rather than a background timer or writer: it cannot interrupt one continuously running tool call, but when an interval is overdue, the next completed owner tool call surfaces the reminder immediately. `interval` accepts a unitless number of seconds or a compound `s`/`m`/`h`/`d` duration such as `5m` or `1h30m`; values below `1m` fail closed because a faster prompt cadence would amplify token use. Both the final and the mid-turn checkpoint quote the document's current `status:sync` payload verbatim with its 12-hex SHA-256 prefix (or say that no payload exists yet), read from the same authoritative cut, and tell the agent to compare against that text rather than against what it remembers writing: a status write earlier in the turn may not have landed (`#statuspatchdrop`, agent-doc-bugs.md 2026-10-28, where "no change" was answered from memory of a dropped `patch:status`). When ordinary prose lines sit outside the managed block (not the queue legend and not a binary-owned operational line), the checkpoint also says that an additive `status set` never rewrites them and that a full status body passed to `--text` (prose plus its own block) replaces them. The checkpoint is additive to ordinary mid-turn steering, is suppressed for subagent tool calls and closed/captured cycles, and only prompts the active agent; it never writes the document itself. Each completed owner-tool hook publishes a typed boundary fact to the controller-owned, process-scoped Lazily graph. Its Sources retain the current cycle/cadence observation and controller receipt, its Computed derives the cycle-and-cadence-keyed `status_sync_due` edge, and the controller transition atomically consumes that edge before answering the hook. SQLite is not the live timing or arbitration authority. Editing the cadence during a live cycle forms a new generation whose first due edge is anchored to the cycle start. The instruction is persistent marker metadata: updating the status body never removes or rewrites `sync`, `sync-mode`, `interval`, or any unrelated opening-marker attribute. When the answer changes mid-turn, the agent uses `agent-doc status set <FILE> --text "<current result>"`, a focused editor-aware write that attributes only the status delta to the document baseline and leaves the response cycle open (no capture, seal, response append, queue mutation, or commit). At closeout, `write --status` remains valid as part of the response transaction. An unchanged result performs no write. A bare, blank, duplicate, malformed, too-short, or overflowing status `interval`, or a status `interval` without `sync`, fails closed before status mutation.

**A sync-managed block is derived state; an editor revert does not stick (`#statussyncrevert`).** The `status:sync` payload belongs to the `sync` instruction, not to the editor. Every status writer (`status set`, closeout `write --status`, `status repair`, and a response `patch:status` once its write lands or is retained) records the payload it landed as the document's latest synced value (`state.db` `document_runtime_state`, kind `status_sync_synced_payload`, one superseding row per document, logged as `status_sync_synced_payload_recorded`). Preflight, the mid-turn checkpoint, and the final `Stop` checkpoint compare the document's current payload against it, ignoring surrounding whitespace. When they differ, or the block is gone, the payload was changed outside agent-doc's status writers: on 2026-10-28 12:27Z (tasks/agent-doc/agent-doc-bugs.md) an IntelliJ Ctrl+Z undid the operator's typo and then, because every agent edit is an undoable editor command, the agent's 07:41Z `status set`, putting the v0.35.558 text back over v0.35.559 as operator text. The checkpoint then logs `status_sync_operator_revert_detected … action=demand_resync`, quotes the latest synced value next to the document's text, and requires the agent to re-derive the answer from the instruction's authoritative source and write it with `agent-doc status set` even when that answer equals the latest synced value; preflight carries the same fact as `status_sync_revert` plus `status_sync_revert_guidance`. Editor undo is not disabled or gated, and the binary does not rewrite the block on its own: the checkpoint's agent is still the only writer that can resolve an arbitrary `sync` instruction. The demand is scoped to the managed block of a status that has `sync`: operator text outside the block, in other components, and in a status without `sync` keeps ordinary operator authority, and an operator undo of an agent response or any other agent-owned component is a legitimate operator edit, not a revert.

The default `sync-mode` is `additive` (and `sync-mode="additive"` is accepted explicitly). Additive updates own exactly one neutral nested projection delimited by `<!-- status:sync -->` and `<!-- /status:sync -->`; the delimiters are not `agent:*` components. The update inserts the block when absent or replaces only its body when present, preserving every byte of unrelated status prose and binary-owned operational lines outside it. Repeating the same update is byte-idempotent. At most one balanced managed block is allowed.

**Structured status-sync writes (`#statussyncnest`).** Every status writer (`status set`, closeout `write --status`, and a response `patch:status`) treats the managed block as a node of the status body's markdown block AST (tree-sitter-md), never as text to splice around: a delimiter counts only as a top-level-flow `html_block` whose whole text is the marker, so delimiters inside fenced code, block quotes, list items, or inline prose are ordinary content. The incoming `--text` is parsed the same way. Plain text is the block payload. Text that carries its own `<!-- status:sync -->` block is a full status body: its block payload replaces the managed payload and the prose around it becomes the free-form status, while the existing binary-owned operational lines (`📤 Queue handoff:`; legacy `📥 Queue handoff:` migrates to it, the stale-supervisor marker, `[agent-doc sync|merge|repair]` lines) are retained and the caller's copies of them dropped, so the caller's delimiters are consumed and can never be nested inside the existing block (on 2026-10-20 an additive `write --status` whose text was the whole status body wrote that body, delimiters and all, as the payload of the existing block, nesting a second block and duplicating its paragraph). Writers self-heal: a nested, duplicated, unclosed, or orphaned structure already in the document is folded into exactly one block before the write lands, keeping the latest innermost payload, moving free-form prose that leaked inside a wrapping block back outside unless the outside prose already has its lines, and dropping superseded payloads and orphaned delimiters. Preflight itself stays fail-closed on such a structure (it never normalizes the document into a new baseline) and its refusal names the binary-owned repair `agent-doc status repair <FILE>`.

**Managed lists are no-drift projections (`#managedlistnodrift`).** `agent:active`, `agent:worktrees`, the lifecycle markers on `agent:run` / `agent:queue` rows, `agent:todo`, `agent:backlog`, `agent:review`, `agent:icebox`, and `agent:done` are each a projection `render(durable_state) -> component text`. The durable state of the queue markers and `agent:active` is the claim ledger, the reported-release receipts, and the lineage ledger in `state.db`; the durable state of the tracked lists is their tracked-item records (the operator-authored items, their ids and checkbox state, and the done archive). Rendered text is output and is never read back as input to its own projection: a stale render must not become evidence for itself. Each list's render is one pure function applied with full component replace inside every lifecycle transition and at preflight and closeout. Reconcile is automatic at preflight and is the same code `agent-doc queue repair-managed-state` runs: a binary-owned row with no durable record is retired, except where retiring it could re-run finished work, in which case it is kept and reported; an operator-typed row with no record is adopted, never deleted; a record with no row is re-projected; a gated backlog item moves to review; a duplicate id is reported, not merged. Operator-typed text is never deleted or rewritten. `agent-doc session-check` checks each list's invariant `rendered component == render(durable state)` and reports the exact first mismatched line. The shared contract, the mismatch report, and the projection laws (a second render is byte-identical; rendering after each lifecycle event equals a from-scratch recompute) live in `agent_doc_work_projection::managed_list`.

**Inline place prompts.** `<!-- agent:place id="step-1" -->` is a repeating session element, not a singleton and not a way to turn a plain plan into a session. The prompt is the body text before one nested `place:out` block. A quoted `prompt="..."` attribute is used only when that body is empty. Unquoted prose in the marker tail is not a prompt, and the marker is never self-closing. `id` is required, unique, and a single token. `mode=once` is the default: the place is due when the prompt is new or the operator edits the prompt body, and writing the output does not start another turn. `mode=sync` follows the status-sync contract for that one place, including the revert rule: the output is derived, an editor undo demands a resync, and the binary does not invent the answer. Optional `interval` is valid only with `mode=sync`, uses the same duration spelling as status sync, and refuses values below one minute; without `interval`, a sync place is still checked at preflight and at the final Stop, and mid-turn `PostToolUse` injection stays off. Writers replace only the bytes inside `place:out` through `agent-doc place set <FILE> --id <id> --text "<answer>"`. The delimiters stay `place:out`, not `agent:out`, so a missing inner close is local repair (`agent-doc place repair <FILE>`), not an unclosed document component. Preflight fails closed on a missing, unclosed, duplicated, or orphaned block and on a bad id, mode, or interval, and it does not guess a surrounding paragraph. An empty prompt does not start a turn. A prefilled nonempty output with no recorded answer is treated as already answered. Fenced code and same-line backtick spans do not count as live delimiters.

```markdown
<!-- agent:place id="step-1" -->
Rewrite the paragraph above as a numbered runbook. Keep the service names.
<!-- place:out -->
<!-- /place:out -->
<!-- /agent:place -->
```

**Managed active index (`#statusmanagedopenitems`).** Preflight projects one Managed Nested List in the `agent:active` component. Since `#managedlistnodrift` it renders from durable lifecycle state, never from queue markers: an entry exists exactly when a live, executable queue row joins a durable attempt (the claim ledger, else a reported-release receipt; a cancelled attempt, or one lineage records as cancelled/removed, is gone) by work identity. The row's visible `☑️`/`🚧` prefix is never consulted, so a stale marker no claim, receipt, or lineage record backs cannot keep an entry alive, and a response-packet row under a Waiting-on-you item is never listed even when a worker was once dispatched onto it. Entries group under **Running** (claimed, running), **Lost** (lost before a report; needs recovery), and **Needs integration** (reported, lost + reported); each needs-integration entry carries a binary-owned `**Age:** since <record> <UTC minute>` child (a fixed timestamp, never a clock-relative age, so the projection changes only when durable state does and never reaches the coordinator as steering, `#activeagenosteer`), timed from the receipt's release, else the attempt's latest lineage event, else its worker start, else its claim. A reported attempt whose lineage records an integration shows `reported (integrated; closeout pending)`. Unfinished backlog/review/icebox locations of a listed identity remain provenance (`**Sources:**`) and supply its summary. The binary installs the state.db loader at startup (`agent_doc_work_projection::active_lifecycle::install_loader`), every production caller renders through `reconcile_managed_active_items_for(file, content)`, and an unreadable ledger leaves the component unchanged. `session-check` compares the component with this render, treating the clock-dependent age value as `_`. The paragraph below describes the marker-derived projection that remains only for processes with no installed loader. It includes only work whose lifecycle has started and has not closed: claimed, running, reported, lost, reconciling, unknown, and awaiting-operator states. A terminal **turn** does not by itself close work: a Reported attempt remains visible until the coordinator's integration closes its authoritative source row, and a Lost attempt remains visible until recovery or an explicit terminal closeout. Conversely, the document successor that strikes or completes a source row must re-derive `agent:active` in the same mutation (including controller/background answered-head projection and terminal handoff); it must not leave stale Running or Reported metadata for a later foreground preflight to repair. Pending, blocked, skipped, unrelated plain open or gated tracked rows, todo rows, completed rows, struck queue rows, queue group labels, and the done archive are excluded. Once an identity is active, matching unfinished backlog, review, or icebox locations remain visible as provenance even when only its queue projection carries the lifecycle marker. The projection groups items under nonempty Queue, Backlog, Review, and Icebox source headings; sources with no active items are omitted. Each row renders its primary lifecycle as a dedicated `**Status:** <state>` child. Because the enclosing group already names the primary source, `**Sources:**` is omitted for single-source rows and lists only additional provenance sources when an identity also exists elsewhere. Stable item ids are the list identity. When the same id is both a queue projection and tracked source work, the index renders one item with every source and state nested beneath it instead of presenting duplicate work. Id-less active queue rows receive a deterministic display identity derived from normalized text without mutating their authoritative source. Queue order establishes operational display order, while tracked-work text wins as the summary when the same identity has multiple projections. The summary is the source text's first line bounded to 100 characters, and the bound never cuts a bare URL: a cut inside one moves to its end (`#activesummaryurl`). A cut that lands inside a backtick span or an HTML comment moves back to that opener before truncating, so the summary never keeps a partial `` ` `` or `<!--` tag. Every bare `http://`/`https://` URL in the summary is written as a CommonMark autolink `<url>`, because IntelliJ's Markdown soft wrap (2026.2+) moves a wrap that lands in front of a bare autolink to the nearest earlier `[` on the line, which on an active row is the id's own `[`, so the row would break after `- `, after the backtick, and then mid-URL. Source components retain lifecycle authority, while `agent:active` is a bidirectional resolution surface: binary maintenance owns group, item, `Status`, and `Sources` rows, but preserves other operator-authored descendants. An immediate `- close` child is consumed only after preflight promotes it to a distinct free-text queue prompt naming the stable active identity and observed status; the prompt deliberately omits `#` from that identity so it cannot alias the underlying claim. Reconciliation is byte-idempotent, removes stale rows immediately, derives the live document and snapshot independently, and fails closed on malformed or duplicate owned components. If a retained closeout already landed the terminal live successor but left only the snapshot's Active projection stale, the proven capture owns a typed snapshot-only repair effect: it checkpoints the snapshot without forcing a live document write, while unrelated responses, weak mentions, and dispatch-vetoed work never acquire that effect. Preflight migrates `agent:open-items` markers to `agent:active`, migrates the exact binary-owned legacy scaffold heading `## Open items` to `## Active`, preserves any other operator-authored heading, and removes the older `<!-- status:open-items --> ... <!-- /status:open-items -->` cell while preserving all surrounding `agent:status` prose, status-sync payloads, queue handoff telemetry, and the queue legend byte-for-byte. Late commit recovery recognizes the exact deterministic active projection as binary-owned drift and still refuses any unrelated status or work edit.

**Worktree inventory (`agent:worktrees`).** The document template places `<!-- agent:worktrees -->` immediately before `agent:recap`. It is a Managed List projection of the worktrees that still exist for this document. Each entry is one live directory from the document's queue lineage ledger: the attempt has no `removed` receipt, and the directory is still on disk. The row is `- **Topic:**` the queue item's first line, with `- **Branch:**` and `- **Directory:**` children; the directory is a code span. A later attempt for the same directory replaces an earlier one. Preflight, `session-check`, and `queue repair-managed-state` render it with full component replace. The binary owns the topic, branch, and directory lines. A document with no live worktree and no `agent:worktrees` section is left unchanged; a new template still includes the empty section. The render itself does not start a turn. `session-check` compares the projection and does not remove a checkout or consume an instruction.

**Worktree prune and operator actions (`#worktreeprune`).** Preflight, and `queue repair-managed-state --apply`, prune a listed worktree that is no longer needed and record a `removed` receipt so the row cannot come back. No longer needed means the topic's first line names a GitHub pull request that is now closed (merged counts as closed), or the work that created the worktree is complete, and it is not the case that a named pull request is still open or that the work is still incomplete. Complete work is an integrated or released lineage receipt, a reported claim, or a struck or checked-done queue row. Incomplete work is a live queue row, or a claim that is claimed, running, lost, or quota-blocked. An unknown pull-request state is not closed, so the worktree stays. The binary runs `git --git-dir <common-dir> worktree remove --force` on a linked worktree only, where `<common-dir>` is that checkout's common git directory. A submodule's common dir lives under `.git/modules` and is not `<checkout>/.git`, so the removal is not aimed at the parent of that directory. It does not remove a repository's main checkout and it does not delete the branch. An operator list child under the topic is an action, not a note. A child whose first word is `delete` or `remove` removes that worktree the same way, even when the pull request is open or the work is incomplete. Any other operator list child, including a merge instruction, is performed by the agent: when the document has a selected queue, preflight consumes the child into that queue as one prompt naming the directory, branch, topic, and the operator's text. That child, and a still-live copy of its prompt, keeps the worktree from being pruned. A removal child wins over other instructions on the same topic. A non-list line under the entry stays a note and does not block a prune.

`sync-mode="replace"` is the explicit destructive alternative. It updates the same managed block and may remove ordinary status prose, but it retains binary-owned operational paragraphs, including the `📤 Queue handoff:` projection (and its legacy `📥` spelling until migration), the stale-supervisor `🔴 (restart/recycle your supervisor)` marker, and `[agent-doc sync]` / `[agent-doc merge]` / `[agent-doc repair]` (plus `[sync]` / `[merge]` / `[repair]`) warnings and their diagnostic paragraphs. A blank `sync`, an unsupported `sync-mode`, or a duplicate/unbalanced managed block fails closed before status mutation; the previous status remains unchanged.

**Code range exclusion:** Component marker detection uses pulldown-cmark for CommonMark-compliant code range detection, replacing the previous regex-based approach. Markers inside inline code spans or fenced code blocks are excluded and never treated as component boundaries. A same-line backtick pair of any run length always quotes what it encloses, independent of the surrounding block (HTML blocks, block quotes, list items, bold), so prose that names a marker — e.g. ``- **`<!-- agent:run disable-auto-clear ... -->`** turns it off`` — is never parsed as a component opener (`#inlinecodemarker`). Every marker scanner (component parser, boundary/patch scanners, structural-corruption gate, queue/backlog parsers, lint) consumes the same `find_code_ranges` / `find_marker_prose_ranges` exclusion instead of re-implementing it.

**Parse refusals name exact tags and lines:** an unclosed opener reports ``unclosed component: the component has no close `/agent:NAME` (opening marker at line N)``. That names the missing close tag. A later `<!-- agent:NAME -->` is another opener, not that close. Invalid, unmatched, or mismatched tags report their exact source spelling (`agent:run`, not its internal `queue` projection) plus the offending line. Structural-marker refusals likewise derive their line from the marker in the merged target rather than from another component or stale source cut. Response landability is checked before capture (a live marker in a response body is refused with its payload line and the `quote marker text in backticks` remedy), and the commit gate refuses any document whose components fail to parse (`commit refused structurally corrupt document ...`), so a closeout never commits a document its own parser rejects.

**Stray text before a closing marker is tolerated (`#strayclosemarker`).** Component markers are binary-owned scaffolding and normally occupy their own line, but stray operator text typed directly before a CLOSING marker on the same line (`t<!-- /agent:run -->`) is not structural corruption. It is the component's last content line, exactly as if it sat on its own line above the marker: the element parser already places those bytes inside the component, the markdown-AST overlay and every `ComponentMarkerScan` line scanner (including the document-cell merge) read the line as that content line followed by the closer (one rule owner: `agent_doc_element::element::split_tolerated_close_marker_line`). The document-cell merge keeps the text welded to a queue/run/loop closer verbatim (an exchange merge emits it on its own line). The structural gate, preflight, the CRDT relay, the commit gate, and therefore the parent-pointer commit all accept it. A non-blocking `agent-doc/stray-text-before-close-marker` notice (`agent_doc_lint_io::stray_close_marker_findings`) names the line at the integrity boundary and the final lint gate; it never enters lint-mode classification, so no mode, `strict` included, turns it back into a refusal. The tolerance is narrow: text before an OPENING marker that is not an ATX heading, an ATX heading before a closer, any other comment delimiter (`<!--` / `-->`) on the prefix, and text AFTER any marker still fail closed with `non_standalone_component_marker:<tag>:<kind>:line<n>`.

**Stray close-marker text is never queue work (`#straytextqueueitem`).** Tolerated stray text is lint-only content. Because a standalone closer starts its own line, a component body's only unterminated final segment is that stray text (`agent_doc_element::element::stray_close_text_start_in_body`). `document_queue::parse` / `parse_spans`, which read whole component bodies, return it as one inert `QueueEntry::StrayCloseText` entry: never a prompt, never a continuation of the row above it, and never selected by preflight, dispatched, claimed, synced, or surfaced as steering. It blocks a lossless queue clear like other operator text, and `render` always emits it last and unterminated, so it stays welded to the closer through every queue rewrite. The markdown-AST overlay likewise never exposes the stray line as an item. Text that is not a whole body (one row, an operator-inserted run, synthesized rows) parses through `document_queue::parse_fragment`. The same text typed on its own line above the closer is ordinary queue content and stays dispatchable.

**Structural recovery guidance is capability-accurate (`#routestructuralrepair`).** A route preparation failure caused by malformed component markers uses the shared component-structure guidance: it names the parser reason and marker lines, tells the operator to restore the missing opener/close in the editor, and provides the exact `git -C … show HEAD:./…` command for recovering committed text. It must not prescribe generic `agent-doc repair`; that command repairs retained closeout/replay state and narrowly proven normalization shapes, but it cannot infer arbitrary deleted component boundaries without risking operator text or sibling components. Route remains fail-closed and logs the rejected content hash/length without dumping operator content.

**Structured semantic CRDT:** The markdown AST crate owns the component/node schema used by Lazily current state. Each component and item has stable semantic identity, spans, kind metadata, and operator/agent provenance. The live structure exists only in Lazily replicas; cold structured recovery checkpoints are stored in `state.db`. No legacy whole-document Yrs root or overlay file is imported, and no recovery checkpoint may become a merge base ahead of Lazily current text.

**Node-keyed mutations:** The markdown AST crate exposes component mutations keyed by semantic item identity plus occurrence, not absolute byte offsets: consume marks a node struck, dedup removes duplicate id-backed nodes while preserving free-text duplicates, reorder moves items by node key, and enqueue inserts relative to an existing node key. These APIs are the phase-4/5 bridge away from text-line heuristics; callers should treat pin markers and strike markers as node attributes, not identity text.

**Duplicate queue-effect annotation (`#queueeffectidentity`):** When lifecycle
convergence proves that two or more live single-line free-text queue rows, or a
live nested command leaf plus an earlier completed occurrence, are lawful
operator-authored occurrences of the same normalized text, the binary appends a
visible `⟦effect:N⟧` suffix to each live occurrence that needs a distinct
identity. A nested bare `#preset` is contextual work under its parent, not a
durable top-level `#id` reference, so repeating `#review` beneath the same PR
receives a new effect id. The occurrence family is that parent nest vector:
a struck `#review` under one pull request does not delete `  - #review` under
another, and the surviving leaf stays the executable head
(`<pull-request url>: #review`). The same leaf typed under a struck
pull-request heading is kept. A parentless inserted `  - #review` is
ambiguous when several requests already hold a struck `#review`; the live
queue's single contested parent is the re-arm, so closeout does not drop that
child or rewrite it onto another request.
The positive integer is an occurrence identity, not operator prose. It remains
part of exact claim, worker, completion, and receipt identity;
lifecycle/priority markers remain cosmetic. Completed nested-command rows
reserve their queue-order id without being rewritten, so repeating `#review`
runs it again instead of inheriting the prior completion. Existing positive ids
are stable, missing live ids receive the lowest unused integer in queue order,
and a lone annotated survivor is never renumbered. Top-level id-backed and
multiline heads are outside this projection.
Annotating a claimed row never moves its claim to a text-identical sibling
(`#claimrowmigrate`): the claim follows its own row's annotated successor,
identified by its anchor and, where text alone is ambiguous, by the row's
binary-written `[#owner#generation]` projection. Full rule:
`07-orchestration-commands.md` § Duplicate queue-effect identity.

**Durable operation log (`#op-scoped-drift-1`):** Phase 1 of the operation-scoped drift model (`tasks/agent-doc/plan-operation-scoped-drift.md`) persists each cycle's node-keyed operations to derived tables in the controller's sole `.agent-doc/state.db`, tagged with **actor** and a **causal clock**. The actor (`agent_doc_turn::op_log::OpActor`) is one of `agent`, `user`, `foreign_supervisor`, or `live_buffer`; `classify_actor` maps an `OpSource` provenance signal to the actor. At preflight the diff is snapshot↔document, so every observed node op is a `user` edit — the agent's own committed output already lives in the snapshot. The causal clock (`agent_doc_turn::op_log::CausalClock`) carries a monotonic per-document Lamport tick plus the originating `agent_doc_session`. The durable store (`agent-doc-sqlite::op_log`) owns Lamport assignment: each appended op receives the next per-document tick so the log is totally ordered per document; a repeated preflight pass over the same uncommitted diff is idempotent (no duplicate row, clock unchanged) because append dedupes against the most recent op for the same node. Writes are best effort — the op-log tables are rebuildable derived state and a write failure never blocks a cycle. This op log is the substrate the later phases read: phase 2 emits the TurnScope read/write set, and phase 3's affectedness classifier intersects incoming ops against that scope so independent ops integrate and persist without affecting the current turn.

**TurnScope manifest (`#op-scoped-drift-2`):** Phase 2 emits an operation manifest for the current turn in preflight output as `turn_scope`. An `Address` (`agent_doc_turn::turn_scope::Address`) names a component occurrence, optionally narrowed to a `node_key` (a `node_key` of `null` addresses the whole component). A `TurnScope` has a `driver` (the queue node the turn answers, resolved from `prompt_targets`), a `read_set`, a `write_set`, and an `exchange_tail_floor`. `TurnScope::for_driver` builds the canonical scope: read `{driver, exchange tail}`; write `{exchange append, driver strike, backlog, status, review, done/archive, gitlink, editor writeback}` — the driver appears in the write set because the turn strikes the queue item it consumes. Queue remains node-scoped through the driver address, so sibling queue inserts are independent while edits to the running queue item affect the turn. The named output surfaces are component-scoped: unrelated component edits merge automatically, while same-component incompatible edits become visible conflicts. `done_archive`, `gitlink`, and `editor_writeback` are runtime surfaces addressed by the same classifier even when they are not markdown `agent:*` components. When no driver node resolves (a non-queue prompt, or an id absent from the queue) the manifest still lists the output components every turn touches but `driver` is `null`. The manifest is the substrate the phase-3 affectedness classifier intersects incoming ops against; emitting it never blocks a cycle.

**Exchange-tail node granularity (`#loop-guard-exchange-node-granularity`):** the `exchange` component is whole-component in `read_set`/`write_set`, but only its *active tail* affects the turn. `TurnScope::for_driver_with_exchange_tail` records `exchange_tail_floor` = the count of `exchange` item nodes present at turn start (computed by preflight from the document). An incoming `exchange` op affects the turn only when its within-component node index is at or above the floor — a tail append (a genuine mid-loop user prompt, which lands at index ≥ floor) or a tail edit. An edit to an OLD exchange block (index below the floor — committed history) classifies `independent` and must not preempt the auto-loop drain. The classifier receives each op's index via `DocumentOp::node_index` (after-index for inserts/replaces, before-index for removes; preflight fills it from the semantic node event). When no `exchange` nodes exist the floor is `null` and the classifier keeps its coarse whole-component behavior.

**Native choice records (`#choicecheckpoint`).** A harness question UI is mirrored
into `agent:exchange` before it opens by `agent-doc choice-checkpoint`. The record
uses the cycle-keyed `agent:salient-response` node and renders only a bounded,
single-line public context, the exact question, and 2–5 uniquely labelled
choices. It is an assistant-authored non-final node: exchange parsing must never
classify it as an operator prompt, and prompt/queue completion logic must never
use it as answer evidence or authorization. Final response insertion removes the
node; the normal response retains the presented choices and selected answer as
the durable decision record.

**Affectedness classifier (`#op-scoped-drift-3`):** Phase 3 replaces the coarse "any divergence affects the turn" assumption with a scope-intersection router, surfaced in preflight output as `op_affectedness`. `Address::overlaps` is the `conflict` primitive: two addresses overlap when they share a component **name** and either side is component-level (a whole-component address) or both name the same node key. The `occurrence` field is informational and is intentionally not part of the match — a node key already encodes the component index (`comp:index:id:n`), and the canonical write-set members built by `TurnScope::for_driver` are whole-component addresses that must match the component wherever it sits in the document (`#nm1x`). `classify_op(actor, op_kind, address, node_index, scope)` routes one op into the 5-class taxonomy — `affects(O,S) = conflict(O.target, read_set) ∨ conflict(O.target, write_set)`, with the exchange-tail floor narrowing `exchange` membership to the active tail (above):

1. **independent** — target ∉ scope: integrate + persist, no drift (a queue item inserted beside the running one, a comment/icebox edit).
2. **input_affecting** — target ∈ read_set: re-read the affected input (the user edits the driver item being answered).
3. **output_contended** — target ∈ write_set with a concurrent writer: CRDT merge (two supervisors append the exchange boundary).
4. **structural_dependency** — `remove`/`move` of a depended node: invalidate/adapt (the user deletes the running queue item).
5. **provenance_spoofed** — a recovery or reload projection presented as a user-originated operation: suppress it and re-apply Lazily current state.

`AffectednessClass::affects_turn` is true only for classes 2/3/4; classes 1 and 5 integrate or are suppressed without disturbing the turn. `classify_cycle` classifies every node operation with its explicit actor and intent provenance. Independent and provenance-spoofed operations no longer count against the turn; emitting the classification never blocks a cycle.

**Scope-aware finalize-path drift gate (`#nm1x`):** preflight persists the derived `TurnScope` in the document runtime row of `state.db`, so a later process can intersect incoming document ops against the same scope without a second filesystem authority.

1. **Commit/absorb gate** — the persisted `TurnScope` row classifies node-level changes between the captured semantic baseline and Lazily current state. Out-of-scope insertions integrate; read/write conflicts, structural dependencies, or unexplained structural drift rebase or fail closed. A missing scope row uses the conservative classifier without consulting a file sidecar.
2. **Lazily generation gate** — before apply, the binary compares the captured generation with Lazily current and rebases the node-keyed agent intent. Unsaved operator edits and deletions remain authoritative. Disk equality is projection evidence only and never substitutes for an attached editor generation.

**Standard component names:**

| Component | Default `patch` | Description |
|-----------|----------------|-------------|
| `exchange` | append | Conversation history — each cycle appends |
| `findings` | append | Accumulated research data — grows over time |
| `status` | replace | Current state — updated at milestones |
| `queue` | (none) | Prompt queue — consumed sequentially (see §2.5) |
| `pending` | replace | Task backlog — auto-cleaned each cycle |
| `review` | replace | Code-complete tracked work awaiting human review; mutated through review/pending flags |
| `icebox` | replace | Project icebox — items parked outside active backlog |
| `notes` | merge/preserve | Operator-owned informational context — preserved for real turns but content-only edits never start a turn |
| `todo` | replace (guarded) | Operator-owned action checklist — unpublished drafts are a common item; content-only edits never start a turn or enter the agent queue |
| `output` | replace | Latest agent response only |
| `input` | replace | User prompt area |
| `place` | merge/preserve | Inline prompt. The body before `place:out` can start a turn; writers replace only the bytes inside that nested block (`mode=once` by default, `mode=sync` follows status sync) |
| unregistered `agent:*` | merge/preserve | Unknown/pluginless components use the `agent-doc-element-unknown` fallback: preserve operator-visible content and do not perform semantic mutations until a descriptor is registered. |

Per-component behavior is configured in `.agent-doc/components.toml` (see §7.21).
Built-in element descriptors live in the `agent-doc-element-*` crate family;
the built-in registry is `agent-doc-element-registry`. Each descriptor owns an
explicit turn role. Unknown components remain turn triggers by default so an
unregistered prompt cannot be silently ignored; `notes` and `todo` are the
built-in informational exceptions. `place` is a built-in trigger: its prompt
body can start a turn, and the nested `place:out` bytes are derived output. The registry also lists the binary-written
components that only ever appear nested inside another element and have no
descriptor of their own (`NESTED_BINARY_COMPONENTS`: `salient-response`, the
non-final checkpoint node inside `agent:exchange` that is excluded from prompt
diffs and steering, and `referral`, the
`transfer --referral` pointer block, plus the binary-owned `decision` and
`decision-revision` records). Every marker-level gate, the tagpath
dialect lint above all, must accept every marker the binary itself writes; a
source-scan test enumerates the `agent:NAME` marker literals in production code
and fails when the lint gate rejects one that is not a documented in-memory
parse probe. `todo` is not runnable agent work: it has
no scheduling role and is never promoted into `queue` or `backlog`. When a turn
leaves a concrete operator action, the agent MUST add a brief, action-first
Markdown checklist item to `todo` in the same cycle (`#operatortodo`). The item
MAY refer to an existing `agent:review` or `agent:backlog` item (or an
`agent:icebox` item)
instead of duplicating its details, but that reference MUST visibly name the
source component and `#id`; a leading todo own-id alone is identity, not enough
decision context. The action itself must be understandable, and a compact
`(source: agent:review [#gate1])` locator is sufficient when the tracked item
holds the detailed choices. Publishing an unpublished draft may similarly name
its concrete draft file path. Such a reference does not transfer ownership or
scheduling out of the referenced component. The preferred write path is the
granular `--todo-add "<action>"` closeout flag, which appends one
`- [ ] [#<id>] <action>` line (plus its nested sub-items, `#nestedtodoadd`) and
never touches existing lines (an action already present in any checkbox state
is a no-op). Template patches may also update
`todo`, but the write path rejects replacements that reduce its checklist-item
count, so an agent MUST preserve every existing item when emitting `patch:todo`.

**Nested todo sub-items (`#nestedtodoadd`).** A todo item may carry a tree of
indented bullets. Plain bullets are notes. Checkbox bullets are Todo rows
with their own state and usual id backfill. `--todo-add` takes the tree as one
multi-line value. The first line is the item and each subsequent line is an
indented `- <text>` or `- [ ] <action>` row:

```bash
agent-doc respond plan.md --todo-add $'id=pmsyncq Answer the PM-sync design questions\n  - Which provider ships first?\n    - [ ] Confirm rollout order\n  - Who owns a conflicting edit?'
```

renders

```markdown
- [ ] [#pmsyncq] Answer the PM-sync design questions
  - Which provider ships first?
    - [ ] Confirm rollout order
  - Who owns a conflicting edit?
```

The input is validated strictly, and a malformed value fails the write with
nothing applied. Each later line starts with an indented `- ` and carries
non-empty text or a checkbox action. A dedent returns to a previously open
level. Blank lines, HTML comments, and component markers are rejected.
Rendering uses two spaces per level. A checkbox action can name its own id if
that id is available. The root line determines add identity, root id minting,
and source linking. A replay leaves an existing subtree untouched and
reports differences in its nesting, text, or checkbox state. An id backfilled
onto a previously id-less checkbox does not count as a difference.
`--todo-done` and `--todo-reopen` flip the selected checkbox and keep its
descendants. `--todo-remove` deletes the selected item and its subtree. A
multi-line `--todo-edit` replaces the selected item's descendants, and a
single-line edit keeps them. The backlog and icebox add flags support their own
nested-subtask syntax (`pending-system.md`, *Adding an item with nested sub-items*).

**Todo item identity.** A todo item's own id is the LEADING id token after
its checkbox, bracketed or bare: `- [ ] [#gate1] Verify [#gate1] in a live
pane` or `- [ ] #tdrename Rename the branch` (`#sdktododone`). A bare own id
must be followed by whitespace and contain at least one letter, so a row that
opens with a GitHub number (`- [ ] #157 needs review`) has no own id and cites
`#157`. Every rewrite (`--todo-done`, `--todo-edit`, `--todo-reopen`,
duplicate folding, the sticky operator check) keeps the spelling the row
already uses. An id cited later in the action (`[#gate1]`, `(#gate1)`) is a
reference to tracked work; only the leading token is the item's identity.
Operator-written and legacy items may have no own id. A todo own id is a tracked id everywhere a
backlog id is: the shadow-backlog guard never reports it as an open backlog
item outside `agent:backlog`, the coined-id guards (`session-check` warn and
the `PreToolUse` source/commit hook) resolve it, and a queue line citing it
(`- [#<id>]: note`) is a reference, not stray work. A todo never takes the id
of an open review/backlog/icebox item (`#todoaddidhijack` below); a legacy
todo written by `#todoidlayer` that shares a tracked item's id is still read
as the operator prompt for that item, not a duplicate of it. The
keyed document merge splits `agent:todo` per item like the list components, so
a concurrent operator edit and agent write to the checklist merge item by item
instead of character by character (which could duplicate an edit both sides
made, `#tododupdone`).

**Todo id discipline (`#todoids`, `#todoaddidhijack`).** A todo's own id is
its OWN identity. A todo exists for visibility: it surfaces an operator
decision on a backlog, review, or icebox item, and it LINKS to that item
rather than taking its id. One id names one active meaning, so a todo never
takes an id that an open tracked item already owns, and a `#<id>` citation in the
action stays a reference, never the row's identity (`#todoaddidhijack`
supersedes the id reuse `#todoidlayer` introduced: on 2026-10-26
`--todo-add "id=jb339r1decision ... once #jbshrinkrestarts reports ..."`
produced `[#jbshrinkrestarts]`, colliding with the open backlog item of that
id). Because neither an own id nor an unqualified `#id` citation identifies
the source component, `--todo-add` makes every single open tracked-work link
visible by appending `(source: agent:<component> [#<tracked-id>])` — the
canonical locator the auto-completion and operator-done paths read. Every
todo an agent adds with `--todo-add` carries an own id: the caller's explicit
`id=<id>` / `[#<id>]`, which ALWAYS wins, else a minted one. An id-less add is
never written (auto-mint, not rejection). The binary decides from the
document's tracked work (open `agent:review` / `agent:backlog` /
`agent:icebox` ids; resolved ids from `[x]` items, inline `agent:done`
entries, and the `agent:done archive=` file):

| `--todo-add` input | Own id | Source locator |
|---|---|---|
| No `id=`; action cites exactly one OPEN `agent:review`, `agent:backlog`, or `agent:icebox` id (`Verify [#gate1] live`; unknown ids such as `GH #267` beside it do not count) | Minted: `- [ ] [#t1a2] Verify [#gate1] live (source: agent:review [#gate1])`. | Appended for that item. |
| …and an OPEN todo is already linked to that item (its locator, or a legacy row sharing the id) | No-op: duplicate todos for one item fold into the existing row (`--todo-edit` changes its text). | — |
| …and only a CHECKED todo is linked to it | A follow-up action: minted id. | Appended. |
| …and THIS closeout resolves that item (`--done` / `--review-resolve` in the same write, `#todoaddonsamecycledone`) | A standalone follow-up: minted id, never folded into the item's open todo. | None. |
| No `id=`; action cites several open tracked ids, or none (only resolved/unknown ids such as `GH #267`) | Minted like a backlog id. | None. |
| Explicit `id=<id>` / `[#<id>]` naming nothing tracked | Used verbatim, whatever the action cites; never folded into another row. | Appended when the action cites exactly one open tracked item. |
| Explicit id OWNED by an open review/backlog/icebox item | Rejected with an actionable error naming the owner: pass a new `id=` and cite the item, or drop `id=`. | — |
| Explicit id naming RESOLVED tracked work | Rejected: a todo for finished work is moot. | — |
| Explicit id already owned by a todo item | Rejected; use `--todo-edit`. | — |
| Explicit reserved `subagent-operator-request-<suffix>` id (`#queueoperatoraction`) | Used verbatim. | None (the action stays as written). |

A replayed add the document already shows (same action text, any checkbox
state) stays a no-op before any rejection, so replaying a closeout recorded by
an older binary never fails on a row it already wrote. The binary-owned
`(source: agent:<component> [#<id>])` suffix is not part of the action for this
match: a replay evaluated after the source resolved computes no locator, and
must still find the row an earlier pass wrote with one.

**Same-closeout resolution (`#todoaddonsamecycledone`).** A closeout's todo
ops run before its `--done`, so `--todo-add` is evaluated against the tracked
state from BEFORE that closeout's resolutions (the item is still open). An add
whose action cites an item the same closeout resolves never layers on it: it
mints a standalone own id with no source locator, does not fold into an open
todo already linked to that item, and is exempt from that closeout's
auto-completion and `#tododone` advisory. A new standalone follow-up records
the cited ids that are resolved or resolving in that closeout in a
`⟦todo-follow-up:<id>,…⟧` annotation. Later preflights exclude those citations
from `cited_work_resolved` and source qualification. The row remains open and
continues to emit `todo_sync_required`. Ordinary citations and legacy rows
without the annotation retain their existing behavior. Exactly one open todo
results, and a replay of the closeout folds into it. Why standalone rather than layered: a
layered todo is the operator prompt for its source item, and an item finished
in this cycle has no prompt left to show. The locator would be an
auto-completion edge to finished work, so the row would be checked off by this
closeout (or, if exempted here, by preflight's `linked_work_resolved` signal
and the next closeout), and could never survive. An action written in the
cycle that finishes an item is a follow-up that finishing it raised (`raised by
the #<id> fix`); the cited id is context, like a citation of work resolved in
an earlier cycle, which also mints a standalone row. Observed on 2026-10-27:
`--done claimfollowstruck` plus a `--todo-add` citing `#claimfollowstruck`
left `[x] [#12t8] ... (source: agent:backlog [#claimfollowstruck])`, checked
off by its own closeout, beside a surrogate `[ ] [#krwr] ...` that a replay of
the captured mutation plan minted because the locator-less action no longer
matched the layered row. Todos added in EARLIER cycles keep their semantics:
one layered on an item a closeout resolves is checked off by it. Legacy rows whose own id
equals a tracked id keep every link behavior: the link index reads that shared
id as a backlink.

The tracked-work add paths enforce the same rule: `--backlog-add`,
`--icebox-add`, and `--review-add` keep an explicit `id=` over any `#<id>` citation the
text cites, and refuse an explicit id that another active source (open
backlog/review/icebox item or prompt preset) already owns
(`#preset-item-id-collision-enforce`); a replay of the identical add stays a
no-op.

Minted ids avoid every `#id` token in the document, the active tracked-work
ids, and every id in the done archive, so a minted id is never mistaken for a
link. A `patch:todo` is first merged while its id-less item is still keyed by
text; a strict closeout (`respond`, `finalize`, or `write --commit`) then runs
the authority-safe id maintenance against the converged document before the
commit boundary (`#todoidcloseout`). Thus re-keying cannot duplicate a
concurrent item, while a successful strict closeout never publishes a
structurally complete todo row without an own id.

**Tracked-work Todo backlinks (`#trackedworktodobacklinks`).** Every open
backlog or icebox item MUST resolve a backlink to at least one Todo that
actually exists. It may carry trailing `(todos: [#todo-a] [#todo-b])` metadata: a
durable reverse edge from that tracked-work id to one or more Todo own ids.
Ordinary `#id` prose is not a backlink. The binary also resolves the same edge
without rewriting legacy rows when a Todo shares the tracked-work id or carries
the canonical `(source: agent:<component> [#tracked-id])` locator (the edge every
new todo carries, `#todoaddidhijack`). An id-backed
queue head therefore resolves through its backlog/icebox source id; free-text
queue work first joins the normal queue-to-backlog surrogate-id coining/mirror
path. An id-backed head that directly names a Todo also satisfies the queue
invariant. Any free-text head held from promotion, and any orphan id head, is
reported rather than silently accepted. A head whose leading token is an
effective prompt preset (document-local or inherited from
`.agent-doc/project.md`) that is not also open tracked work is a preset
invocation, not tracked work, and owes no Todo backlink (GH #381).

Preflight deterministically emits `tracked_work_missing_todo_backlink` for an
open backlog/icebox source when neither source metadata, same-id layering, nor
a canonical Todo source locator resolves to an existing Todo. Metadata naming
only absent Todo ids is dangling and receives the same finding. It also emits
that finding for an unpromoted free-text queue head or an orphan id head. This
is the compatibility/migration policy: legacy same-id and canonical source
locators remain valid without rewriting; pre-existing unlinked open rows are
flagged, not auto-created or rejected, because the binary cannot safely invent
the operator action. Authors repair them by adding/reusing a Todo and recording
one of the canonical edges. Terminal legacy rows are not retroactively flagged.

The relation is many-to-many. A source may clear several open Todos, while a
Todo backed by several sources is checked only after ALL linked sources resolve.
Done/archive text preserves `(todos: …)`, so same-closeout reap cannot lose the
edge. A checked Todo with an open linked source emits the existing component
operator-done signal (the prerequisite/unblock direction); the backlink never
silently gates, ungates, moves, or completes source work. Plain Todo citations
remain advisory and never become completion edges.

**Source qualification migration (`#todocontextmigration`).** Every preflight
(except `--probe`) audits legacy todo rows against current open review, backlog,
and icebox ids. A row whose own id and action identify exactly one such source
is rewritten through the same live-editor/detached-disk authority path to carry
the canonical component-qualified locator. Existing canonical rows are no-ops;
rows with zero or several tracked sources are left untouched. The typing gate
holds a row still being edited. Preflight emits a
`legacy_source_unqualified` `todo_signals` finding for the audited legacy row,
and stderr/ops.log record whether migration landed or was held for a later pass.

**Id backfill (`#todoidbackfill`, `#todoidcloseout`).** Every preflight (except
`--probe`) gives each id-less todo row an own id, through the detached
admission reconcile it dispatches with the contract (`#q-e9483473162d`: the
admission hook itself never writes the document for it), the way queue maintenance
coins finished free-text queue lines into backlog ids. A strict closeout runs
that same maintenance after response and tracked-work projection and before
commit, so a `patch:todo` addition is addressable in the commit that introduces
it rather than only after another cycle. This also covers rows the operator
typed by hand and rows an older binary wrote. The rules match
`--todo-add`: every row gets a minted id that avoids every document,
tracked-work, done-archive, and todo id; a row never takes a tracked item's id
(`#todoaddidhijack`). A row whose action cites exactly one OPEN
`agent:review`/`agent:backlog`/`agent:icebox` id is then linked to it by the
source qualification pass below (`#todocontextmigration`), so checking it
reports the prerequisite done and resolving the work checks it off. The pass:

- never re-ids a row that already has an own id, bracketed or bare;
- inserts only the `[#id] ` token, keeping checkbox, marker, indentation, and
  text byte-for-byte;
- runs behind the free-text typing gate, so a row the operator is still typing
  stays id-less until a later pass;
- skips rows whose text duplicates another row's (duplicate folding owns them);
- runs before queue maintenance during preflight, and before publication during
  strict closeout, against the same editor authority with the same
  compare-and-swap write; carries the ids into the snapshot when its todo body
  matched, and logs `todo_id_assigned id=<id>`;
- fails closed: unreadable tracked-work evidence, an editor head that is not
  current, or a refused write assigns nothing that pass and never blocks
  admission.

A backfilled row is then completed like any other: `--todo-done <id>`, the
operator's checkbox, `--done <id>` (`#sdktododone`), or the own-id-resolved
closeout check.

**Operator done signal (`#todoids`).** The operator declares a todo done by
checking its box (`- [x]`) in the editor. No agent turn is needed: the
checkbox IS the record, the item stays in `agent:todo`, and a checklist edit
inside `agent:todo` is never a prompt. The binary reconciles it at the next
preflight with this mapping:

| Operator-checked todo | Preflight signal | What happens |
|---|---|---|
| Linked (canonical source locator, or a legacy shared own id) to an OPEN `agent:review` gate | `operator_done_review_open` | The agent resolves the gate that cycle (`--review-resolve <id>`) after reading any operator note, or records the follow-up. The binary never resolves a gate from a checkbox: which outcome the operator chose is judgement. |
| Linked to OPEN `agent:backlog` work | `operator_done_backlog_open` | The operator prerequisite is done; the item is unblocked (`--backlog-ungate <id>` when gated). |
| Linked to an OPEN `agent:icebox` item | `operator_done_icebox_open` | The operator made the decision the todo surfaced for the parked item; the agent reads any operator note and acts that cycle (`--done <id>` to drop it, move it into active work, or record the follow-up). The binary never moves or closes parked work from a checkbox. |
| No link, or linked work already resolved | none | Nothing; the operator prunes checked items. |

An operator check is never reverted by an agent write. A `patch:todo` that
carries an item the document holds `[x]` as `[ ]`/`[/]` keeps it `[x]`
(matched by own id, else by exact text; the patch's text edits still land),
and the keyed merge keeps an operator check made concurrently with an agent
write. Only `--todo-reopen` unchecks an item.

**Todo synchronization (`#todoids`, `#todosyncaudit`).** Agents reconcile todos
at every response cycle. The binary projects deterministic document evidence;
the agent decides from current authorized evidence whether a natural-language
action is finished or moot:

- **Preflight todo projection (`#managedlistnodrift`).** Before signals are
  computed, preflight renders `agent:todo` from its durable state through
  `agent_doc_element::todo::project_todo`: an OPEN item whose OWN id, or every
  source its canonical locator names, is resolved tracked work (including the
  done archive) is checked off `[x]`; nothing else in the list changes. Items
  that only cite resolved work, id-less items, and ids the evidence does not
  know stay open. Before queue admission, authority-fenced Todo maintenance
  folds exact copies of settled items with their own id (`#tododupefold`).
  Matching includes the full item and its children under the same parent.
  The first copy stays in place. Same-id items that differ are reported
  (`[preflight] todo: [#id] names N items; reported, not merged`). The
  closeout's automatic completion is the same projection followed by its
  `#tododupdone` fold, and `session-check` reports any `agent:todo` line that
  differs from the projection. Such an item therefore stops raising
  `todo_sync_required` at the next turn boundary instead of every turn.
- **Preflight** emits `todo_signals` in its JSON and a
  `[preflight] todo:` stderr line per signal. Every OPEN row emits
  `todo_sync_required`, with its stable selector and an instruction to compare
  it with current-cycle evidence and use `--todo-done` when it is finished or
  moot. Link-derived signals additionally include the two operator-done
  signals above, `linked_work_resolved` (an OPEN todo whose OWN id, or every
  source its canonical locator names, is resolved tracked work), and
  `cited_work_resolved` (an OPEN todo that only CITES tracked work, all of it
  resolved, excluding citations marked as same-closeout follow-up context).
  Structural sync signals remain available when tracked-work
  evidence is unreadable; no link verdict is inferred in that case. Signals
  are state, not events, so they repeat until the state changes.
  `stale_tracked_item` (`#decisionstaleaudit`) names an open todo, backlog,
  review, or icebox item that a *delivered* answer-ledger decision (its answer
  row struck, archived, or remembered only by the index) already settles,
  with `component`, `stale_kind` (`answered_but_open`: the item asks a
  question whose own id or normalized text has that answer;
  `done_by_evidence`: every PR/issue number or commit SHA the item names is
  recorded merged/landed/pushed/committed/published/released by the evidence
  of one decision linked to it; and, flag-only from the decision graph
  (`#decisionstalegraph`), `moot_by_decision`: the latest answer leads with a
  rejection of the work (`no`, `moot`, `not needed`, `drop it`, …) or chose an
  option of the question other than the one the item names;
  `built_on_superseded`: the item `applies_to` (by citation, too) or
  `depends_on` a decision, directly or through `depends_on`, whose answer a
  later delivered revision superseded; `contradicts_decision`: the item is
  linked `conflicts_with` an answered decision, or restates a superseded
  answer and not the current one), the cited `decision`, and the closeout
  flag to apply
  (`--todo-done`, `--done`, `--review-resolve`; icebox items are only
  flagged). A graph-kind item whose text carries the cited revision id
  (`<decision>@<hash>`) is reconciled and no longer flagged. The matching todo's `todo_sync_required` action names the
  settling decision. No signal is raised while a live queue row still names
  the item or the decision has an undelivered revision.
  The evidence (`#decisionstaleevidence`) of a decision linked by identity
  or `applies_to` is its delivered answer text, the responses the decision
  graph records as `evidenced_by` a delivered revision or a closed copy (read
  from the document, then the response index and archive, never a git
  history scan), and the commits a closed copy recorded (a commit an answer
  cites counts only through its sentence, so `abc1234 was not merged` stays
  open). An item that cites a project `decisions.md` record (`DEC-…`, bare or
  `decision:DEC-…`) is also checked against that record's decision and
  rationale text and its pinned evidence responses, while the record is
  `accepted`; the signal then cites the `DEC-…` id. The finding's `location`
  names the source (`response [#r-…] cited by …`, `commit … recorded on a
  closed copy`, `decisions.md DEC-…`).
  `closing_pull_request` (`#prannotate`) names an open todo or backlog item
  that a GitHub pull request or issue closes, and whose own text does not yet
  cite that artifact's URL. The decision graph records `upstream_of` with
  clause `closes` from `github:<owner>/<repo>/issues|pull/<n>` to the item id.
  The edge is written from either side, including across the cached graph: the
  item already exists when the pull request's text cites its id, or the item
  is added when the pull request already cited it. The signal's `action` tells
  the agent to add the URL (`--todo-edit` or `--backlog-edit`). The binary
  does not rewrite the item. An item that already cites the URL keeps the edge
  and raises no signal. A URL a line names only as the argument of a typed
  condition (`until=pr:merged:<url>`, `(stays open: until pr:merged <url>)`,
  `#untilcondition`) is the event that releases the item, not the pull
  request closing it, so it records no `closes` edge (condition ranges come
  from the queue's condition parser; a condition quoted in inline code is
  prose). Review and icebox rows are not associated. Closing the
  upstream still moots only a citing decision (clause `open`); a `closes` edge
  is not a decision.
  `stale_tracked_item` with `stale_kind` `upstream_merged` or
  `upstream_closed` (`#operatorshouldnneed`, flag-only, no `decision`) names an open
  todo, backlog, review, or icebox item every GitHub artifact of which is
  observed terminal: the item's own `github.com/<owner>/<repo>/pull|issues/<n>`
  URLs plus, for todo and backlog rows, the graph's `closes` edges
  (`DecisionGraph::work_upstreams`). A URL the item's text names only inside
  a typed condition (`until=pr:merged:<url>` or `(stays open: until
  pr:merged <url>)`, `#untilcondition`) is its trigger, not completion
  evidence: the merge releases the item, it does not finish it. Such a URL is
  left out of the artifacts above, along with any `closes` edge naming it,
  but stays in the observer's watch set because the condition reads the same
  cache; an item whose only cited artifacts are triggers is never flagged.
  The same URL cited anywhere else in the item text still counts.
  `upstream_merged` when at least one is a
  merged pull request, else `upstream_closed`. One open or never-observed
  artifact, a live queue row naming the item, or a busy waiting tree keeps
  the item unflagged, and an item a decision already flags keeps only that
  signal. `ids` lists the item then the artifact URLs. Preflight reads the
  states from the project cache `.agent-doc/state/github-upstream-state.json`
  and never runs `gh`; the cache is the background observer's output
  (see SPEC.md, `#operatorshouldnneed`).
- `operator_reported_merge` (`#mergereport`) names a pull request the
  operator reported merged in a queue (`agent:queue` / `agent:run` /
  `agent:loop`): a live row whose whole text is `<pull URL> merged` or
  `owner/repo#N merged` (`is` / `was merged` and a trailing `.` or `!` also
  read), or a live child whose whole text is `merged` under a `### <pull URL>`
  heading (a list heading or a markdown heading). A struck, checked, or fenced
  line, a `%% merged %%` status marker, and a sentence that only contains the
  word are not reports. One signal per reported pull request: `todo` is the
  URL; `ids` lists the URL then the related rows' own ids; the action lists
  every live queue, backlog, todo, and review row that concerns it (role
  `cites`, `until` for an `until=` / `after=` condition, `shorthand`,
  `under_heading` for a row under its heading, `shares_id` for a row whose own
  leading `[#id]` a directly related row carries; a `**Label:**` line counts
  for the row that owns it; response trees, `%% %%` metadata, and projection
  components are not rows), states what the cache holds, and tells the agent
  to address each row this turn and then strike the report. Preflight reads
  the cache only. The admission reconcile looks the pull request up at once
  (TTL ignored, skipped when the cache already holds it terminal) and records
  GitHub's answer, or the operator's `merged` when the lookup fails or
  observation is disabled, before blocker settlement and the prompt-event
  listener, so the `until=pr:merged` / `after=` rows it releases settle in the
  same reconcile. It never writes the document; it logs
  `operator_merge_report url=… recorded=… source=github|operator`.
- `stale_queue_head` (`#operatorshouldnneed`, flag-only) names a live
  `agent:run` / `agent:queue` head every GitHub artifact of which is observed
  terminal: every URL in the head row and its live descendants (rows under a
  struck row are left out), except a URL the tree names only inside a typed
  condition, which is watched but is not completion evidence (as above).
  `stale_kind` is `upstream_merged` or
  `upstream_closed` as above; `component` is `queue:<id>`; `todo` is the
  head's work text, the `queue consume --ack-text` selector of a note-only
  heading; `ids` lists the row's ids then the URLs. A worker attempt handle on
  the row keeps it unflagged. The action names the head's line for
  `queue tree-status --line`, and either the `--ack-text … --summary …`
  strike or, for an id-backed head, the item's closeout flag.
  A live `🙋` `[operator-verify]` row (or a bare third-party wait,
  `#thirdpartywait`) that asks a person to approve,
  re-approve, or merge one named pull request is not left on that signal.
  Admission reconcile strikes it from the same cache (`#prverify`) without
  rebuilding the decision graph: the watch set is only those named pull
  requests, a terminal cache entry is not refreshed, and one pass makes at
  most one batched `gh` call for the due subset. A bare `PR N` or
  approve-shaped `#N` resolves inside the queue block (the row's URL, else
  its parent pull-request heading, else the block's single repository).
  Merged strikes the row done; closed without merging strikes it moot. An
  open or unobserved pull request, a held or in-flight row, and a row that
  only asks the operator to decide stay.
  Agent work that should run once a pull request merges or an issue closes
  (`after #1028 merges, re-run Preflight`) is not that gate
  (`#prompteventlistener`). Admission encodes `until=pr:merged:<pull URL>` or
  `until=issue:closed:<issue URL>` into the prompt, drops `[operator-verify]`
  and `🙋` when the action is agent work, and parks the row while the cache
  does not yet record the condition true. A bare `#N` resolves from the
  condition's own repository, else the row's parent pull-request heading,
  else the block's single repository. When the cache records the condition
  true, the row returns to pending and is dispatched; it is not struck done.
  A row that asks a person to decide, approve, or re-review stays an
  operator wait. The row's own `until=` token holds it from the write that
  creates it, before it is parked (`#untilcondition`); parking asks only
  whether a tracked item already holds the row. A row the cache already
  records true gets its `until-met` marker under its gate id in the same
  write.
- `stale_done_item` with `stale_kind` `upstream_unmerged`
  (`#operatorshouldnneed`, flag-only) names a dated `agent:done` entry
  (inline or in its archive file, archived in the last 14 days) every pull
  request of which was closed without merging. The action names
  `agent-doc backlog <FILE> reopen <id>`; issues in the entry are not
  considered.
- **Agent closeout audit** consumes every `todo_sync_required` signal. It
  includes `--todo-done <selector>` for every action current evidence proves
  finished or moot, even when the row has no tracked-work link and the operator
  did not mention it this turn. It leaves a row open only while a concrete
  operator action remains. `--todo-remove` is reserved for invalid or cancelled
  rows whose checked history would mislead, and uncertain evidence never closes
  a row.
- **Closeout** (any write that carries tracked-work flags) checks off every
  OPEN todo whose OWN id, or every linked source, is resolved — including ids this closeout resolved with
  `--done` / `--review-resolve`, but never a todo this closeout's own
  `--todo-add` created (`#todoaddonsamecycledone`) — in the same transaction, prints
  `[todo] auto-done: #<id>`, and logs `todo_auto_done ... reason=linked_work_resolved`
  to `ops.log` once the envelope publishes. This is the only automatic todo
  completion. A todo that only cites resolved work is never auto-completed —
  its action may cover more than the resolved item, which needs human
  judgement — and keeps the `#tododone` advisory below.
- **`--done <todo own id>`** (`#sdktododone`). A minted todo id is not tracked
  work, so before this rule a closeout had no way to resolve it: `--done
  <id>` failed with `id not found in backlog/icebox`, and the auto-check above
  never fired for it. When `--done <id>` names no open or resolved tracked
  work but names an `agent:todo` item's OWN id, the closeout checks that item
  off in place (`[todo] done: #<id> checked off in agent:todo`; a checked item
  is a no-op) and strikes its `[#<id>]: ...` queue head in the same
  transaction, like any other done id. An id the todo only cites, or an id
  nothing owns, still fails. A queue head that drains without `--done` (a
  question or note about a decision todo) never completes the todo: only the
  explicit `--done` says the todo's work is finished.

**Todo ordering (`#todopriorityinert`).** When `agent:todo` carries the
bare `priority` flag, preflight stable-sorts `[ ]` and `[/]` rows within
each top-level list. Put `priority=<1..9>` on the item's own checklist line, with
`1` highest. Unnumbered items follow numbered items. Checked and duplicate-id
rows keep their slots, and nested notes and checklists travel with their parent.

**Todo-backed queue rows stay in sync (`#todosync`).** The operator may queue
work on a Todo directly (`do [#<todo own id>]`). Such a row shares the Todo's
lifecycle the way a backlog-backed row shares its backlog item's:

| Event | Backlog-backed `do [#id]` | Todo-backed `do [#id]` |
|---|---|---|
| Dispatch brief (`queue brief`, `queue_subagent_dispatch.authorization`) | quotes the backlog item and its continuation | quotes the Todo action and every nested sub-item and nested reply verbatim (`tracked_items[].component = "todo"`) |
| Operator checks the item `[x]` | reaped to `agent:done`; preflight strikes the row (`source=done`) | the Todo stays `[x]` in place; preflight strikes the row (`source=todo_checked`) |
| `--done <id>` | resolves the item, strikes the row | checks the Todo off, strikes the row (`#sdktododone`) |
| Worker reported, item must stay open | `queue consume --ack-id <id>` | `queue consume --ack-id <id>` (`#nestedechostrike`) |

A Run marked `priority` uses the open Todo's own-id rank for its eligible
`do [#id]` rows, even if the Todo list itself is unmarked. An active
backlog or icebox source takes precedence when it owns the same id. Existing
queue dependency, pin, and authored-position rules still apply.

`--ack-id <id>` may find more than one open reported-release receipt for the
id, for example a Todo first dispatched as a waiting row and later answered
by an operator queue row `[#id]: answer` (`#dupreceiptconsume`). It strikes
the one attempt whose reported `☑️` row is still visible in the document; an
attempt without a visible row never competes. When two or more reported rows
are visible, unfenced `--ack-id <id>` refuses and names each competing
`owner#generation` with the command that settles that row alone, and says the
refusal gates only that id, so later independent rows still drain. Each row's
command is the one closeout derivation every emitter shares
(`#ackrefusalusestrike`, `#ackidattemptfence`): a free-text row settles by
`queue consume --ack-text '<row>' --ack-owner '<owner>#<generation>'`, and a
row that strikes by id (an id-backed row, or a waiting-tree parent whose
attempt is nested under it) settles by
`queue consume --ack-id <id> --ack-owner '<owner>#<generation>'`. That
`--ack-owner` fence strikes only the named attempt's visible row and leaves
every other reported row for the same id untouched, so two id-striking rows
are settled one at a time. Omitting `--ack-owner` still strikes the single
visible reported row. A legacy generation-0 id strike stays unfenced.

A free-text row whose text starts with a preset token (`#address [#q-…]`,
`#upgrade [#q-…]`, `#gh-fix <url> [#q-…]`) is not a backlog id. Its closeout
is `queue consume --ack-text '<row>' --ack-owner '<owner>#<generation>'`.
No emitter, including the Stop hook, suggests `--ack-id <preset>` or
`--ack-id q-…` for that row. A bare `#id` and `do [#id]` stay `--ack-id`.

The preflight strike is queue maintenance's done-id strike: it runs in the same
pass, ends a reported attempt the same way, and never edits the Todo. It fires
only when every Todo row owning the id is `[x]`, and it never fires for an id
that is open or gated tracked work (a legacy Todo sharing a backlog id is that
work's operator prerequisite, which `operator_done_backlog_open` reports),
for a head carrying an operator verdict (`do [#id]: ...`), or for a registered
preset name. A Todo that only cites an id never closes that id's row. The
reverse direction stays operator-owned: a row that drains without `--done`
never checks its Todo off, and unchecking a Todo does not re-add a struck
row; to run it again, reopen the Todo and queue the row again.

Unreadable evidence is not absent evidence: when the document's components or
an existing done archive cannot be read, preflight emits no todo signal and the
closeout completes nothing (logging `todo_auto_done_skipped
reason=link_evidence_unreadable`); neither path treats the failure as "nothing
is open" or "nothing is resolved". An id that is both open and resolved counts
as open.

**Completing a todo (`#tododone`).** When the operator action is finished, the
agent MUST check the existing item off in the same closeout, never append a
second checked copy. When the agent itself finished a todo's work (typically a
queue head `[#<id>]: go ahead` naming the todo), `--done <id>` both checks the
todo off and strikes that head (`#sdktododone`). The granular flags address one existing item by a
selector: its own id; else the single item citing `#<id>` (narrowed to open
items for done and checked items for reopen when several cite it); else the
single item whose action text equals the selector. No match, or several, is an
error naming the candidates.

| Flag | Effect |
|---|---|
| `--todo-done <selector>` | `[ ]`/`[/]` → `[x]` in place; position, id, text, and nested sub-items kept; a repeat is a no-op. Then folds duplicate copies of the item. `#todolink`: the same write strikes the queue row whose work identity is that todo's own id, and a completion strike checks the owning todo. |
| `--todo-edit "<selector>=<text>"` | Replace the action text; id, state, and position kept. The text may repeat but not change the id. Multi-line text replaces the subtree with indented notes and checkbox rows. Single-line text keeps the subtree (`#nestedtodoadd`). |
| `--todo-reopen <selector>` | `[x]`/`[/]` → `[ ]` in place; a repeat is a no-op. `#todolink`: restores the linked completion strike. |
| `--todo-remove <selector>` | Delete the item and its deeper-indented continuation lines; errors when nothing matches. |

Checked items stay in `agent:todo`; they are not archived to `agent:done`,
which records agent work, and the operator prunes them. All four flags are part
of the replayable closeout mutation plan; a resume drops a `--todo-remove`
whose item is already gone.

**Duplicate folding (`#tododupdone`).** After a `patch:todo` is applied, and
after `--todo-done`, the binary folds copies of one todo into a single item:
two items with the same own id, the same action text, or where one is the
other plus a completion note (`<action> — note`, also ` - `, ` -- `, `: `, `; `,
` (`) and at least one is checked. The folded item sits at the earlier copy's
position, is `[x]` when any copy is, and keeps the longer text. Distinct items
are never touched — two items that merely cite the same tracked id, and two
open items that differ by a trailing note, both survive.

**Auto-created `todo` component.** Most session documents predate `agent:todo`.
Every agent-side todo write (`--todo-add` or `patch:todo`) therefore creates the
component when the document has none, instead of dropping the action or routing
a `patch:todo` body into `exchange` as missing-component overflow. The binary
inserts an empty `## Todo` section with `<!-- agent:todo priority -->` /
`<!-- /agent:todo -->` markers at one deterministic, operator-facing location.
Missing managed components use the queue-centric canonical rank below: the
repair inserts after the last canonical predecessor already present, otherwise
before the first canonical successor (above the ATX heading that owns its
opener, on the same line or the one above, unless that is the level-one document
title), otherwise at the end. Nothing outside
the inserted section changes. A document that already has `agent:todo` is left
structurally unchanged, wherever its Todo section sits.

**Recap component (`#agentrecap`).** A completed `agent:recap` holds the current turn's recap and nothing else. While the turn is in progress it also shows the previous turn's recap (`#recappair`). It is agent-authored and informational: its content is excluded from turn detection (`ElementTurnRole::Informational`), it has no scheduling role, and its text is never read as a prompt, a queue row, or tracked work. The agent supplies it through the normal closeout as a `patch:recap` block beside `patch:exchange`.

- **In progress and completed (`#recappair`).** While the turn is in progress, a non-blank `patch:recap` is this turn's recap. The previous turn's recap stays in the same body, and this turn's recap is placed under it: `Previous turn` with `<!-- recap-previous -->`, then `Current turn` with `<!-- recap-current -->`. Until this turn's recap is written, the current section is the turn's status inside `<!-- recap-status -->`, still under the previous turn. Admit and preflight start that status at `Turn in progress.` A plain status update or a response checkpoint replaces only that status. A status block that contains an HTML comment is not copied into the recap, and a document with no settled recap is left unchanged. A new recap replaces only the current section. The previous body is the last settled recap, not an earlier draft from this turn. When the turn commits, the previous turn's recap and those labels are removed, so the completed document keeps only the current turn's recap. A current section that is still only turn status is not kept: commit restores the previous recap. A document with no previous recap stores the current one directly. The stored current body is the patch text trimmed of surrounding whitespace plus one trailing newline, which makes an exact replay a no-op. When a response carries several blocks, the last non-blank one wins. A `patch=` value on the marker or in project configuration cannot append a history of committed recaps.
- **Same operation as the response.** A closeout whose only patches are `exchange` and `recap` stays on the semantic response-cell path: the controller applies both to the apply-time canonical in one CRDT transaction, so the recap needs no separate delivery or acknowledgement and cannot move every closeout onto the composite write path. Any other patch, or a document with no live controller model, uses the composite path, which applies the same replacement. A recap that cannot be applied on the semantic path is logged and the response still lands.
- **Merge.** `recap` is agent-owned for per-cell conflicts, like `status`: the closeout's replacement wins over a concurrent edit of the same cell.
- **Existing documents.** A document with no `agent:recap` gains an empty `## Recap <!-- agent:recap patch=replace -->` section the first time a closeout carries a non-blank recap, at the canonical slot below. The insertion changes nothing else. Without this, the recap would spill into `agent:exchange` as missing-target overflow. One known gap: a composite-path write whose response-only rebase takes the editor cut carries nothing when the layouts differ, so that first recap is lost with no warning. The response still lands, and the next closeout creates the section.
- **Required on agent-authored closeout.** An agent-authored strict template closeout (`write --commit`, `finalize`, or `agent_doc_finalize`) with no recap, or with a blank one, fails before capture and leaves the document unchanged. The previous recap stays in place because nothing was written. `agent_doc_finalize` accepts the body as an optional `recap` argument and writes it as `patch:recap` when `response` does not already contain a non-blank one. Binary-owned replay, including harness Stop hooks that capture `last_assistant_message` with only `patch:exchange`, still lands without a recap; requiring one there would strand those turns.
- **Format.** One format for all harnesses, in this order, omitting any section after the first that has nothing to say: (1) an outcome paragraph stating the outcome, the current state, and what the reader does not need to read; (2) a paragraph on what the main open item is waiting on, with what was and was not checked; (3) `Queue rows this cycle:`, the changed rows grouped by state with the existing queue markers; (4) `Still can't close:`, each open item with its reason; (5) `Your decisions, most urgent first:`, a numbered list. A decision that recommends one choice it names nests the `#recommendationinrow` row `- **Recommendation:** **<label>** — <reason>` under that item; `I recommend …` is not that row. The row is display only and is never projected into `**Choices:**` (`#recaprecommendationrow`). `runbooks/recap.md` is the single source every harness mirror receives, and preflight's `response_contract.recap` names its markers and runbook.
- **Validation.** `agent_doc_element::recap::recap_format_findings` checks only the cheap, deterministic part of the format: the recap opens with a paragraph, has no Markdown heading outside a code fence, keeps the three labels in order with a list under each, numbers its decisions, and accepts at most one rendered recommendation row per numbered decision, with a non-tautological reason. `I recommend` and `My recommendation` under a decision are findings; they are not parsed into a choice. Format findings are advisories on the closeout's stderr (`[recap] advisory (#agentrecap): ...`) and never refuse a closeout. A missing or blank recap on an agent-authored strict template closeout is a refusal before capture, not an advisory. On binary-owned replay the same missing recap stays an advisory and the previous recap is left in place.

**Default template order.** The default template scaffold (Claim Control Session,
Sync, and `claim` on an empty or component-less template document) emits the
canonical managed components in this order: `agent:status`, `agent:work`, `agent:worktrees`, `agent:recap`,
`agent:active`, `agent:run`,
`agent:review`, `agent:todo`, `agent:backlog`, `agent:icebox`, `agent:notes`,
`agent:done`, `agent:exchange`. The queue stays near status and the exchange is
the final managed component. A prompt blocker (`#promptpressure`) is inserted at
the front of `agent:review`, so the incomplete work and how to finish it sit
ahead of `agent:exchange`. Writing a prompt blocker or reconciling managed lists
keeps at most one blank separator line from a standalone prompt-blocker closing
marker to the next standalone prompt-blocker marker. This also compacts legacy
spacing before a stray closer while preserving the marker, review items and
their body text, quoted examples, and the document's line endings.
`agent:todo` carries bare `priority` by default.

**Work frontier (`#agentwork`).** `agent:work` is a binary-owned derived projection of the synced work graph. It does not own the edges. Those stay on open backlog, review, and todo items, and on the queue rows that mirror them: `after=#id` (`#queue-auto-dag-priority`), `(stays open: blocked behind …)`, and `until=`. The section shows only the frontier, at most 7 rows in each group: **Ready** (open graph nodes whose `after=` predecessors are not still open), **Blocked behind**, and **Until** (a condition no `until-met` marker has released). `until` outranks blocked-behind, which outranks ready, so a node is in one group. A node still waiting on an open `after=` predecessor is omitted. A row that declares none of these edges, and that no other open node names with `after=`, is omitted; that work stays in `agent:loose-ends` and `agent:active`. Icebox rows are parked and are not part of this frontier. The body ends with `` `agent-doc queue tree` ``, which is the full graph. The projection is informational (`ProjectionOnly`, no scheduling role) and does not start a turn. The default template places `## Work <!-- agent:work -->` immediately after `agent:status` and before `agent:worktrees`. `agent:loose-ends` remains the digest inserted above `agent:active`, so `agent:work` sits between `agent:status` and `agent:loose-ends`. Preflight inserts a missing `agent:work` at that canonical slot when `agent:status` is present, and refreshes the body. An established section is not moved, and the rest of an existing document is not reordered. A duplicated `agent:work` is left unchanged.

**Scoped work order (`#agentworkscope`).** `<!-- agent:work scope=pr,issue -->` turns the same section into the order tree of one or more node kinds. Without `scope=` (and with an empty `scope=`, which the attribute parser drops) the section is the frontier above, byte for byte. `scope` takes comma-separated values, case-insensitive, combined as a union and listed in the fixed order `pr`, `issue`, `task`, `gate`, `subject`:

- `pr`: a pull request. That is an open backlog, review, or todo item, or a top-level queue row, whose first line names exactly one GitHub pull request URL and no issue URL, not counting URLs inside its own `until=` tokens and stays-open clauses. A pull request that an `until=pr:merged:<url>` condition names and that no row stands for is a node too, rendered as a link `[owner/repo#N](url)`. A queue row that stands for a pull request is a node even when it declares no edge, so a condition can point at it.
- `issue`: the same, for a GitHub issue URL and `until=issue:closed:<url>`.
- `task`: every other open item or edge-bearing queue row. This is the node set the unscoped frontier reads.
- `gate`: every id a `(stays open: blocked behind #id)` clause names, whether or not it is an open item, plus every node that waits on such a gate directly or through other nodes (the work the gate holds).
- `subject`: every subject head (`#subjectgroup`, read by `agent_doc_queue::followup_group`'s own head detector), plus the pull requests it holds. A subject head is drawn whether or not it is in the graph, as `- [#<slug>] <title>`. It is a container, not work: it is never a `task`, declares no edge, and a pull-request URL in its title does not make it a `pr`. Its *pull-request children* are the live rows directly under it that stand for one pull request by the `pr` rule (a follow-up or `[operator-verify]` row never does); they nest under the subject, and a drawn node such a child waits on is named `↑ also after`. Those children are pull-request nodes in every scope, so `scope=pr` still draws a merge order kept under subject headings. The subject's details open with its live-ask count, `N live asks` (`1 live ask`), counting every live (unstruck) operator ask anywhere in its tree, under its pull-request headings too (the `#consolidateasks` operator-ask rule); a subject with none shows no count. A slug held by two live heads names no subject. The unscoped frontier does not read subject trees.

Edges are the waits-on relation the frontier already reads: `after=#id` while `#id` is still open (a finished predecessor is satisfied and draws nothing), blocked-behind, and an unmet `until=` condition. A `pr:merged` or `issue:closed` condition points at that pull request or issue node, so `until=pr:merged:<url>` on one pull-request row orders it after the other. `after=<pull URL>` and `after=<issue URL>` are the same wait (`#untilcondition`) and point at the same node, but are drawn as an `after` edge, named `after owner/repo#N` when the node is not drawn; once the cache records the merge or close the edge is satisfied like a finished `after=#id`. A node is drawn when its kind is in the scope and it is in the graph: it declares one of these edges or another node waits on it. Roots are drawn nodes that wait on no drawn node, in document order, and each node nests under the first drawn node it waits on.

The connected-chain rule: a hidden node does not break a chain. When a drawn node waits on a hidden node that, directly or through more hidden nodes, waits on a drawn node, the drawn node nests under that drawn node as if the edge were direct. With `scope=pr`, a pull request that waits on a task that waits on another pull request nests under the other pull request.

A line is `- [#id] summary` (or the pull request or issue link), then ` — ` and the details separated by `; ` when there are any: a subject's live-ask count, each direct edge whose target is not drawn (`after #t`, `blocked by #g`, `until <condition>`), then `↑ also after <ids>` for every drawn node it waits on other than its parent. A node is printed once. A root with no details is ready now. Nodes in a cycle that no root reaches are printed as extra roots marked `↻ cycle`. The tree has no row limit. The body opens with ``Scope: `pr`, `issue`.``, says `Nothing in this scope.` when no node is drawn, and ends with the same `agent-doc queue tree` pointer. An unknown value, or a bare `scope` with no value, is reported on the body's first line (``Unknown `scope=` value `x`: expected `pr`, `issue`, `task`, `gate` or `subject`.``) and is not silently dropped. The known values still apply, and when none is known the body is that report and the pointer. The scoped section is regenerated wherever the frontier is (preflight and the admission reconcile), from the same document text, so a second render of an unchanged document is identical and no model turn is needed. The rendered tree is never read back as input (`#managedlistnodrift`).

`after=` names `#id`s, pull request URLs and issue URLs, in any mix (`after=#bridge,https://github.com/o/r/pull/9`). The `owner/repo#N` short form, which does not say pull request or issue, and any other URL there are reported as a malformed condition (`until_condition_invalid`) and never read as an id. Write a pull request's merge order as `after=<pull URL>` on the later row.
This order governs newly generated scaffolds and missing-component insertion
when a command already has to repair structure. It never silently reorders an
established, structurally valid document merely because that document uses the
previous order; existing headings, markers, and component blocks remain where
the operator put them. To maximize visible content in a tmux view pane, each generated
level-two heading shares its line with its component opening tag (for example,
`## Run <!-- agent:run priority subagents clear -->`); the runnable-work heading
is `## Run`, not `## Queue`. That `agent:run` marker does not carry `go`,
`start`, `pause`, or `stop`, and the scaffold does not write `queue:`. A queue
with no control already runs in go-mode (`#queuegodefault`). Existing document
headings and markers are not rewritten. The `transfer`/`extract` target scaffold follows the same layout and
order, and reuses a heading the source wrote on a component's opener line
(`#extractlayout`, `specs/07-focused-extract.md`). The scaffold's `agent:status` body is the one-line queue marker legend
(`Queue markers: 📥 pending · … ([legend](…#queue-markers))`), which every
later status write keeps as its last paragraph, exactly once; see
`#queuemarkerlegend` in `07-orchestration-commands.md`. Opt out with
`queue-legend=off` on the status marker.

**Artifact session.** An artifact session is that same template control session aimed at one or more plans or specs. It is not a new element, not a new format name, and not a wrapper around the artifact. `agent-doc init <SESSION.md> --artifact <ARTIFACT.md>` writes the session and each artifact; repeat `--artifact` for more than one file. The session keeps `agent_doc_format: template`, `<!-- agent:run -->`, and `<!-- agent:exchange -->`. Its queue is one `- [ ]` row per artifact path and no other work. After init, `agent-doc artifact bind <SESSION.md> <ARTIFACT.md>` appends a row, and `agent-doc artifact unbind <SESSION.md> <ARTIFACT.md>` removes that row and the nested lines under it. Bind leaves other queue rows in place. The artifact is ordinary markdown with no `agent:*` marker, no `agent_doc_format`, and no `## Draft`. An existing ordinary markdown artifact is left unchanged. Init refuses an artifact that is already an agent-doc session. The worker edits the whole artifact. The binary keeps writing inside the session elements. A patch that names no component still lands in `agent:exchange`. There is no `agent:artifact` element. Closeout commits the control file. An artifact is not committed merely because the turn ended.

**Managed List completion intent (`#managedlistcompletionintent`).** Every
unfinished row in `agent:run`, `agent:todo`, `agent:backlog`,
`agent:review`, or `agent:icebox` represents a durable objective whose
eventual goal is completion, not indefinite tracking. When queue order,
activation, or an explicit directive selects an item, the agent workflow must
proactively perform every authorized agent-actionable step available in that
cycle. If the item cannot complete, the response must communicate current
evidence, the exact missing condition, the actor or system that must satisfy it,
and the next action, while preserving or reclassifying the unfinished item.
Claimed, dispatched, reported, status-only, and gated states are intermediate,
not completion. When the unfinished work is a prompt the worker cannot
complete, the blocker is an open `agent:review` item in the `#promptpressure`
structure, not a paragraph in `agent:exchange`. This intent does not activate
parked icebox work, reorder a queue, expand authorization, or bypass an
operator gate.

**Operator-todo advisory.** When a closeout opens a human gate in
`agent:review` (`--review-add`, `--backlog-add-gated`, or `--backlog-gate`) and
the resulting `agent:todo` does not reference that id as `#id`, the write prints
a non-blocking `[todo] advisory (#operatortodo)` line naming the ids and the
`--todo-add` command, and logs `operator_todo_advisory` to `ops.log`. The check
is id-based; a gate blocked on CI or an external party rather than the operator
simply needs no todo.

After the response and same-cycle todo mutations converge, closeout also checks
the captured response for conservative, deterministic operator asks (GH #314,
GH #318):

- an explicit post/publish decision request (`say \`post\``, `needs your ok`,
  `should I publish`, ...), one ask per line;
- an unpublished/not-posted draft whose paragraph cites a concrete Markdown
  path;
- each top-level item of a list introduced by a bolded residual-work label
  ending in a colon: `Still stale`, `Also stale`, `Not done`, `Still open`,
  `Open`, or `Remaining`, optionally qualified (`**Also stale, not drafted:**`,
  `**Open questions:**`). A label with inline text and no list is one ask; an
  empty report (`**Remaining:** none.`) is none.

Signals match on word boundaries (`reply posted` is not `reply post`), and
Markdown headings and fenced code never count. Asks are counted, not
reduced to a boolean: an ask is recorded when at least half of its content
words appear in one of this closeout's `--todo-add` texts or in an open
`agent:todo` item, and a `--todo-add` that matches no ask is taken to record
one ask in other words. When more asks remain unrecorded than such unmatched
adds, the write prints the same non-blocking advisory class — the ask and
add counts, then each unrecorded ask quoted with its signal and the exact
matched text — and logs `operator_todo_response_advisory ... signal=<first
signal> asks=<n> todo_adds=<n> unrecorded=<n> matched=[...] items=[...]`.
Four asks and two unrelated adds still advise; an ask already open in
`agent:todo` does not re-fire. Neither advisory writes a todo by itself or
fails closeout.

**Blocking operator request todo (`#packettodo`).** A blocking
`[#subagent-operator-request-<unique-id>]` packet in a closeout response is a pending
operator decision, so the binary records it instead of advising. The packet is
parsed structurally: a request-specific marker line (outside fenced code, not
blockquoted, at most three leading spaces) followed without a blank line by
canonical list fields `- *kind:* question|permission`, `- *blocking:* true`,
and a concrete `- *request:*` whose value is nested beneath it. The
`queue_item`, `request`, and `context` values nest beneath their key bullet,
the `context` value says what each choice's terms refer to and renders in the
queue row (`#choicecontextinrow`, [§7](07-orchestration-commands.md)),
an optional `- *recommendation:*` row names one offered choice
(`#recommendationinrow`, [§7](07-orchestration-commands.md)),
and a line nested beneath a field belongs to that field, never to the packet's
fields ([§7](07-orchestration-commands.md)). A `- ` bullet at the same indent as
an empty `*context:*` belongs to that context, the way a `- ` bullet at the same
indent as an empty `*choices:*` is a choice, so the packet still renders a
`**Context:**` row (`#flatcontextbullets`, [§7](07-orchestration-commands.md)).
Historical values on the key
line, plain fields, and emphasized or bold key variants remain readable; the
protocol's `<...>` placeholders never count. Marker ids use the reserved
`subagent-operator-request-` prefix plus a request-specific alphanumeric/hyphen
suffix and MUST be unique among packets in one closeout; duplicate ids fail the
write before response capture. The fixed `[#subagent-operator-request]` spelling
remains read-compatible for historical packets but is not emitted. When the closeout supplies no
`--todo-add` and its response carries no `patch:todo`, the write appends one
derived `--todo-add` per packet to the same tracked-work transaction:
`Answer the blocking subagent question|permission request [for #<id>] in
agent:exchange: <first sentence of request> (choices: <labels>)`. `<id>` is the
one id this closeout gated (`--backlog-gate`, `--review-add`, a gated add), else
the one document tracked-work id the response cites; with several or none the
text cites nothing and `--todo-add` mints a surrogate (`#todoidlayer`). The text
is deterministic and the derived item is part of the replayable mutation plan,
so a retry, a resume, or a replayed packet folds into the existing open todo
instead of duplicating it. The write prints `[todo] blocking operator request
packet (#packettodo)` and logs `blocking_operator_request_todo_derived`; a
packet skipped because the closeout recorded its own todo logs
`blocking_operator_request_todo_skipped`. Non-blocking, fenced, and quoted
packets record nothing. Todo mutations run after the envelope's adds, ungates,
and gates, so a todo layered on an item this closeout gated names
`(source: agent:review [#<id>])`.

The current packet protocol also carries `<origin-queue-item>` verbatim,
nested beneath `- *queue_item:*` (historically on the key line). Its derived todo owns
`[#<packet-id>]`; an explicit todo suppresses
derivation only when it owns that same id. While the todo is open, the matching
live queue rows in every `agent:run` / `agent:loop` block carry identity-neutral
`🙋` immediately beside any worker
lifecycle marker (`🙋🚧` while running), while `[#<packet-id>]` is appended to
each row beside the secondary request instead of preceding the primary work.
The rows are not drainable while `🙋` is present. This automatic decision
annotation is limited to the reserved `subagent-operator-request-` id namespace;
an ordinary tracked-work id is never inferred to be a decision merely because
it recurs. The operator may answer locally
by extending the suffix to `[#<packet-id>]: <answer>`; the next closeout checks
off the same-id todo and removes `🙋` from every occurrence in the same
transaction while preserving the request id as decision provenance. Explicit
todo completion, including an operator check made directly in Markdown and
observed by preflight, has the same all-block unblocking projection. Each
released row resumes its ordinary lifecycle independently: pending work becomes
drainable again, while an existing worker lifecycle remains visible. This
request-linked rule supersedes the older
tracked-id/surrogate layering described above for newly emitted packets.

**Turn-end consolidated report (`#consolidatedreport`).** A turn that prints a subagent report still prints the consolidated report when the turn ends. Both belong in `agent:exchange`, and the subagent report stays. A subagent report is a blocking `[#subagent-operator-request-<unique-id>]` packet or a binary-attested subagent completion cell (`#subagentcompletionfeedback`). The consolidated report is coordinator prose before the first of those reports, a real `### Re:` heading other than the synthetic `### Re: Response` heading and other than a completion heading, or a `queue_worker_binding:` line. Detail that only follows a report opening the response is the worker handback, not the consolidated report. Closeout refuses that response before capture ([§7](07-closeout-commands.md)). A response that contains both is written in full. A response with no subagent report is unchanged.

**Todo-done advisory.** When a closeout resolves tracked work (`--done`,
`--review-resolve`) and an OPEN `agent:todo` item still cites it (an item that
owns the id was already checked off by the `#todoids` closeout check; a todo
this closeout's `--todo-add` created is a fresh follow-up and is not named), the
write prints a non-blocking `[todo] advisory (#tododone)` line
naming the ids and the exact `--todo-done <selector>` command, and logs
`operator_todo_done_advisory` to `ops.log`. Like the gate advisory it is
id-based, never writes, and never fails the closeout.

**Exchange prompt defaults.** `<!-- agent:exchange preset="#review" -->` applies
the named frontmatter prompt preset to each new exchange prompt, including the
prompt admitted at preflight and prompts surfaced as realtime steering. A bare
`subagents` attribute (alias `fan-out`) delegates each new exchange prompt to a
background subagent while the parent retains ownership of the response cycle,
reviews the worker result, and performs closeout. Unlike queue dispatch,
exchange dispatch has no claim/release lifecycle and no concurrency-valued
form: `subagents=N` / `fan-out=N` on `agent:exchange` is invalid. Mid-turn and
closeout steering guidance MUST preserve that source distinction: it MUST NOT
render a queue claim or release instruction for an exchange prompt.

Tracked backlog/review items may carry a machine-readable symptom de-duplication marker in their text: `[symptom-key invariant=<id> document=<doc-id> component=<component> content_hash=<hash>]`. `--backlog-add` (legacy `--pending-add`) and `--review-add` use this key to attach a repeated symptom as an indented `evidence:` continuation on the existing open/gated backlog or review item instead of inserting another tracked item. The key fields are field-safe tokens and intentionally match the binary outcome vocabulary: invariant id, document id, component, and content hash.

Tracked-work extraction is Markdown-structural. Checklist-shaped text inside fenced or indented code, inline code, HTML comments, or raw HTML blocks is literal evidence and never a live backlog/review/icebox item, even when the literal block is indented beneath a real item. The parser uses Markdown AST byte ranges for this classification; line-pattern matching must not independently promote literal examples into tracked work.

**Shadow-backlog guard (orphaned open items).** Preflight (`enforce_no_shadow_open_backlog`) refuses, and `session-check` interrupts on (`shadow_backlog_guard`), an open id-bearing checklist row (`- [ ] [#id] …` / `- [/] [#id] …`) that sits outside every live component and whose id is not open in `agent:backlog`: the "open backlog item(s) exist only outside live agent:backlog" refusal. The scan (`detect_shadow_open_items`) targets stray prose — HTML comments and non-component sections. Code exclusion is decided by the row head (list marker, checkbox, and leading `[#id]` token), not the whole line: a row is skipped when a fenced or indented code block covers it, or when a backtick span covers its marker or its `[#id]`; an inline code span later in the row text (`` - [ ] [#id] Fix `foo` ``) does not hide a drifted row. An id quoted inside backticks in prose (`` `[#id]` ``) or a whole row shown inside a code span is a citation, never a tracked row, and stays unflagged. It skips every live component that legitimately holds `[#id]` rows: `agent:backlog`, `agent:review`, `agent:icebox`, `agent:exchange`, `agent:run` (id heads such as `[#id]: note` / `do [#id]`), and `agent:todo` (the operator checklist, whose leading `[#id]` is the todo item's own id). A row outside those components whose id is open in `agent:backlog` is only a duplicate warning; a genuinely orphaned open row is still refused.

### §2.5 Queue Component

**Macro attribute aliases (`#presetattralias`).** `macro=` is the canonical prompt-component attribute; `preset=` and `presets=` are permanent aliases of it on every opening marker that accepts it, including `agent:queue`, `agent:run`, `agent:loop`, and `agent:exchange`. What follows says `preset=` / `presets=` for the original pair; every rule applies to all three spellings: two or more nonempty spellings with one shared value are that value, and any disagreement fails closed. It uses the same value grammar, the same resolution, and the same errors; it is not an unknown-attribute typo and it is not a second preset list. Every preset consumer, including subagent authorization, queue selection, continuation, and realtime steering, reads that one effective value. When both spellings carry the same nonempty value, they are that one preset. When both spellings carry different nonempty values, resolution fails closed: neither value is applied, preflight reports the disagreement, and queue subagent authorization is `conflicting_preset_attrs` (no preset body from either spelling). An empty spelling is not a value (the parser omits `preset=""` / `presets=""`), so the other spelling still resolves, and an empty spelling alone has the same no-default meaning as `preset=""`. Binary marker rewrites preserve the operator's spelling.

One or more `agent:run` components hold batches of prompts consumed sequentially. The default template scaffolds one unkeyed `<!-- agent:run priority subagents clear -->` queue between `exchange` and `backlog`; it stable-sorts id-backed work by source priority, dispatches eligible heads to background subagents, and explicitly declares fresh-context clearing. The marker omits `go` (and `start`, `pause`, and `stop`) and the scaffold writes no `queue:` field, because a queue with no control already runs in go-mode (`#queuegodefault`). The unkeyed shape remains the implicit `default` queue. Existing explicitly authored queue markers retain their attributes and behavior; this default applies when Agent Doc creates a new scaffold.

**No template patch writes queue rows (`#staleretainedwrite`).** `agent:queue`, `agent:run`, and `agent:loop` all parse as the internal `queue` component, and their rows are owned by agent-doc's queue commands (claims, strikes, reported markers, CRDT node ops). A response carrying `<!-- patch:queue -->`, `<!-- patch:run -->`, or `<!-- patch:loop -->` is refused at patch parsing with a message that names the component and the supported paths (`agent-doc queue` commands, or an operator edit in the editor); the block is never silently dropped or routed into the exchange. Quoted markers inside a code fence are examples and stay ignored.

**Syntax:** hybrid list items and fenced prompts.

| Form | Example | Description |
|------|---------|-------------|
| Single-line | `- ### do #fix1` | Bare `- ` prefix at column 0 followed by a binary-owned `### ` navigation heading. Any top-level list item missing the heading self-heals on queue maintenance/sync. The heading is always the first item content, before lifecycle emoji, routing tags, or strike markup (`- ### 🚧 #subagents do …`, `- ### ~~done …~~`); it is presentation state and is excluded from prompt/work identity. A single stray leading backtick (`` `- text ``, a common code-span mistype) is normalized to the same canonical headed form instead of being silently skipped as inert text (`#queue-line-leading-backtick-drop`). |
| Bare paragraph | Column-zero prose at an item boundary, optionally followed by more prose or a blockquote | Distinct free-text prompt (`#queuefreetextsplit`). Rewrites normalize a one-line head to a single-line list row (`- ### …`) and a multi-line paragraph to a fenced multiline prompt; a one-line `---` fence would render as a thematic break plus a setext heading (`#dupwrite2`) |
| Multi-line (tilde) | `~~~prompt`...`~~~` | Fenced with `~~~prompt` opener |
| Multi-line (dash) | `---`...`---` | Fenced with bare `---` |
| Recovered evidence task | Explicit request before or after a balanced Markdown code fence | One exact-span multiline prompt; list-looking evidence inside the fence is never a separate prompt |
| Start fence | `--- start [at <datetime>]` | Activation signal (consumed on use) |
| Stop fence | `--- stop` | Breakpoint (consumed when reached) |

**Queue item boundaries (`#queuecruft`, `#queuefreetextsplit`).** A free-text list item owns non-list continuation lines directly beneath it and ends at the next blank line, list marker, column-zero prose paragraph, or queue-native line. Every nested list marker starts a distinct tree entry. CommonMark's unindented lazy continuation is intentionally not used: in an operational queue, column-zero prose starts a distinct bare free-text head. Consecutive prose lines and an immediately following blockquote belong to that bare head. A component marker, fence opener (```` ``` ````, `~~~`, `---`), thematic separator (`---`, `***`, `___`), `preset`/`dispatch`, `/command`, ATX heading, or id-bearing directive (`do [#id]`, `re [#id]`, a leading `[#id]`) ends the current item. The item's span in `document_queue::parse_spans` and its node in `markdown_ast` (`item_nodes`) both cover every owned line, so they agree on where an item ends. As a result:

Terminal diagnostic trees are the narrow exception (`#queueterminalwrap`). Once an indented continuation line begins with a terminal tree glyph (`└`, `├`, `│`, or a rounded-box equivalent), subsequent hard-wrapped prompt-content lines remain attached to that list item even when a terminal copy dropped their indentation. A blank line or queue-native boundary still ends the item. This prevents pasted hook/error evidence from manufacturing executable queue rows while preserving ordinary column-zero prose as a distinct head.

- List-item continuation lines are kept verbatim. A bare paragraph normalizes to the canonical `---` multiline prompt surface when rendered or mutated.
- Free-text admission promotes the whole item. The backlog text is the item's lines joined with single spaces, and the queue replacement (`do [#id]`) drops every line of the item. No continuation line is left behind as `Freeform` residue.
- Node-keyed remove, strike, and reorder, the backlog→queue mirror (`sync`/`append`/`prepend`), and every other entry-level reorder move or drop the item as a unit. None of them can detach a continuation line from its item.

**Nested prompt trees (\`#nestedsubprompts\`, \`#queuenest\`).** In a runnable list (\`agent:run\` and its \`agent:queue\` / \`agent:loop\` spellings), ordinary groups dispatch their leaves. An explicit tracked do row with only unordered prose children is one executable entry. Its children accompany the tracked task in the submitted prompt and close with it. An independent child command, ordered dependency, or existing attempt keeps the ordinary group shape.

\`\`\`markdown
- Sync PR and Jira state into this document.
  - Start with GitHub, read-only.
  - Never print the Jira token.
\`\`\`

has two executable leaves. Each submitted leaf receives the parent text as lineage and the complete prompt tree as context. The rules:

- **Response roots remain context.** Both canonical forms, `**Response [#r-…]**` with a nested summary and `**Response [#r-…]:** Summary`, make the owning row a context parent even when it has no executable descendants. The existing blocker-response exception allows the blocked attempt to resume. If a retained closeout puts a response under a newly typed sibling, restore its original struck owner only when the editor cut still shows that response ID under the original owner followed by the independent sibling in the same queue tree. A response ID elsewhere in the queue does not prove ownership, and a tree removed from the editor cut stays removed.
- **Response trees stand on their own (`#selfcontainedresponse`).** The operator keeps queue rows after `agent:exchange` is compacted, so a response tree must say what was done and where it is without the exchange. The rules:
  - `**Summary:**` carries the direct answer to the row (the hand-back Summary's lead, or the response's lead), never only a pointer.
  - `**Work:**` carries the work's own references when the Summary does not already show them: pull request, merge request, issue, commit, compare and release links (a comment link is cut to its pull request; CI runs and other evidence links are not listed), the branch, the worktree when there is no link, and the SHAs the text names as commits: a naming word before one (`head`, `merge`, `commit`, `sha`, `base`, rendered as that label and listed head first), a list right after such a word (`Commits: `a`, `b``), or a SHA that leads a list item (`- `a1b2c3d` fix: …`). Other hex runs are evidence and are not listed (a `tree` SHA, a sibling repository's pin, a superseded value, ids such as `[#r-…]`). A hand-back's references are read from its whole Summary, What changed and Verification; a coordinator response's from the whole response. Each kind is capped (four links, two branches, four commits) and the rest counted (`(+N more)`). It is one line, just above `**Details:**` (or above `**State:**` when there is no Details row), and reserved response-structure syntax like Details (`agent_doc_markdown_ast::overlay`), never queue work.
  - `**Details:**` (the pointer to the hand-back sections left in `agent:exchange`) is optional extra, never the only content of a tree: with the exchange gone, Summary and Work still answer the row.
  - Trees written before Work rows are healed by `queue sync` and preflight queue maintenance (`response_tree_sync::name_handback_work`): a tree whose Details row names `<owner>`'s hand-back gets a Work row once that hand-back is still in the document (its completion cell or retired hand-back record), the tree's id proves the link (the record's id, or the id recomputed from the hand-back and the row's scope), and the hand-back names a reference the tree does not show. A slim pass that removes copied sections writes the Work row with the Details row. A second pass changes nothing; a tree whose hand-back is gone stays as it is.
  - A struck question with no answer (`#strucknoresponse`): when a completion cell or hand-back answers it, the row shows that answer like any other response. When none exists, the gap tree stays (no `**State:**`, so it neither answers the question nor closes its gate) and its Summary names what is missing: no response, worker hand-back or completion cell in the document answers the question, so there is no pull request, commit or result to show. Passes that recognize a generated gap tree accept the earlier wording too (`struck_prompt_response::is_question_gap_summary`).

- **Segmentation and execution.** A list marker always starts a separate entry and overlay mutation node, at any indentation. Only non-list continuation lines may belong to the preceding free-text item under \`#queuecruft\`. A row is a context parent when a deeper row appears before the tree returns to its depth; context parents are excluded from inline drain, subagent dispatch, claims, answer-driven strike projection, and lifecycle selection. This is positional and applies equally to free-text, tracked, operator-request, live, and struck parents. A blocker or lifecycle glyph on a parent never blocks or selects a descendant leaf.
- **Leaf identity and submission.** A nested leaf's work identity is its nest vector (\`root: …: leaf\`, \`#nestlistlineage\`), so equal leaf text under different parents is different work. \`queue claim|start|release|brief --item\` may use that vector; an unambiguous short leaf still resolves. \`#nestsubmit\` sends the vector and the whole prompt tree. Parent preset tokens and operator authorization remain effective context for the leaf, while sibling branches are context rather than authorization for unrelated work. For the submitted work text, bare tracked references on that path expand to their authored text, including a tracked leaf. The original queue address remains the response echo and claim key. An unordered, plain yes/no leaf directly beneath a written question keeps its authored text and its question in the queue; automatic backlog admission does not turn either row into a separate task. The harness-facing work string is that joined vector (`#promptvector`): `queue brief` prints it as `Queue item (full prompt vector)`, and mid-turn steering prints it as the `prompt` line beside `row`. Every harness acts on that text directly. It does not reduce the work to the leaf or rebuild the parents from the prompt tree, which stays context. `authorization.item` and the operator-request `queue_item` stay the claim key the brief resolved.
- **Reference rows as reply containers (\`#queuelineageparent\`).** A \`re [#id]\` / \`re #id\` row (with or without its \`### \` navigation heading, for example \`- ### re [#decisionidstamp] response\`) is never executable, but it is a tree node with its own depth. Rows nested beneath it take it as their parent: their nest vector, claim key, and submitted lineage start with the reference text (\`re [#decisionidstamp] response: <reply>\`), and the \`#nestsubmit\` prompt tree shows it. It ends the preceding sibling's subtree, so that sibling never becomes a context parent of, or lineage for, the replies. A childless reference row nested under a prompt is an annotation like a list comment: its parent stays a runnable leaf, and inside an ordered list it is not a step.
- **List comments close sibling subtrees (\`#commentsiblingclose\`).** A list comment is an annotation only when it is deeper than the row being tested: a queue item whose only children are ordinary comments is not claimable and does not take the pending outbox marker (`📥`). The reserved `%% parked %%` child is a hold: that parent stays unclaimable, and claim projection may still show `📥` so a stale running glyph clears. A real child below a comment still makes that parent a group. A comment at the row's depth or shallower ends the row's subtree exactly as a reference row does, and rows nested under that comment belong to the comment. They are never descendants of the preceding sibling, which stays a runnable leaf.
- **Operator answers (\`#queueoperatoranswer\`, \`#subpromptanswer\`).** A live free-text leaf beneath a parent that carries a reserved operator-request id answers that request; the operator need not append the answer to the parent line. Answer discovery and \`🙋\` projection scan every identified queue block. The request todo closes and the answer leaf follows its own lifecycle. The parent is context-only, so its \`🙋\`, \`☑️\`, or other blocker never wedges the answer leaf or another descendant. Empty, struck, context-parent, and tracked-directive rows do not newly answer a request. A child line typed under an operator gate (a row that waits on the operator inline: `[operator-verify]` with no verdict, resting as `🙋`, such as `🙋 [#q-…] follow-up: operator: … [operator-verify] [#q-ce77e58c72c4]`) answers that gate (`#replyasbacklog`). It is an operator-reply slot like an answer under a request: free-text admission never coins a backlog id from its words and never replaces it with `do [#id]`. It stays the operator's row under the gate, keeps its own occurrence `[#q-…]`, and its work is the gate's nest vector (`… [#q-ce77e58c72c4]: approved`), the child-row form of the inline verdict `[#q-ce77e58c72c4]: approved` (as `do [#jbfrontendswap]: approved` is for an authored id). Preflight queue maintenance folds an answer an earlier admission already coined back onto its gate (`coined_answer_fold`) only when the pair is provably that admission's output: the row is exactly `do [#X]` (at most a `📥` projection) with no rows of its own, in the reply slot directly under a row carrying a generated `[#q-…]`; backlog item `X` is open, single-line, and its id is the id admission derives from its text; and `#X` appears nowhere else in the document. The fold writes the item's text back to the row and removes the item; operator text is never deleted. A coined id that has since been dispatched, struck, annotated, or cited elsewhere is left for an explicit repair.
- **Lifecycle and completion.** Lifecycle projection targets executable leaves. A struck leaf is terminal document authority: runtime projection preserves it even when claim, receipt, completion-cell, or descendant evidence disagrees, and only an operator document edit that removes the strike reopens it. A `☑️` leaf is binary-owned output (`#managedlistnodrift`): a target a durable record backs (claim, receipt, completion evidence) repaints it when it says something the row does not already show, and with no record behind it the marker is kept, because retiring it would make finished work dispatchable; `agent_doc_queue_io::queue_marker_audit` names each such unbacked row for `repair-managed-state` and `session-check`. Inside a Waiting-on-you item the `☑️` is also the item's reconciliation evidence and stays. The waiting-item roll-up token is projection in every identity and steering parser, including `agent_doc_document::queue_projection::strip_priority_markers`, so a head whose only change is its token (or its `Next:` row) is neither a new free-text head nor operator steering, and the `🙋` state renders once: the head's operator-action gate shows it and the token keeps only the counts. A context parent owns no lifecycle state. `set_prompt_runtime_projections` lazily derives it from the current tree: it removes stale parent lifecycle/owner/report projections, strikes the parent when every descendant leaf is struck and the parent has no open work of its own (`#answeredquestionparent`, [§7](07-orchestration-commands.md)), and reopens the parent as plain context when any live or reported leaf exists (including a newly added child). This parent correction never changes a leaf. A full-tree response echo may answer several leaves, but the reactive strike projection skips their parent.
- **Terminal closeout (`#nestedinboxcloseout`).** A nested `📥` leaf is ready executable work and is therefore invalid in a `no_drainable_work` closeout. It must force `queue_continuation_required`, making the current response boundary non-terminal. Overall terminal closeout is valid only after the leaf is completed or reclassified to a non-ready state; closeout must never leave a ready nested `📥` behind for an operator-started later turn.
- **Actionable context settlement (`#queueactionablecontext`).** Each executable descendant is completed independently: the agent validates that leaf's requested requirements before allowing its closeout to strike it, and defers the leaf when that proof is missing. Parent state is a lazy projection, not a second completion record: every executable descendant struck closes every structural ancestor that has no open work of its own (`#answeredquestionparent`: an answered question does not finish the row it was asked under, and a row it keeps open holds its ancestors open); adding or retaining any non-struck leaf reopens those ancestors as plain context. A resolved operator decision clears `🙋` while retaining its `[#request-id]` as decision provenance. If a context row carries unresolved lifecycle evidence or an open operator-action id after its old leaves end, preflight removes that projection and appends one concrete executable child describing the next completion action, with the unresolved evidence preserved on that child. Deepest parents settle first, so one actionable descendant prevents duplicate ancestor follow-ups.
- **One follow-up row per attempt (`#followupchain`).** The child that actionable context settlement synthesizes (`Reconcile the reported work, then complete the parent item.` and the other binary follow-up sentences) is that attempt's one follow-up row, re-used for as long as the evidence stays open. A response child makes a row inert structure, and the reported-row projection (`#reportedrowresponse`) gives a `☑️` follow-up its own response, so settlement must not read the follow-up as a new inert parent: a row that already is the sentence settlement would mint keeps its marker, blockers and owner, and no nested copy is created. That row still counts as the live end of its lineage, so its ancestors stay open. Before this rule each maintenance cycle minted a nested copy under the last one and moved the marker down onto it: `tasks/agent-doc/agent-doc-bugs.md` (2026-12-19) grew `⟦effect:1⟧` through `⟦effect:5⟧` copies under one reported row, each answered with `The worker reported. No hand-back is recorded in this document.` Settlement heals such a chain first: the outermost copy survives with its id, effect stamp and response, and takes the attempt projection of the deepest copy that carries one. The nested copies and the response trees the binary wrote under them are removed; any other row inside a nested copy, such as an operator note or answer, is kept and moved under the survivor. A copy holding two nested copies is not a chain and is left alone.
- **The reconcile child follows its item (`#reconcilerowverify`).** `Reconcile the reported work, then complete the parent item.` stands for the reported attempt of the item above it and is never work of its own. While the item holds a reported claim or an open report receipt, the item counts as live, so its claim is not judged closed, and the child is held with it: no work pool, dispatch, or inline drain offers the child, because the merge belongs to the coordinator. The turn-end gate judges it by the item's lineage (`#stopquiescentrows` (h)). `queue consume --ack-text` closes the item and the child together, whichever of the two it names, under the item's own integration proof; before, the item refused because the child was open under it, and the child could be struck without that proof. Any strike of the item also strikes the child, and settlement strikes a child it finds open under a struck item, unless a live row such as an operator's note sits under that child. Before this rule (`tasks/agent-doc/agent-doc-bugs.md`, 2026-12-26) an accepted `integrating` record on the item did not hold the child, so the turn could not end, and the pool offered the child to a second worker. A child that a worker was itself claimed for (`🟡`, `🚧`, or a lost form) follows its own claim.
- **Steering and compatibility.** Editing a claimed leaf steers that leaf's owner. Adding another independent nested row creates a new leaf or context parent. Prose attached to an explicit tracked do row stays with that row's claim. \`nested_claim_steer\` may still expand an older already-folded in-memory entry, and the explicit tracked-do prose exception keeps the same span in canonical parsing and markdown mutation.
- **Outward authorization and release includes.** A live leaf that says \`push\` or \`publish\` is operator authorization for that action (\`#nestedoutwardauth\`); a trailing \`⟦effect:N⟧\` is ignored, and struck or negated leaves are inert. An \`Include #subagent:…\` leaf stays open while its named worker row is live; unrelated include leaves may complete independently.
- **Promotion.** Free-text admission replaces or promotes the selected leaf in its authored tree slot. A minted \`do [#id]\` keeps the leaf's indentation and list marker; it is never duplicated at column zero. Tracked checklist components retain their own nested-checklist ownership rules.
- **Structural replacement invariant (`#queue-tree-structure-invariant`).** Queue maintenance that changes identity, pin spelling, completion/runtime state, route payload, or a retained live addition mutates that exact row in place. It preserves the row's parent, sibling position, indentation, and exact ordered-list marker. The semantic three-way merge follows the same rule: when an agent projection replaces an existing operator row, reconstruction uses that operator row's list prefix and tree slot rather than emitting a canonical column-zero bullet (`#queue-tree-slot-merge`). Only an explicit operator add/remove or the documented priority/dependency reorder may change the prompt-tree shape; backlog-id replacement, queue synchronization, and lifecycle projection merge never hoist or duplicate a task.
- **Ordered steps (`#orderedsteps`).** A numbered list under a row (`1.`, `2.`, … or `1)`, `2)`, …, any digits) is a sequence of steps; numbered rows at column 0 are not. Only the first unfinished step is drainable, dispatchable or claimable. Every later step, with its whole subtree, is held: it rests `⛔ ⟦blocked by step-N⟧` naming the step it waits on, `queue tree` shows it `blocked` with `(waits on step N)`, the subagent pool never offers it, inline drain skips it even while step N is claimed, and `queue claim` refuses it (`waits on step N … (#orderedsteps)`); a shared leaf claim binds the parent whose copy is not held. Steps never run in parallel. A step is finished when it is struck and no live agent row remains under it, or when it is an authored group label with no attempt of its own and no live executable row under it; a claimed, running or reported step is not finished. Rows under a step that wait on the operator (`[operator-verify]`, `🙋`) do not hold the sequence. Two tracked steps (`1. do [#a]`, `2. do [#b]`) keep the compiled `after=` edge as their order. Unordered siblings beside the numbered rows are not part of the sequence. Steps inherit the parent rows' lineage, context and presets exactly as bulleted children do. A step's own subtree nests under the step at its content column (the step's indent plus its marker width, for example 7 spaces under `    1. `): follow-up rows from its hand-back, its `**Response [#r-…]**` tree, and the self-repair re-nest all use that column, and every writer keeps the exact number (`1.` is never rewritten to `-`). Lifecycle glyphs, claim labels, strikes and the `🗑️` / `🔒` tree indicators sit after the number (`1. 🟡 [#subagent:x#1] #rebase`, `1. ~~🗑️ #rebase~~`). Self-repair closes a half-closed strike (`~~X~` → `~~X~~`) and moves a struck step's response that an older writer left under a later live step back under the one struck step with no response of its own; with no such step, or more than one, the tree stays.
- **Edge operators (`#pipeprompt`, `#foldprompt`).** Every parent→child edge in a runnable list carries an operator given by the parent row's suffix (`EdgeOp` in `agent-doc-element-queue::pipe`). The default (no suffix) is today's tree: the parent is context, each child is its own leaf, and paths join with `: `. A row ending in ` |` pipes: its result flows into its children, and the row plus its block is ONE structured prompt whose rows join with ` | ` (`Collect … | group … | draft …`); above the statement the ordinary `: ` join still applies (`epic: Collect … | group …`). The grammar is strict: a row's children belong to the statement only when that row ends in ` |` (or ` |+` / ` >`, which cover their whole subtree); a row inside a statement that has children and no operator leaves the whole statement unfolded, so the rows keep the leaf-only shape. A row ending in ` |+` deep-pipes: every descendant edge pipes too, so the whole subtree flattens in document order into one pipeline (`collect | group | draft | under 200 words`) and descendants need no ` |`. A row ending in ` >` folds: the row and its whole nested list are one task and the list is its context. Inside any of these blocks, numbered rows stay in the one task: they keep their numbers verbatim (under ` >` the submission adds `Numbered rows in it are steps to do in order, within this one task (a procedure).`; under a pipe they are the chain order), and they never become `#orderedsteps` steps or carry a `⛔ ⟦blocked by step-N⟧` hold (the block is one queue entry, so the step scheduler never sees them). Numbered children of a row with no operator stay ordered steps. How children combine is decided only by `pipe::statement_pipelines` (operator decision 2026-11-24): under ` |`, an ordered child list (`1.`, `N)`) chains in numbered order, each step taking the previous step's result, while an unordered list (`- `) fans out, each child taking the parent's result independently (one pipeline per branch, all inside the one task, framed as "apply each of these to the parent's result"); ` |+` chains its whole subtree in document order whatever the list type; a ` >` stage keeps its list as its own context; with no operator, `- ` children stay separate leaves and `1.` children stay `#orderedsteps`. Under ` |>` ordered children are sequential hand-offs and unordered children parallel workers (see the hand-off pipe below). A ` |` / ` >` block is one queue head, the top row: the queue enumerators (`document_queue::parse_spans`, `overlay::edge_block_end`) fold its span into one entry the same way a tracked `do` folds its prose, so only that row gets a `[#q-…]`, claim, lifecycle glyph, strike (which strikes every row of the block) and response tree; the response tree follows the block and is never block text. Inner rows get no ids and are never offered, claimed or struck. Submission sends the block intact after any ancestor lineage, then `Structured prompt (`#pipeprompt`) …` and one `- ` line per pipeline (` |`) or `Folded prompt (`#foldprompt`, ` >`) …` (` >`); it never carries the context-only `#nestsubmit` prompt-tree header. Presets and commands pipe too (`- #review |` over `- #address`). A statement's preset stages are a temporal preset order (`#presetorder`, `preset_order::pipe_preset_order`, read from `pipe::statement_stage_pipelines`): `- #address |` over `- #adversarial-pr` runs like `#address then #adversarial-pr`, so a settled earlier stage (including `NO-WRITTEN-FIX`) does not close the row. The operator is the last authored token after binary suffixes (report state, `<!-- … -->`, `⟦…⟧`, generated `[#q-…]`, a strike wrapper), never inside a code span, and only in `agent:run` / `agent:queue` / `agent:loop`; a ` | ` inside a row is prose. It is stripped from work identity like a leading intent tag, so toggling it on a leaf keeps the claim. Toggling is refused while claimed: an operator added above a row that carries its own attempt does not fold the block, an inner ` |` dropped while the head carries an attempt does not unfold it (the lint names the row), and claim projection restores the claim-time operator on a claimed head an edit dropped or swapped (`queue_mirror_projection::restore_claimed_edge_markers`). Stage indicator: the worker reports the 1-based stage it starts with `queue claim --refresh --generation N --stage <n>` (the head is stage 1; the submission header says so), recorded on the exact attempt (`QueueClaim.stage`). Claim projection (`queue_mirror_projection::project_statement_stages`) paints `▶️` on that statement row and `✅` on earlier rows; the head is never painted because its lifecycle glyph already marks it running. A statement with no live claim shows no stage glyphs, and a strike drops them. The glyphs are binary bookkeeping: work identity, the submitted prompt, mid-turn steering (`retire_claimed_bookkeeping`, the `#selfsteer3` class) and `#dupwrite` stale-copy repair all strip them, and a glyph on an inner row never counts as that row's own claim. Advisory lint notices (never blocking, in any mode): `agent-doc/pipe-without-children` (` |` or ` |+`), `agent-doc/fold-without-children`, `agent-doc/pipe-stage-missing-marker`, `agent-doc/pipe-in-code-span`, `agent-doc/pipe-toggle-while-claimed`, `agent-doc/hand-off-without-stages`, `agent-doc/hand-off-inside-block`, and `agent-doc/reserved-edge-operator` for ` ||` (future fallback) and the near-miss ` |*` (did you mean ` |+`?).
- **Hand-off pipe (` |>`, `#pipeprompt` phase 2).** A row ending in ` |>` (`EdgeOp::HandOff`, joined ` |> `) is stage 1 and every row under it is a later stage; the stage boundary is a task boundary. It never folds (`EdgeOp::folds` is false): the row has one `[#q-…]` and each stage is its own queue row with its own claim, generation and response tree. While the row is open (not struck, no `✅`) it is a runnable leaf (`document_queue::entry_is_open_hand_off_head`; its stage rows are not its group children) and `ordered_step_waits` holds every row under it with a hand-off wait (`⛔ ⟦blocked by stage-1⟧`, claim refused), so drain, dispatch, pool refill, claim, `queue tree`, steering, preflight, the CRDT relay and the Stop hook all treat the stages as waiting. A ` |>` row whose `[operator-verify]` tag sits in the same leading or trailing directive run as a preset (`#address [operator-verify] |>`, not a human follow-up and not a bare `#412`) is still that runnable stage: the tag is bracket metadata and does not defer it, so a later stage is not left on `⛔ ⟦blocked by stage-1⟧` because stage 1 never starts. A human follow-up that carries the tag, and a directive that does not end in ` |>`, still wait on the operator. Later stages still wait until this stage shows `✅`. **Close transition:** every binary close path strikes the row and attaches its response as for any row; `hand_off::settle_hand_off_heads` (run in the terminal lifecycle projection of every consume path and in self-repair) then turns a struck ` |>` row that still has an open row under it into `✅ <row> |>` with its response tree kept, and strikes a `✅` row once no open row remains under it, in the same write, to a fixed point so a nested ` |>` closes the row above it. The runtime projection's container derivation keeps the same rule (a ` |>` container with a live stage is `✅`, never the open form). `✅` is binary-owned: work identity, lineage and strikes read through it, and a `✅` row keeps the leaf claim identity it ran under. Once `✅`, numbered stages follow `#orderedsteps` and bulleted stages run in parallel. **Hand-off input:** the dispatch brief of a stage (`subagent_brief`, `SubagentAuthorization::hand_off_input`) quotes the previous stage's hand-back, read from the current document by `hand_off::hand_off_input_for_item`: a bulleted or first numbered stage takes the ` |>` row's own response, a later numbered stage takes every response in the numbered stage before it; each response is the `agent:exchange` entry carrying its `[#r-…]` id (`#exchangeresponseid`), else the response tree, else the stage's completion cell or hand-back record. Stage 1's submission ends with `Hand-off pipe (`#pipeprompt`, ` |>`) …` and its stages; a stage's ends with `Hand-off stage (`#pipeprompt`, ` |>`) …` and its ` |> ` pipeline. A stage's presets are its own (`#presetorder`, `hand_off::stage_scope` in `queue_response::queue_prompt_preset_expansions_from`): the ` |>` ancestors in its nest vector are earlier stages, so `- #address |>` over `- #adversarial-pr` runs like `#address then #adversarial-pr` as two workers. A `NO-WRITTEN-FIX` stage-1 hand-back settles stage 1 only; the head shows `✅` and the review stage runs with its own preset, never as a second address run. All state lives in the document, so a restart neither reruns nor skips a stage, a lost stage retries alone, and an edit of a future stage changes its input.
- **Per-row and per-stage harness (`agent=`, `#stageagentharness`, `#agentownagent`).** Any dispatched queue row, a top-level queue row or a ` |>` hand-off stage, may end in bare `agent=<harness>`, `model=<id>` and `effort=<level>` tokens, after its work text and before the row's ` |>` operator and any binary suffix: `- #address |> #adversarial agent=codex` (inline, which self-repair expands keeping each stage's tokens on its own stage row), `- #address agent=claude model=opus |>` over `- #adversarial-pr agent=codex effort=xhigh`. A token is a stage setting only as a whole word outside a code span in the run of setting tokens that ends a segment (the row's authored end, or a ` |>` / nest-vector ` |>: ` boundary; `agent_doc_element_queue::stage_settings`); a quoted or parenthesised literal (`#x("agent=codex")`) passes through. Settings are launch policy, not work: they are stripped from work identity (`strip_intent_tags`, nest-vector claim identity), so toggling one keeps the claim, and from macro argument binding, so `#gh-fix <url> agent=codex` binds only the URL. They apply to the dispatched row that carries them (`hand_off::dispatch_settings_for_item`): on a ` |>` stage (a row ending in ` |>`, its stage 1, or a stage directly under a ` |>` row) they are stage settings (`agent_source: stage`); on any other top-level queue row they are row settings (`agent_source: row`, `#agentownagent`), so `- #review agent=codex` runs its worker on Codex exactly like a Codex stage. Later stages, nested sub-prompt rows, and rows inside a ` |` / ` |+` / ` >` block do not inherit them and are not read. The vocabulary is the frontmatter `agent:` one (`claude`/`claude-code`, `codex`, `opencode`/`open-code`, `grok`/`grok-build`). Resolution is per field (`stage_harness::resolve_launch_policy`): the stage's token, then the row's token, then the selected queue marker's `agent=` / `model=` / `effort=`, then a structured preset's `agent:` / `model:` / `effort:` (an item preset before a queue preset), then frontmatter `subagent_agent` / `subagent_model` / `subagent_effort`, else the coordinator's own harness. A `model=` / `effort=` from a broader level than the one that chose `agent` does not carry across that harness change: the stage uses the new harness's default unless the stage (or the level that set `agent`) names one. The resolved harness is `SubagentAuthorization.agent` (with `agent_source`) in `queue_subagent_dispatch[].authorization` and `queue brief`, and the brief's launch policy lists `> agent: <harness>`. It fails closed, never falling back to Claude: an unknown name or a harness whose program the launch would not find (`spawn_program::resolve_headless_program`) sets `agent_refusal`, adds a `Stage harness refused` section to the brief, and `queue claim` refuses the row before the ledger write. A claim on a stage with `agent` records that harness as the attempt's `dispatch_policy.harness` (the quota gate sees it), and a `queue claim --harness` naming another harness is refused. When the harness differs from the coordinator's own, the row runs in that harness's own agent (`#agentownagent`) and the coordinator does not spawn the worker natively; a same-harness `agent=` still spawns natively: every dispatch surface names `agent-doc queue launch` and its `agent-doc queue watch`, which runs that harness as an interactive TUI in its own detached tmux session (`--headless`: `codex exec`, `claude -p`, `grok --prompt-file`, or `opencode run`), binds the worker, and reports its report file (headless: its final message) through `queue report-complete` ([07-orchestration-commands.md](07-orchestration-commands.md) § Cross-vendor stage launch, § Own agent and launch monitor). Advisory lint: `agent-doc/stage-setting-inside-block` (a setting on a row inside a ` |` / ` |+` / ` >` block, which runs as one task on its head's harness), `agent-doc/row-setting-in-sub-prompt` (a setting on a nested sub-prompt row, which runs as part of its parent's task), and `agent-doc/agent-token-not-trailing` (an `agent=` word outside the row's trailing setting run, e.g. `#review agent=codex now`). Preflight prints these as non-blocking notices (`emit_edge_operator_notices`), so an `agent=` token that is present but not read is never silently ignored (`#agentownagent`). **A refused stage is parked, not re-offered (`#stageagentharness`).** A live row whose resolved harness is refused would be refused by every claim, so it never enters `queue_subagent_dispatch` or the subagent pool's `next_heads`, the in-session loop and inline-answer paths hold it like an admission-refused head, and the projection paints it `⛔ ⟦agent=<name> unavailable⟧` (a blocked lifecycle token, never work identity; `queue_projection::agent_unavailable_citation`). The Stop-hook transient-closeout gate treats it as quiescent (`blocked`), whether or not the `⛔` is painted yet, and never asks for its claim. The hold is derived on every read (`subagent_dispatch::stage_agent_holds_for_content`: each live row resolved through the same authorization and headless-launch probe `queue claim` uses) and never recorded, so once the refusal clears (the harness is installed, or the stage's `agent=` changes) the next CLI projection pass (preflight, `queue` sync, the blocker repaint) returns the row to `📥` with no model turn. The full refusal text stays in `queue brief`, the refused `queue claim`, and the dispatch hold's ops-log line. Any other blocker of the row (a tracked blocker, review hold, or ordered-step / hand-off wait) outranks it in the annotation (`⟦blocked by …⟧`); the harness hold shows once they clear. The editor-side relay cannot observe the CLI's `PATH`, so it keeps a painted agent hold as it is and never paints or clears one itself.
- **Inline pipe (`- #review | #address`, `#pipeprompt`).** A row is an inline pipe only when splitting its authored text on ` | ` and ` |> ` outside code spans gives two or more segments and every segment starts with a preset tag, arguments allowed (`#gh-fix <url> | #pr`, `#address (see <url>) |> #adversarial-pr`); `pipe::inline_pipe_segments` reads the shape (each segment led by a `#` tag that starts with a letter), and a preset-aware reader also requires each tag to be a known preset (`inline_pipe_segments_with`). It is the same statement as the nested form, so the two round-trip: `pipe::statement_stage_pipelines` reads an inline row (also one nested inside a statement) as its segments, so `- #review | #address` and `- #review |` over `- #address` give the same stages and both render as `#review | #address`. A ` |`-only inline row is ONE task and one queue head with nothing rewritten; `document_queue::is_pipe_statement_text` counts it, its submission ends with `Inline pipe (`#pipeprompt`) …` and its pipeline after any ancestor lineage, and its stages feed `#presetorder` (`preset_order::pipe_preset_order`, also after a nest-vector lineage prefix such as `<url>: #address | #adversarial-pr`). A trailing operator still applies to the row's children: `- #review | #address |` over children pipes the last segment into them. Each segment's leading tag is a directive (`#directiveposition`): `queue_continuation::mask_directive_scan` masks each segment of an inline row on its own. A ` |> ` between segments is a hand-off: because every stage needs its own row, claim, response and `✅`, self-repair (`inline_pipe::expand_inline_hand_offs`, `SelfRepairKind::InlineHandOff`, run in `self_repair_document_with_claims` and so in the reconcile chain and `queue sync`) rewrites an open inline hand-off row into the nested ` |>` form it stands for: `- #rebase |> #address |> #adversarial-pr` becomes `- #rebase |>` over `- #address |>` over `- #adversarial-pr`, splitting only at ` |> ` (a ` | ` inside one stage stays inline), keeping the row's `[#q-…]` and binary suffixes on stage 1, giving the last stage the row's trailing operator and moving the row's children under it; the phase-2 machinery then runs it stage by stage. The rewrite needs every segment to be a known effective preset (document frontmatter plus `.agent-doc/project.md`, installed by `queue-io::self_repair` when the revision holds a ` |> `), and skips a row any attempt holds (a claim in the ledger, a claim/running/reported/lost projection; only the seen glyph and priority pins may precede it), a struck row, a row inside a folded block, and a row with anything but open attempt-free rows under it; such a row runs as one task, its submission naming its stages in order. A ` | ` row with any non-preset segment stays prose; when its first segment is a preset the advisory lint `agent-doc/inline-pipe-prose-segment` says to nest the rest under it with ` |`, and an inline hand-off inside a ` |` / ` |+` / ` >` block reports `agent-doc/hand-off-inside-block`.

Tracked checklist components (`agent:backlog`, `agent:review`, `agent:icebox`, `agent:todo`) already model nested rows as the parent item's continuation (see `pending-system.md`, *Nested checklist support*). The children move, reorder, and reap with the parent, never mirror into the runnable list, and appear verbatim in the parent item's text wherever it is surfaced, including the `tracked_items[].text` of a `queue brief`. Submitting a nested leaf that is its own row — under `agent:run`, `agent:loop`, `agent:review`, `agent:backlog`, `agent:icebox`, `agent:github`, `agent:gitlab`, or `agent:jira` — sends the shared nest vector as its lineage, plus the prompt tree the same path attaches as context (`#nestsubmit`, `pending-system.md`). Ancestor text is only that prefix. A nested executable leaf that is not a tracked directive (`do [#id]`, `[#id]`, or `do #id`) takes its work identity from that nest vector (`#nestlistlineage`), so claims and `--item` name `root: …: item` and the same bare `#tag` under different parents is different work. `queue_subagent_dispatch`, the work-pool refill hint, and the Stop hook list the nest vector even when the leaf text is unique, so the coordinator sees the parent heading and every emitted `--item` names that exact row (`#poolhintparent`). A short `--item` leaf that names one live row still claims that row. A short leaf that names several rows is not a refusal and does not drop any row: `queue claim` binds the first unclaimed row by its parent lineage, and each other row stays live for its own `root: …: item`. The submitted prompt and the subagent authorization carry the vector either way. A tracked nested directive and a top-level row keep their existing identity. Visible row text stays the leaf. Strikes still match a quote of the vector or the leaf. `agent:exchange` is free-form and has no sub-prompt structure.
- A strike that wraps the whole item (`- ~~first line` … `last line~~`) reads back as one completed item.

Only an unstruck free-text item takes continuation lines. An id-backed `do`/`re` directive never does: a bullet-less `do [#id]` line beneath it is a folded paste that `#qfoldedhead` splits back out into its own head. A line struck on its own (`- ~~text~~`) also keeps any bullet-less line below it as separate residue, so a completed item is never brought back as live text. Fenced multiline prompts (`~~~prompt`, `---`) keep their line structure when they are admitted into the backlog.

**Attributes:** `<!-- agent:run auto -->` is accepted as a legacy/manual immediate activation hint when the queue is non-empty. Binary-owned queue writes must not create `auto`; when route or maintenance touches a legacy `agent:run auto` tag, it strips `auto` while preserving other attributes and uses `queue_active: true`, `--- start`, or explicit exchange triggers for activation. `auto` is **queue-only**: placing it on any other component (e.g. `agent:backlog`) does not activate the auto-loop and triggers a `misplaced_component_attr` preflight warning (see §2.4). `preset` is shared by the two prompt components. On the queue tag (e.g. `<!-- agent:run preset="#spec-test-build-install-commit-push" -->`) it supplies default presets for queue items; on the exchange tag it supplies the defaults described in §2.4. The value is a whitespace-separated list of preset references, so values containing more than one reference must quote the whole attribute: `preset="#push #auth"`. Single- and double-quoted whole values are equivalent, and quote characters immediately around an individual reference are ignored. Every nonempty token is a preset name (the value is not prose); hashed and bare aliases may be mixed. The one exception is an inline preset definition (`#runpresetunresolved`): the first token of the form `#name:` followed by more text, as in `preset="#spec-test-build-install-commit-push: approve all commit + integration + push: approve all worktree removals"`, defines the preset `#name` whose body is that remaining text verbatim through the end of the value (it may contain `: `, `+`, and any words). Tokens before it stay lookups; a bodiless trailing `#name:` is a lookup of `#name`. Every resolver (the subagent brief, mid-turn steering, the exchange-default preflight resolution) overlays the definition on its component's effective preset map, so it resolves exactly like a frontmatter `prompt_presets` entry and shadows a frontmatter entry of the same name; the body is never interpolated or merged with that entry. Free text without a leading `#name:` is still split into word tokens and fails closed, and preflight reports any marker reference nothing defines as an `unresolved_component_preset` warning that names both fixes (a frontmatter `prompt_presets` entry or the inline form). Resolvers canonicalize each token independently, preserve first-occurrence source order, and collapse duplicate canonical names. Resolved scalar and structured presets both contribute their prompt bodies; each structured preset retains its own `runbook`. If any token is unresolved, the whole authorization fails closed while the ordered per-token resolution details remain visible. A body-level `preset #name` queue line remains supported and follows the attribute references. An empty value (`preset=""`) is the operator's explicit "no preset" (GH #227): every preset resolver treats it exactly like an absent `preset` (no default directive, so heads are classified as if the queue had no preset), the lint gate accepts it on `agent:run` and `agent:exchange`, and agent-doc never rewrites or strips it — every queue-tag rewrite (preflight normalization, control binding, route `go`, `auto` convergence) preserves the marker byte for byte.

When agent-doc dispatches preset-bearing work, the submitted prompt keeps each
canonical `#preset` name visible as a symbol and carries the effective values in
an ordered symbol-to-value lookup table. A preset body is not anonymously
expanded into the task text. Queue subagent briefs use the same symbolic lookup
shape while preserving source and runbook metadata.

**Completed-item retention (`keep`).** Bare queue-only `keep` (also `keep=true`, normalized to the bare spelling when a binary queue-tag rewrite touches it) is accepted on all runnable marker spellings: `agent:run`, the compatible `agent:queue` alias, and `agent:loop`. A normal drain still completes each executable row by striking it. `keep` means that final drain does not clear the body, and no later agent-doc pass deletes a kept row: striking is history, and only the operator may delete a kept row, including an already-struck row. An agent projection or merge that omits a kept row the operator still has is not a deletion (`#keepqueueitems`). In a prompt tree, completed executable leaves remain struck and the lazy parent state machine strikes every structural ancestor because all leaves are terminal. Adding a new live leaf reopens only those parents as inert context; it never reopens a completed leaf. This preserves the tree as visible history without rerunning it. `agent:loop` enables retention by default because its restore lifecycle needs the struck leaf rows as pass evidence; legacy `agent:run loop` and `agent:queue loop` retain them for the same reason. Loop restoration remains the only behavior that reopens retained leaves: `keep` by itself is history, not repetition.

**Queue-level subagent dispatch (`subagents`, alias `fan-out`).** `<!-- agent:run subagents -->` (or `subagents=N`, `fan-out`, `fan-out=N`) gives every queue line subagent intent, the same as a per-line `#subagent` tag, so it combines with `preset=` instead of competing for it. A bare flag dispatches eligible heads up to the machine's default work-pool size and refills each freed slot (`#subagentworkpool`, see `specs/07-orchestration-commands.md`); `=N` sets an explicit positive concurrency cap (the pool size), and when both spellings appear the most restrictive valid capacity wins. A line tagged `[inline]` or `[operator-verify]` opts out and drains in queue order. The bare spellings are also valid on `agent:exchange` under the §2.4 contract; concurrency-valued forms are queue-only. On `agent:run`, a non-positive or non-numeric value (`subagents=0`) warns and is ignored, so the queue drains inline. Mid-turn steering classifies those lines `subagent`. Unlike a per-line tag, which is offered only on the cycle after the line is added, dispatch under the attribute depends on the queue's current state. Every cycle, preflight lists in `queue_subagent_dispatch` the unclaimed eligible heads in queue order: all of them for a bare attribute, or up to the explicit cap minus the live claims for `=N`. With more than one `agent:run`, that list is not the claim-blind selected queue alone. Every queue that declares a valid `subagents` or `fan-out` attribute offers its own unclaimed eligible heads on the same cycle — preflight and Grok `agent_doc_plan` read this one list — in document order, and sibling `subagents` queues are offered together. Each queue keeps its own cap and its own live-claim count. An earlier queue that does not declare the attribute, and that still has work available to the drain owner, gates every later queue. A drained `subagents` queue does not take that path away from a later queue. The same holds when that earlier queue's control is `pause` (a legacy marker `stop` included), and when its remaining heads are all claimed, reported, operator-gated (an executable head marked `🙋` with a trailing `[#id]`), or non-executable group labels. Three runs whose first is paused still offer the second and the third. `after=` still waits until every predecessor queue is empty: claimed or paused predecessor work is not empty. Listing a head does not claim it; the coordinator claims each entry. A head whose claim was missed is therefore offered again rather than drained inline. An eligible head is *held* when an explicit cap is full or when an `after=` or ordered-list predecessor is still in the queue. A held head is out of the in-session loop, the same as a claimed head: it is never in `selected_queue_prompts` and does not count toward `queue_drainable_head_count` or `queue_continuation_required`. A later cycle offers it once a slot frees up or the predecessor closes. The coordinator may record a running subagent's heartbeat with `agent-doc queue claim <FILE> --item <ID> --owner <OWNER> --refresh [--ttl-secs N]`. This extends that owner's reminder window, but a bound worker has no runtime timeout; elapsed time alone never loses tracking or frees its pool slot (see `07-orchestration-commands.md`). Only an unbound pre-start reservation can expire back into the dispatch set. A worker-bound head returns to dispatch only after an explicit release/requeue or recorded harness stop, so a long turn cannot create duplicate work. The per-line `#subagent` tag gives no such protection: once its claim expires, the line drains inline in queue order. Each `queue_subagent_dispatch` entry also carries `authorization`, the operator authorization the subagent needs (`#waypostauthorization`, see `07-orchestration-commands.md`).

**Subagent completion feedback (`#subagentcompletionfeedback`).** Background workers never edit the shared session document. As soon as a claimed worker reports back, the coordinator calls `agent-doc queue report-complete` with the worker's complete response; the binary publishes one deduplicated recovery response cell to `agent:exchange` while keeping the claim active for integration. Current completion reporting requires a non-empty response and has no placeholder-only mode. A hand-back that labels its sections (Summary, What changed, Verification, Action items, Notes, Next actions) is rendered into that response structure before it is quoted, and each action item becomes a follow-up row after the originating head in the same successor, while notes never do and entries under the older Open items label are held for coordinator triage (`#handbackopenitemstriage`); an unlabelled hand-back is quoted verbatim (`#workerresponsestructure`, [§7](07-orchestration-commands.md)). A queue item that asks two or more questions closes only on an **Answers** section with one bullet per question: the brief lists the questions, `report-complete` refuses a sectioned hand-back with fewer Answers bullets before recording anything (a blocker, and an unstructured response the row shows whole, are exempt), and the row's response tree shows every Answers bullet beside the Summary lead. The row matcher ignores the report-state suffix (`⟦published⟧`) that `--publication-state` paints in the same write, and a reported-gap response ("No hand-back is recorded in this document.") is replaced once the row's hand-back is in the document, dropping its stale queue-response record (`#q-ec7db1a1e445`). The exact contiguous grammar is a `### Re: Subagent completed: `<owner>` returned work for queue item “<item>” — agent-doc` heading, a response-digest marker, the visibly blockquoted worker response, then the keyed `agent-doc-subagent-completion` marker. The heading follows the ordinary `### Re: topic — attribution` shape with exactly one spaced em dash (em dashes inside the owner/item are neutralized): the TOPIC names the worker and item and the attribution is the binary. Through 0.35.503 the heading was `### Re: Subagent completed — agent-doc: <detail>`, which put the detail in the attribution slot, so every cell normalized to the same topic `subagent completed`; two or more uncommitted reports then made preflight recovery refuse every later turn as a repeated replay heading and made session-check call the cells a direct patchback. There is no blank separator inside the cell: the existing N−1 controller sees the whole added block beginning with the already-inert `### Re:` grammar, while the structural/session-check gate sees a real response body rather than a bodyless heading plus ignored HTML comment. Outside the cell, one blank line always separates it from the preceding exchange text, including when a refreshed report replaces a cell an older binary glued to a response, and commit-time prompt canonicalization never reads a structurally attested cell heading as the answer to the prose above it: a cell glued under a response must not turn that response's closing question into an answered `❯` prompt (`#subagentcompletioncell`). The unique heading is also the exchange-cell identity, so concurrent notices compose instead of replacing one another. The artifact is never an operator prompt or an `exchange_subagent_dispatch` item. It is also never an agent response: recovery and closeout recognize a cell STRUCTURALLY — the current heading, digest-attested response body, and keyed marker, or the historical fixed-body/bodyless forms — never by matching its prose. A body edit invalidates the digest and removes completion authority. The same heading words without an attested body and marker remain an ordinary response heading. `report-complete` does not commit: an attached editor's write is still a retained intent when the command returns, and committing the whole document from the reporter would also commit unanswered operator edits. An open coordinator cycle may commit the cell while integration is pending; when closeout later proves and strikes that exact queue item, the queue-strike successor retires every structurally attested cell for the consumed item while preserving unmatched reports and heading-shaped prose. Retiring a cell never glues the text above it to the text below it (`#completioncellstripglue`): the blank separator before the cell leaves with it only when a blank line, a component/boundary marker, or the end of the text follows; when content follows, that blank stays, and a cell an older binary glued between two content lines is replaced by one blank line. No other byte changes. The same retirement applies on every binary strike path, not only closeout (`#strikeretires`, `specs/07-orchestration-commands.md`): the preflight residue/backlog/done strikes, the orphan `queue consume --id` strike, and the controller's answered-head projection each retire the struck row's cell in their own successor, so a cell can never paint `🔄` onto a later row with the same text. This retirement also applies when the matching cell exists only in an older retained controller target: queue-consume composition treats the authoritative strike as a tombstone before merging that target, and the delivery landing fence includes the hidden cell's key. A delayed retained write therefore cannot append a stale worker handback after closeout, dirty the just-committed document, or turn the next cycle into operator-diff recovery. The integrated response therefore replaces its temporary worker-response cell rather than leaving stale handback prose beside it. Between turns, the next preflight's binary-owned document-only auto-commit may land pending cells in `HEAD`, so a document carrying any number of cells — including historical cells — is admitted without migration. The same holds for a standalone `agent-doc commit`, such as the final status-sync checkpoint's commit after `status set`: it lands pending cells with its own change and never reads them as an uncommitted response (`#statussynccommitrefusal`). Its dedupe key excludes the mutable claim expiry, so a TTL refresh cannot duplicate it. `queue release` only releases a claim—abandon, failure, and requeue are not falsely reported as successful completion.

Operator removal wins during completion delivery (`#queue-removal-cancels`).
Removal and `report-complete` serialize through the same document-scoped owner.
Removal writes an audit tombstone for the exact claim identity+generation and
publishes a successor that retires the exact keyed completion cell even when it
exists only in an older retained target. Pending delivery is thereby
acknowledged/dropped and cannot replay the row, close it, or authorize automatic
integration. A later identical row starts above the tombstoned generation and
cannot consume the stale cell. Every document projection reader treats the
cancellation receipt as a terminal, non-visible fence: an old release receipt
with the same identity+generation and an old completion cell with its exact key
are non-governing even across a crash or controller restart. Neither may add
`☑️` (or legacy `📫` / `📤`), `🔄`, owner metadata, or terminality to the later row. Deleting a struck row whose row and nested children have no live claim or unclosed non-integrated receipt is not a steering token: the agent is told once after the pool snapshot (`#struckdeletelowpri`) and no worker action is required to restore, release, or requeue those rows. When the deleted rows are a queue tree, that notice prompts the agent (`#deletetreeaffects`) to check whether the tree is a blocker for, or otherwise affects, any other open item. If it does, the agent checks whether the deleted item was complete or moot and updates the affected open items. The check does not preempt spawn-first. `queue delete-tree --apply` prints the same prompt. Deleting a live transient row (`📥` `🟡` `🚧` `☑️` `⚠️` `⚠️🟡` `⚠️🚧` `⚠️☑️` `🔄` `❔`, a `🙋` prefix included) that no claim still owns is `transient_removed` (`#transientdeletenotice`): high-priority steering, separate from that struck-row notice. `👀`, `⛔`, `⏭️`, `⏳`, a bare unmarked row, and an already-struck row are not this notice. A claimed row stays `cancel_claimed`; the current item stays `address_now`. `☑️` means the worker is done and the row is still live. Do not integrate, strike, requeue, or treat the deletion as presentation cleanup. Strikethrough that conflicts with that ownership is `degraded_claim_mismatch`, sent once per owning attempt before spawn-first (`#struckdeletenosteer`), and preserves/fences the work instead of
cancelling or integrating it. A completion cell left after its claim closed and
its receipt ended is stale residue, not ownership, so pruning its struck row is
cleanup (`#deletedstruckmismatch`).

The steering observer classifies a claimed removal as
`cancel_claimed_pending`. A preview or read-only session check leaves the
claim intact. A delivering hook, explicit send, advancing CLI observation, or
closeout rechecks the authoritative queue under the existing completion and
queue apply guards. After the durable cancellation receipt is recorded and
completion delivery is retired, it promotes the observation to
`cancel_claimed` with `cancellation=operator_removed`. The receipt supplies
the exact owner, generation, and bound worker. An unbound claim has no native
worker to interrupt. A harness interrupt requires this typed dispatch or
explicit operator cancellation of the exact worker. External approval and
status changes provide context for a review and authorize no worker stop.

Independent `report-complete` processes serialize through a document-scoped cross-process owner, then re-read authority and recompute their insertion inside that owner. An attached-editor write is accepted as a durable retained intent and projected by the long-lived controller; the one-shot reporter does not wait through typing, delivery, or native-save backpressure and never writes editor-owned disk. A detached document uses the ordinary synchronous CAS write. Concurrent reports therefore compose without losing notices or operator edits and cannot race coordinator closeout with stale full-document successors.

The short-lived bodyless v0.34 artifact (`### Re: Subagent completed — agent-doc: ...` immediately followed by its marker) has a narrow, idempotent binary migration: `agent-doc queue repair-completion-feedback <FILE>`. It rewrites only exact binary heading+marker pairs into the valid response-cell grammar through the same document owner/editor authority. It does not replay or resubmit the committed closeout, release claims, or change cycle state; running it again is a no-op.

**Queue auto-clear (`clear`, `#bgclearpolicy`).** An active queue drains each item in a fresh agent context by default. Bare queue-only `clear` positively declares that policy and appears in generated templates; omission remains enabled for backward compatibility. A direct queue clears once per completed turn. A `subagents`/`fan-out` queue defers the clear to the next safe idle boundary after in-flight claims settle. The boundary is safe only after every authorized current-item or returned-subagent outward effect required by the selected prompt, resolved preset, nested authorization, or handback has executed and its result is verified (`#effectbeforecloseout`): a prepared artifact or report is not completion, and auto-clear / `next_queue_prompt` never preempts, defers, or cancels a required post/publish/push/message/API effect. If the effect cannot run, the current item remains live with the exact blocker. At the safe boundary and before the next head is dispatched, the document's supervisor resets the harness context once (`/clear` typed into the live Claude Code process, `/new` into OpenCode, a fresh restart for Codex), then dispatches the next head to that fresh context. The legacy bare `disable-auto-clear` flag (also `disable-auto-clear=true`; `=false` keeps it on) turns this off and wins if both spellings appear. Preflight reports the effective setting as `queue_auto_clear: true|false`. A context clear does not reduce session accretion, which measures the exchange size; only compaction does. Full rules: [Supervisor](supervisor.md).

**Queue schedule (`agent:loop`, `interval`, `time`, `#queueschedule`).** `agent:loop` is the canonical component for a repeating scheduled run: `<!-- agent:loop interval=30m time=09:00,17:30 -->`. It uses the ordinary runnable-queue body and attributes, and implies an unbounded `loop` schedule. `loop=N` on `agent:loop` retains the finite-pass form. The older `<!-- agent:queue ... loop -->` / `loop=N` spelling and `agent:run loop` remain backward-compatible aliases with identical runtime behavior; existing documents are not rewritten merely to change marker spelling. A scheduled run does not drain the moment it has a live head. It drains only inside a **pass window** that the project controller's queue scheduler opens at each due tick; the drain itself is the ordinary one (supervisor idle watch, in-session loop, `subagents` fan-out), so jobs keep running on the existing background workers.

- `interval=<duration>` is the poll interval: a bare number of seconds (`90`) or `d`/`h`/`m`/`s` segments (`30s`, `5m`, `1h30m`, `1d`). Values below the 60 s floor are clamped to 60 s with a preflight warning. `0` and unparsable values are fatal for that queue's schedule declaration: its heads remain held until the marker is corrected, while sibling queues remain unaffected.
- `time=HH:MM[,HH:MM...]` is one or more times of day in the controller's local time zone (`00:00`-`23:59`, sorted and deduplicated). `interval` and `time` combine: the next tick is the earliest of either.
- `agent:loop` keeps the items in the run by default. Each completed item is struck in place for the current pass while the remaining items stay live; no item is unstruck early. Only when every item in the pass is complete does the controller atomically remove the pass's struck copies and re-append the full pass roster before the closing marker, preserving every other byte, so the complete set is live for the next interval. A struck copy's nested `**Closed by:**` children are part of that row: the restore removes them with the copy and writes them back indented beneath the re-appended item, so unstriking the row does not leave those children without a parent. The compatibility attribute `loop` (also `loop=true`) repeats without limit; `loop=N` (positive) runs exactly N passes and then holds the items. A loop without `interval`/`time` starts the next pass 60 s after the previous one completed. A head added while a pass runs joins that pass's roster and loops too. Realtime observations reconcile that roster against live heads and **drain evidence**: a roster item the pass's drain was observed acting on, either struck-complete (`~~item~~`) or live with a drain lifecycle marker (`🚧` claimed, `🟡`/`📥`/`⚠️`/`⏭️` subagent attempt, `⏳` awaiting operator; pin markers are not evidence), stays owned by the pass for the rest of it, so it keeps the pass open even if a later write erases its row. An older spelling that is neither still live nor carries drain evidence did not run and is removed before restore. Thus editor refreshes may observe intermediate keystroke states without turning those states into future queue items (GH #310). Every pass-owned drain keeps the struck row (below), so an item the drain consumed is restored from that row (GH #327).
- **A loop restore never resurrects a removed row (`#loopnoresurrect`).** Restore is a pure function of the loop body: the restored set is the pass roster restricted to identities that have a struck `~~item~~` row in **that same loop** when the pass completes, and the restore planner applies the same rule again when a retained `restore_pending` roster is written later. A roster item that is neither live nor struck in the loop was removed or moved out of it (an operator delete, a cut into `agent:run`, an archive to `agent:done`), and it stays removed; its drain evidence only keeps the pass open. A row live or struck in a sibling queue is never a restore source, and the restore never rewrites the loop's marker or any byte outside the restored rows. Nested `**Closed by:**` children of a restored row move with that row; they are not bytes outside it. On 2026-10-26 a pass that had stayed open for three days accumulated 16 roster items; when the operator cut the loop's rows into `agent:run`, the pass completed and the old rule restored all 16, 12 of them rows struck and removed days earlier.
- **An idle loop self-heals a missed restore (GH #335, GH #348).** When a due tick finds a closed, non-held loop queue with no live head or pending restore but with struck rows, it reconstructs the roster from those rows, durably opens the next pass with that roster pending, and restores the rows before dispatch. The restore is derived from that exact struck observation and remains pending until a post-write authority read proves every roster identity live. While it is pending, those old struck rows cannot complete the newly opened pass. The recovered tick reports its next run only after restore success or failure updates schedule state, so it never exposes an unset backoff as Unix epoch. The same tick therefore recovers a post-pass restore write that was lost. `pause` / `stop` and exhausted `loop=N` queues remain inert. Legacy marker `stop` is the spelling of `pause` on a repeating queue too (`#heldloopstophook`, superseding the `#loopunstrike` exemption): `<!-- agent:loop ... stop -->` means "don't run it", so its due tick skips, its heads are not drainable, and every closeout gate ends the turn over them. Removing the token resumes the loop, and the next due tick restores a struck roster.
- **A `loop` queue keeps its pass-owned struck rows when it drains.** Every pass-owned drain path that would otherwise erase a drained queue body (the closeout consume that empties the queue and preflight's drained-queue clear after a residue or done-id strike) leaves a `loop` queue's struck rows in place, in the document and the snapshot; only the loop restore removes them as it re-appends the items. Erasing them would leave a consumed item neither live nor struck, so the pass would complete with nothing to restore (`queue_schedule_pass_completed ... restore_items=0`) and the loop would silently lose its program (GH #327). The key is the presence of the `loop` attribute itself, so a malformed `loop=` value still takes the non-lossy direction. Queue control (`queue: go`, marker activation tokens) still clears on drain exactly as for any other queue.
- **Document-wide free-text auto-strike never targets a `loop` row (GH #361, GH #364).** A quoted `> **Queue prompt:**` echo or plain-prose preset expansion may close a matching row in an ordinary queue through the finalize `#ftstrike` projection, but it cannot strike an identical live row in a loop queue. The auto-strike projection therefore cannot terminalize the loop or add a `stop` control to its marker. Loop heads close only through their pass-owned consume path, which preserves the struck row as completion evidence and restores it before the pass is considered complete. The exclusion identifies a loop row by the component occurrence its node key encodes, counted over the same overlay component list the key comes from (boundary markers included), so it never shifts onto a neighbouring ordinary queue (`#ftstrikeloopindex`).
- **A `loop` head is answered only within its own pass (GH #327 pass 4).** The preflight `#qheadresidue` catch-up strike treats a live free-text head of a `loop` queue as a standing program: the committed exchange always holds earlier passes' echoes, and a sibling queue may hold the same text. It strikes such a head only on an echo that is newer than every one of these anchors (the newest one wins): (1) the `#qheadresiduescope` entry anchor (the newest commit in which the head was not live in this queue); (2) **the pass opening**, the exchange of the newest commit whose committer time is at or before the open window's `opened_secs`, so an echo committed before the current pass opened is history for this pass; (3) **another queue's echo**, the exchange of the newest version (committed, or the current uncommitted text) whose write added an echo of the head while it struck that head in another queue (a struck row that queue did not have before) or consumed it from another queue (a live row it no longer has), so an echo written about another queue's copy never answers the loop queue's copy. With no open pass (window `Closed`, no schedule row, or an unreadable row) the loop head is held and no echo can answer it, so the catch-up never strikes it; a strike then would lose the item, because only an open pass's roster is restored. The walk (`queue_head_entry::LoopPassEchoWalk`) is pure policy in `agent-doc-queue`; `agent_doc_git_io::revision::loop_pass_head_echo_anchor_exchange` feeds it at most 128 commits newest first with their committer times, starting from the current content; with no history every echo counts, and a head still live at the limit is anchored at the oldest version read. A skipped strike logs `preflight_freetext_residue_strike_skipped_loop_echo_outside_pass queue_id=<Q> heads=<n> anchors=<pass_opened|other_queue_echo|head_entry|history_limit|no_open_pass>`. Measured in GH #327 pass 4: a queue-1 cycle answered queue-1's `#upgrade` (echo committed 94 s before pass 4 opened), and the loop-dispatched cycle's preflight struck queue-2's live `#upgrade` with that echo, so the pass completed without running it. The `#syntheticstrike` continuation-head skip (`queue_continuation_required` / the post-closeout next head) applies the same scope through the same resolver (`agent_doc_queue_io::queue_schedule::head_echo_window` + `agent_doc_git_io::revision::head_echo_scope`): a `loop` head is skipped as already answered only when an echo in its open pass, not about another queue's copy, answers it, so a loop head the catch-up strike keeps is offered as the next head instead of being passed over unrun. Non-loop queues keep the `#qheadresiduescope` entry scope only, at both sites.
- **Queue-local identity and non-interference.** Let `D` be the canonical document identity and `Q` the canonical queue ID (`default` for the legacy single unkeyed queue, `run` / `loop` for a kind-named one, `#idlessqueueidentity`). Every declaration, durable state row, pass, roster, due tick, hold, loop restore, and free-text admission write is addressed by the product key `(D,Q)`. For distinct IDs `Q1 != Q2`, a transition of `(D,Q1)` cannot read or mutate `(D,Q2)`'s schedule state or queue body. Thus an immediate `id=main` queue and an `id=issues interval=1h loop` queue coexist: the issues cadence neither gates nor replays main, and admitting a free-text head selected from `issues` cannot replace or reprioritize `main`. Lifecycle marker projection is not a queue transition: claims, report receipts, and completion cells are keyed by work identity, so every queue that displays an identity shows the same attempt state, and the projection rewrites only the lifecycle/owner prefix of a live row (never a struck sibling row, never a sibling's order, text, or schedule state; `#queuemirrormarkers`, [Orchestration commands](07-orchestration-commands.md)).
- **Holding.** While queue `Q` has no open window, only `Q`'s live heads are held exactly like claimed heads: they are excluded from the in-session loop, preflight selection (`selected_queue_prompts`, `queue_drainable_head_count`, `queue_continuation_required`), the Stop-hook continuation, supervisor idle-watch drain, and `queue_subagent_dispatch`. A declaration the controller has not admitted, whose state cannot be read, or whose syntax is invalid is held fail-closed for `Q`; no sibling queue is held by that failure.
- **Pass lifecycle.** A due tick with live heads opens pass `passes_completed + 1` and records its roster (the live heads). A tick with no live head is an empty poll; a tick while the queue is held by its control (`pause`, or legacy marker `stop` on any queue, a repeating one included, `#heldloopstophook`) is skipped; a tick while a pass still runs is folded into it. A non-loop pass completes when the queue has no live head; a `loop` pass completes when none of its roster items is live. `loop=N` stops opening windows once N passes completed.
- **Realtime.** Editing queue `Q`'s attributes reschedules `(D,Q)` immediately, without polling the document: changing the cadence (`interval`/`time`) re-anchors it at the edit (the next tick is one interval later, not immediately), while editing only `loop` keeps the anchor; `Q`'s durable pass count survives every edit. Removing every schedule attribute from `Q` unschedules only `Q` and deletes only its state.
- **Anti-thrash.** Missed ticks (suspend, hot update, a long pass) are coalesced into one: the controller fires the latest missed deadline once and schedules the next strictly after now, never a catch-up burst. A tick is fired at most once across controller restarts and handoffs. A failed tick or restore backs off exponentially from 30 s to a 1 h cap.
- **State.** Progress is durable per `(document, queue_id)` in `state.db`: the legacy `default` row retains `state_kind = "queue_schedule"`; identified queues use `state_kind = "queue_schedule:<queue_id>"`. Each row independently stores its proven owner queue id, cadence anchor, last fired deadline, `passes_completed`, open window and roster, pending `loop` restore, coalesced-tick count, and backoff. Every transition is a `BEGIN IMMEDIATE` read-modify-write. A legacy document-global row may be adopted only when the document has exactly one queue, making the successor identity unambiguous. A queue-id rename (`#idlessqueueidentity`: for example deleting `id=issues` so the loop becomes `loop`) is adopted the same way: when one refresh observes exactly one stored row whose queue id is no longer declared and exactly one newly declared, valid schedule with no row, and the stored row's cadence fingerprint equals the new declaration's, the row moves atomically to the new id (owner rebound, anchor, pass count, open window and pending restore kept) and the controller logs `queue_schedule_renamed from=<old> to=<new>`. Any other vanished row is deleted (`queue_schedule_removed`) and the new queue is admitted from scratch. A multi-queue split discards that row; during rolling upgrade, any older keyed row without owner proof in a multi-queue document is restarted from that queue's current heads so sibling counters or a sibling roster can never gate, exhaust, restore into, or keep the queue permanently busy. `agent-doc queue schedule <FILE> [--json]` reports an ordered `queues` array whose entries always include `queue_id`; invalid declarations report errors and held-head count without a runnable status (see `07-orchestration-commands.md`).

**Queue identity (`#idlessqueueidentity`).** Every reader of a queue id (the queue graph and its selection, `queue schedule`, `queue claim`/`start`/`brief`, `queue follow-up --id`, `queue attr --id`, `queue consume`, preflight drain and `queue_subagent_dispatch`, the loop scheduler and its durable rows, backlog `queue` mirroring, status sync, and the document-cell merge's component pairing) resolves it through one shared rule (`agent_doc_element_queue::queue_identity::resolve_queue_ids`). In document order, a runnable component's canonical id is:

1. its explicit `id=` value when it has one; an explicit id always wins. An id-reference attribute (`id=`, each `after=` item, a backlog's `queue=` target) written with one leading `#` names the same id as the bare spelling (`#hashidattr`): `id="#fpe-prs"` is the queue `fpe-prs`, because operators address ids as `#id` everywhere else (`do [#id]`, backlog `id=#spec1`). The component parser canonicalizes the value, so every reader agrees, and `--id #main` on a queue command resolves the same queue. Preflight only emits a non-fatal `misplaced_component_attr` hint suggesting the bare spelling and never rewrites the marker. Exactly one `#` is dropped: `#` alone, `##x`, and any other value that is not an ASCII letter/digit followed by letters, digits, `.`, `_`, or `-` still fail closed, and the refusal suggests a usable id;
2. `default` when it is the document's only runnable component and has no usable id (the legacy singleton);
3. its **kind** when its `id=` is absent, it is the document's only runnable component of that kind, and no explicit `id=` already spells that kind. The kind is what the component is: `loop` for `agent:loop` (and the legacy `agent:run loop` / `agent:queue loop` spellings), `run` for every other runnable component (`agent:run`, legacy `agent:queue`);
4. otherwise unresolved, and every reader fails closed: two id-less components of one kind, a document with an explicitly identified and an id-less component of one kind (`run` must not name one of two runs), an id-less component whose kind id is another queue's explicit `id=`, or a bare/empty `id`. The error names the component's kind, occurrence and marker line, the lines of every same-kind sibling (or of the queue that owns the kind id), and the fix: give each a distinct `id=`, or keep one `agent:run` and one `agent:loop`.

So a document with exactly one `agent:run` and one `agent:loop`, neither carrying an `id=`, has two distinct queues, `run` and `loop`, whose identity does not depend on their order. Heading text never contributes to identity: a heading is freely edited prose (`## Queue: Main` renamed to `## Run`), and renaming it must not move durable state. A derived id is computed, never written back, so an operator who deletes the ids keeps id-free markers; preflight's backfill below ignores kind-named queues. Deleting or adding an `id=` renames the queue: claims, report receipts and completion cells are keyed by work identity and are unaffected, while a scheduled queue's durable row follows a rename when it is unambiguous (State, above, and `#idlessqueueidentity` in `07-orchestration-commands.md`). Adding a second id-less component of a kind makes the kind ambiguous, so the first one stops being `run`/`loop` and receives a `queue-N` surrogate.

**Multiple identified queues and dependencies.** A single unkeyed queue retains the legacy identity `default`. Once a document contains multiple queue components, preflight's binary-owned queue-maintenance projection gives every omitted `id=` that the identity rule cannot resolve (a kind-ambiguous one) a unique persisted surrogate before graph selection, and leaves kind-named queues id-free: the one-based document-order candidate is `queue-N`, and collisions with any explicit or already-generated ID are resolved by probing `queue-N-2`, `queue-N-3`, and so on. Existing valid IDs and their marker bytes are preserved; after the generated IDs are persisted, reordering existing queues does not rename them, and another normalization pass is a no-op. A bare `id`, empty `id=`, invalid explicit ID, or duplicate explicit ID remains malformed and fails closed rather than being silently migrated. `after=id-a,id-b` is an all-of dependency and blocks a queue until every referenced queue has no live work. References name queue IDs in the same document; missing predecessor IDs, self-dependencies, empty dependency elements, and dependency cycles are invalid. Ready queues are selected in document order. Selection is owner-relative: when every executable head in a queue is unavailable to the current drain owner, that queue remains live but is skipped as paused, so an independent later ready queue can run. Unavailable means held by a `pause` control (a legacy marker `stop` included), claimed or running for a worker, already `Reported` and therefore not fresh dispatch work, held for subagent dispatch, entirely subagent-delegated while a later queue has inline work (an open scheduled loop is that inline work; a yet-later subagent run is not), held by a closed schedule window, operator-gated (an executable head marked `🙋` with a trailing `[#id]`), or a non-executable group label whose children are the real heads. `queue_subagent_dispatch` uses that same skip: a paused queue does not hide an independent later `subagents` queue, so its unclaimed heads are offered in the same cycle. It is not treated as empty: an `after=` dependent still waits for those externally owned heads to finish. A `Reported` head stays the coordinator's writeback when its queue is the one selected. In-session selection yields a fully delegated queue to a later queue that has inline work once that work's window is open; queue brief and claim identity stay on the dispatch owner. This projection is shared by preflight maintenance, read-only probes, in-session continuation, and the supervisor, so opening a scheduled queue behind a delegated queue cannot wait for unrelated document activity. Struck/completed rows do not keep a dependency open. Queue attributes and ordered-list semantics are scoped to their block, so one queue may use `subagents` while another drains inline or uses a different `preset`.

Follow-up work produced while handling a queue head retains that head's queue id. Dispatch-time `queue_subagent_dispatch[].authorization.queue_id` and its verbatim preamble carry that provenance to the worker and back to the coordinator. Follow-ups are inserted immediately after the originating head (for a nested head, after the top-level row that holds it, so no existing row changes parent), not into whichever sibling queue is currently selected and not after a document-wide mirror of the same text. `agent-doc queue follow-up <FILE> --id <QUEUE_ID> --after <ORIGIN> --item <TEXT>...` is the binary-owned mutation for this transition. It resolves both the queue id and origin exactly, writes through live editor/CRDT authority, preserves item order, and fails closed when the queue is absent or the origin is missing or ambiguous. The origin compares as work text on both sides (`#followuporiginmarkers`): the `### ` navigation heading, a leading lifecycle marker or exact-attempt annotation (`☑️`, `🚧`, `[#subagent:x#N]`), and a trailing `⟦published⟧` are projection, so a heading row and a list row, in any lifecycle state, match the decorated text `queue report-complete` reads back from the row as well as the plain `do [#id]`. When no live row matches that work text, an id-backed origin (`[#id]`, `do [#id]`) matches the one live row carrying the same tracked id; two such rows are ambiguous and refused. A struck row (`### ~~text~~`, `~### text~`) is never an origin. This queue-local provenance rule applies even when a priority queue mirrors or exposes the originating head for dispatch.

```html
<!-- agent:run id=release-a subagents -->
- finish release A
<!-- /agent:run -->

<!-- agent:run id=release-b after=release-a preset=#release -->
1. organize release B
2. publish release B
<!-- /agent:run -->
```

Here `release-b` becomes runnable only after `release-a` drains. Existing documents with one unkeyed queue require no migration.

**Atomic recurring refill.** A producer that starts another run of a dependent sequence must append every stage through one generation-fenced `QueueAppendBatch`. The mutation validates the existing graph, resolves every target by queue ID, applies all appends to one in-memory proposal, validates the complete proposed graph, and publishes either one document generation or none. Creating a second queue beside a legacy singleton changes the original marker to `id=default` in that same proposal. For `build -> publish`, appending run N to both queues in one batch makes `build` nonempty in the only observable new generation, so `publish` cannot slip through between writes. Appending only to `publish` while `build` is empty intentionally makes `publish` eligible. Refilling `build` after one exact `publish` head was dispatched does not revoke that in-flight head; it blocks the next `publish` decision after the exact receipt arrives.

**Queue head work identity (`#claimdispatchidentity`).** Claims, `queue_subagent_dispatch`, mid-turn steering, in-session drainability and preflight head selection identify a queue head by one shared key, its *work identity*. Lifecycle and priority markers (`🚧`, `⏭️`, `📌`) and leading intent/preset tags (`#subagents`, `#subagent:`, `#gh-fix`, `#bug:`, meaning any leading `#tag`/`#tag:` token that starts with a letter and is followed by more text) are routing, not work, so they are ignored. An authored semantic `#id` remains authoritative. Every other executable prompt/work row is admitted with a trailing canonical `[#q-<stable>]`; this includes operator-authored executable children beneath generated Response, Choices, Next-action, and Action metadata. Exact slash controls such as `/clear` are supervisor/harness handoffs rather than prompt/work rows, retain their command bytes, and receive no q-ID. Generated metadata rows themselves never receive queue IDs. The q-ID is persisted only by binary-owned queue maintenance from the current editor-authoritative cut and through expected-current CAS; a parser, read-only probe, merge, or heuristic disk scan must not add or replace it. The q-ID follows the row across moves, strikes, retries, compaction, echo matching, claim generations, queue sync, lifecycle/report projection, and response lineage. A nested executable leaf keeps its own q-ID; its parent remains context only (`#nestlistlineage`). One bare `#tag` under two parents is two pieces of work. A row whose leaf is the word `pick` keeps that leading `#parent:` in its claim identity (`#sharedleafclaimidentity`), so `#choicetermcheck: pick`, `#flatcontextbullets: pick`, and `#duplicateordinalshift: pick` are three claims rather than the shared identity `pick`. Other free-text remainders of a leading intent tag stay stripped. The visible row stays the leaf. Editing only the tags or markers of a claimed line keeps its claim. A claim is bound to its line rather than its text (`#claimfollowedit`): an in-place edit of a claimed free-text line (a corrected URL, reworded prose, an appended note) carries the claim to the edited line, by the same edit alignment mid-turn steering uses, and steering forwards the edit to the claim's owner. A line with a different semantic `#id`, or a claimed line deleted while another is added elsewhere, is a different task and stays unclaimed. The narrow id-to-free-text exception is a backlog reconciliation that replaces an id-backed mirror with the exact tracked-item prose captured when the claim was made (`#claimtrackedalias`); a unique, unheld exact alias inherits the same claim so its running lifecycle marker does not disappear. Dispatch offers only live, executable heads (never a nesting parent's group label), which is the same set `agent-doc queue claim` resolves against. Per-line dispatch is offered when the head's work identity is new since the previous cycle's seed, or when an existing head gains subagent intent (`do [#a]` edited into `#subagents do [#a]`). A tag-only edit of a line that already had subagent intent is not new dispatch work. Full rules: `07-orchestration-commands.md` (queue-item claims).

**Legacy compatibility and migration.** Documents without q-IDs remain readable and executable: until the first successful authoritative admission, identity/echo/claim readers retain the historical normalized-text fallback. The first queue-maintenance mutation proposes all missing q-IDs on the editor's current cut, transfers exact live text claims to those IDs, and persists the proposal atomically. A losing CAS re-observes/reprojects; it never writes the stale proposal. Existing authored IDs and existing q-IDs are preserved byte-for-byte, except that a shared queue id is reconciled as described under *Shared queue ids* below; a generated collision is never silently reassigned. Operators can therefore migrate safely by running ordinary preflight/queue maintenance with the file attached to its editor; no direct mass rewrite is required. A q-ID is correlation metadata, not a new backlog/done semantic ID, so a free-text response still uses the Queue-prompt echo contract below rather than `--done q-…`.

**Shared queue ids are reconciled by preflight.** Claim fencing admits only one occurrence of an id, so a queue id that names more than one live executable row leaves every other copy unable to run or close. Preflight queue maintenance repairs this on the editor-authoritative cut, after queue convergence and before stable-id admission and the duplicate diagnostic (`agent_doc_queue::duplicate_id_reconcile`), and persists through the same queue-maintenance CAS:

- *Same work.* Copies of a generated `[#q-…]` id at the same place (same queue component and ancestor path) whose work text is identical once the binary-owned projection, heading marker, priority pins and trailing generated id are removed collapse to one row. The kept copy is the one with claim or lifecycle state (an owner annotation beats a lifecycle marker, which beats a bare row; ties keep the earliest), byte for byte and with its id. A copy is removed only when it is one line with nothing nested beneath it and is not its parent's only item; otherwise it is treated as different work. A `⟦effect:N⟧` ordinal is work identity, so lawful repeats that convergence kept stay distinct. A q-ID is minted once per row, so a shared one with the same work is a copied row; identical copies of an authored id (`do [#alpha]` twice) are the operator's own repeat of a tracked item and stay, fenced so they run one at a time.
- *Different work, generated id.* The copy that owns the `[#q-…]` keeps it: the copy a live (dispatch-blocking) ledger claim holds, matched by the claim's work text, else the only copy showing an owner annotation, else the earliest. Every other copy gets a fresh deterministic q-ID that no row or text in the cut uses. A copy whose id is its trailing generated annotation has that annotation replaced; a copy whose id appears only inside its prose (`… awaiting re-review [#q-…])`) keeps that reference byte for byte and receives its own trailing id.

Because the claimed copy always keeps the id, no claim moves, and follow-up lineage (`[#q-…] follow-up:`), `Related` edges, and todo/backlog links that name the id keep resolving to the copy that owns it. A family the binary cannot decide is left unchanged, its `> **Duplicate #id · N of M:** … ▫️` projection and `queue_prompt_identity_duplicate` warning stay, and the undecided cause is logged as `preflight_duplicate_queue_id_unresolved`: copies showing different claims, a live claim that matches no copy or is not yet projected onto one, conflicting lifecycle projections on identical copies, or the same work mirrored in two queues, or an authored semantic id (such as `do [#build]`) that names rows with different work, since the binary never renames an operator's link to a tracked item. The same work shown in two queue components is a mirror of one identity (`#queuemirrormarkers`), never split by a fresh id, and is left to `queue prune-duplicates` routing. An unreadable claim ledger skips the repair for that pass.

**Queue writes never hand a new row another live row's generated id.** Preflight cannot decide a shared id once each copy is held by a different claim, and `queue claim --refresh` then fails on the second copy, so the commands that write row text refuse to create the shared id in the first place. `queue add`, `queue follow-up`, `queue edit --text`, and the follow-up rows `queue report-complete` queues from a hand-back's action items all pass their successor through `agent_doc_queue::duplicate_id_reconcile::remint_borrowed_ids` before the write. A row the command adds or rewrites whose identity is a generated `[#q-…]` that a live row of the planning cut already owns (the trailing token, as when a coordinator pastes `fix X [#q-5d62ae9c26ec]`, or a prose reference the row would otherwise be keyed by) is re-minted rather than refused: a fresh deterministic `[#q-…]` is appended as its own trailing id, and the cited id stays in its text byte for byte as a reference (`fix X [#q-5d62ae9c26ec] [#q-…]`). A refusal would drop a worker's hand-back, and citing another row by id (`re-run CI on [#q-x]`, `follow-up on [#q-x] please`) is legitimate. A `queue edit --text` that drops the edited row's own `[#q-…]` gets that id back instead of a fresh one, so its lineage holds. Rows that already existed keep their bytes; when a command rewrites the owner's own text and no pre-existing row still holds the id, the rewritten row keeps it. Another copy of a live row's exact work (a mirror or a repeat), authored ids (`do [#alpha]`), and struck rows are never re-minted here. Each re-mint is logged as `<command>_borrowed_queue_id_reminted id=<cited> fresh_id=<new>` and reported on stderr, and `queue add` and `report-complete` name the row as it now reads.

**Queue prompt ids are per row (`#gh393`).** The mint seed includes the ancestor path, so a q-ID admitted under one parent is not reused for the same leaf under a different parent after the first row is gone. A row that already shows `[#q-…]` keeps that id when it moves. A leading preset whose remainder is only `[#q-…]` stays free text (`--ack-text`), not `--ack-id <preset>` and not `--ack-id q-…`. An already-shared id resolves by the exact nest vector, then the exact identity, then the owner fence; an authored alias is only the fallback when those match nothing. One unresolvable row does not block an unrelated `--done` or `--todo-add` beside it.

**Non-ordering queue relations.** A queue item may own one inert child declaration `- **Related:** [#id] [#id]`. Targets are any identified queue prompt in the same document, including siblings and cousins in another local queue. `Related` does not affect readiness, order, `after=`, claims, selection, or consumption. One declaration produces forward edges and computed backlinks/navigation in preflight output without editing the target row. Duplicate edges, dangling targets, duplicate item IDs, malformed/empty declarations, self-relations, and multi-item cycles are diagnostics. The reserved declaration row is inert even when malformed. A separately authored nested bullet beneath it is ordinary operator content and follows normal promptability/ID admission; generated relation metadata never makes its children inert by containment.

Claim resolution and storage use the marker-free head text: a projected lifecycle prefix such as `⚠️` after requeue may select the claim attempt, but it is never copied into `QueueClaim.item_text`, CLI claim output, claim anchors, or generated start/release handles. Operator-authored priority pins remain part of the displayed head text.

**Activation resolution (preflight):** Preflight detects the `agent:run` component and resolves activation in priority order:

1. **Legacy `auto` attribute** — `<!-- agent:run auto -->` activates immediately when prompts exist, but binary-owned writes must strip it from any queue tag they touch.
2. **Start fence at head** — bare `--- start` is consumed and activates; `--- start at <time>` defers (emits `queue_deferred: true`, `queue_start_at`).
3. **Exchange trigger** — user writes `do queue` or `run queue` in the exchange.
4. **Persisted state** — `queue_active: true` in frontmatter (set on activation, cleared on drain).

On activation, preflight emits `queue_active: true`, `queue_prompts: [...]` (the raw ordered row texts of the live queue heads), `selected_queue_prompts: [...]`, and `queue_trigger` (how the queue was activated). `selected_queue_prompts` is the agent-facing prompt: each entry is the submitted `#nestsubmit` form (context packet, nest vector, prompt tree) of a head this cycle runs inline, and it is empty when every head is claimed, held, or listed under `queue_subagent_dispatch`. `queue_prompts` stays for backward compatibility (non-empty checks, older consumers) and is never the prompt (`#nestleafselect`).

When the queue drains to empty: `auto` is stripped from the opening tag, `queue_active` is cleared in frontmatter.

**Consumption (Phase 3/4):** After a successful response write (via `finalize` or `write --commit`), strict closeouts first clear the remaining pending-maintenance / pending-guard gates. Only then is the consumed prompt marked complete in the `agent:run` block as `- ### ~~prompt text~~` before the commit boundary so the same git commit can capture both the response and the queue advance. Queue consumption requires one of three prompt proofs: the current diff contains the exact queue-head prompt, the run path supplied a queue-synthetic diff for the active head, or the closeout explicitly resolved the head `do #id` with `--done <id>`. An empty baseline/current diff, or an unrelated prompt such as `#next-steps` that was already present in the baseline, must not consume the active head by itself. Missing-response materialization repairs, including `write --commit` with empty stdin and Codex Stop-hook recovery, preserve the current queue head and `auto` attribute unless the repair carries explicit head proof such as a matching `--done <id>` or `### Re:` topic. If the live document head differs from the pre-turn snapshot head because the operator inserted a new queue prompt while the turn was running, that insertion is preserved as realtime future queue state; the current closeout consumes the snapshot/selected head if it still exists in the live queue, otherwise it no-ops/fails closed instead of consuming the operator's new line. If the closeout explicitly resolves multiple contiguous queued `do #id` prompts with repeated `--done <id>` flags, those head prompts are consumed together; consumption stops at the first unresolved or non-matching queue prompt. Queue-head proof normalizes the navigation heading and leading priority markers (`:pushpin:`, `:round_pushpin:`, and their aliases) before classifying `do [#id]`, so a pinned id-backed head is not treated as free text and cannot be consumed merely because an unrelated response exists. The file and snapshot transforms are both proven first, then written in sync so change detection works on the next cycle.

- **Auto-strike of resolved head prompts (preflight maintenance):** Before dispatching the head, preflight walks leading `Prompt` entries and rewrites any whose `#id` is already resolved into `Completed` (`~text~`) entries. An id counts as resolved when present in `agent:done` (canonical) **or** in `agent:review` with the pending-gate marker `- [/]` (code-complete, awaiting an external gate). A newly admitted prompt or any currently-open backlog item is a fresh incarnation even when it deliberately reuses a historical done id (`#qrepeatid`), so adding the same queue task again executes it again; the live backlog checkbox keeps that incarnation authoritative across maintenance retries until closeout reaps it. A review-gated head carrying an explicit operator verdict after `[#id]:` is also a fresh incarnation: that queue item is the input that releases the gate, so it remains executable. The pending-gate inclusion unblocks queue stalls when a do-item lands a contained phase of a multi-phase plan but the parent item stays gated for remaining phases. Strike scanning stops at the first head prompt whose id is not resolved so the next live head stays intact for the normal consumption path. The strike telemetry log line records `source=done` vs `source=review_gated` so audit can see which path advanced the queue.
- **Spent prompt-preset pause repair (`#qpresetstrike`):** Controller dispatch must not replay a stale `queue_paused` receipt whose reason says `"<preset> preset head is spent"` after the live queue no longer contains that preset token. On dispatch it revalidates the pause against the current document: absent head clears the pause and proceeds; present registered preset head is consumed through the normal queue consumer, then the pause is cleared. Non-spent operator pauses remain fail-closed.
- **Stale-supervisor queue pause recovery (`#jbrestale`):** A `queue_paused` churn-stop caused by a stale route-owned supervisor is recoverable exactly once. Current controllers tag the bail with `supervisor_restart_redirect`; route also recognizes the legacy markerless `failed_stage=queue_paused reason=#qchurn ... stale host supervisor pid<N> ...` shape so an old supervisor can be restarted and retried instead of surfacing a JetBrains `Run Agent Doc` error. If the stale pause names a dead PID and the pause row predates the current system boot, dispatch clears that stale pause before blocking auto-start.
- **Backlog→queue sync is activation-scoped and non-destructive (`#backlog-queue-sync-pending-add-amplification`):** when an `agent:backlog` carries the `queue` attribute, preflight mirrors its active ids into `agent:run` only while the queue is **not yet a persisted-active go loop** (`queue_active` was not already `true` coming into the cycle). Once the loop is running, a freshly-added backlog id (e.g. a follow-up captured via `--backlog-add` mid-loop) is **held out** of the live queue — it joins on the next activation — so capturing follow-ups cannot grow the running queue unboundedly or trip `pending_done_guard` each finalize. `queue=sync` owns only canonical top-level `do [#id]` mirror rows: it may drop stale rows of that shape, but it must preserve every operator-authored queue-tree row byte-for-byte, including free-text bullets, fences, prose, preset notes, bare `#preset` leaves, annotated id references, and nested directives (`#review-first-sync-preserve`). Preserved rows' referenced ids count as already represented, so sync does not add duplicate mirror rows for them. `queue=append` and `queue=prepend` also preserve existing entries. Ids already present as queue heads are unaffected. `agent:icebox queue` is ignored with a warning; use per-item enqueue or move the item to backlog.
- **`go` opts into continuous-backlog-loop on a drained queue (`#backlog-queue-empty-active-repopulate`):** the activation-scoped hold above has one exception. When the queue carries the `go` control (frontmatter `queue: go` or marker-side `go`) **and** the live queue is **fully drained** (0 un-struck prompts), preflight repopulates from the full active backlog instead of holding — so a `go` queue keeps working the backlog continuously. Marker-side `start` is a start trigger, not a continuous-loop opt-in. Without `go` (a plain persisted-active queue), a drained queue stays drained (**drain-then-stop**). The repopulation is amplification-safe because the queue is empty, and self-terminating because only `Open` (`[ ]`) backlog items are mirrored: items processed and marked `[/]` (gated) or `[x]`/`agent:done` per the `do #id` closeout rule drop out, so the loop ends when no `Open` backlog item remains. If both queue and backlog are empty, `go` does not promote parked icebox work.
- **Boundary-displacement repair (`#queue-completed-items-escape-below-component`):** struck queue items must stay inside the `agent:run` component span (struck, until reaped to `agent:done`). A post-commit CRDT/boundary merge can displace a struck `- ~~…~~` queue line past `<!-- /agent:run -->` into the neighbouring parking-lot HTML comment, where it renders invisibly and accumulates as orphaned residue. `template::repair_queue_struck_items_escaped_below_marker` (run by preflight queue maintenance and by the visible-write normalizer) removes any struck queue-shaped line — body carrying a `:round_pushpin:`/`:pushpin:` marker or a `do`/`re` directive — that sits **outside every agent component span** below the queue close marker. Real component content, legitimately struck items still inside the queue, and ordinary scratch-comment text (generic `- ~~note~~` with no pushpin/directive) are left untouched.
- **Drain:** When the last prompt is consumed, the queue body is cleared, `auto` is stripped, and `queue_active` is cleared.
- **Fail-closed proof for required closeouts:** When `queue_active: true`, required closeouts must be able to prove the same head prompt, or same contiguous done-backed head prompts, were completed or drained from both the live file and the snapshot before mutating either side. Missing/malformed queue state, missing snapshot state, or file/snapshot head mismatch aborts the closeout before commit.
- **Stop fence at head:** If the next entry is `--- stop`, preflight halts the queue (strips `auto`, clears `queue_active`), consumes the fence, and emits `queue_halted: "stop_fence"`. No prompt is dispatched.
- **Time gate at head:** If the next entry is `--- start at <time>` and the time hasn't arrived, preflight emits `queue_deferred: true` and skips the cycle. When the time arrives, the fence is consumed and the next prompt dispatches.
- **Item modified:** If the head prompt's text differs between snapshot and file for a queue that was already active in the snapshot, preflight halts with `queue_halted: "item_modified"`. The user must restart the queue explicitly.
- **New activation snapshot:** If the queue was inactive in the snapshot and the current file newly activates it with `auto`, a start fence, or an exchange trigger, the current queue body is the operator-authored input for this cycle. Preflight must not treat the changed head as an item-modified halt; it persists the newly activated queue body and `queue_active: true` to the snapshot so closeout can prove and consume the same head prompt.
- **Appended items:** New items added after the head prompt are not a halt — only the next-to-consume item triggers change detection.

**Parsing rules:**
1. Lines starting with `- ` at column 0 → single-line prompt. The parser accepts legacy rows without `### ` and rows with the heading inside old strike markup; maintenance renders the canonical `- ### …` form. Indented child rows retain their authored list syntax and do not receive a heading.
2. `~~~prompt` opens a multi-line prompt fence; `~~~` closes it.
3. Bare `---` (not followed by ` start` or ` stop`) opens a multi-line prompt fence; matching `---` closes it. A `---` line inside a balanced Markdown code fence (a pasted log) never closes it.
4. `--- start`, `--- start <time>`, `--- start at <time>`, `~~~start` → start fence.
5. `--- stop`, `~~~stop` → stop fence.
6. Blank lines between items are ignored.
7. Column-zero prose after a live free-text list item or thematic separator is a bare multiline free-text prompt. Consecutive prose and directly following blockquote lines stay in the same prompt; an attached blockquote also makes the paragraph self-identifying when it reaches the queue start after the preceding item is consumed. A thematic break (`---`, `***`, `___`) separates prompts. Other content outside list items, prompt fences, or control fences is inert `Freeform`; a balanced ordinary Markdown code fence is one inert block, so list-looking lines inside pasted evidence are never prompts.
8. A narrow recovery recognizes non-native prose plus a balanced Markdown code fence as one exact-span multiline prompt when an explicit request appears before or after the fence and no later non-empty queue-native item exists. Already-completed rows may precede it. A trailing empty list placeholder does not block recovery and is never runnable.
9. **Pasted multi-line heads (`#multilinequeuehead`).** A bullet-less title run (one or more non-indented prose lines) immediately followed by a balanced Markdown code fence is one multiline prompt when it is *introduced*: the previous non-blank line is a `---` separator, or it sits directly beneath another multi-line item (a `---` / `~~~prompt` / `~~~done` fence or another head of this shape). Further balanced fences separated only by blank lines belong to the same head. The head ends at its last fence closer, and the next non-blank line must be a boundary: the end of the queue, queue-native syntax, or another introduced title-plus-fence head. Each operator-pasted block is therefore its own head, in operator order (`#qauthorder`); a block pasted directly after another is never folded into it. A single `---` right after the last fence is the head's trailing separator when a boundary follows it; otherwise it stays to open the next `---` fence. An unpaired `---` directly above such a head is that head's leading separator, so it cannot later pair with a newly typed `---` and re-segment the queue. A lone title plus fence with no introduction stays inert evidence under rule 7 unless rule 8 or `#qfreetext-sep` claims it. The Markdown-AST overlay enumerates these heads with the same shared grammar (`overlay::queue_fenced_title_block`), so strike, claim, consume, and the residue guard address the same node. Only the head's first line can name its tracked id: a `[#id]` quoted inside the pasted log never makes the head id-backed. `queue claim` / `queue brief --item` accept the head's title line when exactly one live multi-line head starts with it; several heads with the same title are ambiguous and must be named by their full text.

Single-line list prompts and canonical multiline prompt fences are one ordered,
AST-addressable item sequence. Node-keyed consumption of a multiline live item
renders `~~~done` / `~~~` around the same prompt text; unstrike restores the
bare `---` / `---` live shape. A `~~~done` fence is the item's own completion
marker: the `#ftstrike` ` — auto-struck: …` note is appended only to a
single-line `~~text~~` strike, never to the fence's closing `~~~` line (an info
string there leaves the fence unclosed, swallowing the component's close marker
so every later projection fails with `unclosed component`). The strike also
drops the in-progress marker from the fence body's first line
(`#multilinequeuehead`). A narrowly recovered prose-plus-fenced-diagnostic
head that has no AST node key is consumed only through the exact byte range
returned by the queue parser; that range alone becomes a canonical `~~~done`
item, and later queue bytes are preserved. A malformed or unknown surface that
has neither an exact parser range nor an AST node key fails closed before
mutation.

**Single-line strike rendering.** Every single-line strike renders through
one formatter, `agent_doc_element_queue::render_struck_row_body`, as
`- ~~work~~`. This covers the Markdown-AST node-keyed consume
(`mutations::consume_nodes`, the structural `strike`/`consume` op that editors
apply through the native library), the bare-consume fallback of the orphan
`queue consume --id` strike, and the queue-entry strike paths that build a
completed entry. `work` is the row's trimmed text without its attempt
projection prefix (`strip_attempt_projection_prefix`): lifecycle markers
(`☑️`, `🔄`, `📥`, …), pins, exact-attempt owner annotations
(`[#subagent:x#1]`, legacy `⟦…⟧`), and the bare `🙋` glyph never land inside
a strike. A row that is only projection keeps its trimmed text. The closeout
`#ftstrike` note may follow *outside* the wrapper (`- ~~work~~ — auto-struck:
…`). The note is document text, not work identity: the queue parser returns it
apart from `work` (`QueuePrompt::note`, everything after the ` — auto-struck: `
separator, including a trailing `addressed-at` annotation), and every full
queue-body re-render (`document_queue::render`: the preflight `queue=sync`
rebuild, free-text admission, and any other parse → render pass) writes it
back after the wrapper byte for byte (`#strucknotekeep`). The
`~~~~work~~ — auto-struck: note~~` restrike artifact re-renders as the
canonical `~~work~~ — auto-struck: note` and keeps its note. Past the projection prefix, `work` is kept byte for byte: the strike
never escapes, re-pairs, or rewrites backticks, links, or images inside it.
Under GFM (cmark-gfm, markdown-it in VS Code, the `intellij-markdown` parser
in JetBrains, `pulldown-cmark`) that wrapper is exactly one strikethrough span
over the whole work text, including work text with inline code at either
edge, unbalanced backticks, `~~` inside a code span, links, and images. Code spans pair *inside* the strike and cannot move its
delimiters. Readers return `work` as the item text. Striking a struck row again
is a no-op, and the `#ftstrike` note is never added twice. A struck row whose
code spans look wrong is showing its own operator text. For example, a row that
quotes another row in single backticks, where the quoted row holds its own
backtick spans, pairs its backticks the same way before and after the strike.
Quote such text with a longer backtick run (```` `` … `` ````) instead.

**Addressed-at annotation and recent-row projection (`#recentrunmarkers`).**
Every closeout transition that changes a visible single-line queue row from
live to struck appends one canonical UTC annotation,
`⟦addressed-at:YYYY-MM-DDTHH:MM:SS.mmmZ⟧`, outside the strike wrapper and after
any `#ftstrike` note. The timestamp is derived from the turn cycle start, so
retrying or recomputing the same cycle is idempotent; a row that already has
the annotation is never restamped. The annotation is durable evidence, not
work identity or lifecycle state, and therefore remains in the markdown.
When the transition is backed by a materialized assistant response, the same
row also appends `response: <response-cell-id>`. The id is the stable,
content-derived exchange response-cell identity; searching it finds both the
answer and every managed-list prompt that answer addressed. Replaying closeout
does not duplicate the backlink, and an older struck occurrence of identical
prompt text is never relabeled.
Editors sort all annotated rows across the document's queue components and
derive `①`, `②`, and `③` for the newest three, with strongest-to-weakest row
highlights. Moving the caret onto one of those rows acknowledges only that
editor's transient highlight. It does not remove the annotation or rank, and
the transient acknowledgements reset when the derived top-three projection
changes.

Known gap: work text that begins or ends with `~`, or ends with `\`, does not render
as a strike (a leading `~` turns `~~~…` into a fenced code block).
