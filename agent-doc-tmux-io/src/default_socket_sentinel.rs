//! Prove a live tmux test never opens the default tmux server.
//!
//! A test drives its own server through an [`crate::isolated_test_tmux`]
//! handle, but the code under test can still build a handle of its own
//! (`configured_tmux()`, `Tmux::default_server()`), and that handle names no
//! socket. tmux then picks `$TMUX` (the operator's live server, when the test
//! runs inside tmux) or `$TMUX_TMPDIR/tmux-<uid>/default` (on CI, where it logs
//! `error connecting to /tmp/tmux-<uid>/default`). Neither failure is loud:
//! the stray client reads the wrong server and the test still passes.
//!
//! [`run_test_with_default_tmux_sentinel`] makes that loud. It re-runs one
//! test in a child process of the same test binary, with `$TMUX` and
//! `AGENT_DOC_TMUX_SOCKET` removed and `TMUX_TMPDIR` pointed at a fresh private
//! directory. In the child, a [`DefaultTmuxSocketSentinel`] listens at that
//! directory's default socket path, so every socket-less tmux client the test
//! or the code under test starts connects to the sentinel instead of a real
//! server, and the sentinel counts it. The test fails if the count is not
//! zero. The child process owns its environment, so this works the same under
//! nextest and under a multi-threaded `cargo test` run, where changing the
//! environment of the shared process would move every other test's sockets.

#[cfg(unix)]
use std::path::{Path, PathBuf};

/// Set in the child process [`run_test_with_default_tmux_sentinel`] starts.
/// Its value is the receipt path the child writes once the test body passed.
pub const DEFAULT_TMUX_SENTINEL_ENV: &str = "AGENT_DOC_TEST_DEFAULT_TMUX_SENTINEL";

