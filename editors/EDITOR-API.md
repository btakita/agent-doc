# Agent-Doc Editor API (bridge tier) and conformance suite

Status: design, with two machine-checked manifests. This document says what a
new editor (Neovim, Vim, Emacs, or any other) must implement to host an
agent-doc session document, and how a conformance suite proves that it does.
It extends [`PLUGIN-SPEC.md`](PLUGIN-SPEC.md). It does not replace it. The
shared action contract stays in [`SPEC.md`](SPEC.md), and capability coverage
stays in [`plugin-parity.tsv`](plugin-parity.tsv).

Machine-readable parts, checked by
`agent-doc-document-realtime/src/editor_contract.rs`:

- [`editor-protocol.tsv`](editor-protocol.tsv): every message of the bridge
  protocol, its direction, whether it is required, and whether it is `shipped`
  (the bridge handles it today) or `proposed`.
- [`conformance-scenarios.tsv`](conformance-scenarios.tsv): every conformance
  scenario, the capability it proves, and the existing tests that already
  cover it: a Tier A test to port (`native_evidence`), the passing L1 runner
  case or another bridge test (`bridge_evidence`), or `-` for none.

The L1 conformance runner, `tests/editor_conformance.rs` (section 5), runs
every row of `conformance-scenarios.tsv` against the real bridge.

## 1. What exists today

agent-doc has two editor integration tiers. Only the first one is documented
as a contract.

**Tier A: native replica, in process.** JetBrains (Kotlin + JNA) and VS Code
(TypeScript + koffi) load `libagent_doc.{so,dylib,dll}` into the editor
process. The cdylib exports about 111 `agent_doc_*` C functions (`src/ffi.rs`
and `agent-doc-ffi/src`). Each plugin:

- keeps a Lazily text CRDT replica (`lazily::TextCrdt`) in process through
  `agent_doc_replica_*`;
- registers with the project controller by sending newline-delimited JSON to
  `<root>/.agent-doc/controller.sock`, with
  `{"command":"crdt_replica","file":…,"diagnostic_payload":"<JSON string>"}`
  (`replica_register`, `replica_update`, `replica_pull`,
  `replica_projection`, `replica_deregister`);
- runs a PID-scoped IPC endpoint that receives typed `EditorIntent`
  messages (JetBrains through the native `agent_doc_start_ipc_listener_v2`,
  VS Code through its own `net.createServer` socket in `extension.ts`);
- shells out to the CLI for operator actions (`agent-doc tmux start`,
  `claim`, `session clear`, and others; see `SPEC.md` §1–§3).

`PLUGIN-SPEC.md` documents the invariants, the intent vocabulary, the delivery
state machine, and the apply/persist algorithms for this tier.

**Tier B: binary-hosted bridge, out of process.** `agent-doc editor-lsp
--editor <kind>` is a language server that speaks LSP over stdio
(`agent-doc-zed-lsp-io`). Zed's WASM extension launches it through the
`agent-doc zed-lsp` alias. The **binary** owns the CRDT replica, controller
registration, the 250 ms pull loop, divergent-history re-registration, and
in-place `execve` handoff to a replaced binary. The editor only has to be an
LSP client: it sends `didOpen`/`didChange`/`didSave`, and it applies the
`workspace/applyEdit` requests the bridge sends. The bridge is documented in
`editors/zed/SPEC.md`, and its controller wire in
[`CRDT-REPLICA-WIRE.md`](CRDT-REPLICA-WIRE.md). Its `plugin-parity.tsv`
column is `staged` except `bounded_editor_splices_v1`, which graduated in P2
when its L1 scenario passed.

### Gaps found

Gaps 2, 4 and 5 were closed by phase P1 (§3.7), and gap 6 by phase P2 (§5);
each says how.

1. **No editor-neutral contract.** `PLUGIN-SPEC.md` describes Tier A: a cdylib
   ABI, a PID socket endpoint, JetBrains package lines, `DynamicPlugins`,
   Remote Dev, and VS Code koffi. A Vim or Emacs author cannot implement
   Tier A. Elisp and Vimscript cannot host the Lazily text CRDT, and loading the
   cdylib in process (an Emacs dynamic module, or LuaJIT FFI in Neovim) brings
   the hot-reload, crash, and ABI-skew problems that `reload_library` and
   `#vscodekoffisegv` already fight.
2. **The controller wire is undocumented.** The `crdt_replica` methods, their
   fields (`state_vector_b64`, `history_lineage`, `update_b64`,
   `content_hash`, `disk_persisted`, `editor_kind`, `layout_authority`), and
   the stringified-JSON-in-`diagnostic_payload` envelope are defined only by
   code in three languages. **Closed:** [`CRDT-REPLICA-WIRE.md`](CRDT-REPLICA-WIRE.md)
   is the reference, and `crdt_replica_wire_reference_names_every_method_and_field`
   fails when the controller grows a method or field it does not describe.
3. **Intent table drift.** `PLUGIN-SPEC.md` §3 listed 8 intents, but
   `EditorIntent` in `agent-doc-ipc-protocol` has 12. The missing ones were
   `apply_structural_op`, `freeze_for_extract`, `resume_after_extract`, and
   `prompt_restart`. This PR adds them and a test that fails on the next drift.
4. **Zed coupling in shared code.** Document-only routing is keyed on the
   editor's *name* (`is_zed_editor`). It is not keyed on the
   `layout_authority` the editor declares. `expected_editor_plugin_version`
   knows only `jetbrains`, `vscode`, and `zed`. A second bridge client would
   be misrouted. **Closed:** routing follows the declared `layout_authority`
   (§3.7 item 2), and a bridge client's version is informational (item 3).
5. **Full-sync only.** `zed-lsp` advertises `textDocumentSync.change = 1`
   (full) and reduces each full buffer to its smallest contiguous delta. That
   is the whole-buffer diffing that `PLUGIN-SPEC.md` §1 forbids for ordinary
   operator input, and it is why `bounded_editor_splices_v1` is staged for Zed.
   Neovim, Emacs (eglot), and Vim LSP clients all support incremental sync
   (`change = 2`), which gives true bounded splices. **Closed:** the bridge
   advertises `change = 2`; full sync stays the fallback for a client that
   sends whole buffers (§3.2).
6. **Parity tooling is a checklist plus a source scan, not a conformance
   suite.** `plugin-parity.tsv` plus `plugin_feature_conformance_selects_only_supported_peers`
   checks that a capability *token appears in the adapter's source*.
   `scripts/check_editor_parity.py` checks declarations and release rows. The
   real behavioural test is `make cross-editor-simworld`
   (`tests/cross_editor_simworld.rs`). It drives JetBrains and VS Code
   forwarders through a real controller with an NDJSON harness vocabulary
   (`attach`, `edit`, `pull`, `disconnect`, `reload`, `reconnect`, `text`,
   `shutdown`). It is hard-wired to those two adapters, and it drives their
   forwarder classes, not a real editor buffer. One test,
   `zed_lsp_hands_its_session_to_a_replaced_binary_in_place`, already drives
   the real `agent-doc zed-lsp` process over stdio as a black box. That is
   the seed of the suite below. **Closed:** `make editor-conformance` (§5.3)
   runs every scenario of the manifest against the real bridge for every
   bridge kind, and a capability graduates only while its scenarios pass.

## 2. Recommendation

**Yes: build an editor API and a black-box conformance suite. Build them on
Tier B. Do not write a new protocol.**

- **Protocol:** LSP over stdio, plus a small `agent-doc/*` method namespace for
  what LSP lacks. LSP already is a stdio JSON-RPC protocol. Neovim
  (`vim.lsp`), Emacs (eglot, built in since Emacs 29), and Vim (job channels
  in `lsp` mode, or the yegappan/lsp package) all have LSP clients, and the
  server side already exists and ships. A separate `agent-doc editor-bridge`
  JSON-RPC protocol would give the same result, but each editor would need
  its own new client and framing code.
- **Bridge:** generalize `agent-doc zed-lsp` into `agent-doc editor-lsp
  --editor <kind>`, and keep `zed-lsp` as an alias. The CRDT, controller
  registration, pull loop, divergence guard, and binary handoff stay in Rust
  and are written once. The three new editors are thin clients.
