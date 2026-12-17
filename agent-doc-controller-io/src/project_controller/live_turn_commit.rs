//! Controller-local observations and debounce for scheduled document commits.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use agent_doc_crdt_relay_io::{
    CurrentTextRead, CurrentTextSnapshot, crdt_authority_for_file,
    current_text_snapshot_for_file_with_authority,
};
use agent_doc_queue::document_queue::{QueueEntry, render};
use agent_doc_state_backbone::CloseoutProjection;
use agent_doc_turn::CyclePhase;
use anyhow::{Context, Result};
use lazily::{ThreadSafeComputedMap, ThreadSafeContext, ThreadSafeSourceMap};
use parking_lot::Mutex;

use crate::document_maintenance::{
    DocumentMaintenanceRunner, DocumentMaintenanceScheduler, DocumentMaintenanceTiming,
};

use super::{ControllerDocumentGraphs, ControllerHandoffState, ControllerRuntime, runtime_effects};

pub type LiveTurnCommitPublication<'a> = dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + 'a;

#[derive(Debug, PartialEq, Eq)]
pub enum LiveTurnCommitOutcome {
    Committed,
    Settled,
    GitParentSuperseded { detail: String },
}

/// A maintenance pass checked this exact queue against these baseline rows
/// using operator authorship and tombstone evidence.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LiveTurnQueueSettlement {
    queue_id: String,
    baseline_hash: String,
    body_hash: String,
}

impl LiveTurnQueueSettlement {
    pub fn new(queue_id: String, baseline: &[QueueEntry], body: &str) -> Self {
        Self {
            queue_id,
            baseline_hash: agent_doc_hash::content_hash(&render(baseline)),
            body_hash: agent_doc_hash::content_hash(body),
        }
    }

