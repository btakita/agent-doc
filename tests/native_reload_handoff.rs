#![cfg(target_os = "linux")]

use libloading::{Library, Symbol};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_int};
use std::io::Read as _;
use std::os::fd::FromRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type StartListener =
    unsafe extern "C" fn(*const c_char, extern "C" fn(*const c_char) -> c_int) -> c_int;
type EnqueueLiveness = unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> c_int;
type FlushLiveness = unsafe extern "C" fn(*const c_char, *const c_char) -> i64;
type Quiesce = unsafe extern "C" fn(i64) -> c_int;
type Version = unsafe extern "C" fn() -> *mut c_char;
type FreeString = unsafe extern "C" fn(*mut c_char);
type ReplicaOpen = unsafe extern "C" fn(u64, *const u8, usize) -> c_int;

#[test]
fn native_captured_splice_recovery_preserves_both_cuts_and_refuses_overlap() {
    type Rebase = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> agent_doc_ffi::FfiPatchResult;
    let library = unsafe { Library::new(built_cdylib()) }.unwrap();
    let rebase: Symbol<Rebase> =
        unsafe { library.get(b"agent_doc_rebase_captured_splices\0") }.unwrap();
    let free: Symbol<FreeString> = unsafe { library.get(b"agent_doc_free_string\0") }.unwrap();
    let base = CString::new("answer\nfix bug\n").unwrap();
    let canonical = CString::new("new answer\nanswer\nfix bug\n").unwrap();
    let edits = CString::new(r#"{"edits":[{"offsetCodePoints":11,"deleteCodePoints":3,"insert":"queue"}],"resultingText":"answer\nfix queue\n"}"#).unwrap();
    let result = unsafe { rebase(base.as_ptr(), canonical.as_ptr(), edits.as_ptr()) };
    assert!(result.error.is_null());
    let json: serde_json::Value =
        serde_json::from_str(unsafe { CStr::from_ptr(result.text) }.to_str().unwrap()).unwrap();
    unsafe { free(result.text) };
    assert_eq!(json["resultingText"], "new answer\nanswer\nfix queue\n");
    assert_eq!(json["edits"][0]["offsetCodePoints"], 22);
    let conflicting = CString::new("answer\nfix problem\n").unwrap();
    let refused = unsafe { rebase(base.as_ptr(), conflicting.as_ptr(), edits.as_ptr()) };
    assert!(
        refused.text.is_null(),
        "an overlapping edit must never fall back to either whole buffer"
    );
    assert!(!refused.error.is_null());
    unsafe { free(refused.error) };
}

extern "C" fn accept_message(_message: *const c_char) -> c_int {
    1
}

fn built_cdylib() -> PathBuf {
    let test_exe = std::env::current_exe().expect("current test executable");
    built_cdylib_for(&test_exe)
}

fn built_cdylib_for(test_exe: &Path) -> PathBuf {
    let profile =
        agent_doc_fs::root_ceiling::cargo_test_profile_dir(test_exe).unwrap_or_else(|| {
            panic!(
                "unsupported Cargo test artifact path: {}",
                test_exe.display()
            )
        });
    let library = profile.join("libagent_doc.so");
    assert!(
        library.is_file(),
        "{} is missing; the test target must build --lib before running integration tests",
        library.display()
    );
    library
}

#[test]
fn cdylib_discovery_handles_cargo_test_artifact_layouts() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("debug");
    let library = profile.join("libagent_doc.so");
    std::fs::create_dir_all(profile.join("deps")).unwrap();
    std::fs::write(&library, b"fixture").unwrap();
    std::fs::write(profile.join("deps/libagent_doc.so"), b"dependency copy").unwrap();

    let conventional = profile.join("deps/native_reload_handoff-0123456789abcdef");
    assert_eq!(built_cdylib_for(&conventional), library.clone());

    // Rust 1.100 may place test executables under the package build output
    // instead of `debug/deps`; discovery must not assume or select a hash.
    let structured =
        profile.join("build/agent-doc/0123456789abcdef/out/native_reload_handoff-0123456789abcdef");
    std::fs::create_dir_all(structured.parent().unwrap()).unwrap();
    assert_eq!(built_cdylib_for(&structured), library);
}

