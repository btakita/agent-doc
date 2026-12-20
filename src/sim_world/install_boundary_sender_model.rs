//! Install-boundary SimWorld: `make install` replaces the agent-doc
//! binary and reloads the editor's native library while a document's
//! route-owned supervisor is still executing the replaced binary. The old
//! supervisor's handshake is rejected, and session-check then has to read the
//! document to hand the running agent the operator's pending prompt.
//!
//! Incident (haiven-dev `sdk-dev.md`, 23:51:46-23:52:18Z): the install log said
//! `reload_library intent: delivered 1/1`, every old-binary sender logged
//! `withheld reload_library (sender_executable_replaced)`, and session-check
//! `route_sync_steering` still told the operator to run
//! `agent-doc admin reload-lib`, a reload that had already happened.
//!
//! Each scenario drives the PRODUCTION pieces: the IPC adapter's handshake
//! refusal policy (`agent_doc_ipc_io::build_mismatch_recovery_refusal_for`), the
//! single install-boundary classification
//! (`agent_doc_turn::authority_recovery::classify_build_boundary`), the terminal
//! recovery class and rendered advice
//! (`agent_doc_document_realtime_io::attached_editor_refusal_guidance`), the
//! session-check retry gate and its bounded recycle wait
//! (`resolve_across_install_boundary_with`,
//! `wait_until_install_boundary_sender_recycled`), and the route-sync steering
//! renderer. Only the editor, the supervisor's idle boundary, and the clock are
//! simulated.
//!
//! Invariants, over every idle-boundary time:
//! - no advice rendered on either side of the boundary prescribes `reload-lib`;
//! - the stale sender never waits on its own recycle;
//! - a recycle landing inside the bounded window is followed by a retry that
//!   retrieves the operator's pending prompt from the editor buffer;
//! - a recycle landing after the window yields the typed refusal naming that
//!   self-healing recycle, and the next session-check after it retrieves the
//!   prompt.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_doc_document_realtime_io::{
    AttachedEditorDiskReadRefused, INSTALL_BOUNDARY_SENDER_RECYCLE_WAIT,
    InstallBoundarySenderObservation, attached_editor_disk_read_refusal,
    attached_editor_refusal_guidance, authority_build_mismatch_refusal,
    resolve_across_install_boundary_with, wait_until_install_boundary_sender_recycled,
};
use agent_doc_turn::authority_recovery::{
    AdmissionReplicaHold, AttachedEditorRecoveryDecision, BuildBoundary, BuildBoundaryFacts,
    classify_build_boundary, decide_admission_replica_hold,
};

const OLD_BUILD: &str = "0.35.608+e52ad5b5bafdda7d";
const NEW_BUILD: &str = "0.35.608+1e3bc7a829f10e86";
const EDITOR_PID: u32 = 2_779_483;
const BASELINE: &str = "---\nagent: codex\n---\n# SDK\n\n<!-- agent:queue go -->\n- earlier item\n<!-- /agent:queue -->\n";
const PENDING_PROMPT: &str = "- also cover the release notes";

/// The simulated machine across one install.
struct World {
    clock: Cell<Duration>,
    /// What `~/.cargo/bin/agent-doc` and `libagent_doc.so` now hold.
    installed_build: Cell<&'static str>,
    /// The editor's loaded native library (its IPC listener build).
    editor_build: Cell<&'static str>,
    /// The route-owned host supervisor's mapped binary.
    supervisor_build: Cell<&'static str>,
    /// The install's `install_fanout` recycle request for that supervisor.
    install_recycle_outstanding: Cell<bool>,
    /// When the supervisor's running turn reaches its idle boundary.
    supervisor_idle_at: Duration,
    /// Every remedy any reader rendered.
    advice: std::cell::RefCell<Vec<String>>,
}

impl World {
    fn new(supervisor_idle_at: Duration) -> Self {
        Self {
            clock: Cell::new(Duration::ZERO),
            installed_build: Cell::new(OLD_BUILD),
            editor_build: Cell::new(OLD_BUILD),
            supervisor_build: Cell::new(OLD_BUILD),
            install_recycle_outstanding: Cell::new(false),
            supervisor_idle_at,
            advice: std::cell::RefCell::new(Vec::new()),
        }
    }

    /// `make install`: replace the bytes, deliver the editor's
    /// `reload_library` intent (it reloads), and mark the supervisor recycle.
    fn install(&self) {
        self.installed_build.set(NEW_BUILD);
        self.editor_build.set(NEW_BUILD);
        self.install_recycle_outstanding.set(true);
    }

