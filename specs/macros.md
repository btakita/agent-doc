# Macros: parameterized prompt presets

## Decision

A prompt preset is a **macro**: a named prompt body that a queue row, a prompt
line, a marker attribute, or another macro body invokes by `#name`. Macros may
declare parameters. A call passes arguments as `#name(args)`, with the `(`
directly after the name, following the C preprocessor rule. A bare `#name`
stays the no-argument invocation and keeps working exactly as before.

This spec replaces the `{{arg}}` sketch of Phase 8 in
[proposals/deterministic-escape.md](proposals/deterministic-escape.md).
Inheritance, harness selection, and the bare/explicit `{{#name}}` nested
references are specified in
[project-preset-inheritance.md](project-preset-inheritance.md); this spec only
adds what parameters change.

One shared grammar implements every `#name` scanner: the prompt-contract
hashtag scan, queue-row macro discovery, the marker `macro=` value parser,
and the nested-body interpolator all use
`agent_doc_frontmatter::macro_call`.

## Rollout

Complete. Every part below is implemented:

- the shared call parser, `#name(args)` calls with positional and named
  arguments, the trailing-word form, `params:` and inline signatures,
  `{{param}}` placeholders, calls inside bodies, brief `calls:` bindings,
  fail-closed argument errors, and `do`-target skipping of call names;
