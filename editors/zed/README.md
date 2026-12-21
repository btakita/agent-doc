# agent-doc for Zed

This extension adds agent-doc realtime synchronization to Zed's existing
Markdown language. It does not define a second Markdown grammar.

The language server is launched for Markdown buffers, but remains a strict
no-op unless the current buffer has valid frontmatter with a non-empty
`agent_doc_session` field. Adding the field attaches the buffer; removing it
detaches the buffer. Normal Markdown files retain Zed's ordinary Markdown
features and receive no agent-doc edits or commands.

## Development install

1. Install the current `agent-doc` binary so it is visible in Zed's worktree
   `PATH`.
2. In Zed, choose **Extensions → Install Dev Extension**.
3. Select this `editors/zed` directory.

The extension starts `agent-doc zed-lsp`. You can override the executable or
arguments with Zed's `lsp.agent-doc.binary` settings.

Installing a new `agent-doc` binary over the one Zed started does not require
restarting Zed: the running language server hands its session to the new binary
in place. If it cannot, Zed shows a message asking you to run
`editor: restart language server`.

For Zed remote development, see [REMOTE.md](REMOTE.md).

## Saving agent writes

An agent write lands in the open Zed buffer right away, but it reaches the
file on disk only when you save the buffer. Zed's extension API cannot save a
buffer or answer agent-doc's save request (`agent-doc/persistCurrent`), so
agent-doc never saves for you in Zed.
If you want agent writes on disk without saving by hand, turn on Zed's
autosave (`"autosave": "on_focus_change"` or `{"after_delay": {"milliseconds": 1000}}`
in `settings.json`). See [EDITOR-API.md](../EDITOR-API.md) §3.8 for the full
list of Zed gaps.

## Queue tree status

With the caret on a queue row, open the code action menu
(`editor: toggle code actions`, `Ctrl+.` / `Cmd+.`). **Agent Doc: Tree Status**
shows what that row's subtree needs (rows waiting on you, rows the agent owes,
deletable subtrees, rows that need agent review), and each
**Agent Doc: Delete …** action deletes one deletable subtree.

## Queue view

Zed extensions cannot add a panel, so the condensed queue view that JetBrains
and VS Code show in a side panel runs in Zed's terminal panel instead. Add a
task to `.zed/tasks.json` (or your user tasks) and run it with
`task: spawn` while the session document is the active buffer:

```json
[
  {
    "label": "Agent Doc: Queue View",
    "command": "agent-doc",
    "args": ["queue", "view", "$ZED_FILE", "--watch"],
    "use_new_terminal": false,
    "allow_concurrent_runs": false,
    "reveal": "always",
    "hide": "never"
  }
]
```

The pane shows the same rows as the other editors' panels and redraws when the
file is saved. Narrow it with the lens flags (`--mine`, `--state`,
`--group-by`, `--limit`); see `agent-doc queue view --help`. It reads the file
on disk, not the unsaved buffer, and its rows are not clickable: use a row's
trailing id with Zed's buffer search to jump to it.
