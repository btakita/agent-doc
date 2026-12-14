//! Pure controller status and freshness projections.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_STALE_PREPARING_CONTROLLER_SECS: u64 = 45;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    Managed,
    Lazy,
}

impl LaunchMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Lazy => "lazy",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ParseLaunchModeError> {
        match raw {
            "managed" => Ok(Self::Managed),
            "lazy" => Ok(Self::Lazy),
            other => Err(ParseLaunchModeError {
                raw: other.to_string(),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseLaunchModeError {
    raw: String,
}

impl fmt::Display for ParseLaunchModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown controller launch mode: {}", self.raw)
    }
}

impl Error for ParseLaunchModeError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerBinaryIdentity {
    pub path: PathBuf,
    pub version: String,
    pub len: u64,
    pub modified_secs: u64,
    pub modified_nanos: u32,
}

/// True only when a recorded long-lived process identity exactly matches the
/// freshly resolved controller binary identity. Missing identity is not a
/// match; callers that need fail-open stale detection should use
/// `process_binary_is_stale`.
pub fn controller_binary_identity_matches(
    recorded: Option<&ControllerBinaryIdentity>,
    current: Option<&ControllerBinaryIdentity>,
) -> bool {
    matches!((recorded, current), (Some(recorded), Some(current)) if recorded == current)
}

/// True when a long-lived process's recorded launch identity differs from the
/// freshly resolved controller binary identity. Missing identities are
/// fail-open and therefore not stale.
pub fn process_binary_is_stale(
    recorded: Option<&ControllerBinaryIdentity>,
    current: Option<&ControllerBinaryIdentity>,
) -> bool {
    matches!((recorded, current), (Some(recorded), Some(current)) if recorded != current)
}

/// Return true only when `candidate` is provably newer than `recorded`.
///
/// Replacement is directional: an older CLI must adopt a newer controller,
/// while a newer install (including a same-version rebuild with a later mtime)
/// may recycle the older long-lived process.
pub fn controller_binary_identity_is_newer(
    candidate: Option<&ControllerBinaryIdentity>,
    recorded: Option<&ControllerBinaryIdentity>,
) -> bool {
    let (Some(candidate), Some(recorded)) = (candidate, recorded) else {
        return false;
    };
    if candidate.version != recorded.version {
        return match (
            normalized_release_version(&candidate.version),
            normalized_release_version(&recorded.version),
        ) {
            (Some(candidate), Some(recorded)) => candidate > recorded,
            _ => false,
        };
    }
    (candidate.modified_secs, candidate.modified_nanos)
        > (recorded.modified_secs, recorded.modified_nanos)
}

/// `recyclestorm`: should a client whose own launch identity is `client` ask a
/// controller running `controller` to be replaced?
///
/// A strictly newer release version anywhere warrants it. For the SAME version
/// only a later rebuild at the SAME path does (`make install` over
/// `~/.cargo/bin`): a different copy of the same build (`target/release` vs
/// `~/.cargo/bin`, byte-identical but re-linked later) is not an upgrade, and a
/// delegated recycle relaunches the controller's own launch path, never the
/// client's, so no recycle could ever satisfy that client. Treating it as newer
/// recycled the haiven-dev controller 204 times in ~3h on 2026-11-04.
pub fn client_binary_warrants_controller_replacement(
    client: Option<&ControllerBinaryIdentity>,
    controller: Option<&ControllerBinaryIdentity>,
) -> bool {
    let (Some(client_identity), Some(controller_identity)) = (client, controller) else {
        return false;
    };
    if client_identity.version == controller_identity.version
        && client_identity.path != controller_identity.path
    {
        return false;
    }
    controller_binary_identity_is_newer(client, controller)
}

fn normalized_release_version(version: &str) -> Option<Vec<u64>> {
    let normalized = version.strip_prefix('v').unwrap_or(version);
    let release = normalized
        .split_once('-')
        .map(|(release, _)| release)
        .unwrap_or(normalized);
    let mut parts = release
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    while parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

pub const fn default_controller_generation() -> u64 {
    1
}

pub const fn controller_restart_recovery_needed(
    controller_generation: u64,
    previous_controller_pid: Option<u32>,
) -> bool {
    controller_generation > default_controller_generation() || previous_controller_pid.is_some()
}

/// Resolve the version stamped into a controller binary identity.
///
/// Long-lived controllers prefer the top-level binary version injected by the
/// process entrypoint. Library-only callers and tests fall back to the calling
/// crate's package version supplied at the orchestration boundary.
pub fn resolve_controller_identity_version(
    injected_binary_version: Option<&str>,
    fallback_crate_version: &str,
) -> String {
    injected_binary_version
        .map(str::to_string)
        .unwrap_or_else(|| fallback_crate_version.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerProcessFreshness {
    pub role: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub running_inode: Option<u64>,
    #[serde(default)]
    pub installed_inode: Option<u64>,
    #[serde(default)]
    pub matches_installed: Option<bool>,
    pub stale: bool,
    pub guidance: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerFreshnessStatus {
    #[serde(default)]
    pub installed_binary: Option<ControllerBinaryIdentity>,
    #[serde(default)]
    pub installed_inode: Option<u64>,
    pub controller: ControllerProcessFreshness,
    #[serde(default)]
    pub route_owned_supervisor: Option<ControllerProcessFreshness>,
    pub guidance: String,
}

pub fn controller_process_freshness_label(process: &ControllerProcessFreshness) -> &'static str {
    match process.matches_installed {
        Some(true) => "fresh",
        Some(false) => "stale",
        None => "unknown",
    }
}

pub fn controller_freshness_summary(freshness: Option<&ControllerFreshnessStatus>) -> String {
    let Some(freshness) = freshness else {
        return "unknown".to_string();
    };
    let controller = controller_process_freshness_label(&freshness.controller);
    let supervisor = freshness
        .route_owned_supervisor
        .as_ref()
        .map(controller_process_freshness_label)
        .unwrap_or("n/a");
    format!("controller:{controller},supervisor:{supervisor}")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControllerFreshnessFacts {
    pub installed_binary: Option<ControllerBinaryIdentity>,
    pub installed_inode: Option<u64>,
    pub controller_pid: Option<u32>,
    pub controller_running_inode: Option<u64>,
    pub route_owned_supervisor_pid: Option<u32>,
    pub route_owned_supervisor_running_inode: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerStatus {
    pub active: bool,
    pub project_root: PathBuf,
    pub socket_path: PathBuf,
    pub launch_mode: Option<LaunchMode>,
    pub bootstrap_epoch: Option<u64>,
    pub pid: Option<u32>,
    #[serde(default)]
    pub controller_binary: Option<ControllerBinaryIdentity>,
    #[serde(default)]
    pub controller_generation: Option<u64>,
    #[serde(default)]
    pub handoff_state: Option<ControllerHandoffState>,
    #[serde(default)]
    pub handoff_started_at: Option<u64>,
    #[serde(default)]
    pub previous_controller_pid: Option<u32>,
    #[serde(default)]
    pub stale_duplicate_pids: Vec<u32>,
    #[serde(default)]
    pub freshness: Option<ControllerFreshnessStatus>,
    #[serde(default = "default_control_plane_status")]
    pub control_plane: ControlPlaneStatus,
}

/// `#fccsupwarn` — read-only operator WARN message when the LIVE controller/supervisor
/// hosting this document is serving a stale agent-doc binary. The caller owns resolving
/// the current binary identity at its IO boundary; this pure policy renders only when
/// the recorded launch identity differs from that current identity.
pub fn supervisor_stale_warning_message(
    status: &ControllerStatus,
    current_binary: Option<&ControllerBinaryIdentity>,
) -> Option<String> {
    if !status.active {
        return None;
    }
    // `#supdirstale`: directional. A controller launched from a different
    // copy of the same or a NEWER build (`target/release` vs `~/.cargo/bin`)
    // is not stale; only a strictly newer installed build makes it so.
    if !controller_binary_identity_is_newer(current_binary, status.controller_binary.as_ref()) {
        return None;
    }
    let pid = status
        .pid
        .map(|pid| format!(" (pid {pid})"))
        .unwrap_or_default();
    let launched = status
        .controller_binary
        .as_ref()
        .map(|id| format!(" launched as {}", id.version))
        .unwrap_or_default();
    // GH #235: the manual remedy is the strippable [`CONTROLLER_STALE_REMEDY`]
    // suffix, so [`stale_supervisor_warning_with_recycle_status`] can replace it
    // with the scheduled-recycle fact exactly as it does for the host message.
    Some(format!(
        "the live session controller/supervisor{pid}{launched} is running a STALE agent-doc binary \
         (a newer build is installed); a stale supervisor silently keeps producing File Cache \
         Conflict / IPC-drift dialogs (#fcc0/#ipcdrift).{CONTROLLER_STALE_REMEDY}"
    ))
}

const CONTROLLER_STALE_REMEDY: &str = " Restart it so the latest fixes take effect: \
     `agent-doc admin recycle` (recycles at the next idle boundary) or \
     `agent-doc session restart-supervisor <FILE>`.";

/// `#fccsupwarn3` — user-facing warning for a stale route-owned host supervisor.
/// Point at the routine non-destructive refresh: idle-boundary recycle or normal
/// file-scoped restart.
pub fn host_supervisor_stale_warning_message(supervisor_pid: u32) -> String {
    format!(
        "the route-owned host supervisor (pid {supervisor_pid}) serving this document is mapping \
         a STALE agent-doc binary while a newer build is installed, so it can keep producing File \
         Cache Conflict / IPC-drift dialogs (#fcc0/#ipcdrift).{HOST_SUPERVISOR_STALE_REMEDY}"
    )
}

const HOST_SUPERVISOR_STALE_REMEDY: &str = " Refresh it without discarding the live turn: \
     `agent-doc admin recycle` (recycles at the next idle boundary) or \
     `agent-doc session restart-supervisor <FILE>` (refuses busy panes).";

/// `#stalewarnscheduled`: append the automatic recycle request's outcome to a
/// stale-supervisor warning.
///
/// When the request is already `requested`, the manual-refresh remedy is wrong
/// advice: the supervisor re-execs itself at the next idle boundary — for a
/// mid-turn install, the moment this cycle closes — and a manual
/// `admin recycle` from inside the turn only races that. Replace the remedy
/// with that fact instead of printing both.
pub fn stale_supervisor_warning_with_recycle_status(message: &str, recycle_status: &str) -> String {
    let scheduled = recycle_status_is_scheduled(recycle_status);
    let overdue = OverdueStaleRecycle::parse(recycle_status);
    match (strip_stale_supervisor_remedy(message), overdue) {
        // GH #494: a request past its consumption bound is not "scheduled"
        // any more. Name what it is deferring behind and how to clear it.
        (Some(condition), Some(overdue)) => {
            format!(
                "{condition} A safe-boundary recycle was requested {}s ago and the supervisor \
                 still has not re-execed onto the installed build: {}. That will not clear on its \
                 own, so operator action is needed: {} Recycle request status: {recycle_status}.",
                overdue.age_secs,
                overdue.blocker_text(),
                overdue.remedy_text(),
            )
        }
        (Some(condition), None) if scheduled => format!(
            "{condition} A safe-boundary recycle is already scheduled, so no operator action is \
             needed: the supervisor re-execs onto the installed build at its next idle boundary \
             (after a mid-turn install, when this cycle closes). Do not run `agent-doc admin \
             recycle` or `restart-supervisor` for this. Recycle request status: {recycle_status}."
        ),
        _ => format!("{message} Automatic safe-boundary recycle request status: {recycle_status}."),
    }
}

/// The manual-refresh remedies a stale-supervisor warning may end in. Every
/// stale-supervisor message builder in this module ends in exactly one of these,
/// so the recycle-status-aware formatter can always replace it.
const STALE_SUPERVISOR_REMEDIES: [&str; 2] =
    [HOST_SUPERVISOR_STALE_REMEDY, CONTROLLER_STALE_REMEDY];

fn strip_stale_supervisor_remedy(message: &str) -> Option<&str> {
    STALE_SUPERVISOR_REMEDIES
        .iter()
        .find_map(|remedy| message.strip_suffix(remedy))
}

fn recycle_status_is_scheduled(recycle_status: &str) -> bool {
    recycle_status.trim_start().starts_with("requested")
        && OverdueStaleRecycle::parse(recycle_status).is_none()
}

/// GH #494: the open document cycle a stale supervisor's recycle is deferring
/// behind. The supervisor's safe-boundary gate defers while this cycle is open
/// (`supervisor_recycle_deferred_cycle_open reason=agent_doc_cycle_open`); the
/// warning reads the same durable cycle projection, so it names the same turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleRecycleCycleBlocker {
    pub cycle_id: String,
    /// `CyclePhase::as_str()` of the open cycle.
    pub phase: String,
    /// Whether the cycle owns a captured response (capture id or response hash).
    pub captured: bool,
}

/// GH #494: an outstanding safe-boundary recycle request for a still-stale
/// supervisor that is past its consumption bound
/// (`agent_doc_supervisor::recycle_request::STALE_RECYCLE_CONSUME_BOUND_SECS`).
///
/// `age_secs` counts from the FIRST unconsumed request, so re-requests (every
/// CLI command entry and turn stage re-requests) cannot reset it. Before this,
/// any `requested` status read as "already scheduled, no operator action
/// needed" however old it was, and a supervisor deferring behind an orphaned
/// open cycle kept printing that for five days.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverdueStaleRecycle {
    pub age_secs: u64,
    /// `None`: no open document cycle explains the deferral (for example a
    /// supervisor that predates the recycle protocol never consumes requests).
    pub blocker: Option<StaleRecycleCycleBlocker>,
}

const OVERDUE_SECS_TOKEN: &str = "overdue_secs";
const BLOCKER_TOKEN: &str = "blocker";
const BLOCKER_TURN_TOKEN: &str = "turn";
const BLOCKER_PHASE_TOKEN: &str = "phase";
const BLOCKER_CAPTURED_TOKEN: &str = "captured";
/// The supervisor's own deferral reason for an open cycle.
const BLOCKER_CYCLE_OPEN: &str = "agent_doc_cycle_open";
const BLOCKER_UNCONSUMED: &str = "request_unconsumed";

impl OverdueStaleRecycle {
    /// Append this overdue fact to a recycle status string, in the token form
    /// [`Self::parse`] reads back. The status string is the one value every
    /// stale-supervisor warning site already threads to
    /// [`stale_supervisor_warning_for_display`], so the fact reaches every
    /// site without a second channel.
    pub fn annotate(&self, recycle_status: &str) -> String {
        let blocker = match &self.blocker {
            Some(cycle) => format!(
                "{BLOCKER_TOKEN}={BLOCKER_CYCLE_OPEN} {BLOCKER_TURN_TOKEN}={} \
                 {BLOCKER_PHASE_TOKEN}={} {BLOCKER_CAPTURED_TOKEN}={}",
                cycle.cycle_id, cycle.phase, cycle.captured
            ),
            None => format!("{BLOCKER_TOKEN}={BLOCKER_UNCONSUMED}"),
        };
        format!(
            "{recycle_status} {OVERDUE_SECS_TOKEN}={} {blocker}",
            self.age_secs
        )
    }

    /// Read an overdue fact back out of a recycle status string.
    pub fn parse(recycle_status: &str) -> Option<Self> {
        let token = |key: &str| {
            recycle_status.split_whitespace().rev().find_map(|word| {
                word.strip_prefix(key)
                    .and_then(|rest| rest.strip_prefix('='))
            })
        };
        let age_secs = token(OVERDUE_SECS_TOKEN)?.parse().ok()?;
        let blocker = match token(BLOCKER_TOKEN) {
            Some(BLOCKER_CYCLE_OPEN) => Some(StaleRecycleCycleBlocker {
                cycle_id: token(BLOCKER_TURN_TOKEN).unwrap_or("unknown").to_string(),
                phase: token(BLOCKER_PHASE_TOKEN).unwrap_or("unknown").to_string(),
                captured: token(BLOCKER_CAPTURED_TOKEN) != Some("false"),
            }),
            _ => None,
        };
        Some(Self { age_secs, blocker })
    }

    fn blocker_text(&self) -> String {
        match &self.blocker {
            Some(cycle) => format!(
                "it is deferring behind document cycle `{}`, which is still open in phase `{}` \
                 (reason={BLOCKER_CYCLE_OPEN})",
                cycle.cycle_id, cycle.phase
            ),
            None => "it has not consumed the request, and no open document cycle explains the \
                     deferral (a supervisor that predates the recycle protocol never consumes \
                     one)"
                .to_string(),
        }
    }

    fn remedy_text(&self) -> String {
        const KILL: &str = "`agent-doc admin kill-supervisor <FILE>` (run it from another pane) \
                            stops the stale supervisor, and the next `agent-doc start <FILE>` \
                            runs the installed build.";
        let close_cycle = match &self.blocker {
            Some(cycle) if cycle.phase == "preflight_started" && !cycle.captured => {
                "abandon the unanswered preflight with `agent-doc session cancel-turn <FILE>` \
                 (at an idle harness it reclaims the empty cycle once the pane shows a stable \
                 dispatch-ready prompt)"
            }
            Some(_) => {
                "run `agent-doc session-check <FILE>`, which names the command that closes that \
                 cycle"
            }
            None => return KILL.to_string(),
        };
        format!(
            "{close_cycle}; the supervisor then recycles at its next idle boundary. If the cycle \
             stays open, {KILL}"
        )
    }
}

/// GH #235: the condition a stale-supervisor warning reports — the warning with
/// its manual remedy (or scheduled-recycle replacement) removed. Two warnings
/// about the same stale supervisor share this key whatever recycle status each
/// carried, so a reporter can recognise a line another site already printed.
pub fn stale_supervisor_warning_condition(message: &str) -> &str {
    if let Some(condition) = strip_stale_supervisor_remedy(message) {
        return condition;
    }
    const CONDITION_END: &str = "(#fcc0/#ipcdrift).";
    message
        .find(CONDITION_END)
        .map(|end| &message[..end + CONDITION_END.len()])
        .unwrap_or(message)
}

/// GH #235: render the recycle status a READ-ONLY observer reports for a stale
/// supervisor. A read-only report must not schedule a recycle, but it must not
/// contradict one either: an outstanding request renders as `requested ...` (so
/// the formatter drops the manual remedy); no request renders as `None` and the
/// remedy stays.
pub fn pending_recycle_request_status(outstanding: Option<(&str, u64)>) -> Option<String> {
    outstanding.map(|(reason, requested_secs)| {
        format!("requested (outstanding) reason={reason} requested_secs={requested_secs}")
    })
}

/// GH #235: the single formatter every stale-supervisor warning goes through
/// before it is shown. `recycle_status` is the request status the caller
/// scheduled or observed; `None` means no recycle is scheduled, so the manual
/// remedy is the only correct advice and the message is returned unchanged.
pub fn stale_supervisor_warning_for_display(message: &str, recycle_status: Option<&str>) -> String {
    match recycle_status {
        Some(status) => stale_supervisor_warning_with_recycle_status(message, status),
        None => message.to_string(),
    }
}

/// GH #235: how long a stale-supervisor warning printed by one site of a
/// process suppresses the same condition at a later report site of that
/// process. Long enough to span one CLI command (entry check, then
/// session-check's report), short enough that a long-lived process re-reports
/// a supervisor that is still stale on a later cycle.
pub const STALE_SUPERVISOR_WARNING_DEDUPE_SECS: u64 = 60;

/// GH #235: the per-process record of stale-supervisor conditions already
/// shown to the operator. One CLI run used to print the CLI-entry warning
/// ("do not run `admin recycle`") and then session-check's own warning for the
/// same supervisor; this ledger lets the second site stay silent instead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaleSupervisorWarningLedger {
    shown: Vec<(String, u64)>,
}

impl StaleSupervisorWarningLedger {
    /// Record that `message` was shown at `now_secs`.
    pub fn record_shown(&mut self, message: &str, now_secs: u64) {
        let condition = stale_supervisor_warning_condition(message).to_string();
        self.shown.retain(|(shown, _)| *shown != condition);
        self.shown.push((condition, now_secs));
    }

    /// Admit `message` for display unless the same condition was already shown
    /// within [`STALE_SUPERVISOR_WARNING_DEDUPE_SECS`]. An admitted message is
    /// recorded as shown.
    pub fn admit(&mut self, message: &str, now_secs: u64) -> bool {
        let condition = stale_supervisor_warning_condition(message);
        let already_shown = self.shown.iter().any(|(shown, at)| {
            shown == condition
                && now_secs.saturating_sub(*at) < STALE_SUPERVISOR_WARNING_DEDUPE_SECS
        });
        if !already_shown {
            self.record_shown(message, now_secs);
        }
        !already_shown
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerBootstrapStatusFacts {
    pub project_root: PathBuf,
    pub socket_path: PathBuf,
    pub launch_mode: LaunchMode,
    pub bootstrap_epoch: u64,
    pub pid: u32,
    pub controller_binary: Option<ControllerBinaryIdentity>,
    pub controller_generation: u64,
    pub handoff_state: ControllerHandoffState,
    pub handoff_started_at: Option<u64>,
    pub previous_controller_pid: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPlaneStatus {
    pub process_model: String,
    pub external_boundary: String,
    pub state_authority: String,
    pub projection_authority: String,
    pub dispatch_actor: ControlPlaneActorStatus,
    pub store_actor: ControlPlaneActorStatus,
    pub session_actors: ControlPlaneActorStatus,
    pub supervisor_adapters: ControlPlaneActorStatus,
    pub projection_workers: ControlPlaneActorStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPlaneActorStatus {
    pub role: String,
    pub authority: String,
    pub state: String,
    pub owned_items: usize,
    #[serde(default)]
    pub categories: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlPlaneStoreCounts {
    pub actor_documents: usize,
    pub live_actor_documents: usize,
    pub actor_transitions: usize,
    pub supervisor_leases: usize,
    pub state_events: usize,
    pub dispatch_receipts: usize,
    pub queue_heads: usize,
    pub document_cycles: usize,
    pub pending_mutations: usize,
    pub projection_diagnostics: usize,
    pub admin_operations: usize,
    pub queue_controls: usize,
    pub queue_backpressure: usize,
    pub crash_recovery_markers: usize,
    pub layout_states: usize,
}

impl ControlPlaneStoreCounts {
    pub const fn total_authoritative_rows(&self) -> usize {
        self.actor_documents
            + self.actor_transitions
            + self.supervisor_leases
            + self.state_events
            + self.dispatch_receipts
            + self.queue_heads
            + self.document_cycles
            + self.pending_mutations
            + self.projection_diagnostics
            + self.admin_operations
            + self.queue_controls
            + self.queue_backpressure
            + self.crash_recovery_markers
            + self.layout_states
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrashRecoveryStats {
    pub actor_records: usize,
    pub supervisor_reattached: usize,
    pub supervisor_stale: usize,
    pub dispatch_retryable: usize,
    pub dispatch_blocked: usize,
    pub open_cycles_preserved: usize,
    pub projections_emitted: usize,
}

impl CrashRecoveryStats {
    pub fn new(actor_records: usize) -> Self {
        Self {
            actor_records,
            ..Self::default()
        }
    }

    pub fn record_supervisor_lease_reconcile(&mut self, fresh: bool) -> &'static str {
        if fresh {
            self.supervisor_reattached += 1;
            "reattached"
        } else {
            self.supervisor_stale += 1;
            "stale"
        }
    }

    pub fn record_dispatch_receipt_reconcile(
        &mut self,
        dispatch_start_proven: bool,
    ) -> &'static str {
        if dispatch_start_proven {
            self.dispatch_blocked += 1;
            "blocked"
        } else {
            self.dispatch_retryable += 1;
            "retryable"
        }
    }

    pub fn record_open_closeout_preserved(&mut self) -> &'static str {
        self.open_cycles_preserved += 1;
        "preserved"
    }

    pub fn record_projection_emitted(&mut self) {
        self.projections_emitted += 1;
    }

    pub fn completion_payload(&self) -> String {
        format!(
            "actor_records={} supervisor_reattached={} supervisor_stale={} dispatch_retryable={} dispatch_blocked={} open_cycles_preserved={} projections_emitted={}",
            self.actor_records,
            self.supervisor_reattached,
            self.supervisor_stale,
            self.dispatch_retryable,
            self.dispatch_blocked,
            self.open_cycles_preserved,
            self.projections_emitted
        )
    }
}

pub fn supervisor_lease_reconcile_payload(
    session_id: &str,
    pane_id: &str,
    runtime_state: Option<&str>,
    last_heartbeat: Option<u64>,
) -> String {
    format!(
        "session={} pane={} runtime_state={} heartbeat={}",
        session_id,
        pane_id,
        runtime_state.unwrap_or("unknown"),
        last_heartbeat
            .map(|timestamp| timestamp.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    )
}

pub fn dispatch_receipt_reconcile_payload(
    receipt_id: u64,
    command_kind: &str,
    result_status: Option<&str>,
    proof_scope: Option<&str>,
    dispatch_start_proven: bool,
) -> String {
    format!(
        "receipt_id={} command_kind={} result_status={} proof_scope={} dispatch_start_proven={}",
        receipt_id,
        command_kind,
        result_status.unwrap_or("unknown"),
        proof_scope.unwrap_or("unknown"),
        dispatch_start_proven
    )
}

pub fn open_closeout_preserved_payload(
    cycle_id: &str,
    state: &str,
    queue_head_id: Option<&str>,
) -> String {
    format!(
        "cycle_id={} state={} queue_head_id={}",
        cycle_id,
        state,
        queue_head_id.unwrap_or("none")
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerHandoffState {
    #[default]
    Stable,
    Preparing,
    Promoted,
    Retiring,
    Failed,
}

impl ControllerHandoffState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Preparing => "preparing",
            Self::Promoted => "promoted",
            Self::Retiring => "retiring",
            Self::Failed => "failed",
        }
    }
}

/// Pure staleness predicate for stuck controller handoffs. A controller stuck
/// in `Preparing` (or `Promoted` but not finalized) past `stale_after` is
/// wedged. Stable terminal states and records without a handoff start are
/// never stale.
pub fn preparing_controller_is_stale(
    handoff_state: ControllerHandoffState,
    handoff_started_at: Option<u64>,
    now: u64,
    stale_after: Duration,
) -> bool {
    if !matches!(
        handoff_state,
        ControllerHandoffState::Preparing | ControllerHandoffState::Promoted
    ) {
        return false;
    }
    let Some(started) = handoff_started_at else {
        return false;
    };
    now.saturating_sub(started) > stale_after.as_secs()
}

/// Whether a self-recycle worker still owns a *fresh* outgoing handoff strongly
/// enough to suppress the predecessor's stranded-controller watchdog.
///
/// The worker runs off the accept loop, so a blocked launch/connect must not
/// block controller service. Ownership is nevertheless a lease, not an
/// unbounded exemption before promotion: once the same recorded `Preparing`
/// handoff is stale, the worker can no longer prove it will finish or roll
/// back. After promotion the predecessor is intentionally still `Preparing`
/// while it drains accepted work; that distinct phase is protected only by its
/// process-local predecessor-drain deadline (mirrored durably by its pid-scoped
/// lease for external reapers). Once either bound expires, the watchdog may
/// fail the generation so the next client can launch a clean controller and
/// rehydrate retained editor delivery.
#[allow(clippy::too_many_arguments)]
pub fn outgoing_handoff_owner_suppresses_watchdog(
    outgoing_handoff_in_flight: bool,
    successor_promoted: bool,
    predecessor_drain_active: bool,
    handoff_state: ControllerHandoffState,
    handoff_started_at: Option<u64>,
    now: u64,
    launched_elapsed: Duration,
    stale_after: Duration,
) -> bool {
    if !outgoing_handoff_in_flight {
        return false;
    }
    if successor_promoted {
        return predecessor_drain_active;
    }
    !preparing_controller_is_stale(handoff_state, handoff_started_at, now, stale_after)
        && !preparing_without_a_handoff_clock(
            handoff_state,
            handoff_started_at,
            launched_elapsed,
            stale_after,
        )
}

/// Resolve the stuck-`Preparing` controller staleness threshold from the raw
/// environment override value. Callers own environment IO.
pub fn stale_preparing_controller_threshold_from_env_value(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_STALE_PREPARING_CONTROLLER_SECS);
    Duration::from_secs(secs.max(1))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerWatchdogFacts {
    pub handoff_state: ControllerHandoffState,
    pub handoff_started_at: Option<u64>,
    pub now: u64,
    pub stale_after: Duration,
    pub is_handoff_replacement: bool,
    pub handoff_replacement_socket_exists: bool,
    /// Whether this replacement's promotion was ever recorded — its
    /// `socket_path` moved onto the public path, which only `promote_handoff`
    /// and its self-promoting twin write.
    ///
    /// Needed because a MISSING temp socket means two opposite things: a healthy
    /// completed handoff, or a replacement that can never be promoted or reached
    /// (`#strandedreplacementnopublic`). This is what tells them apart.
    pub replacement_promotion_recorded: bool,
    /// Whether the controller this one is replacing is still running.
    /// `None` when there is no predecessor or liveness could not be determined —
    /// unknown must never read as dead (`#handoffdeadpredecessor`).
    pub previous_controller_alive: Option<bool>,
    pub launched_elapsed: Duration,
}

/// Keep the process-local "I am a handoff replacement" marker only until the
/// replacement has observably completed its first promotion.
///
/// `promote_handoff` records the public socket before the handoff client renames
/// the bound temporary socket. The conjunction below therefore distinguishes a
/// completed promotion from both halves of that transition. Once it returns
/// false the caller latches the marker off; a later outgoing handoff may remove
/// the public pathname temporarily, but that must not turn the already-promoted
/// controller back into its own orphaned replacement.
pub fn handoff_replacement_marker_remains(
    marker_present: bool,
    handoff_state: ControllerHandoffState,
    replacement_promotion_recorded: bool,
    handoff_replacement_socket_exists: bool,
    public_socket_exists: bool,
) -> bool {
    marker_present
        && !(handoff_state == ControllerHandoffState::Stable
            && replacement_promotion_recorded
            && !handoff_replacement_socket_exists
            && public_socket_exists)
}

/// Pure self-watchdog policy for a controller process.
///
/// A controller should exit when its in-memory handoff state is wedged past the
/// threshold, or when a handoff replacement has been promoted in memory but is
/// still stranded on its temporary socket past the same threshold. Callers own
/// collecting runtime/IO facts such as wall-clock time and socket existence.
pub fn controller_watchdog_should_suicide(facts: ControllerWatchdogFacts) -> bool {
    preparing_controller_is_stale(
        facts.handoff_state,
        facts.handoff_started_at,
        facts.now,
        facts.stale_after,
    ) || (facts.is_handoff_replacement
        && preparing_with_a_dead_predecessor(
            facts.handoff_state,
            facts.previous_controller_alive,
            facts.launched_elapsed,
            HANDOFF_PROMOTION_IN_FLIGHT_GRACE,
        ))
        || preparing_without_a_handoff_clock(
            facts.handoff_state,
            facts.handoff_started_at,
            facts.launched_elapsed,
            facts.stale_after,
        )
        || handoff_replacement_is_stranded(
            facts.is_handoff_replacement,
            facts.handoff_replacement_socket_exists,
            facts.launched_elapsed,
            facts.stale_after,
        )
        || handoff_replacement_lost_its_socket(
            facts.is_handoff_replacement,
            facts.handoff_replacement_socket_exists,
            facts.replacement_promotion_recorded,
            facts.launched_elapsed,
            facts.stale_after,
        )
}

/// Grace for a promotion that may already be in flight.
///
/// The predecessor sends `promote_handoff` and then exits, so there is a window
/// where it is dead but its message has not been processed yet. Short, because
/// the message is local and the alternative is spinning until the 45s threshold.
const HANDOFF_PROMOTION_IN_FLIGHT_GRACE: Duration = Duration::from_secs(3);

/// A replacement still `Preparing` whose predecessor has died
/// (`#handoffdeadpredecessor`).
///
/// `Preparing` means promotion has NOT happened yet, and promotion can only come
/// from the predecessor — so a dead predecessor makes this handoff
/// unsatisfiable, permanently. `#preparingnoclockwedge` already reaps it after
/// the 45s staleness threshold, but a dead predecessor is *decisive* rather than
/// merely suggestive, so there is no reason to burn the full threshold.
///
/// The state check is load-bearing and deliberately excludes `Promoted`: after
/// promotion the predecessor exiting is the NORMAL end of a healthy handoff, and
/// treating that as a wedge would reap working controllers. Only the
/// pre-promotion state can be starved this way.
///
/// `None` means "no predecessor, or liveness unknown" and never counts as dead —
/// the same `#idlerevisionreactive` rule that made this bug possible in the
/// first place, applied in the other direction.
pub fn preparing_with_a_dead_predecessor(
    handoff_state: ControllerHandoffState,
    previous_controller_alive: Option<bool>,
    launched_elapsed: Duration,
    grace: Duration,
) -> bool {
    matches!(handoff_state, ControllerHandoffState::Preparing)
        && previous_controller_alive == Some(false)
        && launched_elapsed > grace
}

/// A controller stuck in a handoff that never recorded when the handoff began
/// (`#preparingnoclockwedge`).
///
/// `preparing_controller_is_stale` needs `handoff_started_at` and returns
/// `false` without it; `handoff_replacement_is_stranded` needs the temporary
/// socket to still exist. A controller whose handoff clock was never written
/// and whose socket is gone satisfies neither, so nothing could ever reap it —
/// and both facts are missing exactly when the wedge is worst. Observed live on
/// 2026-08-10: two controllers `Preparing` against DEAD predecessors, sockets
/// absent, one burning 95% CPU for minutes, while the 45s self-reap never fired.
/// The same shape was recorded earlier as a wedge that survived three hours on a
/// current binary with no explanation.
///
/// This is the `#idlerevisionreactive` inversion again: "I never looked" and
/// "there is nothing wrong" must not collapse into the same answer. The process
/// age is the one clock that is ALWAYS known, so it is the honest fallback — no
/// handoff can legitimately be preparing for longer than the staleness threshold
/// regardless of what got recorded.
pub fn preparing_without_a_handoff_clock(
    handoff_state: ControllerHandoffState,
    handoff_started_at: Option<u64>,
    launched_elapsed: Duration,
    stale_after: Duration,
) -> bool {
    matches!(
        handoff_state,
        ControllerHandoffState::Preparing | ControllerHandoffState::Promoted
    ) && handoff_started_at.is_none()
        && launched_elapsed > stale_after
}

/// Pure structural predicate for a promoted-but-stranded handoff replacement.
/// Runtime code supplies whether this process is a handoff replacement and
/// whether its temporary socket still exists.
pub fn handoff_replacement_is_stranded(
    is_handoff_replacement: bool,
    handoff_replacement_socket_exists: bool,
    launched_elapsed: Duration,
    stale_after: Duration,
) -> bool {
    is_handoff_replacement && handoff_replacement_socket_exists && launched_elapsed > stale_after
}

/// A handoff replacement whose temp socket is GONE and whose promotion was never
/// recorded (`#strandedreplacementnopublic`).
///
/// The last hole in the watchdog, and the worst one. Everything above keys on
/// `Preparing`, and [`handoff_replacement_is_stranded`] requires the temp socket
/// to still exist — so a replacement that is `Stable` in memory with its socket
/// already gone satisfies nothing at all. It cannot be promoted, because
/// promotion is a rename of a file that no longer exists; it cannot be reached,
/// because no client resolves a path that no longer exists; and it holds the
/// bootstrap record, so nothing else binds the public socket either.
///
/// Observed live 2026-08-11: generation 536 sat exactly here for **6h58m** with
/// a dead predecessor while `controller.sock` resolved to nothing. Every editor
/// replica failed to attach ("could not be attached to its owning project
/// controller") and an `agent-doc write --commit` blocked for 8h. Not one
/// watchdog tick fired in that window. `abort_handoff` is one route in: it
/// writes `Stable` and clears the handoff clock, but leaves `socket_path` on the
/// private path — so the controller declares itself healthy while unreachable.
///
/// The missing socket alone cannot decide this: it is equally the signature of a
/// HEALTHY promotion, where the client renamed temp onto the public path. What
/// separates them is whether promotion was ever recorded — `socket_path` moving
/// to the public path, which only `promote_handoff` and its self-promoting twin
/// write. Absence of the artifact is not evidence of health; that is the
/// `#idlerevisionreactive` rule again, in the direction that costs hours.
pub fn handoff_replacement_lost_its_socket(
    is_handoff_replacement: bool,
    handoff_replacement_socket_exists: bool,
    replacement_promotion_recorded: bool,
    launched_elapsed: Duration,
    stale_after: Duration,
) -> bool {
    is_handoff_replacement
        && !handoff_replacement_socket_exists
        && !replacement_promotion_recorded
        && launched_elapsed > stale_after
}

/// `#stuckhandoffselfheal` — a promoted-but-stranded replacement should COMPLETE its
/// own promotion (rename its temp handoff socket onto the canonical public path)
/// rather than suicide. It already received `promote_handoff` (in-memory `Stable`),
/// so it holds the authoritative generation; its handoff client merely died before
/// performing the final rename. Self-promoting preserves the live controller (and any
/// in-flight turn) instead of forcing a relaunch, and — crucially — restores
/// `controller.sock` so clients that resolve via the recorded `socket_path` (e.g.
/// finalize/commit) stop timing out and never fall back to an out-of-band disk write
/// the IPC snapshot cannot adopt (the drift root cause).
///
/// A short `grace` — not the full stale threshold — bounds the canonical-socket
/// outage while still never racing a *healthy* client, which renames within
/// milliseconds of `promote_handoff`. Only `Stable` replacements self-promote; a
/// replacement still `Preparing` (never promoted) has no authority and is left to the
/// stranded/suicide watchdog so a clean generation binds the public socket instead.
pub fn handoff_replacement_should_self_promote(
    is_handoff_replacement: bool,
    handoff_replacement_socket_exists: bool,
    handoff_state: ControllerHandoffState,
    previous_controller_alive: Option<bool>,
    launched_elapsed: Duration,
    grace: Duration,
) -> bool {
    is_handoff_replacement
        && handoff_replacement_socket_exists
        && (handoff_state == ControllerHandoffState::Stable
            || (handoff_state == ControllerHandoffState::Preparing
                && previous_controller_alive == Some(false)))
        && launched_elapsed > grace
}

pub fn supervisor_lease_is_fresh_and_alive(
    last_heartbeat: Option<u64>,
    supervisor_process_alive: bool,
    now: u64,
    stale_after: Duration,
) -> bool {
    let fresh_heartbeat = last_heartbeat
        .map(|timestamp| now.saturating_sub(timestamp) <= stale_after.as_secs())
        .unwrap_or(false);
    fresh_heartbeat && supervisor_process_alive
}

/// `#netadv5` R6: does a foreign supervisor lease still hold its document for
/// the purpose of refusing a claim auto-force (a destructive takeover)?
///
/// The lease heartbeat is refreshed only on register, lifecycle transitions and
/// status reconcile, never periodically, so a live supervisor that sits idle
/// for longer than `stale_after` reads stale. Staleness is a timer, not
/// evidence. The takeover therefore proceeds only on positive evidence that the
/// holder is gone: the pid is dead, or it is alive but no longer the supervisor
/// of this document (pid reuse / re-exec onto another document). A live pid
/// whose command line still names this document holds regardless of heartbeat
/// age.
pub fn supervisor_lease_holds_against_takeover(
    last_heartbeat: Option<u64>,
    supervisor_process_alive: bool,
    supervisor_process_owns_document: bool,
    now: u64,
    stale_after: Duration,
) -> bool {
    if !supervisor_process_alive {
        return false;
    }
    supervisor_process_owns_document
        || supervisor_lease_is_fresh_and_alive(last_heartbeat, true, now, stale_after)
}

/// `#supdrainlive` (GH #73) — whether the document's supervisor can actually
/// receive a `deferred_for_supervisor_drain` hand-off.
///
/// A hand-off is only valid if the receiver can receive. The `[focused-cycle]`
/// yield used to be emitted from a property of the QUEUE alone, so an agent was
/// told "NOT an operator stall" while the supervisor meant to drain it was dead,
/// silent, or mapping a stale binary whose recycle had been refused — and the
/// queue sat until a human re-triggered it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorDrainReadiness {
    /// A live supervisor on the installed binary that is provably this
    /// document's supervisor: its lease heartbeat is fresh, or its command line
    /// still names this document (`#codexstoplabel`).
    Ready { supervisor_pid: u32 },
    /// No lease row, no recorded pid, or the recorded pid is dead.
    NoLiveSupervisor,
    /// The recorded pid is alive, but its lease heartbeat is stale AND its
    /// command line does not name this document (pid reuse, a re-exec onto
    /// another document, or an unreadable `/proc`), so nothing proves it is
    /// still this document's supervisor.
    HeartbeatStale { supervisor_pid: u32 },
    /// The supervisor maps a stale agent-doc binary; it must recycle before it
    /// can be trusted to drain, and that recycle is not guaranteed to happen.
    StaleBinary { supervisor_pid: u32 },
}

impl SupervisorDrainReadiness {
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub const fn reason(self) -> &'static str {
        match self {
            Self::Ready { .. } => "ready",
            Self::NoLiveSupervisor => "no_live_supervisor",
            Self::HeartbeatStale { .. } => "supervisor_heartbeat_stale",
            Self::StaleBinary { .. } => "supervisor_binary_stale",
        }
    }

    pub const fn supervisor_pid(self) -> Option<u32> {
        match self {
            Self::Ready { supervisor_pid }
            | Self::HeartbeatStale { supervisor_pid }
            | Self::StaleBinary { supervisor_pid } => Some(supervisor_pid),
            Self::NoLiveSupervisor => None,
        }
    }
}

/// Classify supervisor drain readiness from already-observed facts. Fail-closed:
/// missing evidence is never read as readiness.
///
/// `#codexstoplabel`: the lease heartbeat is refreshed only on register,
/// lifecycle transitions and status reconcile, never periodically, so a live
/// supervisor reads stale whenever its agent's turn outlasts `stale_after`
/// (the sdk-dev Codex Stop at 17:51:16 came 8m23s after the last `ready`
/// transition, and was kept in-pane as `supervisor_heartbeat_stale` while pid
/// 1728757 was alive on the installed binary). Heartbeat age is a timer, not
/// evidence (`#netadv5` R6), so it is consulted only when positive evidence is
/// missing: an alive pid whose command line still names this document is a
/// receiver regardless of heartbeat age. A supervisor that is alive and owns
/// the document but never drains is caught by the falsifiable undrained
/// hand-off check (`#supdrainyieldfalsifiable`), not by this timer.
pub fn classify_supervisor_drain_readiness(
    supervisor_pid: Option<u32>,
    supervisor_process_alive: bool,
    supervisor_process_owns_document: bool,
    last_heartbeat: Option<u64>,
    now: u64,
    stale_after: Duration,
    binary_stale: bool,
) -> SupervisorDrainReadiness {
    let Some(supervisor_pid) = supervisor_pid.filter(|_| supervisor_process_alive) else {
        return SupervisorDrainReadiness::NoLiveSupervisor;
    };
    if binary_stale {
        return SupervisorDrainReadiness::StaleBinary { supervisor_pid };
    }
    if !supervisor_process_owns_document
        && !supervisor_lease_is_fresh_and_alive(last_heartbeat, true, now, stale_after)
    {
        return SupervisorDrainReadiness::HeartbeatStale { supervisor_pid };
    }
    SupervisorDrainReadiness::Ready { supervisor_pid }
}

/// `#supdrainyieldfalsifiable` (GH #73 §3) — how long a `[focused-cycle]` head
/// handed to the supervisor may stay queued before the hand-off is reported as
/// undrained instead of silently re-presented.
pub const SUPERVISOR_DRAIN_HANDOFF_UNDRAINED_AFTER: Duration = Duration::from_secs(300);

/// Age (seconds) of a supervisor-drain hand-off whose head is STILL the current
/// supervisor head past `undrained_after`. `None` when nothing was handed off,
/// the head changed (it drained, or a different head is now first), or the
/// hand-off is still inside its window. Pure: `now` is an input.
pub fn undrained_supervisor_handoff_age(
    handed_off_head_sha256: Option<&str>,
    handed_off_secs: Option<u64>,
    current_head_sha256: Option<&str>,
    now: u64,
    undrained_after: Duration,
) -> Option<u64> {
    let (Some(handed), Some(at), Some(current)) =
        (handed_off_head_sha256, handed_off_secs, current_head_sha256)
    else {
        return None;
    };
    if handed != current {
        return None;
    }
    let age = now.saturating_sub(at);
    (age >= undrained_after.as_secs()).then_some(age)
}

/// `#reregisterbound` (GH #75) — how long an editor-replica re-register request
/// may go unanswered before waiting stops counting as recovery.
pub const EDITOR_REREGISTER_UNANSWERED_AFTER: Duration = Duration::from_secs(45);

/// A pending-since record older than this belongs to an earlier episode and
/// restarts the window instead of escalating immediately.
pub const EDITOR_REREGISTER_EPISODE_TTL: Duration = Duration::from_secs(900);

/// What to do with a re-register request that reached a live endpoint but has
/// not (yet) produced a relay replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorReregisterWait {
    /// First request of an episode: record `now` as the start of the window.
    StartWindow,
    /// Still inside the window: keep treating re-register as the primary repair.
    Pending { age_secs: u64 },
    /// The window elapsed with the same condition still present: re-registering
    /// has not worked, so escalate instead of deferring forever.
    Unanswered { age_secs: u64 },
}

/// Classify a re-register wait from the recorded episode start. Pure: the
/// caller supplies `now`, so the bound is a function of observations, not a
/// timer.
pub fn classify_editor_reregister_wait(
    first_requested_secs: Option<u64>,
    now: u64,
    unanswered_after: Duration,
    episode_ttl: Duration,
) -> EditorReregisterWait {
    let Some(first) = first_requested_secs else {
        return EditorReregisterWait::StartWindow;
    };
    let age_secs = now.saturating_sub(first);
    if first > now || age_secs > episode_ttl.as_secs() {
        return EditorReregisterWait::StartWindow;
    }
    if age_secs >= unanswered_after.as_secs() {
        EditorReregisterWait::Unanswered { age_secs }
    } else {
        EditorReregisterWait::Pending { age_secs }
    }
}

pub const fn supervisor_lease_pid_is_foreign(supervisor_pid: Option<u32>, self_pid: u32) -> bool {
    match supervisor_pid {
        Some(pid) => pid != self_pid,
        None => false,
    }
}

pub fn default_control_plane_status() -> ControlPlaneStatus {
    ControlPlaneStatus {
        process_model: "project_scoped_single_process".to_string(),
        external_boundary: "controller_ipc".to_string(),
        state_authority: ".agent-doc/state.db".to_string(),
        projection_authority: "cold_recovery_output".to_string(),
        dispatch_actor: ControlPlaneActorStatus {
            role: "dispatch_actor".to_string(),
            authority: "mutating_command_admission".to_string(),
            state: "unknown".to_string(),
            owned_items: 0,
            categories: BTreeMap::new(),
        },
        store_actor: ControlPlaneActorStatus {
            role: "store_actor".to_string(),
            authority: "sqlite_write_serialization".to_string(),
            state: "unknown".to_string(),
            owned_items: 0,
            categories: BTreeMap::new(),
        },
        session_actors: ControlPlaneActorStatus {
            role: "session_actor".to_string(),
            authority: "in_memory_actor_map".to_string(),
            state: "unknown".to_string(),
            owned_items: 0,
            categories: BTreeMap::new(),
        },
        supervisor_adapters: ControlPlaneActorStatus {
            role: "supervisor_adapter".to_string(),
            authority: "managed_harness_child".to_string(),
            state: "unknown".to_string(),
            owned_items: 0,
            categories: BTreeMap::new(),
        },
        projection_workers: ControlPlaneActorStatus {
            role: "projection_worker".to_string(),
            authority: "cold_recovery_projection".to_string(),
            state: "unknown".to_string(),
            owned_items: 0,
            categories: BTreeMap::new(),
        },
    }
}

pub fn status_categories<const N: usize>(pairs: [(&str, usize); N]) -> BTreeMap<String, usize> {
    pairs
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

pub fn control_plane_status(
    active: bool,
    counts: ControlPlaneStoreCounts,
    memory_categories: Option<BTreeMap<String, usize>>,
) -> ControlPlaneStatus {
    let actor_state = if active { "ready" } else { "offline" };
    let store_state = if active { "ready" } else { "durable_offline" };
    let mut session_categories = memory_categories
        .unwrap_or_else(|| status_categories([("actor_records", counts.live_actor_documents)]));
    session_categories.insert("queue_heads".to_string(), counts.queue_heads);
    session_categories.insert("queue_controls".to_string(), counts.queue_controls);
    session_categories.insert("queue_backpressure".to_string(), counts.queue_backpressure);
    session_categories.insert("document_cycles".to_string(), counts.document_cycles);
    session_categories.insert("pending_mutations".to_string(), counts.pending_mutations);
    let session_owned_items = session_categories
        .get("actor_records")
        .copied()
        .unwrap_or(counts.live_actor_documents)
        + counts.queue_heads
        + counts.queue_controls
        + counts.queue_backpressure
        + counts.document_cycles
        + counts.pending_mutations;

    ControlPlaneStatus {
        dispatch_actor: ControlPlaneActorStatus {
            state: actor_state.to_string(),
            owned_items: counts.dispatch_receipts,
            categories: status_categories([("dispatch_receipts", counts.dispatch_receipts)]),
            ..default_control_plane_status().dispatch_actor
        },
        store_actor: ControlPlaneActorStatus {
            state: store_state.to_string(),
            owned_items: counts.total_authoritative_rows(),
            categories: status_categories([
                ("actor_documents", counts.actor_documents),
                ("actor_transitions", counts.actor_transitions),
                ("supervisor_leases", counts.supervisor_leases),
                ("dispatch_receipts", counts.dispatch_receipts),
                ("queue_heads", counts.queue_heads),
                ("queue_controls", counts.queue_controls),
                ("queue_backpressure", counts.queue_backpressure),
                ("document_cycles", counts.document_cycles),
                ("pending_mutations", counts.pending_mutations),
                ("projection_diagnostics", counts.projection_diagnostics),
                ("admin_operations", counts.admin_operations),
                ("crash_recovery_markers", counts.crash_recovery_markers),
                ("layout_states", counts.layout_states),
            ]),
            ..default_control_plane_status().store_actor
        },
        session_actors: ControlPlaneActorStatus {
            state: actor_state.to_string(),
            owned_items: session_owned_items,
            categories: session_categories,
            ..default_control_plane_status().session_actors
        },
        supervisor_adapters: ControlPlaneActorStatus {
            state: actor_state.to_string(),
            owned_items: counts.supervisor_leases,
            categories: status_categories([("supervisor_leases", counts.supervisor_leases)]),
            ..default_control_plane_status().supervisor_adapters
        },
        projection_workers: ControlPlaneActorStatus {
            state: actor_state.to_string(),
            owned_items: counts.projection_diagnostics,
            categories: status_categories([(
                "projection_diagnostics",
                counts.projection_diagnostics,
            )]),
            ..default_control_plane_status().projection_workers
        },
        ..default_control_plane_status()
    }
}

pub fn controller_status_from_bootstrap(
    bootstrap: &ControllerBootstrapStatusFacts,
    active: bool,
    stale_duplicate_pids: Vec<u32>,
    freshness: ControllerFreshnessStatus,
    control_plane: ControlPlaneStatus,
) -> ControllerStatus {
    ControllerStatus {
        active,
        project_root: bootstrap.project_root.clone(),
        socket_path: bootstrap.socket_path.clone(),
        launch_mode: Some(bootstrap.launch_mode),
        bootstrap_epoch: Some(bootstrap.bootstrap_epoch),
        pid: Some(bootstrap.pid),
        controller_binary: bootstrap.controller_binary.clone(),
        controller_generation: Some(bootstrap.controller_generation),
        handoff_state: Some(bootstrap.handoff_state),
        handoff_started_at: bootstrap.handoff_started_at,
        previous_controller_pid: bootstrap.previous_controller_pid,
        stale_duplicate_pids,
        freshness: Some(freshness),
        control_plane,
    }
}

pub fn inactive_controller_status(
    project_root: &Path,
    socket_path: PathBuf,
    bootstrap: Option<&ControllerBootstrapStatusFacts>,
    stale_duplicate_pids: Vec<u32>,
    freshness: ControllerFreshnessStatus,
    control_plane: ControlPlaneStatus,
) -> ControllerStatus {
    ControllerStatus {
        active: false,
        project_root: project_root.to_path_buf(),
        socket_path,
        launch_mode: bootstrap.map(|state| state.launch_mode),
        bootstrap_epoch: bootstrap.map(|state| state.bootstrap_epoch),
        pid: bootstrap.map(|state| state.pid),
        controller_binary: bootstrap.and_then(|state| state.controller_binary.clone()),
        controller_generation: bootstrap.map(|state| state.controller_generation),
        handoff_state: bootstrap.map(|state| state.handoff_state),
        handoff_started_at: bootstrap.and_then(|state| state.handoff_started_at),
        previous_controller_pid: bootstrap.and_then(|state| state.previous_controller_pid),
        stale_duplicate_pids,
        freshness: Some(freshness),
        control_plane,
    }
}

pub fn controller_freshness_status(facts: ControllerFreshnessFacts) -> ControllerFreshnessStatus {
    let controller = controller_process_freshness_from_inodes(
        "controller",
        facts.controller_pid,
        facts.controller_running_inode,
        facts.installed_inode,
    );
    let route_owned_supervisor = facts.route_owned_supervisor_pid.map(|pid| {
        controller_process_freshness_from_inodes(
            "route_owned_supervisor",
            Some(pid),
            facts.route_owned_supervisor_running_inode,
            facts.installed_inode,
        )
    });
    let mut processes = vec![&controller];
    if let Some(supervisor) = route_owned_supervisor.as_ref() {
        processes.push(supervisor);
    }
    let guidance = if processes.iter().any(|process| process.stale) {
        "stale: one or more long-running agent-doc processes map a different binary inode; recycle or restart at an idle boundary".to_string()
    } else if processes
        .iter()
        .all(|process| process.matches_installed == Some(true))
    {
        "fresh: controller/supervisor inode identity matches the installed agent-doc binary"
            .to_string()
    } else {
        "partial: inode proof unavailable for one or more processes; restart only if behavior remains stale".to_string()
    };
    ControllerFreshnessStatus {
        installed_binary: facts.installed_binary,
        installed_inode: facts.installed_inode,
        controller,
        route_owned_supervisor,
        guidance,
    }
}

pub fn controller_process_freshness_from_inodes(
    role: &str,
    pid: Option<u32>,
    running_inode: Option<u64>,
    installed_inode: Option<u64>,
) -> ControllerProcessFreshness {
    let matches_installed = match (running_inode, installed_inode) {
        (Some(running), Some(installed)) => Some(running == installed),
        _ => None,
    };
    let stale = matches_installed == Some(false);
    let guidance = match matches_installed {
        Some(true) => {
            format!("fresh: {role} running inode matches the installed agent-doc binary")
        }
        Some(false) => {
            format!(
                "stale: {role} running inode differs from the installed agent-doc binary; recycle or restart at an idle boundary"
            )
        }
        None => {
            format!(
                "unknown: {role} running or installed inode unavailable; inspect /proc/<pid>/exe on Linux or restart if behavior remains stale"
            )
        }
    };
    ControllerProcessFreshness {
        role: role.to_string(),
        pid,
        running_inode,
        installed_inode,
        matches_installed,
        stale,
        guidance,
    }
}

pub fn parse_handoff_state(
    raw: &str,
) -> Result<ControllerHandoffState, ParseControllerHandoffStateError> {
    match raw {
        "stable" => Ok(ControllerHandoffState::Stable),
        "preparing" => Ok(ControllerHandoffState::Preparing),
        "promoted" => Ok(ControllerHandoffState::Promoted),
        "retiring" => Ok(ControllerHandoffState::Retiring),
        "failed" => Ok(ControllerHandoffState::Failed),
        other => Err(ParseControllerHandoffStateError {
            raw: other.to_string(),
        }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseControllerHandoffStateError {
    raw: String,
}

impl fmt::Display for ParseControllerHandoffStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown controller handoff state: {}", self.raw)
    }
}

impl Error for ParseControllerHandoffStateError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_handoff_is_reported_only_when_the_same_head_outlives_its_window() {
        let after = Duration::from_secs(300);
        let age = |handed, at, current| {
            undrained_supervisor_handoff_age(handed, at, current, 10_000, after)
        };
        // Same head still queued past the window: report its age.
        assert_eq!(age(Some("h1"), Some(9_000), Some("h1")), Some(1_000));
        // Inside the window: not yet a stall.
        assert_eq!(age(Some("h1"), Some(9_900), Some("h1")), None);
        // The head drained or changed: the hand-off was honoured.
        assert_eq!(age(Some("h1"), Some(9_000), Some("h2")), None);
        assert_eq!(age(Some("h1"), Some(9_000), None), None);
        // Nothing handed off.
        assert_eq!(age(None, None, Some("h1")), None);
    }

    #[test]
    fn editor_reregister_wait_is_bounded() {
        let after = Duration::from_secs(45);
        let ttl = Duration::from_secs(900);
        let classify = |first| classify_editor_reregister_wait(first, 10_000, after, ttl);
        assert_eq!(classify(None), EditorReregisterWait::StartWindow);
        assert_eq!(
            classify(Some(9_990)),
            EditorReregisterWait::Pending { age_secs: 10 }
        );
        // GH #75: three refusals minutes apart on the same condition must stop
        // deferring to a re-register that never answers.
        assert_eq!(
            classify(Some(9_955)),
            EditorReregisterWait::Unanswered { age_secs: 45 }
        );
        assert_eq!(
            classify(Some(9_200)),
            EditorReregisterWait::Unanswered { age_secs: 800 }
        );
        // An old episode's record restarts the window rather than escalating.
        assert_eq!(classify(Some(5_000)), EditorReregisterWait::StartWindow);
        // A future-stamped record (clock skew) is not evidence of waiting.
        assert_eq!(classify(Some(20_000)), EditorReregisterWait::StartWindow);
    }

    #[test]
    fn supervisor_drain_readiness_fails_closed_on_every_missing_fact() {
        let stale_after = Duration::from_secs(60);
        let classify = |pid, alive, heartbeat, binary_stale| {
            classify_supervisor_drain_readiness(
                pid,
                alive,
                false,
                heartbeat,
                1_000,
                stale_after,
                binary_stale,
            )
        };
        assert_eq!(
            classify(Some(7), true, Some(990), false),
            SupervisorDrainReadiness::Ready { supervisor_pid: 7 }
        );
        assert_eq!(
            classify(None, true, Some(990), false),
            SupervisorDrainReadiness::NoLiveSupervisor
        );
        assert_eq!(
            classify(Some(7), false, Some(990), false),
            SupervisorDrainReadiness::NoLiveSupervisor
        );
        assert_eq!(
            classify(Some(7), true, None, false),
            SupervisorDrainReadiness::HeartbeatStale { supervisor_pid: 7 }
        );
        assert_eq!(
            classify(Some(7), true, Some(100), false),
            SupervisorDrainReadiness::HeartbeatStale { supervisor_pid: 7 }
        );
        // GH #73: an 18h-old supervisor mapping a stale binary is never a receiver,
        // even with a fresh heartbeat.
        let stale = classify(Some(7), true, Some(990), true);
        assert_eq!(
            stale,
            SupervisorDrainReadiness::StaleBinary { supervisor_pid: 7 }
        );
        assert!(!stale.is_ready());
        assert_eq!(stale.reason(), "supervisor_binary_stale");
    }

    /// `#codexstoplabel`: the sdk-dev Codex Stop at 2026-10-20T17:51:16Z kept the
    /// queue in-pane as `supervisor_heartbeat_stale` although supervisor pid
    /// 1728757 was alive, re-exec'd onto the installed binary, and still named
    /// `tasks/sdk/sdk-dev.md` on its command line. Its lease heartbeat was last
    /// written by the 17:42:53 `ready` transition: 503 s old, past the 60 s
    /// window, because nothing refreshes it during a turn. Heartbeat age is a
    /// timer, not evidence; positive document ownership makes it a receiver.
    #[test]
    fn supervisor_drain_readiness_trusts_document_ownership_over_heartbeat_age() {
        let stale_after = Duration::from_secs(60);
        let last_ready_transition = 1_792_518_173;
        let codex_stop = 1_792_518_676;
        assert_eq!(codex_stop - last_ready_transition, 503);
        let classify = |owns_document, heartbeat, binary_stale| {
            classify_supervisor_drain_readiness(
                Some(1_728_757),
                true,
                owns_document,
                heartbeat,
                codex_stop,
                stale_after,
                binary_stale,
            )
        };

        // The incident: alive, owns the document, installed binary, idle lease.
        let incident = classify(true, Some(last_ready_transition), false);
        assert_eq!(
            incident,
            SupervisorDrainReadiness::Ready {
                supervisor_pid: 1_728_757
            }
        );
        assert_eq!(incident.reason(), "ready");
        // Ownership needs no heartbeat row at all.
        assert!(classify(true, None, false).is_ready());

        // Without ownership proof the stale heartbeat still fails closed: a
        // reused pid or a supervisor re-exec'd onto another document is not a
        // receiver.
        assert_eq!(
            classify(false, Some(last_ready_transition), false),
            SupervisorDrainReadiness::HeartbeatStale {
                supervisor_pid: 1_728_757
            }
        );
        // A fresh heartbeat alone remains sufficient.
        assert!(classify(false, Some(codex_stop - 60), false).is_ready());

        // Ownership never overrides a stale binary or a dead pid.
        assert_eq!(
            classify(true, Some(codex_stop), true),
            SupervisorDrainReadiness::StaleBinary {
                supervisor_pid: 1_728_757
            }
        );
        assert_eq!(
            classify_supervisor_drain_readiness(
                Some(1_728_757),
                false,
                true,
                Some(codex_stop),
                codex_stop,
                stale_after,
                false,
            ),
            SupervisorDrainReadiness::NoLiveSupervisor
        );
    }

    fn identity(version: &str, len: u64) -> ControllerBinaryIdentity {
        ControllerBinaryIdentity {
            path: PathBuf::from("/tmp/agent-doc"),
            version: version.to_string(),
            len,
            modified_secs: 1_000,
            modified_nanos: 7,
        }
    }

    fn test_controller_status(
        active: bool,
        controller_binary: Option<ControllerBinaryIdentity>,
    ) -> ControllerStatus {
        ControllerStatus {
            active,
            project_root: PathBuf::from("/tmp/project"),
            socket_path: PathBuf::from("/tmp/project/.agent-doc/controller.sock"),
            launch_mode: Some(LaunchMode::Lazy),
            bootstrap_epoch: Some(1),
            pid: Some(166599),
            controller_binary,
            controller_generation: Some(1),
            handoff_state: Some(ControllerHandoffState::Stable),
            handoff_started_at: None,
            previous_controller_pid: None,
            stale_duplicate_pids: Vec::new(),
            freshness: None,
            control_plane: default_control_plane_status(),
        }
    }

    #[test]
    fn controller_binary_identity_match_is_strict_and_fail_open() {
        let current = identity("1.2.3", 42);
        let mut changed = current.clone();
        changed.modified_nanos = changed.modified_nanos.wrapping_add(1);

        assert!(controller_binary_identity_matches(
            Some(&current),
            Some(&current)
        ));
        assert!(!controller_binary_identity_matches(None, Some(&current)));
        assert!(!controller_binary_identity_matches(Some(&current), None));
        assert!(!controller_binary_identity_matches(
            Some(&changed),
            Some(&current)
        ));
    }

    #[test]
    fn process_binary_staleness_compares_recorded_and_current_identity() {
        let current = identity("1.2.3", 42);
        let stale = identity("1.2.2", 41);

        assert!(!process_binary_is_stale(None, Some(&current)));
        assert!(!process_binary_is_stale(Some(&current), None));
        assert!(!process_binary_is_stale(Some(&current), Some(&current)));
        assert!(process_binary_is_stale(Some(&stale), Some(&current)));
    }

    #[test]
    fn binary_replacement_is_directional_and_accepts_same_version_rebuilds() {
        let recorded = identity("1.2.3", 42);
        let newer_version = identity("1.2.4", 41);
        let older_version = identity("1.2.2", 99);
        let mut newer_build = recorded.clone();
        newer_build.modified_nanos += 1;
        let mut older_build = recorded.clone();
        older_build.modified_nanos -= 1;

        assert!(controller_binary_identity_is_newer(
            Some(&newer_version),
            Some(&recorded)
        ));
        assert!(!controller_binary_identity_is_newer(
            Some(&older_version),
            Some(&recorded)
        ));
        assert!(controller_binary_identity_is_newer(
            Some(&newer_build),
            Some(&recorded)
        ));
        assert!(!controller_binary_identity_is_newer(
            Some(&older_build),
            Some(&recorded)
        ));
        assert!(!controller_binary_identity_is_newer(None, Some(&recorded)));
    }

    fn identity_at(path: &str, version: &str, modified_secs: u64) -> ControllerBinaryIdentity {
        ControllerBinaryIdentity {
            path: PathBuf::from(path),
            version: version.to_string(),
            len: 70_000_000,
            modified_secs,
            modified_nanos: 0,
        }
    }

    /// `recyclestorm` (haiven-dev 2026-11-04): a supervisor on
    /// `target/release` re-linked after `make install-full` copied the same
    /// 0.35.568 build to `~/.cargo/bin` must not ask the controller running
    /// `~/.cargo/bin` to be replaced — that recycled it 204 times in ~3h.
    #[test]
    fn recyclestorm_same_version_copy_at_another_path_is_not_a_replacement() {
        let controller = identity_at("/home/u/.cargo/bin/agent-doc", "0.35.568", 100);
        let client = identity_at("/src/agent-doc/target/release/agent-doc", "0.35.568", 200);
        assert!(
            controller_binary_identity_is_newer(Some(&client), Some(&controller)),
            "precondition: the bare mtime predicate calls the copy newer"
        );
        assert!(!client_binary_warrants_controller_replacement(
            Some(&client),
            Some(&controller)
        ));
    }

    #[test]
    fn recyclestorm_same_path_rebuild_and_newer_version_still_replace() {
        let controller = identity_at("/home/u/.cargo/bin/agent-doc", "0.35.568", 100);
        // `make install` over the controller's own path: same version, later mtime.
        let rebuild = identity_at("/home/u/.cargo/bin/agent-doc", "0.35.568", 101);
        assert!(client_binary_warrants_controller_replacement(
            Some(&rebuild),
            Some(&controller)
        ));
        // A strictly newer version replaces from any path, even with an older mtime.
        let newer = identity_at("/src/agent-doc/target/release/agent-doc", "0.35.569", 50);
        assert!(client_binary_warrants_controller_replacement(
            Some(&newer),
            Some(&controller)
        ));
        // Older version, older same-path build, or unknown identity: never.
        let older = identity_at("/home/u/.cargo/bin/agent-doc", "0.35.567", 900);
        assert!(!client_binary_warrants_controller_replacement(
            Some(&older),
            Some(&controller)
        ));
        let older_build = identity_at("/home/u/.cargo/bin/agent-doc", "0.35.568", 99);
        assert!(!client_binary_warrants_controller_replacement(
            Some(&older_build),
            Some(&controller)
        ));
        assert!(!client_binary_warrants_controller_replacement(
            None,
            Some(&controller)
        ));
        assert!(!client_binary_warrants_controller_replacement(
            Some(&rebuild),
            None
        ));
    }

    #[test]
    fn default_controller_generation_is_initial_generation() {
        assert_eq!(default_controller_generation(), 1);
    }

    #[test]
    fn controller_restart_recovery_needed_requires_generation_or_previous_pid() {
        assert!(!controller_restart_recovery_needed(0, None));
        assert!(!controller_restart_recovery_needed(
            default_controller_generation(),
            None
        ));
        assert!(controller_restart_recovery_needed(
            default_controller_generation() + 1,
            None
        ));
        assert!(controller_restart_recovery_needed(
            default_controller_generation(),
            Some(42)
        ));
    }

    #[test]
    fn crash_recovery_stats_classify_markers_and_summary_payload() {
        let mut stats = CrashRecoveryStats::new(3);

        assert_eq!(stats.record_supervisor_lease_reconcile(true), "reattached");
        assert_eq!(stats.record_supervisor_lease_reconcile(false), "stale");
        assert_eq!(stats.record_dispatch_receipt_reconcile(false), "retryable");
        assert_eq!(stats.record_dispatch_receipt_reconcile(true), "blocked");
        assert_eq!(stats.record_open_closeout_preserved(), "preserved");
        stats.record_projection_emitted();

        assert_eq!(
            stats,
            CrashRecoveryStats {
                actor_records: 3,
                supervisor_reattached: 1,
                supervisor_stale: 1,
                dispatch_retryable: 1,
                dispatch_blocked: 1,
                open_cycles_preserved: 1,
                projections_emitted: 1,
            }
        );
        assert_eq!(
            stats.completion_payload(),
            "actor_records=3 supervisor_reattached=1 supervisor_stale=1 dispatch_retryable=1 dispatch_blocked=1 open_cycles_preserved=1 projections_emitted=1"
        );
    }

    #[test]
    fn crash_recovery_marker_payloads_fill_unknowns() {
        assert_eq!(
            supervisor_lease_reconcile_payload("session-1", "%1", Some("ready"), Some(42)),
            "session=session-1 pane=%1 runtime_state=ready heartbeat=42"
        );
        assert_eq!(
            supervisor_lease_reconcile_payload("session-1", "%1", None, None),
            "session=session-1 pane=%1 runtime_state=unknown heartbeat=unknown"
        );
        assert_eq!(
            dispatch_receipt_reconcile_payload(
                7,
                "dispatch",
                Some("accepted"),
                Some("accepted_only"),
                false,
            ),
            "receipt_id=7 command_kind=dispatch result_status=accepted proof_scope=accepted_only dispatch_start_proven=false"
        );
        assert_eq!(
            dispatch_receipt_reconcile_payload(8, "dispatch", None, None, true),
            "receipt_id=8 command_kind=dispatch result_status=unknown proof_scope=unknown dispatch_start_proven=true"
        );
        assert_eq!(
            open_closeout_preserved_payload("cycle-1", "closing", Some("head-1")),
            "cycle_id=cycle-1 state=closing queue_head_id=head-1"
        );
        assert_eq!(
            open_closeout_preserved_payload("cycle-1", "closing", None),
            "cycle_id=cycle-1 state=closing queue_head_id=none"
        );
    }

    #[test]
    fn identity_version_prefers_injected_binary_version() {
        assert_eq!(
            resolve_controller_identity_version(Some("0.34.30"), "0.1.0"),
            "0.34.30"
        );
    }

    #[test]
    fn identity_version_falls_back_to_crate_version() {
        assert_eq!(
            resolve_controller_identity_version(None, "0.34.66"),
            "0.34.66"
        );
    }

    #[test]
    fn stale_supervisor_warning_message_fires_for_active_stale_controller() {
        let current = identity("1.2.3", 42);
        let stale = identity("1.2.2", 41);
        let status = test_controller_status(true, Some(stale));

        let msg = supervisor_stale_warning_message(&status, Some(&current))
            .expect("an active host on a stale binary must warn");
        assert!(msg.contains("pid 166599"), "message: {msg}");
        assert!(msg.contains("launched as 1.2.2"), "message: {msg}");
        assert!(msg.contains("STALE"), "message: {msg}");
        assert!(msg.contains("agent-doc admin recycle"), "message: {msg}");
        assert!(
            msg.contains("agent-doc session restart-supervisor <FILE>"),
            "message: {msg}"
        );
        assert!(!msg.contains("--force"), "message: {msg}");
        assert!(!msg.contains("interrupt-clear"), "message: {msg}");
    }

    #[test]
    fn stale_supervisor_warning_message_is_none_for_inactive_or_fresh() {
        let current = identity("1.2.3", 42);
        let stale = identity("1.2.2", 41);

        assert!(
            supervisor_stale_warning_message(
                &test_controller_status(false, Some(stale)),
                Some(&current)
            )
            .is_none()
        );
        assert!(
            supervisor_stale_warning_message(
                &test_controller_status(true, Some(current.clone())),
                Some(&current)
            )
            .is_none()
        );
        assert!(
            supervisor_stale_warning_message(&test_controller_status(true, None), Some(&current))
                .is_none()
        );
        assert!(
            supervisor_stale_warning_message(&test_controller_status(true, Some(current)), None)
                .is_none()
        );
    }

    #[test]
    fn stale_supervisor_host_warning_message_uses_non_destructive_refresh() {
        let msg = host_supervisor_stale_warning_message(166599);
        assert!(msg.contains("pid 166599"), "message: {msg}");
        assert!(msg.contains("STALE"), "message: {msg}");
        assert!(msg.contains("agent-doc admin recycle"), "message: {msg}");
        assert!(
            msg.contains("agent-doc session restart-supervisor <FILE>"),
            "message: {msg}"
        );
        assert!(msg.contains("idle boundary"), "message: {msg}");
        assert!(msg.contains("refuses busy panes"), "message: {msg}");
        assert!(!msg.contains("--force"), "message: {msg}");
        assert!(!msg.contains("interrupt-clear"), "message: {msg}");
    }

    #[test]
    fn stale_supervisor_warning_drops_manual_remedy_once_recycle_is_scheduled() {
        let msg = host_supervisor_stale_warning_message(19503);
        let scheduled = stale_supervisor_warning_with_recycle_status(
            &msg,
            "requested project_root=/p checkpoint=deferred",
        );
        assert!(scheduled.contains("pid 19503"), "{scheduled}");
        assert!(scheduled.contains("already scheduled"), "{scheduled}");
        assert!(scheduled.contains("no operator action"), "{scheduled}");
        assert!(!scheduled.contains("Refresh it"), "{scheduled}");
        assert!(scheduled.contains("checkpoint=deferred"), "{scheduled}");

        // A refused request keeps the manual remedy.
        let refused = stale_supervisor_warning_with_recycle_status(&msg, "refused reason=x");
        assert!(refused.contains("agent-doc admin recycle"), "{refused}");
        assert!(refused.contains("request status: refused"), "{refused}");
    }

    /// GH #235 regression: the exact two lines one `agent-doc session-check`
    /// run printed during a live turn after a mid-turn upgrade.
    const GH235_CLI_ENTRY_STATUS: &str =
        "requested project_root=... checkpoint=deferred editor_replica_reregister=requested";

    fn gh235_cli_entry_line() -> String {
        format!(
            "[agent-doc] {}",
            stale_supervisor_warning_with_recycle_status(
                &host_supervisor_stale_warning_message(447662),
                GH235_CLI_ENTRY_STATUS,
            )
        )
    }

    fn stale_supervisor_lines(lines: &[String]) -> Vec<&String> {
        lines
            .iter()
            .filter(|line| line.contains("STALE agent-doc binary"))
            .collect()
    }

    #[test]
    fn gh235_reproduces_the_contradictory_pair_from_the_issue() {
        // Before the fix, session-check pushed the RAW message, ending in the
        // manual remedy, right after the CLI entry's scheduled form.
        let before = [
            gh235_cli_entry_line(),
            format!(
                "[session-check] WARNING: {}",
                host_supervisor_stale_warning_message(447662)
            ),
        ];
        assert_eq!(
            before[0],
            "[agent-doc] the route-owned host supervisor (pid 447662) serving this document is \
             mapping a STALE agent-doc binary while a newer build is installed, so it can keep \
             producing File Cache Conflict / IPC-drift dialogs (#fcc0/#ipcdrift). A safe-boundary \
             recycle is already scheduled, so no operator action is needed: the supervisor \
             re-execs onto the installed build at its next idle boundary (after a mid-turn \
             install, when this cycle closes). Do not run `agent-doc admin recycle` or \
             `restart-supervisor` for this. Recycle request status: requested project_root=... \
             checkpoint=deferred editor_replica_reregister=requested."
        );
        assert_eq!(
            before[1],
            "[session-check] WARNING: the route-owned host supervisor (pid 447662) serving this \
             document is mapping a STALE agent-doc binary while a newer build is installed, so it \
             can keep producing File Cache Conflict / IPC-drift dialogs (#fcc0/#ipcdrift). \
             Refresh it without discarding the live turn: `agent-doc admin recycle` (recycles at \
             the next idle boundary) or `agent-doc session restart-supervisor <FILE>` (refuses \
             busy panes)."
        );
        // Same supervisor, same condition key: the ledger recognises them.
        assert_eq!(
            stale_supervisor_warning_condition(before[0].trim_start_matches("[agent-doc] ")),
            stale_supervisor_warning_condition(
                before[1].trim_start_matches("[session-check] WARNING: ")
            ),
        );
    }

    #[test]
    fn gh235_one_run_prints_at_most_one_stale_supervisor_line_without_remedy() {
        let now = 1_000;
        let mut ledger = StaleSupervisorWarningLedger::default();
        let mut lines = Vec::new();

        // CLI entry: scheduled the recycle, printed the scheduled form.
        let cli = gh235_cli_entry_line();
        ledger.record_shown(cli.trim_start_matches("[agent-doc] "), now);
        lines.push(cli);

        // session-check's read-only report observes the outstanding request.
        let outstanding =
            pending_recycle_request_status(Some(("stale_supervisor_turn_stage", now)));
        let report = stale_supervisor_warning_for_display(
            &host_supervisor_stale_warning_message(447662),
            outstanding.as_deref(),
        );
        assert!(!report.contains("Refresh it"), "{report}");
        assert!(report.contains("already scheduled"), "{report}");
        if ledger.admit(&report, now + 1) {
            lines.push(format!("[session-check] WARNING: {report}"));
        }

        let stale = stale_supervisor_lines(&lines);
        assert_eq!(stale.len(), 1, "{lines:#?}");
        for line in &lines {
            assert!(
                !line.contains("Refresh it"),
                "manual remedy printed: {line}"
            );
            assert!(
                !line.contains("Restart it"),
                "manual remedy printed: {line}"
            );
        }
    }

    #[test]
    fn gh235_read_only_report_without_cli_entry_uses_scheduled_form() {
        // A run that skipped the CLI-entry probe (or a later closeout report)
        // still never prints the remedy beside an outstanding request.
        let mut ledger = StaleSupervisorWarningLedger::default();
        let outstanding = pending_recycle_request_status(Some(("supervisor_binary_stale", 5)));
        let report = stale_supervisor_warning_for_display(
            &host_supervisor_stale_warning_message(447662),
            outstanding.as_deref(),
        );
        assert!(ledger.admit(&report, 10));
        assert!(report.contains("already scheduled"), "{report}");
        assert!(report.contains("requested (outstanding)"), "{report}");
        assert!(!report.contains("Refresh it"), "{report}");
        // The closeout path's second look at the same supervisor stays silent.
        assert!(!ledger.admit(&report, 11));
    }

    #[test]
    fn gh235_no_scheduled_recycle_keeps_the_manual_remedy() {
        assert_eq!(pending_recycle_request_status(None), None);
        let raw = host_supervisor_stale_warning_message(447662);
        let shown = stale_supervisor_warning_for_display(&raw, None);
        assert_eq!(shown, raw);
        assert!(shown.contains("Refresh it without discarding the live turn"));
        let refused = stale_supervisor_warning_for_display(&raw, Some("request_skipped reason=x"));
        assert!(refused.contains("agent-doc admin recycle"), "{refused}");
        assert!(
            refused.contains("request status: request_skipped"),
            "{refused}"
        );
    }

    /// GH #494: the exact status the five-day wedge printed, once the
    /// request is past its consumption bound, must stop saying no operator
    /// action is needed and must name the blocker, its age, and the remedy.
    #[test]
    fn gh494_overdue_recycle_status_is_not_scheduled_and_names_the_blocker() {
        let msg = host_supervisor_stale_warning_message(447662);
        let requested =
            "requested project_root=/p checkpoint=detached editor_replica_reregister=requested";
        // Within the bound: unchanged #stalewarnscheduled behaviour.
        let scheduled = stale_supervisor_warning_with_recycle_status(&msg, requested);
        assert!(scheduled.contains("no operator action"), "{scheduled}");

        let overdue = OverdueStaleRecycle {
            age_secs: 369_000,
            blocker: Some(StaleRecycleCycleBlocker {
                cycle_id: "cycle-1796840980051".to_string(),
                phase: "preflight_started".to_string(),
                captured: false,
            }),
        };
        let status = overdue.annotate(requested);
        assert_eq!(OverdueStaleRecycle::parse(&status), Some(overdue.clone()));
        assert!(!recycle_status_is_scheduled(&status), "{status}");

        let warning = stale_supervisor_warning_with_recycle_status(&msg, &status);
        assert!(!warning.contains("no operator action"), "{warning}");
        assert!(!warning.contains("already scheduled"), "{warning}");
        assert!(!warning.contains("Do not run"), "{warning}");
        assert!(warning.contains("pid 447662"), "{warning}");
        assert!(warning.contains("369000s ago"), "{warning}");
        assert!(warning.contains("`cycle-1796840980051`"), "{warning}");
        assert!(warning.contains("`preflight_started`"), "{warning}");
        assert!(warning.contains("reason=agent_doc_cycle_open"), "{warning}");
        assert!(
            warning.contains("agent-doc session cancel-turn <FILE>"),
            "{warning}"
        );
        assert!(
            warning.contains("agent-doc admin kill-supervisor <FILE>"),
            "{warning}"
        );
        // Same condition key as the scheduled form: the dedupe ledger still
        // recognises both as one stale supervisor.
        assert_eq!(
            stale_supervisor_warning_condition(&warning),
            stale_supervisor_warning_condition(&scheduled)
        );
    }

    #[test]
    fn gh494_overdue_captured_cycle_points_at_session_check() {
        let overdue = OverdueStaleRecycle {
            age_secs: 600,
            blocker: Some(StaleRecycleCycleBlocker {
                cycle_id: "cycle-7".to_string(),
                phase: "response_captured".to_string(),
                captured: true,
            }),
        };
        let warning = stale_supervisor_warning_with_recycle_status(
            &host_supervisor_stale_warning_message(7),
            &overdue.annotate("requested x"),
        );
        assert!(
            warning.contains("agent-doc session-check <FILE>"),
            "{warning}"
        );
        assert!(!warning.contains("cancel-turn"), "{warning}");
    }

    /// GH #494 root cause 2: a request no open cycle explains (for example a
    /// supervisor that predates the recycle protocol) falls back to the
    /// manual remedy instead of "already scheduled".
    #[test]
    fn gh494_unexplained_overdue_recycle_falls_back_to_replacing_the_supervisor() {
        let overdue = OverdueStaleRecycle {
            age_secs: 900,
            blocker: None,
        };
        let status = overdue
            .annotate("requested (outstanding) reason=supervisor_binary_stale requested_secs=1");
        assert_eq!(OverdueStaleRecycle::parse(&status), Some(overdue));
        for message in [
            host_supervisor_stale_warning_message(9),
            supervisor_stale_warning_message(
                &test_controller_status(true, Some(identity("1.2.2", 41))),
                Some(&identity("1.2.3", 42)),
            )
            .unwrap(),
        ] {
            let warning = stale_supervisor_warning_for_display(&message, Some(&status));
            assert!(!warning.contains("no operator action"), "{warning}");
            assert!(
                warning.contains("has not consumed the request"),
                "{warning}"
            );
            assert!(
                warning.contains("agent-doc admin kill-supervisor <FILE>"),
                "{warning}"
            );
        }
        // A status without the overdue tokens never parses as overdue.
        assert_eq!(OverdueStaleRecycle::parse("requested x"), None);
        assert_eq!(OverdueStaleRecycle::parse("refused reason=x"), None);
    }

    #[test]
    fn gh235_controller_stale_warning_drops_its_remedy_once_scheduled() {
        let current = identity("1.2.3", 42);
        let stale = identity("1.2.2", 41);
        let msg = supervisor_stale_warning_message(
            &test_controller_status(true, Some(stale)),
            Some(&current),
        )
        .unwrap();
        let scheduled = stale_supervisor_warning_for_display(&msg, Some("requested x"));
        assert!(scheduled.contains("already scheduled"), "{scheduled}");
        assert!(!scheduled.contains("Restart it"), "{scheduled}");
        assert!(scheduled.contains("(#fcc0/#ipcdrift)."), "{scheduled}");
    }

    #[test]
    fn gh235_ledger_reports_a_still_stale_supervisor_again_after_the_window() {
        let mut ledger = StaleSupervisorWarningLedger::default();
        let raw = host_supervisor_stale_warning_message(7);
        assert!(ledger.admit(&raw, 100));
        assert!(!ledger.admit(&raw, 100 + STALE_SUPERVISOR_WARNING_DEDUPE_SECS - 1));
        assert!(ledger.admit(&raw, 100 + STALE_SUPERVISOR_WARNING_DEDUPE_SECS));
        // A different supervisor is a different condition.
        assert!(ledger.admit(&host_supervisor_stale_warning_message(8), 101));
    }

    #[test]
    fn controller_process_freshness_classifies_inode_identity() {
        let fresh =
            controller_process_freshness_from_inodes("controller", Some(7), Some(11), Some(11));
        assert_eq!(fresh.matches_installed, Some(true));
        assert!(!fresh.stale);
        assert!(fresh.guidance.contains("fresh"));

        let stale = controller_process_freshness_from_inodes(
            "route_owned_supervisor",
            Some(8),
            Some(10),
            Some(11),
        );
        assert_eq!(stale.matches_installed, Some(false));
        assert!(stale.stale);
        assert!(stale.guidance.contains("stale"));

        let unknown =
            controller_process_freshness_from_inodes("controller", Some(9), None, Some(11));
        assert_eq!(unknown.matches_installed, None);
        assert!(!unknown.stale);
        assert!(unknown.guidance.contains("unknown"));
    }

    #[test]
    fn parses_handoff_state_wire_values() {
        assert_eq!(
            parse_handoff_state("stable").unwrap(),
            ControllerHandoffState::Stable
        );
        assert_eq!(
            parse_handoff_state("preparing").unwrap(),
            ControllerHandoffState::Preparing
        );
        assert!(parse_handoff_state("wedged").is_err());
    }

    #[test]
    fn preparing_controller_staleness_truth_table() {
        let stale_after = Duration::from_secs(45);
        let now = 10_000u64;

        assert!(preparing_controller_is_stale(
            ControllerHandoffState::Preparing,
            Some(now - 100),
            now,
            stale_after,
        ));
        assert!(preparing_controller_is_stale(
            ControllerHandoffState::Promoted,
            Some(now - 100),
            now,
            stale_after,
        ));
        assert!(!preparing_controller_is_stale(
            ControllerHandoffState::Preparing,
            Some(now - 5),
            now,
            stale_after,
        ));
        assert!(!preparing_controller_is_stale(
            ControllerHandoffState::Preparing,
            Some(now - 45),
            now,
            stale_after,
        ));
        for state in [
            ControllerHandoffState::Stable,
            ControllerHandoffState::Retiring,
            ControllerHandoffState::Failed,
        ] {
            assert!(!preparing_controller_is_stale(
                state,
                Some(now - 100),
                now,
                stale_after,
            ));
        }
        assert!(!preparing_controller_is_stale(
            ControllerHandoffState::Preparing,
            None,
            now,
            stale_after,
        ));
    }

    #[test]
    fn outgoing_handoff_ownership_is_a_bounded_watchdog_lease() {
        let stale_after = Duration::from_secs(45);
        let now = 10_000u64;

        assert!(outgoing_handoff_owner_suppresses_watchdog(
            true,
            false,
            false,
            ControllerHandoffState::Preparing,
            Some(now - 5),
            now,
            Duration::from_secs(5),
            stale_after,
        ));
        assert!(!outgoing_handoff_owner_suppresses_watchdog(
            true,
            false,
            false,
            ControllerHandoffState::Preparing,
            Some(now - 46),
            now,
            Duration::from_secs(46),
            stale_after,
        ));
        assert!(!outgoing_handoff_owner_suppresses_watchdog(
            false,
            false,
            false,
            ControllerHandoffState::Preparing,
            Some(now - 5),
            now,
            Duration::from_secs(5),
            stale_after,
        ));
        assert!(!outgoing_handoff_owner_suppresses_watchdog(
            true,
            false,
            false,
            ControllerHandoffState::Preparing,
            None,
            now,
            Duration::from_secs(46),
            stale_after,
        ));
        assert!(outgoing_handoff_owner_suppresses_watchdog(
            true,
            true,
            true,
            ControllerHandoffState::Preparing,
            Some(now - 100),
            now,
            Duration::from_secs(100),
            stale_after,
        ));
        assert!(!outgoing_handoff_owner_suppresses_watchdog(
            true,
            true,
            false,
            ControllerHandoffState::Preparing,
            Some(now - 100),
            now,
            Duration::from_secs(100),
            stale_after,
        ));
    }

    #[test]
    fn stale_preparing_controller_threshold_defaults_on_missing_or_invalid_env_value() {
        assert_eq!(
            stale_preparing_controller_threshold_from_env_value(None),
            Duration::from_secs(45)
        );
        assert_eq!(
            stale_preparing_controller_threshold_from_env_value(Some("")),
            Duration::from_secs(45)
        );
        assert_eq!(
            stale_preparing_controller_threshold_from_env_value(Some("bogus")),
            Duration::from_secs(45)
        );
        assert_eq!(
            stale_preparing_controller_threshold_from_env_value(Some("-3")),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn stale_preparing_controller_threshold_trims_and_clamps_to_one_second() {
        assert_eq!(
            stale_preparing_controller_threshold_from_env_value(Some(" 90 ")),
            Duration::from_secs(90)
        );
        assert_eq!(
            stale_preparing_controller_threshold_from_env_value(Some("0")),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn handoff_replacement_stranded_policy_requires_replacement_socket_and_age() {
        let stale_after = Duration::from_secs(45);

        assert!(handoff_replacement_is_stranded(
            true,
            true,
            Duration::from_secs(46),
            stale_after,
        ));
        assert!(!handoff_replacement_is_stranded(
            false,
            true,
            Duration::from_secs(46),
            stale_after,
        ));
        assert!(!handoff_replacement_is_stranded(
            true,
            false,
            Duration::from_secs(46),
            stale_after,
        ));
        assert!(!handoff_replacement_is_stranded(
            true,
            true,
            Duration::from_secs(45),
            stale_after,
        ));
    }

    /// `#strandedreplacementnopublic` — the twin of the rule above, for the case
    /// it deliberately does not cover.
    #[test]
    fn handoff_replacement_that_lost_its_socket_needs_no_recorded_promotion() {
        let stale_after = Duration::from_secs(45);

        // Socket gone, promotion never recorded, past the threshold: unreachable
        // and unpromotable. This is the 6h58m wedge.
        assert!(handoff_replacement_lost_its_socket(
            true,
            false,
            false,
            Duration::from_secs(46),
            stale_after,
        ));
        // The negative control that makes this rule safe: the temp socket is
        // ALSO gone after a healthy handoff, and the recorded promotion is the
        // only thing separating the two. Without this distinction the rule would
        // reap every successfully-promoted controller 45s into its life.
        assert!(!handoff_replacement_lost_its_socket(
            true,
            false,
            true,
            Duration::from_secs(46),
            stale_after,
        ));
        // Socket still present is the other rule's business, not this one's.
        assert!(!handoff_replacement_lost_its_socket(
            true,
            true,
            false,
            Duration::from_secs(46),
            stale_after,
        ));
        // The original controller is not a replacement.
        assert!(!handoff_replacement_lost_its_socket(
            false,
            false,
            false,
            Duration::from_secs(46),
            stale_after,
        ));
        // Still inside the handoff window.
        assert!(!handoff_replacement_lost_its_socket(
            true,
            false,
            false,
            Duration::from_secs(45),
            stale_after,
        ));
    }

    /// `#strandedreplacementnopublic` — the 2026-08-11 6h58m wedge, replayed
    /// through the whole policy rather than the one predicate.
    ///
    /// `abort_handoff` writes `Stable` + clears the handoff clock but leaves
    /// `socket_path` on the private path, so all four `Preparing`-keyed escapes
    /// are dark; the temp socket is gone, which used to close the fifth. Under
    /// the old policy this returns `false` forever — the controller holds the
    /// bootstrap record while `controller.sock` resolves to nothing, every
    /// editor replica fails to attach, and writes block indefinitely.
    #[test]
    fn a_replacement_that_lost_its_socket_reaps() {
        // 6h58m of wall clock, as measured.
        let facts = ControllerWatchdogFacts {
            handoff_state: ControllerHandoffState::Stable,
            handoff_started_at: None,
            now: 1_000,
            stale_after: Duration::from_secs(45),
            is_handoff_replacement: true,
            handoff_replacement_socket_exists: false,
            replacement_promotion_recorded: false,
            previous_controller_alive: Some(false),
            launched_elapsed: Duration::from_secs(25_080),
        };
        assert!(controller_watchdog_should_suicide(facts));

        // The negative control that keeps this from reaping healthy controllers:
        // the identical shape once promotion actually landed. A completed handoff
        // has no temp socket either, so this is the ONLY thing separating them.
        assert!(!controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                replacement_promotion_recorded: true,
                ..facts
            }
        ));

        // And the original controller, which is not a replacement at all.
        assert!(!controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                is_handoff_replacement: false,
                ..facts
            }
        ));
    }

    #[test]
    fn handoff_replacement_self_promote_policy_requires_stable_socket_and_grace() {
        let grace = Duration::from_secs(3);

        // Promoted (Stable) + still on temp socket + past grace → self-promote.
        assert!(handoff_replacement_should_self_promote(
            true,
            true,
            ControllerHandoffState::Stable,
            Some(false),
            Duration::from_secs(4),
            grace,
        ));
        // Once its exact predecessor is dead, a Preparing replacement is the only
        // process that can restore the public admission socket.
        assert!(handoff_replacement_should_self_promote(
            true,
            true,
            ControllerHandoffState::Preparing,
            Some(false),
            Duration::from_secs(4),
            grace,
        ));
        // A live predecessor still owns admission, so Preparing cannot promote.
        assert!(!handoff_replacement_should_self_promote(
            true,
            true,
            ControllerHandoffState::Preparing,
            Some(true),
            Duration::from_secs(4),
            grace,
        ));
        // Temp socket already renamed away (healthy client finished) → nothing to do.
        assert!(!handoff_replacement_should_self_promote(
            true,
            false,
            ControllerHandoffState::Stable,
            Some(false),
            Duration::from_secs(4),
            grace,
        ));
        // Initial controller on the public socket (not a replacement) → never.
        assert!(!handoff_replacement_should_self_promote(
            false,
            true,
            ControllerHandoffState::Stable,
            Some(false),
            Duration::from_secs(4),
            grace,
        ));
        // Within grace → don't race a healthy client mid-rename.
        assert!(!handoff_replacement_should_self_promote(
            true,
            true,
            ControllerHandoffState::Stable,
            Some(false),
            Duration::from_secs(3),
            grace,
        ));
    }

    #[test]
    fn controller_watchdog_policy_combines_handoff_and_stranded_replacement() {
        let stale_after = Duration::from_secs(45);
        let now = 10_000u64;
        let base = ControllerWatchdogFacts {
            handoff_state: ControllerHandoffState::Stable,
            handoff_started_at: None,
            now,
            stale_after,
            is_handoff_replacement: false,
            handoff_replacement_socket_exists: false,
            replacement_promotion_recorded: true,
            previous_controller_alive: None,
            launched_elapsed: Duration::from_secs(0),
        };

        assert!(!controller_watchdog_should_suicide(base));
        assert!(controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                handoff_state: ControllerHandoffState::Preparing,
                handoff_started_at: Some(now - 100),
                ..base
            }
        ));
        // A replacement that is still not the public controller past the
        // threshold. `#strandedreplacementnopublic`: this used to also require
        // the temp socket to exist, which excused the worst version of the wedge.
        assert!(controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                is_handoff_replacement: true,
                handoff_replacement_socket_exists: true,
                previous_controller_alive: None,
                launched_elapsed: Duration::from_secs(46),
                ..base
            }
        ));
        // A replacement that DID take over the public socket is the authoritative
        // controller and is never reaped for having been a replacement.
        assert!(!controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                is_handoff_replacement: true,
                handoff_replacement_socket_exists: false,
                launched_elapsed: Duration::from_secs(46),
                ..base
            }
        ));
    }

