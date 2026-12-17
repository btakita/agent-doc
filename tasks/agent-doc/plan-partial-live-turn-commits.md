# Plan: Partial live-turn commits

Design only. This document does not change the commit path.

## Goal

While a turn is open, publish each independently settled user cell, or each
dependency group of such cells, as its own user-change commit. Keep the agent
response as one later closeout commit. User edits that are companion-bound to
that response stay in the closeout commit. They do not ride in a user-change
commit, and they do not block an unrelated settled cell.

## Provenance

Verified against `origin/main`, not against a remembered branch tip.

| Fact | Value |
| --- | --- |
| Pull request | https://github.com/btakita/agent-doc/pull/520 |
| State | Merged 2026-12-17T15:08:48Z |
| `origin/main` | `4beef989ad5893e26ffa8d81b175b0a42703189d` |
| Subject | `fix(commit): commit a clean document while a turn is live (#520)` |
| Parent | `154f10fb298a800b0327c0179621209e1484d4bd` (squash, one parent) |
| Previous open head | `cc04821e9f69696d64450537a9c660b7861d8b6d` |

`git diff cc04821e9f69696d64450537a9c660b7861d8b6d 4beef989ad5893e26ffa8d81b175b0a42703189d` is empty for both `agent-doc-commit-io/src/live_turn_commit.rs` and `agent-doc-git-io/src/transaction.rs`. The squash did not change the live-turn cut. Line numbers below are that tree.

tmux-router at this agent-doc lock is `0.3.24` (`2a9dfdd00efcab357b91bc525748f58fdb535c2c`). The plan does not depend on a tmux-router change.

## What merged

`live_turn_clean_commit_document` (`agent-doc-commit-io/src/live_turn_commit.rs`) builds one candidate. It copies the current document, then writes HEAD's entire `agent:exchange` and entire `agent:recap` back over it. A candidate equal to HEAD is `NothingToCommit`. Anything else is one `Commit`.

`commit_clean_document_during_live_turn` publishes that candidate with one `stage_and_commit_live_turn_cut_once` (`agent-doc-git-io/src/transaction.rs`). The transaction is a private index, a single `commit-tree`, and a HEAD compare-and-swap against the parent that supplied the exchange. The document path is the only path. There is no second cut and no per-cell cut.

The same function defers the whole candidate when any of these hold:

- The document is structurally ambiguous, unparsable, or the exchange or recap shape changed.
- The structural `agent:boundary` is missing, duplicated, or byte-different. A fenced copy inside a code span does not count (`structural_boundary_ranges`).
- The exchange prefix before that boundary was rewritten (the current prefix must still start with HEAD's prefix).
- Conversation sits outside the exchange where preflight would relocate it.
- `queue_cut_converged` is false: a lifecycle replay is not yet settled, or a mirrored backlog id lost its active queue anchor before a tombstone exists.
- `requires_closeout_companions` is true: decision trailers, response-archive ids, an unindexed inline response projection, an external done-archive change, a dropped completed item that is not archived, or a binary-owned side-effect path that differs from HEAD.
- The file is in a submodule. The pointer stays on the closeout path.
- `guard_committable_document_content` rejects the candidate. A response welded into a backlog item takes this path and blocks the queue edit in the same candidate.

The worktree is left untouched. Text after the boundary (the open prompt, steering, and checkpoint bodies) and a replaceable recap projection stay only in the worktree. The tests in that file lock this: `cumulative_live_turn_checkpoints_and_steering_stay_out_of_history`, `a_live_turn_checkpoint_keeps_replaceable_recap_text_out_of_git`, and `live_turn_leaves_a_welded_backlog_response_for_repair`.

The controller schedules that one cut from `LiveTurnCommitRunner` (`agent-doc-controller-io/src/project_controller/live_turn_commit.rs`). Quiet time is 150ms and the cap is 1s (`DocumentMaintenanceTiming::default`). The maintenance lease is not held. The ref fence re-reads the cycle, the content hash, and the editor delivery version immediately before the compare-and-swap.

Partial commits are not implemented. `partial_staging` elsewhere is a closeout warning about a source companion left unstaged. It is a different mechanism and stays as it is.

## Gap

One restored exchange and one restored recap make every other dirty cell share one commit. One companion, one unsettled queue body, or one welded cell defers that commit, so an unrelated settled user edit waits until closeout. The open response is already excluded, but only by withholding the whole exchange, not by selecting cells.

## Vocabulary

Use the cells that already exist. Do not add a second document model.

- A **cell** is one keyed item from `project_document` / `split_keyed_children` (`agent-doc-merge/src/document_cell.rs`): `component:occurrence:item-id`, or the single `body` item when the component does not split.
- Keyed list components are `queue`, `backlog`, `review`, `done`, and `todo` (`is_keyed_item_component`). Exchange items split through `split_exchange_children`. Anything else is one body cell.
- A **user cell** is a cell whose change from the parent is operator text or settled maintenance text, and is not an assistant response node (`response_cell`: `### Re:` nodes and only those nodes).
- A **dependency group** is one or more user cells that must be one commit. A single independent user cell is a group of one.
- The **open response** is the assistant response nodes of the current cycle, including cumulative checkpoints (`supersede_uncommitted_response_tail`). It is not a user cell.
- A cell is **companion-bound** when a document-only commit of that cell would make `requires_closeout_companions` true, or when the cell is exchange content at or after the structural boundary (the open prompt, steering, checkpoints, and the response). Companion-bound cells travel with the response commit.
- **Settled** means the cell is in the debounced observation (cycle still eligible, disk hash matches, editor delivery converged when a live editor exists) and the group's own guards below pass.

`@unscoped` and `@structure` from `agent-doc-document-realtime/src/cell_collision.rs` stay pseudo-cells. They are not published as ordinary body edits.

## Publication rules

### Global defer

These still publish nothing. The document is not a safe parent for any subset:

- Structural corruption, parse failure, or a duplicated exchange or recap.
- Boundary missing, duplicated, or byte-different from HEAD.
- HEAD's exchange prefix is not a prefix of the current prefix (a rewrite, not an append).
- Recap added, removed, or overlapping the exchange.
- Submodule document.
- A git operation is already in progress, or the index recovery the live-turn path already performs cannot finish.

`missing_moved_or_ambiguous_live_turn_boundaries_fail_closed` stays a whole-document defer.

### Groups

Compare the parent document to the observed current document by cell identity.

1. Drop cells that already match the parent.
2. Drop the open response, every exchange item at or after the boundary, and any recap body that differs. Those stay in the worktree.
3. Drop a new assistant response node that sits before the boundary. Do not publish it as user history. Do not let it cancel other groups.
4. Drop `@unscoped` text that `escaped_conversation_range_outside_exchange` would relocate. Other `@unscoped` text is one group.
5. A lifecycle list occurrence (`queue`, `backlog`, `review`, `done`) is one group for its whole changed body. Settlement, tombstones, and mirror anchors are computed on that body today (`queue_cut_converged`). Do not split the occurrence across commits.
6. Each changed `todo` item is its own group, unless its id is also in a group that is still held. Then it joins that held group.
7. An append of non-response exchange items before the boundary is one group per item.
8. Join cells that share a mirrored backlog id into one group. If any member would drop an active mirrored id without a tombstone, the whole group waits.
9. A cell whose own candidate trips `requires_closeout_companions` leaves the user groups and is companion-bound. It waits for closeout.
10. Inserting or deleting a whole component occurrence is allowed only as part of the group that owns that occurrence. Reordering surviving components, or rewriting a surviving marker line, defers only the groups that need that structure change.

Order ready groups by the earliest current byte offset of their members. Each ready group is one user-change commit. Independent groups that settle in the same observation are still separate commits. One shared commit would recreate the coupling this plan removes.

A group waits, and does not block a later independent group, when:

- Its queue body has no matching `LiveTurnQueueSettlement`, or lifecycle convergence still wants a receipt.
- Its candidate fails `guard_committable_document_content` (welded response text stays in the worktree for repair, including when a queue edit in another group is ready).
- Compose cannot rebuild the occurrence losslessly from the cell values.

### One commit

For each ready group, in order:

1. Re-read HEAD. Skip the group when every member already matches HEAD, so a retry cannot double-publish.
2. Build the candidate from that parent by applying only the group's cells. Prefer `apply_document_cell_mutation` and the existing lossless compose. Do not copy the current document and restore the exchange.
3. Run the committable-document guard and `requires_closeout_companions` on that candidate. A failure defers the group only.
4. Publish with the existing `stage_and_commit_live_turn_cut_once`: private index, document path only, parent compare-and-swap, same ref fence. `additional_paths` stays empty. Archives, decision indexes, and other side-effect paths are why the cell was classified companion-bound.
5. Before each compare-and-swap, the fence still requires the same cycle, content hash, and delivery version. A changed worktree stops the loop. Commits already published in the loop stay published.
6. Advance the document baseline only when it still equals this parent (raw or `strip_head_markers`), and advance it to the committed candidate, never to the worktree. Re-read the basis for every group. This is the same compare-and-swap `commit_clean_document_during_live_turn` uses for its single candidate.
7. On `GitParentSuperseded`, stop. The scheduler's existing retry replans against the new parent. On a retryable index lock, fail the run the same way the single cut does today. Do not roll back earlier groups.

Subject, identical for every user-change commit so item text never enters the subject:

```text
agent-doc(<stem>): commit settled user cells during live turn
```

Optional body: component names and item ids only. Ops log: `live_turn_user_commit` with the file, the new HEAD, and those ids. Retire `live_turn_clean_commit committed=true` for this path once the group planner replaces the single candidate. Keep `live_turn_clean_commit_deferred` for a global defer, and log a group defer with the group id and the existing reason string.

The runner stays one flight. One quiet window may publish several groups. It must not take the maintenance lease.

## Closeout

Closeout is unchanged in shape and still one commit. Its tree is the worktree document, so it picks up whatever the user-change commits left behind:

- the open response and the rest of the post-boundary exchange
- the recap projection
- companion-bound user cells
- groups that were still waiting

Its parent is the last user-change commit when one exists. It must not rewrite those commits. Existing closeout guards still refuse welded text, unsettled queue replays, and missing side effects. Partial publication must not weaken those guards. A welded cell is not companion-bound and is not forced into the response commit; it stays dirty until repair, which is what closeout already does.

Submodule pointer updates stay on closeout. A user-change commit never updates a gitlink.

## Invariants the tests already lock

Keep these outcomes. Where a fixture has one queue group and a dirty exchange tail, there is still exactly one new commit, and HEAD's exchange and recap match the pre-turn bytes.

- Checkpoints and post-boundary steering are absent from every user-change commit.
- A replaceable recap projection is absent. The committed recap stays the parent recap.
- A boundary rewrite, a missing boundary, or a rewritten exchange prefix publishes nothing.
- A duplicated queue replay publishes nothing until the settlement receipt matches, then publishes that queue body.
- Conversation outside the exchange is absent from user-change commits. An independent queue group in the same document still publishes. This is the one intentional change from `live_turn_leaves_conversation_that_preflight_relocates_out_of_git`, which today also holds the queue edit.
- A welded backlog response is absent. An independent queue group in the same document publishes. This is the intentional change from `live_turn_leaves_a_welded_backlog_response_for_repair`.
- The worktree bytes after a user-change commit are still the observed current document.
- The baseline moves to the committed candidate only while it still matched the parent.

## Tests the implementation adds

Do not add them in the plan change.

- Two independent groups in one observation (a queue body and a todo item) produce two commits, document order, each diff touching only its group. The exchange tail is in neither.
- A queue row and a backlog row that share a mirrored id produce one commit or none. Deleting the anchor without a tombstone produces none, and does not block a separate todo item.
- A decision or archive side effect that trips `requires_closeout_companions` stays out. A queue group beside it still commits. Closeout later commits the response and the companion-bound edit as one commit on top of the user commit.
- A welded cell beside a queue edit commits the queue only. The welded bytes remain in the worktree and still fail the closeout guard.
- A superseded parent between two groups leaves the first commit in place. The retry does not create it again.
- A baseline equal to the first parent advances to the first candidate, then to the second. A baseline that already differs from the parent does not move.
- A submodule document still produces no live commit.

## Implementation map

Replace the single candidate inside `commit_clean_document_during_live_turn`. Keep `stage_and_commit_live_turn_cut_once`, the ref fence, the debounce, and the baseline compare-and-swap.

| Piece | Change |
| --- | --- |
| `live_turn_clean_commit_document` | Becomes the group planner, or a private helper the planner calls for the global-defer checks. It must stop being the only candidate. |
| `requires_closeout_companions` | Call per candidate, not once on the whole document. |
| `queue_cut_converged` | Call per list occurrence the group includes. |
| `LiveTurnCommitRunner` | Loop groups inside the existing `run`. Same observation fence before each publish. |
| `specs/09-git-integration.md` | Add the user-change commit and the closeout split. The spec does not mention the live-turn cut today. |
| Call-site ledger | Classify any new git effect the implementation adds. Reusing `stage_and_commit_live_turn_cut_once` should not add a git callsite. |

## Non-goals

- No code, tests, or spec edits in the change that adds this plan.
- No release, version bump, tag, or `make install`.
- No merge to `main` from the plan branch.
- No change to manual path-scoped repo commits, submodule pointer locking, or `partial_staging`.
- No split of the assistant response across commits. Checkpoints stay uncommitted until the one closeout commit.
