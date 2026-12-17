//! Supervisor process discovery by owned document.
//!
//! "Which live supervisor process serves this document?" is a
//! **discovery** question, not a kill-path concern. It previously lived in
//! [`crate::selfkill`] because the verified force-kill was its first consumer,
//! but the kill path is only one caller: liveness checks use the same lookup to
//! answer "is there a supervisor at all?" — and that question decides whether a
//! `queue: go` document has an idle-queue watch to self-drain it.
//!
//! `selfkill` keeps what is genuinely kill-safety (`pid_is_self_or_ancestor`,
//! the SIGTERM/SIGKILL escalation) and calls into this module for lookup.

use std::path::{Path, PathBuf};

#[cfg(unix)]
fn read_proc_args(pid: u32) -> Option<Vec<String>> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).to_string())
        .collect();
    if args.is_empty() { None } else { Some(args) }
}

/// Parent pid (field 4) from a `/proc/<pid>/stat` line, counted from the
/// last `)` because `comm` may contain spaces and parentheses.
fn parse_proc_stat_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

pub fn process_parent_pid(pid: u32) -> Option<u32> {
    parse_proc_stat_ppid(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The pure fork-image rule over two raw `/proc/<pid>/cmdline` reads: a child
/// whose command line is its parent's, byte for byte, has not exec'd yet.
pub fn cmdline_is_unexeced_fork_image(own: &[u8], parent: &[u8]) -> bool {
    !own.is_empty() && own == parent
}

/// `pid` is a fork of its parent that has not exec'd yet: its command line is
/// the parent's, byte for byte. A shell that forks before every external
/// command (`/bin/sh` = dash, a `( ... )` subshell, a `vfork` child) briefly or
/// persistently shows the parent's argv, and so does a Rust `Command::spawn`
/// child between its fork and its exec, so a `/proc` scan matching command
/// lines sees the same process image twice (#reaperciflake,
/// #controllerforkimage). Discovery that counts or targets controllers and
/// supervisors skips such a pid; the parent is the real process.
pub fn is_unexeced_fork_of_parent(pid: u32) -> bool {
    let Some(ppid) = process_parent_pid(pid).filter(|ppid| *ppid > 0) else {
        return false;
    };
    let (Ok(own), Ok(parent)) = (
        std::fs::read(format!("/proc/{pid}/cmdline")),
        std::fs::read(format!("/proc/{ppid}/cmdline")),
    ) else {
        return false;
    };
    cmdline_is_unexeced_fork_image(&own, &parent)
}

/// Canonical owned-document path for a running supervisor pid, resolving a relative
/// cmdline path against the process's `/proc/<pid>/cwd`. `None` if `pid` is not a
/// `start --route-owned` supervisor or its path cannot be resolved.
#[cfg(unix)]
pub fn supervisor_doc_canonical(pid: u32) -> Option<PathBuf> {
    let args = read_proc_args(pid)?;
    let doc = agent_doc_supervisor::selfkill::start_route_owned_doc_from_args(&args)?;
    if doc.is_absolute() {
        doc.canonicalize().ok()
    } else {
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        cwd.join(doc).canonicalize().ok()
    }
}

#[cfg(not(unix))]
pub fn supervisor_doc_canonical(_pid: u32) -> Option<PathBuf> {
    None
}

/// `#stalesupervisorhidden`: the document a DIRECT `agent-doc start` process
/// serves, route-owned or operator-started (`agent-doc start <FILE>`, the
/// command agent-doc's own recovery guidance tells an operator to type).
///
/// [`supervisor_doc_canonical`] keys on `--route-owned` and so never sees an
/// operator-started supervisor, although that process runs the same supervisor
/// loop, answers the same IPC socket, and parents the harness the same way.
/// The process itself must be the `agent-doc` binary (`argv[0]`), never a
/// shell wrapper whose command string mentions it.
pub fn direct_start_supervisor_doc_from_args(args: &[String]) -> Option<PathBuf> {
    (agent_doc_controller::command_line::agent_doc_start_arg_index(args) == Some(0))
        .then(|| agent_doc_controller::command_line::start_supervisor_document_from_args(args))?
}

/// Canonical owned-document path for any direct `agent-doc start` supervisor
/// pid (see [`direct_start_supervisor_doc_from_args`]).
#[cfg(unix)]
pub fn start_supervisor_doc_canonical(pid: u32) -> Option<PathBuf> {
    let args = read_proc_args(pid)?;
    let doc = direct_start_supervisor_doc_from_args(&args)?;
    if doc.is_absolute() {
        doc.canonicalize().ok()
    } else {
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        cwd.join(doc).canonicalize().ok()
    }
}

#[cfg(not(unix))]
pub fn start_supervisor_doc_canonical(_pid: u32) -> Option<PathBuf> {
    None
}

/// Does `pid` run a direct `agent-doc start` (route-owned or operator-started)
/// for exactly `target`? The verified kill uses this, so a supervisor resolved
/// from a pane's process tree or a lease can be signalled under the same
/// "this exact document" proof as one the route-owned scan found.
#[cfg(unix)]
pub fn start_supervisor_pid_matches_doc(pid: u32, target: &Path) -> bool {
    match (
        start_supervisor_doc_canonical(pid),
        target.canonicalize().ok(),
    ) {
        (Some(doc), Some(want)) => doc == want,
        _ => false,
    }
}

#[cfg(not(unix))]
pub fn start_supervisor_pid_matches_doc(_pid: u32, _target: &Path) -> bool {
    false
}

/// `#stalesupervisorhidden`: the first pid of `candidates` (a pane's process
/// tree, root first, or a recorded lease pid) that is a live direct
/// `agent-doc start` for `target` and not an un-exec'd fork image of one.
#[cfg(unix)]
pub fn verified_start_supervisor_pid(
    candidates: impl IntoIterator<Item = u32>,
    target: &Path,
) -> Option<u32> {
    first_supervisor_pid(
        candidates,
        std::process::id(),
        |pid| start_supervisor_pid_matches_doc(pid, target),
        is_unexeced_fork_of_parent,
    )
}

#[cfg(not(unix))]
pub fn verified_start_supervisor_pid(
    _candidates: impl IntoIterator<Item = u32>,
    _target: &Path,
) -> Option<u32> {
    None
}

/// Does `pid` own `target` (same canonical document)? Used to verify a kill target
/// before signalling — never SIGKILL a pid whose cmdline is not the expected
/// supervisor for this exact document.
#[cfg(unix)]
pub fn supervisor_pid_matches_doc(pid: u32, target: &Path) -> bool {
    match (supervisor_doc_canonical(pid), target.canonicalize().ok()) {
        (Some(doc), Some(want)) => doc == want,
        _ => false,
    }
}

#[cfg(not(unix))]
pub fn supervisor_pid_matches_doc(_pid: u32, _target: &Path) -> bool {
    false
}

/// Scan `/proc` for the live `start --route-owned` supervisor owning `target`.
///
/// A supervisor's un-exec'd fork image (same command line, parent = the
/// supervisor) is the same supervisor, not a second one: returning its pid
/// would make a supervisor asking about its own document see a foreign owner,
/// read a pid change where there is none, and aim the verified kill at a
/// short-lived child instead of the supervisor (#controllerforkimage).
///
/// This is the route-owned WITNESS only: `None` does not mean the document has
/// no supervisor, because an operator-started `agent-doc start <FILE>` runs the
/// same supervisor loop and idle watch without `--route-owned`. A liveness
/// question ("is there a supervisor, and so an idle-queue watch?") asks
/// [`serving_supervisor_pid_for_doc`] (`#supervisorpidoperatorstarted`).
#[cfg(unix)]
pub fn supervisor_pid_for_doc(target: &Path) -> Option<u32> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let pids = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());
    first_supervisor_pid(
        pids,
        std::process::id(),
        |pid| supervisor_pid_matches_doc(pid, target),
        is_unexeced_fork_of_parent,
    )
}