    /// `#netadv5` R6: an idle supervisor whose heartbeat aged past the 60s
    /// window still holds its document while its pid is alive and still names
    /// the document. Only a dead or re-purposed pid permits takeover.
    #[test]
    fn idle_supervisor_with_stale_heartbeat_still_holds_against_takeover() {
        let stale_after = Duration::from_secs(60);
        let now = 10_000;
        let idle_for_hours = Some(now - 7_200);
        assert!(
            !supervisor_lease_is_fresh_and_alive(idle_for_hours, true, now, stale_after),
            "precondition: the timer alone reads stale"
        );
        assert!(supervisor_lease_holds_against_takeover(
            idle_for_hours,
            true,
            true,
            now,
            stale_after
        ));
        // Positive evidence: dead pid.
        assert!(!supervisor_lease_holds_against_takeover(
            idle_for_hours,
            false,
            true,
            now,
            stale_after
        ));
        // Positive evidence: alive pid that no longer supervises this document.
        assert!(!supervisor_lease_holds_against_takeover(
            idle_for_hours,
            true,
            false,
            now,
            stale_after
        ));
        // Fresh heartbeat holds even without cmdline evidence (non-Linux).
        assert!(supervisor_lease_holds_against_takeover(
            Some(now - 5),
            true,
            false,
            now,
            stale_after
        ));
    }

