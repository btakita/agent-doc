# Document Format

## Structure

Session documents are markdown files with YAML frontmatter:

```markdown
---
agent_doc_session: 05304d74-90f1-46a1-8a79-55736341b193
agent: claude
---

# Session: Topic Name

## User

Your question or instruction here.

## Assistant

(agent writes here)

## User

Follow-up. You can also annotate inline:

> What about edge cases?
```

The canonical hierarchy is one optional document-title H1, H2 for managed
top-level components, and H3 `### Re:` headings for assistant response cells
inside Exchange. Newly scaffolded empty documents receive `# Session: <file
stem>`. Older documents without an H1 remain valid and are not rewritten just
to add one.

## Frontmatter fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `agent_doc_session` | no | (written by `agent-doc init`) | Session ID for continuity. The older spelling `session` is still read. |
| `agent` | no | `claude` | Agent backend to use |
| `model` | no | (agent default) | Model override |
| `branch` | no | (none) | Git branch for session commits |

All fields are optional and default to null.

## Frontmatter parsing

Delimited by `---\n` at the start of the file and a closing `\n---\n`. If frontmatter is absent, all fields default to null and the entire content is treated as the body.

## Macros

Macros are named, reusable instructions. A session document can define
its own `macros:` (`prompt_presets:` and `presets:` remain permanent aliases,
and agent-doc writes the map back under whichever key you used), or a project can
provide defaults for every session below its nearest `.agent-doc/` directory.
Put project defaults in `.agent-doc/project.md`:

```markdown
---
macros:
  "#review": Review the change and run focused tests.
  "#release":
    prompt: Prepare and publish the release.
    runbook: runbooks/release.md
    model: opus
    effort: high
---

# Agent Doc project defaults
```

Invoke a macro by writing its name wherever you would submit a prompt. For
example, add `#review` to the session's exchange, or add `- #review` to an active
`agent:run`. Agent Doc expands the name to its instruction during preflight;
an associated runbook is loaded only when that macro is invoked.

`agent:run` is the canonical runnable-work component. Existing
`agent:queue` components remain fully supported as a compatibility alias; Agent
Doc preserves their spelling, while new documents and generated components use
`agent:run`.

An artifact session is one of those template sessions aimed at one or more
plans or specs. `agent-doc init <SESSION.md> --artifact <ARTIFACT.md>` writes
the files; repeat `--artifact` for more than one. The session keeps
`agent_doc_format: template`, `agent:run`, and `agent:exchange`, and its queue
names each artifact path. `agent-doc artifact bind` and
`agent-doc artifact unbind` attach and detach a path after init. The artifact
is ordinary markdown: no `agent:*` marker, no `agent_doc_format`, and no
`## Draft`. There is no `agent:artifact` element. An existing ordinary markdown
artifact is left unchanged; init still refuses an artifact that is already an
agent-doc session. Closeout commits the control file. An artifact is not
committed merely because the turn ended.

Structured macros may also declare `model`, `effort` and `agent` for
queue-dispatched subagents. Queue-marker overrides win, then item-specific and
queue macros, then the session's `subagent_model` / `subagent_effort` /
`subagent_agent` defaults. Omitted policy inherits the harness coordinator
settings. Any queue row, and any ` |>` hand-off stage, can pick its own
harness, model and effort with trailing tokens, which win over all of these
(a stage's tokens win over its row's): `- #review agent=codex` runs that row
on Codex, and `- #address |> #adversarial agent=codex` runs the review stage
on Codex. Preflight warns about an `agent=` token it cannot read (inside a
block sub-prompt, or not in the row's trailing settings run). An
unknown or uninstalled harness refuses the stage instead of falling back. The
row then rests `⛔ ⟦agent=<name> unavailable⟧` and is not offered for dispatch
until the harness is installed or the stage's `agent=` changes; the next queue
pass returns it to `📥`. A
coordinator on another harness (Claude Code for a Codex stage, or the reverse)
does not spawn that worker itself: after `queue claim` it runs
`agent-doc queue launch <FILE> --item <ITEM> --owner subagent:<label>
--generation <N>` in the background. That starts the worker in its own agent:
a normal interactive `codex` / `claude` TUI in its own detached tmux session
(`adw-<item>-g<N>`; attach with `tmux attach -t =adw-<item>-g<N>`), which
never takes focus from your panes. The brief is its first prompt; it writes
its report to the file the brief names, and agent-doc reports that file
through `queue report-complete` and removes the session. `--headless` runs
`codex exec` / `claude -p` instead. `agent-doc queue watch <FILE> --item
<ITEM>` prints one line per worker state change or step and exits when the
worker ends, so a Claude Code coordinator attaches it to `Monitor`.

Project macros are live defaults, not a copied project template. Changes to
`.agent-doc/project.md` apply to existing session documents without rewriting
them. A session-local macro with the same exact name overrides the project
value; an unfinished or null local declaration also masks the inherited value
while it is being edited. Macros and `agent:rules` are inherited. Other
frontmatter fields stay document-local. Macro inheritance walks every ancestor
project file and overlays nearer names. Rules use that same walk: preflight
reads every `agent:rules` body in each existing `.agent-doc/project.md`,
farthest ancestor first and in file order within a file, then every
`agent:rules` body in the session document, in file order. A nested `.git`
does not hide an ancestor project file. Session rules add to those project
rules. They do not replace them. A markdown list is one rule per item.
Free text is included as written. Multiple `agent:rules` elements are allowed
in a project file or the session document. The rest of a project file's body
is not inherited. An `agent:rules` item written `principle [#id]: <statement>`
is a first principle: the agent decides from it without asking when it
settles a question, and cites it. Principles also come from the global file
`~/.config/agent-doc/principles.md`; a nearer principle with the same id
replaces a farther one.

## Interaction modes

### Append mode

Structured `## User` / `## Assistant` blocks. Each run appends a new assistant response.

### Inline mode

Annotations anywhere — blockquotes, edits to previous responses, comments in the body. The diff captures what changed; the agent addresses inline edits alongside new `## User` content.

Both modes work simultaneously because the run sends a diff, not a parsed structure.

## Components

Documents can contain **components** — named, re-renderable regions marked with HTML comment pairs:

New template documents use the queue-centric managed order `status`, `run`,
`review`, `todo`, `backlog`, `icebox`, `notes`, `done`, then `exchange` last.
When a command must create a missing managed component, it uses that relative
slot without moving existing components. Older valid documents keep their
established order.

```markdown
<!-- agent:status -->
| Field | Value |
|-------|-------|
| build | passing |
<!-- /agent:status -->
```

Components are updated via `agent-doc patch` or by agents/scripts. Their content can be replaced, appended to, or prepended to based on configuration in `.agent-doc/components.toml`.

Regular HTML comments (`<!-- like this -->`) remain a private scratchpad — they're stripped during diff and never trigger responses. Component markers look like comments but are structural and preserved.

See the [Components](components.md) guide for full details.

## History rewriting

Delete anything from the document. On next run, the diff shows deletions and the agent sees the cleaned-up document as ground truth. This lets you:

- Remove irrelevant exchanges
- Consolidate scattered notes
- Restructure the conversation
- Correct earlier context
