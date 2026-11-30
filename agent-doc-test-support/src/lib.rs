//! Shared test-only helpers for agent-doc crates that need process-global
//! locks, temporary git documents, and fake editor IPC listeners.

use parking_lot::MutexGuard;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

thread_local! {
    static PROCESS_GLOBAL_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// RAII guard for the process-global test lock. Reentrant within a thread: a
/// nested `env_lock()` returns a guard that holds no inner `MutexGuard`, so the
/// outer guard owns the actual lock for the whole nesting.
pub struct ProcessGlobalLockGuard {
    _guard: Option<MutexGuard<'static, ()>>,
}

impl Drop for ProcessGlobalLockGuard {
    fn drop(&mut self) {
        PROCESS_GLOBAL_LOCK_DEPTH.with(|depth| {
            let current = depth.get();
            debug_assert!(current > 0, "process-global test lock depth underflow");
            depth.set(current.saturating_sub(1));
        });
    }
}

/// Acquire the process-global env lock, serializing env-mutating tests within
/// this crate's test binary. Reentrant on the same thread.
pub fn env_lock() -> ProcessGlobalLockGuard {
    let already_held = PROCESS_GLOBAL_LOCK_DEPTH.with(|depth| {
        let current = depth.get();
        depth.set(current + 1);
        current > 0
    });
    if already_held {
        return ProcessGlobalLockGuard { _guard: None };
    }

    let guard = agent_doc_harness::prompt_source::TEST_ENV_LOCK.lock();
    ProcessGlobalLockGuard {
        _guard: Some(guard),
    }
}

static TMUX_START_MUTEX: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static TMUX_INJECT_MUTEX: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static ROUTE_BIN_ENV_MUTEX: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

pub fn tmux_start_lock() -> parking_lot::MutexGuard<'static, ()> {
    TMUX_START_MUTEX.lock()
}

pub fn tmux_inject_lock() -> parking_lot::MutexGuard<'static, ()> {
    TMUX_INJECT_MUTEX.lock()
}

pub fn route_bin_env_lock() -> parking_lot::MutexGuard<'static, ()> {
    ROUTE_BIN_ENV_MUTEX.lock()
}

/// `#installworktreecontrollers`: RAII teardown for a test fixture that spawns a
/// project controller.
///
/// A launched `agent-doc controller serve` is detached on purpose (it must
/// outlive the CLI invocation that launched it), so nothing in the fixture owns
/// it. Declare this guard AFTER the fixture's `TempDir` so it drops first —
/// including while a failed assertion unwinds — and it terminates every
/// controller whose `--project-root` lies under `root`: `SIGTERM`, a short grace
/// for the serve loop to remove its socket, then `SIGKILL` for anything left.
pub struct ProjectControllerReaper {
    root: PathBuf,
}

impl ProjectControllerReaper {
    pub fn under(root: &Path) -> Self {
        Self {
            root: canonical_or_raw(root),
        }
    }

    /// Controller PIDs serving a project root under this guard's root, one per
    /// controller: a forked-but-not-exec'd child carries its controller's
    /// command line verbatim (dash forks before every external command), so it
    /// is the same controller image, not a second controller (#reaperciflake).
    pub fn controller_pids(&self) -> Vec<u32> {
        self.matching_pids()
            .into_iter()
            .filter(|pid| !agent_doc_controller_io::process::is_unexeced_fork_of_parent(*pid))
            .collect()
    }

    /// Every process whose command line serves a project root under this
    /// guard's root, fork images included.
    fn matching_pids(&self) -> Vec<u32> {
        let own_pid = std::process::id();
        agent_doc_controller_io::process::process_pids()
            .into_iter()
            .filter(|pid| *pid != own_pid)
            .filter(|pid| {
                agent_doc_controller_io::process::controller_serve_project_root(*pid).is_some_and(
                    |root| {
                        root.starts_with(&self.root)
                            || canonical_or_raw(&root).starts_with(&self.root)
                    },
                )
            })
            .collect()
    }

    /// Terminate every controller under the root, and any fork image of one;
    /// returns how many processes were found.
    pub fn reap(&self) -> usize {
        use agent_doc_controller_io::process::{ProcessSignal, send_signal};
        let pids = self.matching_pids();
        for pid in &pids {
            send_signal(*pid, ProcessSignal::Term);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && pids.iter().any(|pid| process_is_alive(*pid)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        for pid in &pids {
            if process_is_alive(*pid) {
                send_signal(*pid, ProcessSignal::Kill);
            }
        }
        pids.len()
    }
}

impl Drop for ProjectControllerReaper {
    fn drop(&mut self) {
        self.reap();
    }
}

/// Alive and not a zombie awaiting its parent's `wait`.
fn process_is_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state != "Z" && state != "X"),
        Err(_) => false,
    }
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub struct ScopedCurrentDir {
    prev_cwd: PathBuf,
    _env_guard: ProcessGlobalLockGuard,
}