fn mapped(path: &Path) -> bool {
    let needle = path.to_string_lossy();
    std::fs::read_to_string("/proc/self/maps")
        .expect("read process maps")
        .lines()
        .any(|line| line.contains(needle.as_ref()))
}

/// Open descriptors of `project`'s `state.db` and its sidecars in this process.
/// Scoped to one project: under `cargo test` other tests share the process.
fn plugin_state_db_fd_count(project: &Path) -> usize {
    let database = project.canonicalize().unwrap().join(".agent-doc/state.db");
    let database = database.to_string_lossy();
    std::fs::read_dir("/proc/self/fd")
        .expect("read process descriptors")
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with(database.as_ref()))
        .count()
}

fn process_thread_names() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .expect("read process threads")
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("comm")).ok())
        .map(|name| name.trim().to_string())
        .collect()
}

fn assert_one_controller_state_inode_generation(project: &Path) {
    let status =
        agent_doc_controller_io::project_controller::status(project).expect("controller status");
    let pid = status.pid.expect("controller pid");
    let mut inodes = BTreeMap::<String, BTreeSet<(u64, u64)>>::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("read controller descriptors")
        .filter_map(Result::ok)
    {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        // Match the longer SQLite sidecar names first. `state.db-wal` and
        // `state.db-shm` both contain `state.db`, so shortest-first matching
        // incorrectly groups the three distinct files as split generations
        // of the main database whenever WAL mode is active.
        let kind = ["state.db-wal", "state.db-shm", "state.db"]
            .into_iter()
            .find(|name| target.contains(name));
        let Some(kind) = kind else {
            continue;
        };
        assert!(
            !target.contains("(deleted)"),
            "controller retained deleted SQLite descriptor: {target}"
        );
        let metadata = std::fs::metadata(entry.path()).expect("stat controller descriptor");
        inodes
            .entry(kind.to_string())
            .or_default()
            .insert((metadata.dev(), metadata.ino()));
    }
    for (kind, generations) in inodes {
        assert!(
            generations.len() <= 1,
            "controller has split {kind} inode generations: {generations:?}"
        );
    }
}

#[test]
fn native_generation_version_call_unmaps_after_owned_worker_exits() {
    let source = built_cdylib();
    let temp = tempfile::tempdir().unwrap();
    let generation = temp.path().join("libagent_doc-version-only.so");
    std::fs::copy(&source, &generation).unwrap();

    let worker_path = generation.clone();
    let library = std::thread::spawn(move || unsafe {
        let library = Library::new(&worker_path).expect("load version-only generation");
        {
            let version: Symbol<Version> = library.get(b"agent_doc_version").unwrap();
            let free_string: Symbol<FreeString> = library.get(b"agent_doc_free_string").unwrap();
            let version_ptr = version();
            assert!(!version_ptr.is_null());
            free_string(version_ptr);
        }
        library
    })
    .join()
    .expect("version-only worker exits");
    drop(library);
    assert!(
        !mapped(&generation),
        "a generation called only from its retired worker must unmap"
    );
}

#[test]
fn native_generation_listener_unmaps_after_owned_worker_exits() {
    let source = built_cdylib();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
    let generation = temp.path().join("libagent_doc-listener-only.so");
    std::fs::copy(&source, &generation).unwrap();
    let root = CString::new(project.to_string_lossy().as_bytes()).unwrap();

    let worker_path = generation.clone();
    let library = std::thread::spawn(move || unsafe {
        let library = Library::new(&worker_path).expect("load listener-only generation");
        {
            let start: Symbol<StartListener> =
                library.get(b"agent_doc_start_ipc_listener_v2").unwrap();
            let quiesce: Symbol<Quiesce> = library.get(b"agent_doc_quiesce_for_reload").unwrap();
            assert_eq!(start(root.as_ptr(), accept_message), 1);
            assert_eq!(quiesce(10_000), 1);
        }
        library
    })
    .join()
    .expect("listener-only worker exits");
    drop(library);
    assert!(
        !mapped(&generation),
        "joined native listener threads must not pin their generation"
    );
}

