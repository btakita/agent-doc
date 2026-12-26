> Extracted from SPEC.md — see [index](../SPEC.md)

# Security

agent-doc is designed for a single operator by default. Controller connections are local to a machine. The optional browser editor uses bearer tokens on non-loopback binds. A multi-user access-control model is being built in phases (see [Multi-user workspaces](#multi-user-workspaces-ghrecvpolicy)). Phases 1 and 2 have landed: the principal and membership model, controller admission by membership, per-request authorization, session ownership, and the recipient-side `[receive]` policy on every component-creation path. Shared controller access (phase 3) has not landed, so in practice only the owner can reach the controller socket.

## Threat Model

- **Trusted user, untrusted content.** The user is trusted; document content may contain prompt injection from external sources (pasted emails, web pages, chat logs).
- **Local state and listener scope.** Session data lives on the local filesystem. The project controller uses local IPC. Running `agent-doc serve` opens an HTTP listener and may expose document content to network clients when the operator selects a non-loopback address. See [Browser editor writes](#browser-editor-writes-agent-doc-serve-servesavebypass).
- **Git as audit trail.** All agent responses are committed to git, providing a complete audit trail. However, git history may contain sensitive content if documents reference private data.

## Known Risks

- **Prompt injection via document content.** Content pasted from external sources could contain injection attempts. The agent processes all document content as user input with no injection scanning. Mitigation: user awareness; planned content scanning in `agent-doc write`.
- **`--dangerously-skip-permissions` exposure.** When running with this flag (common in agent-doc sessions via `claude_args` or `opencode_args` frontmatter), the agent has full filesystem access. Injected prompts could read files or execute commands.
- **Data divulgence through the response channel.** Even with sandboxing, the agent's response IS the output channel. If the model has sensitive data in context, injection can convince it to include that data in the document response. The only real defense is context isolation (see ragie-web-doc security analysis).
- **Links cache may contain sensitive fetched content.** URL content fetched via `links` frontmatter is cached at `.agent-doc/links_cache/`. This cache is not encrypted and persists until manually cleared.
- **Cross-document plan / backlog reads can leak user context.** Moving exchange content, transferring backlog or icebox items, or following a plan-backed backlog item into another `.md` file can expose one user's work queue to another if the document is being used collaboratively.

## Recommendations

- Use a **private git repository** for the project containing session documents.
- Avoid putting secrets (API keys, credentials) in documents or agent context.
- If you are experimenting with shared/collaborative docs, mark the document with `agent_doc_collaboration: shared` and require an auditable `agent_doc_security_review: <review-id>` before cross-document `extract` / `transfer` or plan-backed `do #id` work that reads another `.md` file.
- For broader shared/collaborative use cases, wait for the remaining multi-user phases (shared controller transport, editor replica attribution, per-document ACLs, content scanning). Until then, give other members of a shared project only the OS file permissions they need, and set `[receive] auto_create_components` to limit what they can add to your documents.
- Review agent responses before sharing or publishing document content.

## Browser editor writes (`agent-doc serve`, `#servesavebypass`)

`agent-doc serve` is the one network listener agent-doc exposes. It binds loopback by default and requires bearer tokens (edit and read-only) on any other bind. An edit token is a whole-document write capability, so `POST /save` is held to the editor authority rules: it never writes with a bare `std::fs::write`, it is refused with `409 Conflict` while an editor replica holds the document (so a remote or stale browser tab can never overwrite operator-typed editor text), and otherwise it writes through `atomic_write_through_authority`. See [Core Commands: serve](07-core-commands.md#serve).

Browser prompt dispatch is opt-in through `agent-doc serve --allow-run`. It binds only to loopback, requires an edit token in the Authorization header, and resolves dispatch targets within the served document or project. The same document-authority compare-and-swap governs prompt placement.

## Document permissions (`#q-841d04c716aa`)

When agent-doc replaces a document, a done, deferred or compact archive, a decision registry or a project config file on disk, it renames a new file over it. `agent_doc_fs::PreparedReplacement` owns that step, and `write_atomic` uses it.

- **Mode.** An existing file keeps its permission bits. A new file gets the umask default. A `chmod` made while the content is prepared is kept.
- **Group and ACL.** The group is kept when the writer may set it, and on Linux so is the POSIX access ACL. If either cannot be kept, access is narrowed, never widened, and a warning names the file: without the group, the group and others keep only what both had; without the ACL, only the owner keeps access.
- **Temp file.** It is never more readable than the target. While it replaces an existing file, only its owner can read it until the content is complete.
- **Runtime state.** A file under `.agent-doc/` written through document authority is always `0600`. State written by other means is unchanged.
- **Not preserved.** The new file belongs to the writing user. Setuid, setgid and sticky bits, other extended attributes and hard links are dropped, and a symlink at the path becomes a regular file with the mode of the file it pointed at. A read-only file is still replaced when its directory is writable, and stays read-only.
- **Outside Unix.** The new file takes the access rules of its directory.

## Local controller access

On Unix, the project controller requires an owner-owned, non-symlink socket directory. It creates or restricts the project `.agent-doc` directory to mode `0700` and binds public and replacement sockets with mode `0600`. A custom socket directory outside that project directory must already have mode `0700`. Before reading a request, the controller reads the peer's kernel credentials (Linux `SO_PEERCRED`) and admits the peer only when the workspace model gives its effective UID a role. That is the controller's own UID (`owner`), or, in a `multi-user` workspace, a listed member with its entry's role. In the default single-user workspace this is exactly the previous rule: the effective UID must match the controller's own. Admission is not authorization: every request from a non-owner is then checked per command (see [Multi-user workspaces](#multi-user-workspaces-ghrecvpolicy)). A peer with no effective UID in its credentials is refused. The socket directory stays `0700` and the socket `0600` until the shared transport (phase 3), so other users cannot connect yet. Windows uses a local named pipe.

## Multi-user workspaces (`#ghrecvpolicy`)

Design and phase plan: [proposals/multi-user-access-control.md](proposals/multi-user-access-control.md).

- **Principal.** Every channel resolves to one OS user: the effective UID of the CLI process, or the kernel peer credentials of a controller-socket connection. Agent sessions, supervisors, and editors act as the user that runs them. `queue add --source` is a provenance label, not an identity.
- **Workspace owner.** The OS user that owns the project's `.agent-doc` directory. The controller runs as this user.
- **Membership.** `.agent-doc/config.toml`:
  - `[workspace] mode` is `single-user` (default) or `multi-user`.
  - `[[workspace.members]]` entries carry `uid`, an optional `name`, and `role` (`owner`, `editor`, or `viewer`).
  - In single-user mode, member entries are ignored.
- **Controller admission** follows the rules in [Local controller access](#local-controller-access). The decision reads `[workspace]` only for a non-owner peer, through a cache keyed on the config file's modification time and length, so membership edits apply without a restart. A config that cannot be read or parsed falls back to single-user.
- **Recipient policy (GH #40).** `[receive] auto_create_components` controls which managed components a sender other than the recipient workspace's owners may create on its documents:
  - `true` or unset: any component (the previous behaviour).
  - `false` or `[]`: none.
  - A list of names: only those. `pending` means `backlog`, and `run`/`loop` mean `queue`.

  A refused sender gets an error naming the component, the policy, and the owner to ask. A sender-side `--no-create-backlog` applies first. A component that already exists needs no permission. Enforcement points:
  - `notify --backlog-add`/`--backlog-add-gated`, before auto-creating `agent:backlog`.
  - Focused `extract` into an existing target, for every component the plan adds.
- **Per-request authorization (phase 2).** The admitted principal and role travel with each request (a thread-scoped context beside the peer pid). Each command needs one capability from a fixed table (`CONTROLLER_COMMAND_CAPABILITIES` in `agent-doc-frontmatter::workspace_access`):
  - `observe` (status, projections, current text): every role.
  - `write-document` (the editor replica plane): `editor` and `owner`.
  - `claim-session` (`start_session`, `attach_pane`, `session_owner_claim`): `editor` and `owner`.
  - `drive-session` (dispatch, queue control, lifecycle, pane focus, closeout, route): `editor` and `owner`.
  - `administer`: `owner` only. Every command the table does not list needs it, so new commands deny non-owners by default.

  The owner is never limited and is authorized without file I/O. A refused request gets an error envelope naming the command, the principal, and the reason.
- **Session ownership (phase 2).** `.agent-doc/session-owners.toml` records the principal that took each document's session, keyed by its registry key. Only sessions a non-owner took are listed; an absent key is the workspace owner's session, and a single-user project never writes the file.
  - An `editor` may claim, start, or attach a session that no other principal holds and that the registry does not already bind. The record is written only when the request succeeds.
  - An `editor` may drive only a session recorded as its own. A drive request must name a document, or a pane bound to exactly one document; otherwise it is refused.
  - Owners may drive any session. An owner taking a session drops any earlier member record, so that member cannot drive the owner's new session. `agent-doc claim` drops it only after its document write landed, so a failed claim takes nothing over.
  - `agent-doc claim` by a member asks the running controller to record the owner before it mutates any file. The controller takes the principal from the socket's credentials, never from the request. A member never launches the owner's controller; with none running, the claim fails closed.

  So one principal never drives another principal's session, pane, or claimed queue item through agent-doc.
- **Recipient policy on every creation path (phase 2).** A sender is this process's user, or, inside the controller, the request's principal. Beyond `notify` and focused `extract`, the policy now applies at the binary's write boundaries, which compare the document before and after the write:
  - route dispatch creating `agent:run`;
  - tracked-work commands (`backlog`, `review`, `icebox`, done archive) creating their components;
  - response writes (template patches, `patch:todo` scaffolding `agent:todo`, the recap section, any component the agent adds);
  - prompt-blocker hoists creating `agent:review`;
  - editor convergence and rebased disk writes;
  - `claim`'s empty-file and default-component scaffolds.

  A write that creates no component does no extra I/O. A cheap marker scan runs first; candidates are confirmed by the component parser, which ignores markers in code.
- **Not yet enforced.** These are later phases in the design:
  - a group-shared controller socket;
  - editor replica attribution (viewer replicas read-only, CRDT ops attributed);
  - per-document ACLs;
  - principal-mapped `serve` tokens and `queue add --source` review routing.

  OS file permissions remain the only boundary for direct file writes.

The internal `command_plane_submit` operation requires a non-empty string `binary_version`. The controller rejects a different version before dispatch, except that an already-issued closeout-owner capability can still release its exact owner across an upgrade. A missing version is refused even for that release.

## Live tmux server guard (`#tmuxkittyterminal`)

Agent panes, their subagents, and the terminal hosting them all depend on one
tmux server: the operator's. Killing it ends every live session at once. On
2026-10-26 22:26:47 -04:00 a background subagent tore down its test server with
`TMUX_TMPDIR=<dir> tmux kill-server`. Its harness ran inside the operator's
tmux, and tmux resolves the server as `-L`/`-S`, then `$TMUX`, then
`$TMUX_TMPDIR/tmux-<uid>/default`. The command killed the operator's server,
every Claude and Codex pane, and kitty, which runs `kitty -e tmux` and closed
when its client exited.

The `PreToolUse` command (`agent-doc hook coined-id-pre-tool-use`) runs this
guard first, before the coined-id guard, in every pane, with or without a
session document. A bare-root `agent-doc skill install` (no `--root`; `--all`
covers every harness; `agent-doc init` runs the same install) wires it into each harness's user layer, so it covers
every project on the machine, governed by a session document or not
(`#tmuxguardclaudeinstall`, `#tmuxguardclaudeuser`):

- **Claude Code:** `~/.claude/settings.json` (`$CLAUDE_CONFIG_DIR/settings.json`
  when set) gets an unmatched `PreToolUse` entry and nothing else. The
  consequential hooks (preflight, Stop, steering) stay project-scoped in
  `.claude/settings.json`, which also keeps its own copy of the guard. Claude
  Code runs a handler defined in more than one settings file once, so the two
  copies do not double. The user layer also reaches subagents: settings-file
  hooks fire for a subagent's tool calls.
- **Codex:** `$CODEX_HOME/hooks.json`, beside the other agent-doc Codex hooks.
- **Grok Build:** no file of its own. Grok runs the hooks in
  `~/.claude/settings.json` (always) and in a trusted project's
  `.claude/settings.json`.
- **Cursor:** a native `beforeShellExecution` entry
  (`{"command": "agent-doc hook coined-id-pre-tool-use"}`) in
  `~/.cursor/hooks.json`, with `"version": 1` added when the file has none.
  Cursor also imports `~/.claude/settings.json` while its third-party import
  setting is on (the default), so the guard can run twice per shell call
  there; both copies reach the same decision. The native entry keeps the guard
  when that import is off.
- **OpenCode:** OpenCode has no command-hook config. The plugin
  `plugins/agent-doc-tool-guard.js` in `~/.config/opencode`
  (`$XDG_CONFIG_HOME/opencode` when set) handles `tool.execute.before`. For the
  `bash` tool it pipes a `PreToolUse` payload (`tool_name: "bash"`,
  `tool_input` = the tool's args, `cwd` = `workdir` resolved against the
  session directory) to the same command and throws when it exits 2, which
  blocks the call. Any other outcome lets the call run: `agent-doc` missing
  from `PATH`, a spawn error, the 10s timeout, or another exit status.

Every merge keeps the operator's own entries, their matchers, and unrelated
settings, and a re-run adds no duplicate. A run with `--root` writes no user
layer, and neither does a test process whose runtime scope excludes the user
config dir. A Claude user file that already holds project hooks
(preflight, Stop, steering) from an older `turn-status install --user` keeps
them. The install names them on stderr instead of removing them:
Claude Code runs a handler defined in two settings files once, and each stays
silent without an agent-doc cycle. `agent-doc turn-status install --user`
writes only the turn-status hooks (`turn-status active`/`idle`) into the
Claude user layer. The full project set is `skill install`'s. OpenCode loads
`{plugin,plugins}/*.{ts,js}` (1.19.4), but its docs name only `plugins/`, so
agent-doc writes its plugins there and removes its own byte-identical copy
from the singular `plugin/` dir. A copy the operator edited stays.

The handler reads every payload shape these harnesses send:
`tool_name`/`tool_input` (Claude Code, Codex, Cursor `preToolUse`, the OpenCode
adapter), Grok's camelCase `toolName`/`toolInput` when the snake_case aliases
are absent, and Cursor's `beforeShellExecution`, whose command is the
top-level `command` string, read as a `Shell` call. A payload carrying
`cursor_version` or naming `beforeShellExecution` is Cursor's. Cursor's docs
say a permission hook blocks on output that is not valid JSON, and they do
not say whether empty output counts. So the handler answers a Cursor payload
with `{"permission":"allow"}` on stdout, or with
`{"permission":"deny","user_message":…,"agent_message":…}` plus the reason
on stderr and exit 2. Claude Code, Codex, Grok and OpenCode get no stdout.
The guard behaves as follows:

- **Scope.** Only shell commands: tool name `Bash` (Claude Code, Codex),
  `run_terminal_command` (Grok Build), `Shell` (Cursor, and Grok's Cursor
  preset), or `bash` (the OpenCode adapter). Grok runs hooks from Claude
  settings files but puts its own tool name in the payload and maps Claude
  names (`Bash`) only in a `matcher`. Cursor's docs map `Bash` to `Shell` and
  show `Shell` in payloads, but do not say which name an imported Claude hook
  receives, so both are accepted. Matching `Bash` alone loaded the guard in
  Grok panes and allowed everything. The guard follows quote-aware segments,
  prefix assignments, `env`/`sudo`/`command`/`exec`/`nohup`/`timeout`/`nice`/
  `rtk proxy` wrappers, and `sh -c`/`bash -lc` scripts. It inspects the tmux
  commands that destroy state: any `kill*` (`kill-server`, `kill-session`,
  `kill-window`, `kill-pane`, `killp`, `killw`, unique prefixes), plus
  `respawn*` and `unlink*` with `-k`, including commands chained with `\;`.
  It also inspects `pkill`/`killall` patterns that match `tmux`, `tmux:
  server`, `tmux: client`, `kitty`, or `kitten`. Read-only tmux commands
  (`ls`, `list-panes`, `show-options`, `capture-pane`) are never blocked.
- **Allowed only when provably private.** The command passes `-L <name>`
  (not `default`) or `-S <path>` (not the `$TMUX` socket or the default
  socket). Or it clears `$TMUX` (`env -u TMUX`, `TMUX=`, `unset TMUX`,
  `env -i`) and exports a non-empty `TMUX_TMPDIR` in the same command line.
  Or it sets `$TMUX` to another socket. A label or path built from a shell
  variable counts as private.
- **Refused otherwise,** with exit status 2 and a reason that names the server
  the command would reach and the private form to use instead. A `TMUX_TMPDIR`
  with an inherited `$TMUX` is refused, and the reason says tmux reads `$TMUX`
  first. An unexported `TMUX_TMPDIR` assignment is ignored, and so is a
  `source`d env file, because the guard cannot see what it exports. The guard
  fails closed on a destructive command: a refusal costs a retry with `-L`, and
  a wrong allow costs every live pane. There is no override flag. A change to
  the operator's own server is the operator's call.
- **Required practice is stricter than the floor.** The guard allows exactly
  what tmux resolves to a private socket. Agents and scripts must still use
  both `env -u TMUX` and `-L <unique-name>` (or `-S <path>`) on every tmux
  command against a test server, setup and teardown included, and the refusal
  reason names that form.

### Harness wiring verified against (`#tmuxguardclaudeuser`)

The wiring above depends on each harness's hook config location, payload
shape, tool names, and blocking contract. None of that is a stable interface,
and two harnesses already diverged from Claude's payload while loading
Claude's files. Each row records the harness version installed where the
wiring was checked, and the doc source. "Not installed" means the row rests
on the docs and the release source alone.

| Harness | Version checked (2026-10-27) | Source |
|---|---|---|
| Claude Code | 2.1.310 (installed) | https://code.claude.com/docs/en/hooks: hook locations, merge across settings levels, "If you define the same handler in more than one settings file, it runs once", hooks run inside subagents, exit 2 blocks `PreToolUse` |
| Codex CLI | 0.164.0 (installed) | https://learn.chatgpt.com/docs/hooks (formerly developers.openai.com/codex/hooks): `~/.codex/hooks.json`, all layers load, shell tool "Match as `Bash`", exit 2 blocks |
| Grok Build | 1.0.62 (installed) | bundled `~/.grok/docs/user-guide/10-hooks.md`: Hook Locations (`~/.claude/settings.json`, trusted project `.claude/settings.json`), Tool Name Aliases (matcher-only), Input (`toolName: "run_terminal_command"`, snake_case aliases), Exit Codes (2 denies) |
| OpenCode | not installed; release v1.19.4 source | https://opencode.ai/docs/plugins/ (`plugins/` dirs, `tool.execute.before`, throw to block); `packages/plugin/src/index.ts` (`input.tool`, `output.args`), `packages/opencode/src/config/plugin.ts` (`{plugin,plugins}/*.{ts,js}`), `packages/opencode/src/tool/shell/id.ts` (tool id `bash`), `tool/shell/prompt.ts` (`command`, `workdir`) |
| Cursor | not installed | https://cursor.com/docs/agent/hooks (`~/.cursor/hooks.json`, `beforeShellExecution` input `command`/`cwd`/`sandbox`, `preToolUse` `tool_name: "Shell"`, exit 2 blocks, invalid JSON blocks a permission hook); https://cursor.com/docs/reference/third-party-hooks (imports `~/.claude/settings.json` by default, maps `Bash` → `Shell`) |

Re-verify the wiring for a harness whenever a new version of it ships:
re-read its hook docs, run a payload for a destructive tmux command through
the installed hook, and update this table. Where a harness's docs leave the
payload uncertain, the adapter stays fail-open for everything except a
recognized live-server kill. Cursor's empty-output case is the open
uncertainty, and the explicit JSON reply above covers it. agent-doc has no
mechanism today that reads harness versions, so nothing warns when a row goes
stale; this rule is the reminder.

The subagent brief (`agent-doc queue brief`) and the exchange-subagent dispatch
guidance restate the full rule (`subagent_tmux_isolation_rule!`), including send-keys
and resize, which the hook does not inspect.

## Secret Redaction

The `agent-doc-secret-redact` crate is a backend hygiene layer that scrubs common plaintext secret shapes from anything written to `.agent-doc/` state files or stream/finalize stdout messages. It is **always on** with no operator-facing flag.

### Patterns (most-specific first)

- `sk-proj-[A-Za-z0-9_-]{20,}` → `[REDACTED_OPENAI]` (OpenAI project keys)
- `sk-svcacct-[A-Za-z0-9_-]{20,}` → `[REDACTED_OPENAI]` (OpenAI service-account keys)
- `sk-[A-Za-z0-9]{40,}` → `[REDACTED_OPENAI]` (legacy OpenAI keys)
- `AKIA[0-9A-Z]{16}` → `[REDACTED_AWS]` (AWS access keys)
- `xoxb-[0-9]+-[0-9]+-[A-Za-z0-9]+` → `[REDACTED_SLACK]` (Slack bot tokens)
- `ghp_[A-Za-z0-9]{36}` / `gho_[A-Za-z0-9]{36}` → `[REDACTED_GITHUB]`
- Named env-var family: `OPENAI_API_KEY|ANTHROPIC_API_KEY|AWS_SECRET_ACCESS_KEY|CLOUDFLARE_API_TOKEN|XAI_API_KEY|OPENROUTER_API_KEY|STRIPE_API_KEY` followed by `:` or `=` — the value half is replaced with `[REDACTED]`; the variable name and separator are preserved so debugging still works.

Order matters: longer patterns run first so a project / service-account token is never partially eaten by the generic legacy rule.

### `passage` exemption

Any match whose surrounding ±16-byte window contains the substring `passage ` is left UNCHANGED. `passage open …`, `passage show …`, and `$(passage …)` are the canonical safe patterns and round-trip verbatim. This protects the project's recommended pattern (read secrets from `passage` rather than env dumps) from accidental redaction.

### Call sites

- `src/capture.rs::capture_response` and `checkpoint_partial_response_for_cycle` — redact `response_body` before it is appended to the cycle-scoped `state.db` capture/recovery ledger. The `response_sha256` retains the original in-memory hash so cycle-state correlation stays consistent.
- typed baseline and pre-response checkpoint writers — redact document bodies before appending them to the transactional `state.db` ledger. No markdown snapshot or pre-response sidecar is written.
- `src/stream.rs` — redact flush-error and thinking-flush-error messages before they hit stderr so a failed write that interpolates a streamed chunk cannot leak a token to the terminal.

The streaming-safe variant `redact_streamed(carry, chunk)` holds the last ~128 chars across calls so a token split across a chunk boundary still matches once the second chunk arrives.

### Threat model boundary

This is **best-effort hygiene**, not a security boundary against a determined adversary. It addresses accidental leakage of common token shapes (e.g., a user running `npx convex env list` while a session document is open and the dump landing in the recovery ledger or terminal scrollback). Defense-in-depth still relies on (a) keeping secrets in `passage` and (b) never running tools that dump env to stdout.