impl ScopedCurrentDir {
    pub fn set(path: &Path) -> Self {
        let env_guard = env_lock();
        let prev_cwd = std::env::current_dir().unwrap_or_else(|_| path.to_path_buf());
        std::env::set_current_dir(path).unwrap();
        Self {
            prev_cwd,
            _env_guard: env_guard,
        }
    }
}

impl Drop for ScopedCurrentDir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev_cwd);
    }
}

/// Stage an exact harness terminal receipt after a test's unanswered cycle.
pub fn record_fixture_harness_turn_end(file: &Path, ended_at: u64) {
    use agent_doc_controller::actor::{ActorLastTransition, ActorRecord, ActorState};
    use agent_doc_controller_io::project_controller::{load_actor_record, store_actor_record};

    let file = file.canonicalize().unwrap();
    let root = agent_doc_project_root_io::project_root_containing(&file).unwrap();
    let document_id = file.to_string_lossy().into_owned();
    let record = load_actor_record(&root, &document_id)
        .unwrap()
        .unwrap_or_else(|| {
            store_actor_record(
                &root,
                None,
                &ActorRecord {
                    document_id,
                    session_id: "fixture-harness".into(),
                    generation: 1,
                    pane_id: "%471".into(),
                    window_id: "@471".into(),
                    harness: "codex".into(),
                    state: ActorState::Ready,
                    last_transition: ActorLastTransition {
                        caller: "test".into(),
                        reason: "harness turn ended".into(),
                        timestamp: ended_at,
                        prior_generation: 0,
                        new_generation: 1,
                    },
                },
            )
            .unwrap()
        });
    agent_doc_turn_status_io::record_harness_turn_end_at(
        &root,
        &record.pane_id,
        ended_at,
        "interrupt",
    )
    .unwrap();
}

pub fn test_registry_entry(pane: &str, file: &str, cwd: &Path) -> tmux_router::RegistryEntry {
    tmux_router::RegistryEntry {
        pane: pane.to_string(),
        pid: 1234,
        cwd: cwd.to_string_lossy().to_string(),
        started: "2026-01-01T00:00:00Z".to_string(),
        session_id: "test-session".to_string(),
        file: file.to_string(),
        window: "@1".to_string(),
        supervisor_instance_id: String::new(),
    }
}

pub fn wait_for_pane_contains(
    iso: &tmux_router::IsolatedTmux,
    pane: &str,
    needle: &str,
    timeout: Duration,
) -> String {
    let start = Instant::now();
    let poll = Duration::from_millis(100);
    let mut last = String::new();
    while start.elapsed() < timeout {
        last = agent_doc_tmux_io::capture_pane(iso, pane).unwrap_or_default();
        if last.contains(needle) {
            return last;
        }
        std::thread::sleep(poll);
    }
    last
}

pub fn pane_capture_contains_wrapped(capture: &str, needle: &str) -> bool {
    capture.contains(needle) || capture.replace(['\r', '\n'], "").contains(needle)
}

pub fn send_keys_with_retry(iso: &tmux_router::IsolatedTmux, pane: &str, text: &str) {
    let start = Instant::now();
    let timeout = Duration::from_secs(3);
    let poll = Duration::from_millis(100);
    let mut last_err = None;

    while start.elapsed() < timeout {
        match iso.send_keys(pane, text) {
            Ok(()) => return,
            Err(err) => last_err = Some(err.to_string()),
        }
        std::thread::sleep(poll);
    }

    panic!(
        "failed to send keys to pane {} after {:.1}s: {}",
        pane,
        start.elapsed().as_secs_f64(),
        last_err.unwrap_or_else(|| "unknown error".to_string())
    );
}

pub fn pane_current_command(iso: &tmux_router::IsolatedTmux, pane: &str) -> Option<String> {
    agent_doc_tmux_io::target_current_command(iso, pane)
}

pub fn publish_editor_text_via_crdt_relay(file: &Path, editor_id: &str, content: &str) {
    publish_editor_text_via_crdt_relay_with_save_delay(
        file,
        editor_id,
        content,
        std::time::Duration::ZERO,
    );
}

/// Publish editor text while holding the editor-native save behind a deliberate
/// delay. This models the independent visible-projection and durable-save edges
/// so integration tests can prove secondary effects wait for both.
pub fn publish_editor_text_via_crdt_relay_with_save_delay(
    file: &Path,
    editor_id: &str,
    content: &str,
    native_save_delay: std::time::Duration,
) {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    register_embedded_relay_route(&canonical);
    seed_reliable_sync_editor_registration(
        &canonical,
        editor_id,
        &["operator_text_authority_v1", "lazily_transport_receipts_v1"],
    );
    let canonical_key = canonical.to_string_lossy().to_string();
    let identity = format!("{editor_id}:{canonical_key}");
    let (client_id, bootstrap) =
        agent_doc_crdt_relay_io::register_replica_for_file(&canonical, &identity)
            .expect("test editor should register through CRDT relay")
            .expect("test editor should be attached under Lazily authority");
    let replica = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap)
        .expect("test editor should decode relay bootstrap");
    let replica_text = replica.text();
    replica.apply_local_edit(0, replica_text.len() as u32, content);
    agent_doc_crdt_relay_io::relay_replica_update_for_file(
        &canonical,
        &identity,
        &replica.encode_state(),
    )
    .expect("test editor should publish through CRDT relay")
    .expect("test editor relay update should be accepted under Lazily authority");
    let _ = spawn_crdt_delivery_pump(canonical, identity, replica, native_save_delay);
}