- **Reference clients:** one small package per editor (§4). Each is an LSP
  client configuration, a buffer-change hook where the editor's client needs
  one, and commands that shell out to the CLI.
- **Conformance:** one scenario manifest
  ([`conformance-scenarios.tsv`](conformance-scenarios.tsv)). It runs in two
  layers. L1 drives the bridge itself with a scripted LSP client. L2 drives
  each real editor headlessly through the same NDJSON harness vocabulary that
  `cross_editor_simworld` already uses.

Tier A stays as it is for JetBrains and VS Code. They need in-process latency,
layout measurement, and native save hooks, and the bridge would not improve
them.

## 3. The bridge protocol

The authoritative list of messages is [`editor-protocol.tsv`](editor-protocol.tsv).
The `requirement` column says what an editor needs for the required
conformance scenarios. The `status` column says whether the bridge implements
the message today.

### 3.1 Attach and lifecycle (required)

- The editor starts `agent-doc editor-lsp --editor <kind>` for Markdown
  buffers, where `<kind>` is `zed`, `nvim`, `vim`, or `emacs`
  (`BridgeEditorKind`). Zed starts it as `agent-doc zed-lsp`, the alias of
  `--editor zed`. It runs as a *supplemental* server and never takes over
  Markdown filetype detection.
- `initialize` / `initialized` / `shutdown` / `exit`. The editor should send
  `clientInfo.name` and `clientInfo.version`. Without `--editor`, the bridge
  takes the kind from `clientInfo.name` (`Neovim`, `Vim`, `Eglot` or `emacs`,
  `Zed`), and refuses `initialize` with `-32602` when neither names one. The
  bridge registers the kind as `editor_kind`, `clientInfo.version` as
  `editor_version` (for Zed, the extension version), every controller request
  with `source` `<kind>_lsp`, and the identity
  `<kind>-lsp:<pid>:<hash>:refresh-<generation>`. Each registration names a
  new generation, as the native editors do, so a late request of a replaced
  registration is refused instead of merged into the current replica.
- The client offers `general.positionEncodings`. The bridge picks `utf-8`
  when the client offers it (Neovim, Emacs and Vim do), and `utf-16` otherwise,
  and answers it as `capabilities.positionEncoding`. Every position it reads
  or sends counts that unit (`utf8_position_encoding`).
- `textDocument/didOpen` attaches a buffer and `textDocument/didClose`
  deregisters it, after a short reopen window: a `didOpen` of the same
  buffer within it keeps the registration (section 3.8).
- `workspace/didRenameFiles` moves a buffer onto its new URI before the
  next splice (`document_rename_moves_membership`). The bridge registers
  and seeds the new-path replica, publishing its liveness `Open` and
  `Register`, and then retires the old path. It does not sync tmux
  layout. Neovim sends it from `BufFilePre`/`BufFilePost` on `:file`,
  because a later `didChange` already uses the new URI and an incremental
  splice of an unopened URI is dropped. A following save's `didClose` of
  the old URI and `didOpen` of the new one find the membership already
  moved.
- Mode gate: a buffer is in agent-doc mode only while its frontmatter has a
  non-empty `agent_doc_session`. Every other Markdown buffer is a strict no-op
  (scenario `non_session_markdown_noop`).
- Registration bootstraps from controller canonical state, and the bridge
  measures the opening buffer against the disk revision it was opened from
  (`AttachBase::Disk`, `opening_reconcile`). A buffer that shows the disk
  revision is a stale opening: canonical is projected *downstream* with
  `workspace/applyEdit`, and the buffer is never published upstream as a
  baseline (`attach_bootstrap_from_canonical`). What a dirty buffer changed
  since the disk revision is operator text the controller may not hold, such
  as text typed while the bridge or the controller was down. The editor text
  is the base: those edits are rebased onto canonical by the shared
  registration rule (`registration_rebase`, the one the JetBrains plugin
  uses) and forwarded as local edits on the new replica, so canonical
  changes the buffer lacks roll forward onto it. When the two overlap and no
  clean merge exists, the visible buffer wins. A registration never rolls
  the buffer back (`operator_edit_survives_client_reload`). Only a
  controller-requested `kind: replace` re-bootstrap projects canonical
  regardless of the buffer (`AttachBase::Canonical`).
- A registration the controller does not answer is owed, not dropped.
  While the buffer stays open, the bridge registers it again
  from its idle poll, 500 ms later at first and at most every 30 s, and logs
  each failed attempt with its reason. The disk revision is read before the
  registration is sent, so a write another program makes once the controller
  holds the registration is never taken for the baseline (section 3.8).
- A local edit is published until the controller acknowledges it
  (`#q-a1916b38ef89`). A `replica_update` that times out may still be applied,
  so the bridge keeps the state vector before the oldest unacknowledged edit
  and sends everything since then again, with later edits joined in. Applying
  an update twice changes nothing. The wait and the gap between attempts grow
  (at most 10 s and 4 s). Until the edits are acknowledged the bridge does not
  pull, because a `kind: replace` answer would project a canonical that lacks
  them over the buffer. A binary handoff carries the state vector.

### 3.2 Replica sync (required)

- **Editor to bridge:** `textDocument/didChange`. The bridge advertises
  incremental sync (`change = 2`). Each ranged content change is one bounded
  splice of the buffer it was made against, applied in order, and the bridge
  never diffs a full buffer to manufacture operator input. When the replica
  already holds a delivery the editor has not shown yet, the splice is
  carried over it (`rebase_editor_splice`): a splice beside the delivery is
  shifted, and one that overlaps it deletes only the text outside the
  delivery, so delivered text is never overwritten. A content change without
  a range is full sync, the fallback for a client that sends whole buffers:
  the bridge reduces it to the smallest delta against the buffer it last saw.
  `bounded_editor_splices_v1` graduates per client column: the Zed column in
  P2, once `local_edit_bounded_splice` passed at L1 for the Zed kind (Zed's
  LSP client sends incremental changes); the Neovim column in P3, once it
  passed at L1 and L2 (section 5.1); the Emacs column in P5 and the Vim
  column in P6, the same way. The bridge keeps the text of every
  open buffer, so a Markdown buffer that gains a session marker by
  incremental changes still attaches.
- **Bridge to editor:** `workspace/applyEdit` with the minimal `TextEdit`. The
  client must apply it as one undo step and must not focus, open, or scroll
  the buffer. A client that offers `workspace.workspaceEdit.documentChanges`
  gets `documentChanges` with the `VersionedTextDocumentIdentifier` the bridge
  last saw, so a client whose buffer has moved on answers `applied: false`;
  any other client gets unversioned `changes`. One edit is in flight per
  document. After `applied: false`, the bridge projects again at its next
  idle pull from the buffer the editor now shows, naming the new version; it
  stops after 8 refusals in a row until the buffer changes. An edit
  unanswered for 5 s no longer blocks the next one.
- **Echo:** the bridge judges an echo by the result of the content changes,
  not by each change (`classify_did_change`). It first applies every change
  of one `didChange` to the buffer, then, from each point of the batch, takes
  the latest change whose buffer shows the replica's text or the in-flight
  edit's expected text: every change up to it is that echo and publishes
  nothing. A client may therefore report one delivery in several content
  changes, or overshoot and trim it, and its intermediate buffers are never
  read as operator input (`split_echo_publishes_nothing`). Every other
  change is an operator edit, kept as its own bounded splice. One before the
  echo moves the text the echo must show, and one after it is a splice of
  the delivered text, so an operator edit in the same `didChange` as an echo
  reaches the controller once (`operator_edit_with_echo_survives`,
  `concurrent_edits_converge`, `deleted_text_not_resurrected`,
  `background_delivery_focus_neutral`).
- Remote echoes are generation-fenced in the bridge. The client does nothing
  special.

### 3.3 Caret (required behaviour, optional message)

- **Required:** a caret outside an applied edit stays on the same character
  (`SPEC.md` §1a `#recapcursor`, scenario `caret_outside_edit_stable`).
  Neovim and eglot keep this property when the edit is a minimal range.
  Vim's `setbufline` does not move a caret within its line, so the Vim
  client moves each window's caret by the edit itself. That is why the
  bridge already sends the smallest edit (test
  `a_realtime_write_keeps_a_caret_outside_the_edit_on_the_same_character`).
