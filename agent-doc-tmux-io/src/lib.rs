//! Effectful tmux command execution adapter.
//!
//! This crate owns subprocess effects for tmux commands. It does not own
//! document authority, merge behavior, queue projection, or turn commits.

pub mod bootstrap_progress;
pub mod client_visibility;
pub mod default_socket_sentinel;
pub mod editor_view;
pub mod isolated_test_server;
pub mod observation_cache;
pub mod pane_order;
pub mod socket_restore;

pub use socket_restore::{AmbientSocketRestore, RestoreError, restore_ambient_tmux_socket};

#[cfg(all(test, unix))]
mod pane_launch_live_tests;

pub use client_visibility::{
    AmbientSession, AmbientSessionResolution, AttachedTmuxClient, PANE_NOT_VISIBLE_MARKER,
    PaneNotVisibleReason, UnwatchedPane, ambient_current_session,
    ambient_current_session_for_process, attached_clients, choose_ambient_session,
    pane_not_visible_notice, session_attached_client_count, unwatched_pane,
};

#[cfg(unix)]
pub use default_socket_sentinel::DefaultTmuxSocketSentinel;
pub use default_socket_sentinel::{DEFAULT_TMUX_SENTINEL_ENV, run_test_with_default_tmux_sentinel};

pub use isolated_test_server::{
    IsolatedTestTmux, isolated_test_tmux, isolated_test_tmux_with_default_shell,
    isolated_tmux_socket_path, unique_isolated_tmux_socket,
};

#[cfg(unix)]
pub use isolated_test_server::write_terminal_reading_test_shell;

pub use observation_cache::{
    ObservationScopeStats, TmuxObservationScope, begin_observation_scope, observation_scope_stats,
};

pub mod harness_dock;

use std::error::Error;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use agent_doc_tmux_commands::{
    TmuxCommand, TmuxSubmitProfile, capture_pane as capture_pane_command,
    capture_pane_history as capture_pane_history_command,
    capture_pane_with_ansi as capture_pane_with_ansi_command, display_message,
    display_notification, inherit_window_size as inherit_window_size_command,
    kill_pane as kill_pane_command, kill_window as kill_window_command,
    list_panes as list_panes_command, list_panes_all as list_panes_all_command,
    list_windows as list_windows_command, list_windows_all as list_windows_all_command,
    load_buffer as load_buffer_command, new_window_in_cwd as new_window_in_cwd_command,
    paste_buffer_bracketed, rename_window as rename_window_command,
    resize_window_height as resize_window_height_command, respawn_pane as respawn_pane_command,
    respawn_pane_with_launch_script_and_exit, send_key as send_key_command,
    swap_window as swap_window_command, text_only_command, text_submit_command,
    tmux_submit_profile_for_harness,
};

pub use agent_doc_tmux_commands::PaneLaunchExit;

static TMUX_BIN_RESOLUTION: OnceLock<agent_doc_project_config_io::TmuxBinResolution> =
    OnceLock::new();

pub const AGENT_DOC_TMUX_SOCKET_ENV: &str = "AGENT_DOC_TMUX_SOCKET";

/// Build the process-wide tmux handle from project config, global config, or PATH.
///
/// The resolution is stable for the process lifetime, matching the process CWD
/// and preventing hot controller/supervisor paths from rereading config files.
pub fn configured_tmux() -> tmux_router::Tmux {
    let resolution = configured_tmux_bin_resolution();
    resolution
        .binary
        .as_deref()
        .map(tmux_router::Tmux::default_server_with_binary)
        .unwrap_or_else(tmux_router::Tmux::default_server)
        .with_server_socket(
            std::env::var(AGENT_DOC_TMUX_SOCKET_ENV)
                .ok()
                .filter(|socket| !socket.trim().is_empty()),
        )
}

pub fn configured_tmux_bin_resolution() -> &'static agent_doc_project_config_io::TmuxBinResolution {
    TMUX_BIN_RESOLUTION.get_or_init(agent_doc_project_config_io::tmux_bin_resolution)
}

thread_local! {
    /// Logical pane identity for controller work executed on behalf of a
    /// document actor. A project controller is process-global, so its ambient
    /// `TMUX_PANE` identifies the controller host rather than the actor whose
    /// state transition is being applied.
    static CURRENT_PANE_ID_OVERRIDE: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct CurrentPaneIdOverrideGuard;

impl Drop for CurrentPaneIdOverrideGuard {
    fn drop(&mut self) {
        CURRENT_PANE_ID_OVERRIDE.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Run one controller-owned effect with an explicit logical pane identity.
///
/// The override is thread-scoped, nestable, and panic-safe. This preserves the
/// pane-ownership guard while binding it to the authoritative document actor
/// instead of the unrelated pane that happens to host the project controller.
pub fn with_current_pane_id_override<T>(pane_id: &str, effect: impl FnOnce() -> T) -> T {
    CURRENT_PANE_ID_OVERRIDE.with(|stack| {
        stack.borrow_mut().push(pane_id.to_string());
    });
    let _guard = CurrentPaneIdOverrideGuard;
    effect()
}

fn current_pane_id_override() -> Option<String> {
    CURRENT_PANE_ID_OVERRIDE.with(|stack| stack.borrow().last().cloned())
}

pub mod input_diag;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxIoConfig {
    pub binary: String,
}

impl Default for TmuxIoConfig {
    fn default() -> Self {
        Self {
            binary: "tmux".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxIoError {
    Spawn {
        binary: String,
        message: String,
    },
    Failed {
        binary: String,
        code: Option<i32>,
        stderr: String,
    },
    Utf8 {
        message: String,
    },
    InvalidOutput {
        command: String,
        output: String,
    },
    Timeout {
        binary: String,
        timeout_ms: u128,
    },
    EmptyCurrentPane,
}

impl fmt::Display for TmuxIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { binary, message } => {
                write!(f, "failed to spawn {binary}: {message}")
            }
            Self::Failed {
                binary,
                code,
                stderr,
            } => {
                write!(f, "{binary} command failed with status {code:?}: {stderr}")
            }
            Self::Utf8 { message } => write!(f, "tmux output was not utf-8: {message}"),
            Self::InvalidOutput { command, output } => {
                write!(f, "tmux {command} returned invalid output: {output:?}")
            }
            Self::Timeout { binary, timeout_ms } => {
                write!(f, "{binary} command timed out after {timeout_ms}ms")
            }
            Self::EmptyCurrentPane => write!(f, "tmux returned an empty current pane id"),
        }
    }
}

impl Error for TmuxIoError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxPaneSelectionError {
    Query(TmuxIoError),
    Position(agent_doc_tmux::PanePositionError),
}

impl fmt::Display for TmuxPaneSelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Query(err) => write!(f, "failed to query tmux panes: {err}"),
            Self::Position(err) => write!(f, "{err}"),
        }
    }
}

impl Error for TmuxPaneSelectionError {}

/// Return whether the current process is running inside a tmux client.
pub fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

pub trait TmuxCommandRunner {
    fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTmuxRunner {
    pub config: TmuxIoConfig,
}

impl ProcessTmuxRunner {
    pub fn new(config: TmuxIoConfig) -> Self {
        Self { config }
    }

    pub fn default_binary() -> Self {
        Self::new(TmuxIoConfig::default())
    }
}

impl TmuxCommandRunner for ProcessTmuxRunner {
    fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
        observation_cache::run_with_observation_cache(command, || {
            let output = Command::new(&self.config.binary)
                .args(command.args())
                .output()
                .map_err(|err| TmuxIoError::Spawn {
                    binary: self.config.binary.clone(),
                    message: err.to_string(),
                })?;

            tmux_output_to_string(output, &self.config.binary)
        })
    }
}

