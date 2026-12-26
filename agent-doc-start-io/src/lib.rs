//! Start command runtime I/O for agent-doc.

use agent_doc_config::terminal_host::{
    ResolvedTerminalHost, ResolvedTerminalPolicy, TerminalHostReport, TerminalSessionState,
    external_host_available, resolve_terminal_policy,
};
use agent_doc_controller::status::LaunchMode;
use agent_doc_frontmatter::frontmatter::{self, TerminalHostPreference};
use agent_doc_run_context_io::AgentDocContextExt;
use agent_doc_session_registry_io::registration as sessions;
use agent_doc_sqlite::ledger_cas::{ActorGenerationDecision, ActorGenerationDrive};
use agent_doc_supervisor::{
    lifecycle::start_session_retryable_during_recycle,
    route_owned::{
        RouteOwnedStartAdmission, RouteOwnedStartPurpose,
        route_owned_start_blocked_by_queue_control,
    },
    session_owner::{
        ExistingPaneConflictFacts, ExistingSessionPaneAction,
        format_existing_pane_conflict_error as format_existing_pane_conflict_error_from_facts,
    },
};
use agent_doc_supervisor_process_io::{SupervisorLaunchLog, SupervisorStderrRedirect};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Optional tmux socket override used by headless integrations and isolated tests.
pub use agent_doc_tmux_io::AGENT_DOC_TMUX_SOCKET_ENV;

/// `#starttimeoutload`: opt-in phase progress for editor-facing bootstrap
/// commands. Owned by `agent-doc-tmux-io` so the bounded registry lock wait
/// (`#registrylockbound`) can report a heartbeat from below this crate.
pub use agent_doc_tmux_io::bootstrap_progress::{
    AGENT_DOC_PROGRESS_ENV, PROGRESS_LINE_PREFIX, progress_line, progress_reporting_enabled,
    report_progress_phase,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxEnsureOutcome {
    pub session_name: String,
    pub pane_id: String,
    pub attach_command: String,
    pub created: bool,
    pub attached: bool,
    pub resolution: String,
    pub document_pane: Option<String>,
    pub terminal_host: ResolvedTerminalHost,
    pub terminal_host_reason: String,
    pub auto_start_tmux: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LiveRegistryTarget {
    session_name: String,
    pane_id: String,
    document_match: bool,
}

/// Ensure the project has one tmux session without requiring a TTY.
///
/// A live project registry entry wins over every cold-start name. Otherwise the
/// explicit name, project binding, and `0` fallback are consulted in that order.
pub fn ensure_tmux_session(
    file: &Path,
    explicit_session: Option<&str>,
) -> Result<TmuxEnsureOutcome> {
    let tmux = tmux_for_environment();
    ensure_tmux_session_with_ide(&tmux, file, explicit_session, false)
}

/// IDE-originated ensure. The boolean is a capability observation, not a host
/// override: frontmatter and project/global config still own host selection.
pub fn ensure_tmux_session_for_ide(
    file: &Path,
    explicit_session: Option<&str>,
) -> Result<TmuxEnsureOutcome> {
    let tmux = tmux_for_environment();
    ensure_tmux_session_with_ide(&tmux, file, explicit_session, true)
}

/// IDE-originated ensure on behalf of one editor surface client
/// (`#ideriderindependentnav` P3).
///
/// The project session is ensured exactly as [`ensure_tmux_session_for_ide`]
/// does. When the project opts into `editor_navigation = "per_installation"`
/// and `client_id` is installation-scoped, the outcome then targets that
/// installation's own lane session (created on first use with its `agent-doc`
/// and `stash` windows), so each IDE's agent-doc terminal attaches to its own
/// navigation lane. Otherwise the outcome is the shared one, unchanged.
pub fn ensure_tmux_session_for_ide_client(
    file: &Path,
    explicit_session: Option<&str>,
    client_id: Option<&str>,
) -> Result<TmuxEnsureOutcome> {
    let tmux = tmux_for_environment();
    ensure_tmux_session_for_ide_client_with(&tmux, file, explicit_session, client_id)
}

pub fn ensure_tmux_session_for_ide_client_with(
    tmux: &tmux_router::Tmux,
    file: &Path,
    explicit_session: Option<&str>,
    client_id: Option<&str>,
) -> Result<TmuxEnsureOutcome> {
    ensure_tmux_session_with_ide_client(
        tmux,
        file,
        explicit_session,
        true,
        client_id.map(str::trim).filter(|id| !id.is_empty()),
        editor_bound_actor_server_wait(),
    )
}

pub fn ensure_tmux_session_with(
    tmux: &tmux_router::Tmux,
    file: &Path,
    explicit_session: Option<&str>,
) -> Result<TmuxEnsureOutcome> {
    ensure_tmux_session_with_ide(tmux, file, explicit_session, false)
}

fn ensure_tmux_session_with_ide(
    tmux: &tmux_router::Tmux,
    file: &Path,
    explicit_session: Option<&str>,
    ide_available: bool,
) -> Result<TmuxEnsureOutcome> {
    ensure_tmux_session_with_ide_client(
        tmux,
        file,
        explicit_session,
        ide_available,
        None,
        editor_bound_actor_server_wait(),
    )
}

/// The store a start reads and binds a document in: the nearest `.agent-doc`
/// project of the canonical document, or for a document with no `.agent-doc`
/// ancestor its canonical parent directory
/// (`agent_doc_project_root_io::project_root_or_file_parent`), the store the
/// route, claim (`#claimwrongstore`) and sync's recovered-owner bind
/// (`#syncnorootfallback`) use.
///
/// `#startcwdfallback`: never the process cwd. Start admission used to fall
/// back to `current_dir()` for a rootless document, so a start run from inside
/// another project bound the document (actor, registry, controller, config
/// pin) in that project's store, where no reader of the document looks.
fn start_project_root(canonical: &Path) -> Result<PathBuf> {
    agent_doc_project_root_io::project_root_or_file_parent(canonical)
}

fn ensure_tmux_session_with_ide_client(
    tmux: &tmux_router::Tmux,
    file: &Path,
    explicit_session: Option<&str>,
    ide_available: bool,
    navigation_client: Option<&str>,
    server_wait: Duration,
) -> Result<TmuxEnsureOutcome> {
    if !file.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }

    // `#starttimeoutload`: one `list-panes -a` listing answers every pane
    // liveness and pane-session question below. Without it the registry scan
    // spawned two tmux clients per registry row (`list-panes -a` +
    // `display-message`): 28 spawns for 11 rows, which took a no-op start for
    // an already-running document past the editor's bound at load ~100.
    // Every tmux call that changes the pane set drops the cached listing.
    let _pane_snapshot = tmux_router::begin_pane_snapshot_scope();

    report_progress_phase("terminal_host");
    // `#startupcriticalpath`: one `display-message` answers installed,
    // running and the server identity (it was `tmux -V`, `has-session` and
    // `display-message`).
    let mut server = agent_doc_session_registry_io::tmux_server::observe_tmux_server(tmux);
    let mut report = terminal_host_report(server.installed, server.running);
    if !report.classification.tmux_installed {
        anyhow::bail!("{}", report.reason);
    }

    let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let project_root = start_project_root(&canonical)?;

    // The editor can open the document before the operator starts tmux. One
    // sample then refuses, and the socket appears with no second start.
    // `new-session` while the server is down would create a replacement, so
    // a wait that expires still falls through to that refusal.
    if !report.classification.tmux_server_running
        && !server_wait.is_zero()
        && open_bound_actor_panes(&project_root)
        && let Some(arrived) = await_bound_actor_tmux_server(tmux, server_wait)
    {
        server = arrived;
        report = terminal_host_report(server.installed, server.running);
    }

    // The report already observed whether the server runs; asking again cost
    // one more tmux client spawn on every start.
    let reconciled_server_before_lookup = if report.classification.tmux_server_running {
        report_progress_phase("tmux_server_identity");
        reconcile_tmux_server_identity(tmux, &project_root, server.identity)?;
        true
    } else {
        false
    };

    // Multi-session projects (`tmux_sessions`, GH #17): an explicit session or
    // the document's `tmux_session` binding must be allowed, and a live
    // registry pane is reused only from an allowed session that matches the
    // binding. The single-session default leaves every check a no-op.
    let project_config = agent_doc_project_config_io::load_project_for_root(&project_root);
    let session_policy = agent_doc_sync::TmuxSessionPolicy::new(&project_config.tmux_sessions)
        .with_navigation_lanes(agent_doc_project_config_io::editor_navigation_lanes(
            &project_config,
        ));
    let document_binding = session_policy.effective_document_binding(
        agent_doc_sync_io::sync::document_tmux_session_binding(&canonical).as_deref(),
    );
    if let Some(explicit) = explicit_session.map(str::trim).filter(|s| !s.is_empty()) {
        session_policy.require(explicit, agent_doc_sync::LayoutSessionAuthority::Explicit)?;
    }
    if let Some(binding) = document_binding.as_deref() {
        session_policy.require(
            binding,
            agent_doc_sync::LayoutSessionAuthority::DocumentBinding,
        )?;
    }

    report_progress_phase("registry_lookup");
    if let Some(target) = live_registry_target(tmux, &project_root, &canonical, |session| {
        session_policy.allows(session)
            && document_binding
                .as_deref()
                .is_none_or(|binding| binding == session)
    })? {
        report_progress_phase("terminal_policy");
        let attached = is_session_attached(tmux, &target.session_name);
        let state = if attached {
            TerminalSessionState::Attached
        } else {
            TerminalSessionState::Detached
        };
        let policy =
            terminal_policy_for_file(&canonical, &project_config, &report, ide_available, state)?;
        let known_attachment = KnownAttachment::new(&target.session_name, attached);
        if let Some(failure) = policy.failure.as_deref() {
            anyhow::bail!("{failure}");
        }
        let target = navigation_lane_ensure_target(
            tmux,
            &project_root,
            navigation_client,
            EnsureTarget {
                session_name: target.session_name,
                pane_id: target.pane_id.clone(),
                created: false,
                resolution: "live_registry",
                document_pane: target.document_match.then_some(target.pane_id),
            },
        )?;
        return Ok(tmux_ensure_outcome(
            tmux,
            target.session_name,
            target.pane_id,
            target.created,
            target.resolution,
            target.document_pane,
            &policy,
            Some(&known_attachment),
        ));
    }

    report_progress_phase("session_resolve");
    let configured = project_config.tmux_session.clone();
    let (session_name, resolution) = match (explicit_session, document_binding.as_deref()) {
        (None, Some(binding)) => (binding.to_string(), "document_binding"),
        _ => resolve_tmux_session_name(explicit_session, configured.as_deref())?,
    };
    session_policy.require(
        &session_name,
        agent_doc_sync::LayoutSessionAuthority::ScopedProject,
    )?;
    let session_exists = tmux.session_exists(&session_name);
    let attached = session_exists && is_session_attached(tmux, &session_name);
    let state = if session_exists {
        if attached {
            TerminalSessionState::Attached
        } else {
            TerminalSessionState::Detached
        }
    } else {
        TerminalSessionState::Missing
    };
    let policy =
        terminal_policy_for_file(&canonical, &project_config, &report, ide_available, state)?;
    // A session created below is created detached (`new-session -d`).
    let known_attachment = KnownAttachment::new(&session_name, attached);
    if let Some(failure) = policy.failure.as_deref() {
        anyhow::bail!("{failure}");
    }
    if !session_exists && !policy.auto_start_tmux {
        anyhow::bail!(
            "tmux session '{}' is absent and terminal auto-start is disabled; start it manually, then retry",
            session_name
        );
    }
    // A missing server socket is not a fresh project. `new-session` would
    // start a replacement server whose first window is the login shell, and
    // the IDE then attaches that broken link. Open actors stay bound until
    // the original server can be sampled again.
    if !session_exists
        && !report.classification.tmux_server_running
        && open_bound_actor_panes(&project_root)
    {
        anyhow::bail!(
            "tmux server is unavailable and open agent-doc sessions are still bound to it; not creating a replacement session or IDE terminal"
        );
    }
    let mut created = false;
    let pane_id = if session_exists {
        first_session_pane(tmux, &session_name)?
    } else {
        match tmux.new_session(&session_name, &project_root) {
            Ok(pane_id) => {
                created = true;
                pane_id
            }
            Err(_error) if tmux.session_exists(&session_name) => {
                // Another concurrent ensure won the create race.
                first_session_pane(tmux, &session_name)?
            }
            Err(error) => return Err(error),
        }
    };
    if !reconciled_server_before_lookup {
        reconcile_tmux_server_identity(tmux, &project_root, None)?;
    }

    let target = navigation_lane_ensure_target(
        tmux,
        &project_root,
        navigation_client,
        EnsureTarget {
            session_name,
            pane_id,
            created,
            resolution,
            document_pane: None,
        },
    )?;
    Ok(tmux_ensure_outcome(
        tmux,
        target.session_name,
        target.pane_id,
        target.created,
        target.resolution,
        target.document_pane,
        &policy,
        Some(&known_attachment),
    ))
}

/// Whether one session had an attached client, as this ensure already
/// observed it (`#startupcriticalpath`): the outcome reuses the answer instead
/// of spawning `list-clients` a second time. It applies only to that session;
/// a navigation lane retarget asks about the lane's own session.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KnownAttachment {
    session_name: String,
    attached: bool,
}

impl KnownAttachment {
    fn new(session_name: &str, attached: bool) -> Self {
        Self {
            session_name: session_name.to_string(),
            attached,
        }
    }

    fn for_session(known: Option<&Self>, session_name: &str) -> Option<bool> {
        known
            .filter(|known| known.session_name == session_name)
            .map(|known| known.attached)
    }
}

/// The session an ensure outcome targets before its attach command is rendered.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EnsureTarget {
    session_name: String,
    pane_id: String,
    created: bool,
    resolution: &'static str,
    document_pane: Option<String>,
}

/// `#ideriderindependentnav` P3: retarget the ensured (shared) session at the
/// navigation lane `navigation_client` navigates, provisioning the lane session
/// on first use. The shared target is returned unchanged when there is no
/// client, the project navigates in `shared` mode, the client is unscoped, or
/// there is no `tmux_session` pin. A document pane is reported only when it
/// already lives in the lane session: a pane never changes lane here.
fn navigation_lane_ensure_target(
    tmux: &tmux_router::Tmux,
    project_root: &Path,
    navigation_client: Option<&str>,
    shared: EnsureTarget,
) -> Result<EnsureTarget> {
    let Some(client_id) = navigation_client else {
        return Ok(shared);
    };
    let Some(lane) =
        agent_doc_controller_io::project_controller::navigation_lane_session_for_client(
            tmux,
            project_root,
            client_id,
        )?
    else {
        return Ok(shared);
    };
    let pane_id = first_session_pane(tmux, &lane.session)?;
    let document_pane = shared
        .document_pane
        .filter(|pane| tmux.pane_session(pane).ok().as_deref() == Some(lane.session.as_str()));
    Ok(EnsureTarget {
        session_name: lane.session,
        pane_id,
        created: lane.provisioned,
        resolution: "navigation_lane",
        document_pane,
    })
}

fn reconcile_tmux_server_identity(
    tmux: &tmux_router::Tmux,
    project_root: &Path,
    observed: Option<agent_doc_session_registry_io::tmux_server::TmuxServerIdentity>,
) -> Result<()> {
    let outcome =
        agent_doc_session_registry_io::tmux_server::reconcile_tmux_server_identity_observed_in(
            project_root,
            tmux,
            observed,
        )?;
    if outcome.server_replaced {
        let stale_editor_sockets_removed =
            agent_doc_ipc_io::prune_stale_editor_sockets(project_root)?;
        eprintln!(
            "[tmux-server] replacement detected; removed {} stale registry row(s) and {} stale editor socket(s)",
            outcome.stale_rows_removed, stale_editor_sockets_removed
        );
    }
    Ok(())
}

/// From a non-tmux `agent-doc start`, create/reuse the project session and
/// submit the same start request inside a pane. `None` means no bootstrap was
/// needed because this process is already inside tmux.
pub fn bootstrap_start_inside_tmux_if_needed(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: agent_doc_supervisor::route_owned::RouteOwnedReapPolicy,
    resume: Option<&agent_doc_harness::ResumeRequest>,
    harness_override: Option<&str>,
) -> Result<Option<TmuxEnsureOutcome>> {
    bootstrap_start_inside_tmux_if_needed_with_purpose(
        file,
        force,
        route_owned,
        route_owned_reap_policy,
        RouteOwnedStartPurpose::Dispatch,
        resume,
        harness_override,
    )
}

pub fn bootstrap_start_inside_tmux_if_needed_with_purpose(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: agent_doc_supervisor::route_owned::RouteOwnedReapPolicy,
    route_owned_start_purpose: RouteOwnedStartPurpose,
    resume: Option<&agent_doc_harness::ResumeRequest>,
    harness_override: Option<&str>,
) -> Result<Option<TmuxEnsureOutcome>> {
    bootstrap_start_inside_tmux_for_client(
        file,
        force,
        route_owned,
        route_owned_reap_policy,
        route_owned_start_purpose,
        resume,
        harness_override,
        None,
    )
}

/// [`bootstrap_start_inside_tmux_if_needed_with_purpose`] on behalf of an
/// editor surface client (`agent-doc start --client-id`,
/// `#ideriderindependentnav` P6). In `per_installation` mode an
/// installation-scoped client's start pane lives in its own navigation lane
/// session; otherwise (and for a document that already has a live pane
/// anywhere) the start is the shared one, unchanged.
#[allow(clippy::too_many_arguments)]
pub fn bootstrap_start_inside_tmux_for_client(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: agent_doc_supervisor::route_owned::RouteOwnedReapPolicy,
    route_owned_start_purpose: RouteOwnedStartPurpose,
    resume: Option<&agent_doc_harness::ResumeRequest>,
    harness_override: Option<&str>,
    client_id: Option<&str>,
) -> Result<Option<TmuxEnsureOutcome>> {
    if agent_doc_tmux_io::in_tmux() {
        return Ok(None);
    }

    start_in_tmux_pane_for_client(
        file,
        force,
        route_owned,
        route_owned_reap_policy,
        route_owned_start_purpose,
        resume,
        harness_override,
        client_id,
    )
    .map(Some)
}