- **Optional, shipped (P4):** the `agent-doc/caret` notification
  (`textDocument`, `position`, and an optional `selection` range, in the
  negotiated position encoding; clients debounce it about 150 ms). The bridge
  resolves it against its live buffer to code points and publishes it, when it
  moved, as the replica's presence through `replica_awareness`
  (`CRDT-REPLICA-WIRE.md`); an empty selection is none. A re-registration
  drops the presence until the next caret. A buffer outside agent-doc mode is
  a no-op (`caret_presence_published`). The caret-aware patch path
  (`agent_doc_apply_patch_with_caret`) and typing-idle detection do not read
  this presence yet; the bridge still treats each `didChange` as typing
  evidence.

### 3.4 Save and reload (required)

- `textDocument/didSave` with `includeText`. The bridge projects
  `disk_persisted` only when the live shadow, the replica, and the disk bytes
  are exact (the controller logs each such projection as
  `controller_crdt_replica_disk_persisted`) (`save_projects_exact_revision`). A third-party disk change stays
  in the editor's own conflict flow and never replaces editor authority
  (`third_party_disk_change_not_adopted`).
- A client that reloads another program's write into an unmodified buffer
  should report the reload as a reopen (`didClose`, `didOpen`). A client
  that sends it as a `didChange`, as Zed does, is handled by the bridge
  (section 3.8).
- **Optional, shipped (P4):** the `agent-doc/persistCurrent` request (bridge
  to editor), with `textDocument` (`uri`, `version`), `expectedContentHash`
  (the SHA-256 hex digest of the text) and `expectedContentLength` (bytes). It
  maps the `persist_current` intent. A client opts in with
  `capabilities.experimental.agentDoc.persistCurrent`, and the bridge then
  registers `persist_current: true`. When a retained delivery needs a native
  save, the controller stages it for each such replica and the next
  `replica_pull` delta carries it (`CRDT-REPLICA-WIRE.md`; ops event
  `retained_persistence_bridge_save_requested`). The bridge asks only while
  its buffer shows exactly that revision and no earlier request is
  unanswered. The client saves only if the buffer still matches, and answers
  `saved`, `rejected` (another revision; nothing written), or `deferred` (the
  write failed). The exact disk is the proof the controller's retry reads
  (`proof=exact_disk`), so an agent's `write --commit` finishes without the
  operator saving (`persist_current_exact`). A kind on the liveness plane
  also forwards the answer as a typed receipt (§3.8).
  Without the opt-in, closeout falls back to exact-disk proof once the
  operator saves.
- Reload of the agent-doc binary: the bridge watches its own executable and
  hands over in place. The editor sees no restart
  (`operator_edit_survives_binary_replacement`). If the handoff is refused,
  the bridge keeps serving and sends one `window/showMessage` asking for a
  language-server restart. Reload of the client package
  is the editor's normal plugin reload. The client keeps no CRDT state, so it
  can lose none.
- Controller restart: a pull refused with `detached_authority` or
  `missing_replica` (`ReplicaRefusalReason`, `CRDT-REPLICA-WIRE.md` section 4)
  means the controller lost this replica's membership, as after a relaunch.
  The bridge re-registers from the visible buffer through the same
  disk-based reconcile, at most once per second per document, so unsaved
  text reaches the relaunched controller and the buffer is not rolled back
  (`controller_restart_self_heal`, `divergent_history_reregister`; capability
  `controller_reboot_self_heal_v1`). The FFI `-4` and history-lineage
  re-registers use the same reconcile.

### 3.5 Commands and actions (required: Run, Claim, Start; others optional)

The client binds editor commands to the CLI, with the arguments in `SPEC.md`
§1–§3. The binary owns every decision:

| Action | Requirement | CLI |
|---|---|---|
| Run (submit) | required | save, `agent-doc tmux start <rel>`, then the controller `editor_route` |
| Start Agent Doc | required | `agent-doc tmux start <rel> --client-id <id>`, with `AGENT_DOC_PROGRESS=1` |
| Claim | required | `agent-doc claim <rel> [--position <pos>]` |
| Sync Tmux Layout | optional | `agent-doc sync …`. A bridge editor with no measured layout declares `layout_authority=document_only` and is routed by document only |
| Clear Session Context and the other `SPEC.md` §6a actions | optional | as `SPEC.md` |
| Compact Exchange, Initialize Session (`SPEC.md` §2a), Dashboard (§6c) | optional | `agent-doc compact <rel> --component exchange --commit`, `agent-doc init-session <rel>`, `agent-doc dashboard --write` |
| About | optional | `agent-doc version --json`, plus the bridge's `serverInfo.version` |
| Claim Artifact Session (`SPEC.md` §2c) | optional | `agent-doc init <control> --artifact <rel>` when the control session is missing, then `agent-doc claim <control> [--position <pos>]` |
| Action menu (`SPEC.md` §6) | optional | none: one picker over the client's own actions (Neovim: `vim.ui.select`) |
| Force Claim, Run with Junie, Fix Document, Stop, Cancel Turn, Kill Supervisor, Resync, GC | optional | Neovim: `claim <file> --force`; save then `run --agent junie <file>` and `fix <file>`; `session stop-agent <file>` and `session cancel-turn <file>`; from the project root, `admin kill-supervisor`, `resync --fix`, and `gc`. The client never types into tmux |

Neovim also binds `:AgentDocSync` and `:AgentDocLoadTmux` (both run
`agent-doc tmux start <file>`, then send the current tabpage snapshot as
`agent-doc/syncLayout`) and `:AgentDocGotoSection` (asks
`agent-doc/documentOutline` and jumps to the chosen heading; a bang or a
second command jumps to the heading's end). A successful Claim runs
`tmux start <file>` and does not ask the bridge to sync. Document Explorer
stays staged: the shared derivation only lays out rows the host already
fetched, and search calls `tsift`, which this client does not require.

On Clear, Recycle, and Restart, a client that sees `operatorNotice` sends
the CLI evidence as the `agent-doc/sessionCommand` request (`command`,
`succeeded`, `force`, `output`, `relativePath`). Recycle and Restart both
use command `restart`. The bridge derives one notice and notifies
`agent-doc/operatorNotice`. The response is `{notified:true}` or
`{generic:true}`; the client renders only the notification. A generic
result, or a bridge that does not serve the notice, keeps the client's own
CLI report. A stdout marker `ui_outcome=steering_delivered_to_owner` emits
the command event and does not notify.

Scenario `command_actions_invoke_cli` checks the argv against a recording fake
`agent-doc` on `PATH`, and the optional scenario `session_actions_invoke_cli`
does the same for the optional actions a client binds (Neovim binds the
`SPEC.md` §6a actions, Compact Exchange, Initialize Session, Dashboard,
About, Force Claim, Run with Junie, Fix Document, Stop, Cancel Turn, Kill
Supervisor, Resync and GC). `claim_artifact_invokes_cli` checks Claim Artifact Session and
`action_menu_invokes_actions` the action menu the same way. Clients must
never type into tmux themselves.

Hosting the project's tmux session in an editor terminal is
`ide_hosted_tmux_v1`, which JetBrains and VS Code advertise because neither is
a terminal. It is `not_applicable` for Neovim and Vim (`plugin-parity.tsv`):
both usually run inside tmux, where a tmux client in the editor's terminal
would nest tmux. Neovim instead offers the opt-in `:AgentDocTerminal`, which
runs the attach command of `agent-doc tmux ensure <rel> --json` in a new
`:terminal` window only while `$TMUX` is unset (Neovide, a plain terminal),
and refuses inside tmux without running the CLI. It advertises nothing;
the optional client-only scenario `terminal_attach_outside_tmux` checks both
paths.

### 3.6 Status and queue views (optional)

- `textDocument/inlayHint` (queue glyphs) and `textDocument/foldingRange`
  (closed subtrees) ship today (`queue_tree_glyphs_and_folds`). Neovim turns
  both on for a session buffer once the bridge reports it `attached`
  (`agent-doc/documentState`): `vim.lsp.inlay_hint.enable` for the buffer,
  and `foldmethod=expr` with a foldexpr that returns `vim.lsp.foldexpr()`
  unchanged the first time a line is seen, keeps an operator-opened fold
  open, and uses `vim.lsp.foldtext()`, so a closed subtree collapses below
  its row under the default `foldlevel` of 0. Other Markdown keeps its own
  settings, and the `inlay_hints` and `folding` options turn either off.
- Tree Status is a `textDocument/codeAction` plus `workspace/executeCommand`,
  and ships today. Neovim's surface is `:AgentDocTreeStatus` (and the
  action menu): it requests the code action at the caret with trigger kind
  1, shows the native text, runs the show command so `window/showMessage`
  fires, and offers each deletable row plus Done.