impl TmuxCommandRunner for tmux_router::Tmux {
    fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
        observation_cache::run_with_observation_cache(command, || {
            let output =
                self.cmd()
                    .args(command.args())
                    .output()
                    .map_err(|err| TmuxIoError::Spawn {
                        binary: self.binary_path().display().to_string(),
                        message: err.to_string(),
                    })?;

            tmux_output_to_string(output, &self.binary_path().display().to_string())
        })
    }
}

impl TmuxCommandRunner for tmux_router::IsolatedTmux {
    fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
        TmuxCommandRunner::run(&**self, command)
    }
}

impl TmuxCommandRunner for IsolatedTestTmux {
    fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
        TmuxCommandRunner::run(&***self, command)
    }
}

/// `#tmuxnotinmode` (GH #70): tmux prints `not in a mode` (exit 1) when a
/// mode command (`send-keys -X ...`, typically from a user copy-mode binding or
/// hook fanned out across panes) meets a pane that is not in a mode. The intent
/// of such a command -- "make sure this pane is out of a mode" -- is already
/// satisfied, so a failure whose stderr is ONLY those lines is success. Letting
/// it through turned a no-op into `editor_route ... applied=false` and dropped
/// the operator's route. Any other stderr line keeps the failure.
fn stderr_is_only_not_in_a_mode(stderr: &str) -> bool {
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    lines.peek().is_some() && lines.all(|line| line == "not in a mode")
}