/// Dispatch `agent-doc start` into the document's resolved tmux pane and
/// return immediately. Unlike [`bootstrap_start_inside_tmux_for_client`], this
/// remains nonblocking when the caller inherited `$TMUX`, as editor extension
/// hosts sometimes do.
#[allow(clippy::too_many_arguments)]
pub fn start_in_tmux_pane_for_client(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: agent_doc_supervisor::route_owned::RouteOwnedReapPolicy,
    route_owned_start_purpose: RouteOwnedStartPurpose,
    resume: Option<&agent_doc_harness::ResumeRequest>,
    harness_override: Option<&str>,
    client_id: Option<&str>,
) -> Result<TmuxEnsureOutcome> {
    report_progress_phase("document_admission");
    prepare_start_document_for_tmux_bootstrap(file)?;
    restore_missing_ambient_tmux_socket()?;
    let tmux = tmux_for_environment();
    let target = match start_bootstrap_target(&tmux, file, force, client_id)? {
        StartBootstrap::Reuse(outcome) => {
            report_progress_phase("reused");
            return Ok(outcome);
        }
        StartBootstrap::Start(target) => target,
    };
    report_progress_phase("dispatch");
    let command = start_reexec_command(
        file,
        force,
        route_owned,
        route_owned_reap_policy,
        route_owned_start_purpose,
        resume,
        harness_override,
    )?;
    dispatch_start_into_pane(&tmux, &target.pane_id, &command)?;
    eprintln!("{}", start_dispatch_notice(&target));
    Ok(target.outcome)
}

/// The operator-facing line for a dispatched outside-tmux start. A start pane
/// staged in a detached `stash` window is not on the window that attaching
/// shows, so the line says where it waits and how to show it before the
/// layout sync places it (GH #412 review).
fn start_dispatch_notice(target: &StartBootstrapTarget) -> String {
    let outcome = &target.outcome;
    match &target.stash_reveal_command {
        None => format!(
            "[start] dispatched into tmux session '{}' pane {}; attach with: {}",
            outcome.session_name, target.pane_id, outcome.attach_command,
        ),
        Some(reveal) => format!(
            "[start] dispatched into tmux session '{}' pane {}, staged in the session's detached `stash` window until the layout sync places it; attach with: {}; show the staged pane with: {}",
            outcome.session_name, target.pane_id, outcome.attach_command, reveal,
        ),
    }
}

/// Run the re-exec'd start in its freshly provisioned pane.
///
/// The start becomes the pane's own process (then the operator's shell once
/// it exits); it is never typed into the pane's new shell. No signal proves an
/// interactive shell is reading its command line, and an rc step that reads
/// the terminal first swallows typed bytes: zsh with no `~/.zshrc` ate the
/// leading `/` of the absolute agent-doc path, and waiting longer would not
/// have helped because its prompt waits for that input.
fn dispatch_start_into_pane(tmux: &tmux_router::Tmux, pane_id: &str, command: &str) -> Result<()> {
    agent_doc_tmux_io::launch_command_in_pane(tmux, pane_id, command)
        .with_context(|| format!("failed to re-exec agent-doc start in pane {pane_id}"))
}

/// What an outside-tmux start does with its document.
#[derive(Clone, Debug, PartialEq, Eq)]
enum StartBootstrap {
    /// The document already has a live supervisor pane; it is reused where
    /// it lives.
    Reuse(TmuxEnsureOutcome),
    /// Re-exec the start in a new pane.
    Start(StartBootstrapTarget),
}

/// The pane an outside-tmux start re-execs into, and the ensure outcome that
/// names its session.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StartBootstrapTarget {
    outcome: TmuxEnsureOutcome,
    pane_id: String,
    /// The command that shows `pane_id` when it was staged in a detached
    /// `stash` window; `None` when it took over a new session's own pane.
    stash_reveal_command: Option<String>,
}

/// Resolve where an outside-tmux start runs. A document that already has a
/// live supervisor pane (and `force` is off) is reused where it lives: a start
/// never moves or duplicates a pane, in any lane. Otherwise the start pane is created in the requester's lane session
/// (P6) or, without a lane, the shared session, exactly as before.
fn start_bootstrap_target(
    tmux: &tmux_router::Tmux,
    file: &Path,
    force: bool,
    client_id: Option<&str>,
) -> Result<StartBootstrap> {
    let shared = ensure_tmux_session_with(tmux, file, None)?;
    if shared.document_pane.is_some() && !force {
        eprintln!(
            "[start] {} already has a live supervisor in pane {}; session '{}' reused",
            file.display(),
            shared.document_pane.as_deref().unwrap_or(&shared.pane_id),
            shared.session_name,
        );
        return Ok(StartBootstrap::Reuse(shared));
    }
    let client_id = client_id.map(str::trim).filter(|id| !id.is_empty());
    let outcome = if client_id.is_some() {
        ensure_tmux_session_with_ide_client(
            tmux,
            file,
            None,
            false,
            client_id,
            editor_bound_actor_server_wait(),
        )?
    } else {
        shared
    };
    let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let project_root = start_project_root(&canonical)?;
    let pane_id = if outcome.created {
        // A freshly created session (or navigation lane) starts with exactly
        // one idle pane; the start takes it over.
        outcome.pane_id.clone()
    } else {
        report_progress_phase("pane_provision");
        // GH #410 `#autonamedtarget`: stage the start pane in a detached
        // `stash` window for the layout to place. An unnamed window took the
        // name of its foreground `agent-doc start` (`N:agent-doc`), which the
        // layout doctor joined into the visible window as a duplicate target,
        // and a selected window pulled the attached client off `agent-doc`.
        agent_doc_tmux_io::stage_pane_in_detached_stash_window(
            tmux,
            &outcome.session_name,
            &project_root,
        )
        .with_context(|| {
            format!(
                "failed to provision a start pane in tmux session {}",
                outcome.session_name
            )
        })?
    };
    if outcome.resolution == "navigation_lane" {
        if outcome.created {
            // The new lane's idle placeholder becomes a document pane: it is
            // no longer a placeholder the lane gc may treat as idle.
            agent_doc_controller_io::project_controller::release_navigation_lane_placeholder_pane(
                tmux,
                &project_root,
                &pane_id,
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_navigation_lane_target file={} client={} session={} pane={} provisioned={}",
                file.display(),
                client_id.unwrap_or("none"),
                outcome.session_name,
                pane_id,
                outcome.created,
            ),
        );
    }
    let stash_reveal_command = (!outcome.created).then(|| {
        format!(
            "{} select-window -t {}",
            tmux_cli_prefix(tmux),
            shell_escape(&pane_id)
        )
    });
    Ok(StartBootstrap::Start(StartBootstrapTarget {
        outcome,
        pane_id,
        stash_reveal_command,
    }))
}

/// Validate document admission and persist a missing session identity before an
/// outside-tmux caller hands the full start lifecycle to a tmux pane.
///
/// The inner start admission repeats these reads through the authoritative
/// model. This narrow outer pass exists so invalid documents fail synchronously
/// and generated identities are durable before the dispatching process exits.
fn prepare_start_document_for_tmux_bootstrap(file: &Path) -> Result<()> {
    if !file.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }

    // The editor deliberately awaits this path before publishing its file-open
    // surface. When session metadata is already complete, consulting live
    // editor authority here would create a startup cycle: the editor waits for
    // tmux start while tmux start waits for the editor replica. This read-only
    // disk proof is sufficient because no document mutation is required.
    if agent_doc_frontmatter_io::session::session_metadata_ready_on_disk(file) {
        return Ok(());
    }

    let _ = agent_doc_run_io::repair_document_frontmatter_on_disk(file);
    match admit_start_document(
        file,
        StartRuntimeAdmission::NewSession,
        |content, session_id| {
            Ok(ResolvedStartSessionIdentity {
                content,
                session_id,
                rekey: None,
            })
        },
    ) {
        Err(error) if lost_write_race(&error) => {
            // The start in the pane admits the document again and records the
            // identity itself, so this pass does not hold it back.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "start_bootstrap_identity_deferred file={} error={} (#q-05743df60840)",
                    file.display(),
                    format!("{error:#}").replace('\n', " | "),
                ),
            );
            Ok(())
        }
        admitted => admitted.map(drop),
    }
}

/// Whether every attempt of a compared write lost to another writer, so that
/// nothing was written.
fn lost_write_race(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<agent_doc_effect_cas::LostWriteRace>()
        .is_some()
}

/// Refuse to record an identity over frontmatter this start has not read.
///
/// The write merges into an attached editor's newer text, but the merge takes
/// one side's frontmatter, so it would replace a session UUID another start
/// recorded in between.
fn refuse_changed_frontmatter(file: &Path, read: &str) -> Result<()> {
    // Without a readable authority the write itself refuses or is retained.
    let Ok(current) = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "prepare_start_runtime",
    ) else {
        return Ok(());
    };
    if frontmatter::raw_frontmatter_yaml(&current) == frontmatter::raw_frontmatter_yaml(read) {
        return Ok(());
    }
    Err(agent_doc_effect_cas::LostWriteRace {
        message: format!(
            "the frontmatter of {} changed while start recorded its session UUID",
            file.display()
        ),
        current_hash: agent_doc_hash::content_hash(&current),
    }
    .into())
}

/// The document a start admitted, with its session identity recorded.
#[derive(Debug)]
struct AdmittedStartDocument {
    identity: ResolvedStartSessionIdentity,
    assigned_missing_session_uuid: bool,
    post_start_document_model_ensure: bool,
}

/// Read the document a start admits and record its session identity in it
/// (`#q-05743df60840`).
///
/// The identity is written only over the text it was derived from. When another
/// writer changed a closed document in between, the admission runs again from
/// the new text. If that text now has a session UUID, because another start
/// recorded one, this start adopts it. Text typed below the frontmatter of an
/// attached editor is merged instead, so typing never refuses a start.
///
/// `identify` receives the document with a session UUID, and that UUID. It can
/// run more than once.
fn admit_start_document(
    file: &Path,
    admission: StartRuntimeAdmission,
    mut identify: impl FnMut(String, String) -> Result<ResolvedStartSessionIdentity>,
) -> Result<AdmittedStartDocument> {
    agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
        file,
        "start_session_identity",
        || {
            let start_document = resolve_start_admission_document(file, admission)
                .with_context(|| format!("failed to read {}", file.display()))?;
            let post_start_document_model_ensure = start_document
                .authority
                .needs_post_start_document_model_ensure();
            let content = start_document.content;
            agent_doc_frontmatter_io::session::require_agent_doc_document(&content, file)?;
            let (with_session, session_id) =
                agent_doc_frontmatter_io::session::ensure_session_for_file(&content, file)?;
            let assigned_missing_session_uuid = with_session != content;
            let identity = identify(with_session, session_id)?;
            if identity.content != content {
                if post_start_document_model_ensure {
                    anyhow::bail!(
                        "cannot change the session UUID for {} while editor authority is attached but the live document model is unavailable; save or reload the editor buffer, then retry start",
                        file.display()
                    );
                }
                #[cfg(test)]
                identity_race_tests::run_concurrent_writer(file);
                refuse_changed_frontmatter(file, &content)?;
                agent_doc_document_realtime_io::atomic_write_rebased_unvalidated_through_authority(
                    file,
                    &content,
                    &identity.content,
                    "start_session_identity",
                )
                .with_context(|| format!("failed to write {}", file.display()))?;
            }
            Ok(AdmittedStartDocument {
                identity,
                assigned_missing_session_uuid,
                post_start_document_model_ensure,
            })
        },
    )
}

fn tmux_for_environment() -> tmux_router::Tmux {
    agent_doc_tmux_io::configured_tmux()
}

/// Recreate `$TMUX`'s socket when that server is alive but the path does not connect.
/// Unset `$TMUX` is success: an outside-tmux start provisions its own session.
fn restore_missing_ambient_tmux_socket() -> Result<()> {
    agent_doc_tmux_io::restore_ambient_tmux_socket()?;
    Ok(())
}

/// How long an editor bootstrap waits for the operator's tmux server.
///
/// Fits the editor's 60s overall start cap. Progress phase `tmux_server_wait`
/// repeats inside the editor's 10s idle bound. A non-editor start uses
/// [`Duration::ZERO`] and still refuses immediately.
const BOUND_ACTOR_SERVER_WAIT: Duration = Duration::from_secs(20);
const BOUND_ACTOR_SERVER_POLL: Duration = Duration::from_millis(100);
const BOUND_ACTOR_SERVER_PROGRESS: Duration = Duration::from_secs(2);

/// Editor bootstraps set `AGENT_DOC_PROGRESS=1`. Anyone else fails fast.
fn editor_bound_actor_server_wait() -> Duration {
    if progress_reporting_enabled() {
        BOUND_ACTOR_SERVER_WAIT
    } else {
        Duration::ZERO
    }
}

/// Poll until `tmux` has a server, or `budget` elapses. Never creates one.
fn await_bound_actor_tmux_server(
    tmux: &tmux_router::Tmux,
    budget: Duration,
) -> Option<agent_doc_session_registry_io::tmux_server::TmuxServerObservation> {
    if budget.is_zero() {
        return None;
    }
    let started = std::time::Instant::now();
    let mut next_progress = started;
    loop {
        let now = std::time::Instant::now();
        if now >= next_progress {
            report_progress_phase("tmux_server_wait");
            next_progress = now + BOUND_ACTOR_SERVER_PROGRESS;
        }
        let observed = agent_doc_session_registry_io::tmux_server::observe_tmux_server(tmux);
        if observed.running {
            return Some(observed);
        }
        let elapsed = started.elapsed();
        if elapsed >= budget {
            return None;
        }
        std::thread::sleep(BOUND_ACTOR_SERVER_POLL.min(budget.saturating_sub(elapsed)));
    }
}

/// True when a non-closed actor still names a tmux pane. A missing server
/// socket must not be replaced out from under those bindings.
fn open_bound_actor_panes(project_root: &Path) -> bool {
    let Ok(store) = agent_doc_controller_io::project_controller::load_actor_store(project_root)
    else {
        return false;
    };
    store.values().any(|record| {
        record.state != agent_doc_controller::actor::ActorState::Closed
            && !record.pane_id.is_empty()
    })
}

fn terminal_host_report(tmux_installed: bool, tmux_server_running: bool) -> TerminalHostReport {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    agent_doc_config::terminal_host::classify(
        &env,
        tmux_installed,
        tmux_installed && tmux_server_running,
    )
}

/// The terminal policy for `file`. `project` is the project config this
/// ensure already loaded for the document's store.
fn terminal_policy_for_file(
    file: &Path,
    project: &agent_doc_frontmatter::project_config::ProjectConfig,
    report: &TerminalHostReport,
    ide_available: bool,
    session_state: TerminalSessionState,
) -> Result<ResolvedTerminalPolicy> {
    let frontmatter_host = frontmatter_terminal_host_for_file(file, session_state)?;
    let global = agent_doc_config::load()?;
    let command_available = project
        .terminal
        .as_ref()
        .and_then(|config| config.command.as_deref())
        .is_some_and(|command| !command.trim().is_empty())
        || global
            .terminal
            .as_ref()
            .and_then(|config| config.command.as_deref())
            .is_some_and(|command| !command.trim().is_empty())
        || std::env::var("TERMINAL").is_ok_and(|terminal| !terminal.trim().is_empty());
    let external_available = external_host_available(report, command_available);

    Ok(resolve_terminal_policy(
        frontmatter_host,
        project.terminal.as_ref(),
        global.terminal.as_ref(),
        report.resolved_terminal_host,
        ide_available,
        external_available,
        session_state,
    ))
}

fn frontmatter_terminal_host_for_file(
    file: &Path,
    session_state: TerminalSessionState,
) -> Result<Option<TerminalHostPreference>> {
    // An attached session always resolves to TerminalHost::None. Reading the
    // editor-owned document first can fail closed on a transient missing
    // replica and incorrectly prevent tmux layout sync from reaching that
    // deterministic no-op decision.
    if session_state == TerminalSessionState::Attached {
        return Ok(None);
    }
    // `#startpolicyeditorread`: the preference is read from disk, never
    // through the editor's live copy the editor is waiting behind.
    agent_doc_frontmatter_io::session::terminal_host_preference_on_disk(file)
}

fn live_registry_target(
    tmux: &tmux_router::Tmux,
    project_root: &Path,
    canonical_file: &Path,
    session_allowed: impl Fn(&str) -> bool,
) -> Result<Option<LiveRegistryTarget>> {
    let registry = agent_doc_session_registry_io::load_in(project_root)?;
    let mut targets = registry
        .values()
        .filter(|entry| tmux.pane_alive(&entry.pane))
        .filter_map(|entry| {
            let session_name = tmux
                .pane_session(&entry.pane)
                .ok()
                .filter(|name| !name.is_empty())
                .filter(|name| session_allowed(name))?;
            let entry_path = Path::new(&entry.file);
            let entry_path = if entry_path.is_absolute() {
                entry_path.to_path_buf()
            } else {
                project_root.join(entry_path)
            };
            let entry_path = std::fs::canonicalize(&entry_path).unwrap_or(entry_path);
            Some(LiveRegistryTarget {
                session_name,
                pane_id: entry.pane.clone(),
                document_match: !entry.file.is_empty() && entry_path == canonical_file,
            })
        })
        .collect::<Vec<_>>();
    targets.sort_by_key(|target| {
        (
            !target.document_match,
            target.session_name.clone(),
            target.pane_id.clone(),
        )
    });
    Ok(targets.into_iter().next())
}

fn resolve_tmux_session_name(
    explicit: Option<&str>,
    configured: Option<&str>,
) -> Result<(String, &'static str)> {
    let (name, resolution) = if let Some(explicit) = explicit {
        (explicit, "explicit")
    } else if let Some(configured) = configured {
        (configured, "project_config")
    } else {
        ("0", "default")
    };
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("tmux session name must not be empty");
    }
    Ok((name.to_string(), resolution))
}

fn first_session_pane(tmux: &tmux_router::Tmux, session_name: &str) -> Result<String> {
    tmux.list_session_panes(session_name)
        .into_iter()
        .next()
        .with_context(|| format!("tmux session {session_name} exists but has no live pane"))
}

/// `tmux`, or the isolated-server invocation when agent-doc talks to one, as
/// a shell command prefix for the commands it prints.
fn tmux_cli_prefix(tmux: &tmux_router::Tmux) -> String {
    tmux.server_socket.as_deref().map_or_else(
        || "tmux".to_string(),
        |socket| format!("tmux -L {} -f /dev/null", shell_escape(socket)),
    )
}

