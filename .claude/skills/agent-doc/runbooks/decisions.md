# Mutable decisions

Use the project-level `decisions.md` registry for a salient decision whose
current answer may change over the project lifetime. Session documents keep only
a compact link such as `[DEC-storage](decision:DEC-storage)`; queue, TODO,
notes, and prompt text may use the same link.

The registry is current authority. `decisions-archive.md` is append-only
revision evidence. Git commits and the sorted `Agent-Doc-Decision` /
`Agent-Doc-Response` trailers accelerate history lookup; a database or index
may be rebuilt from Markdown and Git and is never authoritative.

Use the compare-and-swap command flow:

```sh
agent-doc decision read --project-root . DEC-storage
agent-doc decision plan --project-root . --id DEC-storage \
  --state accepted --decision "Keep Markdown authoritative." \
  --rationale "It is reviewable and portable." \
  --evidence '[#r-0123456789ab]' --output /tmp/decision-plan.json
agent-doc decision apply /tmp/decision-plan.json --commit
agent-doc decision validate --project-root .
agent-doc decision history --project-root . DEC-storage
```

An update changes the existing record in place and appends one immutable archive
revision. Use `--state superseded|reversed|deprecated` and `--supersedes
DEC-...` when appropriate. Do not mint an implicit ID, reuse an archived ID, or
backfill queue IDs into decision IDs. A stale plan fails if either Markdown file
changed after planning.

Evidence uses canonical response IDs such as `[#r-0123456789ab]`. These IDs
pin their responses for archive GC through
`agent_doc_decision_io::pinned_response_ids`. Validation reports response IDs
that are no longer materialized and decision links whose records do not exist.

## Operator answers in a session document

You do not look operator answers up. The binary does it for you on every
preflight and every closeout (`#answerbyrequestid`):

- Each operator answer in the document is recorded under every copy of its
  question: the todo, its Waiting-on-you item, and requests raised for that
  item. Answers in the done archive count too, and so does an answer under a
  waiting packet that lost its waiting item and now sits under a `do [#id]`
  queue row.
- The cycle contract lists `answered_decisions`. Each entry has the operator's
  latest answer word for word, where it was given, and the open copies it
  covers. Act on that answer. Do not ask it again.
- An entry with `via` is a related answer, not the same question
  (`#answeroutsidewaiting`). The open copy is a request raised for work item
  `via`, and the operator answered that work item, or a question with the same
  subject. Read it before asking: act on it when it resolves the copy, and
  when it does not, cite the decision id and say what is still open. It never
  closes a copy or refuses a closeout.
- `possibly_answered` entries are only likely matches. If one is the same
  question, ask the operator once whether it is the same. They confirm by
  replying `same as [#id]` under the item. Never merge two questions yourself.
- When the project has a tsift index and `tsift` is installed, preflight also
  searches for open, unanswered questions with `tsift --envelope search`.
  Close matches in this document show up in `possibly_answered` as a
  `semantic neighbour`. Answers found in other session documents show up in
  `answers_recalled_elsewhere`. Both are search matches, not answers: never
  close, merge or skip a question because of one. If one fits, ask the
  operator once, quoting the other answer, whether it applies. Without tsift
  these notes are simply absent. Set `AGENT_DOC_ANSWER_RECALL=off` to turn
  the search off.
- The binary closes duplicate request copies once their answer has been
  delivered. A closeout that asks an answered question again is refused, with
  the recorded answer. If the answer truly leaves a new question open, cite
  the decision id, or write `already answered: <answer>`, in the request and
  say what is still open.
- A tracked item a delivered decision already settles is reported as a
  `stale_tracked_item` todo signal (`#decisionstaleaudit`) with the decision
  id and the flag to apply. Preflight itself closes only an idle todo whose own
  id the delivered operator answer addresses; apply the rest, citing the
  decision. An operator question back (`[#id]: Is this done?`) is never
  recorded as an answer.
- Done-by-evidence (`#decisionstaleevidence`) reads more than the answer
  text: the responses a delivered answer or a closed copy cites, the commits
  a closed copy recorded, and an `accepted` `decisions.md` record the item
  cites by `DEC-…` id (with its pinned responses). The signal's location names
  which one; cite that decision id when you apply it.