unsafe fn exercise_generation(
    library_path: &Path,
    project: &Path,
    project_root: &CString,
    document_hash: &CString,
    ops: &CString,
) -> Library {
    let library = unsafe { Library::new(library_path) }.expect("load native generation");
    {
        let start: Symbol<StartListener> =
            unsafe { library.get(b"agent_doc_start_ipc_listener_v2") }.unwrap();
        let enqueue: Symbol<EnqueueLiveness> =
            unsafe { library.get(b"agent_doc_reliable_sync_liveness_enqueue") }.unwrap();
        let flush: Symbol<FlushLiveness> =
            unsafe { library.get(b"agent_doc_reliable_sync_liveness_flush") }.unwrap();
        let version: Symbol<Version> = unsafe { library.get(b"agent_doc_version") }.unwrap();
        let free_string: Symbol<FreeString> =
            unsafe { library.get(b"agent_doc_free_string") }.unwrap();
        let quiesce: Symbol<Quiesce> =
            unsafe { library.get(b"agent_doc_quiesce_for_reload") }.unwrap();
        let replica_open: Symbol<ReplicaOpen> =
            unsafe { library.get(b"agent_doc_replica_open") }.unwrap();

        let version_ptr = unsafe { version() };
        assert!(!version_ptr.is_null());
        assert!(
            !unsafe { CStr::from_ptr(version_ptr) }
                .to_string_lossy()
                .is_empty()
        );
        unsafe { free_string(version_ptr) };
        assert_eq!(
            unsafe { start(project_root.as_ptr(), accept_message) },
            1,
            "listener must start in the active generation"
        );
        assert_eq!(
            unsafe { replica_open(0xA6E17, std::ptr::null(), 0) },
            0,
            "an active CRDT replica must be owned by this generation"
        );
        assert_eq!(
            unsafe { enqueue(project_root.as_ptr(), document_hash.as_ptr(), ops.as_ptr()) },
            0,
            "thin native client must durably enqueue through the controller"
        );
        assert!(
            unsafe { flush(project_root.as_ptr(), document_hash.as_ptr()) } >= 1,
            "controller-owned outbox must acknowledge the frame"
        );
        assert_eq!(
            plugin_state_db_fd_count(project),
            0,
            "reloadable plugin process must not own a SQLite state connection"
        );
        assert_eq!(
            unsafe { quiesce(10_000) },
            1,
            "listener threads and native replicas must reach the unload fence"
        );
        assert_eq!(
            plugin_state_db_fd_count(project),
            0,
            "no SQLite state connection may cross the reload fence"
        );
    }
    library
}

/// Start `project`'s controller as its own process, before any reloadable
/// generation loads. An embedded native client only uses an existing controller.
///
/// Without the launch opt-in the test policy serves the project from an actor
/// inside this process. The controller's own `state.db` connections then count
/// as the plugin's: its handoff worker opens one every second, which failed the
/// descriptor check on a loaded machine (`#reloadstatedbfd`).
fn start_controller_process(cdylib: &Path, project: &Path) -> u32 {
    let agent_doc_bin = cdylib
        .parent()
        .expect("target profile directory")
        .join("agent-doc");
    assert!(
        agent_doc_bin.is_file(),
        "{} is missing; build the test binary before this regression",
        agent_doc_bin.display()
    );
    // The integration-test executable is deliberately not a controller-capable
    // `agent-doc` binary. Point controller launch at the sibling build so the
    // loaded cdylib and controller exercise the same source generation.
    unsafe { std::env::set_var("AGENT_DOC_BIN", &agent_doc_bin) };
    std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
    agent_doc_controller_io::project_controller::allow_cold_controller_launch_for_tests(project);
    agent_doc_controller_io::project_controller::ensure_controller_running(
        project,
        agent_doc_controller::status::LaunchMode::Lazy,
    )
    .expect("start controller from the non-plugin test process");
    let pid = agent_doc_controller_io::project_controller::status(project)
        .expect("controller status")
        .pid
        .expect("controller pid");
    assert_ne!(
        pid,
        std::process::id(),
        "the controller must be its own process: its connections are not the plugin's"
    );
    pid
}

/// Stops a test's own controller process and continues it when dropped.
struct StoppedController(libc::pid_t);