    fn supervisor_stale(&self) -> bool {
        self.supervisor_build.get() != self.installed_build.get()
    }

    /// Time passes; at its idle boundary the supervisor consumes the marked
    /// recycle and re-execs onto the installed build.
    fn advance(&self, step: Duration) {
        self.clock.set(self.clock.get() + step);
        if self.install_recycle_outstanding.get() && self.clock.get() >= self.supervisor_idle_at {
            self.supervisor_build.set(self.installed_build.get());
            self.install_recycle_outstanding.set(false);
        }
    }

    /// The operator kept typing in the editor after the last send.
    fn editor_buffer(&self) -> String {
        BASELINE.replace(
            "<!-- /agent:queue -->",
            &format!("{PENDING_PROMPT}\n<!-- /agent:queue -->"),
        )
    }

    fn observe_route_sender(&self) -> InstallBoundarySenderObservation {
        InstallBoundarySenderObservation {
            outstanding_install_fanout: self.install_recycle_outstanding.get(),
            sender_on_installed_build: Some(!self.supervisor_stale()),
        }
    }

    /// The old supervisor handshakes the reloaded editor: the listener rejects
    /// the build, and the IPC adapter's production policy withholds another
    /// `reload_library` because this sender's executable was replaced.
    fn stale_sender_handshake(&self) -> Option<agent_doc_ipc_io::BuildMismatchRecoveryRefusal> {
        assert_ne!(self.editor_build.get(), self.supervisor_build.get());
        let executable_replaced = self.supervisor_stale();
        agent_doc_ipc_io::build_mismatch_recovery_refusal_for(executable_replaced, Some(false))
    }

    /// The attached-editor refusal as the production classifier renders it for
    /// a reader with these install facts. The editor's replica stays unserved
    /// while the old supervisor holds the document's sync.
    fn refusal(&self, facts: BuildBoundaryFacts) -> anyhow::Error {
        let boundary = classify_build_boundary(facts);
        let (recovery, remedy) = attached_editor_refusal_guidance(
            &[("jetbrains".to_string(), EDITOR_PID)],
            &[],
            boundary,
        );
        self.advice.borrow_mut().push(remedy.clone());
        anyhow::Error::new(AttachedEditorDiskReadRefused {
            file: file(),
            reason: "sync_pending".to_string(),
            remedy,
            recovery,
        })
    }

    /// session-check's read, in a fresh process on the installed build that
    /// never handshook the editor itself: no receipt, executable current.
    fn session_check_resolve(&self) -> anyhow::Result<String> {
        if !self.supervisor_stale() {
            return Ok(self.editor_buffer());
        }
        Err(self.refusal(BuildBoundaryFacts {
            observed_refusal: None,
            this_process_executable_replaced: false,
            route_supervisor_awaiting_install_recycle: self
                .observe_route_sender()
                .route_supervisor_awaiting_install_recycle(),
        }))
    }

    /// One session-check `route_sync_steering` pass through the production gate.
    fn session_check(&self) -> anyhow::Result<String> {
        let path = file();
        resolve_across_install_boundary_with(
            Path::new(&path),
            "session-check:route_sync_steering",
            || self.session_check_resolve(),
            |file| {
                wait_until_install_boundary_sender_recycled(
                    file,
                    INSTALL_BOUNDARY_SENDER_RECYCLE_WAIT,
                    |_| self.observe_route_sender(),
                    |step| self.advance(step),
                )
            },
        )
    }

    fn assert_no_reload_lib_advice(&self) {
        for remedy in self.advice.borrow().iter() {
            assert!(
                !remedy.contains("reload-lib"),
                "the editor already reloaded; no reader may prescribe reload-lib: {remedy}"
            );
        }
    }
}

fn file() -> PathBuf {
    let dir = std::env::temp_dir().join("agent-doc-install-boundary-sim");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("sdk-dev.md")
}

/// The steering the running agent receives: the pending prompt must be in it.
fn route_sync_steering(content: &str) -> String {
    let diff = agent_doc_diff::unified_diff_from_contents(BASELINE, content);
    agent_doc_document_realtime::midturn_steering::render_route_sync_steering(
        "tasks/sdk/sdk-dev.md",
        diff.as_deref(),
        &[],
    )
    .expect("the operator's edit since the last send is steering")
}