/// `#supervisorpidoperatorstarted`: the canonical documents `pid` serves as an
/// agent-doc supervisor, read from ONE `/proc/<pid>/cmdline`: the route-owned
/// parse (every shape [`supervisor_pid_for_doc`] accepts) and the direct
/// `agent-doc start` parse (`argv[0]` the binary, never a shell wrapper,
/// [`direct_start_supervisor_doc_from_args`]). A relative path resolves against
/// the process's `/proc/<pid>/cwd`.
#[cfg(unix)]
fn serving_supervisor_docs_canonical(pid: u32) -> Vec<PathBuf> {
    let Some(args) = read_proc_args(pid) else {
        return Vec::new();
    };
    let mut docs = Vec::with_capacity(2);
    for doc in [
        agent_doc_supervisor::selfkill::start_route_owned_doc_from_args(&args),
        direct_start_supervisor_doc_from_args(&args),
    ]
    .into_iter()
    .flatten()
    {
        if docs.contains(&doc) {
            continue;
        }
        docs.push(doc);
    }
    let mut cwd = None;
    docs.into_iter()
        .filter_map(|doc| {
            if doc.is_absolute() {
                return doc.canonicalize().ok();
            }
            let cwd =
                cwd.get_or_insert_with(|| std::fs::read_link(format!("/proc/{pid}/cwd")).ok());
            cwd.as_ref()?.join(doc).canonicalize().ok()
        })
        .collect()
}