    #[test]
    fn supervisor_lease_freshness_requires_recent_heartbeat_and_live_process() {
        let stale_after = Duration::from_secs(60);
        let now = 1_000u64;

        assert!(supervisor_lease_is_fresh_and_alive(
            Some(now - 60),
            true,
            now,
            stale_after
        ));
        assert!(!supervisor_lease_is_fresh_and_alive(
            Some(now - 61),
            true,
            now,
            stale_after
        ));
        assert!(!supervisor_lease_is_fresh_and_alive(
            Some(now - 1),
            false,
            now,
            stale_after
        ));
        assert!(!supervisor_lease_is_fresh_and_alive(
            None,
            true,
            now,
            stale_after
        ));
    }

    #[test]
    fn supervisor_lease_foreign_pid_requires_present_different_pid() {
        assert!(supervisor_lease_pid_is_foreign(Some(42), 7));
        assert!(!supervisor_lease_pid_is_foreign(Some(7), 7));
        assert!(!supervisor_lease_pid_is_foreign(None, 7));
    }
}

#[cfg(test)]
mod preparing_without_a_handoff_clock_tests {
    use super::*;

    fn facts(
        handoff_state: ControllerHandoffState,
        handoff_started_at: Option<u64>,
        launched_elapsed: Duration,
    ) -> ControllerWatchdogFacts {
        ControllerWatchdogFacts {
            handoff_state,
            handoff_started_at,
            now: 1_000,
            stale_after: Duration::from_secs(45),
            // The ORIGINAL controller, not a replacement: it serves the public
            // socket directly and enters `Preparing` when it recycles itself.
            // Stated this way so the stranded-replacement escape stays dark and
            // these cases exercise the clock-less rule on its own — a fixture
            // that could pass through a second escape proves nothing about the
            // one it names.
            is_handoff_replacement: false,
            handoff_replacement_socket_exists: false,
            replacement_promotion_recorded: true,
            previous_controller_alive: None,
            launched_elapsed,
        }
    }

