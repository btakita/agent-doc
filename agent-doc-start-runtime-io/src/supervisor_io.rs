//! Extracted from `write.rs` (large-module split). See parent module for context.

use super::*;

/// `#zombiechild`: is the `/proc/<pid>/stat` line a *running* process?
///
/// `/proc/<pid>` exists for a **zombie** — a process that has exited but whose
/// table entry survives until its parent reaps it. The supervisor is that
/// parent, so a child it never reaps stays visible forever and a bare
/// `Path::new("/proc/{pid}").exists()` answers "alive" for a corpse.
///
/// Observed 2026-08-08 on `src/haiven-dev/tasks/haiven-dev.md`: the Claude child
/// (pid 1905542) died at 22:31 the previous evening and went `[claude]
/// <defunct>`. `child_alive()` kept returning true, so
/// `supervisor_restart_admission` deferred the restart forever and every
/// stale-supervisor recycle re-`execve`d with `via=execve_preserve_child`,
/// preserving a corpse. Each pass opened a fresh PTY master (fd 72 → 75 → 80 …),
/// assigned a new resume id, wrote the whole 70 KB document through the CRDT
/// relay, found no transcript for the id it had just minted, and recycled again
/// — 68 recycles in 27 minutes. The operator, typing into that pane, saw input
/// periodically swallowed and arrow keys echo raw as `^[[A^[[B`, because the
/// process reading their PTY was dead and the terminal was reset every ~10s.
///
/// A pid in the process table is not a live process. `Z` (zombie) and `X`/`x`
/// (dead) are exits; everything else — `R`, `S`, `D`, `T`, `t`, `I` — is a live
/// child that must not be replaced.
///
/// `comm` may itself contain spaces and parentheses, so the state field is the
/// first token after the LAST `)`.
pub(crate) fn proc_stat_reports_live_process(stat: &str) -> bool {
    let Some((_, after_comm)) = stat.rsplit_once(')') else {
        return true;
    };
    !matches!(
        after_comm.split_whitespace().next(),
        Some("Z") | Some("X") | Some("x")
    )
}

impl agent_doc_supervisor_process_io::SupervisorProcessIoState for SupervisorShared {
    fn transition_actor_ready_for_prompt(&self) {
        self.transition_actor_state(
            agent_doc_controller::actor::ActorState::Ready,
            "supervisor",
            "prompt_ready",
        );
    }

    fn transition_actor_waiting_input_for_prompt(&self) {
        self.transition_actor_state(
            agent_doc_controller::actor::ActorState::WaitingInput,
            "supervisor",
            "harness_permission_prompt",
        );
    }

    fn transition_actor_busy_after_prompt(&self) {
        self.transition_actor_state(
            agent_doc_controller::actor::ActorState::Busy,
            "supervisor",
            "harness_permission_prompt_resolved",
        );
    }

    fn actor_waiting_input(&self) -> bool {
        *self.actor_state.lock() == Some(agent_doc_controller::actor::ActorState::WaitingInput)
    }

    fn clear_suppress_stale_ctrl_d_until_prompt(&self) {
        self.suppress_stale_ctrl_d_until_prompt
            .store(false, Ordering::Relaxed);
    }

    fn suppress_stale_ctrl_d_until_prompt(&self) -> bool {
        self.suppress_stale_ctrl_d_until_prompt
            .load(Ordering::Relaxed)
    }

    fn prompt_visible_once(&self) -> bool {
        self.prompt_visible_once.load(Ordering::Relaxed)
    }
}

impl agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryState for SupervisorShared {
    fn inject_pane_id(&self) -> Option<String> {
        self.inject_pane.clone()
    }

    fn harness_binary(&self) -> String {
        self.current_harness()
    }

    fn write_child_pty(&self, bytes: &[u8]) -> Result<(), String> {
        let guard = self.inject_writer.lock();
        match guard.as_ref() {
            Some(writer_arc) => {
                let mut writer = writer_arc.lock();
                writer
                    .write_all_blocking(bytes)
                    .map_err(|err| format!("write error: {err}"))
            }
            None => Err("no active session".to_string()),
        }
    }

    fn begin_prompt_dispatch(
        &self,
        source: &str,
        bytes: &str,
    ) -> agent_doc_supervisor_io::ipc::PromptDispatchAdmission {
        self.begin_prompt_dispatch_projection(source, bytes)
    }

    fn clear_prompt_dispatch_on_failure(&self, key: &str) {
        self.clear_prompt_dispatch_projection_on_failure(key);
    }
}

impl agent_doc_supervisor_io::ipc::SupervisorIpcLifecycleState for SupervisorShared {
    fn actor_waiting_input(&self) -> bool {
        *self.actor_state.lock() == Some(agent_doc_controller::actor::ActorState::WaitingInput)
    }

    fn actor_ready(&self) -> bool {
        *self.actor_state.lock() == Some(agent_doc_controller::actor::ActorState::Ready)
    }

    fn transition_actor_busy(&self, caller: &str, reason: &str) {
        self.transition_actor_state(
            agent_doc_controller::actor::ActorState::Busy,
            caller,
            reason,
        );
    }

    fn transition_actor_waiting_input(&self, caller: &str, reason: &str) {
        self.transition_actor_state(
            agent_doc_controller::actor::ActorState::WaitingInput,
            caller,
            reason,
        );
    }

    fn set_restart_mode(&self, mode: String) {
        *self.restart_mode.lock() = mode;
    }

    fn set_restart_requested(&self, requested: bool) {
        self.restart_requested.store(requested, Ordering::Release);
    }

    fn set_restart_deferred_until_boundary(&self, deferred: bool) {
        self.restart_deferred_until_boundary
            .store(deferred, Ordering::Relaxed);
    }

    fn binary_stale(&self) -> bool {
        self.refresh_binary_stale()
    }

    fn set_restart_reexec(&self, reexec: bool) {
        self.restart_reexec.store(reexec, Ordering::Relaxed);
    }

    fn set_stop_requested(&self, requested: bool) {
        self.stop_requested.store(requested, Ordering::Relaxed);
    }

    fn set_stop_agent_requested(&self, requested: bool) {
        self.stop_agent_requested
            .store(requested, Ordering::Relaxed);
    }

    fn set_document_unclaimed(&self, unclaimed: bool) {
        self.document_unclaimed.store(unclaimed, Ordering::Release);
    }

    fn document_unclaimed(&self) -> bool {
        self.document_unclaimed.load(Ordering::Acquire)
    }

    fn clear_registry_publication_target(&self) {
        *self.registry_publication_target.lock() = None;
    }

    fn kill_child_for_ipc(&self) {
        self.kill_child();
    }

    fn agent_doc_cycle_open(&self) -> bool {
        // `#haivendupsession`: same source the recycle gate reads, so restart and
        // recycle cannot disagree about whether a turn is still in flight. Fail
        // CLOSED — an unreadable projection defers the restart rather than
        // risking a second child on the pane.
        let Some(file) = self
            .actor_runtime
            .as_ref()
            .map(|runtime| runtime.file.clone())
        else {
            return false;
        };
        match agent_doc_cycle_state_io::load_with_closeout_projection(&file) {
            Ok(state) => state.map(|state| state.is_open()).unwrap_or(false),
            Err(_) => true,
        }
    }

