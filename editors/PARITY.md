# Editor parity

## Capability matrix

The wire capabilities each editor adapter advertises, generated from
`plugin-parity.tsv` by `python3 scripts/check_editor_parity.py --write`.
`make check` (`editor-parity-docs`, also run by `editor-parity` and the CI lint
job) fails when this table or the README summary differs from the TSV, so edit
the TSV, never the table. A new TSV row also needs its plain-language title and
summary in the script's `FEATURE_TEXT`. `Core` is `required` when the JetBrains
and VS Code plugins must advertise the capability (the supported-peer
contract), and `optional` otherwise. [Cell states](#cell-states-and-known-differences) are defined below. Editor
UI that is not a wire capability (actions, outline, Queue View) is under
[Editor UI outside the matrix](#editor-ui-outside-the-matrix), and
host-level facts (upgrades, generation proof, layout routing) are in
`SPEC.md` § 13. Install, setup and limits for each editor are in its own
README: [JetBrains](jetbrains/README.md), [VS Code](vscode/README.md),
[Zed](zed/README.md), [Neovim](nvim/README.md), [Emacs](emacs/README.md),
[Vim](vim/README.md).

<!-- BEGIN editor-parity-detail (generated from editors/plugin-parity.tsv by `python3 scripts/check_editor_parity.py --write`; do not edit) -->
| Capability | Core | JetBrains | VS Code | Zed | Neovim | Emacs | Vim | What it means |
|---|---|---|---|---|---|---|---|---|
| Operator text authority (`operator_text_authority_v1`) | required | supported | supported | staged | supported | supported | supported | The editor reports the complete text it shows, and which edits the operator made, so agent writes never overwrite operator typing. |
| Delivery receipts (`lazily_transport_receipts_v1`) | required | supported | supported | staged | supported | supported | supported | The editor confirms each agent write it receives, so agent-doc can prove the write became visible. |
| Incremental edits (`bounded_editor_splices_v1`) | optional | supported | supported | supported | supported | supported | supported | Local edits travel as small bounded changes, not whole-document snapshots. |
| Typed editor intents (`typed_editor_intents_v1`) | optional | staged | staged | staged | staged | staged | staged | The editor accepts the shared typed intent vocabulary with the core's fail-closed and receipt behavior. |
| Lossless cell tree (`lossless_tree_crdt_v1`) | optional | supported | staged | staged | staged | staged | staged | The editor and the core exchange the document's lossless semantic cell tree. |
| Self-repair on reconnect (`peer_replica_pull_v1`) | optional | supported | supported | staged | supported | staged | staged | On startup and reconnect the editor asks which of its replicas are missing and rebuilds them, without a controller push. |
| Native hot reload (`native_hot_reload_generation_v1`) | optional | conditional | conditional | not applicable | not applicable | not applicable | not applicable | A new agent-doc native library loads in place after an upgrade, without restarting the editor. |
| Cross-editor test harness (`cross_editor_native_harness_v1`) | optional | supported | supported | staged | not applicable | not applicable | not applicable | The adapter's production sync path runs in the headless cross-editor conformance harness. |
| Controller restart recovery (`controller_reboot_self_heal_v1`) | required | supported | supported | supported | supported | supported | supported | The editor recovers by itself when the controller is gone, for example after a reboot. |
| IDE-hosted tmux (`ide_hosted_tmux_v1`) | required | conditional | supported | staged | not applicable | staged | not applicable | The editor shows the project's tmux session in its own terminal. |

Capabilities advertised (supported or conditional) of 10: JetBrains 9, VS Code 8, Zed 2, Neovim 5, Emacs 4, Vim 4.
<!-- END editor-parity-detail -->

## Release audit

`plugin-parity.tsv` owns capability coverage; `release-parity.tsv` records the
editor impact of each release. Every new Cargo version must have exactly one
release audit row before `make check` passes. Update the row after reviewing
shared-core changes and any editor-specific adapter changes; a row is a scope
record, not a substitute for tests.

`release-parity.tsv` has a column per editor: `jetbrains`, `vscode`, `zed`,
`nvim`, `emacs` and `vim`. Releases before the bridge-tier clients shipped say
`Not shipped.` in the last three. The binary carries the Neovim, Emacs and Vim
clients (`agent-doc plugin install nvim|vim|emacs`, `EDITOR-API.md` §4.1), so
from the first release that includes them (any version after 0.35.608), each of
those cells records what the release changed in that client (`editors/<kind>/`)
or in the bridge it talks to, or says the client is unchanged.
`scripts/check_editor_parity.py` refuses a later row that still says
`Not shipped.` for one of them.

`make check` includes `editor-parity`: JetBrains and VS Code unit suites, the
real native-peer/controller harness, required capability declarations, and the
current release audit. CI installs the matching Java/Node build prerequisites
and runs the same target. A failed peer or missing release row blocks the gate.

The current supported-peer contract covers operator-text authority, transport
receipts, controller reboot recovery, and IDE-hosted tmux (host-dependent in
JetBrains). Shared core changes in 0.35.340–0.35.344 apply to both peers. The
0.35.342 JetBrains precheck supplements the shared controller's stale-base
refusal; the controller protects both adapters. In 0.35.345 JetBrains needed a
stdout-only bootstrap fix; VS Code discovers the native library directly.

## Cell states and known differences

A cell is `supported`, `conditional`, `staged` (not yet, and never
advertised early) or `not_applicable`: a decision that the capability does not
fit how the editor is hosted, which never advertises it and never satisfies a
required capability (`scripts/check_editor_parity.py`). IDE-hosted tmux is
`not_applicable` for Neovim and Vim, which usually run inside tmux, where an
editor-terminal tmux client would nest tmux; Neovim's opt-in
`:AgentDocTerminal` attaches the session only outside tmux (`EDITOR-API.md`
§3.5). It stays `staged` for Emacs, whose GUI is not a terminal.

Known differences remain visible: lossless-tree capability is supported only in
JetBrains; typed editor intents are staged in both; native hot reload is
conditional on the host. Zed remains staged for the native-peer contract and is
not counted as proven parity. Changing these declarations requires adapter and
conformance coverage, not simply changing a status cell.

## Editor UI outside the matrix

Editor actions are not wire capabilities and have no `plugin-parity.tsv` row: that
table is the native capability vocabulary each adapter advertises at registration.
Action parity is the shared action contract in `SPEC.md`, enforced per plugin by
the popup/menu tests. `About Agent Doc` (`SPEC.md` section 6b) and the Dashboard
action (`gvqv`, `SPEC.md` § 6c) ship in JetBrains and VS Code. Zed is staged for
both because its extension is a Markdown language server with no command or menu
surface; it reports its version through LSP `serverInfo`.

The component outline (folding, gutter markers, structure view; `SPEC.md` § 12,
GH #19) is likewise editor UI with no capability row: it ships in JetBrains and is
staged in VS Code and Zed.

The Queue View panel (`#queueviewpane`, `SPEC.md`) is likewise editor UI with no
capability row: it ships in JetBrains (tool window) and VS Code (webview panel)
from the one native export `agent_doc_queue_view_json`. Zed is staged: its
extension API has no panel surface, so its documented equivalent is a terminal
task that runs `agent-doc queue view --watch`. Neovim renders the same
projection through the bridge in a scratch split. The lens is remembered per
project, and the split follows unsaved edits while it is open.
[Neovim live acceptance](SPEC.md#neovim-live-acceptance) records the editor
checks for this surface.

Neovim Document Explorer remains staged. The shared derivation renders rows
provided by the host. The VS Code host currently owns the trusted-workspace
search, related-source lookup, and session handoff.

Neovim's client UI is likewise outside the matrix, checked by its L2 harness
(`EDITOR-API.md` §5.2): Claim Artifact Session (`:AgentDocClaimArtifact`,
`claim_artifact_invokes_cli`), the action menu (`:AgentDocActions`, one
`vim.ui.select` picker, `action_menu_invokes_actions`), and the queue tree
gutter and folding (`#queuetreegutter`), which it shows by default in a session
buffer from the bridge's inlay hints and folding ranges
(`queue_tree_glyphs_and_folds`). Emacs and Vim have none of the three yet.

## What the matrix proves

Headless native tests prove transport/FFI behavior. IDE UI, VFS wiring, and
platform-specific terminal behavior still need their documented host smokes.

Where agent-doc code runs on each side of a host's UI/workspace split, and how
upgrades, generation proof and measured-layout routing compare across
JetBrains, VS Code (local and Coder/remote) and Zed (local and remote), is
recorded in `SPEC.md` § 13.

The parity rows above are capability declarations checked against adapter
source, not behavioural conformance. The editor-neutral bridge protocol for new
editors (Neovim, Vim, Emacs), and the black-box conformance suite that gates
their columns (the `nvim` column since phase P3, the `emacs` column since P5,
the `vim` column since P6), are specified in `EDITOR-API.md` with the
manifests `editor-protocol.tsv` and `conformance-scenarios.tsv`. A bridge
kind joins the reliable-sync authority plane once its column advertises
`operator_text_authority_v1` (`EDITOR-API.md` §3.8); the `nvim`, `vim` and
`emacs` columns graduated that cell and `lazily_transport_receipts_v1` in P8.
