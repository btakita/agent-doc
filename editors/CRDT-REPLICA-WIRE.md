# Controller `crdt_replica` wire reference

Status: reference for the wire every editor replica speaks to the project
controller today. It closes gap 2 of [`EDITOR-API.md`](EDITOR-API.md) §1.
The authority is the code: `ControllerCrdtReplicaPayload` and
`controller_crdt_replica_data` in
`agent-doc-controller-io/src/project_controller/rpc.rs`. The test
`crdt_replica_wire_reference_names_every_method_and_field` in that file fails
when a method or payload field is added there and not described here.

Who speaks it:

- Tier A plugins, through the cdylib (`agent_doc_replica_*`): JetBrains
  (`CrdtReplicaManager.kt`) and VS Code (`crdtReplica.ts`).
- The Tier B bridge, `agent-doc editor-lsp` / `agent-doc zed-lsp`
  (`agent-doc-zed-lsp-io`). A bridge client never speaks this wire itself; it
  speaks LSP to the bridge.

## 1. Transport and envelope

- Socket: `<project root>/.agent-doc/controller.sock`, an `interprocess`
  local socket (a Unix socket; a named pipe on Windows). One request per
  connection. The request is one JSON line, and so is the answer.
- Request (`ControllerRequest`):

  ```json
  {"command":"crdt_replica","file":"/abs/path/session.md",
   "diagnostic_payload":"{\"method\":\"replica_pull\",\"identity\":\"nvim-lsp:4242:3f9c\",\"source\":\"nvim_lsp\"}"}
  ```

  `diagnostic_payload` is a **string** that holds the JSON payload of §2. It
  is not a nested object. Every other `ControllerRequest` field
  (`session_id`, `pane_id`, `window_id`, `generation`, `state`, `caller`,
  `reason`, `supervisor_pid`, `supervisor_socket`, `command_kind`,
  `sequence`) is `null` or absent for this command. The Rust client also
  stamps its `binary_version` and binary identity as extra keys, which an
  older controller ignores.
- Answer (`ControllerEnvelope`): `{"ok":true,"data":{…}}` on success, or
  `{"ok":false,"error":"<message>"}`. A refusal is a success with
  `{"refused":true,"reason":"<reason>"}` in `data` (§4).
- A controller in handoff (`handoff_state` other than `Stable`) answers
  every method except `replica_deregister` with an error that says to retry
  against the promoted generation. Clients reconnect and retry.
- `file` is canonicalized by the controller. Internal paths
  (`.agent-doc/…`) and installed harness skill copies are refused before any
  authority is consulted.

## 2. Payload fields

All fields are optional unless the method requires them. Binary values are
standard base64 with padding.