#[allow(clippy::too_many_arguments)]
fn tmux_ensure_outcome(
    tmux: &tmux_router::Tmux,
    session_name: String,
    pane_id: String,
    created: bool,
    resolution: &str,
    document_pane: Option<String>,
    policy: &ResolvedTerminalPolicy,
    known_attachment: Option<&KnownAttachment>,
) -> TmuxEnsureOutcome {
    let tmux_prefix = tmux_cli_prefix(tmux);
    let attached = KnownAttachment::for_session(known_attachment, &session_name)
        .unwrap_or_else(|| is_session_attached(tmux, &session_name));
    let default_attach_command = format!(
        "{tmux_prefix} attach-session -t {}",
        shell_escape(&session_name)
    );
    let attach_command = policy.attach_command.as_deref().map_or_else(
        || default_attach_command.clone(),
        |template| {
            template
                .replace("{session}", &shell_escape(&session_name))
                .replace("{tmux_command}", &default_attach_command)
        },
    );
    TmuxEnsureOutcome {
        attach_command,
        session_name,
        pane_id,
        created,
        attached,
        resolution: resolution.to_string(),
        document_pane,
        terminal_host: policy.host,
        terminal_host_reason: policy.reason.clone(),
        auto_start_tmux: policy.auto_start_tmux,
    }
}

fn is_session_attached(tmux: &tmux_router::Tmux, session_name: &str) -> bool {
    tmux.cmd()
        .args(["list-clients", "-t", session_name, "-F", "#{client_name}"])
        .output()
        .is_ok_and(|output| {
            output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
        })
}

fn start_reexec_command(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: agent_doc_supervisor::route_owned::RouteOwnedReapPolicy,
    route_owned_start_purpose: RouteOwnedStartPurpose,
    resume: Option<&agent_doc_harness::ResumeRequest>,
    harness_override: Option<&str>,
) -> Result<String> {
    let executable =
        std::env::current_exe().context("failed to resolve the agent-doc executable")?;
    let mut args = vec![
        shell_escape_os(executable.as_os_str()),
        "start".to_string(),
        shell_escape_os(file.as_os_str()),
    ];
    if force {
        args.push("--force".to_string());
    }
    if let Some(harness) = harness_override {
        args.push("--harness".to_string());
        args.push(shell_escape(harness));
    }
    match resume {
        None => args.push("--fresh".to_string()),
        Some(agent_doc_harness::ResumeRequest::Latest) => {}
        Some(agent_doc_harness::ResumeRequest::Id(id)) => {
            args.push("--resume".to_string());
            args.push(shell_escape(id));
        }
    }
    if route_owned {
        args.push("--route-owned".to_string());
        args.push("--route-owned-reap-policy".to_string());
        args.push(route_owned_reap_policy.to_string());
        if route_owned_start_purpose != RouteOwnedStartPurpose::Dispatch {
            args.push("--route-owned-start-purpose".to_string());
            args.push(route_owned_start_purpose.to_string());
        }
    }
    Ok(args.join(" "))
}

fn shell_escape_os(value: &OsStr) -> String {
    shell_escape(&value.to_string_lossy())
}

fn shell_escape(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'/' | b'_' | b'-' | b'.' | b':' | b'@' | b'%' | b'+' | b'='
                )
        })
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Char-boundary-safe 8-char session prefix for logs and status lines.
///
/// A document may carry a legacy, migrated, or hand-edited `session:`
/// frontmatter value that is shorter than 8 bytes (including empty) or whose
/// 8th byte falls inside a multibyte UTF-8 character. A bare `&session_id[..8]`
/// panics on either — and because this runs inside the pane-spawned
/// `agent-doc start --route-owned` CLI (no FFI `catch_unwind`, no panic hook),
/// that panic surfaces as a raw backtrace in the freshly created pane: the
/// "agent-doc start crash". `str::get` returns `None` instead of panicking.
fn session_id_short(session_id: &str) -> &str {
    session_id.get(..8).unwrap_or(session_id)
}

pub type SessionLog = agent_doc_ops_log_io::SharedAppendLog;

pub struct StartRuntime {
    pub session_id: String,
    pub fm: frontmatter::Frontmatter,
    pub global_config: agent_doc_config::Config,
    pub canonical: PathBuf,
    pub project_root: PathBuf,
    pub session_log: Option<SessionLog>,
    pub stderr_redirect: SupervisorStderrRedirect,
    pub harness: agent_doc_harness::HarnessConfig,
    pub pane_id: String,
    pub supervisor_instance_id: String,
    pub registry_publication_retry: Option<StartSupervisorRegistryTarget>,
    pub actor_record: agent_doc_controller::actor::ActorRecord,
    pub post_start_document_model_ensure: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartRuntimeAdmission {
    NewSession,
    SupervisorReexecPreservingChild,
}

impl StartRuntimeAdmission {
    fn preserves_session_lifecycle(self) -> bool {
        matches!(self, Self::SupervisorReexecPreservingChild)
    }
}

fn should_enforce_route_owned_queue_control(
    route_owned: bool,
    admission: StartRuntimeAdmission,
    start_purpose: RouteOwnedStartPurpose,
    control_state: &str,
) -> bool {
    let admission = if admission.preserves_session_lifecycle() {
        RouteOwnedStartAdmission::SupervisorReentry
    } else {
        RouteOwnedStartAdmission::NewSession(start_purpose)
    };
    route_owned_start_blocked_by_queue_control(route_owned, admission, control_state)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SupervisorReentryActorDecision {
    Retain,
    RepairClosed,
    RepairPaneless,
    RejectPaneMismatch,
}

fn supervisor_reentry_actor_decision(
    pane_id: &str,
    record: &agent_doc_controller::actor::ActorRecord,
) -> SupervisorReentryActorDecision {
    if record.state == agent_doc_controller::actor::ActorState::Closed {
        return SupervisorReentryActorDecision::RepairClosed;
    }
    if record.pane_id.is_empty() {
        return SupervisorReentryActorDecision::RepairPaneless;
    }
    if record.pane_id == pane_id {
        SupervisorReentryActorDecision::Retain
    } else {
        SupervisorReentryActorDecision::RejectPaneMismatch
    }
}

struct SupervisorReentryActorInput<'a> {
    canonical: &'a Path,
    document_session_id: &'a str,
    pane_id: &'a str,
    pane_window: &'a str,
    project_root: &'a Path,
    harness: &'a str,
    session_log: &'a mut Option<SessionLog>,
    record: agent_doc_controller::actor::ActorRecord,
}

fn recover_supervisor_reentry_actor(
    input: SupervisorReentryActorInput<'_>,
) -> Result<agent_doc_controller::actor::ActorRecord> {
    let SupervisorReentryActorInput {
        canonical,
        document_session_id,
        pane_id,
        pane_window,
        project_root,
        harness,
        session_log,
        record,
    } = input;
    // A supervisor self-exec preserves the already-running child and therefore
    // the controller actor is the live session authority. The document's durable
    // `session:` metadata can legitimately lag that actor (for example after an
    // operator restores the document from HEAD while keeping the live session).
    // Requiring those two ids to match kills the replacement supervisor and
    // strands the healthy child. Exact active bindings are retained. A closed
    // or pane-less row has relinquished transport ownership, so preserve-child
    // re-entry repairs it through the controller under the actor's authoritative
    // session. A different non-empty active pane remains a hard conflict.
    let decision = supervisor_reentry_actor_decision(pane_id, &record);
    match decision {
        SupervisorReentryActorDecision::Retain => Ok(record),
        SupervisorReentryActorDecision::RepairClosed
        | SupervisorReentryActorDecision::RepairPaneless => {
            let reason = match decision {
                SupervisorReentryActorDecision::RepairClosed => "closed_actor",
                SupervisorReentryActorDecision::RepairPaneless => "paneless_actor",
                _ => unreachable!(),
            };
            let prior_generation = record.generation;
            let repaired = start_controller_session(StartControllerSessionInput {
                file: canonical,
                canonical,
                project_root,
                session_id: &record.session_id,
                pane_id,
                pane_window,
                start_generation: prior_generation.checked_add(1).with_context(|| {
                    format!(
                        "cannot repair supervisor reentry for {} at exhausted generation {}",
                        canonical.display(),
                        prior_generation
                    )
                })?,
                harness: if record.harness.trim().is_empty() {
                    harness
                } else {
                    &record.harness
                },
                session_log,
            })?;
            let message = format!(
                "supervisor_reexec_actor_repaired file={} pane={} metadata_session={} authoritative_session={} prior_generation={} new_generation={} prior_state={} reason={} lifecycle=preserved",
                canonical.display(),
                pane_id,
                document_session_id,
                repaired.session_id,
                prior_generation,
                repaired.generation,
                record.state.as_str(),
                reason,
            );
            log_event(session_log, &message);
            agent_doc_ops_log_io::log_op(canonical, &message);
            Ok(repaired)
        }
        SupervisorReentryActorDecision::RejectPaneMismatch => anyhow::bail!(
            "cannot reenter supervisor for {}: document metadata session={} pane={}, authoritative session={} pane={} generation={} state={}",
            canonical.display(),
            document_session_id,
            pane_id,
            record.session_id,
            record.pane_id,
            record.generation,
            record.state.as_str()
        ),
    }
}

#[derive(Debug)]
struct SessionIdentityRekey {
    previous_session_id: String,
    owner: agent_doc_session_registry_io::SessionIdentityOwner,
}

#[derive(Debug)]
struct ResolvedStartSessionIdentity {
    content: String,
    session_id: String,
    rekey: Option<SessionIdentityRekey>,
}

fn publish_session_identity_observation_with(
    project_root: &Path,
    file: &Path,
    session_id: &str,
    publish: &mut impl FnMut(&Path, &agent_doc_state_backbone::StateEvent) -> Result<bool>,
) -> Result<()> {
    let resolved_file = if file.is_absolute() {
        file.to_path_buf()
    } else {
        project_root.join(file)
    };
    let canonical = std::fs::canonicalize(&resolved_file).unwrap_or(resolved_file);
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    let event = agent_doc_state_backbone::StateEvent::new(
        format!(
            "document-session-identity:{}:{}",
            document_hash,
            agent_doc_hash::content_hash(session_id)
        ),
        agent_doc_state_backbone::StateFact::DocumentSessionIdentityObserved {
            document_hash,
            canonical_path: canonical.display().to_string(),
            session_id: session_id.to_string(),
        },
    );
    publish(project_root, &event)?;
    Ok(())
}

fn resolve_start_session_identity_with_publisher(
    project_root: &Path,
    file: &Path,
    content: String,
    session_id: String,
    mut publish: impl FnMut(&Path, &agent_doc_state_backbone::StateEvent) -> Result<bool>,
) -> Result<ResolvedStartSessionIdentity> {
    if agent_doc_session_registry_io::durable_session_identity_claim_in(
        project_root,
        &session_id,
        file,
    )?
    .is_none()
    {
        let compatibility_claim = agent_doc_session_registry_io::session_identity_claim_in(
            project_root,
            &session_id,
            file,
        )?;
        let compatibility_owner = match compatibility_claim {
            agent_doc_session_registry_io::SessionIdentityClaim::OwnedByDocument(owner)
            | agent_doc_session_registry_io::SessionIdentityClaim::Conflicting(owner) => {
                Some(owner)
            }
            agent_doc_session_registry_io::SessionIdentityClaim::Unclaimed => None,
        };
        if let Some(owner) = compatibility_owner
            && !owner.file.is_empty()
        {
            publish_session_identity_observation_with(
                project_root,
                Path::new(&owner.file),
                &session_id,
                &mut publish,
            )?;
        }
    }
    publish_session_identity_observation_with(project_root, file, &session_id, &mut publish)?;
    let Some(claim) = agent_doc_session_registry_io::durable_session_identity_claim_in(
        project_root,
        &session_id,
        file,
    )?
    else {
        anyhow::bail!(
            "session identity observation for {} was published but is absent from the durable projection",
            file.display()
        );
    };
    let agent_doc_session_registry_io::SessionIdentityClaim::Conflicting(owner) = claim else {
        return Ok(ResolvedStartSessionIdentity {
            content,
            session_id,
            rekey: None,
        });
    };

    let previous_session_id = session_id;
    let session_id = uuid::Uuid::new_v4().to_string();
    let content = frontmatter::set_session_id(&content, &session_id)?;
    publish_session_identity_observation_with(project_root, file, &session_id, &mut publish)?;
    Ok(ResolvedStartSessionIdentity {
        content,
        session_id,
        rekey: Some(SessionIdentityRekey {
            previous_session_id,
            owner,
        }),
    })
}

fn resolve_start_session_identity(
    project_root: &Path,
    file: &Path,
    content: String,
    session_id: String,
) -> Result<ResolvedStartSessionIdentity> {
    resolve_start_session_identity_with_publisher(
        project_root,
        file,
        content,
        session_id,
        agent_doc_controller_io::project_controller::publish_state_event,
    )
}

pub fn log_event(log: &mut Option<SessionLog>, msg: &str) {
    if let Some(f) = log {
        let _ = writeln!(f, "[{}] {}", timestamp(), msg);
    }
}

pub fn start_console_status(
    session_log: &mut Option<SessionLog>,
    route_owned: bool,
    message: impl AsRef<str>,
) {
    let message = message.as_ref();
    let printed = !route_owned || agent_doc_tmux_commands::input_diag::verbose_enabled();
    log_event(
        session_log,
        &format!(
            "start_console_status route_owned={} printed={} message={:?}",
            route_owned, printed, message
        ),
    );
    if printed {
        eprintln!("{message}");
    }
}

pub fn open_session_log(file: &Path, session_id: &str) -> Option<SessionLog> {
    let path = agent_doc_supervisor_io::startup_miss::supervisor_session_log_path(file, session_id)
        .ok()
        .flatten()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let _ = agent_doc_ops_log_io::rotate_log_if_oversized(
        &path,
        agent_doc_ops_log_io::LOG_ROTATE_MAX_BYTES,
    );
    SessionLog::open(path).ok()
}

fn timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    agent_doc_log_time::format_log_timestamp(now)
}

fn current_pane_id_from_env() -> Option<String> {
    std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane| !pane.trim().is_empty())
}

fn disk_document_allows_pre_admission_pane_guard(file: &Path) -> bool {
    agent_doc_frontmatter_io::session::read_session_id(file).is_some()
}

struct StartAdmissionLaunchLog<'a> {
    session_log: &'a mut Option<SessionLog>,
    route_owned: bool,
}

impl SupervisorLaunchLog for StartAdmissionLaunchLog<'_> {
    fn log_event(&mut self, msg: &str) {
        log_event(self.session_log, msg);
    }

    fn start_console_status(&mut self, message: &str) {
        start_console_status(self.session_log, self.route_owned, message);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartAdmissionReadAuthority {
    CurrentDocument,
    DiskMetadataBootstrapEditorModelUnavailable,
    DiskMetadataBootstrapSupervisorReentry,
}

impl StartAdmissionReadAuthority {
    fn needs_post_start_document_model_ensure(self) -> bool {
        !matches!(self, StartAdmissionReadAuthority::CurrentDocument)
    }
}

struct StartAdmissionDocument {
    content: String,
    authority: StartAdmissionReadAuthority,
}

fn start_admission_fallback_for_current_text(
    current: &agent_doc_crdt_relay_io::CurrentText,
) -> Option<StartAdmissionReadAuthority> {
    match current {
        agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica
        | agent_doc_crdt_relay_io::CurrentText::EditorSyncPending => {
            Some(StartAdmissionReadAuthority::DiskMetadataBootstrapEditorModelUnavailable)
        }
        agent_doc_crdt_relay_io::CurrentText::Detached
        | agent_doc_crdt_relay_io::CurrentText::Current { .. } => None,
    }
}

fn start_admission_fallback_authority(
    admission: StartRuntimeAdmission,
    current: Option<&agent_doc_crdt_relay_io::CurrentText>,
) -> Option<StartAdmissionReadAuthority> {
    current
        .and_then(start_admission_fallback_for_current_text)
        .or_else(|| {
            admission
                .preserves_session_lifecycle()
                .then_some(StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry)
        })
}

fn current_text_label(current: &agent_doc_crdt_relay_io::CurrentText) -> &'static str {
    match current {
        agent_doc_crdt_relay_io::CurrentText::Detached => "detached",
        agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica => {
            "editor_attached_model_missing"
        }
        agent_doc_crdt_relay_io::CurrentText::EditorSyncPending => "editor_sync_pending",
        agent_doc_crdt_relay_io::CurrentText::Current { .. } => "current",
    }
}

fn start_admission_current_text_for_fallback(
    file: &Path,
) -> Option<agent_doc_crdt_relay_io::CurrentText> {
    match agent_doc_controller_io::project_controller::current_text_via_controller_model_read_for_doc(
        file,
        "prepare_start_runtime",
    ) {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Detached)) => {
            start_admission_local_current_text_for_fallback(file)
                .or(Some(agent_doc_crdt_relay_io::CurrentText::Detached))
        }
        Ok(Some(current)) => Some(current),
        Ok(None) => start_admission_local_current_text_for_fallback(file)
            .or(Some(agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica)),
        Err(controller_err) => match agent_doc_crdt_relay_io::current_text_for_file(file) {
            Ok(current) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "start_admission_current_text_controller_unavailable file={} fallback=local_relay current_state={} controller_error={}",
                        file.display(),
                        current_text_label(&current),
                        format!("{controller_err:#}").replace('\n', "\\n"),
                    ),
                );
                Some(current)
            }
            Err(local_err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "start_admission_current_text_unavailable file={} controller_error={} local_relay_error={}",
                        file.display(),
                        format!("{controller_err:#}").replace('\n', "\\n"),
                        format!("{local_err:#}").replace('\n', "\\n"),
                    ),
                );
                None
            }
        }
    }
}

fn start_admission_local_current_text_for_fallback(
    file: &Path,
) -> Option<agent_doc_crdt_relay_io::CurrentText> {
    match agent_doc_crdt_relay_io::current_text_for_file(file) {
        Ok(current) if start_admission_fallback_for_current_text(&current).is_some() => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "start_admission_current_text_local_relay file={} current_state={}",
                    file.display(),
                    current_text_label(&current),
                ),
            );
            return Some(current);
        }
        Ok(_) => {}
        Err(local_err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "start_admission_current_text_local_relay_error file={} error={}",
                    file.display(),
                    format!("{local_err:#}").replace('\n', "\\n"),
                ),
            );
        }
    }
    None
}