- **Shipped:** `agent-doc/visualTokens` (`textDocument`) returns the native
  visual tokens of the live session buffer as LSP ranges in the negotiated
  position encoding (`visual_tokens_match_native`). Each token is
  `{ kind, range }`. A component close also carries `opening_context`, the
  same label `agent_doc_visual_tokens_json` adds. A buffer outside
  agent-doc mode gets `null`. Neovim paints them as extmarks in one
  namespace (replaced as a set, debounced 120 ms) and shows
  `opening_context` as virtual text. The bridge advertises the request as
  `capabilities.experimental.agentDoc.visualTokens`.
- **Shipped (P4):** the `agent-doc/queueView` request (`textDocument`, and
  optional `options`: the lens `agent_doc_queue_view_json` takes) returns the
  same JSON as `agent_doc_queue_view_json`, from the live buffer and not the
  saved file. An unknown lens is `InvalidParams` (-32602); a queue that does
  not parse is `RequestFailed` (-32803); a buffer outside agent-doc mode gets
  `null` (`queue_view_matches_native`). Clients render it in a scratch split,
  an `*agent-doc-queue*` buffer, or a popup window; Neovim's and Vim's is
  `:AgentDocQueue`. Neovim remembers a lens (`mine`, `states`, `group_by`,
  `limit`) per project under `stdpath('state')` and offers the bridge's
  `states`, `group_bys` and `limits` with `gL`. The default request stays
  `{width}` until the operator picks a lens. The scratch buffer follows the
  source buffer it was opened from, refreshing 150 ms after that buffer's
  text changes. A null `lines` keeps the previous text. In Zed, which has no client surface for it,
  `agent-doc queue view <file> --watch` in a terminal split stays the
  fallback.
- **Shipped:** `agent-doc/surface` (editor to bridge, notification) carries
  the current tabpage's `winlayout()`, each window's path, and the focused
  window. The bridge derives columns with `nvim_winlayout` and publishes a
  complete snapshot through `observe_json`. It does not shell `tmux`. An
  incomplete snapshot (an unknown path, or a file the client did not
  classify) publishes nothing. A client that has never published a complete
  snapshot keeps `layout_authority=document_only`. Neovim debounces the
  report by 100 ms and skips it while a rename is in progress.
- **Shipped:** `agent-doc/documentOutline` (editor to bridge, request)
  returns the shared document-prompt outline of a source the client sends,
  or of the bridge's buffer text. Neovim's `:AgentDocGotoSection` selects
  one node and jumps to its line; a bang or a second command jumps to
  `end_line`. An edit while the picker is open cancels it. The client has
  no Markdown parser of its own.
- **Shipped:** `agent-doc/syncLayout` (editor to bridge, request) takes the
  same snapshot as `agent-doc/surface` and syncs a complete measured layout
  with caller kind `manual` and `layout_authority` `frontend_measured`.
  Neovim's `:AgentDocSync` and `:AgentDocLoadTmux` run `tmux start` first,
  then this request. The automatic surface path observes and does not call
  this request.
- Client-only scenario `nvim_surface_and_notices`: Neovim reports the
  current tabpage winlayout as `agent-doc/surface`, renders
  `agent-doc/operatorNotice`, and stays silent for
  `ui_outcome=steering_delivered_to_owner`. Emacs and Vim do not own that
  surface.
- **Shipped (P4):** the `agent-doc/documentState` notification (bridge to
  editor): `textDocument` (`uri`), `attachment` (`attached`, `divergent`, or
  `detached`), `delivery` (`idle`, `pending` while a remote revision is not
  yet in the buffer, or `stalled` after repeated rejected edits), and
  `editorKind`. It goes only to a client that opts in with
  `capabilities.experimental.agentDoc.documentState`, once per change of a
  session buffer; a buffer that leaves agent-doc mode gets `detached` once,
  and a Markdown buffer that never was a session gets none
  (`document_state_reports_attachment`). The turn state is not in it yet: it
  lives in the controller's route and supervisor planes, which the bridge
  does not pull.

The bridge advertises these in `initialize` as
`capabilities.experimental.agentDoc` (`caret`, `queueView`, `persistCurrent`,
`documentState`, `visualTokens`, `operatorNotice`, `surface`,
`sessionCommand`, `documentOutline`, `syncLayout`), so a client calls only
the ones its bridge serves.

### 3.7 Required bridge changes before a second client

Items 1–4 shipped in phase P1. Item 5 shipped in phase P4.

1. **Shipped.** `--editor <kind>` and `clientInfo` set `editor_kind`, and the
   `source` field becomes `<kind>_lsp` (§3.1).
2. **Shipped.** Document-only routing follows the declared
   `layout_authority`, not the editor's name (`effective_layout_authority` in
   `editor_contract.rs`). A declaration wins, on a registration or an
   `editor_route`: any editor that declares `document_only` is routed by
   document only (`reason=declared_document_only`), and a bridge source that
   declares `frontend_measured` keeps it. An undeclared request from a bridge
   source (`<kind>_lsp`) defaults to `document_only`
   (`reason=bridge_exposes_no_layout`), which keeps a route from an older Zed
   extension routed as before. Every other undeclared request keeps the
   editor's own layout.
3. **Shipped: informational.** For Neovim, Vim, and Emacs the controller
   reports `editor_version` with `status=informational` and compares it with
   nothing (`BridgeClientVersionPolicy`). Zed keeps its release-paired
   comparison. Teaching `expected_editor_plugin_version` each kind was
   rejected because:
   - the client keeps no CRDT state, so a stale client package cannot lose
     or corrupt document state;
   - the generation that can skew is the bridge binary, which
     `editor_binary_version` and `binary_status` already report;
   - no release pairs a Neovim, Vim, or Emacs package yet (P7 adds
     `plugin install` and the release-parity columns), so a paired version
     would mark every client `stale`;
   - `clientInfo.version` is the editor's own version (Neovim `0.12.7`), not
     a package generation the release could pair.

   P7 kept every kind `Informational`. The binary now carries the client
   (§4.1), so the package generation is the binary's own, and the bridge's
   `clientInfo.version` still names the editor, not the package. A stale
   install is reported where it can be fixed: `agent-doc plugin list` names
   an install that differs from the client the binary carries, and
   `agent-doc upgrade` and `make install` refresh it.
4. **Shipped.** Incremental `didChange`, `positionEncoding` negotiation, and
   versioned `documentChanges` in `workspace/applyEdit` (§3.1, §3.2). The
   negotiated session, every open buffer, and each document's version travel
   through binary handoff (schema `agent_doc_zed_lsp_handoff/v2`; a v1 file
   resumes as the Zed session it was).
5. **Shipped.** The `agent-doc/*` methods (`caret`, `queueView`,
   `persistCurrent`, `documentState`, `operatorNotice`, `surface`,
   `sessionCommand`, `documentOutline`, `syncLayout`, `visualTokens`, §3.3,
   §3.4, §3.5, §3.6), each moved from `proposed` to `shipped` in
   `editor-protocol.tsv` in the change that implemented it
   (`agent-doc-zed-lsp-io/src/extensions.rs`).

### 3.8 The reliable-sync authority plane (Join)