/// A successful unclaim stops the idle replay loop but deliberately leaves
/// the process and its original command line alive. Use the retired lease to
/// exclude it, and the process lifetime to avoid rejecting a reused PID.
#[cfg(unix)]
fn supervisor_was_parked(pid: u32, target: &Path) -> bool {
    let Some(project_root) = agent_doc_project_config_io::project_store_for_doc(target) else {
        return false;
    };
    if !agent_doc_sqlite::state_store::state_db_path(&project_root).is_file() {
        return false;
    }
    let Ok(conn) = agent_doc_sqlite::state_store::open_state_db_read_only_with_timeout(
        &project_root,
        std::time::Duration::from_millis(50),
    ) else {
        return false;
    };
    let Ok(Some(retired_at)) = agent_doc_sqlite::state_store::unclaimed_supervisor_retired_at(
        &conn,
        &target.to_string_lossy(),
        pid,
    ) else {
        return false;
    };
    agent_doc_fs::process_start::process_start_time(pid)
        .and_then(|started| started.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|started| started.as_secs() <= retired_at)
}

/// `#supervisorpidoperatorstarted`: does `pid` supervise exactly `target`,
/// route-owned or operator-started (`agent-doc start <FILE>`)? This is the
/// same ownership proof the verified kill uses (`#stalesupervisorhidden`), so a
/// liveness answer and a kill target can never disagree about what counts as
/// this document's supervisor.
#[cfg(unix)]
pub fn supervisor_pid_serves_doc(pid: u32, target: &Path) -> bool {
    target
        .canonicalize()
        .is_ok_and(|want| supervisor_serves_canonical_doc(pid, &want))
}

#[cfg(unix)]
fn supervisor_serves_canonical_doc(pid: u32, target: &Path) -> bool {
    serving_supervisor_docs_canonical(pid)
        .iter()
        .any(|doc| doc == target)
        && !supervisor_was_parked(pid, target)
}

#[cfg(not(unix))]
pub fn supervisor_pid_serves_doc(_pid: u32, _target: &Path) -> bool {
    false
}