    /// The live 2026-08-10 wedge: `Preparing`, no recorded handoff clock, socket
    /// absent, minutes of wall time, 95% CPU. Neither existing escape could fire.
    #[test]
    fn a_preparing_controller_with_no_clock_reaps_on_process_age() {
        assert!(controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Preparing,
            None,
            Duration::from_secs(200),
        )));
    }

    /// Promoted-but-unfinalized has the same hole.
    #[test]
    fn a_promoted_controller_with_no_clock_reaps_on_process_age() {
        assert!(controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Promoted,
            None,
            Duration::from_secs(200),
        )));
    }

    /// Young processes are left alone: a handoff legitimately takes time, and
    /// reaping inside the threshold would kill healthy startups.
    #[test]
    fn a_young_handoff_without_a_clock_is_left_alone() {
        assert!(!controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Preparing,
            None,
            Duration::from_secs(10),
        )));
    }

    /// A terminal state is never reaped by this rule, however old the process is.
    /// A long-lived healthy controller is exactly what `Stable` means.
    #[test]
    fn a_stable_controller_is_never_reaped_by_process_age() {
        for state in [
            ControllerHandoffState::Stable,
            ControllerHandoffState::Retiring,
            ControllerHandoffState::Failed,
        ] {
            assert!(
                !controller_watchdog_should_suicide(facts(
                    state,
                    None,
                    Duration::from_secs(100_000),
                )),
                "{state:?} must not be reaped on age"
            );
        }

        // The boundary this rule does NOT own: a *replacement* sitting in
        // `Stable` with its socket gone and no recorded promotion is the
        // `#strandedreplacementnopublic` wedge, and it IS reaped. Asserted here
        // so restoring "Stable is always healthy" has to fail a test rather than
        // read as a tidy-up.
        assert!(controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                is_handoff_replacement: true,
                handoff_replacement_socket_exists: false,
                replacement_promotion_recorded: false,
                ..facts(
                    ControllerHandoffState::Stable,
                    None,
                    Duration::from_secs(100_000),
                )
            }
        ));
    }

    /// When the handoff clock IS recorded, the existing predicate owns the
    /// decision and this fallback must not widen it.
    #[test]
    fn a_recorded_clock_leaves_the_decision_to_the_existing_predicate() {
        assert!(!preparing_without_a_handoff_clock(
            ControllerHandoffState::Preparing,
            Some(500),
            Duration::from_secs(100_000),
            Duration::from_secs(45),
        ));
    }
}

