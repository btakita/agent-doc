use agent_doc_element_backlog::guard_policy::BacklogGuardOutcome;
use agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode;
use agent_doc_turn::CyclePhase;
use agent_doc_turn::op_log::OpsLogEvent;
// GH #131 (`#trackedrepairterminates`): a guard names a tracked-work-only repair
// through the write-ownership predicate, so it never names a command the write
// path refuses in the current state.
use agent_doc_turn::write_ownership::{RetainedWriteOwnership, tracked_work_repair_instruction};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardResult {
    None,
    Warn(Vec<String>),
    Error(String),
}

impl From<BacklogGuardOutcome> for GuardResult {
    fn from(outcome: BacklogGuardOutcome) -> Self {
        match outcome {
            BacklogGuardOutcome::Pass => Self::None,
            BacklogGuardOutcome::Warn(lines) => Self::Warn(lines),
            BacklogGuardOutcome::Interrupt(message) => Self::Error(message),
        }
    }
}

fn hash_refs(ids: &[String]) -> String {
    ids.iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn done_flags(ids: &[String]) -> String {
    ids.iter()
        .map(|id| format!("--done {id}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn pending_done_guard_result(
    file: &str,
    missing: &[String],
    mode: PendingCaptureGuardMode,
    ownership: RetainedWriteOwnership,
) -> GuardResult {
    let ids = hash_refs(missing);
    let hint = done_flags(missing);
    let repair = format!("agent-doc write {file} {hint} --pending-only --commit");
    let repair = tracked_work_repair_instruction(ownership, file, &repair);
    let warn_line = format!(
        "[session-check] warn: response appears to complete existing pending {ids} but no matching `--done` was recorded this cycle"
    );

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!(
                "[session-check] hint: repair with {repair} or add `pending_done_guard: off` for this document when the item should stay open"
            ),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: repair with {repair} or set pending_done_guard = \"warn\" to downgrade",
            warn_line.replacen("[session-check] warn:", "[session-check] error:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

pub fn pending_capture_missing_targets_guard_result(missing_targets: &[String]) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] error: committed response came from a prompt that required backlog capture in {}, but those tracked-work surfaces did not change this cycle",
        missing_targets.join(", ")
    ))
}

pub fn pending_capture_inventory_shortfall_guard_result(
    expected_count: usize,
    promised_count: usize,
    targets: &[String],
) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] error: active #agent-doc-bug contract described at least {} distinct issue(s), but the committed response only enumerated {} explicit backlog item(s) for target(s) {}",
        expected_count,
        promised_count,
        targets.join(", ")
    ))
}

pub fn pending_capture_plan_reference_shortfall_guard_result(
    expected_count: usize,
    promised_count: usize,
) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] error: active #agent-doc-bug contract required at least {} explicit plan reference(s), but the committed response only cited {} existing plan path(s)",
        expected_count, promised_count,
    ))
}

pub fn pending_capture_missing_promised_ids_guard_result(
    missing_ids: &[String],
    targets: &[String],
) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] error: committed response promised new tracked item(s) {} for explicit backlog target(s) {}, but those ids are still missing after this cycle",
        missing_ids.join(", "),
        targets.join(", ")
    ))
}

pub fn pending_capture_required_no_mutations_guard_result() -> GuardResult {
    GuardResult::Error(
        "[session-check] error: committed response came from a prompt that required backlog capture, but this cycle recorded no backlog mutations and did not explicitly state that there were no actionable follow-up items"
            .to_string(),
    )
}