fn tmux_output_to_string(output: Output, binary: &str) -> Result<String, TmuxIoError> {
    if !output.status.success()
        && output.status.code() == Some(1)
        && stderr_is_only_not_in_a_mode(&String::from_utf8_lossy(&output.stderr))
    {
        return String::from_utf8(output.stdout).map_err(|err| TmuxIoError::Utf8 {
            message: err.to_string(),
        });
    }
    if !output.status.success() {
        return Err(TmuxIoError::Failed {
            binary: binary.to_string(),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    String::from_utf8(output.stdout).map_err(|err| TmuxIoError::Utf8 {
        message: err.to_string(),
    })
}

pub fn pane_project_root(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
) -> Option<PathBuf> {
    let output = display_message_value(runner, Some(pane_id), "#{pane_current_path}")?;
    project_root_for_pane_current_path(&output)
}

/// The pane's raw working directory (`#{pane_current_path}`), *without* the
/// nearest-`.agent-doc` collapse that [`pane_project_root`] applies. Callers
/// that need the real git-repository boundary of the pane (e.g. to tell a
/// nested submodule pane apart from a superproject document) must use this, not
/// `pane_project_root`, because a submodule pane with no local `.agent-doc/`
/// collapses up to the superproject root under `find_project_root`.
pub fn pane_current_path(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
) -> Option<PathBuf> {
    let output = display_message_value(runner, Some(pane_id), "#{pane_current_path}")?;
    let trimmed = output.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

pub fn pane_pid(runner: &(impl TmuxCommandRunner + ?Sized), pane_id: &str) -> Option<u32> {
    display_message_value(runner, Some(pane_id), "#{pane_pid}")?
        .parse::<u32>()
        .ok()
}

/// Zero-based cursor row within the pane's visible viewport.
///
/// Claude and Codex keep the editable composer at this row while rendering
/// configurable status chrome below it. Consumers can therefore scope prompt
/// inspection without interpreting user-owned status text.
pub fn pane_cursor_y(runner: &(impl TmuxCommandRunner + ?Sized), pane_id: &str) -> Option<usize> {
    display_message_value(runner, Some(pane_id), "#{cursor_y}")?
        .parse::<usize>()
        .ok()
}

pub fn target_session_name(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Option<String> {
    display_message_value_nonempty(runner, Some(target), "#{session_name}")
}

pub fn target_window_name(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Option<String> {
    display_message_value_nonempty(runner, Some(target), "#{window_name}")
}

pub fn target_window_id(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Option<String> {
    display_message_value_nonempty(runner, Some(target), "#{window_id}")
}

pub fn target_current_command(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Option<String> {
    display_message_value_nonempty(runner, Some(target), "#{pane_current_command}")
}

pub fn target_pane_id(runner: &(impl TmuxCommandRunner + ?Sized), target: &str) -> Option<String> {
    display_message_value_nonempty(runner, Some(target), "#{pane_id}")
}

pub fn current_pane_id(runner: &(impl TmuxCommandRunner + ?Sized)) -> Result<String, TmuxIoError> {
    let output = runner.run(&display_message(None, "#{pane_id}"))?;
    let pane = output.trim();
    if pane.is_empty() {
        Err(TmuxIoError::EmptyCurrentPane)
    } else {
        Ok(pane.to_string())
    }
}

pub fn current_pane_id_from_env_or_tmux(
    runner: &(impl TmuxCommandRunner + ?Sized),
) -> Result<String, TmuxIoError> {
    if let Some(pane) = current_pane_id_override() {
        return Ok(pane);
    }
    current_pane_id_from_candidate_or_tmux(runner, std::env::var("TMUX_PANE").ok())
}

/// Resolve explicit pane evidence only while it still names a live tmux pane.
///
/// Long-lived harness daemons can outlive the pane that originally launched
/// them and keep exporting that pane through `TMUX_PANE`. Treating that stale
/// value as current actor identity makes a command running in the replacement
/// pane look like a foreign invocation. Controller effects are different: the
/// thread-local override is a typed logical-actor receipt and remains
/// authoritative without consulting ambient process state.
pub fn current_live_pane_id_from_env_or_override(
    runner: &(impl TmuxCommandRunner + ?Sized),
) -> Option<String> {
    if let Some(pane) = current_pane_id_override() {
        return Some(pane);
    }
    live_pane_id_from_candidate(runner, std::env::var("TMUX_PANE").ok())
}

fn live_pane_id_from_candidate(
    runner: &(impl TmuxCommandRunner + ?Sized),
    candidate: Option<String>,
) -> Option<String> {
    let pane = candidate.filter(|pane| !pane.trim().is_empty())?;
    let observation =
        display_message_value_nonempty(runner, Some(&pane), "#{pane_id}\t#{pane_dead}")?;
    let mut fields = observation.split('\t');
    let observed_pane = fields.next()?;
    let pane_dead = fields.next()?;
    (observed_pane == pane && pane_dead == "0").then_some(pane)
}

fn current_pane_id_from_candidate_or_tmux(
    runner: &(impl TmuxCommandRunner + ?Sized),
    candidate: Option<String>,
) -> Result<String, TmuxIoError> {
    live_pane_id_from_candidate(runner, candidate)
        .map(Ok)
        .unwrap_or_else(|| current_pane_id(runner))
}

/// Resolve only pane evidence carried by this process context.
///
/// Unlike [`current_pane_id_from_env_or_tmux`], this never asks tmux for its
/// ambient last-active pane. Callers that create durable ownership bindings
/// use this boundary so absence of explicit evidence remains observable.
pub fn current_pane_id_from_env() -> Option<String> {
    if let Some(pane) = current_pane_id_override() {
        return Some(pane);
    }
    std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane| !pane.trim().is_empty())
}

pub fn socket_path(runner: &(impl TmuxCommandRunner + ?Sized)) -> Option<String> {
    display_message_value_nonempty(runner, None, "#{socket_path}")
}

pub fn show_message(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
    delay_ms: &str,
    message: &str,
) -> Result<(), TmuxIoError> {
    runner
        .run(&display_notification(target, delay_ms, message))
        .map(|_| ())
}

pub fn list_panes(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: Option<&str>,
    format: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&list_panes_command(target, format))
}

pub fn list_panes_all(
    runner: &(impl TmuxCommandRunner + ?Sized),
    format: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&list_panes_all_command(format))
}

pub fn pane_by_position(
    runner: &(impl TmuxCommandRunner + ?Sized),
    position: &str,
) -> Result<String, TmuxPaneSelectionError> {
    pane_by_position_in_target(runner, position, None, "current tmux window".to_string())
}

pub fn pane_by_position_in_window(
    runner: &(impl TmuxCommandRunner + ?Sized),
    position: &str,
    window: &str,
) -> Result<String, TmuxPaneSelectionError> {
    pane_by_position_in_target(
        runner,
        position,
        Some(window),
        format!("tmux window {window}"),
    )
}

fn pane_by_position_in_target(
    runner: &(impl TmuxCommandRunner + ?Sized),
    position: &str,
    target: Option<&str>,
    scope: String,
) -> Result<String, TmuxPaneSelectionError> {
    let text = list_panes(runner, target, agent_doc_tmux::TMUX_PANE_GEOMETRY_FORMAT)
        .map_err(TmuxPaneSelectionError::Query)?;
    agent_doc_tmux::select_pane_by_position(&text, position, &scope)
        .map_err(TmuxPaneSelectionError::Position)
}

pub fn list_windows(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: Option<&str>,
    format: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&list_windows_command(target, format))
}

pub fn has_window_named(
    runner: &(impl TmuxCommandRunner + ?Sized),
    session_name: &str,
    window_name: &str,
) -> bool {
    let Ok(output) = list_windows(runner, Some(session_name), "#{window_name}") else {
        return false;
    };
    output.lines().any(|line| line.trim() == window_name)
}

/// Create a pane in a new detached window named `stash` in `session_name` and
/// return its pane id, for the layout to place.
///
/// A provisioned agent-doc pane must never live in an unnamed window: tmux's
/// `automatic-rename` names that window after the pane's foreground process,
/// `agent-doc`, so the session grows extra `N:agent-doc` windows that the
/// layout doctor mistakes for duplicate targets (GH #410 `#autonamedtarget`).
/// `-n` names the window and turns `automatic-rename` off for it in the same
/// command, and `-d` leaves the attached client's current window alone.
pub fn stage_pane_in_detached_stash_window(
    tmux: &tmux_router::Tmux,
    session_name: &str,
    cwd: &Path,
) -> anyhow::Result<String> {
    // `#syncobscache`: this changes the pane set, so any cached liveness
    // snapshot is stale from here on.
    tmux_router::tmux::invalidate_pane_snapshot();
    tmux.raw_cmd(&[
        "new-window",
        "-d",
        "-t",
        &format!("{session_name}:"),
        "-n",
        "stash",
        "-c",
        &cwd.to_string_lossy(),
        "-P",
        "-F",
        "#{pane_id}",
    ])
}

pub fn list_windows_all(
    runner: &(impl TmuxCommandRunner + ?Sized),
    format: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&list_windows_all_command(format))
}

pub fn new_window_in_cwd(
    runner: &(impl TmuxCommandRunner + ?Sized),
    cwd: &str,
    name: &str,
    command: &str,
) -> Result<(), TmuxIoError> {
    runner
        .run(&new_window_in_cwd_command(cwd, name, command))
        .map(|_| ())
}

pub fn kill_pane(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<(), TmuxIoError> {
    runner.run(&kill_pane_command(target)).map(|_| ())
}

pub fn kill_window(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<(), TmuxIoError> {
    runner.run(&kill_window_command(target)).map(|_| ())
}

pub fn respawn_pane(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
    command: &str,
) -> Result<(), TmuxIoError> {
    runner
        .run(&respawn_pane_command(target, command))
        .map(|_| ())
}

/// Run `command` in a freshly provisioned pane as the pane's own process, then
/// hand the pane to the operator's shell.
///
/// Never type a command into a pane whose shell was just spawned: nothing
/// proves when an interactive shell starts reading its command line, and an rc
/// step that reads the terminal first consumes the typed bytes. zsh with no
/// `~/.zshrc` runs `zsh-newuser-install`, which ate the leading `/` of an
/// absolute `agent-doc start` path, however long the caller waited. This
/// replaces the pane's process instead, keeping its pane id and its working
/// directory.
pub fn launch_command_in_pane(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
    command: &str,
) -> Result<(), TmuxIoError> {
    let cwd = pane_current_path(runner, target);
    runner
        .run(&respawn_pane_with_launch_script_and_exit(
            target,
            cwd.as_deref().and_then(|cwd| cwd.to_str()),
            command,
            PaneLaunchExit::HandOffToShell,
        ))
        .map(|_| ())
}

/// [`launch_command_in_pane`] in a directory the caller already knows (the
/// one it created the pane in), with an explicit [`PaneLaunchExit`].
///
/// A caller that built `command` relative to `cwd` (route startup rewrites
/// the document path against it; the fan-out redirects prompt and result
/// files relative to it) passes that directory instead of re-reading the
/// pane's, so the command runs where it was built for even if something moved
/// the pane's shell first.
pub fn launch_command_in_pane_at(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
    cwd: &Path,
    command: &str,
    exit: PaneLaunchExit,
) -> Result<(), TmuxIoError> {
    runner
        .run(&respawn_pane_with_launch_script_and_exit(
            target,
            cwd.to_str(),
            command,
            exit,
        ))
        .map(|_| ())
}

pub fn rename_window(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
    name: &str,
) -> Result<(), TmuxIoError> {
    runner.run(&rename_window_command(target, name)).map(|_| ())
}

pub fn resize_window_height(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
    height: &str,
) -> Result<(), TmuxIoError> {
    runner
        .run(&resize_window_height_command(target, height))
        .map(|_| ())
}

/// `#stashresizerestore`: remove the per-window manual-size override left by
/// the stash-consolidation workaround.
///
/// Unsetting the local option immediately returns geometry ownership to tmux's
/// configured window-size policy, which re-fits the window to its clients. Do
/// not precede this with `resize-window -A`: that command creates the very
/// `window-size manual` pin we are releasing and can block indefinitely while
/// the server is reconciling client geometry (GH #388).
pub fn release_window_size_pin(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<(), TmuxIoError> {
    runner.run(&inherit_window_size_command(target)).map(|_| ())
}

/// Restore a window after agent-doc's 1000-row staging resize without asking
/// tmux to discover client geometry via the potentially blocking `-A` path.
///
/// A detached session has no client to trigger an immediate re-fit when its
/// local `window-size` option is unset. Resize it to tmux's configured
/// `default-size` height first, then release the manual pin so attached clients
/// regain ownership as soon as one exists (GH #388).
pub fn restore_window_size_after_staging(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<(), TmuxIoError> {
    let default_size = runner.run(&TmuxCommand::new(["show-options", "-gv", "default-size"]))?;
    let height = default_size
        .trim()
        .split_once('x')
        .and_then(|(width, height)| {
            (width
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .is_some()
                && height
                    .parse::<u32>()
                    .ok()
                    .filter(|value| *value > 0)
                    .is_some())
            .then_some(height)
        })
        .ok_or_else(|| TmuxIoError::InvalidOutput {
            command: "show-options -gv default-size".to_string(),
            output: default_size.clone(),
        })?;

    runner.run(&resize_window_height_command(target, height))?;
    runner.run(&inherit_window_size_command(target)).map(|_| ())
}

/// GH #244: the window's own (not inherited) `window-size` option, or `None`
/// when it is unset or tmux cannot be asked.
pub fn local_window_size_option(
    runner: &(impl TmuxCommandRunner + ?Sized),
    window: &str,
) -> Option<String> {
    runner
        .run(&agent_doc_tmux_commands::TmuxCommand::new([
            "show-options",
            "-wv",
            "-t",
            window,
            "window-size",
        ]))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// GH #244: every client attached to `session`, with the rows its status line
/// takes. Empty when none is attached, tmux cannot be asked, or any client's
/// size is unreadable (a control-mode client reports no height); the
/// manual-pin re-fit treats empty as "nothing provably larger to fit to".
pub fn list_attached_client_viewports(
    runner: &(impl TmuxCommandRunner + ?Sized),
    session: &str,
) -> Vec<agent_doc_tmux::AttachedClientViewport> {
    runner
        .run(&agent_doc_tmux_commands::TmuxCommand::new([
            "list-clients",
            "-t",
            session,
            "-F",
            "#{client_width} #{client_height} #{status} #{client_control_mode}",
        ]))
        .ok()
        .and_then(|output| agent_doc_tmux::AttachedClientViewport::parse_list(&output))
        .unwrap_or_default()
}

pub fn swap_window(
    runner: &(impl TmuxCommandRunner + ?Sized),
    source: &str,
    target: &str,
) -> Result<(), TmuxIoError> {
    runner.run(&swap_window_command(source, target)).map(|_| ())
}

pub fn join_pane_guarded(
    tmux: &tmux_router::Tmux,
    src: &str,
    dst: &str,
    expected_session: &str,
    join_flag: &str,
) -> anyhow::Result<()> {
    tmux.ensure_pane_in_session(src, expected_session)?;
    tmux.ensure_pane_in_session(dst, expected_session)?;
    tmux_router::PaneMoveOp::new(tmux, src, dst).join(join_flag)
}

pub fn capture_pane(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&capture_pane_command(target))
}

pub fn capture_pane_with_ansi(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&capture_pane_with_ansi_command(target))
}

/// Capture one pane with a hard process deadline.
///
/// Controller admission uses this instead of the generic runner so a wedged
/// tmux server cannot wedge the project controller. A timed-out child is killed
/// and reaped before this function returns. Stdout and stderr are drained
/// during the wait, so a large pane cannot fill the pipe and stall until the
/// deadline (`#ctlcapturepipedeadlock`).
pub fn capture_pane_with_ansi_bounded(
    tmux: &tmux_router::Tmux,
    target: &str,
    timeout: Duration,
) -> Result<String, TmuxIoError> {
    let command = capture_pane_with_ansi_command(target);
    let binary = tmux.binary_path().display().to_string();
    let mut process = tmux.cmd();
    process.args(command.args());
    let output = command_output_bounded(process, &binary, timeout)?;
    tmux_output_to_string(output, &binary)
}

fn command_output_bounded(
    mut command: Command,
    binary: &str,
    timeout: Duration,
) -> Result<Output, TmuxIoError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|err| spawn_error(binary, err))?;
    // `#ctlcapturepipedeadlock`: a capture larger than the pipe buffer blocks
    // the child in `write` until this process reads. Reading only after exit
    // therefore waits out `timeout` and admission reports the pane unavailable.
    // These threads drain both pipes for the whole wait, including after a
    // kill: `stop_bounded_child` closes the write ends, so the reads see EOF.
    let stdout_reader = match spawn_pipe_reader(child.stdout.take(), "tmux-io-stdout") {
        Ok(reader) => reader,
        Err(err) => {
            stop_bounded_child(&mut child);
            return Err(spawn_error(binary, err));
        }
    };
    let stderr_reader = match spawn_pipe_reader(child.stderr.take(), "tmux-io-stderr") {
        Ok(reader) => reader,
        Err(err) => {
            stop_bounded_child(&mut child);
            let _ = stdout_reader.join();
            return Err(spawn_error(binary, err));
        }
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                stop_bounded_child(&mut child);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(TmuxIoError::Timeout {
                    binary: binary.to_string(),
                    timeout_ms: timeout.as_millis(),
                });
            }
            Ok(None) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(err) => {
                stop_bounded_child(&mut child);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(spawn_error(binary, err));
            }
        }
    };
    let stdout = join_pipe_reader(stdout_reader, binary)?;
    let stderr = join_pipe_reader(stderr_reader, binary)?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn spawn_error(binary: &str, err: impl std::fmt::Display) -> TmuxIoError {
    TmuxIoError::Spawn {
        binary: binary.to_string(),
        message: err.to_string(),
    }
}

fn stop_bounded_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_pipe_reader<R>(
    pipe: Option<R>,
    name: &str,
) -> std::io::Result<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>
where
    R: Read + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut buf)?;
            }
            Ok(buf)
        })
}