| Field | Type | Methods | Meaning |
|---|---|---|---|
| `method` | string | all | One of the §3 method names. Required. |
| `identity` | string | all | The replica's identity, `<prefix>:<pid>:<hash>`, optionally followed by `:refresh-<generation>` (for example `zed-lsp:4242:3f9c:refresh-1798280180000`, `intellij:…`). It is stable for one registration. A client that registers again names a higher generation, and the controller retires the earlier one. Required and non-empty. The PID in it is a fallback for `editor_pid`. |
| `source` | string | all | Who is asking: `jetbrains_plugin` (the default when absent), `vscode_plugin`, or a bridge's `<kind>_lsp` (`zed_lsp`, `nvim_lsp`, `vim_lsp`, `emacs_lsp`). Used for logs and routing defaults. |
| `editor_pid` | integer | register, deregister | Process id of the editor (or the bridge process). It ties the registration to a live editor and lets the controller drop it when that process exits. |
| `state_vector_b64` | base64 | register | The replica's retained CRDT state vector, when it re-registers with state it already holds. The controller answers with a delta bootstrap when the frontier is safe. |
| `history_lineage` | string | register | `#deliverylineagestamp`: the `history_lineage` the previous registration returned. A retained replica from another CRDT history then gets a full bootstrap. |
| `expected_canonical_hash` | string | register | Register only if the controller's canonical text still has this content hash. |
| `provisional_replacement` | bool | register | Stage the registration as a replacement that `replica_promote` commits. |
| `expected_canonical_state_vector_b64` | base64 | promote | Required for `replica_promote`: the canonical frontier the replacement was built against. |
| `update_b64` | base64 | update | Required for `replica_update`: a CRDT update encoding the editor's local operations since its last update. |
| `content_hash` | string | projection, persist receipt | Required for `replica_projection`: `agent_doc_hash::content_hash` of the complete text the editor shows. Required for `replica_persist_receipt`: the hash of the revision it answers. |
| `disk_persisted` | bool | projection | The projected revision has also finished the editor's native save, so it is the editor-observed disk text. |
| `awareness_b64` | base64 | awareness | Required for `replica_awareness`: the JSON `AwarenessState` (caret, selection, typing) as base64. |
| `editor_kind` | string | register | Editor kind a sidecar declares (`zed`, `nvim`, `vim`, `emacs`). Native plugins publish theirs on the liveness plane instead. |
| `editor_version` | string | register | The editor package generation: the Zed extension version, or a bridge client's `clientInfo.version`. |
| `editor_binary_version` | string | register | The agent-doc binary serving the sidecar. |
| `capabilities` | string array | register | Shared capability tokens (`editor_contract.rs`) the sidecar advertises. |
| `layout_authority` | string | register | How the editor may route: `document_only` for a host with no layout, `frontend_measured`, or `editor` (the default). |
| `persist_current` | bool | register | A bridge whose client saves on request (`agent-doc/persistCurrent`, `EDITOR-API.md` §3.4). The controller stages each native save it cannot deliver to a PID-scoped endpoint for this replica, and the replica's next delta pull carries it. |
| `content_len` | number | persist receipt | Bytes of the revision the receipt answers. |
| `persist_outcome` | string | persist receipt | The client's answer to `agent-doc/persistCurrent`: `saved`, `rejected` or `deferred` (`EDITOR-API.md` §3.8). |

## 3. Methods

### `replica_register`

Joins (or rejoins) the document's CRDT relay. A detached document attaches
an editor authority here; every other method needs an attached one.

Answer `data`:

| Field | Meaning |
|---|---|
| `client_id` | The CRDT client id this replica must use for its own operations. |
| `bootstrap_b64` | The update to apply to an empty replica (or to the retained one, for a delta). |
| `bootstrap_kind` | `full` or `delta`. |
| `canonical_state_vector_b64` | The controller's canonical frontier after the bootstrap. |
| `canonical_content_hash` | Content hash of the canonical text the bootstrap produces. |
| `canonical_projection_retained`, `retained_replica_reseed_pending`, `canonical_covers_retained_frontier` | Retained-write recovery facts; a bridge ignores them. |
| `binary_attributed_ancestor_hashes` | `#attachauthorattribution`: canonical generations that only agent-doc's own recorded writes lead from. |
| `lineage` | The canonical lineage record. |
| `history_lineage` | `#deliverylineagestamp`: the CRDT history this bootstrap belongs to. The replica refuses any later delivery stamped with another one. |
| `editor_generation` | Present when the registration named `editor_kind`: the controller's report of `editor_kind`, `running` (`editor_version`), `expected`, `status` (`current`, `stale`, `unpaired`, or `informational`), `binary_version`, `binary_status`, `capabilities`, the applied `layout_authority`, and the `declared_layout_authority`. |

The registration bootstraps from the controller's canonical state. An editor
whose buffer differs projects the canonical text **downstream** into its
buffer. It never publishes its buffer upstream as a baseline.

### `replica_promote`

Commits a `provisional_replacement` registration once its frontier still
matches `expected_canonical_state_vector_b64`. Answer:
`{"promoted":true,"lineage":…}`.

### `replica_deregister`

Leaves the relay. Answer: `{"removed":bool}`. It is the only method allowed
while the controller is not authoritative.

### `replica_update`

Publishes local operations (`update_b64`). Answer:
`{"origin":<client id>,"canonical_len":<code points>,"targets":[{"client_id":…,"update_b64":…}]}`.
`targets` names the peers the update fans out to.