pub fn pending_capture_recommendations_guard_result(
    estimated_count: usize,
    mode: PendingCaptureGuardMode,
) -> GuardResult {
    let warn_line = format!(
        "[session-check] warn: response contains ~{estimated_count} recommendation-like items but no --pending-add flags were used this cycle"
    );
    let hint_line =
        "[session-check] hint: consider adding pending items for actionable follow-up work"
            .to_string();

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![warn_line, hint_line]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: re-run with --pending-add flags or set pending_capture_guard = \"warn\" to downgrade",
            warn_line.replacen("[session-check] warn:", "[session-check] error:", 1)
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

/// `#coinedid` — the response invented `#id` tags that nothing records.
///
/// Distinct from the recommendation guard on purpose: that one estimates whether
/// follow-up work went uncaptured and says "consider adding pending items", which
/// is easy to skim past (it was, twice in the session that motivated this). This
/// one NAMES the exact identifiers, so the correction is mechanical.
///
/// Warn, not error: a turn may legitimately mention a tag in passing, and a
/// blocking closeout over prose would be worse than the problem. The durable
/// damage happens when a coined id reaches a code comment or commit message —
/// that is the case worth escalating once a mid-turn hook can see tool payloads.
pub fn coined_ids_guard_result(coined: &[String]) -> GuardResult {
    if coined.is_empty() {
        return GuardResult::None;
    }
    GuardResult::Warn(vec![
        format!(
            "[session-check] warn: response coins new id(s) {} that are not in agent:backlog, agent:queue, agent:todo, agent:done, or agent:review",
            coined
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "[session-check] hint: these ids are tracked in no session document of this project and no instruction or source anchor defines them — file a backlog item for each (`--backlog-add \"#<id> ...\"`), reuse an existing id, or drop the tag; an id in a commit message or code comment with no tracked item resolves to nothing later"
            .to_string(),
    ])
}

pub fn expect_done_or_gate_guard_result(
    file: &str,
    unresolved: &[String],
    mode: PendingCaptureGuardMode,
    ownership: RetainedWriteOwnership,
) -> GuardResult {
    let ids = hash_refs(unresolved);
    let done_hint = done_flags(unresolved);
    let repair = format!("agent-doc write {file} {done_hint} --pending-only --commit");
    let repair = tracked_work_repair_instruction(ownership, file, &repair);
    let warn_line = format!(
        "[session-check] warn: `do #id` directive resolved this cycle but tracked target {ids} is still open in agent:backlog with no `--done`, `--pending-gate`, or kept-open edit recorded"
    );

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!(
                "[session-check] hint: repair with {repair}, run `--pending-gate <id>` if review/external validation remains, or add `pending_done_guard: off` when the item should stay open"
            ),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: repair with {repair}, run `--pending-gate <id>` if review/external validation remains, or set pending_done_guard = \"warn\" to downgrade",
            warn_line.replacen("[session-check] warn:", "[session-check] INTERRUPTED:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

pub fn blocked_closeout_followup_guard_result(
    file: &str,
    unresolved: &[String],
    mode: PendingCaptureGuardMode,
    ownership: RetainedWriteOwnership,
) -> GuardResult {
    let ids = hash_refs(unresolved);
    let edit_hint = unresolved
        .iter()
        .map(|id| format!("--backlog-edit \"{id}=<remaining next action>\""))
        .collect::<Vec<_>>()
        .join(" ");
    let add_after_hint = unresolved
        .first()
        .map(|id| format!("--backlog-add-after {id} \"<id>=<concrete next step>\""))
        .unwrap_or_default();
    let repair = format!("agent-doc write {file} {edit_hint} --pending-only --commit");
    let repair = tracked_work_repair_instruction(ownership, file, &repair);
    let warn_line = format!(
        "[session-check] warn: `do #id` closeout reported blocked / still-needed work but gated tracked target {ids} out of agent:backlog with no kept-open edit, new follow-up item, or explicit no-follow-up justification — the remaining steps live only in prose"
    );

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!(
                "[session-check] hint: keep the work tracked with {repair}, split a new follow-up via `{add_after_hint}`, add an explicit \"no additional backlog follow-up is needed because ...\" phrase for a true review-only gate, or add `{}`",
                agent_doc_turn::closeout_signal::BLOCKED_CLOSEOUT_FOLLOWUP_GUARD_SUPPRESS_MARKER
            ),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: keep the work tracked with {repair}, split a new follow-up via `{add_after_hint}`, add an explicit \"no additional backlog follow-up is needed because ...\" phrase for a true review-only gate, or set pending_done_guard = \"warn\" to downgrade",
            warn_line.replacen("[session-check] warn:", "[session-check] INTERRUPTED:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

pub fn partial_closeout_state_guard_result(candidate_ids: &[String]) -> GuardResult {
    if candidate_ids.is_empty() {
        return GuardResult::None;
    }

    let ids = candidate_ids
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    let edit_hint = candidate_ids
        .iter()
        .map(|id| format!("--backlog-edit \"{id}=<remaining next-phase scope>\""))
        .collect::<Vec<_>>()
        .join(" ");

    GuardResult::Warn(vec![
        format!(
            "[session-check] warn: partial `do [#id]` closeout — work shipped (committed + pushed) but the response says live deploy/sync/verification work remains, yet tracked target {ids} still carries its original full-task text in agent:backlog"
        ),
        format!(
            "[session-check] hint: narrow the backlog item + queue head to the next phase with `{edit_hint}` (or `--backlog-gate <id>` if only review/external validation remains), or add `{}` when it is already narrowed",
            agent_doc_turn::closeout_signal::PARTIAL_CLOSEOUT_GUARD_SUPPRESS_MARKER
        ),
    ])
}

pub fn gated_phase_split_guard_result(file: &str, flagged: &[String]) -> GuardResult {
    let ids = hash_refs(flagged);
    let add_after_hint = flagged
        .first()
        .map(|id| format!("--backlog-add-after {id} \"<child-id>=<one phase scope>\""))
        .unwrap_or_default();

    GuardResult::Warn(vec![
        format!(
            "[session-check] warn: kept-open tracked item {ids} enumerates multiple gated/remaining phases in its body but does not break them out into discrete child backlog IDs — the deferred phases are not independently trackable or queueable"
        ),
        format!(
            "[session-check] hint: split each gated phase into its own child id (e.g. `agent-doc write {file} {add_after_hint} --pending-only --commit`), keeping the parent as context, or add `{}` if the phases are intentionally one unit",
            agent_doc_turn::closeout_signal::GATED_PHASE_SPLIT_GUARD_SUPPRESS_MARKER
        ),
    ])
}

pub fn queue_audit_partial_completion_guard_result() -> GuardResult {
    GuardResult::Warn(vec![
        "[session-check] warn: this queue-completion audit reports the queue as not complete while also citing several completed substeps, but never classifies any row as partially complete — meaningful partial progress is collapsed into \"none complete\"".to_string(),
        format!(
            "[session-check] hint: classify each queue row as complete / partially complete / not-started, naming the completed substeps and the exact remaining condition for partial rows; recommend splitting a row with multiple gateable phases. Add `{}` if the all-or-none framing is intentional.",
            agent_doc_turn::closeout_signal::QUEUE_AUDIT_GUARD_SUPPRESS_MARKER
        ),
    ])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialStagingCloseoutGuardFinding {
    pub repo: String,
    pub committed_paths: Vec<String>,
    pub dirty_paths: Vec<String>,
    pub literals: Vec<String>,
}

pub fn partial_staging_closeout_guard_result(
    findings: &[PartialStagingCloseoutGuardFinding],
) -> GuardResult {
    if findings.is_empty() {
        return GuardResult::None;
    }

    let mut lines = Vec::new();
    for finding in findings.iter().take(3) {
        lines.push(format!(
            "[session-check] warn: possible partial staging closeout in {} — latest commit changed {}, but tracked uncommitted companion changes remain in {} with overlapping changed string literal(s): {}.",
            finding.repo,
            preview_items(&finding.committed_paths, 4),
            preview_items(&finding.dirty_paths, 4),
            preview_items(&finding.literals, 3)
        ));
    }
    if findings.len() > 3 {
        lines.push(format!(
            "[session-check] warn: {} additional partial staging candidate(s) omitted.",
            findings.len() - 3
        ));
    }
    lines.push(
        "[session-check] hint: commit the companion changes, revert them, or rerun verification against the committed tree before reporting CI-ready closeout."
            .to_string(),
    );
    GuardResult::Warn(lines)
}

fn preview_items(items: &[String], limit: usize) -> String {
    let mut preview = items
        .iter()
        .take(limit)
        .map(|item| format!("`{item}`"))
        .collect::<Vec<_>>();
    if items.len() > limit {
        preview.push(format!("...(+{})", items.len() - limit));
    }
    preview.join(", ")
}

pub fn queue_head_removal_guard_result(
    file: &str,
    lost: &[String],
    mode: PendingCaptureGuardMode,
) -> GuardResult {
    let ids = hash_refs(lost);
    let warn_line = format!(
        "[session-check] warn: runnable agent:queue head(s) {ids} were removed from the committed queue but their backlog item(s) are still open in agent:backlog, and the cycle never consumed, completed, gated, or reaped them — unrun queue work was silently dropped"
    );
    // GH #129: this guard only fires on a committed (closed) cycle, so there is
    // no response to re-commit — and the repair must stay legal when no cycle
    // contract exists (a refused preflight admission forbids a response write
    // and any hand edit of the document). Every command named here is a
    // binary-owned tracked-work repair that needs no admitted cycle.
    let id_args = lost.join(" ");
    let repair = queue_head_removal_repair(file, &id_args);

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!("[session-check] hint: {repair} (see #queue-clear-unrun-items)"),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: {repair} (see #queue-clear-unrun-items)",
            warn_line.replacen("[session-check] warn:", "[session-check] INTERRUPTED:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

/// The repair commands the `#queue-clear-unrun-items` finding names (GH #129).
///
/// Each one is a binary-owned tracked-work command that runs without an
/// admitted cycle, so the hint stays executable after a preflight admission
/// refusal. Nothing here asks for `agent-doc write --commit`, a hand edit of
/// `agent:queue`, or a response marker.
pub fn queue_head_removal_repair_commands(file: &str, id_args: &str) -> [String; 3] {
    [
        format!("agent-doc backlog {file} requeue {id_args}"),
        format!("agent-doc backlog {file} done <id>"),
        format!("agent-doc backlog {file} keep-unqueued {id_args}"),
    ]
}

fn queue_head_removal_repair(file: &str, id_args: &str) -> String {
    let [requeue, done, keep] = queue_head_removal_repair_commands(file, id_args);
    format!(
        "restore the dropped head(s) with `{requeue}`, resolve an id whose work is finished with `{done}`, or, if the operator removed the head(s) on purpose, accept that with `{keep}`; then re-run `agent-doc session-check {file}`. These are binary-owned repairs that need no admitted cycle, so they are permitted even after a refused preflight admission; nothing is re-committed afterwards, because this cycle is already committed"
    )
}

pub fn free_text_queue_marker_residue_result(file: &str) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] INTERRUPTED: {file} contains `<!-- no-free-text-queue-head-guard -->` plus a bare `###` heading, which is interrupted closeout evidence rather than committed response proof. Finish the response through `agent-doc finalize {file}` or `agent-doc write --commit {file}`, then run `agent-doc session-check {file}`. (see #directchatpb2)"
    ))
}

pub const FREE_TEXT_QUEUE_COMPLETED_RESIDUE_GUARD_PREFIX: &str =
    "[session-check] INTERRUPTED: completed free-text agent:queue head(s) ";

pub fn free_text_queue_completed_residue_result(file: &str, heads: &[String]) -> GuardResult {
    let heads_text = heads
        .iter()
        .map(|head| format!("{head:?}"))
        .collect::<Vec<_>>()
        .join("; ");
    GuardResult::Error(format!(
        "{FREE_TEXT_QUEUE_COMPLETED_RESIDUE_GUARD_PREFIX}{heads_text} are still active in the committed queue even though exchange history contains a `Queue prompt` echo proving they were already answered — completed queue residue would re-run stale work\n[session-check] hint: this cycle is already committed, so no agent action is needed or permitted: `agent-doc preflight {file}` is binary-owned (never invoke it from the model turn), do not resubmit the response, and do not strike the row by hand. The Codex Stop hook performs this terminal maintenance itself; otherwise the next `agent-doc {file}` admission strikes the answered head in preflight's binary-owned queue maintenance (and repair parks a retained replay of an already-committed answer instead of refusing on it). If this check followed a refused admission, report that refusal's reason and stop. Add `<!-- no-free-text-queue-head-guard -->` only if keeping the answered row active is intentional (see #qheadresidue/#qresiduecommittedhint/#qresiduewedge/#qresiduestop)"
    ))
}

pub fn free_text_queue_head_provenance_guard_result(
    file: &str,
    unresolved: &[String],
    mode: PendingCaptureGuardMode,
) -> GuardResult {
    let heads_text = unresolved
        .iter()
        .map(|head| format!("\"{head}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let warn_line = format!(
        "[session-check] warn: free-text agent:queue head(s) {heads_text} were seen at preflight but have no committed response/echo or explicit deferral proof in the closeout — the prompt may have been silently lost"
    );
    let repair = format!(
        "either respond to the unresolved head(s) and run `agent-doc finalize {file}`, or add `<!-- no-free-text-queue-head-guard -->` if the removal was intentional"
    );
    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!("[session-check] hint: {repair} (see #lr-queue-patchback-miss)"),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: {repair} (see #lr-queue-patchback-miss)",
            warn_line.replacen("[session-check] warn:", "[session-check] INTERRUPTED:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

pub fn no_response_active_queue_head_result(
    file: &str,
    cycle_id: &str,
    live: &[String],
    mode: PendingCaptureGuardMode,
) -> GuardResult {
    let ids = hash_refs(live);
    let warn_line = format!(
        "[session-check] warn: cycle `{cycle_id}` committed without an assistant response body while runnable agent:queue head(s) {ids} remained queued and open in agent:backlog; this was a no-response repair/reap-only closeout, not a completed queue turn"
    );
    let repair = format!(
        "run `agent-doc {file}` from the owning session so the queued head is answered, or resolve an id whose work is finished with `agent-doc backlog {file} done <id>` (a binary-owned repair that needs no admitted cycle, so it is permitted even after a refused preflight admission, GH #129); gate or narrow an id with `--pending-gate`/`--pending-edit` only inside an admitted cycle's `agent-doc write --commit {file}`"
    );

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!("[session-check] hint: {repair} (see #nochange-after-stall-breadth)"),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: {repair} (see #nochange-after-stall-breadth)",
            warn_line.replacen("[session-check] warn:", "[session-check] INTERRUPTED:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

pub fn reaped_queue_head_without_response_result(
    file: &str,
    cycle_id: &str,
    lost: &[String],
    mode: PendingCaptureGuardMode,
) -> GuardResult {
    let ids = hash_refs(lost);
    let warn_line = format!(
        "[session-check] warn: cycle `{cycle_id}` reaped `do` queue-directive head(s) {ids} into agent:done without an assistant response landing in agent:exchange (no response body this cycle and no `### Re:` for the id in the exchange or a HEAD compact archive); the response record was silently lost"
    );
    let repair = format!(
        "recover the lost response by re-running `agent-doc {file}` so the directive id is answered, or restore the missing `### Re:` block through `agent-doc write --commit {file}` before closing"
    );

    match mode {
        PendingCaptureGuardMode::Warn => GuardResult::Warn(vec![
            warn_line,
            format!("[session-check] hint: {repair} (see #compact-reap-no-response-record)"),
        ]),
        PendingCaptureGuardMode::Strict => GuardResult::Error(format!(
            "{}\n[session-check] hint: {repair} (see #compact-reap-no-response-record)",
            warn_line.replacen("[session-check] warn:", "[session-check] INTERRUPTED:", 1),
        )),
        PendingCaptureGuardMode::Off => GuardResult::None,
    }
}

pub fn dropped_queue_prompt_guard_result(file: &str, still_missing: &[String]) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] INTERRUPTED: user-authored agent:queue edit(s) were dropped during an IPC content_ours merge and are missing from the visible document without being consumed: {}. Convergence overwrote a newer visible queue; re-add them to `agent:queue` and re-run `agent-doc finalize {file}` / `agent-doc write --commit {file}` so the queued work is preserved (see #queue-user-edit-overwrite).",
        still_missing.join("; "),
    ))
}

pub fn queue_response_contamination_guard_result(contaminated: &[String]) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] INTERRUPTED: agent:queue contains assistant response prose copied from a `### Re:` body, not a user prompt or `do [#id]` directive: {}. Remove the contaminating line(s) from `agent:queue` (only user prompts, `do [#id]`, `preset`/`dispatch`, or backlog-derived entries are valid queue sources) and re-run finalize (see #jb-run-agent-doc-response-queue-contamination).",
        contaminated
            .iter()
            .map(|text| format!("{text:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Free-text queue prompt candidates that appear copied from assistant response
/// prose in the same exchange body.
///
/// `#qcontamquote`: matches are anchored to the **start of a line**, not to a
/// substring anywhere in the body. Contamination is either a queue entry that
/// *is* a response line, or a malformed multiline queue entry with a response
/// line embedded in it. The original live repro enqueued
/// `- Yes. I drove the already-authenticated Google Ads browser session ...`
/// verbatim. A response that merely *mentions* a queue item mid-sentence is
/// the opposite thing, and it is what a good response does: `SKILL.md` tells
/// the agent to reconcile and quote its queue prompts. An unanchored
/// `contains` could not tell those apart, so a closeout that discussed its own
/// queue interrupted itself and named the operator's own line as
/// contamination — turning a correct response into a failed turn.
/// Blockquote echoes are already excluded upstream by
/// [`assistant_response_text`], which drops `>` lines.
pub fn queue_response_contamination_candidates(
    queue_body: &str,
    exchange_body: &str,
) -> Vec<String> {
    queue_response_contamination_candidates_since_baseline(queue_body, exchange_body, None)
}

fn captured_queue_parent_proves_waiting_metadata(
    child: &str,
    parent: &str,
    baseline_stable_ids: &std::collections::HashSet<String>,
) -> bool {
    let Some(parent_id) = agent_doc_element_queue::queue_prompt_stable_id(parent) else {
        return false;
    };
    if !baseline_stable_ids.contains(&parent_id) {
        return false;
    }
    let child = child
        .trim()
        .strip_suffix("<!-- agent-doc:waiting-metadata -->")
        .unwrap_or(child.trim())
        .trim();
    let Some(child_work) = child
        .strip_prefix("**Response:**")
        .or_else(|| child.strip_prefix("**Action:**"))
        .map(str::trim)
    else {
        return false;
    };
    let parent = parent
        .trim()
        .strip_suffix("<!-- agent-doc:waiting-item -->")
        .unwrap_or(parent.trim())
        .trim();
    let parent_work = parent
        .replacen(&format!("[#{parent_id}]"), "", 1)
        .trim()
        .to_string();
    !child_work.is_empty() && child_work == parent_work
}

fn queue_entry_indent(entry: &agent_doc_queue::document_queue::QueueEntry) -> Option<usize> {
    use agent_doc_queue::document_queue::QueueEntry;
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.indent),
        QueueEntry::Freeform(raw) => raw.lines().next().and_then(|line| {
            let indent = line.len() - line.trim_start_matches(' ').len();
            line[indent..].starts_with("- ").then_some(indent)
        }),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum WaitingParentBoundary<'a> {
    Live(&'a str),
    Completed,
}

fn waiting_parent_boundary(
    entry: &agent_doc_queue::document_queue::QueueEntry,
) -> Option<WaitingParentBoundary<'_>> {
    use agent_doc_queue::document_queue::QueueEntry;
    match entry {
        QueueEntry::Prompt(prompt) if prompt.text.contains("<!-- agent-doc:waiting-item -->") => {
            Some(WaitingParentBoundary::Live(&prompt.text))
        }
        QueueEntry::Completed(prompt)
            if prompt.text.contains("<!-- agent-doc:waiting-item -->") =>
        {
            Some(WaitingParentBoundary::Completed)
        }
        _ => None,
    }
}

fn freeform_list_item_text(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix("- ").map(str::trim)
}

/// The same contamination check with committed queue provenance. Queue rows
/// already present in the baseline are operator-authored ancestry, even when a
/// later response quotes them at the start of a prose line.
pub fn queue_response_contamination_candidates_since_baseline(
    queue_body: &str,
    exchange_body: &str,
    baseline_queue_body: Option<&str>,
) -> Vec<String> {
    queue_response_contamination_candidates_since_baseline_impl(
        queue_body,
        exchange_body,
        baseline_queue_body,
        true,
    )
}

fn queue_response_contamination_candidates_since_baseline_impl(
    queue_body: &str,
    exchange_body: &str,
    baseline_queue_body: Option<&str>,
    allow_legacy_waiting_metadata: bool,
) -> Vec<String> {
    let response_text = agent_doc_turn::closeout_signal::assistant_response_text(exchange_body);
    if response_text.trim().is_empty() {
        return Vec::new();
    }
    let normalized_queue_prompt = |text: &str| {
        let bare = agent_doc_element_queue::strip_priority_markers(text);
        agent_doc_turn::closeout_signal::normalized_prompt_for_match(&bare)
    };

    let mut baseline_prefixes = std::collections::HashSet::new();
    // Older documents can carry a durable semantic queue id while the row's
    // presentation evolves from a terse `[#id]`/`do [#id]` form into the full
    // tracked-work prompt.  Text-prefix ancestry cannot recognize that
    // migration.  The captured queue cut can: an id present in that binary-
    // owned baseline proves the row existed before the response being checked.
    //
    // Deliberately derive these ids from the baseline *queue component only*.
    // A matching Todo/backlog row, current HEAD, or response mention is not
    // provenance: accepting any of those would resurrect a row the operator
    // deleted from the queue.
    let mut baseline_stable_ids = std::collections::HashSet::new();
    if let Some(baseline) = baseline_queue_body {
        if let Ok(entries) = agent_doc_queue::document_queue::parse(baseline) {
            for entry in entries {
                let text = match entry {
                    agent_doc_queue::document_queue::QueueEntry::Prompt(prompt)
                    | agent_doc_queue::document_queue::QueueEntry::Completed(prompt) => prompt.text,
                    _ => continue,
                };
                if let Some(id) = agent_doc_element_queue::queue_prompt_stable_id(&text) {
                    baseline_stable_ids.insert(id);
                }
                let normalized = normalized_queue_prompt(&text);
                if normalized.chars().count() >= 20 {
                    baseline_prefixes.insert(normalized.chars().take(40).collect::<String>());
                }
            }
        }
        baseline_prefixes.extend(
            baseline
                .lines()
                .map(agent_doc_turn::closeout_signal::normalized_prompt_for_match)
                .filter(|line| line.chars().count() >= 20)
                .map(|line| line.chars().take(40).collect::<String>()),
        );
    }

    let mut contaminated = Vec::new();
    if let Ok(entries) = agent_doc_queue::document_queue::parse(queue_body) {
        for prompt in agent_doc_queue::document_queue::prompts(&entries) {
            let text = prompt.text.trim();
            if text.is_empty() || agent_doc_queue::queue_command::is_queue_directive_prompt(text) {
                continue;
            }
            if agent_doc_queue::queue_command::mentions_slash_command_reference(text) {
                continue;
            }
            let normalized = normalized_queue_prompt(text);
            if normalized.chars().count() < 20 {
                continue;
            }
            let needle: String = normalized.chars().take(40).collect();
            if baseline_prefixes.contains(&needle) {
                continue;
            }
            if response_text
                .lines()
                .any(|line| line.trim_start().starts_with(&needle))
            {
                contaminated.push(text.chars().take(80).collect::<String>());
            }
        }

        // Waiting metadata is intentionally Freeform, so executable `prompts`
        // cannot establish its lineage. Walk every parsed entry by index and
        // keep the structural ancestor stack. Only the nearest waiting-item
        // parent may prove a metadata mirror; an outer parent must never lend
        // provenance through a different inner waiting item.
        let mut ancestors: Vec<(usize, usize)> = Vec::new();
        for (entry_index, entry) in entries.iter().enumerate() {
            let Some(indent) = queue_entry_indent(entry) else {
                continue;
            };
            while ancestors
                .last()
                .is_some_and(|(ancestor_indent, _)| *ancestor_indent >= indent)
            {
                ancestors.pop();
            }
            let nearest_waiting_parent = ancestors
                .iter()
                .rev()
                .find_map(|(_, ancestor_index)| waiting_parent_boundary(&entries[*ancestor_index]));

            if let agent_doc_queue::document_queue::QueueEntry::Freeform(raw) = entry {
                for line in raw.lines() {
                    let Some(text) = freeform_list_item_text(line) else {
                        continue;
                    };
                    let normalized = normalized_queue_prompt(text);
                    if normalized.chars().count() < 20 {
                        continue;
                    }
                    let needle: String = normalized.chars().take(40).collect();
                    if baseline_prefixes.contains(&needle) {
                        continue;
                    }
                    let mirrors_proven_parent = allow_legacy_waiting_metadata
                        && matches!(
                            nearest_waiting_parent,
                            Some(WaitingParentBoundary::Live(parent))
                                if captured_queue_parent_proves_waiting_metadata(
                                    text,
                                    parent,
                                    &baseline_stable_ids,
                                )
                        );
                    if mirrors_proven_parent {
                        baseline_prefixes.insert(needle);
                        continue;
                    }
                    if response_text
                        .lines()
                        .map(agent_doc_turn::closeout_signal::normalized_prompt_for_match)
                        .any(|line| line.starts_with(&needle))
                    {
                        contaminated.push(text.chars().take(80).collect::<String>());
                    }
                }
            }
            ancestors.push((indent, entry_index));
        }
    }

    // A malformed visible-write projection can fuse a completed response into
    // queue freeform rather than a parseable prompt. Compare line starts in the
    // raw queue body as a fail-closed fallback; the response extractor has
    // already removed headings, comments, and blockquoted prompt echoes. A
    // balanced Obsidian list comment is deliberate inert response metadata,
    // so its hidden lines are not raw contamination candidates.
    if contaminated.is_empty() {
        let comment_ranges = agent_doc_markdown_ast::overlay::inert_list_child_ranges(queue_body);
        let mut offset = 0usize;
        let queue_line_prefixes = queue_body
            .split_inclusive('\n')
            .filter(|line| {
                let line_start = offset;
                offset += line.len();
                !comment_ranges
                    .iter()
                    .any(|&(start, end)| line_start >= start && line_start < end)
            })
            .map(agent_doc_turn::closeout_signal::normalized_prompt_for_match)
            .filter(|line| line.chars().count() >= 40)
            .map(|line| line.chars().take(40).collect::<String>())
            .collect::<std::collections::HashSet<_>>();
        if let Some(response_line) = response_text
            .lines()
            .map(agent_doc_turn::closeout_signal::normalized_prompt_for_match)
            .filter(|line| line.chars().count() >= 40)
            .find(|response_line| {
                let needle: String = response_line.chars().take(40).collect();
                queue_line_prefixes.contains(&needle) && !baseline_prefixes.contains(&needle)
            })
        {
            contaminated.push(response_line.chars().take(80).collect::<String>());
        }
    }

    contaminated
}

pub fn dropped_exchange_prompt_guard_result(file: &str, still_missing: &[String]) -> GuardResult {
    GuardResult::Error(format!(
        "[session-check] INTERRUPTED: user-authored exchange prompt(s) were dropped during an IPC content_ours merge and are missing from the committed document: {}. The cycle committed `content_ours` without these prompt-bearing line(s); re-add them to `agent:exchange` and re-run `agent-doc finalize {file}` / `agent-doc write --commit {file}` so they are answered (see #exchange-prompt-dropped-on-merge).",
        still_missing.join("; "),
    ))
}

pub const COMPLETED_PENDING_REAP_GUARD_PREFIX: &str = "[session-check] INTERRUPTED: document still contains completed tracked item(s) after closeout:";

pub fn completed_pending_reap_guard_message(refs: &str) -> String {
    format!(
        "{COMPLETED_PENDING_REAP_GUARD_PREFIX} {refs}. Re-run preflight/repair so the reap is persisted through the snapshot + commit boundary; a committing closeout also reaps them (`agent-doc write <FILE> --pending-only --commit --done <id>` reaps a checked item, #reportcompletereap)"
    )
}

pub fn snapshot_committed_guard_message(
    snapshot_len: usize,
    head_len: usize,
    side_effects: &str,
    recovery_hint: &str,
) -> String {
    format!(
        "[session-check] INTERRUPTED: cycle state is committed but the snapshot does not match HEAD in the owning repo (snapshot_len={snapshot_len}, head_len={head_len}). The response patchback is visible but was never committed{side_effects} {recovery_hint}"
    )
}

pub fn committed_without_response_body_guard_message(
    cycle_id: &str,
    last_event: &str,
    side_effects: &str,
    recovery_hint: &str,
) -> String {
    format!(
        "[session-check] INTERRUPTED: cycle committed binary-owned work this turn but no assistant `### Re:` response body is present in `agent:exchange` (cycle `{cycle_id}`, last_event `{last_event}`). The close-out response was never written into `agent:exchange`{side_effects} (#codex-queue-drain-no-response-body). {recovery_hint}"
    )
}

pub fn prompt_only_exchange_tail_guard_message(prompt: &str, file: &str) -> String {
    format!(
        "[session-check] INTERRUPTED: live exchange ends with unresolved prompt-only closeout tail and no assistant response: {prompt}. Finish the turn through `agent-doc finalize {file}` or recover the missing response with `agent-doc write --commit {file}` before reporting closeout success."
    )
}

pub fn prompt_only_exchange_tail_guard(content: &str, file: &str) -> Option<String> {
    let prompt = agent_doc_turn::exchange_tail::prompt_only_exchange_tail(content)?;
    Some(prompt_only_exchange_tail_guard_message(&prompt, file))
}

pub fn likely_direct_response_patchback_message(
    marker: &str,
    side_effects: &str,
    recovery_hint: &str,
) -> String {
    format!(
        "[session-check] INTERRUPTED: found likely direct response patchback without agent-doc cycle: {marker}{side_effects} {recovery_hint}"
    )
}

pub fn committed_head_response_missing_message(
    file: &str,
    cycle_id: &str,
    phase: CyclePhase,
    last_event: &str,
    heading: &str,
) -> String {
    format!(
        "[session-check] INTERRUPTED: cycle `{cycle_id}` is `{}` ({last_event}), but the current visible document is missing the latest committed HEAD response `{heading}`. Preserve any current operator edits, then rerun `agent-doc write --commit {file}` so realtime closeout can merge the committed response back into the visible document.",
        phase.as_str(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockedCloseoutMessage<'a> {
    pub file: &'a str,
    pub kind: &'a str,
    pub cycle_id: &'a str,
    pub phase: CyclePhase,
    pub last_event: &'a str,
    pub source: &'a str,
    pub reason: &'a str,
    pub patch_id: Option<&'a str>,
    pub recovery: Option<&'a str>,
    pub detail: Option<&'a str>,
    pub recovery_command: Option<&'a str>,
    pub editor_authority_note: &'a str,
}

pub fn blocked_closeout_message(input: BlockedCloseoutMessage<'_>) -> String {
    let patch = input
        .patch_id
        .map(|id| format!(" patch_id={id}"))
        .unwrap_or_default();
    let recovery = input
        .recovery
        .map(|value| format!(" recovery={value}"))
        .unwrap_or_default();
    let detail = input
        .detail
        .map(|value| format!(" detail={value}"))
        .unwrap_or_default();
    if input.kind == "editor_convergence_required" {
        return format!(
            "[session-check] INTERRUPTED: closeout blocked by `{}` for cycle `{}` (phase={} last_event={} source={} reason={}{}{}{}).{} The response/patch is durably retained under its original capture identity. The binary-owned supervisor will resume reconcile, editor delivery, and exact-once commit after the editor replica converges; `session-check` is status-only. Do not rerun `finalize`, run `write --commit`, kill the controller, or use `--force-disk` for this capture.",
            input.kind,
            input.cycle_id,
            input.phase.as_str(),
            input.last_event,
            input.source,
            input.reason,
            patch,
            recovery,
            detail,
            input.editor_authority_note,
        );
    }
    let retry = input
        .recovery_command
        .map(str::to_string)
        .unwrap_or_else(|| format!("agent-doc write --commit {}", input.file));
    format!(
        "[session-check] INTERRUPTED: closeout blocked by `{}` for cycle `{}` (phase={} last_event={} source={} reason={}{}{}{}).{} The response/patch is retained for editor retry; save or resolve the live editor buffer, then run `{}`. Use `{} --force-disk` only after an explicit operator decision to override the live-editor safety guard.",
        input.kind,
        input.cycle_id,
        input.phase.as_str(),
        input.last_event,
        input.source,
        input.reason,
        patch,
        recovery,
        detail,
        input.editor_authority_note,
        retry,
        retry,
    )
}

pub fn open_cycle_detail(phase: CyclePhase) -> &'static str {
    match phase {
        CyclePhase::PreflightStarted => "cycle started but no write/commit followed",
        CyclePhase::ResponseCaptured => "response was captured but no write/commit followed",
        CyclePhase::WriteApplied => "response write landed but no terminal commit followed",
        CyclePhase::Committed => "no terminal commit followed",
        CyclePhase::Abandoned => "cycle was abandoned",
    }
}

/// Stable prefix for an open preflight that still has positive owner-turn
/// liveness. It remains a fail-closed terminal-check outcome, but it is not an
/// Agent Doc defect or abandoned-closeout recovery request.
pub const SESSION_CHECK_IN_PROGRESS_PREFIX: &str = "[session-check] IN PROGRESS:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenCycleMessage<'a> {
    pub file: &'a str,
    pub cycle_id: &'a str,
    pub phase: CyclePhase,
    pub last_event: &'a str,
    pub ipc_hint: &'a str,
    /// Exact document owner pane with a fresh harness turn lease. This is
    /// positive liveness evidence, never inferred from elapsed time or another
    /// pane's project-wide marker.
    pub active_owner_pane: Option<&'a str>,
    /// `#interruptedhealgap`: whether the open cycle's captured response is
    /// visible in the current document authority. Selects the command the
    /// generic report names; see [`open_cycle_resolution`].
    pub captured_response: CapturedResponseVisibility,
    /// `#harnessquotaexhausted`: the owning pane sits idle on a harness usage
    /// limit. Holds the cause and next step, already rendered.
    pub usage_limit: Option<&'a str>,
}

/// `#interruptedhealgap`: whether an open cycle's durably captured response is
/// already visible in the current document authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturedResponseVisibility {
    /// No durable capture identifies the response body, so nothing can be
    /// compared. For `write_applied` the phase itself records that the write
    /// landed.
    NoCapture,
    /// The captured response body is materialized in the current document.
    Visible,
    /// The cycle owns a captured response the current document does not carry.
    Missing,
}

/// `#interruptedhealgap`: the sentence naming the command that closes a
/// generic open cycle.
///
/// Observed 2026-11-04 (agent-doc-bugs.md, `cycle-1793828280709`): a
/// `write_applied` cycle whose retained closeout never reached the commit
/// boundary was reported as `INTERRUPTED: ... no terminal commit followed.`
/// with no command, by both `session-check` and `repair --session-check-heal`;
/// only `agent-doc commit <FILE>` closed it. Every open phase now names its
/// resolver:
/// - `write_applied` with the response visible (or no capture to compare): the
///   write already landed, so only the binary-owned commit boundary is missing
///   — `agent-doc commit <FILE>`.
/// - `write_applied` / `response_captured` with a capture the document does
///   not carry: replay that same durable capture —
///   `agent-doc repair <FILE> --resume-capture`.
/// - `response_captured` without a capture: persist the response through
///   `agent-doc write --commit <FILE>`.
/// - `preflight_started` with no capture: nothing was captured, so the first
///   command is `agent-doc session cancel-turn <FILE>` (then `agent-doc cancel
///   <FILE>` once that run is interrupted). Finalize is named only as the
///   command not to run.
/// - `preflight_started` with a visible or missing capture: persist with
///   `agent-doc finalize <FILE>`, or `agent-doc cancel <FILE>` abandons an
///   empty preflight.
///
/// Terminal phases have nothing to resolve and return `None`.
pub fn open_cycle_resolution(
    file: &str,
    phase: CyclePhase,
    captured_response: CapturedResponseVisibility,
) -> Option<String> {
    let rerun = format!("then rerun `agent-doc session-check {file}`");
    Some(match (phase, captured_response) {
        (CyclePhase::WriteApplied, CapturedResponseVisibility::Missing)
        | (CyclePhase::ResponseCaptured, CapturedResponseVisibility::Missing)
        | (CyclePhase::ResponseCaptured, CapturedResponseVisibility::Visible) => format!(
            "To resolve it, run `agent-doc repair {file} --resume-capture` to replay the same durable capture through its closeout and commit, {rerun}."
        ),
        (CyclePhase::WriteApplied, _) => format!(
            "The response is already in the document; if the retained closeout does not commit it on its own, run `agent-doc commit {file}` to close the binary-owned commit boundary, {rerun}."
        ),
        (CyclePhase::ResponseCaptured, CapturedResponseVisibility::NoCapture) => format!(
            "To resolve it, persist the response with `agent-doc write --commit {file}`, {rerun}."
        ),
        (CyclePhase::PreflightStarted, CapturedResponseVisibility::NoCapture) => format!(
            "To resolve it, abandon the unanswered preflight with `agent-doc session cancel-turn {file}` (or `agent-doc cancel {file}` once the owning run is interrupted); do not persist a response that was never captured with `agent-doc finalize {file}`; {rerun}."
        ),
        (CyclePhase::PreflightStarted, _) => format!(
            "To resolve it, persist the turn's response with `agent-doc finalize {file}` (or `agent-doc write --commit {file}`); if no response will be written, `agent-doc cancel {file}` abandons the empty preflight; {rerun}."
        ),
        (CyclePhase::Committed | CyclePhase::Abandoned, _) => return None,
    })
}

pub fn open_cycle_message(input: OpenCycleMessage<'_>) -> String {
    // `#harnessquotaexhausted`: the proven cause outranks every generic
    // reading of the phase, including "still running" from a leftover lease.
    if let Some(usage_limit) = input.usage_limit {
        let resolution = open_cycle_resolution(input.file, input.phase, input.captured_response)
            .map(|sentence| format!(" {sentence}"))
            .unwrap_or_default();
        return format!(
            "[session-check] INTERRUPTED: cycle `{}` is still `{}` ({}) because the owning harness ran out of usage: {usage_limit}{resolution}{}",
            input.cycle_id,
            input.phase.as_str(),
            input.last_event,
            input.ipc_hint,
        );
    }
    if input.phase == CyclePhase::PreflightStarted
        && let Some(pane) = input.active_owner_pane
    {
        return format!(
            "{} cycle `{}` remains `{}` ({}) while owning pane `{}` has a fresh active-turn lease — the response turn is still running, so no response capture or terminal commit exists yet. This is not abandoned closeout evidence. Do not recover or abandon this cycle, rerun finalize/write, or restart/clear the owner from another pane. Re-run `agent-doc session-check {}` only after the owning turn reaches its terminal boundary.{}",
            SESSION_CHECK_IN_PROGRESS_PREFIX,
            input.cycle_id,
            input.phase.as_str(),
            input.last_event,
            pane,
            input.file,
            input.ipc_hint,
        );
    }
    if OpsLogEvent::DirectInvocationTimeout.is_line(input.last_event)
        || OpsLogEvent::RecursiveDirectInvocationBlocked.is_line(input.last_event)
    {
        return format!(
            "[session-check] INTERRUPTED: cycle `{}` is still `{}` ({}) — direct invocation did not reach response capture. If the owning pane is now idle but the document still reports busy, reconcile it without killing the pane via `agent-doc session status {}` (or `agent-doc session clear {}`). Otherwise retry from outside the managed pane, restart the owner with `agent-doc start {}`, or abandon the stale cycle only after confirming no response exists.{}",
            input.cycle_id,
            input.phase.as_str(),
            input.last_event,
            input.file,
            input.file,
            input.file,
            input.ipc_hint
        );
    }
    let resolution = open_cycle_resolution(input.file, input.phase, input.captured_response)
        .map(|sentence| format!(" {sentence}"))
        .unwrap_or_default();
    format!(
        "[session-check] INTERRUPTED: cycle `{}` is still `{}` ({}) — {}.{}{}",
        input.cycle_id,
        input.phase.as_str(),
        input.last_event,
        open_cycle_detail(input.phase),
        resolution,
        input.ipc_hint
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenCycleManualPatchbackMessage<'a> {
    pub file: &'a str,
    pub cycle_id: &'a str,
    pub phase: CyclePhase,
    pub last_event: &'a str,
    pub marker: &'a str,
}

pub fn open_cycle_manual_patchback_message(input: OpenCycleManualPatchbackMessage<'_>) -> String {
    format!(
        "[session-check] INTERRUPTED: cycle `{}` is still `{}` ({}) — found visible response patchback {} that is still outside the commit boundary. This looks like a manual repair that stopped before commit; finish it with `agent-doc write --commit {}` if you still have the response body, or commit the repaired document manually once the response is correct.",
        input.cycle_id,
        input.phase.as_str(),
        input.last_event,
        input.marker,
        input.file
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_head_removal_hint_names_only_repairs_legal_without_a_cycle() {
        // GH #129: the hint must stay executable when preflight refused
        // admission, which forbids a response write and any document edit.
        let lost = vec!["confirmwhethersoftwrap".to_string(), "other".to_string()];
        for mode in [
            PendingCaptureGuardMode::Warn,
            PendingCaptureGuardMode::Strict,
        ] {
            let text = match queue_head_removal_guard_result("doc.md", &lost, mode) {
                GuardResult::Warn(lines) => lines.join("\n"),
                GuardResult::Error(message) => message,
                GuardResult::None => panic!("guard must report"),
            };
            assert!(
                !text.contains("write --commit doc.md")
                    && !text.contains("re-run `agent-doc write"),
                "the hint must not prescribe a response write: {text}"
            );
            assert!(
                !text.contains("to the response"),
                "the hint must not require a response marker: {text}"
            );
            for command in
                queue_head_removal_repair_commands("doc.md", "confirmwhethersoftwrap other")
            {
                assert!(text.contains(&command), "hint names `{command}`: {text}");
            }
            assert!(text.contains("agent-doc session-check doc.md"), "{text}");
            assert!(text.contains("need no admitted cycle"), "{text}");
        }
    }

    #[test]
    fn no_response_active_queue_head_result_formats_modes() {
        let live = vec!["alpha".to_string(), "bravo".to_string()];

        let warn = no_response_active_queue_head_result(
            "task.md",
            "cycle-1",
            &live,
            PendingCaptureGuardMode::Warn,
        );
        let GuardResult::Warn(lines) = warn else {
            panic!("expected warning result");
        };
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("cycle `cycle-1` committed without an assistant response body"));
        assert!(lines[0].contains("#alpha, #bravo"));
        assert!(lines[1].contains("agent-doc write --commit task.md"));
        // GH #129: the hint must name a repair that is legal after a refused
        // preflight admission, not only a document write that the refusal forbids.
        assert!(lines[1].contains("agent-doc backlog task.md done <id>"));
        assert!(lines[1].contains("#nochange-after-stall-breadth"));

        let strict = no_response_active_queue_head_result(
            "task.md",
            "cycle-1",
            &live,
            PendingCaptureGuardMode::Strict,
        );
        let GuardResult::Error(message) = strict else {
            panic!("expected strict error result");
        };
        assert!(message.starts_with("[session-check] INTERRUPTED: cycle `cycle-1` committed"));
        assert!(message.contains("#nochange-after-stall-breadth"));

        assert_eq!(
            no_response_active_queue_head_result(
                "task.md",
                "cycle-1",
                &live,
                PendingCaptureGuardMode::Off,
            ),
            GuardResult::None
        );
    }

    #[test]
    fn pending_capture_result_builders_format_error_cases() {
        let targets = vec!["tasks/a.md".to_string(), "tasks/b.md".to_string()];
        let missing_ids = vec!["new1".to_string(), "new2".to_string()];

        assert!(matches!(
            pending_capture_missing_targets_guard_result(&targets),
            GuardResult::Error(message)
                if message.contains("required backlog capture in tasks/a.md, tasks/b.md")
        ));
        assert!(matches!(
            pending_capture_inventory_shortfall_guard_result(3, 1, &targets),
            GuardResult::Error(message)
                if message.contains("at least 3 distinct issue(s)")
                    && message.contains("1 explicit backlog item(s)")
                    && message.contains("tasks/a.md, tasks/b.md")
        ));
        assert!(matches!(
            pending_capture_plan_reference_shortfall_guard_result(2, 0),
            GuardResult::Error(message)
                if message.contains("at least 2 explicit plan reference(s)")
                    && message.contains("cited 0 existing plan path(s)")
        ));
        assert!(matches!(
            pending_capture_missing_promised_ids_guard_result(&missing_ids, &targets),
            GuardResult::Error(message)
                if message.contains("new1, new2") && message.contains("tasks/a.md, tasks/b.md")
        ));
        assert!(matches!(
            pending_capture_required_no_mutations_guard_result(),
            GuardResult::Error(message)
                if message.contains("recorded no backlog mutations")
        ));
    }

    #[test]
    fn pending_capture_recommendations_result_formats_modes() {
        let warn = pending_capture_recommendations_guard_result(4, PendingCaptureGuardMode::Warn);
        let GuardResult::Warn(lines) = warn else {
            panic!("expected warning result");
        };
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("~4 recommendation-like items"));
        assert!(lines[1].contains("consider adding pending items"));

        let strict =
            pending_capture_recommendations_guard_result(2, PendingCaptureGuardMode::Strict);
        assert!(matches!(
            strict,
            GuardResult::Error(message)
                if message.starts_with("[session-check] error: response contains ~2")
                    && message.contains("set pending_capture_guard = \"warn\"")
        ));

        assert_eq!(
            pending_capture_recommendations_guard_result(2, PendingCaptureGuardMode::Off),
            GuardResult::None
        );
    }

    #[test]
    fn reaped_queue_head_without_response_result_formats_modes() {
        let lost = vec!["charlie".to_string()];

        let warn = reaped_queue_head_without_response_result(
            "task.md",
            "cycle-2",
            &lost,
            PendingCaptureGuardMode::Warn,
        );
        let GuardResult::Warn(lines) = warn else {
            panic!("expected warning result");
        };
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("cycle `cycle-2` reaped `do` queue-directive head(s) #charlie"));
        assert!(lines[0].contains("the response record was silently lost"));
        assert!(lines[1].contains("agent-doc write --commit task.md"));
        assert!(lines[1].contains("#compact-reap-no-response-record"));

        let strict = reaped_queue_head_without_response_result(
            "task.md",
            "cycle-2",
            &lost,
            PendingCaptureGuardMode::Strict,
        );
        let GuardResult::Error(message) = strict else {
            panic!("expected strict error result");
        };
        assert!(message.starts_with("[session-check] INTERRUPTED: cycle `cycle-2` reaped `do`"));
        assert!(message.contains("#compact-reap-no-response-record"));

        assert_eq!(
            reaped_queue_head_without_response_result(
                "task.md",
                "cycle-2",
                &lost,
                PendingCaptureGuardMode::Off,
            ),
            GuardResult::None
        );
    }

    #[test]
    fn editor_convergence_message_is_binary_owned_and_status_only() {
        let message = blocked_closeout_message(BlockedCloseoutMessage {
            file: "task.md",
            kind: "editor_convergence_required",
            cycle_id: "cycle-1",
            phase: CyclePhase::WriteApplied,
            last_event: "write_applied",
            source: "write",
            reason: "live buffer differs",
            patch_id: Some("patch-7"),
            recovery: Some("retry"),
            detail: Some("needs save"),
            recovery_command: None,
            editor_authority_note: " Live editor `jb` lacks capability.",
        });

        assert!(message.contains("closeout blocked by `editor_convergence_required`"));
        assert!(message.contains("phase=write_applied"));
        assert!(message.contains("patch_id=patch-7 recovery=retry detail=needs save"));
        assert!(message.contains("Live editor `jb` lacks capability."));
        assert!(message.contains("binary-owned supervisor"));
        assert!(message.contains("`session-check` is status-only"));
        assert!(message.contains("Do not rerun `finalize`"));
        assert!(!message.contains("then run `agent-doc write --commit"));
    }

    #[test]
    fn queue_response_contamination_candidates_flags_response_prose() {
        let prose = "Yes. I drove the already-authenticated Google Ads browser session with chromium-bridge to demote the campaign.";
        let queue = format!("- do [#nbsearch]\n- {prose}\n");
        let exchange = format!("### Re: #gads106demote\n\n{prose}\n");

        assert_eq!(
            queue_response_contamination_candidates(&queue, &exchange),
            vec![
                "Yes. I drove the already-authenticated Google Ads browser session with chromium-"
                    .to_string()
            ]
        );
    }

    #[test]
    fn queue_response_contamination_ignores_reserved_response_details() {
        let prose =
            "Verification: reproduced the sampleorders Codex stop-hook shape without drift.";
        let exchange = format!("### Re: deploy — gpt-5\n\n{prose}\n");
        let queue = format!(
            "- ~~do [#seopdp] deploy product page~~ — auto-struck: response: [#r-0123456789ab]\n  - <details data-agent-doc-response-id=\"r-0123456789ab\">\n    <summary>Response</summary>\n    \n    ### Re: deploy — gpt-5\n\n    {prose}\n    </details>\n- do [#smoke] verify checkout\n"
        );
        assert!(
            queue_response_contamination_candidates(&queue, &exchange).is_empty(),
            "the reserved GFM response child must not look like synthesized queue work"
        );
    }

    #[test]
    fn queue_response_contamination_ignores_a_response_that_discusses_its_queue() {
        // #qcontamquote: this is the operator's OWN queue line, and the
        // response says what is happening to it. Reconciling and naming queue
        // prompts is what SKILL.md asks for; it must not read as the agent
        // having enqueued its own prose. Live false positive, 2026-08-08.
        let operator_line = "tmux pane auto-sync is still extremely slow when switching from lazily.md to agent-doc-bugs2.md. Fix it.";
        let queue = format!("- do [#runfilesubmit]\n- {operator_line}\n");
        let exchange = concat!(
            "### Re: shipping\n",
            "\n",
            "A concurrent session is mid-edit on the sync path — that looks like the queued ",
            "\"tmux pane auto-sync is still extremely slow when switching from lazily.md to ",
            "agent-doc-bugs2.md\" item, so I left it alone.\n",
        );

        assert!(
            queue_response_contamination_candidates(&queue, exchange).is_empty(),
            "a mid-sentence mention of a queue item is not contamination"
        );
    }

    #[test]
    fn queue_response_contamination_still_flags_a_leading_copy_of_a_queue_line() {
        // The anchoring must not become a loophole: a response *paragraph*
        // that begins with the queue text is still the copied-prose shape.
        let prose = "The supervisor kept reinjecting the trigger until the pane wedged completely.";
        let queue = format!("- {prose}\n");
        let exchange = format!("### Re: something\n\n{prose} I fixed it.\n");

        assert_eq!(
            queue_response_contamination_candidates(&queue, &exchange),
            vec![prose.chars().take(80).collect::<String>()]
        );
    }

    #[test]
    fn queue_response_contamination_flags_response_embedded_in_multiline_prompt() {
        let response =
            "Done — all 9 child stories now have concrete implementation notes and RICE scores.";
        let queue = format!(
            "- Assume the PRs are reviewed.> **Queue prompt:** Assume the PRs are reviewed.\n\n### Re: HAVN-587 story descriptions + RICE\n\n{response}\n"
        );
        let exchange = format!("### Re: HAVN-587 story descriptions + RICE\n\n{response}\n");

        assert_eq!(
            queue_response_contamination_candidates(&queue, &exchange),
            vec![response.chars().take(80).collect::<String>()]
        );
    }

    #[test]
    fn queue_response_contamination_candidates_skips_directives_short_text_and_slash_references() {
        let exchange = concat!(
            "### Re: clear opt-in\n\n",
            "JB Run Agent Doc /clear opt-in should pre-emptively run /clear at the configured threshold.\n",
            "Short prompt.\n",
            "Done with the implementation.\n",
        );
        let queue = concat!(
            "- do [#nbsearch]\n",
            "- short prompt\n",
            "- JB Run Agent Doc /clear opt-in should pre-emptively run /clear when the context threshold is exceeded\n",
        );

        assert!(queue_response_contamination_candidates(queue, exchange).is_empty());
    }

    #[test]
    fn queue_response_contamination_candidates_ignores_blockquoted_prompt_echo() {
        let head = "The backlog has not been updating with the queue progress. Some queue items remain uncommitted over several runs.";
        let exchange = format!(
            concat!(
                "### Re: Backlog freshness\n\n",
                "> **Queue prompt:**\n>\n> {head}\n\n",
                "Diagnosed the freshness symptom.\n",
            ),
            head = head
        );
        let queue = format!("- {head}\n");

        assert!(queue_response_contamination_candidates(&queue, &exchange).is_empty());
    }

    #[test]
    fn queue_response_contamination_ignores_preexisting_operator_context_ancestry() {
        let parent = "If I have a long list of agent:run items, it is difficult to see what was worked on recently.";
        let baseline =
            format!("- ⚠️ {parent}\n  - Add timestamp and numeric recency affordances.\n");
        let queue = format!("- {parent}\n");
        let exchange =
            format!("### Re: recent-run affordance\n\n{parent} The audit is complete.\n");

        assert_eq!(
            queue_response_contamination_candidates(&queue, &exchange),
            vec![parent.chars().take(80).collect::<String>()],
            "without provenance this is indistinguishable from copied response prose"
        );
        assert!(
            queue_response_contamination_candidates_since_baseline(
                &queue,
                &exchange,
                Some(&baseline),
            )
            .is_empty(),
            "an operator-authored parent already in the committed queue is not contamination"
        );
    }

    #[test]
    fn queue_response_contamination_accepts_legacy_stable_id_ancestry() {
        let work = "Run the real Coder workspace smoke and update the editor status cell.";
        let baseline = "- 📥 [#vscodecodersmoke]\n";
        let baseline_ids = std::collections::HashSet::from(["vscodecodersmoke".to_string()]);
        let parent = format!("[#vscodecodersmoke] {work} <!-- agent-doc:waiting-item -->");
        let child = format!("**Response:** {work} <!-- agent-doc:waiting-metadata -->");
        assert!(captured_queue_parent_proves_waiting_metadata(
            &child,
            &parent,
            &baseline_ids,
        ));
        let queue = format!("- {parent}\n  - {child}\n");
        let exchange = format!("### Re: smoke result\n\n**Response:** {work}\n");

        let without_fallback = queue_response_contamination_candidates_since_baseline_impl(
            &queue,
            &exchange,
            Some(baseline),
            false,
        );
        assert_eq!(
            without_fallback,
            vec![child.chars().take(80).collect::<String>()],
            "the exact live Freeform candidate must be contaminated before legacy recovery"
        );
        assert!(
            queue_response_contamination_candidates_since_baseline(
                &queue,
                &exchange,
                Some(baseline),
            )
            .is_empty(),
            "the captured parent id plus an exact binary-owned metadata mirror proves legacy ancestry"
        );
    }

    #[test]
    fn queue_response_contamination_rejects_stable_id_after_queue_deletion() {
        let work = "Run the real Coder workspace smoke and update the editor status cell.";
        let child = format!("**Response:** {work} <!-- agent-doc:waiting-metadata -->");
        let parent = format!("[#vscodecodersmoke] {work} <!-- agent-doc:waiting-item -->");
        // A tracked-work/Todo mention outside the captured queue component is
        // not provenance. This models deletion while Todo lineage remains.
        let baseline_ids = std::collections::HashSet::from(["other-work".to_string()]);
        assert!(
            !captured_queue_parent_proves_waiting_metadata(&child, &parent, &baseline_ids,),
            "a stable id absent from the captured queue must fail closed"
        );
        let queue = format!("- {parent}\n  - {child}\n");
        let exchange = format!("### Re: smoke result\n\n**Response:** {work}\n");
        let baseline_after_deletion = "- [#other-work] Preserve unrelated queue work.\n";
        assert_eq!(
            queue_response_contamination_candidates_since_baseline(
                &queue,
                &exchange,
                Some(baseline_after_deletion),
            ),
            vec![child.chars().take(80).collect::<String>()],
        );
    }

    #[test]
    fn queue_response_contamination_does_not_borrow_outer_waiting_parent() {
        let outer_work = "Run the real Coder workspace smoke and update the editor status cell.";
        let inner_work = "Provide a real Coder workspace path before running that smoke test.";
        let child = format!("**Response:** {outer_work} <!-- agent-doc:waiting-metadata -->");
        let queue = format!(
            "- [#vscodecodersmoke] {outer_work} <!-- agent-doc:waiting-item -->\n  - [#workspace-request] {inner_work} <!-- agent-doc:waiting-item -->\n    - {child}\n"
        );
        let baseline = "- [#vscodecodersmoke]\n  - [#workspace-request]\n";
        let exchange = format!("### Re: smoke result\n\n**Response:** {outer_work}\n");

        assert_eq!(
            queue_response_contamination_candidates_since_baseline(
                &queue,
                &exchange,
                Some(baseline),
            ),
            vec![child.chars().take(80).collect::<String>()],
            "an identical leaf under a different nearest waiting parent must fail closed"
        );
    }

    #[test]
    fn queue_response_contamination_completed_inner_waiting_parent_is_boundary() {
        let outer_work = "Run the real Coder workspace smoke and update the editor status cell.";
        let inner_work = "Provide a real Coder workspace path before running that smoke test.";
        let child = format!("**Response:** {outer_work} <!-- agent-doc:waiting-metadata -->");
        let queue = format!(
            "- [#vscodecodersmoke] {outer_work} <!-- agent-doc:waiting-item -->\n  - ~~[#workspace-request] {inner_work} <!-- agent-doc:waiting-item -->~~\n    - {child}\n"
        );
        let baseline = "- [#vscodecodersmoke]\n  - [#workspace-request]\n";
        let exchange = format!("### Re: smoke result\n\n**Response:** {outer_work}\n");

        assert_eq!(
            queue_response_contamination_candidates_since_baseline(
                &queue,
                &exchange,
                Some(baseline),
            ),
            vec![child.chars().take(80).collect::<String>()],
            "a struck inner waiting item remains an ancestry boundary and blocks outer proof"
        );
    }

    #[test]
    fn partial_closeout_state_guard_result_formats_candidates() {
        let candidates = vec!["nstep2".to_string(), "deploy7".to_string()];

        let GuardResult::Warn(lines) = partial_closeout_state_guard_result(&candidates) else {
            panic!("expected warning result");
        };

        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("#nstep2, #deploy7"));
        assert!(lines[0].contains("partial `do [#id]` closeout"));
        assert!(lines[1].contains(
            "--backlog-edit \"nstep2=<remaining next-phase scope>\" --backlog-edit \"deploy7=<remaining next-phase scope>\""
        ));
        assert!(
            lines[1]
                .contains(agent_doc_turn::closeout_signal::PARTIAL_CLOSEOUT_GUARD_SUPPRESS_MARKER)
        );
        assert_eq!(partial_closeout_state_guard_result(&[]), GuardResult::None);
    }

    #[test]
    fn partial_staging_closeout_guard_result_formats_previews_and_omissions() {
        let first = PartialStagingCloseoutGuardFinding {
            repo: "/repo/one".to_string(),
            committed_paths: vec![
                "src/render.rs".to_string(),
                "src/lib.rs".to_string(),
                "src/view.rs".to_string(),
                "src/model.rs".to_string(),
                "src/extra.rs".to_string(),
            ],
            dirty_paths: vec!["tests/render_test.rs".to_string()],
            literals: vec![
                "new queue output".to_string(),
                "alt output".to_string(),
                "third output".to_string(),
                "fourth output".to_string(),
            ],
        };
        let extra = PartialStagingCloseoutGuardFinding {
            repo: "/repo/extra".to_string(),
            committed_paths: vec!["src/a.rs".to_string()],
            dirty_paths: vec!["tests/a_test.rs".to_string()],
            literals: vec!["same literal".to_string()],
        };
        let findings = vec![first, extra.clone(), extra.clone(), extra];

        let GuardResult::Warn(lines) = partial_staging_closeout_guard_result(&findings) else {
            panic!("expected warning result");
        };

        assert_eq!(lines.len(), 5);
        assert!(lines[0].contains("possible partial staging closeout in /repo/one"));
        assert!(
            lines[0]
                .contains("`src/render.rs`, `src/lib.rs`, `src/view.rs`, `src/model.rs`, ...(+1)")
        );
        assert!(lines[0].contains("`tests/render_test.rs`"));
        assert!(lines[0].contains("`new queue output`, `alt output`, `third output`, ...(+1)"));
        assert!(
            lines[3].contains(
                "[session-check] warn: 1 additional partial staging candidate(s) omitted."
            )
        );
        assert!(lines[4].contains("commit the companion changes"));
        assert_eq!(
            partial_staging_closeout_guard_result(&[]),
            GuardResult::None
        );
    }

    #[test]
    fn blocked_closeout_message_honors_recovery_command() {
        let message = blocked_closeout_message(BlockedCloseoutMessage {
            file: "task.md",
            kind: "merge_blocked",
            cycle_id: "cycle-2",
            phase: CyclePhase::ResponseCaptured,
            last_event: "capture",
            source: "merge",
            reason: "conflict",
            patch_id: None,
            recovery: None,
            detail: None,
            recovery_command: Some("agent-doc write --commit task.md --retry-patch patch-9"),
            editor_authority_note: "",
        });

        assert!(message.contains("run `agent-doc write --commit task.md --retry-patch patch-9`"));
        assert!(
            message.contains(
                "Use `agent-doc write --commit task.md --retry-patch patch-9 --force-disk`"
            )
        );
        assert!(!message.contains("patch_id="));
    }

    #[test]
    fn open_cycle_message_names_the_usage_limit_over_a_leftover_lease() {
        let message = open_cycle_message(OpenCycleMessage {
            file: "plan.md",
            cycle_id: "cycle-1793918213881",
            phase: CyclePhase::PreflightStarted,
            last_event: "preflight_started",
            ipc_hint: "",
            active_owner_pane: Some("%10"),
            captured_response: CapturedResponseVisibility::NoCapture,
            usage_limit: Some("Grok Build is out of usage. Wait for the limit to reset."),
        });
        assert!(
            message.starts_with("[session-check] INTERRUPTED: cycle `cycle-1793918213881`"),
            "{message}"
        );
        assert!(message.contains("ran out of usage"), "{message}");
        assert!(message.contains("Wait for the limit to reset"), "{message}");
        assert!(!message.contains("still running"), "{message}");
        assert!(message.contains("agent-doc cancel plan.md"), "{message}");
    }

    #[test]
    fn open_cycle_message_formats_direct_invocation_recovery() {
        let message = open_cycle_message(OpenCycleMessage {
            file: "doc.md",
            cycle_id: "cycle-3",
            phase: CyclePhase::PreflightStarted,
            last_event: "direct_invocation_timeout after 30s",
            ipc_hint: " ipc proof pending",
            active_owner_pane: None,
            captured_response: CapturedResponseVisibility::NoCapture,
            usage_limit: None,
        });

        assert!(message.contains("direct invocation did not reach response capture"));
        assert!(message.contains("agent-doc session status doc.md"));
        assert!(message.contains("agent-doc start doc.md"));
        assert!(message.ends_with(" ipc proof pending"));
    }

    #[test]
    fn open_cycle_message_formats_phase_detail() {
        let message = open_cycle_message(OpenCycleMessage {
            file: "doc.md",
            cycle_id: "cycle-4",
            phase: CyclePhase::ResponseCaptured,
            last_event: "capture_response",
            ipc_hint: "",
            active_owner_pane: None,
            captured_response: CapturedResponseVisibility::NoCapture,
            usage_limit: None,
        });

        assert!(message.contains("response was captured but no write/commit followed"));
    }

    /// `#interruptedhealgap`: the 2026-11-04 `cycle-1793828280709` report
    /// named no command; `agent-doc commit <FILE>` was the resolver.
    #[test]
    fn open_cycle_message_names_commit_for_a_landed_write_applied_cycle() {
        for captured_response in [
            CapturedResponseVisibility::Visible,
            CapturedResponseVisibility::NoCapture,
        ] {
            let message = open_cycle_message(OpenCycleMessage {
                file: "doc.md",
                cycle_id: "cycle-1793828280709",
                phase: CyclePhase::WriteApplied,
                last_event: "write_applied",
                ipc_hint: "",
                active_owner_pane: None,
                captured_response,
                usage_limit: None,
            });
            assert!(
                message.contains("response write landed but no terminal commit followed"),
                "the settle-window token must survive: {message}"
            );
            assert!(
                message.contains("run `agent-doc commit doc.md`"),
                "{captured_response:?}: {message}"
            );
            assert!(message.contains("rerun `agent-doc session-check doc.md`"));
        }
    }

    #[test]
    fn open_cycle_message_names_resume_capture_when_the_capture_is_not_visible() {
        for phase in [CyclePhase::WriteApplied, CyclePhase::ResponseCaptured] {
            let message = open_cycle_message(OpenCycleMessage {
                file: "doc.md",
                cycle_id: "cycle-6",
                phase,
                last_event: phase.as_str(),
                ipc_hint: "",
                active_owner_pane: None,
                captured_response: CapturedResponseVisibility::Missing,
                usage_limit: None,
            });
            assert!(
                message.contains("`agent-doc repair doc.md --resume-capture`"),
                "{phase:?}: {message}"
            );
            assert!(
                !message.contains("`agent-doc commit doc.md`"),
                "{phase:?}: committing would drop the captured response: {message}"
            );
        }
    }

    /// A capture-less preflight has no response to finalize. The first
    /// `agent-doc` invocation must be the cancel that can actually abandon it,
    /// or `recovery_command` extracts `agent-doc finalize` and then tells the
    /// operator not to run it.
    #[test]
    fn unanswered_preflight_resolution_leads_with_session_cancel_turn() {
        let sentence = open_cycle_resolution(
            "sdk-dev.md",
            CyclePhase::PreflightStarted,
            CapturedResponseVisibility::NoCapture,
        )
        .unwrap();
        let command =
            agent_doc_turn::closeout_recovery::short_recovery_command_from_recommendation(
                &sentence,
            )
            .unwrap();
        assert_eq!(command, "agent-doc session cancel-turn sdk-dev.md");
        assert!(
            sentence.contains("agent-doc cancel sdk-dev.md"),
            "{sentence}"
        );
        let visible = open_cycle_resolution(
            "sdk-dev.md",
            CyclePhase::PreflightStarted,
            CapturedResponseVisibility::Visible,
        )
        .unwrap();
        assert!(
            visible.starts_with(
                "To resolve it, persist the turn's response with `agent-doc finalize sdk-dev.md`"
            ),
            "{visible}"
        );
    }

    /// Every open phase names a resolver; terminal phases have none.
    #[test]
    fn every_open_phase_names_an_agent_doc_resolver() {
        for phase in [
            CyclePhase::PreflightStarted,
            CyclePhase::ResponseCaptured,
            CyclePhase::WriteApplied,
            CyclePhase::Committed,
            CyclePhase::Abandoned,
        ] {
            for captured_response in [
                CapturedResponseVisibility::NoCapture,
                CapturedResponseVisibility::Visible,
                CapturedResponseVisibility::Missing,
            ] {
                let resolution = open_cycle_resolution("doc.md", phase, captured_response);
                assert_eq!(
                    resolution.is_some(),
                    phase.is_open(),
                    "{phase:?}/{captured_response:?}: {resolution:?}"
                );
                if let Some(sentence) = resolution {
                    assert!(
                        sentence.contains("`agent-doc ") && sentence.contains(" doc.md"),
                        "{phase:?}/{captured_response:?}: {sentence}"
                    );
                }
            }
        }
    }

    #[test]
    fn open_cycle_message_distinguishes_active_preflight_owner() {
        let message = open_cycle_message(OpenCycleMessage {
            file: "doc.md",
            cycle_id: "cycle-live",
            phase: CyclePhase::PreflightStarted,
            last_event: "preflight_started",
            ipc_hint: "",
            active_owner_pane: Some("%152"),
            captured_response: CapturedResponseVisibility::NoCapture,
            usage_limit: None,
        });

        assert!(message.starts_with("[session-check] IN PROGRESS:"));
        assert!(message.contains("owning pane `%152`"));
        assert!(message.contains("response turn is still running"));
        assert!(message.contains("Do not recover or abandon this cycle"));
        assert!(!message.contains("cycle started but no write/commit followed"));
    }

    #[test]
    fn open_cycle_manual_patchback_message_formats_recovery() {
        let message = open_cycle_manual_patchback_message(OpenCycleManualPatchbackMessage {
            file: "doc.md",
            cycle_id: "cycle-5",
            phase: CyclePhase::PreflightStarted,
            last_event: "preflight_diff_start",
            marker: "### Re: answer",
        });

        assert!(message.contains("found visible response patchback ### Re: answer"));
        assert!(message.contains("agent-doc write --commit doc.md"));
    }

    #[test]
    fn extracted_session_check_messages_format_context() {
        let prompt_message = prompt_only_exchange_tail_guard_message("please continue", "doc.md");
        assert!(prompt_message.contains("unresolved prompt-only closeout tail"));
        assert!(prompt_message.contains("agent-doc finalize doc.md"));

        let patchback_message = likely_direct_response_patchback_message(
            "### Re: answer",
            "; tracked side-effect edits: src/lib.rs",
            "Recovery [retry]: agent-doc write --commit doc.md.",
        );
        assert!(patchback_message.contains("### Re: answer; tracked side-effect edits"));
        assert!(patchback_message.contains("Recovery [retry]"));

        let missing_message = committed_head_response_missing_message(
            "doc.md",
            "cycle-1",
            CyclePhase::Committed,
            "commit_success",
            "### Re: latest",
        );
        assert!(missing_message.contains("cycle `cycle-1` is `committed`"));
        assert!(missing_message.contains("missing the latest committed HEAD response"));
        assert!(missing_message.contains("agent-doc write --commit doc.md"));

        let GuardResult::Error(residue_message) = free_text_queue_completed_residue_result(
            "doc.md",
            &["answered queue head".to_string()],
        ) else {
            panic!("completed queue residue must interrupt session-check");
        };
        // `#qresiduewedge`: the hint names only what an agent whose admission
        // was refused may still do. `agent-doc preflight` is binary-owned
        // (`#preflightinbinary`) and pane-authority bound, so naming it as the
        // repair left the committed residue unreachable for every actor.
        assert!(
            !residue_message.contains("run `agent-doc preflight"),
            "the hint must never prescribe a model-run preflight: {residue_message}"
        );
        assert!(
            residue_message
                .contains("`agent-doc preflight doc.md` is binary-owned (never invoke it")
        );
        assert!(!residue_message.contains("run `agent-doc commit"));
        assert!(!residue_message.contains("agent-doc write --commit doc.md"));
        assert!(residue_message.contains("do not resubmit the response"));
        assert!(residue_message.contains("Codex Stop hook performs this terminal maintenance"));
        assert!(residue_message.contains("next `agent-doc doc.md` admission strikes"));
        assert!(residue_message.contains("refused admission, report that refusal's reason"));
        assert!(residue_message.contains("#qresiduecommittedhint"));
        assert!(residue_message.contains("#qresiduewedge"));
        assert!(residue_message.contains("#qresiduestop"));
    }

    #[test]
    fn prompt_only_exchange_tail_guard_detects_unanswered_tail() {
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n",
            "do [#next]\n",
            "<!-- /agent:exchange -->\n",
        );

        let message = prompt_only_exchange_tail_guard(content, "doc.md")
            .expect("prompt-only tail should interrupt session-check");

        assert!(message.contains("do [#next]"), "{message}");
        assert!(message.contains("agent-doc finalize doc.md"), "{message}");
    }
}