/// Run the editor half of CRDT delivery for integration fixtures that model a
/// live replica. The worker applies each remote delta before acknowledging it,
/// matching the production plugin contract closely enough for write-through
/// tests to exercise real delivery backpressure instead of a fake instant ACK.
pub fn start_crdt_delivery_pump(file: &Path, identity: &str) -> std::thread::JoinHandle<()> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let (client_id, bootstrap) =
        agent_doc_crdt_relay_io::register_replica_for_file(&canonical, identity)
            .expect("test editor delivery pump should register through CRDT relay")
            .expect("test editor delivery pump should remain attached");
    let replica = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap)
        .expect("test editor delivery pump should decode relay bootstrap");
    spawn_crdt_delivery_pump(
        canonical,
        identity.to_string(),
        replica,
        std::time::Duration::ZERO,
    )
}

fn spawn_crdt_delivery_pump(
    canonical: std::path::PathBuf,
    identity: String,
    replica: agent_doc_merge::crdt_sync::ReplicaState,
    native_save_delay: std::time::Duration,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline && canonical.exists() {
            match agent_doc_crdt_relay_io::pull_replica_updates_for_file(&canonical, &identity) {
                Ok(Some(pull)) => {
                    for update in pull.updates {
                        if let Err(err) = replica.apply_update(&update.update) {
                            eprintln!(
                                "test CRDT delivery pump failed to apply {}: {err:#}",
                                canonical.display()
                            );
                            return;
                        }
                        let visible_hash = agent_doc_hash::content_hash(&replica.text());
                        match agent_doc_crdt_relay_io::observe_replica_projection_for_file(
                            &canonical,
                            &identity,
                            &visible_hash,
                        ) {
                            Ok(Some(true)) => {}
                            Ok(result) => {
                                eprintln!(
                                    "test CRDT delivery pump projection did not settle {}: result={result:?} visible_hash={} expected_hash={}",
                                    canonical.display(),
                                    visible_hash,
                                    update.expected_content_hash,
                                );
                                return;
                            }
                            Err(err) => {
                                eprintln!(
                                    "test CRDT delivery pump failed to project visible state for {}: {err:#}",
                                    canonical.display()
                                );
                                return;
                            }
                        }
                        // Model the editor's native save as a separate step
                        // after visible-state projection. Production settlement must still
                        // observe the exact disk projection and revalidate the
                        // canonical editor version before it can commit.
                        std::thread::sleep(native_save_delay);
                        if let Err(err) = std::fs::write(&canonical, replica.text()) {
                            eprintln!(
                                "test CRDT delivery pump failed to save {}: {err:#}",
                                canonical.display()
                            );
                            return;
                        }
                    }
                }
                Ok(None) => return,
                Err(err) => {
                    eprintln!(
                        "test CRDT delivery pump failed to pull {}: {err:#}",
                        canonical.display()
                    );
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    })
}

fn register_embedded_relay_route(file: &Path) {
    let _ = agent_doc_crdt_relay_io::seed_embedded_relay_for_file(file);
}

pub fn wait_for_shell(iso: &tmux_router::IsolatedTmux, pane: &str, timeout: Duration) -> bool {
    const IDLE_SHELLS: &[&str] = &["zsh", "bash", "sh", "fish"];
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(cmd) = pane_current_command(iso, pane)
            && IDLE_SHELLS.contains(&cmd.as_str())
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Create a mock agent script: blocks for delay, then prints a prompt on its own line.
/// Uses `cat` to keep the process alive after showing the prompt.
pub fn mock_agent_script(delay_ms: u64) -> String {
    format!(
        r#"exec /bin/sh -c 'printf "Starting agent...\n"; sleep {}; printf "❯ \n"; cat'"#,
        delay_ms as f64 / 1000.0
    )
}

fn write_executable_script(base: &Path, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let bin_dir = base.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let script = bin_dir.join(name);
    std::fs::write(&script, content).unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    script
}

pub fn write_mock_registered_agent_doc(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc",
        "#!/bin/sh\nprintf \"> \\n\"\nwhile IFS= read -r CMD; do\n  [ -z \"$CMD\" ] && continue\n  printf 'GOT:%s\\n' \"$CMD\"\ndone\n",
    )
}

pub fn write_mock_registered_agent_doc_with_prefix(
    base: &Path,
    name: &str,
    prefix: &str,
) -> PathBuf {
    write_executable_script(
        base,
        name,
        format!(
            "#!/bin/sh\nprintf \"> \\n\"\nwhile IFS= read -r CMD; do\n  printf '{prefix}:%s\\n' \"$CMD\"\ndone\n",
        ),
    )
}

pub fn write_mock_registered_agent_doc_extra_line_detector(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-extra-line-detector",
        "#!/bin/bash\nprintf \"> \\n\"\nIFS= read -r CMD || exit 0\nprintf 'GOT:%s\\n' \"$CMD\"\nif IFS= read -r -t 0.5 EXTRA; then\n  printf 'EXTRA:%s\\n' \"$EXTRA\"\nfi\ncat\n",
    )
}