The reliable-sync liveness plane is the controller's editor authority: a live
registration for `(document, pid)` is what makes the controller treat a
document as held by an editor, and what its operator-text-authority fence
reads before it sends a mutation through that editor. JetBrains and VS Code
publish their membership through the cdylib. A bridge kind joins the same
plane once its `plugin-parity.tsv` column advertises
`operator_text_authority_v1` (operator decision: Join). Until then it keeps
the relay-only attachment it had before, because a live registration without
that capability blocks every agent write (`missing_operator_text_authority`).

What the plane needs from a peer, and how the bridge carries it:

1. **Membership.** On attach the bridge publishes `Open` (with a fresh add
   tag) and `Register` (pid, kind, replica identity as `editor_id`,
   `clientInfo.version`, the column's capabilities) through the
   controller-owned durable outbox, as the cdylib does
   (`agent-doc-zed-lsp-io/src/liveness.rs`). `didClose` publishes `Close` of
   that tag once its reopen window passes (the reopen rule below). The pid
   is the bridge's own: a client runs one bridge and the bridge exits with
   it, so the controller's process-exit watcher retires a bridge that dies
   without a word. An in-place binary handoff keeps the pid,
   and the handoff file carries each document's tag. A publish that does not
   reach the controller is retried from the poll loop
   (`liveness_membership_published`).
2. **Restart.** A relaunched controller restores the durable registration
   before the bridge has registered with its relay. The relay therefore
   refuses a `replica_update` from a bridge identity it has no member for
   (`crdt_replica_update_refused_unknown_bridge_member`,
   `recovery=bridge_reregister_from_visible_buffer`), and the bridge
   re-registers from its visible buffer. The controller does not push a
   restart rebuild to a bridge kind: a bridge has no IPC endpoint, and the
   failed push would queue a `replace` over the operator's text
   (`controller_restart_self_heal`).
3. **Receipts.** The registration names `lazily_transport_receipts_v1`
   only while the client answers `agent-doc/persistCurrent`. The bridge then
   forwards each answer as `replica_persist_receipt` (`content_hash`,
   `content_len`, `persist_outcome`: `saved`, `rejected` or `deferred`,
   `CRDT-REPLICA-WIRE.md`). The native save treats such a registration as a
   route: it stages the request for the bridge's next pull and reads the
   receipt for exactly that revision. `saved` counts as a request applied,
   as a native endpoint's acknowledgement does, and the exact disk still
   proves the write. `rejected` counts as a projection that moved on.
   `deferred` asks again. With no receipt yet, the save reports
   `awaiting_receipt:<n>`, which asks nothing of the operator
   (`persist_receipt_recorded`).
4. **Peer replica pull.** A bridge kind that names peer_replica_pull_v1
   asks, once a session document is open and then about every two seconds,
   which of this process's registrations have no replica. The ask is a log
   line. It does not relaunch the controller, and it is not the replica
   pull loop. After the controller is killed, membership loss usually heals
   before a missing hub can be observed, so the proof is the ask, not a
   rebuild (`peer_replica_pull_rebuilds`). When a returned registration is
   an open document, the bridge reattaches that buffer from disk. Neovim
   names the capability. Zed, Emacs and Vim do not, and they never ask.

A kind graduates both cells only when every scenario that proves them
passes at L1 and is driven by its L2 harness. Neovim, Vim and Emacs
graduated both. For Vim that took two client fixes: a reload of an attached
buffer is reported as a reopen (`didClose`, `didOpen`), not as a change, and
a save on request over another program's write is `deferred`, because Vim
asks "changed since reading it" even for `:write!`. Emacs already deferred
that save and eglot already reports a revert as a reopen; its client now
saves when the file holds exactly the revision, and its L2 harness answers
Emacs's own "changed on disk" question (visiting the file again) and runs
Auto Revert's check, as an operator's session would.

**Reopen rule.** Neovim, Vim and eglot report a reload as a reopen, and
send the `didClose` and `didOpen` back to back. A bridge that left the relay
at that `didClose` would let another program's write in whenever the
document has nothing uncommitted (for example one never edited since its
last commit): with no editor left, the controller evicts the hub, and the
`didOpen` registers again from the disk, so canonical becomes the write.
The bridge therefore keeps a closed document's registration and liveness
membership for a reopen window (`REOPEN_GRACE`, 2 s), and stops serving
the buffer meanwhile. A `didOpen` of the same buffer within the window
resumes that registration: the reopened text reconciles with the kept
replica against the disk revision, as an opening does
(`opening_reconcile`), so a reload of the write shows the disk revision,
publishes nothing and gets canonical projected back. Once the window
passes without a `didOpen`, the close deregisters as before. A document
written while no editor holds it is therefore still the disk's revision:
the next open after the window registers from the disk and loads it. The
bridge's exit and a binary handoff retire a pending close at once.
`third_party_disk_change_not_adopted` reloads a never-edited document at
L1 for every kind and at L2 in each client, and at L1 also opens a
document a program wrote after its close had deregistered, which must
load the write.

Zed stays `staged` for both cells, and an L2 harness would not change that
(probed with Zed 1.31, 2026-12-21):

- Zed starts under a virtual display (Xvfb) with this checkout's extension
  and runs `agent-doc zed-lsp`, but it has no headless mode and no scripting
  API. A harness could only send X11 keystrokes and read the buffer through
  the clipboard.
- `lazily_transport_receipts_v1` needs a client that answers
  `agent-doc/persistCurrent`. Zed's extension API (`zed_extension_api`
  0.7.0) cannot answer a server request, add a client capability or save a
  buffer, so the bridge never names receipts for Zed. An agent write into an
  open Zed buffer waits until the operator saves.
- `third_party_disk_change_not_adopted` used to fail in a real Zed. When
  another program writes the file, Zed reloads an unmodified buffer and
  sends the reload as a `didChange`, and the bridge published it as an
  operator edit. A modified buffer stays in Zed's conflict flow. The bridge
  now treats that reload as a reopen of the disk revision
  (`disk_reload` in the bridge): it publishes nothing from it and projects
  canonical back over the reloaded bytes. It keeps its registration.
  Leaving the relay would leave the document with no editor, the
  controller would evict a hub with nothing uncommitted, and the next
  registration would bootstrap from the disk and adopt the write (seen in
  Zed 1.31 with a document opened and never edited). A `didChange` is that
  reload only when all three hold:
  - the buffer before the change was unmodified: its text equals the disk
    revision it last matched, which the bridge reads at registration and
    takes from each `didSave`;
  - the result equals the bytes the file holds at that moment, read when
    the change arrives;
  - those bytes differ from that revision, so another program wrote since.

  Typing after a save never matches, because the disk still holds the
  saved revision. Retyping deleted text back to the saved bytes does not
  match either, because the buffer was already modified before that
  keystroke. A modified buffer never reads the disk. If the replica
  already holds the reloaded text (the controller wrote it), the change
  only moves the revision. The scripted Zed profile at L1 now sends the
  reload as Zed does, both before any edit and after a save, and the other
  profiles report a reopen. This fixes the scenario, but the cell still
  waits on the other two gaps.
- `command_actions_invoke_cli` is a required client-only scenario, and the
  Zed extension has no command surface for Run, Start or Claim.

## 4. Reference clients