fn resolve_start_admission_disk_metadata_bootstrap(
    file: &Path,
    authority: StartAdmissionReadAuthority,
    current: Option<&agent_doc_crdt_relay_io::CurrentText>,
    original_error: &str,
) -> Result<StartAdmissionDocument> {
    let content = match authority {
        StartAdmissionReadAuthority::DiskMetadataBootstrapEditorModelUnavailable => {
            agent_doc_document_realtime_io::resolve_disk_current_document_content(
                file,
                "prepare_start_runtime_metadata_bootstrap",
            )
        }
        StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry => {
            // A hot-reexec replaces only the supervisor transport around an
            // already-running child. Disk is metadata input here, not document
            // authority competing with the actor during controller handoff.
            agent_doc_document_realtime_io::peek_disk_document_content(
                file,
                "prepare_start_runtime_reentry_metadata_bootstrap",
            )
        }
        StartAdmissionReadAuthority::CurrentDocument => anyhow::bail!(
            "start admission disk metadata bootstrap requires a disk bootstrap authority"
        ),
    }
    .with_context(|| {
        format!(
            "prepare_start_runtime: failed to read disk metadata bootstrap {}",
            file.display()
        )
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "start_admission_disk_metadata_bootstrap file={} mode={} current_state={} original_error={}",
            file.display(),
            match authority {
                StartAdmissionReadAuthority::DiskMetadataBootstrapEditorModelUnavailable => {
                    "editor_model_unavailable"
                }
                StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry => {
                    "supervisor_reentry"
                }
                StartAdmissionReadAuthority::CurrentDocument => "invalid",
            },
            current.map(current_text_label).unwrap_or("unavailable"),
            original_error.replace('\n', "\\n")
        ),
    );
    Ok(StartAdmissionDocument { content, authority })
}

fn resolve_start_admission_document(
    file: &Path,
    admission: StartRuntimeAdmission,
) -> Result<StartAdmissionDocument> {
    match agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "prepare_start_runtime",
    ) {
        Ok(content) => Ok(StartAdmissionDocument {
            content,
            authority: StartAdmissionReadAuthority::CurrentDocument,
        }),
        Err(resolve_err) => {
            let current = start_admission_current_text_for_fallback(file);
            let authority = start_admission_fallback_authority(admission, current.as_ref());
            let Some(authority) = authority else {
                return Err(resolve_err);
            };
            let original_error = format!("{resolve_err:#}");
            resolve_start_admission_disk_metadata_bootstrap(
                file,
                authority,
                current.as_ref(),
                &original_error,
            )
        }
    }
}

pub fn prepare_start_runtime(file: &Path, force: bool, route_owned: bool) -> Result<StartRuntime> {
    prepare_start_runtime_with_harness(file, force, route_owned, None)
}

pub fn prepare_start_runtime_with_harness(
    file: &Path,
    force: bool,
    route_owned: bool,
    harness_override: Option<&str>,
) -> Result<StartRuntime> {
    prepare_start_runtime_with_harness_and_purpose(
        file,
        force,
        route_owned,
        RouteOwnedStartPurpose::Dispatch,
        harness_override,
    )
}

pub fn prepare_start_runtime_with_harness_and_purpose(
    file: &Path,
    force: bool,
    route_owned: bool,
    start_purpose: RouteOwnedStartPurpose,
    harness_override: Option<&str>,
) -> Result<StartRuntime> {
    prepare_start_runtime_with_admission(
        file,
        force,
        route_owned,
        StartRuntimeAdmission::NewSession,
        start_purpose,
        harness_override,
    )
}

/// Prepare a replacement supervisor that will adopt a child preserved across
/// `execve`.
///
/// This is a transport reentry, not a new session lifecycle. The existing
/// controller actor must still own the same document/session/pane, and its
/// generation and runtime state are retained.
pub fn prepare_start_runtime_reentry(
    file: &Path,
    force: bool,
    route_owned: bool,
) -> Result<StartRuntime> {
    prepare_start_runtime_with_admission(
        file,
        force,
        route_owned,
        StartRuntimeAdmission::SupervisorReexecPreservingChild,
        RouteOwnedStartPurpose::Dispatch,
        None,
    )
}

fn prepare_start_runtime_with_admission(
    file: &Path,
    force: bool,
    route_owned: bool,
    admission: StartRuntimeAdmission,
    start_purpose: RouteOwnedStartPurpose,
    harness_override: Option<&str>,
) -> Result<StartRuntime> {
    if !file.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }

    let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let project_root = start_project_root(&canonical)?;
    // A route-owned child is autonomous infrastructure even when the tmux
    // command itself was already submitted. Re-check durable queue control at
    // the lifecycle boundary to close the pause-vs-route race. Supervisor
    // exec-reentry is exempt because it preserves an already-running child.
    if let Some(control) = agent_doc_sqlite::state_store::load_effective_queue_control_for_path(
        &project_root,
        &canonical,
    )? && should_enforce_route_owned_queue_control(
        route_owned,
        admission,
        start_purpose,
        &control.state,
    ) {
        let reason = control.reason.as_deref().unwrap_or("unspecified");
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_owned_start_blocked_by_queue_control file={} state={} reason={}",
                file.display(),
                control.state,
                reason.replace(' ', "_")
            ),
        );
        anyhow::bail!(
            "route-owned start for {} is blocked while queue control is {} ({}); resume queue control before starting a routed harness",
            file.display(),
            control.state,
            reason,
        );
    }
    restore_missing_ambient_tmux_socket()?;
    let admission_tmux = agent_doc_tmux_io::configured_tmux();
    if disk_document_allows_pre_admission_pane_guard(file)
        && let Some(pane_id) = current_pane_id_from_env()
        && let Some(other) = agent_doc_sync_io::sync::pane_owned_document_other_than(
            &admission_tmux,
            &pane_id,
            &canonical,
        )
    {
        let message = format!(
            "start_cross_document_owner_pane_refused file={} pane={} pane_owns={} phase=pre_admission",
            file.display(),
            pane_id,
            other
        );
        agent_doc_ops_log_io::log_op(file, &message);
        anyhow::bail!(
            "current tmux pane {} already owns another agent-doc document: {}. Run `agent-doc start {}` from a different shell/tmux pane, or use the editor sync/route action to provision a separate owner.",
            pane_id,
            other,
            file.display()
        );
    }

    if !admission.preserves_session_lifecycle() {
        let _ = agent_doc_run_io::repair_document_frontmatter_on_disk(file);
    }
    let AdmittedStartDocument {
        identity:
            ResolvedStartSessionIdentity {
                content: updated_content,
                mut session_id,
                rekey: rekeyed_session_identity,
            },
        assigned_missing_session_uuid,
        post_start_document_model_ensure,
    } = admit_start_document(file, admission, |content, session_id| {
        resolve_start_session_identity(&project_root, file, content, session_id)
    })?;

    // Lazily/CP is the durable current-document authority. Retire the legacy
    // append-only queue recovery journal instead of replaying it over that
    // frontier; replay could not distinguish a crash-lost add from an
    // operator-authored deletion and was the direct resurrection source.
    let rc = agent_doc_run_context_io::cycle_context(file.to_path_buf());
    let (fm, _body) = agent_doc_frontmatter_io::session::parse_for_file_with_context(
        &updated_content,
        file,
        &rc.ssh_context(),
    )?;
    let global_config = (*rc.global_config()).clone();
    let mut session_log = open_session_log(&canonical, &session_id);
    if let Some(open_file_descriptors) = agent_doc_fs::open_file_descriptor_count() {
        log_event(
            &mut session_log,
            &format!(
                "supervisor_resource_pressure open_file_descriptors={open_file_descriptors} \
                 log_rotate_max_bytes={}",
                agent_doc_ops_log_io::LOG_ROTATE_MAX_BYTES
            ),
        );
    }
    if assigned_missing_session_uuid {
        start_console_status(
            &mut session_log,
            route_owned,
            format!("Generated session UUID: {session_id}"),
        );
    }
    if let Some(rekey) = rekeyed_session_identity {
        let message = format!(
            "session_identity_rekeyed file={} previous_session_id={} new_session_id={} owner_file={} owner_pane={} owner_registered={}",
            file.display(),
            rekey.previous_session_id,
            session_id,
            rekey.owner.file,
            rekey.owner.pane,
            rekey.owner.started,
        );
        log_event(&mut session_log, &message);
        agent_doc_ops_log_io::log_op(file, &message);
        start_console_status(
            &mut session_log,
            route_owned,
            format!(
                "[start] copied session identity belonged to {}; assigned a fresh identity",
                rekey.owner.file
            ),
        );
    }

    // Capture harness authority before new-session cleanup closes the prior actor.
    // Cache-conflict recovery can temporarily remove `agent:` from the document;
    // in that state the prior actor is the only evidence that this is a Codex
    // session, and closing it first silently falls through to the Claude default.
    let active_actor_harness = capture_actor_harness_before_session_cleanup(
        harness_override.or(fm.agent.as_deref()),
        || {
            // `authoritative_actor_binding` intentionally filters closed actors
            // because it serves dispatch admission. Start needs the broader
            // operator projection: a closed actor still owns durable harness
            // identity during an explicit new-session recovery.
            agent_doc_controller_io::project_controller::session_operator_status(
                &project_root,
                &canonical,
            )
            .ok()
            .and_then(|status| status.record)
            .map(|record| record.harness)
        },
        || {
            if !admission.preserves_session_lifecycle() {
                close_stale_start_actors(&project_root, &mut session_log, route_owned);
            }
        },
    );
    let harness_selection = agent_doc_supervisor::harness_authority::resolve_harness_authority(
        &agent_doc_supervisor::harness_authority::HarnessAuthorityFacts {
            declared_document_agent: harness_override
                .map(str::to_string)
                .or_else(|| fm.agent.clone()),
            active_actor_harness,
            configured_default_agent: global_config.default_agent.clone(),
        },
    );
    let harness = agent_doc_harness::HarnessConfig::from_agent_name(&harness_selection.agent);
    let stderr_redirect = {
        let mut launch_log = StartAdmissionLaunchLog {
            session_log: &mut session_log,
            route_owned,
        };
        SupervisorStderrRedirect::maybe_start(&project_root, &harness, &mut launch_log)
    };
    report_harness_resolution(&fm, &global_config, &harness, &mut session_log, route_owned);

    ensure_inside_tmux(file)?;
    let tmux = tmux_for_environment();
    let pane_id = agent_doc_tmux_io::current_pane_id_from_env_or_tmux(&tmux)
        .context("failed to query current tmux pane")?;

    if let Some(diagnostic) = agent_doc_run_io::recursive_codex_start_invocation_diagnostic(
        file,
        &session_id,
        &harness.binary,
    ) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_recursive_self_owned_pane_refused file={} pane={} session_id={}",
                file.display(),
                pane_id,
                session_id
            ),
        );
        anyhow::bail!("{}", diagnostic);
    }

    if let Some(other) =
        agent_doc_sync_io::sync::pane_owned_document_other_than(&tmux, &pane_id, &canonical)
    {
        let message = format!(
            "start_cross_document_owner_pane_refused file={} pane={} pane_owns={} session_id={}",
            file.display(),
            pane_id,
            other,
            session_id
        );
        log_event(&mut session_log, &message);
        agent_doc_ops_log_io::log_op(file, &message);
        anyhow::bail!(
            "current tmux pane {} already owns another agent-doc document: {}. Run `agent-doc start {}` from a different shell/tmux pane, or use the editor sync/route action to provision a separate owner.",
            pane_id,
            other,
            file.display()
        );
    }

    clear_superseded_startup_miss(file, &mut session_log, route_owned)?;
    let unresolved_startup_miss = agent_doc_supervisor_io::startup_miss::load_startup_miss(file)
        .ok()
        .flatten();

    let mut force_superseded_pane = None;
    if !force {
        if let Some(action) =
            existing_session_pane_action(&tmux, &project_root, &session_id, file, &pane_id)?
        {
            match action {
                ExistingSessionPaneAction::Refuse(conflicting_pane) => {
                    if let Some(miss) = unresolved_startup_miss.as_ref()
                        && miss.pane_id == conflicting_pane
                    {
                        let miss_ts =
                            agent_doc_supervisor::startup_miss::format_timestamp(miss.timestamp);
                        anyhow::bail!(
                            "startup-miss from {} still belongs to alive pane {} for {}.\n\n{}",
                            miss_ts,
                            conflicting_pane,
                            file.display(),
                            format_existing_pane_conflict_error(
                                &tmux,
                                file,
                                &pane_id,
                                &conflicting_pane
                            )
                        );
                    }
                    anyhow::bail!(
                        "{}",
                        format_existing_pane_conflict_error(
                            &tmux,
                            file,
                            &pane_id,
                            &conflicting_pane
                        )
                    );
                }
            }
        }
    } else {
        start_console_status(
            &mut session_log,
            route_owned,
            format!(
                "[start] --force: bypassing existing session pane reuse for {}",
                file.display()
            ),
        );
        // GH #243/#354: prove a bypassed owner is safe to retire before
        // changing authority, but do not retire it until the controller has
        // accepted the replacement generation below.
        if let Some(ExistingSessionPaneAction::Refuse(superseded_pane)) =
            existing_session_pane_action(&tmux, &project_root, &session_id, file, &pane_id)?
        {
            let action = agent_doc_sync_io::superseded_owner::superseded_owner_decision(
                &tmux,
                file,
                &superseded_pane,
            );
            if let agent_doc_supervisor::session_owner::SupersededOwnerAction::Defer {
                protection,
                ..
            } = action
            {
                let window = tmux
                    .pane_window(&superseded_pane)
                    .unwrap_or_else(|_| "unknown".to_string());
                anyhow::bail!(
                    "[start] --force deferred for {}: duplicate owner pane {} in window {} is protected ({}); requested owner pane {} was not started. Retry after the duplicate reaches an idle, input-free boundary or move focus away from it.",
                    file.display(),
                    superseded_pane,
                    window,
                    protection.reason(),
                    pane_id,
                );
            }
            force_superseded_pane = Some(superseded_pane);
        }
    }

    // Single-session default: the project pin is the expected session and a
    // stray pane is relocated into it. Multi-session (`tmux_sessions`, GH #17):
    // the document binding, else the pane's own allowed session (no
    // relocation), else the allowed pin; a pane stranded in a disallowed
    // session with no allowed target fails closed.
    let session_policy = agent_doc_sync_io::sync::tmux_session_policy_for_root(&project_root);
    let pane_session = tmux.pane_session(&pane_id).ok();
    let start_target = agent_doc_sync::start_session_target(
        &session_policy,
        pane_session.as_deref(),
        agent_doc_sync_io::sync::document_tmux_session_binding(&canonical).as_deref(),
        agent_doc_project_config_io::project_tmux_session_for_root(&project_root).as_deref(),
    )
    .map_err(|refused| anyhow::anyhow!("[start] {refused}"))?;
    // Starting inside an isolated editor view must not pull that pane back into
    // the project's main session. The controller hydrates this projection from
    // durable binding state before accepting layout effects.
    agent_doc_controller_io::project_controller::ensure_controller_running(
        &project_root,
        LaunchMode::Lazy,
    )?;
    let main_layout_eligibility =
        agent_doc_controller_io::project_controller::main_layout_eligibility(&project_root)?;
    let main_layout_relocation_allowed =
        main_layout_eligibility.permits(canonical.to_string_lossy().as_ref());
    // `#ideriderindependentnav`: in `per_installation` mode a pane in one of
    // this project's own navigation lane sessions belongs to that lane (a route, claim, start, or lane layout
    // started it there). Start never moves a pane between lanes; only an
    // explicit layout claim hands one over.
    // In `shared` mode a lane session is stale and the shared sync adopts its
    // panes (`#ridernavp6switchback`), so the pre-lane relocation applies.
    let lanes_enabled = agent_doc_project_config_io::editor_navigation_lanes(
        &agent_doc_project_config_io::load_project_for_root(&project_root),
    );
    let in_navigation_lane = lanes_enabled
        && pane_session.as_deref().is_some_and(|session| {
            agent_doc_controller_io::project_controller::is_owned_navigation_lane_session(
                &tmux,
                &project_root,
                session,
            )
        });
    if in_navigation_lane {
        agent_doc_ops_log_io::log_op(
            &canonical,
            &format!(
                "start_navigation_lane_pane_kept pane={} session={}",
                pane_id,
                pane_session.as_deref().unwrap_or_default(),
            ),
        );
    }
    if let Some(target) = start_target
        && main_layout_relocation_allowed
        && !in_navigation_lane
        && !log_start_relocation(
            &canonical,
            &pane_id,
            &target.session,
            relocate_pane_into_session(&tmux, &pane_id, &target.session),
        )
        && target.authority == agent_doc_sync::LayoutSessionAuthority::ScopedProject
        && pane_session
            .as_deref()
            .is_some_and(|session| session_policy.allows(session))
    {
        rebind_project_tmux_session_if_expected_dead(
            &tmux,
            &project_root,
            &pane_id,
            &target.session,
        );
    }

    let pane_window = agent_doc_tmux_io::target_window_id(&tmux, &pane_id).unwrap_or_default();
    let reentry_actor = if admission.preserves_session_lifecycle() {
        agent_doc_controller_io::project_controller::ensure_controller_running(
            &project_root,
            LaunchMode::Lazy,
        )?;
        let record = agent_doc_controller_io::project_controller::authoritative_actor_binding(
            &project_root,
            &canonical,
        )?
        .with_context(|| {
            format!(
                "cannot reenter supervisor for {} without an authoritative actor binding",
                canonical.display()
            )
        })?;
        let record = recover_supervisor_reentry_actor(SupervisorReentryActorInput {
            canonical: &canonical,
            document_session_id: &session_id,
            pane_id: &pane_id,
            pane_window: &pane_window,
            project_root: &project_root,
            harness: &harness.binary,
            session_log: &mut session_log,
            record,
        })?;
        if record.session_id != session_id {
            let metadata_session_id = std::mem::replace(&mut session_id, record.session_id.clone());
            let message = format!(
                "supervisor_reexec_session_authority_adopted file={} pane={} metadata_session={} authoritative_session={} generation={} reason=preserved_child_actor_is_live_authority",
                file.display(),
                pane_id,
                metadata_session_id,
                session_id,
                record.generation,
            );
            log_event(&mut session_log, &message);
            agent_doc_ops_log_io::log_op(file, &message);
            // Continue the replacement supervisor in the live actor's session
            // log. The metadata-session log keeps the adoption receipt above.
            session_log = open_session_log(&canonical, &session_id);
            log_event(&mut session_log, &message);
        }
        Some(record)
    } else {
        None
    };
    let prior_entry = agent_doc_session_registry_io::lookup_entry_in(&project_root, &session_id)?;
    let supervisor_instance_id = if admission.preserves_session_lifecycle() {
        prior_entry
            .as_ref()
            .map(|entry| entry.supervisor_instance_id.trim())
            .filter(|instance_id| !instance_id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    } else {
        uuid::Uuid::new_v4().to_string()
    };

    let actor_record = if let Some(record) = reentry_actor {
        log_event(
            &mut session_log,
            &format!(
                "supervisor_reexec_session_reentry file={} pane={} session={} generation={} state={} lifecycle=preserved",
                file.display(),
                pane_id,
                session_id_short(&session_id),
                record.generation,
                record.state.as_str()
            ),
        );
        record
    } else {
        let start_generation = {
            let generations = agent_doc_session_actor_io::next_generation(&canonical, &session_id)
                .unwrap_or(agent_doc_supervisor::OwnershipGeneration {
                    prior_generation: 0,
                    new_generation: 1,
                });
            log_event(
                &mut session_log,
                &agent_doc_supervisor::format_transition_event(
                    agent_doc_supervisor::OwnershipTransitionEvent {
                        caller: "start",
                        reason: "session_start",
                        prior_generation: generations.prior_generation,
                        new_generation: generations.new_generation,
                        old_pane: prior_entry.as_ref().map(|entry| entry.pane.as_str()),
                        new_pane: &pane_id,
                        old_window: prior_entry.as_ref().and_then(|entry| {
                            (!entry.window.is_empty()).then_some(entry.window.as_str())
                        }),
                        new_window: Some(pane_window.as_str()),
                    },
                ),
            );
            generations.new_generation
        };
        log_event(
            &mut session_log,
            &format!(
                "session_start file={} pane={} session={} generation={}",
                file.display(),
                pane_id,
                session_id_short(&session_id),
                start_generation
            ),
        );
        // #gh354-force-start-accept: controller admission is the authority edge.
        let record = start_controller_session(StartControllerSessionInput {
            file,
            canonical: &canonical,
            project_root: &project_root,
            session_id: &session_id,
            pane_id: &pane_id,
            pane_window: &pane_window,
            start_generation,
            harness: &harness.binary,
            session_log: &mut session_log,
        })?;
        log_event(
            &mut session_log,
            &format!(
                "controller_session_start generation={} state={} harness={}",
                record.generation,
                record.state.as_str(),
                record.harness
            ),
        );
        start_console_status(
            &mut session_log,
            route_owned,
            format!(
                "Registered session {} -> pane {}",
                session_id_short(&session_id),
                pane_id
            ),
        );
        record
    };
    if let Some(superseded_pane) = force_superseded_pane {
        // #gh354-force-start-retire: never destroy the prior owner until the
        // controller has accepted the replacement generation. A protection
        // change after the preflight becomes a durable idle-retirement request.
        if let Err(error) = agent_doc_sync_io::superseded_owner::retire_superseded_owner_pane(
            &tmux,
            file,
            &superseded_pane,
            &pane_id,
            agent_doc_sync_io::superseded_owner::SUPERSEDED_OWNER_EXIT_GRACE,
            "start_force_superseded_owner_accepted",
        ) {
            let message = format!(
                "start_force_superseded_owner_retire_after_accept_failed file={} pane={} owner={} error={}",
                file.display(),
                superseded_pane,
                pane_id,
                format!("{error:#}").replace('\n', "\\n"),
            );
            log_event(&mut session_log, &message);
            agent_doc_ops_log_io::log_op(file, &message);
            eprintln!(
                "[start] replacement controller accepted for {}, but superseded pane {} could not be retired: {error:#}",
                file.display(),
                superseded_pane,
            );
        }
    }
    let registry_publication_retry =
        publish_start_supervisor_registry(StartSupervisorRegistryPublication {
            file,
            canonical: &canonical,
            project_root: &project_root,
            session_id: &session_id,
            pane_id: &pane_id,
            pane_window: &pane_window,
            supervisor_instance_id: &supervisor_instance_id,
            session_log: &mut session_log,
            route_owned,
        });

    if !admission.preserves_session_lifecycle() {
        fire_session_start_hooks(file, &session_id, &fm, &global_config, &harness);
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "supervisor_host_gate file={} hosting=in-process",
            file.display()
        ),
    );
    log_event(&mut session_log, "supervisor_host_gate hosting=in-process");

    Ok(StartRuntime {
        session_id,
        fm,
        global_config,
        canonical,
        project_root,
        session_log,
        stderr_redirect,
        harness,
        pane_id,
        supervisor_instance_id,
        registry_publication_retry,
        actor_record,
        post_start_document_model_ensure,
    })
}