#[cfg(test)]
mod handoff_replacement_marker_tests {
    use super::*;

    #[test]
    fn completed_promotion_latches_replacement_identity_off_across_the_next_handoff() {
        let marker = handoff_replacement_marker_remains(
            true,
            ControllerHandoffState::Preparing,
            false,
            true,
            false,
        );
        assert!(marker, "a private preparing replacement remains guarded");

        let marker = handoff_replacement_marker_remains(
            marker,
            ControllerHandoffState::Stable,
            true,
            false,
            true,
        );
        assert!(!marker, "a completed public promotion retires the marker");

        assert!(
            !handoff_replacement_marker_remains(
                marker,
                ControllerHandoffState::Preparing,
                true,
                false,
                false,
            ),
            "a later outgoing handoff must not resurrect replacement identity when it removes the public socket"
        );
        assert!(
            !controller_watchdog_should_suicide(ControllerWatchdogFacts {
                handoff_state: ControllerHandoffState::Preparing,
                handoff_started_at: Some(1_000),
                now: 1_000,
                stale_after: Duration::from_secs(45),
                is_handoff_replacement: marker,
                handoff_replacement_socket_exists: false,
                replacement_promotion_recorded: true,
                previous_controller_alive: Some(false),
                launched_elapsed: Duration::from_secs(10),
            }),
            "the next generation handoff may not immediately self-reap merely because the original predecessor is dead"
        );
    }