| Editor | Recommended client | Rejected alternatives |
|---|---|---|
| Neovim ≥ 0.11 | Lua plugin `editors/nvim/` (shipped in P3, [`nvim/README.md`](nvim/README.md)) that calls `vim.lsp.start{ cmd = {'agent-doc','editor-lsp','--editor','nvim'} }` on `FileType markdown`. Commands use `vim.system`. P4 adds the queue view in a scratch split and `CursorMoved` debounced into `agent-doc/caret`; the session actions of §3.5 followed. | LuaJIT FFI to the cdylib: it would put the CRDT and native reload in the Neovim process and re-port the replica forwarder that VS Code keeps in `crdtReplica.ts` (about 85 KB). A remote-plugin host: needs an extra runtime. |
| Emacs ≥ 29 | `editors/emacs/agent-doc.el` on built-in eglot (shipped in P5, [`emacs/README.md`](emacs/README.md)): `agent-doc-global-mode` starts eglot itself, with an `eglot-lsp-server` subclass, for the `markdown-mode`/`gfm-mode`/`markdown-ts-mode` buffers of an agent-doc project, and a `project-find-functions` entry (consulted only in `eglot-lsp-context`) makes the agent-doc root their project, so one bridge serves the root. It adds no `eglot-server-programs` entry, which would take every Markdown buffer from another server. Commands use `make-process`, and the queue view is a special-mode buffer. About 900 lines. | An Emacs dynamic module (C ABI, same issues as FFI). A raw `make-network-process` to the controller socket: Elisp would have to reimplement the CRDT. lsp-mode: works, but eglot ships with Emacs. |
| Vim ≥ 9.1 | `editors/vim/` in vim9script (shipped in P6, [`vim/README.md`](vim/README.md)): its own small LSP client, the subset the bridge needs, over a `job_start` channel in `lsp` mode, with `listener_add` for incremental changes, so no third-party dependency is needed. One bridge serves each agent-doc root. Commands use `job_start`, and the queue view is a scratch split. About 1,100 lines with comments. | Vimscript `libcall` (one string argument, no callbacks). A raw channel to `controller.sock` (would need the CRDT in Vimscript). Registering with yegappan/lsp: a second dependency, and its change tracking is not the exact splice the bridge needs. |

### 4.1 Distribution (shipped in P7)

Each client lives under `editors/<kind>/`, and `agent-doc plugin install
<kind>` installs it (`<kind>` is `nvim`, `vim`, or `emacs`; `neovim` is an
alias of `nvim`). `src/plugin_bridge.rs` owns the behaviour; the rules are:

- **The binary carries the client.** Every packaged file of
  `editors/<kind>/` (everything except `test/`) is compiled into the
  `agent-doc` binary, so a release install, a `make install`, PyPI, and
  Homebrew all ship the client that matches the bridge. Installing needs no
  network and no checkout. A drift test fails when a file is added to or
  removed from `editors/<kind>/` without the embedded list following.
  `--local` copies the same files from the checkout's `editors/<kind>/`
  instead, for client development.
- **Standard paths, no plugin manager.** The default target is:

  | Kind | Directory |
  |---|---|
  | `nvim` | `${XDG_DATA_HOME:-~/.local/share}/nvim/site/pack/agent-doc/start/agent-doc` (Windows: `%LOCALAPPDATA%\nvim-data\site\pack\agent-doc\start\agent-doc`) |
  | `vim` | `~/.vim/pack/agent-doc/start/agent-doc`, or `${XDG_CONFIG_HOME:-~/.config}/vim/pack/agent-doc/start/agent-doc` when only that Vim directory exists (Windows: `~/vimfiles/pack/agent-doc/start/agent-doc`) |
  | `emacs` | `~/.emacs.d/agent-doc`, or `${XDG_CONFIG_HOME:-~/.config}/emacs/agent-doc` when only that Emacs directory exists |

  An existing agent-doc install in any of a kind's directories is kept as the
  target. `--plugins-dir <dir>` names the exact package directory instead,
  for example for an `NVIM_APPNAME` profile. Neovim and Vim load a
  `pack/*/start/` package at their next start. Emacs needs the `load-path`
  entry, so the install prints the three init lines
  (`add-to-list 'load-path`, `require`, `agent-doc-global-mode`); it never
  edits an init file.
- **Versioned and idempotent.** The package directory holds
  `agent-doc-package.json` (`kind`, `version`, the installed `files`). The
  version is the binary's. An install whose files and manifest are already
  byte-identical writes nothing and reports `already current`. Otherwise the
  new tree is written to a staging directory beside the target and swapped in
  by rename, so a file the new client dropped does not survive and a failed
  write leaves the previous install in place.
- **Never someone else's files.** A target that is a symbolic link (the
  `ln -s` checkout setup the client READMEs describe), a file, or a non-empty
  directory without an agent-doc manifest of that kind is refused, naming the
  path. Nothing is written.
- **Dry run and status.** `--dry-run` reports what an install or update
  would do and writes nothing. `agent-doc plugin list` prints one line per
  managed install, `<kind> v<version> <dir>`, and says when the install
  differs from the client the running binary carries.
- **Update and upgrade.** `agent-doc plugin update <kind>` refreshes every
  managed install of that kind and fails when there is none. The
  `agent-doc upgrade` reconcile (`update_all_installed`) refreshes every
  managed install from the upgraded binary, and `make install` does the same
  through `install-editor-plugins`, so an installed client follows the binary.

`plugin-parity.tsv` has a column per client, and every row started
`staged`; `release-parity.tsv` has an `nvim`, `emacs`, and `vim` column, so
each release records what it changed for each client.

## 5. Conformance suite

### 5.1 Layers

- **L1, bridge conformance (editor-independent, shipped in P2).** The Rust
  test target `tests/editor_conformance.rs` spawns the real `agent-doc
  editor-lsp --editor <kind>` against a real controller in a temporary
  project, for every `BridgeEditorKind`, and acts as a scripted LSP client
  with that kind's typical `clientInfo` and offered encodings. The client keeps
  a buffer per document, sends each edit as one ranged `didChange`, and
  answers each `workspace/applyEdit` as a real client does: it refuses a
  delivery naming a version its buffer moved past, and otherwise applies it
  and sends the echo. An agent-side peer is a second CRDT replica of the same
  controller. Nothing in the bridge or the controller is mocked. It proves the
  bridge's half of every scenario once, for every client.

  Coverage is typed. A `scenarios!` table gives each manifest row exactly one
  disposition and generates one test per row (`scenario::<id>`); a row with
  no table entry, or an entry with no row, fails the run. The dispositions:
  - `Bridge`: the case passes for every kind, and the row's `bridge_evidence`
    is `conformance::<id>`.
  - `KnownGap`: the bridge does not meet the scenario yet (§5.4). The case
    still runs and must fail with a scenario violation, not a harness error;
    when it passes, the run fails until the entry becomes `Bridge`.
  - `AwaitsMessage`: the scenario needs a `proposed` message. The case proves
    the bridge does not serve it, and the run fails once `editor-protocol.tsv`
    marks it `shipped`. A required scenario may not wait. No scenario waits
    since P4 shipped every proposed message.
  - `ClientOnly`: the bridge has no half, and the client's L2 harness covers
    the scenario (`command_actions_invoke_cli`, `session_actions_invoke_cli`,
    `terminal_attach_outside_tmux`, `claim_artifact_invokes_cli`,
    `action_menu_invokes_actions` and `nvim_surface_and_notices`).

  A kind advertises a capability only when its column selects it and every
  scenario naming the capability is a `Bridge` case for that kind
  (`bridge_capabilities_graduate_only_with_passing_scenarios`).
