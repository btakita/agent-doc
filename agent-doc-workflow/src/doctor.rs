//! Pure workflow doctor policy.
//!
//! Orchestration gathers logs and other evidence. This module owns the durable
//! doctor schema and classification rules that turn raw workflow evidence into
//! stable invariant outcomes.

use serde::{Deserialize, Serialize};
use std::{fmt::Write as _, path::Path};

use agent_doc_turn::op_log::OpsLogEvent;

use crate::invariants::{
    RemediationAction, WorkflowInvariant, WorkflowInvariantCatalog, WorkflowInvariantId,
};

pub const WORKFLOW_DOCTOR_SCHEMA_VERSION: u8 = 2;

/// `agent-doc doctor` process exit status for an overall `ok` outcome.
pub const WORKFLOW_DOCTOR_EXIT_OK: u8 = 0;
/// Exit status for an overall `recoverable` outcome: a catalog-safe repair
/// command exists (`agent-doc autofix <FILE> --apply` or the printed `repair:`).
pub const WORKFLOW_DOCTOR_EXIT_RECOVERABLE: u8 = 3;
/// Exit status for an overall `operator` outcome: a person must act on the
/// printed `operator:` steps.
pub const WORKFLOW_DOCTOR_EXIT_OPERATOR: u8 = 4;
/// Exit status for an overall `blocked` outcome: required evidence is missing,
/// so the doctor cannot prove the workflow healthy.
pub const WORKFLOW_DOCTOR_EXIT_BLOCKED: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowDoctorOutcome {
    Ok,
    Recoverable,
    Operator,
    Blocked,
}

impl WorkflowDoctorOutcome {
    fn rank(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Recoverable => 1,
            Self::Operator => 2,
            Self::Blocked => 3,
        }
    }

    /// Process exit status that reports this outcome (`agent-doc doctor`).
    ///
    /// Each non-`ok` outcome has its own status, ordered by severity, so a
    /// script or CI job can branch on it without parsing the report. The
    /// statuses avoid `1` (a doctor that failed to run: unreadable file, bad
    /// `--preflight-json`) and `2` (clap usage errors), so a diagnosis is never
    /// confused with a crash.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Ok => WORKFLOW_DOCTOR_EXIT_OK,
            Self::Recoverable => WORKFLOW_DOCTOR_EXIT_RECOVERABLE,
            Self::Operator => WORKFLOW_DOCTOR_EXIT_OPERATOR,
            Self::Blocked => WORKFLOW_DOCTOR_EXIT_BLOCKED,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Recoverable => "recoverable",
            Self::Operator => "operator",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDoctorReport {
    pub schema_version: u8,
    pub file: String,
    pub outcome: WorkflowDoctorOutcome,
    pub catalog_contract_version: String,
    pub facts: WorkflowDoctorFacts,
    pub results: Vec<WorkflowInvariantResult>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowDoctorFacts {
    pub project_root: Option<String>,
    pub document_hash: Option<String>,
    pub preflight: PreflightDoctorFacts,
    pub session_check: SessionCheckDoctorFacts,
    pub cycle_state: CycleStateDoctorFacts,
    pub ops_log: OpsLogDoctorFacts,
    pub actor: ActorDoctorFacts,
    pub git: GitDoctorFacts,
    pub editor: EditorDoctorFacts,
    /// Facts read from the session document itself. These let doctor prove that
    /// a document has no queue (and therefore no continuation obligation)
    /// without requiring a captured preflight JSON.
    #[serde(default)]
    pub document: DocumentDoctorFacts,
}

/// Facts projected from the session document content on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocumentDoctorFacts {
    /// Number of `agent:queue` components in the document. `None` when the
    /// document could not be read or its queue topology could not be parsed,
    /// which is unknown evidence, never proof of an empty queue.
    #[serde(default)]
    pub queue_component_count: Option<usize>,
    /// The structure of the authority text. `None` when the
    /// text could not be read, which is unknown evidence.
    #[serde(default)]
    pub structure: Option<DocumentStructureFacts>,
}

/// The structure of a session document's authority text, as the
/// structure-repair planner sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentStructureFacts {
    /// Where the text came from: `authority` (the editor/CRDT authority, which
    /// is the disk text when no editor is attached) or `disk`.
    pub source: String,
    /// One line per damaged span, empty when the structure is sound.
    pub damage: Vec<String>,
    /// `agent-doc repair <FILE> --restore-structure` would repair every span.
    pub repairable: bool,
    /// Why the repair refuses, with the exact span, when it does.
    pub refusal: Option<String>,
}

/// Project structure facts from the authority text and the last committed
/// text.
pub fn document_structure_facts(
    current: &str,
    committed: Option<&str>,
    source: &str,
) -> DocumentStructureFacts {
    use agent_doc_element::structure_repair::{StructureRepairPlan, plan_structure_repair};
    let (damage, repairable, refusal) = match plan_structure_repair(current, committed) {
        StructureRepairPlan::Sound => (Vec::new(), false, None),
        StructureRepairPlan::Repairable { repairs, .. } => (
            repairs.iter().map(|repair| repair.describe()).collect(),
            true,
            None,
        ),
        StructureRepairPlan::Refused { reason, span } => {
            let refusal = match span {
                Some(span) => format!("{reason} at {}", span.describe()),
                None => reason,
            };
            (vec![refusal.clone()], false, Some(refusal))
        }
    };
    DocumentStructureFacts {
        source: source.to_string(),
        damage,
        repairable,
        refusal,
    }
}