fn close_stale_start_actors(
    project_root: &Path,
    session_log: &mut Option<SessionLog>,
    route_owned: bool,
) {
    match agent_doc_controller_io::project_controller::close_stale_starting_actors_for_caller(
        project_root,
        Duration::from_secs(3600),
        false,
        "start",
    ) {
        Ok((closed, kept)) if closed > 0 => start_console_status(
            session_log,
            route_owned,
            format!("[start] actors: {closed} stale starting closed, {kept} still active"),
        ),
        Ok(_) => {}
        Err(e) => start_console_status(
            session_log,
            route_owned,
            format!("[start] actor gc warning: {e}"),
        ),
    }
    match agent_doc_controller_io::project_controller::close_stale_dead_pane_actors_with_tmux_for_caller(
        project_root,
        false,
        "start",
        "stale_dead_pane_actor",
    ) {
        Ok((closed, kept)) if closed > 0 => start_console_status(
            session_log,
            route_owned,
            format!("[start] actors: {closed} stale dead-pane closed, {kept} still active"),
        ),
        Ok(_) => {}
        Err(e) => start_console_status(
            session_log,
            route_owned,
            format!("[start] dead-pane actor gc warning: {e}"),
        ),
    }
}

fn report_harness_resolution(
    fm: &frontmatter::Frontmatter,
    global_config: &agent_doc_config::Config,
    harness: &agent_doc_harness::HarnessConfig,
    session_log: &mut Option<SessionLog>,
    route_owned: bool,
) {
    let (source, _resolved_name) = if fm.agent.is_some() {
        ("frontmatter", fm.agent.as_deref().unwrap_or("?"))
    } else if global_config.default_agent.is_some() {
        (
            "config",
            global_config.default_agent.as_deref().unwrap_or("?"),
        )
    } else {
        ("fallback", "claude")
    };
    let env_harness = agent_doc_model_tier::detect_harness();
    start_console_status(
        session_log,
        route_owned,
        format!(
            "[start] harness resolved: binary={} source={} env={}",
            harness.binary, source, env_harness
        ),
    );
    if env_harness != "default" && env_harness != harness.binary {
        start_console_status(
            session_log,
            route_owned,
            format!(
                "[start] WARNING: harness mismatch - from_context resolved {} (via {}) but env detect_harness returned {}",
                harness.binary, source, env_harness
            ),
        );
    }
}

fn ensure_inside_tmux(file: &Path) -> Result<()> {
    if agent_doc_tmux_io::in_tmux() {
        return Ok(());
    }
    let server =
        agent_doc_session_registry_io::tmux_server::observe_tmux_server(&tmux_for_environment());
    let report = terminal_host_report(server.installed, server.running);
    anyhow::bail!(
        "start for {} is still outside tmux after bootstrap: {}. Retry `agent-doc start {}`; inspect `agent-doc env --json` if the host cannot provision a pane",
        file.display(),
        report.reason,
        file.display(),
    )
}

fn clear_superseded_startup_miss(
    file: &Path,
    session_log: &mut Option<SessionLog>,
    route_owned: bool,
) -> Result<()> {
    if let Some((miss, supersession)) =
        agent_doc_supervisor_io::startup_miss::take_superseded_startup_miss(
            agent_doc_supervisor_io::startup_miss::session_registry_lookup(),
            file,
        )?
    {
        let miss_ts = agent_doc_supervisor::startup_miss::format_timestamp(miss.timestamp);
        start_console_status(
            session_log,
            route_owned,
            format!(
                "[start] clearing stale startup-miss on pane {} from {} for {} because newer registered owner {} already took over",
                miss.pane_id,
                miss_ts,
                file.display(),
                supersession.registered_pane
            ),
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_startup_miss_cleared_superseded file={} stale_pane={} registered_pane={} miss_timestamp={} latest_start_timestamp={}",
                file.display(),
                miss.pane_id,
                supersession.registered_pane,
                miss_ts,
                supersession.latest_start_timestamp
            ),
        );
    }
    Ok(())
}

pub fn existing_session_pane_action(
    tmux: &tmux_router::Tmux,
    project_root: &Path,
    session_id: &str,
    file: &Path,
    current_pane: &str,
) -> Result<Option<ExistingSessionPaneAction>> {
    let entry = agent_doc_session_registry_io::lookup_entry_in(project_root, session_id)?;
    let live_owner = agent_doc_sync_io::sync::find_normal_path_owner_pane_excluding_quiet(
        tmux,
        file,
        session_id,
        Some(current_pane),
    );
    let entry_ref = entry.as_ref();
    let effective_entry = if let Some(entry) = entry_ref {
        if tmux.pane_alive(&entry.pane)
            && let Some(other) =
                agent_doc_sync_io::sync::pane_owned_document_other_than(tmux, &entry.pane, file)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "start_stale_registry_cross_document_pane_ignored file={} pane={} pane_owns={} session_id={}",
                    file.display(),
                    entry.pane,
                    other,
                    session_id
                ),
            );
            None
        } else {
            entry_ref
        }
    } else {
        None
    };
    Ok(existing_session_pane_action_from_entry(
        tmux,
        current_pane,
        effective_entry,
        live_owner.as_deref(),
    ))
}

pub fn existing_session_pane_action_from_entry(
    tmux: &tmux_router::Tmux,
    current_pane: &str,
    entry: Option<&tmux_router::RegistryEntry>,
    live_owner: Option<&str>,
) -> Option<ExistingSessionPaneAction> {
    let registry_pane = entry.map(|entry| entry.pane.as_str());
    let registry_pane_alive = registry_pane
        .map(|pane| tmux.pane_alive(pane))
        .unwrap_or(false);
    agent_doc_supervisor::session_owner::existing_session_pane_action(
        current_pane,
        registry_pane,
        registry_pane_alive,
        live_owner,
    )
}

pub fn format_existing_pane_conflict_error(
    tmux: &tmux_router::Tmux,
    file: &Path,
    current_pane: &str,
    conflicting_pane: &str,
) -> String {
    let conflict_session = tmux.pane_session(conflicting_pane).unwrap_or_default();
    let conflict_window =
        agent_doc_tmux_io::target_window_id(tmux, conflicting_pane).unwrap_or_default();
    let current_session = tmux.pane_session(current_pane).unwrap_or_default();
    let current_window =
        agent_doc_tmux_io::target_window_id(tmux, current_pane).unwrap_or_default();
    let document = file.display().to_string();
    format_existing_pane_conflict_error_from_facts(&ExistingPaneConflictFacts {
        document: &document,
        current_pane,
        conflicting_pane,
        conflict_session: &conflict_session,
        conflict_window: &conflict_window,
        current_session: &current_session,
        current_window: &current_window,
    })
}

pub use agent_doc_sync::StartRelocationPlacement;

/// What [`relocate_pane_into_session`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartRelocationOutcome {
    /// Already in the expected session, or tmux could not say where the pane is.
    NotNeeded,
    Relocated {
        from_session: String,
        placement: agent_doc_sync::StartRelocationPlacement,
    },
    Failed {
        from_session: String,
        placement: agent_doc_sync::StartRelocationPlacement,
        error: String,
    },
}

impl StartRelocationOutcome {
    /// True when the pane now lives in the expected session.
    pub fn in_expected_session(&self) -> bool {
        !matches!(self, Self::Failed { .. })
    }
}

/// Record a start relocation in ops.log (pane-count drift): it changes the tmux
/// topology outside the layout plane, and before this it was visible only on
/// the supervisor's stderr. Returns whether the pane is in the expected session.
fn log_start_relocation(
    file: &Path,
    pane_id: &str,
    expected_session: &str,
    outcome: StartRelocationOutcome,
) -> bool {
    match &outcome {
        StartRelocationOutcome::NotNeeded => {}
        StartRelocationOutcome::Relocated {
            from_session,
            placement,
        } => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_pane_session_relocated file={} pane={pane_id} from_session={from_session} to_session={expected_session} placement={}",
                file.display(),
                placement.label(),
            ),
        ),
        StartRelocationOutcome::Failed {
            from_session,
            placement,
            error,
        } => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_pane_session_relocation_failed file={} pane={pane_id} from_session={from_session} to_session={expected_session} placement={} error={error:?}",
                file.display(),
                placement.label(),
            ),
        ),
    }
    outcome.in_expected_session()
}

pub fn relocate_if_wrong_session(
    tmux: &tmux_router::Tmux,
    pane_id: &str,
    expected_session: &str,
) -> bool {
    relocate_pane_into_session(tmux, pane_id, expected_session).in_expected_session()
}

/// Move a starting pane into the expected session, preserving its visibility
/// class ([`agent_doc_sync::start_relocation_placement`]): a pane
/// parked in a stash window moves into the expected session's stash and stays
/// out of the visible layout; a visible pane joins beside the expected
/// session's active pane as before.
pub fn relocate_pane_into_session(
    tmux: &tmux_router::Tmux,
    pane_id: &str,
    expected_session: &str,
) -> StartRelocationOutcome {
    let actual_session = match tmux.pane_session(pane_id) {
        Ok(s) => s,
        Err(_) => return StartRelocationOutcome::NotNeeded,
    };
    if actual_session == expected_session {
        return StartRelocationOutcome::NotNeeded;
    }
    let placement = agent_doc_sync::start_relocation_placement(
        agent_doc_sync_io::sync::pane_in_stash_window(tmux, pane_id),
    );
    eprintln!(
        "[start] pane {} is in session '{}', expected '{}' — auto-relocating to project session ({})",
        pane_id,
        actual_session,
        expected_session,
        placement.label()
    );
    if placement == agent_doc_sync::StartRelocationPlacement::ExpectedSessionStash {
        return match tmux.stash_pane(pane_id, expected_session) {
            Ok(()) => {
                eprintln!(
                    "[start] relocated stashed pane {} → session '{}' stash",
                    pane_id, expected_session
                );
                StartRelocationOutcome::Relocated {
                    from_session: actual_session,
                    placement,
                }
            }
            Err(e) => {
                eprintln!(
                    "[start] WARNING: stash relocation failed ({}); pane {} will register in session '{}'",
                    e, pane_id, actual_session
                );
                StartRelocationOutcome::Failed {
                    from_session: actual_session,
                    placement,
                    error: format!("{e:#}"),
                }
            }
        };
    }
    if let Some(anchor) = tmux.active_pane(expected_session) {
        match tmux_router::PaneMoveOp::new(tmux, pane_id, &anchor)
            .allow_cross_session("auto-relocate to project session on start")
            .join("-dh")
        {
            Ok(()) => {
                eprintln!(
                    "[start] relocated pane {} → session '{}'",
                    pane_id, expected_session
                );
                StartRelocationOutcome::Relocated {
                    from_session: actual_session,
                    placement,
                }
            }
            Err(e) => {
                eprintln!(
                    "[start] WARNING: relocation failed ({}); pane {} will register in session '{}'",
                    e, pane_id, actual_session
                );
                StartRelocationOutcome::Failed {
                    from_session: actual_session,
                    placement,
                    error: format!("{e:#}"),
                }
            }
        }
    } else {
        eprintln!(
            "[start] WARNING: no active pane found in session '{}'; \
             pane {} will register in session '{}'",
            expected_session, pane_id, actual_session
        );
        StartRelocationOutcome::Failed {
            from_session: actual_session,
            placement,
            error: "no_active_pane_in_expected_session".to_string(),
        }
    }
}

pub fn rebind_project_tmux_session_if_expected_dead(
    tmux: &tmux_router::Tmux,
    project_root: &Path,
    pane_id: &str,
    expected_session: &str,
) {
    let actual_session = match tmux.pane_session(pane_id) {
        Ok(session) => session,
        Err(_) => return,
    };
    if actual_session == expected_session || tmux.session_alive(expected_session) {
        return;
    }
    match agent_doc_project_config_io::update_project_tmux_session_for_root(
        project_root,
        &actual_session,
    ) {
        Ok(()) => eprintln!(
            "[start] configured project session '{}' is dead — rebound tmux_session to '{}'",
            expected_session, actual_session
        ),
        Err(e) => eprintln!(
            "[start] WARNING: configured project session '{}' is dead but failed to persist tmux_session '{}': {}",
            expected_session, actual_session, e
        ),
    }
}

fn should_read_active_actor_harness(document_agent: Option<&str>) -> bool {
    document_agent.is_none_or(|value| value.trim().is_empty())
}

fn capture_actor_harness_before_session_cleanup<Load, Cleanup>(
    document_agent: Option<&str>,
    load: Load,
    cleanup: Cleanup,
) -> Option<String>
where
    Load: FnOnce() -> Option<String>,
    Cleanup: FnOnce(),
{
    let harness = should_read_active_actor_harness(document_agent)
        .then(load)
        .flatten();
    cleanup();
    harness
}

struct StartControllerSessionInput<'a> {
    file: &'a Path,
    canonical: &'a Path,
    project_root: &'a Path,
    session_id: &'a str,
    pane_id: &'a str,
    pane_window: &'a str,
    start_generation: u64,
    harness: &'a str,
    session_log: &'a mut Option<SessionLog>,
}

struct StartSupervisorRegistryPublication<'a> {
    file: &'a Path,
    canonical: &'a Path,
    project_root: &'a Path,
    session_id: &'a str,
    pane_id: &'a str,
    pane_window: &'a str,
    supervisor_instance_id: &'a str,
    session_log: &'a mut Option<SessionLog>,
    route_owned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartSupervisorRegistryTarget {
    pub file: PathBuf,
    pub canonical: PathBuf,
    pub project_root: PathBuf,
    pub session_id: String,
    pub pane_id: String,
    pub pane_window: String,
    pub cwd: String,
    pub supervisor_instance_id: String,
}

pub fn retry_start_supervisor_registry(target: &StartSupervisorRegistryTarget) -> Result<()> {
    sessions::register_start_supervisor_in(
        &target.project_root,
        &target.session_id,
        &target.pane_id,
        &target.canonical.to_string_lossy(),
        std::process::id(),
        &target.pane_window,
        &target.cwd,
        &target.supervisor_instance_id,
    )
}

fn publish_start_supervisor_registry(
    input: StartSupervisorRegistryPublication<'_>,
) -> Option<StartSupervisorRegistryTarget> {
    publish_start_supervisor_registry_with(input, retry_start_supervisor_registry)
}