pub fn write_mock_busy_registered_agent_doc(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-busy",
        "#!/bin/sh\nprintf 'Working...\\n'\nwhile IFS= read -r CMD; do\n  printf 'EARLY:%s\\n' \"$CMD\"\ndone\n",
    )
}

pub fn write_mock_active_codex_turn_registered_agent_doc(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-active-codex-turn",
        "#!/bin/sh\nprintf 'Working...\\n'\ni=0\nwhile [ \"$i\" -lt 20 ]; do\n  printf 'Working (1m 34s - esc to interrupt)\\n'\n  i=$((i + 1))\ndone\nprintf '\\n> Write tests for @filename\\ngpt-5 high - ~/work/btakita/agent-loop - Context 41%% used\\n'\nwhile IFS= read -r CMD; do\n  printf 'EARLY:%s\\n' \"$CMD\"\ndone\n",
    )
}

pub fn write_mock_busy_registered_agent_doc_ignores_interrupt(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-busy-ignore-int",
        "#!/bin/sh\ntrap '' INT\nprintf 'Working...\\n'\nwhile IFS= read -r CMD; do\n  printf 'EARLY:%s\\n' \"$CMD\"\ndone\n",
    )
}

pub fn write_mock_busy_opencode_recovers_on_escape(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-busy-opencode",
        r#"#!/bin/bash
trap '' INT
cleanup() { stty sane 2>/dev/null || true; }
trap cleanup EXIT
stty -echo -icanon min 1 time 0
printf '⬝⬝■■■■■■  esc interrupt\n'
while IFS= read -r -n1 ch; do
  stty sane
  printf '> \n'
  while IFS= read -r CMD; do
    printf 'GOT:%s\n' "$CMD"
  done
  exit 0
done
"#,
    )
}

pub fn write_mock_busy_registered_agent_doc_cancels_history_search(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-cancels-history-search",
        r#"#!/bin/bash
trap '' INT
cleanup() { stty sane 2>/dev/null || true; }
trap cleanup EXIT
stty -echo -icanon -isig min 1 time 0
printf 'Working...\n'
printf 'reverse-i-search: notes enter accept · esc cancel\n'
while IFS= read -r -n1 ch; do
  if [[ "$ch" == $'\a' ]]; then
    printf 'UNEXPECTED:Ctrl+G\n'
  fi
  if [[ "$ch" == $'\e' ]]; then
    printf 'CANCELLED:Escape\n'
    printf '› \n'
    printf 'gpt-5.4 high · ~/work/sample-app · Context 0%% used\n'
    while IFS= read -r -n1 ch; do
      printf 'UNEXPECTED:input after history search\n'
    done
    exit 0
  fi
done
"#,
    )
}

pub fn write_mock_start_agent_doc(base: &Path) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-start",
        "#!/bin/sh\nprintf 'Starting agent...\\n'\nprintf '> \\n'\nwhile IFS= read -r CMD; do\n  printf 'GOT:%s\\n' \"$CMD\"\ndone\n",
    )
}

pub fn write_mock_delayed_start_agent_doc(base: &Path, delay_secs: u64) -> PathBuf {
    write_executable_script(
        base,
        "agent-doc-start-delayed",
        format!(
            "#!/bin/sh\nsleep {}\nprintf 'Starting agent...\\n'\nprintf '> \\n'\nwhile IFS= read -r CMD; do\n  printf 'GOT:%s\\n' \"$CMD\"\ndone\n",
            delay_secs
        ),
    )
}

pub fn launch_mock_registered_agent_doc(
    iso: &tmux_router::IsolatedTmux,
    pane: &str,
    script: &Path,
    file: &Path,
) {
    {
        let _tmux_guard = tmux_inject_lock();
        assert!(
            wait_for_shell(iso, pane, Duration::from_secs(5)),
            "shell did not become ready before mock agent launch"
        );
        send_keys_with_retry(
            iso,
            pane,
            &format!("exec {} {}", script.display(), file.display()),
        );
    }
    let launch_command = format!("exec {} {}", script.display(), file.display());
    let content = wait_for_mock_agent_prompt(iso, pane, &launch_command);
    assert!(
        content.lines().any(|line| line.trim() == ">"),
        "mock agent-doc session should present a prompt, got: {content}"
    );
}

pub fn launch_mock_agent_doc_without_file_arg(
    iso: &tmux_router::IsolatedTmux,
    pane: &str,
    script: &Path,
) {
    {
        let _tmux_guard = tmux_inject_lock();
        assert!(
            wait_for_shell(iso, pane, Duration::from_secs(5)),
            "shell did not become ready before mock agent launch"
        );
        send_keys_with_retry(iso, pane, &format!("exec {}", script.display()));
    }
    let launch_command = format!("exec {}", script.display());
    let content = wait_for_mock_agent_prompt(iso, pane, &launch_command);
    assert!(
        content.lines().any(|line| line.trim() == ">"),
        "mock agent-doc session should present a prompt, got: {content}"
    );
}

