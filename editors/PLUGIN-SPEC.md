# Agent-Doc Editor Plugin Specification

This contract is shared by JetBrains, VS Code, and future editor adapters.
Plugins are thin adapters over the editor API and Lazily. Markdown semantics,
turn state, queue state, recovery decisions, and commit ownership remain in the
Rust binary.

This file specifies the in-process native-replica tier (JetBrains, VS Code).
An editor that cannot host the native library, such as Neovim, Vim, or Emacs,
uses the binary-hosted LSP bridge tier instead; its protocol and conformance
suite are in [`EDITOR-API.md`](EDITOR-API.md).

## 1. Core invariants

- The open editor buffer is the operator-visible current document. Lazily owns
  that live value and its causal history.
- Disk is a projection and commit surface. It is not a fallback live authority
  while an editor replica is attached.
- `state.db` is the exclusive durable authority for intent identity, expected
  generation, delivery phase, leases, captures, and exact-once closeout state.
- The binary rebases a narrow agent intent onto Lazily current. It never sends a
  stale whole-document replacement.
- A background delivery must not open, select, focus, or scroll an editor. If
  the target is not already open, the adapter rejects the intent.
- Operator edits are monotonic. An agent intent may not resurrect text that the
  operator deleted from a newer editor generation.
- Ordinary editor-origin mutations are the host event's bounded causal splices.
  The adapter preserves splice boundaries through the CRDT/tree ingress and
  never manufactures operator input by diffing a later whole-buffer read
  against an adapter shadow. A complete buffer is admitted only as a typed
  bootstrap, checkpoint, or explicit recovery observation.
- A clean cache reload, whole-text replacement, remote projection, or native
  generation handoff advances the non-operator epoch and fences older queued
  splices even when the host reports the reload as an incremental range edit.
- Missing capabilities, an incompatible ABI, an unknown intent, or ambiguous
  structure fails closed without mutating the buffer or disk.