/// `#supervisorpidoperatorstarted`: scan `/proc` for the live supervisor of
/// `target`, route-owned OR operator-started, verified exactly as
/// [`verified_start_supervisor_pid`] verifies a witness: the process names this
/// canonical document, it is not the calling pid, and it is not an un-exec'd
/// fork image of its parent.
///
/// [`supervisor_pid_for_doc`] answers only for `start --route-owned`, so a
/// document served by an operator-started `agent-doc start <FILE>` read as
/// having no supervisor and no idle watch: the controller's orphan drain
/// dispatched beside a live idle watch, capture ownership called a resumable
/// capture unowned, the dispatch-only recycle gate saw no owner, and the CLI
/// closeout said no driver would close a retained capture. Every liveness
/// question ("is there a supervisor at all?") asks this; the route-owned scan
/// stays only where a caller needs that specific witness.
#[cfg(unix)]
pub fn serving_supervisor_pid_for_doc(target: &Path) -> Option<u32> {
    let want = target.canonicalize().ok()?;
    let entries = std::fs::read_dir("/proc").ok()?;
    let pids = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());
    first_supervisor_pid(
        pids,
        std::process::id(),
        |pid| supervisor_serves_canonical_doc(pid, &want),
        is_unexeced_fork_of_parent,
    )
}

#[cfg(not(unix))]
pub fn serving_supervisor_pid_for_doc(_target: &Path) -> Option<u32> {
    None
}

/// The selection behind [`supervisor_pid_for_doc`], over a scan order and two
/// probes: the first pid that is not `self_pid`, supervises the document, and
/// is not an un-exec'd fork image. `/proc` lists pids in no promised order, and
/// after pid wrap a fork image can precede its parent.
fn first_supervisor_pid(
    pids: impl IntoIterator<Item = u32>,
    self_pid: u32,
    supervises: impl Fn(u32) -> bool,
    is_fork_image: impl Fn(u32) -> bool,
) -> Option<u32> {
    pids.into_iter()
        .find(|pid| *pid != self_pid && supervises(*pid) && !is_fork_image(*pid))
}

