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
- Agent writes arrive as `workspace/applyEdit` and land without moving the
  caret off its character or changing the current window. Typing reaches the
  agent as the exact changes Neovim reports.
- The caret and a visual selection reach the agent as your presence
  (`agent-doc/caret`), 150 ms after the cursor stops.
- When an agent's response needs saving, the bridge asks
  (`agent-doc/persistCurrent`), and the buffer is written only if it still
  shows exactly that revision, so the agent's turn finishes without you
  saving. A buffer showing anything else is never written.
- The bridge reports each session buffer's state
  (`agent-doc/documentState`) in `b:agent_doc_state` and fires
  `User AgentDocState`. Put `%{v:lua.require'agent-doc'.statusline()}` in
  `statusline` to see `agent-doc`, `agent-doc: delivering`,
  `agent-doc: delivery stalled`, or `agent-doc: detached`.

## Commands

| Command | Runs (from the project root) |
|---|---|
| `:AgentDocRun` | saves, then `agent-doc tmux start <file>` and `agent-doc route <file> --dispatch-only --plain-trigger --wait-for-ready 120` |
| `:AgentDocStart` | saves, then `agent-doc tmux start <file> --client-id nvim-pid:<pid>` |
| `:AgentDocClaim [left\|right\|top\|bottom]` | `agent-doc claim <file> [--position <pos>]`; without an argument the position is the window's side of the split |
| `:AgentDocQueue` | no CLI: shows the bridge's queue view of the live buffer, unsaved rows included (`agent-doc/queueView`), in a scratch split as wide as the window; `<CR>` on a row jumps to it |

`tmux start` runs with `AGENT_DOC_PROGRESS=1` and is stopped only after 20 s
without a new progress phase (or 180 s in all). Each command reports its
outcome with `vim.notify` and fires `User AgentDocCommand` with the action,
argv and exit status. The client never runs tmux itself.

## Options

```lua
require('agent-doc').setup({
  binary = nil,              -- agent-doc executable; nil searches PATH
  autostart = true,          -- attach the bridge on FileType markdown
  progress_idle_ms = 20000,
  progress_cap_ms = 180000,
  route_wait_for_ready = 120,
  caret_debounce_ms = 150,   -- delay before the caret reaches the bridge
})
```

`vim.g.agent_doc` set before the plugin loads is passed to `setup`.

## Tests

`make editor-conformance` runs the L2 harness, `test/harness.lua`, in a real
headless Neovim against the real bridge and controller (`l2_nvim::*` in
`tests/editor_conformance.rs`). Without `nvim` 0.11+ on `PATH` it reports L2
skipped. `AGENT_DOC_NVIM=<path>` picks another Neovim, and
`AGENT_DOC_NVIM_LSP_LOG=debug` prints every LSP frame of a failing case.
