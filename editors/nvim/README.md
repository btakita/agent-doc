# agent-doc for Neovim

A Lua client for Neovim 0.11 or newer. It starts the agent-doc editor bridge,
`agent-doc editor-lsp --editor nvim`, as a supplemental language server for
Markdown buffers, and binds the Run, Start and Claim commands to the CLI. The
binary owns the CRDT replica, the controller registration and every decision;
the client keeps no document state (`../EDITOR-API.md`).

## Install

```sh
agent-doc plugin install nvim
```

installs the client the `agent-doc` binary carries into
`~/.local/share/nvim/site/pack/agent-doc/start/agent-doc` (`$XDG_DATA_HOME`
replaces `~/.local/share`), and Neovim loads it at its next start.
`--dry-run` previews, `--plugins-dir <dir>` picks another package directory,
and `agent-doc plugin update nvim` (or `agent-doc upgrade`) keeps it current
(`../EDITOR-API.md` §4.1).

To run this checkout's client instead, link this directory onto the packpath
(agent-doc then leaves that link alone):

```sh
mkdir -p ~/.local/share/nvim/site/pack/agent-doc/start
ln -s "$PWD/editors/nvim" ~/.local/share/nvim/site/pack/agent-doc/start/agent-doc
```

or add it with your plugin manager. `agent-doc` must be on `PATH` (or in
`~/bin`, `~/.local/bin`, `~/.cargo/bin` or `/usr/local/bin`).

## What it does

- Every Markdown buffer of an agent-doc project (a `.agent-doc/` directory
  inside the git repository) attaches the bridge, and so does a session
  document anywhere else. The bridge keeps every buffer without a non-empty
  `agent_doc_session` frontmatter field a strict no-op.
- Agent writes arrive as `workspace/applyEdit` and land silently, without
  moving the caret off its character or changing the current window. Typing reaches the
  agent as the exact changes Neovim reports.
- The caret and a visual selection reach the agent as your presence
  (`agent-doc/caret`), 150 ms after the cursor stops.
- When an agent's response needs saving, the bridge asks
  (`agent-doc/persistCurrent`), and the buffer is written only if it still
  shows exactly that revision, so the agent's turn finishes without you
  saving. A buffer showing anything else is never written, and neither is
  a file another program changed since Neovim read it: that waits for your
  own `:checktime` or `:write!`.
- The bridge reports each session buffer's state
  (`agent-doc/documentState`) in `b:agent_doc_state` and fires
  `User AgentDocState`. Put `%{v:lua.require'agent-doc'.statusline()}` in
  `statusline` to see `agent-doc`, `agent-doc: delivering`,
  `agent-doc: delivery stalled`, or `agent-doc: detached`.
- A session buffer shows its queue tree once the bridge reports it
  attached: Neovim's inlay hints put each queue row's glyph (✓, ·, 📥, …)
  before the row, and every window showing the buffer folds with the
  bridge's folding ranges (`foldmethod=expr`). The foldexpr returns
  `vim.lsp.foldexpr()` unchanged the first time a line is seen, keeps an
  operator-opened fold open (`zo`, `zO`, `za`, `zv`), and uses
  `vim.lsp.foldtext()`, so a closed subtree collapses below its row under
  the default `foldlevel` of 0. Other Markdown keeps its own settings; the
  `inlay_hints` and `folding` options turn either off.
- A session buffer also paints the bridge's visual tokens
  (`agent-doc/visualTokens`): component markers, headings, emphasis, and
  the other shared kinds, as extmarks. A component close shows its
  opening tag (`opening_context`) after the line. The marks refresh 120 ms
  after typing. Other Markdown is left alone. Queue glyphs stay on the
  inlay hints; these marks are not a component outline.
- `:file` tells the bridge `workspace/didRenameFiles` before the next
  change, so the membership moves to the new path. The client does not
  publish a layout while that rename is in progress, and the bridge does
  not sync tmux for the rename.