    #[test]
    fn neither_half_of_promotion_retires_the_marker_early() {
        assert!(handoff_replacement_marker_remains(
            true,
            ControllerHandoffState::Stable,
            true,
            true,
            false,
        ));
        assert!(handoff_replacement_marker_remains(
            true,
            ControllerHandoffState::Stable,
            true,
            false,
            false,
        ));
    }
}

#[cfg(test)]
mod preparing_with_a_dead_predecessor_tests {
    use super::*;

    fn facts(
        handoff_state: ControllerHandoffState,
        previous_controller_alive: Option<bool>,
        launched_elapsed: Duration,
    ) -> ControllerWatchdogFacts {
        ControllerWatchdogFacts {
            handoff_state,
            // A recorded clock, so the age fallback cannot be what fires.
            handoff_started_at: Some(990),
            now: 1_000,
            stale_after: Duration::from_secs(45),
            is_handoff_replacement: true,
            // Temp socket gone AND promotion recorded, so BOTH replacement
            // escapes stay dark and the dead-predecessor rule is what these
            // cases actually measure.
            handoff_replacement_socket_exists: false,
            replacement_promotion_recorded: true,
            previous_controller_alive,
            launched_elapsed,
        }
    }

    /// The live 2026-08-10 shape: `Preparing` against a predecessor that died
    /// before promoting. Promotion can only come from the predecessor, so this
    /// handoff is unsatisfiable and should not wait out the 45s threshold.
    #[test]
    fn a_dead_predecessor_reaps_a_preparing_replacement_early() {
        assert!(controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Preparing,
            Some(false),
            Duration::from_secs(10),
        )));
    }

    /// `prepare_handoff` temporarily marks the old public controller Preparing.
    /// Its historical `previous_controller_pid` is not its handoff predecessor,
    /// so a dead value there must not kill the still-serving public generation.
    #[test]
    fn a_public_controller_preparing_a_replacement_ignores_historical_predecessor() {
        assert!(!controller_watchdog_should_suicide(
            ControllerWatchdogFacts {
                is_handoff_replacement: false,
                ..facts(
                    ControllerHandoffState::Preparing,
                    Some(false),
                    Duration::from_secs(10),
                )
            }
        ));
    }

    /// The distinction that keeps this from reaping healthy controllers: after
    /// promotion the predecessor exiting is the NORMAL end of a handoff.
    #[test]
    fn a_promoted_replacement_is_not_reaped_when_its_predecessor_exits() {
        assert!(!controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Promoted,
            Some(false),
            Duration::from_secs(10),
        )));
    }

    /// A promotion may already be in flight when the predecessor exits, so the
    /// grace window must be respected.
    #[test]
    fn an_in_flight_promotion_is_given_its_grace() {
        assert!(!controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Preparing,
            Some(false),
            Duration::from_secs(1),
        )));
    }

    /// A live predecessor is a healthy handoff in progress.
    #[test]
    fn a_live_predecessor_is_never_reaped() {
        assert!(!controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Preparing,
            Some(true),
            Duration::from_secs(10),
        )));
    }

    /// Unknown liveness must never read as dead — the same rule whose inversion
    /// caused the original wedge, applied in the other direction.
    #[test]
    fn unknown_predecessor_liveness_never_counts_as_dead() {
        assert!(!controller_watchdog_should_suicide(facts(
            ControllerHandoffState::Preparing,
            None,
            Duration::from_secs(10),
        )));
    }
}