impl StoppedController {
    /// Returns once the kernel reports every thread stopped, so the controller
    /// can neither answer nor open a file.
    fn stop(pid: u32) -> Self {
        let stopped = Self(libc::pid_t::try_from(pid).unwrap());
        assert_eq!(unsafe { libc::kill(stopped.0, libc::SIGSTOP) }, 0);
        wait_until("every controller thread stops", || {
            std::fs::read_dir(format!("/proc/{pid}/task"))
                .expect("controller threads")
                .filter_map(Result::ok)
                .filter_map(|task| std::fs::read_to_string(task.path().join("stat")).ok())
                .all(|stat| {
                    stat.rsplit_once(") ")
                        .is_some_and(|(_, state)| state.starts_with('T'))
                })
        });
        stopped
    }
}

impl Drop for StoppedController {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Records every open of a project's `state.db` files, however brief.
struct StateDbOpens(std::fs::File);

impl StateDbOpens {
    fn watch(project: &Path) -> Self {
        let directory = CString::new(project.join(".agent-doc").as_os_str().as_bytes()).unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
        let events = unsafe { std::fs::File::from_raw_fd(fd) };
        let watch = unsafe { libc::inotify_add_watch(fd, directory.as_ptr(), libc::IN_OPEN) };
        assert!(watch >= 0, "watch: {}", std::io::Error::last_os_error());
        Self(events)
    }

