# agent-doc for Emacs

An Emacs Lisp client for Emacs 29 or newer, on the built-in eglot. It starts
the agent-doc editor bridge, `agent-doc editor-lsp --editor emacs`, as the
language server of the Markdown buffers of agent-doc projects, and binds the
Run, Start and Claim commands to the CLI. The binary owns the CRDT replica,
the controller registration and every decision; the client keeps no document
state (`../EDITOR-API.md`).

## Install

```sh
agent-doc plugin install emacs
```

installs the client the `agent-doc` binary carries into
`~/.emacs.d/agent-doc` (or `~/.config/emacs/agent-doc` when Emacs lives only
in `~/.config/emacs`) and prints the lines to add to your init file:

```elisp
(add-to-list 'load-path "~/.emacs.d/agent-doc")
(require 'agent-doc)
(agent-doc-global-mode 1)
```

`--dry-run` previews, `--plugins-dir <dir>` picks another directory, and
`agent-doc plugin update emacs` (or `agent-doc upgrade`) keeps it current
(`../EDITOR-API.md` §4.1). To run this checkout's client instead, put
`/path/to/agent-doc/editors/emacs` on the `load-path` in the first line.

`agent-doc` must be on `exec-path` (or in `~/bin`, `~/.local/bin`,
`~/.cargo/bin` or `/usr/local/bin`). A Markdown major mode attaches the
bridge: `markdown-mode`, `gfm-mode`, `markdown-ts-mode`, or any mode in
`agent-doc-major-modes` (and its derived modes).

## What it does

- Every Markdown buffer of an agent-doc project (a `.agent-doc/` directory
  inside the git repository) attaches the bridge, and so does a session
  document anywhere else. The bridge keeps every buffer without a non-empty
  `agent_doc_session` frontmatter field a strict no-op. Every buffer of one
  project shares one bridge.
- The client starts eglot itself rather than adding an
  `eglot-server-programs` entry, which would take every Markdown buffer from
  another server. eglot manages a buffer with one server, so do not also run
  another eglot server (such as marksman) for the Markdown buffers of
  agent-doc projects.
- Agent writes arrive as `workspace/applyEdit` and land as one undo step,
  without moving a caret off its character or selecting, showing or
  scrolling anything. A delivery made against text the bridge has not seen
  yet is refused, and the bridge sends it again. Typing reaches the agent as
  the exact changes eglot records, once Emacs is idle.
- The caret and an active region reach the agent as your presence
  (`agent-doc/caret`), 0.15 s after the last command.
- When an agent's response needs saving, the bridge asks
  (`agent-doc/persistCurrent`), and the buffer is saved only if it still
  shows exactly that revision, so the agent's turn finishes without you
  saving. A buffer showing anything else is never written, and neither is a
  file another program changed since Emacs visited or saved it: that waits
  for your own revert or save, unless the file already holds exactly that
  revision.
- When Emacs reverts a session buffer from a file another program wrote
  (`revert-buffer`, Auto Revert, or "Reread from disk?"), eglot reports a
  reopen, and the agent's text replaces the reverted file in the buffer: the
  other program's write never becomes your edit.
- The bridge reports each session buffer's state
  (`agent-doc/documentState`) in `agent-doc-state` and calls
  `agent-doc-state-functions`. `agent-doc-mode`, on in every buffer the
  bridge manages, shows it in the mode line: `agent-doc`,
  `agent-doc: delivering`, `agent-doc: delivery stalled`, or
  `agent-doc: detached`.

## Commands

| Command | Runs (from the project root) |
|---|---|
| `M-x agent-doc-run` | saves, then `agent-doc tmux start <file>` and `agent-doc route <file> --dispatch-only --plain-trigger --wait-for-ready 120` |
| `M-x agent-doc-start` | saves, then `agent-doc tmux start <file> --client-id emacs-pid:<pid>` |
| `M-x agent-doc-claim` | `agent-doc claim <file> [--position <pos>]`; the position is the window's side of the frame's split, or with a prefix argument the one you pick |
| `M-x agent-doc-queue` | no CLI: shows the bridge's queue view of the live buffer, unsaved rows included (`agent-doc/queueView`), in a `*agent-doc-queue: <buffer>*` buffer; `RET` on a row jumps to it, `g` refreshes |

`agent-doc-command-map` holds the four (`r`, `s`, `c`, `q`); bind it to a
prefix of your choice, for example
`(keymap-global-set "C-c d" 'agent-doc-command-map)`.

`tmux start` runs with `AGENT_DOC_PROGRESS=1` and is stopped only after 20 s
without a new progress phase (or 180 s in all). Each command reports its
outcome with `message` and calls `agent-doc-command-functions` with the
action, argv and exit status. The client never runs tmux itself.

## Options

`M-x customize-group RET agent-doc`:

| Option | Default |
|---|---|
| `agent-doc-binary` | `nil`: search `exec-path` |
| `agent-doc-major-modes` | `(markdown-mode gfm-mode markdown-ts-mode)` |
| `agent-doc-progress-idle-seconds` | `20` |
| `agent-doc-progress-cap-seconds` | `180` |
| `agent-doc-route-wait-for-ready` | `120` |
| `agent-doc-caret-debounce-seconds` | `0.15` |

## Tests

`make editor-conformance` runs the L2 harness, `test/harness.el`, in a real
batch Emacs against the real bridge and controller (`l2_emacs::*` in
`tests/editor_conformance.rs`). Without `emacs` 29+ on `PATH` it reports L2
skipped. `AGENT_DOC_EMACS=<path>` picks another Emacs, and
`AGENT_DOC_EMACS_LSP_LOG=1` prints eglot's events buffer (every LSP frame)
when a case shuts down. The harness reads and writes its stdio through
`/proc`, so it runs on Linux.
