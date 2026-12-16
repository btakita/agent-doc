//! Controller-local observations and debounce for scheduled document commits.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use agent_doc_crdt_relay_io::{
    CurrentTextRead, CurrentTextSnapshot, crdt_authority_for_file,
    current_text_snapshot_for_file_with_authority,
};
use agent_doc_state_backbone::{CloseoutProjection, DocumentStateProjection};
use agent_doc_turn::CyclePhase;
use anyhow::{Context, Result};
use lazily::{ThreadSafeComputedMap, ThreadSafeContext, ThreadSafeSourceMap};
use parking_lot::Mutex;

use crate::document_maintenance::{
    DocumentMaintenanceRunner, DocumentMaintenanceScheduler, DocumentMaintenanceTiming,
};

use super::{ControllerHandoffState, ControllerRuntime, runtime_effects};

pub type LiveTurnCommitPublication<'a> = dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + 'a;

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
    observations: ThreadSafeSourceMap<String, Option<CommitObservation>>,
    eligible: ThreadSafeComputedMap<String, Option<CommitObservation>>,
    applied: ThreadSafeSourceMap<String, Option<CommitObservation>>,
    effects: Mutex<BTreeMap<String, lazily::Effect>>,
    scheduler: Arc<DocumentMaintenanceScheduler>,
}

impl LiveTurnCommits {
    pub(super) fn new(runtime: &Arc<ControllerRuntime>) -> Self {
        let ctx = runtime.document_graphs.ctx.clone();
        Self {
            observations: ThreadSafeSourceMap::new(&ctx),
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

    pub(super) fn observe(&self, runtime: &ControllerRuntime, file: &Path) -> Result<()> {
        let document_hash = agent_doc_hash::document_id_for_path(file);
        let Some((observation, _)) = observe_cut(runtime, file, &document_hash)? else {
            return Ok(());
        };
        self.ensure_effect(&runtime.document_graphs.projection, &document_hash);
        // Deduplication belongs to the Source value, including cycle, actor and
        // editor delivery identity. A duplicate wake cannot reset the timer.
        self.observations
            .set(&self.ctx, document_hash, Some(observation));
        Ok(())
    }

    fn ensure_effect(
        &self,
        projection: &ThreadSafeSourceMap<String, Option<DocumentStateProjection>>,
        document_hash: &str,
    ) {
        let mut effects = self.effects.lock();
        if effects.contains_key(document_hash) {
            return;
        }
        let key = document_hash.to_string();
        let observations = self.observations.clone();
        let projection = projection.clone();
        self.eligible
            .get_or_insert_with(&self.ctx, key, move |ctx, key| {
                if !observations.contains_key(ctx, key) || !projection.contains_key(ctx, key) {
                    return None;
                }
                let observation = observations.observe(ctx, key).flatten()?;
                let projection = projection.observe(ctx, key).flatten()?;
                (eligible_cycle(&projection.closeout) == Some(observation.cycle_id.as_str()))
                    .then_some(observation)
            });
        let key = document_hash.to_string();
        let eligible = self.eligible.clone();
        let applied = self.applied.clone();
        let scheduler = Arc::clone(&self.scheduler);
        let effect = self.ctx.effect(move |ctx| {
            let Some(observation) = eligible.observe(ctx, &key).flatten() else {
                return;
            };
            if applied.contains_key(ctx, &key)
                && applied.observe(ctx, &key).flatten().as_ref() == Some(&observation)
            {
                return;
            }
            if let Err(error) = scheduler.enqueue(&observation.file) {
                agent_doc_ops_log_io::log_op(
                    &observation.file,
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
        } if live_editors > 0 && text.as_str() == disk => Some(delivery_version),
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
        let desired = driver
            .eligible
            .observe(&driver.ctx, &document_hash)
            .flatten();
        let Some((observed, current)) = observe_cut(&runtime, file, &document_hash)? else {
            return Ok(());
        };
        if desired.as_ref() != Some(&observed) {
            return Ok(());
        }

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
        runtime_effects()?.commit_live_turn_document(file, &current, &publish)?;
        driver
            .applied
            .set(&driver.ctx, document_hash, Some(observed));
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

    #[test]
    fn a_live_turn_observation_outlives_its_request_and_deduplicates_the_same_cut() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        let current = "new queue revision";
        std::fs::write(&file, current).unwrap();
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
        let request = |file: &Path| super::super::ControllerRequest {
            command: "live_turn_commit_observe".into(),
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
            diagnostic_payload: None,
            sequence: None,
        };
        let send = || {
            let request = serde_json::to_string(&request(&file)).unwrap();
            let receipt =
                super::super::rpc::handle_request_locked(&request, &runtime, &mut false).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&receipt).unwrap()["ok"],
                true
            );
        };
        send();
        send();
        let output = file.with_extension("live-turn-test-receipt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !output.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "debounced effect never ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(output).unwrap(), current);
        send();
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
}