#[cfg(not(unix))]
pub fn supervisor_pid_for_doc(_target: &Path) -> Option<u32> {
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn proc_stat_ppid_parse_counts_fields_from_the_last_paren() {
        assert_eq!(
            parse_proc_stat_ppid("4242 (agent doc) x) S 17 4242 0"),
            Some(17)
        );
        assert_eq!(parse_proc_stat_ppid("garbage"), None);
    }

    #[test]
    fn fork_image_rule_needs_a_byte_identical_non_empty_cmdline() {
        let parent = b"agent-doc\0start\0--route-owned\0plan.md\0";
        assert!(cmdline_is_unexeced_fork_image(parent, parent));
        assert!(!cmdline_is_unexeced_fork_image(b"git\0status\0", parent));
        assert!(!cmdline_is_unexeced_fork_image(b"", b""));
    }

    /// A fake process tree in a wrapped pid order: supervisor 40's fork image
    /// 7 is scanned first. Discovery names the supervisor, never its image, and
    /// a supervisor asking about its own document sees no other owner.
    #[test]
    fn supervisor_selection_skips_a_fork_image_scanned_before_its_parent() {
        let supervises = |pid: u32| matches!(pid, 7 | 40);
        let is_fork_image = |pid: u32| pid == 7;
        assert_eq!(
            first_supervisor_pid([3, 7, 40], 1, supervises, is_fork_image),
            Some(40)
        );
        assert_eq!(
            first_supervisor_pid([3, 7, 40], 40, supervises, is_fork_image),
            None
        );
        assert_eq!(
            first_supervisor_pid([3, 7, 40], 1, supervises, |_| false),
            Some(7)
        );
    }

    #[test]
    fn a_fresh_exec_is_not_a_fork_image_of_its_parent() {
        assert!(!is_unexeced_fork_of_parent(std::process::id()));
    }

    /// A fake supervisor whose shell keeps a `( ... ) &` subshell that never
    /// execs: the subshell is the supervisor's fork image (same command line,
    /// parent = the shell), the persistent form of the window dash opens before
    /// every external command and `Command::spawn` opens before every exec.
    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_discovery_names_the_supervisor_not_its_fork_image() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let dir = tempfile::TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "body").unwrap();
        let mut supervisor = Command::new("sh")
            .arg("-c")
            .arg("(while :; do sleep 1; done) & wait")
            .arg("agent-doc")
            .arg("start")
            .arg("--route-owned")
            .arg(&doc)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let fork_image = loop {
            let fork_image = std::fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
                .find(|pid| {
                    process_parent_pid(*pid) == Some(supervisor.id())
                        && supervisor_pid_matches_doc(*pid, &doc)
                });
            if let Some(fork_image) = fork_image {
                break Some(fork_image);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let observed = fork_image.map(|fork_image| {
            (
                is_unexeced_fork_of_parent(fork_image),
                is_unexeced_fork_of_parent(supervisor.id()),
                supervisor_pid_for_doc(&doc),
                serving_supervisor_pid_for_doc(&doc),
            )
        });
        if let Some(fork_image) = fork_image {
            let _ = Command::new("kill")
                .arg("-KILL")
                .arg(fork_image.to_string())
                .status();
        }
        let _ = supervisor.kill();
        let _ = supervisor.wait();

        let (image_is_fork, supervisor_is_fork, discovered, serving) =
            observed.expect("fake supervisor never forked its subshell image");
        assert!(image_is_fork);
        assert!(!supervisor_is_fork);
        assert_eq!(discovered, Some(supervisor.id()));
        assert_eq!(
            serving,
            Some(supervisor.id()),
            "the widened liveness scan keeps every route-owned shape and skips fork images"
        );
    }

    /// Discovery must be total: an unknown document simply has no supervisor,
    /// never a panic or an error the caller has to special-case.
    #[test]
    fn an_unsupervised_document_resolves_to_no_pid() {
        let dir = tempfile::TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "body").unwrap();
        assert_eq!(supervisor_pid_for_doc(&doc), None);
    }

    /// This process is not a route-owned supervisor for an arbitrary document, so
    /// the cmdline verification must reject it rather than matching loosely.
    #[test]
    fn a_non_supervisor_pid_does_not_match_a_document() {
        let dir = tempfile::TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "body").unwrap();
        assert!(!supervisor_pid_matches_doc(std::process::id(), &doc));
    }

    /// A live process whose `/proc/<pid>/cmdline` is exactly the operator-
    /// started supervisor shape `agent-doc start <rel_doc>`, with cwd `dir`:
    /// `sh` runs the script `./start` while keeping the argv it was given.
    /// Returns once the process is running.
    #[cfg(target_os = "linux")]
    pub(crate) fn spawn_operator_started_fake_supervisor(
        dir: &Path,
        rel_doc: &str,
    ) -> std::process::Child {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        std::fs::write(dir.join("start"), "echo ready; read _\n").unwrap();
        let mut child = Command::new("sh")
            .arg0("agent-doc")
            .args(["start", rel_doc])
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready", "fake supervisor did not start");
        child
    }

    fn split(command_line: &str) -> Vec<String> {
        command_line
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    /// `#stalesupervisorhidden`: the exact command line of the 2026-11-05
    /// `sdk-dev.md` supervisor 2612299 is a supervisor, route-owned shapes still
    /// are, and a shell wrapper or another subcommand never is.
    #[test]
    fn direct_start_parser_accepts_operator_started_supervisors_only_as_argv0() {
        let operator_started = "/home/u/.cargo/bin/agent-doc start \
             /home/u/work/haiven-dev/tasks/sdk/sdk-dev.md";
        assert_eq!(
            direct_start_supervisor_doc_from_args(&split(operator_started)),
            Some(PathBuf::from(
                "/home/u/work/haiven-dev/tasks/sdk/sdk-dev.md"
            ))
        );
        assert_eq!(
            agent_doc_supervisor::selfkill::start_route_owned_doc_from_args(&split(
                operator_started
            )),
            None,
            "the route-owned parser is what missed it"
        );
        let route_owned = "/home/u/.cargo/bin/agent-doc start --route-owned \
             --route-owned-reap-policy auto --resume=abc -- tasks/fpe.md";
        assert_eq!(
            direct_start_supervisor_doc_from_args(&split(route_owned)),
            Some(PathBuf::from("tasks/fpe.md"))
        );
        for not_a_supervisor in [
            "sh -c sleep agent-doc start tasks/fpe.md",
            "/home/u/.cargo/bin/agent-doc route tasks/fpe.md",
            "/home/u/.cargo/bin/agent-doc start",
            "grok --resume 32a2e65f tasks/fpe.md",
        ] {
            assert_eq!(
                direct_start_supervisor_doc_from_args(&split(not_a_supervisor)),
                None,
                "{not_a_supervisor}"
            );
        }
    }

    /// A live operator-started supervisor (`argv[0]` = `agent-doc`, document
    /// relative to its cwd) is found by the verified resolver and by the kill
    /// verification, and is invisible to the route-owned scan. A non-matching
    /// candidate and a sibling document are rejected.
    #[cfg(target_os = "linux")]
    #[test]
    fn operator_started_supervisor_is_verified_from_candidate_pids() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        let doc = dir.path().join("tasks/sdk-dev.md");
        let sibling = dir.path().join("tasks/sdk-dev-loop.md");
        std::fs::write(&doc, "body").unwrap();
        std::fs::write(&sibling, "body").unwrap();
        let mut supervisor = spawn_operator_started_fake_supervisor(dir.path(), "tasks/sdk-dev.md");
        let pid = supervisor.id();
        let observed = (
            verified_start_supervisor_pid([std::process::id(), pid], &doc),
            verified_start_supervisor_pid([pid], &sibling),
            start_supervisor_pid_matches_doc(pid, &doc),
            supervisor_pid_matches_doc(pid, &doc),
        );
        let _ = supervisor.kill();
        let _ = supervisor.wait();

        assert_eq!(observed, (Some(pid), None, true, false));
    }

    /// `#supervisorpidoperatorstarted`: the liveness scan behind capture-io's
    /// no-supervisor check, the controller orphan drain's `supervisor_alive`,
    /// the dispatch-only recycle proof and the CLI's captured-closeout driver
    /// check. The 2026-11-05 `sdk-dev.md` supervisor 2612299 was started as
    /// `agent-doc start <FILE>` and every one of those read it as absent. The
    /// live operator-started supervisor (document relative to its cwd) is now
    /// found and accepted by the shared ownership proof; the route-owned
    /// witness still does not see it (pre-fix behaviour), a sibling document
    /// has no supervisor, and the calling process is never its own answer.
    #[cfg(target_os = "linux")]
    #[test]
    fn liveness_scan_finds_an_operator_started_supervisor() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        let doc = dir.path().join("tasks/sdk-dev.md");
        let sibling = dir.path().join("tasks/sdk-dev-loop.md");
        std::fs::write(&doc, "body").unwrap();
        std::fs::write(&sibling, "body").unwrap();
        let mut supervisor = spawn_operator_started_fake_supervisor(dir.path(), "tasks/sdk-dev.md");
        let pid = supervisor.id();
        let observed = (
            serving_supervisor_pid_for_doc(&doc),
            supervisor_pid_for_doc(&doc),
            serving_supervisor_pid_for_doc(&sibling),
            supervisor_pid_serves_doc(pid, &doc),
            supervisor_pid_serves_doc(pid, &sibling),
            supervisor_pid_serves_doc(std::process::id(), &doc),
        );
        let _ = supervisor.kill();
        let _ = supervisor.wait();

        assert_eq!(
            observed,
            (Some(pid), None, None, true, false, false),
            "(serving scan, route-owned witness, sibling scan, serves doc, serves sibling, self serves)"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parked_supervisor_cannot_own_recovery_before_or_after_a_successor_binds()
    -> anyhow::Result<()> {
        use agent_doc_controller::actor::{ActorLastTransition, ActorRecord, ActorState};
        use agent_doc_sqlite::state_store::{
            insert_actor_transition, open_state_db, upsert_actor_document,
            upsert_supervisor_lease_in_db,
        };

        let dir = tempfile::TempDir::new()?;
        std::fs::create_dir_all(dir.path().join(".agent-doc"))?;
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "body")?;
        let document_id = doc.canonicalize()?.to_string_lossy().into_owned();
        let conn = open_state_db(dir.path())?;
        let mut parked = spawn_operator_started_fake_supervisor(dir.path(), "plan.md");
        let old_pid = parked.id();
        let mut old = ActorRecord {
            document_id,
            session_id: "document-session".into(),
            generation: 1,
            pane_id: "%1".into(),
            window_id: "@1".into(),
            harness: "codex".into(),
            state: ActorState::Closed,
            last_transition: ActorLastTransition {
                caller: "session_unclaim".into(),
                reason: "unclaim_for_agent_switch".into(),
                timestamp: 0,
                prior_generation: 1,
                new_generation: 1,
            },
        };
        let observed_while_parked = (|| -> anyhow::Result<_> {
            old.last_transition.timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            let transition = insert_actor_transition(&conn, None, &old)?;
            upsert_actor_document(&conn, &old, transition, None, None)?;
            upsert_supervisor_lease_in_db(&conn, &old, Some(old_pid), None, "closed")?;
            Ok((
                supervisor_pid_serves_doc(old_pid, &doc),
                serving_supervisor_pid_for_doc(&doc),
            ))
        })();
        let mut successor = spawn_operator_started_fake_supervisor(dir.path(), "plan.md");
        let new_pid = successor.id();
        let observed_with_successor = (|| -> anyhow::Result<_> {
            let new = ActorRecord {
                generation: 2,
                pane_id: "%2".into(),
                state: ActorState::Ready,
                last_transition: ActorLastTransition {
                    caller: "register_ready".into(),
                    reason: "new_supervisor".into(),
                    timestamp: old.last_transition.timestamp,
                    prior_generation: 1,
                    new_generation: 2,
                },
                ..old.clone()
            };
            let transition = insert_actor_transition(&conn, Some(&old), &new)?;
            upsert_actor_document(&conn, &new, transition, None, None)?;
            upsert_supervisor_lease_in_db(&conn, &new, Some(new_pid), None, "ready")?;
            Ok((
                supervisor_pid_serves_doc(old_pid, &doc),
                serving_supervisor_pid_for_doc(&doc),
            ))
        })();
        for child in [&mut parked, &mut successor] {
            let _ = child.kill();
            let _ = child.wait();
        }

        assert_eq!(observed_while_parked?, (false, None));
        assert_eq!(observed_with_successor?, (false, Some(new_pid)));
        assert_eq!(serving_supervisor_pid_for_doc(&doc), None);
        Ok(())
    }

    /// `#bare-foreign-session-guard` stays closed: a process whose command
    /// string merely MENTIONS `agent-doc start <FILE>` (a shell wrapper, so
    /// `argv[0]` is not the binary) is not a supervisor, and neither is a
    /// non-`agent-doc` process naming the document.
    #[cfg(target_os = "linux")]
    #[test]
    fn liveness_scan_rejects_a_shell_wrapper_naming_an_operator_start() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        let doc = dir.path().join("tasks/plan.md");
        std::fs::write(&doc, "body").unwrap();
        let mut spawned = Vec::new();
        for argv in [
            vec![
                "-c",
                "echo ready; read _",
                "agent-doc",
                "start",
                "tasks/plan.md",
            ],
            vec![
                "-c",
                "echo ready; read _",
                "grok",
                "--resume",
                "tasks/plan.md",
            ],
        ] {
            let mut child = Command::new("sh")
                .args(&argv)
                .current_dir(dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            spawned.push((child, line.trim() == "ready"));
        }
        let pids: Vec<u32> = spawned.iter().map(|(child, _)| child.id()).collect();
        let observed = (
            serving_supervisor_pid_for_doc(&doc),
            pids.iter()
                .map(|pid| supervisor_pid_serves_doc(*pid, &doc))
                .collect::<Vec<_>>(),
        );
        let started = spawned.iter().all(|(_, ready)| *ready);
        for (mut child, _) in spawned {
            let _ = child.kill();
            let _ = child.wait();
        }

        assert!(started, "fake wrappers did not start");
        assert_eq!(observed, (None, vec![false, false]));
    }
}
