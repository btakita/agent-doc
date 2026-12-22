# Plan: Neovim full parity with JetBrains and VS Code

Status: plan only. This change does not implement the client.

Compared at `origin/main` `99ee30ae0b28bafbab027dc41e8c20e11456ac6d`
(`fix(queue): strike a finished third-party wait and prompt the agent (#583)`).
The paired tmux-router checkout is detached at
`2a9dfdd00efcab357b91bc525748f58fdb535c2c`. This plan does not change
tmux-router.

## Verdict

Neovim is not at full parity with JetBrains and VS Code.

Full parity here means the intersection of what both of those editors ship,
under the repo's own contracts:

- wire cells in `editors/plugin-parity.tsv` (rendered by `editors/PARITY.md`);
- the shared action and layout contract in `editors/SPEC.md`;
- the bridge-tier contract in `editors/EDITOR-API.md`.

A cell the repo already marks `not_applicable` for Neovim is not a gap.
A capability that is `staged` in both JetBrains and VS Code is not Neovim
debt. A JetBrains-only action is not Neovim debt.

`editors/PARITY.md` already records the capability count: JetBrains 9,
VS Code 8, Neovim 5, of 10. `editors/SPEC.md` § 13 records host architecture
for JetBrains, VS Code, and Zed, and does not have a Neovim row.
`layout_authority` for the bridge is `document_only`
(`agent-doc-zed-lsp-io`, registration test
`registration_names_kind_generation_capabilities_and_layout_authority`).

## What already matches

The bridge tier (EDITOR-API phases P1–P8) is done for Neovim. The client is
`editors/nvim/lua/agent-doc/init.lua`. It is an LSP client of
`agent-doc editor-lsp --editor nvim`. The binary owns the CRDT. L2
(`tests/editor_conformance.rs`, `l2_nvim`) drives the real client.

Supported cells, same as both IDE peers:

- `operator_text_authority_v1`
- `lazily_transport_receipts_v1`
- `bounded_editor_splices_v1`
- `peer_replica_pull_v1`
- `controller_reboot_self_heal_v1`

`ide_hosted_tmux_v1` is `not_applicable` by decision. Neovim usually runs
inside tmux, and a tmux client in its `:terminal` would nest tmux.
`:AgentDocTerminal` attaches only while `$TMUX` is unset. Leave this cell.

Commands both IDEs expose that Neovim already binds, and that L2 checks:

| Both IDEs | Neovim |
|---|---|
| Run (Submit) | `:AgentDocRun` |
| Start Agent Doc | `:AgentDocStart` |
| Initialize Session | `:AgentDocInit` |
| Claim Control Session | `:AgentDocClaim` |
| Claim Artifact Session | `:AgentDocClaimArtifact` |
| Compact Exchange | `:AgentDocCompact` |
| Show Session Status | `:AgentDocStatus` |
| Recycle Supervisor | `:AgentDocRecycle` |
| Restart Agent | `:AgentDocRestartAgent` |
| Clear Session Context | `:AgentDocClear` |
| Interrupt and Clear | `:AgentDocInterruptClear` |
| Copy Session Diagnostics | `:AgentDocDoctor` |
| Dashboard | `:AgentDocDashboard` |
| About | `:AgentDocAbout` |
| Menu | `:AgentDocActions` |
| Tree Status | `:AgentDocTreeStatus` |
| Queue View | `:AgentDocQueue` (scratch split, width only) |

Also shipped, and not IDE-only: exact `on_bytes` splices, silent
`workspace/applyEdit`, `agent-doc/persistCurrent` (including a third-party
disk conflict), caret and selection, `agent-doc/documentState`, visual
tokens as extmarks, queue glyphs and folds on attach, `:file` rename via
`workspace/didRenameFiles`, and cross-session claim recovery (New Pane,
Force Claim, Switch Project Session).

Three L2 rows stay `NotYet` for reasons already written in
`nvim_l2`: `operator_edit_survives_binary_replacement` (proven at L1; the
bridge `execve` handoff), `split_echo_publishes_nothing`, and
`operator_edit_with_echo_survives`. They are not parity work.

## What is still missing

### 1. Measured layout (the structural gap)

Both IDEs publish a frontend snapshot and the controller applies tmux.
Neovim does not.

JetBrains and VS Code (`editors/SPEC.md` § 3 and § 4):

- automatic tab and split changes publish an exact column vector;
- manual Sync Tmux Layout submits `agent-doc.sync_tmux_layout.v1` with
  `caller_kind=manual` and that snapshot;
- a successful claim triggers a silent layout sync;
- an incomplete snapshot publishes no columns;
- the client does not choose between focus and sync, and does not run tmux.

Neovim today:

- the bridge registers `layout_authority=document_only` and routes by
  document only (`EDITOR-API.md` § 3.7);
- `editors/nvim/README.md` says the bridge does not sync the tmux layout;
- there is no `:AgentDocSync` and no Load Tmux Window;
- `:AgentDocActions` omits Sync Layout, and `editors/SPEC.md` § 6 currently
  documents that shorter menu;
- `M.claim` does not sync after a successful claim (`SPEC.md` § 2 requires
  the silent sync).

VS Code's Load Tmux Window is the same manual sync
(`loadTmuxWindowAction` calls `syncLayoutInternal`). One Neovim command
covers both.

### 2. Shared commands the menu does not bind

Present in both `editors/jetbrains/src/main/resources/META-INF/plugin.xml`
and `editors/vscode/package.json`, absent from `M.actions()`:

| Action | CLI the IDE runs |
|---|---|
| Force Claim Control Session | `agent-doc claim <file> --force` (Neovim offers this only after a cross-session reject) |
| Run with Junie | `agent-doc run --agent junie <file>` |
| Fix Document | `agent-doc fix <file>` |
| Stop Agent | `agent-doc session stop-agent <file>` |
| Cancel Turn | `agent-doc session cancel-turn <file>` |
| Kill Supervisor | `agent-doc admin kill-supervisor <file>` |
| Resync / Fix Sessions | `agent-doc resync --fix` (project root) |
| GC Stale Sessions | `agent-doc gc` (project root) |
| Sync Layout / Load Tmux Window | controller sync, not a raw `agent-doc sync` guess (phase P11) |
| Go to Section | native document projection, not a Lua reparse (phase P12) |
| Document Explorer | repository panel; needs `tsift` (phase P12) |

`l2_action_menu_invokes_actions` hard-codes today's 17 labels. A new label
updates that expected list, `editors/SPEC.md` § 6, `EDITOR-API.md` § 3.5,
and `editors/nvim/README.md` in the same change.

### 3. Operator notices the IDEs render and the bridge does not

`EDITOR-API.md` § 3.6: turn state is not in `agent-doc/documentState`. It
lives on the controller route and supervisor planes, which the bridge does
not pull.

`editors/SPEC.md` § 6a, implemented for JetBrains and VS Code, not Neovim:

- a clear that exits 0 with `ui_outcome=queued` is an informational notice,
  not a generic success dump of stdout;
- a busy-clear refusal offers Interrupt and clear, Show status, and Copy
  details;
- `deferred_clear_superseded` is one notice per `clear_epoch` (the first
  observation seeds the baseline and does not notify);
- session command outcome (cleared, queued, refused, restart refused) comes
  from the `session_command_outcome` derivation of
  `agent_doc_editor_derive_json`, not from plugin-local wording;
- `ui_outcome=steering_delivered_to_owner` is silent (`SPEC.md` § 1).

Neovim's `finish()` notifies trimmed stdout on exit 0 and an error
otherwise. It does not read those outcomes.

### 4. Queue view is not the panel both IDEs ship

`SPEC.md` § 11 (`#queueviewpane`): one view from `agent_doc_queue_view_json`,
lens controls Mine / state / group by / rows per group, remembered per
project, follow the active markdown buffer, refresh 150 ms after an edit,
jump to the row's line, keep the last view when a mid-edit parse fails.

Neovim's `:AgentDocQueue` requests `agent-doc/queueView` with `width` only,
draws `view.text` once in a scratch split, and jumps on `<CR>`. No lens,
no follow, no 150 ms refresh. The bridge already accepts the lens options
(`EDITOR-API.md` § 3.6). The gap is the client.

Fold reopen (`#queuetreegutter`): a fold the operator opens stays open until
that row closes and opens again. Neovim sets `foldexpr` to
`vim.lsp.foldexpr()`, so a bridge range that stays closed can re-close a
`zo`. Match the rule in the client; do not change the bridge's ranges.

### 5. Capability cells that must not be ported as IDE code

| Cell | JetBrains | VS Code | Neovim | Decision |
|---|---|---|---|---|
| `native_hot_reload_generation_v1` | conditional | conditional | staged | Do not load `libagent_doc` into Neovim. `EDITOR-API.md` § 1 gap 1 and § 4 reject LuaJIT FFI. The bridge already replaces its own binary in place (`operator_edit_survives_binary_replacement`). Reclassify Neovim, Vim, Emacs, and Zed to `not_applicable`. The upgrade path stays the handoff plus `agent-doc plugin update`. |
| `cross_editor_native_harness_v1` | supported | supported | staged | This cell is the in-process forwarder inside `make cross-editor-simworld`. Neovim's production path is the bridge, proven by `make editor-conformance` (L1 and L2). Reclassify the bridge kinds to `not_applicable`. Do not port `crdtReplica.ts` into Lua. New layout behavior gets L2 scenarios, not a simworld peer. |
| `lossless_tree_crdt_v1` | supported | staged | staged | JetBrains only. Wait until VS Code graduates it. |
| `typed_editor_intents_v1` | staged | staged | staged | Staged in every editor. Not Neovim work. |
| Component outline (`SPEC.md` § 12) | ships | staged | absent | Same as VS Code: not the shared bar. |