pub fn wait_for_mock_agent_prompt(
    iso: &tmux_router::IsolatedTmux,
    pane: &str,
    launch_command: &str,
) -> String {
    let start = Instant::now();
    let timeout = Duration::from_secs(20);
    let poll = Duration::from_millis(100);
    let mut last_submit = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut last = String::new();

    while start.elapsed() < timeout {
        last = agent_doc_tmux_io::capture_pane(iso, pane).unwrap_or_default();
        if last.lines().any(|line| line.trim() == ">") {
            return last;
        }
        if last.contains(launch_command) && last_submit.elapsed() >= Duration::from_millis(500) {
            let _ = iso.send_keys_raw(pane, "Enter");
            last_submit = Instant::now();
        }
        std::thread::sleep(poll);
    }

    last
}

pub fn wait_for_process_pid(pattern: &str, timeout: Duration) -> u32 {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(output) = std::process::Command::new("pgrep")
            .args(["-f", pattern])
            .output()
            && output.status.success()
        {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let pid = line.trim();
                if pid.is_empty() {
                    continue;
                }
                if let Ok(parsed) = pid.parse::<u32>() {
                    return parsed;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for process matching pattern: {pattern}");
}

pub fn seed_lazily_editor_registration_default(file: &str) {
    let pid = std::process::id();
    seed_lazily_editor_registration(file, &format!("test-editor-{pid}"));
}

pub fn seed_lazily_editor_registration(file: &str, editor_id: &str) {
    register_embedded_relay_route(Path::new(file));
    seed_reliable_sync_editor_registration(
        Path::new(file),
        editor_id,
        &["operator_text_authority_v1", "lazily_transport_receipts_v1"],
    );
}

/// Model the "phantom editor" state a controller/supervisor recycle leaves
/// behind: an editor genuinely had the document open in Lazily, but after the
/// controller recycled the editor never re-registered its relay replica. The
/// durable Open fact survives, so `editor_attached()` remains true while the recovered hub
/// carries the canonical text with ZERO live replicas (`live_count() == 0`,
/// delivery converged). This is the exact input to `#stale-lease-cp-authority`.
///
/// Registers a live replica, then deregisters it so the hub keeps the canonical
/// but reports zero relay members while Lazily liveness remains open.
pub fn seed_durable_open_zero_live_replica(file: &Path, editor_id: &str) {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    register_embedded_relay_route(&canonical);
    seed_reliable_sync_editor_registration(
        &canonical,
        editor_id,
        &["operator_text_authority_v1", "lazily_transport_receipts_v1"],
    );
    let canonical_key = canonical.to_string_lossy().to_string();
    let identity = format!("{editor_id}:{canonical_key}");
    agent_doc_crdt_relay_io::register_replica_for_file(&canonical, &identity)
        .expect("test editor should register through CRDT relay")
        .expect("test editor should attach under durable reliable-sync authority");
    let removed = agent_doc_crdt_relay_io::deregister_replica_for_file(&canonical, &identity)
        .expect("test editor deregister should succeed");
    assert!(
        removed,
        "deregistering the only live replica should drop the hub mirror to zero live editors"
    );
}

/// Publish one test editor's Open + Register batch through Lazily reliable sync.
///
/// Tests may pass an empty capability list to exercise fail-closed generation
/// gates without fabricating a filesystem live-buffer projection.
pub fn seed_reliable_sync_editor_registration(file: &Path, tag: &str, capabilities: &[&str]) {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    register_embedded_relay_route(&canonical);
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let ops = vec![
        agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
            document_hash: document_hash.clone(),
            pid: std::process::id().into(),
            tag: tag.to_string(),
        },
        agent_doc_reliable_sync_io::liveness::LivenessOp::Register(
            agent_doc_reliable_sync_io::liveness::EditorRegistration {
                document_hash: document_hash.clone(),
                pid: std::process::id().into(),
                path: canonical.to_string_lossy().into_owned(),
                editor_id: tag.to_string(),
                editor_kind: "test".to_string(),
                editor_version: "test".to_string(),
                capabilities: capabilities
                    .iter()
                    .map(|capability| (*capability).to_string())
                    .collect(),
                timestamp_ms,
                activation_receipt: None,
            },
        ),
    ];
    agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .restore_liveness(&ops);

    let project_root = canonical
        .ancestors()
        .find(|ancestor| ancestor.join(".agent-doc").is_dir())
        .expect("test document must live under a project .agent-doc directory");
    let state_db = agent_doc_sqlite::state_store::state_db_path(project_root);
    let next_epoch = agent_doc_sqlite::reliable_sync_inbox::load(&state_db)
        .unwrap()
        .cursors
        .into_iter()
        .find(|cursor| cursor.document_hash == document_hash)
        .map_or(1, |cursor| cursor.ack_through.saturating_add(1));
    agent_doc_sqlite::reliable_sync_inbox::record_remote_frame(
        &state_db,
        &document_hash,
        next_epoch,
        Some(&serde_json::to_string(&ops).unwrap()),
    )
    .unwrap();
}

pub fn patch_with_heading(heading: &str) -> agent_doc_template::PatchBlock {
    agent_doc_template::PatchBlock::new("exchange", format!("{heading}\n\nbody line one\n"))
}

pub fn init_repo_with_doc(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(["init", "-q", "--initial-branch=main"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(dir)
        .args(["config", "user.email", "test@example.com"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(dir)
        .args(["config", "user.name", "Test"])
        .status()
        .unwrap();
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::process::Command::new("git")
        .current_dir(dir)
        .args(["add", name])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(dir)
        .args(["commit", "-q", "-m", "seed"])
        .status()
        .unwrap();
    path
}

pub fn drift_baseline() -> String {
    concat!(
        "---\nsession: test\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ do #fix\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- do [#fix]\n",
        "<!-- /agent:queue -->\n",
    )
    .to_string()
}

pub fn drift_content_ours() -> String {
    // baseline + a substantial `### Re:` response (well over the 100-byte
    // stale-drift threshold) so adopting it is a real wedge.
    concat!(
        "---\nsession: test\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ do #fix\n",
        "### Re: do #fix — opus-4-8\n\n",
        "Implemented the fix and verified it end to end. The response body is long\n",
        "enough to clear the stale-snapshot-reset-drift threshold so the wedge shape\n",
        "is genuinely detected by the recovery discriminator under test here.\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- do [#fix]\n",
        "<!-- /agent:queue -->\n",
    )
    .to_string()
}

/// What a [`SimulatedEditorListener`] does with one editor IPC message.
pub enum SimulatedEditorReply {
    /// The editor made `content` visible in `file`: optionally write it to disk,
    /// record its visible-write receipt on the warm controller (strictly), and
    /// acknowledge the patch as applied.
    Visible {
        file: PathBuf,
        patch_id: String,
        content: String,
        write_to_disk: bool,
    },
    /// Reply with this exact response line and record nothing.
    Raw(String),
    /// Send no response (the client reaches its receipt deadline) and record
    /// nothing.
    NoReply,
}

/// A simulated editor socket listener backed by a warm in-process controller
/// (`#flakyreceipthelpers`, the `#visiblewriteloadflake` class).
///
/// The listeners this replaces recorded each visible-write receipt through a
/// controller RPC and dropped the result. With no controller running, that RPC
/// cold-launched a detached `agent-doc controller serve`; under load its
/// startup outlived the client's 6s IPC receipt deadline, so the receipt went
/// silently missing and the code under test took a branch the test did not
/// mean to exercise. Pinned to one core with 64 spinners, 7 of the 8
/// convergence tests using them failed on every run.
///
/// This fixture:
/// - starts the process's warm state actor for the project root before it
///   binds (`ensure_state_actor_for_tests`, shared with the code under test);
/// - records every receipt strictly: a failed record is kept, answered with a
///   rejected receipt instead of a false `applied`, printed when the fixture
///   drops, and fails the test;
/// - asserts on drop that no detached controller was cold-launched;
/// - marks its endpoint known-live, so the client's 6s editor receipt deadline
///   becomes a hang ceiling (`known_live_test_editors`): a slow receipt from an
///   always-answering in-process editor is host load, not absence;
/// - blocks until the socket serves, and on drop stops and joins its listener
///   so no handler outlives the test's temporary root.
pub struct SimulatedEditorListener {
    root: PathBuf,
    known_live_key: PathBuf,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    record_errors: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
}

impl SimulatedEditorListener {
    pub fn start<F>(project_root: &Path, receipt_source: &'static str, on_message: F) -> Self
    where
        F: Fn(&serde_json::Value) -> SimulatedEditorReply + Send + Sync + 'static,
    {
        let root = project_root.to_path_buf();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        agent_doc_controller_io::project_controller::ensure_state_actor_for_tests(&root)
            .expect("the simulated editor needs a warm in-process controller");
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let record_errors = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let root = root.clone();
            let shutdown = std::sync::Arc::clone(&shutdown);
            let record_errors = std::sync::Arc::clone(&record_errors);
            std::thread::spawn(move || {
                let result = agent_doc_ipc_io::start_listener_with_logger_until_ready(
                    &root,
                    move |msg| {
                        let message: serde_json::Value = serde_json::from_str(msg).ok()?;
                        simulated_editor_respond(
                            on_message(&message),
                            receipt_source,
                            &record_errors,
                        )
                    },
                    |_, _| {},
                    shutdown,
                    ready_tx,
                );
                if let Err(err) = result {
                    eprintln!("[test] simulated editor listener stopped: {err:#}");
                }
            })
        };
        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the simulated editor listener must bind its socket");
        let known_live_key = agent_doc_ipc_io::known_live_test_editors::register(&root);
        Self {
            root,
            known_live_key,
            shutdown,
            thread: Some(thread),
            record_errors,
        }
    }
}

fn simulated_editor_respond(
    reply: SimulatedEditorReply,
    receipt_source: &str,
    record_errors: &parking_lot::Mutex<Vec<String>>,
) -> Option<String> {
    let (file, patch_id, content, write_to_disk) = match reply {
        SimulatedEditorReply::Raw(response) => return Some(response),
        SimulatedEditorReply::NoReply => return None,
        SimulatedEditorReply::Visible {
            file,
            patch_id,
            content,
            write_to_disk,
        } => (file, patch_id, content, write_to_disk),
    };
    let started = Instant::now();
    let recorded = (|| -> Result<(), String> {
        if write_to_disk {
            std::fs::write(&file, &content)
                .map_err(|err| format!("write {}: {err}", file.display()))?;
        }
        agent_doc_controller_io::project_controller::record_visible_write_commit_candidate_for_file(
            &file,
            &patch_id,
            &content,
            receipt_source,
        )
        .map(|_| ())
        .map_err(|err| format!("record visible-write receipt for {patch_id}: {err:#}"))
    })();
    eprintln!(
        "[test] simulated editor recorded patch {patch_id} in {}ms",
        started.elapsed().as_millis()
    );
    Some(match recorded {
        Ok(()) => {
            serde_json::json!({"type": "receipt", "status": "applied", "id": patch_id}).to_string()
        }
        Err(err) => {
            record_errors.lock().push(err.clone());
            serde_json::json!({
                "type": "receipt",
                "status": "rejected",
                "id": patch_id,
                "reason": format!("simulated_editor_receipt_unrecorded: {err}"),
            })
            .to_string()
        }
    })
}

impl Drop for SimulatedEditorListener {
    fn drop(&mut self) {
        agent_doc_ipc_io::known_live_test_editors::unregister(&self.known_live_key);
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = agent_doc_ipc_io::wake_listener(&self.root);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let errors = std::mem::take(&mut *self.record_errors.lock());
        for err in &errors {
            eprintln!("[test] simulated editor failed to record a receipt: {err}");
        }
        let log =
            std::fs::read_to_string(self.root.join(".agent-doc/logs/ops.log")).unwrap_or_default();
        let cold_launched = log.contains("controller_detached_child_launched");
        if cold_launched {
            eprintln!("[test] a detached controller was cold-launched:\n{log}");
        }
        if std::thread::panicking() {
            return;
        }
        assert!(
            errors.is_empty(),
            "the simulated editor must record every visible-write receipt: {errors:?}"
        );
        assert!(
            !cold_launched,
            "the simulated editor's receipts must be served by the warm in-process controller, not a cold launch"
        );
    }
}

/// A simulated editor that writes `visible_write_content` to every patched file
/// and records it as that patch's visible-write receipt.
pub fn start_live_prompt_drift_receipt_listener(
    project_root: &Path,
    visible_write_content: String,
) -> SimulatedEditorListener {
    SimulatedEditorListener::start(
        project_root,
        "test_live_prompt_drift_listener",
        move |message| {
            let patch_id = message
                .get("patch_id")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown")
                .to_string();
            match message.get("file").and_then(|value| value.as_str()) {
                Some(file) => SimulatedEditorReply::Visible {
                    file: PathBuf::from(file),
                    patch_id,
                    content: visible_write_content.clone(),
                    write_to_disk: true,
                },
                None => SimulatedEditorReply::Raw(
                    serde_json::json!({"type": "receipt", "status": "applied", "id": patch_id})
                        .to_string(),
                ),
            }
        },
    )
}

pub fn start_receipt_without_content_listener(project_root: &Path) -> std::thread::JoinHandle<()> {
    let root = project_root.to_path_buf();
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    std::thread::spawn(move || {
        let _ = agent_doc_ipc_io::start_listener(&root, move |msg| {
            let v: serde_json::Value = serde_json::from_str(msg).ok()?;
            let patch_id = v
                .get("patch_id")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            Some(
                serde_json::json!({"type": "receipt", "status": "applied", "id": patch_id})
                    .to_string(),
            )
        });
    })
}

pub fn wait_for_live_prompt_drift_listener(project_root: &Path) {
    for _ in 0..100 {
        if agent_doc_ipc_io::is_listener_active(project_root) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("fake socket listener did not start within 1s");
}

pub fn compact_convergence_source() -> String {
    concat!(
        "---\nsession: test\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ do #a\n",
        "### Re: do #a — opus-4-8\n\n",
        "A long historical response body that compaction will archive and replace\n",
        "with a summary marker so the exchange shrinks substantially past the\n",
        "stale-drift threshold and a genuine convergence patch is produced.\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- do [#a]\n",
        "- do [#b]\n",
        "<!-- /agent:queue -->\n",
    )
    .to_string()
}

pub fn compact_convergence_compacted() -> String {
    concat!(
        "---\nsession: test\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "*Compacted. Content archived to `.agent-doc/archives/test.md`*\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- do [#a]\n",
        "- do [#b]\n",
        "<!-- /agent:queue -->\n",
    )
    .to_string()
}

pub fn queue_consume_convergence_source() -> String {
    concat!(
        "---\nsession: test\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ do #fix\n",
        "### Re: do #fix — opus-4-8\n\n",
        "Done.\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- do [#fix]\n",
        "<!-- /agent:queue -->\n",
    )
    .to_string()
}

pub fn queue_consume_convergence_target() -> String {
    concat!(
        "---\nsession: test\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ do #fix\n",
        "### Re: do #fix — opus-4-8\n\n",
        "Done.\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- ~~do [#fix]~~\n",
        "<!-- /agent:queue -->\n",
    )
    .to_string()
}

#[cfg(all(test, target_os = "linux"))]
mod project_controller_reaper_tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    /// A process whose command line is recognized as `agent-doc controller
    /// serve --project-root <root>` (the `sh -c` sentinel shape).
    fn fake_controller(root: &Path) -> Child {
        let child = Command::new("sh")
            .arg("-c")
            .arg("while :; do sleep 1; done")
            .arg("agent-doc")
            .arg("controller")
            .arg("serve")
            .arg("--project-root")
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while agent_doc_controller_io::process::controller_serve_project_root(child.id()).is_none()
        {
            assert!(Instant::now() < deadline, "fake controller never exec'd");
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    }

    /// A fake controller whose shell keeps a forked subshell that never execs:
    /// the fork image carries the controller's command line verbatim, the
    /// persistent form of the window `/bin/sh` = dash opens before every
    /// `sleep` it runs (#reaperciflake). Returns the shell and the fork image.
    fn fake_controller_with_fork_image(root: &Path) -> (Child, u32) {
        let child = Command::new("sh")
            .arg("-c")
            .arg("(while :; do sleep 1; done) & wait")
            .arg("agent-doc")
            .arg("controller")
            .arg("serve")
            .arg("--project-root")
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let fork_image = loop {
            let fork_image = agent_doc_controller_io::process::process_pids()
                .into_iter()
                .find(|pid| {
                    agent_doc_controller_io::process::process_parent_pid(*pid) == Some(child.id())
                        && agent_doc_controller_io::process::controller_serve_project_root(*pid)
                            .is_some()
                });
            if let Some(fork_image) = fork_image {
                break fork_image;
            }
            assert!(Instant::now() < deadline, "fake controller never forked");
            std::thread::sleep(Duration::from_millis(10));
        };
        (child, fork_image)
    }

    fn assert_pid_exits_within(pid: u32, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while process_is_alive(pid) {
            if Instant::now() >= deadline {
                agent_doc_controller_io::process::send_signal(
                    pid,
                    agent_doc_controller_io::process::ProcessSignal::Kill,
                );
                panic!("fork image pid {pid} survived the reaper");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reap `child`, failing (after killing it) when it is still running at the
    /// deadline, so a broken reaper fails the test instead of hanging it.
    fn assert_exits_within(child: &mut Child, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if child.try_wait().unwrap().is_some() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("controller pid {} survived the reaper", child.id());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn reaper_terminates_only_controllers_rooted_under_its_root() {
        let fixture = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut ours = fake_controller(&project);
        let mut theirs = fake_controller(elsewhere.path());
        // Tear the decoy down even when an assertion below fails.
        let _decoy = ProjectControllerReaper::under(elsewhere.path());

        let reaper = ProjectControllerReaper::under(fixture.path());
        assert_eq!(reaper.controller_pids(), vec![ours.id()]);
        drop(reaper);

        assert_exits_within(&mut ours, Duration::from_secs(5));
        assert!(
            theirs.try_wait().unwrap().is_none(),
            "a foreign root's controller survives"
        );
        drop(_decoy);
        assert_exits_within(&mut theirs, Duration::from_secs(5));
    }

    /// A forked-but-not-exec'd child of a controller is the same controller
    /// image, not a second controller: `controller_pids` names the controller
    /// once, and the reaper still terminates the fork image with it.
    #[test]
    fn reaper_counts_a_controller_fork_image_once_and_still_terminates_it() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (mut controller, fork_image) = fake_controller_with_fork_image(&project);

        let reaper = ProjectControllerReaper::under(fixture.path());
        assert_eq!(reaper.controller_pids(), vec![controller.id()]);
        drop(reaper);

        assert_exits_within(&mut controller, Duration::from_secs(5));
        assert_pid_exits_within(fork_image, Duration::from_secs(5));
    }

    /// The fixture's assertion panics; the guard still tears the controller down
    /// while the panic unwinds.
    #[test]
    fn reaper_tears_down_the_controller_when_the_fixture_panics() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut controller = fake_controller(&project);
        let pid = controller.id();
        let outcome = std::panic::catch_unwind(|| {
            let _controllers = ProjectControllerReaper::under(fixture.path());
            panic!("fixture assertion failed");
        });
        assert!(outcome.is_err());
        assert_exits_within(&mut controller, Duration::from_secs(5));
        assert!(!process_is_alive(pid));
    }
}