- **L2, client conformance (one per editor, Neovim shipped in P3, Emacs in
  P5, Vim in P6).** Each
  client ships a headless harness driver that speaks the NDJSON harness
  vocabulary of `cross_editor_simworld` on stdin and stdout, extended with
  `caret`, `save`, `queue_view`, `command` and (Neovim) `disk_change`. The driver runs the *real*
  editor and its real client package against a real bridge and controller:
  - Neovim: `nvim --headless --clean -l editors/nvim/test/harness.lua`. The
    driver edits with `nvim_buf_set_text`, reads text and caret with
    `nvim_buf_get_lines` and `nvim_win_get_cursor`, and pumps the event loop
    with `vim.wait`. The Rust runner is the `l2_nvim::<id>` tests of
    `tests/editor_conformance.rs`: it starts that Neovim in the temporary
    project with private `XDG_*` directories, the built `agent-doc` first on
    `PATH` and no `$TMUX`, and acts as the agent peer. An exhaustive table
    gives every scenario a Neovim disposition: an L2 case, or not yet (with
    the reason). `command_actions_invoke_cli` runs against a recording fake
    `agent-doc` and a fake `tmux` on `PATH`.
  - Emacs: `emacs --batch -Q -l editors/emacs/test/harness.el`. The driver
    edits with `insert` and `delete-region`, reads text and caret with
    `buffer-substring-no-properties` and `window-point`, and pumps with
    `accept-process-output`. The `l2_emacs::<id>` tests run it as the Neovim
    runner runs Neovim, from the same scenario cases (only the spelling of
    `command` differs: a Lisp form, not an Ex command), with a private `HOME`
    as well, since `-Q` still keeps `~/.emacs.d` state. A batch Emacs needs
    three things a headless Neovim does not:
    - It never reads stdin while waiting for process output, and it buffers
      what `princ` writes, so the driver reads and writes its stdio through
      two `cat` helpers on `/proc/<pid>/fd` (Linux only).
    - It never runs idle timers, and eglot sends typing from one
      (`eglot-send-changes-idle-time`, 0.5 s). The driver runs each idle
      timer once Emacs has been idle for its delay since the last input
      command, as the command loop would.
    - No Markdown mode ships with Emacs, so the driver defines a
      `text-mode` stand-in named `markdown-mode` for `.md` files.

    Since eglot sends typing only once Emacs is idle, a delivery can arrive
    while typing is pending, so the client sends the pending changes before
    it judges a delivery's version, and the delivery's echo at once, as its
    own `didChange`. The scenarios pass on Emacs 29.3 (eglot 1.12, which
    sends no `clientInfo`, so the editor version registers as `unknown`),
    30.2 and 31.1 (eglot 1.24). `bounded_editor_splices_v1` and
    `controller_reboot_self_heal_v1` graduated for Emacs on them: eglot
    reports each change from `before-change-functions` and
    `after-change-functions`, so an edit inside repeated text is reported
    where it was made.
  - Vim: `vim -N -u NONE -i NONE -n -es -S editors/vim/test/harness.vim`.
    Silent Ex mode needs no pty: it reads its commands from stdin, so the
    runner sends each one as an Ex command line, `AgentDocHarness <json>`,
    and channel and timer callbacks run while Vim waits for the next line or
    sleeps inside one (checked on 9.1.16 and 9.2). The driver types each
    edit in Insert mode (`<Del>` per deleted code point, then the text),
    reads text and caret with `getbufline` and `getcurpos`, and replies with
    `writefile` to `/dev/stdout` (Linux only). The `l2_vim::<id>` tests run
    it as the Neovim runner runs Neovim, from the same scenario cases and
    Ex commands, with a private `HOME`. Silent Ex mode never redraws, and
    Vim calls a `listener_add` callback just before a redraw, so the driver
    flushes the client's listener after each edit as that redraw would, and
    fires `CursorMoved` after moving the caret.

    A `listener_add` callback names the changed lines and each change's
    first column, not the text, and Vim may call it in the middle of an
    operation: a line join has copied the next line but not deleted it yet.
    So the callback only keeps the earliest change it was told of, and the
    client sends one change once Vim has finished: the buffer against the
    text the bridge has, starting at that change and ending at the common
    tail. The earliest change fixes the start, so an edit inside repeated
    text is reported where it was made; `bounded_editor_splices_v1` and
    `controller_reboot_self_heal_v1` graduated for Vim on that. A delivery
    is applied with `setbufline`, `appendbufline` and `deletebufline`, which
    work on a hidden buffer; the client sends pending typing before it
    judges a delivery's version, and the delivery's echo at once, as its
    own `didChange`.

  The Rust runner reads `conformance-scenarios.tsv`. A client column may
  mark a capability `supported` or `conditional` only while every scenario
  that proves it passes at L1 and is an L2 case for that client, and a client
  with a harness must drive every required scenario that has no bridge half
  (`client_capabilities_graduate_only_with_passing_l2_scenarios`). So
  graduating a capability means passing its scenarios, not editing a cell.
  The scenarios pass where they are necessary, not sufficient: a capability
  that also names a plane the bridge does not serve stays `staged`
  (`lazily_transport_receipts_v1` names the reliable-sync receipt plane).

  The Neovim client found two defects the scripted L1 client cannot:
  - Neovim's own incremental sync rebuilds each change from a diff of the
    changed lines, so an edit inside repeated text is reported at the wrong
    copy (`local_edit_bounded_splice`). The client therefore sends the exact
    changes `nvim_buf_attach` reports (`on_bytes`), batched per event-loop turn
    into one `didChange`; `bounded_editor_splices_v1` graduated for Neovim on
    that. `controller_reboot_self_heal_v1` graduated for Neovim too, once
    `controller_restart_self_heal` and `divergent_history_reregister` passed
    at L1 (§5.4) and in Neovim.
  - Neovim applies an insert after the final newline as whole appended
    lines: 0.12 then trims the blank line it added, in a second content
    change of the same `didChange`, and 0.11 keeps it. The bridge judged an
    echo per content change, so the intermediate (or blank-line) buffer was
    published as operator input and the delivery repeated forever
    (`attach_bootstrap_from_canonical`). The bridge now judges an echo by
    the `didChange` result (§3.2), which settles 0.12's two changes. 0.11's
    result is not the delivered text at all, so the client still moves such
    an insert before the final newline, and each delivery lands, and echoes,
    as one change. Without that, L2 passes on 0.12.7 and fails on 0.11.0.

  An audit of the Neovim client against the JetBrains and VS Code bar found
  three more gaps, each now checked at L2 (on 0.11.0, 0.12.7 and 0.13.0):
  - Neovim's own `workspace/applyEdit` handler prints the edit's label, so
    every agent write showed `Workspace edit agent-doc realtime update` in
    the message area. The client applies the edit itself, silently;
    `background_delivery_focus_neutral` checks the messages in Neovim and
    Vim.
  - `agent-doc/persistCurrent` saved with `:write`, which asks whether to
    overwrite a file another program rewrote since Neovim read it. The
    client answers `deferred` then, as the Emacs client does (unless the
    file already holds exactly that text, which `:write!` cannot lose), and
    `third_party_disk_change_not_adopted` runs in Neovim: keeping the buffer
    at the W12 conflict keeps it and the controller, and an 'autoread'
    reload of a saved buffer reaches the bridge as a reopen of the disk
    revision, a stale opening, so canonical is projected back over it.
  - The client bound only Run, Start, Claim and the queue view. It now binds
    the optional actions of §3.5 (`session_actions_invoke_cli`).

- Isolation: every run uses a temporary project root, its own controller, and
  `env -u TMUX tmux -L <unique>` for any tmux step. A run never touches the
  operator's server.

### 5.2 Scenarios

The ids, requirements, and existing coverage are in
[`conformance-scenarios.tsv`](conformance-scenarios.tsv). The required core:

- `attach_bootstrap_from_canonical`: attach projects canonical state
  downstream. A divergent opening buffer is never published upstream.
- `non_session_markdown_noop`: a Markdown file with no session marker gets no
  registration, no edits, and no diagnostics.
- `concurrent_edits_converge`: operator typing in the editor and an agent
  write through the controller interleave, and every replica and the
  controller converge to text that contains both.
- `deleted_text_not_resurrected`: operator deletion followed by an agent retry
  does not bring deleted queue text back.
- `operator_edit_survives_binary_replacement`: edits made while the agent-doc
  binary is replaced (install) survive the bridge handoff byte for byte.
- `operator_edit_survives_client_reload`: edits made while the client package
  reloads, or while the bridge process restarts, are preserved, and the
  re-registration bootstraps from the visible buffer.
- `controller_restart_self_heal`: after the controller is killed and its
  socket left stale, the next operator edit converges with no manual step.
- `queue_claim_markers_roundtrip`: the controller writes a claim marker on a
  queue row, the operator edits the row text around it, and the marker is
  neither lost nor duplicated after the next pull and save.
- `caret_outside_edit_stable`: a remote apply before, after, or in another
  component leaves the caret on the same character.
- `background_delivery_focus_neutral`: delivery to a hidden or non-current
  buffer does not change the current window, buffer, or viewport.
- `save_projects_exact_revision` and `third_party_disk_change_not_adopted`.
- `liveness_membership_published`: an attached bridge of a joined kind holds
  one liveness registration naming its pid, kind and column. `didClose`
  (after its reopen window) and the bridge's exit retire it, and a staged
  column never registers (§3.8).
- `persist_receipt_recorded`: the client's `persistCurrent` answer reaches
  the controller as a typed receipt for that exact revision (§3.8).
- `divergent_history_reregister`: a refused divergent delivery re-registers
  from the visible buffer at most once per window.