    fn agent_doc_cycle_response_captured(&self) -> bool {
        // `#clearcapturedcycle`: the same projection the idle watch reads for
        // `durable_response_captured`. Fail CLOSED — an unreadable projection
        // reports no capture, which keeps the open-cycle gate.
        let Some(file) = self
            .actor_runtime
            .as_ref()
            .map(|runtime| runtime.file.clone())
        else {
            return false;
        };
        match agent_doc_cycle_state_io::load_with_closeout_projection(&file) {
            Ok(Some(state)) => state.is_open() && state.has_durable_response_capture(),
            Ok(None) | Err(_) => false,
        }
    }

    fn deferred_child_replacement_pending(&self) -> bool {
        // Read the request first: it is the release/acquire publication edge
        // for its deferral latch (see `request_supervisor_restart`).
        self.restart_requested.load(Ordering::Acquire)
            && self.restart_deferred_until_boundary.load(Ordering::Relaxed)
            && !self.restart_reexec.load(Ordering::Relaxed)
    }

    fn reclaim_ready_restart_preflight(
        &self,
    ) -> Result<agent_doc_supervisor_io::ipc::ReadyRestartPreflight, String> {
        let Some(file) = self
            .actor_runtime
            .as_ref()
            .map(|runtime| runtime.file.clone())
        else {
            return Ok(agent_doc_supervisor_io::ipc::ReadyRestartPreflight::NoOpenCycle);
        };
        match agent_doc_repair_command_io::cancel_preflight_cycle_after_run_cancel(&file)
            .map_err(|err| format!("{}: {err:#}", file.display()))?
        {
            agent_doc_turn::repair::CancelOutcome::NoOpenCycle => {
                Ok(agent_doc_supervisor_io::ipc::ReadyRestartPreflight::NoOpenCycle)
            }
            agent_doc_turn::repair::CancelOutcome::Abandoned => {
                Ok(agent_doc_supervisor_io::ipc::ReadyRestartPreflight::Abandoned)
            }
            agent_doc_turn::repair::CancelOutcome::Protected => {
                Ok(agent_doc_supervisor_io::ipc::ReadyRestartPreflight::Protected)
            }
        }
    }

    fn child_alive(&self) -> bool {
        let pid = self.child_pid.load(Ordering::Relaxed);
        if pid == 0 || !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return false;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => proc_stat_reports_live_process(&stat),
            // The directory is there but its `stat` is unreadable: keep the
            // historical "entry exists ⇒ alive" answer rather than declaring a
            // running child dead on a transient read error.
            Err(_) => true,
        }
    }

    fn wake_restart_prompt(&self) -> Result<(), String> {
        let pane = self
            .inject_pane
            .as_deref()
            .ok_or_else(|| "supervisor restart prompt has no owned pane".to_string())?;
        agent_doc_tmux_io::configured_tmux()
            .send_keys(pane, "")
            .map_err(|err| format!("failed to wake supervisor restart prompt on {pane}: {err:#}"))
    }
}

impl agent_doc_supervisor_io::ipc::SupervisorIpcSnapshotState for SupervisorShared {
    fn supervisor_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn supervisor_state_label(&self) -> String {
        let state = self.supervisor_state.lock();
        state.as_str().to_string()
    }

    fn actor_state_label(&self) -> Option<String> {
        self.actor_state
            .lock()
            .map(|state| state.as_str().to_string())
    }

    fn actor_session_id(&self) -> Option<String> {
        self.actor_runtime
            .as_ref()
            .map(|runtime| runtime.session_id.clone())
    }

    fn actor_pane_id(&self) -> Option<String> {
        self.actor_runtime
            .as_ref()
            .map(|runtime| runtime.pane_id.clone())
    }

    fn actor_generation(&self) -> Option<u64> {
        self.actor_runtime
            .as_ref()
            .map(|runtime| runtime.generation)
    }

    fn current_harness(&self) -> String {
        SupervisorShared::current_harness(self)
    }

    fn actor_file(&self) -> Option<String> {
        self.actor_runtime
            .as_ref()
            .map(|runtime| runtime.file.display().to_string())
    }

    fn editor_authority_snapshot(&self) -> Option<serde_json::Value> {
        let file = self.actor_runtime.as_ref()?.file.clone();
        let display = file.display().to_string();
        // `#idlewatchtransitionrevision`: a *status* snapshot needs two fields —
        // `live_editors` and `delivery_converged` — and used to obtain them by
        // materializing the entire document, SHA-256ing it, and appending an
        // `ops.log` line with its length and hash, then discarding the text
        // (`..`). One supervisor exists per open document, and this snapshot is
        // served on a status poll, so on this project it was three
        // whole-document materializations every ten seconds, forever, at idle.
        //
        // The compact revision carries both fields and drives no commit barrier.
        // `CurrentRevision` has no `EditorSyncPending`: that state exists only
        // because the text path can find the barrier not ready, and it arrives
        // here as `Current { delivery_converged: false }`, which already reports
        // `in_flight: true`.
        Some(
            match agent_doc_crdt_relay_io::current_revision_for_file(&file) {
                Ok(agent_doc_crdt_relay_io::CurrentRevision::Detached) => serde_json::json!({
                    "file": display,
                    "authority": "detached",
                    "in_flight": false,
                }),
                Ok(agent_doc_crdt_relay_io::CurrentRevision::Current {
                    live_editors,
                    delivery_converged,
                    ..
                }) => serde_json::json!({
                    "file": display,
                    "authority": "lazily_current",
                    "live_editors": live_editors,
                    "delivery_converged": delivery_converged,
                    "in_flight": !delivery_converged,
                }),
                Ok(agent_doc_crdt_relay_io::CurrentRevision::EditorAttachedMissingReplica) => {
                    serde_json::json!({
                        "file": display,
                        "authority": "editor_attached_missing_replica",
                        "in_flight": true,
                    })
                }
                Err(error) => serde_json::json!({
                    "file": display,
                    "authority": "unavailable",
                    "in_flight": true,
                    "error": error.to_string(),
                }),
            },
        )
    }

    fn restart_count(&self) -> u32 {
        self.restart_count.load(Ordering::Relaxed)
    }

    fn cwd_source(&self) -> &'static str {
        self.cwd_source
    }

    fn supervisor_pid(&self) -> u32 {
        self.supervisor_pid
    }

    fn supervisor_instance_id(&self) -> String {
        self.supervisor_instance_id.clone()
    }

    fn child_pid(&self) -> u32 {
        self.child_pid.load(Ordering::Relaxed)
    }
}

impl agent_doc_supervisor_io::ipc::SupervisorIpcHandlerState for SupervisorShared {
    fn capability_dispatch_blocker(&self) -> Option<String> {
        SupervisorShared::capability_dispatch_blocker(self)
    }
}