/// Project document facts from raw document content.
///
/// A parse failure (malformed component markers or an invalid queue graph) is
/// reported as unknown rather than as "no queue", so it can never manufacture a
/// healthy `queue_continuation` verdict.
pub fn document_doctor_facts_from_content(content: &str) -> DocumentDoctorFacts {
    let queue_component_count = agent_doc_queue::queue_graph::parse_document(content)
        .ok()
        .map(|(components, _)| {
            components
                .iter()
                .filter(|component| component.name == "queue")
                .count()
        });
    DocumentDoctorFacts {
        queue_component_count,
        structure: None,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreflightDoctorFacts {
    pub json_provided: bool,
    pub queue_active: Option<bool>,
    pub queue_continuation_required: Option<bool>,
    pub queue_drainable_head_count: Option<usize>,
    pub queue_prompts: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionCheckDoctorFacts {
    pub json_provided: bool,
    pub ok: Option<bool>,
    pub status: Option<String>,
    pub message: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CycleStateDoctorFacts {
    pub present: bool,
    pub cycle_id: Option<String>,
    pub phase: Option<String>,
    pub last_event: Option<String>,
    pub open: Option<bool>,
    pub capture_id: Option<String>,
    pub response_sha256: Option<String>,
    pub prompt_targets: Vec<String>,
    pub queue_task_id: Option<String>,
    pub turn_id: Option<String>,
    pub had_pending_mutations: bool,
    pub pending_done_ids: Vec<String>,
    pub pending_gated_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpsLogDoctorFacts {
    pub present: bool,
    pub scanned_lines: usize,
    pub markers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActorDoctorFacts {
    pub inspection_available: bool,
    /// The controller inspection returned an actor record for this document.
    /// An available inspection with no record means no actor generation exists
    /// yet, so nothing can be superseded.
    #[serde(default)]
    pub record_present: bool,
    pub state: Option<String>,
    pub generation: Option<u64>,
    pub pane: Option<String>,
    pub supervisor_pid: Option<u32>,
    pub controller_fresh: Option<bool>,
    pub supervisor_fresh: Option<bool>,
    pub guidance: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitDoctorFacts {
    pub snapshot_status: Option<String>,
    pub tracked_modified_paths: Vec<String>,
    pub parent_gitlink_stale: bool,
    pub parent_gitlink_path: Option<String>,
    pub parent_gitlink_parent_head: Option<String>,
    pub parent_gitlink_submodule_head: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditorDoctorFacts {
    pub lazily_current_diverges: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowInvariantResult {
    pub id: WorkflowInvariantId,
    pub title: String,
    pub outcome: WorkflowDoctorOutcome,
    pub evidence: Vec<String>,
    pub missing_fact_sources: Vec<String>,
    pub disproof_markers: Vec<String>,
    pub repair_commands: Vec<String>,
    pub operator_actions: Vec<String>,
}

impl WorkflowInvariantResult {
    fn new(invariant: &WorkflowInvariant) -> Self {
        Self {
            id: invariant.id,
            title: invariant.title.clone(),
            outcome: WorkflowDoctorOutcome::Ok,
            evidence: Vec::new(),
            missing_fact_sources: Vec::new(),
            disproof_markers: Vec::new(),
            repair_commands: Vec::new(),
            operator_actions: Vec::new(),
        }
    }

    fn blocked_missing(mut self, source: impl Into<String>, command: impl Into<String>) -> Self {
        self.outcome = WorkflowDoctorOutcome::Blocked;
        self.missing_fact_sources.push(source.into());
        self.repair_commands.push(command.into());
        self
    }

    fn recoverable(mut self, evidence: impl Into<String>, commands: Vec<String>) -> Self {
        self.outcome = WorkflowDoctorOutcome::Recoverable;
        self.evidence.push(evidence.into());
        self.repair_commands.extend(commands);
        self
    }

    fn operator(mut self, evidence: impl Into<String>, actions: Vec<String>) -> Self {
        self.outcome = WorkflowDoctorOutcome::Operator;
        self.evidence.push(evidence.into());
        self.operator_actions.extend(actions);
        self
    }

    fn ok(mut self, evidence: impl Into<String>) -> Self {
        self.outcome = WorkflowDoctorOutcome::Ok;
        self.evidence.push(evidence.into());
        self
    }
}

pub fn evaluate_catalog(
    file: &Path,
    catalog: WorkflowInvariantCatalog,
    facts: WorkflowDoctorFacts,
    warnings: Vec<String>,
) -> WorkflowDoctorReport {
    let mut results = Vec::new();
    for invariant in &catalog.invariants {
        let result = match invariant.id {
            WorkflowInvariantId::QueueContinuation => {
                evaluate_queue_continuation(invariant, &facts, file)
            }
            WorkflowInvariantId::StaleSupervisor => evaluate_stale_supervisor(invariant, &facts),
            WorkflowInvariantId::CloseoutCommit => {
                evaluate_closeout_commit(invariant, &facts, file)
            }
            WorkflowInvariantId::EditorConvergence => {
                evaluate_editor_convergence(invariant, &facts, file)
            }
            WorkflowInvariantId::GenerationRedirect => {
                evaluate_generation_redirect(invariant, &facts)
            }
            WorkflowInvariantId::ParentGitlink => evaluate_parent_gitlink(invariant, &facts),
            WorkflowInvariantId::DocumentStructure => {
                evaluate_document_structure(invariant, &facts, file)
            }
        };
        results.push(result);
    }
    let outcome = results
        .iter()
        .map(|result| result.outcome)
        .max_by_key(|outcome| outcome.rank())
        .unwrap_or(WorkflowDoctorOutcome::Ok);
    WorkflowDoctorReport {
        schema_version: WORKFLOW_DOCTOR_SCHEMA_VERSION,
        file: file.display().to_string(),
        outcome,
        catalog_contract_version: catalog.contract_version,
        facts,
        results,
        warnings,
    }
}

pub fn format_text_report(report: &WorkflowDoctorReport) -> String {
    let mut output = String::new();
    writeln!(
        &mut output,
        "workflow doctor: {} outcome={}",
        report.file,
        report.outcome.as_str()
    )
    .expect("write workflow doctor report header");
    for warning in &report.warnings {
        writeln!(&mut output, "warning: {warning}").expect("write workflow doctor warning");
    }
    for result in &report.results {
        writeln!(
            &mut output,
            "- {} outcome={} title={}",
            result.id,
            result.outcome.as_str(),
            result.title
        )
        .expect("write workflow doctor result");
        for evidence in &result.evidence {
            writeln!(&mut output, "  evidence: {evidence}")
                .expect("write workflow doctor evidence");
        }
        for missing in &result.missing_fact_sources {
            writeln!(&mut output, "  missing: {missing}")
                .expect("write workflow doctor missing fact");
        }
        for marker in &result.disproof_markers {
            writeln!(&mut output, "  disproof: {marker}")
                .expect("write workflow doctor disproof marker");
        }
        for command in &result.repair_commands {
            writeln!(&mut output, "  repair: {command}")
                .expect("write workflow doctor repair command");
        }
        for action in &result.operator_actions {
            writeln!(&mut output, "  operator: {action}")
                .expect("write workflow doctor operator action");
        }
    }
    output
}

fn evaluate_queue_continuation(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
    file: &Path,
) -> WorkflowInvariantResult {
    let result = WorkflowInvariantResult::new(invariant);
    if !facts.preflight.json_provided {
        // Fresh document: a document with no `agent:queue` component has no
        // queue to continue, so the continuation obligation is vacuously met and
        // no preflight capture is needed to prove it. Any queue component (even
        // an empty one) still requires the preflight facts.
        if facts.document.queue_component_count == Some(0) {
            return result.ok(
                "document has no agent:queue component; there is no queue continuation obligation",
            );
        }
        return result.blocked_missing(
            "preflight_json.queue_continuation_required",
            format!(
                "agent-doc preflight {} --probe > /tmp/agent-doc-preflight.json",
                file.display()
            ),
        );
    }
    match (
        facts.preflight.queue_active,
        facts.preflight.queue_continuation_required,
        facts.preflight.queue_drainable_head_count,
    ) {
        (_, Some(false), Some(count)) if count > 0 => result.recoverable(
            "preflight reports a drainable queue but queue_continuation_required=false",
            vec!["agent-doc drain-claim <FILE> && agent-doc <FILE>".to_string()],
        ),
        (Some(true), Some(false), Some(0)) => result.operator(
            "active queue has no drainable head; remaining heads are operator-only or inert",
            operator_steps(invariant),
        ),
        (_, Some(false), Some(0)) => {
            result.ok("queue continuation is not required and no drainable heads are visible")
        }
        (_, Some(true), Some(count)) if count > 0 => result.ok(format!(
            "queue continuation is required and {count} drainable head(s) are visible"
        )),
        (Some(false), _, _) => result.ok("queue is inactive"),
        _ => result.blocked_missing(
            "preflight_json.queue_continuation_required/queue_drainable_head_count",
            format!(
                "agent-doc preflight {} --probe > /tmp/agent-doc-preflight.json",
                file.display()
            ),
        ),
    }
}

fn evaluate_stale_supervisor(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
) -> WorkflowInvariantResult {
    let mut result = WorkflowInvariantResult::new(invariant);
    if has_marker(&facts.ops_log, "stale_queue_pause") {
        result
            .disproof_markers
            .push("ops.log contains legacy stale queue pause / stale host supervisor".to_string());
        return result.recoverable(
            "stale supervisor queue pause surfaced in ops log",
            safe_commands(invariant),
        );
    }
    if facts.actor.controller_fresh == Some(false) || facts.actor.supervisor_fresh == Some(false) {
        return result.recoverable(
            "controller or route-owned supervisor binary freshness is stale",
            safe_commands(invariant),
        );
    }
    if facts.actor.controller_fresh == Some(true) && facts.actor.supervisor_fresh.unwrap_or(true) {
        return result.ok("controller/supervisor freshness matches installed binary");
    }
    if !facts.actor.inspection_available {
        return result.blocked_missing(
            "actor_state.freshness",
            "agent-doc admin inspect <FILE> --json",
        );
    }
    result.ok("no stale supervisor markers found")
}

fn evaluate_closeout_commit(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
    file: &Path,
) -> WorkflowInvariantResult {
    let result = WorkflowInvariantResult::new(invariant);
    if facts.session_check.ok == Some(false) {
        return result.recoverable(
            facts
                .session_check
                .message
                .clone()
                .unwrap_or_else(|| "session-check reports interrupted closeout".to_string()),
            closeout_repair_commands(file, facts),
        );
    }
    if facts.cycle_state.open == Some(true) {
        return result.recoverable(
            format!(
                "cycle_state phase={} is still open",
                facts.cycle_state.phase.as_deref().unwrap_or("unknown")
            ),
            closeout_repair_commands(file, facts),
        );
    }
    // Fresh document: no snapshot AND no cycle state means no cycle has ever
    // run for this document, so there is no closeout to commit. Prescribing
    // `agent-doc <FILE>` there would start the first session, not recover one.
    // A missing snapshot beside existing cycle state is still recoverable.
    let never_cycled =
        facts.git.snapshot_status.as_deref() == Some("NoSnapshot") && !facts.cycle_state.present;
    if never_cycled && facts.session_check.ok == Some(true) {
        return result.ok(
            "document has no snapshot and no cycle state: no cycle has run yet, so there is no closeout to commit",
        );
    }
    if !never_cycled
        && facts.git.snapshot_status.as_deref().is_some_and(|status| {
            status.contains("SnapshotDiffersFromHead")
                || status == "NoSnapshot"
                || status == "NoHead"
        })
    {
        // `#doctorsccontra`: do NOT prescribe `session-check` here. `session-check`
        // reports `ok — commit_already_current` for a snapshot that is merely AHEAD
        // of HEAD (uncommitted queue/backlog maintenance or a committed-cycle
        // response), so doctor used to call the state recoverable and then hand the
        // operator a command that reports everything is fine and reconverges
        // nothing. The command that actually advances HEAD from the snapshot is the
        // next cycle's binary-owned step-2 commit, which is what opening a cycle
        // runs.
        return result.recoverable(
            format!(
                "snapshot git status is {} — session-check reports `ok` for a snapshot ahead of HEAD and cannot reconverge the planes",
                facts.git.snapshot_status.as_deref().unwrap_or("unknown")
            ),
            vec![format!("agent-doc {}", file.display())],
        );
    }
    if facts.session_check.ok == Some(true) {
        return result.ok("session-check reports ok and no open cycle is present");
    }
    result.blocked_missing(
        "session_check.ok",
        format!("agent-doc session-check {}", file.display()),
    )
}

fn evaluate_editor_convergence(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
    file: &Path,
) -> WorkflowInvariantResult {
    let mut result = WorkflowInvariantResult::new(invariant);
    if facts.editor.lazily_current_diverges == Some(true) {
        result
            .disproof_markers
            .push("live editor buffer diverges from disk".to_string());
        return result.recoverable(
            "the Lazily/CP live authority is ahead of its disk projection; retained intents rebase on that authority and the plugin owns native-save settlement",
            vec![format!("agent-doc session-check {}", file.display())],
        );
    }
    if has_marker(&facts.ops_log, "editor_convergence_failure") {
        result
            .disproof_markers
            .push("ops.log contains IPC/file-cache/editor convergence failure marker".to_string());
        return result.operator(
            "editor convergence failure marker found in ops log",
            operator_steps(invariant),
        );
    }
    if facts.editor.lazily_current_diverges == Some(false) {
        return result
            .ok("Lazily/CP current is converged with disk and no failure markers were found");
    }
    result.blocked_missing(
        "editor_lazily_projection",
        "open the managed document in an editor with the agent-doc plugin or rerun with --force-disk only when no live editor owns the file",
    )
}

fn evaluate_generation_redirect(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
) -> WorkflowInvariantResult {
    let mut result = WorkflowInvariantResult::new(invariant);
    if has_marker(&facts.ops_log, "stale_generation_block") {
        result
            .disproof_markers
            .push("ops.log contains stale generation dispatch block".to_string());
        return result.recoverable(
            "stale generation dispatch can retry on the current generation",
            vec!["agent-doc admin inspect <FILE> --json && agent-doc route <FILE>".to_string()],
        );
    }
    if has_marker(&facts.ops_log, "retry_on_current_generation") {
        return result.ok("ops.log records retry_on_current_generation proof");
    }
    if facts.actor.generation.is_some() {
        return result.ok("current actor generation is inspectable");
    }
    // Fresh document: the controller answered and has no actor for this
    // document, so no generation exists that could be superseded.
    if facts.actor.inspection_available && !facts.actor.record_present {
        return result.ok(
            "controller inspection found no actor registered for this document; no generation exists to be superseded",
        );
    }
    result.blocked_missing(
        "actor_state.generation",
        "agent-doc admin inspect <FILE> --json",
    )
}

fn evaluate_parent_gitlink(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
) -> WorkflowInvariantResult {
    let result = WorkflowInvariantResult::new(invariant);
    if facts.git.parent_gitlink_stale {
        let path = facts
            .git
            .parent_gitlink_path
            .as_deref()
            .unwrap_or("src/agent-doc");
        return result.recoverable(
            format!("parent gitlink for {path} differs from submodule HEAD"),
            vec![format!(
                "git add {path} && git commit -m 'agent-doc: update workflow doctor'"
            )],
        );
    }
    result.ok("parent gitlink matches submodule HEAD or document is not inside a submodule")
}

fn evaluate_document_structure(
    invariant: &WorkflowInvariant,
    facts: &WorkflowDoctorFacts,
    file: &Path,
) -> WorkflowInvariantResult {
    let mut result = WorkflowInvariantResult::new(invariant);
    let Some(structure) = facts.document.structure.as_ref() else {
        return result.blocked_missing(
            "document text",
            format!(
                "agent-doc repair {} --restore-structure --dry-run",
                file.display()
            ),
        );
    };
    if structure.damage.is_empty() {
        return result.ok(format!(
            "{} text passes the shared structural validator",
            structure.source
        ));
    }
    let repair = format!("agent-doc repair {} --restore-structure", file.display());
    if structure.repairable {
        result.evidence.extend(
            structure
                .damage
                .iter()
                .map(|damage| format!("{}: {damage}", structure.source)),
        );
        result.outcome = WorkflowDoctorOutcome::Recoverable;
        result.repair_commands.push(repair);
        return result;
    }
    let refusal = structure
        .refusal
        .clone()
        .unwrap_or_else(|| structure.damage.join("; "));
    result.operator(
        format!("{}: {refusal}", structure.source),
        vec![format!(
            "fix the named span in the editor, then rerun `{repair}`"
        )],
    )
}

fn closeout_repair_commands(file: &Path, facts: &WorkflowDoctorFacts) -> Vec<String> {
    let phase = facts.cycle_state.phase.as_deref().unwrap_or_default();
    if phase == "ResponseCaptured" || facts.cycle_state.response_sha256.is_some() {
        vec![format!("agent-doc write --commit {}", file.display())]
    } else {
        vec![
            format!("agent-doc preflight {} --probe", file.display()),
            format!("agent-doc session-check {}", file.display()),
        ]
    }
}

fn safe_commands(invariant: &WorkflowInvariant) -> Vec<String> {
    invariant
        .safe_remediation
        .iter()
        .filter_map(|step| step.command.clone())
        .collect()
}

fn operator_steps(invariant: &WorkflowInvariant) -> Vec<String> {
    invariant
        .operator_gated_remediation
        .iter()
        .map(|step| remediation_label(step.action, step.command.as_deref()))
        .collect()
}

fn remediation_label(action: RemediationAction, command: Option<&str>) -> String {
    match command {
        Some(command) => command.to_string(),
        None => format!("{action:?}"),
    }
}

fn has_marker(ops: &OpsLogDoctorFacts, marker: &str) -> bool {
    ops.markers.iter().any(|item| item == marker)
}

pub fn ops_log_facts_from_content(content: &str, limit: usize) -> OpsLogDoctorFacts {
    let lines: Vec<&str> = content.lines().rev().take(limit.max(1)).collect();
    let mut markers = Vec::new();
    for line in lines.iter().rev() {
        if let Some(marker) = classify_ops_marker(line) {
            markers.push(marker.to_string());
        }
    }
    markers.sort();
    markers.dedup();
    OpsLogDoctorFacts {
        present: true,
        scanned_lines: lines.len(),
        markers,
    }
}

pub fn classify_ops_marker(line: &str) -> Option<&'static str> {
    if line.contains("failed_stage=queue_paused")
        && (line.contains("reason=#qchurn")
            || line.contains("stale host supervisor")
            || OpsLogEvent::SupervisorBinaryStale.is_line_or_field_value(line))
    {
        return Some("stale_queue_pause");
    }
    if OpsLogEvent::SupervisorBinaryStale.is_line_or_field_value(line)
        || line.contains("stale host supervisor")
    {
        return Some("stale_supervisor");
    }
    if OpsLogEvent::RetryOnCurrentGeneration.is_line_or_field_value(line)
        || OpsLogEvent::SupervisorRestartRedirect.is_line_or_field_value(line)
    {
        return Some("retry_on_current_generation");
    }
    if OpsLogEvent::StaleGeneration.is_line_or_field_value(line)
        || line.contains("stale generation")
    {
        return Some("stale_generation_block");
    }
    if line.contains("File Cache Conflict")
        || OpsLogEvent::IpcProofInsufficient.is_line_or_field_value(line)
        || OpsLogEvent::EditorConvergenceAckMismatch.is_line_or_field_value(line)
        || OpsLogEvent::EditorConvergenceNoAck.is_line_or_field_value(line)
        || OpsLogEvent::LivePromptDriftAfterPreflight.is_line_or_field_value(line)
    {
        return Some("editor_convergence_failure");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invariants::{WorkflowInvariantId, workflow_invariant_catalog};
    use std::path::Path;

    fn invariant_result(
        report: &WorkflowDoctorReport,
        id: WorkflowInvariantId,
    ) -> &WorkflowInvariantResult {
        report
            .results
            .iter()
            .find(|result| result.id == id)
            .expect("invariant result")
    }

    /// The sdk-dev.md shape (a cut `agent:run` opener in
    /// the live text, intact in HEAD) is recoverable with the exact command.
    #[test]
    fn doctor_marks_live_structural_damage_recoverable_with_restore_structure() {
        let committed = concat!(
            "## a <!-- agent:run id=\"a\" -->\n<!-- /agent:run -->\n\n",
            "## chat <!-- agent:run id=\"chat\" subagents -->\n<!-- /agent:run -->\n\n",
            "## b <!-- agent:run id=\"b\" -->\n<!-- /agent:run -->\n",
        );
        let live = committed.replace(
            "## chat <!-- agent:run id=\"chat\" subagents -->\n<!-- /agent:run -->\n\n",
            "## chat <!-- agent:run id=\"?7=8[\n",
        );
        let mut facts = WorkflowDoctorFacts::default();
        facts.document.structure = Some(document_structure_facts(
            &live,
            Some(committed),
            "authority",
        ));
        let report = evaluate_catalog(
            Path::new("tasks/sdk/sdk-dev.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );
        let structure = invariant_result(&report, WorkflowInvariantId::DocumentStructure);
        assert_eq!(structure.outcome, WorkflowDoctorOutcome::Recoverable);
        assert_eq!(
            structure.repair_commands,
            vec!["agent-doc repair tasks/sdk/sdk-dev.md --restore-structure".to_string()]
        );
        assert!(
            structure.evidence[0].contains("restored_malformed_marker line 4"),
            "{structure:?}"
        );

        // Without a committed revision the same damage needs the operator.
        let mut facts = WorkflowDoctorFacts::default();
        facts.document.structure = Some(document_structure_facts(&live, None, "authority"));
        let report = evaluate_catalog(
            Path::new("tasks/sdk/sdk-dev.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );
        let structure = invariant_result(&report, WorkflowInvariantId::DocumentStructure);
        assert_eq!(structure.outcome, WorkflowDoctorOutcome::Operator);
        assert!(structure.evidence[0].contains("line 4"), "{structure:?}");
    }

    #[test]
    fn doctor_marks_closeout_recoverable_for_captured_response() {
        let mut facts = WorkflowDoctorFacts::default();
        facts.session_check.ok = Some(false);
        facts.session_check.status = Some("interrupted".to_string());
        facts.cycle_state.present = true;
        facts.cycle_state.phase = Some("ResponseCaptured".to_string());
        facts.cycle_state.open = Some(true);
        facts.cycle_state.response_sha256 = Some("abc".to_string());

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let closeout = invariant_result(&report, WorkflowInvariantId::CloseoutCommit);
        assert_eq!(closeout.outcome, WorkflowDoctorOutcome::Recoverable);
        assert!(
            closeout
                .repair_commands
                .iter()
                .any(|command| command == "agent-doc write --commit tasks/example.md"),
            "{closeout:?}"
        );
    }

    #[test]
    fn doctor_snapshot_ahead_of_head_does_not_prescribe_session_check() {
        // `#doctorsccontra`: `session-check` reports `ok — commit_already_current`
        // for a snapshot that is merely AHEAD of HEAD, so prescribing it left the
        // operator with a repair that reconverges nothing. The repair must be the
        // cycle-opening command whose binary-owned step-2 commit advances HEAD.
        let mut facts = WorkflowDoctorFacts::default();
        facts.session_check.ok = Some(true);
        facts.cycle_state.present = true;
        facts.cycle_state.open = Some(false);
        facts.git.snapshot_status =
            Some("SnapshotDiffersFromHead { snapshot_len: 45347, head_len: 45408 }".to_string());

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let closeout = invariant_result(&report, WorkflowInvariantId::CloseoutCommit);
        assert_eq!(closeout.outcome, WorkflowDoctorOutcome::Recoverable);
        assert!(
            !closeout
                .repair_commands
                .iter()
                .any(|command| command.contains("session-check")),
            "doctor must not prescribe session-check for a snapshot ahead of HEAD: {closeout:?}"
        );
        assert_eq!(
            closeout.repair_commands,
            vec!["agent-doc tasks/example.md"],
            "{closeout:?}"
        );
    }

    #[test]
    fn doctor_marks_parent_gitlink_recoverable_when_stale() {
        let mut facts = WorkflowDoctorFacts::default();
        facts.session_check.ok = Some(true);
        facts.git.parent_gitlink_stale = true;
        facts.git.parent_gitlink_path = Some("src/agent-doc".to_string());

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let parent = invariant_result(&report, WorkflowInvariantId::ParentGitlink);
        assert_eq!(parent.outcome, WorkflowDoctorOutcome::Recoverable);
        assert_eq!(
            parent.repair_commands,
            vec!["git add src/agent-doc && git commit -m 'agent-doc: update workflow doctor'"]
        );
    }

    #[test]
    fn doctor_blocks_queue_continuation_without_preflight_json() {
        let facts = WorkflowDoctorFacts::default();
        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert_eq!(queue.outcome, WorkflowDoctorOutcome::Blocked);
        assert!(
            queue
                .missing_fact_sources
                .contains(&"preflight_json.queue_continuation_required".to_string())
        );
    }

    /// Facts gathered from a brand-new session document: no preflight capture,
    /// no `agent:queue`, no snapshot, no cycle state, and a controller that
    /// answers but has no actor registered for the document yet.
    fn fresh_document_facts() -> WorkflowDoctorFacts {
        const FRESH: &str = "---\nagent_doc_session: fresh\nagent: claude\n---\n\n# Session: Untitled Session\n\n## User\n\n";
        WorkflowDoctorFacts {
            document: DocumentDoctorFacts {
                structure: Some(document_structure_facts(FRESH, None, "disk")),
                ..document_doctor_facts_from_content(FRESH)
            },
            session_check: SessionCheckDoctorFacts {
                ok: Some(true),
                status: Some("ok".to_string()),
                ..SessionCheckDoctorFacts::default()
            },
            git: GitDoctorFacts {
                snapshot_status: Some("NoSnapshot".to_string()),
                ..GitDoctorFacts::default()
            },
            actor: ActorDoctorFacts {
                inspection_available: true,
                record_present: false,
                controller_fresh: Some(true),
                ..ActorDoctorFacts::default()
            },
            editor: EditorDoctorFacts {
                lazily_current_diverges: Some(false),
            },
            ..WorkflowDoctorFacts::default()
        }
    }

    #[test]
    fn doctor_reports_fresh_document_without_queue_healthy() {
        // The onboarding pass found `outcome=blocked
        // (queue_continuation)` on a brand-new document. No queue means no
        // continuation obligation, and every other check is well-defined too.
        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            fresh_document_facts(),
            Vec::new(),
        );

        for result in &report.results {
            assert_eq!(
                result.outcome,
                WorkflowDoctorOutcome::Ok,
                "fresh document check must be ok: {result:?}"
            );
        }
        assert_eq!(report.outcome, WorkflowDoctorOutcome::Ok, "{report:?}");
        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert!(queue.missing_fact_sources.is_empty(), "{queue:?}");
        assert!(queue.repair_commands.is_empty(), "{queue:?}");
        let closeout = invariant_result(&report, WorkflowInvariantId::CloseoutCommit);
        assert!(
            closeout.repair_commands.is_empty(),
            "a never-cycled document has no closeout to recover: {closeout:?}"
        );
    }

    #[test]
    fn doctor_still_blocks_queue_continuation_for_document_with_queue_and_no_preflight() {
        let mut facts = fresh_document_facts();
        facts.document = document_doctor_facts_from_content(
            "# Session\n\n<!-- agent:queue -->\n- ship the fix\n<!-- /agent:queue -->\n",
        );
        assert_eq!(facts.document.queue_component_count, Some(1));

        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert_eq!(queue.outcome, WorkflowDoctorOutcome::Blocked, "{queue:?}");
        assert!(
            queue
                .missing_fact_sources
                .contains(&"preflight_json.queue_continuation_required".to_string())
        );
        assert_eq!(report.outcome, WorkflowDoctorOutcome::Blocked);
    }

    #[test]
    fn doctor_empty_queue_component_still_requires_preflight_facts() {
        let mut facts = fresh_document_facts();
        facts.document = document_doctor_facts_from_content(
            "# Session\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n",
        );
        assert_eq!(facts.document.queue_component_count, Some(1));

        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert_eq!(queue.outcome, WorkflowDoctorOutcome::Blocked, "{queue:?}");
    }

    #[test]
    fn doctor_unparseable_queue_topology_is_unknown_not_absent() {
        // Two queues without ids is an invalid queue graph: unknown evidence,
        // never proof that the document has no queue.
        let facts = document_doctor_facts_from_content(
            "<!-- agent:queue -->\n- a\n<!-- /agent:queue -->\n\n<!-- agent:queue -->\n- b\n<!-- /agent:queue -->\n",
        );
        assert_eq!(facts.queue_component_count, None);

        let mut doctor_facts = fresh_document_facts();
        doctor_facts.document = facts;
        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            doctor_facts,
            Vec::new(),
        );
        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert_eq!(queue.outcome, WorkflowDoctorOutcome::Blocked, "{queue:?}");
    }

    #[test]
    fn doctor_preflight_capture_outranks_document_queue_absence() {
        let mut facts = fresh_document_facts();
        facts.preflight.json_provided = true;
        facts.preflight.queue_continuation_required = Some(false);
        facts.preflight.queue_drainable_head_count = Some(2);

        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert_eq!(
            queue.outcome,
            WorkflowDoctorOutcome::Recoverable,
            "{queue:?}"
        );
    }

    #[test]
    fn doctor_missing_snapshot_beside_cycle_state_stays_recoverable() {
        let mut facts = fresh_document_facts();
        facts.cycle_state.present = true;
        facts.cycle_state.open = Some(false);

        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let closeout = invariant_result(&report, WorkflowInvariantId::CloseoutCommit);
        assert_eq!(
            closeout.outcome,
            WorkflowDoctorOutcome::Recoverable,
            "{closeout:?}"
        );
        assert_eq!(closeout.repair_commands, vec!["agent-doc plan.md"]);
    }

    #[test]
    fn doctor_generation_redirect_blocks_without_actor_inspection() {
        let mut facts = fresh_document_facts();
        facts.actor = ActorDoctorFacts::default();

        let report = evaluate_catalog(
            Path::new("plan.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let generation = invariant_result(&report, WorkflowInvariantId::GenerationRedirect);
        assert_eq!(
            generation.outcome,
            WorkflowDoctorOutcome::Blocked,
            "{generation:?}"
        );
        assert!(
            generation
                .missing_fact_sources
                .contains(&"actor_state.generation".to_string())
        );
    }

    #[test]
    fn doctor_accepts_inactive_queue_without_legacy_queue_active_fact() {
        let mut facts = WorkflowDoctorFacts::default();
        facts.preflight.json_provided = true;
        facts.preflight.queue_continuation_required = Some(false);
        facts.preflight.queue_drainable_head_count = Some(0);

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let queue = invariant_result(&report, WorkflowInvariantId::QueueContinuation);
        assert_eq!(queue.outcome, WorkflowDoctorOutcome::Ok);
        assert!(queue.evidence.contains(
            &"queue continuation is not required and no drainable heads are visible".to_string()
        ));
    }

    #[test]
    fn doctor_marks_stale_supervisor_recoverable_from_actor_freshness() {
        let mut facts = WorkflowDoctorFacts::default();
        facts.actor.inspection_available = true;
        facts.actor.controller_fresh = Some(false);

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let stale = invariant_result(&report, WorkflowInvariantId::StaleSupervisor);
        assert_eq!(stale.outcome, WorkflowDoctorOutcome::Recoverable);
        assert!(
            stale
                .evidence
                .iter()
                .any(|item| item.contains("binary freshness is stale")),
            "{stale:?}"
        );
    }

    #[test]
    fn doctor_marks_lazily_drift_binary_recoverable_without_operator_save() {
        let mut facts = WorkflowDoctorFacts::default();
        facts.editor.lazily_current_diverges = Some(true);

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let editor = invariant_result(&report, WorkflowInvariantId::EditorConvergence);
        assert_eq!(editor.outcome, WorkflowDoctorOutcome::Recoverable);
        assert!(editor.operator_actions.is_empty());
        assert_eq!(
            editor.repair_commands,
            vec!["agent-doc session-check tasks/example.md".to_string()]
        );
        assert!(
            editor
                .disproof_markers
                .contains(&"live editor buffer diverges from disk".to_string())
        );
    }

    #[test]
    fn doctor_marks_generation_redirect_recoverable_for_stale_generation_marker() {
        let mut facts = WorkflowDoctorFacts::default();
        facts.ops_log.markers = vec!["stale_generation_block".to_string()];

        let report = evaluate_catalog(
            Path::new("tasks/example.md"),
            workflow_invariant_catalog(),
            facts,
            Vec::new(),
        );

        let generation = invariant_result(&report, WorkflowInvariantId::GenerationRedirect);
        assert_eq!(generation.outcome, WorkflowDoctorOutcome::Recoverable);
        assert!(generation.repair_commands.contains(
            &"agent-doc admin inspect <FILE> --json && agent-doc route <FILE>".to_string()
        ));
    }

    #[test]
    fn ops_marker_classifies_queue_pause_causes() {
        assert_eq!(
            classify_ops_marker("failed_stage=queue_paused reason=#qchurn"),
            Some("stale_queue_pause")
        );
        assert_eq!(
            classify_ops_marker("failed_stage=queue_paused stale host supervisor"),
            Some("stale_queue_pause")
        );
        assert_eq!(
            classify_ops_marker("failed_stage=queue_paused supervisor_binary_stale"),
            Some("stale_queue_pause")
        );
    }

    #[test]
    fn ops_marker_classifies_stale_supervisor_without_queue_pause() {
        assert_eq!(
            classify_ops_marker("supervisor_binary_stale path=/tmp/agent-doc"),
            Some("stale_supervisor")
        );
        assert_eq!(
            classify_ops_marker("stale host supervisor generation=7"),
            Some("stale_supervisor")
        );
    }

    #[test]
    fn ops_marker_classifies_generation_redirect_and_blocks() {
        assert_eq!(
            classify_ops_marker("retry_on_current_generation supervisor restarted"),
            Some("retry_on_current_generation")
        );
        assert_eq!(
            classify_ops_marker("supervisor_restart_redirect generation=9"),
            Some("retry_on_current_generation")
        );
        assert_eq!(
            classify_ops_marker("blocked stale_generation current=4"),
            Some("stale_generation_block")
        );
        assert_eq!(
            classify_ops_marker("blocked stale generation current=4"),
            Some("stale_generation_block")
        );
    }

    #[test]
    fn ops_marker_classifies_editor_convergence_failures() {
        for line in [
            "File Cache Conflict",
            "ipc_proof_insufficient",
            "editor_convergence_ack_mismatch",
            "editor_convergence_no_ack",
            "live_prompt_drift_after_preflight",
        ] {
            assert_eq!(
                classify_ops_marker(line),
                Some("editor_convergence_failure"),
                "{line}"
            );
        }
    }

    #[test]
    fn ops_marker_ignores_unrelated_lines() {
        assert_eq!(classify_ops_marker("plain ops log line"), None);
    }

    #[test]
    fn ops_log_facts_scan_recent_lines_and_dedup_markers() {
        let facts = ops_log_facts_from_content(
            "blocked stale_generation current=4\nplain\nFile Cache Conflict\nFile Cache Conflict\n",
            3,
        );

        assert!(facts.present);
        assert_eq!(facts.scanned_lines, 3);
        assert_eq!(facts.markers, vec!["editor_convergence_failure"]);
    }

    #[test]
    fn exit_code_is_zero_only_for_ok_and_distinct_per_outcome() {
        let outcomes = [
            WorkflowDoctorOutcome::Ok,
            WorkflowDoctorOutcome::Recoverable,
            WorkflowDoctorOutcome::Operator,
            WorkflowDoctorOutcome::Blocked,
        ];
        assert_eq!(WorkflowDoctorOutcome::Ok.exit_code(), 0);
        let codes: Vec<u8> = outcomes.iter().map(|outcome| outcome.exit_code()).collect();
        assert_eq!(codes, vec![0, 3, 4, 5]);
        for outcome in &outcomes[1..] {
            let code = outcome.exit_code();
            // 1 = the doctor itself failed, 2 = clap usage error, 75 = deferred write.
            assert!(!matches!(code, 0 | 1 | 2 | 75), "{outcome:?} -> {code}");
        }
        // Severity order is preserved, so `code >= RECOVERABLE` means "not ok".
        for pair in outcomes.windows(2) {
            assert!(pair[0].rank() < pair[1].rank());
            assert!(pair[0].exit_code() < pair[1].exit_code());
        }
    }

    #[test]
    fn text_report_formatter_includes_all_result_sections() {
        let report = WorkflowDoctorReport {
            schema_version: WORKFLOW_DOCTOR_SCHEMA_VERSION,
            file: "tasks/example.md".to_string(),
            outcome: WorkflowDoctorOutcome::Recoverable,
            catalog_contract_version: "test".to_string(),
            facts: WorkflowDoctorFacts::default(),
            warnings: vec!["heads up".to_string()],
            results: vec![WorkflowInvariantResult {
                id: WorkflowInvariantId::CloseoutCommit,
                title: "Closeout commit".to_string(),
                outcome: WorkflowDoctorOutcome::Recoverable,
                evidence: vec!["captured response".to_string()],
                missing_fact_sources: vec!["session_check.ok".to_string()],
                disproof_markers: vec!["stale marker".to_string()],
                repair_commands: vec!["agent-doc write --commit tasks/example.md".to_string()],
                operator_actions: vec!["operator review".to_string()],
            }],
        };

        let text = format_text_report(&report);

        assert!(text.contains("workflow doctor: tasks/example.md outcome=recoverable\n"));
        assert!(text.contains("warning: heads up\n"));
        assert!(text.contains("- closeout_commit outcome=recoverable title=Closeout commit\n"));
        assert!(text.contains("  evidence: captured response\n"));
        assert!(text.contains("  missing: session_check.ok\n"));
        assert!(text.contains("  disproof: stale marker\n"));
        assert!(text.contains("  repair: agent-doc write --commit tasks/example.md\n"));
        assert!(text.contains("  operator: operator review\n"));
    }
}