- The current tabpage's `winlayout()` is reported as `agent-doc/surface`
  (debounced 100 ms). The bridge derives columns with `nvim_winlayout` and
  publishes a complete snapshot through `observe_json`. It does not shell
  `tmux`. An incomplete snapshot publishes nothing. A client that has not
  published one stays `document_only`.
- Document Explorer stays staged. The shared derivation only lays out rows
  the host already fetched, and its search calls `tsift`, which this client
  does not require. Component outline stays out.
- A claim that the CLI rejects as cross-session (`[claim] cross-session-reject`)
  asks how to recover: New Pane in This Session (`claim --new-pane`),
  Force Claim, or Switch Project Session. Cancel reports the rejection.

## Commands

| Command | Runs (from the project root) |
|---|---|
| `:AgentDocRun` | saves, then `agent-doc tmux start <file>` and `agent-doc route <file> --dispatch-only --plain-trigger --wait-for-ready 120` |
| `:AgentDocStart` | saves, then `agent-doc tmux start <file> --client-id nvim-pid:<pid>` |
| `:AgentDocClaim [left\|right\|top\|bottom]` | `agent-doc claim <file> [--position <pos>]`; without an argument the position is the window's side of the split. A successful claim then runs `agent-doc tmux start <file>`. A cross-session rejection offers New Pane in This Session, Force Claim, or Switch Project Session, and a cancelled recovery does not sync |
| `:AgentDocClaimArtifact [control]` | saves, then claims a control session for the current file, which stays an ordinary artifact: asks for the control session's path (`vim.ui.input`, default `<stem>.session.md`) unless `control` names it, runs `agent-doc init <control> --artifact <file>` when that file is missing, then `agent-doc claim <control> [--position <pos>]` |
| `:AgentDocActions` | no CLI: one `vim.ui.select` menu of the session actions, in this order: Run, Initialize, Claim, Compact, Status, Clear, Claim Artifact, Recycle, Restart Agent, Interrupt and Clear, Diagnostics, Dashboard, Start, Queue View, Tree Status, About, Force Claim, Run with Junie, Fix Document, Stop, Cancel Turn, Kill Supervisor, Resync, GC, Sync Layout, Load Tmux Window, Go to Section, and, outside tmux, Open Session in Terminal; the pick runs that command |
| `:AgentDocForceClaim` | `agent-doc claim <file> --force` at the same split position as Claim. A successful claim then runs `agent-doc tmux start <file>` |
| `:AgentDocJunie` | saves, then `agent-doc run --agent junie <file>` |
| `:AgentDocFix` | saves, then `agent-doc fix <file>` |
| `:AgentDocStop` | `agent-doc session stop-agent <file>` |
| `:AgentDocCancelTurn` | `agent-doc session cancel-turn <file>` |
| `:AgentDocKillSupervisor` | `agent-doc admin kill-supervisor` from the project root |
| `:AgentDocResync` | `agent-doc resync --fix` from the project root |
| `:AgentDocGc` | `agent-doc gc` from the project root |
| `:AgentDocSync` | `agent-doc tmux start <file>`, then `agent-doc/syncLayout` with the current tabpage snapshot |
| `:AgentDocLoadTmux` | the same manual sync as `:AgentDocSync` |
| `:AgentDocGotoSection[!]` | `agent-doc/documentOutline`: pick a heading and jump to its line; `!` or a second command jumps to its end. An edit while the picker is open cancels it |
| `:AgentDocQueue` | no CLI: shows the bridge's queue view of the live buffer, unsaved rows included (`agent-doc/queueView`), in a scratch split as wide as the window; `<CR>` on a row jumps to it. `gL` picks a lens (state, group-by, limit) from the bridge's lists and remembers it per project under `stdpath('state')`. The view follows the buffer it was opened from while the split is open |
| `:AgentDocTreeStatus` | no CLI: the bridge's Tree Status code action at the caret. Shows the native text, and offers one deletion per deletable row plus Done |
| `:AgentDocStatus` | `agent-doc session status <file>`, shown in a split beside the document |
| `:AgentDocDoctor` | `agent-doc session doctor <file>`, shown beside the document and copied (the unnamed register, and `+` once Neovim's clipboard provider is active) |
| `:AgentDocClear` | saves, then `agent-doc session clear <file>`; a refusal names the two commands below |
| `:AgentDocInterruptClear[!]` | saves, then `agent-doc session interrupt-clear <file>`, the one action that discards unsent prompt input, so it asks first; `!` is that confirmation |
| `:AgentDocRecycle[!]` | `agent-doc session restart-supervisor <file>`; `!` adds `--force` (interrupt and restart a busy turn) |
| `:AgentDocRestartAgent` | `agent-doc session restart-agent [--expect-agent <agent>] <file>`, naming the `agent:` of the buffer's frontmatter, saved or not |
| `:AgentDocCompact` | saves, then `agent-doc compact <file> --component exchange --commit` |
| `:AgentDocInit` | saves, then `agent-doc init-session <file>` (initializes a plain file as a session and starts it) |
| `:AgentDocDashboard` | `agent-doc dashboard --write`, then opens `.agent-doc/dashboard.md` in a split |
| `:AgentDocAbout` | `agent-doc version --json`: shows and copies this client's version, the bridge's, and the CLI's, and names a client that differs from the CLI (`agent-doc plugin update nvim`) |
| `:AgentDocTerminal` | opt-in, outside tmux only (Neovide, a plain terminal): `agent-doc tmux ensure <file> --json`, then its attach command in a new `:terminal` window (`:vertical`, `:tab`, ... place it); inside tmux (`$TMUX` set) it refuses, since a tmux client there would nest tmux |

`:AgentDocActions` has no default mapping; bind one with, for example,
`vim.keymap.set('n', '<leader>a', '<Cmd>AgentDocActions<CR>')`. Any
`vim.ui.select` provider (telescope, fzf-lua, snacks, dressing) shows it.

`tmux start` runs with `AGENT_DOC_PROGRESS=1` and is stopped only after 20 s
without a new progress phase (or 180 s in all). Each command reports its
outcome with `vim.notify` and fires `User AgentDocCommand` with the action,
argv and exit status. A result whose stdout contains
`ui_outcome=steering_delivered_to_owner` still fires that event and does
not notify. When the bridge serves `operatorNotice`, Clear, Recycle, and
Restart send their CLI evidence as `agent-doc/sessionCommand` and render
only the `agent-doc/operatorNotice` the bridge derives. Reports open in a
split without taking the focus; only the dashboard and the terminal take
it. The client never runs the tmux binary. `tmux start` is the agent-doc
CLI. Only `:AgentDocTerminal` runs the attach command the binary returns.

## Options

```lua
require('agent-doc').setup({
  binary = nil,              -- agent-doc executable; nil searches PATH
  autostart = true,          -- attach the bridge on FileType markdown
  progress_idle_ms = 20000,
  progress_cap_ms = 180000,
  route_wait_for_ready = 120,
  caret_debounce_ms = 150,   -- delay before the caret reaches the bridge
  inlay_hints = true,        -- show queue row glyphs in session buffers
  folding = true,            -- fold closed queue subtrees in session buffers
})
```

`vim.g.agent_doc` set before the plugin loads is passed to `setup`.

## Tests

`make editor-conformance` runs the L2 harness, `test/harness.lua`, in a real
headless Neovim against the real bridge and controller (`l2_nvim::*` in
`tests/editor_conformance.rs`). Without `nvim` 0.11+ on `PATH` it reports L2
skipped. `AGENT_DOC_NVIM=<path>` picks another Neovim, and
`AGENT_DOC_NVIM_LSP_LOG=debug` prints every LSP frame of a failing case.