    /// The `state.db` files opened since the last call.
    fn take(&mut self) -> Vec<String> {
        const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
        let mut opened = Vec::new();
        let mut buffer = [0_u8; 16 * 1024];
        loop {
            let read = match self.0.read(&mut buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return opened,
                Err(error) => panic!("read inotify events: {error}"),
            };
            let mut offset = 0;
            while offset < read {
                let event = unsafe {
                    std::ptr::read_unaligned(
                        buffer[offset..].as_ptr().cast::<libc::inotify_event>(),
                    )
                };
                assert_eq!(event.mask & libc::IN_Q_OVERFLOW, 0, "lost inotify events");
                let end = offset + HEADER + event.len as usize;
                let name = String::from_utf8_lossy(&buffer[offset + HEADER..end]);
                let name = name.trim_end_matches('\0');
                if name.starts_with("state.db") {
                    opened.push(name.to_string());
                }
                offset = end;
            }
        }
    }
}

/// A silent controller is where a client is tempted to read `state.db` itself.
/// The controller process is stopped, so every open seen here is the plugin's.
/// Neither generation calls `agent_doc_version` first, as the editors do:
/// refusing the database must not depend on the adapter's call order.
#[test]
fn a_native_client_of_a_stopped_controller_never_opens_the_state_db() {
    type EnsureController = unsafe extern "C" fn(*const c_char) -> c_int;

    let source = built_cdylib();
    let temp = tempfile::tempdir().unwrap();
    let _controllers = agent_doc_test_support::ProjectControllerReaper::under(temp.path());
    let project = temp.path().join("project");
    let controller = start_controller_process(&source, &project);
    let root = CString::new(project.as_os_str().as_bytes()).unwrap();
    let load = |name: &str| {
        let generation = temp.path().join(name);
        std::fs::copy(&source, &generation).unwrap();
        unsafe { Library::new(generation) }.expect("load native generation")
    };
    let recovering = load("libagent_doc-recovering.so");
    let listening = load("libagent_doc-listening.so");

    let stopped = StoppedController::stop(controller);
    let mut opens = StateDbOpens::watch(&project);
    std::thread::scope(|scope| {
        scope.spawn(|| unsafe {
            let ensure: Symbol<EnsureController> = recovering
                .get(b"agent_doc_ensure_controller_running")
                .unwrap();
            assert_eq!(
                ensure(root.as_ptr()),
                0,
                "a stopped controller is not serving"
            );
        });
        scope.spawn(|| unsafe {
            let start: Symbol<StartListener> =
                listening.get(b"agent_doc_start_ipc_listener_v2").unwrap();
            let flush: Symbol<FlushLiveness> = listening
                .get(b"agent_doc_reliable_sync_liveness_flush")
                .unwrap();
            let quiesce: Symbol<Quiesce> = listening.get(b"agent_doc_quiesce_for_reload").unwrap();
            assert_eq!(start(root.as_ptr(), accept_message), 1);
            // Accepting a client logs a line, and the line names the turn.
            let socket = agent_doc_ipc_io::socket_path(&project);
            let mut client = None;
            wait_until("the listener accepts", || {
                client = std::os::unix::net::UnixStream::connect(&socket).ok();
                client.is_some()
            });
            let ops_log = project.join(".agent-doc/logs/ops.log");
            wait_until("the listener logs the client", || {
                std::fs::read_to_string(&ops_log)
                    .is_ok_and(|log| log.contains("ipc_accept_thread_spawned"))
            });
            drop(client);
            let hash = CString::new("stopped-controller").unwrap();
            assert_eq!(
                flush(root.as_ptr(), hash.as_ptr()),
                -1,
                "the client reports a silent controller instead of flushing itself"
            );
            assert_eq!(quiesce(10_000), 1);
        });
    });
    assert_eq!(
        opens.take(),
        Vec::<String>::new(),
        "a native client must never open state.db, not even briefly"
    );
    assert_eq!(plugin_state_db_fd_count(&project), 0);

    drop(stopped);
    drop(agent_doc_sqlite::state_store::open_state_db_read_only(&project).unwrap());
    assert!(!opens.take().is_empty(), "the watch must see an open");
}

#[test]
fn native_generations_handoff_without_sqlite_or_deleted_library_state() {
    let source = built_cdylib();
    let temp = tempfile::tempdir().unwrap();
    // `#installworktreecontrollers`: the controller launched below is detached;
    // tear it down when this test ends, including when an assertion panics.
    // Declared after `temp` so it drops before the project root is removed.
    let _controllers = agent_doc_test_support::ProjectControllerReaper::under(temp.path());
    let project = temp.path().join("project");
    start_controller_process(&source, &project);
    let generation_one = temp.path().join("libagent_doc-generation-1.so");
    let generation_two = temp.path().join("libagent_doc-generation-2.so");
    std::fs::copy(&source, &generation_one).unwrap();
    std::fs::copy(&source, &generation_two).unwrap();

    let project_root = CString::new(project.to_string_lossy().as_bytes()).unwrap();
    let document_hash = CString::new("native-reload-handoff").unwrap();
    let ops = CString::new(
        r#"[{"Open":{"document_hash":"native-reload-handoff","pid":4242,"tag":"integration"}}]"#,
    )
    .unwrap();

    {
        let library = generation_one.clone();
        let root = project_root.clone();
        let hash = document_hash.clone();
        let frame = ops.clone();
        let project = project.clone();
        let library = std::thread::spawn(move || unsafe {
            exercise_generation(&library, &project, &root, &hash, &frame)
        })
        .join()
        .expect("first generation worker exits cleanly");
        drop(library);
    }
    assert!(
        !agent_doc_ipc_io::socket_path(&project).exists(),
        "the retired first generation must not retain a listener"
    );
    assert!(
        !mapped(&generation_one),
        "worker exit must run Rust TLS destructors so dlclose unmaps generation one; threads={:?}",
        process_thread_names(),
    );

    {
        let library = generation_two.clone();
        let root = project_root.clone();
        let hash = document_hash.clone();
        let frame = ops.clone();
        let project = project.clone();
        let library = std::thread::spawn(move || unsafe {
            exercise_generation(&library, &project, &root, &hash, &frame)
        })
        .join()
        .expect("second generation worker exits cleanly");
        drop(library);
    }
    assert!(
        !agent_doc_ipc_io::socket_path(&project).exists(),
        "the retired second generation must not retain a listener"
    );
    assert!(
        !mapped(&generation_two),
        "worker exit must run Rust TLS destructors so dlclose unmaps generation two"
    );

    let connection =
        agent_doc_sqlite::state_store::open_state_db(&project).expect("open controller state db");
    let quick_check: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .expect("SQLite quick_check");
    assert_eq!(quick_check, "ok");
    drop(connection);
    assert_eq!(plugin_state_db_fd_count(&project), 0);

    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    assert!(
        !maps.lines().any(|line| {
            line.contains("libagent_doc-generation-") && line.contains("(deleted)")
        }),
        "generation handoff must not leave deleted native mappings"
    );
    assert_one_controller_state_inode_generation(&project);
}