- the user-facing rename from "preset" to "macro" (see [Naming](#naming)).

## Naming

- Frontmatter: `macros:` is the canonical key. `prompt_presets:` and
  `presets:` are permanent aliases.
  - agent-doc writes the map back under the spelling the operator used. A map
    written where the document spells none is written as `macros:`.
  - A document may spell more than one key. The maps merge, and on a name
    collision `macros` wins over `prompt_presets`, which wins over `presets`.
    An unrelated write keeps every block verbatim; a write that changes the
    map collapses them into the earliest spelling present.
- Marker attribute: `macro=` is canonical. `preset=` and `presets=` are
  permanent aliases of that one attribute (`#presetattralias`).
  - Several nonempty spellings with one shared trimmed value are that one
    value.
  - Different nonempty values fail closed: no value is applied, preflight
    reports the disagreement, and the brief's status is
    `conflicting_preset_attrs`.
- User-facing text (warnings, hints, the brief's "macro lookup table", and
  the skill runbooks) says macro.
- Machine-read names keep their `preset` spelling so tools that parse them
  keep working: JSON fields (`presets`, `preset_attr_conflict`,
  `prompt_preset_expansions`), status values (`unresolved_preset`,
  `conflicting_preset_attrs`), warning codes (`unresolved_component_preset`,
  `prompt_preset_shape`), the `--preset` flag of `agent-doc runbook create`,
  the `preset #name` prompt line, and the `PRESET-DONE` token.

## Calls

- `#name(args)` is a call only when all hold:
  - `(` touches the name with no space;
  - the name is a defined macro (an undefined `#word(` is plain text, so
    `#455(see…)`, headings, and link anchors never parse as calls);
  - the call closes on the same line.
- `#name()` is an explicit call with no arguments.
- `#name` with no parentheses is the bare form. For a macro without `params`
  it behaves exactly as before.
- A `#name` token starts at a `#` that is not preceded by a name character
  (`A-Z a-z 0-9 - _`) or another `#`, so URL fragments such as `page#review`
  and `##review` are not macro references.

### Argument values

- A value ends at the next top-level `,` or `)`.
- Whitespace at both ends of a value, and around `=`, is trimmed. Whitespace
  inside a value is kept as written.
- These spans do not end a value and are kept whole, delimiters included:
  - a backtick code span (a run of N backticks closes on the next run of N);
  - balanced `(...)`, so `https://en.wikipedia.org/wiki/Rust_(programming_language)`
    works unquoted;
  - balanced `[...]`, so `[a, b](url)` and `[#id]` work.
- A value is quoted only when it starts with `"`. Inside quotes the only
  escapes are `\"` and `\\`; every other backslash is literal (Windows paths
  survive). Only whitespace may follow the closing quote before the next `,`
  or `)`.
- A `"` in the middle of an unquoted value is literal (`say "hi" twice`).
  Single quotes are never quote marks.
- Quotes are needed only for a top-level `,`, an unbalanced bracket, or
  positional text that starts with `word=` (for example `?ids=1,2`).

### Named and positional arguments

- An argument is named when it starts with `identifier =`. It splits at the
  first `=`, so `q=a=b` binds `q = "a=b"`.
- Identifiers start with a letter or `_`, followed by name characters.
- Positional arguments come first, as in Python, and bind in `params` order.

### Trailing-word form

- `#name word` binds that one word when the macro has exactly one required
  parameter and no parentheses follow the name.
- A trailing `:`, `,`, `;`, or `.` is stripped from the word, so
  `#gh-fix https://github.com/o/r/issues/457:` binds the bare URL.
- If the next word starts with `(`, it does not bind; the error tells the
  operator to remove the space.
- For a macro with no required parameter, trailing text stays prose.

### Errors fail closed

Each of these makes the call unresolved. It flows through the same path as an
undefined macro: the subagent brief's status is `unresolved_preset`, it
reports `AUTHORIZATION NOT RESOLVED` with the reason, and it grants nothing
beyond the verbatim item text. The marker preflight warning
(`unresolved_component_preset`) also names an inline definition whose
signature or body does not parse; argument mismatches are reported when the
brief binds the call. A malformed call in a queue row still keeps its head in
directive position, so it is found and fails closed rather than being read as
prose.

- a named argument that is not a declared parameter;
- the same parameter given twice, by name or by position plus name;
- a positional argument after a named one;
- more positional arguments than parameters;
- a required argument missing;
- an empty slot (`a, , b`, or a trailing `a,`);
- a bare `foo=` (write `foo=""` for an empty value);
- an unclosed `(`, `[`, `"`, or backtick, or a stray `]`;
- arguments passed to a macro that declares no `params`.

## Definitions

A structured macro declares a parenthesized `params:` signature beside its
body:

```yaml
macros:
  "#port":
    params: (pr, to=main)
    default: Cherry-pick {{pr}} onto {{to}}, then run the checks.
```

- Each entry is `name` (required) or `name=default` (optional). A default
  uses the argument value rules above, so `to="a, b"` is a quoted default.
  Quote the whole signature as a YAML string if needed, for example
  `params: '(pr, note="lane: QA, #review")'`.
- YAML sequence declarations such as `params: [pr, to=main]` are deprecated.
  Existing sequences still bind the same parameters and defaults. Document
  preflight reports a warning naming the macro and the replacement syntax.
- A required parameter may not follow an optional one, and a name may appear
  only once. A malformed `params:` makes the macro fail closed with a
  diagnostic naming the entry.
- `default:` (or the legacy `prompt:`) remains the body, and harness keys
  (`claude`, `codex`, `opencode`, `grok`) still select a per-harness body.
- A marker may define a macro inline with a signature:
  `macro="#port(pr, to=main): Cherry-pick {{pr}} onto {{to}}"`. This is a
  definition for the queue's rows to call (`- #port(200)`); unlike the
  parameterless inline form, it is not applied to every row, because a row
  that passes no arguments has nothing to bind. A malformed signature or body
  shadows any frontmatter macro of the same name as unset, so it fails closed.
- The inline form `macro="#name: body"` without parentheses is unchanged.
- A marker may also call a defined macro with arguments:
  `macro="#port(pr=200)"`. A bare marker reference to a macro with a
  required parameter (`macro="#port"`) fails closed: there is no argument.

## Bodies

- `{{param}}` marks where one call's argument goes. It sits beside the
  existing `{{#name}}`, which references another macro. `#` means the document
  or project scope; no `#` means one call.
- Placeholders are read only in macros that declare `params`. In those
  macros:
  - an undeclared `{{x}}` fails closed (Phase 8's reserved
    `{{step.<name>.*}}` placeholders therefore fail closed until they exist);
  - a declared parameter the body never uses is allowed;
  - `\{{` writes literal braces.
- Bodies of macros without `params` are unchanged: `{{x}}` and `\{{` are
  literal text.
- Bodies are parsed before anything is substituted. A call inside a body,
  `'#ship': '#adversarial({{pr}}): #push'`, passes the caller's `pr` through by
  reference: the callee's `{{pr}}` becomes the caller's `{{pr}}` placeholder.
- A bare reference inside a body to a macro with a required parameter must
  pass it (by parentheses or the trailing word) or the body fails closed.
- Argument values are inert text. They are never scanned again for macros or
  placeholders: a row value `note=see #auth` cannot switch on `#auth` (macros
  carry authorization), and a row value `{{to}}` fills nothing.

## The subagent brief

The brief keeps bodies unexpanded ("symbols remain unexpanded"). For a macro
that declares `params`, the lookup table shows a parameter list, the body, and
every call the item makes with its bindings:

```yaml
  # source: item macro
  "#port":
    params: [pr, to=main]
    body: |-
      Cherry-pick {{pr}} onto {{to}}, then run the checks.
    calls:
      - text: "#port(pr=200, to=release-0.35)"
        bind: {"pr": "200", "to": "release-0.35"}
```

Macros without `params` keep the existing `"#name": |-` entry.

## Ids inside macro arguments

- Ids are global names, so any argument slot can carry one:
  `#adversarial([#an-id])` and `#adversarial(#an-id)` both name `#an-id`.
- An id inside a call's arguments resolves as a reference to that tracked
  item. Prefer `[#id]` there: only that form is highlighted and counted by
  `collect_tracked_ids` in `agent-doc-syntax`.
- `do` targets skip call names. In `do #adversarial(#an-id)`, the
  `#adversarial(` head is a call, not a target, so the directive targets
  `an-id` only. Any `#name` directly followed by `(` is treated as a call head
  by `do_directive_target_ids_in_line`, `explicit_do_directive_target_ids`,
  and `referenced_queue_ids` (the brief's tracked-item lookup), because a
  tracked-id reference is never written with a touching `(`; ids inside the
  call's arguments are still collected.

## Older binaries

- In a row, an older binary reads only `#name`; `(args)` stays visible text
  and the body shows `{{param}}` unfilled. Nothing fails closed there.
- `params:` draws the older binary's "ignored field(s): params" warning and the
  body still resolves.
- `preset="#port(pr=200, to=x)"` splits on spaces in an older binary and fails
  closed through `UNRESOLVED_PRESET_FIX`.
- An older binary does not read the `macros:` key or the `macro=` attribute.
  Macros defined only under `macros:` are undefined there, and a `macro=`
  marker carries no default, so nothing beyond the verbatim item text is
  authorized. Keep `prompt_presets:` / `preset=` in documents that older
  binaries still process.

## Required coverage

- the call grammar: value ends, trimming, backtick/paren/bracket spans,
  quoting and its two escapes, named/positional splitting, and each error
  case above;
- trailing-word binding, punctuation stripping, and the `(`-after-space hint;
- Parenthesized `params:` declarations, deprecated sequences, and inline
  signatures, including malformed entries;
- `{{param}}` substitution, undeclared placeholders, `\{{`, pass-through calls
  inside bodies, and inertness of row values;
- the brief `calls:` table and fail-closed status for each argument error;
- `do #adversarial(#an-id)` targets `an-id`, not `adversarial`.
