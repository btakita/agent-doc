# Race Condition Analysis

Concurrency hazards in agent-doc and tmux-router, with mitigations.

## Protected (Resolved)

### Registry read-modify-write

**Location:** `tmux-router/src/registry.rs`

`sessions.json` is shared state between concurrent `agent-doc` processes (claim, route, sync, resync). Without protection, two processes could read the same registry, each make a change, and one would clobber the other.

**Mitigation:** `RegistryLock` (flock-based advisory lock via `fs2`). All mutating operations acquire the lock: `register_full()`, `prune()`, `update_window_for_entry()`, `with_registry()`, `with_registry_val()`. Every acquisition waits at most a bound (`#tmuxrouterboundedlock`: 30 s, `AGENT_DOC_REGISTRY_LOCK_WAIT_MS` overrides, installed as tmux-router's process-wide policy at startup) by polling a non-blocking lock on the guard's own file, and gives up with `RegistryLockWaitExceeded` naming the lock file, purpose and holder.

**Since:** v0.2.1 / v0.9.5

### Snapshot read-modify-write

**Location:** `agent-doc/src/snapshot.rs`

The snapshot file tracks the last-submitted document state for diff computation. Concurrent submits (e.g., `agent-doc run` + `agent-doc watch`) could read the same snapshot, both compute diffs, and one would overwrite the other's updated snapshot.

**Mitigation:** `SnapshotLock` (flock-based, same pattern as `RegistryLock`). `load()`, `save()`, and `delete()` all acquire the lock. `with_snapshot()` provides a transactional read-modify-write helper.

**Since:** v0.9.5

### load()/save() API footgun

**Location:** `agent-doc/src/sessions.rs`

The raw `load()` and `save()` functions do not acquire locks internally. Callers must remember to hold `RegistryLock`. If exposed publicly, new code could easily introduce unprotected mutations.

**Mitigation:** Changed visibility to `pub(crate)`. External callers must use `tmux_router::with_registry()` which enforces locking.

**Since:** v0.9.5

### Nested lock deadlock (flock non-reentrancy)

**Location:** `tmux-router/src/registry.rs`

`flock` is not reentrant on the same thread on Linux. If `prune()` is called from within a context that already holds `RegistryLock`, it would deadlock.

**Mitigation:** Thread-local `REGISTRY_LOCK_HELD` flag. `RegistryLock::acquire()` checks the flag and returns an error if already held. `acquire_or_skip()` returns `None` with a warning instead. `prune()` uses `acquire_or_skip()` so it becomes a no-op when called from within a locked context.

**Since:** v0.9.6

### Lazy parallelization (skill-level)

**Location:** `.claude/skills/agent-doc/SKILL.md`, `agent-doc/src/submit.rs`

When the user submits multiple documents (`/agent-doc A`, `/agent-doc B`), the skill must decide whether to process them sequentially or in parallel. Claude Code processes messages sequentially in the main context — Document B blocks until A completes.

**Execution model:**
- **Single document (default):** Process directly in the main agent context. No subagent, no token overhead.
- **Parallel documents:** Use `Agent(run_in_background: true)` for the 2nd+ document. Each background subagent processes its document cycle independently.
- **Same document re-submit:** Filesystem locks serialize access. The second invocation blocks until the first completes.

**Safety guarantees (tested):**
1. Different files: Independent flock + atomic rename — no shared lock contention, no interference (`parallel_different_files_no_interference`)
2. Same file: flock serializes the read-modify-write cycle — both writes land in order (`same_file_serialized_by_flock`)
3. No partial reads: flock prevents a reader from seeing a half-written document (`flock_prevents_partial_read_during_write`)

**Since:** v0.9.6

### Queue consume read-parse-write

**Location:** `agent-doc/src/write.rs`

`consume_queue_prompt()` reads the document, parses the queue component, removes the first prompt, and writes back. Without protection, a concurrent edit between read and write could invalidate parsed byte offsets, causing prompt duplication or silent loss.

**Mitigation:** `acquire_doc_lock()` (flock-based advisory lock) held for the entire read-parse-write cycle.

**Since:** v0.33.17

### Detached document compare-then-rename (`#q-a1916b38ef89`)

**Location:** `agent-doc-document-realtime-io`, `agent-doc-preflight-io`, `agent-doc-element-backlog-io`

With no editor attached, a foreground `backlog done` and background queue maintenance both read the document, derive a change, compare the document with what they read, and rename a new file over it.

**Mitigation:** `agent_doc_fs::lock_document_replacement()` holds a `flock` across the comparison and the rename, so exactly one writer wins. The loser gets a typed `LostWriteRace` and has written nothing. `backlog done` and the other standalone `backlog`, `icebox` and `review` commands then derive their change again from the new document, at most 8 times. A command that would discard text it had not read fails instead (`#q-0a15e6278919`). The project-wide `agent-doc resolve-gate` scan does the same for each document and names the ones it could not write (`#q-7c5335b746df`). `agent-doc migrate` compares too, but stops with an error instead of deriving again. `agent-doc convert`, `exchange`, `mode --set` and `patch` derive again too; `exchange remove` and `patch` fail instead of discarding text they had not read (`#q-05743df60840`). `agent-doc notify`, `history --restore` and `boundary` only add text or move their own marker, so they derive again too. Notifiers of one document also take turns from the read to the commit (`agent_doc_fs::lock_document_notify`), so that one does not checkpoint a baseline without the message of another. `agent-doc dogfood set` derives again too, and fails when the policy itself changed. `agent-doc start` derives again when it records a session UUID, and adopts one that another start recorded first. The initialization that `claim`, `preflight` and a start run on a document with `agent_doc_format` but no session UUID does the same, and sends the UUID through an attached editor instead of writing the file underneath it (`#q-6d8e84ff9cf4`). Two runs of one auto-DAG schedule compare the schedule file the same way. The repair of malformed frontmatter that runs before a start or `agent-doc run` compares and derives again too, writes nothing when the new text no longer needs it, and logs `frontmatter_repair_failed` when it could not write (`#q-bac3b852093b`). `agent-doc orchestrate` derives again when it adds the prompt of its next task, adds it once, and stops before it starts a worker when it could not add it (`#q-bac3b852093b`). `agent-doc claim` puts the session UUID, default format and default components a document lacks, or the scaffold of an empty file, into one such write. A claim that loses every time stops with an error before it binds a pane, writes a baseline or drops a member's session record. `agent-doc extract` and `agent-doc transfer` compare both documents; see "Moving text between two documents" below. The lock is not held while a change is derived.

`sync` has three document writes, and each does the same (`#q-6d8e84ff9cf4`, `agent-doc-sync-io/src/compared_write.rs`):

| Write | When | When another writer was first |
|---|---|---|
| Scaffold | an `.md` document in the layout is empty | A document that has content gets no scaffold, nor does one whose editor reported typing that has not arrived yet. A scaffold that is already there is adopted, with its session UUID. |
| Session UUID | the document has `agent_doc_format` but no `agent_doc_session` | A UUID that is already there is adopted. Text typed below the frontmatter in an attached editor is merged. |
| Frontmatter warning in `agent:status` | the frontmatter cannot be parsed, or can be again; not in a safe-passive sync | The warning is placed again in the new text. Clearing it leaves a status that another writer set. |

The frontmatter warning is also the one `sync` write that updates an existing baseline. It adds only the status to the stored baseline (`#q-2c721e1fdfe0`, `add_status_to_baseline()` in `agent-doc-sync-io/src/lib.rs`), so an unanswered prompt, whether typed before or during the sync, stays a diff. The ledger records the result only over the baseline it was derived from, and the status is added again, at most 8 times, when another command records one first. A document without a baseline gets none from this write.

The other writers are the open editor, queue maintenance, `claim`, `start` and a sync of another project. Two syncs of one project take turns on the sync lock. `sync` reads the document again after a write and uses the UUID it finds there for the pane. When a scaffold or UUID cannot be written, `sync` logs a warning, leaves that document without a pane, and lays out the others. A document that needs no write is not read again.

**Remaining exposure:** `--force-disk` writes skip the comparison on purpose, except the repairs of a commit (next section), and tracked-work ones also skip the lock; external done archives are replaced without a comparison; a commit saves its baseline without comparing it with one that a second commit of the same document saved meanwhile; text that reaches an attached editor after the comparison and before the relay takes the write is merged, and that merge can drop it, such as text typed into an empty document while `sync` delivers its scaffold; and programs other than agent-doc do not take the lock.

### Repairs a commit makes in the document (`#q-e6af1a5b0ab5`)

**Location:** `agent-doc-commit-io/src/lib.rs`, `agent-doc-git-io/src/worktree_repair.rs`

`agent-doc commit` also repairs the document: it removes duplicate answers and prompts before staging, moves the exchange boundary, and clears transient drift from HEAD after the commit. Each repair read the document, then wrote its result over any change made in between. A prompt typed meanwhile was lost, on a closed document and, for the boundary, also under a live editor.

**Mitigation:** Every repair is written only over the text it was derived from (`commit_compared_write`). What a lost comparison means depends on the repair:

| Repair | When | After a lost comparison |
|---|---|---|
| Duplicate answers and prompts | before staging | derived again, at most 8 times, then skipped |
| Exchange boundary | before staging | derived again, at most 8 times, then skipped |
| Stale answer collapse, transient drift from HEAD | before staging, after the commit, or when HEAD is already current | judged again against the current HEAD, at most 8 times, then skipped |
| Previous turn's recap | before staging | derived again, at most 8 times, then the commit stops before it stages |
| Duplicate or orphaned queue response projections | before their own commit | left to the next run, because that commit records the whole document |
| Guard markers, pipeline frontmatter | after the commit | skipped with a warning or an op-log line |

- A skipped repair is logged as `commit_worktree_repair_skipped` and does not fail the commit. Only the baseline is staged, so HEAD does not depend on the document repair.
- A baseline that describes a repaired document is saved only after the repair landed. Text that arrived meanwhile is in neither HEAD nor the baseline, so it is still a diff to answer.
- A queue response-projection commit that landed is no longer reported as failed because the document changed afterwards.
- `commit --force-disk` compares its repairs with the file too. The flag authorizes writing past an editor, not dropping newer text.
- With a live editor, the text is compared just before the write. Typing during the write itself is merged by the editor authority.
- No lock is held while a repair is derived or while git runs.

### Older baseline over a newer one (`#q-e6af1a5b0ab5`)

**Location:** `src/compared_rewrite.rs`, `agent-doc-snapshot-io`

`convert`, `exchange`, `history --restore` and `patch` checkpointed the baseline they had derived from the text they first read. When a response cycle or another command checkpointed while they ran, that newer baseline was replaced:

- Its text, such as an answer the agent had just written, was new again in the next diff.
- A prompt that was in the document and that the newer baseline had left out was folded in, and never answered.

`notify` kept a newer baseline, but read it and then wrote without comparing, so a checkpoint between the two was lost. If the newer baseline already held the notification, it was added twice.

**Mitigation:** `compared_rewrite::Landed::checkpoint()` is the one checkpoint of these commands. It adds the change to the newest baseline, or leaves that baseline alone when the change is already in it, was taken out of the document again, or cannot be added. `agent_doc_snapshot_io::advance_document_baseline()` records the result only over the baseline it was derived from; the ledger reducer makes that comparison in append order, so no lock is needed. After a lost comparison the decision is made again, at most 8 times.

**Remaining exposure:** other callers of `checkpoint_document_baseline()`, such as response closeout, still record their baseline without comparing. A checkpoint of theirs that lands after one of these commands can leave its change out; the change is then a diff again. Whether a baseline already holds a change is decided by counting the changed lines. When no other command checkpoints, the baseline is still derived from the text the command first read, so a prompt that was already unanswered at that moment is folded in.

### Quote typed while a commit runs (`#q-e6af1a5b0ab5`)

**Location:** `agent-doc-document/src/write_normalization.rs`, `agent-doc-git-io/src/transient_cleanup.rs`

After `agent-doc commit` moved `HEAD`, its cleanup put the committed exchange back when the document only had extra `>` lines. That repaired a stale queue prompt from an old editor buffer. It also deleted a quote the operator typed during the commit, and the message of another `agent-doc notify`.

**Mitigation:** The cleanup removes a quote only when it is a queue prompt block that an earlier commit had at the same place. It keeps everything it cannot prove stale, so a stale block can stay visible. The rules are in [closeout commands](../../specs/07-closeout-commands.md).

**Remaining exposure:** An old queue prompt block that the operator pastes back at its old place during a commit is removed.

### Moving text between two documents (`#q-c7b00371a243`)

**Location:** `src/extract.rs`

`agent-doc extract` and `agent-doc transfer` cut the source before they wrote the target, and compared neither. A target write that failed lost the text, and a change made to either document in between was overwritten.

**Mitigation:** Two documents cannot change atomically together, so the order guarantees that at least one of them always holds the text:

1. The target is written first, compared with what was read, and derived again after a lost write.
2. The source is cut only after the target file on disk holds the text. A copy that exists only in an editor does not count.
3. The cut is compared too, and removes only the exact text that was moved. Text added in between stays. Text edited in between is not removed, and the command fails and names both documents.
4. A failure after step 1 can leave the text in both documents. The error says so. Running the same command again recognizes the copy in the target and only cuts the source. When an editor holds the source, the error says to wait for its save first, because the editor may still apply the cut on its own.

**Remaining exposure:** the copy is recognized by its content (for annotated text, also by the source file name in its annotation). If the copy in the target, or the text in the source, is edited before the command runs again, the text is added again.

## Mitigated (Low Residual Risk)

### Watch daemon write window

**Location:** `agent-doc/src/submit.rs`, `agent-doc/src/watch.rs`

If the user saves a file at the exact moment the daemon is writing back the agent response, the write could clobber the user's save. The 3-way merge re-reads the file before writing, but there is a micro-window between re-read and write.

**Mitigations (two layers):**
1. **Atomic rename:** Document writes prepare a sibling temp file and rename it over the document (`agent_doc_fs::PreparedReplacement`), which keeps the document's permissions (`#q-841d04c716aa`). The write is instantaneous from the filesystem perspective, eliminating partial-read hazards.
2. **Advisory flock:** `submit::run()` acquires an advisory lock on `<file>.md.agent-doc.lock` before the re-read/write/snapshot sequence. This serializes concurrent `agent-doc` processes writing to the same document (e.g., watch daemon vs. manual run). Editors do not respect advisory locks, so this only protects agent-doc-vs-agent-doc races.

**Since:** v0.9.6

### claim validate-to-register TOCTOU gap

**Location:** `agent-doc/src/claim.rs`

`validate_file_claim()` acquires `RegistryLock`, removes stale claims, releases the lock. Then `register_full()` acquires the lock again and inserts the new claim. Another process could claim the same file in the gap between the two lock acquisitions.

**Residual risk:** Negligible. `register_full()` deduplicates entries pointing to the same pane, so the system self-heals. The stale removal in `validate_file_claim` may be wasted work in the rare case, but no data is lost.

## Snapshot write atomicity

**Location:** `agent-doc/src/snapshot.rs`

Snapshot writes now use atomic rename (tempfile + persist) in addition to flock, ensuring that concurrent readers never see a partial snapshot file.

**Since:** v0.9.6