/// Run `body` as the test `test_path` in a child process whose default tmux
/// socket is a [`DefaultTmuxSocketSentinel`], and fail if anything opened it.
///
/// `test_path` is the test's full path, as `concat!(module_path!(),
/// "::<test fn name>")` gives it; the leading crate name is dropped to form
/// the libtest filter. The child runs exactly that test (`--exact`, ignored
/// tests included), so `body` must be the whole test.
///
/// On non-unix hosts tmux does not run, so `body` runs directly.
pub fn run_test_with_default_tmux_sentinel(test_path: &str, body: impl FnOnce()) {
    #[cfg(unix)]
    {
        if let Some(receipt) = std::env::var_os(DEFAULT_TMUX_SENTINEL_ENV) {
            run_sentinel_child(test_path, Path::new(&receipt), body);
        } else {
            run_sentinel_parent(test_path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = test_path;
        body();
    }
}

/// libtest's filter for `test_path`: the path without its crate segment.
#[cfg(any(unix, test))]
fn libtest_filter(test_path: &str) -> &str {
    test_path
        .split_once("::")
        .map(|(_, rest)| rest)
        .unwrap_or(test_path)
}

/// What a sentinel child run of one test reported.
#[cfg(unix)]
struct SentinelChildRun {
    filter: String,
    status: std::process::ExitStatus,
    /// The child wrote its receipt: the body ran and opened no default socket.
    passed: bool,
    stdout: String,
    stderr: String,
}

#[cfg(unix)]
impl SentinelChildRun {
    fn transcript(&self) -> String {
        format!(
            "--- child stdout ---\n{}\n--- child stderr ---\n{}",
            self.stdout, self.stderr
        )
    }
}

/// Re-run `test_path` in a child of this test binary whose default tmux socket
/// is a fresh private sentinel.
#[cfg(unix)]
fn run_sentinel_child_process(test_path: &str) -> SentinelChildRun {
    let base = std::env::temp_dir().join(format!(
        "adt-tmux-sentinel-{}",
        crate::isolated_test_server::unique_socket_suffix()
    ));
    std::fs::create_dir(&base)
        .unwrap_or_else(|error| panic!("create sentinel dir {}: {error}", base.display()));
    let receipt = base.join("passed");
    let filter = libtest_filter(test_path).to_string();
    let exe = std::env::current_exe().expect("current test binary");
    let output = std::process::Command::new(&exe)
        .args([
            filter.as_str(),
            "--exact",
            "--include-ignored",
            "--nocapture",
        ])
        .arg("--test-threads=1")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove(crate::AGENT_DOC_TMUX_SOCKET_ENV)
        .env("TMUX_TMPDIR", &base)
        .env(DEFAULT_TMUX_SENTINEL_ENV, &receipt)
        .output()
        .unwrap_or_else(|error| panic!("run {} {filter}: {error}", exe.display()));
    let passed = receipt.exists();
    let _ = std::fs::remove_file(&receipt);
    let _ = std::fs::remove_dir(crate::isolated_test_server::socket_dir_under(&base));
    let _ = std::fs::remove_dir(&base);
    SentinelChildRun {
        filter,
        status: output.status,
        passed,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[cfg(unix)]
fn run_sentinel_parent(test_path: &str) {
    let run = run_sentinel_child_process(test_path);
    assert!(
        run.status.success(),
        "{} failed under the default tmux socket sentinel ({}):\n{}",
        run.filter,
        run.status,
        run.transcript()
    );
    // A filter that matched no test exits 0 having run nothing.
    assert!(
        run.passed,
        "the sentinel child ran no test named {}; pass concat!(module_path!(), \"::<fn>\"):\n{}",
        run.filter,
        run.transcript()
    );
}

#[cfg(unix)]
fn run_sentinel_child(test_path: &str, receipt: &Path, body: impl FnOnce()) {
    let sentinel = DefaultTmuxSocketSentinel::bind()
        .unwrap_or_else(|error| panic!("bind default tmux socket sentinel: {error}"));
    body();
    let opened = sentinel.connections();
    assert_eq!(
        opened,
        0,
        "{test_path} opened the default tmux socket {} {opened} time(s): some tmux client \
         under test was built without the test server's -L/-S socket",
        sentinel.path().display()
    );
    drop(sentinel);
    std::fs::write(receipt, b"passed\n")
        .unwrap_or_else(|error| panic!("write sentinel receipt {}: {error}", receipt.display()));
}

/// A listener at this process's default tmux socket path that counts every
/// client that connects and closes it at once, so the client fails instead of
/// waiting for a server reply.
///
/// Dropping it stops the listener and removes the socket file.
#[cfg(unix)]
pub struct DefaultTmuxSocketSentinel {
    path: PathBuf,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl DefaultTmuxSocketSentinel {
    /// Listen at `$TMUX_TMPDIR/tmux-<uid>/default`.
    ///
    /// Refuses when `$TMUX` or `AGENT_DOC_TMUX_SOCKET` is set (a socket-less
    /// client would then reach that server, never the sentinel), and when a
    /// file already holds the path (it may be a real server).
    pub fn bind() -> std::io::Result<Self> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        for var in ["TMUX", crate::AGENT_DOC_TMUX_SOCKET_ENV] {
            if std::env::var_os(var).is_some_and(|value| !value.is_empty()) {
                return Err(std::io::Error::other(format!(
                    "{var} is set, so a socket-less tmux client would bypass the sentinel"
                )));
            }
        }
        let path = crate::isolated_test_server::isolated_tmux_socket_path("default");
        crate::isolated_test_server::ensure_socket_dir(&path);
        if path.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} already exists; refusing to shadow it", path.display()),
            ));
        }
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let accept_thread = {
            let connections = Arc::clone(&connections);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if stream.is_ok() {
                        connections.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        };
        Ok(Self {
            path,
            connections,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    /// The socket path the sentinel holds.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many clients have connected so far.
    pub fn connections(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(unix)]
impl Drop for DefaultTmuxSocketSentinel {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wake the blocking accept; this connection is not counted.
        let _ = std::os::unix::net::UnixStream::connect(&self.path);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libtest_filter_drops_only_the_crate_segment() {
        assert_eq!(
            libtest_filter("agent_doc_sync_io::sync::tests::case"),
            "sync::tests::case"
        );
        assert_eq!(libtest_filter("bare"), "bare");
    }

    const CONTROL_TEST: &str = concat!(
        module_path!(),
        "::sentinel_counts_a_socket_less_tmux_client_and_not_an_isolated_one"
    );

    /// The guard's own control. Run plainly, it re-runs itself as a sentinel
    /// child and asserts the child FAILED: the child's body makes one client
    /// call to its isolated server (never counted) and one socket-less call,
    /// as a default-server handle builds it (counted).
    #[cfg(unix)]
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn sentinel_counts_a_socket_less_tmux_client_and_not_an_isolated_one() {
        if std::env::var_os(DEFAULT_TMUX_SENTINEL_ENV).is_none() {
            let run = run_sentinel_child_process(CONTROL_TEST);
            assert!(
                !run.status.success() && !run.passed,
                "a socket-less tmux client must fail the sentinel:\n{}",
                run.transcript()
            );
            assert!(
                run.stdout.contains("opened the default tmux socket")
                    || run.stderr.contains("opened the default tmux socket"),
                "the failure must name the default socket:\n{}",
                run.transcript()
            );
            return;
        }
        run_test_with_default_tmux_sentinel(CONTROL_TEST, || {
            let iso = crate::isolated_test_tmux("sentinel-control");
            iso.new_session("main", &std::env::temp_dir()).unwrap();
            iso.raw_cmd(&["list-sessions"]).unwrap();
            let stray = tmux_router::Tmux::default_server()
                .cmd()
                .args(["list-sessions"])
                .output()
                .unwrap();
            assert!(
                !stray.status.success(),
                "the sentinel is not a tmux server, so the stray client fails"
            );
        });
    }

    /// The same body with only the isolated client passes the sentinel.
    #[cfg(unix)]
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn sentinel_passes_a_test_that_only_reaches_its_isolated_server() {
        run_test_with_default_tmux_sentinel(
            concat!(
                module_path!(),
                "::sentinel_passes_a_test_that_only_reaches_its_isolated_server"
            ),
            || {
                let iso = crate::isolated_test_tmux("sentinel-clean");
                iso.new_session("main", &std::env::temp_dir()).unwrap();
                iso.raw_cmd(&["list-sessions"]).unwrap();
                assert!(
                    iso.socket_path()
                        .starts_with(std::env::var_os("TMUX_TMPDIR").unwrap()),
                    "the child's isolated server lives under the sentinel's TMUX_TMPDIR"
                );
            },
        );
    }
}