/// Bind this supervisor's per-session IPC socket to its shared runtime state.
///
/// GH #438: an effectful command's receipt reports the supervisor's local
/// effect and is written before the actor lifecycle publication that follows
/// it, so a stalled project controller cannot hold the receipt past the
/// client's 10s deadline. The publication runs after the receipt, outside
/// `ipc_handoff`, in this supervisor's lifecycle order (the `execve` handoff
/// refuses while it is pending). Read-only `state`/`pid` queries perform no
/// effect, so they skip `ipc_handoff` and never queue behind an effect.
pub(crate) fn start_supervisor_ipc(
    project_root: &Path,
    session_id: &str,
    shared: Arc<SupervisorShared>,
) -> Result<SupervisorIpc> {
    SupervisorIpc::start_with_reply(project_root, session_id, move |method, reply| {
        if agent_doc_supervisor::ipc_protocol::ipc_method_is_query(&method) {
            reply.send(&agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
                method,
                shared.as_ref(),
            ));
            return;
        }
        let deferred = shared.defer_lifecycle_until_reply();
        {
            let _handoff = shared.ipc_handoff.lock();
            let unclaim = method == agent_doc_supervisor::ipc_protocol::IpcMethod::Unclaim;
            let response =
                agent_doc_supervisor_io::ipc::handle_supervisor_ipc(method, shared.as_ref());
            if unclaim && response.ok {
                reply.retire_listener();
            }
            reply.send(&response);
        }
        drop(deferred);
    })
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use agent_doc_config::Config;
    use agent_doc_frontmatter::frontmatter::Frontmatter;
    use agent_doc_hooks_io::fire_doc_hooks;
    use agent_doc_project_config_io as project_config_io;
    use agent_doc_supervisor::ipc_protocol::IpcMethod;
    use std::collections::HashMap;
    use tmux_router::IsolatedTmux;

    #[test]
    fn restart_ipc_refreshes_stale_binary_before_dead_child_relaunch_decision() {
        let mut stale_launch =
            agent_doc_controller_io::project_controller::current_binary_identity()
                .expect("current binary identity");
        stale_launch.len = stale_launch.len.saturating_add(1);
        let mut shared = SupervisorShared::with_actor_runtime(
            "test",
            "stale-restart-instance".to_string(),
            Some(stale_launch),
            "claude",
            None,
            None,
            None,
        );
        shared.supervisor_pid = 0;

        assert!(!shared.binary_freshness.stale());
        agent_doc_supervisor_io::ipc::request_supervisor_restart(&shared, "continue".to_string())
            .expect("request restart");

        assert!(shared.binary_freshness.stale());
        assert!(shared.restart_requested.load(Ordering::Relaxed));
        assert!(!shared.restart_reexec.load(Ordering::Relaxed));
    }

    #[test]
    fn pid_ipc_refreshes_and_returns_binary_freshness_projection() {
        let mut stale_launch =
            agent_doc_controller_io::project_controller::current_binary_identity()
                .expect("current binary identity");
        stale_launch.len = stale_launch.len.saturating_add(1);
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "stale-pid-instance".to_string(),
            Some(stale_launch),
            "claude",
            None,
            None,
            None,
        );

        let response = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(IpcMethod::Pid, &shared);

        assert!(response.ok);
        let data = response.data.expect("pid response data");
        assert_eq!(data["pid"], std::process::id());
        assert_eq!(data["binary_stale"], true);
        assert!(shared.binary_freshness.stale());
    }

    #[test]
    fn restart_ipc_keeps_fresh_binary_on_relaunch_path() {
        let fresh_launch = agent_doc_controller_io::project_controller::current_binary_identity()
            .expect("current binary identity");
        let mut shared = SupervisorShared::with_actor_runtime(
            "test",
            "fresh-restart-instance".to_string(),
            Some(fresh_launch),
            "claude",
            None,
            None,
            None,
        );
        shared.supervisor_pid = 0;

        agent_doc_supervisor_io::ipc::request_supervisor_restart(&shared, "continue".to_string())
            .expect("request restart");

        assert!(!shared.binary_freshness.stale());
        assert!(shared.restart_requested.load(Ordering::Relaxed));
        assert!(!shared.restart_reexec.load(Ordering::Relaxed));
    }

    #[test]
    fn handle_ipc_inject_normalizes_submit_newline_before_writing() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));

        let response = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Inject {
                bytes: "agent-doc tasks/software/tsift.md\n".to_string(),
            },
            shared.as_ref(),
        );

        assert!(response.ok);
        assert_eq!(
            written.lock().as_slice(),
            b"agent-doc tasks/software/tsift.md\r"
        );
    }

    /// `#netadv5` R8: the inject's 10s effect receipt timed out after the bytes
    /// were delivered, the supervisor re-exec'd (process memory gone), and the
    /// caller re-sent. The durable admission key must suppress the duplicate;
    /// after Ready the next inject is delivered (eventual progress).
    #[test]
    fn inject_dedupe_survives_supervisor_reexec() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("reexec.md");
        std::fs::write(&doc, "# reexec\n").unwrap();
        let make_shared = |instance: &str, written: Arc<Mutex<Vec<u8>>>| {
            let runtime = SessionActorRuntime {
                project_root: dir.path().to_path_buf(),
                file: doc.clone(),
                session_id: "reexec-session".to_string(),
                pane_id: "%1".to_string(),
                generation: 4,
            };
            let shared = Arc::new(SupervisorShared::with_actor_runtime(
                "test",
                instance.to_string(),
                None,
                "claude",
                Some(runtime),
                Some(agent_doc_controller::actor::ActorState::Ready),
                None,
            ));
            *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(
                Box::new(RecordingWriter(written)),
            ))));
            shared
        };
        let bytes = "agent-doc tasks/reexec.md\n";
        let written_before = Arc::new(Mutex::new(Vec::new()));
        let before = make_shared("before-reexec", written_before.clone());
        assert_eq!(
            agent_doc_supervisor_io::ipc::deliver_supervisor_inject(
                before.as_ref(),
                bytes,
                "ipc_inject"
            )
            .unwrap(),
            agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryOutcome::Delivered
        );
        drop(before);

        // Re-exec: a fresh process image with empty memory.
        let written_after = Arc::new(Mutex::new(Vec::new()));
        let after = make_shared("after-reexec", written_after.clone());
        assert_eq!(
            agent_doc_supervisor_io::ipc::deliver_supervisor_inject(
                after.as_ref(),
                bytes,
                "ipc_inject"
            )
            .unwrap(),
            agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryOutcome::DuplicateSuppressed
        );
        assert!(
            written_after.lock().is_empty(),
            "the retransmit wrote nothing"
        );

        // The turn completes: Ready retires the admission; a new inject lands.
        *after.prompt_dispatch_projection.lock() = None;
        after.clear_durable_prompt_dispatch_key(None);
        assert_eq!(
            agent_doc_supervisor_io::ipc::deliver_supervisor_inject(
                after.as_ref(),
                bytes,
                "ipc_inject"
            )
            .unwrap(),
            agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryOutcome::Delivered
        );
    }

    #[test]
    fn handle_ipc_inject_suppresses_duplicate_before_ready_projection_clears() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("projection.md");
        std::fs::write(&doc, "# projection\n").unwrap();
        let runtime = SessionActorRuntime {
            project_root: dir.path().to_path_buf(),
            file: doc,
            session_id: "projection-session".to_string(),
            pane_id: "%1".to_string(),
            generation: 9,
        };
        let shared = Arc::new(SupervisorShared::with_actor_runtime(
            "test",
            "projection-instance".to_string(),
            None,
            "claude",
            Some(runtime),
            Some(agent_doc_controller::actor::ActorState::Ready),
            None,
        ));
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));

        let bytes = "agent-doc tasks/software/tsift.md\n";
        let first = agent_doc_supervisor_io::ipc::deliver_supervisor_inject(
            shared.as_ref(),
            bytes,
            "ipc_inject",
        );
        let duplicate = agent_doc_supervisor_io::ipc::deliver_supervisor_inject(
            shared.as_ref(),
            bytes,
            "ipc_inject",
        );

        assert_eq!(
            first.unwrap(),
            agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryOutcome::Delivered
        );
        assert_eq!(
            duplicate.unwrap(),
            agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryOutcome::DuplicateSuppressed
        );
        assert!(shared.prompt_dispatch_grace_active(std::time::Duration::from_secs(15)));
        assert_eq!(
            written.lock().as_slice(),
            b"agent-doc tasks/software/tsift.md\r"
        );

        *shared.prompt_dispatch_projection.lock() = None;
        shared.clear_durable_prompt_dispatch_key(None);
        let after_ready = agent_doc_supervisor_io::ipc::deliver_supervisor_inject(
            shared.as_ref(),
            bytes,
            "ipc_inject",
        );
        assert_eq!(
            after_ready.unwrap(),
            agent_doc_supervisor_io::ipc::SupervisorInjectDeliveryOutcome::Delivered
        );
        assert_eq!(
            written.lock().as_slice(),
            b"agent-doc tasks/software/tsift.md\ragent-doc tasks/software/tsift.md\r"
        );
    }

    #[test]
    fn handle_ipc_inject_allows_pending_capability_proof() {
        // `#capproofbg`: a *pending* managed-capability proof no longer blocks
        // dispatch. The `Inject` is delivered immediately (here to a recording PTY
        // writer) while the proof runs in the background; only a proven FAILURE
        // gates the inject (`handle_ipc_inject_rejects_failed_capability_proof`).
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared.set_capability_proof_gate(CapabilityProofGate::Pending, None);
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));
        let response = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Inject {
                bytes: "agent-doc tasks/software/tsift.md\n".to_string(),
            },
            shared.as_ref(),
        );

        assert!(response.ok, "{response:?}");
        assert_eq!(
            written.lock().as_slice(),
            b"agent-doc tasks/software/tsift.md\r"
        );
    }
    #[test]
    fn handle_ipc_inject_rejects_failed_capability_proof() {
        // The dispatch gate still fails closed on a proven proof FAILURE — a
        // failed proof must remain visible and block dispatch (`#tsiftmdcrash`).
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared.set_capability_proof_gate(
            CapabilityProofGate::Failed,
            Some("network denied".to_string()),
        );
        let response = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Inject {
                bytes: "agent-doc tasks/software/tsift.md\n".to_string(),
            },
            shared.as_ref(),
        );

        assert!(!response.ok);
        assert!(
            response
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("capability proof failed"),
            "{response:?}"
        );
    }
    #[test]
    fn handle_ipc_clear_bypasses_failed_capability_proof() {
        // #codex-capability-proof-unrecoverable: with the gate `Failed`, an
        // `Inject` is refused by the dispatch gate but `Clear` is delivered
        // (here to a recording PTY writer) without the gate error.
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared.set_capability_proof_gate(
            CapabilityProofGate::Failed,
            Some("network denied".to_string()),
        );

        let inject = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Inject {
                bytes: "/clear".to_string(),
            },
            shared.as_ref(),
        );
        assert!(!inject.ok);
        assert!(
            inject
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("capability proof failed"),
            "{inject:?}"
        );

        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));
        let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Clear {
                bytes: "/clear".to_string(),
            },
            shared.as_ref(),
        );
        assert!(clear.ok, "clear must bypass the dispatch gate: {clear:?}");
        // Delivery matches the Inject path: trailing-newline normalization only,
        // no spurious CR added when the control text has none.
        assert_eq!(written.lock().as_slice(), b"/clear");
    }

    #[test]
    fn handle_ipc_clear_at_ready_prompt_arms_fresh_restart_without_typing_clear() {
        // A live route-owned session showed Codex consume `/clear`, exit 0, and let
        // the completion path stop the supervisor. Ready is an idle prompt boundary
        // too, so clear must use the same supervised fresh restart as waiting-input
        // rather than writing control text to the child.
        let shared = Arc::new(SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            None,
        ));
        let mut child = LiveTestChild::spawn();
        shared.child_pid.store(child.pid(), Ordering::Relaxed);
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));

        let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Clear {
                bytes: "/clear".to_string(),
            },
            shared.as_ref(),
        );

        assert!(clear.ok, "ready clear must arm a fresh restart: {clear:?}");
        assert_eq!(
            clear
                .data
                .as_ref()
                .and_then(|data| data["restart_fresh"].as_bool()),
            Some(true),
        );
        // `#idleclearrestart`: Codex keeps the restart because its `/clear`
        // exits the process — not because the child was absent.
        assert_eq!(
            clear.data.as_ref().and_then(|data| data["reason"].as_str()),
            Some("harness_clear_exits_process"),
        );
        child.reap();
        assert!(shared.restart_requested.load(Ordering::Relaxed));
        // `#idlecleartriggerinject`: the fresh restart carries operator-Clear
        // provenance so the relaunch can skip the unrequested document trigger.
        assert_eq!(*shared.restart_mode.lock(), "clear:fresh");
        let intent =
            agent_doc_supervisor_io::ipc::RestartIntent::decode(shared.restart_mode.lock().clone());
        assert_eq!(intent.mode, "fresh");
        assert!(intent.operator_clear);
        assert!(!intent.restart_agent);
        assert!(written.lock().is_empty(), "must not type /clear into Codex");
    }

    /// `#clearcapturedcycle` production wiring: a Codex supervisor at its ready
    /// prompt whose document holds an open cycle on disk. With the response
    /// durably captured (the 2026-10-16 `tasks/sdk.md` shape, closeout blocked
    /// on `editor_holds_unmerged_visible_text`), Clear replaces the child now.
    /// Before capture the child still owns the cycle and the clear is latched
    /// — and the answer says so instead of letting the client print "Cleared".
    #[test]
    fn clear_ipc_crosses_a_captured_open_cycle_but_latches_an_uncaptured_one() {
        for captured in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let doc = dir.path().join("sdk.md");
            std::fs::write(&doc, "# sdk\n").unwrap();
            let opened =
                agent_doc_cycle_state_io::start_preflight(&doc, Some("# sdk\n"), Some("# sdk\n"))
                    .unwrap();
            if captured {
                let state = agent_doc_cycle_state_io::mark_response_captured(
                    &doc,
                    "response_captured",
                    Some("# sdk\n"),
                    Some("# sdk\n"),
                    "response-sha",
                    Some(&opened.cycle_id),
                )
                .unwrap();
                assert!(state.has_durable_response_capture());
            }
            let runtime = SessionActorRuntime {
                project_root: dir.path().to_path_buf(),
                file: doc.clone(),
                session_id: "sdk-session".to_string(),
                pane_id: "%180".to_string(),
                generation: 72,
            };
            let shared = Arc::new(SupervisorShared::with_actor_runtime(
                "test",
                "clear-captured-cycle".to_string(),
                None,
                "codex",
                Some(runtime),
                Some(agent_doc_controller::actor::ActorState::Ready),
                None,
            ));
            let mut child = LiveTestChild::spawn();
            shared.child_pid.store(child.pid(), Ordering::Relaxed);

            let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
                IpcMethod::Clear {
                    bytes: "/clear".to_string(),
                },
                shared.as_ref(),
            );

            assert!(clear.ok, "captured={captured}: {clear:?}");
            let data = clear.data.expect("clear data");
            assert_eq!(data["restart_fresh"], true, "captured={captured}");
            assert_eq!(data["reason"], "harness_clear_exits_process");
            assert_eq!(
                data["captured_cycle_crossed"], captured,
                "captured={captured}"
            );
            assert_eq!(
                data["deferred_until_cycle_closes"], !captured,
                "captured={captured}"
            );
            assert!(shared.restart_requested.load(Ordering::Acquire));
            assert_eq!(
                shared
                    .restart_deferred_until_boundary
                    .load(Ordering::Relaxed),
                !captured,
                "captured={captured}"
            );
            assert_eq!(*shared.restart_mode.lock(), "clear:fresh");
            // The capture crosses only the harness context: the cycle stays
            // open for the supervisor's keyed closeout.
            assert!(
                agent_doc_cycle_state_io::load(&doc)
                    .unwrap()
                    .is_some_and(|state| state.is_open()),
                "captured={captured}"
            );
            child.reap();
        }
    }

    /// A short-lived real child process standing in for the harness, so
    /// `child_alive()` reads a live `/proc/<pid>` and a restart's SIGTERM never
    /// reaches the test process itself.
    struct LiveTestChild(std::process::Child);

    impl LiveTestChild {
        fn spawn() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .expect("spawn stand-in harness child"),
            )
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn running(&mut self) -> bool {
            matches!(self.0.try_wait(), Ok(None))
        }

        fn reap(&mut self) {
            if let Err(err) = self.0.kill() {
                eprintln!("stand-in child kill: {err}");
            }
            if let Err(err) = self.0.wait() {
                eprintln!("stand-in child wait: {err}");
            }
        }
    }

    impl Drop for LiveTestChild {
        fn drop(&mut self) {
            if self.running() {
                self.reap();
            }
        }
    }

    /// `#idleclearrestart`: Clear Session Context at an idle Claude prompt types
    /// `/clear` into the SAME live child — never a supervised restart, which
    /// killed the child's background agents/shells with no report (2026-10-11
    /// live test: a background agent stopped at 12/40 ticks).
    #[test]
    fn handle_ipc_clear_at_ready_claude_prompt_types_clear_into_the_live_child() {
        for harness in ["claude", "opencode"] {
            let shared = Arc::new(SupervisorShared::with_actor_runtime(
                "test",
                "test-instance".to_string(),
                None,
                harness,
                None,
                Some(agent_doc_controller::actor::ActorState::Ready),
                None,
            ));
            let mut child = LiveTestChild::spawn();
            shared.child_pid.store(child.pid(), Ordering::Relaxed);
            let written = Arc::new(Mutex::new(Vec::new()));
            *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(
                Box::new(RecordingWriter(written.clone())),
            ))));
            let command =
                agent_doc_harness::HarnessConfig::from_agent_name(harness).context_clear_command();

            let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
                IpcMethod::Clear {
                    bytes: command.to_string(),
                },
                shared.as_ref(),
            );

            assert!(
                clear.ok,
                "{harness}: idle clear must be delivered: {clear:?}"
            );
            assert_eq!(
                clear
                    .data
                    .as_ref()
                    .and_then(|data| data["restart_fresh"].as_bool()),
                Some(false),
                "{harness}"
            );
            assert_eq!(
                clear
                    .data
                    .as_ref()
                    .and_then(|data| data["delivery"].as_str()),
                Some("native_clear"),
                "{harness}"
            );
            assert_eq!(written.lock().as_slice(), command.as_bytes(), "{harness}");
            assert!(
                !shared.restart_requested.load(Ordering::Relaxed),
                "{harness}: an idle clear must not arm a restart"
            );
            assert!(
                child.running(),
                "{harness}: the harness child must survive an idle clear"
            );
            child.reap();
        }
    }

    /// `#grokclearfork`: an idle ready Grok child must not be typed `/clear`.
    /// That slash is `/new` and starts a second live session in the same
    /// process. Operator Clear replaces the child (`clear:fresh`) and names
    /// the fork reason, distinct from Codex's process-exit reason.
    #[test]
    fn handle_ipc_clear_at_ready_grok_prompt_restarts_without_typing_clear() {
        let shared = Arc::new(SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "grok",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            None,
        ));
        let mut child = LiveTestChild::spawn();
        shared.child_pid.store(child.pid(), Ordering::Relaxed);
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));

        let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Clear {
                bytes: "/clear".to_string(),
            },
            shared.as_ref(),
        );

        assert!(
            clear.ok,
            "ready grok clear must arm a fresh restart: {clear:?}"
        );
        assert_eq!(
            clear
                .data
                .as_ref()
                .and_then(|data| data["restart_fresh"].as_bool()),
            Some(true),
        );
        assert_eq!(
            clear.data.as_ref().and_then(|data| data["reason"].as_str()),
            Some("native_clear_forks_session"),
        );
        child.reap();
        assert!(shared.restart_requested.load(Ordering::Relaxed));
        assert_eq!(*shared.restart_mode.lock(), "clear:fresh");
        let intent =
            agent_doc_supervisor_io::ipc::RestartIntent::decode(shared.restart_mode.lock().clone());
        assert_eq!(intent.mode, "fresh");
        assert!(intent.operator_clear);
        assert!(!intent.restart_agent);
        assert!(written.lock().is_empty(), "must not type /clear into Grok");
    }

    /// `#bgclearpolicy`: queue auto-clear types the native clear into the SAME
    /// live Claude/OpenCode child (its background agents and shells survive)
    /// and gives Codex — whose `/clear` exits the process — and Grok — whose
    /// `/clear` forks a second live session (`#grokclearfork`) — a supervised
    /// fresh restart, never a typed `/clear`.
    #[test]
    fn queue_auto_clear_types_into_claude_and_opencode_and_restarts_codex() {
        use agent_doc_queue::queue_auto_clear::QueueAutoClearDelivery;
        for harness_name in ["claude", "opencode", "codex", "grok"] {
            let shared = Arc::new(SupervisorShared::with_actor_runtime(
                "test",
                "test-instance".to_string(),
                None,
                harness_name,
                None,
                Some(agent_doc_controller::actor::ActorState::Ready),
                None,
            ));
            let mut child = LiveTestChild::spawn();
            let pid = child.pid();
            shared.child_pid.store(pid, Ordering::Relaxed);
            let written = Arc::new(Mutex::new(Vec::new()));
            *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(
                Box::new(RecordingWriter(written.clone())),
            ))));
            let harness = agent_doc_harness::HarnessConfig::from_agent_name(harness_name);
            let stop = std::sync::atomic::AtomicBool::new(false);

            let (delivery, effect) =
                crate::idle_watch::deliver_queue_auto_clear_effect(&shared, &stop, &harness);

            if harness_name == "codex" || harness_name == "grok" {
                assert_eq!(
                    delivery,
                    QueueAutoClearDelivery::RestartFresh,
                    "{harness_name}"
                );
                assert_eq!(
                    effect,
                    crate::idle_watch::QueueAutoClearEffect::RestartRequested,
                    "{harness_name}"
                );
                assert!(
                    written.lock().is_empty(),
                    "{harness_name}: must not type /clear"
                );
                assert!(
                    shared.restart_requested.load(Ordering::Relaxed),
                    "{harness_name}"
                );
                let intent = agent_doc_supervisor_io::ipc::RestartIntent::decode(
                    shared.restart_mode.lock().clone(),
                );
                assert_eq!(intent.mode, "fresh");
                assert!(
                    !intent.operator_clear,
                    "an auto-clear restart re-triggers the document so the next head dispatches"
                );
                assert!(!intent.restart_agent);
                child.reap();
            } else {
                assert_eq!(
                    delivery,
                    QueueAutoClearDelivery::TypeNativeClear,
                    "{harness_name}"
                );
                assert_eq!(
                    effect,
                    crate::idle_watch::QueueAutoClearEffect::Typed,
                    "{harness_name}"
                );
                let typed = String::from_utf8_lossy(&written.lock()).into_owned();
                assert!(
                    typed.starts_with(harness.context_clear_command()),
                    "{harness_name}: typed {typed:?}"
                );
                assert!(
                    !shared.restart_requested.load(Ordering::Relaxed),
                    "{harness_name}: auto-clear must not restart the child"
                );
                assert!(
                    child.running(),
                    "{harness_name}: the same child (pid {pid}) must survive the clear"
                );
                assert_eq!(
                    shared.child_pid.load(Ordering::Relaxed),
                    pid,
                    "{harness_name}"
                );
                child.reap();
            }
        }
    }

    #[test]
    fn handle_ipc_stop_bypasses_failed_capability_proof() {
        // Stopping a session is recovery, not dispatch: it must succeed even
        // when the capability proof failed.
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared.set_capability_proof_gate(
            CapabilityProofGate::Failed,
            Some("network denied".to_string()),
        );
        let response = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Stop { graceful: false },
            shared.as_ref(),
        );
        assert!(response.ok, "{response:?}");
        assert!(shared.stop_requested.load(Ordering::Relaxed));
    }

    /// GH #438 stand-in for a project controller whose `mark_lifecycle` RPC is
    /// stalled. Each publication records its entry, then blocks until released.
    struct StalledLifecycleController {
        released: Arc<(Mutex<bool>, parking_lot::Condvar)>,
        entered: Arc<Mutex<Vec<(agent_doc_controller::actor::ActorState, String)>>>,
    }

    impl StalledLifecycleController {
        fn install(shared: &SupervisorShared) -> Self {
            let released = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
            let entered = Arc::new(Mutex::new(Vec::new()));
            let (gate, log) = (released.clone(), entered.clone());
            *shared.lifecycle_publisher_for_test.lock() = Some(Arc::new(
                move |state: agent_doc_controller::actor::ActorState,
                      _caller: &str,
                      reason: &str| {
                    log.lock().push((state, reason.to_string()));
                    let (lock, turn) = &*gate;
                    let mut released = lock.lock();
                    while !*released {
                        turn.wait(&mut released);
                    }
                    anyhow::bail!("stalled test controller answered late")
                },
            ));
            Self { released, entered }
        }

        fn entered(&self) -> Vec<(agent_doc_controller::actor::ActorState, String)> {
            self.entered.lock().clone()
        }

        fn release(&self) {
            let (lock, turn) = &*self.released;
            *lock.lock() = true;
            turn.notify_all();
        }
    }

    impl Drop for StalledLifecycleController {
        fn drop(&mut self) {
            self.release();
        }
    }

    fn gh438_shared(dir: &Path) -> Arc<SupervisorShared> {
        let doc = dir.join("gh438.md");
        std::fs::write(&doc, "# gh438\n").unwrap();
        Arc::new(SupervisorShared::with_actor_runtime(
            "test",
            "gh438-instance".to_string(),
            None,
            "claude",
            Some(SessionActorRuntime {
                project_root: dir.to_path_buf(),
                file: doc,
                session_id: "gh438-session".to_string(),
                pane_id: "%438".to_string(),
                generation: 7,
            }),
            Some(agent_doc_controller::actor::ActorState::Ready),
            None,
        ))
    }

    /// GH #438: `session stop-agent` / `session clear` failed with
    /// `supervisor response timeout (10.0s)` after a successful connect. The
    /// effectful handler published the actor lifecycle to the project
    /// controller (`mark_lifecycle`: connect-or-launch, a 5s RPC, then up to
    /// minutes of handoff-refusal retries) before it answered (Stop Agent even
    /// before it killed the child), and every handler, `pid`/`state` queries
    /// included, held `ipc_handoff` for that whole time. A stalled controller
    /// therefore held the receipt hostage and starved every query queued behind
    /// it. The receipt must report the local effect without waiting on the
    /// controller, queries must not queue behind an effect, and the deferred
    /// publication must still reach the controller before any later lifecycle
    /// transition of this supervisor.
    fn assert_effect_receipt_outruns_stalled_publication(
        method: IpcMethod,
        deferred: (agent_doc_controller::actor::ActorState, &str),
        effect_landed: impl Fn(&SupervisorShared) -> bool,
    ) {
        use agent_doc_controller::actor::ActorState;
        let dir = tempfile::tempdir().unwrap();
        let shared = gh438_shared(dir.path());
        let controller = StalledLifecycleController::install(&shared);
        let mut ipc =
            start_supervisor_ipc(dir.path(), "gh438-session", shared.clone()).expect("ipc");
        let sock = agent_doc_supervisor_io::ipc::socket_path(dir.path(), "gh438-session");

        let (tx, rx) = std::sync::mpsc::channel();
        let client_sock = sock.clone();
        std::thread::spawn(move || {
            let _ = tx.send(
                agent_doc_supervisor_io::ipc::send_command(&client_sock, &method)
                    .map_err(|err| format!("{err:#}")),
            );
        });
        let receipt = rx.recv_timeout(Duration::from_secs(3));
        let pid =
            agent_doc_supervisor_io::ipc::probe_supervisor_pid(&sock, Duration::from_millis(1500))
                .map_err(|err| format!("{err:#}"));

        // A later supervisor transition (the child-exit / prompt path) issued
        // while the deferred publication is still stalled.
        let later_shared = shared.clone();
        let later = std::thread::spawn(move || {
            later_shared.transition_actor_state(ActorState::Ready, "supervisor", "prompt_ready");
        });
        std::thread::sleep(Duration::from_millis(200));
        let entered_while_stalled = controller.entered();
        controller.release();
        later.join().expect("later transition");
        let entered = controller.entered();
        ipc.stop();

        let receipt = receipt.expect("the effect receipt waited on the stalled controller");
        let receipt = receipt.expect("effect command");
        assert!(receipt.ok, "{receipt:?}");
        assert!(
            effect_landed(&shared),
            "the local effect ran before the receipt"
        );
        assert!(pid.is_ok(), "pid query queued behind the effect: {pid:?}");
        assert_eq!(
            entered_while_stalled,
            vec![(deferred.0, deferred.1.to_string())],
            "only the deferred publication may be in flight; a later transition waits its turn"
        );
        assert_eq!(
            entered,
            vec![
                (deferred.0, deferred.1.to_string()),
                (ActorState::Ready, "prompt_ready".to_string()),
            ],
            "the deferred publication reaches the controller before any later one"
        );
    }

    #[test]
    fn stop_agent_receipt_does_not_wait_on_a_stalled_controller() {
        assert_effect_receipt_outruns_stalled_publication(
            IpcMethod::StopAgent { reason: None },
            (
                agent_doc_controller::actor::ActorState::WaitingInput,
                "ipc_stop_agent_requested",
            ),
            |shared| shared.stop_agent_requested.load(Ordering::Relaxed),
        );
    }

    #[test]
    fn clear_receipt_does_not_wait_on_a_stalled_controller() {
        // No live child: the operator Clear is served by the fresh restart.
        assert_effect_receipt_outruns_stalled_publication(
            IpcMethod::Clear {
                bytes: "/clear".to_string(),
            },
            (
                agent_doc_controller::actor::ActorState::Busy,
                "ipc_restart_requested",
            ),
            |shared| shared.restart_requested.load(Ordering::Acquire),
        );
    }

    /// Unclaim parks the supervisor off the document. The child stays alive,
    /// the registry retry target is dropped, and a later lifecycle publish
    /// must not run — a closed-generation error is retryable and a
    /// compare-and-swap failure would retire and kill the child.
    #[test]
    fn unclaim_keeps_the_child_and_stops_document_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("sdk-dev.md");
        std::fs::write(&doc, "# sdk-dev\n").unwrap();
        let shared = Arc::new(SupervisorShared::with_actor_runtime(
            "test",
            "unclaim-instance".to_string(),
            None,
            "grok",
            Some(SessionActorRuntime {
                project_root: dir.path().to_path_buf(),
                file: doc.clone(),
                session_id: "unclaim-session".to_string(),
                pane_id: "%9".to_string(),
                generation: 7,
            }),
            Some(agent_doc_controller::actor::ActorState::Ready),
            None,
        ));
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        shared.child_pid.store(pid, Ordering::Relaxed);
        *shared.registry_publication_target.lock() =
            Some(agent_doc_start_io::StartSupervisorRegistryTarget {
                file: doc.clone(),
                canonical: doc,
                project_root: dir.path().to_path_buf(),
                session_id: "unclaim-session".to_string(),
                pane_id: "%9".to_string(),
                pane_window: "@1".to_string(),
                cwd: dir.path().display().to_string(),
                supervisor_instance_id: "unclaim-instance".to_string(),
            });

        let response = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Unclaim,
            shared.as_ref(),
        );
        assert!(response.ok, "{response:?}");
        let data = response.data.expect("unclaim receipt");
        assert_eq!(data["document_unclaimed"], true);
        assert_eq!(data["child_kept"], true);
        assert!(shared.document_unclaimed());
        assert!(!shared.stop_requested.load(Ordering::Relaxed));
        assert!(!shared.stop_agent_requested.load(Ordering::Relaxed));
        assert!(shared.registry_publication_target.lock().is_none());
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "unclaim killed the child"
        );

        let inject = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Inject {
                bytes: "continue".to_string(),
            },
            shared.as_ref(),
        );
        assert!(!inject.ok, "{inject:?}");
        assert!(
            inject
                .error
                .as_deref()
                .unwrap_or("")
                .contains("document unclaimed"),
            "{inject:?}"
        );
        let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
            IpcMethod::Clear {
                bytes: "/clear".to_string(),
            },
            shared.as_ref(),
        );
        assert!(!clear.ok, "{clear:?}");

        *shared.lifecycle_publisher_for_test.lock() = Some(Arc::new(|_state, _caller, _reason| {
            panic!("unclaim must not publish a lifecycle transition");
        }));
        shared.publish_actor_state(
            agent_doc_controller::actor::ActorState::Closed,
            "session_unclaim",
            "unclaim_for_agent_switch",
        );
        assert!(!shared.stop_requested.load(Ordering::Relaxed));

        let stop = AtomicBool::new(false);
        let harness = agent_doc_harness::HarnessConfig::grok();
        assert_eq!(
            auto_trigger_inject_command(&shared, &stop, "continue", &harness),
            AutoTriggerOutcome::Cancelled
        );
        assert_eq!(
            auto_trigger_clear_command(&shared, &stop, "/clear"),
            AutoTriggerOutcome::Cancelled
        );
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "a later publish killed the child"
        );

        child.kill().expect("stop the sleep child");
        child.wait().expect("reap the sleep child");
    }

    #[test]
    fn unclaim_receipt_releases_socket_before_successor_starts() {
        let dir = tempfile::tempdir().expect("private supervisor directory");
        let shared = Arc::new(SupervisorShared::new("grok", "parked-instance".to_string()));
        let mut parked = start_supervisor_ipc(dir.path(), "session", Arc::clone(&shared))
            .expect("start old supervisor IPC");
        let socket = parked.path().to_path_buf();
        let receipt = agent_doc_supervisor_io::ipc::send_command(&socket, &IpcMethod::Unclaim)
            .expect("get unclaim receipt");
        assert!(receipt.ok, "{receipt:?}");
        assert!(shared.document_unclaimed());
        assert!(!socket.exists(), "unclaim kept the document socket");

        let successor = Arc::new(SupervisorShared::new(
            "codex",
            "successor-instance".to_string(),
        ));
        let _active =
            start_supervisor_ipc(dir.path(), "session", successor).expect("rebind document socket");
        parked.stop();
        drop(parked);
        let state = agent_doc_supervisor_io::ipc::send_command(&socket, &IpcMethod::Pid)
            .expect("parked supervisor cleanup removed its successor's socket");
        assert!(state.ok, "{state:?}");
        assert_eq!(
            state.data.expect("successor pid receipt")["supervisor_instance_id"],
            "successor-instance"
        );
    }

    /// GH #438 review: `state`/`pid` must answer while an effectful handler
    /// holds `ipc_handoff`. The receipt tests above probe `pid` only after the
    /// handler released the gate, so they pass with or without the bypass. The
    /// gate is still held through effects that can be slow (tmux send, a PTY
    /// write, the restart preflight's queue-edit guard); this test holds it for
    /// the whole probe.
    #[test]
    fn state_and_pid_queries_answer_while_an_effect_holds_ipc_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let shared = gh438_shared(dir.path());
        let mut ipc =
            start_supervisor_ipc(dir.path(), "gh438-session", shared.clone()).expect("ipc");
        let sock = agent_doc_supervisor_io::ipc::socket_path(dir.path(), "gh438-session");

        let handoff = shared.ipc_handoff.lock();
        let budget = Duration::from_secs(2);
        let pid = agent_doc_supervisor_io::ipc::probe_supervisor_pid(&sock, budget)
            .map_err(|err| format!("{err:#}"));
        let state_sock = sock.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(
                agent_doc_supervisor_io::ipc::send_command(&state_sock, &IpcMethod::State)
                    .map_err(|err| format!("{err:#}")),
            );
        });
        let state = rx.recv_timeout(budget + Duration::from_millis(500));
        drop(handoff);
        ipc.stop();

        let pid = pid.expect("pid query queued behind the held ipc_handoff");
        assert!(pid.ok, "{pid:?}");
        let state = state
            .expect("state query hung behind the held ipc_handoff")
            .expect("state query queued behind the held ipc_handoff");
        assert!(state.ok, "{state:?}");
    }

    /// GH #438 review: the publication moved after the effect, so a Stop Agent
    /// or Restart kills the child before the controller can answer that a newer
    /// generation owns the document. The host loop's next lifecycle transition
    /// (the relaunch's `restart_*_spawn`, or `stop_agent_prompt`) waits behind
    /// that deferred publication and must then report the retirement: the next
    /// spawn clears `stop_requested`, so the flag alone would let a retired
    /// generation host a live harness beside the new owner.
    #[test]
    fn host_loop_transition_after_a_deferred_retirement_refuses_the_relaunch() {
        use agent_doc_controller::actor::ActorState;
        let dir = tempfile::tempdir().unwrap();
        let shared = gh438_shared(dir.path());
        let released = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
        let entered = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let (gate, log) = (released.clone(), entered.clone());
            *shared.lifecycle_publisher_for_test.lock() = Some(Arc::new(
                move |_state: ActorState, _caller: &str, reason: &str| {
                    log.lock().push(reason.to_string());
                    let (lock, turn) = &*gate;
                    let mut released = lock.lock();
                    while !*released {
                        turn.wait(&mut released);
                    }
                    anyhow::bail!(
                        "controller actor generation compare-and-swap failed: expected 7, found 8"
                    )
                },
            ));
        }
        let release = || {
            let (lock, turn) = &*released;
            *lock.lock() = true;
            turn.notify_all();
        };
        let mut ipc =
            start_supervisor_ipc(dir.path(), "gh438-session", shared.clone()).expect("ipc");
        let sock = agent_doc_supervisor_io::ipc::socket_path(dir.path(), "gh438-session");

        let receipt = agent_doc_supervisor_io::ipc::send_command(
            &sock,
            &IpcMethod::StopAgent { reason: None },
        );
        // The child is gone and the run loop reaches its next transition while
        // the deferred publication is still waiting on the controller.
        let host_shared = shared.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let host = std::thread::spawn(move || {
            let _ = tx.send(host_shared.transition_actor_state_owning_generation(
                ActorState::Busy,
                "supervisor",
                "restart_continue_spawn",
            ));
        });
        let answered_early = rx.recv_timeout(Duration::from_millis(300)).ok();
        release();
        let owns_generation = rx.recv_timeout(Duration::from_secs(3));
        host.join().expect("host-loop transition");
        ipc.stop();

        let receipt = receipt.expect("stop_agent receipt");
        assert!(receipt.ok, "{receipt:?}");
        assert_eq!(
            answered_early, None,
            "the host-loop transition must wait behind the deferred publication"
        );
        assert_eq!(
            owns_generation,
            Ok(false),
            "a generation retired by the deferred publication must refuse the relaunch"
        );
        assert!(shared.stop_requested.load(Ordering::Relaxed));
        assert_eq!(
            entered.lock().clone(),
            vec!["ipc_stop_agent_requested".to_string()],
            "a retired generation publishes nothing after the retirement"
        );
    }

    /// GH #438 review: the host loop must act on that answer at both places a
    /// child can come back: the relaunch transition (every restart path runs
    /// it before spawning) and the Stop Agent keepalive prompt.
    #[test]
    fn host_loop_checks_generation_ownership_before_relaunching() {
        let source = include_str!("run.rs");
        let relaunch = source
            .split_once("let restart_reason = if first_run {")
            .and_then(|(_, tail)| tail.split_once("// `#agentreloadrestart` Phase 1b"))
            .map(|(body, _)| body)
            .expect("the relaunch transition must remain discoverable");
        let keepalive = source
            .split_once("PostChildExitAction::StopAgentKeepalive =>")
            .and_then(|(_, tail)| tail.split_once("prompt_for_restart_or_quit("))
            .map(|(body, _)| body)
            .expect("the Stop Agent keepalive prompt must remain discoverable");
        for (site, body) in [("relaunch", relaunch), ("stop_agent keepalive", keepalive)] {
            assert!(
                body.contains("transition_actor_state_owning_generation(")
                    && body.contains("break \"actor_generation_retired\";"),
                "the {site} path must stop when its transition reports a retired generation"
            );
        }
    }

    #[test]
    fn zombie_child_is_not_alive() {
        // #zombiechild: `/proc/<pid>` exists for a corpse the supervisor has not
        // reaped, so the state field is the only liveness answer. A dead child
        // read as alive pins `supervisor_restart_admission` and turns every
        // stale-supervisor recycle into an `execve_preserve_child` over nothing.
        assert!(!proc_stat_reports_live_process(
            "1905542 (claude) Z 1809406 1809406 0 -1 4194304 0 0 0 0"
        ));
        assert!(!proc_stat_reports_live_process("42 (x) X 1 1 0"));
        assert!(!proc_stat_reports_live_process("42 (x) x 1 1 0"));
    }

    #[test]
    fn running_child_states_stay_alive() {
        for state in ["R", "S", "D", "T", "t", "I"] {
            assert!(
                proc_stat_reports_live_process(&format!("1234 (claude) {state} 1 1 0 -1 4194304")),
                "state {state} is a live child and must never be replaced"
            );
        }
        // `comm` may contain spaces AND parentheses, so the state token is read
        // after the LAST ')' -- keying off the first would read "code)" here.
        assert!(!proc_stat_reports_live_process(
            "77 (claude (code) run) Z 1 1 0"
        ));
        assert!(proc_stat_reports_live_process(
            "77 (claude (code) run) S 1 1 0"
        ));
        // Unparseable input keeps the historical fail-open answer.
        assert!(proc_stat_reports_live_process("garbage with no paren"));
    }
}