fn join_pipe_reader(
    reader: std::thread::JoinHandle<std::io::Result<Vec<u8>>>,
    binary: &str,
) -> Result<Vec<u8>, TmuxIoError> {
    match reader.join() {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(spawn_error(binary, err)),
        Err(_) => Err(spawn_error(binary, "pipe reader panicked")),
    }
}

/// Capture the pane INCLUDING its scrollback history.
///
/// `#clearsubmitunobserved`: retained scrollback is the positive evidence that a
/// context clear did NOT run. The visible-screen capture cannot supply it,
/// because a successful clear on an already-empty pane changes nothing.
pub fn capture_pane_history(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: &str,
) -> Result<String, TmuxIoError> {
    runner.run(&capture_pane_history_command(target))
}

pub fn run_command(
    runner: &(impl TmuxCommandRunner + ?Sized),
    command: &TmuxCommand,
) -> Result<(), TmuxIoError> {
    runner.run(command).map(|_| ())
}

pub fn send_key(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    key: &str,
) -> Result<(), TmuxIoError> {
    run_command(runner, &send_key_command(pane_id, key))
}

pub fn send_key_logged(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    key: &str,
    sink: input_diag::InputDiagSink<'_>,
    source: &str,
) -> Result<(), TmuxIoError> {
    input_diag::log_key_event(
        sink,
        source,
        &format!("pane:{pane_id}"),
        "tmux_send_key",
        key,
        key.len(),
        agent_doc_tmux_commands::input_diag::KeyEventMeta::default(),
    );
    send_key(runner, pane_id, key)
}

pub fn send_submitted_text_with_profile(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    text: &str,
    profile: TmuxSubmitProfile,
) -> Result<(), TmuxIoError> {
    let split_delay_ms = profile.split_text_and_submit_delay_ms();
    if split_delay_ms == 0 {
        return run_command(runner, &text_submit_command(pane_id, text, profile));
    }

    run_command(runner, &text_only_command(pane_id, text))?;
    std::thread::sleep(std::time::Duration::from_millis(split_delay_ms));
    send_key(runner, pane_id, profile.submit_key())
}

pub fn send_submitted_text_logged(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    text: &str,
    sink: input_diag::InputDiagSink<'_>,
    source: &str,
) -> Result<(), TmuxIoError> {
    let profile = tmux_submit_profile_for_harness("");
    log_submitted_text_profile(sink, source, pane_id, text, None, profile);
    send_submitted_text_with_profile(runner, pane_id, text, profile)
}

/// Paste `text` into `pane` as one bracketed paste and do not submit it.
///
/// A multiline diff cannot go through `send-keys` without `-l`: a raw line
/// feed would submit each line. The text is loaded into a private paste buffer
/// and pasted with `-p -r`, so an application that requested bracketed paste
/// (Grok's composer) keeps the newlines inside one draft. Callers that must
/// submit use [`paste_bracketed_text_and_submit`]. Restoring an unsent operator
/// draft uses this function so the restored text does not take an Enter.
pub fn paste_bracketed_text(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    text: &str,
) -> Result<(), TmuxIoError> {
    let text = agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(text);
    if text.is_empty() {
        return Err(TmuxIoError::Failed {
            binary: "tmux".to_string(),
            code: None,
            stderr: "refusing to paste an empty composer buffer".to_string(),
        });
    }
    let buffer = route_sync_paste_buffer_name();
    let path = std::env::temp_dir().join(format!("{buffer}.txt"));
    let _cleanup = RemoveFileOnDrop(path.clone());
    std::fs::write(&path, text).map_err(|err| TmuxIoError::Failed {
        binary: "tmux".to_string(),
        code: None,
        stderr: format!("could not write the steering paste: {err}"),
    })?;
    run_command(
        runner,
        &load_buffer_command(&buffer, &path.display().to_string()),
    )?;
    run_command(runner, &paste_buffer_bracketed(pane_id, &buffer))
}