/// The stale side classifies itself and never waits on its own recycle.
#[test]
fn the_stale_supervisor_classifies_itself_and_does_not_wait_on_its_own_recycle() {
    let world = World::new(Duration::from_secs(3));
    world.install();
    let receipt = world
        .stale_sender_handshake()
        .expect("the stale sender withholds reload_library");
    assert_eq!(
        receipt,
        agent_doc_ipc_io::BuildMismatchRecoveryRefusal::SenderExecutableReplaced
    );
    let error = world.refusal(BuildBoundaryFacts {
        observed_refusal: Some(authority_build_mismatch_refusal(receipt)),
        this_process_executable_replaced: true,
        route_supervisor_awaiting_install_recycle: true,
    });
    let refusal = attached_editor_disk_read_refusal(&error).expect("typed refusal");
    assert_eq!(
        refusal.recovery,
        AttachedEditorRecoveryDecision::WaitForSenderRecycle,
        "the supervisor's own re-exec is the recovery (GH #279 gate)"
    );
    assert_eq!(
        decide_admission_replica_hold(refusal.recovery),
        AdmissionReplicaHold::RefuseNow,
        "holding here would hold the idle boundary its re-exec needs"
    );
    world.assert_no_reload_lib_advice();
}

/// The incident timeline, then every idle-boundary time around the window.
#[test]
fn session_check_across_make_install_retrieves_the_pending_prompt_without_reload_lib() {
    let window = INSTALL_BOUNDARY_SENDER_RECYCLE_WAIT;
    let mut idle_times: Vec<Duration> = (0..=14).map(Duration::from_secs).collect();
    idle_times.push(window + Duration::from_secs(25));
    let mut retrieved_in_window = 0usize;
    let mut named_recycle = 0usize;
    for idle_at in idle_times {
        let world = World::new(idle_at);
        world.install();
        // An idle supervisor takes the marked recycle at once.
        world.advance(Duration::ZERO);
        if idle_at == Duration::ZERO {
            // Recycled before session-check ran: an ordinary read.
            let content = world.session_check().expect("read after the recycle");
            assert!(route_sync_steering(&content).contains(PENDING_PROMPT));
            assert!(world.advice.borrow().is_empty());
            continue;
        }
        assert_eq!(
            world.stale_sender_handshake(),
            Some(agent_doc_ipc_io::BuildMismatchRecoveryRefusal::SenderExecutableReplaced),
        );
        let first = world.session_check();
        let classified = world
            .advice
            .borrow()
            .first()
            .cloned()
            .expect("refused once");
        assert!(
            classified.starts_with("install_boundary_sender_recycle:"),
            "the refusal names the true cause: {classified}"
        );
        if idle_at <= window {
            let content = first.unwrap_or_else(|error| {
                panic!("idle_at={idle_at:?}: the marked recycle landed in the window: {error:#}")
            });
            assert_eq!(content, world.editor_buffer(), "editor text, never disk");
            assert!(route_sync_steering(&content).contains(PENDING_PROMPT));
            assert!(world.clock.get() <= window, "the wait is bounded");
            retrieved_in_window += 1;
        } else {
            let error = first.expect_err("the recycle had not landed yet");
            let refusal = attached_editor_disk_read_refusal(&error).expect("typed refusal");
            assert_eq!(
                refusal.recovery,
                AttachedEditorRecoveryDecision::WaitForRouteSenderRecycle
            );
            assert_eq!(world.clock.get(), window, "the wait never overshoots");
            // The supervisor's turn ends later and it re-execs; the next
            // session-check pass reads the prompt with no operator action.
            world.advance(idle_at - window);
            let content = world.session_check().expect("read after the recycle");
            assert!(route_sync_steering(&content).contains(PENDING_PROMPT));
            named_recycle += 1;
        }
        world.assert_no_reload_lib_advice();
    }
    assert!(retrieved_in_window > 0);
    assert!(named_recycle > 0);
}

/// Control: without an install boundary (no marked recycle, current sender) the
/// same unserved replica keeps the #84 editor-side remedy. The classification,
/// not a blanket suppression, removes `reload-lib`.
#[test]
fn without_an_install_boundary_the_editor_side_remedy_stands() {
    let world = World::new(Duration::ZERO);
    let error = world.refusal(BuildBoundaryFacts::default());
    let refusal = attached_editor_disk_read_refusal(&error).expect("typed refusal");
    assert_eq!(
        refusal.recovery,
        AttachedEditorRecoveryDecision::ReloadEditor
    );
    assert!(refusal.remedy.contains("agent-doc admin reload-lib"));
    assert_eq!(
        classify_build_boundary(BuildBoundaryFacts {
            route_supervisor_awaiting_install_recycle: true,
            ..BuildBoundaryFacts::default()
        }),
        Some(BuildBoundary::SenderIsRouteSupervisor)
    );
}