fn publish_start_supervisor_registry_with(
    input: StartSupervisorRegistryPublication<'_>,
    publish: impl FnOnce(&StartSupervisorRegistryTarget) -> Result<()>,
) -> Option<StartSupervisorRegistryTarget> {
    let StartSupervisorRegistryPublication {
        file,
        canonical,
        project_root,
        session_id,
        pane_id,
        pane_window,
        supervisor_instance_id,
        session_log,
        route_owned,
    } = input;
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| project_root.to_path_buf())
        .to_string_lossy()
        .to_string();
    let target = StartSupervisorRegistryTarget {
        file: file.to_path_buf(),
        canonical: canonical.to_path_buf(),
        project_root: project_root.to_path_buf(),
        session_id: session_id.to_string(),
        pane_id: pane_id.to_string(),
        pane_window: pane_window.to_string(),
        cwd,
        supervisor_instance_id: supervisor_instance_id.to_string(),
    };
    match publish(&target) {
        Ok(()) => {
            log_event(
                session_log,
                &format!(
                    "start_registry_publish file={} pane={} session={} project_root={}",
                    canonical.display(),
                    pane_id,
                    session_id,
                    project_root.display()
                ),
            );
            None
        }
        Err(err) => {
            let message = format!(
                "start_registry_publish_failed file={} pane={} session={} project_root={} err={err:#}",
                canonical.display(),
                pane_id,
                session_id,
                project_root.display()
            );
            agent_doc_ops_log_io::log_op(file, &message);
            log_event(session_log, &message);
            start_console_status(
                session_log,
                route_owned,
                format!("[start] warning: durable registry refresh failed: {err}"),
            );
            Some(target)
        }
    }
}

fn start_controller_session(
    input: StartControllerSessionInput<'_>,
) -> Result<agent_doc_controller::actor::ActorRecord> {
    let StartControllerSessionInput {
        file,
        canonical,
        project_root,
        session_id,
        pane_id,
        pane_window,
        start_generation,
        harness,
        session_log,
    } = input;
    agent_doc_controller_io::project_controller::ensure_controller_running(
        project_root,
        LaunchMode::Lazy,
    )?;
    let mut start_request = agent_doc_controller_io::project_controller::StartSessionRequest {
        file: canonical.to_path_buf(),
        session_id: session_id.to_string(),
        pane_id: pane_id.to_string(),
        window_id: pane_window.to_string(),
        generation: start_generation,
        harness: Some(harness.to_string()),
    };
    let mut attempts_used = 0usize;
    let mut generation_race_attempts_used = 0u32;
    const MAX_START_SESSION_RECYCLE_RETRIES: usize = 2;
    const MAX_START_SESSION_GENERATION_RACE_RETRIES: u32 = 2;
    let document_id = canonical.to_string_lossy().to_string();
    loop {
        // `#implementlazilyowned`: each start_session request is one Lazily
        // actor-generation epoch. A lost generation fence is `Superseded`; a
        // newer generation that still names this exact logical owner is
        // re-decided as the next epoch at the following generation, while any
        // other supersession is final and returns the controller's error.
        let last_error = std::cell::RefCell::new(None::<anyhow::Error>);
        let drive = agent_doc_sqlite::ledger_cas::drive_actor_generation_decisions(
            &document_id,
            1 + MAX_START_SESSION_GENERATION_RACE_RETRIES
                .saturating_sub(generation_race_attempts_used),
            &mut |decision| {
                if decision > 1 {
                    let err = last_error
                        .borrow_mut()
                        .take()
                        .expect("a re-decision follows a recorded supersession");
                    let current_actor =
                        agent_doc_controller_io::project_controller::authoritative_actor_binding(
                            project_root,
                            canonical,
                        )
                        .ok()
                        .flatten();
                    let Some(retry_generation) = start_session_generation_race_retry_generation(
                        &err,
                        current_actor.as_ref(),
                        &start_request,
                    ) else {
                        return Ok(ActorGenerationDecision::Settled(err));
                    };
                    generation_race_attempts_used += 1;
                    let observed_generation = current_actor
                        .as_ref()
                        .map(|record| record.generation)
                        .unwrap_or_default();
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "start_session_generation_race_retry file={} pane={} session={} observed_generation={} retry_generation={} attempt={} err={}",
                            file.display(),
                            pane_id,
                            session_id_short(session_id),
                            observed_generation,
                            retry_generation,
                            generation_race_attempts_used,
                            err
                        ),
                    );
                    log_event(
                        session_log,
                        &format!(
                            "start_session_generation_race_retry observed_generation={observed_generation} retry_generation={retry_generation} attempt={generation_race_attempts_used}"
                        ),
                    );
                    start_request.generation = retry_generation;
                }
                // The controller's start_session fences on the generation it
                // supersedes only; it names no revision.
                Ok(ActorGenerationDecision::Write {
                    authority: agent_doc_sqlite::ledger_cas::ActorGenerationAuthority {
                        generation: start_request.generation.saturating_sub(1),
                        revision: agent_doc_controller::actor::ActorRevision::ABSENT,
                    },
                    write: start_request.clone(),
                })
            },
            &mut |_, request| {
                agent_doc_controller_io::project_controller::start_session(
                    project_root,
                    request.clone(),
                )
            },
            &mut |_, _, _, err| {
                *last_error.borrow_mut() = Some(anyhow::anyhow!("{err:#}"));
            },
        );
        let err = match drive {
            Ok(ActorGenerationDrive::Applied { receipt, .. }) => break Ok(receipt),
            Ok(ActorGenerationDrive::Settled(err))
            | Ok(ActorGenerationDrive::Exhausted { error: err, .. })
            | Err(err) => err,
        };
        let recycle_status =
            agent_doc_controller_io::project_controller::supervisor_recycle_status_for_file(file)
                .unwrap_or_default();
        let recycle_pending = matches!(
            recycle_status.phase,
            agent_doc_state_backbone::SupervisorRecyclePhase::InFlight
        );
        if !start_session_retryable_during_recycle(
            recycle_pending,
            attempts_used,
            MAX_START_SESSION_RECYCLE_RETRIES,
        ) {
            break Err(err);
        }
        attempts_used += 1;
        let reason = recycle_status
            .reason
            .unwrap_or_else(|| "unknown".to_string());
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_session_recycle_retry file={} pane={} attempt={} reason={} err={}",
                file.display(),
                pane_id,
                attempts_used,
                reason,
                err
            ),
        );
        log_event(
            session_log,
            &format!("start_session_recycle_retry attempt={attempts_used} reason={reason}"),
        );
        let settled = agent_doc_controller_io::project_controller::
            wait_for_supervisor_recycle_settle_for_file(file)
                .map(|projection| {
                    matches!(
                        projection.phase,
                        agent_doc_state_backbone::SupervisorRecyclePhase::Settled
                    )
                })
                .unwrap_or(false);
        if !settled {
            break Err(err);
        }
        agent_doc_controller_io::project_controller::ensure_controller_running(
            project_root,
            LaunchMode::Lazy,
        )?;
    }
}

/// A route-owned launch may publish a provisional actor and then refresh the
/// dispatch registry before the child reaches `start_session`. Recover only
/// when the newer authoritative generation still names the exact logical
/// owner the child was launched for; a different session, pane, or window is a
/// genuine supersession and must retain the compare-and-swap failure.
fn start_session_generation_race_retry_generation(
    error: &anyhow::Error,
    current: Option<&agent_doc_controller::actor::ActorRecord>,
    request: &agent_doc_controller_io::project_controller::StartSessionRequest,
) -> Option<u64> {
    if !agent_doc_sqlite::ledger_cas::actor_generation_superseded(error) {
        return None;
    }
    let current = current?;
    if current.session_id != request.session_id
        || current.pane_id != request.pane_id
        || current.window_id != request.window_id
        || current.generation < request.generation
        || matches!(
            current.state,
            agent_doc_controller::actor::ActorState::Closed
        )
    {
        return None;
    }
    current.generation.checked_add(1)
}

fn fire_session_start_hooks(
    file: &Path,
    session_id: &str,
    fm: &frontmatter::Frontmatter,
    global_config: &agent_doc_config::Config,
    harness: &agent_doc_harness::HarnessConfig,
) {
    let harness_name = agent_doc_model_tier::harness_key_for_agent_name(&harness.binary);
    let resolved_model = fm.resolve_harness_model(&harness_name).map(|s| {
        agent_doc_model_tier::canonical_model_name(s, &harness_name, &global_config.model)
    });
    agent_doc_hooks_io::fire_doc_hooks(
        &fm.hooks,
        "session_start",
        file,
        session_id,
        &fm.agent,
        &resolved_model,
    );
}

