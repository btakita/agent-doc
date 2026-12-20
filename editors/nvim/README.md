# agent-doc for Neovim

A Lua client for Neovim 0.11 or newer. It starts the agent-doc editor bridge,
`agent-doc editor-lsp --editor nvim`, as a supplemental language server for
Markdown buffers, and binds the Run, Start and Claim commands to the CLI. The
binary owns the CRDT replica, the controller registration and every decision;
the client keeps no document state (`../EDITOR-API.md`).

## Install

Put this directory on the packpath, for example:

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

## Commands

| Command | Runs (from the project root) |
|---|---|
| `:AgentDocRun` | saves, then `agent-doc tmux start <file>` and `agent-doc route <file> --dispatch-only --plain-trigger --wait-for-ready 120` |
| `:AgentDocStart` | saves, then `agent-doc tmux start <file> --client-id nvim-pid:<pid>` |
| `:AgentDocClaim [left\|right\|top\|bottom]` | `agent-doc claim <file> [--position <pos>]`; without an argument the position is the window's side of the split |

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
})
```

`vim.g.agent_doc` set before the plugin loads is passed to `setup`.

## Tests

`make editor-conformance` runs the L2 harness, `test/harness.lua`, in a real
headless Neovim against the real bridge and controller (`l2_nvim::*` in
`tests/editor_conformance.rs`). Without `nvim` 0.11+ on `PATH` it reports L2
skipped. `AGENT_DOC_NVIM=<path>` picks another Neovim, and
`AGENT_DOC_NVIM_LSP_LOG=debug` prints every LSP frame of a failing case.