    pub fn matches(&self, queue_id: &str, baseline: &[QueueEntry], body: &str) -> bool {
        self.queue_id == queue_id
            && self.body_hash == agent_doc_hash::content_hash(body)
            && self.baseline_hash == agent_doc_hash::content_hash(&render(baseline))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommitRequest {
    file: PathBuf,
    cycle_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommitInputs {
    request: CommitRequest,
    editor_delivery_version: Option<u64>,
    disk_hash: String,
    queue_settlement: Option<LiveTurnQueueSettlement>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommitObservation {
    file: PathBuf,
    cycle_id: String,
    controller_generation: u64,
    actor_generation: Option<u64>,
    editor_delivery_version: Option<u64>,
    content_hash: String,
}

pub(super) struct LiveTurnCommits {
    ctx: ThreadSafeContext,
    requests: ThreadSafeSourceMap<String, CommitRequest>,
    disk: ThreadSafeSourceMap<String, String>,
    queue_settlement: ThreadSafeSourceMap<String, (String, LiveTurnQueueSettlement)>,
    eligible: ThreadSafeComputedMap<String, Option<CommitInputs>>,
    applied: ThreadSafeSourceMap<String, CommitInputs>,
    effects: Mutex<BTreeMap<String, lazily::Effect>>,
    scheduler: Arc<DocumentMaintenanceScheduler>,
}

impl LiveTurnCommits {
    pub(super) fn new(runtime: &Arc<ControllerRuntime>) -> Self {
        let ctx = runtime.document_graphs.ctx.clone();
        Self {
            requests: ThreadSafeSourceMap::new(&ctx),
            disk: ThreadSafeSourceMap::new(&ctx),
            queue_settlement: ThreadSafeSourceMap::new(&ctx),
            eligible: ThreadSafeComputedMap::new(&ctx),
            applied: ThreadSafeSourceMap::new(&ctx),
            effects: Mutex::new(BTreeMap::new()),
            scheduler: DocumentMaintenanceScheduler::new(
                Arc::new(LiveTurnCommitRunner(Arc::downgrade(runtime))),
                DocumentMaintenanceTiming::default(),
            ),
            ctx,
        }
    }

    pub(super) fn observe(
        &self,
        runtime: &ControllerRuntime,
        file: &Path,
        queue_settlement: Option<LiveTurnQueueSettlement>,
    ) -> Result<()> {
        let document_hash = agent_doc_hash::document_id_for_path(file);
        let Some(cycle_id) = runtime
            .document_closeout_projection(&document_hash)?
            .as_ref()
            .and_then(eligible_cycle)
            .map(str::to_string)
        else {
            return Ok(());
        };
        let content = std::fs::read_to_string(file)
            .with_context(|| format!("read live-turn document {}", file.display()))?;
        self.ensure_effect(&runtime.document_graphs, &document_hash);
        self.ctx.batch(|ctx| {
            self.disk.set(
                ctx,
                document_hash.clone(),
                agent_doc_hash::content_hash(&content),
            );
            if let Some(settlement) = queue_settlement {
                self.queue_settlement.set(
                    ctx,
                    document_hash.clone(),
                    (cycle_id.clone(), settlement),
                );
            }
            self.requests.set(
                ctx,
                document_hash,
                CommitRequest {
                    file: file.to_path_buf(),
                    cycle_id,
                },
            );
        });
        Ok(())
    }

    pub(super) fn observe_disk(&self, document_hash: &str, content_hash: String) {
        let key = document_hash.to_string();
        if self.requests.contains_key(&self.ctx, &key) {
            self.disk.set(&self.ctx, key, content_hash);
        }
    }

    fn ensure_effect(&self, graphs: &ControllerDocumentGraphs, document_hash: &str) {
        let mut effects = self.effects.lock();
        if effects.contains_key(document_hash) {
            return;
        }
        let key = document_hash.to_string();
        let requests = self.requests.clone();
        let disk = self.disk.clone();
        let queue_settlement = self.queue_settlement.clone();
        let projection = graphs.projection.clone();
        let delivery = graphs.retained_delivery.clone();
        self.eligible
            .get_or_insert_with(&self.ctx, key, move |ctx, key| {
                if !requests.contains_key(ctx, key) || !projection.contains_key(ctx, key) {
                    return None;
                }
                let request = requests.observe(ctx, key)?;
                let projection = projection.observe(ctx, key).flatten()?;
                if eligible_cycle(&projection.closeout) != Some(request.cycle_id.as_str()) {
                    return None;
                }
                let disk_hash = disk.observe(ctx, key)?;
                let editor_delivery = delivery
                    .contains_key(ctx, key)
                    .then(|| delivery.observe(ctx, key).flatten())
                    .flatten();
                let editor_delivery_version = match editor_delivery {
                    None => None,
                    Some(delivery)
                        if delivery.live_editors > 0
                            && delivery.delivery_converged
                            && delivery.content_hash == disk_hash =>
                    {
                        Some(delivery.delivery_version)
                    }
                    Some(_) => return None,
                };
                let queue_settlement = queue_settlement
                    .contains_key(ctx, key)
                    .then(|| queue_settlement.observe(ctx, key))
                    .flatten()
                    .filter(|(cycle_id, _)| cycle_id == &request.cycle_id)
                    .map(|(_, settlement)| settlement);
                Some(CommitInputs {
                    request,
                    editor_delivery_version,
                    disk_hash,
                    queue_settlement,
                })
            });
        let key = document_hash.to_string();
        let eligible = self.eligible.clone();
        let applied = self.applied.clone();
        let scheduler = Arc::clone(&self.scheduler);
        let effect = self.ctx.effect(move |ctx| {
            let Some(inputs) = eligible.observe(ctx, &key).flatten() else {
                return;
            };
            if applied.contains_key(ctx, &key)
                && applied.observe(ctx, &key).as_ref() == Some(&inputs)
            {
                return;
            }
            if let Err(error) = scheduler.enqueue(&inputs.request.file) {
                agent_doc_ops_log_io::log_op(
                    &inputs.request.file,
                    &format!("live_turn_clean_commit_enqueue_failed error={error:#}",),
                );
            }
        });
        effects.insert(document_hash.to_string(), effect);
    }
}

fn eligible_cycle(closeout: &CloseoutProjection) -> Option<&str> {
    (closeout.phase == Some(CyclePhase::PreflightStarted) && closeout.owner.is_none())
        .then_some(closeout.cycle_id.as_deref())
        .flatten()
}

fn observe_cut(
    runtime: &ControllerRuntime,
    file: &Path,
    document_hash: &str,
) -> Result<Option<(CommitObservation, String)>> {
    let Some(cycle_id) = runtime
        .document_closeout_projection(document_hash)?
        .as_ref()
        .and_then(eligible_cycle)
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let bootstrap = runtime.bootstrap_snapshot()?;
    if !matches!(
        bootstrap.handoff_state,
        ControllerHandoffState::Stable | ControllerHandoffState::Promoted
    ) {
        return Ok(None);
    }
    let document_id = agent_doc_session_actor_io::canonical_document_id_in(
        &bootstrap.project_root,
        &file.to_string_lossy(),
    );
    let actor = runtime.actor_record(&document_id)?;
    if actor
        .as_ref()
        .is_some_and(|actor| actor.state == agent_doc_controller::actor::ActorState::Closed)
    {
        return Ok(None);
    }
    let disk = std::fs::read_to_string(file)
        .with_context(|| format!("read live-turn document {}", file.display()))?;
    let editor_delivery_version = match current_text_snapshot_for_file_with_authority(
        file,
        crdt_authority_for_file(file),
        CurrentTextRead::Peek,
    )? {
        CurrentTextSnapshot::Detached => None,
        CurrentTextSnapshot::Current {
            text,
            live_editors,
            delivery_converged: true,
            delivery_version,
            quarantined_replicas: 0,
            ..
        } if live_editors > 0
            && text.as_str() == disk
            && agent_doc_crdt_relay_io::visible_delivery_projected_for_file(file)?
                .unwrap_or(false) =>
        {
            Some(delivery_version)
        }
        _ => return Ok(None),
    };
    Ok(Some((
        CommitObservation {
            file: file.to_path_buf(),
            cycle_id,
            controller_generation: bootstrap.controller_generation,
            actor_generation: actor.map(|actor| actor.generation),
            editor_delivery_version,
            content_hash: agent_doc_hash::content_hash(&disk),
        },
        disk,
    )))
}

struct LiveTurnCommitRunner(Weak<ControllerRuntime>);

impl DocumentMaintenanceRunner for LiveTurnCommitRunner {
    fn reserve(&self, _file: &Path) -> Result<Option<String>> {
        // The project worker is the single flight. Git publication obtains a
        // separate cycle fence, independent of any queue-maintenance lease.
        Ok(Some(String::new()))
    }

    fn run(&self, file: &Path, _token: &str) -> Result<()> {
        let Some(runtime) = self.0.upgrade() else {
            return Ok(());
        };
        let Some(driver) = runtime.live_turn_commits.get() else {
            return Ok(());
        };
        let document_hash = agent_doc_hash::document_id_for_path(file);
        let Some(desired) = driver
            .eligible
            .observe(&driver.ctx, &document_hash)
            .flatten()
        else {
            return Ok(());
        };
        let Some((observed, current)) = observe_cut(&runtime, file, &document_hash)? else {
            return Ok(());
        };
        if desired.request.cycle_id != observed.cycle_id
            || desired.disk_hash != observed.content_hash
            || desired.editor_delivery_version.is_some()
                && desired.editor_delivery_version != observed.editor_delivery_version
        {
            return Ok(());
        }

        // One flight may publish several user-change groups. This fence
        // rechecks the cycle, content hash, and delivery version before
        // every compare-and-swap; a changed worktree stops the loop.
        let publish = |apply: &mut dyn FnMut() -> Result<()>| {
            let bootstrap = runtime.bootstrap_snapshot()?;
            let _ingress = runtime.lock_state_event_ingress(
                &bootstrap.project_root,
                "live_turn_clean_commit",
                "git_ref_publication",
            );
            let current = observe_cut(&runtime, file, &document_hash)?;
            anyhow::ensure!(
                current.as_ref().is_some_and(|(cut, _)| cut == &observed),
                "live-turn commit superseded by a changed cycle or document cut",
            );
            apply()
        };
        let receipt = runtime_effects()?.commit_live_turn_document(
            file,
            &current,
            desired.queue_settlement.as_ref(),
            &publish,
        )?;
        match receipt {
            LiveTurnCommitOutcome::Committed | LiveTurnCommitOutcome::Settled => {
                driver.applied.set(&driver.ctx, document_hash, desired);
            }
            LiveTurnCommitOutcome::GitParentSuperseded { detail } => {
                // Leave the desired cut pending. The scheduler's existing
                // bounded retry re-plans it against the new Git parent.
                anyhow::bail!("live-turn commit Git parent was superseded: {detail}");
            }
        }
        Ok(())
    }

    fn release(&self, _file: &Path, _token: &str) {}

    fn label(&self) -> &'static str {
        "live_turn_clean_commit"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_state_backbone::{StateEvent, StateFact};

    fn fixture() -> (tempfile::TempDir, PathBuf, Arc<ControllerRuntime>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "").unwrap();
        let document_hash = agent_doc_hash::document_id_for_path(&file);
        let event = StateEvent::new(
            "test-open-cycle",
            StateFact::PreflightStarted {
                document_hash,
                cycle_id: "cycle-1".to_string(),
                session_id: None,
                tracked_work_maintenance_required: None,
            },
        );
        super::super::append_state_event(dir.path(), &event).unwrap();
        let runtime = ControllerRuntime::new_arc(super::super::test_bootstrap(&dir)).unwrap();
        (dir, file, runtime)
    }

    fn send(file: &Path, runtime: &Arc<ControllerRuntime>) {
        rpc(file, runtime, "live_turn_commit_observe", None);
    }

    fn rpc(
        file: &Path,
        runtime: &Arc<ControllerRuntime>,
        command: &str,
        payload: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let request = super::super::ControllerRequest {
            command: command.into(),
            file: Some(file.to_path_buf()),
            session_id: None,
            pane_id: None,
            window_id: None,
            generation: None,
            state: None,
            caller: None,
            reason: None,
            supervisor_pid: None,
            supervisor_socket: None,
            command_kind: None,
            diagnostic_payload: payload.map(|value| value.to_string()),
            sequence: None,
        };
        let request = serde_json::to_string(&request).unwrap();
        let receipt =
            super::super::rpc::handle_request_locked(&request, runtime, &mut false).unwrap();
        let receipt = serde_json::from_str::<serde_json::Value>(&receipt).unwrap();
        assert_eq!(receipt["ok"], true, "{receipt}");
        receipt["data"].clone()
    }

    fn wait_for_commit_receipt(file: &Path, current: &str) {
        let output = file.with_extension("live-turn-test-receipt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_to_string(&output).as_deref().ok() != Some(current) {
            assert!(
                std::time::Instant::now() < deadline,
                "debounced effect never ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_live_turn_observation_outlives_its_request_and_deduplicates_the_same_cut() {
        let (_dir, file, runtime) = fixture();
        let current = "new queue revision";
        std::fs::write(&file, current).unwrap();
        send(&file, &runtime);
        send(&file, &runtime);
        wait_for_commit_receipt(&file, current);
        send(&file, &runtime);
        assert_eq!(
            runtime
                .live_turn_commits
                .get()
                .unwrap()
                .scheduler
                .notifies(&file),
            1
        );
    }

    #[test]
    fn a_live_turn_request_wakes_when_a_late_delivery_and_save_receipt_join() {
        let (_dir, file, runtime) = fixture();
        let pending_text =
            "---\nagent_doc_session: live-turn-late-delivery\n---\nnewer editor text\n";
        let old_text = pending_text.replace("newer editor text", "older disk text");
        std::fs::write(&file, pending_text).unwrap();
        let pid = std::process::id();
        let identity = format!("jetbrains-{pid}-live-turn-late-delivery");
        let registration = rpc(
            &file,
            &runtime,
            "crdt_replica",
            Some(serde_json::json!({
                "method": "replica_register",
                "identity": identity,
                "editor_pid": pid,
                "source": "jetbrains_plugin",
            })),
        );
        assert!(registration["client_id"].is_number(), "{registration}");

        let key = agent_doc_hash::document_id_for_path(&file);
        let project_delivery = |disk_persisted| {
            rpc(
                &file,
                &runtime,
                "crdt_replica",
                Some(serde_json::json!({
                    "method": "replica_projection",
                    "identity": identity,
                    "content_hash": agent_doc_hash::content_hash(pending_text),
                    "disk_persisted": disk_persisted,
                    "source": "jetbrains_plugin",
                })),
            )
        };
        std::fs::write(&file, old_text).unwrap();
        send(&file, &runtime);
        let commits = runtime.live_turn_commits.get().unwrap();
        assert!(
            commits
                .eligible
                .observe(&commits.ctx, &key)
                .unwrap()
                .is_none()
        );
        assert_eq!(project_delivery(false)["projected"], true);
        assert!(
            commits
                .eligible
                .observe(&commits.ctx, &key)
                .unwrap()
                .is_none()
        );

        std::fs::write(&file, pending_text).unwrap();
        assert_eq!(project_delivery(true)["projected"], true);
        assert!(
            commits
                .eligible
                .observe(&commits.ctx, &key)
                .unwrap()
                .is_some()
        );
        wait_for_commit_receipt(&file, pending_text);
        agent_doc_crdt_relay_io::deregister_editor_replica_for_file(&file, &identity, pid).unwrap();
    }

    #[test]
    fn a_live_turn_git_parent_supersession_is_replanned_without_a_new_request() {
        let (dir, file, runtime) = fixture();
        let current = "eligible queue";
        std::fs::write(&file, current).unwrap();
        let supersession = file.with_extension("live-turn-test-supersession");
        std::fs::write(&supersession, "").unwrap();
        send(&file, &runtime);
        wait_for_commit_receipt(&file, current);
        assert!(!supersession.exists());
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("live_turn_clean_commit_retry_scheduled"));
    }
}