/// Paste `text` into `pane` as one bracketed paste, then submit with Enter
/// (`#routesyncsteer`).
///
/// `settle_before_submit` waits before Enter so the composer can absorb the paste.
pub fn paste_bracketed_text_and_submit(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    text: &str,
    settle_before_submit: std::time::Duration,
) -> Result<(), TmuxIoError> {
    paste_bracketed_text(runner, pane_id, text)?;
    if !settle_before_submit.is_zero() {
        std::thread::sleep(settle_before_submit);
    }
    send_key(runner, pane_id, "Enter")
}

fn route_sync_paste_buffer_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("adsteer-{}-{seq}", std::process::id())
}

struct RemoveFileOnDrop(PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn send_submitted_text_for_harness_logged(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane_id: &str,
    text: &str,
    harness: &str,
    sink: input_diag::InputDiagSink<'_>,
    source: &str,
) -> Result<(), TmuxIoError> {
    let profile = tmux_submit_profile_for_harness(harness);
    log_submitted_text_profile(sink, source, pane_id, text, Some(harness), profile);
    send_submitted_text_with_profile(runner, pane_id, text, profile)
}

fn log_submitted_text_profile(
    sink: input_diag::InputDiagSink<'_>,
    source: &str,
    pane_id: &str,
    text: &str,
    harness: Option<&str>,
    profile: TmuxSubmitProfile,
) {
    input_diag::log_text_submit(
        sink,
        source,
        &format!("pane:{pane_id}"),
        text,
        harness,
        profile.transform(),
        profile.submit_key(),
    );
}

pub fn display_message_value(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: Option<&str>,
    format: &str,
) -> Option<String> {
    Some(
        runner
            .run(&display_message(target, format))
            .ok()?
            .trim()
            .to_string(),
    )
}

/// Probe the clients attached to `session` and the size `window` renders at (GH #83).
/// `None` when tmux cannot be asked; an empty client list is a real answer.
pub fn client_geometry(
    runner: &(impl TmuxCommandRunner + ?Sized),
    session: &str,
    window: &str,
) -> Option<agent_doc_tmux::TmuxClientGeometry> {
    let clients = runner
        .run(&agent_doc_tmux_commands::TmuxCommand::new([
            "list-clients",
            "-t",
            session,
            "-F",
            "#{client_name} #{client_width} #{client_height}",
        ]))
        .ok()?;
    let window_size = runner
        .run(&agent_doc_tmux_commands::TmuxCommand::new([
            "show-options",
            "-wAv",
            "-t",
            window,
            "window-size",
        ]))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let (window_width, window_height) =
        display_message_value(runner, Some(window), "#{window_width} #{window_height}")
            .map(|value| agent_doc_tmux::TmuxClientGeometry::parse_window_size(&value))
            .unwrap_or((None, None));
    Some(agent_doc_tmux::TmuxClientGeometry {
        clients: agent_doc_tmux::TmuxClientGeometry::parse_clients(&clients),
        window_size,
        window_width,
        window_height,
    })
}

pub fn display_message_value_nonempty(
    runner: &(impl TmuxCommandRunner + ?Sized),
    target: Option<&str>,
    format: &str,
) -> Option<String> {
    display_message_value(runner, target, format).filter(|value| !value.is_empty())
}

/// Read a window-scoped tmux user option (`@name`). `None` when the option is
/// unset or the window cannot be read. The value is server-wide state scoped
/// to exactly one window, so every agent-doc process on the server observes
/// the same fact and it disappears with the window.
pub fn window_user_option(
    runner: &(impl TmuxCommandRunner + ?Sized),
    window: &str,
    option: &str,
) -> Option<String> {
    display_message_value_nonempty(runner, Some(window), &format!("#{{{option}}}"))
}

/// Set a window-scoped tmux user option (`@name`).
pub fn set_window_user_option(
    runner: &(impl TmuxCommandRunner + ?Sized),
    window: &str,
    option: &str,
    value: &str,
) -> Result<(), TmuxIoError> {
    runner
        .run(&TmuxCommand::new([
            "set-option",
            "-w",
            "-q",
            "-t",
            window,
            option,
            value,
        ]))
        .map(|_| ())
}

/// Start time of process `pid`, in whole Unix seconds; `None` when no such
/// process runs. Pane-scoped markers record the pid of the process that wrote
/// them, and tmux pane ids are reused across server restarts, so a reader must
/// prove the writer is still that process before trusting the marker
/// (`#stalecontrollerhotupdate`).
pub fn process_started_at_unix_secs(pid: u32) -> Option<u64> {
    agent_doc_fs::process_start::process_start_time(pid).map(|started| {
        started
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default()
    })
}

pub fn project_root_for_pane_current_path(output: &str) -> Option<PathBuf> {
    let current_path = output.trim();
    if current_path.is_empty() {
        return None;
    }
    let path = PathBuf::from(current_path);
    // A missing pane CWD is stale tmux evidence. Preserve the observed path for
    // the caller's fallback policy instead of anchoring a relative miss to this
    // process's unrelated project root.
    if !path.exists() {
        return Some(path);
    }
    agent_doc_fs::find_project_root(&path).or(Some(path))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn bounded_command_kills_and_reaps_a_stalled_child() {
        use std::io::{Seek as _, Write as _};
        use std::os::unix::process::CommandExt as _;

        // `#wallclockassertsweep`: the child's natural exit is a minute away, and
        // the elapsed bound below is half of that: the ceiling that separates
        // "killed" from "waited for it to finish" without measuring how fast a
        // loaded host runs the kill. Its pid is recorded before exec, and
        // `spawn` returns only after exec, so the reap check below always runs.
        let mut pid_file = tempfile::tempfile().unwrap();
        let child_pid_file = pid_file.try_clone().unwrap();
        let mut command = Command::new("sleep");
        command.arg("60");
        // SAFETY: `getpid` and `write` on an open fd are async-signal-safe, and
        // nothing here allocates.
        unsafe {
            command
                .pre_exec(move || (&child_pid_file).write_all(&std::process::id().to_ne_bytes()));
        }
        let started = Instant::now();
        let err = command_output_bounded(command, "test-tmux", Duration::from_millis(30))
            .expect_err("stalled child should time out");
        assert!(
            matches!(
                err,
                TmuxIoError::Timeout {
                    ref binary,
                    timeout_ms: 30
                } if binary == "test-tmux"
            ),
            "{err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the runner must kill the child, not wait for its natural exit"
        );
        let mut pid = [0u8; 4];
        pid_file.rewind().unwrap();
        pid_file.read_exact(&mut pid).unwrap();
        let pid = u32::from_ne_bytes(pid);
        // Absent, not merely dead: a killed child nobody waited on stays in
        // `/proc` as a zombie.
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the timed-out child {pid} must be killed and reaped"
        );
    }

    /// `#ctlcapturepipedeadlock`: both pipes are larger than `pipe-max-size`,
    /// so the child blocks in `write` unless the parent drains during the wait.
    /// Stderr is filled only after stdout, so a reader that drains just one
    /// pipe still fails the deadline.
    #[cfg(unix)]
    #[test]
    fn bounded_command_drains_pipes_larger_than_the_buffer() {
        let payload_len = (1 << 20) + (64 << 10);
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("out.bin");
        let stderr_path = dir.path().join("err.bin");
        std::fs::write(&stdout_path, vec![b'o'; payload_len]).unwrap();
        std::fs::write(&stderr_path, vec![b'e'; payload_len]).unwrap();
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("cat \"$1\" && cat \"$2\" >&2")
            .arg("sh")
            .arg(&stdout_path)
            .arg(&stderr_path);
        let output = command_output_bounded(command, "test-tmux", Duration::from_secs(15))
            .expect("a capture larger than the pipe buffer must finish within the deadline");
        assert!(
            output.status.success(),
            "large capture status: {}",
            output.status
        );
        assert_eq!(output.stdout.len(), payload_len, "stdout truncated");
        assert!(
            output.stdout.iter().all(|byte| *byte == b'o'),
            "stdout bytes were not preserved"
        );
        assert_eq!(output.stderr.len(), payload_len, "stderr truncated");
        assert!(
            output.stderr.iter().all(|byte| *byte == b'e'),
            "stderr bytes were not preserved"
        );
    }

    /// `#tmuxnotinmode` (GH #70): N copies of the benign `not in a mode` line
    /// (one per pane a batched mode command did not need) are success; a real
    /// error mixed in still fails.
    #[test]
    fn not_in_a_mode_only_stderr_is_success() {
        use std::os::unix::process::ExitStatusExt;
        let output = |stderr: &str| Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: b"ok".to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        assert_eq!(
            tmux_output_to_string(
                output("not in a mode\nnot in a mode\nnot in a mode\n"),
                "tmux"
            )
            .unwrap(),
            "ok"
        );
        assert!(
            tmux_output_to_string(output("not in a mode\ncan't find pane: %9\n"), "tmux").is_err()
        );
        assert!(tmux_output_to_string(output(""), "tmux").is_err());
    }

    /// `#tmuxnotinmode`: the exact reproduction from the issue, against a real
    /// isolated tmux server.
    #[test]
    fn mode_exit_on_a_pane_not_in_a_mode_does_not_fail_the_command() {
        let iso = crate::isolated_test_tmux("tmux-io-not-in-a-mode");
        iso.cmd()
            .args(["new-session", "-d", "-s", "t"])
            .status()
            .expect("start isolated tmux");
        let command = TmuxCommand::new(["send-keys", "-t", "t", "-X", "cancel"]);
        TmuxCommandRunner::run(&iso, &command).expect("not in a mode is benign");
    }

    use super::*;
    use agent_doc_tmux_commands::capture_pane as capture_pane_command;
    use std::cell::RefCell;
    use std::fs;

    struct FakeRunner {
        response: String,
    }

    /// Answers by the tmux subcommand, so a multi-command probe can be driven.
    struct ScriptedRunner;

    impl TmuxCommandRunner for ScriptedRunner {
        fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
            Ok(match command.args().first().map(String::as_str) {
                Some("list-clients") => "/dev/pts/65 120 30\n/dev/pts/66 243 21\n".to_string(),
                Some("show-options") => "latest\n".to_string(),
                _ => "120 29\n".to_string(),
            })
        }
    }

    #[test]
    fn client_geometry_reports_clients_policy_and_window_size() {
        // GH #83: the measurement that settled a "two panes, one empty" report.
        let geometry = super::client_geometry(&ScriptedRunner, "0", "@1").unwrap();
        assert_eq!(
            geometry.summary(),
            "clients=2 [/dev/pts/65 120x30, /dev/pts/66 243x21] window_size=latest window=120x29 mismatch=true"
        );
    }

    impl TmuxCommandRunner for FakeRunner {
        fn run(&self, _command: &TmuxCommand) -> Result<String, TmuxIoError> {
            Ok(self.response.clone())
        }
    }

    struct ErrorRunner {
        error: TmuxIoError,
    }

    impl TmuxCommandRunner for ErrorRunner {
        fn run(&self, _command: &TmuxCommand) -> Result<String, TmuxIoError> {
            Err(self.error.clone())
        }
    }

    struct RecordingRunner {
        commands: RefCell<Vec<Vec<String>>>,
        response: String,
    }

    impl RecordingRunner {
        fn new() -> Self {
            Self {
                commands: RefCell::new(Vec::new()),
                response: String::new(),
            }
        }

        fn commands(&self) -> Vec<Vec<String>> {
            self.commands.borrow().clone()
        }
    }

    impl TmuxCommandRunner for RecordingRunner {
        fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
            self.commands.borrow_mut().push(command.args().to_vec());
            Ok(self.response.clone())
        }
    }

    #[test]
    fn runner_trait_accepts_pure_command_builders() {
        let runner = FakeRunner {
            response: "pane output".to_string(),
        };

        assert_eq!(
            runner.run(&capture_pane_command("%1")).unwrap(),
            "pane output"
        );
    }

    #[test]
    fn project_root_for_pane_current_path_returns_none_for_empty_output() {
        assert_eq!(project_root_for_pane_current_path("\n  \t"), None);
    }

    #[test]
    fn project_root_for_pane_current_path_falls_back_to_current_path() {
        let path = PathBuf::from("agent-doc-tmux-io-no-root");

        assert_eq!(
            project_root_for_pane_current_path(&format!("{}\n", path.display())),
            Some(path)
        );
    }

    #[test]
    fn pane_project_root_maps_current_path_to_agent_doc_root() {
        let base = std::env::temp_dir().join(format!(
            "agent-doc-tmux-io-root-{}-{}",
            std::process::id(),
            "pane-project-root"
        ));
        let nested = base.join("nested").join("work");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".agent-doc")).unwrap();
        fs::create_dir_all(&nested).unwrap();

        let runner = FakeRunner {
            response: format!("{}\n", nested.display()),
        };

        assert_eq!(pane_project_root(&runner, "%1"), Some(base.clone()));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn pane_pid_parses_trimmed_display_message_value() {
        let runner = FakeRunner {
            response: "4242\n".to_string(),
        };

        assert_eq!(pane_pid(&runner, "%1"), Some(4242));
    }

    #[test]
    fn pane_pid_rejects_invalid_display_message_value() {
        let runner = FakeRunner {
            response: "not-a-pid\n".to_string(),
        };

        assert_eq!(pane_pid(&runner, "%1"), None);
    }

    #[test]
    fn pane_cursor_y_parses_zero_based_viewport_row() {
        let runner = FakeRunner {
            response: "47\n".to_string(),
        };

        assert_eq!(pane_cursor_y(&runner, "%1"), Some(47));
    }

    #[test]
    fn display_message_value_nonempty_trims_and_filters_blank_values() {
        let runner = FakeRunner {
            response: " agent-doc \n".to_string(),
        };
        assert_eq!(
            display_message_value_nonempty(&runner, Some("%1"), "#{window_name}"),
            Some("agent-doc".to_string())
        );

        let blank = FakeRunner {
            response: " \n".to_string(),
        };
        assert_eq!(
            display_message_value_nonempty(&blank, Some("%1"), "#{window_name}"),
            None
        );
    }

    #[test]
    fn show_message_accepts_notification_command_runner() {
        let runner = FakeRunner {
            response: String::new(),
        };

        show_message(&runner, "%1", "3000", "claimed").unwrap();
    }

    #[test]
    fn pane_identity_helpers_filter_blank_display_values() {
        let runner = FakeRunner {
            response: "%42\n".to_string(),
        };
        assert_eq!(current_pane_id(&runner), Ok("%42".to_string()));
        assert_eq!(target_pane_id(&runner, "test"), Some("%42".to_string()));
        assert_eq!(target_window_id(&runner, "test"), Some("%42".to_string()));

        let blank = FakeRunner {
            response: "\n".to_string(),
        };
        assert_eq!(current_pane_id(&blank), Err(TmuxIoError::EmptyCurrentPane));
        assert_eq!(target_window_id(&blank, "test"), None);
    }

    #[test]
    fn current_pane_query_preserves_binary_and_protocol_failure() {
        let runner = ErrorRunner {
            error: TmuxIoError::Failed {
                binary: "/usr/bin/tmux".to_string(),
                code: Some(1),
                stderr: "protocol version mismatch".to_string(),
            },
        };
        let error = current_pane_id(&runner).unwrap_err();
        assert_eq!(
            error.to_string(),
            "/usr/bin/tmux command failed with status Some(1): protocol version mismatch"
        );
    }

    #[test]
    fn logical_pane_override_is_nested_and_restored() {
        let runner = FakeRunner {
            response: "%ambient\n".to_string(),
        };

        with_current_pane_id_override("%actor-1", || {
            assert_eq!(
                current_pane_id_from_env_or_tmux(&runner),
                Ok("%actor-1".to_string())
            );
            with_current_pane_id_override("%actor-2", || {
                assert_eq!(
                    current_pane_id_from_env_or_tmux(&runner),
                    Ok("%actor-2".to_string())
                );
            });
            assert_eq!(
                current_pane_id_from_env_or_tmux(&runner),
                Ok("%actor-1".to_string())
            );
        });

        assert_eq!(current_pane_id_override(), None);
    }

    struct PaneContextRunner;

    impl TmuxCommandRunner for PaneContextRunner {
        fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
            if command.args().iter().any(|arg| arg == "%stale") {
                return Ok(String::new());
            }
            if command.args().iter().any(|arg| arg == "%dead") {
                return Ok("%dead\t1\n".to_string());
            }
            if command.args().iter().any(|arg| arg == "%live") {
                return Ok("%live\t0\n".to_string());
            }
            Ok("%replacement\n".to_string())
        }
    }

    #[test]
    fn stale_or_dead_environment_pane_falls_back_to_current_tmux_context() {
        let runner = PaneContextRunner;

        assert_eq!(
            current_pane_id_from_candidate_or_tmux(&runner, Some("%stale".to_string())),
            Ok("%replacement".to_string())
        );
        assert_eq!(
            current_pane_id_from_candidate_or_tmux(&runner, Some("%dead".to_string())),
            Ok("%replacement".to_string())
        );
        assert_eq!(
            current_pane_id_from_candidate_or_tmux(&runner, Some("%live".to_string())),
            Ok("%live".to_string())
        );
    }

    #[test]
    fn environment_only_pane_resolution_never_needs_an_ambient_tmux_query() {
        with_current_pane_id_override("%actor", || {
            assert_eq!(current_pane_id_from_env(), Some("%actor".to_string()));
        });
    }

    #[test]
    fn logical_pane_override_is_cleared_after_panic() {
        let result = std::panic::catch_unwind(|| {
            with_current_pane_id_override("%actor", || panic!("effect failed"));
        });

        assert!(result.is_err());
        assert_eq!(current_pane_id_override(), None);
    }

    #[test]
    fn capture_pane_with_ansi_runs_capture_command() {
        let runner = RecordingRunner::new();

        capture_pane_with_ansi(&runner, "%1").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["capture-pane", "-t", "%1", "-p", "-e"]]
        );
    }

    #[test]
    fn capture_pane_runs_plain_capture_command() {
        let runner = RecordingRunner::new();

        capture_pane(&runner, "%1").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["capture-pane", "-p", "-t", "%1"]]
        );
    }

    #[test]
    fn list_windows_runs_targeted_window_listing_command() {
        let runner = RecordingRunner::new();

        list_windows(&runner, Some("dev:"), "#{window_id}").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["list-windows", "-t", "dev:", "-F", "#{window_id}"]]
        );
    }

    #[test]
    fn has_window_named_matches_trimmed_window_names() {
        let runner = FakeRunner {
            response: "shell\n agent-doc \nlogs\n".to_string(),
        };

        assert!(has_window_named(&runner, "dev:", "agent-doc"));
        assert!(!has_window_named(&runner, "dev:", "missing"));
    }

    #[test]
    fn list_panes_runs_targeted_pane_listing_command() {
        let runner = RecordingRunner::new();

        list_panes(&runner, Some("@1"), "#{pane_id}").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["list-panes", "-t", "@1", "-F", "#{pane_id}"]]
        );
    }

    #[test]
    fn pane_by_position_selects_from_current_window_geometry() {
        let runner = FakeRunner {
            response: "%left 0 0 80 24\n%right 120 0 80 24\n".to_string(),
        };

        assert_eq!(pane_by_position(&runner, "left").unwrap(), "%left");
        assert_eq!(pane_by_position(&runner, "right").unwrap(), "%right");
    }

    #[test]
    fn pane_by_position_in_window_queries_targeted_geometry() {
        let runner = RecordingRunner {
            commands: RefCell::new(Vec::new()),
            response: "%top 0 0 160 12\n%low 0 12 160 36\n".to_string(),
        };

        assert_eq!(
            pane_by_position_in_window(&runner, "bottom", "@1").unwrap(),
            "%low"
        );
        assert_eq!(
            runner.commands(),
            vec![vec![
                "list-panes",
                "-t",
                "@1",
                "-F",
                agent_doc_tmux::TMUX_PANE_GEOMETRY_FORMAT,
            ]]
        );
    }

    #[test]
    fn list_panes_all_runs_all_pane_listing_command() {
        let runner = RecordingRunner::new();

        list_panes_all(&runner, "#{pane_id}").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["list-panes", "-a", "-F", "#{pane_id}"]]
        );
    }

    #[test]
    fn list_windows_all_runs_all_window_listing_command() {
        let runner = RecordingRunner::new();

        list_windows_all(&runner, "#{window_id}").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["list-windows", "-a", "-F", "#{window_id}"]]
        );
    }

    #[test]
    fn new_window_in_cwd_runs_named_window_command() {
        let runner = RecordingRunner::new();

        new_window_in_cwd(&runner, "/repo", "agent-doc", "agent-doc start plan.md").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec![
                "new-window",
                "-c",
                "/repo",
                "-n",
                "agent-doc",
                "agent-doc start plan.md"
            ]]
        );
    }

    #[test]
    fn kill_pane_runs_targeted_pane_kill_command() {
        let runner = RecordingRunner::new();

        kill_pane(&runner, "%7").unwrap();

        assert_eq!(runner.commands(), vec![vec!["kill-pane", "-t", "%7"]]);
    }

    #[test]
    fn kill_window_runs_targeted_window_kill_command() {
        let runner = RecordingRunner::new();

        kill_window(&runner, "@9").unwrap();

        assert_eq!(runner.commands(), vec![vec!["kill-window", "-t", "@9"]]);
    }

    #[test]
    fn launch_command_in_pane_at_uses_the_callers_directory_and_exit() {
        let runner = RecordingRunner::new();

        launch_command_in_pane_at(
            &runner,
            "%5",
            Path::new("/wt/task-0"),
            "claude -p",
            PaneLaunchExit::EndWithCommand,
        )
        .unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec![
                "respawn-pane",
                "-k",
                "-t",
                "%5",
                "-c",
                "/wt/task-0",
                "/bin/sh",
                "-c",
                "set -m 2>/dev/null; claude -p",
            ]],
            "no directory read and no typing: one respawn in the caller's directory"
        );
    }

    #[test]
    fn launch_command_in_pane_respawns_the_pane_in_its_directory_instead_of_typing() {
        let runner = RecordingRunner {
            commands: RefCell::new(Vec::new()),
            response: "/repo\n".to_string(),
        };

        launch_command_in_pane(&runner, "%4", "/bin/agent-doc start plan.md").unwrap();

        let commands = runner.commands();
        assert_eq!(
            commands,
            vec![
                vec!["display-message", "-p", "-t", "%4", "#{pane_current_path}"],
                vec![
                    "respawn-pane",
                    "-k",
                    "-t",
                    "%4",
                    "-c",
                    "/repo",
                    "/bin/sh",
                    "-c",
                    "set -m 2>/dev/null; trap : INT; /bin/agent-doc start plan.md; exec \"${SHELL:-/bin/sh}\"",
                ],
            ]
        );
        assert!(
            commands.iter().all(|args| args[0] != "send-keys"),
            "a launch never types into the pane: {commands:?}"
        );
    }

    #[test]
    fn respawn_pane_runs_targeted_respawn_command() {
        let runner = RecordingRunner::new();

        respawn_pane(&runner, "%4", "exec agent-doc start file.md").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec![
                "respawn-pane",
                "-k",
                "-t",
                "%4",
                "exec agent-doc start file.md"
            ]]
        );
    }

    #[test]
    fn rename_window_runs_targeted_rename_command() {
        let runner = RecordingRunner::new();

        rename_window(&runner, "@2", "agent-doc").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["rename-window", "-t", "@2", "agent-doc"]]
        );
    }

    #[test]
    fn resize_window_height_runs_targeted_resize_command() {
        let runner = RecordingRunner::new();

        resize_window_height(&runner, "@2", "1000").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["resize-window", "-t", "@2", "-y", "1000"]]
        );
    }

    #[test]
    fn release_window_size_pin_unsets_without_resize_window_adjust() {
        let runner = RecordingRunner::new();

        release_window_size_pin(&runner, "@2").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["set-option", "-w", "-u", "-t", "@2", "window-size"]]
        );
    }

    #[test]
    fn restore_window_size_after_staging_uses_default_height_without_adjust() {
        let runner = RecordingRunner {
            commands: RefCell::new(Vec::new()),
            response: "80x24\n".to_string(),
        };

        restore_window_size_after_staging(&runner, "@2").unwrap();

        assert_eq!(
            runner.commands(),
            vec![
                vec!["show-options", "-gv", "default-size"],
                vec!["resize-window", "-t", "@2", "-y", "24"],
                vec!["set-option", "-w", "-u", "-t", "@2", "window-size"],
            ]
        );
    }

    #[test]
    fn gh244_local_window_size_option_and_client_viewports_parse_tmux_output() {
        let pinned = FakeRunner {
            response: "manual\n".to_string(),
        };
        assert_eq!(
            local_window_size_option(&pinned, "@2").as_deref(),
            Some("manual")
        );
        let unset = FakeRunner {
            response: "\n".to_string(),
        };
        assert_eq!(local_window_size_option(&unset, "@2"), None);

        let clients = FakeRunner {
            response: "244 20 on 0\n".to_string(),
        };
        assert_eq!(
            list_attached_client_viewports(&clients, "0")
                .iter()
                .map(agent_doc_tmux::AttachedClientViewport::window_area)
                .collect::<Vec<_>>(),
            vec![(244, 19)]
        );
    }

    #[test]
    fn swap_window_runs_targeted_swap_command() {
        let runner = RecordingRunner::new();

        swap_window(&runner, "@2", "@9").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["swap-window", "-s", "@2", "-t", "@9"]]
        );
    }

    #[test]
    fn send_key_runs_single_named_key_command() {
        let runner = RecordingRunner::new();

        send_key(&runner, "%1", "Enter").unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["send-keys", "-t", "%1", "Enter"]]
        );
    }

    #[test]
    fn send_key_logged_runs_single_named_key_command() {
        let runner = RecordingRunner::new();

        send_key_logged(
            &runner,
            "%1",
            "Enter",
            input_diag::InputDiagSink::new(None, |_file, _message| {}),
            "test.send_key",
        )
        .unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["send-keys", "-t", "%1", "Enter"]]
        );
    }

    #[test]
    fn send_submitted_text_with_profile_uses_single_command_without_split_delay() {
        let runner = RecordingRunner::new();

        send_submitted_text_with_profile(
            &runner,
            "%1",
            "agent-doc plan.md\n",
            TmuxSubmitProfile::new(),
        )
        .unwrap();

        assert_eq!(
            runner.commands(),
            vec![vec!["send-keys", "-t", "%1", "agent-doc plan.md", "Enter"]]
        );
    }

    #[test]
    fn send_submitted_text_for_claude_uses_split_submit_profile() {
        let runner = RecordingRunner::new();

        send_submitted_text_for_harness_logged(
            &runner,
            "%1",
            "agent-doc plan.md\n",
            "claude",
            input_diag::InputDiagSink::new(None, |_file, _message| {}),
            "test.submit",
        )
        .unwrap();

        assert_eq!(
            runner.commands(),
            vec![
                vec!["send-keys", "-t", "%1", "agent-doc plan.md"],
                vec!["send-keys", "-t", "%1", "Enter"],
            ]
        );
    }

    #[test]
    fn send_submitted_text_with_profile_splits_text_and_submit_key_when_requested() {
        let runner = RecordingRunner::new();

        send_submitted_text_with_profile(
            &runner,
            "%1",
            "/new\n",
            TmuxSubmitProfile::with_split_text_submit_delay(1),
        )
        .unwrap();

        assert_eq!(
            runner.commands(),
            vec![
                vec!["send-keys", "-t", "%1", "/new"],
                vec!["send-keys", "-t", "%1", "Enter"],
            ]
        );
    }

    #[test]
    fn bracketed_paste_submits_the_diff_as_one_draft() {
        struct ReadingRunner {
            loaded: RefCell<String>,
            commands: RefCell<Vec<Vec<String>>>,
        }
        impl TmuxCommandRunner for ReadingRunner {
            fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
                if command.args().first().map(String::as_str) == Some("load-buffer") {
                    let path = command.args().last().expect("buffer path");
                    *self.loaded.borrow_mut() = fs::read_to_string(path).expect("paste file");
                }
                self.commands.borrow_mut().push(command.args().to_vec());
                Ok(String::new())
            }
        }
        let runner = ReadingRunner {
            loaded: RefCell::new(String::new()),
            commands: RefCell::new(Vec::new()),
        };
        let diff = "--- snapshot\n+++ document\n@@ -1 +1 @@\n-old\n+new steering\n";
        paste_bracketed_text_and_submit(&runner, "%9", diff, std::time::Duration::ZERO).unwrap();
        assert_eq!(runner.loaded.borrow().as_str(), diff.trim_end());
        let commands = runner.commands.borrow().clone();
        assert_eq!(commands.len(), 3, "{commands:?}");
        assert_eq!(commands[0][0], "load-buffer");
        assert_eq!(
            commands[1].as_slice(),
            [
                "paste-buffer",
                "-p",
                "-r",
                "-d",
                "-b",
                commands[0][2].as_str(),
                "-t",
                "%9"
            ]
        );
        assert_eq!(commands[2].as_slice(), ["send-keys", "-t", "%9", "Enter"]);
        assert!(
            !runner.loaded.borrow().contains("agent-doc "),
            "the paste is the diff, not a second trigger"
        );
    }

    #[test]
    fn bracketed_paste_without_submit_does_not_send_enter() {
        struct ReadingRunner {
            commands: RefCell<Vec<Vec<String>>>,
        }
        impl TmuxCommandRunner for ReadingRunner {
            fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
                self.commands.borrow_mut().push(command.args().to_vec());
                Ok(String::new())
            }
        }
        let runner = ReadingRunner {
            commands: RefCell::new(Vec::new()),
        };
        paste_bracketed_text(&runner, "%9", "keep this draft\n").unwrap();
        let commands = runner.commands.borrow().clone();
        assert_eq!(commands.len(), 2, "{commands:?}");
        assert_eq!(commands[0][0], "load-buffer");
        assert_eq!(commands[1][0], "paste-buffer");
        assert!(
            commands
                .iter()
                .all(|args| args.first().map(String::as_str) != Some("send-keys")),
            "{commands:?}"
        );
    }
}
