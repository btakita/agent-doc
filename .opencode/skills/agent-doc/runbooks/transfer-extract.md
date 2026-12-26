# Transfer & Extract

Move content between agent-doc session documents.

## Focused extract (one concern across surfaces)

Use focused `extract` when a large session mixes concerns and one focused document needs
the matching exchange history and tracked work together. Preview is the default:

```bash
agent-doc extract tasks/sdk.md tasks/sdk/sdk-legal.md --ids tdminorscompliance,prelinkid2
agent-doc extract tasks/sdk.md tasks/sdk/sdk-legal.md --ids tdminorscompliance
agent-doc extract tasks/sdk.md tasks/sdk/sdk-legal.md --exchange-node r:abc123 --components notes
agent-doc extract tasks/sdk.md tasks/sdk/sdk-legal.md --archive-locator archive:.agent-doc/archives/hash.md#2
agent-doc extract tasks/sdk.md tasks/sdk/sdk-legal.md --selection legal-selection.json
```

Inspect the JSON plan, then add `--apply`. The preview's
`"source_action": "remove_on_apply"` makes the move semantics explicit:
preview changes nothing; apply writes the target first and then removes the
listed live material from the source. IDs select matching queue, todo, backlog,
review, icebox, and inline done item blocks plus exchange turns that cite those
IDs. Each moved item keeps its stable ID, checkbox/gate state, text, and
indented continuations exactly; dated done entries also keep their archive date.
Use `agent-doc exchange list SOURCE` to obtain stable exchange node IDs. A whole
component can be selected with repeatable/comma-separated `--components`.
If that node has since been compacted, extraction resolves its content-stable ID
through the source archive index and records the resulting `archive:...#turn`
locator in the preview. `--archive-locator` selects such archived context
directly. Prompt-node and response-node selectors both resolve through the
assistant response locator and retain the adjacent prompt/response pair.
Archived context is copied with provenance because compact archives are
immutable canonical history; selected live content is still moved.

The operator may ask naturally inside the source document, for example,
“Extract the legal concern into `tasks/sdk/sdk-legal.md`.” They do not need to
supply IDs or a manifest. An imperative extraction request authorizes the agent
to resolve the coherent selection, inspect the deterministic preview, and run
`--apply` when that preview cleanly and unambiguously matches the request; do
not ask for a second confirmation. Exploratory/question wording authorizes
preview or advice only. If the concern, destination, or preview is ambiguous,
ask a focused question before applying. An in-document request usually leaves
the source editor-attached. Preview immediately, then use the already-authorized
coordinated path when the attached JetBrains endpoints support it:

There is no `split` alias. The operator never has to provide exchange-node
handles; resolve selectors and the selection manifest from the named concern.

```bash
agent-doc extract SOURCE TARGET --selection SELECTION.json --apply --coordinate-live-editors
```

The command persists each visible revision, freezes the affected tabs
read-only, detaches their replicas, verifies the disk generations, applies, and
then reloads and resumes the replicas. It requires no tab close or GUI
automation. If an endpoint lacks `coordinated_extract_v1`, close the named tabs
and retry the ordinary `--apply` command; this safety handoff is not a second
semantic confirmation.

For a commingled session, let the agent make the semantic selection without
letting the mutation step become nondeterministic: inspect `agent-doc outline`,
`agent-doc exchange list`, and the managed components, then author a JSON
selection manifest with `focus`, optional `rationale`, and the explicit `ids`,
`exchange_node_ids`, `archive_locators`, and `components` arrays. Archive
locators are the stable values printed by `agent-doc response-toc`. Preview it with `--selection`,
refine until it contains one coherent concern, then add `--apply`. The focus and
rationale appear in the preview and operation identity. Do not combine a
manifest with direct selector flags.

The no-selector form remains backward compatible: `agent-doc extract SOURCE
TARGET [--component NAME]` immediately moves the last exchange entry. Focused
selectors switch to preview-by-default mode. There is no top-level `split`
command because tmux/layout already uses “split” terminology.