- `command_actions_invoke_cli`: Run, Start, and Claim invoke the expected argv.
- `capabilities_match_parity`: the registration advertises exactly the
  client's `supported` and `conditional` parity cells.
- `split_echo_publishes_nothing`: a `didChange` that reports one delivery in
  several content changes (an end-of-buffer insert split in two, or an
  insert that overshoots by a newline and trims it) is the echo by its
  result, and publishes nothing.
- `operator_edit_with_echo_survives`: an operator edit in the same
  `didChange` as a split echo, before or after it, reaches the controller
  once, as a bounded splice.
- `rapid_row_rewrites_keep_one_row`: a burst of whole-row rewrites of one
  queue row without an id, long enough that the controller compacts its CRDT
  history under it, leaves one row with the last text in the buffer and the
  controller. A separate row that reads like one of the rewrites stays.

Optional: `local_edit_bounded_splice`, `utf8_position_encoding`,
`queue_view_matches_native`, `tree_status_action`, `persist_current_exact`,
`caret_presence_published`, `document_state_reports_attachment`,
`session_actions_invoke_cli` (the optional actions of §3.5 invoke the
JetBrains and VS Code argv), `terminal_attach_outside_tmux` (§3.5:
Neovim's opt-in terminal attaches only outside tmux),
`claim_artifact_invokes_cli` (§3.5: Claim Artifact Session creates a missing
control session and claims it, never the artifact),
`action_menu_invokes_actions` (§3.5: one picker lists the session actions in
popup order and runs the chosen one), `queue_tree_glyphs_and_folds`
(§3.6: the bridge's queue glyphs and closed-subtree folds of the live buffer,
which a client shows for a session buffer by default),
`visual_tokens_match_native` (§3.6: visual tokens and opening context),
`document_rename_moves_membership` (§3.1: a rename moves membership before
the next splice), `peer_replica_pull_rebuilds` (§3.8: a kind that advertises
peer_replica_pull_v1 asks which of its registrations lack a replica; another
kind does not),
and `claim_new_pane_on_cross_session_reject` (§3.5: a cross-session claim
rejection offers New Pane in This Session, Force Claim, and Switch Project
Session).

### 5.3 Make targets

`make editor-conformance` runs L1 (`cargo test --test editor_conformance`
from the shared test build). `editor-parity` depends on it, and CI runs
`editor-parity` in the `editors` job, which a change to an editor path, the
bridge (`agent-doc-zed-lsp-io`), `editor_contract.rs` or the runner triggers.
The conformance tests also run in the ordinary test suite.

Since P3 the target also runs L2 for every client whose editor is on `PATH`:
`l2_nvim::*` when `nvim` 0.11 or newer is there, (since P5)
`l2_emacs::*` when `emacs` 29.1 or newer is, and (since P6) `l2_vim::*` when
`vim` 9.1 or newer with `+channel`, `+job` and `+timers` is.
`AGENT_DOC_NVIM`, `AGENT_DOC_EMACS` and `AGENT_DOC_VIM` pick another binary.
These tests are ignored in the ordinary suite (and in the tmux sweep), so a
missing editor is reported `SKIPPED, not passed`, never as passed. CI
installs the oldest supported Neovim (a pinned, checksummed release, since
the runner's apt `neovim` is 0.9), Emacs 29.3 and Vim 9.1.16 (the exact
`emacs-nox` and `vim` versions of the Ubuntu 24.04 release pocket, whose
SHA-256 apt checks against the signed index), and sets
`EDITOR_CONFORMANCE_REQUIRE_L2="nvim emacs vim"`, so a missing editor fails
the CI run instead.

### 5.4 L1 known gaps

None. P2's runner found three required scenarios the bridge did not meet, and
all three now pass at L1 for every bridge kind (`L1::Bridge`; each row cites
`conformance::<id>`). A new gap is entered as `L1::KnownGap` and listed here.

- `operator_edit_survives_client_reload` (fixed): a restarted bridge
  registered fresh and projected canonical over the reopened buffer, so text
  typed while the bridge was down was deleted by the `agent-doc canonical
  projection` edit. This affected Zed: every language-server restart (a
  manual restart, a crash, or an extension reload) with a dirty buffer
  holding text the controller lacked. The bridge now measures the buffer
  against its disk revision and rolls its operator edits forward (§3.1).
- `controller_restart_self_heal` (fixed): after the controller was killed,
  the bridge's next request relaunched it, but the bridge ignored the typed
  `detached_authority` refusal of every later pull, so the relaunched
  controller stayed `detached` and edits never reached it until the language
  server restarted, which then rolled the unsaved edits back (the gap above).
  The bridge now re-registers from the visible buffer (§3.4).
- `divergent_history_reregister` (fixed): L1 cannot inject a divergent CRDT
  history without mocking the controller, so it drives the reachable case, a
  controller relaunch that retires the history. That is the re-registration
  path above. The `-4` window guard itself is covered by the unit test
  `zed_lsp::the_poll_routes_divergent_history_through_the_guard`; its
  re-register now uses the same reconcile, so text typed while the replica
  was divergent is kept.

The Zed parity cell of `controller_reboot_self_heal_v1` is still `staged`:
its scenario now passes, so it may graduate, but graduation changes what
Zed advertises and is left to its own change.

## 6. Phased plan

Sizes: S is up to about 500 changed lines (about one focused agent cycle), and
M is about 500–1,500 lines (two to four cycles). Each size includes tests.

| Phase | Deliverable | Size |
|---|---|---|
| P0 (this PR) | This document. `editor-protocol.tsv` and `conformance-scenarios.tsv`, with tests that tie shipped messages and existing evidence to the code. The `PLUGIN-SPEC.md` intent table completed, with a drift test. | S |
| P1 (done) | Bridge generalization (§3.7 items 1–4): `editor-lsp --editor`, declared `layout_authority`, incremental sync and bounded splices for the bridge, `positionEncoding`, versioned `applyEdit`. Zed keeps working through the alias. A written reference for the controller `crdt_replica` wire (gap 2): [`CRDT-REPLICA-WIRE.md`](CRDT-REPLICA-WIRE.md). | M (about 1–1.5k lines of Rust, plus tests) |
| P2 (done) | L1 conformance runner `tests/editor_conformance.rs`, driven by the scenario manifest, plus `make editor-conformance` wired into `editor-parity`. | M |
| P3 (done) | Neovim client `editors/nvim/` and L2 harness, in `make editor-conformance` and CI. Its `nvim` parity column graduated `bounded_editor_splices_v1`. | S–M |
| P4 (done) | Proposed `agent-doc/*` methods (`caret`, `queueView`, `persistCurrent`, `documentState`) in the bridge and the Neovim client. | M |
| P5 (done) | Emacs (eglot) client `editors/emacs/` and L2 harness, with the `agent-doc/*` methods, in `make editor-conformance` and CI. Its `emacs` parity column graduated `bounded_editor_splices_v1` and `controller_reboot_self_heal_v1`. | S–M |
| P6 (done) | Vim (vim9script) client `editors/vim/` and L2 harness, with its own LSP client subset over a `job_start` channel and the `agent-doc/*` methods, in `make editor-conformance` and CI. Its `vim` parity column graduated `bounded_editor_splices_v1` and `controller_reboot_self_heal_v1`. | M |
| P7 (done) | `agent-doc plugin install nvim\|vim\|emacs` (§4.1), the `nvim`, `emacs` and `vim` columns of `release-parity.tsv`, and the user docs (`docs/guide/editor-integration.md`). | S |
| P8 (done for Neovim, Vim and Emacs) | The bridge joins the reliable-sync authority plane (§3.8): liveness membership, the controller-restart fixes it needs, and typed `persistCurrent` receipts. The `nvim`, `vim` and `emacs` columns graduated `operator_text_authority_v1` and `lazily_transport_receipts_v1`; `zed` stays staged. | M |

P3, P5, and P6 depend on P1 and P2. P4 can run in parallel with P5 and P6.
Neovim goes first: its LSP client is built in and supports incremental sync
and UTF-8, headless mode is first-class, and it is the editor the existing
specs already mention (`specs/11-debounce.md`).