#[cfg(test)]
mod identity_race_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// `#startcwdfallback`: a rootless document's start store is its canonical
    /// parent and a project document's is its `.agent-doc` project, whatever
    /// the process cwd is (this test's cwd is the crate checkout).
    #[test]
    fn start_project_root_is_the_document_store_never_the_cwd() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let notes = base.join("notes/deep");
        let project = base.join("project");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(project.join("tasks")).unwrap();
        let rootless = notes.join("rootless.md");
        let tracked = project.join("tasks/doc.md");
        std::fs::write(&rootless, "# rootless\n").unwrap();
        std::fs::write(&tracked, "# tracked\n").unwrap();
        assert_ne!(std::env::current_dir().unwrap(), notes);

        assert_eq!(start_project_root(&rootless).unwrap(), notes);
        assert_eq!(start_project_root(&tracked).unwrap(), project);
    }

    fn generation_race_actor(
        session_id: &str,
        pane_id: &str,
        window_id: &str,
        generation: u64,
    ) -> agent_doc_controller::actor::ActorRecord {
        agent_doc_controller::actor::ActorRecord {
            document_id: "document".to_string(),
            session_id: session_id.to_string(),
            generation,
            pane_id: pane_id.to_string(),
            window_id: window_id.to_string(),
            harness: "codex".to_string(),
            state: agent_doc_controller::actor::ActorState::Ready,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "route".to_string(),
                reason: "dispatch_bind".to_string(),
                timestamp: 1,
                prior_generation: generation.saturating_sub(1),
                new_generation: generation,
            },
        }
    }

    fn generation_race_request(
        session_id: &str,
        pane_id: &str,
        window_id: &str,
        generation: u64,
    ) -> agent_doc_controller_io::project_controller::StartSessionRequest {
        agent_doc_controller_io::project_controller::StartSessionRequest {
            file: PathBuf::from("tasks/session.md"),
            session_id: session_id.to_string(),
            pane_id: pane_id.to_string(),
            window_id: window_id.to_string(),
            generation,
            harness: Some("codex".to_string()),
        }
    }

    #[test]
    fn route_owned_start_retries_generation_cas_for_the_same_logical_owner() {
        let request = generation_race_request("session", "%20", "@0", 3);
        let current = generation_race_actor("session", "%20", "@0", 3);
        let error = anyhow::anyhow!(
            "controller actor generation compare-and-swap failed: expected 2, found 3"
        );

        assert_eq!(
            start_session_generation_race_retry_generation(&error, Some(&current), &request),
            Some(4)
        );
    }

    #[test]
    fn route_owned_start_never_retries_generation_cas_for_a_different_owner() {
        let request = generation_race_request("session", "%20", "@0", 3);
        let error = anyhow::anyhow!(
            "controller actor generation compare-and-swap failed: expected 2, found 3"
        );

        for current in [
            generation_race_actor("replacement", "%20", "@0", 3),
            generation_race_actor("session", "%21", "@0", 3),
            generation_race_actor("session", "%20", "@1", 3),
        ] {
            assert_eq!(
                start_session_generation_race_retry_generation(&error, Some(&current), &request),
                None
            );
        }
        assert_eq!(
            start_session_generation_race_retry_generation(
                &anyhow::anyhow!("controller unavailable"),
                Some(&generation_race_actor("session", "%20", "@0", 3)),
                &request
            ),
            None
        );
    }

    #[test]
    fn queue_control_fences_new_route_owned_lifecycles_but_not_supervisor_reentry() {
        assert!(should_enforce_route_owned_queue_control(
            true,
            StartRuntimeAdmission::NewSession,
            RouteOwnedStartPurpose::Dispatch,
            "paused",
        ));
        assert!(!should_enforce_route_owned_queue_control(
            true,
            StartRuntimeAdmission::SupervisorReexecPreservingChild,
            RouteOwnedStartPurpose::Dispatch,
            "paused",
        ));
        assert!(!should_enforce_route_owned_queue_control(
            true,
            StartRuntimeAdmission::NewSession,
            RouteOwnedStartPurpose::LayoutProvision,
            "paused",
        ));
        assert!(!should_enforce_route_owned_queue_control(
            false,
            StartRuntimeAdmission::NewSession,
            RouteOwnedStartPurpose::Dispatch,
            "paused",
        ));
        assert!(!should_enforce_route_owned_queue_control(
            true,
            StartRuntimeAdmission::NewSession,
            RouteOwnedStartPurpose::Dispatch,
            "draining",
        ));
    }

    #[test]
    fn new_session_without_document_agent_still_reads_actor_harness_authority() {
        assert!(should_read_active_actor_harness(None));
        assert!(should_read_active_actor_harness(Some("  ")));
        assert!(!should_read_active_actor_harness(Some("codex")));
    }

    #[test]
    fn new_session_captures_actor_harness_before_lifecycle_cleanup() {
        let events = std::cell::RefCell::new(Vec::new());
        let harness = capture_actor_harness_before_session_cleanup(
            None,
            || {
                events.borrow_mut().push("load");
                Some("codex".to_string())
            },
            || events.borrow_mut().push("cleanup"),
        );

        assert_eq!(harness.as_deref(), Some("codex"));
        assert_eq!(*events.borrow(), ["load", "cleanup"]);
    }

    #[test]
    fn attached_terminal_policy_skips_document_authority_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-editor-replica.md");

        assert_eq!(
            frontmatter_terminal_host_for_file(&missing, TerminalSessionState::Attached).unwrap(),
            None
        );
        assert!(
            frontmatter_terminal_host_for_file(&missing, TerminalSessionState::Detached).is_err(),
            "a detached or missing session still needs document frontmatter authority"
        );
    }

    #[test]
    fn session_id_short_never_panics_on_short_or_multibyte_sessions() {
        // Full UUID: normal 8-char prefix.
        assert_eq!(
            session_id_short("bec81dd7-71a1-488e-b716-8a0622713142"),
            "bec81dd7"
        );
        // Shorter than 8 bytes (legacy/hand-edited) — must not panic.
        assert_eq!(session_id_short("abc"), "abc");
        assert_eq!(session_id_short(""), "");
        // Multibyte char straddling byte 8 — `str::get(..8)` returns None, so we
        // fall back to the whole id instead of panicking on a char boundary.
        let multibyte = "sessioné-xyz"; // 'é' is 2 bytes, spanning bytes 7..9
        assert_eq!(session_id_short(multibyte), multibyte);
    }

    #[test]
    fn copied_document_session_identity_is_rekeyed_before_start_routing() {
        let dir = tempfile::tempdir().unwrap();
        let owner_file = dir.path().join("original.md");
        let copy_file = dir.path().join("copy.md");
        let copied_session = "38ba225e-ceae-4baa-aa17-8a7edec36148";
        let mut registry = tmux_router::Registry::new();
        let owner_key = tmux_router::registry::canonical_registry_key_in(
            dir.path(),
            &owner_file.display().to_string(),
        );
        registry.insert(
            owner_key,
            tmux_router::RegistryEntry {
                pane: "%88".to_string(),
                pid: 88,
                cwd: dir.path().display().to_string(),
                started: "2026-08-02T01:29:54Z".to_string(),
                session_id: copied_session.to_string(),
                file: owner_file.display().to_string(),
                window: "@27".to_string(),
                supervisor_instance_id: "supervisor-88".to_string(),
            },
        );
        agent_doc_session_registry_io::save_in(dir.path(), &registry).unwrap();
        let content =
            format!("---\nagent_doc_session: {copied_session}\nagent: codex\n---\n\n# Copy\n");

        let resolved = resolve_start_session_identity_with_publisher(
            dir.path(),
            &copy_file,
            content,
            copied_session.to_string(),
            agent_doc_controller_io::project_controller::append_state_event_for_test,
        )
        .unwrap();

        assert_ne!(resolved.session_id, copied_session);
        assert_eq!(
            frontmatter::session_id_from_content(&resolved.content).as_deref(),
            Some(resolved.session_id.as_str())
        );
        let rekey = resolved.rekey.unwrap();
        assert_eq!(rekey.previous_session_id, copied_session);
        assert_eq!(rekey.owner.file, owner_file.display().to_string());
        assert!(rekey.owner.started.starts_with("state-event:"));

        agent_doc_session_registry_io::save_in(dir.path(), &tmux_router::Registry::new()).unwrap();
        let owner_content =
            format!("---\nagent_doc_session: {copied_session}\nagent: codex\n---\n\n# Original\n");
        let owner_after_registry_recycle = resolve_start_session_identity_with_publisher(
            dir.path(),
            &owner_file,
            owner_content,
            copied_session.to_string(),
            agent_doc_controller_io::project_controller::append_state_event_for_test,
        )
        .unwrap();
        assert_eq!(owner_after_registry_recycle.session_id, copied_session);
        assert!(owner_after_registry_recycle.rekey.is_none());
    }

    #[test]
    fn half_rekeyed_renamed_document_keeps_its_session_for_start_and_registration() {
        let dir = tempfile::tempdir().unwrap();
        let old_file = dir.path().join("old-location.md");
        let moved_file = dir.path().join("nested/moved.md");
        std::fs::create_dir_all(moved_file.parent().unwrap()).unwrap();
        let session_id = "c51d5cb2-2db0-488b-9a39-2d41477eec37";
        let content =
            format!("---\nagent_doc_session: {session_id}\nagent: codex\n---\n\n# Moved\n");
        std::fs::write(&moved_file, &content).unwrap();
        assert!(!old_file.exists());

        let document_hash = agent_doc_hash::document_id_for_path(&moved_file);
        let legacy_observation = agent_doc_state_backbone::StateEvent::new(
            "legacy-half-rekeyed-session-identity",
            agent_doc_state_backbone::StateFact::DocumentSessionIdentityObserved {
                document_hash,
                canonical_path: old_file.display().to_string(),
                session_id: session_id.to_string(),
            },
        );
        agent_doc_controller_io::project_controller::append_state_event_for_test(
            dir.path(),
            &legacy_observation,
        )
        .unwrap();

        let resolved = resolve_start_session_identity_with_publisher(
            dir.path(),
            &moved_file,
            content,
            session_id.to_string(),
            agent_doc_controller_io::project_controller::append_state_event_for_test,
        )
        .unwrap();
        assert_eq!(resolved.session_id, session_id);
        assert!(resolved.rekey.is_none());

        agent_doc_session_registry_io::registration::register_start_supervisor_in(
            dir.path(),
            session_id,
            "%174",
            &moved_file.display().to_string(),
            174,
            "@174",
            &dir.path().display().to_string(),
            "supervisor-174",
        )
        .unwrap();
        let registered =
            agent_doc_session_registry_io::lookup_file_entry_in(dir.path(), &moved_file)
                .unwrap()
                .expect("the moved document should retain its registration");
        assert_eq!(registered.session_id, session_id);
    }

    #[test]
    fn start_console_status_suppresses_route_owned_stderr_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut cloned = Some(SessionLog::open(&path).unwrap());
        start_console_status(&mut cloned, true, "[start] harness resolved: binary=codex");
        drop(cloned);

        let content = std::fs::read_to_string(path).unwrap();
        assert!(
            content.contains("start_console_status route_owned=true printed=false"),
            "{content}"
        );
        assert!(content.contains("[start] harness resolved: binary=codex"));
    }

    #[test]
    fn start_admission_fallback_is_limited_to_editor_model_unavailable() {
        assert_eq!(
            start_admission_fallback_for_current_text(
                &agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica
            ),
            Some(StartAdmissionReadAuthority::DiskMetadataBootstrapEditorModelUnavailable)
        );
        assert_eq!(
            start_admission_fallback_for_current_text(
                &agent_doc_crdt_relay_io::CurrentText::EditorSyncPending
            ),
            Some(StartAdmissionReadAuthority::DiskMetadataBootstrapEditorModelUnavailable)
        );
        assert_eq!(
            start_admission_fallback_for_current_text(
                &agent_doc_crdt_relay_io::CurrentText::Detached
            ),
            None
        );
        assert_eq!(
            start_admission_fallback_for_current_text(
                &agent_doc_crdt_relay_io::CurrentText::Current {
                    text: "live".to_string(),
                    live_editors: 1,
                    delivery_converged: true,
                    delivery_version: 1,
                    semantics: None,
                    quarantined_replicas: 0,
                }
            ),
            None
        );
    }

    #[test]
    fn supervisor_reentry_falls_back_when_controller_handoff_has_no_relay_witness() {
        let detached = agent_doc_crdt_relay_io::CurrentText::Detached;
        assert_eq!(
            start_admission_fallback_authority(
                StartRuntimeAdmission::SupervisorReexecPreservingChild,
                None,
            ),
            Some(StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry)
        );
        assert_eq!(
            start_admission_fallback_authority(
                StartRuntimeAdmission::SupervisorReexecPreservingChild,
                Some(&detached),
            ),
            Some(StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry)
        );
        assert_eq!(
            start_admission_fallback_authority(StartRuntimeAdmission::NewSession, None),
            None,
            "ordinary admission must keep failing closed without authority evidence"
        );
    }

    #[test]
    fn start_admission_bootstraps_metadata_from_disk_when_editor_model_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        let disk = "---\nsession: start-admission-test\n---\n\n# Session\n";
        let mut handle = std::fs::File::create(&file).unwrap();
        handle.write_all(disk.as_bytes()).unwrap();
        drop(handle);

        let pid = std::process::id();
        let document_hash = agent_doc_hash::document_id_for_path(&file);
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
                document_hash,
                pid: pid.into(),
                tag: format!("test-editor-{pid}"),
            }]);

        let document =
            resolve_start_admission_document(&file, StartRuntimeAdmission::NewSession).unwrap();

        assert_eq!(document.content, disk);
        assert_eq!(
            document.authority,
            StartAdmissionReadAuthority::DiskMetadataBootstrapEditorModelUnavailable
        );
        assert!(document.authority.needs_post_start_document_model_ensure());
    }

    #[test]
    fn tmux_start_uses_complete_disk_metadata_without_editor_authority() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        let disk = "---\nagent_doc_session: tmux-start-ready\n---\n\n# Session\n";
        std::fs::write(&file, disk).unwrap();

        prepare_start_document_for_tmux_bootstrap(&file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), disk);
    }

    #[test]
    fn supervisor_reentry_uses_observational_metadata_when_relay_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let disk = "---\nagent_doc_session: reentry-test\nagent: codex\n---\n\n# Session\n";
        std::fs::write(&file, disk).unwrap();

        let document = resolve_start_admission_disk_metadata_bootstrap(
            &file,
            StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry,
            None,
            "controller handoff unavailable",
        )
        .unwrap();

        assert_eq!(document.content, disk);
        assert_eq!(
            document.authority,
            StartAdmissionReadAuthority::DiskMetadataBootstrapSupervisorReentry
        );
        assert!(document.authority.needs_post_start_document_model_ensure());
    }

    fn reentry_actor(
        session_id: &str,
        pane_id: &str,
        generation: u64,
        state: agent_doc_controller::actor::ActorState,
    ) -> agent_doc_controller::actor::ActorRecord {
        agent_doc_controller::actor::ActorRecord {
            document_id: "/tmp/reentry.md".to_string(),
            session_id: session_id.to_string(),
            generation,
            pane_id: pane_id.to_string(),
            window_id: "@7".to_string(),
            harness: "claude".to_string(),
            state,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "supervisor".to_string(),
                reason: "turn_started".to_string(),
                timestamp: 1,
                prior_generation: generation,
                new_generation: generation,
            },
        }
    }

    #[test]
    fn surviving_child_reentry_preserves_actor_generation_and_state() {
        let record = reentry_actor(
            "session-a",
            "%26",
            532,
            agent_doc_controller::actor::ActorState::Busy,
        );

        assert_eq!(
            supervisor_reentry_actor_decision("%26", &record),
            SupervisorReentryActorDecision::Retain
        );
        assert_eq!(record.generation, 532);
        assert_eq!(record.state, agent_doc_controller::actor::ActorState::Busy);
    }

    #[test]
    fn surviving_child_reentry_adopts_live_actor_session_when_document_metadata_lags() {
        let record = reentry_actor(
            "live-session",
            "%26",
            532,
            agent_doc_controller::actor::ActorState::Busy,
        );

        assert_eq!(
            supervisor_reentry_actor_decision("%26", &record),
            SupervisorReentryActorDecision::Retain
        );
        assert_eq!(record.session_id, "live-session");
    }

    #[test]
    fn surviving_child_reentry_repairs_closed_or_paneless_actor() {
        let closed = reentry_actor(
            "session-a",
            "",
            532,
            agent_doc_controller::actor::ActorState::Closed,
        );
        assert_eq!(
            supervisor_reentry_actor_decision("%26", &closed),
            SupervisorReentryActorDecision::RepairClosed
        );

        let paneless = reentry_actor(
            "session-a",
            "",
            532,
            agent_doc_controller::actor::ActorState::Ready,
        );
        assert_eq!(
            supervisor_reentry_actor_decision("%26", &paneless),
            SupervisorReentryActorDecision::RepairPaneless
        );
    }

    #[test]
    fn surviving_child_reentry_rejects_another_active_pane() {
        let record = reentry_actor(
            "session-a",
            "%27",
            532,
            agent_doc_controller::actor::ActorState::Busy,
        );
        assert_eq!(
            supervisor_reentry_actor_decision("%26", &record),
            SupervisorReentryActorDecision::RejectPaneMismatch
        );
    }

    #[test]
    fn start_registry_publication_uses_project_root_after_controller_acceptance() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("tasks/professional/sampleportal.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(
            &doc,
            "---\nagent_doc_session: sample-session\nagent: codex\n---\nBody\n",
        )
        .unwrap();
        let mut session_log = None;

        let retry = publish_start_supervisor_registry(StartSupervisorRegistryPublication {
            file: &doc,
            canonical: &doc,
            project_root: dir.path(),
            session_id: "sample-session",
            pane_id: "%26",
            pane_window: "@3",
            supervisor_instance_id: "sup-sample",
            session_log: &mut session_log,
            route_owned: true,
        });
        assert!(retry.is_none());

        let registry = agent_doc_session_registry_io::load_in(dir.path()).unwrap();
        let key =
            tmux_router::registry::canonical_registry_key_in(dir.path(), &doc.to_string_lossy());
        let entry = registry
            .get(&key)
            .expect("start registry publication should write the project-root registry");
        assert_eq!(entry.session_id, "sample-session");
        assert_eq!(entry.pane, "%26");
        assert_eq!(entry.window, "@3");
        assert_eq!(entry.supervisor_instance_id, "sup-sample");
    }

    #[test]
    fn failed_start_registry_publication_returns_exact_retry_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("tasks/professional/sampleportal.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "---\nagent_doc_session: sample-session\n---\nBody\n").unwrap();
        let mut session_log = None;

        let retry = publish_start_supervisor_registry_with(
            StartSupervisorRegistryPublication {
                file: &doc,
                canonical: &doc,
                project_root: dir.path(),
                session_id: "sample-session",
                pane_id: "%26",
                pane_window: "@3",
                supervisor_instance_id: "sup-sample",
                session_log: &mut session_log,
                route_owned: true,
            },
            |_| Err(anyhow::anyhow!("database is locked")),
        )
        .expect("a failed durable publication must remain retryable");

        assert_eq!(retry.file, doc);
        assert_eq!(retry.canonical, doc);
        assert_eq!(retry.project_root, dir.path());
        assert_eq!(retry.session_id, "sample-session");
        assert_eq!(retry.pane_id, "%26");
        assert_eq!(retry.pane_window, "@3");
        assert_eq!(retry.supervisor_instance_id, "sup-sample");
    }

    #[test]
    fn tmux_session_name_precedence_is_explicit_then_project_then_default() {
        assert_eq!(
            resolve_tmux_session_name(Some("explicit"), Some("configured")).unwrap(),
            ("explicit".to_string(), "explicit")
        );
        assert_eq!(
            resolve_tmux_session_name(None, Some("configured")).unwrap(),
            ("configured".to_string(), "project_config")
        );
        assert_eq!(
            resolve_tmux_session_name(None, None).unwrap(),
            ("0".to_string(), "default")
        );
        assert!(resolve_tmux_session_name(Some("  "), None).is_err());
    }

    /// A dead tmux socket must not be replaced while sessions are still bound
    /// to it. Replacing it is what opened the IDE terminal onto a login-shell
    /// window (`window_name=zsh`) after `/tmp/tmux-1000/default` disappeared.
    #[test]
    fn ensure_refuses_a_replacement_server_while_actors_stay_bound() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: socket-down\n---\n").unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"0\"\n",
        )
        .unwrap();
        let document_id = file.to_string_lossy().to_string();
        let record = agent_doc_controller::actor::ActorRecord {
            document_id: document_id.clone(),
            session_id: "session-1".to_string(),
            generation: 1,
            pane_id: "%24".to_string(),
            window_id: "@1".to_string(),
            harness: "codex".to_string(),
            state: agent_doc_controller::actor::ActorState::Ready,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "start".to_string(),
                reason: "session_start".to_string(),
                timestamp: 10,
                prior_generation: 0,
                new_generation: 1,
            },
        };
        agent_doc_controller_io::project_controller::store_actor_record(
            dir.path(),
            Some(0),
            &record,
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-socket-down");
        let error = ensure_tmux_session_for_ide_client_with(&tmux, &file, None, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("not creating a replacement session or IDE terminal"),
            "{error}"
        );
        assert!(
            !tmux.running(),
            "refusing the replacement must not start a tmux server"
        );
        let kept = agent_doc_controller_io::project_controller::load_actor_record(
            dir.path(),
            &document_id,
        )
        .unwrap()
        .unwrap();
        assert_eq!(kept.state, agent_doc_controller::actor::ActorState::Ready);
        assert_eq!(kept.pane_id, "%24");
    }

    /// The editor opens the document before the operator starts tmux. The
    /// server is down on the first sample and up before the wait ends. Use
    /// that server; do not fail the one sample, and do not create another.
    #[test]
    fn ensure_uses_a_tmux_server_that_appears_while_actors_stay_bound() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: server-arrives\n---\n").unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"0\"\n",
        )
        .unwrap();
        let document_id = file.to_string_lossy().to_string();
        let record = agent_doc_controller::actor::ActorRecord {
            document_id: document_id.clone(),
            session_id: "session-1".to_string(),
            generation: 1,
            pane_id: "%24".to_string(),
            window_id: "@1".to_string(),
            harness: "codex".to_string(),
            state: agent_doc_controller::actor::ActorState::Ready,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "start".to_string(),
                reason: "session_start".to_string(),
                timestamp: 10,
                prior_generation: 0,
                new_generation: 1,
            },
        };
        agent_doc_controller_io::project_controller::store_actor_record(
            dir.path(),
            Some(0),
            &record,
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-server-arrives");
        let binary = tmux.binary_path().to_path_buf();
        let socket = tmux.socket_path().to_path_buf();
        let root = dir.path().to_path_buf();
        let starter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let output = std::process::Command::new(binary)
                .env_remove("TMUX")
                .arg("-S")
                .arg(&socket)
                .args(["-f", "/dev/null", "new-session", "-d", "-s", "0", "-c"])
                .arg(&root)
                .output()
                .expect("start the operator tmux server");
            assert!(
                output.status.success(),
                "operator server: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        });
        let outcome = ensure_tmux_session_with_ide_client(
            &tmux,
            &file,
            None,
            true,
            None,
            Duration::from_secs(3),
        )
        .expect("ensure waits for the arriving server");
        starter.join().expect("operator server thread");
        assert_eq!(outcome.session_name, "0");
        assert!(
            !outcome.created,
            "the arriving server's session is reused, not a replacement"
        );
        assert!(tmux.running());
        assert_eq!(tmux.pane_session(&outcome.pane_id).unwrap(), "0");
        let kept = agent_doc_controller_io::project_controller::load_actor_record(
            dir.path(),
            &document_id,
        )
        .unwrap()
        .unwrap();
        assert_eq!(kept.pane_id, "%24");
    }

    /// `#ideriderindependentnav` P3: an IDE terminal ensure on behalf of an
    /// installation-scoped client attaches to that installation's own lane
    /// session in `per_installation` mode; an unscoped client and `shared`
    /// mode keep the shared session. Isolated tmux server only.
    #[test]
    fn ide_terminal_ensure_attaches_each_installation_to_its_navigation_lane() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: tmux-lane-ensure\n---\n").unwrap();
        let config = dir.path().join(".agent-doc/config.toml");
        std::fs::write(
            &config,
            "tmux_session = \"proj\"\neditor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-ensure-lane");
        let idea = "jetbrains@IU.0a1b2c3d-pid:41";

        let shared = ensure_tmux_session_for_ide_client_with(&tmux, &file, None, None).unwrap();
        assert_eq!(shared.session_name, "proj");
        assert!(shared.attach_command.ends_with("attach-session -t proj"));

        let lane = ensure_tmux_session_for_ide_client_with(&tmux, &file, None, Some(idea)).unwrap();
        assert_eq!(lane.session_name, "proj-IU-0a1b2c3d");
        assert_eq!(lane.resolution, "navigation_lane");
        assert!(
            lane.created,
            "the lane session is provisioned on first attach"
        );
        assert!(
            lane.attach_command
                .ends_with("attach-session -t proj-IU-0a1b2c3d"),
            "{}",
            lane.attach_command
        );
        assert_eq!(
            tmux.pane_session(&lane.pane_id).unwrap(),
            "proj-IU-0a1b2c3d"
        );
        let mut windows = tmux.list_window_names("proj-IU-0a1b2c3d");
        windows.sort();
        assert_eq!(windows, vec!["agent-doc", "stash"]);

        let again =
            ensure_tmux_session_for_ide_client_with(&tmux, &file, None, Some(idea)).unwrap();
        assert!(!again.created);
        assert_eq!(again.session_name, lane.session_name);

        let vscode =
            ensure_tmux_session_for_ide_client_with(&tmux, &file, None, Some("vscode-pid:7"))
                .unwrap();
        assert_eq!(vscode.session_name, "proj");

        std::fs::write(&config, "tmux_session = \"proj\"\n").unwrap();
        let shared_mode =
            ensure_tmux_session_for_ide_client_with(&tmux, &file, None, Some(idea)).unwrap();
        assert_eq!(
            shared_mode,
            ensure_tmux_session_with_ide(&tmux, &file, None, true).unwrap(),
            "shared mode is the pre-lane ensure byte for byte"
        );
    }

    /// An outside-tmux start provisions its pane in a session whose shell
    /// reads the terminal before its first command line (zsh with no
    /// `~/.zshrc`), and the re-exec'd start still runs whole, in the pane's
    /// directory, with no byte left for the shell to swallow.
    /// Isolated tmux server with a clean `HOME` only.
    #[cfg(unix)]
    #[test]
    fn start_bootstrap_runs_the_start_whole_under_a_terminal_reading_shell() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let home = dir.path().join("home");
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let file = root.join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: tmux-shell-ready\n---\n").unwrap();
        std::fs::write(
            root.join(".agent-doc/config.toml"),
            "tmux_session = \"proj\"\n",
        )
        .unwrap();
        let shell = agent_doc_tmux_io::write_terminal_reading_test_shell(dir.path());
        let tmux = agent_doc_tmux_io::isolated_test_tmux_with_default_shell(
            "agent-doc-start-shell-ready",
            &shell,
            &home,
        );
        let target = match start_bootstrap_target(&tmux, &file, false, None).unwrap() {
            StartBootstrap::Start(target) => target,
            StartBootstrap::Reuse(outcome) => panic!("unexpected reuse of {outcome:?}"),
        };
        let launched = dir.path().join("launched");
        // An absolute program path first, like the real re-exec command.
        let command = format!("/bin/sh -c 'pwd > {}'", launched.display());

        dispatch_start_into_pane(&tmux, &target.pane_id, &command).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let recorded = loop {
            if let Some(text) = std::fs::read_to_string(&launched)
                .ok()
                .filter(|text| !text.is_empty())
            {
                break text;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the dispatched start never ran in pane {}",
                target.pane_id
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            std::fs::canonicalize(recorded.trim()).unwrap(),
            std::fs::canonicalize(&root).unwrap(),
            "the start runs in the provisioned pane's directory"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("consumed")).unwrap_or_default(),
            "",
            "nothing was typed for the pane's shell to swallow"
        );
    }

    /// GH #410 `#autonamedtarget`: a start into a live session stages its pane
    /// in a detached, explicitly named `stash` window. It used to open an
    /// unnamed, selected window: tmux named it after the `agent-doc start`
    /// running in it (one more `N:agent-doc` per start), and the attached
    /// client left the `agent-doc` window for it. Isolated tmux server only.
    #[test]
    fn start_bootstrap_stages_a_new_start_pane_in_a_detached_stash_window() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: tmux-stash-stage\n---\n").unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"proj\"\n",
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-start-stash-stage");
        assert!(
            ensure_tmux_session_with(&tmux, &file, None)
                .unwrap()
                .created
        );
        tmux.raw_cmd(&["rename-window", "-t", "proj:0", "agent-doc"])
            .unwrap();
        let current_window = || {
            tmux.raw_cmd(&["display-message", "-p", "-t", "proj:", "#{window_id}"])
                .unwrap()
        };
        let visible = current_window();

        let target = match start_bootstrap_target(&tmux, &file, false, None).unwrap() {
            StartBootstrap::Start(target) => target,
            StartBootstrap::Reuse(outcome) => panic!("unexpected reuse of {outcome:?}"),
        };

        assert!(!target.outcome.created);
        let staged = tmux.pane_window(&target.pane_id).unwrap();
        assert_ne!(staged, visible, "the start pane gets its own window");
        let window_option = |format: &str| {
            tmux.raw_cmd(&["display-message", "-p", "-t", &staged, format])
                .unwrap()
        };
        assert_eq!(window_option("#{window_name}"), "stash");
        assert_eq!(
            window_option("#{automatic-rename}"),
            "0",
            "tmux can never rename the window after its agent-doc process"
        );
        assert_eq!(
            current_window(),
            visible,
            "the session keeps showing the agent-doc window"
        );
        let mut names = tmux.list_window_names("proj");
        names.sort();
        assert_eq!(names, vec!["agent-doc", "stash"]);

        // Attaching shows `agent-doc`, so the dispatch line names the staging
        // and a reveal command that really shows the staged pane.
        let reveal = format!(
            "{} select-window -t {}",
            tmux_cli_prefix(&tmux),
            target.pane_id
        );
        assert_eq!(
            target.stash_reveal_command.as_deref(),
            Some(reveal.as_str())
        );
        let notice = start_dispatch_notice(&target);
        assert!(
            notice.contains("dispatched into tmux session 'proj'"),
            "{notice}"
        );
        assert!(
            notice.contains("staged in the session's detached `stash` window"),
            "{notice}"
        );
        assert!(notice.contains(&target.outcome.attach_command), "{notice}");
        assert!(
            notice.ends_with(&format!("show the staged pane with: {reveal}")),
            "{notice}"
        );
        tmux.raw_cmd(&["select-window", "-t", &target.pane_id])
            .unwrap();
        assert_eq!(
            current_window(),
            staged,
            "the reveal command shows the pane"
        );
    }

    /// A start into a session it just created takes over that session's own
    /// pane, which attaching shows, so the dispatch line stays the plain one.
    #[test]
    fn start_bootstrap_into_a_new_session_prints_no_stash_reveal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: tmux-new-session\n---\n").unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"fresh\"\n",
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-start-new-session");

        let target = match start_bootstrap_target(&tmux, &file, false, None).unwrap() {
            StartBootstrap::Start(target) => target,
            StartBootstrap::Reuse(outcome) => panic!("unexpected reuse of {outcome:?}"),
        };

        assert!(target.outcome.created);
        assert_eq!(target.stash_reveal_command, None);
        assert_eq!(
            start_dispatch_notice(&target),
            format!(
                "[start] dispatched into tmux session 'fresh' pane {}; attach with: {}",
                target.pane_id, target.outcome.attach_command
            )
        );
    }

    /// `#ideriderindependentnav` P6: an outside-tmux `agent-doc start
    /// --client-id` creates its start pane in the requesting installation's own
    /// lane session in `per_installation` mode (taking over the lane's idle
    /// placeholder when the lane is new), keeps the shared session without a
    /// client, and reuses a document's live pane where it lives instead of
    /// starting a second one in the lane. Isolated tmux server only.
    #[test]
    fn start_bootstrap_starts_a_requester_pane_in_its_navigation_lane() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: tmux-lane-start\n---\n").unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"proj\"\neditor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-start-lane");
        let idea = "jetbrains@IU.0a1b2c3d-pid:41";
        let start = |client: Option<&str>| match start_bootstrap_target(&tmux, &file, false, client)
            .unwrap()
        {
            StartBootstrap::Start(target) => target,
            StartBootstrap::Reuse(outcome) => panic!("unexpected reuse of {outcome:?}"),
        };

        let shared = start(None);
        assert_eq!(shared.outcome.session_name, "proj");
        assert_eq!(tmux.pane_session(&shared.pane_id).unwrap(), "proj");

        let lane = start(Some(idea));
        assert_eq!(lane.outcome.session_name, "proj-IU-0a1b2c3d");
        assert_eq!(lane.outcome.resolution, "navigation_lane");
        assert!(
            lane.outcome.created,
            "the lane session is provisioned on first use"
        );
        assert_eq!(
            lane.pane_id, lane.outcome.pane_id,
            "a new lane's idle placeholder pane becomes the start pane"
        );
        assert_eq!(
            tmux.pane_session(&lane.pane_id).unwrap(),
            "proj-IU-0a1b2c3d"
        );
        assert_eq!(
            tmux.raw_cmd(&[
                "show-options",
                "-p",
                "-qv",
                "-t",
                &lane.pane_id,
                "@agent_doc_navigation_lane_placeholder",
            ])
            .unwrap_or_default()
            .trim(),
            "",
            "the taken-over placeholder is no longer marked idle for the lane gc"
        );
        let again = start(Some(idea));
        assert!(!again.outcome.created);
        assert_ne!(
            again.pane_id, lane.pane_id,
            "a later start gets its own pane"
        );
        assert_eq!(
            tmux.pane_session(&again.pane_id).unwrap(),
            "proj-IU-0a1b2c3d"
        );
        let vscode = start(Some("vscode-pid:7"));
        assert_eq!(vscode.outcome.session_name, "proj");

        // The document now has a live pane in the shared session: a lane
        // client's start reuses it there and never starts a second pane.
        let mut registry = tmux_router::Registry::new();
        registry.insert(
            tmux_router::registry::canonical_registry_key_in(
                dir.path(),
                &file.display().to_string(),
            ),
            tmux_router::RegistryEntry {
                pane: shared.pane_id.clone(),
                pid: 1,
                cwd: dir.path().display().to_string(),
                started: "2026-10-12T00:00:00Z".to_string(),
                session_id: "tmux-lane-start".to_string(),
                file: file.display().to_string(),
                window: String::new(),
                supervisor_instance_id: String::new(),
            },
        );
        agent_doc_session_registry_io::save_in(dir.path(), &registry).unwrap();
        let panes_before = tmux.list_session_panes("proj-IU-0a1b2c3d");
        match start_bootstrap_target(&tmux, &file, false, Some(idea)).unwrap() {
            StartBootstrap::Reuse(outcome) => {
                assert_eq!(outcome.session_name, "proj");
                assert_eq!(
                    outcome.document_pane.as_deref(),
                    Some(shared.pane_id.as_str())
                );
            }
            StartBootstrap::Start(target) => panic!("started a second pane: {target:?}"),
        }
        assert_eq!(tmux.list_session_panes("proj-IU-0a1b2c3d"), panes_before);
    }

    /// What one start cost, counted (`#startupcriticalpath`): every tmux
    /// client the start spawned (by verb) and every registry lock it took.
    #[cfg(unix)]
    #[derive(Debug)]
    struct StartCost {
        tmux_verbs: Vec<String>,
        registry_locks: u64,
    }

    /// A project pinned to session `proj` with `rows` live registry rows (row
    /// 0 is `session.md` itself when `document_registered`), on an isolated
    /// server, and a tmux handle that logs every client spawn.
    #[cfg(unix)]
    struct CountedStartFixture {
        dir: tempfile::TempDir,
        file: PathBuf,
        log: PathBuf,
        counted: tmux_router::Tmux,
        _isolated: agent_doc_tmux_io::IsolatedTestTmux,
    }

    #[cfg(unix)]
    impl CountedStartFixture {
        fn new(rows: usize, document_registered: bool, record_identity: bool) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            std::fs::write(
                dir.path().join(".agent-doc/config.toml"),
                "tmux_session = \"proj\"\n",
            )
            .unwrap();
            let file = dir.path().join("session.md");
            std::fs::write(&file, "---\nagent_doc_session: tmux-start-cost\n---\n").unwrap();
            let isolated = agent_doc_tmux_io::isolated_test_tmux("agent-doc-start-cost");
            let log = dir.path().join("tmux-calls.log");
            let wrapper = dir.path().join("tmux-wrapper");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                    log.display(),
                    isolated.binary_path().display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let counted = tmux_router::Tmux::default_server_with_binary(&wrapper)
                .with_server_socket(isolated.server_socket.clone());

            // Provision the session (this also records the server identity).
            ensure_tmux_session_with(&isolated, &file, None).unwrap();
            let mut registry = tmux_router::Registry::new();
            for row in 0..rows {
                let pane = isolated.new_window("proj", dir.path()).unwrap();
                let row_file = if row == 0 && document_registered {
                    file.clone()
                } else {
                    let other = dir.path().join(format!("other-{row}.md"));
                    std::fs::write(&other, "---\nagent_doc_session: other\n---\n").unwrap();
                    other
                };
                registry.insert(
                    format!("key-{row}"),
                    tmux_router::RegistryEntry {
                        pane,
                        pid: 1,
                        cwd: dir.path().display().to_string(),
                        started: "2026-11-05T00:00:00Z".to_string(),
                        session_id: format!("session-{row}"),
                        file: row_file.display().to_string(),
                        window: String::new(),
                        supervisor_instance_id: String::new(),
                    },
                );
            }
            agent_doc_session_registry_io::save_in(dir.path(), &registry).unwrap();
            if !record_identity {
                // A store that never saw this server: the first start records it.
                let conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
                conn.execute(
                    "DELETE FROM project_runtime_state WHERE state_key = 'tmux_server_identity_v1'",
                    [],
                )
                .unwrap();
            }
            Self {
                dir,
                file,
                log,
                counted,
                _isolated: isolated,
            }
        }

        fn start(&self) -> (StartBootstrap, StartCost) {
            std::fs::write(&self.log, "").unwrap();
            let locks_before =
                agent_doc_session_registry_io::registry_lock::registry_lock_acquisitions_on_this_thread();
            let bootstrap = start_bootstrap_target(&self.counted, &self.file, false, None).unwrap();
            let registry_locks =
                agent_doc_session_registry_io::registry_lock::registry_lock_acquisitions_on_this_thread()
                    - locks_before;
            let tmux_verbs = std::fs::read_to_string(&self.log)
                .unwrap()
                .lines()
                .map(|line| {
                    // `-L <socket> [-f /dev/null] <verb> ...`
                    let mut words = line.split_whitespace().peekable();
                    while let Some(word) = words.next() {
                        if matches!(word, "-L" | "-S" | "-f") {
                            words.next();
                            continue;
                        }
                        return word.to_string();
                    }
                    String::new()
                })
                .collect();
            (
                bootstrap,
                StartCost {
                    tmux_verbs,
                    registry_locks,
                },
            )
        }
    }

    /// `#starttimeoutload` / `#startupcriticalpath`: a no-op start for a
    /// document whose supervisor pane is already live is the critical path and
    /// nothing else: one `display-message` (tmux installed, server running,
    /// server identity), one `list-panes -a` (every registry row's liveness and
    /// session), one `list-clients` (attached or detached), and no registry
    /// lock, whatever the registry holds. It was 2N+6 spawns before
    /// `#starttimeoutload` and 6 after it (`tmux -V`, `has-session` and a
    /// second `list-clients`). Counts, not wall clock; isolated tmux server.
    #[cfg(unix)]
    #[test]
    fn reuse_start_is_three_tmux_spawns_and_no_registry_lock() {
        for rows in [1, 12] {
            let fixture = CountedStartFixture::new(rows, true, true);
            let (bootstrap, cost) = fixture.start();
            match bootstrap {
                StartBootstrap::Reuse(outcome) => {
                    assert_eq!(outcome.session_name, "proj");
                    assert!(outcome.document_pane.is_some());
                    assert!(!outcome.attached);
                }
                StartBootstrap::Start(target) => panic!("started a second pane: {target:?}"),
            }
            assert_eq!(
                cost.tmux_verbs,
                ["display-message", "list-panes", "list-clients"],
                "{rows} registry row(s): {cost:?}"
            );
            assert_eq!(cost.registry_locks, 0, "{rows} registry row(s): {cost:?}");
            drop(fixture.dir);
        }
    }

    /// `#startupcriticalpath`: a cold start (no live pane for the document, the
    /// project session live) adds only the window it starts in: the same
    /// listing that found no document pane named the live project session.
    /// Still no registry lock while the store already
    /// recorded this server; the first start against a server the store never
    /// saw takes exactly one, to record it.
    #[cfg(unix)]
    #[test]
    fn cold_start_tmux_spawns_and_registry_locks_are_bounded() {
        let fixture = CountedStartFixture::new(3, false, true);
        let (bootstrap, cost) = fixture.start();
        assert!(
            matches!(bootstrap, StartBootstrap::Start(_)),
            "{bootstrap:?}"
        );
        assert_eq!(
            cost.tmux_verbs,
            [
                "display-message",
                "list-panes",
                "list-clients",
                "new-window"
            ],
            "{cost:?}"
        );
        assert_eq!(cost.registry_locks, 0, "{cost:?}");

        let unrecorded = CountedStartFixture::new(3, true, false);
        let (bootstrap, cost) = unrecorded.start();
        assert!(
            matches!(bootstrap, StartBootstrap::Reuse(_)),
            "{bootstrap:?}"
        );
        assert_eq!(
            cost.tmux_verbs,
            ["display-message", "list-panes", "list-clients"],
            "{cost:?}"
        );
        assert_eq!(cost.registry_locks, 1, "records the new server: {cost:?}");
        let (_, again) = unrecorded.start();
        assert_eq!(again.registry_locks, 0, "recorded once: {again:?}");
    }

    /// `#startpolicyeditorread`: start/ensure read the terminal-host preference
    /// from disk. The editor waits on these commands, so reading through its
    /// live copy waited on the waiter and failed on a transient missing
    /// replica.
    #[test]
    fn terminal_policy_reads_the_terminal_host_preference_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(
            &file,
            "---\nagent_doc_session: policy-disk\nterminal_host: external\n---\n",
        )
        .unwrap();
        assert_eq!(
            frontmatter_terminal_host_for_file(&file, TerminalSessionState::Detached).unwrap(),
            Some(TerminalHostPreference::External)
        );
        assert_eq!(
            frontmatter_terminal_host_for_file(&file, TerminalSessionState::Attached).unwrap(),
            None,
            "an attached session needs no read"
        );
        let source = include_str!("lib.rs");
        let body = source
            .split("fn frontmatter_terminal_host_for_file(")
            .nth(1)
            .and_then(|rest| rest.split("\nfn ").next())
            .unwrap();
        assert!(
            !body.contains(concat!("try_resolve_current_", "document")),
            "the terminal-policy read must not go through the editor's live copy"
        );
    }

    #[test]
    fn tmux_ensure_is_idempotent_on_an_isolated_headless_server() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: tmux-ensure\n---\n").unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-ensure");

        let first = ensure_tmux_session_with(&tmux, &file, Some("headless")).unwrap();
        let second = ensure_tmux_session_with(&tmux, &file, Some("headless")).unwrap();

        assert!(first.created);
        assert!(!second.created);
        assert!(!first.attached);
        assert!(!second.attached);
        assert_eq!(first.session_name, "headless");
        assert_eq!(first.session_name, second.session_name);
        assert_eq!(first.pane_id, second.pane_id);
        assert_eq!(tmux.list_session_panes("headless").len(), 1);
        assert!(first.attach_command.contains("attach-session -t headless"));
    }

    #[test]
    fn ide_tmux_ensure_uses_project_attach_template() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            r#"