- The target editor build determines package selection. JetBrains publishes
  two disjoint packages under one plugin ID. Builds `242` through `261.*`
  receive the classic `agent-doc-jetbrains-<version>.zip`, and builds `262`
  through `263.*` receive the one modular
  `agent-doc-jetbrains-262-<version>.zip` (`#jbdocdrift`). That ZIP is
  compiled against 262 and plugin-verified against both 262 and 263; it
  replaced the separate exact-262 and exact-263 modular ZIPs, so a 263 IDE
  still holding the retired `agent-doc-jetbrains-263` package is moved onto it
  as the same line. The installer
  proves the build from the versioned IDE data directory; an unprovable or
  unsupported target fails closed with guidance instead of defaulting to the
  classic package. During installed-plugin reconciliation (`agent-doc
  upgrade`), a target whose proven build is outside every published range is
  not a failure (GH #233): its installed plugin is left in place and one
  warning names the build, the supported ranges and the version left
  installed, with no retry or manual-install advice, and the upgrade exits 0.
  Update numbers are compared only within one line. A target holding another
  line is always replaced with its own line's package.
  Within one line an update number is an ordering, not a content identity
  (GH #392): a number below the asset is replaced, an equal number is the same
  generation, and a number ABOVE the asset is kept only when it is the
  generation the running binary pairs with on that line. Any other higher
  number is an unreleased build and is replaced with the release asset; the
  verdict names the replaced build and how to reinstall a local one, and never
  counts it as `unchanged`.
- A new agent-doc release retains each JetBrains package's existing update
  number when its recorded `pluginSourceDigest` still matches the source tree.
  The digest covers runtime/main source sets and artifact-shaping build metadata,
  not `src/test/`: verification sources compiled outside the distributable jars
  cannot manufacture a package generation or an IDE restart (GH #340).
  Updating `pluginReleaseVersion` alone must not manufacture a package upgrade:
  the binary remains paired with the live generation and installed-plugin
  reconciliation is an `Unchanged` no-op (GH #295). A changed digest allocates
  a fresh update number above every compatibility line before packaging. The
  generation gate rejects a bump whose Kotlin delta is only comments,
  formatting, or consistent identifier renames: non-behavioral source churn is
  not sufficient reason to make restart-only hosts reload the package (GH
  #346). Native-boundary guards separately require measured Remote Dev column
  grouping to pass through `client_measured_layout` before the schema-3 Kotlin
  compatibility floor.
- Restart-free dynamic upgrade is a per-line capability. The JetBrains classic
  line ships an attach launcher. The modular line does not, so a live 262 IDE
  gets a file replacement plus an explicit restart-required verdict that
  names the missing entry point, never a misleading "legacy package" or
  upgrader-failure warning. The verdict's stated cause follows the target IDE
  build, not the package. A 263 IDE (exact-263) is also restart-only: a filtered launcher
  probe on split-mode IU 263.7031.23 on 2026-10-19 reached `DynamicPlugins`, which
  computed Agent Doc's removal but rejected the new state because the plugin
  remained included in the module graph; `unloadPlugin` returned false (GH
  #299). Package classification does not repeat that probe during an install,
  so diagnostics cite it as dated evidence rather than a live measurement; a
  different exact-263 build must be qualified separately. The independent
  split-mode blocker remains: a backend attach cannot atomically replace the
  frontend in the JetBrains Client JVM (GH #333). Live-process plugin-jar probes
  match every line's versioned plugin jar
  (`agent-doc-jetbrains-<v>.jar`, `agent.doc-<v>.jar`).
- Exact-263 whole-package upgrades require a restart (GH #339). Under the
  adopted reopen rule, tests for a restart-free implementation swap must prove
  that it preserves the modular graph, plugin descriptor, and all platform
  registrations, that the retired implementation classloader becomes
  unreachable and is collected, and that generation-fenced backend and frontend
  activation receipts name the same verified artifact. Native derivations may
  still hot-reload when the JetBrains source digest is unchanged.
- The proposed route around that boundary does not unload the plugin. A stable
  shell, the same plugin ID with an unchanged module graph, would own every
  IntelliJ registration and load a versioned implementation jar into an
  agent-doc-owned child classloader. Each JVM would publish an
  `agent_doc_activation_receipt/v1` line, and a backend/frontend activation
  fence would admit frontend-dependent work only when the two receipts match.
  This is a design and a test-only spike (`editors/jetbrains/SPEC.md`,
  "Restart-free implementation generations: shell plus child loader (GH #339
  design)"). It ships nothing, and it changes no restart verdict above until
  its R4 step lands.
- A restart-only upgrade must reach the IDE. The JetBrains plugin compares its
  loaded version with the versioned jar in its installed tree and the
  restart-required marker's `staged_version=`, and raises a sticky in-IDE
  restart prompt with an IDE-native **Restart IDE** action once the mismatch is
  stable across two polls. A leftover marker whose restart already happened
  never prompts.

There is no filesystem delivery queue, live-value projection, receipt file,
plugin-owner file, queue journal, or file-signal compatibility transport.

## 2. Registration and transport

An editor replica registers over the project-controller's PID-scoped local
socket with:

```json
{
  "editor_id": "stable-process-member-id",
  "pid": 12345,
  "plugin_version": "0.2.275",
  "document": "/absolute/path/session.md",
  "generation": 42,
  "capabilities": [
    "lazily_current_v1",
    "lazily_transport_receipts_v1",
    "typed_editor_intents_v1"
  ]
}
```

Registration, current-value observation, remote CRDT delivery, and visible
state projections use the reliable-sync Lazily plane. Endpoint discovery is
PID-scoped so a stale listener from another editor process cannot receive a
delivery.

Editor adapters must bridge host events that change visible document membership
into the controller-owned editor-surface source. A document-open event may
advance the per-document Lazily/CRDT value before the host finishes restoring
its split layout; the adapter must still publish the completed visible surface.
This bridge reports observed editor state only. It never plans or executes a
tmux mutation locally.

The native library and plugin must advertise the exact required ABI and intent
capabilities. Version skew is an explicit incompatible state; adapters do not
degrade to files or disk writes.

## 3. Shared intent vocabulary

Rust, JetBrains, and VS Code use the same `EditorIntent` names:

| Intent | Meaning |
|---|---|
| `apply_canonical` | Apply a narrow canonical mutation to Lazily current |
| `reposition` | Move the exchange boundary without changing user text |
| `refresh_content` | Republish the already-open editor value to Lazily |
| `observe_lazily_current` | Legacy compatibility input only; current runtimes observe the Lazily projection and emit no request |
| `apply_structural_op` | Apply node-keyed structural ops (strike, mark_done) to the live buffer through the node-patch machinery, without a whole-buffer canonical replace |
| `persist_current` | Save the exact already-visible revision through the editor's native save lifecycle; reject a hash/length mismatch without replacing the buffer, and report recoverable host-save failures (including Local History `AssertionError`) as a rejected persist while propagating fatal VM/linkage errors |
| `deliver_crdt_remote` | Integrate a remote Lazily change |
| `freeze_for_extract` | Make one live document read-only and detach its CRDT replica so a coordinated cross-document extract can own disk authority |
| `resume_after_extract` | Reload the document the extract changed, restore editability, and re-register its replica |
| `refresh_vcs` | Refresh VCS decoration for the required absolute `file` after a durable commit |
| `prompt_restart` | Put an actionable restart prompt in front of the operator after an on-disk plugin generation replacement (JetBrains) |
| `reload_library` | Reload a compatible native library only when the adapter can prove a safe boundary; otherwise require process restart |

The table lists every `EditorIntent` wire token. A test in
`agent-doc-ipc-protocol` fails when an intent is added without a row here. VS
Code mirrors every token except the JetBrains-only `prompt_restart`.

Every mutating intent carries `intent_id`, `cycle_id`, `expected_generation`,
and expected current-value proof. Unknown fields may be observed for forward
diagnostics, but an unknown intent or missing required proof is rejected.

## 4. Monotonic delivery state machine

The binary owns one durable state machine per intent:

```text
IntentCaptured
  -> CanonicalApplied
  -> ReplicaAccepted
  -> ReplicaVisible
  -> DiskProjected
  -> Committed
```

Transitions are monotonic and idempotent. A retry resumes the same `intent_id`
from its recorded phase. It does not recapture the response or create a second
delivery. `ReplicaAccepted` alone is not visible-write proof, and
`DiskProjected` alone is not commit proof.

The plugin publishes typed receipts containing the intent, editor member,
generation, current-value hash, and causal frontier. The binary advances only
when the receipt matches the expected intent and current lineage.

## 5. Apply algorithm

For `apply_canonical`, the adapter must:

1. Confirm the target markdown document is already open without changing focus.
2. Observe Lazily current plus the editor generation.
3. Wait for the bounded typing-idle condition.
4. Recheck current value and generation immediately before mutation.
5. Ask the shared native document model to apply the node-keyed/component-keyed
   intent against that exact current value.
6. Reject an expected-node or generation mismatch. The controller then rebases
   the same intent on the newer current value.
7. Apply the accepted edit as one native undoable editor command.
8. Publish accepted and visible receipts after the editor exposes the exact
   resulting current value.

The plugin does not parse markdown, merge components, normalize duplicated
scaffolds, or decide which side wins. Those decisions are shared native-model
operations so every editor implements the same semantics.

## 6. Persistence, reconnect, and reload

Persistence is a state projection with one narrowly typed editor effect. The
plugin continuously publishes visible CRDT state. When closeout is blocked only
on disk, the controller may issue `persist_current` with the exact visible hash
and byte length. The adapter rechecks its current buffer, performs the host's
native save without changing that buffer, verifies the matching disk projection,
and publishes `disk_persisted`. A raced editor revision rejects the request and
returns to ordinary CRDT delivery; disk, Git, and retained snapshots never become
replacement authority.

If the host defers that save behind its native file-cache conflict UI, the
canonical response remains retained and the user resolves the conflict in the
editor. The adapter must observe the eventual native-save event and publish
`disk_persisted` only when the live editor, the same replica generation, and disk
are still byte-identical. It must not overwrite the editor from disk, merge the
third-party value, or require another patch, finalize, commit, or session-check
attempt to discover the completed save.

**Native-save admission is protocol compatibility, not version equality**
(GH #236). The controller sends `persist_current` to a registration when its
plugin version is a package this release ships for any IDE line (all three
JetBrains ranged packages, the VS Code package) or is at or
above that editor kind's native-save protocol floor
(`agent_doc_reliable_sync_io::liveness::native_save_protocol_floor`: JetBrains
`0.2.497`, the first build that answers a slow save `deferred` instead of
`rejected`; VS Code `0.2.67`, the first version not shared with builds that
predate `persist_current`). Older compatible installs still receive native saves
during a ranged-package rollout. A plugin below
the floor, or one whose version does not parse, is fenced
(`native_editor_save_request_generation_deferred ...
native_save_protocol_floor=<v> compatibility=<token> fallback=exact_disk`). The
fence never fails the closeout and never advises aligning generations: the
retained write stays pending, logs
`operator_action=update_editor_plugin_if_a_package_supports_this_ide_build`, and
persists through the existing exact-disk proof (`retained_persistence_applied
proof=exact_disk`) once the host's own save lands. The floor only moves when the
binary starts requiring something new on this path; a change to the intent's
meaning must use a new intent name, so a plugin newer than the binary still
speaks the floor's protocol. Preflight likewise treats every release-paired
package version as current, so a 262 IDE on the 262 package is not reported as
"newer than this binary".

On reconnect, the editor republishes its current value and generation. The
controller rebases pending intents from `state.db`; the plugin must not reread
an old delivery or replay a full document. A zero-member state is not proof of
a visible write.

`reload_library` is accepted only by an adapter that can quiesce and join every
old native worker, drain calls, terminate any generation-owned call thread,
close the old library handle, and prove the old mapping is absent before loading
the announced ABI. Such an adapter re-registers capabilities, preserves the
same Lazily replica, and does not change the active document or editor focus.
An adapter that cannot prove that boundary must load no replacement and report
that a process restart is required.
Unknown adapter identities fail closed to restart-required.

Editor adapters must keep lifecycle and refresh work bounded:

- `refresh_vcs` is file-scoped. JetBrains dirties that file only; VS Code asks
  only the containing repository to refresh status. A workspace-wide VFS or
  VCS refresh is forbidden.
- Native reload stops inbound callbacks before disposing the CRDT managers
  they can call. A failed listener quiesce must not rebuild every replica from
  a half-disposed generation.
- The post-reload replica restart report counts each document's replica as it
  stands when the report is taken, not the answer of each bounded attach wait:
  an attach that outlives its wait keeps running and usually lands while later
  documents are still being awaited. After the awaited pass the adapter waits a
  bounded settle interval for registrations still converging. An unattached
  document whose attach is in flight or whose register retry is armed is
  reported `pending`; only one that nothing will retry is `failed`, and only a
  `failed` document makes the restart `incomplete`.
- Native callback threads never wait indefinitely for an editor read permit.
  Capture editor-owned objects on the editor thread without blocking the
  caller, then continue native, socket, and CRDT work on a pooled executor.
- Layout observation uses one project/process-scoped listener filtered to the
  active editor split tree; it does not recursively install a listener on every
  Swing container.
- Endpoint discovery is demand-driven by the project root and open Markdown
  files. Dormant nested `.agent-doc` roots do not each receive a listener at
  project startup.

## 7. User actions and routing

Submit, claim, compact, and sync actions invoke the resolved `agent-doc` binary
and route through the controller. Rapid duplicate actions are coalesced by
document/cycle identity. A busy harness pane is never injected into until the
harness-specific idle-prompt proof is present; modal UI and online artifacts
are busy states.

Plugins report layout and document membership without changing layout. Hidden
or stashed panes remain registered, while background document delivery remains
focus-neutral.

`About Agent Doc` is read-only: it queries the resolved binary with
`agent-doc version --json` and reads the already-loaded native generation's
`agent_doc_build_info_json()`, then warns when the plugin version, the binary's
expected plugin version, and the binary/library build ids disagree. It never
loads or reloads the native library (`editors/SPEC.md` section 6b).

## 8. Error handling

- Log every rejection with intent id, document, expected/current generation,
  editor member, and reason.
- Keep failures visible in the editor; never silently accept them.
- Never treat timeout, socket disappearance, file save, or process exit as an
  inferred visible-state projection.
- Recovery retries are bounded and resume the durable state-machine phase.
- Structural ambiguity and two-sided concurrent edits are rebase inputs, not a
  reason to elect disk or replace the buffer.

## 9. Required tests

Each adapter must cover:

1. Current-generation apply and exact accepted/visible receipts.
2. Typing between observation and apply rejects with no mutation.
3. Operator deletion followed by retry does not resurrect deleted queue text.
4. Reconnect resumes one intent exactly once.
5. Duplicate/out-of-order receipts cannot regress state.
6. No attached-editor path reads disk as current authority.
7. Background delivery never opens, focuses, selects, or scrolls a document.
8. Missing ABI/capability fails closed without fallback.
9. Save projects the existing buffer and does not replace it.
10. Crash points at every state-machine transition converge under simulation.
11. Refresh, reload, layout, and endpoint discovery stay within the bounded
    scope above and never block the editor event thread on native work.

## 10. Preview acceptance artifact provenance

A preview-only editor package used for a live acceptance gate must be bound to
one source commit by a tracked manifest before the gate starts. The manifest
records the release and asset identities, exact byte length and SHA-256, plugin
id/version/build range, and required modular contents.

Every independently downloaded copy used by a distributed editor deployment
must pass one verifier invocation. The verifier checks the current PR head and
release target, rejects release-asset replacement, hashes every local copy, and
reads plugin metadata from the archive. A checksum-only comparison is
insufficient: a wrong plugin generation or compatibility range must fail even
when a test fixture records its digest. Any changed source head or artifact
requires a new manifest and a new acceptance record.

## 11. Distribution

An adapter that ships more than one artifact under one plugin identity must:

1. Give every artifact a distinct update version and a declared, closed
   compatibility range; the ranges must not overlap, so every host build
   selects at most one artifact and a build matching two is a release defect.
2. Validate identity, versions, and ranges from the built artifacts themselves
   before publishing any channel entry, and publish all entries or none.
3. Keep host-side pieces of a multi-process artifact (for example a JetBrains
   Remote Dev backend and its Client/Gateway) on the same artifact and
   generation; a one-sided or mismatched install fails closed with no fallback
   to a different artifact's code path.

The JetBrains classic (`242` through `261.*`) and modular (`262` through
`263.*`) updates and their per-range custom-repository listings are specified in
[`docs/reference/jetbrains-distribution.md`](../docs/reference/jetbrains-distribution.md).