JetBrains-only actions, absent from the VS Code command list, stay out:
Lint Document, Refresh Environment, Install CLI, Update Channel.

No default keymaps. `SPEC.md` § 6 already says `:AgentDocActions` has none.
Neovim users bind `<leader>` themselves. The IDE chords
(`Ctrl+Shift+Alt+A` and the rest) are not a gap.

About already compares the client, the bridge `serverInfo`, and
`agent-doc version --json`. There is no in-process native library to show.
Do not add `expected_plugins.nvim`; `EDITOR-API.md` § 3.7 keeps the bridge
client version informational. A stale install is `agent-doc plugin list`.

## Implementation phases

Each phase is one PR after this plan. S is up to about 500 changed lines.
M is about 500–1,500, including tests. Do not bump a version, tag, or
release. Heavy test runs go through `agent-doc build-slot --`.

### P9 — Shared CLI actions (S)

In `editors/nvim/lua/agent-doc/init.lua`, bind the eight CLI rows in the
table above (not Sync, Go to Section, or Document Explorer):

- `:AgentDocForceClaim` runs `claim <file> --force` with the same split
  position as `:AgentDocClaim`. Cross-session recovery stays as it is.
- `:AgentDocJunie`, `:AgentDocFix` save first, then the argv above.
- `:AgentDocStop`, `:AgentDocCancelTurn` use the session-command path
  `M.restart_agent` already uses (`--expect-agent` only on restart).
- `:AgentDocKillSupervisor` runs `admin kill-supervisor` from the project
  root. The client still never types into tmux.
- `:AgentDocResync` and `:AgentDocGc` use the project root of the current
  markdown buffer, with no relative path.

Append them to `M.actions()` after About, and before Open Session in
Terminal. Update the hard-coded label list in
`l2_action_menu_invokes_actions` and extend `session_actions_invoke_cli`
(or one new client-only scenario) so each argv is checked against the fake
`agent-doc`. Update `SPEC.md` § 6, `EDITOR-API.md` § 3.5, the Neovim README,
and `docs/guide/editor-integration.md` so they list the same commands.

### P10 — Notices (M)

The client must not invent outcome words.

- On Clear, Recycle, and Restart, the bridge (or the client, if the stdout
  already contains the markers the derivation reads) asks
  `agent_doc_editor_derive_json` for `session_command_outcome` and sends one
  `agent-doc/operatorNotice` (new bridge notification; add it to
  `editors/editor-protocol.tsv` as `shipped` in the same change).
- Queued clear (`ui_outcome=queued`, exit 0) is an info notice, including
  `rearmed` and `evidence_age_secs` when present.
- A busy refusal offers the three `SPEC.md` § 6a actions. Interrupt and
  clear still confirms, then runs `session interrupt-clear`.
- The bridge pulls `deferred_clear_superseded` and applies the once-per-epoch
  rule. A reconnect does not reset the baseline.
- `steering_delivered_to_owner` produces no `vim.notify`.
- Turn / `input_required` rides the same notice, fed by the controller
  stream. The client may focus an existing terminal window; it must not
  answer the prompt and must not poll.

L2 covers a queued clear, a busy refusal's three choices, one superseded
epoch, and a silent steering delivery. `document_state_reports_attachment`
stays about attachment and delivery, not turn text.

### P11 — Measured layout (M)

Neovim reports evidence. It does not derive columns.

Client, debounced 100 ms, on `WinNew`, `WinClosed`, `WinScrolled` only when
the split tree changes, `BufWinEnter`, `WinEnter`, and `BufWipeout`:

- current tabpage `winlayout()`;
- each window's buffer path, or an empty placeholder when the window has
  no file;
- the focused window;
- nothing from other tabpages (a tabpage is not a column of this frame).

Send that evidence as `agent-doc/surface` (client to bridge). The bridge
passes it to a new `nvim_winlayout` derivation of
`agent_doc_editor_derive_json`, next to `window_layout` and
`editor_group_layout`. The derivation returns columns or no columns.
Incomplete evidence (a window whose buffer path is still unknown, a
non-markdown mix the derivation cannot classify) yields no structural
update.