[terminal]
host = "ide"
attach_command = "custom-attach --session {session} --command {tmux_command}"
"#,
        )
        .unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: ide-policy\n---\n").unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-ensure");

        let outcome = ensure_tmux_session_with_ide(&tmux, &file, Some("ide-policy"), true)
            .expect("IDE ensure must use the binary-owned policy");

        assert_eq!(outcome.terminal_host, ResolvedTerminalHost::Ide);
        assert!(
            outcome
                .attach_command
                .starts_with("custom-attach --session ide-policy --command tmux -L")
        );
        assert!(
            outcome
                .attach_command
                .contains("attach-session -t ide-policy")
        );
    }

    #[test]
    fn tmux_ensure_respects_disabled_auto_start() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            r#"
[terminal]
host = "none"
auto_start_tmux = false
"#,
        )
        .unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "---\nagent_doc_session: manual-tmux\n---\n").unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("agent-doc-ensure");

        let error = ensure_tmux_session_with_ide(&tmux, &file, Some("manual-tmux"), true)
            .expect_err("missing session must not be created");

        assert!(error.to_string().contains("auto-start is disabled"));
        assert!(!tmux.session_exists("manual-tmux"));
    }

    #[test]
    fn reexec_command_preserves_start_lifecycle_flags() {
        let command = start_reexec_command(
            Path::new("tasks/a document.md"),
            true,
            true,
            agent_doc_supervisor::route_owned::RouteOwnedReapPolicy::KeepAlive,
            RouteOwnedStartPurpose::LayoutProvision,
            Some(&agent_doc_harness::ResumeRequest::Id(
                "conversation-id".into(),
            )),
            Some("codex"),
        )
        .unwrap();

        assert!(command.contains("start 'tasks/a document.md'"));
        assert!(command.contains("--force"));
        assert!(command.contains("--harness codex"));
        assert!(command.contains("--resume conversation-id"));
        assert!(command.contains("--route-owned-reap-policy keep-alive"));
        assert!(command.contains("--route-owned-start-purpose layout-provision"));
    }

    #[test]
    fn force_start_accepts_replacement_before_retiring_prior_owner() {
        let source = include_str!("lib.rs");
        let accepted = source
            .find("#gh354-force-start-accept:")
            .expect("force-start controller acceptance marker");
        let retired = source
            .find("#gh354-force-start-retire:")
            .expect("force-start prior-owner retirement marker");

        assert!(
            accepted < retired,
            "force start must preserve the old owner until controller admission succeeds"
        );
    }
}
