//! `session unclaim` on a private tmux server.
//!
//! The production binary moves the document pane. `AGENT_DOC_TMUX_SOCKET` is
//! set only on that child, and every server command uses the isolated socket.
//! A regular file at the supervisor socket is not a listener: unclaim must
//! fail closed and leave the pane where it is.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

fn agent_doc_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agent-doc"))
}

fn describe(output: &Output) -> String {
    format!(
        "status={:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn run_unclaim(root: &Path, home: &Path, socket: &str, extra: &[&str]) -> Output {
    let mut command = std::process::Command::new(agent_doc_bin());
    command
        .current_dir(root)
        .arg("session")
        .arg("unclaim")
        .arg("sdk-dev.md")
        .args(extra)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("CLAUDECODE")
        .env_remove("GROK_SESSION_ID")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("AGENT_DOC_TMUX_SOCKET", socket)
        .env(
            "AGENT_DOC_TEST_CONTROLLER_LAUNCH_REASON",
            "session unclaim resolves operator status through the project controller",
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("spawn agent-doc");
    let started = Instant::now();
    let limit = Duration::from_secs(90);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > limit => {
                let _ = child.kill();
                let output = child.wait_with_output().expect("wait killed agent-doc");
                panic!("session unclaim exceeded {limit:?}\n{}", describe(&output));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(err) => panic!("wait agent-doc: {err}"),
        }
    }
    child.wait_with_output().expect("wait agent-doc")
}

fn tmux_value(tmux: &tmux_router::Tmux, target: &str, format: &str) -> String {
    tmux.raw_cmd(&["display-message", "-p", "-t", target, format])
        .unwrap_or_else(|err| panic!("tmux {format} for {target}: {err:#}"))
}

#[test]
fn session_unclaim_fails_closed_then_parks_the_live_pane() {
    let tmp = tempfile::TempDir::new().unwrap();
    let _controllers = agent_doc_test_support::ProjectControllerReaper::under(tmp.path());
    let base = tmp.path().canonicalize().unwrap();
    let root = base.join("project");
    let home = base.join("home");
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    std::fs::create_dir_all(home.join(".config")).unwrap();

    let tmux = agent_doc_tmux_io::isolated_test_tmux("session-unclaim");
    let socket = tmux
        .socket_path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    tmux.raw_cmd(&[
        "new-session",
        "-d",
        "-s",
        "doc",
        "-n",
        "stay",
        "sleep",
        "600",
    ])
    .expect("keeper window");
    tmux.raw_cmd(&[
        "new-window",
        "-d",
        "-t",
        "doc:",
        "-n",
        "origin",
        "sleep",
        "600",
    ])
    .expect("origin window");
    // A sole pane keeps its window id: tmux renames that window. A sibling
    // pane makes the break-out create a different window.
    tmux.raw_cmd(&["split-window", "-d", "-t", "doc:origin", "sleep", "600"])
        .expect("origin sibling");
    let origin_pane = tmux_value(&tmux, "doc:origin", "#{pane_id}");
    let origin_window = tmux_value(&tmux, "doc:origin", "#{window_id}");
    let stay_window = tmux_value(&tmux, "doc:stay", "#{window_id}");
    assert_ne!(origin_window, stay_window);
    assert_eq!(
        tmux_value(&tmux, "doc:", "#{window_id}"),
        stay_window,
        "the keeper window starts selected"
    );

    let doc = root.join("sdk-dev.md");
    std::fs::write(
        &doc,
        format!("---\nagent_doc_session: {SESSION}\nagent: grok\n---\n\n# sdk-dev\n"),
    )
    .unwrap();
    let canonical = doc.canonicalize().unwrap();
    let mut registry = tmux_router::Registry::new();
    registry.insert(
        canonical.display().to_string(),
        tmux_router::RegistryEntry {
            pane: origin_pane.clone(),
            pid: 1,
            cwd: root.display().to_string(),
            started: "2026-12-15T00:00:00Z".to_string(),
            session_id: SESSION.to_string(),
            file: canonical.display().to_string(),
            window: origin_window.clone(),
            supervisor_instance_id: String::new(),
        },
    );
    agent_doc_session_registry_io::save_in(&root, &registry).unwrap();

    let sock = agent_doc_supervisor_io::ipc::socket_path(&root, SESSION);
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&sock, "not a socket\n").unwrap();

    let refused = run_unclaim(&root, &home, &socket, &[]);
    assert!(
        !refused.status.success(),
        "a non-socket supervisor must fail closed\n{}",
        describe(&refused)
    );
    let refused_text = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        refused_text.contains("did not accept unclaim") || refused_text.contains("stays claimed"),
        "{refused_text}"
    );
    assert_eq!(
        tmux_value(&tmux, &origin_pane, "#{window_id}"),
        origin_window,
        "fail closed must not move the pane"
    );
    let still_bound = agent_doc_session_registry_io::load_in(&root).unwrap();
    assert!(
        still_bound
            .values()
            .any(|entry| entry.session_id == SESSION),
        "fail closed must keep the registry row: {still_bound:?}"
    );

    std::fs::remove_file(&sock).unwrap();
    let moved = run_unclaim(&root, &home, &socket, &[]);
    assert!(
        moved.status.success(),
        "unclaim with no supervisor socket\n{}",
        describe(&moved)
    );
    let moved_out = String::from_utf8_lossy(&moved.stdout);
    assert!(
        moved_out.contains("sdk-dev-grok"),
        "default window name\n{}",
        describe(&moved)
    );
    assert!(
        moved_out.contains("Another agent can claim this document."),
        "{}",
        describe(&moved)
    );
    assert_eq!(
        tmux_value(&tmux, &origin_pane, "#{pane_current_command}"),
        "sleep",
        "the parked pane's process stays alive\n{}",
        describe(&moved)
    );
    assert_eq!(
        tmux_value(&tmux, &origin_pane, "#{window_name}"),
        "sdk-dev-grok"
    );
    let parked_window = tmux_value(&tmux, &origin_pane, "#{window_id}");
    assert_ne!(
        parked_window, origin_window,
        "the pane leaves its old window"
    );
    assert_eq!(
        tmux_value(&tmux, "doc:", "#{window_id}"),
        stay_window,
        "break-pane -d must not select the new window"
    );
    let released = agent_doc_session_registry_io::load_in(&root).unwrap();
    assert!(
        !released
            .values()
            .any(|entry| entry.session_id == SESSION || entry.pane == origin_pane),
        "registry still binds the document: {released:?}"
    );

    let again = run_unclaim(&root, &home, &socket, &[]);
    assert!(
        again.status.success(),
        "a second unclaim is already unclaimed\n{}",
        describe(&again)
    );
    let again_out = String::from_utf8_lossy(&again.stdout);
    assert!(
        again_out.contains("Already unclaimed"),
        "{}",
        describe(&again)
    );
    assert_eq!(
        tmux_value(&tmux, &origin_pane, "#{window_id}"),
        parked_window
    );
}
