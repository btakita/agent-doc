# agent-doc

> **Alpha software.** Expect breaking changes between minor versions. See the [changelog](reference/changelog.md) for migration notes.

agent-doc turns any markdown document into an interactive session with an AI agent. Edit the document, press a hotkey, and the tool diffs your changes, sends them to the agent, and writes the response back into the document. The document is the UI.

New to agent-doc? Start with the [Quick Start](getting-started/quick-start.md):
install, set up a project, create a document, and run the first turn.

## Why documents?

Terminal prompts are ephemeral. You type, the agent responds, the context scrolls away. Documents are persistent — you can reorganize, delete noise, annotate inline, and curate the conversation as a living artifact. The agent sees your edits as diffs, so every change carries intent.

## How it works

1. **You edit** a markdown document with `## User` / `## Assistant` blocks
2. **You run** via hotkey or CLI — agent-doc computes a diff since the last run
3. **The agent responds** — the response is appended as a new `## Assistant` block
4. **Your editor reloads** — the document now contains the full conversation

The diff-based approach means you can also edit previous responses, add prompt-bearing inline edits or corrections, delete noise, and restructure the document freely. The agent sees exactly what changed.

## What it looks like

`agent-doc explore <file>` opens the terminal Document Explorer. `agent-doc serve <file>` opens the same session in a localhost editor, with the queue on its own page.

![Terminal Document Explorer, with the session outline beside the source](images/terminal-explorer.png)

![Web Document Explorer, a markdown editor beside the session outline](images/document-explorer.png)

![Queue tree for one session document](images/queue-tree.png)

## A priority subagent run

`<!-- agent:run subagents priority -->` fans ready heads out to subagents and
orders them by priority. The document is the session: the runs, the backlog,
and the exchange are one file. These shots are that file after agent-doc
0.35.596 projected a public guide revision. A second run waits with
`after=guide`.

![Session document for a subagents priority run](images/subagents-priority-document.png)

![Exchange in the same subagents priority session](images/subagents-priority-exchange.png)

## Features

- **Session continuity** — YAML frontmatter tracks session ID for multi-turn conversations
- **Merge-safe writes** — 3-way merge if you edit during an agent response
- **Git integration** — auto-commit for diff gutter visibility in your editor
- **Agent-agnostic** — Claude Code, Codex, Grok Build, and OpenCode harnesses; custom backends configurable
- **Editor integration** — JetBrains (IntelliJ IDEA, Rider, and other IntelliJ-platform IDEs), VS Code, and Zed plugins; Vim/Neovim or any editor via hotkey

## Tech stack

- **Language**: Rust (2021 edition)
- **CLI**: `clap` (derive macros)
- **Diffing**: `similar` crate (pure Rust)
- **Serialization**: `serde` + `serde_yaml` / `serde_json` / `toml`
- **Hashing**: `sha2` for snapshot paths

## License

agent-doc is licensed under the [Apache License, Version 2.0](../LICENSE) (`Apache-2.0`).