The destination is initialized when absent. The operation records provenance in
both documents, rejects collisions and unmatched selectors, and can resume a
target-first interrupted apply without duplicating target content. That resume
removes selected content from the source only while the marked destination
still holds every selected exchange turn and item; if the destination kept the
marker but lost any of them, apply refuses with no documents changed, names
the missing `component:id` values, and logs
`focused_extract_target_lost_nodes` (GH #324). Every apply that removes source
content first writes a recovery copy of the removed bytes to
`.agent-doc/archives/extract/<operation>.md`. A re-run after the source was
already stripped reports `already_applied` only when the destination still
holds every node recorded in those recovery copies for the selection;
otherwise it refuses the same way, naming the earlier operation and the
recovery copy to restore from. Relative
linked-resource paths are rebased when the destination directory differs.
Extraction does not auto-claim or start the destination: the source normally
already owns the invoking pane, so rebinding that pane would orphan the source
session. After a successful apply, use `agent-doc claim TARGET --new-pane` when
the extracted document should immediately get its own routing pane.
Preview's terminal notice names the exact destination and explicitly says that
it was not created (or was left unchanged). If `--apply` is blocked by a live
editor, the command prints the deterministic preview before failing and names
the attached path(s), confirms that no documents changed, and says whether the
destination was not created or left unchanged. A same-named Markdown file at a
different path is not the extraction result.
Ordinary apply is allowed only while both documents are detached from live
editors. `--coordinate-live-editors` creates that detached window for supported
JetBrains tabs and resumes them after the transaction. This is required because
independent live CRDT authorities cannot provide one atomic cross-document
compare-and-swap.

## Transfer (move entire component)

Moves all content from a component in the source document to the same component in the target document. Source component is cleared.

```bash
agent-doc transfer <SOURCE> <TARGET> <COMPONENT> [--bypass-claim] [--items ID1,ID2]
```

**Example:** Move exchange content from one session to another:
```bash
agent-doc transfer tasks/briantakita.me.md tasks/software/corky.md exchange --bypass-claim
```

**Example:** Move specific backlog items by ID:
```bash
agent-doc transfer tasks/software/tsift.md tasks/software/tagpath.md pending --bypass-claim --items "#ast4,#0m97"
```

**Example:** Move specific icebox items by ID:
```bash
agent-doc transfer tasks/software/tsift.md tasks/software/tagpath.md icebox --bypass-claim --items "#cold1,#cold2"
```

**`--bypass-claim`:** Required when the target document is owned by a different tmux pane. Without it, transfer checks pane ownership and refuses to write to another pane's document. Always use `--bypass-claim` for cross-session transfers — it signals deliberate intent.

**`--items`:** Selective backlog or icebox transfer. Moves the tracked parent item whose flush-left `- ...` or `1. ...` line contains `[#id]`, along with any indented nested continuation lines under that item. Remaining items stay in the source. Valid with `component=pending`, `component=backlog`, or `component=icebox`. IDs can include or omit the `#` prefix.

**What happens (full transfer):**
1. Checks pane ownership of target (unless `--bypass-claim`)
2. Reads the component content from the source
3. Appends to the target component with a `*Transfer from <source>*` annotation. If the transferred component is not backlog/pending or icebox, also merges both backlog and icebox items from source to target
4. Checks that the target file holds the text, then removes it from the source
5. Saves snapshots for both files
6. Commits the target to prevent `(HEAD)` marking on next cycle

**What happens (--items selective):**
1. Checks pane ownership (unless `--bypass-claim`)
2. Scans the source backlog or icebox for tracked parent items matching `[#id]`
3. Copies each matched item block, including indented nested lines, to the same target component, then removes it from the source; leaves unmatched items in source
4. Commits target; saves both snapshots
5. Warns about any IDs that didn't match

If the source document's active prompt contract explicitly says to "add to the backlog of <TARGET>", this target-side backlog change is the proof that later `finalize` / `session-check` expects. A response that names the macro but leaves the referenced target backlog unchanged should fail closed. If the response body lists concrete new tracked items such as `- [ ] [#id] ...`, every newly listed id must be present in the live target backlog before closeout succeeds; changing the target backlog in some other way is not enough. For `#agent-doc-bug`, a generic "transferred" note is no longer sufficient when the prompt-bearing changes described multiple bugs: the response must enumerate the transferred backlog items explicitly so closeout can prove the full set landed.

## Referral (pointer instead of copy)

Inserts a structured referral tag in the target, leaving content in the source. The target session can read the source for context without duplicating history.

```bash
agent-doc transfer <SOURCE> <TARGET> <COMPONENT> --referral [--bypass-claim]
```

**Example:** Reference tsift's exchange from tagpath without copying:
```bash
agent-doc transfer tasks/software/tsift.md tasks/software/tagpath.md exchange --referral --bypass-claim
```

**What gets inserted in target:**
```html
<!-- agent:referral src="../tsift.md" component="exchange" created="2026-04-20T..." -->
*Context from [../tsift.md](../tsift.md) — read source exchange for full history.*
<!-- /agent:referral -->
```

**What happens:**
1. Checks pane ownership (unless `--bypass-claim`)
2. Computes relative path from target to source
3. Inserts referral block into target's matching component
4. Source content is NOT modified
5. Commits target; saves snapshot

**When preflight sees referrals:** Future enhancement — preflight can resolve `<!-- agent:referral -->` tags and inject referenced content as context for the responding agent.

## Extract (move last exchange entry)

Extracts the last `### Re:` entry from the source exchange to the target document.

```bash
agent-doc extract <SOURCE> <TARGET> [--component <NAME>]
```

**Example:** Extract the last response to a new session:
```bash
agent-doc extract tasks/software/agent-doc.md tasks/software/new-feature.md
```

**What happens:**
1. Splits the last `### Re:` block from the source exchange
2. Appends it to the target's exchange component with a `*Extract from <source>*` annotation
3. Checks that the target file holds the text, then removes it from the source
4. Saves snapshots for both files

## When a move fails

The two documents cannot change atomically together, so the target is always written first. The text is never lost, but it can be in both documents. The error says which case applies:

- **"nothing was removed from SOURCE"**: the source is unchanged. Check the target, let its editor save if it is open, then run the same command again.
- **"both documents may hold it"**: the target has the text and the source was not cut. Run the same command again. It recognizes the copy in the target and only removes the text from the source. If the source is open in an editor, wait for its save first: the editor may still apply the removal on its own.
- **"another writer changed the text"**: the text in the source was edited during the move, so it was not removed. Compare the two versions and delete one by hand. Do not run the command again: it would add the newer version to the target as well.
- **"do not run the command again"**: the move is complete and only a snapshot or the commit failed.

For `extract`, run it again before another `### Re:` entry is added to the source, because it always takes the last one.

## When to use

- **Transfer:** When moving an entire topic/task to a different session document (e.g., a task outgrew its original session)
- **Extract:** When splitting off the last discussion point into its own session

## Important

- Both commands write directly to the target document -- no manual copy-paste needed
- Both update snapshots for both files, so the next `/agent-doc` cycle sees a clean baseline
- The source session's skill does NOT need to write to the target -- the binary handles cross-file writes
- Extract does not auto-claim the target; claim it explicitly with `--new-pane` when it should become a separate live session
- **Cross-pane transfers:** Use `--bypass-claim` when the target is owned by a different pane. Transfer is a deliberate user action, not a concurrent write, so pane ownership should not block it.
