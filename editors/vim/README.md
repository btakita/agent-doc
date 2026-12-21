# agent-doc for Vim

A vim9script client for Vim 9.1 or newer with `+channel`, `+job` and
`+timers`. It starts the agent-doc editor bridge, `agent-doc editor-lsp
--editor vim`, as a supplemental language server for the Markdown buffers of
agent-doc projects, and binds the Run, Start and Claim commands to the CLI.
Vim has no built-in LSP client, so the client speaks the small part of the
protocol the bridge needs over a `job_start` channel in `lsp` mode; no other
plugin is needed. The binary owns the CRDT replica, the controller
registration and every decision; the client keeps no document state
(`../EDITOR-API.md`).

## Install

```sh
agent-doc plugin install vim
```

installs the client the `agent-doc` binary carries into
`~/.vim/pack/agent-doc/start/agent-doc` (or `~/.config/vim/pack/...` when
Vim lives only in `~/.config/vim`), and Vim loads it at its next start.
`--dry-run` previews, `--plugins-dir <dir>` picks another package directory,
and `agent-doc plugin update vim` (or `agent-doc upgrade`) keeps it current
(`../EDITOR-API.md` §4.1).

To run this checkout's client instead, link this directory onto the packpath
(agent-doc then leaves that link alone):

```sh
mkdir -p ~/.vim/pack/agent-doc/start
ln -s "$PWD/editors/vim" ~/.vim/pack/agent-doc/start/agent-doc
```

or add it with your plugin manager. The client attaches on `FileType
markdown`, so filetype detection must be on (`filetype on`, which
`defaults.vim` and most vimrcs do). `agent-doc` must be on `PATH` (or in
`~/bin`, `~/.local/bin`, `~/.cargo/bin` or `/usr/local/bin`).

## What it does

- Every Markdown buffer of an agent-doc project (a `.agent-doc/` directory
  inside the git repository) attaches the bridge, and so does a session
  document anywhere else. The bridge keeps every buffer without a non-empty
  `agent_doc_session` frontmatter field a strict no-op. Every buffer of one
  project shares one bridge.
- Agent writes arrive as `workspace/applyEdit` and land in the buffer, shown
  or hidden, without moving a caret off its character or changing the
  current window. A delivery made against text the bridge has not seen yet
  is refused, and the bridge sends it again. Typing reaches the agent as one
  exact change per redraw, starting where Vim reports the edit was made.
- The caret and a Visual selection reach the agent as your presence
  (`agent-doc/caret`), 150 ms after the cursor stops.
- When an agent's response needs saving, the bridge asks
  (`agent-doc/persistCurrent`), and the buffer is written only if it still
  shows exactly that revision and is shown in a window, so the agent's turn
  finishes without you saving. A buffer showing anything else is never
  written, and neither is a file another program changed since Vim read it:
  that waits for your own `:checktime` or `:write`, unless the file already
  holds exactly that revision.
- When Vim reloads a session buffer from a file another program wrote
  ('autoread', or "Load" at the conflict prompt), the client reports a
  reopen, and the agent's text replaces the reloaded file in the buffer: the
  other program's write never becomes your edit.
- The bridge reports each session buffer's state
  (`agent-doc/documentState`) in `b:agent_doc_state` and fires
  `User AgentDocState`. Put `%{agent_doc#Statusline()}` in `statusline` to
  see `agent-doc`, `agent-doc: delivering`, `agent-doc: delivery stalled`,
  or `agent-doc: detached`.

`set hidden` keeps a session buffer you leave loaded, so agent writes keep
reaching it; without it, leaving an unmodified buffer unloads it and closes
it for the bridge.

## Commands

| Command | Runs (from the project root) |
|---|---|
| `:AgentDocRun` | saves, then `agent-doc tmux start <file>` and `agent-doc route <file> --dispatch-only --plain-trigger --wait-for-ready 120` |
| `:AgentDocStart` | saves, then `agent-doc tmux start <file> --client-id vim-pid:<pid>` |
| `:AgentDocClaim [left\|right\|top\|bottom]` | `agent-doc claim <file> [--position <pos>]`; without an argument the position is the window's side of the split |
| `:AgentDocQueue` | no CLI: shows the bridge's queue view of the live buffer, unsaved rows included (`agent-doc/queueView`), in a scratch split as wide as the window; `<CR>` on a row jumps to it |

`tmux start` runs with `AGENT_DOC_PROGRESS=1` and is stopped only after 20 s
without a new progress phase (or 180 s in all). Each command reports its
outcome with `:echomsg` and fires `User AgentDocCommand` with
`g:agent_doc_command` set to the action, argv and exit status. The client
never runs tmux itself.

## Options

Set `g:agent_doc` before the plugin loads:

```vim
let g:agent_doc = {
      \ 'binary': '',
      \ 'autostart': v:true,
      \ 'progress_idle_ms': 20000,
      \ 'progress_cap_ms': 180000,
      \ 'route_wait_for_ready': 120,
      \ 'caret_debounce_ms': 150,
      \ }
```

`binary` is the agent-doc executable (`''` searches `PATH`), `autostart`
attaches the bridge on `FileType markdown`, and `caret_debounce_ms` is the
delay before the caret reaches the bridge.

## Tests

`make editor-conformance` runs the L2 harness, `test/harness.vim`, in a real
Vim in silent Ex mode against the real bridge and controller (`l2_vim::*` in
`tests/editor_conformance.rs`). Without `vim` 9.1+ with `+channel`, `+job` and
`+timers` on `PATH` it reports L2 skipped. `AGENT_DOC_VIM=<path>` picks
another Vim, and `AGENT_DOC_VIM_LSP_LOG=1` prints every channel message of a
failing case. The harness writes its replies to `/dev/stdout`, so it runs on
Linux.