A replica may publish before it learns that the controller rebuilt the
canonical from text (a history compaction, Compact Exchange, or a disk
correction). The controller restates such an update in the current history
(`#q-2ee6b28990cc`), so the edit lands once and the answer is the usual
one. When the edit overlaps text the rebuild changed, nothing is applied and
the answer is a `detached_authority` refusal: re-register from the visible
buffer.

A request that times out is not cancelled. Send the edits again, from the
state vector before the oldest one that no answer acknowledged; the
controller ignores operations it already holds. An update of an `editor-lsp`
bridge replica that the relay does not hold, or whose updates it fences, is
refused with `detached_authority` and not applied (`#q-a1916b38ef89`).

### `replica_pull`

Takes the deliveries queued for this replica. Two answer shapes, told apart
by `kind`:

- `{"kind":"delta","client_id":…,"updates":[…],"current_generation":…,"last_ack_generation":…,"pending_updates":…,"history_lineage":…}`.
  Each update is
  `{"patch_id":…,"origin":<client id>,"target":…,"generation":…,"expected_content_hash":…,"update_b64":…,"history_lineage":…}`.
  The replica skips updates whose `origin` is its own `client_id`. It refuses
  the whole pull, before decoding anything, when an update's (or the pull's)
  `history_lineage` differs from its registration's, and re-registers. An
  update that decodes against another CRDT history (FFI `-4`) marks the
  replica divergent; it re-registers from the visible buffer at most once per
  30 s (`#divergentapplyreregister`).
  A delta pull of a `persist_current` registration may also carry
  `"persist_current":{"content_hash":…,"content_len":<bytes>}`: a native save
  of that exact revision staged by the controller. The bridge asks its client
  to save only while its buffer shows exactly that revision; the exact disk
  bytes are the proof, so the bridge sends no receipt.
- `{"kind":"replace","replace":"<canonical text>","history_lineage":…}`: the
  controller asks for a re-bootstrap. The replica re-registers, which
  projects the canonical text into the buffer.

A pull with no attached member answers the `missing_replica` refusal, which
means the identity belongs to an earlier controller generation, or that
another registration of the same editor retired it. A registration the client
gave up on can run after the one that replaced it, and retires that one. The
replica re-registers before pulling again.

### `replica_projection`

States the complete text the editor shows, by `content_hash`, and
optionally `disk_persisted`. This is state ingress, not a receipt: the
controller derives cumulative delivery and retained-write settlement from the
hash. Answer: `{"projected":bool}`. A bridge publishes one after every local
update, after a delivery its buffer already shows, and with
`disk_persisted: true` only when the buffer, the replica, and the disk bytes
are exact.

### `replica_awareness`

Publishes presence (`awareness_b64`). Answer:
`{"presence":[{"client_id":…,"awareness_b64":…}]}` for every peer.

### `replica_persist_receipt`

A bridge on the liveness plane (`EDITOR-API.md` §3.8) reports its client's
answer to a staged save: `content_hash` and `content_len` name the revision,
and `persist_outcome` is `saved`, `rejected` or `deferred`. The controller
records it for that member and revision, and the next native-save attempt
reads it. Answer: `{"recorded":true}`, or `{"recorded":false}` from an
identity that does not save on request. The exact disk still proves a save.

## 4. Refusals

`{"refused":true,"reason":…}` with one of:

| Reason | Meaning | Client action |
|---|---|---|
| `not_agent_doc_document` | The file has no agent-doc frontmatter and no `[documents]` opt-in. | Stop registering it (terminal). |
| `detached_authority` | No editor authority is attached, so only a register may start one. | Register. |
| `missing_replica` | The identity is unknown to this controller generation, or a later-running registration retired it. | Re-register. |
| `duplicate_session_identity` | The file is a copy of another session document (same `agent_doc_session`). | Stop (terminal). |
| `internal_agent_doc_path` | The path is under `.agent-doc/`. | Stop (terminal). |
| `harness_skill_install_path` | The path is an installed skill or runbook copy. | Stop (terminal). |