- Three more kinds come from the decision graph and are only flagged
  (`#decisionstalegraph`): `moot_by_decision` (the latest answer turns the
  item's work down, or chose an option the item does not assume),
  `built_on_superseded` (the item applies to or depends on a decision whose
  earlier answer was superseded), and `contradicts_decision` (the item is
  linked `conflicts with` an answered decision, or restates a superseded
  answer). Close the item, or rewrite it against the current answer and keep
  the cited revision id (`<decision>@<hash>`) in its text; that id marks it
  reconciled.
- Only operator words change a decision. A newer operator answer becomes the
  latest revision. Earlier answers are kept, and the cycle contract shows a
  changed decision once as `decision changed: <old> -> <new>`.
- The binary writes each answered decision's id onto every open todo copy of
  the question as `⟦decision:dec-…⟧` (`#decisionidstamp`). It is a binary
  token, not prose: leave it in place, never type or copy one yourself, and
  cite the decision id in words when a request truly needs to.
- Answers that were pruned from the document before the ledger existed are
  recovered once from the document's git history. `preflight --probe` shows the
  same `answered_decisions` without writing anything.
- When a response uses an answer typed in a waiting item's packet, cite the
  answer's `[#q-…]` id. At closeout the binary strikes that answer and adds a
  `**Consumed by:** [#r-…]` row under it, naming the response
  (`#answerack`). Answers under a row the closeout strikes are consumed the
  same way. Do not strike answer rows yourself.
- The binary, not your prose, says whether the tree can go: the
  `**Consumed by:**` row says "Safe to delete this waiting item…" or names
  the row that keeps it open, computed from the queue tree like a completed
  row's `**Guidance:**`. Do not write "safe to delete" in a response.

- The ledger is pruned by relevance, never by age (`#decisionprune`). A
  decision stays *hot* while the document still asks it, while it applies to
  an open todo, backlog, icebox or review item, while its latest answer states
  a standing policy (`always …`, `from now on …`, `standing: …`), or while a
  live decision depends on it. The rest is archived, never deleted, and comes
  back by itself when a new question names it. You never prune or revive by
  hand; the answer still counts as already answered.

## Look it up before you ask (`#decisionsearchmenu`)

Before you raise any operator question (a waiting item, a request packet, a
choices block, a question todo), search the recorded answers:
`agent-doc decision search [<FILE>] <question, [#id], decision id or
⟦decision:…⟧ stamp> [--json]`. Name `<FILE>` to search that document;
leave it out to search every session document of the current project and its
`decisions.md` registry (`#decisionsearchnofile`). Only the first word can be
`<FILE>`, and only when it names an existing session document. Any other
first word ending in `.md` is refused as a mistyped path; `--project` reads
every word as the query. It ranks answered decisions: exact id first,
then a decision stamp, then the same normalized question, then the work
item a request was raised for, then wording and tsift recall (which also finds answers in other session documents). Each hit
names its document and shows the verbatim answer, where and when it was
given, and the copies still open. A `decisions.md` record also shows its state
and rationale; one that is no longer `accepted` says so and what replaced it,
so do not act on it. A project search lists what it did not search. The last
line says whether tsift recall ran; when tsift is missing, its index is
stale, or it passes its deadline (60s,
`AGENT_DOC_DECISION_SEARCH_TIMEOUT_MS`), the ranking is the ledger's alone. If
a hit answers your question, act on it and cite its decision id; ask only when
nothing does, and say you searched.

When a turn is about to ask the operator something (its prompt names an
open question or asks for a decision, or the contract already pushes an
answer for an open copy), the cycle contract carries `decision_lookup_menu`
with these commands for the document. It is absent on ordinary work turns.

## Infer a lookup (`#lookupinfer`)

Do not treat a lookup as only the sentence `<github url> merged` or
`closed`. Infer every token that may be a lookup and check it before you
answer.

- A GitHub pull or issue URL, or `owner/repo#n`, may name session items.
  Run `agent-doc decision cites <url>` and report every item it lists. For
  `owner/repo#n`, run it on both
  `https://github.com/<owner>/<repo>/pull/<n>` and `.../issues/<n>`. The
  state cache stores `{state, observed_at}` only. It does not list the
  queue, backlog, or todo rows.
- A decision id, a `⟦decision:…⟧` stamp, or a question uses
  `agent-doc decision search`, above.

`agent-doc plan` and a dispatch brief say this when the prompt text contains
a GitHub candidate. They do not match the words around it. Struck text and
fenced text are not candidates.

`agent-doc decision answered <FILE> [--json]` prints the ledger for debugging,
including its hot-store size and why each hot decision is live.
`agent-doc decision validate --document <FILE>` also lists near-duplicate
question clusters and stale tracked items (advisory; validation never fails on
them and never writes).

## Changing, amending and linking decisions (`#decisiongraph`)

The operator changes a decision by replying under the item or any copy of
it. `change: <new answer>` replaces the old answer. `amend: <clause>` keeps
the decision and changes or adds one clause. `depends on [#id]` says this
decision assumes another; `conflicts with [#id]` says they cannot both hold.
Never write these forms yourself: they are the operator's words.

A GitHub issue or pull request a decision cites is upstream of that
decision on the same graph (`upstream_of`). Closing the issue or pull
request makes the citing decision moot. A decision that does not cite it
stays. The binary records the edge; it does not delete the decision.

When a reply has no `change:` or `amend:`, the binary proposes the kind and
the contract says so. If it matters, ask the operator once to confirm by
starting the reply with `change:` or `amend:`. The operator's word outlives
its row (`#decisionrevisionsource`): after the row is pruned, the contract
still reports the kind as the operator's, so never ask to confirm it again.

A changed or amended entry in `answered_decisions` carries `change_impact`:
items to reopen or re-evaluate, rows that touch an amended clause, and work
already done on the old answer (closed copies, commits, responses). Act on
it: re-evaluate or reopen what it names, and ask the operator once whether
to keep or undo the work done on the old answer. An amend leaves everything
else alone.

`agent-doc decision impact <FILE> <id> [--json]` shows the same walk.
`agent-doc decision why <FILE> <id> [--json]` shows why a decision holds:
the operator's words for every revision, the evidence, what it depends on,
and its first-principles chain (`derived_from`): each derivation step with
its status, recursing through derived decisions down to the principles
(with statement and scope) and facts it rests on. An answer that cites a
principle as `[#id]`, or a `depends on [#id]` link to a principle or a
decision, is an operator-confirmed step. `agent-doc decision graph <FILE>
[--json]` prints the whole graph.

## First-principles derivations (`#firstprinciplesstore`)

When principles in the contract settle a question, record the step:
`agent-doc decision derive <FILE> --premise principle:<id> [--premise
fact:<id>=<statement>] [--premise decision:<id>] --inference "<one
sentence>" --decision <id> --answer "<answer>"`. It prints the derivation
id (`drv-…`) as `agent_derived_unreviewed` and any contradicting step.
Cite the id in your response and tell the operator how to review it:
`confirm [#drv-…]` or `reject [#drv-…]: <why>` in the queue. Never write
those forms yourself: they are the operator's words. A rejected step
leaves its premises standing.