The bridge then calls `agent_doc_editor_surface_io::observe_json`. It does
not shell `tmux`, and it does not call `sync_tmux_layout` itself on the
automatic path. Manual `:AgentDocSync` (also the Load Tmux Window action)
submits `agent-doc.sync_tmux_layout.v1` with `caller_kind=manual` and the
same snapshot, after the same nonblocking `tmux start` the IDE uses.
`:AgentDocClaim` runs that silent sync only after a zero exit.

`layout_authority` becomes `frontend_measured` only on a registration or
route that carries a complete derived snapshot. A client that sends no
surface stays `document_only`. Rename keeps `workspace/didRenameFiles` and
must not publish a layout (`SPEC.md` § 4a).

Desktop focus: Neovim cannot see OS focus. `SPEC.md` § 4 already allows
focus effects when desktop focus cannot be observed. Use that rule. Do not
add an OS-focus probe. The client still must not spawn tmux. Inside `$TMUX`,
`:AgentDocTerminal` stays refused.

Tests: an L2 case with `env -u TMUX` and `tmux -L <unique>` (never the
operator's server) for a two-window column vector, an incomplete snapshot
that publishes nothing, a claim that syncs only on success, and a `:file`
rename that does not. Add the Neovim row to `SPEC.md` § 13 when the
derivation lands: bridge process, `execve` handoff, measured layout through
`nvim_winlayout`, informational package version.

### P12 — Queue lens, folds, Go to Section, Document Explorer (M)

- Queue lens: the scratch buffer offers the bridge's `states`, `group_bys`,
  and `limits`. Remember the lens in `stdpath('state')` keyed by project
  root, not in the session document. Follow the buffer the view was opened
  from. Refresh 150 ms after `TextChanged`. A null `lines` keeps the previous
  text. `<CR>` still jumps.
- Folds: remember a window-local set of operator-opened closed rows, and
  keep those ranges open in `foldexpr` until the bridge reports the row
  open and then closed again. Do not fold the caret line when it first
  becomes a closed row.
- Go to Section: a bridge request whose body is the shared document
  projection (headings, components, items). `vim.ui.select` filters it.
  One pick jumps to the first line; a second command or a `!` form jumps
  to the last line. An edit while the picker is open cancels it. No Lua
  markdown parser.
- Document Explorer: only if the native derivation the VS Code webview uses
  can answer without a webview. Render rows in a scratch buffer. Require
  `tsift` on `PATH`, as `editors/vscode/SPEC.md` does, and refuse with that
  reason when it is missing. Ask-about-selection inserts the same
  editor-owned prompt and then runs `:AgentDocRun`. If the derivation is
  reachable only through the IDE host, leave Document Explorer staged in
  the Neovim README and do not reimplement search in Lua.

Component outline (`SPEC.md` § 12) stays out until VS Code ships it.

### P13 — Matrix reclassification (S)

In `editors/plugin-parity.tsv`, set `native_hot_reload_generation_v1` and
`cross_editor_native_harness_v1` to `not_applicable` for `nvim`, `vim`,
`emacs`, and (hot reload only) `zed`. Extend the file's comment with the
reasons in the table above. Run
`python3 scripts/check_editor_parity.py --write` so `PARITY.md` and the
README summary match. Do not mark either cell `supported`: the client does
not advertise them, and `capabilities_match_parity` would fail.

`lossless_tree_crdt_v1`, `typed_editor_intents_v1`, and `ide_hosted_tmux_v1`
do not change.

## Done when

- Every capability both IDEs advertise as `supported` or `conditional` is
  either advertised by Neovim or `not_applicable` with the reason above.
- Every command both IDEs register has a Neovim command, except Document
  Explorer if P12 records it staged on a host-only derivation.
- A complete Neovim tabpage publishes measured columns; an incomplete one
  does not; the client never runs tmux.
- Clear, restart, and steering notices follow `SPEC.md` § 6a and § 1.
- Queue view has the lens, the follow, and the reopen-stable folds.
- `agent-doc build-slot -- make editor-conformance` passes, including the
  new L2 cases, with Neovim 0.11 or newer.
- `python3 scripts/check_editor_parity.py` passes after P13.
- `SPEC.md`, `PARITY.md`, `EDITOR-API.md`, the Neovim README, and
  `docs/guide/editor-integration.md` describe the same surface.

## Non-goals

- Loading the native library into the Neovim process.
- Nesting tmux, or advertising `ide_hosted_tmux_v1`.
- Default keymaps.
- Lossless cell tree, typed intents, and the component outline, until the
  IDE that is still `staged` graduates them.
- JetBrains-only Lint, Refresh Environment, Install CLI, and Update Channel.
- A version bump, tag, `make install`, or release.
