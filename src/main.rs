//! # Module: main (agent-doc CLI)
//!
//! ## Spec
//! - Entry point for the `agent-doc` binary; parses the command line with `clap` derive.
//! - Top-level struct `Cli` holds a single `Commands` subcommand enum (40+ variants).
//! - `AgentDocMode` enum (`Append`, `Template`, `Stream`) is a `ValueEnum` used by `Convert`
//!   and `Mode` subcommands; `Append` maps to inline format, `Template`/`Stream` to CRDT.
//! - Startup upgrade notices are suppressed for `Upgrade` and the machine-only `LibPath` and `Version` queries.
//! - Loads effective global + project config before dispatching; config is threaded into
//!   subcommands that accept an agent backend (`Run`, `Stream`, `Watch`, `Init`).
//! - Each subcommand delegates immediately to its owning module or focused crate (`agent_doc_run_io::run`, `agent_doc_diff_io::run`, etc.);
//!   `main` contains no business logic beyond argument destructuring and dispatch.
//! - `Route` no longer runs a follow-up sync; editor/plugin sync remains the
//!   authoritative layout path.
//! - `Write`/`Finalize` build `agent_doc_write_command_io::CommandOptions` and enter through
//!   the repair-owned empty-response bridge, which calls the extracted write runtime.
//! - `Prompt --all` runs `agent_doc_prompt_io::run_all()`; otherwise `FILE` is required.
//! - `History --restore <commit>` calls `history::restore`; bare `History` calls `history::list`.
//! - `Watch` dispatches to `agent_doc_watch_io::stop`, `agent_doc_watch_io::status`, or the CLI watch effects adapter based on flags.
//! - `Skill install --reload` prints `SKILL_RELOAD=compact` or `SKILL_RELOAD=restart` when the
//!   skill was updated, enabling the caller to take the appropriate reload action.
//! - `LibPath` prints the platform-appropriate shared library path (`libagent_doc.so/dylib/dll`)
//!   next to the binary, exiting with code 1 if not found.
//! - `Version [--json]` prints the binary's build identity (`agent_doc::build_info`):
//!   version, IPC build id, executable, sibling native library, and expected editor
//!   plugin generations; like `LibPath`, it skips startup upgrade notices.
//! - `ListCommands` emits a JSON array of all available subcommand names for plugin autocomplete.
//!
//! ## Agentic Contracts
//! - `try_main` returns `anyhow::Result<()>`; `main` renders any error with
//!   CRLF terminal newlines before exiting non-zero.
//! - Subcommand modules are the single source of truth for their behavior; `main` only routes.
//! - Config is loaded once and passed by reference; subcommands must not reload config.
//! - `Upgrade` bypasses the version check that all other subcommands run on startup.
//!
//! ## Evals
//! - dispatch_run: `agent-doc run <file>` → `agent_doc_run_io::run` called with correct args
//! - dispatch_write_crdt_autodetect: CRDT frontmatter + no flags → stream write mode selected
//! - dispatch_write_inline_autodetect: inline frontmatter + no flags → inline write mode selected
//! - dispatch_prompt_all: `--all` → `agent_doc_prompt_io::run_all`, no FILE required
//! - dispatch_history_restore: `--restore <sha>` → `history::restore` called
//! - dispatch_watch_stop: `--stop` flag → `agent_doc_watch_io::stop` called
//! - dispatch_skill_install_reload: skill updated + `--reload compact` → prints `SKILL_RELOAD=compact`
//! - dispatch_lib_path_missing: library absent → exits with code 1

mod admin_issue;
mod agent_dashboard;
mod annotate;
mod audit_docs;
pub(crate) use agent_doc_codex_hook_io::codex_code_mode_host;

mod auto_dag;
mod auto_handoff;
mod autoclaim;
mod cancelled_trigger;
mod captured_splice_verify;
mod clean;
mod cleanup_cmd;
mod commands;
mod conversation_holders;
mod convert;
mod crash_resilience;
mod dashboard_cmd;
mod decision_cites;
mod decision_derive;
mod decision_search;
mod dedupe_cmd;
mod describe_image;
mod document_cmd;
mod document_explorer;
mod dogfood_cmd;
mod env_cmd;
mod exchange;
mod explore;
mod extract;
mod fleet_board_cmd;
mod focus_effects;
mod focused_extract;
mod harness_switch_verify;
mod history;
mod hook_cmd;
mod init;
mod install;
mod jobs;
mod layout;
mod lib_gc;
mod lib_install;
mod lint;
mod mcp;
mod migrate;
mod mode;
mod notify;
mod op_capture_verify;
mod ops_report;
mod orchestrate;
mod outline_cmd;
mod parallel;
mod patch;
mod plan;
mod plugin;
mod plugin_activation;
mod plugin_bridge;
mod plugin_live_owner;
mod plugin_vscode_web;
mod preflight_hook;
mod principles_cmd;
mod queue_completion_feedback;
mod queue_dispatch;
mod queue_hub;
mod queue_launch;
mod queue_launch_archive;
mod queue_launch_tmux;
mod queue_recovery;
mod queue_view;
mod read;
mod reliable_sync_status_cmd;
mod rename;
mod requirements_cmd;
mod reset;
mod runbook;
mod runtime_update;
mod self_install;
mod serve;
mod session_actor_cmd;
mod session_cmd;
#[cfg(test)]
mod sim_world;
mod skill;
mod steering_cmd;
mod terminal;
#[cfg(test)]
mod test_support;
mod tmux_cmd;
mod tsift_graph;
mod undo;
mod upgrade;
mod worktree;

use agent_doc_claim_io::{ClaimOptions, ClaimRuntimeEffects};
use agent_doc_frontmatter::frontmatter;
use agent_doc_run_context_io::AgentDocContextExt;
use agent_doc_template_io as template_io;
use anyhow::Context;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

struct CliClaimRuntimeEffects;

impl ClaimRuntimeEffects for CliClaimRuntimeEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
    }

    fn atomic_write(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        agent_doc_document_realtime_io::atomic_write_through_authority(file, content)
    }

    fn commit(&self, file: &Path) -> anyhow::Result<bool> {
        agent_doc_commit_io::commit(file)
    }

    fn provision_pane(
        &self,
        tmux: &tmux_router::Tmux,
        file: &Path,
        session_id: &str,
        file_path: &str,
        context_session: Option<&str>,
        col_args: &[String],
    ) -> anyhow::Result<String> {
        agent_doc_route_io::startup::provision_pane(
            tmux,
            file,
            session_id,
            file_path,
            context_session,
            col_args,
            agent_doc_route_io::runtime_effects::route_startup_effects(),
        )
    }
}

/// `#commitsilentfirstrun`: what `agent-doc commit` reports when it returns Ok.
///
/// The CLI arm discarded the outcome with `.map(|_| ())`, so a commit that
/// advanced nothing printed NOTHING and exited 0. Measured 2026-09-20 during a
/// stranded-write recovery on `tasks/agent-doc/agent-doc-bugs.md`: the first
/// invocation produced 0 bytes and exit 0, and an immediately repeated identical
/// invocation produced 1611 bytes and exit 1 about the same document. A silent
/// success reads as a hang or a no-op, and the operator's next move is to
/// escalate to `--force-disk`, which the same diagnostic forbids.
///
/// Both outcomes are legitimate, so both must say which one happened.
fn commit_outcome_message(did_commit: bool, file: &Path) -> String {
    if did_commit {
        format!("[commit] committed {}", file.display())
    } else {
        format!(
            "[commit] nothing to commit: {} already matches HEAD",
            file.display()
        )
    }
}

fn route_repair_closeout(file: &Path) -> anyhow::Result<String> {
    agent_doc_repair_command_io::repair(file).map(|outcome| format!("{outcome:?}"))
}

fn enforce_controller_auto_start_policy(
    file: &Path,
    session_id: &str,
    policy: agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy,
    missing_pane: Option<
        agent_doc_controller_io::project_controller::ControllerMissingPaneObservation<'_>,
    >,
) -> anyhow::Result<()> {
    // Controller focus owns the missing-pane observation that feeds the same
    // persisted repeated-loss projection as an editor route. Record the fact
    // before deriving the current window; otherwise the policy consumes a
    // ledger that focus recovery itself never populated. An explicit operator
    // restart remains WaitForReady and does not publish automatic-loss facts.
    if policy
        == agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy::ProvisionOnly
    {
        if let Some(missing_pane) = missing_pane {
            agent_doc_supervisor_io::startup_miss::record_session_loss(
                file,
                session_id,
                missing_pane.pane_id,
                "controller_focus_missing_pane",
                missing_pane.last_known_window,
            )?;
        }
        agent_doc_route_io::pane_resolution::fail_if_recent_session_loss_window(
            file, session_id,
        )?;
    }
    Ok(())
}

struct CliProjectControllerRuntimeEffects;

impl agent_doc_controller_io::project_controller::ProjectControllerRuntimeEffects
    for CliProjectControllerRuntimeEffects
{
    fn consume_queue_prompt_force_disk(
        &self,
        file: &Path,
    ) -> anyhow::Result<
        Option<agent_doc_controller_io::project_controller::ControllerQueueConsumptionOutcome>,
    > {
        Ok(
            agent_doc_queue_io::queue_consume::consume_queue_prompt_force_disk(
                file,
                &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            )?
            .map(|outcome| {
                agent_doc_controller_io::project_controller::ControllerQueueConsumptionOutcome {
                    consumed_text: outcome.consumed_text,
                    remaining: outcome.remaining,
                    drained: outcome.drained,
                }
            }),
        )
    }

    fn route_auto_start(
        &self,
        invocation: agent_doc_controller_io::project_controller::ControllerRouteAutoStartInvocation<
            '_,
        >,
    ) -> anyhow::Result<String> {
        enforce_controller_auto_start_policy(
            invocation.file,
            invocation.session_id,
            invocation.policy,
            invocation.missing_pane,
        )?;
        let _focus_guard = agent_doc_route_io::invocation::DeferStartupFocusToLayoutGuard::set(
            invocation.defer_focus_to_layout,
        );
        let _operator_restart_agent =
            agent_doc_route_io::invocation::OperatorRestartAgentGuard::set(
                invocation.operator_restart_agent,
            );
        agent_doc_route_io::startup::auto_start_ext(
            invocation.tmux,
            invocation.file,
            invocation.session_id,
            invocation.file_arg,
            invocation.window,
            invocation.policy
                == agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy::ProvisionOnly,
            false,
            invocation.resume,
            agent_doc_route_io::runtime_effects::route_startup_effects(),
        )
    }

    fn run_editor_route(
        &self,
        invocation: agent_doc_controller_io::project_controller::ControllerEditorRouteInvocation,
    ) -> anyhow::Result<
        agent_doc_controller_io::project_controller::ControllerEditorRouteRuntimeResult,
    > {
        let mode = if invocation.dispatch_only {
            agent_doc_route_io::command::RouteMode::DispatchOnly
        } else {
            agent_doc_route_io::command::RouteMode::Managed
        };
        let wait_for_ready = invocation
            .wait_for_ready_secs
            .map(|secs| Duration::from_secs(secs.min(600)));
        let _background_existing_pane_only =
            agent_doc_route_io::invocation::BackgroundExistingPaneOnlyGuard::set(
                invocation.background_existing_pane_only,
            );
        let _background_recovered_actor_fallback =
            agent_doc_route_io::invocation::BackgroundRecoveredActorFallbackGuard::set(
                invocation.background_recovered_actor_fallback,
            );
        let _trigger_only =
            agent_doc_route_io::invocation::TriggerOnlyGuard::set(invocation.trigger_only);
        // GH #319: an automated origin defers behind a live turn.
        let _dispatch_origin =
            agent_doc_route_io::invocation::DispatchOriginGuard::set(invocation.dispatch_origin);
        let _layout_owned_by_controller =
            agent_doc_route_io::invocation::LayoutOwnedByControllerGuard::set(
                invocation.layout_owned_by_controller,
            );
        // `#ideriderindependentnav` P6: a pane this route starts lives in the
        // requesting client's navigation lane.
        let _navigation_client = agent_doc_route_io::invocation::NavigationClientGuard::set(
            invocation.navigation_client_id.as_deref(),
        );
        // dogfood `maintlockhold`: an editor-initiated route (Run Agent Doc) waits
        // behind progressing controller maintenance on this document instead
        // of failing the editor command with `queue mutation deferred`.
        let _operator_wait =
            agent_doc_queue_io::queue_edit_owner::OperatorMutationWaitScope::enter();
        // GH 91: clear any deferral a previous route on this worker left behind.
        let _ = agent_doc_route_io::invocation::take_route_deferral();
        let _ = agent_doc_route_io::invocation::take_route_steering_delivery();
        let _ = agent_doc_route_io::invocation::take_route_live_owner_turn();
        let _ = agent_doc_route_io::invocation::take_route_pane_not_visible();
        let result = match agent_doc_route_io::invocation::run_with_force_disk_and_prune(
            &invocation.file,
            invocation.pane.as_deref(),
            500,
            &invocation.layout_args,
            mode,
            invocation.plain_trigger,
            wait_for_ready,
            invocation.force_disk,
            invocation.prune_before_lookup,
            agent_doc_route_io::runtime_effects::route_command_effects(route_repair_closeout),
        ) {
            // GH 91: a route that deferred behind an open closeout returned
            // `Ok` without dispatching. Report its outcome, never "dispatched".
            Ok(()) => Ok(
                match agent_doc_route_io::invocation::take_route_deferral() {
                    Some(deferral) => {
                        agent_doc_controller_io::project_controller::ControllerEditorRouteRuntimeResult {
                            exit_code: agent_doc_route_io::invocation::ROUTE_DEFERRED_EXIT_CODE,
                            output: deferral,
                        }
                    }
                    None => {
                        agent_doc_controller_io::project_controller::ControllerEditorRouteRuntimeResult {
                            exit_code: 0,
                            // `#claimedsteerwake`: an explicit send delivered
                            // to the owning turn reports what it delivered.
                            // GH #228: yielding to a live owner turn is
                            // benign too, never an error or a recovery.
                            output: agent_doc_route_io::invocation::take_route_steering_delivery()
                                .or_else(agent_doc_route_io::invocation::take_route_live_owner_turn)
                                .unwrap_or_else(|| {
                                    format!(
                                        "[route] dispatched via controller editor_route for {}",
                                        invocation.relative_path
                                    )
                                }),
                        }
                    }
                },
            ),
            Err(err) => Ok(
                agent_doc_controller_io::project_controller::ControllerEditorRouteRuntimeResult {
                    exit_code: 1,
                    output: format!("{err:#}"),
                },
            ),
        };
        // GH #243: a delivery into a pane no tmux client shows still succeeded,
        // but "dispatched" alone tells the operator nothing is wrong. Carry the
        // not-visible notice (with its attach command) to the editor.
        let pane_not_visible = agent_doc_route_io::invocation::take_route_pane_not_visible();
        result.map(|mut result| {
            if result.exit_code == 0
                && let Some(notice) = pane_not_visible
            {
                result.output = format!("{}\n{notice}", result.output);
            }
            result
        })
    }

    fn sync_tmux_layout(
        &self,
        project_root: &Path,
        invocation: agent_doc_controller_io::project_controller::ControllerTmuxLayoutSyncInvocation,
        main_layout_eligibility: &agent_doc_controller::pane_layout::MainLayoutEligibility,
    ) -> anyhow::Result<agent_doc_controller_io::project_controller::ControllerTmuxLayoutSyncReceipt>
    {
        let routes_created_panes = invocation.routes_created_panes();
        let sync_result = agent_doc_sync_io::sync::run_controller_layout_with_main_layout_eligibility_in_project_root(
            project_root,
            &invocation.columns,
            invocation.window.as_deref(),
            invocation.focus.as_deref(),
            invocation.no_autostart,
            invocation.exact_visible,
            routes_created_panes,
            &invocation.actor_bindings,
            main_layout_eligibility,
            invocation.editor_column_authority,
        );
        sync_result?;
        let sync_report = agent_doc_sync_io::sync::last_sync_run_report();
        Ok(
            agent_doc_controller_io::project_controller::ControllerTmuxLayoutSyncReceipt {
                applied: sync_report.applied,
                reason: sync_report.reason,
                columns: invocation.columns,
                layout_generation: None,
                layout_publisher: None,
                window: invocation.window,
                focus: invocation.focus,
                no_autostart: invocation.no_autostart,
                exact_visible: invocation.exact_visible,
                routes_created_panes,
                file_panes: sync_report
                    .file_panes
                    .into_iter()
                    .map(|(file, pane)| (file.to_string_lossy().to_string(), pane))
                    .collect(),
                gated_documents: sync_report
                    .gated_documents
                    .into_iter()
                    .map(|file| file.to_string_lossy().to_string())
                    .collect(),
            },
        )
    }

    fn promote_pane_to_agent_doc_window(
        &self,
        tmux: &tmux_router::Tmux,
        pane_id: &str,
    ) -> anyhow::Result<bool> {
        agent_doc_sync_io::sync::promote_pane_to_agent_doc_window(tmux, pane_id)
    }

    fn subagent_inline_veto_heads(&self, file: &std::path::Path, content: &str) -> Vec<String> {
        agent_doc_queue_io::subagent_dispatch::inline_answer_vetoed_heads_for_content(file, content)
    }

    fn subagent_pool_heartbeat_wake(
        &self,
        file: &std::path::Path,
        content: &str,
    ) -> anyhow::Result<Option<agent_doc_queue::subagent_pool::PoolHeartbeatWake>> {
        agent_doc_queue_io::subagent_pool::pool_heartbeat_wake_for_content(file, content)
    }

    fn subagent_pool_dispatch_may_be_pending(&self, file: &std::path::Path) -> bool {
        agent_doc_queue_io::subagent_pool::dispatch_settle_pending(file)
    }

    fn subagent_pool_running_turn_refill(
        &self,
        file: &std::path::Path,
        content: &str,
        harness: &str,
    ) -> anyhow::Result<Option<agent_doc_queue::subagent_pool::PoolRunningTurnRefill>> {
        let harness = harness.trim();
        let harness = (!harness.is_empty()).then_some(harness);
        agent_doc_queue_io::subagent_pool::pool_running_turn_refill_for_content(
            file, content, harness,
        )
    }

    fn project_answered_free_text_strike(
        &self,
        invocation: agent_doc_controller_io::project_controller::ControllerAnsweredFreeTextStrikeInvocation,
    ) -> anyhow::Result<()> {
        let file = invocation
            .file
            .canonicalize()
            .unwrap_or_else(|_| invocation.file.clone());
        let project_root = agent_doc_fs::find_project_root(&file)
            .with_context(|| format!("project root not found for {}", file.display()))?;
        let actor = agent_doc_session_actor_io::document_actor_in(
            &project_root,
            file.to_string_lossy().as_ref(),
        );
        actor.submit(
            agent_doc_document_realtime::session_ops::SessionOpKind::QueueHead,
            move |_ctx| {
                // The published body, when a rebase changes it, is noted on
                // this thread by the convergence write. Clear before the write
                // so an older note cannot be read as this strike's target.
                agent_doc_crdt_relay_io::clear_strike_published_target();
                let result = if invocation.live_write_required {
                    agent_doc_queue_io::queue_consume::require_integrated_reported_repo_work_for_successor(
                        &file,
                        &invocation.expected_content,
                        &invocation.target_content,
                    )
                    .and_then(|()| {
                        agent_doc_document_realtime_io::with_controller_document_mutation(|| {
                            agent_doc_write_converge_io::converge_document_or_disk(
                                &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
                                &file,
                                &invocation.target_content,
                                &invocation.expected_content,
                                "answered_free_text_projection",
                            )
                        })
                    })
                } else {
                    Ok(())
                };
                let published_live = if invocation.live_write_required {
                    agent_doc_crdt_relay_io::take_strike_published_target(
                        &file,
                        "answered_free_text_projection",
                    )
                    .unwrap_or_else(|| invocation.target_content.clone())
                } else {
                    invocation.expected_content.clone()
                };
                match &result {
                    Ok(()) => {
                        let snapshot_projection = (|| -> anyhow::Result<()> {
                            let Some(snapshot) =
                                agent_doc_snapshot_io::load_document_baseline(&file)?
                            else {
                                return Ok(());
                            };
                            let _goal_presets =
                                agent_doc_queue_io::goal_terminal_presets_guard(&file, &snapshot);
                            let snapshot_target =
                                agent_doc_queue::queue_consume::project_answered_free_text_strike_with_dispatch_at(
                                    &snapshot,
                                    &invocation.response_body,
                                    invocation.baseline_content.as_deref(),
                                    &invocation.claimed_heads,
                                    &invocation.selected_heads,
                                    &invocation.dispatch_owned_heads,
                                    &invocation.addressed_at,
                                )?.0;
                            let snapshot_target_content = if let Some(snapshot_target) = snapshot_target {
                                agent_doc_queue::queue_recency::annotate_newly_struck_rows(
                                    &snapshot,
                                    &snapshot_target.target_content,
                                    &invocation.addressed_at,
                                )?
                            } else {
                                snapshot.clone()
                            };
                            let snapshot_target_content =
                                agent_doc_work_projection::reconcile_managed_active_items_for(
                                    &file,
                                    &snapshot_target_content,
                                )?
                                .unwrap_or(snapshot_target_content);
                            agent_doc_queue_io::queue_consume::log_strike_snapshot_target_divergence(
                                &file,
                                "answered_free_text_projection",
                                &invocation.expected_content,
                                &invocation.target_content,
                                &published_live,
                                &snapshot,
                                &snapshot_target_content,
                            );
                            if snapshot_target_content != snapshot {
                                agent_doc_snapshot_io::checkpoint_document_baseline(
                                    &file,
                                    &snapshot_target_content,
                                    agent_doc_ops_log_io::log_op,
                                )?;
                            }
                            Ok(())
                        })();
                        if let Err(error) = snapshot_projection {
                            eprintln!(
                                "[queue] answered free-text snapshot projection failed for {}: {error}",
                                file.display()
                            );
                        }
                        // `#strikeretires`: the target already retired the
                        // struck rows' completion cells; their reported/terminal
                        // claim attempts and reported-release receipts end at
                        // this same boundary.
                        if invocation.live_write_required {
                            agent_doc_queue_io::claim_release_receipt::retire_struck_by_successor_or_warn(
                                &file,
                                &invocation.expected_content,
                                &invocation.target_content,
                                "answered_free_text_projection",
                            );
                            if let Err(error) =
                                agent_doc_queue_io::queue_consume::observe_authoritative_queue_state(
                                    &file,
                                    &invocation.target_content,
                                )
                            {
                                eprintln!(
                                    "[queue] answered free-text authority publication failed for {}: {error}",
                                    file.display()
                                );
                            }
                        }
                        agent_doc_ops_log_io::log_op(
                            &file,
                            &format!(
                                "answered_free_text_strike_applied file={} projection_id={} capture_id={} response_sha256={} nodes={}",
                                file.display(),
                                invocation.projection_id,
                                invocation.capture_id,
                                invocation.response_sha256,
                                invocation.node_keys.len(),
                            ),
                        );
                    }
                    Err(error) => {
                        agent_doc_ops_log_io::log_op(
                            &file,
                            &format!(
                                "answered_free_text_strike_deferred file={} projection_id={} capture_id={} error={}",
                                file.display(),
                                invocation.projection_id,
                                invocation.capture_id,
                                agent_doc_secret_redact::redact(&error.to_string())
                                    .replace(char::is_whitespace, "_"),
                            ),
                        );
                        eprintln!(
                            "[queue] answered free-text projection deferred for {}: {error}",
                            file.display()
                        );
                    }
                }
                result
            },
        )?
    }

    fn commit_document(
        &self,
        file: &Path,
        authoritative_compaction: bool,
    ) -> anyhow::Result<agent_doc_controller_io::project_controller::ControllerCommitDocumentOutcome>
    {
        // Runs INSIDE the controller process (invoked by `handle_commit_document_rpc`).
        // `commit_document_in_controller` marks the commit as controller-owned so it
        // does not re-delegate over the socket and treats the relay barrier the
        // handler already flushed as pre-converged (`#cp-commit`).
        let outcome =
            agent_doc_commit_io::commit_document_in_controller(file, authoritative_compaction)?;
        Ok(
            agent_doc_controller_io::project_controller::ControllerCommitDocumentOutcome {
                did_commit: outcome.did_commit,
                vcs_refresh_signaled: outcome.vcs_refresh_signaled,
            },
        )
    }

    fn commit_live_turn_document(
        &self,
        file: &Path,
        current: &str,
        queue_settlement: Option<
            &agent_doc_controller_io::project_controller::LiveTurnQueueSettlement,
        >,
        publish: &agent_doc_controller_io::project_controller::LiveTurnCommitPublication<'_>,
    ) -> anyhow::Result<agent_doc_controller_io::project_controller::LiveTurnCommitOutcome> {
        agent_doc_commit_io::commit_clean_document_during_live_turn(
            file,
            current,
            queue_settlement,
            publish,
        )
    }

    fn compact_document(
        &self,
        file: &Path,
        invocation: agent_doc_controller_io::project_controller::ControllerCompactDocumentInvocation,
    ) -> anyhow::Result<agent_doc_controller_io::project_controller::ControllerCompactDocumentOutcome>
    {
        agent_doc_document_realtime_io::with_controller_document_mutation(|| {
            agent_doc_compact_io::run_in_controller(
                file,
                invocation.keep,
                invocation.component_name.as_deref(),
                invocation.message.as_deref(),
                invocation.tag.as_deref(),
                invocation.commit,
                invocation.force_disk,
                agent_doc_compact_io::parse_invocation_lint(invocation.lint.as_deref())?,
            )
        })
    }

    fn complete_compact_projection(
        &self,
        invocation: agent_doc_controller_io::project_controller::ControllerCompactProjectionCompletion,
    ) -> anyhow::Result<
        agent_doc_controller_io::project_controller::ControllerCompactProjectionCompletionOutcome,
    > {
        agent_doc_document_realtime_io::with_controller_document_mutation(|| {
            agent_doc_compact_io::complete_retained_projection(
                &invocation.file,
                &invocation.continuation_id,
                &invocation.live_content,
                &invocation.committed_content,
                invocation.target_component.as_deref(),
                invocation.commit,
            )
        })
    }

    fn refresh_dashboard_projection(&self, project_root: &Path) -> anyhow::Result<bool> {
        agent_dashboard::refresh_if_armed(project_root)
    }

    fn document_maintenance_supported(&self) -> bool {
        true
    }

    fn reserve_document_maintenance(&self, file: &Path) -> anyhow::Result<Option<String>> {
        agent_doc_preflight_command_io::reserve_controller_queue_maintenance(file)
    }

    fn run_document_maintenance(&self, file: &Path, token: &str) -> anyhow::Result<()> {
        // `#q-e9483473162d`: the controller-hosted form of the detached
        // `preflight --queue-maintenance-only` child.
        close_mechanical_reported_rows_before_maintenance(file, false);
        agent_doc_preflight_command_io::run_controller_queue_maintenance(file, token)
    }

    fn release_document_maintenance(&self, file: &Path, token: &str) {
        agent_doc_preflight_command_io::release_controller_queue_maintenance(file, token);
    }

    fn continuation_reconcile_supported(&self) -> bool {
        true
    }

    fn pending_continuation_reconcile(&self, file: &Path) -> anyhow::Result<Option<String>> {
        Ok(
            agent_doc_queue_io::continuation_reconcile::load_pending(file)?
                .map(|pending| pending.generation),
        )
    }

    fn run_continuation_reconcile(&self, file: &Path) -> anyhow::Result<()> {
        // `#q-c71d106debc4`: the controller-hosted form of the closeout's inline
        // `queue_continuation::reconcile_marker`.
        agent_doc_queue_io::continuation_reconcile::run_pending(file, "controller").map(|_| ())
    }

    fn lifecycle_projection_supported(&self) -> bool {
        true
    }

    fn pending_lifecycle_projection(&self, file: &Path) -> anyhow::Result<Option<String>> {
        Ok(
            agent_doc_queue_io::lifecycle_projection::load_pending(file)?
                .map(|pending| pending.generation),
        )
    }

    fn run_lifecycle_projection(&self, file: &Path) -> anyhow::Result<()> {
        // `#q-9f8f5f60c2c3`: repaint the rows of ledger-only lifecycle
        // transitions (freeze, worker proof of life) as soon as they happen.
        agent_doc_queue_io::lifecycle_projection::run_pending(
            &CliQueueCommandEffects,
            file,
            "controller",
            agent_doc_queue_io::lifecycle_projection::ApplyOwner::Background,
        )
        .map(|_| ())
    }

    fn preflight_revision_cache_supported(&self) -> bool {
        true
    }

    fn refresh_preflight_revision_cache(&self, file: &Path) -> anyhow::Result<()> {
        // `#q-1d2a127f32aa`: edit-driven, per-revision stuck verdict that
        // preflight's stuck-cycle phase reads instead of sweeping.
        agent_doc_preflight_command_io::revision_cache::refresh_preflight_revision_cache(file)
    }

    fn stuck_sweep_verdict(
        &self,
        file: &Path,
        closeout: Option<&agent_doc_state_backbone::CloseoutProjection>,
    ) -> anyhow::Result<Option<agent_doc_controller_io::preflight_revision_cache::StuckSweepVerdict>>
    {
        agent_doc_preflight_command_io::revision_cache::stuck_sweep_verdict(file, closeout)
    }

    fn restore_queue_loop_items(
        &self,
        file: &Path,
        queue_id: &str,
        roster: &[String],
        source_content: &str,
    ) -> anyhow::Result<usize> {
        agent_doc_queue_io::queue_schedule::restore_loop_items_for_queue_from_source_with_effects(
            &CliQueueCommandEffects,
            file,
            queue_id,
            roster,
            source_content,
        )
    }

    fn refresh_upstream_state(
        &self,
        project_root: &Path,
        documents: &[(PathBuf, String)],
    ) -> anyhow::Result<Option<u64>> {
        // `#operatorshouldnneed`: the controller's scheduled refresh for
        // documents with no admissions.
        agent_doc_preflight_io::upstream_state::run_scheduled_upstream_refresh(
            project_root,
            documents,
        )
    }
}

/// The first step of every background maintenance run, detached child or
/// controller worker: close mechanical ☑️ rows before the maintenance lock, so
/// a long coordinator turn does not leave them open until closeout.
fn close_mechanical_reported_rows_before_maintenance(file: &Path, print: bool) {
    match queue_completion_feedback::close_mechanical_reported_rows(file, &CliQueueCommandEffects) {
        Ok(outcomes) if print && outcomes.iter().any(|outcome| outcome.closed()) => {
            queue_completion_feedback::print_mechanical_closeout(file, &outcomes);
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!(
                "[queue] mechanical reported closeout did not run for {}: {error:#}",
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "mechanical_reported_closeout_failed file={} error={}",
                    file.display(),
                    format!("{error:#}").replace('\n', " | "),
                ),
            );
        }
    }
}

static PROJECT_CONTROLLER_RUNTIME_EFFECTS: CliProjectControllerRuntimeEffects =
    CliProjectControllerRuntimeEffects;

struct CliSyncRuntimeEffects;

impl agent_doc_sync_io::SyncRuntimeEffects for CliSyncRuntimeEffects {
    fn resolve_current_document(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
    }

    fn write_current_document(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        agent_doc_document_realtime_io::atomic_write_through_authority(file, content)
    }

    fn commit(&self, file: &Path) -> anyhow::Result<bool> {
        agent_doc_commit_io::commit(file)
    }

    fn detect_jb_cache_conflict_cancel_recoverable(&self, file: &Path) -> anyhow::Result<bool> {
        agent_doc_session_check_io::detect_jb_cache_conflict_cancel_recoverable(file)
    }

    fn detect_uncommitted_closeout_drift(&self, file: &Path) -> anyhow::Result<Option<String>> {
        agent_doc_session_check_io::detect_uncommitted_closeout_drift(
            file,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
    }

    fn repair(&self, file: &Path) -> anyhow::Result<agent_doc_turn::repair::RepairOutcome> {
        agent_doc_repair_command_io::repair(file)
    }

    fn repair_stale_preflight_started_cycle(
        &self,
        file: &Path,
    ) -> anyhow::Result<agent_doc_turn::repair::RepairOutcome> {
        let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
        let effects =
            agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
        agent_doc_repair_io::repair_stale_preflight_started_cycle(&effects, file)
    }

    fn save_pending(&self, file: &Path, response: &str) -> anyhow::Result<()> {
        let current_content = self.resolve_current_document(file, "sync_save_pending_capture")?;
        agent_doc_repair_io::pending::save_pending_with_current_content(
            file,
            response,
            &current_content,
        )
    }

    fn session_check_inspect(
        &self,
        file: &Path,
    ) -> anyhow::Result<agent_doc_sync_io::SyncSessionCheckStatus> {
        match agent_doc_session_check_io::inspect_read_only(
            file,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )? {
            // `#steerinterruptexit`: the turn is finished; the steering is the
            // next turn's input, not an unfinished turn for `fix` to repair.
            agent_doc_session_check_io::SessionCheckStatus::Ok(message)
            | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                Ok(agent_doc_sync_io::SyncSessionCheckStatus::Ok(message))
            }
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => Ok(
                agent_doc_sync_io::SyncSessionCheckStatus::Interrupted(message),
            ),
        }
    }

    fn resolve_cross_root_document_pane(
        &self,
        project_root: &Path,
        file: &Path,
        deadline: std::time::Duration,
    ) -> anyhow::Result<agent_doc_sync_io::CrossRootDocumentPaneObservation> {
        use agent_doc_controller_io::project_controller::AuthoritativeActorBindingObservation;
        use agent_doc_sync_io::CrossRootDocumentPaneObservation;

        Ok(match agent_doc_controller_io::project_controller::authoritative_actor_binding_with_deadline(
            project_root,
            file,
            deadline,
        )? {
            AuthoritativeActorBindingObservation::Found(record) => {
                CrossRootDocumentPaneObservation::Found(
                agent_doc_controller_io::project_controller::ControllerTmuxActorBinding {
                    document_path: record.document_id,
                    session_id: record.session_id,
                    pane_id: record.pane_id,
                    generation: record.generation,
                },
                )
            }
            AuthoritativeActorBindingObservation::Missing => {
                CrossRootDocumentPaneObservation::Missing
            }
            AuthoritativeActorBindingObservation::DeadlineExceeded { deadline } => {
                CrossRootDocumentPaneObservation::DeadlineExceeded { deadline }
            }
        })
    }

    fn ensure_cross_root_document_pane(
        &self,
        project_root: &Path,
        file: &Path,
    ) -> anyhow::Result<Option<String>> {
        let receipt = agent_doc_controller_io::project_controller::ensure_layout_document_pane(
            project_root,
            file,
        )?;
        Ok(receipt.pane_id)
    }

    fn provision_pane(
        &self,
        tmux: &tmux_router::Tmux,
        file: &Path,
        session_id: &str,
        file_path: &str,
        context_session: Option<&str>,
        col_args: &[String],
        route_after_start: bool,
    ) -> anyhow::Result<String> {
        let effects = agent_doc_route_io::runtime_effects::route_startup_effects();
        let _focus_guard =
            agent_doc_route_io::invocation::DeferStartupFocusToLayoutGuard::set(true);
        if route_after_start {
            agent_doc_route_io::startup::provision_and_route_pane(
                tmux,
                file,
                session_id,
                file_path,
                context_session,
                col_args,
                effects,
            )
        } else {
            agent_doc_route_io::startup::provision_pane(
                tmux,
                file,
                session_id,
                file_path,
                context_session,
                col_args,
                effects,
            )
        }
    }
}

static SYNC_RUNTIME_EFFECTS: CliSyncRuntimeEffects = CliSyncRuntimeEffects;

struct CliCompactRuntimeEffects;

impl agent_doc_compact_io::CompactRuntimeEffects for CliCompactRuntimeEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
    }

    fn force_disk_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::resolve_disk_current_document_content(file, source)
    }

    fn begin_force_disk_authority_scope(
        &self,
        file: &Path,
        source: &str,
    ) -> anyhow::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(
            agent_doc_document_realtime_io::begin_force_disk_authority_scope(file, source)?,
        ))
    }

    fn commit_with_outcome(
        &self,
        file: &Path,
    ) -> anyhow::Result<agent_doc_compact_io::CompactCommitOutcome> {
        // `#jb-compact-commit-historical-patchback-guard`: this is the PRODUCTION
        // compaction closeout. Route through the compaction-aware commit entry —
        // otherwise the committed-historical response-patchback guard refuses the
        // compacted document because HEAD still carries the `### Re:` turns the
        // compaction just archived, and Compact Exchange fails closed with
        // "refusing to auto-adopt committed historical response patchback"
        // (observed live on agent-doc-bugs2.md). dd9ca291 fixed only the test
        // double (`TestCompactRuntimeEffects`); this CLI impl was still on the
        // plain `commit_with_outcome`, so the authoritative-compaction stand-down
        // never engaged in the real binary. Correctness stays enforced by
        // `verify_compact_head_landed` afterward. Keep this in lockstep with the
        // test double.
        let outcome = agent_doc_commit_io::commit_document_in_controller(file, true)?;
        Ok(agent_doc_compact_io::CompactCommitOutcome {
            did_commit: outcome.did_commit,
            vcs_refresh_signaled: outcome.vcs_refresh_signaled,
        })
    }

    fn atomic_write(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        agent_doc_document_realtime_io::atomic_write_through_authority(file, content)
    }

    fn force_disk_atomic_write(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        agent_doc_document_realtime_io::atomic_write_force_disk_through_authority(file, content)
    }

    fn try_editor_converge(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> anyhow::Result<bool> {
        agent_doc_write_converge_io::try_editor_converge(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )
    }

    fn guard_no_stale_snapshot_reset_drift(
        &self,
        file: &Path,
        projected: Option<&str>,
        visible: &str,
        stage: &str,
    ) -> anyhow::Result<bool> {
        let _ = (file, projected, visible, stage);
        Ok(false)
    }
}

static COMPACT_RUNTIME_EFFECTS: CliCompactRuntimeEffects = CliCompactRuntimeEffects;

/// Document mode for agent-doc sessions.
#[derive(Clone, Debug, ValueEnum)]
pub enum AgentDocMode {
    /// Append-mode: alternating ## User / ## Assistant blocks
    Append,
    /// Template-mode: in-place component patching
    Template,
    /// Stream-mode: recovery checkpoints plus one final CRDT write
    Stream,
}

#[derive(Clone, Debug, ValueEnum)]
pub enum PatchMode {
    Replace,
    Append,
    Prepend,
}

struct CliWorkflowDoctorEffects;

impl agent_doc_workflow_io::doctor::WorkflowDoctorEffects for CliWorkflowDoctorEffects {
    fn current_document_content(&mut self, file: &Path) -> anyhow::Result<Option<String>> {
        agent_doc_document_realtime_io::peek_current_document_content(
            file,
            "workflow_doctor_structure",
        )
        .map(Some)
    }

    fn inspect_session_check(
        &mut self,
        file: &Path,
    ) -> anyhow::Result<Option<agent_doc_workflow_io::doctor::LiveSessionCheckFacts>> {
        let report = agent_doc_session_check_io::inspect_read_only_with_warnings(
            file,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )?;
        let facts = match report.status {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                agent_doc_workflow_io::doctor::LiveSessionCheckFacts {
                    ok: Some(true),
                    status: Some("ok".to_string()),
                    message: Some(message),
                    warnings: report.warnings,
                }
            }
            agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                agent_doc_workflow_io::doctor::LiveSessionCheckFacts {
                    ok: Some(true),
                    status: Some("steering_pending".to_string()),
                    message: Some(message),
                    warnings: report.warnings,
                }
            }
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => {
                agent_doc_workflow_io::doctor::LiveSessionCheckFacts {
                    ok: Some(false),
                    status: Some("interrupted".to_string()),
                    message: Some(message),
                    warnings: report.warnings,
                }
            }
        };
        Ok(Some(facts))
    }

    fn inspect_actor(
        &mut self,
        project_root: &Path,
        file: &Path,
    ) -> anyhow::Result<agent_doc_workflow::doctor::ActorDoctorFacts> {
        let inspection = agent_doc_controller_io::project_controller::inspect_actor(
            project_root,
            Some(file),
            None,
            None,
        )?;
        let mut facts = agent_doc_workflow::doctor::ActorDoctorFacts {
            inspection_available: true,
            record_present: inspection.record.is_some(),
            state: None,
            generation: None,
            pane: None,
            supervisor_pid: None,
            controller_fresh: None,
            supervisor_fresh: None,
            guidance: None,
        };
        if let Some(record) = inspection.record {
            facts.state = Some(record.state.as_str().to_string());
            facts.generation = Some(record.generation);
            facts.pane = Some(record.pane_id);
        }
        if let Some(lease) = inspection.supervisor_lease {
            facts.supervisor_pid = lease.supervisor_pid;
        }
        if let Some(freshness) = inspection.freshness {
            facts.controller_fresh = freshness.controller.matches_installed;
            facts.supervisor_fresh = freshness
                .route_owned_supervisor
                .as_ref()
                .and_then(|process| process.matches_installed);
            facts.guidance = Some(freshness.guidance);
        }
        Ok(facts)
    }

    fn lazily_current_diverges(
        &mut self,
        file: &Path,
        disk_content: &str,
        _project_root: &Path,
    ) -> anyhow::Result<Option<bool>> {
        Ok(Some(
            agent_doc_document_realtime_io::durable_buffer_state(file, disk_content).is_some(),
        ))
    }
}

struct CliGcControllerEffects;

impl agent_doc_gc_io::GcControllerEffects for CliGcControllerEffects {
    fn close_stale_starting_actors(
        &mut self,
        project_root: &Path,
        stale_after: Duration,
        dry_run: bool,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::close_stale_starting_actors(
            project_root,
            stale_after,
            dry_run,
        )
    }

    fn close_stale_dead_pane_actors(
        &mut self,
        project_root: &Path,
        dry_run: bool,
        caller: &str,
        reason: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::close_stale_dead_pane_actors_with_tmux_for_caller(
            project_root,
            dry_run,
            caller,
            reason,
        )
    }

    fn prune_dead_actors(
        &mut self,
        project_root: &Path,
        prune_after: Duration,
        dry_run: bool,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::prune_dead_actors(
            project_root,
            prune_after,
            dry_run,
        )
    }

    fn terminate_stale_preparing_controllers(
        &mut self,
        project_root: &Path,
        stale_after: Duration,
        dry_run: bool,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::terminate_stale_preparing_controllers(
            project_root,
            stale_after,
            dry_run,
        )
    }

    fn reap_orphaned_preparing_controllers(
        &mut self,
        project_root: &Path,
        stale_after: Duration,
        dry_run: bool,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::reap_orphaned_preparing_controllers(
            project_root,
            stale_after,
            dry_run,
        )
    }

    fn reap_orphaned_preparing_controllers_all_projects(
        &mut self,
        stale_after: Duration,
        dry_run: bool,
        caller: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::reap_orphaned_preparing_controllers_all_projects(
            stale_after,
            dry_run,
            caller,
        )
    }

    fn reap_removed_project_root_controllers_all_projects(
        &mut self,
        stale_after: Duration,
        dry_run: bool,
        caller: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::reap_removed_project_root_controllers_all_projects(
            stale_after,
            dry_run,
            caller,
        )
    }
}

struct CliAdminControllerEffects {
    tmux: tmux_router::Tmux,
}

const ADMIN_PANE_OBSERVATION_TIMEOUT: Duration = Duration::from_millis(250);

impl Default for CliAdminControllerEffects {
    fn default() -> Self {
        Self {
            tmux: agent_doc_tmux_io::configured_tmux(),
        }
    }
}

impl CliAdminControllerEffects {
    fn observe_pane(
        &self,
        pane_id: &str,
        harness_name: &str,
    ) -> agent_doc_admin_io::PaneObservationView {
        let harness = agent_doc_harness::HarnessConfig::from_agent_name(harness_name);
        match agent_doc_tmux_io::capture_pane_with_ansi_bounded(
            &self.tmux,
            pane_id,
            ADMIN_PANE_OBSERVATION_TIMEOUT,
        ) {
            Ok(content) => match harness.dispatch_blocker_reason(&content) {
                Some(blocker) => agent_doc_admin_io::PaneObservationView {
                    status: "busy_or_blocked".to_string(),
                    blocker: Some(blocker),
                    detail: Some(
                        "effective harness classifier contradicts stored ready state".to_string(),
                    ),
                },
                None => agent_doc_admin_io::PaneObservationView {
                    status: "ready".to_string(),
                    blocker: None,
                    detail: None,
                },
            },
            Err(err) => agent_doc_admin_io::PaneObservationView {
                status: "unavailable".to_string(),
                blocker: None,
                detail: Some(err.to_string()),
            },
        }
    }
}

fn admin_receipt_view(
    receipt: agent_doc_controller_io::project_controller::ControllerAdminReceipt,
) -> agent_doc_admin_io::ControllerAdminReceiptView {
    agent_doc_admin_io::ControllerAdminReceiptView {
        receipt_id: receipt.receipt_id,
        operation_kind: receipt.operation_kind,
        document_id: receipt.document_id,
        status: receipt.status,
        diagnostic_payload: receipt.diagnostic_payload,
        failed_stage: receipt.failed_stage,
        unblock_hint: receipt.unblock_hint,
        observed_generation: receipt.observed_generation,
        current_generation: receipt.current_generation,
    }
}

fn actor_inspection_view(
    inspection: agent_doc_controller_io::project_controller::ControllerActorInspection,
) -> agent_doc_admin_io::ControllerActorInspectionView {
    agent_doc_admin_io::ControllerActorInspectionView {
        target: inspection.target,
        document_id: inspection.document_id,
        record: inspection.record,
        supervisor_lease: inspection.supervisor_lease,
        freshness: inspection.freshness,
        queue_head: inspection.queue_head,
        queue_projection: agent_doc_admin_io::QueueProjectionInspectionView {
            status: inspection.queue_projection.status,
            actor_generation: inspection.queue_projection.actor_generation,
            runtime_generation: inspection.queue_projection.runtime_generation,
            runtime_head_id: inspection.queue_projection.runtime_head_id,
            runtime_prompt: inspection.queue_projection.runtime_prompt,
            document_prompt: inspection.queue_projection.document_prompt,
            detail: inspection.queue_projection.detail,
        },
        pane_observation: agent_doc_admin_io::PaneObservationView {
            status: "unobserved".to_string(),
            ..agent_doc_admin_io::PaneObservationView::default()
        },
        queue_control: inspection.queue_control,
        queue_controls: inspection.queue_controls,
        queue_backpressure: inspection.queue_backpressure,
        editor_replica: inspection.editor_replica,
        projection_lag: inspection.projection_lag,
        dispatch_attempts: inspection.dispatch_attempts,
        admin_operations: inspection.admin_operations,
        projection_diagnostics: inspection.projection_diagnostics,
    }
}

impl agent_doc_admin_io::AdminControllerEffects for CliAdminControllerEffects {
    fn load_actor_list(
        &self,
        root: &Path,
    ) -> anyhow::Result<Vec<agent_doc_controller::fleet::ActorListRecord>> {
        let mut records =
            agent_doc_controller_io::project_controller::load_actor_list_records(root)?;
        for record in &mut records {
            if record.state == "ready" {
                let observation = self.observe_pane(&record.pane, &record.harness);
                record.state =
                    agent_doc_admin_io::effective_actor_state(&record.state, &observation);
            }
        }
        Ok(records)
    }

    fn load_registry_bindings(
        &self,
        root: &Path,
    ) -> anyhow::Result<Vec<agent_doc_controller::fleet::ActorListRegistryBinding>> {
        let registry = agent_doc_session_registry_io::load_in(root)?;
        Ok(registry
            .values()
            .map(
                |entry| agent_doc_controller::fleet::ActorListRegistryBinding {
                    session_id: entry.session_id.clone(),
                    cwd: entry.cwd.clone(),
                },
            )
            .collect())
    }

    fn pane_alive(&self, pane: &str) -> bool {
        self.tmux.pane_alive(pane)
    }

    fn inspect_actor(
        &self,
        root: &Path,
        document: Option<&Path>,
        session: Option<&str>,
        pane: Option<&str>,
    ) -> anyhow::Result<agent_doc_admin_io::ControllerActorInspectionView> {
        let inspection = agent_doc_controller_io::project_controller::inspect_actor(
            root, document, session, pane,
        )?;
        let mut view = actor_inspection_view(inspection);
        if let Some(record) = view.record.as_ref() {
            view.pane_observation = self.observe_pane(&record.pane_id, &record.harness);
            if agent_doc_admin_io::pane_observation_is_projection_lag(
                record.state.as_str(),
                &view.pane_observation,
            ) {
                view.projection_lag = true;
            }
        }
        Ok(view)
    }

    fn control_queue(
        &self,
        root: &Path,
        document: Option<&Path>,
        action: &str,
        observed_generation: Option<u64>,
        reason: Option<&str>,
        item_id: Option<&str>,
    ) -> anyhow::Result<agent_doc_admin_io::ControllerAdminReceiptView> {
        agent_doc_controller_io::project_controller::control_queue(
            root,
            document,
            action,
            observed_generation,
            reason,
            item_id,
        )
        .map(admin_receipt_view)
    }

    fn admin_reap(
        &self,
        root: &Path,
        document: Option<&Path>,
        session: Option<&str>,
        pane: Option<&str>,
        observed_generation: u64,
        reason: &str,
    ) -> anyhow::Result<agent_doc_admin_io::ControllerAdminReceiptView> {
        agent_doc_controller_io::project_controller::admin_reap(
            root,
            document,
            session,
            pane,
            observed_generation,
            reason,
        )
        .map(admin_receipt_view)
    }

    fn close_stale_dead_pane_actors_with_liveness(
        &self,
        root: &Path,
        pane_alive: &mut dyn FnMut(&str) -> bool,
        dry_run: bool,
        caller: &str,
        reason: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::close_stale_dead_pane_actors_for_caller(
            root, pane_alive, dry_run, caller, reason,
        )
    }

    fn close_stale_dead_pane_actors_with_tmux(
        &self,
        root: &Path,
        dry_run: bool,
        caller: &str,
        reason: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::close_stale_dead_pane_actors_with_tmux_for_caller(
            root, dry_run, caller, reason,
        )
    }

    fn close_stale_or_idle_actors_with_liveness(
        &self,
        root: &Path,
        pane_alive: &mut dyn FnMut(&str) -> bool,
        idle_for: Option<Duration>,
        dry_run: bool,
        caller: &str,
        reason: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::close_stale_or_idle_actors_for_caller(
            root, pane_alive, idle_for, dry_run, caller, reason,
        )
    }

    fn close_stale_or_idle_actors_with_tmux(
        &self,
        root: &Path,
        idle_for: Option<Duration>,
        dry_run: bool,
        caller: &str,
        reason: &str,
    ) -> anyhow::Result<(usize, usize)> {
        agent_doc_controller_io::project_controller::close_stale_or_idle_actors_with_tmux_for_caller(
            root, idle_for, dry_run, caller, reason,
        )
    }

    fn admin_handoff(
        &self,
        root: &Path,
        document: &Path,
        to_pane: &str,
        observed_generation: u64,
        reason: &str,
    ) -> anyhow::Result<agent_doc_admin_io::ControllerAdminReceiptView> {
        agent_doc_controller_io::project_controller::admin_handoff(
            root,
            document,
            to_pane,
            observed_generation,
            reason,
        )
        .map(admin_receipt_view)
    }

    fn repair_projection(
        &self,
        root: &Path,
        document: Option<&Path>,
        projection: &str,
        observed_generation: Option<u64>,
        reason: Option<&str>,
    ) -> anyhow::Result<agent_doc_admin_io::ControllerAdminReceiptView> {
        agent_doc_controller_io::project_controller::repair_projection(
            root,
            document,
            projection,
            observed_generation,
            reason,
        )
        .map(admin_receipt_view)
    }
}

struct CliQueueCommandEffects;

pub(crate) struct CliStreamRuntimeEffects;

pub(crate) static CLI_STREAM_RUNTIME_EFFECTS: CliStreamRuntimeEffects = CliStreamRuntimeEffects;

pub(crate) struct CliQueueConsumeWriteEffects;

pub(crate) static CLI_QUEUE_CONSUME_WRITE_EFFECTS: CliQueueConsumeWriteEffects =
    CliQueueConsumeWriteEffects;

impl agent_doc_queue_io::queue_consume::QueueConsumeWriteEffects for CliQueueConsumeWriteEffects {
    /// `#composefault` root, part 2: a queue writer derives its candidate over
    /// the document WITH any earlier binary write that is still only retained.
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::resolve_queue_command_document_content(file, source)
    }

    fn force_disk_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::resolve_disk_current_document_content(file, source)
    }

    fn atomic_write(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        agent_doc_document_realtime_io::atomic_write_through_authority(file, content)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        agent_doc_write_converge_io::converge_document_or_disk(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )
    }
}

fn cli_stream_effects() -> Arc<dyn agent_doc_stream_io::StreamRuntimeEffects> {
    Arc::new(CliStreamRuntimeEffects)
}

impl agent_doc_stream_io::StreamRuntimeEffects for CliStreamRuntimeEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
    }

    fn commit(&self, file: &Path) -> anyhow::Result<bool> {
        agent_doc_commit_io::commit(file)
    }

    fn save_pending(&self, file: &Path, response: &str) -> anyhow::Result<()> {
        let current_content = self.current_document_content(file, "stream_save_pending_capture")?;
        agent_doc_repair_io::pending::save_pending_with_current_content(
            file,
            response,
            &current_content,
        )
    }

    fn clear_pending(&self, file: &Path) -> anyhow::Result<()> {
        agent_doc_repair_io::pending::clear_pending(file)
    }

    fn atomic_write(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        agent_doc_document_realtime_io::atomic_write_through_authority(file, content)
    }

    fn try_ipc_stream_flush(
        &self,
        file: &Path,
        patches: &[agent_doc_template::PatchBlock],
        unmatched: &str,
    ) -> anyhow::Result<bool> {
        agent_doc_write_ipc_io::try_ipc_with_effects(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            patches,
            unmatched,
            None,
            None,
            None,
            None,
            None,
        )
        .map(|result| result.success)
    }

    fn fire_post_write(&self, file: &Path, session_id: &str) {
        let hook_effects = agent_doc_hooks_io::default_post_response_hook_effects();
        agent_doc_hooks_io::fire_post_write_with_effects(&hook_effects, file, session_id, 1);
        agent_doc_hooks_io::fire_doc_event(file, "post_write");
    }
}

fn queue_command_consume_outcome(
    outcome: agent_doc_queue_io::queue_consume::QueueConsumptionOutcome,
) -> agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome {
    agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome {
        consumed_text: outcome.consumed_text,
        consumed_count: outcome.consumed_count,
        remaining: outcome.remaining,
        drained: outcome.drained,
    }
}

fn parse_ack_owner(
    raw: &str,
) -> anyhow::Result<agent_doc_document::queue_projection::QueueOwnerProjection> {
    let raw = raw.trim();
    let (owner, generation) = raw.rsplit_once('#').with_context(|| {
        format!(
            "invalid --ack-owner {raw:?}; expected OWNER#GENERATION, for example subagent:worker#2"
        )
    })?;
    if owner.is_empty() {
        anyhow::bail!("invalid --ack-owner {raw:?}; OWNER must not be empty");
    }
    let generation = generation.parse::<u64>().with_context(|| {
        format!("invalid --ack-owner {raw:?}; GENERATION must be a positive integer")
    })?;
    if generation == 0 {
        anyhow::bail!("invalid --ack-owner {raw:?}; GENERATION must be greater than zero");
    }
    Ok(agent_doc_document::queue_projection::QueueOwnerProjection {
        owner: owner.to_string(),
        generation,
    })
}

fn ack_text_selector(
    occurrence: Option<usize>,
    owner: Option<&str>,
) -> anyhow::Result<Option<agent_doc_queue_io::queue_consume::AckTextSelector>> {
    use agent_doc_queue_io::queue_consume::AckTextSelector;

    match (occurrence, owner) {
        (Some(_), Some(_)) => anyhow::bail!(
            "--ack-occurrence and --ack-owner are alternative selectors; pass exactly one"
        ),
        (Some(0), None) => {
            anyhow::bail!("--ack-occurrence is one-based and must be greater than zero")
        }
        (Some(occurrence), None) => Ok(Some(AckTextSelector::Occurrence(occurrence))),
        (None, Some(raw)) => Ok(Some(AckTextSelector::Owner(parse_ack_owner(raw)?))),
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod ack_text_selector_tests {
    use super::*;

    #[test]
    fn occurrence_selector_is_one_based() {
        assert_eq!(
            ack_text_selector(Some(2), None).unwrap(),
            Some(agent_doc_queue_io::queue_consume::AckTextSelector::Occurrence(2))
        );
        assert!(ack_text_selector(Some(0), None).is_err());
    }

    #[test]
    fn owner_selector_parses_exact_attempt_identity() {
        let selector = ack_text_selector(None, Some("subagent:pr172-address-current#2"))
            .unwrap()
            .expect("owner selector");
        assert_eq!(
            selector,
            agent_doc_queue_io::queue_consume::AckTextSelector::Owner(
                agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: "subagent:pr172-address-current".to_string(),
                    generation: 2,
                }
            )
        );
    }

    #[test]
    fn selector_helper_refuses_two_discriminators() {
        assert!(ack_text_selector(Some(2), Some("subagent:worker#2")).is_err());
    }
}

impl agent_doc_queue_io::queue_cmd::QueueCommandEffects for CliQueueCommandEffects {
    /// `#composefault` root, part 2: a queue writer (report-complete, mechanical
    /// closeout, sync) derives its candidate over the document WITH any earlier
    /// binary write that is still only retained, so the write is that write's
    /// successor instead of a branch composed against it. Claim-marker
    /// projection is the exception: its generation CP write CAS-es the read
    /// against the relay canonical, so that read is the canonical
    /// (`#claimprojectionretry`).
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::resolve_queue_command_document_content(file, source)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        agent_doc_write_converge_io::converge_document_or_disk(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )?;
        // Publish the accepted write receipt into the bounded current-document
        // read graph before the projection loop verifies a fresh authority cut.
        agent_doc_document_realtime_io::invalidate_current_document_projection(file);
        Ok(())
    }

    /// `#claimprojectionretry`: a `retry_crdt_merge` refusal means a concurrent
    /// CRDT write is landing. Wait (bounded, returns early on convergence) for
    /// that delivery, then drop the cached authority cut so the retry reads the
    /// relay current rather than re-deriving from the refused base.
    fn settle_before_projection_retry(&self, file: &Path) {
        if let Err(error) =
            agent_doc_controller_io::project_controller::await_delivery_convergence_for_file(
                file,
                std::time::Duration::from_millis(500),
            )
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_claim_runtime_projection_settle_unavailable fallback=immediate_reread detail={}",
                    format!("{error:#}")
                        .replace('\n', " | ")
                        .chars()
                        .take(160)
                        .collect::<String>()
                ),
            );
        }
        agent_doc_document_realtime_io::invalidate_current_document_projection(file);
    }

    fn consume_free_text_queue_prompts_force_disk(
        &self,
        file: &Path,
        count: usize,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        agent_doc_queue_io::queue_consume::consume_free_text_queue_prompts_under_apply_guard(
            file,
            count,
            true,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
        .map(|outcome| outcome.map(queue_command_consume_outcome))
    }

    fn consume_free_text_queue_prompts_with_outcome(
        &self,
        file: &Path,
        count: usize,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        agent_doc_queue_io::queue_consume::consume_free_text_queue_prompts_under_apply_guard(
            file,
            count,
            false,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
        .map(|outcome| outcome.map(queue_command_consume_outcome))
    }

    fn strike_orphan_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        agent_doc_queue_io::queue_consume::strike_orphan_id_backed_queue_head_under_apply_guard(
            file,
            id,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
    }

    fn acknowledge_open_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        agent_doc_queue_io::queue_consume::acknowledge_open_id_backed_queue_head_under_apply_guard(
            file,
            id,
            None,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
    }

    fn acknowledge_open_id_backed_queue_head_for_attempt(
        &self,
        file: &Path,
        id: &str,
        attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        agent_doc_queue_io::queue_consume::acknowledge_open_id_backed_queue_head_under_apply_guard(
            file,
            id,
            attempt,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
    }

    fn acknowledge_paused_free_text_queue_head(
        &self,
        file: &Path,
        expected_head: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        agent_doc_queue_io::queue_consume::acknowledge_paused_free_text_queue_head_under_apply_guard(
            file,
            expected_head,
            None,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
        .map(|outcome| outcome.map(queue_command_consume_outcome))
    }

    fn acknowledge_paused_free_text_queue_head_with_selector(
        &self,
        file: &Path,
        expected_head: &str,
        selector: Option<&agent_doc_queue_io::queue_consume::AckTextSelector>,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        agent_doc_queue_io::queue_consume::acknowledge_paused_free_text_queue_head_under_apply_guard(
            file,
            expected_head,
            selector,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
        .map(|outcome| outcome.map(queue_command_consume_outcome))
    }

    fn acknowledge_paused_free_text_queue_head_with_response(
        &self,
        file: &Path,
        expected_head: &str,
        selector: Option<&agent_doc_queue_io::queue_consume::AckTextSelector>,
        response: agent_doc_queue_io::queue_consume::AckTextResponse<'_>,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        agent_doc_queue_io::queue_consume::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
            file,
            expected_head,
            selector,
            response,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
        .map(|outcome| outcome.map(queue_command_consume_outcome))
    }

    fn prune_noise_queue_heads(
        &self,
        file: &Path,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<usize> {
        agent_doc_queue_io::queue_consume::prune_noise_queue_heads_under_apply_guard(
            file,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
    }

    fn converge_captured_answered_free_text_projection(
        &self,
        file: &Path,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<usize> {
        agent_doc_queue_io::queue_consume::converge_captured_answered_free_text_projection_under_apply_guard(
            file,
            &CLI_QUEUE_CONSUME_WRITE_EFFECTS,
            apply_guard,
        )
    }
}

#[derive(Default)]
struct CliWatchDaemonEffects {
    actor_contexts: HashMap<PathBuf, agent_doc_run_context_io::ActorContext>,
}

impl agent_doc_watch_io::WatchDaemonEffects for CliWatchDaemonEffects {
    fn flush_stream_to_document(
        &mut self,
        file: &Path,
        text: &str,
        target: &str,
        baseline: &str,
    ) -> anyhow::Result<()> {
        agent_doc_stream_io::flush_to_document(
            file,
            text,
            target,
            baseline,
            &CLI_STREAM_RUNTIME_EFFECTS,
        )
    }

    fn route_file_change(
        &mut self,
        base_dir: &Path,
        doc_id: &str,
        file: &str,
        raw: &agent_doc_document_realtime::watch_authority::RawWatchEvent,
        current_content: &str,
    ) -> anyhow::Result<agent_doc_document_realtime::watch_authority::WatchDelivery> {
        let observation =
            agent_doc_watch_io::observe_document_event(doc_id, file, raw, current_content);
        if let Some(event) = observation.state_event {
            let actor = agent_doc_session_actor_io::document_actor_in(base_dir, file);
            let base_dir = base_dir.to_path_buf();
            actor.submit(
                agent_doc_document_realtime::session_ops::SessionOpKind::FileWatch,
                move |_ctx| -> anyhow::Result<()> {
                    publish_reactive_state_event(&base_dir, &event)?;
                    Ok(())
                },
            )??;
        }
        // A filesystem change cannot outrank an open editor. Retain its exact
        // disk bytes as a Lazily user-decision candidate, or settle an older
        // candidate when the CP current document proves the same bytes were
        // saved. Filesystem live-buffer projections are not an authority input.
        let (relay_has_live_editor, relay_editor_content) =
            match agent_doc_crdt_relay_io::current_text_for_file_nonblocking(Path::new(file)) {
                Ok(agent_doc_crdt_relay_io::CurrentText::Current {
                    text, live_editors, ..
                }) => (live_editors > 0, Some(text)),
                Ok(agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica)
                | Ok(agent_doc_crdt_relay_io::CurrentText::EditorSyncPending) => (true, None),
                Ok(agent_doc_crdt_relay_io::CurrentText::Detached) | Err(_) => (false, None),
            };
        let editor_content = relay_editor_content;
        let has_live_editor = relay_has_live_editor;
        let all_live_match_disk = has_live_editor
            && editor_content
                .as_deref()
                .is_some_and(|content| content == current_content);
        let disk_candidate_pending = if all_live_match_disk {
            if let Err(e) =
                agent_doc_document_realtime_io::clear_pending_external_disk_decision_on_editor_save(
                    Path::new(file),
                    current_content,
                    "file_watch_editor_save_flushed",
                )
            {
                eprintln!("[watch] saved-editor pending settlement failed for {file}: {e}");
            }
            false
        } else if let Some(editor_content) = editor_content.as_deref() {
            match agent_doc_document_realtime_io::retain_external_disk_candidate(
                Path::new(file),
                editor_content,
                current_content,
                "file_watch_external_disk_change",
            ) {
                Ok(Some(intent_id)) => {
                    agent_doc_ops_log_io::log_op(
                        Path::new(file),
                        &format!(
                            "file_watch_external_disk_pending file={} intent_id={} editor_hash={} disk_hash={} mutation=none",
                            file,
                            intent_id,
                            agent_doc_document_realtime_io::document_content_hash(editor_content),
                            agent_doc_document_realtime_io::document_content_hash(current_content),
                        ),
                    );
                    true
                }
                Ok(None) => false,
                Err(e) => {
                    eprintln!("[watch] failed to retain external disk candidate for {file}: {e}");
                    true
                }
            }
        } else if has_live_editor {
            // Preserve the disk candidate even while several editor replicas
            // are still converging and no exact editor cut can be proven. The
            // empty expected-hash marker keeps reconnect mutation-free.
            match agent_doc_document_realtime_io::retain_external_disk_candidate_without_editor_cut(
                Path::new(file),
                current_content,
                "file_watch_external_disk_change_unproven_editor_cut",
            ) {
                Ok(intent_id) => {
                    agent_doc_ops_log_io::log_op(
                        Path::new(file),
                        &format!(
                            "file_watch_external_disk_pending file={} intent_id={} editor_hash=unproven disk_hash={} mutation=none",
                            file,
                            intent_id,
                            agent_doc_document_realtime_io::document_content_hash(current_content),
                        ),
                    );
                    true
                }
                Err(e) => {
                    eprintln!(
                        "[watch] failed to retain external disk candidate without editor cut for {file}: {e}"
                    );
                    true
                }
            }
        } else {
            false
        };
        if !disk_candidate_pending
            && let Err(e) = agent_doc_controller_io::project_controller::route_disk_change_signal_via_controller_model_for_doc(
                Path::new(file),
                &observation.delivery,
            )
        {
            eprintln!("[watch] disk-change reconcile signal failed for {file}: {e}");
        }
        Ok(observation.delivery)
    }

    fn on_file_change(&mut self, path: &Path) -> anyhow::Result<()> {
        let ac = self
            .actor_contexts
            .entry(path.to_path_buf())
            .or_insert_with(|| agent_doc_run_context_io::actor_context(path.to_path_buf()));
        ac.on_file_change(path.to_path_buf());
        Ok(())
    }

    fn on_config_change(&mut self) -> anyhow::Result<usize> {
        for ac in self.actor_contexts.values() {
            ac.on_config_change();
        }
        Ok(self.actor_contexts.len())
    }

    fn on_stream_dead(&mut self, path: &Path) -> anyhow::Result<()> {
        self.actor_contexts.remove(path);
        Ok(())
    }
}

#[cfg(not(test))]
fn publish_reactive_state_event(
    project_root: &Path,
    event: &agent_doc_state_backbone::StateEvent,
) -> anyhow::Result<bool> {
    agent_doc_controller_io::project_controller::publish_state_event(project_root, event)
}

#[cfg(test)]
fn publish_reactive_state_event(
    project_root: &Path,
    event: &agent_doc_state_backbone::StateEvent,
) -> anyhow::Result<bool> {
    agent_doc_controller_io::project_controller::append_state_event_for_test(project_root, event)
}

/// Structural node operations for `agent-doc exchange` (Phase 4 of the
/// exchange-tree plan). Each op mutates the exchange as a tree of distinct
/// response/prompt nodes, so it cannot bleed one node's content into another.
#[derive(Subcommand)]
enum ExchangeAction {
    /// List exchange nodes (id, kind, label) as JSON
    List {
        /// Path to the session document
        file: PathBuf,
    },
    /// Remove one exchange node by its stable id
    Remove {
        /// Path to the session document
        file: PathBuf,
        /// Node id (from `exchange list`)
        #[arg(long)]
        id: String,
    },
    /// Append an agent response turn; the body is read from stdin
    AddResponse {
        /// Path to the session document
        file: PathBuf,
        /// Response heading text (rendered as `### Re: <header>`)
        #[arg(long)]
        header: String,
    },
    /// Append a user prompt turn; the text is read from stdin
    AddPrompt {
        /// Path to the session document
        file: PathBuf,
    },
    /// Move a node immediately before/after an anchor node
    Move {
        /// Path to the session document
        file: PathBuf,
        /// Node id to move
        #[arg(long)]
        id: String,
        /// Anchor node id
        #[arg(long)]
        anchor: String,
        /// Insert before the anchor (default: after)
        #[arg(long)]
        before: bool,
    },
}

/// Focused `agent:status` operations. These are deliberately separate from
/// response writeback so a long-running open turn can refresh status without
/// capturing or committing its response cycle.
#[derive(Subcommand)]
enum StatusAction {
    /// Update only the status component while leaving the active cycle open
    Set {
        /// Path to the session document
        file: PathBuf,
        /// Current result of the status synchronization instruction
        #[arg(long)]
        text: String,
        /// Bypass editor convergence and write directly to disk
        #[arg(long)]
        force_disk: bool,
    },
    /// Fold a nested, duplicated, unclosed, or orphaned `status:sync` structure
    /// in `agent:status` into exactly one managed block (keeps the latest sync
    /// payload; leaves the active cycle open)
    Repair {
        /// Path to the session document
        file: PathBuf,
        /// Bypass editor convergence and write directly to disk
        #[arg(long)]
        force_disk: bool,
    },
}

/// Focused `agent:place` operations. These replace only the bytes inside
/// `place:out` and leave the response cycle open.
#[derive(Subcommand)]
enum PlaceAction {
    /// Replace the `place:out` body for one place id
    Set {
        /// Path to the session document
        file: PathBuf,
        /// `id` of the `agent:place` to answer
        #[arg(long)]
        id: String,
        /// Answer text. agent-doc owns the `place:out` markers
        #[arg(long)]
        text: String,
        /// Bypass editor convergence and write directly to disk
        #[arg(long)]
        force_disk: bool,
    },
    /// Fold a missing, unclosed, duplicated, or orphaned `place:out` into one block
    Repair {
        /// Path to the session document
        file: PathBuf,
        /// Bypass editor convergence and write directly to disk
        #[arg(long)]
        force_disk: bool,
    },
}

/// Turn lifecycle actions for `agent-doc turn-status`
/// (#claude-busy-status-during-active-turn).
#[derive(Subcommand)]
pub enum TurnStatusAction {
    /// A turn just started: keep the document name and show "turn in progress".
    Active,
    /// The turn just ended: clear the status while keeping the document name.
    Idle,
    /// Install the monitor's hooks for Claude, Codex, and OpenCode.
    Install {
        /// Install root for all harnesses (default: cwd). Mainly for testing.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Install into each harness's user config dir instead of the project.
        #[arg(long)]
        user: bool,
        /// Also enable tmux `pane-border-status` on the running server so the
        /// "turn in progress" border title is visible immediately.
        #[arg(long)]
        tmux: bool,
    },
}

/// Shown after the (long) command list so a new user knows which handful of
/// commands to start with. Keep it in step with the README "Getting started"
/// section; `tests/test_cli.rs` pins both.
const GETTING_STARTED_HELP: &str = "\
Getting started:
  cd your-project && agent-doc init          Set up .agent-doc/ in a git repository
  agent-doc skill install --harness claude   Teach your agent the workflow (or: codex, grok, opencode, --all)
  agent-doc plugin install jetbrains         Optional editor plugin (or: vscode)
  agent-doc init notes.md \"My Topic\"         Create a session document, then write a request in it
  agent-doc run notes.md                     Run one turn (or /agent-doc notes.md in Claude Code)

Guide: https://github.com/btakita/agent-doc#getting-started";

#[derive(Parser)]
#[command(
    name = "agent-doc",
    version,
    about = "Interactive document sessions with AI agents",
    after_help = GETTING_STARTED_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

fn looks_like_document_path(arg: &str) -> bool {
    let path = Path::new(arg);
    path.exists() || path.components().count() > 1 || path.extension().is_some()
}

fn is_known_subcommand(arg: &str) -> bool {
    Cli::command()
        .get_subcommands()
        .any(|sub| sub.get_name() == arg || sub.get_all_aliases().any(|alias| alias == arg))
}

/// `#recycleforce` — pure decision: should a forced single-project `admin recycle`
/// escalate a dead supervisor to a kill+cold-start (`session restart-supervisor`)?
///
/// Only when ALL hold:
/// - `force` was passed (default behavior — no escalation — is unchanged),
/// - the controller recycle was a no-op (`recycled == false`, i.e. no live
///   controller answered, which on a forced recycle is the dead-supervisor signal),
/// - the operator passed a positional `target` that is a *document file* we can
///   cold-start (`session restart-supervisor` needs a file, not a project root).
///
/// Side-effect free so the escalation gate is unit-testable without driving a real
/// supervisor. The reused `session_actor_cmd::restart` carries its own
/// self-ancestor guard, so this decision deliberately does NOT re-implement one.
/// Whether a no-op `admin recycle` should escalate to a kill+cold-start
/// (`session restart-supervisor`). `#recycleforce` / `#recycle-no-boundaries`:
/// a recycle that found no live controller is almost always an operator trying
/// to bring a document's session back — either a DEAD supervisor (stale socket)
/// or a live supervisor whose project controller went away. `admin recycle` only
/// re-execs a *live* controller onto the fresh binary; it cannot revive those on
/// its own. Rather than dead-end with "nothing to recycle" and make the operator
/// pick a different command, escalate automatically whenever a session-document
/// path was given.
///
/// This is intentionally NOT gated on `--force` — recycle should "just work".
/// `--force` still flows through to `session_actor_cmd::restart`, where it
/// controls only whether a *busy* live pane is interrupted; the default keeps the
/// busy-pane guard. The reused `session_actor_cmd::restart` carries the same
/// self-ancestor guard `admin kill-supervisor` uses, so an escalation never tears
/// down the caller's own ancestor supervisor, and it routes a live supervisor to
/// a continue-restart and a dead one to a cold-start — so this single escalation
/// path covers every degraded state.
fn recycle_should_escalate_dead_supervisor(recycled: bool, target: Option<&Path>) -> bool {
    if recycled {
        return false;
    }
    match target {
        // A document path the operator typed (`agent-doc admin recycle <FILE>`).
        // Require an extension or an existing non-directory file so a bare
        // project-root directory argument does not get fed to
        // `session restart-supervisor`, which expects a session document.
        Some(path) => {
            if path.is_dir() {
                return false;
            }
            path.is_file() || path.extension().is_some()
        }
        None => false,
    }
}

/// Bounded wait for a `session *` ensure-or-cold-start to settle before retrying.
const SESSION_ENSURE_SUPERVISOR_WAIT: Duration = Duration::from_secs(8);

/// #supresilience Part C — classify a `session *` failure as a dead/unreachable-
/// supervisor fail-closed refusal that an ensure-or-cold-start should escalate.
///
/// These are the exact refusals `session_actor_cmd::clear` raises when it cannot
/// deliver a clear because there is no usable supervisor AND no live pane to fall
/// back on (verified against `src/session_actor_cmd.rs`):
/// - `ensure_supervisor_socket`: "no live supervisor socket for {} ..." (no socket).
/// - `send_command` context: "failed to contact supervisor for {}" (a STALE socket
///   left by a crashed supervisor — the Part B crash case).
/// - legacy IPC + no pane: "supervisor does not support clear IPC and no live pane
///   is available for direct `/clear` submission for {} ...".
///
/// It deliberately does NOT match:
/// - the controller-connect timeout ("timed out waiting for project controller ..."),
///   because when the whole control plane is down the escalation (`restart` →
///   `request_supervisor_replacement`) hits the same timeout and cannot help; and
/// - the turn-scoped no-op reports ("No active turn to cancel for ...", stop-agent's
///   supervisor-provided errors), so `stop-agent` / `cancel-turn` stay fail-closed and
///   never fabricate a turn (they are also not wrapped).
fn session_error_is_missing_supervisor(err: &anyhow::Error) -> bool {
    match agent_doc_supervisor_io::ipc::supervisor_command_failure_kind(err) {
        Some(agent_doc_supervisor_io::ipc::SupervisorCommandFailureKind::Connect) => return true,
        Some(agent_doc_supervisor_io::ipc::SupervisorCommandFailureKind::ResponseTimeout) => {
            return false;
        }
        None => {}
    }

    let messages = err.chain().map(ToString::to_string).collect::<Vec<_>>();
    if messages.iter().any(|msg| {
        msg.contains("no live supervisor socket for")
            || msg.contains("supervisor does not support clear IPC and no live pane is available")
    }) {
        return true;
    }

    // Compatibility for older/untyped send_command errors: require both the
    // high-level contact context and definite pre-accept connection evidence.
    // A response timeout, EOF, write failure, or parse failure is ambiguous and
    // must never replay a mutating clear through cold-start recovery.
    let contact_context = messages
        .iter()
        .any(|msg| msg.contains("failed to contact supervisor for"));
    let definite_connect_failure = messages.iter().any(|msg| {
        msg.contains("failed to connect to supervisor socket")
            || msg.contains("Connection refused")
            || msg.contains("No such file or directory")
    });
    contact_context && definite_connect_failure
}

/// #supresilience Part C — poll the supervisor socket until it becomes live or the
/// timeout elapses, so an ensure-or-cold-start retry has a fair chance to succeed
/// immediately after the cold-start dispatch. Best-effort: any resolution failure
/// (no session id / no project root) returns without waiting.
fn wait_for_live_supervisor_socket(file: &Path, timeout: Duration) {
    let canonical = file
        .canonicalize()
        .unwrap_or_else(|_| agent_doc_git_io::dirs::resolve_absolute_file_path(file));
    let Some(session_id) = agent_doc_frontmatter_io::session::read_session_id(&canonical) else {
        return;
    };
    let Some(base_dir) = agent_doc_fs::find_project_root(&canonical) else {
        return;
    };
    let socket = agent_doc_supervisor_io::ipc::socket_path(&base_dir, &session_id);
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if matches!(
            agent_doc_supervisor_io::ipc::probe_socket(&socket),
            agent_doc_supervisor_io::ipc::SocketLiveness::Live
        ) {
            return;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// #supresilience Part C — run a supervisor-requiring `session *` command and, if it
/// fails closed because no live supervisor exists, escalate through the SAME
/// dead→cold-start path `admin recycle <FILE>` uses
/// (`recycle_should_escalate_dead_supervisor` gate + `session_actor_cmd::restart`
/// continue-mode), wait briefly for the supervisor to come up, then retry ONCE.
///
/// Only `session clear` is wrapped: it is the supervisor-requiring command that
/// genuinely fails closed (it must inject `/clear` through the supervisor or a live
/// pane, and errors when neither is available). `session status` / `session doctor`
/// are NOT wrapped — they REPORT a dead supervisor as state/issues and return `Ok`, so
/// there is no fail-closed refusal to escalate (a read/report must not cold-start a
/// whole control plane as a side effect). Turn-scoped commands (`stop-agent`,
/// `cancel-turn`) are NOT wrapped either: they may legitimately no-op / fail closed
/// when there is no live agent turn, and this must never fabricate a turn.
fn run_session_command_ensuring_supervisor<F>(file: &Path, run: F) -> anyhow::Result<()>
where
    F: Fn() -> anyhow::Result<()>,
{
    match run() {
        Ok(()) => Ok(()),
        Err(err) => {
            // Only escalate the specific "no live supervisor" refusal, only for a real
            // session document (one that can be cold-started), and only through the
            // shared `admin recycle` escalation gate.
            if !session_error_is_missing_supervisor(&err)
                || agent_doc_frontmatter_io::session::read_session_id(file).is_none()
                || !recycle_should_escalate_dead_supervisor(false, Some(file))
            {
                return Err(err);
            }
            eprintln!(
                "[session] supervisor for {} is dead or unreachable — escalating to a cold-start via `session restart-supervisor {}` before retrying once",
                file.display(),
                file.display()
            );
            session_actor_cmd::restart(file, session_actor_cmd::RestartMode::Continue, false)
                .with_context(|| {
                    format!(
                        "failed to cold-start a supervisor for {} while ensuring one exists",
                        file.display()
                    )
                })?;
            wait_for_live_supervisor_socket(file, SESSION_ENSURE_SUPERVISOR_WAIT);
            run()
        }
    }
}

/// `#recycle-supervisor-fanout` — an explicit `admin recycle --all-projects` schedules a
/// recycle of every valid-state open supervisor in addition to the controllers, so
/// an operator recycle fans out across the whole fleet (supervisors host the
/// agent turns, not just the project controllers). Pure JSON shape so the reported contract
/// is unit-tested independently of the `/proc` enumeration.
fn all_projects_recycle_json(
    controllers_recycled: usize,
    controllers_skipped: usize,
    supervisors_marked: usize,
    supervisors_skipped: usize,
    force: bool,
) -> serde_json::Value {
    serde_json::json!({
        "scope": "all_projects",
        "recycled": controllers_recycled,
        "skipped": controllers_skipped,
        "supervisors_marked": supervisors_marked,
        "supervisors_skipped": supervisors_skipped,
        "forced": force,
    })
}

fn is_bare_document_invocation(args: &[OsString]) -> bool {
    let Some(first) = args.get(1).and_then(|arg| arg.to_str()) else {
        return false;
    };
    if first.starts_with('-') {
        return false;
    }

    !is_known_subcommand(first) && looks_like_document_path(first)
}

fn reject_plain_shell_bare_file_invocation(args: &[OsString]) -> anyhow::Result<()> {
    if !is_bare_document_invocation(args) {
        return Ok(());
    }

    if agent_doc_model_tier::detect_harness() == "default" {
        anyhow::bail!(
            "bare `agent-doc <FILE>` must be run from a supported harness (Codex, Claude Code, or OpenCode). From a normal shell, use an explicit subcommand such as `agent-doc run <FILE>`, `agent-doc route <FILE>`, or `agent-doc start <FILE>`."
        );
    }

    Ok(())
}

fn rewrite_bare_file_invocation(mut args: Vec<OsString>) -> Vec<OsString> {
    if is_bare_document_invocation(&args) {
        args.insert(1, OsString::from("run"));
    }
    args
}

fn deprecated_pending_alias_used(args: &[OsString]) -> bool {
    matches!(args.get(1).and_then(|arg| arg.to_str()), Some("pending"))
}

#[derive(Args, Clone)]
struct WriteArgs {
    /// Path to the session document
    file: PathBuf,
    /// Template mode: parse <!-- patch:name --> blocks and apply to components
    #[arg(long)]
    template: bool,
    /// Stream mode: template patches with CRDT merge (conflict-free)
    #[arg(long)]
    stream: bool,
    /// IPC mode: deliver a typed intent to the registered PID-scoped editor endpoint
    #[arg(long)]
    ipc: bool,
    /// Force direct disk write, skip IPC even when plugin is installed
    #[arg(long)]
    force_disk: bool,
    /// Write origin identifier for tracing (e.g., "skill", "watch", "stream")
    #[arg(long)]
    origin: Option<String>,
    /// Declare that this response intentionally creates no actionable follow-up work.
    /// This is the first-class equivalent of the transient no-pending-capture marker.
    #[arg(long = "no-followups", alias = "no-pending-capture")]
    no_pending_capture: bool,
    /// Add a new backlog item at the beginning of the list (repeatable).
    /// Multiple flags in one invocation land in flag order, top-down: the first
    /// `--backlog-add` is topmost (what you read is what you get). For a specific
    /// interleave with existing items, use `--backlog-add-after`/`--backlog-add-before`.
    /// Prefix with canonical `id=<custom> ` to preserve a custom id instead of generating one.
    /// Leading `[#custom] ` is also accepted as compatibility input.
    #[arg(long = "backlog-add", alias = "pending-add")]
    pending_add: Vec<String>,
    /// Add a new backlog item to another document's backlog (repeatable pairs: FILE TEXT).
    /// Prefix TEXT with canonical `id=<custom> ` to preserve a custom id.
    #[arg(
        long = "backlog-add-to",
        alias = "pending-add-to",
        num_args = 2,
        value_names = ["FILE", "TEXT"]
    )]
    pending_add_to: Vec<String>,
    /// Add a new gated backlog item at the beginning of the list (repeatable).
    /// Like `--backlog-add`, multiple flags land in flag order, top-down (first flag topmost).
    /// Prefix with canonical `id=<custom> ` to preserve a custom id instead of generating one.
    /// Leading `[#custom] ` is also accepted as compatibility input.
    #[arg(long = "backlog-add-gated", alias = "pending-add-gated")]
    pending_add_gated: Vec<String>,
    /// Add a new backlog item immediately AFTER an existing item (repeatable pairs: ID TEXT).
    /// Chains build a deterministic order: `--backlog-add-after A "B" --backlog-add-after B "C"` -> A->B->C.
    #[arg(
        long = "backlog-add-after",
        alias = "pending-add-after",
        num_args = 2,
        value_names = ["ID", "TEXT"]
    )]
    pending_add_after: Vec<String>,
    /// Add a new backlog item immediately BEFORE an existing item (repeatable pairs: ID TEXT).
    #[arg(
        long = "backlog-add-before",
        alias = "pending-add-before",
        num_args = 2,
        value_names = ["ID", "TEXT"]
    )]
    pending_add_before: Vec<String>,
    /// Add a new backlog item at the END of the active list (repeatable). Alias `--backlog-append`.
    #[arg(
        long = "backlog-add-back",
        alias = "pending-add-back",
        alias = "backlog-append",
        alias = "pending-append"
    )]
    pending_add_back: Vec<String>,
    /// Where items created this cycle land in `agent:queue` when the backlog carries a `queue`
    /// attribute: `prepend` (default — the queue head, since a follow-up filed by the turn that
    /// just ran is the most task-relevant work) or `append` (the tail, for work that should not
    /// preempt the current drain).
    #[arg(long = "backlog-queue-placement", value_name = "prepend|append")]
    backlog_queue_placement: Option<String>,
    /// Add a new icebox item at the beginning of the list (repeatable).
    #[arg(long = "icebox-add")]
    icebox_add: Vec<String>,
    /// Add a new icebox item immediately AFTER an existing item (repeatable pairs: ID TEXT).
    #[arg(long = "icebox-add-after", num_args = 2, value_names = ["ID", "TEXT"])]
    icebox_add_after: Vec<String>,
    /// Add a new icebox item immediately BEFORE an existing item (repeatable pairs: ID TEXT).
    #[arg(long = "icebox-add-before", num_args = 2, value_names = ["ID", "TEXT"])]
    icebox_add_before: Vec<String>,
    /// Add a new icebox item at the END of the list (repeatable). Alias `--icebox-append`.
    #[arg(long = "icebox-add-back", alias = "icebox-append")]
    icebox_add_back: Vec<String>,
    /// Edit an icebox item: `id=new text` (repeatable).
    #[arg(long = "icebox-edit")]
    icebox_edit: Vec<String>,
    /// Clear all icebox items.
    #[arg(long = "icebox-clear")]
    icebox_clear: bool,
    /// Reorder icebox items by comma-separated hash ids.
    #[arg(long = "icebox-reorder")]
    icebox_reorder: Option<String>,
    /// Mark a backlog or icebox item `[x]` by hash id (repeatable).
    #[arg(long = "done")]
    pending_done: Vec<String>,
    /// Edit a backlog item: `id=new text` (repeatable).
    #[arg(long = "backlog-edit", alias = "pending-edit")]
    pending_edit: Vec<String>,
    /// Clear all backlog items.
    #[arg(long = "backlog-clear", alias = "pending-clear")]
    pending_clear: bool,
    /// Reorder backlog items by comma-separated hash ids.
    #[arg(long = "backlog-reorder", alias = "pending-reorder")]
    pending_reorder: Option<String>,
    /// Transition a backlog item to `[/]` (gated) by hash id (repeatable).
    /// Idempotent on already-gated items; errors on `[x]` items.
    #[arg(long = "backlog-gate", alias = "pending-gate")]
    pending_gate: Vec<String>,
    /// Transition a backlog item from `[/]` back to `[ ]` by hash id (repeatable).
    /// Errors on `[ ]` or `[x]` items — the source must be gated.
    #[arg(long = "backlog-ungate", alias = "pending-ungate")]
    pending_ungate: Vec<String>,
    /// Resolve all items matching a typed gate (e.g., [/release] → [x]).
    #[arg(long = "backlog-resolve-gate", alias = "pending-resolve-gate")]
    pending_resolve_gate: Vec<String>,
    /// Set a typed gate on a gated item: `id=gate_type` (e.g., `gqep=release`).
    #[arg(long = "backlog-set-gate-type", alias = "pending-set-gate-type")]
    pending_set_gate_type: Vec<String>,
    /// Set a typed proof/disproof verify predicate on a gated item so the gate
    /// auto-resolves from ops.log markers (`#optverify`):
    /// `id=verify=ops_log:<marker>;disproof=ops_log:<text>` (repeatable).
    /// The gate-set timestamp is stamped automatically.
    #[arg(long = "backlog-set-verify", alias = "pending-set-verify")]
    pending_set_verify: Vec<String>,
    /// Add-or-update a backlog item keyed on a caller-supplied stable key
    /// (`#backlogupsert`): `key=text` (repeatable). An open backlog item whose
    /// text contains `key` is edited in place (its id is kept); otherwise a new
    /// item is added. `text` is prefixed with `key` when it does not contain it,
    /// so the next sync can find it again.
    #[arg(long = "backlog-upsert")]
    pending_upsert: Vec<String>,
    /// Add a new gated item directly to the review list (repeatable).
    #[arg(long = "review-add")]
    review_add: Vec<String>,
    /// Edit a review item: `id=new text` (repeatable).
    #[arg(long = "review-edit")]
    review_edit: Vec<String>,
    /// Remove a review item by id, deleting every entry that shares the id
    /// (clears stale or duplicate review entries; repeatable).
    #[arg(long = "review-remove")]
    review_remove: Vec<String>,
    /// Resolve a review item by id: remove from `agent:review` and archive to
    /// `agent:done` (the completion path; repeatable).
    #[arg(long = "review-resolve")]
    review_resolve: Vec<String>,
    /// Append an operator action to `agent:todo` as `- [ ] [#id] <action>`
    /// (`#operatortodo`, repeatable). Creates the `agent:todo` component when the
    /// document has none; existing items are preserved and an identical action
    /// is a no-op. Prefix with `id=<custom> ` to choose the item's id.
    /// Nested sub-items (`#nestedtodoadd`): use one multi-line value whose later
    /// lines are indented bullets, e.g. `$'id=q1 Decide X\n  - Notes\n    - [ ] Check X'`.
    #[arg(long = "todo-add")]
    todo_add: Vec<String>,
    /// Check an `agent:todo` item off (`[x]`) in place once the operator action
    /// is finished (`#tododone`, repeatable). Selects by the item's own id, a
    /// `#id` it cites, or its exact text. Idempotent; folds duplicate copies.
    #[arg(long = "todo-done")]
    todo_done: Vec<String>,
    /// Edit an `agent:todo` item's text: `id=new text` (repeatable). Keeps the
    /// item's id, checkbox state, and position. Multi-line text replaces the
    /// subtree with indented notes and checklist rows. Single-line text keeps it.
    #[arg(long = "todo-edit")]
    todo_edit: Vec<String>,
    /// Uncheck an `agent:todo` item (`[ ]`) in place (repeatable).
    #[arg(long = "todo-reopen")]
    todo_reopen: Vec<String>,
    /// Delete an `agent:todo` item that no longer applies (repeatable). A
    /// finished item uses `--todo-done` instead.
    #[arg(long = "todo-remove")]
    todo_remove: Vec<String>,
    /// Allow `replace:pending` blocks in stdin (escape hatch, hidden).
    #[arg(long = "allow-replace-pending", hide = true)]
    allow_replace_pending: bool,
    /// Only mutate tracked-work components — skip stdin reading and exchange synthesis.
    /// Requires at least one backlog/icebox/review mutation flag; incompatible with
    /// --template/--stream/--ipc. Unavailable on `respond`/`finalize`, whose strict
    /// contract requires an assistant response; use `agent-doc write --commit` instead.
    #[arg(long = "backlog-only", alias = "pending-only")]
    pending_only: bool,
    /// Update status content; a sync-enabled component applies its managed sync policy.
    /// Use one value with embedded newlines for multi-line content.
    #[arg(long = "status")]
    status: Option<String>,
    /// Override the tagpath agent-doc lint dialect mode for this run.
    /// Values: `off | warn | strict`. Precedence: CLI > frontmatter
    /// `agent_doc_lint_dialect` > workspace `.agent-doc/config.toml`
    /// `[lint] dialect` > default (`warn`).
    #[arg(long = "lint", value_name = "MODE")]
    lint: Option<String>,
    /// Cross-repo sibling commit driven by this cycle (repeatable).
    /// After the session-document commit lands, stage and commit the named
    /// sibling working tree with a `Session-Doc:` git trailer auto-injected
    /// (URL points at the just-committed session-document blob). Stage the
    /// sibling's files before invoking `finalize` / `write --commit`. Pair
    /// each `--commit-sibling` with one `--commit-sibling-message` in the
    /// same order.
    #[arg(long = "commit-sibling", value_name = "REPO")]
    commit_sibling: Vec<PathBuf>,
    /// Commit message for each `--commit-sibling` (repeatable, positional pairing).
    #[arg(long = "commit-sibling-message", value_name = "MSG")]
    commit_sibling_message: Vec<String>,
}

#[derive(Subcommand)]
enum McpAction {
    /// Run a stdio Model Context Protocol server for agent-doc tools
    Serve {
        /// Set the working directory before serving MCP requests
        #[arg(long)]
        project_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ArtifactAction {
    /// Add artifact paths to agent:run. Creates a missing markdown file and does not commit it.
    Bind {
        /// Template control session
        session: PathBuf,
        /// Ordinary markdown files to bind
        #[arg(required = true)]
        artifacts: Vec<PathBuf>,
    },
    /// Remove artifact paths from agent:run. Leaves each markdown file in place.
    Unbind {
        /// Template control session
        session: PathBuf,
        /// Artifact paths to unbind
        #[arg(required = true)]
        artifacts: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ArchitectureAction {
    /// Preview the current target, inputs, and consumers for a session
    Resolve {
        /// Path to the session document
        session: PathBuf,
    },
    /// Identify contracts that consume the named contract
    Impact {
        /// Session or architecture document in the indexed project
        file: PathBuf,
        /// Stable architecture contract ID
        id: String,
    },
    /// Apply a section body after checking the resolved contract revisions
    Apply {
        /// Path to the session document
        session: PathBuf,
        /// Revision from the run or architecture resolve
        #[arg(long)]
        revision: String,
        /// Markdown file with the proposed contract section body
        #[arg(long)]
        body_file: PathBuf,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Diagnose terminal-host capabilities and resolution
    Env {
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Ensure a headless tmux session exists
    Tmux {
        #[command(subcommand)]
        action: TmuxAction,
    },
    /// Run a session: diff, send to agent, write response by document mode
    Run {
        /// Path to the session document
        file: PathBuf,
        /// Auto-create a branch for session commits
        #[arg(short = 'b')]
        branch: bool,
        /// Agent backend to use
        #[arg(long)]
        agent: Option<String>,
        /// Model override
        #[arg(long)]
        model: Option<String>,
        /// Preview what would be sent without submitting
        #[arg(long)]
        dry_run: bool,
        /// Skip git commit after submit
        #[arg(long)]
        no_git: bool,
        /// Allow run closeout recovery writes to bypass editor IPC when no listener is attached
        #[arg(long)]
        force_disk: bool,
    },
    /// Resolve and edit linked architecture contracts
    Architecture {
        #[command(subcommand)]
        action: ArchitectureAction,
    },
    /// Inspect and revise a versioned requirements topic
    Requirements {
        #[command(subcommand)]
        action: requirements_cmd::RequirementsAction,
    },
    /// List or restore exchange component versions from git history
    History {
        /// Path to the session document
        file: PathBuf,
        /// Restore exchange content from a specific commit (prepend to current)
        #[arg(long)]
        restore: Option<String>,
    },
    /// Read, plan, apply, validate, and inspect the project decision registry
    Decision {
        #[command(subcommand)]
        action: DecisionAction,
    },
    /// Annotated git log for a session document (shows pre-compact tags)
    Log {
        /// Path to the session document
        file: PathBuf,
    },
    /// Inspect operational logs
    Ops {
        #[command(subcommand)]
        action: OpsAction,
    },
    /// Inspect the resolved document-local dogfood routing policy
    Dogfood {
        #[command(subcommand)]
        action: DogfoodAction,
    },
    /// Verify editor op-capture producer and merge-consumer evidence in ops.log
    VerifyOpCapture {
        /// Path to the session document
        file: PathBuf,
        /// Require the canonical café 日本 😀 byte-offset evidence
        #[arg(long)]
        expect_cafe_demo: bool,
    },
    /// Verify that a captured local editor edit recovered across an
    /// independently advanced canonical response (`#activateinstalledjetbrai`)
    VerifyCapturedSpliceRecovery {
        /// Path to the session document
        file: PathBuf,
    },
    /// Verify a live authoritative-harness switch from its ops.log receipts
    /// (`#hswdisposabledoc`)
    VerifyHarnessSwitch {
        /// Path to the session document
        file: PathBuf,
        /// Require exactly this many spawns — one per switch. Without it the
        /// command only checks the receipt trail, which a respawn storm satisfies.
        #[arg(long)]
        expect_switches: Option<usize>,
    },
    /// Show document content at a specific point in git history
    Show {
        /// Path to the session document
        file: PathBuf,
        /// Show the file N commits back from HEAD (e.g. --back 1 → HEAD~1)
        #[arg(long)]
        back: Option<usize>,
        /// Show the Nth commit in git log order (0 = newest, 1 = next oldest, …)
        #[arg(long)]
        at: Option<usize>,
        /// Show the commit pointed to by this tag
        #[arg(long)]
        tag: Option<String>,
    },
    /// Scaffold a new session document (omit file to initialize project)
    Init {
        /// Path for the new session document (omit to initialize project)
        file: Option<PathBuf>,
        /// Session title
        title: Option<String>,
        /// Agent backend to use
        #[arg(long)]
        agent: Option<String>,
        /// Document mode: append (default) or template
        #[arg(long)]
        mode: Option<String>,
        /// Plain markdown plan or spec. Repeat to aim one control session at more than one file.
        /// Each file is ordinary markdown. agent:run names those paths and no other work.
        #[arg(long, value_name = "ARTIFACT.md")]
        artifact: Vec<PathBuf>,
    },
    /// Bind or unbind ordinary markdown artifacts on a template control session.
    Artifact {
        #[command(subcommand)]
        action: ArtifactAction,
    },
    /// Initialize an existing markdown file as a template session, then start it
    #[command(name = "init-session")]
    InitSession {
        /// Existing markdown file to initialize or claim
        file: PathBuf,
        /// Session title (defaults to the file name)
        #[arg(long)]
        title: Option<String>,
        /// Editor split position used when claiming an existing session
        #[arg(long)]
        position: Option<String>,
    },
    /// System-level setup: check prerequisites, install editor plugins
    Install {
        /// Editor to install plugin for (jetbrains or vscode; auto-detected if omitted)
        #[arg(long)]
        editor: Option<String>,
        /// Skip prerequisite checks
        #[arg(long)]
        skip_prereqs: bool,
        /// Skip plugin installation
        #[arg(long)]
        skip_plugins: bool,
    },
    /// Preview the diff that would be sent, or diff between two git refs
    Diff {
        /// Path to the session document
        file: PathBuf,
        /// Wait for stable content (truncation detection) before computing diff
        #[arg(long)]
        wait: bool,
        /// Starting git ref for historical diff (e.g. commit hash, tag, HEAD~2)
        #[arg(long)]
        from: Option<String>,
        /// Ending git ref for historical diff (default: HEAD)
        #[arg(long)]
        to: Option<String>,
    },
    /// Clear session ID and delete or rebuild snapshot state
    /// Structural operations on the agent:exchange component (node-safe: no
    /// cross-response merge bleed; re-baselines snapshot + CRDT)
    Exchange {
        #[command(subcommand)]
        action: ExchangeAction,
    },
    /// Read or update the document status without closing the active turn
    Status {
        #[command(subcommand)]
        action: StatusAction,
    },
    /// Answer or repair an inline `agent:place` without closing the active turn
    Place {
        #[command(subcommand)]
        action: PlaceAction,
    },
    Reset {
        /// Path to the session document
        file: PathBuf,
        /// Rebuild snapshot and CRDT state from the current visible markdown
        #[arg(long)]
        from_current: bool,
        /// With --from-current, preserve resume/session metadata and capture history
        #[arg(long)]
        preserve_session: bool,
        /// Bypass editor convergence and write reset-owned document mutations
        /// directly to disk. Intended for explicit recovery/headless invocations.
        #[arg(long)]
        force_disk: bool,
        /// With --from-current, rebuild the baseline even though the visible file
        /// carries unanswered operator steering (folds that prompt into history).
        #[arg(long)]
        absorb_steering: bool,
    },
    /// Squash session git history into one commit
    Clean {
        /// Path to the session document
        file: PathBuf,
        /// Create an archive tag before squashing (preserves full history)
        #[arg(long)]
        archive: bool,
    },
    /// Audit instruction files against the codebase
    AuditDocs {
        /// Project root directory (auto-detected if omitted)
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Garbage-collect orphaned files and retained database history in .agent-doc/
    Gc {
        /// Project root directory (auto-detected if omitted)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Show what would be deleted without deleting
        #[arg(long)]
        dry_run: bool,
        /// Only prune superseded database history and reclaim free pages; leave files and actors alone
        #[arg(long)]
        database_only: bool,
        /// Only remove retired .agent-doc/ stores. With --dry-run, list each store with file count and bytes
        #[arg(long, conflicts_with = "database_only")]
        retired_stores: bool,
    },
    /// List or restore a document's pre-mutation recovery checkpoints
    /// (pre-auto-run / pre-compact tags)
    Checkpoint {
        /// Path to the session document
        file: PathBuf,
        /// Restore only this document from the named checkpoint tag (other files
        /// untouched); review and commit afterward
        #[arg(long, value_name = "TAG")]
        restore: Option<String>,
        /// Show `git diff <TAG> -- <FILE>` for the named checkpoint tag
        #[arg(long, value_name = "TAG", conflicts_with = "restore")]
        diff: Option<String>,
    },
    /// Start Claude in a tmux pane and register the session
    Start {
        /// Path to the session document (defaults to agent-doc.md)
        #[arg(default_value = "agent-doc.md")]
        file: PathBuf,
        /// Force binding the session to the current tmux pane, even if a live
        /// owner already exists in another pane
        #[arg(long)]
        force: bool,
        /// Explicit harness authority for recovery when document/actor metadata
        /// is missing or damaged.
        #[arg(long, value_parser = ["claude", "codex", "opencode", "grok", "grok-build"])]
        harness: Option<String>,
        /// Resume the harness conversation instead of starting a fresh one.
        /// This is the DEFAULT: with no `--resume`/`--fresh` flag at all, a start
        /// still resumes the id recorded in the document's `resume:` frontmatter
        /// when one is on record (never the harness's continue-latest mode —
        /// only ever this document's own id). Pass `--resume <ID>` to resume a
        /// specific conversation explicitly, or bare `--resume` to make the
        /// default lookup explicit.
        #[arg(long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
        resume: Option<String>,
        /// Start a brand-new conversation even if this document has a recorded
        /// `resume:` id. Overrides the default resume-if-recorded behavior.
        #[arg(long, conflicts_with = "resume")]
        fresh: bool,
        /// Internal route-owned pane mode: exit and reap after the first
        /// binary-owned document cycle commits when the document has no
        /// continued-interaction signals.
        #[arg(long = "route-owned", hide = true)]
        route_owned: bool,
        /// Internal route-owned pane reap policy.
        #[arg(
            long = "route-owned-reap-policy",
            hide = true,
            default_value_t = agent_doc_supervisor::route_owned::RouteOwnedReapPolicy::Auto
        )]
        route_owned_reap_policy: agent_doc_supervisor::route_owned::RouteOwnedReapPolicy,
        /// Internal route-owned startup purpose. Layout provisioning may start
        /// an idle owner while queue control continues to fence dispatch.
        #[arg(
            long = "route-owned-start-purpose",
            hide = true,
            default_value_t = agent_doc_supervisor::route_owned::RouteOwnedStartPurpose::Dispatch,
        )]
        route_owned_start_purpose: agent_doc_supervisor::route_owned::RouteOwnedStartPurpose,
        /// Editor surface client id (`<family>@<installation>-pid:<pid>`). With
        /// `editor_navigation = "per_installation"`, an installation-scoped
        /// client's start pane (outside tmux) lives in that installation's own
        /// navigation lane session.
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Route agent-doc command to the correct tmux pane
    Route {
        /// Path to the session document
        file: PathBuf,
        /// Resolve the owning pane and send the bare reopen without route-owned
        /// busy-session recovery, startup-miss gating, or turn-admission projection waiting.
        #[arg(long)]
        dispatch_only: bool,
        /// Send the plain `agent-doc <FILE>` reopen even for harnesses whose
        /// normal startup trigger is slash-command based.
        #[arg(long)]
        plain_trigger: bool,
        /// Tmux pane ID for lazy claiming (auto-claims if existing claim is stale)
        #[arg(long)]
        pane: Option<String>,
        /// Editor layout columns (comma-separated files per column, repeatable)
        #[arg(long = "col")]
        cols: Vec<String>,
        /// Focused file in the editor (for tmux pane focus)
        #[arg(long)]
        focus: Option<String>,
        /// Wait for typing to settle before routing (milliseconds, 0 = no debounce)
        #[arg(long, default_value_t = 500)]
        debounce: u64,
        /// Total readiness budget in seconds, capped at 600. When the route
        /// goes through the controller editor route (`cp:editor_route`, as the
        /// editor plugins do), the budget covers layout convergence first —
        /// the published layout is re-observed until it converges and contains
        /// the routed document — and the harness gets only the remainder to
        /// become dispatch-ready. For a direct route it is the wait for the
        /// authoritative actor to become dispatch-ready: when the actor is
        /// still `starting`, route normally fails closed after a
        /// harness-specific timeout (e.g. 10s for claude), and user-initiated
        /// dispatches can pass a longer wait (e.g. 60) so the user does not
        /// have to rerun while the supervisor is still booting.
        #[arg(long)]
        wait_for_ready: Option<u64>,
        /// Bypass editor convergence and write route-owned document mutations
        /// directly to disk. Intended for headless/no-listener invocations.
        #[arg(long)]
        force_disk: bool,
        /// Editor surface client id (`<family>@<installation>-pid:<pid>`). With
        /// `editor_navigation = "per_installation"`, a pane this route starts
        /// for an installation-scoped client lives in that installation's own
        /// navigation lane session; an existing pane is used where it lives.
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Detect permission prompts from a Claude Code or OpenCode session
    Prompt {
        /// Path to the session document (omit with --all)
        file: Option<PathBuf>,
        /// Answer a prompt by selecting option N (1-based)
        #[arg(long)]
        answer: Option<usize>,
        /// Poll all active sessions instead of a single file
        #[arg(long)]
        all: bool,
    },
    /// Commit a session document (git add + commit with timestamp)
    Commit {
        /// Path to the session document
        file: PathBuf,
    },
    /// Remove consecutive duplicate response blocks
    Dedupe {
        /// Path to the session document
        file: PathBuf,
    },
    /// Reclaim an orphaned cycle after an explicit run cancel: abandon an empty
    /// `preflight_started` cycle (no response capture) so the next dispatch can
    /// start fresh immediately instead of waiting for the staleness window.
    Cancel {
        /// Path to the session document
        file: PathBuf,
    },
    /// Claim a document for a tmux pane
    Claim {
        /// Path to the session document
        file: PathBuf,
        /// Positional hint to select pane by position (left, right, top, bottom)
        #[arg(long)]
        position: Option<String>,
        /// Explicit tmux pane ID (e.g. %42) — overrides position detection
        #[arg(long)]
        pane: Option<String>,
        /// Scope pane resolution to this tmux window (e.g. @1)
        #[arg(long)]
        window: Option<String>,
        /// Force overwrite tmux_session even if already set to a different session
        #[arg(long)]
        force: bool,
        /// Spawn a fresh Claude Code session in a new tmux window scoped to the
        /// document's nearest git repo root (loads CLAUDE.md, memory, skills for
        /// that repo rather than the superproject)
        #[arg(long)]
        isolate: bool,
        /// Provision a fresh pane in the project's authoritative tmux session
        /// instead of binding to or replacing the currently resolved pane
        #[arg(
            long,
            conflicts_with_all = ["position", "pane", "window", "force", "isolate"]
        )]
        new_pane: bool,
        /// Editor surface client id (`<family>@<installation>-pid:<pid>`). With
        /// `editor_navigation = "per_installation"`, a pane this claim
        /// provisions for an installation-scoped client lives in that
        /// installation's own navigation lane session, and a pane already in
        /// that lane passes the cross-session check.
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Claim (or release) the drain-owner lease for a self-driving harness loop
    /// (#kp5z / #qflood). The Claude Code `/loop` auto-loop refreshes this lease
    /// just before re-invoking `/loop` so the supervisor idle-queue watch defers
    /// instead of double-injecting `agent-doc <FILE>` into the live input queue.
    #[command(name = "drain-claim")]
    DrainClaim {
        /// Path to the session document
        file: PathBuf,
        /// Owner tag for the lease (default: claude_loop)
        #[arg(long, default_value = agent_doc_queue_io::drain_owner::DRAIN_OWNER_CLAUDE_LOOP)]
        owner: String,
        /// Release the lease instead of claiming/refreshing it
        #[arg(long)]
        release: bool,
    },
    /// Focus the tmux pane for a session document
    Focus {
        /// Path to the session document
        file: PathBuf,
        /// Explicit tmux pane ID — overrides session lookup
        #[arg(long)]
        pane: Option<String>,
        /// Run the legacy synchronous focus path, including best-effort stash
        /// promotion before selecting the pane.
        #[arg(long, alias = "synchronous")]
        blocking: bool,
    },
    /// Arrange tmux panes to mirror editor split layout
    Layout {
        /// Session documents to arrange
        files: Vec<PathBuf>,
        /// Split direction: h (horizontal/side-by-side) or v (vertical/stacked)
        #[arg(long, short, default_value = "h")]
        split: String,
        /// Explicit tmux pane ID — scopes pane selection to this pane's session
        #[arg(long)]
        pane: Option<String>,
        /// Only operate on panes within this tmux window (e.g. @1)
        #[arg(long)]
        window: Option<String>,
    },
    /// Reconcile a document, or sync tmux panes when --col is supplied
    Sync {
        /// Document whose declarative sync operations should run
        file: Option<PathBuf>,
        /// Columns of comma-separated file paths (left-to-right). Repeat for each column.
        /// At least one explicit column is required: a bare CLI cannot observe
        /// the current editor projection safely.
        #[arg(long = "col")]
        columns: Vec<String>,
        /// Only operate on panes within this tmux window (e.g. @1)
        #[arg(long)]
        window: Option<String>,
        /// Focus this file's pane after arranging (defaults to first file)
        #[arg(long)]
        focus: Option<String>,
        /// Signal that this sync was triggered by a file rename. Creates a debounce marker
        /// that suppresses auto-start for the focused file across subsequent syncs (5s TTL).
        #[arg(long)]
        rename: bool,
        /// Arrange/reconcile existing panes without auto-starting replacement sessions.
        #[arg(long)]
        no_autostart: bool,
        /// Treat provided --col values as the exact editor-visible projection.
        /// This disables focus-only expansion from remembered column memory.
        #[arg(long)]
        exact_visible: bool,
    },
    /// Replace content in a named component
    ///
    /// Replaces the whole component body. To edit one row or `%%` note inside
    /// a queue tree, use `agent-doc queue edit` instead.
    Patch {
        /// Path to the document
        file: PathBuf,
        /// Component name (e.g. "status", "log"). Every public spelling of a
        /// component selects it: `run`, `queue`, and `loop` select an
        /// `agent:run` / `agent:queue` / `agent:loop` block, and `open-items`
        /// selects `agent:active`.
        component: String,
        /// Select the component occurrence whose opening tag has this id attribute
        #[arg(long)]
        id: Option<String>,
        /// Patch mode override. Defaults to replace.
        #[arg(long, value_enum, default_value = "replace")]
        mode: PatchMode,
        /// Replacement content (reads from stdin if omitted)
        content: Option<String>,
    },
    /// Watch session files for changes and auto-submit
    Watch {
        /// Stop the running watch daemon
        #[arg(long)]
        stop: bool,
        /// Show watch daemon status
        #[arg(long)]
        status: bool,
        /// Debounce delay in milliseconds
        #[arg(long, default_value = "500")]
        debounce: u64,
        /// Maximum agent-triggered cycles per file
        #[arg(long, default_value = "3")]
        max_cycles: u32,
    },
    /// Show operator steering added to the document mid-turn (`#midturn-steering`):
    /// new/edited `agent:queue` items and new exchange prompts since this
    /// cycle's preflight, verbatim, each with a typed `dispatch`
    /// (`address_now` | `drain_after_current` | `subagent`). Claude Code and
    /// Codex receive the same steering automatically through the PostToolUse
    /// hook; this command is the poll surface for other harnesses and monitors.
    #[command(args_conflicts_with_subcommands = true)]
    Steering {
        #[command(subcommand)]
        action: Option<SteeringAction>,
        /// Path to the session document
        file: Option<PathBuf>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Do not advance the watermark (report without consuming)
        #[arg(long, conflicts_with = "follow")]
        peek: bool,
        /// Watch the document and print one JSON line per settled steering batch
        #[arg(long)]
        follow: bool,
        /// Print the learned completion gate's weights and each feature's
        /// contribution to the latest decision (`#steergateperceptron`);
        /// FILE narrows "latest" to that document
        #[arg(long, conflicts_with_all = ["peek", "follow"])]
        explain: bool,
        /// Resolve a one-shot compact steering reference emitted by a hook or
        /// running-turn send. The token is document-, cycle-, and TTL-bound.
        #[arg(long, conflicts_with_all = ["json", "peek", "follow", "explain"])]
        token: Option<String>,
    },
    /// Print the session document the current tmux pane claims:
    /// the FILE that the no-argument `/agent-doc` /
    /// `agent-doc` entrypoint runs on. Fails closed (exit 1) outside tmux,
    /// for an unclaimed pane, or when the pane claims several documents.
    Document {
        /// Pane to resolve instead of `$TMUX_PANE` (for example `%7`)
        #[arg(long)]
        pane: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Run a heavy build or test command holding one of the machine's shared
    /// build slots, and exit with its status (`#buildconcurrencygate`).
    /// Slots default to one per 8 cores, fewer while the load average exceeds
    /// the core count, and waiters queue FIFO. On Linux, the child leaves
    /// CPUs available for interactive work
    BuildSlot {
        /// Slot count (default: `AGENT_DOC_BUILD_SLOTS`, else cores / 8, min 1)
        #[arg(long)]
        slots: Option<std::num::NonZeroUsize>,
        /// Slot directory (default: `AGENT_DOC_BUILD_SLOT_DIR`, else a per-user runtime dir)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Niceness increment for the command (0 keeps its priority)
        #[arg(long, default_value_t = 10)]
        nice: i32,
        /// The command and its arguments, after `--`
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Display markdown outline with section structure and token counts
    Outline {
        /// Path to the markdown document
        file: PathBuf,
        /// Output as JSON array
        #[arg(long)]
        json: bool,
    },
    /// List the operator first principles in scope for a document (global
    /// principles file, ancestor `.agent-doc/project.md`, the document; nearest
    /// scope wins), the `fact [#id]:` premises in scope, and the warnings their
    /// authoring produces (`#firstprincipleslist`, `#firstprinciplesfactlist`)
    Principles {
        /// Path to the session document
        file: PathBuf,
        /// Output as JSON `{file, principles, facts, warnings}`
        #[arg(long)]
        json: bool,
    },
    /// Plan the completion work-graph (auto-dag) for a document's backlog +
    /// review items: classify each (implementable / live-verify / IPC-capture /
    /// blocked / done) and emit a Mermaid diagram + nested list
    /// (`#auto-dag-first-class`, the agent-doc analogue of `/goal`)
    AutoDag {
        /// Path to the markdown document
        file: PathBuf,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Fleet work board: the queue + backlog of every session document across a
    /// superproject and its submodules, grouped by project and ordered by
    /// severity. `admin dashboard` shows which controllers are alive; this shows
    /// where the work is and what is not moving
    Board {
        /// Project or superproject directory (defaults to the nearest project root from CWD)
        root: Option<PathBuf>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Also print the per-project auto-DAG lane rollup
        #[arg(long)]
        dag: bool,
        /// Include documents with nothing queued and nothing open
        #[arg(long)]
        all: bool,
        /// Only inspect the given root, never its submodules
        #[arg(long)]
        no_submodules: bool,
    },
    /// Agent Doc dashboard: the fleet work board (`board`) composed with
    /// controller/supervisor liveness (`admin dashboard`) as one markdown view.
    /// `--write` keeps a live projection at `.agent-doc/dashboard.md` that the
    /// project controller re-renders on state change; never a session document
    Dashboard {
        /// Project or superproject directory (defaults to the nearest project root from CWD)
        root: Option<PathBuf>,
        /// Output the dashboard model as JSON instead of markdown
        #[arg(long, conflicts_with = "write")]
        json: bool,
        /// Write the markdown projection atomically (default: .agent-doc/dashboard.md,
        /// which the project controller then keeps updated)
        #[arg(long, value_name = "PATH", num_args = 0..=1)]
        write: Option<Option<PathBuf>>,
        /// Keep re-rendering the --write projection from this process
        #[arg(long, requires = "write")]
        watch: bool,
        /// Refresh interval for --watch
        #[arg(long = "interval-ms", default_value_t = agent_dashboard::DEFAULT_WATCH_INTERVAL_MS)]
        interval_ms: u64,
        /// Include documents with nothing queued and nothing open
        #[arg(long)]
        all: bool,
        /// Only inspect the given root, never its submodules
        #[arg(long)]
        no_submodules: bool,
    },
    /// Validate the durable session registry against live tmux panes, remove stale entries
    Resync {
        /// Limit checks/fixes to a single session document
        file: Option<PathBuf>,
        /// Actually kill wrong-session panes and deregister stale entries (without this flag, dry-run only)
        #[arg(long)]
        fix: bool,
        /// Relocate WrongSession panes to this tmux session via join-pane instead of killing them.
        /// Requires --fix. Example: --session 10
        #[arg(long)]
        session: Option<String>,
    },
    /// Fix stale routing/session issues globally or for one session document (`resync --fix` alias)
    Fix {
        /// Limit fixes to a single session document
        file: Option<PathBuf>,
        /// Relocate WrongSession panes to this tmux session via join-pane instead of killing them.
        /// Example: --session 10
        #[arg(long)]
        session: Option<String>,
    },
    /// Manage the Claude Code skill definition
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },
    /// Manage editor plugins
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Append an assistant response to a session document (reads from stdin)
    Write {
        #[command(flatten)]
        args: WriteArgs,
        /// Commit the document to git after a successful write (skipped silently if not in a git repo)
        #[arg(long)]
        commit: bool,
    },
    /// Persist a cumulative complete response section without sealing the cycle
    ResponseCheckpoint {
        /// Path to the session document
        file: PathBuf,
    },
    /// Replace the active cycle's operator-visible, non-final salient response
    SalientCheckpoint {
        /// Path to the session document
        file: PathBuf,
    },
    /// Show a structured native-tool choice prompt in the live agent:exchange
    ChoiceCheckpoint {
        /// Path to the session document
        file: PathBuf,
    },
    /// Persist the complete response and resolve the cycle to a committed state
    #[command(name = "respond", visible_alias = "finalize")]
    Finalize {
        #[command(flatten)]
        args: WriteArgs,
    },
    /// Stream agent output to document in real-time (CRDT merge)
    Stream {
        /// Path to the session document
        file: PathBuf,
        /// Write-back interval in milliseconds
        #[arg(long, default_value = "200")]
        interval: u64,
        /// Agent backend to use
        #[arg(long)]
        agent: Option<String>,
        /// Model override
        #[arg(long)]
        model: Option<String>,
        /// Skip git commit after stream completes
        #[arg(long)]
        no_git: bool,
        /// Override the tagpath agent-doc lint dialect mode for this stream run.
        /// Values: `off | warn | strict`. Precedence: CLI > frontmatter
        /// `agent_doc_lint_dialect` > workspace `.agent-doc/config.toml`
        /// `[lint] dialect` > default (`warn`).
        #[arg(long = "lint", value_name = "MODE")]
        lint: Option<String>,
    },
    /// Show template structure of a document (components, modes, content)
    TemplateInfo {
        /// Path to the document
        file: PathBuf,
    },
    /// Repair an orphaned response or stale document cycle (`recover` alias kept)
    #[command(name = "repair", visible_alias = "recover")]
    Repair {
        /// Path to the session document
        file: PathBuf,
        /// Apply the unambiguously-safe closeout recovery for the classified
        /// drift state in one step (abandon empty preflight cycle / commit
        /// boundary-artifact drift), instead of orphaned-response repair.
        #[arg(long)]
        apply_recovery: bool,
        /// Resume the retained captured-finalize operation on demand
        /// (`#capturedresumeunowned`). The captured-finalize resume is
        /// edge-triggered and its only drivers are the supervisor idle watch
        /// and the Codex `Stop` hook, so a `response_captured` cycle with
        /// neither running waits for an edge that can never arrive. This runs
        /// that exact resume once — the same durable capture, never a new
        /// response, and never a disk-authority fallback.
        #[arg(long, conflicts_with = "apply_recovery")]
        resume_capture: bool,
        /// Replay an exact retained Base -> Target transition through
        /// editor-authoritative three-way merge. Requires `--intent-id` and
        /// `--target-hash`; refuses if either identity no longer matches.
        #[arg(
            long,
            requires = "intent_id",
            conflicts_with_all = ["apply_recovery", "resume_capture", "requote_unlandable_capture", "session_check_heal", "export_retained_write", "abandon_retained_write"]
        )]
        resume_retained_write: bool,
        /// Export the exact retained target bytes without changing session
        /// state. The destination must not already exist.
        #[arg(
            long,
            value_name = "PATH",
            requires = "intent_id",
            conflicts_with_all = ["apply_recovery", "resume_capture", "requote_unlandable_capture", "session_check_heal", "resume_retained_write", "abandon_retained_write"]
        )]
        export_retained_write: Option<PathBuf>,
        /// Retire an exact retained write without applying its target. This can
        /// permanently discard an undelivered response and additionally
        /// requires `--accept-retained-target-loss`.
        #[arg(
            long,
            requires_all = ["intent_id", "accept_retained_target_loss"],
            conflicts_with_all = ["apply_recovery", "resume_capture", "requote_unlandable_capture", "session_check_heal", "resume_retained_write", "export_retained_write"]
        )]
        abandon_retained_write: bool,
        /// Durable retained-write intent identity for the selected operation.
        #[arg(long, requires = "target_hash")]
        intent_id: Option<String>,
        /// Durable retained-write target hash for the selected operation.
        #[arg(long, requires = "intent_id")]
        target_hash: Option<String>,
        /// Explicit acknowledgement that abandonment discards the unapplied
        /// retained target bytes from recovery state.
        #[arg(long, requires = "abandon_retained_write")]
        accept_retained_target_loss: bool,
        /// Re-capture a retained response that can never land (GH 90) — its
        /// bytes are refused by the replay guard or the structural gate, so
        /// every resume fails identically — with ONLY its component-marker
        /// text escaped, then land it through the normal closeout. Refuses,
        /// changing nothing, when the capture is landable or the escape would
        /// not make it landable.
        #[arg(long, conflicts_with_all = ["apply_recovery", "resume_capture"])]
        requote_unlandable_capture: bool,
        /// Apply the self-heals a read-only `agent-doc session-check` reported
        /// (`#sessioncheckread`): committed response-evidence restoration,
        /// response-replay canonicalization, committed historical snapshot
        /// rebasing, the editor-native save, and the exact retained closeout /
        /// tracked-work-only commit continuations. These write files and may
        /// commit (and bump a parent submodule pointer); `session-check` itself
        /// never does.
        #[arg(
            long,
            conflicts_with_all = ["apply_recovery", "resume_capture", "requote_unlandable_capture"]
        )]
        session_check_heal: bool,
        /// Repair component structure damaged in the live editor buffer:
        /// restore a malformed component marker from the
        /// last committed revision when its neighbouring lines bound it to one
        /// committed span, collapse a doubled generated heading or
        /// `patch=replace` body, and drop a stray heading copy of a marker.
        /// The repair is applied through the editor/CRDT authority path, never
        /// a disk write behind the editor. Damage that is not local and
        /// unambiguous fails closed with the exact span.
        #[arg(
            long,
            conflicts_with_all = ["apply_recovery", "resume_capture", "requote_unlandable_capture", "session_check_heal", "resume_retained_write", "export_retained_write", "abandon_retained_write"]
        )]
        restore_structure: bool,
        /// With `--restore-structure`: print the planned repairs and write
        /// nothing.
        #[arg(long, requires = "restore_structure")]
        dry_run: bool,
    },
    /// Admit a live agent request by opening a lightweight response-cycle checkpoint
    Admit {
        /// Path to the session document
        file: PathBuf,
    },
    /// Run all pre-agent steps (repair, commit, claims, diff, document HEAD) and output JSON
    Preflight {
        /// Path to the session document
        file: PathBuf,
        /// Pure inspection probe: emit the same JSON but do NOT open a
        /// `preflight_started` cycle, so a diagnostic preflight never leaves an
        /// open cycle that later wedges `session-check`
        /// (`#preflight-probe-side-effect-free`).
        #[arg(long)]
        probe: bool,
        /// Internal detached effect: run comprehensive queue reconciliation
        /// after the admission process has returned its bounded read model.
        #[arg(long, hide = true, conflicts_with = "probe")]
        queue_maintenance_only: bool,
        /// Internal detached-effect commit policy for a no-changes admission.
        #[arg(
            long,
            hide = true,
            requires = "queue_maintenance_only",
            conflicts_with = "probe"
        )]
        commit_queue_maintenance: bool,
    },
    /// Diagnose workflow invariant status for a session document
    ///
    /// Exit status reports the overall outcome: 0 ok, 3 recoverable (a safe
    /// repair command exists), 4 operator (a person must act), 5 blocked
    /// (required evidence is missing). 1 means the doctor itself failed.
    #[command(visible_alias = "diagnose")]
    Doctor {
        /// Path to the session document
        file: PathBuf,
        /// Optional JSON captured from `agent-doc preflight <FILE> --probe`
        #[arg(long)]
        preflight_json: Option<PathBuf>,
        /// Optional JSON captured from an external session-check wrapper
        #[arg(long)]
        session_check_json: Option<PathBuf>,
        /// Number of recent ops.log lines to scan
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect the current authoritative document with the same integrity and
    /// dialect policy used by closeout gates, without changing the document
    Lint {
        /// Path to the session document
        file: PathBuf,
    },
    /// Plan and optionally apply catalog-safe workflow invariant repairs
    ///
    /// Exit status reports the outcome that remains after plan/apply, with the
    /// same statuses as `doctor`: 0 ok, 3 recoverable, 4 operator, 5 blocked.
    /// A plan that ran no repair (no `--apply`, or nothing whitelisted to run)
    /// reports the diagnosed outcome as it stands; an `--apply` that ran a
    /// repair diagnoses again. 1 means autofix itself failed.
    Autofix {
        /// Path to the session document
        file: PathBuf,
        /// Optional JSON captured from `agent-doc preflight <FILE> --probe`
        #[arg(long)]
        preflight_json: Option<PathBuf>,
        /// Optional JSON captured from an external session-check wrapper
        #[arg(long)]
        session_check_json: Option<PathBuf>,
        /// Number of recent ops.log lines to scan
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Execute the whitelisted safe repair commands after planning
        #[arg(long)]
        apply: bool,
        /// Do not write workflow_autofix proof markers to the proof ledger
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Check end-of-cycle write invariant — nonzero exit if the cycle is open or a likely direct response patchback bypassed agent-doc
    SessionCheck {
        /// Path to the session document
        file: PathBuf,
        /// Strict Codex final gate: exit nonzero when a clean document still owes an active `agent:queue auto` continuation
        #[arg(long)]
        codex_final_gate: bool,
    },
    /// Run agent-doc's stdio MCP server
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Run the supplemental Markdown language server used by the Zed extension
    /// (the Zed alias of `editor-lsp --editor zed`)
    ZedLsp,
    /// Run the agent-doc editor bridge: a supplemental Markdown language server
    /// over stdio for any LSP client (`editors/EDITOR-API.md`)
    EditorLsp {
        /// Editor kind this client is (zed, nvim, vim, emacs). Without it, the
        /// kind comes from the client's `clientInfo.name`.
        #[arg(long)]
        editor: Option<agent_doc_document_realtime::editor_contract::BridgeEditorKind>,
    },
    /// Open the terminal Document Explorer for a Markdown document
    Explore {
        /// Path to the document
        file: PathBuf,
    },
    /// Serve a localhost HTTP markdown editor for one document or a project session list
    Serve {
        /// Path to a session document or project directory. Defaults to the nearest project root from CWD.
        file: Option<PathBuf>,
        /// Bind host (default: 127.0.0.1)
        #[arg(long)]
        host: Option<String>,
        /// Bind port (default: 7333)
        #[arg(long)]
        port: Option<u16>,
        /// Edit bearer token. Defaults to a generated token when auth is required.
        #[arg(long, value_name = "TOKEN")]
        auth_token: Option<String>,
        /// Read-only bearer token for viewer access.
        #[arg(long, value_name = "TOKEN")]
        read_only_token: Option<String>,
        /// Enable authenticated prompt submission on a loopback listener.
        #[arg(long)]
        allow_run: bool,
        /// TLS certificate PEM path. Requires --tls-key.
        #[arg(long, value_name = "PEM")]
        tls_cert: Option<PathBuf>,
        /// TLS private key PEM path. Requires --tls-cert.
        #[arg(long, value_name = "PEM")]
        tls_key: Option<PathBuf>,
    },
    /// Describe an image file using a vision-capable AI model
    DescribeImage {
        /// Path to the image file
        image: PathBuf,
        /// Vision provider (openai, anthropic)
        #[arg(long)]
        provider: Option<String>,
        /// Model override
        #[arg(long)]
        model: Option<String>,
        /// API key (defaults to AGENT_DOC_VISION_API_KEY or provider-specific env var)
        #[arg(long)]
        api_key: Option<String>,
        /// Custom prompt for the vision model
        #[arg(long)]
        prompt: Option<String>,
    },
    /// Print document content to stdout (full file or a single named component).
    Read {
        /// Path to the session document
        file: PathBuf,
        /// Name of a specific component to extract (e.g. "exchange", "backlog").
        /// If omitted, the full file is printed.
        #[arg(long)]
        component: Option<String>,
    },
    /// List live and archived response sections for targeted retrieval
    ResponseToc {
        /// Path to the session document
        file: PathBuf,
        /// Exact backlog / prompt id to match (with or without leading #)
        #[arg(long = "id")]
        backlog_id: Option<String>,
        /// Free-text query over response headings and bodies
        #[arg(long)]
        query: Option<String>,
        /// Max archive entries to include
        #[arg(long, default_value_t = 6)]
        limit: usize,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Load an exact live or archived response section, optionally with neighbors
    ResponseFetch {
        /// Path to the session document
        file: PathBuf,
        /// Locator from `agent-doc response-toc`
        #[arg(long)]
        locator: String,
        /// Include this many earlier adjacent sections
        #[arg(long, default_value_t = 0)]
        before: usize,
        /// Include this many later adjacent sections
        #[arg(long, default_value_t = 0)]
        after: usize,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Build or refresh the sqlite archive index for compacted turns
    ArchiveIndex {
        /// Path to a session document in the target project
        file: PathBuf,
        /// Drop and rebuild the derived index from archive markdown
        #[arg(long)]
        rebuild: bool,
    },
    /// Search the sqlite archive index for compacted turns
    ArchiveSearch {
        /// Path to a session document in the target project
        file: PathBuf,
        /// Free-text query over indexed archive chunks
        #[arg(long)]
        query: Option<String>,
        /// Exact backlog / prompt id to match (with or without leading #)
        #[arg(long = "id")]
        backlog_id: Option<String>,
        /// Restrict to a specific archived session id
        #[arg(long)]
        session: Option<String>,
        /// Max results to print
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Rebuild the derived index before searching
        #[arg(long)]
        rebuild: bool,
    },
    /// Index/search agent-doc session memory through the shared tsift-memory crate
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Archive old exchanges / compact component content
    Compact {
        /// Path to the session document
        file: PathBuf,
        /// Number of recent exchanges/topics to keep.
        /// Append mode default: 2. Template mode: omit to archive all (full compact),
        /// or pass N to keep last N `### Re:` topic sections (partial compact).
        #[arg(long)]
        keep: Option<usize>,
        /// Component to compact (template/stream mode, default: exchange)
        #[arg(long)]
        component: Option<String>,
        /// Summary message to replace content with
        #[arg(long)]
        message: Option<String>,
        /// Git tag name for pre-compact checkpoint (default: auto-generated
        /// agent-doc/<doc-name>/pre-compact-N). Use "skip" to disable tagging.
        #[arg(long)]
        tag: Option<String>,
        /// Close out compaction via the agent-doc commit path and verify VCS refresh when available
        #[arg(long)]
        commit: bool,
        /// Allow compact to bypass editor IPC when no listener is attached
        #[arg(long)]
        force_disk: bool,
        /// Lint gate mode: off | warn | strict. Overrides the frontmatter
        /// `agent_doc_lint_dialect` and `.agent-doc/config.toml` `[lint] dialect`,
        /// matching `agent-doc write --lint` (GH #227).
        #[arg(long, value_name = "MODE")]
        lint: Option<String>,
    },
    /// Convert a document between append and template modes
    Convert {
        /// Path to the session document
        file: PathBuf,
        /// Target mode (deprecated positional — use --agent-doc-format / --agent-doc-write instead)
        #[arg(value_enum)]
        mode: Option<AgentDocMode>,
        /// Set document format (append | template)
        #[arg(long, value_enum)]
        agent_doc_format: Option<frontmatter::AgentDocFormat>,
        /// Set write strategy (merge | crdt)
        #[arg(long, value_enum)]
        agent_doc_write: Option<frontmatter::AgentDocWrite>,
    },
    /// Record the harness conversation id this document resumes.
    ///
    /// Normally set automatically at launch (`#resumecapture`). Use this to
    /// adopt a conversation agent-doc did not start, or to repair a lost id.
    ResumeId {
        /// Path to the session document
        file: PathBuf,
        /// Harness conversation id (e.g. a Claude Code session UUID)
        id: String,
        /// Harness that produced this conversation id. Required because the
        /// document's `agent:` value may name a different harness.
        #[arg(long, value_parser = ["claude", "codex", "opencode", "grok", "grok-build"])]
        harness: String,
    },
    /// Get or set the document mode (format + write strategy)
    Mode {
        /// Path to the session document
        file: PathBuf,
        /// Set mode: append or template (deprecated — use --format / --write)
        #[arg(long)]
        set: Option<String>,
    },
    /// Print and clear the claims log (.agent-doc/claims.log)
    Claims,
    /// Fan-out: decompose task into parallel worktree-isolated subagents
    Parallel {
        /// Path to the session document
        file: PathBuf,
        /// Explicit subtask descriptions (repeatable)
        #[arg(long = "task")]
        tasks_explicit: Vec<String>,
        /// Model override for subtask agents
        #[arg(long)]
        model: Option<String>,
        /// Skip git commits in worktrees
        #[arg(long)]
        no_git: bool,
        /// Run without worktrees (read-only tasks, shared CWD)
        #[arg(long)]
        no_worktree: bool,
        /// Per-task timeout in seconds
        #[arg(long, default_value = "600")]
        timeout: u64,
        /// Show plan without executing
        #[arg(long)]
        dry_run: bool,
    },
    /// Orchestrate sequential, parallel, or dependency-aware task batches against one document
    Orchestrate {
        /// Path to the session document
        file: PathBuf,
        /// Orchestration mode
        #[arg(long, value_enum, default_value_t = orchestrate::OrchestrateMode::Sequential)]
        mode: orchestrate::OrchestrateMode,
        /// Explicit task descriptions (repeatable)
        #[arg(long = "task")]
        tasks_explicit: Vec<String>,
        /// Read task descriptions from a markdown/text file
        #[arg(long = "from-file")]
        from_file: Option<PathBuf>,
        /// Extract the latest task list/code block from the document exchange
        #[arg(long = "from-exchange")]
        from_exchange: bool,
        /// Extract all active prompts and preset directives from agent:queue
        #[arg(long = "from-queue")]
        from_queue: bool,
        /// Resume a persisted auto-DAG schedule id from .agent-doc/schedules
        #[arg(long = "resume-schedule")]
        resume_schedule: Option<String>,
        /// Agent backend override for sequential or DAG execution
        #[arg(long)]
        agent: Option<String>,
        /// Model override
        #[arg(long)]
        model: Option<String>,
        /// Skip git commits in worktrees (parallel mode only; sequential/DAG require finalize)
        #[arg(long)]
        no_git: bool,
        /// Run without worktrees (parallel mode only)
        #[arg(long)]
        no_worktree: bool,
        /// Per-task timeout in seconds (parallel mode only)
        #[arg(long, default_value = "600")]
        timeout: u64,
        /// Show the resolved plan without executing
        #[arg(long)]
        dry_run: bool,
        /// Show each task prompt with symbolic presets and their lookup table without executing
        #[arg(long)]
        plan: bool,
    },
    /// Re-establish claims after context compaction (SessionStart hook)
    Autoclaim,
    /// Surface turn-in-progress status on the agent's own tmux pane border.
    /// Hook-driven: `UserPromptSubmit` runs `active`, `Stop` runs `idle`
    /// (#claude-busy-status-during-active-turn). Best-effort; no-op outside tmux.
    #[command(name = "turn-status")]
    TurnStatus {
        #[command(subcommand)]
        action: TurnStatusAction,
    },
    /// Derive a structured post-preflight planning/dispatch record for a document
    Plan {
        /// Path to the session document
        file: PathBuf,
    },
    /// Manage lower-agent job packets for a session document
    Jobs {
        #[command(subcommand)]
        action: JobsAction,
    },
    /// Check for updates and upgrade to the latest version.
    Upgrade {
        /// Watch stable GitHub releases and keep the binary and installed plugins current
        #[arg(long)]
        auto: bool,
        /// Poll interval for --auto (minimum 60 seconds; default 900)
        #[arg(
            long,
            requires = "auto",
            value_parser = clap::value_parser!(u64).range(upgrade::MIN_AUTO_INTERVAL_SECS..)
        )]
        interval_seconds: Option<u64>,
        /// Internal (GH #113): reconcile installed editor plugins against this
        /// release in this process image only. The binary being replaced by an
        /// upgrade invokes the freshly installed one with it.
        #[arg(long, hide = true, value_name = "VERSION", conflicts_with = "auto")]
        reconcile_plugins_release: Option<String>,
        /// Internal (GH #113): report the reconcile as the one-shot or `--auto` upgrade does
        #[arg(long, hide = true, value_enum, requires = "reconcile_plugins_release")]
        reconcile_plugins_mode: Option<upgrade::ReconcileMode>,
    },
    /// Generate content-source annotation sidecar for a document
    Annotate {
        /// Path to the session document
        file: PathBuf,
        /// Force regeneration even if cache is valid
        #[arg(long)]
        force: bool,
        /// Use git blame for full history attribution
        #[arg(long)]
        history: bool,
    },
    /// Undo the last agent response, keeping every operator revision
    Undo {
        /// Path to the session document
        file: PathBuf,
        /// Print the lines undo would remove without writing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Move content from source into a focused target document
    Extract {
        /// Source document
        source: PathBuf,
        /// Target document
        target: PathBuf,
        /// Component name to extract from (default: exchange)
        #[arg(long)]
        component: Option<String>,
        /// Stable tracked-work IDs to move across queue/todo/backlog/review/icebox and linked exchange turns
        #[arg(long, value_delimiter = ',')]
        ids: Vec<String>,
        /// Stable exchange node IDs from `agent-doc exchange list` (repeatable or comma-separated)
        #[arg(long = "exchange-node", value_delimiter = ',')]
        exchange_nodes: Vec<String>,
        /// Stable compacted-response locators from `agent-doc response-toc`
        #[arg(long = "archive-locator", value_delimiter = ',')]
        archive_locators: Vec<String>,
        /// Whole managed components to move (repeatable or comma-separated)
        #[arg(long = "components", value_delimiter = ',')]
        components: Vec<String>,
        /// Agent-authored JSON selection manifest with a focus, rationale, and stable selectors
        #[arg(long)]
        selection: Option<PathBuf>,
        /// Apply the move, removing previewed content from source after writing target
        #[arg(long)]
        apply: bool,
        /// Bypass target pane ownership check; does not bypass the live editor
        /// coordination gate
        #[arg(long)]
        bypass_claim: bool,
        /// Coordinate supported live editors through freeze, detached apply, and resume
        #[arg(long, requires = "apply")]
        coordinate_live_editors: bool,
    },
    /// Transfer entire component content from source to target document
    Transfer {
        /// Source document
        source: PathBuf,
        /// Target document
        target: PathBuf,
        /// Component name to transfer
        component: String,
        /// Bypass pane ownership check on target (for cross-session transfers)
        #[arg(long)]
        bypass_claim: bool,
        /// Transfer only specific backlog/pending or icebox items by ID (comma-separated, e.g., "#id1,#id2")
        #[arg(long)]
        items: Option<String>,
        /// Insert a referral pointer instead of moving content (target reads source on demand)
        #[arg(long)]
        referral: bool,
    },
    /// Copy a session and its tracked archive siblings into a directory another person can open
    Export {
        /// Session document to package
        #[arg(required_unless_present = "check", conflicts_with = "check")]
        file: Option<PathBuf>,
        /// Directory to write (default: ./<stem>.agent-doc-export)
        #[arg(long, conflicts_with = "check")]
        output: Option<PathBuf>,
        /// Replace an existing session-export directory
        #[arg(long, conflicts_with = "check")]
        force: bool,
        /// Verify a directory written by export
        #[arg(long)]
        check: Option<PathBuf>,
    },
    /// Migrate session state after a document file rename/move
    Rename {
        /// Original document path (may no longer exist on disk)
        old_path: PathBuf,
        /// New document path (must exist)
        new_path: PathBuf,
    },
    /// Migrate documents: rename deprecated components and strip deprecated attributes
    Migrate {
        /// Session documents to migrate
        files: Vec<PathBuf>,
        /// Scan project root for all documents with deprecated markers
        #[arg(long)]
        all: bool,
        /// Preview changes without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Open an external terminal with tmux attached to the session
    Terminal {
        /// Path to the session document
        file: PathBuf,
        /// Tmux session name (overrides frontmatter tmux_session)
        #[arg(long)]
        session: Option<String>,
    },
    /// Insert a boundary marker at the end of a component for response ordering
    Boundary {
        /// Path to the session document
        file: PathBuf,
        /// Component name (default: exchange)
        #[arg(long)]
        component: Option<String>,
    },
    /// Append a blockquote notification to a document's exchange component
    Notify {
        /// Path to the document
        file: PathBuf,
        /// Notification message (optional when --backlog-add is used)
        message: Option<String>,
        /// Source document or session
        #[arg(long)]
        source: Option<String>,
        /// Sections affected (for re-evaluation directive)
        #[arg(long)]
        affects: Option<String>,
        /// Skip git commit after notification
        #[arg(long)]
        no_commit: bool,
        /// Add a backlog item to the target document (repeatable). Auto-creates agent:backlog if absent.
        #[arg(long = "backlog-add", alias = "pending-add")]
        pending_add: Vec<String>,
        /// Add a gated backlog item (repeatable). Like --backlog-add but assigns [/] instead of [ ].
        #[arg(long = "backlog-add-gated", alias = "pending-add-gated")]
        pending_add_gated: Vec<String>,
        /// Do not auto-create agent:backlog component if absent
        #[arg(long = "no-create-backlog", alias = "no-create-pending")]
        no_create_pending: bool,
    },
    /// Print the path to the shared library (libagent_doc.so/dylib/dll)
    LibPath,
    /// Print this binary's build identity: version, IPC build id, executable,
    /// paired native library, and the editor plugin versions it expects
    Version {
        /// Emit `agent-doc-build-info-v1` JSON (the editor "About Agent Doc" contract)
        #[arg(long)]
        json: bool,
    },
    /// Remove stale versioned shared libraries not in use
    GcLibs {
        /// Target directory (default: directory containing agent-doc binary)
        #[arg(long)]
        target_dir: Option<String>,
        /// List what would be removed, and why, without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Install versioned shared library with atomic symlink swap
    LibInstall {
        /// Source .so path (default: target/<profile>/libagent_doc.so)
        #[arg(long)]
        source: Option<String>,
        /// Cargo profile to read when --source is omitted
        #[arg(long, default_value = "release")]
        profile: String,
        /// Target directory (default: directory containing agent-doc binary)
        #[arg(long)]
        target_dir: Option<String>,
    },
    /// Atomically install an already-built agent-doc executable (internal build handoff)
    #[command(name = "binary-install", hide = true)]
    BinaryInstall {
        /// Path to the complete, already-built agent-doc executable
        #[arg(long)]
        source: PathBuf,
        /// Destination directory (default: Cargo's bin directory)
        #[arg(long)]
        target_dir: Option<PathBuf>,
    },
    /// Show the controller-owned reliable-sync liveness/registration plane
    #[command(name = "reliable-sync-status")]
    ReliableSyncStatus {
        /// Emit the raw JSON response instead of the human status table
        #[arg(long)]
        json: bool,
        /// Exit non-zero when the tmux pane layout diverges from the editor's
        /// visible documents (a visible document stashed or without a pane, or a
        /// hidden document holding the agent-doc window)
        #[arg(long)]
        check: bool,
        /// Project root (default: discovered from the current directory)
        #[arg(long)]
        project_root: Option<PathBuf>,
    },
    /// Install this committed checkout from an isolated sibling git worktree
    #[command(name = "self-install")]
    SelfInstall {
        /// Source repo to install from (default: current git root)
        #[arg(long)]
        source_root: Option<PathBuf>,
        /// Target directory for the shared library (default: binary directory)
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// Cargo profile to build in the isolated worktree
        #[arg(long, default_value = "release")]
        profile: String,
        /// Leave the temporary worktree on disk for debugging
        #[arg(long)]
        keep_worktree: bool,
    },
    /// List all available commands as JSON (for editor plugin autocomplete)
    #[command(name = "commands")]
    #[allow(clippy::enum_variant_names)]
    ListCommands,
    /// Discover, read, and safely author project-local runbooks
    Runbook {
        #[command(subcommand)]
        action: RunbookAction,
    },
    /// Hook system for cross-session coordination
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Clean up document: compact, prune pending, apply callback results
    Cleanup {
        /// Path to the session document
        file: PathBuf,
        /// Timeout waiting for Claude session response (seconds)
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Polling interval for callback response (milliseconds)
        #[arg(long, default_value_t = 1000)]
        poll_interval: u64,
        /// Model for fallback agent (default: sonnet)
        #[arg(long, default_value = "sonnet")]
        fallback_model: String,
    },
    /// Manage the agent:backlog component (`pending` is a deprecated alias)
    #[command(name = "backlog", alias = "pending")]
    Backlog {
        /// Path to the session document
        file: PathBuf,
        /// Bypass editor convergence for explicit recovery/headless writes.
        #[arg(long)]
        force_disk: bool,
        #[command(subcommand)]
        action: PendingAction,
    },
    /// Manage the agent:icebox component
    Icebox {
        /// Path to the session document
        file: PathBuf,
        /// Bypass editor convergence for explicit recovery/headless writes.
        #[arg(long)]
        force_disk: bool,
        #[command(subcommand)]
        action: PendingAction,
    },
    /// Operate on the review component of a session document
    Review {
        #[command(subcommand)]
        action: ReviewAction,
    },
    /// Manage the agent:queue component
    ///
    /// The prefixes on queue rows are binary-owned lifecycle markers; the
    /// legend below (also `agent-doc queue legend`) says what each one means.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },
    /// Edit any named component's opening marker (`#componentattr`)
    Component {
        #[command(subcommand)]
        action: ComponentAction,
    },
    /// Resolve typed gates across tracked documents.
    /// Scans documents under the project root for [/<type>] items and flips to [x].
    /// Designed for hook integration: `agent-doc resolve-gate release`
    #[command(name = "resolve-gate")]
    ResolveGateCmd {
        /// Gate type to resolve (e.g., "release", "deploy")
        gate_type: String,
        /// Restrict scan to documents under this directory (defaults to project root)
        #[arg(long)]
        scope: Option<PathBuf>,
    },
    /// Manage bidirectional IPC callbacks
    Callback {
        #[command(subcommand)]
        action: CallbackAction,
    },
    /// Show or change the configured tmux session
    Session {
        #[command(subcommand)]
        action: Option<SessionAction>,
    },
    /// Manage the project-local controller shell
    Controller {
        #[command(subcommand)]
        action: ControllerAction,
    },
    /// Fleet-wide actor admin control plane (`#ipc-admin-api`)
    Admin {
        #[command(subcommand)]
        action: AdminAction,
    },
}

#[derive(Subcommand)]
enum RunbookAction {
    /// List project runbooks and their preset associations
    List {
        /// Session document used to resolve the project and preset associations
        file: PathBuf,
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a runbook by preset ID, catalog name, or project-relative path
    Show {
        /// Session document used to resolve the project and preset associations
        file: PathBuf,
        /// Preset ID (#release), catalog name (release), or catalogued path
        selector: String,
        /// Emit structured JSON with metadata and content
        #[arg(long)]
        json: bool,
    },
    /// Create a non-overwriting project runbook scaffold
    Create {
        /// Session document used to resolve the project
        file: PathBuf,
        /// Lowercase kebab-case runbook name
        name: String,
        /// Existing macro to associate with the new runbook
        #[arg(long)]
        preset: Option<String>,
        /// One-line purpose shown in the runbook catalog
        #[arg(long)]
        description: Option<String>,
    },
}

#[derive(Subcommand)]
enum TmuxAction {
    /// Start agent-doc in the document's tmux pane and return immediately
    Start {
        /// Path to the session document
        file: PathBuf,
        /// Editor surface client id used to select a navigation lane
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Create or reuse the project's tmux session without attaching a client
    Ensure {
        /// Path to the session document
        file: PathBuf,
        /// Explicit tmux session name; live registry ownership still wins
        #[arg(long)]
        session: Option<String>,
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
        /// Report that an IDE terminal endpoint is available to host the session
        #[arg(long)]
        ide_terminal: bool,
        /// Editor surface client id (`<family>@<installation>-pid:<pid>`). With
        /// `--ide-terminal` and `editor_navigation = "per_installation"`, the
        /// outcome targets that installation's own navigation lane session.
        #[arg(long, requires = "ide_terminal")]
        client_id: Option<String>,
    },
    /// Recreate the tmux socket named by `$TMUX` when that server is still alive
    RestoreSocket,
}

#[derive(Subcommand)]
enum AdminAction {
    /// File an issue in btakita/agent-doc with an explicit handling policy
    Issue {
        /// Issue title
        #[arg(long)]
        title: String,
        /// Issue body text (defaults to an empty body)
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the issue body from a file, or `-` for stdin
        #[arg(long, value_name = "FILE", conflicts_with = "body")]
        body_file: Option<PathBuf>,
        /// Whether the issue is human-only or may be agent-assisted
        #[arg(long, value_enum)]
        handling: admin_issue::IssueHandling,
        /// Apply a repository label (repeat for multiple labels)
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Print the exact payload without contacting GitHub
        #[arg(long)]
        dry_run: bool,
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect one actor and its controller receipts
    Inspect {
        /// Document to inspect
        document: Option<PathBuf>,
        /// Inspect by session id instead of document
        #[arg(long)]
        session: Option<String>,
        /// Inspect by tmux pane id instead of document
        #[arg(long)]
        pane: Option<String>,
        /// Project root to inspect (defaults to document root or nearest project)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Enumerate every actor in the project fleet (one row per document)
    List {
        /// Project root to inspect (defaults to the nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Emit JSON instead of a human-readable table
        #[arg(long)]
        json: bool,
    },
    /// Derived diagnostics: cross-document pane contention + orphaned bindings
    Detect {
        /// Project root to inspect (defaults to the nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Live read-only fleet dashboard over `admin list` / `admin detect`
    Dashboard {
        /// Project root to inspect (defaults to the nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Emit a single model snapshot as JSON and exit
        #[arg(long)]
        json: bool,
        /// Render one frame and exit instead of polling
        #[arg(long)]
        once: bool,
        /// Poll interval in milliseconds (default ~1s)
        #[arg(long, default_value_t = dashboard_cmd::DEFAULT_INTERVAL_MS)]
        interval: u64,
    },
    /// Pause, resume, or drain queue work through the controller
    Queue {
        #[command(subcommand)]
        action: AdminQueueAction,
    },
    /// Reap a stale actor after checking its observed generation
    Reap {
        /// Document to reap
        document: Option<PathBuf>,
        /// Reap every non-closed actor whose pane is no longer alive
        #[arg(long)]
        all_stale: bool,
        /// Also reap live-pane actors whose document and actor transition have
        /// both been idle for this duration (for example `30m`, `24h`, `5d`).
        /// Requires `--all-stale`.
        #[arg(long, value_name = "DURATION", value_parser = parse_admin_duration)]
        idle_for: Option<Duration>,
        /// Reap by session id instead of document
        #[arg(long)]
        session: Option<String>,
        /// Reap by tmux pane id instead of document
        #[arg(long)]
        pane: Option<String>,
        /// Project root to inspect (defaults to document root or nearest project)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Generation observed by the operator before mutating actor state
        #[arg(long)]
        observed_generation: Option<u64>,
        /// Operator reason recorded in the durable receipt
        #[arg(long, default_value = "manual reap")]
        reason: String,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Terminate any controller wedged in `Preparing`/`Promoted` past the
    /// stuck-handoff threshold (#kqr6 / #sjwm / #stuckhandoff). Replaces the
    /// manual `pkill -f 'controller serve ... --handoff-state preparing'`.
    #[command(name = "reap-stale-controllers")]
    ReapStaleControllers {
        /// Project root to sweep (defaults to the nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Report what would be terminated without killing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Recycle running controllers through a two-phase handoff. Active harness
    /// children and accepted controller RPCs are preserved.
    Recycle {
        /// Optional document path or project root to recycle (defaults to the nearest project from CWD)
        #[arg(value_name = "FILE_OR_PROJECT_ROOT")]
        target: Option<PathBuf>,
        /// Project root to recycle (defaults to the nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Recycle the controller in every project root with a running controller
        #[arg(long)]
        all_projects: bool,
        /// Skip the controller recycle debounce. When no live controller answers,
        /// also allow the supervisor fallback to interrupt a busy pane. Normal
        /// controller recycling never interrupts the active harness child.
        #[arg(long)]
        force: bool,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Send the shared `reload_library` intent to every live editor registration.
    /// This is the editor-side counterpart to `admin recycle`; `lib-install`
    /// performs the same typed fan-out automatically.
    #[command(name = "reload-lib")]
    ReloadLib {
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Ask the live editor holding a document to re-register its replica and
    /// re-publish its current buffer without replacing the native library.
    #[command(name = "reregister-editor")]
    ReregisterEditor {
        /// Session document whose live editor replica should re-register
        document: PathBuf,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Steward the systemd `tmux-spawn-*.scope` units tmux creates per pane
    /// (`#tmuxscopesteward`): reset failed scopes, stop orphaned scopes that
    /// hold only agent-doc test-fixture leaks, and report every other orphaned
    /// scope without touching it. The project controller runs the same sweep
    /// automatically (rate-limited host-wide); this runs it now.
    #[command(name = "tmux-scopes")]
    TmuxScopes {
        /// Report what the sweep would do without resetting or stopping anything
        #[arg(long)]
        dry_run: bool,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Kill the supervisor for a document, route-owned or operator-started
    /// (`agent-doc start <FILE>`, `#killsupervisoroperatorstarted`): request a graceful
    /// idle-gated self-kill, then force-kill the verified pid after a grace window
    /// if it stays alive (`#supkill`). Refuses to kill the caller's own ancestor —
    /// run it from a different pane (or let the project controller drive it) when the
    /// target is the supervisor of the current session.
    #[command(name = "kill-supervisor")]
    KillSupervisor {
        /// Document whose supervisor should be killed
        document: PathBuf,
        /// Seconds to wait for the graceful self-kill before force-killing the pid
        /// (default: AGENT_DOC_SUPERVISOR_SELFKILL_GRACE_SECS or 10)
        #[arg(long)]
        grace_secs: Option<u64>,
        /// Report the target supervisor pid without signalling anything
        #[arg(long)]
        dry_run: bool,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Handoff a document actor to another pane after generation verification
    Handoff {
        /// Document to hand off
        document: PathBuf,
        /// Destination tmux pane id
        #[arg(long)]
        to_pane: String,
        /// Project root to inspect (defaults to document root or nearest project)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Generation observed by the operator before mutating actor state
        #[arg(long)]
        observed_generation: u64,
        /// Operator reason recorded in the durable receipt
        #[arg(long)]
        reason: String,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Rebuild compatibility projections from controller SQLite state
    RepairProjection {
        /// Optional document scope for sessions projection repair
        document: Option<PathBuf>,
        /// Project root to inspect (defaults to document root or nearest project)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Projection to repair: all, actors, sessions, or layout
        #[arg(long, default_value = "all")]
        projection: String,
        /// Optional generation guard when repairing a document-scoped projection
        #[arg(long)]
        observed_generation: Option<u64>,
        /// Operator reason recorded in the durable receipt
        #[arg(long)]
        reason: Option<String>,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
}

fn parse_admin_duration(value: &str) -> Result<Duration, String> {
    let value = value.trim();
    let split = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    let (amount, unit) = value.split_at(split);
    let amount = amount
        .parse::<u64>()
        .map_err(|_| format!("invalid duration `{value}`: expected a positive integer"))?;
    if amount == 0 {
        return Err(format!(
            "invalid duration `{value}`: duration must be non-zero"
        ));
    }
    let multiplier = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => {
            return Err(format!(
                "invalid duration `{value}`: supported suffixes are s, m, h, and d"
            ));
        }
    };
    amount
        .checked_mul(multiplier)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("invalid duration `{value}`: value is too large"))
}

#[derive(Subcommand)]
enum AdminQueueAction {
    /// Pause queue dispatch for a document or project
    Pause {
        /// Document queue to pause. Omit with --project-root for project scope.
        document: Option<PathBuf>,
        /// Project root for project-scoped control, or root override for document scope
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Generation observed by the operator before document-scoped mutation
        #[arg(long)]
        observed_generation: Option<u64>,
        /// Operator reason recorded in the durable receipt
        #[arg(long)]
        reason: String,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Resume queue dispatch for a document or project
    Resume {
        /// Document queue to resume. Omit with --project-root for project scope.
        document: Option<PathBuf>,
        /// Project root for project-scoped control, or root override for document scope
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Generation observed by the operator before document-scoped mutation
        #[arg(long)]
        observed_generation: Option<u64>,
        /// Operator reason recorded in the durable receipt
        #[arg(long)]
        reason: Option<String>,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Mark a queue as draining; busy actors block new dispatch until ready
    Drain {
        /// Document queue to drain
        document: PathBuf,
        /// Project root override
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Generation observed by the operator before document-scoped mutation
        #[arg(long)]
        observed_generation: Option<u64>,
        /// Optional queue item id to drain through
        #[arg(long)]
        until_id: Option<String>,
        /// Operator reason recorded in the durable receipt
        #[arg(long)]
        reason: Option<String>,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DecisionAction {
    /// Read the current registry or one stable decision id
    Read {
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Produce a compare-and-swap mutation plan without writing
    Plan {
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        decision: Option<String>,
        #[arg(long)]
        rationale: Option<String>,
        #[arg(long = "evidence")]
        evidence: Vec<String>,
        #[arg(long = "remove-evidence")]
        remove_evidence: Vec<String>,
        #[arg(long)]
        supersedes: Vec<String>,
        #[arg(long, conflicts_with = "supersedes")]
        clear_supersedes: bool,
        #[arg(long)]
        delete: bool,
        /// Write the JSON plan to this path instead of stdout
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Apply a previously generated plan; stale plans fail closed
    Apply {
        /// JSON plan path, or `-` for stdin
        plan: PathBuf,
        /// Commit the registry and append-only archive with provenance trailers
        #[arg(long)]
        commit: bool,
        #[arg(long)]
        message: Option<String>,
    },
    /// Validate decision links and response evidence materialization
    Validate {
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        #[arg(long)]
        json: bool,
        /// Also report near-duplicate question clusters remaining in this
        /// session document's answer ledger (`#answerbyrequestid`) and the
        /// tracked items a delivered decision already settles
        /// (`stale_tracked_item`, `#decisionstaleaudit`; advisory)
        #[arg(long)]
        document: Option<PathBuf>,
    },
    /// Debug view of a session document's operator answer ledger
    /// (`#answerbyrequestid`): decisions, answer revisions, open copies,
    /// gray-zone candidates and decision-graph edges. Enforcement never
    /// depends on running this; preflight and closeout apply the ledger.
    Answered {
        /// Session document
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Print a session document's decision graph (`#decisiongraph`): typed
    /// nodes (questions, decisions, revisions, items, evidence) and edges
    /// (answers, supersedes, amends, depends_on, conflicts_with, applies_to,
    /// evidenced_by, ...) with their source (derived / operator / proposed),
    /// plus the project `decisions.md` records and their supersedes links
    /// (`#decisionregistrygraph`)
    Graph {
        /// Session document
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// GitHub artifacts the document's work cites (`#operatorshouldnneed`):
    /// each watched pull request or issue (open tracked items, live queue
    /// heads, recent done entries) with its cached state, and what those
    /// states flag (the `stale_tracked_item`, `stale_queue_head` and
    /// `stale_done_item` signals preflight raises). `--refresh` first runs
    /// one bounded observation pass with `gh`, as the background maintenance
    /// does after each admission. Never writes the document.
    Upstreams {
        /// Session document
        file: PathBuf,
        /// Look up the due artifacts with `gh` first
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Session items that cite one GitHub pull request or issue
    /// (`#lookupinfer`). When a prompt may name that artifact, plan tells the
    /// agent to run this. The state cache stores only `{state, observed_at}`.
    /// Read-only; never writes a document.
    Cites {
        /// `https://github.com/<owner>/<repo>/pull/<n>` or `.../issues/<n>`
        url: String,
        /// Project root. Default: the project that contains the current directory.
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// What a decision change disturbs (`#decisiongraph`): a supersede flags
    /// or reopens every dependent and lists actions taken on the old answer;
    /// an amend flags only rows touching the amended clause
    Impact {
        /// Session document
        file: PathBuf,
        /// Decision id, revision id, or the id of any copy of the question
        id: String,
        /// Revision to evaluate (default: the latest)
        #[arg(long)]
        revision: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Why a decision holds (`#decisiongraph`, `#firstprincipleswhy`): every
    /// revision verbatim with where and when the operator gave it, its
    /// evidence, the decisions it depends on, and the first-principles
    /// derivation chain (derived decisions down to principles and facts)
    Why {
        /// Session document
        file: PathBuf,
        /// Decision id, revision id, a question copy id, or an item id (the
        /// decisions that apply to it)
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Look an answer up before asking the operator (`#decisionsearchmenu`):
    /// rank a session document's answered decisions against a question, an
    /// id or a decision stamp (exact id, then stamp, then normalized
    /// question text, then wording and optional tsift recall across session
    /// documents), each with its verbatim answer, the document and place it
    /// was given in, when, and the copies still open. Without FILE it
    /// searches every session document of the project at or above the
    /// current directory and its `decisions.md` registry
    /// (`#decisionsearchnofile`). Read-only.
    #[command(override_usage = "agent-doc decision search [FILE] <QUERY>... [OPTIONS]")]
    Search {
        /// Optional FILE, then the query: question text, `[#id]`, decision /
        /// revision id, or `⟦decision:<id>⟧` stamp; several words need no
        /// quotes. A first word naming an existing session document is FILE,
        /// and needs a query after it; any other first word ending in `.md`
        /// is refused as a mistyped FILE; everything else is the query.
        /// `--project` makes every word the query.
        #[arg(value_name = "WORDS", required = true, num_args = 1..)]
        words: Vec<String>,
        /// Search the whole project; no word is read as FILE
        #[arg(long)]
        project: bool,
        /// Most hits to show
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Author one first-principles derivation step (`#firstprinciplesstore`):
    /// premises (principles in scope, facts, decisions), one stated
    /// inference, and the answer it concludes for a decision. The step is
    /// stored in the document's decision graph as `agent_derived_unreviewed`;
    /// the operator confirms or rejects it with `confirm [#drv-…]` /
    /// `reject [#drv-…]: <why>`
    Derive {
        /// Session document
        file: PathBuf,
        /// `principle:<id>`, `fact:<id>[=<statement>]` or `decision:<id>`;
        /// repeat for each premise
        #[arg(long = "premise", required = true)]
        premises: Vec<String>,
        /// The inference step, in one sentence
        #[arg(long)]
        inference: String,
        /// Decision id, revision id, question copy id, or an item exactly one
        /// decision applies to
        #[arg(long)]
        decision: String,
        /// The answer the step concludes
        #[arg(long)]
        answer: String,
        /// Explicit `drv-…` id (default: derived from the step's content)
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read immutable revision entries for one stable decision id
    History {
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        id: String,
        #[arg(long)]
        json: bool,
    },
}

/// The decision graph for a session document (`#decisiongraph`).
fn load_decision_graph(
    file: &Path,
) -> anyhow::Result<(
    agent_doc_answer_ledger::Ledger,
    agent_doc_answer_ledger::graph::DecisionGraph,
)> {
    let content = std::fs::read_to_string(file)
        .with_context(|| format!("failed to read {}", file.display()))?;
    Ok(agent_doc_preflight_io::answer_ledger::build_graph(
        file, &content,
    ))
}

fn resolve_graph_decision(
    graph: &agent_doc_answer_ledger::graph::DecisionGraph,
    id: &str,
) -> anyhow::Result<String> {
    if let Some(decision) = graph.resolve_decision(id) {
        return Ok(decision);
    }
    let bare = id
        .trim_start_matches("[#")
        .trim_start_matches('#')
        .trim_end_matches(']');
    match graph.decisions_applying_to(bare).as_slice() {
        [one] => Ok(one.clone()),
        [] => anyhow::bail!("{id} is not a decision, a revision, or a question copy"),
        many => anyhow::bail!(
            "{id} is an item several decisions apply to; name one: {}",
            many.join(", ")
        ),
    }
}

fn run_decision_action(action: DecisionAction) -> anyhow::Result<()> {
    match action {
        DecisionAction::Read {
            project_root,
            id,
            json,
        } => {
            if let Some(id) = id {
                let record = agent_doc_decision_io::read_decision(&project_root, &id)?
                    .with_context(|| format!("decision {id} was not found"))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&record)?);
                } else {
                    println!(
                        "{} [{}]\nUpdated: {}\nEvidence: {}\nSupersedes: {}\n\n{}\n\nRationale: {}",
                        record.id,
                        record.state.as_str(),
                        record.updated_at,
                        if record.evidence_response_ids.is_empty() {
                            "(none)".to_string()
                        } else {
                            record.evidence_response_ids.join(", ")
                        },
                        if record.supersedes.is_empty() {
                            "(none)".to_string()
                        } else {
                            record.supersedes.join(", ")
                        },
                        record.decision,
                        record.rationale
                    );
                }
            } else {
                let registry = agent_doc_decision_io::read_registry(&project_root)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &registry.records.values().collect::<Vec<_>>()
                        )?
                    );
                } else {
                    print!("{}", agent_doc_decision_io::render_registry(&registry));
                }
            }
            Ok(())
        }
        DecisionAction::Plan {
            project_root,
            id,
            state,
            decision,
            rationale,
            evidence,
            remove_evidence,
            supersedes,
            clear_supersedes,
            delete,
            output,
        } => {
            let state = state
                .as_deref()
                .map(agent_doc_decision_io::DecisionState::parse)
                .transpose()?;
            let supersedes = if clear_supersedes {
                Some(Vec::new())
            } else if supersedes.is_empty() {
                None
            } else {
                Some(supersedes)
            };
            let plan = agent_doc_decision_io::plan(
                &project_root,
                agent_doc_decision_io::MutationRequest {
                    id,
                    state,
                    decision,
                    rationale,
                    add_evidence: evidence,
                    remove_evidence,
                    supersedes,
                    delete,
                    updated_at: None,
                },
            )?;
            let json = serde_json::to_string_pretty(&plan)?;
            if let Some(output) = output {
                std::fs::write(&output, format!("{json}\n"))
                    .with_context(|| format!("failed to write {}", output.display()))?;
                println!("planned decision mutation in {}", output.display());
            } else {
                println!("{json}");
            }
            Ok(())
        }
        DecisionAction::Apply {
            plan,
            commit,
            message,
        } => {
            let json = if plan == Path::new("-") {
                let mut json = String::new();
                std::io::stdin().read_to_string(&mut json)?;
                json
            } else {
                std::fs::read_to_string(&plan)
                    .with_context(|| format!("failed to read {}", plan.display()))?
            };
            let plan: agent_doc_decision_io::DecisionPlan = serde_json::from_str(&json)?;
            agent_doc_decision_io::apply(&plan)?;
            println!(
                "applied decision mutation to {}",
                plan.registry_path.display()
            );
            if commit {
                let committed = agent_doc_decision_io::commit_plan(&plan, message.as_deref())?;
                println!(
                    "{}",
                    if committed {
                        "committed decision mutation"
                    } else {
                        "decision mutation already matched HEAD"
                    }
                );
            }
            Ok(())
        }
        DecisionAction::Answered { file, json } => {
            let content = std::fs::read_to_string(&file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            let (observations, ledger) =
                agent_doc_preflight_io::answer_ledger::build_ledger(&file, &content);
            let facts = ledger.answered_facts();
            if json {
                let value = serde_json::json!({
                    "decisions": ledger.decisions,
                    "answered": facts,
                    "possibly_answered": ledger.possible,
                    "near_duplicates": ledger.near_duplicates,
                    "edges": ledger.edges,
                    "stale_tracked_items": agent_doc_preflight_io::answer_ledger::stale_tracked_items_of(&file, &content, &ledger, &observations),
                    "liveness": ledger.liveness,
                    "hot_store": ledger.hot_store_size(),
                });
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                for decision in ledger
                    .decisions
                    .iter()
                    .filter(|decision| !decision.revisions.is_empty())
                {
                    println!("{} {}", decision.id, decision.question);
                    for revision in &decision.revisions {
                        println!(
                            "  {} “{}” ({})",
                            revision.relation.as_str(),
                            revision.answer,
                            revision.location
                        );
                    }
                    if !decision.open_items.is_empty() {
                        println!("  open copies: {}", decision.open_items.join(", "));
                    }
                }
                let size = ledger.hot_store_size();
                println!(
                    "\nhot store (#decisionprune): {} of {} decisions hot ({} archived, {} revived), {} of {} keys, {} of {} revisions",
                    size.hot_decisions,
                    size.decisions,
                    size.archived_decisions,
                    size.revived_decisions,
                    size.hot_keys,
                    size.keys,
                    size.hot_revisions,
                    size.revisions
                );
                if let Some(guidance) =
                    agent_doc_answer_ledger::contract_guidance(&facts, &ledger.possible)
                {
                    println!("\n{guidance}");
                }
            }
            Ok(())
        }
        DecisionAction::Upstreams {
            file,
            refresh,
            json,
        } => {
            use agent_doc_preflight_io::upstream_state;
            let content = std::fs::read_to_string(&file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            if refresh
                && let Some(observed) = upstream_state::observe_document(
                    &file,
                    &content,
                    upstream_state::now(),
                    &upstream_state::github_states,
                )?
                && !json
            {
                eprintln!(
                    "refreshed: observed={} failed={} deferred={} calls={}",
                    observed.observed.len(),
                    observed.failed.len(),
                    observed.deferred,
                    observed.calls
                );
            }
            let report = upstream_state::report(&file, &content, upstream_state::now());
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for watched in &report.watched {
                    println!(
                        "{} {}{}",
                        watched.url,
                        watched.state.map_or("unobserved", |state| state.as_str()),
                        if watched.due { " (due)" } else { "" }
                    );
                }
                if !report.settled.is_empty() {
                    println!();
                }
                for settled in &report.settled {
                    let component = settled.component.as_deref().unwrap_or("?");
                    let kind = settled.stale_kind.as_deref().unwrap_or("?");
                    match settled.kind.as_str() {
                        "stale_queue_head" => {
                            println!("settled: {component} “{}” {kind}", settled.todo);
                        }
                        _ => println!("settled: agent:{component} [#{}] {kind}", settled.todo),
                    }
                }
            }
            Ok(())
        }
        DecisionAction::Cites {
            url,
            project_root,
            json,
        } => decision_cites::run_cites(&url, project_root, json),
        DecisionAction::Graph { file, json } => {
            let (_, graph) = load_decision_graph(&file)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "nodes": graph.nodes.values().collect::<Vec<_>>(),
                        "edges": graph.edges,
                    }))?
                );
            } else {
                for node in graph.nodes.values() {
                    println!("{} [{}] {}", node.id, node.kind.as_str(), node.label);
                }
                println!();
                for edge in &graph.edges {
                    println!(
                        "{} {} {} ({})",
                        edge.from,
                        edge.kind.as_str(),
                        edge.to,
                        edge.source.as_str()
                    );
                }
            }
            Ok(())
        }
        DecisionAction::Impact {
            file,
            id,
            revision,
            json,
        } => {
            let (_, graph) = load_decision_graph(&file)?;
            let decision = resolve_graph_decision(&graph, &id)?;
            let impact = graph
                .impact(&decision, revision.as_deref())
                .with_context(|| match &revision {
                    Some(revision) => format!("decision {decision} has no revision {revision}"),
                    None => format!("decision {decision} has no answer yet"),
                })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&impact)?);
            } else {
                println!("{} {}", impact.decision_id, impact.question);
                println!(
                    "  change: {} ({})",
                    impact.change,
                    impact.change_source.as_str()
                );
                if let Some(from) = &impact.from_answer {
                    println!("  from: “{from}”");
                }
                println!("  to: “{}”", impact.to_answer);
                if let Some(clause) = &impact.clause {
                    println!("  clause: “{clause}”");
                }
                for line in agent_doc_answer_ledger::graph::render_impact(&impact) {
                    println!("  - {line}");
                }
                if !impact.conflicts_with.is_empty() {
                    println!("  conflicts with: {}", impact.conflicts_with.join(", "));
                }
                if !impact.superseded_decisions.is_empty() {
                    println!(
                        "  supersedes decisions: {}",
                        impact.superseded_decisions.join(", ")
                    );
                }
                if impact.unaffected > 0 {
                    println!("  unaffected dependents: {}", impact.unaffected);
                }
            }
            Ok(())
        }
        DecisionAction::Why { file, id, json } => {
            use agent_doc_answer_ledger::graph::why_chain;
            let content = std::fs::read_to_string(&file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            let (_, graph) = agent_doc_preflight_io::answer_ledger::build_graph(&file, &content);
            // `#firstprincipleswhy`: the principles in scope for this
            // document (global, project, document) and the derivation chain
            // they support, including the steps `#firstprinciplesstore`
            // keeps in state.db with the reviews the document shows applied.
            let composition =
                agent_doc_preflight_command_io::composed_rules_and_principles(&file, &content);
            let principles = composition.principles;
            let stored = if agent_doc_project_root_io::project_root_containing(&file).is_some() {
                match agent_doc_preflight_io::derivation_store::load(&file, &content) {
                    Ok(stored) => stored
                        .iter()
                        .map(agent_doc_preflight_io::derivation_store::StoredDerivation::to_model)
                        .collect(),
                    Err(err) => {
                        eprintln!(
                            "[decision why] stored derivations unreadable ({err:#}); showing operator-stated steps only"
                        );
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            let (derivations, skipped) = why_chain::derivation_graph(&graph, &principles, stored);
            for message in &skipped {
                eprintln!("[decision why] {message}");
            }
            let bare = id
                .trim_start_matches("[#")
                .trim_start_matches('#')
                .trim_end_matches(']');
            let decisions = match graph.resolve_decision(&id) {
                Some(decision) => vec![decision],
                None if !derivations.why(bare).steps.is_empty() => vec![bare.to_string()],
                None => {
                    let applying = graph.decisions_applying_to(bare);
                    anyhow::ensure!(
                        !applying.is_empty(),
                        "{id} is not a decision, a revision, a question copy, or an item a decision applies to"
                    );
                    applying
                }
            };
            let whys: Vec<_> = decisions
                .iter()
                .filter_map(|decision| {
                    why_chain::reasoned_why(&graph, &derivations, &principles, decision)
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&whys)?);
            } else {
                for why in &whys {
                    for line in why_chain::render_reasoned_why(why) {
                        println!("{line}");
                    }
                }
            }
            Ok(())
        }
        DecisionAction::Search {
            words,
            project,
            limit,
            json,
        } => decision_search::run_search(&words, project, limit, json),
        DecisionAction::Derive {
            file,
            premises,
            inference,
            decision,
            answer,
            id,
            json,
        } => decision_derive::run_derive(
            &file,
            &agent_doc_preflight_io::derivation_store::DeriveRequest {
                premises,
                inference,
                decision,
                answer,
                id,
            },
            json,
        ),
        DecisionAction::Validate {
            project_root,
            json,
            document,
        } => {
            // `#decisionstaleaudit`: with a session document, also report the
            // tracked items a delivered decision already settles. Advisory:
            // they never fail validation, and validate never writes.
            let mut stale_signals = Vec::new();
            if let Some(document) = &document {
                let content = std::fs::read_to_string(document)
                    .with_context(|| format!("failed to read {}", document.display()))?;
                let (observations, ledger) =
                    agent_doc_preflight_io::answer_ledger::build_ledger(document, &content);
                for cluster in &ledger.near_duplicates {
                    eprintln!(
                        "near-duplicate questions (confirm once with the operator): {}",
                        cluster.join(", ")
                    );
                }
                for stale in agent_doc_preflight_io::answer_ledger::stale_tracked_items_of(
                    document,
                    &content,
                    &ledger,
                    &observations,
                ) {
                    if !json {
                        eprintln!(
                            "stale tracked item: agent:{} [#{}] {} — decision `{}`{}: {}",
                            stale.component.as_str(),
                            stale.item,
                            stale.kind.as_str(),
                            stale.decision_id,
                            if stale.auto_close {
                                " (preflight closes it)"
                            } else {
                                ""
                            },
                            stale.action
                        );
                    }
                    stale_signals.push(agent_doc_preflight_io::stale_tracked_signal(&stale));
                }
            }
            let report = agent_doc_decision_io::validate(&project_root)?;
            if json {
                let mut value = serde_json::to_value(&report)?;
                if document.is_some()
                    && let Some(object) = value.as_object_mut()
                {
                    object.insert(
                        "stale_tracked_items".to_string(),
                        serde_json::to_value(&stale_signals)?,
                    );
                }
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else if report.valid {
                println!(
                    "decision registry valid: {} decisions, {} pinned responses",
                    report.decision_count,
                    report.pinned_response_ids.len()
                );
            } else {
                for id in &report.dangling_response_ids {
                    eprintln!("dangling response evidence: {id}");
                }
                for id in &report.dangling_decision_references {
                    eprintln!("dangling decision reference: {id}");
                }
            }
            anyhow::ensure!(report.valid, "decision registry validation failed");
            Ok(())
        }
        DecisionAction::History {
            project_root,
            id,
            json,
        } => {
            let revisions = agent_doc_decision_io::history(&project_root, &id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&revisions)?);
            } else if revisions.is_empty() {
                anyhow::bail!("no decision history found for {id}");
            } else {
                println!("{}", revisions.join("\n\n"));
            }
            Ok(())
        }
    }
}

#[derive(Subcommand)]
enum OpsAction {
    /// Summarize high-signal ops.log events by document/session
    Summary {
        /// Project root to inspect (defaults to nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Number of trailing ops.log lines to scan; 0 scans the full file
        #[arg(long, default_value_t = ops_report::default_summary_limit())]
        limit: usize,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Roll up pass-through submit repairs per harness (`#ptsubmitmetric`):
    /// how often the single-call text+Enter send needed a bare submit key
    SubmitProfile {
        /// Project root to inspect (defaults to nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Only count lines at or after this RFC3339 prefix, e.g. 2026-08-08
        #[arg(long)]
        since: Option<String>,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Gather cycle/write diagnostics from agent-doc logs and state.db
    Diagnose {
        /// Project root to inspect (defaults to --file root or nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Session document path used for project-root and file correlation
        #[arg(long)]
        file: Option<PathBuf>,
        /// Cycle id to correlate, e.g. cycle-1779845677327
        #[arg(long)]
        cycle_id: Option<String>,
        /// Editor IPC patch id to correlate
        #[arg(long)]
        patch_id: Option<String>,
        /// agent_doc_session / harness session id to correlate
        #[arg(long)]
        session_id: Option<String>,
        /// Number of trailing lines to scan in text logs; 0 scans full files
        #[arg(long, default_value_t = ops_report::default_summary_limit())]
        limit: usize,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DogfoodAction {
    /// Resolve session/project precedence, destination, and auto-queue policy
    Policy {
        /// Session document whose effective policy should be resolved
        file: PathBuf,
        /// Emit structured JSON for watcher integrations
        #[arg(long)]
        json: bool,
    },
    /// Enable dogfood filing for a document using editor-authoritative mutation
    Set {
        /// Session or project document whose local dogfood policy should change
        file: PathBuf,
        /// Project-relative destination; omitted means the current document
        #[arg(long)]
        path: Option<PathBuf>,
        /// Queue/activate generated findings; defaults to false
        #[arg(long)]
        auto: Option<bool>,
        /// Replace the default dogfood action instruction
        #[arg(long)]
        prompt: Option<String>,
    },
}

#[derive(Subcommand)]
enum MemoryAction {
    /// Index backlog/review/done/icebox/exchange surfaces into .tsift/memory.db
    Index {
        /// Path to the session document
        file: PathBuf,
        /// Memory DB path (default: <project>/.tsift/memory.db)
        #[arg(long)]
        db: Option<PathBuf>,
        /// Emit JSON instead of a human-readable summary
        #[arg(long)]
        json: bool,
    },
    /// Search indexed session memory plus current document tracked work
    Search {
        /// Path to the session document
        file: PathBuf,
        /// Free-text query
        #[arg(long)]
        query: String,
        /// Memory DB path (default: <project>/.tsift/memory.db)
        #[arg(long)]
        db: Option<PathBuf>,
        /// Max results to print
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Emit JSON instead of a human-readable summary
        #[arg(long)]
        json: bool,
        /// Index the current document before searching
        #[arg(long)]
        rebuild: bool,
    },
}

#[derive(Subcommand)]
enum JobsAction {
    /// Generate job packets from the current planning record
    Create {
        /// Path to the session document
        file: PathBuf,
        /// Also create an operation document for retained audit/review
        #[arg(long)]
        operation_doc: bool,
        /// Preserve generated packets after success; records intent in index metadata
        #[arg(long)]
        audit: bool,
        /// Token/byte budget used for generated tsift context sidecars
        #[arg(long, default_value_t = 6000)]
        budget: usize,
    },
    /// List generated job packets for a document
    List {
        /// Path to the session document
        file: PathBuf,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Show job packet completion status
    Status {
        /// Path to the session document
        file: PathBuf,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Collect worker result sidecars or embedded Worker Result JSON blocks
    Collect {
        /// Path to the session document
        file: PathBuf,
        /// Specific cycle id to collect; defaults to latest
        #[arg(long)]
        cycle: Option<String>,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ControllerAction {
    /// Show project controller status as JSON
    Status {
        /// Project root to inspect (defaults to nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Lazily launch the controller before reading status
        #[arg(long)]
        ensure: bool,
    },
    /// Run the controller server loop
    #[command(hide = true)]
    Serve {
        /// Project root to serve (defaults to nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Bootstrap launch mode to persist in controller state
        #[arg(long, default_value = "managed")]
        launch_mode: String,
        /// Private socket used while promoting a replacement controller
        #[arg(long, hide = true)]
        listen_socket: Option<PathBuf>,
        /// Controller generation to persist for a replacement controller
        #[arg(long, hide = true)]
        controller_generation: Option<u64>,
        /// Previous authoritative controller PID during handoff
        #[arg(long, hide = true)]
        previous_controller_pid: Option<u32>,
        /// Handoff state to persist at startup
        #[arg(long, hide = true, default_value = "stable")]
        handoff_state: String,
    },
    /// Launch the controller through a short-lived helper process
    #[command(hide = true)]
    LaunchDetached {
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long, default_value = "managed")]
        launch_mode: String,
        #[arg(long, hide = true)]
        listen_socket: Option<PathBuf>,
        #[arg(long, hide = true)]
        controller_generation: Option<u64>,
        #[arg(long, hide = true)]
        previous_controller_pid: Option<u32>,
        #[arg(long, hide = true, default_value = "stable")]
        handoff_state: String,
    },
    /// Stop the project controller if it is running
    Shutdown {
        /// Project root to inspect (defaults to nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
    },
    /// Restart/recycle the project controller (out-of-band; works on a
    /// spin-wedged controller that no longer services RPCs). Checkpoints
    /// route-owned state first; the lazy launcher relaunches a fresh controller.
    Restart {
        /// Project root to restart (defaults to nearest project from CWD)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Skip the graceful `shutdown` RPC and reap the controller PID(s)
        /// directly — use when the controller is spin-wedged / RPC-unreachable.
        #[arg(long)]
        force: bool,
    },
}

/// `agent-doc steering` subcommands.
#[derive(Subcommand)]
enum SteeringAction {
    /// Export the steering completion-gate decision dataset (`#steergatelog`):
    /// one row per settle/delivery decision with its features, tier, outcome
    /// facts, and label (premature / late / on_time).
    Dataset {
        /// Output as JSON (one array of rows)
        #[arg(long)]
        json: bool,
        /// Only rows for this session document (also selects the project);
        /// otherwise every document in the current directory's project
        #[arg(long)]
        file: Option<PathBuf>,
        /// Only the most recent N rows
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Subcommand)]
enum HookAction {
    /// Fire a hook event
    Fire {
        /// Event name (e.g., post_write, post_commit, claim)
        event: String,
        /// Document file path
        file: String,
        /// Session ID (auto-read from frontmatter if omitted)
        #[arg(long)]
        session_id: Option<String>,
        /// JSON data to attach to the event
        #[arg(long)]
        data: Option<String>,
    },
    /// Poll for hook events
    Poll {
        /// Event name to poll
        event: String,
        /// Only return events newer than this timestamp (unix seconds)
        #[arg(long, default_value_t = 0)]
        since: u64,
        /// Project root directory
        #[arg(long)]
        root: Option<String>,
    },
    /// Start hook socket listener
    Listen {
        /// Project root directory
        #[arg(long)]
        root: Option<String>,
    },
    /// Clean up expired events
    Gc {
        /// Project root directory
        #[arg(long)]
        root: Option<String>,
    },
    /// Check for pending callback requests (called by PostToolUse hooks)
    CheckCallbacks {
        /// Project root directory
        #[arg(long)]
        root: Option<String>,
    },
    /// Admit an `agent-doc` cycle and track it for a Codex session (stdin JSON hook payload)
    CodexUserPromptSubmit,
    /// Enforce the Codex end-of-turn `session-check` guard (stdin JSON hook payload)
    CodexStop,
    /// Keep a clean Claude queue closeout draining (stdin JSON hook payload)
    ClaudeStop,
    /// Record a harness usage limit from a subagent-end payload (stdin JSON).
    /// Claude Code does not fire `Stop` for a subagent; Grok also remaps the
    /// project Stop hook onto this event, and the second call stays quiet.
    SubagentStop,
    /// Block a tool call that would write an untracked `#id` into source or a
    /// commit message (`PreToolUse` stdin JSON hook payload)
    CoinedIdPreToolUse,
    /// Run preflight in-binary when an `agent-doc <FILE>` prompt arrives, so the
    /// cycle contract reaches the agent with the prompt instead of via a
    /// round trip (`UserPromptSubmit` stdin JSON hook payload)
    PreflightUserPromptSubmit,
    /// Hand the running turn any operator steering added to the session
    /// document since the last tool call (`PostToolUse` stdin JSON hook payload)
    SteeringPostToolUse,
    /// Record in-flight claims before Claude or Grok compacts (`PreCompact`
    /// stdin JSON). Manual `/compact` and automatic low-context compaction
    /// both run it. The hook never blocks compaction (`#autohandoff`).
    PreCompact,
}

#[derive(Subcommand)]
enum PendingAction {
    /// Add an item to the selected tracked-work component (front of list; assigns stable hash id + `[ ]`)
    Add {
        /// The item description. Prefix with canonical `id=<custom> ` to preserve a custom id.
        /// Leading `[#custom] ` is also accepted as compatibility input.
        item: String,
    },
    /// Add a gated item to the selected tracked-work component (front of list; assigns stable hash id + `[/]`)
    AddGated {
        /// The item description. Prefix with canonical `id=<custom> ` to preserve a custom id.
        /// Leading `[#custom] ` is also accepted as compatibility input.
        item: String,
    },
    /// Add-or-update the backlog item keyed on a stable caller-supplied key
    /// (`#backlogupsert`): the open item whose text contains KEY is edited in
    /// place (id kept); otherwise TEXT is added (prefixed with KEY when absent).
    Upsert {
        /// Stable key embedded in the item text (e.g. `[JIRA:ABC-1]`).
        key: String,
        /// The item description.
        text: String,
    },
    /// Remove an item from the selected tracked-work component
    Remove {
        /// Content to match
        target: String,
        /// Treat target as a substring match
        #[arg(long, short)]
        contains: bool,
    },
    /// Reap `[x]` items and print removed ids
    Reap,
    /// Run lazy backfill — assign missing hash ids and checkboxes
    Backfill,
    /// Mark an item done by id
    Done {
        /// Hash id (without the `#` prefix)
        id: String,
    },
    /// Move an item from agent:done back to open tracked work
    Reopen {
        /// Hash id (without the `#` prefix)
        id: String,
        /// Also reactivate a live `do [#id]` queue directive
        #[arg(long)]
        queue: bool,
    },
    /// Restore a live `do [#id]` queue head for each OPEN backlog id whose head
    /// was dropped (GH #129, `#queue-clear-unrun-items`). Binary-owned: needs
    /// no admitted cycle, so it is legal after a preflight admission refusal.
    Requeue {
        /// Hash ids (with or without the `#` prefix)
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Accept that the operator removed the queue head of each OPEN backlog id
    /// on purpose (GH #129): records the ids as kept open so session-check's
    /// `#queue-clear-unrun-items` guard stops reporting them. Writes no document.
    KeepUnqueued {
        /// Hash ids (with or without the `#` prefix)
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Rewrite an item's text, preserving its hash id
    Edit {
        /// Hash id (without the `#` prefix)
        id: String,
        /// New item text
        text: String,
    },
    /// Clear all items
    Clear,
    /// Reorder items by hash id (comma-separated)
    Reorder {
        /// Comma-separated list of hash ids
        ids: String,
    },
    /// List current items
    List,
    /// Resolve all items matching a typed gate (e.g., [/release] → [x])
    ResolveGate {
        /// Gate type to resolve (e.g., "release", "deploy")
        gate_type: String,
    },
    /// Set a typed gate on a gated item ([/] → [/release])
    SetGateType {
        /// Hash id (without the `#` prefix)
        id: String,
        /// Gate type (e.g., "release", "deploy")
        gate_type: String,
    },
    /// Set a component attribute on the tracked-work marker (e.g. `queue`,
    /// `priority`) so backlog adds can mirror into `agent:queue` (`#bkqattrcli`)
    #[command(name = "set-attr")]
    SetAttr {
        /// Attribute name (`queue` or `priority` on agent:backlog)
        attr: String,
        /// Optional value; omit for a bare flag. `queue` accepts `sync`,
        /// `append`, or `prepend`.
        value: Option<String>,
    },
    /// Remove a component attribute from the tracked-work marker (`#bkqattrcli`)
    #[command(name = "unset-attr")]
    UnsetAttr {
        /// Attribute name to remove
        attr: String,
    },
    /// Set a typed proof/disproof verify predicate on a gated item so the gate
    /// auto-resolves from ops.log markers (`#optverify`).
    SetVerify {
        /// Hash id (without the `#` prefix)
        id: String,
        /// Predicate spec, e.g.
        /// `verify=ops_log:<marker>;disproof=ops_log:<text>`
        spec: String,
    },
}

#[derive(Subcommand)]
enum ComponentAction {
    /// Atomically set/remove opening-marker attributes on ONE named component
    /// (`#componentattr`), e.g. drop a misplaced `preset=#goal go` from
    /// `<!-- agent:active ... -->`.
    ///
    /// The target is `--component NAME` (`active`, `agent:backlog`, ...),
    /// narrowed by `--id` and `--occurrence N` (1-based); an ambiguous or
    /// missing target refuses and lists the candidates. A queue component
    /// (`run`/`queue`/`loop`) resolves by `--id` exactly as `queue attr`
    /// does. A set that the component would ignore (a queue-only flag on
    /// `agent:active`, an unknown key) refuses. The edit is planned from live
    /// document authority under the queue-edit lease and committed through
    /// the editor/CRDT compare-and-swap path; only the selected marker
    /// changes. Removing an absent attribute is a successful no-op.
    Attr {
        /// Path to the session document
        file: PathBuf,
        /// Component name, with or without the `agent:` prefix
        #[arg(long)]
        component: String,
        /// Only the component whose `id` attribute is this (queue id for a queue)
        #[arg(long)]
        id: Option<String>,
        /// 1-based position among matching components (required when several match)
        #[arg(long)]
        occurrence: Option<usize>,
        /// Set an attribute (`KEY=VALUE`, or `KEY` for a bare flag); repeatable
        #[arg(long = "set", value_name = "KEY[=VALUE]")]
        set: Vec<String>,
        /// Remove an attribute by key (bare flag or valued); repeatable
        #[arg(long = "remove", value_name = "KEY")]
        remove: Vec<String>,
        /// Print the marker before/after without writing the document
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
// Command payloads are instantiated once per process; keeping the lineage
// receipt fields named is clearer and safer than packing them into positional
// strings solely to equalize enum variant sizes.
#[allow(clippy::large_enum_variant)]
enum QueueAction {
    /// Append an attributed free-text head `[from:<source>] <text>` to the
    /// document's `agent:queue` (`#queueinbound`, GH #237): the supported way for
    /// an external tool (editor plugin, play-mode bridge, CI watcher) to hand
    /// work to a session. Writes through the binary-owned queue write path, so it
    /// lands in a live editor's buffer instead of conflicting on disk. Text and
    /// attachments are secret-redacted first; `--key` dedupes against live heads.
    /// Running sessions see the head through mid-turn steering as
    /// `dispatch=drain_after_current`.
    Add {
        /// Path to the session document
        file: PathBuf,
        /// Who is adding the head (e.g. `ci`, `unity`, `jetbrains`); rendered as
        /// `[from:<source>]`. ASCII letters, digits, and `- _ . : / @` only.
        #[arg(long)]
        source: String,
        /// Dedupe key: when a live (unstruck) head from the same source already
        /// carries this key, the add is a no-op. Without a key, identical live
        /// head text is the duplicate.
        #[arg(long)]
        key: Option<String>,
        /// Text file to attach (repeatable). Copied, redacted, to
        /// `.agent-doc/inbound/` and referenced from the head.
        #[arg(long = "attach", value_name = "PATH")]
        attach: Vec<PathBuf>,
        /// Print the outcome as one JSON object
        #[arg(long)]
        json: bool,
        /// Head text (joined with spaces, collapsed to one line). Read from
        /// stdin when omitted.
        text: Vec<String>,
    },
    /// Insert one or more follow-up heads immediately after their originating
    /// head in one exact identified queue. This preserves queue provenance when
    /// the origin is mirrored in another queue.
    #[command(name = "follow-up")]
    FollowUp {
        /// Path to the session document
        file: PathBuf,
        /// Exact canonical queue id containing the originating head
        #[arg(long)]
        id: String,
        /// Exact text of the originating queue head
        #[arg(long)]
        after: String,
        /// Follow-up queue head text; repeat in desired queue order
        #[arg(long = "item", required = true)]
        items: Vec<String>,
    },
    /// Tag every unstarted human-owned `follow up on an action item` row with
    /// `[operator-verify]` so it waits on the operator (`⏳`) instead of reading
    /// as dispatchable agent work (`#humanfollowupowner`). An `agent:` /
    /// `human (<who>):` / `operator:` label decides the owner; an unlabelled
    /// row is human-owned when it names an approval, an admin or org-owner
    /// setting, an operator decision, or a sign-in or credential check.
    /// Idempotent. Preflight runs the same repair every cycle but classifies
    /// each row once, so an operator who deletes the tag is not overruled;
    /// this command tags every unstarted human-owned row regardless.
    #[command(name = "reclassify-followups")]
    ReclassifyFollowups {
        /// Path to the session document
        file: PathBuf,
        /// Print the rows that would change without writing the document
        #[arg(long)]
        dry_run: bool,
    },
    /// Show a scheduled queue's schedule (`interval=`, `time=`, `loop`,
    /// `#queueschedule`): cadence, whether a pass is running, passes run
    /// against the `loop` limit, the next run, and backoff. The project
    /// controller's single scheduler loop owns the ticks; this only reads.
    Schedule {
        /// Path to the session document
        file: PathBuf,
        /// Print the status as one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Atomically set/remove opening-marker attributes on one exact queue id.
    /// The edit is planned from live document authority and committed through
    /// the editor/CRDT compare-and-swap path; sibling queues are untouched.
    Attr {
        /// Path to the session document
        file: PathBuf,
        /// Exact canonical queue id (`default` for a legacy single unkeyed queue)
        #[arg(long)]
        id: String,
        /// Set an attribute (`KEY=VALUE`, or `KEY` for a bare flag); repeatable
        #[arg(long = "set", value_name = "KEY[=VALUE]")]
        set: Vec<String>,
        /// Remove an attribute by key; repeatable
        #[arg(long = "remove", value_name = "KEY")]
        remove: Vec<String>,
    },
    /// Edit or delete ONE line of a queue tree (`#patchruncomponent`): a stale
    /// `%%` note under a row, or one row's text, without replacing the whole
    /// queue body the way `agent-doc patch FILE run --id ID` does.
    ///
    /// Select the line with `--line N`, `--row ID` (the row whose own id is
    /// `ID`: `do [#ID]`, `[#ID]`, or its generated `[#q-…]`), or `--find TEXT`
    /// (the one line reading TEXT; inside `--row ID`'s subtree when both are
    /// given). `--id QUEUE` limits the search to one queue. `--expect TEXT`
    /// refuses unless the selected line still reads TEXT. Text compares
    /// trimmed, with one leading list marker dropped.
    ///
    /// `--text` keeps the line's indentation and list marker and replaces the
    /// rest; `--delete` removes the line and refuses one with nested children
    /// (use `queue delete-tree`). An edit that changes the text of a row a
    /// worker is claimed for refuses. The edit is planned from live document
    /// authority under the queue-edit lease and committed through the
    /// editor/CRDT compare-and-swap path; the successor must keep every
    /// component and the queue graph intact.
    ///
    /// Example: `agent-doc queue edit FILE --row q-7174ad2918b2 --find '%% GH
    /// #435 stays open … %%' --text '%% closed 2026-11-24 %%'`.
    Edit {
        /// Path to the session document
        file: PathBuf,
        /// Limit the selection to this exact canonical queue id
        #[arg(long)]
        id: Option<String>,
        /// 1-based document line to edit
        #[arg(long, value_name = "N", conflicts_with_all = ["row", "find"])]
        line: Option<usize>,
        /// The row whose own id is ID (`q-…`, `#q-…`, or `[#q-…]`); with
        /// `--find`, the row whose subtree holds the line
        #[arg(long, value_name = "ID")]
        row: Option<String>,
        /// The one line that reads TEXT
        #[arg(long, value_name = "TEXT")]
        find: Option<String>,
        /// Refuse unless the selected line still reads TEXT
        #[arg(long, value_name = "TEXT")]
        expect: Option<String>,
        /// Replacement text for the line (indentation and list marker kept)
        #[arg(long, value_name = "TEXT", required_unless_present = "delete")]
        text: Option<String>,
        /// Delete the line instead of replacing it
        #[arg(long, conflicts_with = "text")]
        delete: bool,
        /// Print the plan without writing the document
        #[arg(long)]
        dry_run: bool,
        /// Print the plan as JSON
        #[arg(long)]
        json: bool,
    },
    /// Disregard agent-invented blockers so the session can continue
    /// (`#blockerdisregard`).
    ///
    /// With no selector, disregards every invented blocker in the document:
    /// queue rows blocked by stays-open clauses or `after=` edges, open
    /// subagent operator-request packets, and the Waiting-on-you rows those
    /// packets project, plus the `actor_turn_busy` dispatch catch-all that
    /// names `resume_or_clear_queue_control`. A real operator gate, a question
    /// that cites an upstream the operator still has to answer, and a harness
    /// permission prompt stay in place.
    ///
    /// The same control in the document, applied by preflight before any model
    /// turn: a `disregard` child line or a `[disregard]` token on one row, or
    /// a `disregard blockers` line for every invented blocker.
    Disregard {
        /// Path to the session document
        file: PathBuf,
        /// One queue row or request: `#id`, `do [#id]`, or the row text.
        /// Does not record the dispatch disregard.
        #[arg(long, value_name = "ID_OR_TEXT", conflicts_with = "dispatch")]
        item: Option<String>,
        /// Record only the `actor_turn_busy` dispatch disregard.
        #[arg(long, conflicts_with = "item")]
        dispatch: bool,
    },
    /// Reserve a live queue head for dispatch to a worker outside the
    /// in-session loop (`#queueclaim`). A claim blocks duplicate dispatch but
    /// does not prove that a worker is running; `queue start` records that
    /// proof after a successful spawn. TTL applies only before `queue start`;
    /// a bound worker has no runtime timeout and stays tracked until an
    /// authoritative report, release/requeue, harness stop, or row closure.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Claim {
        /// Path to the session document
        file: PathBuf,
        /// The queue item: `#id` / `do [#id]`, the queue line's text, or a
        /// printed nest-vector key spelled `PARENT: ...: LEAF`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Who holds the claim, e.g. `subagent:<label>`
        #[arg(long)]
        owner: String,
        /// Claim lifetime in seconds (default two hours). With `--refresh`,
        /// the new lifetime counted from now.
        #[arg(long, default_value_t = agent_doc_queue::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS)]
        ttl_secs: u64,
        /// Extend the TTL of an already-started claim `--owner` holds on
        /// `--item` (a heartbeat for a long-running worker). With the exact
        /// `--generation` it also revives that attempt if it expired with its
        /// worker still bound and no worker stop was recorded. A low-level
        /// frozen entry may accept proof before recovery, but the public
        /// `queue freeze` command immediately directs a fresh generation. It
        /// does not revive an explicit `queue release --requeue` or a recovered
        /// harness stop. Refuses, without creating or promoting a
        /// claim, when the item is unclaimed, unstarted, otherwise expired, or
        /// another owner holds it. Also adopts the claim into the calling
        /// harness session after the coordinator `/clear`ed.
        #[arg(long)]
        refresh: bool,
        /// Exact generation printed by the original claim. Required with
        /// `--refresh` for generated claims.
        #[arg(long, requires = "refresh")]
        generation: Option<u64>,
        /// With `--refresh`: the 1-based ` |` statement stage the worker is
        /// running now (`#pipeprompt`; stage 1 is the top row). The row shows
        /// `▶️` and earlier rows `✅`.
        #[arg(long, value_name = "N", requires = "refresh")]
        stage: Option<u32>,
        /// Harness the worker will run on (`claude`, `codex`, `grok`,
        /// `opencode`, `cursor`). Omit it to use this coordinator's harness.
        /// A coordinator whose own harness is out of usage passes this to
        /// claim the row for a worker on a different harness
        /// (`#claimworkerharness`). `claude-code` is `claude`.
        #[arg(long, value_name = "NAME", conflicts_with = "refresh")]
        harness: Option<String>,
    },
    /// Acknowledge that a successful harness dispatch bound one concrete
    /// worker to one exact claim generation. This is the only transition from
    /// 🟡 claimed/dispatching to 🚧 running (`#queueclaimworker`).
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Start {
        /// Path to the session document
        file: PathBuf,
        /// The claimed queue item: `#id` / `do [#id]`, the queue line's text,
        /// or the exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// The owner printed by `queue claim`, e.g. `subagent:<label>`
        #[arg(long)]
        owner: String,
        /// Stable identity returned by the successful harness spawn primitive
        #[arg(long)]
        worker_id: String,
        /// Exact generation printed by `queue claim`
        #[arg(long)]
        generation: u64,
        /// Claim lifetime in seconds, renewed from this acknowledgement
        #[arg(long, default_value_t = agent_doc_queue::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS)]
        ttl_secs: u64,
        /// Delivery worktree recorded for a cross-harness resume
        /// (`#crossagenthandoff`). With `--branch` and `--head`, `queue start`
        /// records the claim key.
        #[arg(long, value_name = "PATH")]
        worktree: Option<PathBuf>,
        /// Branch of `--worktree`.
        #[arg(long)]
        branch: Option<String>,
        /// Head commit of `--branch`.
        #[arg(long)]
        head: Option<String>,
    },
    /// Launch a claimed stage's worker on another vendor's harness
    /// (`#stageagentharness`): when the dispatch's `agent` names a harness
    /// this coordinator cannot spawn natively (a Codex worker for a Claude
    /// Code coordinator, or the reverse). Run it after `queue claim`, in the
    /// background, instead of the native spawn and `queue start`. It reserves
    /// the spawn, binds the worker (`queue start`), runs the harness headless
    /// (`codex exec` / `claude -p`, agent-doc's existing headless arguments)
    /// with the brief on stdin, refreshes the heartbeat while it runs, and
    /// feeds the final message to `queue report-complete` for this exact
    /// generation, or records `queue freeze` when the worker ended without
    /// one.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Launch {
        /// Path to the session document
        file: PathBuf,
        /// The claimed queue item: `#id` / `do [#id]`, the queue line's text,
        /// or the exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// The owner printed by `queue claim`, e.g. `subagent:<label>`
        #[arg(long)]
        owner: String,
        /// Exact generation printed by `queue claim`
        #[arg(long)]
        generation: u64,
        /// Working directory of the headless worker (default: this one)
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Extra writable root for the worker, e.g. its worktree parent
        /// (repeatable; passed as the harness's `--add-dir`)
        #[arg(long = "add-dir", value_name = "DIR")]
        add_dirs: Vec<PathBuf>,
        /// Coordinator context appended after the verbatim preamble, framed
        /// as not operator words (worktree path, repository notes)
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        context: Option<String>,
        /// Run the launch in its own session and return at once (for a
        /// coordinator without a background command facility)
        #[arg(long)]
        detach: bool,
        /// With `--detach`: the log file (default under `.agent-doc/queue-launch/`)
        #[arg(long, value_name = "PATH", requires = "detach")]
        log: Option<PathBuf>,
        /// Claim lifetime in seconds, renewed by `queue start` and each heartbeat
        #[arg(long, default_value_t = agent_doc_queue::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS)]
        ttl_secs: u64,
        /// Run the worker headless (`codex exec --json` / `claude -p
        /// --output-format stream-json`) instead of an interactive TUI in its
        /// own detached tmux session (`#agentownagent`)
        #[arg(long)]
        headless: bool,
        /// Keep the interactive pane open after recording its result.
        #[arg(long, conflicts_with = "headless")]
        keep_open: bool,
        /// Keep this launch on its own interactive pane instead of the Codex hub.
        #[arg(long, conflicts_with = "headless")]
        isolated: bool,
        /// Interactive: stop the attempt when its composer stays idle this
        /// long with no report file (the session is kept for inspection)
        #[arg(long, default_value_t = 1800)]
        idle_owed_secs: u64,
        /// Interactive: how long the new TUI may take to show its composer
        #[arg(long, default_value_t = 120)]
        ready_timeout_secs: u64,
    },
    /// Follow launched workers (`#agentownagent`): print one line per step,
    /// message, and exit from each attempt's progress journal, and exit once
    /// every watched worker is terminal (0 when all reported, 1 otherwise).
    /// Run it under a Claude Code `Monitor` or as a background task.
    Watch {
        /// Path to the session document
        file: PathBuf,
        /// The launched queue item: `#id` / `do [#id]` or the queue line's text
        #[arg(
            long,
            value_name = "ID_OR_TEXT",
            required_unless_present_any = ["all", "lane"],
            conflicts_with_all = ["all", "lane"]
        )]
        item: Option<String>,
        /// Watch every unfinished launch of the document
        #[arg(long, conflicts_with = "lane")]
        all: bool,
        /// Follow unfinished launches for just this harness lane.
        #[arg(long, value_name = "HARNESS")]
        lane: Option<String>,
        /// Poll interval in milliseconds
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// With `--item`: give up when no journal appears within this many seconds
        #[arg(long, default_value_t = 120)]
        wait_start_secs: u64,
    },
    /// Reopen a retained cross-harness result without restarting the worker.
    Show {
        /// Path to the session document
        file: PathBuf,
        /// Queue item text or tracked id
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Exact attempt generation (default: latest)
        #[arg(long)]
        generation: Option<u64>,
        /// Show the saved final tmux screen instead of the worker report
        #[arg(long)]
        screen: bool,
        /// Open the result in a read-only tmux popup
        #[arg(long)]
        attach: bool,
    },
    /// Control the reusable Codex hub's view.
    Hub {
        /// Path to the session document
        file: PathBuf,
        #[command(subcommand)]
        action: QueueHubAction,
    },
    /// Record an in-flight claim so another harness can resume it
    /// (`#crossagenthandoff`). The key is the agent-doc session, this document,
    /// the queue item, the owner, the generation, and the worker id.
    ///
    /// `--all` records every running claim from its start receipt, lineage,
    /// and `git worktree list`, then writes the resume commands into
    /// `agent:exchange` (`#autohandoff`).
    Handoff {
        /// Path to the session document
        file: PathBuf,
        /// Record every in-flight claim. Derives worker, worktree, branch,
        /// and head; do not pass the single-claim fields.
        #[arg(long)]
        all: bool,
        /// Destination harness named in the packet. `Grok Build` is `grok`.
        /// Applies only with `--all`.
        #[arg(long, value_name = "HARNESS", requires = "all")]
        to: Option<String>,
        /// The queue item: `#id` / `do [#id]` or the queue line's text
        #[arg(
            long,
            value_name = "ID_OR_TEXT",
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        item: Option<String>,
        /// Claim owner, e.g. `subagent:<label>`
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        owner: Option<String>,
        /// Exact generation printed by `queue claim`
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        generation: Option<u64>,
        /// Worker id printed by `queue start`
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        worker: Option<String>,
        /// Delivery worktree
        #[arg(
            long,
            value_name = "PATH",
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        worktree: Option<PathBuf>,
        /// Branch of `--worktree`
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        branch: Option<String>,
        /// Head commit of `--branch`
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        head: Option<String>,
        /// Worker harness (`claude`, `codex`, `grok`, `opencode`, `cursor`)
        #[arg(long, conflicts_with = "all")]
        worker_harness: Option<String>,
        /// Owner-session harness. A conversation id is not accepted here.
        #[arg(long, conflicts_with = "all")]
        owner_harness: Option<String>,
        /// Worker conversation id, stored only so it is not used as the key
        #[arg(long, conflicts_with = "all")]
        worker_conversation: Option<String>,
    },
    /// Resume an in-flight claim by its agent-doc key (`#crossagenthandoff`).
    /// `--conversation` with `--harness` always refuses: a conversation id
    /// does not continue another harness's worker. A complete key wins when
    /// both are supplied.
    Resume {
        /// Path to the session document
        file: PathBuf,
        /// Queue item of the recorded key
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: Option<String>,
        /// Claim owner of the recorded key
        #[arg(long)]
        owner: Option<String>,
        /// Generation of the recorded key
        #[arg(long)]
        generation: Option<u64>,
        /// Worker id of the recorded key
        #[arg(long)]
        worker: Option<String>,
        /// Harness of `--conversation`. Refuses continuation.
        #[arg(long)]
        harness: Option<String>,
        /// Harness conversation id. Not a resume key.
        #[arg(long)]
        conversation: Option<String>,
    },
    /// Deliver a spawn or steer request to the queue-owning session
    /// (`#crossagenthandoff`). Same-harness delivery names the native tool and
    /// stores nothing. A different owner harness is stored in that session's
    /// inbox. `--list` prints the inbox.
    Control {
        /// Path to the session document
        file: PathBuf,
        /// Queue item the helper is working
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: Option<String>,
        /// Claim owner
        #[arg(long)]
        owner: Option<String>,
        /// Claim generation
        #[arg(long)]
        generation: Option<u64>,
        /// Worker id
        #[arg(long)]
        worker: Option<String>,
        /// Harness of the helper sending the request
        #[arg(long)]
        from_harness: Option<String>,
        /// Harness of the queue-owning session
        #[arg(long)]
        owner_harness: Option<String>,
        /// Request the owning session should act on
        #[arg(long, allow_hyphen_values = true)]
        message: Option<String>,
        /// Print inbox messages for this document
        #[arg(long)]
        list: bool,
    },
    /// Publish immediate binary-owned `agent:exchange` feedback that a claimed
    /// background subagent reported back, then complete a mechanical closeout
    /// in this command. Prose, an already verified integration, and a sink
    /// that already contains the source are verified, recorded, and consumed
    /// once the response is in the document. A merge, cherry-pick, push,
    /// missing fact, or operator decision leaves the claim reported for the
    /// coordinator.
    #[command(name = "report-complete", after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    ReportComplete {
        /// Path to the session document
        file: PathBuf,
        /// The claimed queue item: `#id` / `do [#id]`, the queue line's text,
        /// or the exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Exact generation printed by `queue claim`. Required for generated
        /// claims; omitted only for legacy generation-zero rows.
        #[arg(long)]
        generation: Option<u64>,
        /// Worker-reported local/published state rendered as a canonical queue annotation.
        #[arg(
            long = "publication-state",
            value_name = "local|published|published+local"
        )]
        publication_state: Option<agent_doc_queue::QueueReportState>,
        /// Declare that this worker result carries no repository/worktree changes.
        #[arg(long)]
        prose_only: bool,
        #[arg(long, value_name = "PATH")]
        source_repo: Option<PathBuf>,
        #[arg(long)]
        source_sha: Option<String>,
        #[arg(long, value_name = "PATH")]
        sink_repo: Option<PathBuf>,
        #[arg(long)]
        sink_ref: Option<String>,
        #[arg(long, value_name = "PATH")]
        worktree: Option<PathBuf>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        base_sha: Option<String>,
        #[arg(long)]
        pushed_ref: Option<String>,
        /// The background worker's complete response. It is rendered visibly
        /// inside the binary-owned completion cell and retained until closeout.
        #[arg(
            long,
            value_name = "TEXT",
            allow_hyphen_values = true,
            required_unless_present = "response_file",
            conflicts_with = "response_file"
        )]
        response: Option<String>,
        /// Read the complete response from this file instead of `--response`
        /// (`queue launch` uses it for a headless worker's final message).
        #[arg(long, value_name = "PATH")]
        response_file: Option<PathBuf>,
    },
    /// Record evidence that one exact bound worker stopped
    /// (`#subagentworkpool`), e.g. a harness reporting that the worker ended
    /// without a result. A notice that a worker is waiting on its own
    /// background work is proof of life: run `queue claim --refresh` for that,
    /// never this. The worker's work-pool slot is freed and failed-continue
    /// recovery runs immediately. Prints the authoritative pool refill; when
    /// it offers the same item, follow its exact claim / brief / start commands
    /// to create a fresh generation. Do not rebind the stopped generation with
    /// an old `queue start` command. A legacy lost attempt with its worker
    /// still bound may be frozen too.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Freeze {
        /// Path to the session document
        file: PathBuf,
        /// The running queue item: `#id` / `do [#id]`, the queue line's text,
        /// or the exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Exact generation printed by `queue claim`
        #[arg(long)]
        generation: Option<u64>,
        /// What the harness reported, e.g. `ended without a result`
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Show the subagent work pool (`#subagentworkpool`): each `subagents`
    /// queue's pool size, running / dispatching / frozen workers, free slots,
    /// claimed heads still owed a spawn, and the next heads to dispatch with
    /// their exact claim / brief / start commands.
    Pool {
        /// Path to the session document
        file: PathBuf,
        /// Print the pool refill as one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Inspect the durable restart journal and print the main/worker recovery
    /// actions that startup reconciliation will take (`#restartjournal`).
    Recovery {
        /// Path to the session document
        file: PathBuf,
        /// Print the typed projection as JSON
        #[arg(long)]
        json: bool,
    },
    /// Repair the v0.34 rolling-upgrade completion notices whose binary marker
    /// was written directly beneath a bodyless `### Re:` heading. Rewrites
    /// only those exact heading+marker pairs; does not replay a response,
    /// release a claim, or change cycle state.
    #[command(name = "repair-completion-feedback")]
    RepairCompletionFeedback {
        /// Path to the session document
        file: PathBuf,
    },
    /// One-time repair (`#stalecompletionrepair`): retire subagent completion
    /// cells (`### Re: Subagent completed` in `agent:exchange`) and
    /// reported-release receipts left behind by strikes made before every
    /// strike retired them, or by strikes made by hand in the editor. Such
    /// leftovers repaint `🔄` / `☑️` onto a later row with the same text.
    ///
    /// Evidence is stale when its work has NO live (non-struck) row in any
    /// queue of the document and no active claim attempt. A live or claimed
    /// row's evidence, operator-authored exchange text, and heading-shaped
    /// prose are never touched. A cell whose work HAS a live row but whose
    /// attempt no claim or receipt tracks any more (an old attempt's cell
    /// painting `🔄` onto a new same-text row, or the only evidence the row's
    /// work finished) is listed as untracked and retired only when named with
    /// `--key`. Dry run by default: lists exactly what `--apply` would retire
    /// and changes nothing. `--apply` writes through
    /// the editor/CRDT authority (never disk behind an attached editor),
    /// retires the same cells from the snapshot, then drops the receipts.
    /// Idempotent: a rerun finds nothing.
    #[command(name = "repair-stale-completion")]
    RepairStaleCompletion {
        /// Path to the session document
        #[arg(required_unless_present = "project_root")]
        file: Option<PathBuf>,
        /// Retire what the dry run lists (default: dry run, no change)
        #[arg(long, conflicts_with = "project_root")]
        apply: bool,
        /// Also retire the untracked live-row cell with this key (printed by
        /// the dry run). Repeatable. Refused when a claim or receipt still
        /// tracks the key or an active claim owns the row.
        #[arg(long = "key", value_name = "KEY", conflicts_with = "project_root")]
        keys: Vec<String>,
        /// Report-only scan: list every session document under this project
        /// root that carries stale evidence (read from disk; never writes)
        #[arg(long, value_name = "DIR", conflicts_with = "file")]
        project_root: Option<PathBuf>,
    },
    /// Restore deleted subagent completion cells (`#completioncellrestore`).
    ///
    /// For each reported or claimed attempt whose worker response
    /// `report-complete` saved in its receipt but whose completion cell
    /// (`### Re: Subagent completed` in `agent:exchange`) is gone, rebuild that
    /// cell byte for byte from the saved response and add it back.
    ///
    /// An open attempt is restored when its work still has a live row or an
    /// active claim. A closed attempt (a strike ended it) is listed with its
    /// key and restored only when named by `--key`, because a closed attempt
    /// with no cell is either a cell the strike retired on purpose or one a
    /// closeout deleted first, and the receipt cannot tell them apart. A
    /// restored closed attempt has no live row, so `repair-stale-completion`
    /// or `repair-managed-state --apply` retires it again. A superseded
    /// attempt, a legacy receipt, a key whose cell was edited, and a closed
    /// attempt with a live row are never restored.
    ///
    /// Dry run by default: lists exactly what `--apply` would add and changes
    /// nothing. `--apply` changes only `agent:exchange`, serialized with
    /// `report-complete` and written through the same editor/CRDT path
    /// (refused while a retained editor write is unsettled). Idempotent: a
    /// rerun finds nothing.
    #[command(name = "repair-completion-cells")]
    RepairCompletionCells {
        /// Path to the session document
        file: PathBuf,
        /// Add the cells the dry run lists (default: dry run, no change)
        #[arg(long)]
        apply: bool,
        /// Also restore the closed attempt with this key (printed by the dry
        /// run). Repeatable.
        #[arg(long = "key", value_name = "KEY")]
        keys: Vec<String>,
    },
    /// Audit and safely reconcile stuck managed-list lifecycle state.
    ///
    /// This composes stale completion-evidence retirement with durable queue
    /// projection repair. It never decides from age alone: live untracked
    /// completion cells are reported and kept unless their exact key is named.
    /// Dry run by default; `--apply` performs only evidence-proven repairs.
    #[command(name = "repair-managed-state", after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    RepairManagedState {
        /// Path to the session document
        file: PathBuf,
        /// Apply the evidence-proven repairs (default: audit only)
        #[arg(long)]
        apply: bool,
        /// Retire this exact untracked live-row completion cell after operator
        /// confirmation that it belongs to an older attempt. Repeatable.
        #[arg(long = "key", value_name = "KEY")]
        keys: Vec<String>,
    },
    /// Record that a dispatched worker stopped on a harness usage or credit
    /// limit (`#harnessquotaexhausted`). The attempt stops reading as running,
    /// never expires into lost, and keeps its worker, worktree, and branch as
    /// evidence; a plain re-claim is refused. `queue report-complete`
    /// does this by itself when the worker's response is a limit notice.
    #[command(name = "report-quota-blocked", after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    ReportQuotaBlocked {
        /// Path to the session document
        file: PathBuf,
        /// The claimed queue item: `#id` / `do [#id]`, the queue line's text,
        /// or the exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Exact generation printed by `queue claim`.
        #[arg(long)]
        generation: Option<u64>,
        /// Harness that ran out (`claude`, `codex`, `grok`, `opencode`), when
        /// the notice does not identify it. Defaults to the coordinator's.
        #[arg(long)]
        harness: Option<String>,
        /// Worktree holding the attempt's partial work
        #[arg(long, value_name = "PATH")]
        worktree: Option<PathBuf>,
        /// Branch holding the attempt's partial commits
        #[arg(long)]
        branch: Option<String>,
        /// What the harness returned, verbatim. An unrecognized line is still
        /// recorded, because the caller has judged it a limit.
        #[arg(long)]
        evidence: String,
    },
    /// Reconcile durable queue-claim state into visible queue markers without
    /// releasing a claim or changing queue work. A retained editor write must
    /// receive a safe delivery/save receipt before this reports success.
    #[command(name = "repair-projection", after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    RepairProjection {
        /// Path to the session document
        file: PathBuf,
    },
    /// Complete mechanical `☑️` closeouts now: prose, an already verified
    /// integration, and a sink that already contains the source, once the
    /// worker response is in the document. Rows that still need a merge,
    /// cherry-pick, push, or an operator decision stay reported.
    #[command(name = "close-reported", after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    CloseReported {
        /// Path to the session document
        file: PathBuf,
    },
    /// Release a queue claim (`#queueclaim`) when its subagent reported back but
    /// the result is not persisted yet. The line stays queued and unanswered:
    /// release records that its worker reported (`#reportedrelease`), so the
    /// line is never offered to a new worker, and the coordinator must persist
    /// the result in the same turn (`finalize` with the `> **Queue prompt:**`
    /// echo, or `--done <id>`). A finalize that strikes the line ends its claim
    /// by itself; no release is needed first.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Release {
        /// Path to the session document
        file: PathBuf,
        /// The claimed queue item: `#id` / `do [#id]`, the queue line's text,
        /// or the exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// The work was abandoned or failed: record no report, so the line is
        /// dispatchable to a new worker again
        #[arg(long)]
        requeue: bool,
        /// Exact generation printed by `queue claim`. Prevents a late worker
        /// result from releasing a replacement attempt.
        #[arg(long)]
        generation: Option<u64>,
        /// Record the original harness evidence that an uncertain native spawn did not occur.
        #[arg(long, requires_all = ["generation", "requeue"])]
        spawn_failed: Option<String>,
    },
    /// Print the operator authorization preamble for a dispatched queue item
    /// (`#waypostauthorization`): the verbatim item, the backlog text an id head
    /// names, and the queue/item preset bodies, plus the coordinator rules.
    /// Paste it verbatim at the top of the subagent's prompt. Same text as the
    /// item's `queue_subagent_dispatch[].authorization.subagent_prompt_preamble`.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Brief {
        /// Path to the session document
        file: PathBuf,
        /// The queue item: `#id` / `do [#id]`, the queue line's text, or the
        /// exact `PARENT: ...: LEAF` key printed by `queue claim`
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Print the whole authorization object as JSON instead of the preamble
        #[arg(long)]
        json: bool,
        /// Reserve native spawn for the exact generation printed by queue claim.
        #[arg(long, value_name = "GENERATION")]
        reserve_spawn: Option<u64>,
    },
    /// Print a compact read-only view of the document's queue trees
    /// (`#queuetreeview`): one line per queue row and live operator answer with
    /// its derived state (done, waiting on you, running, needs integration,
    /// ...), Waiting-on-you items with their `you · agent · done` roll-up, and
    /// a summary line (`24 items: 9 done · 6 waiting on you · ...`). Generated
    /// packet metadata folds under its item. Never writes the document.
    ///
    /// `--compact`, or any lens flag (`--mine`, `--state`, `--group-by`,
    /// `--limit`, `--width`), prints the condensed view instead
    /// (`#queuetreelens`): live rows grouped (Decide, Do, Waiting on others,
    /// Blocked, Running, Open), one short line each:
    /// `<glyph> <owner letter> <short text> <own id>`. The owner letter is Y
    /// (you), H (another person), A (agent) or W (worker); the follow-up
    /// origin quote, `operator:` label and `[operator-verify]` are dropped,
    /// GitHub URLs read `repo#N`, a bare URL row shows its `%%` title, and the
    /// row's own id (what `queue edit --row` takes) ends the line.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Tree {
        /// Path to the session document
        file: PathBuf,
        /// Show only this item and its subtree: `#id`, `do [#id]`, or text
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: Option<String>,
        /// Hide closed (struck) rows together with their subtrees
        #[arg(long)]
        open_only: bool,
        /// Print the tree as JSON (the same nodes the editor gutter reads)
        #[arg(long, conflicts_with_all = ["compact", "mine", "state", "group_by", "limit", "width"])]
        json: bool,
        /// Print the condensed view (`#queuetreelens`); implied by any lens flag
        #[arg(long)]
        compact: bool,
        /// Only rows waiting on you (the Loose ends Decide and Do groups)
        #[arg(long)]
        mine: bool,
        /// Only these buckets, comma-separated: decide, do, others, blocked,
        /// running, open, done; `waiting` (decide,do,others), `mine`
        /// (decide,do), `live` (all but done), `all`
        #[arg(long, value_name = "STATES", value_delimiter = ',')]
        state: Vec<String>,
        /// Group rows by `state` (default), `queue`, `blocker` or `person`
        #[arg(long, value_name = "KEY")]
        group_by: Option<String>,
        /// Show at most N rows per group, then `+N more`
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Fit each row to N columns, the row's id right-aligned (default 80)
        #[arg(long, value_name = "N")]
        width: Option<usize>,
    },
    /// Show the condensed queue view in a terminal pane (`#queueviewpane`):
    /// the rows of `queue tree --compact` for the same lens flags, fitted to
    /// the pane. With `--watch` the pane redraws in place when the document or
    /// the terminal size changes, keeps the last good view while the document
    /// does not parse, and ends on Ctrl-C; without it one plain-text frame is
    /// printed. Editors show the same lines in their Queue View panel. Never
    /// writes the document.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    View {
        /// Path to the session document
        file: PathBuf,
        /// Keep the view on screen and redraw it when the document changes
        #[arg(long, conflicts_with = "once")]
        watch: bool,
        /// Print one frame and exit (the default; for scripts and agents)
        #[arg(long)]
        once: bool,
        /// With `--watch`: how often to look at the document, in milliseconds
        #[arg(long, value_name = "MS", default_value_t = 500)]
        interval_ms: u64,
        /// Only rows waiting on you (the Loose ends Decide and Do groups)
        #[arg(long)]
        mine: bool,
        /// Only these buckets, comma-separated: decide, do, others, blocked,
        /// running, open, done; `waiting` (decide,do,others), `mine`
        /// (decide,do), `live` (all but done), `all`
        #[arg(long, value_name = "STATES", value_delimiter = ',')]
        state: Vec<String>,
        /// Group rows by `state` (default), `queue`, `blocker` or `person`
        #[arg(long, value_name = "KEY")]
        group_by: Option<String>,
        /// Show at most N rows per group, then `+N more`
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Fit each row to N columns (default: the terminal's width, else 80)
        #[arg(long, value_name = "N")]
        width: Option<usize>,
    },
    /// Answer whether the queue subtree at a line has actionable or deletable
    /// work (`#treestatusquery`), from the queue tree alone, without a model
    /// turn: the rows waiting on you (`Next: you`), the rows the agent owes
    /// (`Next: agent`), the outermost subtrees that are safe to delete (with
    /// their line ranges), and the rows the binary cannot classify (`needs
    /// agent review`). The subtree is the deepest queue row whose subtree holds
    /// `--line`; a line inside a queue component but on no row selects the
    /// whole queue. The document form is a `status?` child line (or a
    /// `[status?]` token on the row), which preflight answers with Status
    /// reply rows. A live GitHub pull-request or issue URL heading whose
    /// state the background observer cached as merged or closed is listed
    /// under `Settled upstream` with the exact `queue consume --ack-text …
    /// --summary …` strike (`#operatorshouldnneed`); flag-only, read from the cache, never
    /// `gh`. Never writes the document.
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    TreeStatus {
        /// Path to the session document
        file: PathBuf,
        /// 1-based document line inside the subtree to ask about
        #[arg(long, value_name = "N")]
        line: usize,
        /// Print the answer as JSON (the same rows the editor actions read)
        #[arg(long)]
        json: bool,
    },
    /// Delete the subtrees `queue tree-status --line N` lists as Deletable
    /// (`#inerttreestrike`): struck trees whose every row is closed and whose
    /// responses record no remaining work. The plan is recomputed from the
    /// current document under the queue-edit lease, so only rows the binary
    /// proves deletable at write time are removed; open, waiting, owed, and
    /// needs-review rows always stay. A line inside a queue component but on
    /// no row selects the whole queue. Dry run unless `--apply`.
    #[command(name = "delete-tree")]
    DeleteTree {
        /// Path to the session document
        file: PathBuf,
        /// 1-based document line inside the subtree to clean up
        #[arg(long, value_name = "N")]
        line: usize,
        /// Delete the subtrees (default: report only)
        #[arg(long)]
        apply: bool,
        /// Print the plan as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the queue marker legend (`#queuemarkerlegend`): what each
    /// binary-owned prefix on a queue row means, using the configured
    /// `[queue_icons]` palette. `--line` prints the one-line legend the binary
    /// keeps in `agent:status`; `--markdown` prints the book's table.
    Legend {
        /// Print only the one-line document legend
        #[arg(long, conflicts_with = "markdown")]
        line: bool,
        /// Print the Markdown table embedded in docs/guide/queue-markers.md
        #[arg(long)]
        markdown: bool,
    },
    /// List live queue-head claim attempts as JSON (`#queueclaim`), including
    /// lost/expired attempts with their cause and actionable recovery. Each
    /// also carries a durable-evidence assessment, claim/worker ages, remaining
    /// TTL, and `owner_session_state` (`live` / `unrecorded` / `ended`). A
    /// worker binding proves dispatch, not current worker or external-job
    /// progress (`#claimownerliveness`, `#claimfreshnessdiagnostics`).
    #[command(after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    Claims {
        /// Path to the session document
        file: PathBuf,
    },
    /// Query durable queue-attempt lineage. Historical closed attempts are
    /// included by default; filter by exact queue item and/or generation.
    Lineage {
        /// Path to the session document
        file: PathBuf,
        /// Exact queue identity text (`#id` or the queue line's text)
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: Option<String>,
        /// Exact queue-attempt generation
        #[arg(long)]
        generation: Option<u64>,
        /// Emit the machine-readable lineage report
        #[arg(long, conflicts_with = "verbose")]
        json: bool,
        /// Show full repository, worktree, commit, release, and diagnostic evidence
        #[arg(long)]
        verbose: bool,
    },
    /// Append one generation-fenced queue lineage receipt. Integrations are
    /// always explicit source-to-integration mappings; they are never inferred
    /// from a branch name or patch similarity.
    #[command(name = "lineage-record")]
    LineageRecord {
        /// Path to the session document
        file: PathBuf,
        /// Exact queue identity text (`#id` or the queue line's text)
        #[arg(long, value_name = "ID_OR_TEXT")]
        item: String,
        /// Exact queue-attempt generation
        #[arg(long)]
        generation: u64,
        /// created|attached|dirty|committed|pushed|integrating|integrated|released|cancelled|retained|removed|prose-only.
        /// `prose-only` is the explicit declaration that the attempt changed
        /// no repository; without it (or repository facts) a reported row
        /// cannot be consumed. `integrating` (`#integrationinflight`) records
        /// a merged candidate whose verification is still running: it takes
        /// --source-sha (the attempt's recorded source), the candidate
        /// --integration-sha, and --verification, lets the turn-end gate wait
        /// on the `☑️` row until --deadline-secs passes, and is superseded by
        /// `integrated`.
        #[arg(long)]
        event: String,
        #[arg(long)]
        worker_id: Option<String>,
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
        #[arg(long, value_name = "PATH")]
        source_repo: Option<PathBuf>,
        #[arg(long, value_name = "PATH")]
        sink_repo: Option<PathBuf>,
        #[arg(long, value_name = "PATH")]
        worktree: Option<PathBuf>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        base_sha: Option<String>,
        #[arg(long)]
        source_sha: Option<String>,
        #[arg(long)]
        pushed_ref: Option<String>,
        #[arg(long)]
        integration_sha: Option<String>,
        /// cherry-pick|rebase|merge|fast-forward|conflict-resolved.
        /// `cherry-pick` and `rebase` require equal patch ids;
        /// `conflict-resolved` is for an integration whose conflict was
        /// resolved by hand (patch ids differ): the integration commit must
        /// name the source (in its message, or via `--resolves`), be a
        /// single-parent commit, and touch every file the source touched.
        #[arg(long)]
        method: Option<String>,
        /// `--method conflict-resolved` only: the source commit the
        /// integration resolves, for an integration commit whose message does
        /// not name it. Must name the same commit as `--source-sha`.
        #[arg(long, value_name = "SOURCE_SHA")]
        resolves: Option<String>,
        /// Designated integration branch/ref (for example main,
        /// refs/heads/integration/queue, or refs/remotes/origin/pr-branch).
        /// The integration commit must be reachable from this ref.
        #[arg(long)]
        sink_ref: Option<String>,
        #[arg(long)]
        release_tag: Option<String>,
        /// planned|tagged|published|failed
        #[arg(long)]
        release_state: Option<String>,
        #[arg(long)]
        detail: Option<String>,
        /// `--event integrating` only: the verification command running on
        /// the candidate integration commit (for example `make check`).
        #[arg(long, value_name = "COMMAND")]
        verification: Option<String>,
        /// `--event integrating` only: seconds until the in-flight record stops
        /// holding the reported row quiescent (default 3600, at most 14400).
        #[arg(long, value_name = "SECS")]
        deadline_secs: Option<u64>,
        /// Emit the updated attempt as JSON
        #[arg(long)]
        json: bool,
    },
    /// Reconstruct historical queue heads from snapshots, sidecars, and git history
    #[command(name = "recover-lost", after_help = agent_doc_frontmatter::frontmatter::queue_marker_legend_help())]
    RecoverLost {
        /// Path to the session document
        file: PathBuf,
        /// Emit JSON instead of a human-readable report
        #[arg(long)]
        json: bool,
        /// Maximum git versions to scan for historical queue heads
        #[arg(long, default_value_t = 50)]
        max_git_versions: usize,
        /// Write an operator-reviewed restoration patch (JSON) for git-history-only
        /// candidates to this path. Restorable prompts are separated from
        /// non-restorable foreign-owned ones; the session document is never mutated.
        #[arg(long, value_name = "RESTORE_PATCH_PATH")]
        restore_patch: Option<PathBuf>,
    },
    /// Declaratively reconcile all queue projections in the document
    Sync {
        /// Path to the session document
        file: PathBuf,
        /// Print the document-generic reconciliation inventory and proposed
        /// proof-complete repairs without mutating document or queue state.
        #[arg(long)]
        plan: bool,
        /// Reset only this document's queue-attempt claims and reported-release
        /// receipts, then reproject its current visible queue rows. Refuses an
        /// open cycle, live claimed/running worker, or completion handoff.
        #[arg(long, conflicts_with = "plan")]
        clean_slate: bool,
    },
    /// Explicitly strike the leading free-text queue head(s) already answered by
    /// this turn's response(s). Use when a single cycle answered multiple
    /// free-text heads (the strike heuristic only consumes one head per
    /// finalize), to drain the answered stragglers instead of re-serving them.
    /// Scoped to free-text heads; id-backed heads must be reaped via `--done`
    /// / `--backlog-gate`, unless `--ack-id` is explicitly acknowledging a
    /// correction head while leaving its open backlog item in place.
    Consume {
        /// Path to the session document
        file: PathBuf,
        /// Number of leading free-text heads to strike (default 1)
        #[arg(long, default_value_t = 1)]
        count: usize,
        /// Bypass editor convergence and write directly to disk. Only valid for
        /// free-text consume; id-backed heads still use their guarded commands.
        #[arg(
            long,
            conflicts_with = "id",
            conflicts_with = "ack_id",
            conflicts_with = "ack_text"
        )]
        force_disk: bool,
        /// Escape hatch (#orphanqhead): strike the orphaned id-backed head
        /// `[#id]` whose backing backlog item was already reaped (`--done`
        /// reports "already resolved") or is gone, leaving the phantom head
        /// undrainable by the normal `--done` / free-text consume paths. Refuses
        /// when the id still names an OPEN backlog item (use `--done` instead).
        #[arg(long, conflicts_with = "count", conflicts_with = "ack_text")]
        id: Option<String>,
        /// Explicit acknowledgement (#freshqueueauth): strike one unique,
        /// column-zero bare `[#id]` correction head outside a subagents/fan-out
        /// queue while preserving the still-open backlog or Todo item. Also
        /// closes an ordinary runnable row only when a Reported attempt or
        /// reported-release receipt proves its worker finished while the tracked
        /// item stays open (#nestedechostrike). The flag alone is never proof.
        /// Refuses claimed, running, lost, undispatched runnable, mirrored,
        /// nested, and dispatch-owned rows. When more than one reported row
        /// for the id is visible, pass `--ack-owner OWNER#GENERATION` to
        /// strike one attempt (`#ackidattemptfence`).
        #[arg(
            long,
            conflicts_with = "count",
            conflicts_with = "id",
            conflicts_with = "ack_text"
        )]
        ack_id: Option<String>,
        /// Exact acknowledgement for a completed free-text head. A unique leaf
        /// may be named directly; repeated nested leaves require the full
        /// parent-to-leaf nest vector, spelled `PARENT: ...: LEAF`. Queue
        /// activation is not changed.
        #[arg(
            long,
            value_name = "TEXT",
            conflicts_with = "count",
            conflicts_with = "id",
            conflicts_with = "ack_id",
            conflicts_with = "force_disk"
        )]
        ack_text: Option<String>,
        /// Select the one-based document-order occurrence among duplicate exact
        /// `--ack-text` matches. The exact text match is still required.
        #[arg(
            long,
            value_name = "N",
            requires = "ack_text",
            conflicts_with = "ack_owner"
        )]
        ack_occurrence: Option<usize>,
        /// Select one durable worker attempt, spelled `OWNER#GENERATION`
        /// (for example `subagent:pr172-address-current#2`). With `--ack-text`,
        /// chooses one duplicate exact lineage. With `--ack-id`, strikes only
        /// that attempt's visible reported row when several reported rows share
        /// the id (`#ackidattemptfence`).
        #[arg(
            long,
            value_name = "OWNER#GENERATION",
            conflicts_with = "ack_occurrence",
            conflicts_with = "id"
        )]
        ack_owner: Option<String>,
        /// With `--ack-text`: one or two sentences on what was done (and
        /// where: commit, file, or exchange entry). When no worker hand-back
        /// gives the struck row a response tree, this becomes a short one
        /// (Summary, State, Guidance). Without it, a strike that would leave
        /// its row bare is refused (`#ackresponse`).
        #[arg(long, value_name = "TEXT", requires = "ack_text")]
        summary: Option<String>,
    },
    /// Strike every non-drainable NOISE queue head at any position (#goqstall2):
    /// pasted console output, agent-response fragments, and bare observations that
    /// carry no `#id`, question mark, or directive verb, so they can never drain
    /// and only churn the go-mode loop (surfaced as `queue_stale_noise_lines=N` by
    /// session-check for compatibility). Unlike `consume`, clears predicate-proven
    /// noise interleaved behind id-backed `do [#id]` heads; id-backed directives
    /// and genuinely drainable free-text heads are preserved.
    #[command(name = "prune-noise")]
    PruneNoise {
        /// Path to the session document
        file: PathBuf,
    },
    /// Move a queue row the agent could not resolve to the terminal ❌ state
    /// (`#queuefail`). A last resort: first try to resolve the row (land the
    /// fix, prove there is nothing to do, or hand back the prompt-blocker
    /// structure with **Evidence:**). The row is struck with `~~❌ …~~` and a
    /// Response naming `--reason` and every `--attempted` resolution. It is
    /// never drained, dispatched, requeued, or owed at closeout or Stop, and
    /// needs no operator action. The operator runs it again by removing the
    /// strike and the ❌. Refuses a row whose worker may still be running.
    #[command(name = "fail")]
    Fail {
        /// Path to the session document
        file: PathBuf,
        /// The exact queue row (leaf text or nest vector, as `--ack-text`)
        #[arg(long)]
        item: String,
        /// Why the agent could not resolve the row
        #[arg(long)]
        reason: String,
        /// One resolution the agent tried (repeat for each)
        #[arg(long, required = true)]
        attempted: Vec<String>,
    },
    /// Remove live queue rows that are already duplicated (`#pruneduplicates`).
    ///
    /// Collapses live rows in one queue whose work text is identical after
    /// binary-owned markers (`[#subagent:…]`, lifecycle prefixes) are stripped,
    /// keeping the row that carries the live claim. A top-level id-backed head
    /// (`do [#id]`) copied into more than one queue keeps only its canonical
    /// copy (`#inerttreestrike`; see `--keep-copy`); its backlog item stays
    /// open, and a copy with child rows stays. A semantic prefix is kept
    /// unless `--truncated-prefix-line` explicitly selects its exact document
    /// row; text-prefix shape alone is never deletion authority. Struck history
    /// stays. Identical directive heads that `prune-noise` keeps are in scope
    /// here. Generated `[#q-…]` ids and `⟦effect:N⟧` ordinals are binary-owned
    /// too: copies differing only by them are identical (`#dupwrite2`). Dry run
    /// unless `--apply`. Does not release a claim.
    #[command(name = "prune-duplicates")]
    PruneDuplicates {
        /// Path to the session document
        file: PathBuf,
        /// Remove the duplicate rows (default: report only)
        #[arg(long)]
        apply: bool,
        /// One-based document line of a live row explicitly identified as a
        /// truncated prefix. Only that row may be prefix-pruned.
        #[arg(long, value_name = "N")]
        truncated_prefix_line: Option<std::num::NonZeroUsize>,
        /// Keep this row (its generated id, e.g. `q-68b3244de244`) and remove
        /// every other live copy of it: the same work text, or a strict prefix
        /// of it, at the same place. A worker's copy or a copy with child rows
        /// stays. The id must name exactly one row, live or struck: an
        /// answered (struck) row is still the canonical copy (`#dupwrite3`).
        /// Repeat for each row (`#dupwrite2`).
        #[arg(long = "keep-row", value_name = "ID")]
        keep_rows: Vec<String>,
        /// Name the canonical queue for a cross-queue copy of an id-backed
        /// head (`#inerttreestrike`), as `<id>@<queue-id>` (for example
        /// `devflowcutover@main`). Without it the canonical copy is the one
        /// holding the worker claim, else the one in the queue the backlog
        /// item's `queue=` attribute routes the id to. The other copies are
        /// removed; the backlog item stays open. Repeat for each id.
        #[arg(long = "keep-copy", value_name = "ID@QUEUE")]
        keep_copies: Vec<String>,
    },
}

#[derive(Subcommand)]
enum QueueHubAction {
    /// Show the reusable hub without activating its pane.
    Show,
    /// Collapse the view while keeping the hub and its workers alive.
    Hide,
    #[command(hide = true)]
    Next {
        #[arg(long, default_value_t = 0)]
        wait_secs: u64,
    },
    #[command(hide = true)]
    Bind {
        #[arg(long)]
        id: String,
        #[arg(long)]
        worker_id: String,
    },
    #[command(hide = true)]
    Failed {
        #[arg(long)]
        id: String,
        #[arg(long)]
        reason: String,
    },
    #[command(hide = true)]
    Report {
        #[arg(long)]
        id: String,
        #[arg(long)]
        worker_id: String,
    },
}

#[derive(Subcommand)]
enum ReviewAction {
    /// Add a backlog follow-up task for each gated review item so it is driven
    /// back out of review (ungate → done). Idempotent: review ids already
    /// covered by an existing ungate task are skipped.
    #[command(name = "ungate-tasks")]
    UngateTasks {
        /// Path to the session document
        file: PathBuf,
    },
    /// List gated review items in a token-efficient form (id, gate-type, tags,
    /// NEXT-step annotation) so a long review list can be triaged at a glance.
    List {
        /// Path to the session document
        file: PathBuf,
        /// Only items with this typed gate (e.g. `release`)
        #[arg(long)]
        gate_type: Option<String>,
        /// Only items carrying this hashtag (with or without leading `#`)
        #[arg(long)]
        tag: Option<String>,
        /// Only items that have a `NEXT:` annotation (actionable)
        #[arg(long, conflicts_with = "no_next")]
        has_next: bool,
        /// Only items WITHOUT a `NEXT:` annotation (the stale set to triage)
        #[arg(long, conflicts_with = "has_next")]
        no_next: bool,
        /// Emit JSON instead of the compact text form
        #[arg(long)]
        json: bool,
    },
    /// Set a marker attribute on `agent:review` (`priority`) so preflight
    /// stable-sorts review items by their `priority=<1..9>` token
    /// (`#bkqattrcli`, `#reviewpriority`)
    #[command(name = "set-attr")]
    SetAttr {
        /// Path to the session document
        file: PathBuf,
        /// Attribute name (`priority` is the only editable agent:review attribute)
        attr: String,
        /// Optional value; omit for a bare flag (`priority` takes no value)
        value: Option<String>,
        /// Bypass editor convergence for explicit recovery/headless writes.
        #[arg(long)]
        force_disk: bool,
    },
    /// Remove a marker attribute from `agent:review` (`#bkqattrcli`)
    #[command(name = "unset-attr")]
    UnsetAttr {
        /// Path to the session document
        file: PathBuf,
        /// Attribute name to remove
        attr: String,
        /// Bypass editor convergence for explicit recovery/headless writes.
        #[arg(long)]
        force_disk: bool,
    },
}

#[derive(Subcommand)]
enum CallbackAction {
    /// Create a callback request for a document
    Request {
        /// Path to the session document
        file: PathBuf,
        /// Operations requested (comma-separated: compact,prune-pending,summary)
        operations: String,
        /// Optional additional context
        #[arg(long)]
        context: Option<String>,
        /// TTL in seconds before the request expires
        #[arg(long, default_value_t = 300)]
        ttl: u64,
    },
    /// Read the pending callback request for a document
    Read {
        /// Path to the session document
        file: PathBuf,
    },
    /// Write a callback response for a document
    Respond {
        /// Path to the session document
        file: PathBuf,
        /// The request_id to respond to (must match the pending request)
        #[arg(long)]
        request_id: String,
        /// Response status: "success" or "error"
        #[arg(long, default_value = "success")]
        status: String,
        /// Summary text
        #[arg(long)]
        summary: String,
    },
    /// Clean up expired callback requests
    Gc {
        /// Project root directory
        #[arg(long)]
        root: Option<String>,
    },
}

#[derive(Subcommand)]
enum SessionAction {
    /// Set the configured tmux session and migrate panes
    Set {
        /// Target tmux session name (e.g., "5")
        name: String,
    },
    /// Show the authoritative actor/session status for a document
    Status {
        /// Path to the session document
        file: PathBuf,
    },
    /// Show the actor/session transition history for a document
    History {
        /// Path to the session document
        file: PathBuf,
    },
    /// Explicitly attach a document session to a tmux pane, creating a new generation
    Attach {
        /// Path to the session document
        file: PathBuf,
        /// Explicit tmux pane ID (defaults to the current pane when inside tmux)
        #[arg(long)]
        pane: Option<String>,
    },
    /// Restart the live session supervisor for a document
    #[command(name = "restart-supervisor", visible_alias = "restart")]
    Restart {
        /// Path to the session document
        file: PathBuf,
        /// Request a fresh restart instead of the default continue-mode restart
        #[arg(long)]
        fresh: bool,
        /// Bypass stale busy-state refusal and request supervisor-mediated restart
        #[arg(long)]
        force: bool,
    },
    /// Replace the harness agent child and re-resolve the current frontmatter
    #[command(name = "restart-agent")]
    RestartAgent {
        /// Path to the session document
        file: PathBuf,
        /// Request a fresh restart instead of the default continue-mode restart
        #[arg(long)]
        fresh: bool,
        /// Bypass stale busy-state refusal and request supervisor-mediated restart
        #[arg(long)]
        force: bool,
        /// The `agent:` value the caller sees in the document (editor plugins pass
        /// their visible frontmatter). When document authority still declares a
        /// different agent, Restart Agent launches this one instead of blocking
        /// until the editor edit syncs or relaunching the old harness.
        #[arg(long, value_name = "AGENT")]
        expect_agent: Option<String>,
    },
    /// Stop the harness agent child while keeping the supervisor alive at its
    /// restart-or-quit keepalive prompt (the operator can then restart the agent)
    #[command(name = "stop-agent")]
    StopAgent {
        /// Path to the session document
        file: PathBuf,
        /// Optional human-readable reason recorded for observability
        #[arg(long)]
        reason: Option<String>,
    },
    /// Clear the configured tmux session when no file is provided, or clear the bound harness session when FILE is provided
    Clear {
        /// Optional path to the session document
        file: Option<PathBuf>,
    },
    /// Release the document's tmux claim and move its pane into a new window
    /// so another agent can claim the document. The child keeps running.
    Unclaim {
        /// Path to the session document
        file: PathBuf,
        /// Name of the new window. Defaults to `<file-stem>-<harness>`.
        #[arg(long)]
        window: Option<String>,
    },
    /// Intentionally interrupt a live bound harness session, then clear it
    #[command(name = "interrupt-clear")]
    InterruptClear {
        /// Path to the session document
        file: PathBuf,
        /// Kill the bound pane/supervisor and clear registry state when normal interrupt-clear cannot settle
        #[arg(long)]
        force: bool,
    },
    /// Cancel the currently-running turn (interrupt only, context preserved).
    /// Safe no-op when the harness is idle, so repeated calls never close the agent.
    #[command(name = "cancel-turn")]
    CancelTurn {
        /// Path to the session document
        file: PathBuf,
    },
    /// Diagnose actor/registry/supervisor drift for a document
    Doctor {
        /// Path to the session document
        file: PathBuf,
        /// Escalate into the explicit repair path before re-checking status
        #[arg(long)]
        repair: bool,
    },
    /// Dump the state of ALL actors in a project (actor record + cycle phase +
    /// closeout recovery classification) for investigating state drift
    Debug {
        /// Optional path to a document whose project to inspect (defaults to the
        /// current working directory's project root)
        file: Option<PathBuf>,
        /// Emit a human-readable summary instead of JSON
        #[arg(long)]
        human: bool,
    },
}

#[derive(Subcommand)]
enum PluginAction {
    /// Install an editor plugin: download it (jetbrains, vscode) or write the
    /// client this binary carries (nvim, vim, emacs; editors/EDITOR-API.md §4.1)
    Install {
        /// Editor: jetbrains, vscode, cursor, nvim (neovim), vim, emacs
        editor: String,
        /// Install from local build instead of GitHub Releases (nvim, vim,
        /// emacs: copy the checkout's editors/<kind>/)
        #[clap(long)]
        local: bool,
        /// Exact JetBrains plugins directory (required for ambiguous non-interactive
        /// discovery); for nvim, vim and emacs, the exact package directory
        #[arg(long, value_name = "PATH")]
        plugins_dir: Option<PathBuf>,
        /// nvim, vim, emacs: report what the install would do and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Install into every JetBrains IDE that already has agent-doc installed
        #[arg(long, conflicts_with = "plugins_dir", requires = "local")]
        all_installed: bool,
        /// JetBrains: skip the restart-free dynamic upgrade; replace the plugin
        /// files and restart the IDE yourself to load them (GH #63)
        #[arg(long, alias = "restart-required")]
        no_dynamic: bool,
    },
    /// Update an installed plugin to the latest version (nvim, vim, emacs: to
    /// the client this binary carries)
    Update {
        /// Editor: jetbrains, vscode, cursor, nvim (neovim), vim, emacs
        editor: String,
        /// Exact JetBrains plugins directory (required for ambiguous non-interactive
        /// discovery); for nvim, vim and emacs, the exact package directory
        #[arg(long, value_name = "PATH")]
        plugins_dir: Option<PathBuf>,
        /// nvim, vim, emacs: report what the update would do and write nothing
        #[arg(long)]
        dry_run: bool,
        /// JetBrains: skip the restart-free dynamic upgrade; replace the plugin
        /// files and restart the IDE yourself to load them (GH #63)
        #[arg(long, alias = "restart-required")]
        no_dynamic: bool,
    },
    /// List installed editor plugins
    List,
    /// Show an actionable restart dialog in every live JetBrains editor
    #[command(name = "prompt-restart")]
    PromptRestart {
        /// Plugin version the IDE will load after restart
        #[arg(long, value_name = "VERSION")]
        version: String,
        /// Why the running generation cannot load the installed package
        #[arg(
            long,
            default_value = "The installed Agent Doc plugin generation requires an IDE restart."
        )]
        reason: String,
        /// Emit the delivery and acknowledgement report as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum SkillCommands {
    /// Install the skill definition for the detected (or specified) agent harness
    Install {
        /// After install, output reload instructions: compact (default) or restart
        #[arg(long)]
        reload: Option<String>,
        /// Target harness: claude, opencode, codex, grok, cursor, generic (auto-detected if omitted)
        #[arg(long)]
        harness: Option<String>,
        /// Install for all supported harnesses
        #[arg(long)]
        all: bool,
        /// Install into this root instead of the resolved superproject root.
        /// Needed to refresh a submodule-local install (`#skillinstallstalemirror`),
        /// which root resolution otherwise skips in favour of the superproject.
        #[arg(long)]
        root: Option<std::path::PathBuf>,
    },
    /// Check if the installed skill matches the binary version
    Check,
    /// Report missing agent-doc hooks in project `.claude/settings.json` files
    /// (read-only; exits 1 on drift and names the fix), or add them with `--fix`.
    ///
    /// Claude Code and Grok Build both load Claude-format hooks from
    /// `<project>/.claude/settings.json`; this never writes `.grok/hooks/`.
    /// With no `--root` and no `--known-projects`, checks the current
    /// directory's git root and `.agent-doc` project root.
    Hooks {
        /// Add missing hooks and raise stale timeouts (additive; operator hooks
        /// are never removed, reordered, or rewritten)
        #[arg(long)]
        fix: bool,
        /// Project directory to check (repeatable)
        #[arg(long = "root")]
        roots: Vec<std::path::PathBuf>,
        /// Every project root agent-doc knows: live project controllers plus the
        /// current superproject's `.agent-doc` submodules
        #[arg(long)]
        known_projects: bool,
    },
}

/// Initialize structured logging. When `AGENT_DOC_LOG` is set (e.g., "debug"),
/// logs are written to `.agent-doc/logs/debug.log`. When unset, this is a no-op.
/// Resume the retained captured-finalize operation for `file` once, on demand.
///
/// `#capturedresumeunowned`: the captured-finalize resume is edge-triggered and
/// its only drivers are the supervisor idle watch and the Codex `Stop` hook.
/// With neither running, a `response_captured` cycle waits for an edge that can
/// never arrive while every retained-write guard reports the deferral — the
/// document has no next move at all. `retained_write_remedy` names this command
/// for exactly that state, so this must run the SAME durable capture rather
/// than capturing a new response or electing a disk write.
fn run_resume_capture(file: &Path) -> anyhow::Result<()> {
    let Some(key) = agent_doc_repair_command_io::captured_finalize_resume_key(file)? else {
        anyhow::bail!(
            "{} has no identity-proven retained captured-finalize operation to resume; the retained intent was not changed. Do not retry this command, re-send the response, commit, or force disk",
            file.display()
        );
    };
    eprintln!(
        "[repair] resuming captured finalize for {} (cycle={} capture={})",
        file.display(),
        key.cycle_id,
        key.capture_id,
    );
    report_resume_capture_outcome(
        file,
        agent_doc_repair_command_io::resume_captured_finalize(file, &key),
    )
}

fn run_resume_retained_write(
    file: &Path,
    key: &agent_doc_document_realtime_io::RetainedWriteResumeKey,
) -> anyhow::Result<()> {
    let outcome = agent_doc_document_realtime_io::resume_retained_write_through_authority(file, key)
        .with_context(|| format!(
            "retained write {} was not changed. If structural validation makes this target unreplayable, preserve its exact bytes first with `agent-doc repair {} --export-retained-write <NEW_PATH> --intent-id {} --target-hash {}`; abandonment is a separate explicit data-loss operation",
            key.intent_id,
            file.display(),
            key.intent_id,
            key.target_hash,
        ))?;
    match outcome {
        agent_doc_document_realtime_io::RetainedWriteResumeOutcome::Applied => {
            eprintln!(
                "[repair] retained write {} replayed through editor authority for {}; rerun `agent-doc session-check {}`",
                key.intent_id,
                file.display(),
                file.display(),
            );
            Ok(())
        }
        agent_doc_document_realtime_io::RetainedWriteResumeOutcome::WaitingForEditor => {
            anyhow::bail!(
                "retained write {} remains durable but editor delivery/save has not converged; do not re-send the response or force disk",
                key.intent_id
            )
        }
        agent_doc_document_realtime_io::RetainedWriteResumeOutcome::Superseded => {
            anyhow::bail!(
                "retained write identity {} / {} no longer matches; nothing was replayed",
                key.intent_id,
                key.target_hash,
            )
        }
    }
}

fn run_export_retained_write(
    file: &Path,
    key: &agent_doc_document_realtime_io::RetainedWriteResumeKey,
    destination: &Path,
) -> anyhow::Result<()> {
    let target = agent_doc_document_realtime_io::retained_write_target_if_matches(file, key)?
        .context("retained write identity no longer matches; nothing was exported")?;
    use std::io::Write as _;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .with_context(|| {
            format!(
                "create retained-write export {} (destination must not already exist)",
                destination.display()
            )
        })?;
    output
        .write_all(target.as_bytes())
        .with_context(|| format!("write retained target to {}", destination.display()))?;
    output.sync_all()?;
    eprintln!(
        "[repair] exported retained target {} / {} to {}; session state was not changed",
        key.intent_id,
        key.target_hash,
        destination.display(),
    );
    Ok(())
}

fn report_resume_capture_outcome(
    file: &Path,
    outcome: agent_doc_repair_command_io::CapturedFinalizeResumeOutcome,
) -> anyhow::Result<()> {
    match outcome {
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed {
            repair_outcome,
        } => {
            eprintln!(
                "[repair] captured finalize committed for {} ({repair_outcome})",
                file.display()
            );
            Ok(())
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::ClosedIgnoredPath => {
            eprintln!(
                "[repair] captured finalize for {} closed without a git commit: the document is ignored by .gitignore (cycle closed as `commit_refused_ignored_path`)",
                file.display()
            );
            Ok(())
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetainedDeliverySettled => {
            eprintln!(
                "[repair] retained captured response delivery settled for {}; rerun `agent-doc session-check {}`",
                file.display(),
                file.display(),
            );
            Ok(())
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded => {
            eprintln!(
                "[repair] captured finalize for {} was superseded by a newer capture; nothing to resume",
                file.display()
            );
            Ok(())
        }
        // The remaining outcomes retain the same durable capture on purpose.
        // Reporting them as failure is what keeps a caller from inventing a
        // recovery that perturbs the capture being awaited.
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::WaitingForSignal { reason } => {
            anyhow::bail!(
                "captured finalize for {} is retained and still waiting: {reason}. The same capture remains durable — do NOT re-send the response or force disk",
                file.display()
            )
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryAt {
            reason,
            retry_at_secs,
        } => {
            anyhow::bail!(
                "captured finalize for {} is retained behind a closeout lease until epoch {retry_at_secs}: {reason}. The supervisor owns that timer edge; do NOT re-send the response or force disk",
                file.display(),
            )
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryableEffect { reason } => {
            anyhow::bail!(
                "captured finalize for {} failed transiently: {reason}. The same capture remains durable; rerun `agent-doc repair --resume-capture {}` once the controller/editor is reachable",
                file.display(),
                file.display()
            )
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::NeedsOperator { reason } => {
            anyhow::bail!(
                "captured finalize for {} needs operator resolution: {reason}",
                file.display()
            )
        }
        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Unlandable {
            reason,
            recovery,
        } => {
            anyhow::bail!("{reason} Recovery: `{recovery}`")
        }
    }
}

/// Repair component structure damaged in the live editor
/// buffer, through editor authority, or fail closed with the exact span.
fn run_restore_structure(file: &Path, apply: bool) -> anyhow::Result<()> {
    use agent_doc_repair_command_io::structure::StructureRestoreOutcome;
    match agent_doc_repair_command_io::structure::restore_document_structure(file, apply)? {
        StructureRestoreOutcome::Sound => {
            eprintln!(
                "[repair] {} structure is sound — nothing to repair",
                file.display()
            );
        }
        StructureRestoreOutcome::Planned { repairs } => {
            eprintln!(
                "[repair] dry run: {} structure repair(s) planned for {}; nothing was written",
                repairs.len(),
                file.display()
            );
            for repair in &repairs {
                eprintln!("[repair]   {}", repair.describe());
            }
        }
        StructureRestoreOutcome::Applied {
            repairs,
            before_hash,
            after_hash,
        } => {
            eprintln!(
                "[repair] applied {} structure repair(s) to {} through editor authority ({before_hash} -> {after_hash})",
                repairs.len(),
                file.display()
            );
            for repair in &repairs {
                eprintln!("[repair]   {}", repair.describe());
            }
        }
    }
    Ok(())
}

/// GH 90: re-capture a deterministically unlandable response with its
/// component-marker text escaped, then land it through the normal closeout.
fn run_requote_unlandable_capture(file: &Path) -> anyhow::Result<()> {
    eprintln!(
        "[repair] re-capturing the unlandable captured response for {} with its component-marker text escaped",
        file.display()
    );
    let outcome = agent_doc_repair_command_io::requote_unlandable_capture(file)?;
    report_resume_capture_outcome(file, outcome)
}

/// The `debug.log` directory for a process whose working directory is `cwd`:
/// `<root>/.agent-doc/logs` of the nearest project root, resolved through the
/// ceiling-aware [`agent_doc_fs::find_project_root`] (`#tracingrootceiling`).
///
/// The old walk climbed from the cwd with no limit to the first ancestor that
/// already had a `.agent-doc/logs/` directory. It ignored
/// `AGENT_DOC_ROOT_CEILING_DIRECTORIES`, so a test process wrote the operator's
/// `~/.agent-doc/logs/debug.log.<date>`, and a nested project without `logs/`
/// yet logged into an outer project. The nearest root now owns the log, and
/// its `logs/` is created like `ops.log` creates it. Process-level diagnostics
/// outside projects use the user state directory unless discovery is bounded.
fn tracing_log_dir(cwd: &Path) -> Option<PathBuf> {
    let logs = agent_doc_fs::find_project_root(cwd)
        .map(|root| root.join(".agent-doc/logs"))
        .or_else(agent_doc_fs::user_log_directory)?;
    std::fs::create_dir_all(&logs).ok()?;
    Some(logs)
}

fn init_tracing() {
    let filter = match std::env::var("AGENT_DOC_LOG") {
        Ok(val) => val,
        Err(_) => return, // No logging configured — zero overhead
    };

    let Some(log_dir) = std::env::current_dir()
        .ok()
        .and_then(|cwd| tracing_log_dir(&cwd))
    else {
        eprintln!(
            "[tracing] AGENT_DOC_LOG set but neither a project root (within any {}) nor a user state log directory is available — logging disabled",
            agent_doc_fs::ROOT_CEILING_ENV
        );
        return;
    };

    let file_appender = tracing_appender::rolling::daily(&log_dir, "debug.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    // Leak the guard so it lives for the program lifetime
    std::mem::forget(_guard);

    use tracing_subscriber::EnvFilter;
    let env_filter = EnvFilter::try_new(&filter).unwrap_or_else(|_| EnvFilter::new("debug"));

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(true)
        .init();

    tracing::debug!("agent-doc tracing initialized (filter: {})", filter);
}

/// Project a subagent-end quota block and print the pool refill.
///
/// The ledger write already happened inside the hook. A projection failure
/// still leaves the attempt `QuotaBlocked`; the hook has already allowed the
/// stop.
fn announce_subagent_quota(
    applied: agent_doc_queue_io::worker_quota_autodetect::SubagentQuotaBlockApplied,
) {
    if let Err(err) = print_worker_quota_blocked(&applied.file, &applied.claim) {
        eprintln!(
            "[agent-doc] the quota block is recorded for {}; projecting the row failed: {err:#}",
            applied.file.display()
        );
    }
    emit_subagent_pool_refill(
        &applied.file,
        agent_doc_queue::subagent_pool::PoolRefillTrigger::QuotaBlocked,
    );
}

/// `#subagentworkpool`: print the work-pool refill after a trigger command
/// (`report-complete`, `release`, `freeze`). Never fails the trigger.
fn emit_subagent_pool_refill(
    file: &std::path::Path,
    trigger: agent_doc_queue::subagent_pool::PoolRefillTrigger,
) {
    let content = match agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "queue_subagent_pool_refill",
    ) {
        Ok(content) => content,
        Err(err) => {
            eprintln!(
                "[queue] WARNING: could not read {} for the subagent work-pool refill: {err:#}. Run `agent-doc queue pool` before dispatching more work.",
                file.display()
            );
            emit_reported_closeout_midturn(file);
            return;
        }
    };
    if let Some(text) =
        agent_doc_queue_io::subagent_pool::render_pool_refill_or_warn(file, &content, trigger)
    {
        eprintln!("{text}");
    }
    emit_reported_closeout_midturn(file);
}

/// `#reportedmidturn`: a queue trigger's stderr carries ready `☑️` closeouts
/// in the same step as the pool refill. Never fails the trigger.
fn emit_reported_closeout_midturn(file: &std::path::Path) {
    match agent_doc_session_check_io::midturn_steering::reported_closeout_midturn_checkpoint(
        file,
        agent_doc_session_check_io::midturn_steering::CONSUMER_COMMAND,
        true,
    ) {
        Ok(Some(text)) => eprintln!("{text}"),
        Ok(None) => {}
        Err(err) => eprintln!(
            "[agent-doc] reported closeout checkpoint skipped for {}: {err:#}",
            file.display()
        ),
    }
}

fn main() -> ExitCode {
    // `#statedbfdclobber`: record the launcher's descriptors before this
    // process opens any of its own (tracing's debug log, sockets, state.db).
    // `controller serve` later closes only these. It must stay the first
    // statement, because a descriptor opened before it would count as inherited.
    agent_doc_controller_io::inherited_fds::capture_process_entry_fds();
    // GH 92: anchors defined in agent-doc's own Rust comments vouch for a cited
    // id in both coined-id guards (`agent_doc_fs::instruction_surface_anchors`).
    agent_doc_fs::register_source_anchors(include_str!(concat!(
        env!("OUT_DIR"),
        "/source_anchors.txt"
    )));
    // `#tmuxrouterboundedlock`: every registry lock tmux-router takes, its
    // internal ones included, waits at most the configured bound and reports
    // `registry_lock_wait` progress.
    agent_doc_session_registry_io::registry_lock::install_process_registry_lock_wait();
    // `#addressproof`: completion of an address reads the pull request. Tests
    // leave this unset and fail closed unless they install an observation.
    agent_doc_queue_io::address_effect::enable_github_observation();
    match try_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // A completed `doctor` diagnosis or `autofix` run whose outcome is
            // not `ok`. The report is already printed; the outcome is the exit
            // status, with no `Error:` report and no dogfood fix prompt.
            if let Some(status) = agent_doc_workflow_io::doctor::workflow_doctor_exit_status(&err) {
                return ExitCode::from(status);
            }
            if let Some(deferral) =
                agent_doc_write_converge_io::retained_cli_write::retained_cli_write_deferral(&err)
            {
                return report_retained_cli_write_deferral(deferral);
            }
            if let Some(pending) =
                agent_doc_cycle_state_io::post_commit_error::retained_closeout_pending(&err)
            {
                return report_retained_closeout_pending(pending);
            }
            print_terminal_error_report(&err);
            ExitCode::FAILURE
        }
    }
}

/// `#binaryownedcli`: a durable, retained CLI write whose delivery did not
/// converge within the bounded wait. It is reported as a deferral — distinct
/// exit status, no `Error:` prefix, no dogfood fix prompt — because nothing
/// failed and nothing must be retried.
fn report_retained_cli_write_deferral(
    deferral: &agent_doc_write_converge_io::retained_cli_write::RetainedCliWriteDeferred,
) -> ExitCode {
    let mut stderr = std::io::stderr().lock();
    let _ = write_terminal_error_report(&mut stderr, &render_retained_cli_write_deferral(deferral));
    ExitCode::from(
        agent_doc_write_converge_io::retained_cli_write::RETAINED_CLI_WRITE_DEFERRED_EXIT_CODE,
    )
}

fn render_retained_cli_write_deferral(
    deferral: &agent_doc_write_converge_io::retained_cli_write::RetainedCliWriteDeferred,
) -> String {
    format!(
        "[agent-doc] deferred (exit {}): {deferral}",
        agent_doc_write_converge_io::retained_cli_write::RETAINED_CLI_WRITE_DEFERRED_EXIT_CODE
    )
}

/// `#respondfalseerror`: a captured `respond` closeout retained for the
/// closeout worker is reported like a retained CLI write — the distinct
/// deferred status, no `Error:` prefix, no dogfood fix prompt.
fn report_retained_closeout_pending(
    pending: &agent_doc_cycle_state_io::post_commit_error::RetainedCloseoutPending,
) -> ExitCode {
    let mut stderr = std::io::stderr().lock();
    let _ = write_terminal_error_report(
        &mut stderr,
        &format!(
            "[agent-doc] deferred (exit {}): {pending}",
            agent_doc_write_converge_io::retained_cli_write::RETAINED_CLI_WRITE_DEFERRED_EXIT_CODE
        ),
    );
    ExitCode::from(
        agent_doc_write_converge_io::retained_cli_write::RETAINED_CLI_WRITE_DEFERRED_EXIT_CODE,
    )
}

/// Whether a `respond` closeout refusal leaves this command's durably captured
/// response to the retained closeout worker rather than failing the turn.
///
/// `#respondfalseerror` recognized only the controller's
/// await-live-projection commit refusal. `#respondfalsefail` (2026-11-23,
/// agent-doc-bugs.md, cycles 1795452708625 and 1795453377524): two more
/// refusals landed AFTER the response was durably captured and delivered, and
/// each exited 1 with the dogfood fix prompt, inviting a duplicate re-send:
///
/// - a retained write whose live replica had not acknowledged it yet
///   (`retained=delivery_projection_pending`), raised by the commit's
///   recap-settle write — the authority holds the write and it converges on
///   its own;
/// - the editor receipt diverging from controller canonical, where the
///   retained canonical projection (which carries the captured response)
///   stays authoritative.
///
/// Both are the same shape as the controller refusal: the captured response is
/// durable and the closeout worker owns the rest. The caller still requires a
/// durable capture opened by this command and a serving driver, so an unowned
/// capture keeps its original failure and remedy.
fn closeout_refusal_retains_captured_response(err: &anyhow::Error) -> bool {
    if agent_doc_controller_io::project_controller::controller_commit_refusal_awaits_projection(err)
    {
        return true;
    }
    let rendered = format!("{err:#}");
    agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&rendered)
        || (rendered.contains(agent_doc_ipc_protocol::EDITOR_RECEIPT_DIVERGENCE_REFUSAL)
            && rendered.contains("retained canonical projection remains authoritative"))
}

/// Whether a retained capture has a worker that will close it: a durable
/// active capture plus a supervisor idle watch to re-drive it. Without the
/// supervisor nothing resumes it (`#capturedresumeunowned`), so the original
/// failure stands and its remedy (`repair --resume-capture`) applies. A
/// route-owned and an operator-started supervisor both drive it
/// (`#supervisorpidoperatorstarted`).
fn retained_closeout_has_driver(file: &Path) -> bool {
    let captured = agent_doc_capture_io::load_active(file)
        .ok()
        .flatten()
        .is_some();
    captured && agent_doc_supervisor_io::process::serving_supervisor_pid_for_doc(file).is_some()
}

/// Follow the controller's closeout projection until the retained worker
/// commits `cycle_id`, bounded by the retained-write wait. Committed → `Ok`
/// (exit 0); still open → [`RetainedCloseoutPending`]. This command's own
/// closeout lease has already been released, so the worker can claim it.
fn await_retained_closeout_commit(
    file: &Path,
    cycle_id: &str,
    refusal: anyhow::Error,
) -> anyhow::Result<()> {
    let wait =
        agent_doc_write_converge_io::retained_cli_write::configured_retained_cli_write_wait();
    let started = std::time::Instant::now();
    let deadline = started + wait;
    let committed = loop {
        let state = agent_doc_cycle_state_io::load(file).ok().flatten();
        match state.as_ref() {
            Some(state) if state.cycle_id == cycle_id && state.phase.is_open() => {}
            Some(state) => {
                break state.cycle_id == cycle_id
                    && state.phase == agent_doc_turn::CyclePhase::Committed;
            }
            None => break false,
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break false;
        }
        // The controller returns on the cycle's terminal edge or an owner
        // change. Between the respond lease releasing and the worker claiming,
        // there is no owner and it returns at once, so any early return (or
        // an unavailable edge) pauses before the cycle state is read again.
        let progressed =
            agent_doc_controller_io::project_controller::await_closeout_cycle_progress_for_file(
                file, cycle_id, remaining,
            );
        if !matches!(
            progressed,
            Ok(agent_doc_controller_io::project_controller::CloseoutCycleWaitOutcome::TimedOut)
        ) {
            std::thread::sleep(remaining.min(Duration::from_millis(250)));
        }
    };
    let waited_ms = started.elapsed().as_millis();
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "respond_retained_closeout_awaited file={} cycle_id={} committed={} waited_ms={} wait_bound_ms={} (#respondfalseerror)",
            file.display(),
            cycle_id,
            committed,
            waited_ms,
            wait.as_millis(),
        ),
    );
    if committed {
        eprintln!(
            "[respond] cycle `{cycle_id}` was retained for the closeout worker while the controller's derived state projection activated; the worker committed it after {waited_ms}ms. The response is durable: do NOT re-answer or resubmit it (#respondfalseerror)."
        );
        return Ok(());
    }
    Err(anyhow::Error::new(
        agent_doc_cycle_state_io::post_commit_error::RetainedCloseoutPending {
            file: file.display().to_string(),
            cycle_id: cycle_id.to_string(),
            waited_ms,
            refusal: format!("{refusal:#}"),
        },
    ))
}

/// A usage error with its own specific remedy (e.g. a `queue claim --item`
/// that names no live head). It is not an Agent Doc turn failure, so the
/// generic dogfood "did not complete this turn" notice must not bury it.
fn is_operator_usage_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<agent_doc_queue::queue_claim::QueueClaimMiss>()
            || cause.is::<agent_doc_queue::queue_claim::QueueClaimRefreshRefused>()
            || cause.is::<agent_doc_queue::queue_claim::QueueClaimStartRefused>()
            || cause.is::<agent_doc_queue::queue_claim::QueueClaimTransitionRefused>()
            || cause.is::<read::UnknownReadComponent>()
    })
}

/// Print a cross-harness resume, or refuse a conversation id (`#crossagenthandoff`).
fn print_cross_harness_resume(
    file: &std::path::Path,
    decision: agent_doc_queue_io::cross_harness_handoff::StoredResume,
) -> anyhow::Result<()> {
    use agent_doc_queue_io::cross_harness_handoff::StoredResume;
    match decision {
        StoredResume::Recovered {
            worktree,
            branch,
            head,
            record,
        } => {
            println!(
                "session: {}\ndocument: {}\nitem: {}\nowner: {}\ngeneration: {}\nworker: {}\nworktree: {worktree}\nbranch: {branch}\nhead: {head}",
                record.key.session_id,
                record.key.document_path,
                record.key.item,
                record.key.owner,
                record.key.generation,
                record.key.worker_id,
            );
            Ok(())
        }
        StoredResume::Incomplete { missing, record } => {
            anyhow::bail!(
                "handoff for worker {} generation {} is missing {}",
                record.key.worker_id,
                record.key.generation,
                missing.join(", "),
            )
        }
        StoredResume::Missing => {
            anyhow::bail!("no handoff recorded for {}", file.display())
        }
        StoredResume::ConversationRefused {
            harness,
            conversation_id,
            others,
        } => {
            let mut detail = format!(
                "a {harness} conversation id does not continue another harness's worker. conversation {conversation_id} is not a resume key."
            );
            for record in others {
                detail.push_str(&format!(
                    "\nworker {} harness {} owner {} generation {} item {:?}. resume with agent-doc queue resume {} --item {:?} --owner {} --generation {} --worker {}",
                    record.key.worker_id,
                    record.worker_harness.as_deref().unwrap_or("unknown"),
                    record.key.owner,
                    record.key.generation,
                    record.key.item,
                    file.display(),
                    record.key.item,
                    record.key.owner,
                    record.key.generation,
                    record.key.worker_id,
                ));
            }
            anyhow::bail!(detail)
        }
    }
}

/// Project a quota-blocked attempt onto its row and hand the coordinator its
/// exact next step (`#harnessquotaexhausted`).
fn print_worker_quota_blocked(
    file: &std::path::Path,
    claim: &agent_doc_queue::queue_claim::QueueClaim,
) -> anyhow::Result<()> {
    let queue_effects = CliQueueCommandEffects;
    agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
        &queue_effects,
        file,
        &claim.item_text,
        false,
    )?;
    // `#blockerfront`: the ⛔ row is not the response. Write the blocker first
    // into the exchange and under the row after the marker is on the document
    // the projection just published.
    queue_completion_feedback::publish_quota_blocked_response(file, claim)?;
    eprintln!(
        "[queue] worker {} ({}) {}",
        claim.owner,
        agent_doc_queue::worker_quota::WORKER_QUOTA_EXHAUSTED_REASON,
        agent_doc_queue::worker_quota::quota_blocked_next_step(&file.display().to_string(), claim,),
    );
    Ok(())
}

fn print_terminal_error_report(err: &anyhow::Error) {
    let mut report = format!("Error: {err:?}");
    let diagnostic = format!("{err:#}");
    if !is_operator_usage_error(err)
        // `#steerinterruptexit`: pending operator steering is not a defect.
        && agent_doc_workflow::preflight_policy::is_dogfood_terminal_issue(&diagnostic)
        && let Some(file) = dogfood_document_argument()
        && let Some((prompt, document_id, custom_prompt)) =
            dogfood_terminal_issue_prompt(&file, &diagnostic)
    {
        report.push('\n');
        report.push_str(&prompt);
        agent_doc_ops_log_io::log_op(
            &file,
            &format!(
                "dogfood_terminal_issue_notified file={} class={} document_id={} custom_prompt={}",
                file.display(),
                agent_doc_workflow::preflight_policy::dogfood_terminal_issue_class(&diagnostic),
                document_id,
                custom_prompt,
            ),
        );
    }
    let mut stderr = std::io::stderr().lock();
    let _ = write_terminal_error_report(&mut stderr, &report);
}

fn dogfood_terminal_issue_prompt(file: &Path, diagnostic: &str) -> Option<(String, String, bool)> {
    agent_doc_controller_io::project_controller::dogfood_agent_doc_crate_root(file)?;
    let document_id = agent_doc_hash::document_id_for_path(file);
    let custom_action = dogfood_cmd::resolve(file)
        .ok()
        .and_then(|policy| policy.prompt);
    let prompt =
        agent_doc_workflow::preflight_policy::format_dogfood_terminal_issue_prompt_with_action(
            &document_id,
            diagnostic,
            custom_action.as_deref(),
        );
    Some((prompt, document_id, custom_action.is_some()))
}

fn dogfood_document_argument() -> Option<PathBuf> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .find(|argument| {
            argument
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
                && argument.is_file()
        })
        .map(|file| file.canonicalize().unwrap_or(file))
}

fn write_terminal_error_report(writer: &mut impl Write, report: &str) -> std::io::Result<()> {
    let report = report.trim_end_matches(&['\r', '\n'][..]);
    for line in report.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\r\n")?;
    }
    writer.flush()
}

/// Whether a command runs the command-entry stale-supervisor probe
/// (`recycle_stale_supervisor_for_command`).
///
/// `#startupcriticalpath`: not for `tmux start` / `tmux ensure`. The editor
/// waits on them, and their answer (the document's pane, reuse or cold start)
/// does not depend on the supervisor's binary freshness. The probe is a socket
/// round-trip of up to 250 ms plus, for a stale owner, a recycle-request write
/// through the controller, and it only duplicated evaluations that already run
/// on the edges right after a bootstrap, each in its own lifecycle scope and
/// each leaving a receipt:
///
/// - the supervisor's own idle watch refreshes its binary-freshness projection
///   and recycles itself at a safe boundary
///   (`supervisor_binary_stale_self_recycled`);
/// - the layout publication the editor makes for its visible columns next
///   checks every column's supervisor (`pane_supervisor_freshness`) and asks
///   the controller to replace a stale idle one
///   (`controller_replacement_requested:...:receipt=`);
/// - every turn stage re-checks before it writes
///   (`recycle_stale_supervisor_for_turn_stage`).
fn command_entry_supervisor_probe_applies(command: &Commands) -> bool {
    !matches!(
        command,
        Commands::Tmux { .. } | Commands::SessionCheck { .. }
    )
}

fn run_session_export(
    file: Option<PathBuf>,
    output: Option<PathBuf>,
    force: bool,
    check: Option<PathBuf>,
) -> anyhow::Result<()> {
    if let Some(package) = check {
        let manifest = agent_doc_session_export_io::check_session_export(&package)?;
        println!(
            "session export ok: {} files, document {}",
            manifest.files.len(),
            manifest.document
        );
        return Ok(());
    }
    let file = file.context("export requires a session document, or --check DIR")?;
    let output = match output {
        Some(path) => path,
        None => agent_doc_session_export_io::default_output_directory(&file)?,
    };
    let receipt =
        agent_doc_session_export_io::export_session(&agent_doc_session_export_io::ExportRequest {
            document: file,
            output,
            force,
        })?;
    println!(
        "exported {} files to {}",
        receipt.manifest.files.len(),
        receipt.output.display()
    );
    println!("document: {}", receipt.manifest.document);
    println!("{}", receipt.manifest.open);
    if receipt.inside_source_tree {
        eprintln!(
            "note: the export directory is inside the source tree; send the directory, do not commit it as the handoff"
        );
    }
    Ok(())
}

fn try_main() -> anyhow::Result<()> {
    // `#supresilience` — crash resilience before any output (SIGPIPE reset + panic hook).
    crash_resilience::install();
    // `#managedlistnodrift`: every `agent:active` render in this process reads
    // durable lifecycle state, never the queue markers it would read back.
    agent_doc_work_projection::active_lifecycle::install_loader(
        agent_doc_queue_io::active_lifecycle::load,
    );
    // `#reexecptybridge` (GH #270): a supervisor `execve` hot-reload hands this
    // image a live harness child's PTY master. Service it before anything that
    // can wait on `state.db` (the CLI-entry freshness probe below, config, start
    // admission); otherwise the pane freezes for every 30 s busy-timeout step.
    // `run_with_reap_policy_resume_and_harness` stops it at adoption.
    #[cfg(unix)]
    agent_doc_supervisor_process::reexec_bridge::start_early_reexec_pty_bridge_from_env(
        std::env::args_os()
            .nth(1)
            .as_deref()
            .and_then(|arg| arg.to_str()),
    );
    // Initialize structured logging via AGENT_DOC_LOG env var.
    // Examples: AGENT_DOC_LOG=debug, AGENT_DOC_LOG=agent_doc::preflight=debug
    // When set, logs to .agent-doc/logs/debug.log (auto-rotated).
    // When unset, no file logging (zero overhead).
    init_tracing();

    // `#orchver` — stamp the real top-level binary version into controller/supervisor
    // identities so the stale-binary warning reports the installed executable version.
    agent_doc_controller_io::project_controller::set_binary_version(env!("CARGO_PKG_VERSION"));
    // `#ipcverhandshake` — use the same build-scoped identity in the CLI and
    // native library so cross-process skew is proven on the wire before any
    // editor intent is admitted. The identity is a digest of the workspace
    // sources, not a build clock: a rejection has to mean "different code", and
    // a timestamp proved neither direction of that (`agent-doc-hash`'s
    // `source_digest`, `formal/tla/IpcBuildIdentity.tla`).
    agent_doc_ipc_io::set_local_build_id(concat!(
        env!("CARGO_PKG_VERSION"),
        "+",
        env!("AGENT_DOC_BUILD_ID")
    ))?;
    agent_doc_controller_io::project_controller::install_runtime_effects(
        &PROJECT_CONTROLLER_RUNTIME_EFFECTS,
    );
    agent_doc_sync_io::install_runtime_effects(&SYNC_RUNTIME_EFFECTS);
    agent_doc_compact_io::install_runtime_effects(&COMPACT_RUNTIME_EFFECTS);

    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let pending_alias_used = deprecated_pending_alias_used(&raw_args);
    reject_plain_shell_bare_file_invocation(&raw_args)?;
    let cli = Cli::parse_from(rewrite_bare_file_invocation(raw_args));

    // `#buildconcurrencygate`: a build gate is not a document command. It skips
    // the upgrade check, config, and supervisor probe, and exits with the
    // gated command's status.
    if let Commands::BuildSlot {
        slots,
        dir,
        nice,
        command,
    } = cli.command
    {
        let code = agent_doc_queue_io::build_slot::run(
            agent_doc_queue_io::build_slot::BuildSlotOptions {
                slots,
                dir,
                nice,
                command,
            },
        )?;
        std::process::exit(code);
    }

    // Packaging a session must not probe the live supervisor, warn about
    // upgrades, or load project config. The package is a copy of files.
    if let Commands::Export {
        file,
        output,
        force,
        check,
    } = cli.command
    {
        return run_session_export(file, output, force, check);
    }

    // A document-scoped command is also a cheap freshness observation. The
    // supervisor's `pid` response refreshes its process-scoped Lazily projection;
    // a proven-stale owner is marked for the existing safe-boundary recycle.
    let document_argument = dogfood_document_argument();
    // `#starttimeoutload`: an editor running a bootstrap command with
    // `AGENT_DOC_PROGRESS=1` sees each phase, so a slow phase extends its wait
    // and a timeout names where the command was. `#startupcriticalpath`: the
    // editor bootstrap commands skip this probe; see
    // [`command_entry_supervisor_probe_applies`].
    if command_entry_supervisor_probe_applies(&cli.command)
        && let Some(file) = document_argument.as_deref()
        && let Some(message) = {
            agent_doc_start_io::report_progress_phase("supervisor_freshness_probe");
            agent_doc_controller_io::project_controller::recycle_stale_supervisor_for_command(
                file,
                "cli_command_entry",
            )
        }
    {
        eprintln!("[agent-doc] {message}");
        // GH #235: session-check's report must not print this supervisor again.
        agent_doc_controller_io::project_controller::note_stale_supervisor_warning_shown(&message);
    }

    // `lib-path` is a machine-only bootstrap query. Neither stream may carry
    // an unrelated upgrade notice (including when called by an older editor).
    //
    // `tmux start`/`tmux ensure` are editor bootstrap commands run under the
    // editor's bound (`#starttimeoutload`). With an expired version cache the
    // check is a GitHub request with a 10 s timeout, by itself enough to blow
    // that bound, and the editor shows their stderr only on failure.
    if !matches!(
        cli.command,
        Commands::Upgrade { .. }
            | Commands::LibPath
            | Commands::Version { .. }
            | Commands::Tmux { .. }
    ) {
        upgrade::warn_if_outdated();
    }

    if pending_alias_used && matches!(cli.command, Commands::Backlog { .. }) {
        eprintln!(
            "[deprecation] `agent-doc pending` is deprecated — use `agent-doc backlog` instead"
        );
    }

    agent_doc_start_io::report_progress_phase("config");
    let global_config = agent_doc_config::load()?;
    let project_config = match document_argument {
        Some(file) => agent_doc_project_config_io::load_project_for_doc(&file),
        None => agent_doc_project_config_io::load_project(),
    };
    let config =
        agent_doc_project_config_io::apply_project_defaults(global_config, &project_config);
    agent_doc_frontmatter::frontmatter::install_queue_icon_config(&config.queue_icons)?;

    // `#binaryownedcli`: standalone tracked-work and queue mutations are
    // binary-owned CLI writes. A write the editor authority retained while its
    // delivery projection converges blocks (bounded, on the convergence edge)
    // and exits 0, or exits with the distinct deferred status — never as a
    // failure with a dogfood fix prompt. The response/closeout path keeps its
    // own retained-capture semantics, so it does not install this policy.
    let _binary_owned_cli_write = matches!(
        cli.command,
        Commands::Backlog { .. }
            | Commands::Icebox { .. }
            | Commands::Review { .. }
            | Commands::Queue { .. }
            | Commands::Component { .. }
            | Commands::Status { .. }
            | Commands::Place { .. }
    )
    .then(|| {
        agent_doc_write_converge_io::retained_cli_write::enter_binary_owned_cli_write(
            agent_doc_write_converge_io::retained_cli_write::configured_retained_cli_write_wait(),
        )
    });

    // `#backlogiceboxreview`: a standalone tracked-work mutation is an agent
    // edit. Each landed write advances the session baseline by its own
    // structural delta, so the next preflight neither labels it `[user+]` nor
    // absorbs concurrent operator edits. `queue` commands keep their own
    // snapshot steps; the response/closeout commit owns the baseline there.
    let _agent_write_baseline_attribution = matches!(
        cli.command,
        Commands::Backlog { .. } | Commands::Icebox { .. } | Commands::Review { .. }
    )
    .then(agent_doc_element_backlog_io::enter_agent_write_baseline_attribution);
    // dogfood `maintlockhold`: a `queue` mutation waits behind progressing background
    // maintenance instead of failing with `queue mutation deferred`.
    let _operator_queue_wait = matches!(
        cli.command,
        Commands::Queue { .. } | Commands::Component { .. }
    )
    .then(agent_doc_queue_io::queue_edit_owner::OperatorMutationWaitScope::enter);

    match cli.command {
        Commands::Env { json } => env_cmd::run(json),
        Commands::Tmux { action } => match action {
            TmuxAction::Start { file, client_id } => tmux_cmd::start(&file, client_id.as_deref()),
            TmuxAction::Ensure {
                file,
                session,
                json,
                ide_terminal,
                client_id,
            } => tmux_cmd::ensure(
                &file,
                session.as_deref(),
                json,
                ide_terminal,
                client_id.as_deref(),
            ),
            TmuxAction::RestoreSocket => tmux_cmd::restore_socket(),
        },
        Commands::Run {
            file,
            branch,
            agent,
            model,
            dry_run,
            no_git,
            force_disk,
        } => agent_doc_run_io::run(
            &agent_doc_run_runtime_io::DIRECT_RUN_EFFECTS,
            &file,
            branch,
            agent.as_deref(),
            model.as_deref(),
            dry_run,
            no_git,
            force_disk,
            &config,
        ),
        Commands::Architecture { action } => match action {
            ArchitectureAction::Resolve { session } => {
                agent_doc_run_io::architecture::preview(&session)
            }
            ArchitectureAction::Impact { file, id } => {
                agent_doc_run_io::architecture::impact(&file, &id)
            }
            ArchitectureAction::Apply {
                session,
                revision,
                body_file,
            } => {
                let body = std::fs::read_to_string(&body_file)
                    .with_context(|| format!("read architecture body {}", body_file.display()))?;
                agent_doc_run_io::architecture::apply(&session, &revision, &body)
            }
        },
        Commands::History { file, restore } => match restore {
            Some(commit) => history::restore(&file, &commit),
            None => history::list(&file),
        },
        Commands::Decision { action } => run_decision_action(action),
        Commands::Requirements { action } => action.run(),
        Commands::Log { file } => history::log(&file),
        Commands::Ops { action } => match action {
            OpsAction::Summary {
                project_root,
                limit,
                json,
            } => ops_report::run_summary(project_root.as_deref(), limit, json),
            OpsAction::SubmitProfile {
                project_root,
                since,
                json,
            } => ops_report::run_submit_profile(project_root.as_deref(), since.as_deref(), json),
            OpsAction::Diagnose {
                project_root,
                file,
                cycle_id,
                patch_id,
                session_id,
                limit,
                json,
            } => ops_report::run_diagnose(
                project_root.as_deref(),
                file.as_deref(),
                cycle_id.as_deref(),
                patch_id.as_deref(),
                session_id.as_deref(),
                limit,
                json,
            ),
        },
        Commands::Dogfood { action } => match action {
            DogfoodAction::Policy { file, json } => dogfood_cmd::run(&file, json),
            DogfoodAction::Set {
                file,
                path,
                auto,
                prompt,
            } => dogfood_cmd::set(&file, path.as_deref(), auto, prompt.as_deref()),
        },
        Commands::VerifyOpCapture {
            file,
            expect_cafe_demo,
        } => op_capture_verify::run(&file, expect_cafe_demo),
        Commands::VerifyCapturedSpliceRecovery { file } => captured_splice_verify::run(&file),
        Commands::VerifyHarnessSwitch {
            file,
            expect_switches,
        } => harness_switch_verify::run(&file, expect_switches),
        Commands::Show {
            file,
            back,
            at,
            tag,
        } => history::show(&file, back, at, tag.as_deref()),
        Commands::Init {
            file,
            title,
            agent,
            mode,
            artifact,
        } => init::run(
            file.as_deref(),
            title.as_deref(),
            agent.as_deref(),
            mode.as_deref(),
            &artifact,
            &config,
        ),
        Commands::Artifact { action } => match action {
            ArtifactAction::Bind { session, artifacts } => {
                init::bind_artifacts_live(&session, &artifacts)
            }
            ArtifactAction::Unbind { session, artifacts } => {
                init::unbind_artifacts_live(&session, &artifacts)
            }
        },
        Commands::InitSession {
            file,
            title,
            position,
        } => match init::prepare_editor_session(&file, title.as_deref(), None, &config)? {
            init::SessionPreparation::Existing => agent_doc_claim_io::run(
                &file,
                ClaimOptions {
                    position: position.as_deref(),
                    ..ClaimOptions::default()
                },
                &CliClaimRuntimeEffects,
            ),
            init::SessionPreparation::Initialized => {
                let resume = Some(agent_doc_harness::ResumeRequest::Latest);
                let reap_policy = agent_doc_supervisor::route_owned::RouteOwnedReapPolicy::Auto;
                let purpose = agent_doc_supervisor::route_owned::RouteOwnedStartPurpose::Dispatch;
                if agent_doc_start_io::bootstrap_start_inside_tmux_if_needed_with_purpose(
                    &file,
                    false,
                    false,
                    reap_policy,
                    purpose,
                    resume.as_ref(),
                    None,
                )?
                .is_some()
                {
                    Ok(())
                } else {
                    agent_doc_start_runtime_io::run_with_reap_policy_resume_and_harness(
                        &file,
                        false,
                        false,
                        reap_policy,
                        resume,
                        None,
                        purpose,
                    )
                }
            }
        },
        Commands::Install {
            editor,
            skip_prereqs,
            skip_plugins,
        } => install::run(editor.as_deref(), skip_prereqs, skip_plugins),
        Commands::Diff {
            file,
            wait,
            from,
            to,
        } => {
            if let Some(from_ref) = from {
                let to_ref = to.as_deref().unwrap_or("HEAD");
                history::git_diff(&file, &from_ref, to_ref)
            } else {
                agent_doc_diff_io::run(
                    &agent_doc_snapshot_io::DiffBaselineStore::new(agent_doc_ops_log_io::log_op),
                    &file,
                    wait,
                )
            }
        }
        Commands::Exchange { action } => match action {
            ExchangeAction::List { file } => exchange::list(&file),
            ExchangeAction::Remove { file, id } => exchange::remove(&file, &id),
            ExchangeAction::AddResponse { file, header } => exchange::add_response(&file, &header),
            ExchangeAction::AddPrompt { file } => exchange::add_prompt(&file),
            ExchangeAction::Move {
                file,
                id,
                anchor,
                before,
            } => exchange::move_node(&file, &id, &anchor, before),
        },
        Commands::Status { action } => match action {
            StatusAction::Set {
                file,
                text,
                force_disk,
            } => agent_doc_status_io::set_standalone_with_runtime_options(&file, &text, force_disk),
            StatusAction::Repair { file, force_disk } => {
                match agent_doc_status_io::repair_standalone_with_runtime_options(
                    &file, force_disk,
                )? {
                    agent_doc_status_io::StatusRepairOutcome::AlreadyWellFormed => eprintln!(
                        "[status repair] {}: status:sync structure already well-formed; no change",
                        file.display()
                    ),
                    agent_doc_status_io::StatusRepairOutcome::Repaired => eprintln!(
                        "[status repair] {}: folded status:sync into one managed block",
                        file.display()
                    ),
                }
                Ok(())
            }
        },
        Commands::Place { action } => match action {
            PlaceAction::Set {
                file,
                id,
                text,
                force_disk,
            } => agent_doc_status_io::place::set_place(&file, &id, &text, force_disk),
            PlaceAction::Repair { file, force_disk } => {
                match agent_doc_status_io::place::repair_place(&file, force_disk)? {
                    agent_doc_status_io::place::PlaceRepairOutcome::AlreadyWellFormed => {
                        eprintln!(
                            "[place repair] {}: place:out structure already well-formed; no change",
                            file.display()
                        )
                    }
                    agent_doc_status_io::place::PlaceRepairOutcome::Repaired => eprintln!(
                        "[place repair] {}: folded place:out into one block per agent:place",
                        file.display()
                    ),
                }
                Ok(())
            }
        },
        Commands::Reset {
            file,
            from_current,
            preserve_session,
            force_disk,
            absorb_steering,
        } => reset::run_with_steering_policy(
            &file,
            from_current,
            preserve_session,
            force_disk,
            if absorb_steering {
                reset::SteeringPolicy::Absorb
            } else {
                reset::SteeringPolicy::Preserve
            },
        ),
        Commands::Clean { file, archive } => clean::run(&file, archive),
        Commands::AuditDocs { root } => audit_docs::run(root.as_deref()),
        Commands::Checkpoint {
            file,
            restore,
            diff,
        } => agent_doc_git_io::checkpoint::run(&file, restore.as_deref(), diff.as_deref()),
        Commands::Gc {
            root,
            dry_run,
            database_only,
            retired_stores,
        } => {
            if database_only {
                return agent_doc_gc_io::run_database_only(root.as_deref(), dry_run);
            }
            if retired_stores {
                let mode = if dry_run {
                    agent_doc_gc_io::RetiredStoreMode::DryRun
                } else {
                    agent_doc_gc_io::RetiredStoreMode::Remove
                };
                let result = agent_doc_gc_io::run_retired_stores(root.as_deref(), mode)?;
                let failures = result.failure_count();
                if failures > 0 {
                    anyhow::bail!("retired-store cleanup left {failures} entries in place");
                }
                return Ok(());
            }
            let mut effects = CliGcControllerEffects;
            let result = agent_doc_gc_io::run_with_controller_effects(
                root.as_deref(),
                dry_run,
                &mut effects,
                agent_doc_gc_io::GcControllerConfig {
                    stale_starting_after: Duration::from_secs(3600),
                    dead_actor_prune_after:
                        agent_doc_controller_io::project_controller::DEAD_ACTOR_PRUNE_AFTER,
                    stale_preparing_controller_after: agent_doc_controller_io::project_controller::stale_preparing_controller_threshold(),
                },
            )?;
            if dry_run {
                eprintln!(
                    "[gc] Dry run: {} files would be deleted, {} kept",
                    result.deleted, result.skipped
                );
            }
            // Retired stores are deleted only on explicit `--retired-stores`.
            if let Err(error) = agent_doc_gc_io::run_retired_stores(
                root.as_deref(),
                agent_doc_gc_io::RetiredStoreMode::Report,
            ) {
                eprintln!("[gc] warning: retired-store report skipped: {error:#}");
            }
            tmux_cmd::gc_navigation_lanes(root.as_deref(), dry_run)
        }
        Commands::Start {
            file,
            force,
            harness,
            resume,
            fresh,
            route_owned,
            route_owned_reap_policy,
            route_owned_start_purpose,
            client_id,
        } => {
            // Default is resume-if-recorded, matching `restart-supervisor`'s
            // continue-mode default: with no flags at all, still attempt the
            // document's own recorded id (`Latest` looks it up; see
            // `resolve_resume_request`). `--fresh` opts out explicitly.
            let resume = if fresh {
                None
            } else {
                Some(
                    resume.map_or(agent_doc_harness::ResumeRequest::Latest, |id| {
                        let id = id.trim();
                        if id.is_empty() {
                            agent_doc_harness::ResumeRequest::Latest
                        } else {
                            agent_doc_harness::ResumeRequest::Id(id.to_string())
                        }
                    }),
                )
            };
            // `#nestedhookdrift`: the document's own git root (a submodule gets
            // its own file) and its `.agent-doc` root gain any missing agent-doc
            // hook before the harness loads settings. Best-effort, logged.
            skill::reconcile_document_project_hooks(&file, "start");
            if agent_doc_start_io::bootstrap_start_inside_tmux_for_client(
                &file,
                force,
                route_owned,
                route_owned_reap_policy,
                route_owned_start_purpose,
                resume.as_ref(),
                harness.as_deref(),
                client_id.as_deref(),
            )?
            .is_some()
            {
                Ok(())
            } else {
                agent_doc_start_runtime_io::run_with_reap_policy_resume_and_harness(
                    &file,
                    force,
                    route_owned,
                    route_owned_reap_policy,
                    resume,
                    harness,
                    route_owned_start_purpose,
                )
            }
        }
        Commands::Route {
            file,
            dispatch_only,
            plain_trigger,
            pane,
            cols,
            focus: _focus,
            debounce,
            wait_for_ready,
            force_disk,
            client_id,
        } => {
            // `#ideriderindependentnav` P6: the requester's navigation lane.
            let _navigation_client =
                agent_doc_route_io::invocation::NavigationClientGuard::set(client_id.as_deref());
            // NOTE: agent_doc_sync_io::sync::run_layout_only was previously called here after route when
            // --col args were provided. Removed because the JB plugin calls `agent-doc sync`
            // separately with the correct --window arg. Running sync from both route AND
            // the plugin created a double-sync glitch (panes bouncing between stash and
            // agent-doc window). The plugin's sync is authoritative for layout.
            let mode = if dispatch_only {
                agent_doc_route_io::command::RouteMode::DispatchOnly
            } else {
                agent_doc_route_io::command::RouteMode::Managed
            };
            let wait_for_ready =
                wait_for_ready.map(|secs| std::time::Duration::from_secs(secs.min(600)));
            agent_doc_route_io::invocation::run_with_force_disk(
                &file,
                pane.as_deref(),
                debounce,
                &cols,
                mode,
                plain_trigger,
                wait_for_ready,
                force_disk,
                agent_doc_route_io::runtime_effects::route_command_effects(route_repair_closeout),
            )
        }
        Commands::Prompt { file, answer, all } => {
            if all {
                return agent_doc_prompt_io::run_all();
            }
            let file = file.context("FILE required when not using --all")?;
            match answer {
                Some(option) => agent_doc_prompt_io::answer(&file, option),
                None => agent_doc_prompt_io::run(&file),
            }
        }
        Commands::Commit { file } => {
            // `#commitoutsidegit`: outside git there is no HEAD, so "already
            // matches HEAD" would be a false success. Refuse before the absorb
            // and document-only paths create a snapshot or touch the file.
            agent_doc_git_io::status::require_git_repository_for_commit(
                &file,
                "commit",
                &format!("agent-doc commit {}", file.display()),
            )?;
            // `#preflightvisibleabsorb`: the stranded-write remedy names this command,
            // so it must absorb a visible response its closed cycle never committed.
            let did_commit = agent_doc_commit_io::commit_visible_uncommitted_response(&file)?
                || agent_doc_commit_io::commit_document_only_drift(&file)?;
            println!("{}", commit_outcome_message(did_commit, &file));
            Ok(())
        }
        Commands::Dedupe { file } => dedupe_cmd::run(&file),
        Commands::Cancel { file } => {
            match agent_doc_repair_command_io::cancel_preflight_cycle(&file)? {
                agent_doc_turn::repair::CancelOutcome::Abandoned => {
                    println!(
                        "[cancel] abandoned orphaned preflight_started cycle; next dispatch starts fresh"
                    );
                }
                agent_doc_turn::repair::CancelOutcome::NoOpenCycle => {
                    println!("[cancel] no open cycle to reclaim");
                }
                agent_doc_turn::repair::CancelOutcome::Protected => {
                    let state = agent_doc_cycle_state_io::load_with_closeout_projection(&file)?;
                    let reason = match state.as_ref() {
                        Some(state)
                            if state.phase != agent_doc_turn::CyclePhase::PreflightStarted =>
                        {
                            format!(
                                "cycle `{}` is `{}` and is outside cancel's empty `preflight_started` scope; use `agent-doc repair {}` or `agent-doc session-check {}` for captured-response closeout",
                                state.cycle_id,
                                state.phase.as_str(),
                                file.display(),
                                file.display(),
                            )
                        }
                        Some(state)
                            if state.capture_id.is_some() || state.response_sha256.is_some() =>
                        {
                            format!(
                                "cycle `{}` owns a captured response and is outside cancel's empty `preflight_started` scope; use `agent-doc repair {}` or `agent-doc session-check {}`",
                                state.cycle_id,
                                file.display(),
                                file.display(),
                            )
                        }
                        Some(state) => format!(
                            "empty `preflight_started` cycle `{}` remains protected because this command did not prove that its harness run stopped; cancel the harness run first with `agent-doc session cancel-turn {}` (at an idle harness it retires this cycle once the pane shows a stable dispatch-ready prompt, GH #494)",
                            state.cycle_id,
                            file.display(),
                        ),
                        None => "the protected cycle projection could not be reloaded".to_string(),
                    };
                    anyhow::bail!("[cancel] declined: {reason}; cycle left intact");
                }
            }
            Ok(())
        }
        Commands::Claim {
            file,
            position,
            pane,
            window,
            force,
            isolate,
            new_pane,
            client_id,
        } => agent_doc_claim_io::run(
            &file,
            ClaimOptions {
                position: position.as_deref(),
                pane: pane.as_deref(),
                window: window.as_deref(),
                force,
                isolate,
                new_pane,
                client_id: client_id.as_deref(),
            },
            &CliClaimRuntimeEffects,
        ),
        Commands::DrainClaim {
            file,
            owner,
            release,
        } => {
            let file_str = file.to_string_lossy();
            if release {
                agent_doc_queue_io::drain_owner::clear_drain_owner_lease(&file_str);
                println!("released drain-owner lease for {}", file.display());
            } else {
                let pane_authority_scope = agent_doc_state_backbone::DocumentScope::new();
                agent_doc_run_io::pane_execution_authority::require_in(
                    &pane_authority_scope,
                    &file,
                )?;
                agent_doc_queue_io::drain_owner::refresh_drain_owner_lease(&file_str, &owner)?;
                println!(
                    "claimed drain-owner lease owner={owner} for {}",
                    file.display()
                );
            }
            Ok(())
        }
        Commands::Focus {
            file,
            pane,
            blocking,
            ..
        } => {
            if blocking {
                agent_doc_focus_io::run_blocking(
                    &focus_effects::FOCUS_EFFECTS,
                    &file,
                    pane.as_deref(),
                )
            } else {
                agent_doc_focus_io::run(&focus_effects::FOCUS_EFFECTS, &file, pane.as_deref())
            }
        }
        Commands::Layout {
            files,
            split,
            pane,
            window,
        } => {
            let split = match split.as_str() {
                "v" | "vertical" => layout::Split::Vertical,
                _ => layout::Split::Horizontal,
            };
            let paths: Vec<&Path> = files.iter().map(|f| f.as_path()).collect();
            layout::run(&paths, split, pane.as_deref(), window.as_deref())
        }
        Commands::Sync {
            file,
            columns,
            window,
            focus,
            rename,
            no_autostart,
            exact_visible,
        } => {
            if let Some(file) = file {
                anyhow::ensure!(
                    columns.is_empty()
                        && window.is_none()
                        && focus.is_none()
                        && !rename
                        && !no_autostart
                        && !exact_visible,
                    "document sync cannot be combined with tmux layout options"
                );
                let queue_effects = CliQueueCommandEffects;
                return agent_doc_queue_io::queue_cmd::sync_with_effects(&queue_effects, &file);
            }
            anyhow::ensure!(
                !columns.is_empty(),
                "sync requires at least one explicit --col; use the editor Sync Tmux Layout or Resync / Fix Sessions action to publish its exact visible projection"
            );
            if rename && let Some(ref f) = focus {
                agent_doc_sync_io::sync::write_rename_debounce(f);
            }
            if no_autostart {
                if exact_visible {
                    agent_doc_sync_io::sync::run_layout_only_exact_visible(
                        &columns,
                        window.as_deref(),
                        focus.as_deref(),
                    )
                } else {
                    agent_doc_sync_io::sync::run_layout_only(
                        &columns,
                        window.as_deref(),
                        focus.as_deref(),
                    )
                }
            } else {
                agent_doc_sync_io::sync::run(&columns, window.as_deref(), focus.as_deref())
            }
        }
        Commands::Patch {
            file,
            component,
            id,
            mode,
            content,
        } => match id.as_deref() {
            Some(id) => patch::run_with_id(&file, &component, Some(id), mode, content.as_deref()),
            None => patch::run(&file, &component, mode, content.as_deref()),
        },
        Commands::Watch {
            stop,
            status,
            debounce,
            max_cycles,
        } => {
            if stop {
                agent_doc_watch_io::stop()
            } else if status {
                agent_doc_watch_io::status()
            } else {
                let mut effects = CliWatchDaemonEffects::default();
                agent_doc_watch_io::start(
                    &config,
                    agent_doc_watch_io::WatchConfig {
                        debounce_ms: debounce,
                        max_cycles,
                    },
                    &mut effects,
                )
            }
        }
        Commands::Steering {
            action: Some(SteeringAction::Dataset { json, file, limit }),
            ..
        } => steering_cmd::run_dataset(file.as_deref(), json, limit),
        Commands::Steering {
            action: None,
            explain: true,
            file,
            json,
            ..
        } => steering_cmd::run_explain(file.as_deref(), json),
        Commands::Steering {
            action: None,
            file,
            json,
            peek,
            follow,
            token,
            ..
        } => {
            let file = file.context(
                "agent-doc steering needs a session document: agent-doc steering <FILE>",
            )?;
            steering_cmd::run(&file, json, peek, follow, token.as_deref())
        }
        Commands::Outline { file, json } => outline_cmd::run_outline(&file, json),
        Commands::BuildSlot { .. } => unreachable!("build-slot exits before config load"),
        Commands::Export { .. } => unreachable!("export exits before config load"),
        Commands::Principles { file, json } => principles_cmd::run(&file, json),
        Commands::Document { pane, json } => document_cmd::run(pane.as_deref(), json),
        Commands::AutoDag { file, json } => auto_dag::run_command(&file, json),
        Commands::Board {
            root,
            json,
            dag,
            all,
            no_submodules,
        } => fleet_board_cmd::run_command(fleet_board_cmd::BoardOptions {
            root,
            json,
            dag,
            all,
            no_submodules,
        }),
        Commands::Dashboard {
            root,
            json,
            write,
            watch,
            interval_ms,
            all,
            no_submodules,
        } => agent_dashboard::run_command(agent_dashboard::DashboardOptions {
            root,
            json,
            write,
            watch,
            interval_ms,
            all,
            no_submodules,
        }),
        Commands::Resync { file, fix, session } => {
            if fix {
                agent_doc_sync_io::resync::run_fix(file.as_deref(), session.as_deref())
            } else {
                agent_doc_sync_io::resync::run(false, session.as_deref(), file.as_deref())
            }
        }
        Commands::Fix { file, session } => {
            agent_doc_sync_io::resync::run_fix(file.as_deref(), session.as_deref())
        }
        Commands::Skill { command } => match command {
            SkillCommands::Install {
                reload,
                harness,
                all,
                root,
            } => {
                let updated = if all {
                    skill::install_all_at(root.as_deref())?
                } else if harness
                    .as_deref()
                    .is_some_and(|h| matches!(h, "grok" | "grok-build"))
                    || (harness.is_none() && std::env::var_os("GROK_SESSION_ID").is_some())
                {
                    skill::grok::install(root.as_deref())?
                } else if let Some(ref h) = harness {
                    let env = agent_kit::detect::Environment::from_name(h)
                        .ok_or_else(|| anyhow::anyhow!(
                            "unknown harness '{}'. Valid: claude, opencode, codex, grok, cursor, generic", h
                        ))?;
                    skill::install_for_at(env, root.as_deref())?
                } else if let Some(root) = root.as_deref() {
                    skill::install_at(Some(root))?
                } else {
                    skill::install_and_check_updated()?
                };
                if updated && let Some(ref mode) = reload {
                    match mode.as_str() {
                        "restart" => {
                            println!("SKILL_RELOAD=restart");
                            println!(
                                "Skill updated. Please restart this session with --resume to reload the skill."
                            );
                        }
                        _ => {
                            println!("SKILL_RELOAD=compact");
                            println!(
                                "Skill updated. Please run /compact to reload the updated skill instructions."
                            );
                        }
                    }
                }
                Ok(())
            }
            SkillCommands::Check => skill::check(),
            SkillCommands::Hooks {
                fix,
                roots,
                known_projects,
            } => skill::run_hooks_command(&roots, known_projects, fix),
        },
        Commands::Plugin { action } => match action {
            PluginAction::Install {
                editor,
                local,
                plugins_dir,
                dry_run,
                all_installed,
                no_dynamic,
            } => {
                if let Some(client) = plugin_bridge::BridgeClient::parse(&editor) {
                    if all_installed {
                        anyhow::bail!(
                            "--all-installed is a JetBrains option; `agent-doc plugin update {editor}` refreshes every {editor} install"
                        );
                    }
                    let editors_dir = if local {
                        Some(plugin::find_local_build_dir()?.join("editors"))
                    } else {
                        None
                    };
                    plugin_bridge::install_command(
                        client,
                        plugins_dir.as_deref(),
                        editors_dir.as_deref(),
                        dry_run,
                    )
                } else if dry_run {
                    anyhow::bail!("--dry-run applies to nvim, vim and emacs installs only");
                } else {
                    plugin::set_dynamic_upgrade_enabled(!no_dynamic);
                    if all_installed {
                        plugin::install_local_all_existing(&editor)
                    } else if local {
                        if let Some(plugins_dir) = plugins_dir.as_deref() {
                            plugin::install_local_with_plugins_dir(&editor, Some(plugins_dir))
                        } else {
                            plugin::install_local(&editor)
                        }
                    } else if let Some(plugins_dir) = plugins_dir.as_deref() {
                        plugin::install_with_plugins_dir(&editor, Some(plugins_dir))
                    } else {
                        plugin::install(&editor)
                    }
                }
            }
            PluginAction::Update {
                editor,
                plugins_dir,
                dry_run,
                no_dynamic,
            } => {
                if let Some(client) = plugin_bridge::BridgeClient::parse(&editor) {
                    plugin_bridge::update_command(client, plugins_dir.as_deref(), dry_run)
                } else if dry_run {
                    anyhow::bail!("--dry-run applies to nvim, vim and emacs updates only");
                } else {
                    plugin::set_dynamic_upgrade_enabled(!no_dynamic);
                    if let Some(plugins_dir) = plugins_dir.as_deref() {
                        plugin::update_with_plugins_dir(&editor, Some(plugins_dir))
                    } else {
                        plugin::update(&editor)
                    }
                }
            }
            PluginAction::List => plugin::list(),
            PluginAction::PromptRestart {
                version,
                reason,
                json,
            } => plugin::prompt_restart(&version, &reason, json),
        },
        Commands::ResponseCheckpoint { file } => {
            let mut response = String::new();
            std::io::stdin()
                .read_to_string(&mut response)
                .context("failed to read response checkpoint from stdin")?;
            agent_doc_write_runtime_io::checkpoint_response(&file, &response)
        }
        Commands::SalientCheckpoint { file } => {
            let mut response = String::new();
            std::io::stdin()
                .read_to_string(&mut response)
                .context("failed to read salient response from stdin")?;
            agent_doc_write_runtime_io::checkpoint_salient_response(&file, &response)
        }
        Commands::ChoiceCheckpoint { file } => {
            let mut payload = String::new();
            std::io::stdin()
                .read_to_string(&mut payload)
                .context("failed to read choice checkpoint JSON from stdin")?;
            let input: agent_doc_turn::choice_prompt::ChoiceCheckpointInput =
                serde_json::from_str(&payload).context(
                    "invalid choice checkpoint JSON; expected context, question, and choices with label/description",
                )?;
            let response = agent_doc_turn::choice_prompt::render_choice_checkpoint(input)?;
            agent_doc_write_runtime_io::checkpoint_salient_response(&file, &response)
        }
        Commands::Write { args, commit } => {
            let closeout_file = commit.then(|| args.file.clone());
            let lint_override = match args.lint.as_deref() {
                None => None,
                Some(s) => Some(
                    agent_doc_frontmatter::lint::LintCliMode::parse(s)
                        .map_err(|e| anyhow::anyhow!(e))?,
                ),
            };
            agent_doc_repair_command_io::run_write_command_with_empty_response_recovery(
                agent_doc_write_command_io::CommandOptions {
                    file: args.file,
                    is_template: args.template,
                    is_stream: args.stream,
                    is_ipc: args.ipc,
                    force_disk: args.force_disk,
                    origin: args.origin,
                    response_input_provenance:
                        agent_doc_write_command_io::ResponseInputProvenance::default(),
                    no_pending_capture: args.no_pending_capture,
                    pending_add: args.pending_add,
                    pending_add_to: args.pending_add_to,
                    pending_add_gated: args.pending_add_gated,
                    pending_add_after: args.pending_add_after,
                    pending_add_before: args.pending_add_before,
                    pending_add_back: args.pending_add_back,
                    backlog_queue_placement: args.backlog_queue_placement,
                    icebox_add: args.icebox_add,
                    icebox_add_after: args.icebox_add_after,
                    icebox_add_before: args.icebox_add_before,
                    icebox_add_back: args.icebox_add_back,
                    icebox_edit: args.icebox_edit,
                    icebox_clear: args.icebox_clear,
                    icebox_reorder: args.icebox_reorder,
                    pending_done: args.pending_done,
                    pending_edit: args.pending_edit,
                    pending_clear: args.pending_clear,
                    pending_reorder: args.pending_reorder,
                    pending_gate: args.pending_gate,
                    pending_ungate: args.pending_ungate,
                    pending_resolve_gate: args.pending_resolve_gate,
                    pending_set_gate_type: args.pending_set_gate_type,
                    pending_set_verify: args.pending_set_verify,
                    pending_upsert: args.pending_upsert,
                    review_add: args.review_add,
                    review_edit: args.review_edit,
                    review_remove: args.review_remove,
                    review_resolve: args.review_resolve,
                    todo_add: args.todo_add,
                    todo_done: args.todo_done,
                    todo_edit: args.todo_edit,
                    todo_reopen: args.todo_reopen,
                    todo_remove: args.todo_remove,
                    queue_operator_actions: Vec::new(),
                    queue_completion_ids: Vec::new(),
                    allow_replace_pending: args.allow_replace_pending,
                    pending_only: args.pending_only,
                    status: args.status,
                    lint_override,
                    commit_sibling: args.commit_sibling,
                    commit_sibling_message: args.commit_sibling_message,
                },
                if commit {
                    agent_doc_write_command_io::CommitMode::BestEffort
                } else {
                    agent_doc_write_command_io::CommitMode::None
                },
            )?;
            // `#closeout-steering`: the terminal report carries any operator
            // steering no mid-turn hook delivered.
            if let Some(file) = closeout_file {
                agent_doc_session_check_io::midturn_steering::emit_closeout_steering(
                    &file,
                    &mut std::io::stdout().lock(),
                );
            }
            Ok(())
        }
        Commands::Finalize { args } => {
            let closeout_file = args.file.clone();
            // `#committedcloseouttimeout`: the cycle before this closeout, so a
            // controller deadline after this command's own commit landed is not
            // reported as a terminal failure.
            let cycle_before = agent_doc_cycle_state_io::post_commit_error::observed(
                agent_doc_cycle_state_io::load(&closeout_file)
                    .ok()
                    .flatten()
                    .as_ref(),
            );
            let lint_override = match args.lint.as_deref() {
                None => None,
                Some(s) => Some(
                    agent_doc_frontmatter::lint::LintCliMode::parse(s)
                        .map_err(|e| anyhow::anyhow!(e))?,
                ),
            };
            let closeout =
                agent_doc_repair_command_io::run_write_command_with_empty_response_recovery(
                    agent_doc_write_command_io::CommandOptions {
                        file: args.file,
                        is_template: args.template,
                        is_stream: args.stream,
                        is_ipc: args.ipc,
                        force_disk: args.force_disk,
                        origin: args.origin,
                        response_input_provenance:
                            agent_doc_write_command_io::ResponseInputProvenance::default(),
                        no_pending_capture: args.no_pending_capture,
                        pending_add: args.pending_add,
                        pending_add_to: args.pending_add_to,
                        pending_add_gated: args.pending_add_gated,
                        pending_add_after: args.pending_add_after,
                        pending_add_before: args.pending_add_before,
                        pending_add_back: args.pending_add_back,
                        backlog_queue_placement: args.backlog_queue_placement,
                        icebox_add: args.icebox_add,
                        icebox_add_after: args.icebox_add_after,
                        icebox_add_before: args.icebox_add_before,
                        icebox_add_back: args.icebox_add_back,
                        icebox_edit: args.icebox_edit,
                        icebox_clear: args.icebox_clear,
                        icebox_reorder: args.icebox_reorder,
                        pending_done: args.pending_done,
                        pending_edit: args.pending_edit,
                        pending_clear: args.pending_clear,
                        pending_reorder: args.pending_reorder,
                        pending_gate: args.pending_gate,
                        pending_ungate: args.pending_ungate,
                        pending_resolve_gate: args.pending_resolve_gate,
                        pending_set_gate_type: args.pending_set_gate_type,
                        pending_set_verify: args.pending_set_verify,
                        pending_upsert: args.pending_upsert,
                        review_add: args.review_add,
                        review_edit: args.review_edit,
                        review_remove: args.review_remove,
                        review_resolve: args.review_resolve,
                        todo_add: args.todo_add,
                        todo_done: args.todo_done,
                        todo_edit: args.todo_edit,
                        todo_reopen: args.todo_reopen,
                        todo_remove: args.todo_remove,
                        queue_operator_actions: Vec::new(),
                        queue_completion_ids: Vec::new(),
                        allow_replace_pending: args.allow_replace_pending,
                        pending_only: args.pending_only,
                        status: args.status,
                        lint_override,
                        commit_sibling: args.commit_sibling,
                        commit_sibling_message: args.commit_sibling_message,
                    },
                    agent_doc_write_command_io::CommitMode::Required,
                );
            if let Err(err) = closeout {
                let cycle_after = agent_doc_cycle_state_io::load(&closeout_file)
                    .ok()
                    .flatten();
                if agent_doc_cycle_state_io::post_commit_error::landed_commit_survives_post_commit_error(
                    cycle_before.as_ref(),
                    cycle_after.as_ref(),
                    &err,
                ) {
                    eprintln!(
                        "[respond] WARNING: cycle `{}` is committed; a post-commit controller observation failed afterwards: {err:#}. The response is durable: do NOT re-answer or resubmit it. Run `agent-doc session-check {}` to observe the settled state (#committedcloseouttimeout).",
                        cycle_after
                            .as_ref()
                            .map(|state| state.cycle_id.as_str())
                            .unwrap_or("?"),
                        closeout_file.display(),
                    );
                } else if let Some(cycle_id) =
                    agent_doc_cycle_state_io::post_commit_error::retained_capture_awaits_projection(
                        cycle_before.as_ref(),
                        cycle_after.as_ref(),
                        closeout_refusal_retains_captured_response(&err),
                    )
                    && retained_closeout_has_driver(&closeout_file)
                {
                    await_retained_closeout_commit(&closeout_file, &cycle_id, err)?;
                } else {
                    return Err(err);
                }
            }
            // `#closeout-steering`: the terminal report carries any operator
            // steering no mid-turn hook delivered, before the loop schedules
            // its next re-entry.
            agent_doc_session_check_io::midturn_steering::emit_closeout_steering(
                &closeout_file,
                &mut std::io::stdout().lock(),
            );
            Ok(())
        }
        Commands::Stream {
            file,
            interval,
            agent,
            model,
            no_git,
            lint,
        } => {
            let lint_override = match lint.as_deref() {
                Some(s) => Some(
                    agent_doc_frontmatter::lint::LintCliMode::parse(s)
                        .map_err(|e| anyhow::anyhow!(e))?,
                ),
                None => None,
            };
            agent_doc_stream_io::run(
                agent_doc_stream_io::StreamRunOptions {
                    file: &file,
                    interval_ms: interval,
                    agent_name: agent.as_deref(),
                    model: model.as_deref(),
                    no_git,
                    config: &config,
                    lint_override,
                },
                cli_stream_effects(),
            )
        }
        Commands::TemplateInfo { file } => {
            let info = template_io::template_info(&file)?;
            println!("{}", serde_json::to_string_pretty(&info)?);
            Ok(())
        }
        Commands::Repair {
            file,
            apply_recovery,
            resume_capture,
            resume_retained_write,
            export_retained_write,
            abandon_retained_write,
            intent_id,
            target_hash,
            accept_retained_target_loss,
            requote_unlandable_capture,
            session_check_heal,
            restore_structure,
            dry_run,
        } => {
            let retained_write_key =
                || -> anyhow::Result<agent_doc_document_realtime_io::RetainedWriteResumeKey> {
                    Ok(agent_doc_document_realtime_io::RetainedWriteResumeKey {
                        intent_id: intent_id
                            .clone()
                            .context("retained-write recovery requires --intent-id")?,
                        target_hash: target_hash
                            .clone()
                            .context("retained-write recovery requires --target-hash")?,
                    })
                };
            if resume_retained_write {
                let key = retained_write_key()?;
                return run_resume_retained_write(&file, &key);
            }
            if let Some(destination) = export_retained_write {
                let key = retained_write_key()?;
                return run_export_retained_write(&file, &key, &destination);
            }
            if abandon_retained_write {
                if !accept_retained_target_loss {
                    anyhow::bail!(
                        "refusing to abandon retained write for {} without --accept-retained-target-loss; abandonment can permanently discard an undelivered response",
                        file.display()
                    );
                }
                let key = retained_write_key()?;
                if !agent_doc_document_realtime_io::abandon_retained_write_if_matches(&file, &key)?
                {
                    anyhow::bail!(
                        "retained write identity no longer matches; nothing was abandoned"
                    );
                }
                eprintln!(
                    "[repair] abandoned retained write {} for {}; target bytes were NOT applied and are no longer recoverable from the active retained-write projection",
                    key.intent_id,
                    file.display(),
                );
                return Ok(());
            }
            if intent_id.is_some() || target_hash.is_some() {
                anyhow::bail!(
                    "--intent-id/--target-hash require one of --resume-retained-write, --export-retained-write, or --abandon-retained-write"
                );
            }
            if restore_structure {
                return run_restore_structure(&file, !dry_run);
            }
            if session_check_heal {
                return agent_doc_repair_command_io::run_session_check_heal(&file);
            }
            if requote_unlandable_capture {
                return run_requote_unlandable_capture(&file);
            }
            if resume_capture {
                return run_resume_capture(&file);
            }
            if apply_recovery {
                use agent_doc_flow_io::closeout::RecoveryApplication;
                match agent_doc_closeout_runtime_io::apply_closeout_recovery(&file)? {
                    RecoveryApplication::NothingToDo => {
                        eprintln!("[repair] {} is clean — no recovery needed", file.display());
                    }
                    RecoveryApplication::Applied { state, action } => {
                        eprintln!(
                            "[repair] applied recovery [{}]: {} for {}",
                            state.as_str(),
                            action,
                            file.display()
                        );
                    }
                    RecoveryApplication::NotApplied {
                        state,
                        reason,
                        recommended,
                    } => {
                        eprintln!(
                            "[repair] recovery [{}] not auto-applied: {}\n[repair] run: {}",
                            state.as_str(),
                            reason,
                            recommended
                        );
                    }
                }
                return Ok(());
            }
            let outcome = agent_doc_repair_command_io::repair(&file)?;
            if !outcome.repaired() {
                eprintln!("[repair] No pending response found for {}", file.display());
            }
            Ok(())
        }
        Commands::Preflight {
            file,
            probe,
            queue_maintenance_only,
            commit_queue_maintenance,
        } => {
            if queue_maintenance_only {
                // The child runs this before it takes the maintenance lock, so
                // a long coordinator turn does not leave mechanical ☑️ rows
                // open until the model reaches closeout. Admission has already
                // returned; this does not extend it.
                close_mechanical_reported_rows_before_maintenance(&file, true);
                agent_doc_preflight_command_io::run_background_queue_maintenance(
                    &file,
                    commit_queue_maintenance,
                )
            } else {
                agent_doc_preflight_command_io::run_with_options(
                    &file,
                    agent_doc_preflight_command_io::PreflightOptions {
                        probe,
                        ..Default::default()
                    },
                )
            }
        }
        Commands::Admit { file } => {
            plan::reconcile_visible_claim_markers(&file)?;
            let output = agent_doc_session_check_io::midturn_steering::admit_with_steering_seed(
                &file,
                |file| {
                    Ok(
                        agent_doc_document_realtime_io::try_resolve_current_doc_from_file(file)?
                            .content,
                    )
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
            Ok(())
        }
        Commands::Doctor {
            file,
            preflight_json,
            session_check_json,
            limit,
            json,
        } => {
            let mut effects = CliWorkflowDoctorEffects;
            agent_doc_workflow_io::doctor::run(
                &file,
                agent_doc_workflow_io::doctor::WorkflowDoctorOptions {
                    preflight_json,
                    session_check_json,
                    ops_limit: limit,
                    json,
                },
                &mut effects,
            )
        }
        Commands::Lint { file } => lint::run(&file),
        Commands::Autofix {
            file,
            preflight_json,
            session_check_json,
            limit,
            apply,
            dry_run,
            json,
        } => {
            let mut effects = CliWorkflowDoctorEffects;
            agent_doc_workflow_io::autofix::run(
                &file,
                agent_doc_workflow_io::autofix::WorkflowAutofixOptions {
                    preflight_json,
                    session_check_json,
                    ops_limit: limit,
                    apply,
                    dry_run,
                    json,
                },
                &mut effects,
            )
        }
        Commands::Plan { file } => plan::run(&file),
        Commands::Jobs { action } => match action {
            JobsAction::Create {
                file,
                operation_doc,
                audit,
                budget,
            } => jobs::create(
                &file,
                jobs::CreateOptions {
                    operation_doc,
                    audit,
                    budget,
                },
            ),
            JobsAction::List { file, json } => jobs::list(&file, json),
            JobsAction::Status { file, json } => jobs::status(&file, json),
            JobsAction::Collect { file, cycle, json } => {
                jobs::collect(&file, cycle.as_deref(), json)
            }
        },
        Commands::SessionCheck {
            file,
            codex_final_gate,
        } => agent_doc_repair_command_io::run_session_check(&file, codex_final_gate),
        Commands::Mcp { action } => match action {
            None => mcp::serve(None),
            Some(McpAction::Serve { project_root }) => mcp::serve(project_root.as_deref()),
        },
        Commands::ZedLsp => agent_doc_zed_lsp_io::run(agent_doc_zed_lsp_io::BridgeOptions::zed()),
        Commands::EditorLsp { editor } => {
            agent_doc_zed_lsp_io::run(agent_doc_zed_lsp_io::BridgeOptions::editor(editor))
        }
        Commands::Explore { file } => explore::run(&file),
        Commands::Serve {
            file,
            host,
            port,
            auth_token,
            read_only_token,
            allow_run,
            tls_cert,
            tls_key,
        } => {
            let mut options = serve::ServeOptions::new(
                file,
                host,
                port,
                auth_token,
                read_only_token,
                tls_cert,
                tls_key,
            );
            options.allow_run = allow_run;
            serve::run(options)
        }
        Commands::Read { file, component } => read::run(&file, component.as_deref()),
        Commands::DescribeImage {
            image,
            provider,
            model,
            api_key,
            prompt,
        } => describe_image::run(
            &image,
            provider.as_deref(),
            model.as_deref(),
            api_key.as_deref(),
            prompt.as_deref(),
        ),
        Commands::ResponseToc {
            file,
            backlog_id,
            query,
            limit,
            json,
        } => agent_doc_response_toc_io::run_toc(
            &file,
            backlog_id.as_deref(),
            query.as_deref(),
            limit,
            json,
        ),
        Commands::ResponseFetch {
            file,
            locator,
            before,
            after,
            json,
        } => agent_doc_response_toc_io::run_fetch(&file, &locator, before, after, json),
        Commands::ArchiveIndex { file, rebuild } => {
            agent_doc_sqlite::archive_index::run_index(&file, rebuild)
        }
        Commands::ArchiveSearch {
            file,
            query,
            backlog_id,
            session,
            limit,
            json,
            rebuild,
        } => agent_doc_sqlite::archive_index::run_search(
            &file,
            query.as_deref(),
            backlog_id.as_deref(),
            session.as_deref(),
            limit,
            json,
            rebuild,
        ),
        Commands::Memory { action } => match action {
            MemoryAction::Index { file, db, json } => {
                agent_doc_memory_io::session::run_index(&file, db.as_deref(), json)
            }
            MemoryAction::Search {
                file,
                query,
                db,
                limit,
                json,
                rebuild,
            } => agent_doc_memory_io::session::run_search(
                &file,
                &query,
                db.as_deref(),
                limit,
                json,
                rebuild,
            ),
        },
        Commands::Compact {
            file,
            keep,
            component,
            message,
            tag,
            commit,
            force_disk,
            lint,
        } => {
            let lint_override = match lint.as_deref() {
                None => None,
                Some(s) => Some(
                    agent_doc_frontmatter::lint::LintCliMode::parse(s)
                        .map_err(|e| anyhow::anyhow!(e))?,
                ),
            };
            agent_doc_compact_io::run(
                &file,
                keep,
                component.as_deref(),
                message.as_deref(),
                tag.as_deref(),
                commit,
                force_disk,
                lint_override,
            )
        }
        Commands::Convert {
            file,
            mode,
            agent_doc_format,
            agent_doc_write,
        } => convert::run(&file, mode.as_ref(), agent_doc_format, agent_doc_write),
        Commands::ResumeId { file, id, harness } => {
            let id = id.trim();
            if id.is_empty() {
                anyhow::bail!("conversation id must not be empty");
            }
            // Goes through the realtime authority, not a raw disk write: the
            // document may be open in an editor that owns its current text.
            let changed = agent_doc_start_runtime_io::record_document_resume_id_for_harness(
                &file, &harness, id,
            )?;
            if changed {
                println!("recorded {harness} resume id {id} for {}", file.display());
            } else {
                println!("{} already resumes {harness} id {id}", file.display());
            }
            Ok(())
        }
        Commands::Mode { file, set } => mode::run(&file, set.as_deref()),
        Commands::Annotate {
            file,
            force,
            history,
        } => annotate::run(&file, force, history),
        Commands::Undo { file, dry_run } => undo::run(&file, dry_run),
        Commands::Extract {
            source,
            target,
            component,
            ids,
            exchange_nodes,
            archive_locators,
            components,
            selection,
            apply,
            bypass_claim,
            coordinate_live_editors,
        } => {
            let focused = !ids.is_empty()
                || !exchange_nodes.is_empty()
                || !archive_locators.is_empty()
                || !components.is_empty()
                || selection.is_some()
                || apply
                || bypass_claim
                || coordinate_live_editors;
            if focused {
                if component.is_some() {
                    anyhow::bail!(
                        "--component is the legacy last-entry selector; focused extraction uses --components"
                    );
                }
                let request = if let Some(selection) = selection {
                    if !ids.is_empty()
                        || !exchange_nodes.is_empty()
                        || !archive_locators.is_empty()
                        || !components.is_empty()
                    {
                        anyhow::bail!(
                            "--selection cannot be combined with --ids, --exchange-node, --archive-locator, or --components"
                        );
                    }
                    focused_extract::request_from_selection_file(&selection)?
                } else {
                    focused_extract::FocusedExtractRequest {
                        focus: None,
                        rationale: None,
                        ids,
                        exchange_node_ids: exchange_nodes,
                        archive_locators,
                        components,
                    }
                };
                focused_extract::run(
                    &source,
                    &target,
                    request,
                    apply,
                    bypass_claim,
                    coordinate_live_editors,
                )
            } else {
                extract::run(&source, &target, component.as_deref())
            }
        }
        Commands::Transfer {
            source,
            target,
            component,
            bypass_claim,
            items,
            referral,
        } => {
            let item_ids: Option<Vec<String>> = items.map(|s| {
                s.split(',')
                    .map(|id| id.trim().trim_start_matches('#').to_string())
                    .collect()
            });
            extract::transfer(
                &source,
                &target,
                &component,
                bypass_claim,
                item_ids.as_deref(),
                referral,
            )
        }
        Commands::Rename { old_path, new_path } => rename::run(&old_path, &new_path),
        Commands::Migrate {
            files,
            all,
            dry_run,
        } => migrate::run(&files, all, dry_run),
        Commands::Claims => {
            let cwd = std::env::current_dir()?;
            if let Some(root) = agent_doc_fs::find_project_root(&cwd) {
                let log_path = root.join(".agent-doc/claims.log");
                if let Ok(contents) = std::fs::read_to_string(&log_path)
                    && !contents.is_empty()
                {
                    print!("{}", contents);
                    std::fs::write(&log_path, "")?;
                }
            }
            Ok(())
        }
        Commands::Parallel {
            file,
            tasks_explicit,
            model,
            no_git,
            no_worktree,
            timeout,
            dry_run,
        } => orchestrate::run_parallel_compat(
            &file,
            parallel::ParallelConfig {
                tasks: tasks_explicit
                    .into_iter()
                    .map(|task| parallel::ParallelTask {
                        description: task.clone(),
                        prompt: task,
                    })
                    .collect(),
                model,
                no_git,
                no_worktree,
                timeout_secs: timeout,
                dry_run,
            },
            &config,
        ),
        Commands::Orchestrate {
            file,
            mode,
            tasks_explicit,
            from_file,
            from_exchange,
            from_queue,
            resume_schedule,
            agent,
            model,
            no_git,
            no_worktree,
            timeout,
            dry_run,
            plan,
        } => orchestrate::run(
            &file,
            orchestrate::OrchestrateConfig {
                mode,
                tasks_explicit,
                from_file,
                from_exchange,
                from_queue,
                resume_schedule,
                agent,
                model,
                no_git,
                no_worktree,
                timeout_secs: timeout,
                dry_run,
                plan,
            },
            &config,
        ),
        Commands::Notify {
            file,
            message,
            source,
            affects,
            no_commit,
            pending_add,
            pending_add_gated,
            no_create_pending,
        } => notify::run(
            &file,
            message.as_deref(),
            source.as_deref(),
            affects.as_deref(),
            !no_commit,
            &pending_add,
            &pending_add_gated,
            no_create_pending,
        ),
        Commands::Boundary { file, component } => {
            agent_doc_boundary_io::run(&file, component.as_deref())
        }
        Commands::Terminal { file, session } => terminal::run(&file, session.as_deref()),
        Commands::Autoclaim => autoclaim::run(),
        Commands::TurnStatus { action } => match action {
            TurnStatusAction::Active => agent_doc_turn_status_io::run(true),
            // `#clauderesumeafterclear` / `#grokresumeafterclear`: a Claude or
            // Grok `SessionStart` that begins a new conversation reports its id;
            // record it on the proven owning document so later restarts resume it.
            TurnStatusAction::Idle => agent_doc_turn_status_io::run_with_idle_payload_hook(
                false,
                Some(&agent_doc_start_runtime_io::capture_idle_session_start_resumes),
            ),
            TurnStatusAction::Install { dir, user, tmux } => {
                skill::install_turn_status_hooks(dir.as_deref(), user, tmux)
            }
        },
        Commands::Upgrade {
            auto,
            interval_seconds,
            reconcile_plugins_release,
            reconcile_plugins_mode,
        } => upgrade::run(
            auto,
            interval_seconds,
            reconcile_plugins_release.as_deref(),
            reconcile_plugins_mode,
        ),
        Commands::LibPath => {
            // Print the path to the shared library built alongside this binary.
            // The cdylib is in the same target directory as the binary.
            let exe = std::env::current_exe()?;
            let dir = exe.parent().unwrap();
            #[cfg(target_os = "linux")]
            let lib_name = "libagent_doc.so";
            #[cfg(target_os = "macos")]
            let lib_name = "libagent_doc.dylib";
            #[cfg(target_os = "windows")]
            let lib_name = "agent_doc.dll";
            let lib_path = dir.join(lib_name);
            if lib_path.exists() {
                println!("{}", lib_path.display());
            } else {
                eprintln!("[lib-path] library not found at {}", lib_path.display());
                for line in lib_install::missing_library_remedy(&exe, lib_name) {
                    eprintln!("[lib-path] {line}");
                }
                std::process::exit(1);
            }
            Ok(())
        }
        Commands::Version { json } => {
            // `editoractionmenu`: the editor "About Agent Doc" action reads this
            // to show which binary is actually running and whether it pairs
            // with the loaded native library and the plugin generation.
            let exe = std::env::current_exe().ok();
            let info = agent_doc::build_info::binary_build_info(exe.as_deref());
            if json {
                println!("{}", serde_json::to_string(&info)?);
            } else {
                print!("{}", agent_doc::build_info::render_text(&info));
            }
            Ok(())
        }
        Commands::GcLibs {
            target_dir,
            dry_run,
        } => lib_gc::run(target_dir.as_deref(), dry_run),
        Commands::LibInstall {
            source,
            profile,
            target_dir,
        } => lib_install::run(source.as_deref(), target_dir.as_deref(), &profile),
        Commands::BinaryInstall { source, target_dir } => {
            let target_dir = match target_dir {
                Some(path) => path,
                None => lib_install::default_binary_target_dir()?,
            };
            lib_install::install_binary_atomic(&source, &target_dir).map(|_| ())
        }
        Commands::ReliableSyncStatus {
            json,
            check,
            project_root,
        } => {
            let root = match project_root {
                Some(root) => root,
                None => {
                    let cwd = std::env::current_dir()?;
                    agent_doc_fs::find_project_root(&cwd).unwrap_or(cwd)
                }
            };
            reliable_sync_status_cmd::run(&root, json, check)
        }
        Commands::SelfInstall {
            source_root,
            target_dir,
            profile,
            keep_worktree,
        } => self_install::run(
            source_root.as_deref(),
            target_dir.as_deref(),
            keep_worktree,
            &profile,
        ),
        Commands::ListCommands => commands::run(),
        Commands::Runbook { action } => match action {
            RunbookAction::List { file, json } => runbook::list(&file, json),
            RunbookAction::Show {
                file,
                selector,
                json,
            } => runbook::show(&file, &selector, json),
            RunbookAction::Create {
                file,
                name,
                preset,
                description,
            } => runbook::create(&file, &name, preset.as_deref(), description.as_deref()),
        },
        Commands::Session { action } => match action {
            Some(SessionAction::Set { name }) => session_cmd::set(&name),
            Some(SessionAction::Status { file }) => session_actor_cmd::status(&file),
            Some(SessionAction::History { file }) => session_actor_cmd::history(&file),
            Some(SessionAction::Attach { file, pane }) => {
                session_actor_cmd::attach(&file, pane.as_deref())
            }
            Some(SessionAction::Restart { file, fresh, force }) => session_actor_cmd::restart(
                &file,
                if fresh {
                    session_actor_cmd::RestartMode::Fresh
                } else {
                    session_actor_cmd::RestartMode::Continue
                },
                force,
            ),
            Some(SessionAction::RestartAgent {
                file,
                fresh,
                force,
                expect_agent,
            }) => session_actor_cmd::restart_agent(
                &file,
                if fresh {
                    session_actor_cmd::RestartMode::Fresh
                } else {
                    session_actor_cmd::RestartMode::Continue
                },
                force,
                expect_agent.as_deref(),
            ),
            Some(SessionAction::StopAgent { file, reason }) => {
                session_actor_cmd::stop_agent(&file, reason)
            }
            Some(SessionAction::Clear { file: Some(file) }) => {
                run_session_command_ensuring_supervisor(&file, || session_actor_cmd::clear(&file))
            }
            Some(SessionAction::Clear { file: None }) => session_cmd::clear(),
            Some(SessionAction::Unclaim { file, window }) => {
                session_actor_cmd::unclaim(&file, window.as_deref())
            }
            Some(SessionAction::InterruptClear { file, force }) => {
                session_actor_cmd::interrupt_clear(&file, force)
            }
            Some(SessionAction::CancelTurn { file }) => session_actor_cmd::cancel_turn(&file),
            Some(SessionAction::Doctor { file, repair }) => {
                session_actor_cmd::doctor(&file, repair)
            }
            Some(SessionAction::Debug { file, human }) => {
                session_actor_cmd::debug(file.as_deref(), !human)
            }
            None => session_cmd::show(),
        },
        Commands::Controller { action } => match action {
            ControllerAction::Status {
                project_root,
                ensure,
            } => agent_doc_controller_io::project_controller::run_status(
                project_root.as_deref(),
                ensure,
            ),
            ControllerAction::Serve {
                project_root,
                launch_mode,
                listen_socket,
                controller_generation,
                previous_controller_pid,
                handoff_state,
            } => agent_doc_controller_io::project_controller::run_serve(
                project_root.as_deref(),
                &launch_mode,
                listen_socket.as_deref(),
                controller_generation,
                previous_controller_pid,
                &handoff_state,
            ),
            ControllerAction::LaunchDetached {
                project_root,
                launch_mode,
                listen_socket,
                controller_generation,
                previous_controller_pid,
                handoff_state,
            } => agent_doc_controller_io::project_controller::run_launch_detached(
                project_root.as_deref(),
                &launch_mode,
                listen_socket.as_deref(),
                controller_generation,
                previous_controller_pid,
                &handoff_state,
            ),
            ControllerAction::Shutdown { project_root } => {
                agent_doc_controller_io::project_controller::run_shutdown(project_root.as_deref())
            }
            ControllerAction::Restart {
                project_root,
                force,
            } => agent_doc_controller_io::project_controller::run_restart(
                project_root.as_deref(),
                force,
            ),
        },
        Commands::Admin { action } => {
            let admin_effects = CliAdminControllerEffects::default();
            match action {
                AdminAction::Issue {
                    title,
                    body,
                    body_file,
                    handling,
                    labels,
                    dry_run,
                    json,
                } => admin_issue::run(admin_issue::IssueOptions {
                    title,
                    body,
                    body_file,
                    handling,
                    labels,
                    dry_run,
                    json,
                }),
                AdminAction::Inspect {
                    document,
                    session,
                    pane,
                    project_root,
                    json,
                } => agent_doc_admin_io::inspect(
                    &admin_effects,
                    project_root.as_deref(),
                    document.as_deref(),
                    session.as_deref(),
                    pane.as_deref(),
                    json,
                ),
                AdminAction::List { project_root, json } => {
                    agent_doc_admin_io::list(&admin_effects, project_root.as_deref(), json)
                }
                AdminAction::Detect { project_root, json } => {
                    agent_doc_admin_io::detect(&admin_effects, project_root.as_deref(), json)
                }
                AdminAction::Dashboard {
                    project_root,
                    json,
                    once,
                    interval,
                } => dashboard_cmd::dashboard(project_root.as_deref(), json, once, interval),
                AdminAction::ReapStaleControllers {
                    project_root,
                    dry_run,
                } => {
                    let root = match project_root {
                        Some(r) => r,
                        None => {
                            let cwd = std::env::current_dir()?;
                            agent_doc_fs::find_project_root(&cwd).ok_or_else(|| {
                                anyhow::anyhow!(
                                    ".agent-doc/ project root not found from {}",
                                    cwd.display()
                                )
                            })?
                        }
                    };
                    let threshold =
                    agent_doc_controller_io::project_controller::stale_preparing_controller_threshold();
                    let (record_reaped, record_kept) =
                        agent_doc_controller_io::project_controller::terminate_stale_preparing_controllers_for_caller(
                            &root, threshold, dry_run, "admin",
                        )?;
                    let (orphan_reaped, orphan_kept) =
                        agent_doc_controller_io::project_controller::reap_orphaned_preparing_controllers_for_caller(
                            &root, threshold, dry_run, "admin",
                        )?;
                    let reaped = record_reaped + orphan_reaped;
                    let kept = record_kept + orphan_kept;
                    if dry_run {
                        println!(
                            "[admin] reap-stale-controllers (dry-run): {reaped} would be terminated, {kept} kept"
                        );
                    } else {
                        println!(
                            "[admin] reap-stale-controllers: {reaped} terminated, {kept} kept"
                        );
                    }
                    Ok(())
                }
                AdminAction::Recycle {
                    target,
                    project_root,
                    all_projects,
                    force,
                    json,
                } => {
                    if all_projects {
                        if target.is_some() || project_root.is_some() {
                            anyhow::bail!(
                                "admin recycle --all-projects cannot be combined with FILE_OR_PROJECT_ROOT or --project-root"
                            );
                        }
                        let (recycled, skipped) =
                        agent_doc_controller_io::project_controller::recycle_controllers_all_projects_force(force)?;
                        // #recycle-supervisor-fanout: an explicit fleet recycle also schedules a
                        // recycle of every valid-state open supervisor (they host the agent
                        // turns), honored at each supervisor's next idle boundary. Fail-open — a
                        // supervisor enumeration hiccup must not abort the controller recycle.
                        let (supervisors_marked, supervisors_skipped) =
                        agent_doc_controller_io::project_controller::recycle_supervisors_all_projects_force(force)
                            .unwrap_or_else(|err| {
                                eprintln!(
                                    "[agent-doc] warning: supervisor recycle fan-out failed: {err:#}"
                                );
                                (0, 0)
                            });
                        if json {
                            println!(
                                "{}",
                                all_projects_recycle_json(
                                    recycled,
                                    skipped,
                                    supervisors_marked,
                                    supervisors_skipped,
                                    force
                                )
                            );
                        } else {
                            let boundary = if force {
                                "through an immediate two-phase handoff (debounce skipped)"
                            } else {
                                "through a two-phase handoff"
                            };
                            println!(
                                "[admin] recycle (all projects{}): {recycled} controller(s) marked to recycle {boundary}, {skipped} skipped; {supervisors_marked} open supervisor(s) scheduled to recycle at next idle boundary, {supervisors_skipped} skipped",
                                if force { ", forced" } else { "" }
                            );
                        }
                    } else {
                        if target.is_some() && project_root.is_some() {
                            anyhow::bail!(
                                "admin recycle accepts either FILE_OR_PROJECT_ROOT or --project-root, not both"
                            );
                        }
                        let root_arg = project_root.as_deref().or(target.as_deref());
                        let root = agent_doc_project_root_io::project_root_from_arg(root_arg)?;
                        let recycled =
                            agent_doc_controller_io::project_controller::recycle_controller_force(
                                &root, force,
                            )?;
                        // `#recycle-no-boundaries`: when NO live controller answered, this
                        // is almost always an operator trying to bring a document's session
                        // back (a dead supervisor, or a live supervisor whose controller went
                        // away). Escalate to the kill+cold-start path
                        // (`session restart-supervisor`) automatically instead of a dead-end
                        // no-op, whenever a session-document path was given — no `--force`
                        // required. `--force` still flows through to the restart, where it
                        // only governs interrupting a *busy* pane.
                        //
                        // Only escalate for an actual session document (one carrying an
                        // `agent_doc_session` frontmatter id). A path that is not a startable
                        // session — a stray file, a scratch doc — degrades to the informative
                        // message instead of hard-failing the `restart` cold-start, so
                        // `admin recycle <anything>` never errors out where the old no-op
                        // silently succeeded.
                        let escalate =
                            recycle_should_escalate_dead_supervisor(recycled, target.as_deref())
                                && target
                                    .as_deref()
                                    .map(|p| {
                                        agent_doc_frontmatter_io::session::read_session_id(p)
                                            .is_some()
                                    })
                                    .unwrap_or(false);
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({ "scope": "project", "project_root": root.display().to_string(), "recycled": recycled, "forced": force, "escalated_cold_start": escalate })
                            );
                        } else if recycled {
                            let boundary = if force {
                                "through an immediate two-phase handoff (debounce skipped)"
                            } else {
                                "through a two-phase handoff"
                            };
                            println!(
                                "[admin] recycle{}: controller for {} marked to recycle {boundary}",
                                if force { " (forced)" } else { "" },
                                root.display()
                            );
                        } else if !escalate {
                            // No session-document path to cold-start (a bare project-root /
                            // `--project-root` form). `admin recycle` can only re-exec a
                            // *live* controller onto the fresh binary; with none running and
                            // no document to revive, point at the one-step remedy.
                            println!(
                                "[admin] recycle: no running controller for {} (nothing to recycle). Pass a session-document path (`agent-doc admin recycle <FILE>`) to cold-start its supervisor automatically.",
                                root.display()
                            );
                        }
                        if escalate {
                            let file = target.as_deref().expect(
                                "recycle_should_escalate_dead_supervisor guarantees a target",
                            );
                            eprintln!(
                                "[admin] recycle: no live controller for {} — escalating to a kill+cold-start via `session restart-supervisor {}`",
                                root.display(),
                                file.display()
                            );
                            session_actor_cmd::restart(
                                file,
                                session_actor_cmd::RestartMode::Continue,
                                force,
                            )?;
                        }
                    }
                    Ok(())
                }
                AdminAction::TmuxScopes { dry_run, json } => {
                    let report = agent_doc_tmux_scope_io::sweep(dry_run);
                    match std::env::current_dir() {
                        Ok(cwd) => {
                            if let Some(root) =
                                agent_doc_project_root_io::project_root_containing(&cwd)
                            {
                                for line in report.log_lines("admin") {
                                    agent_doc_ops_log_io::log_op(&root, &line);
                                }
                            } else {
                                eprintln!(
                                    "[admin] warning: tmux scope sweep ran outside an agent-doc project; no ops.log is available"
                                );
                            }
                        }
                        Err(error) => eprintln!(
                            "[admin] warning: tmux scope sweep could not resolve cwd for ops.log: {error}"
                        ),
                    }
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        for line in report.log_lines("admin") {
                            println!("[admin] {line}");
                        }
                        let omitted = (report.stopped.len() + report.reported.len())
                            .saturating_sub(agent_doc_tmux_scope_io::MAX_DETAIL_LOG_LINES);
                        if omitted > 0 {
                            println!(
                                "[admin] ... {omitted} more scope(s); use --json for the full list"
                            );
                        }
                    }
                    Ok(())
                }
                AdminAction::ReloadLib { json } => {
                    let report = lib_install::reload_lib()?;
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                    "lib_version": report.lib_version,
                                    "editor_projects": report.editor_projects,
                            "editor_endpoints": report.editor_endpoints,
                            "delivered": report.delivered,
                            "restart_required": report.restart_required,
                            "deferred_cycle_open": report.deferred_cycle_open,
                            "failed": report.failed,
                            "failures": report.failures.iter().map(|failure| serde_json::json!({
                                "project_root": failure.project_root.display().to_string(),
                                "editor_pid": failure.editor_pid,
                                "reason": failure.reason.to_string(),
                            })).collect::<Vec<_>>(),
                                })
                        );
                    } else {
                        println!(
                            "[admin] reload-lib: cdylib v{} typed reload delivered to {}/{} editor endpoints across {} projects ({} restart required, {} deferred mid-cycle, {} unavailable)",
                            report.lib_version,
                            report.delivered,
                            report.editor_endpoints,
                            report.editor_projects,
                            report.restart_required,
                            report.deferred_cycle_open,
                            report.failed,
                        );
                    }
                    lib_install::reload_lib_verdict(&report)
                }
                AdminAction::ReregisterEditor { document, json } => {
                    let document = document.canonicalize().with_context(|| {
                        format!(
                            "failed to resolve document for editor re-registration: {}",
                            document.display()
                        )
                    })?;
                    let outcome = agent_doc_crdt_relay_io::signal_crdt_replica_event_reporting(
                        &document,
                        agent_doc_crdt_relay_io::CrdtReplicaEventReason::EditorReplicaReregister,
                        0,
                    )?;
                    let diagnosis = outcome.diagnosis();
                    agent_doc_ops_log_io::log_op(
                        &document,
                        &format!(
                            "admin_editor_replica_reregister file={} found={} notified={} diagnosis={} recovery=resume_captured_finalize",
                            document.display(),
                            outcome.found,
                            outcome.notified,
                            diagnosis,
                        ),
                    );
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "document": document.display().to_string(),
                                "found": outcome.found,
                                "notified": outcome.notified,
                                "diagnosis": diagnosis,
                            })
                        );
                    } else {
                        println!(
                            "[admin] reregister-editor: requested {}/{} live editor replica(s) for {} ({})",
                            outcome.notified,
                            outcome.found,
                            document.display(),
                            diagnosis,
                        );
                    }
                    anyhow::ensure!(
                        outcome.notified > 0,
                        "[admin] reregister-editor could not reach a live editor replica for {} ({}). Reopen the document tab so the editor publishes its current buffer, or restart the editor if reopening is unavailable",
                        document.display(),
                        diagnosis,
                    );
                    Ok(())
                }
                AdminAction::KillSupervisor {
                    document,
                    grace_secs,
                    dry_run,
                    json,
                } => {
                    #[cfg(unix)]
                    {
                        use agent_doc_supervisor_io::selfkill::{
                            SupervisorKillOutcome, drive_supervisor_kill, selfkill_grace,
                        };
                        let grace = grace_secs
                            .map(std::time::Duration::from_secs)
                            .unwrap_or_else(selfkill_grace);
                        let outcome = drive_supervisor_kill(&document, grace, dry_run)?;
                        let (status, pid, message) = match outcome {
                            SupervisorKillOutcome::NoSupervisor => (
                                "no_supervisor",
                                None,
                                format!(
                                    "no running supervisor (route-owned or `agent-doc start`) for {}",
                                    document.display()
                                ),
                            ),
                            SupervisorKillOutcome::RefusedSelfAncestor(pid) => (
                                "refused_self_ancestor",
                                Some(pid),
                                format!(
                                    "supervisor pid {pid} is this session's own ancestor — refused; run `agent-doc admin kill-supervisor` from a different pane, or let the project controller drive it"
                                ),
                            ),
                            SupervisorKillOutcome::WouldKill(pid) => (
                                "would_kill",
                                Some(pid),
                                format!("dry-run: would kill supervisor pid {pid}"),
                            ),
                            SupervisorKillOutcome::Graceful(pid) => (
                                "graceful",
                                Some(pid),
                                format!("supervisor pid {pid} self-killed within the grace window"),
                            ),
                            SupervisorKillOutcome::Forced(pid) => (
                                "forced",
                                Some(pid),
                                format!(
                                    "supervisor pid {pid} force-killed after the {}s grace window",
                                    grace.as_secs()
                                ),
                            ),
                            // `drive_supervisor_kill` has no goal to satisfy,
                            // so it never withdraws; kept exhaustive.
                            SupervisorKillOutcome::Withdrawn(pid) => (
                                "withdrawn",
                                Some(pid),
                                format!("kill request for supervisor pid {pid} was withdrawn"),
                            ),
                        };
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "status": status,
                                    "pid": pid,
                                    "document": document.display().to_string(),
                                    "grace_secs": grace.as_secs(),
                                })
                            );
                        } else {
                            println!("[admin] kill-supervisor: {message}");
                        }
                        // A refused self-ancestor is an operator error worth a non-zero exit
                        // so scripts can branch; everything else (incl. no_supervisor) is Ok.
                        if status == "refused_self_ancestor" {
                            anyhow::bail!("{message}");
                        }
                        Ok(())
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = (document, grace_secs, dry_run, json);
                        anyhow::bail!("admin kill-supervisor is only supported on Unix");
                    }
                }
                AdminAction::Queue { action } => match action {
                    AdminQueueAction::Pause {
                        document,
                        project_root,
                        observed_generation,
                        reason,
                        json,
                    } => agent_doc_admin_io::queue_control(
                        &admin_effects,
                        agent_doc_admin_io::QueueControlOptions {
                            project_root: project_root.as_deref(),
                            document: document.as_deref(),
                            action: "pause",
                            observed_generation,
                            reason: Some(&reason),
                            item_id: None,
                            json,
                        },
                    ),
                    AdminQueueAction::Resume {
                        document,
                        project_root,
                        observed_generation,
                        reason,
                        json,
                    } => agent_doc_admin_io::queue_control(
                        &admin_effects,
                        agent_doc_admin_io::QueueControlOptions {
                            project_root: project_root.as_deref(),
                            document: document.as_deref(),
                            action: "resume",
                            observed_generation,
                            reason: reason.as_deref(),
                            item_id: None,
                            json,
                        },
                    ),
                    AdminQueueAction::Drain {
                        document,
                        project_root,
                        observed_generation,
                        until_id,
                        reason,
                        json,
                    } => agent_doc_admin_io::queue_control(
                        &admin_effects,
                        agent_doc_admin_io::QueueControlOptions {
                            project_root: project_root.as_deref(),
                            document: Some(document.as_path()),
                            action: "drain",
                            observed_generation,
                            reason: reason.as_deref(),
                            item_id: until_id.as_deref(),
                            json,
                        },
                    ),
                },
                AdminAction::Reap {
                    document,
                    all_stale,
                    idle_for,
                    session,
                    pane,
                    project_root,
                    observed_generation,
                    reason,
                    json,
                } => {
                    if all_stale {
                        if document.is_some()
                            || session.is_some()
                            || pane.is_some()
                            || observed_generation.is_some()
                        {
                            anyhow::bail!(
                                "admin reap --all-stale cannot be combined with a document, --session, --pane, or --observed-generation"
                            );
                        }
                        agent_doc_admin_io::reap_all_stale_with_idle(
                            &admin_effects,
                            project_root.as_deref(),
                            idle_for,
                            &reason,
                            json,
                        )
                    } else {
                        if idle_for.is_some() {
                            anyhow::bail!("admin reap --idle-for requires --all-stale");
                        }
                        let observed_generation = observed_generation.ok_or_else(|| {
                        anyhow::anyhow!(
                            "admin reap requires --observed-generation unless --all-stale is used"
                        )
                    })?;
                        agent_doc_admin_io::reap(
                            &admin_effects,
                            agent_doc_admin_io::ReapOptions {
                                project_root: project_root.as_deref(),
                                document: document.as_deref(),
                                session: session.as_deref(),
                                pane: pane.as_deref(),
                                observed_generation,
                                reason: &reason,
                                json,
                            },
                        )
                    }
                }
                AdminAction::Handoff {
                    document,
                    to_pane,
                    project_root,
                    observed_generation,
                    reason,
                    json,
                } => agent_doc_admin_io::handoff(
                    &admin_effects,
                    project_root.as_deref(),
                    &document,
                    &to_pane,
                    observed_generation,
                    &reason,
                    json,
                ),
                AdminAction::RepairProjection {
                    document,
                    project_root,
                    projection,
                    observed_generation,
                    reason,
                    json,
                } => agent_doc_admin_io::repair_projection(
                    &admin_effects,
                    project_root.as_deref(),
                    document.as_deref(),
                    &projection,
                    observed_generation,
                    reason.as_deref(),
                    json,
                ),
            }
        }
        Commands::Hook { action } => match action {
            HookAction::Fire {
                event,
                file,
                session_id,
                data,
            } => hook_cmd::fire(&event, &file, session_id.as_deref(), data.as_deref()),
            HookAction::Poll { event, since, root } => {
                hook_cmd::poll(&event, since, root.as_deref())
            }
            HookAction::Listen { root } => hook_cmd::listen(root.as_deref()),
            HookAction::Gc { root } => hook_cmd::gc(root.as_deref()),
            HookAction::CheckCallbacks { root } => {
                let pending = agent_doc_callback_io::scan_pending_callbacks(root.as_deref())?;
                let json = serde_json::to_string_pretty(
                    &serde_json::json!({"pending_callbacks": pending}),
                )?;
                println!("{}", json);
                Ok(())
            }
            HookAction::CodexUserPromptSubmit => preflight_hook::handle_codex_user_prompt_submit(),
            HookAction::CodexStop => {
                if let Some(applied) = agent_doc_codex_stop_io::handle_stop()? {
                    announce_subagent_quota(applied);
                }
                Ok(())
            }
            HookAction::ClaudeStop => {
                if let Some(applied) = agent_doc_codex_stop_io::handle_claude_stop()? {
                    announce_subagent_quota(applied);
                }
                Ok(())
            }
            HookAction::SubagentStop => {
                if let Some(applied) = agent_doc_codex_stop_io::handle_subagent_stop()? {
                    announce_subagent_quota(applied);
                }
                Ok(())
            }
            HookAction::CoinedIdPreToolUse => {
                agent_doc_hooks_io::coined_id_pretooluse::handle_pretooluse()
            }
            HookAction::PreflightUserPromptSubmit => preflight_hook::handle_user_prompt_submit(),
            HookAction::SteeringPostToolUse => {
                // `#subagentworkpool`: a kill of a bound worker freezes its
                // claim before steering runs on the same payload.
                agent_doc_codex_stop_io::handle_post_tool_use()
            }
            HookAction::PreCompact => auto_handoff::handle_pre_compact(),
        },
        Commands::Cleanup {
            file,
            timeout,
            poll_interval,
            fallback_model,
        } => cleanup_cmd::run(&file, timeout, poll_interval, &fallback_model),
        Commands::Backlog {
            file,
            force_disk,
            action,
        } => agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || {
                agent_doc_element_backlog_io::backlog_cmd::with_force_disk_pending_writes(
                    force_disk,
                    || match action {
                        PendingAction::Add { item } => {
                            agent_doc_element_backlog_io::backlog_cmd::add_verified(
                                &file, &item, false,
                            )
                        }
                        PendingAction::AddGated { item } => {
                            agent_doc_element_backlog_io::backlog_cmd::add_verified(
                                &file, &item, true,
                            )
                        }
                        PendingAction::Upsert { key, text } => {
                            agent_doc_element_backlog_io::backlog_cmd::upsert(&file, &key, &text)
                                .map(|_| ())
                        }
                        PendingAction::Remove { target, contains } => {
                            agent_doc_element_backlog_io::backlog_cmd::remove(
                                &file, &target, contains,
                            )
                        }
                        PendingAction::Reap => {
                            agent_doc_element_backlog_io::backlog_cmd::reap(&file)
                        }
                        PendingAction::Backfill => {
                            agent_doc_element_backlog_io::backlog_cmd::backfill(&file)
                        }
                        PendingAction::Done { id } => {
                            agent_doc_write_runtime_io::complete_tracked_work_realtime(&file, &id)
                        }
                        PendingAction::Reopen { id, queue } => {
                            agent_doc_element_backlog_io::backlog_cmd::reopen(&file, &id, queue)
                        }
                        PendingAction::Requeue { ids } => {
                            agent_doc_element_backlog_io::backlog_cmd::requeue(&file, &ids)
                        }
                        PendingAction::KeepUnqueued { ids } => {
                            agent_doc_element_backlog_io::backlog_cmd::keep_unqueued(&file, &ids)
                        }
                        PendingAction::Edit { id, text } => {
                            agent_doc_element_backlog_io::backlog_cmd::edit(&file, &id, &text)
                        }
                        PendingAction::Clear => {
                            agent_doc_element_backlog_io::backlog_cmd::clear(&file)
                        }
                        PendingAction::Reorder { ids } => {
                            let ids: Vec<String> = ids
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            agent_doc_element_backlog_io::backlog_cmd::reorder(&file, &ids)
                        }
                        PendingAction::List => {
                            agent_doc_element_backlog_io::backlog_cmd::list(&file)
                        }
                        PendingAction::ResolveGate { gate_type } => {
                            agent_doc_element_backlog_io::backlog_cmd::resolve_gate(
                                &file, &gate_type,
                            )
                        }
                        PendingAction::SetGateType { id, gate_type } => {
                            agent_doc_element_backlog_io::backlog_cmd::set_gate_type(
                                &file, &id, &gate_type,
                            )
                        }
                        PendingAction::SetVerify { id, spec } => {
                            agent_doc_element_backlog_io::backlog_cmd::set_gate_verify(
                                &file, &id, &spec,
                            )
                        }
                        PendingAction::SetAttr { attr, value } => {
                            agent_doc_element_backlog_io::backlog_cmd::set_attr(
                                &file,
                                agent_doc_element_backlog::backlog::TrackedWorkList::Backlog,
                                &attr,
                                value.as_deref(),
                            )
                        }
                        PendingAction::UnsetAttr { attr } => {
                            agent_doc_element_backlog_io::backlog_cmd::unset_attr(
                                &file,
                                agent_doc_element_backlog::backlog::TrackedWorkList::Backlog,
                                &attr,
                            )
                        }
                    },
                )
            },
        ),
        Commands::Icebox {
            file,
            force_disk,
            action,
        } => agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || {
                agent_doc_element_backlog_io::backlog_cmd::with_force_disk_pending_writes(
                    force_disk,
                    || match action {
                        PendingAction::Add { item } => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_add(&file, &item)
                        }
                        PendingAction::AddGated { item: _ } => {
                            anyhow::bail!(
                                "agent-doc icebox add-gated is not supported; use `agent-doc review add` for gated review work"
                            )
                        }
                        PendingAction::Upsert { .. } => {
                            anyhow::bail!(
                                "agent-doc icebox upsert is not supported; use `agent-doc backlog <FILE> upsert`"
                            )
                        }
                        PendingAction::Remove { target, contains } => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_remove(
                                &file, &target, contains,
                            )
                        }
                        PendingAction::Reap => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_reap(&file)
                        }
                        PendingAction::Backfill => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_backfill(&file)
                        }
                        PendingAction::Done { id } => {
                            agent_doc_element_backlog_io::backlog_cmd::done(&file, &id)
                        }
                        PendingAction::Reopen { id, queue } => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_reopen(
                                &file, &id, queue,
                            )
                        }
                        PendingAction::Requeue { .. } | PendingAction::KeepUnqueued { .. } => {
                            anyhow::bail!(
                                "agent-doc icebox requeue/keep-unqueued is not supported; parked icebox work has no queue head — use `agent-doc backlog <FILE> requeue|keep-unqueued`"
                            )
                        }
                        PendingAction::Edit { id, text } => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_edit(
                                &file, &id, &text,
                            )
                        }
                        PendingAction::Clear => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_clear(&file)
                        }
                        PendingAction::Reorder { ids } => {
                            let ids: Vec<String> = ids
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            agent_doc_element_backlog_io::backlog_cmd::icebox_reorder(&file, &ids)
                        }
                        PendingAction::List => {
                            agent_doc_element_backlog_io::backlog_cmd::icebox_list(&file)
                        }
                        PendingAction::ResolveGate { gate_type } => {
                            anyhow::bail!(
                                "agent-doc icebox resolve-gate is not supported for parked work (requested gate type `{gate_type}`)"
                            )
                        }
                        PendingAction::SetGateType { id, gate_type } => {
                            anyhow::bail!(
                                "agent-doc icebox set-gate-type is not supported for parked work (requested #{id} -> {gate_type})"
                            )
                        }
                        PendingAction::SetVerify { id, spec: _ } => {
                            anyhow::bail!(
                                "agent-doc icebox set-verify is not supported for parked work (requested #{id})"
                            )
                        }
                        PendingAction::SetAttr { attr, value } => {
                            agent_doc_element_backlog_io::backlog_cmd::set_attr(
                                &file,
                                agent_doc_element_backlog::backlog::TrackedWorkList::Icebox,
                                &attr,
                                value.as_deref(),
                            )
                        }
                        PendingAction::UnsetAttr { attr } => {
                            agent_doc_element_backlog_io::backlog_cmd::unset_attr(
                                &file,
                                agent_doc_element_backlog::backlog::TrackedWorkList::Icebox,
                                &attr,
                            )
                        }
                    },
                )
            },
        ),
        Commands::Review { action } => match action {
            ReviewAction::UngateTasks { file } => {
                let report = agent_doc_element_backlog_io::with_backlog_command_effects(
                    &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
                    || {
                        agent_doc_element_backlog_io::backlog_cmd::add_ungate_tasks_for_review(
                            &file,
                        )
                    },
                )?;
                println!("  scanned review: {} gated item(s)", report.scanned);
                println!("  added {} backlog ungate task(s)", report.added.len());
                println!("  (skipped {} already-tracked)", report.skipped.len());
                Ok(())
            }
            ReviewAction::List {
                file,
                gate_type,
                tag,
                has_next,
                no_next,
                json,
            } => {
                let filter = agent_doc_element_review::ReviewListFilter {
                    gate_type,
                    tag,
                    has_next: if has_next {
                        Some(true)
                    } else if no_next {
                        Some(false)
                    } else {
                        None
                    },
                };
                let items = agent_doc_element_backlog_io::with_backlog_command_effects(
                    &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
                    || agent_doc_element_backlog_io::backlog_cmd::list_review_items(&file, &filter),
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&items)?);
                } else if items.is_empty() {
                    println!("(no gated review items match)");
                } else {
                    for v in &items {
                        let gate = v
                            .gate_type
                            .as_deref()
                            .map(|g| format!(" [{g}]"))
                            .unwrap_or_default();
                        let tags = if v.tags.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", v.tags.join(" "))
                        };
                        println!("#{}{}  {}{}", v.id, gate, v.summary, tags);
                        if let Some(next) = &v.next {
                            println!("    → NEXT: {next}");
                        }
                    }
                    println!("\n{} gated review item(s)", items.len());
                }
                Ok(())
            }
            ReviewAction::SetAttr {
                file,
                attr,
                value,
                force_disk,
            } => agent_doc_element_backlog_io::with_backlog_command_effects(
                &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
                || {
                    agent_doc_element_backlog_io::backlog_cmd::with_force_disk_pending_writes(
                        force_disk,
                        || {
                            agent_doc_element_backlog_io::backlog_cmd::set_attr(
                                &file,
                                agent_doc_element_backlog::backlog::TrackedWorkList::Review,
                                &attr,
                                value.as_deref(),
                            )
                        },
                    )
                },
            ),
            ReviewAction::UnsetAttr {
                file,
                attr,
                force_disk,
            } => agent_doc_element_backlog_io::with_backlog_command_effects(
                &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
                || {
                    agent_doc_element_backlog_io::backlog_cmd::with_force_disk_pending_writes(
                        force_disk,
                        || {
                            agent_doc_element_backlog_io::backlog_cmd::unset_attr(
                                &file,
                                agent_doc_element_backlog::backlog::TrackedWorkList::Review,
                                &attr,
                            )
                        },
                    )
                },
            ),
        },
        Commands::Component { action } => match action {
            ComponentAction::Attr {
                file,
                component,
                id,
                occurrence,
                set,
                remove,
                dry_run,
            } => {
                let sets = set
                    .iter()
                    .map(|raw| agent_doc_queue_io::queue_attr::QueueAttrSet::parse(raw))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let selector = agent_doc_queue_io::component_attr::ComponentSelector {
                    component,
                    id,
                    occurrence,
                };
                let plan = agent_doc_queue_io::component_attr::edit_with_effects(
                    &CliQueueCommandEffects,
                    &file,
                    &selector,
                    &sets,
                    &remove,
                    dry_run,
                )?;
                let status = match (plan.changed, dry_run) {
                    (false, _) => "already satisfied",
                    (true, true) => "would change (dry run, not written)",
                    (true, false) => "updated",
                };
                println!(
                    "{}:{}: `agent:{}` attributes {status}",
                    file.display(),
                    plan.line,
                    plan.component,
                );
                if plan.changed {
                    println!("- {}", plan.before_marker);
                    println!("+ {}", plan.after_marker);
                }
                Ok(())
            }
        },
        Commands::Queue { action } => match action {
            QueueAction::Add {
                file,
                source,
                key,
                attach,
                json,
                text,
            } => {
                let text = if text.is_empty() {
                    let mut buffer = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer)
                        .context("queue add: read head text from stdin")?;
                    buffer
                } else {
                    text.join(" ")
                };
                let queue_effects = CliQueueCommandEffects;
                agent_doc_queue_io::queue_add::add(
                    &queue_effects,
                    &file,
                    &agent_doc_queue_io::queue_add::QueueAddRequest {
                        source: &source,
                        key: key.as_deref(),
                        text: &text,
                        attachments: &attach,
                    },
                    json,
                )
            }
            QueueAction::FollowUp {
                file,
                id,
                after,
                items,
            } => {
                let queue_effects = CliQueueCommandEffects;
                let write = agent_doc_queue_io::queue_add::add_followups_with_effects(
                    &queue_effects,
                    &file,
                    &id,
                    &after,
                    &items,
                )?;
                let updated = if write.consolidated > 0 {
                    format!(
                        "; updated {} existing ask(s) in place (#consolidateasks)",
                        write.consolidated
                    )
                } else {
                    String::new()
                };
                println!(
                    "{}: inserted {} follow-up head(s) after {:?} in queue id `{id}`{updated}",
                    file.display(),
                    write.appended,
                    after
                );
                Ok(())
            }
            QueueAction::ReclassifyFollowups { file, dry_run } => {
                let queue_effects = CliQueueCommandEffects;
                let rows = agent_doc_queue_io::queue_add::reclassify_followups_with_effects(
                    &queue_effects,
                    &file,
                    dry_run,
                )?;
                for row in &rows {
                    println!("- {}", row.after);
                }
                println!(
                    "{}: {} {} human-owned follow-up row(s) as `[operator-verify]` (#humanfollowupowner)",
                    file.display(),
                    if dry_run { "would tag" } else { "tagged" },
                    rows.len()
                );
                Ok(())
            }
            QueueAction::Claim {
                file,
                item,
                owner,
                ttl_secs,
                refresh,
                generation,
                stage,
                harness,
            } => {
                if refresh {
                    let mut claim = agent_doc_queue_io::queue_claim::refresh_attempt(
                        &file, &item, &owner, ttl_secs, generation,
                    )?;
                    if let Some(stage) = stage {
                        claim =
                            agent_doc_queue_io::queue_claim::record_stage(&file, &claim, stage)?;
                    }
                    let queue_effects = CliQueueCommandEffects;
                    agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
                        &queue_effects,
                        &file,
                        &claim.item_text,
                        false,
                    )?;
                    eprintln!(
                        "[queue] refreshed {:?} for {} generation {} until {} (running)",
                        claim.item_text, claim.owner, claim.generation, claim.expires_at_secs
                    );
                    return Ok(());
                }
                let queue_effects = CliQueueCommandEffects;
                let (outcome, claim) =
                    agent_doc_queue_io::queue_cmd::claim_with_runtime_projection_for_harness(
                        &queue_effects,
                        &file,
                        &item,
                        &owner,
                        ttl_secs,
                        harness.as_deref(),
                    )?;
                if outcome == agent_doc_queue::queue_claim::ClaimOutcome::Kept {
                    eprintln!(
                        "[queue] kept completion {:?} for {} generation {} stays reported; queue claim did not start a dispatch. Consume it after its one lineage receipt, or run `queue release --requeue` to dispatch again.",
                        claim.item_text, claim.owner, claim.generation
                    );
                    return Ok(());
                }
                let on_harness = claim
                    .dispatch_policy
                    .as_ref()
                    .and_then(|policy| policy.harness.as_deref())
                    .map(|harness| format!(" on {harness}"))
                    .unwrap_or_default();
                eprintln!(
                    "[queue] claimed {:?} for {} generation {} until {} ({:?}, dispatching{on_harness})",
                    claim.item_text, claim.owner, claim.generation, claim.expires_at_secs, outcome
                );
                let acknowledgement =
                    agent_doc_queue_io::queue_claim::dispatch_acknowledgement_obligation(
                        &file, &claim,
                    );
                if let Some(launch) = &acknowledgement.launch_command {
                    eprintln!(
                        "[queue] next: this row runs on another harness in its own agent (#agentownagent): {}. It reserves the spawn, launches the headless worker, binds it, and reports its result; never spawn it natively and never run `queue start` for it",
                        agent_doc_queue::stage_launch::launch_and_watch_guidance(
                            launch,
                            acknowledgement.watch_command.as_deref(),
                        ),
                    );
                    return Ok(());
                }
                eprintln!(
                    "[queue] next: reserve the exact native spawn with `{}`; after the harness returns its worker identity, run `{}`",
                    acknowledgement.brief_command, acknowledgement.start_command,
                );
                Ok(())
            }
            QueueAction::Start {
                file,
                item,
                owner,
                worker_id,
                generation,
                ttl_secs,
                worktree,
                branch,
                head,
            } => {
                let claim = agent_doc_queue_io::queue_claim::start_attempt(
                    &file, &item, &owner, &worker_id, ttl_secs, generation,
                )?;
                let queue_effects = CliQueueCommandEffects;
                agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
                    &queue_effects,
                    &file,
                    &claim.item_text,
                    false,
                )?;
                if worktree.is_some() || branch.is_some() || head.is_some() {
                    let content =
                        agent_doc_document_realtime_io::try_resolve_current_document_content(
                            &file,
                            "queue_start_handoff",
                        )?;
                    let recorded =
                        agent_doc_queue_io::cross_harness_handoff::record_start_location(
                            &file,
                            &content,
                            &claim,
                            worktree.as_deref(),
                            branch.as_deref(),
                            head.as_deref(),
                        )?;
                    eprintln!(
                        "[queue] handoff recorded session {} worker {} generation {} (#crossagenthandoff)",
                        recorded.key.session_id, recorded.key.worker_id, recorded.key.generation,
                    );
                }
                eprintln!(
                    "[queue] started {:?} for {} generation {} on worker {:?} until {} (running)",
                    claim.item_text,
                    claim.owner,
                    claim.generation,
                    worker_id,
                    claim.expires_at_secs,
                );
                Ok(())
            }
            QueueAction::Launch {
                file,
                item,
                owner,
                generation,
                cwd,
                add_dirs,
                context,
                detach,
                log,
                ttl_secs,
                headless,
                keep_open,
                isolated,
                idle_owed_secs,
                ready_timeout_secs,
            } => queue_launch::run(queue_launch::LaunchArgs {
                file,
                item,
                owner,
                generation,
                cwd,
                add_dirs,
                context,
                detach,
                log,
                ttl_secs,
                headless,
                keep_open,
                isolated,
                idle_owed_secs,
                ready_timeout_secs,
            }),
            QueueAction::Watch {
                file,
                item,
                all,
                lane,
                interval_ms,
                wait_start_secs,
            } => {
                let code = queue_launch::watch(queue_launch::WatchArgs {
                    file,
                    item,
                    all,
                    lane,
                    interval_ms,
                    wait_start_secs,
                })?;
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
            QueueAction::Show {
                file,
                item,
                generation,
                screen,
                attach,
            } => queue_launch_archive::show(&file, &item, generation, screen, attach),
            QueueAction::Hub { file, action } => {
                let file = std::fs::canonicalize(file)?;
                let hub = queue_hub::Hub::for_file(&file);
                let tmux = agent_doc_tmux_io::configured_tmux();
                match action {
                    QueueHubAction::Show => hub.set_visible(&tmux, true),
                    QueueHubAction::Hide => hub.set_visible(&tmux, false),
                    QueueHubAction::Next { wait_secs } => hub.next(&tmux, wait_secs),
                    QueueHubAction::Bind { id, worker_id } => hub.bind(&tmux, &id, &worker_id),
                    QueueHubAction::Failed { id, reason } => hub.failed(&tmux, &id, &reason),
                    QueueHubAction::Report { id, worker_id } => {
                        let report = std::io::read_to_string(std::io::stdin())?;
                        hub.report(&tmux, &id, &worker_id, &report)
                    }
                }
            }
            QueueAction::Handoff {
                file,
                all,
                to,
                item,
                owner,
                generation,
                worker,
                worktree,
                branch,
                head,
                worker_harness,
                owner_harness,
                worker_conversation,
            } => {
                if all {
                    return auto_handoff::run_cli(&file, to.as_deref());
                }
                let item = item.context("queue handoff needs --item")?;
                let owner = owner.context("queue handoff needs --owner")?;
                let generation = generation.context("queue handoff needs --generation")?;
                let worker = worker.context("queue handoff needs --worker")?;
                let worktree = worktree.context("queue handoff needs --worktree")?;
                let branch = branch.context("queue handoff needs --branch")?;
                let head = head.context("queue handoff needs --head")?;
                let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
                    &file,
                    "queue_handoff",
                )?;
                let recorded = agent_doc_queue_io::cross_harness_handoff::record(
                    &file,
                    &content,
                    agent_doc_queue_io::cross_harness_handoff::HandoffInput {
                        item,
                        owner,
                        generation,
                        worker_id: worker,
                        owner_harness,
                        worker_harness,
                        worker_conversation_id: worker_conversation,
                        worktree: Some(worktree.display().to_string()),
                        branch: Some(branch),
                        head: Some(head),
                    },
                )?;
                println!(
                    "session: {}\ndocument: {}\nitem: {}\nowner: {}\ngeneration: {}\nworker: {}\nworktree: {}\nbranch: {}\nhead: {}",
                    recorded.key.session_id,
                    recorded.key.document_path,
                    recorded.key.item,
                    recorded.key.owner,
                    recorded.key.generation,
                    recorded.key.worker_id,
                    recorded.worktree.as_deref().unwrap_or(""),
                    recorded.branch.as_deref().unwrap_or(""),
                    recorded.head.as_deref().unwrap_or(""),
                );
                Ok(())
            }
            QueueAction::Resume {
                file,
                item,
                owner,
                generation,
                worker,
                harness,
                conversation,
            } => {
                let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
                    &file,
                    "queue_resume",
                )?;
                let key_complete = matches!(
                    (&item, &owner, generation, &worker),
                    (Some(_), Some(_), Some(_), Some(_))
                );
                let key_absent = matches!(
                    (&item, &owner, generation, &worker),
                    (None, None, None, None)
                );
                if key_complete {
                    let decision = agent_doc_queue_io::cross_harness_handoff::resume_by_key(
                        &file,
                        &content,
                        item.as_deref().unwrap_or(""),
                        owner.as_deref().unwrap_or(""),
                        generation.unwrap_or(0),
                        worker.as_deref().unwrap_or(""),
                    )?;
                    print_cross_harness_resume(&file, decision)?;
                } else if !key_absent {
                    anyhow::bail!(
                        "queue resume needs --item --owner --generation --worker, or --conversation with --harness"
                    );
                } else if let (Some(harness), Some(conversation)) = (harness, conversation) {
                    let decision = agent_doc_queue_io::cross_harness_handoff::refuse_conversation(
                        &file,
                        &harness,
                        &conversation,
                    )?;
                    print_cross_harness_resume(&file, decision)?;
                } else {
                    anyhow::bail!(
                        "queue resume needs --item --owner --generation --worker, or --conversation with --harness"
                    );
                }
                Ok(())
            }
            QueueAction::Control {
                file,
                item,
                owner,
                generation,
                worker,
                from_harness,
                owner_harness,
                message,
                list,
            } => {
                if list {
                    let inbox = agent_doc_queue_io::cross_harness_handoff::list_inbox(&file)?;
                    if inbox.is_empty() {
                        println!("inbox: empty");
                    }
                    for message in inbox {
                        println!(
                            "inbox: from {} to {} owner {} generation {} worker {}\n{}",
                            message.from_harness,
                            message.owner_harness,
                            message.owner,
                            message.generation,
                            message.worker_id,
                            message.message,
                        );
                    }
                    return Ok(());
                }
                let (
                    Some(item),
                    Some(owner),
                    Some(generation),
                    Some(worker),
                    Some(from_harness),
                    Some(owner_harness),
                    Some(message),
                ) = (
                    item,
                    owner,
                    generation,
                    worker,
                    from_harness,
                    owner_harness,
                    message,
                )
                else {
                    anyhow::bail!(
                        "queue control needs --item --owner --generation --worker --from-harness --owner-harness --message, or --list"
                    );
                };
                let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
                    &file,
                    "queue_control",
                )?;
                match agent_doc_queue_io::cross_harness_handoff::post_control(
                    &file,
                    &content,
                    agent_doc_queue_io::cross_harness_handoff::ControlInput {
                        item,
                        owner,
                        generation,
                        worker_id: worker,
                        from_harness,
                        owner_harness,
                        message,
                    },
                )? {
                    agent_doc_queue_io::cross_harness_handoff::ControlPost::Native { tool } => {
                        println!("native tool: {tool}. Same-harness delivery is not stored.");
                    }
                    agent_doc_queue_io::cross_harness_handoff::ControlPost::Stored(stored) => {
                        println!(
                            "inbox: stored for owning session {} from {}",
                            stored.owner_harness, stored.from_harness
                        );
                    }
                }
                Ok(())
            }
            QueueAction::Release {
                file,
                item,
                requeue,
                generation,
                spawn_failed,
            } => {
                use agent_doc_queue_io::claim_release_receipt::{ReleaseKind, release_attempt};
                let kind = if requeue {
                    ReleaseKind::Requeue
                } else {
                    ReleaseKind::Reported
                };
                let released = if let Some(reason) = spawn_failed.as_deref() {
                    Some(
                        agent_doc_queue_io::queue_claim::confirm_native_spawn_failed(
                            &file,
                            &item,
                            generation.context("missing native spawn generation")?,
                            reason,
                        )?,
                    )
                } else {
                    release_attempt(&file, &item, kind, generation)?
                };
                if let Some(claim) = released.as_ref() {
                    let queue_effects = CliQueueCommandEffects;
                    agent_doc_queue_io::queue_cmd::project_claim_item_runtime_state_with_effects(
                        &queue_effects,
                        &file,
                        &claim.item_text,
                        requeue,
                    )?;
                }
                match released {
                    Some(claim) if requeue => eprintln!(
                        "[queue] released {:?} (owner {}) for requeue; the line is dispatchable to a new worker again",
                        claim.item_text, claim.owner
                    ),
                    Some(claim) => {
                        eprintln!(
                            "[queue] released {:?} (owner {})",
                            claim.item_text, claim.owner
                        );
                        // `#reportedrelease`: the line is still queued and its
                        // answer is not in the document. Hand the persistence
                        // step back at the edge where it gets dropped.
                        let released_content = std::fs::read_to_string(&file).ok();
                        eprintln!(
                            "[queue] next: {}",
                            agent_doc_queue::claim_release_receipt::persist_reported_instruction_in(
                                released_content.as_deref(),
                                &file.display().to_string(),
                                &claim.item_text,
                                &claim.owner,
                                Some(claim.generation),
                            )
                        );
                    }
                    None => eprintln!("[queue] no claim on {item:?}; nothing to release"),
                }
                emit_subagent_pool_refill(
                    &file,
                    agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                );
                Ok(())
            }
            QueueAction::Legend { line, markdown } => {
                if line {
                    println!(
                        "{}",
                        agent_doc_frontmatter::frontmatter::queue_marker_legend_line()
                    );
                } else if markdown {
                    print!(
                        "{}",
                        agent_doc_frontmatter::frontmatter::queue_marker_legend_markdown_table()
                    );
                } else {
                    println!(
                        "{}",
                        agent_doc_frontmatter::frontmatter::queue_marker_legend_help_for(
                            agent_doc_frontmatter::frontmatter::queue_icons()
                        )
                    );
                }
                Ok(())
            }
            QueueAction::Schedule { file, json } => {
                let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
                    &file,
                    "queue_schedule_status",
                )?;
                let report = agent_doc_queue_io::queue_schedule::schedule_status(&file, &content)?;
                if json {
                    println!("{}", serde_json::to_string(&report)?);
                } else {
                    println!(
                        "{}",
                        agent_doc_queue_io::queue_schedule::render_schedule_report(&file, &report)
                    );
                }
                Ok(())
            }
            QueueAction::Attr {
                file,
                id,
                set,
                remove,
            } => {
                let sets = set
                    .iter()
                    .map(|raw| agent_doc_queue_io::queue_attr::QueueAttrSet::parse(raw))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let queue_effects = CliQueueCommandEffects;
                let changed = agent_doc_queue_io::queue_attr::edit_with_effects(
                    &queue_effects,
                    &file,
                    &id,
                    &sets,
                    &remove,
                )?;
                println!(
                    "{}: queue id `{id}` attributes {}",
                    file.display(),
                    if changed {
                        "updated"
                    } else {
                        "already satisfied"
                    }
                );
                Ok(())
            }
            QueueAction::Edit {
                file,
                id,
                line,
                row,
                find,
                expect,
                text,
                delete,
                dry_run,
                json,
            } => {
                use agent_doc_queue::row_edit::{RowEditOp, RowEditSelector};
                let selector = match (line, row, find) {
                    (Some(line), _, _) => RowEditSelector::Line(line),
                    (None, under, Some(text)) => RowEditSelector::Find { text, under },
                    (None, Some(row), None) => RowEditSelector::Row(row),
                    (None, None, None) => anyhow::bail!(
                        "queue edit: select the line with `--line N`, `--row ID`, or `--find TEXT`"
                    ),
                };
                let op = match (delete, text) {
                    (true, _) => RowEditOp::Delete,
                    (false, Some(text)) => RowEditOp::Replace(text),
                    (false, None) => anyhow::bail!("queue edit: give `--text TEXT` or `--delete`"),
                };
                let plan = agent_doc_queue_io::queue_row_edit::edit_with_effects(
                    &CliQueueCommandEffects,
                    &file,
                    id.as_deref(),
                    &selector,
                    expect.as_deref(),
                    &op,
                    dry_run,
                )?;
                if json {
                    let mut value = serde_json::to_value(&plan)?;
                    value["applied"] = serde_json::Value::Bool(plan.changed && !dry_run);
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else if dry_run && plan.changed {
                    print!(
                        "(dry run) {}",
                        agent_doc_queue::row_edit::render_row_edit_report(
                            &file.display().to_string(),
                            &plan
                        )
                    );
                } else {
                    print!(
                        "{}",
                        agent_doc_queue::row_edit::render_row_edit_report(
                            &file.display().to_string(),
                            &plan
                        )
                    );
                }
                Ok(())
            }
            QueueAction::Disregard {
                file,
                item,
                dispatch,
            } => {
                let target = match (item, dispatch) {
                    (Some(item), false) => {
                        agent_doc_queue::blocker_disregard::DisregardTarget::Item(item)
                    }
                    (None, true) => agent_doc_queue::blocker_disregard::DisregardTarget::Dispatch,
                    (None, false) => {
                        agent_doc_queue::blocker_disregard::DisregardTarget::AllInvented
                    }
                    (Some(_), true) => {
                        anyhow::bail!("queue disregard: `--item` and `--dispatch` conflict")
                    }
                };
                let queue_effects = CliQueueCommandEffects;
                let plan = agent_doc_queue_io::blocker_disregard::edit_with_effects(
                    &queue_effects,
                    &file,
                    target,
                )?;
                if !plan.changed {
                    println!("{}: nothing to disregard", file.display());
                } else {
                    for line in &plan.disregarded {
                        println!("disregarded {line}");
                    }
                    for (label, reason) in &plan.kept {
                        println!("kept {label}: {reason}");
                    }
                }
                Ok(())
            }
            QueueAction::ReportComplete {
                file,
                item,
                generation,
                publication_state,
                prose_only,
                source_repo,
                source_sha,
                sink_repo,
                sink_ref,
                worktree,
                branch,
                base_sha,
                pushed_ref,
                response,
                response_file,
            } => {
                let response = match (response, response_file) {
                    (Some(response), _) => response,
                    (None, Some(path)) => std::fs::read_to_string(&path).with_context(|| {
                        format!("cannot read --response-file {}", path.display())
                    })?,
                    (None, None) => anyhow::bail!("queue report-complete needs --response"),
                };
                anyhow::ensure!(
                    !response.trim().is_empty(),
                    "subagent completion response must not be empty"
                );
                // `#harnessquotaexhausted`: a limit notice is not a report. A
                // delivered result (a source commit in a sink) is, whatever its
                // prose ends with.
                let delivered = source_sha.is_some() && sink_ref.is_some();
                if !delivered
                    && let Some(limit) =
                        agent_doc_harness::usage_limit::worker_handback_usage_limit(&response)
                {
                    let claim = queue_completion_feedback::block_worker_on_quota(
                        &file,
                        &item,
                        generation,
                        &limit,
                        None,
                        worktree.as_deref(),
                        branch.as_deref(),
                    )?;
                    print_worker_quota_blocked(&file, &claim)?;
                    return Ok(());
                }
                // `#externalblockerhandback`: a hand-back that names an outside
                // dependency parks the row behind it before any completion gate
                // can requeue it as unfinished work.
                if !delivered
                    && let Some(park) = queue_completion_feedback::park_external_blocker_hand_back(
                        &file, &item, generation, &response,
                    )?
                {
                    let queue_effects = CliQueueCommandEffects;
                    agent_doc_queue_io::queue_cmd::project_claim_runtime_state_with_effects(
                        &queue_effects,
                        &file,
                        None,
                    )?;
                    let linked = match park.relinked_row.as_deref() {
                        Some(row) if park.created_item => format!(
                            " The row had no tracked item, so backlog item #{} was added and the row now reads {row:?}.",
                            park.tracked_id
                        ),
                        _ => String::new(),
                    };
                    match park.blocker.until.as_ref() {
                        Some(condition) => eprintln!(
                            "[queue] hand-back for {:?} (owner {}, generation {}) waits until {}: {} (#externalblockerhandback, #untilcondition). Recorded `{}` on tracked item #{} and released the attempt.{linked} The row projects ⛔ ⟦blocked by {}⟧, no drain or dispatch offers it, and closeout counts it as blocked. Background maintenance evaluates the condition with no model turn and returns the row to 📥 once it observes it true; editing the clause or `agent-doc queue disregard` naming `{}` also releases it. Do not fail or redispatch the row.",
                            park.claim.item_text,
                            park.claim.owner,
                            park.claim.generation,
                            condition.key(),
                            park.blocker.reason,
                            park.blocker.clause(),
                            park.tracked_id,
                            park.blocker.blocker_label(),
                            park.blocker.blocker_label(),
                        ),
                        None => eprintln!(
                            "[queue] hand-back for {:?} (owner {}, generation {}) is blocked behind #{}: {} (#externalblockerhandback). Recorded `{}` on tracked item #{} and released the attempt.{linked} The row projects ⛔, no drain or dispatch offers it, and closeout counts it as blocked. It returns to 📥 when that blocker resolves: the clause changes, the decision graph settles #{} (its linked pull request closes), or `agent-doc queue disregard` names the edge. Do not fail or redispatch the row.",
                            park.claim.item_text,
                            park.claim.owner,
                            park.claim.generation,
                            park.blocker.id,
                            park.blocker.reason,
                            park.blocker.clause(),
                            park.tracked_id,
                            park.blocker.id,
                        ),
                    }
                    emit_subagent_pool_refill(
                        &file,
                        agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                    );
                    return Ok(());
                }
                // `#goalpresetterminal`: a goal-loop row's hand-back without a
                // declared final state is an interrupted loop. Keep the same
                // row open, requeue the attempt, and carry the hand-back to the
                // next worker instead of reporting it as complete.
                // `#presetorder`: the push this report's own provenance
                // names can settle the row's push stage once verified.
                let reported_push = match (&source_repo, &source_sha, &pushed_ref) {
                    (Some(repo), Some(sha), Some(pushed)) => {
                        Some(queue_completion_feedback::ReportedPush {
                            source_repo: repo.clone(),
                            source_sha: sha.clone(),
                            pushed_ref: pushed.clone(),
                        })
                    }
                    _ => None,
                };
                if let Some(requeue) =
                    queue_completion_feedback::requeue_nonterminal_goal_hand_back_reporting(
                        &file,
                        &item,
                        generation,
                        &response,
                        reported_push.as_ref(),
                    )?
                {
                    let queue_effects = CliQueueCommandEffects;
                    agent_doc_queue_io::queue_cmd::project_claim_runtime_state_with_effects(
                        &queue_effects,
                        &file,
                        None,
                    )?;
                    if requeue.address_effect_unproven && !requeue.address_fix_pending {
                        eprintln!(
                            "[queue] address hand-back for {:?} (owner {}, generation {}) claimed completion without an observed pull-request head change, review reply, description edit, conversation reply, or nothing to address on the current head; the row stays open and the attempt was requeued (#addressproof). Next: {} and dispatch the same row; its brief carries this hand-back. `FIX-ON-HEAD` and `NO-WRITTEN-FIX` are not that observation. Commit the written fix onto the pull-request head, post the review reply, or, when the review asked for a description change, republish the description or answer in the pull-request conversation from this account. A no-op address settles once the current head has no unresolved review thread, no changes-requested review, no unanswered pull-request conversation comment (#addressconversation), and no failing or unfinished required check (#noopaddress); a state that waits on a reviewer is a prompt-blocker with **Evidence:**. Only when resolution fails, end the row as terminal ❌ with `agent-doc queue fail <FILE> --item <row> --reason <why> --attempted <what was tried>` (#queuefail). Never ask the operator to delete or edit the row.",
                            requeue.claim.item_text,
                            requeue.claim.owner,
                            requeue.claim.generation,
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &requeue.claim.item_text,
                            ),
                        );
                        emit_subagent_pool_refill(
                            &file,
                            agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                        );
                    } else if requeue.address_fix_pending {
                        eprintln!(
                            "[queue] address hand-back for {:?} (owner {}, generation {}) does not land the review's written fix on the current head; the row stays open and the attempt was requeued (#reviewfixonhead). Next: {} and dispatch the same row; its brief carries this hand-back. Land the written fix, then finish with `FIX-ON-HEAD <review-url> head=<sha>`. If every review states no code change, do not invent a commit; finish with `NO-WRITTEN-FIX head=<sha>` so a row that also names `#adversarial-pr` continues to that review. A later review does not replace that fix.",
                            requeue.claim.item_text,
                            requeue.claim.owner,
                            requeue.claim.generation,
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &requeue.claim.item_text,
                            ),
                        );
                        emit_subagent_pool_refill(
                            &file,
                            agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                        );
                    } else if requeue.answered_blocked_review {
                        if requeue.suppress_immediate_refill {
                            eprintln!(
                                "[queue] operator order {:?} (owner {}, generation {}) handed back BLOCKED on a human review the preset already answers (#operatororderclosed). The row stays open. It is not an operator question. Address the review and resolve its threads. Do not dismiss it. Do not post another human review when the current head already has one. The pull-request response that says why the work is not progressing is already written; do not post it again.",
                                requeue.claim.item_text,
                                requeue.claim.owner,
                                requeue.claim.generation,
                            );
                        } else {
                            eprintln!(
                                "[queue] operator order {:?} (owner {}, generation {}) handed back BLOCKED on a human review the preset already answers (#operatororderclosed). The row stays open. It is not an operator question. Address the review and resolve its threads. Do not dismiss it. Do not post another human review when the current head already has one. Still write the response on the pull request, and that response says why the work is not progressing. Next: {} and dispatch the same row.",
                                requeue.claim.item_text,
                                requeue.claim.owner,
                                requeue.claim.generation,
                                agent_doc_queue_io::subagent_dispatch::claim_command(
                                    &file.display().to_string(),
                                    &requeue.claim.item_text,
                                ),
                            );
                            emit_subagent_pool_refill(
                                &file,
                                agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                            );
                        }
                    } else if requeue.inline_threads_pending {
                        eprintln!(
                            "[queue] hand-back for {:?} (owner {}, generation {}) left a root inline discussion thread off the current head; the row stays open and the attempt was requeued (#addressinline). Query `gh api repos/<owner>/<repo>/pulls/<number>/comments`. Land each root thread's written fix on the exact current head, address the thread, and resolve it. Do not dismiss a thread. Finish with `THREAD-FIX-ON-HEAD <discussion-url> head=<sha> resolved` for every root thread whose written fix is on that head, or `THREAD-NO-FIX <discussion-url> head=<sha> resolved` when the root thread states no code change, or `INLINE-THREADS-LOADED 0 head=<sha>` when that query returned no root comments. Do not invent a code change. Next: {} and dispatch the same row; its brief carries this hand-back.",
                            requeue.claim.item_text,
                            requeue.claim.owner,
                            requeue.claim.generation,
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &requeue.claim.item_text,
                            ),
                        );
                        emit_subagent_pool_refill(
                            &file,
                            agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                        );
                    } else if let Some(next) = requeue.next_ordered_preset.as_deref() {
                        eprintln!(
                            "[queue] ordered-preset hand-back for {:?} (owner {}, generation {}) left {next} unmet (#presetorder). A settled earlier preset, including a no-change address half (`NO-WRITTEN-FIX`), is not permission to skip the next preset. The row stays open and the attempt was requeued. Next: {} and dispatch the same row; its brief carries this hand-back. Run {next} before reporting complete.",
                            requeue.claim.item_text,
                            requeue.claim.owner,
                            requeue.claim.generation,
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &requeue.claim.item_text,
                            ),
                        );
                        emit_subagent_pool_refill(
                            &file,
                            agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                        );
                    } else {
                        eprintln!(
                            "[queue] goal-loop hand-back for {:?} (owner {}, generation {}) does not begin with REVIEW-CLEAN or BLOCKED ({}); the row stays open and the hand-back was returned to the owning session inbox, not consumed (#goalpresetterminal, #crossagenthandoff). A prose hand-back leaves the row open. It is not prose_consume. Next: {} and the owning session continues the same row; its brief carries this hand-back. Do not close the row until a response line begins with REVIEW-CLEAN or BLOCKED.",
                            requeue.claim.item_text,
                            requeue.claim.owner,
                            requeue.claim.generation,
                            requeue.final_states.join(", "),
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &requeue.claim.item_text,
                            ),
                        );
                        emit_subagent_pool_refill(
                            &file,
                            agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                        );
                    }
                    Ok(())
                } else if let Some(pressure) =
                    queue_completion_feedback::requeue_prompt_pressure_hand_back(
                        &file, &item, generation, &response, delivered,
                    )?
                {
                    let queue_effects = CliQueueCommandEffects;
                    agent_doc_queue_io::queue_cmd::project_claim_runtime_state_with_effects(
                        &queue_effects,
                        &file,
                        Some(pressure.claim.item_text.as_str()),
                    )?;
                    if let Some(evidence) = pressure.external_evidence.as_deref() {
                        eprintln!(
                            "[queue] external blocker for {:?} (owner {}, generation {}) holds the row at review #{}. Current evidence: {evidence}. Complete by: {}. Redispatch and refresh wait for changed evidence.",
                            pressure.claim.item_text,
                            pressure.claim.owner,
                            pressure.claim.generation,
                            pressure.review_id.as_deref().unwrap_or(""),
                            pressure.complete_by,
                        );
                    } else if pressure.kind
                        == agent_doc_queue::goal_preset_terminal::PromptPressureKind::Review
                    {
                        eprintln!(
                            "[queue] prompt hand-back for {:?} (owner {}, generation {}) returned review #{} and was hoisted to the front of agent:review (#promptpressure). The incomplete work is: {}. Complete by: {}. The row stays open and is not dispatchable until that review is resolved. Do not dispatch this row.",
                            pressure.claim.item_text,
                            pressure.claim.owner,
                            pressure.claim.generation,
                            pressure.review_id.as_deref().unwrap_or(""),
                            pressure.incomplete,
                            pressure.complete_by,
                        );
                    } else if pressure.close_pressure {
                        eprintln!(
                            "[queue] prompt hand-back for {:?} (owner {}, generation {}) does not show a pull request this turn created; the row stays open and the attempt was requeued (#closepressure). Citing a pull request that already existed does not complete the task; a pull request an earlier attempt of this same row opened does, when a recorded receipt or its creation during that attempt proves it (#attemptlineage). Create the pull request and include its URL as the effect this turn opened, or return only the review structure. Next: {} and dispatch the same row.",
                            pressure.claim.item_text,
                            pressure.claim.owner,
                            pressure.claim.generation,
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &pressure.claim.item_text,
                            ),
                        );
                    } else {
                        eprintln!(
                            "[queue] prompt hand-back for {:?} (owner {}, generation {}) does not complete the prompt; the row stays open and the attempt was requeued, so it is dispatchable again (#promptpressure). Next: {} and dispatch the same row. Finish the prompt, or return only the review structure. A prose blocker in agent:exchange does not complete the prompt.",
                            pressure.claim.item_text,
                            pressure.claim.owner,
                            pressure.claim.generation,
                            agent_doc_queue_io::subagent_dispatch::claim_command(
                                &file.display().to_string(),
                                &pressure.claim.item_text,
                            ),
                        );
                    }
                    emit_subagent_pool_refill(
                        &file,
                        agent_doc_queue::subagent_pool::PoolRefillTrigger::Release,
                    );
                    Ok(())
                } else {
                    let has_repository_result = publication_state.is_some()
                        || source_repo.is_some()
                        || source_sha.is_some()
                        || sink_repo.is_some()
                        || sink_ref.is_some()
                        || worktree.is_some()
                        || branch.is_some()
                        || base_sha.is_some()
                        || pushed_ref.is_some();
                    anyhow::ensure!(
                        prose_only ^ has_repository_result,
                        "queue report-complete requires exactly one result class: --prose-only, or explicit repository provenance (--source-repo, --source-sha, --sink-repo, --sink-ref)"
                    );
                    let repository = if has_repository_result {
                        Some(queue_completion_feedback::RepositoryCompletion {
                            source_repo: source_repo
                                .context("repository completion requires explicit --source-repo")?,
                            source_sha: source_sha
                                .context("repository completion requires explicit --source-sha")?,
                            sink_repo: sink_repo
                                .context("repository completion requires explicit --sink-repo")?,
                            sink_ref: sink_ref.context(
                                "repository completion requires explicit designated --sink-ref",
                            )?,
                            worktree,
                            branch,
                            base_sha,
                            pushed_ref,
                        })
                    } else {
                        None
                    };
                    // `#reportcompletenomatch`: no matching subagent claim is
                    // an error that names the candidate rows and claims.
                    let mut outcome = queue_completion_feedback::report_complete(
                        &file,
                        &item,
                        generation,
                        publication_state,
                        repository.as_ref(),
                        &response,
                    )?;
                    if outcome.structural_context {
                        eprintln!(
                            "[queue] retained the worker response and lineage for {:?} (owner {}, generation {}). The original row is now context. Read the report with `agent-doc queue claims {:?}` and the repository evidence with `agent-doc queue lineage {:?}`.",
                            outcome.claim.item_text,
                            outcome.claim.owner,
                            outcome.claim.generation,
                            file,
                            file,
                        );
                        emit_subagent_pool_refill(
                            &file,
                            agent_doc_queue::subagent_pool::PoolRefillTrigger::ReportComplete,
                        );
                        return Ok(());
                    }
                    // The report is durable now. Say so
                    // before the mechanical closeout, which reads the document
                    // through the controller and can run for minutes on a busy
                    // one; a caller that gives up on it must still learn the
                    // report landed (haiven-dev 2026-11-23: an accepted
                    // `durablecred` report printed nothing while closeout waited).
                    eprintln!(
                        "[queue] recorded subagent completion feedback for {:?} (owner {}, generation {}){}; running the mechanical closeout next",
                        outcome.claim.item_text,
                        outcome.claim.owner,
                        outcome.claim.generation,
                        outcome
                            .intent_id
                            .as_deref()
                            .map(|intent| format!(" as retained intent {intent}"))
                            .unwrap_or_default(),
                    );
                    // `#patchruncomponent` part c: say only what landed. A concurrent
                    // operator edit to the queue can drop the report's rows;
                    // place them again now, while the origin row is still live.
                    queue_completion_feedback::settle_handback_followups(
                        &file,
                        &CliQueueCommandEffects,
                        &outcome.claim.item_text,
                        &mut outcome.followups,
                    );
                    // `#losefollowrows`: a strike would leave the missing rows no
                    // live origin to be placed after, so nothing closes until
                    // they land.
                    let closeout_pass = if outcome.followups.refused_items.is_empty() {
                        queue_completion_feedback::close_mechanical_reported_rows(
                            &file,
                            &CliQueueCommandEffects,
                        )
                    } else {
                        Err(anyhow::anyhow!(
                            "{} follow-up row(s) are not in the queue yet (#losefollowrows)",
                            outcome.followups.refused_items.len()
                        ))
                    };
                    let mechanical = match closeout_pass {
                        Ok(outcomes) => outcomes,
                        Err(error) => {
                            eprintln!(
                                "[queue] mechanical reported closeout did not run for {}: {error:#}",
                                file.display()
                            );
                            Vec::new()
                        }
                    };
                    let this_closed = mechanical.iter().any(|row| {
                        row.closed()
                            && row.owner == outcome.claim.owner
                            && row.generation == outcome.claim.generation
                    });
                    // `#closeoutguidanceagree`: the same strike session-check and
                    // the Stop hook name for this exact attempt.
                    let closeout_content = std::fs::read_to_string(&file).ok();
                    let closeout =
                        agent_doc_queue::claim_release_receipt::queue_line_closeout_for_claim_in(
                            closeout_content.as_deref(),
                            &file.display().to_string(),
                            &outcome.claim,
                        );
                    let next =
                        match agent_doc_queue_io::queue_lineage::require_integrated_claim_repo_work(
                            &file,
                            &outcome.claim,
                        ) {
                            Ok(()) => format!(
                                "integration proof is verified (or this attempt is declared prose-only); now run: {closeout}"
                            ),
                            Err(err) => {
                                if closeout_content.as_deref().is_some_and(|content| {
                                    agent_doc_queue::followup_owner::document_agent_is_grok(content)
                                }) {
                                    format!(
                                        "integration is not the main agent's work (#grokthinmain): {err} Dispatch that integration to a background subagent and end the turn. Do not merge, build, test, or install in this session."
                                    )
                                } else {
                                    err.to_string()
                                }
                            }
                        };
                    // Again after the closeout: its write, or the retained
                    // projection it waited on, can drop rows that read as
                    // landed (or pending) before it ran.
                    queue_completion_feedback::settle_handback_followups(
                        &file,
                        &CliQueueCommandEffects,
                        &outcome.claim.item_text,
                        &mut outcome.followups,
                    );
                    let followups = queue_completion_feedback::describe_handback_followups(
                        &file,
                        &outcome.claim.item_text,
                        &outcome.followups,
                    );
                    if this_closed {
                        eprintln!(
                            "[queue] subagent completion feedback {} for {:?} (owner {}, generation {}); the binary completed the mechanical closeout. The response is in the document and the row is no longer reported.{followups}",
                            if outcome.appended {
                                "accepted"
                            } else if outcome.replaced {
                                "updated"
                            } else {
                                "already present"
                            },
                            outcome.claim.item_text,
                            outcome.claim.owner,
                            outcome.claim.generation,
                        );
                    } else {
                        eprintln!(
                            "[queue] subagent completion feedback {} for {:?} (owner {}, generation {}); awaiting integration. A worker report, side-worktree commit, or published side branch is not terminal completion; verify the authorized delivery boundary and commit reachability.{followups} Next: {}{}",
                            if outcome.appended {
                                "accepted"
                            } else if outcome.replaced {
                                "updated"
                            } else {
                                "already present"
                            },
                            outcome.claim.item_text,
                            outcome.claim.owner,
                            outcome.claim.generation,
                            next,
                            if outcome.projection_pending {
                                format!(
                                    "; visible projection pending{} — open the document in the active editor/project, then run `agent-doc queue repair-projection {:?}`",
                                    outcome
                                        .intent_id
                                        .as_deref()
                                        .map(|intent| format!(" (intent {intent})"))
                                        .unwrap_or_default(),
                                    file,
                                )
                            } else {
                                String::new()
                            },
                        );
                    }
                    // `#subagentworkpool`: the report freed a pool slot; hand
                    // the coordinator the refill before it starts integrating.
                    emit_subagent_pool_refill(
                        &file,
                        agent_doc_queue::subagent_pool::PoolRefillTrigger::ReportComplete,
                    );
                    // `#losefollowrows`: the report is recorded, but work it
                    // handed back is tracked nowhere until these rows land.
                    if let Some(missing) = outcome.followups.unlanded_rows_error() {
                        anyhow::bail!(missing);
                    }
                    Ok(())
                }
            }
            QueueAction::Freeze {
                file,
                item,
                generation,
                reason,
            } => {
                let claim = agent_doc_queue_io::queue_claim::freeze_attempt(
                    &file, &item, generation, &reason,
                )?;
                // `#q-9f8f5f60c2c3`: the frozen row's glyph changes now, not at
                // the next cycle.
                agent_doc_queue_io::lifecycle_projection::project_after_transition(
                    &file,
                    &claim.item_text,
                    "queue_freeze",
                    agent_doc_queue_io::lifecycle_projection::LifecycleProjectionFallback::Inline(
                        &CliQueueCommandEffects,
                    ),
                );
                eprintln!(
                    "[queue] froze {:?} (owner {}, generation {}); its work-pool slot is free. The authoritative refill below runs failed-continue recovery: if it offers this item, use its exact claim / brief / start commands for a fresh generation; do not reuse the frozen generation's start command.",
                    claim.item_text, claim.owner, claim.generation,
                );
                emit_subagent_pool_refill(
                    &file,
                    agent_doc_queue::subagent_pool::PoolRefillTrigger::Frozen,
                );
                Ok(())
            }
            QueueAction::Pool { file, json } => {
                let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
                    &file,
                    "queue_subagent_pool",
                )?;
                let refill = agent_doc_queue_io::subagent_pool::pool_refill_for_content(
                    &file,
                    &content,
                    agent_doc_queue::subagent_pool::PoolRefillTrigger::Plan,
                )?;
                if json {
                    println!("{}", serde_json::to_string(&refill)?);
                } else {
                    println!(
                        "{}",
                        refill.render().unwrap_or_else(|| {
                            "[queue] no subagent work pool: no `subagents` queue and no dispatchable subagent head".to_string()
                        })
                    );
                }
                Ok(())
            }
            QueueAction::Recovery { file, json } => {
                let projection = agent_doc_queue_io::restart_journal::reconcile(
                    &file,
                    agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
                )?;
                if json {
                    println!("{}", serde_json::to_string(&projection)?);
                } else {
                    println!(
                        "{}",
                        agent_doc_queue_io::restart_journal::recovery_status_line(&projection)
                            .unwrap_or_else(|| "[recovery] no resumable work".to_string())
                    );
                }
                Ok(())
            }
            QueueAction::ReportQuotaBlocked {
                file,
                item,
                generation,
                harness,
                worktree,
                branch,
                evidence,
            } => {
                anyhow::ensure!(
                    !evidence.trim().is_empty(),
                    "report-quota-blocked needs the --evidence the harness returned"
                );
                let limit = agent_doc_harness::usage_limit::worker_handback_usage_limit(&evidence)
                    .unwrap_or_else(|| {
                        agent_doc_harness::usage_limit::HarnessUsageLimit::reported(&evidence)
                    });
                let claim = queue_completion_feedback::block_worker_on_quota(
                    &file,
                    &item,
                    generation,
                    &limit,
                    harness.as_deref(),
                    worktree.as_deref(),
                    branch.as_deref(),
                )?;
                print_worker_quota_blocked(&file, &claim)?;
                Ok(())
            }
            QueueAction::RepairCompletionFeedback { file } => {
                let outcome = queue_completion_feedback::repair_legacy_completion_feedback(&file)?;
                eprintln!(
                    "[queue] completion feedback repair {} ({} artifact{} repaired); cycle and claims unchanged",
                    if outcome.accepted {
                        "accepted"
                    } else {
                        "not needed"
                    },
                    outcome.repaired,
                    if outcome.repaired == 1 { "" } else { "s" },
                );
                Ok(())
            }
            QueueAction::RepairStaleCompletion {
                file,
                apply,
                keys,
                project_root,
            } => {
                if let Some(root) = project_root {
                    queue_completion_feedback::print_stale_completion_scan(&root);
                    return Ok(());
                }
                let file = file.context("a FILE or --project-root is required")?;
                let keys = keys.into_iter().collect();
                let report =
                    queue_completion_feedback::repair_stale_completion(&file, apply, &keys)?;
                queue_completion_feedback::print_stale_completion_report(&report);
                Ok(())
            }
            QueueAction::RepairCompletionCells { file, apply, keys } => {
                let keys = keys.into_iter().collect();
                let report =
                    queue_completion_feedback::restore_completion_cells(&file, apply, &keys)?;
                queue_completion_feedback::print_completion_cell_restore_report(&report);
                Ok(())
            }
            QueueAction::CloseReported { file } => {
                let outcomes = queue_completion_feedback::close_mechanical_reported_rows(
                    &file,
                    &CliQueueCommandEffects,
                )?;
                queue_completion_feedback::print_mechanical_closeout(&file, &outcomes);
                Ok(())
            }
            QueueAction::RepairProjection { file } => {
                let queue_effects = CliQueueCommandEffects;
                let changed =
                    queue_completion_feedback::repair_claim_projection(&file, &queue_effects)?;
                eprintln!(
                    "[queue] visible claim projection {} for {}; claims and queue work unchanged",
                    if changed {
                        "repaired"
                    } else {
                        "already synchronized"
                    },
                    file.display(),
                );
                Ok(())
            }
            QueueAction::RepairManagedState { file, apply, keys } => {
                let keys = keys.into_iter().collect();
                let report = queue_completion_feedback::repair_managed_state(&file, apply, &keys)?;
                queue_completion_feedback::print_managed_state_report(&report);
                Ok(())
            }
            QueueAction::Tree {
                file,
                item,
                open_only,
                json,
                compact,
                mine,
                state,
                group_by,
                limit,
                width,
            } => {
                let content = std::fs::read_to_string(&file)
                    .with_context(|| format!("failed to read {}", file.display()))?;
                use agent_doc_queue::queue_tree_compact::{CompactOptions, GroupBy, Lens};
                let compact = compact
                    || mine
                    || !state.is_empty()
                    || group_by.is_some()
                    || limit.is_some()
                    || width.is_some();
                let mut compact_options = CompactOptions {
                    mine,
                    limit,
                    ..CompactOptions::default()
                };
                if let Some(width) = width {
                    compact_options.width = width;
                }
                if let Some(key) = group_by.as_deref() {
                    compact_options.group_by = GroupBy::parse(key).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown --group-by {key}: expected state, queue, blocker or person"
                        )
                    })?;
                }
                for value in &state {
                    let lenses = Lens::parse(value).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown --state {value}: expected decide, do, others, blocked, running, open, done, waiting, mine, live or all"
                        )
                    })?;
                    for lens in lenses {
                        if !compact_options.states.contains(&lens) {
                            compact_options.states.push(lens);
                        }
                    }
                }
                // The condensed view reads the whole tree (an operator reply
                // row that `--open-only` would hide still resolves its row).
                let open_only = open_only && !compact;
                let options = agent_doc_queue::queue_tree::QueueTreeOptions { item, open_only };
                let tree = agent_doc_queue::queue_tree::queue_tree(&content, &options)?;
                if !agent_doc_queue::queue_tree::item_matched(&tree, &options) {
                    anyhow::bail!(
                        "no queue row in {} matches --item {}",
                        file.display(),
                        options.item.as_deref().unwrap_or_default()
                    );
                }
                if json {
                    println!("{}", serde_json::to_string_pretty(&tree)?);
                } else if compact {
                    print!(
                        "{}",
                        agent_doc_queue::queue_tree_compact::render_compact(
                            &content,
                            &tree,
                            &compact_options
                        )
                    );
                } else {
                    print!("{}", agent_doc_queue::queue_tree::render_text(&tree));
                }
                Ok(())
            }
            QueueAction::View {
                file,
                watch,
                once: _,
                interval_ms,
                mine,
                state,
                group_by,
                limit,
                width,
            } => {
                let request = agent_doc_queue::queue_view::LensRequest {
                    mine,
                    states: state,
                    group_by,
                    limit,
                    width: None,
                };
                // Refuse an unknown lens before the first frame.
                request.compact_options(queue_view::FALLBACK_COLUMNS)?;
                let render = |document: &str, columns: usize| {
                    agent_doc_queue::queue_view::render(document, &request, columns)
                };
                let mut stdout = std::io::stdout();
                if watch {
                    let mut host = queue_view::TerminalHost::new(&file, interval_ms);
                    let label = file.display().to_string();
                    queue_view::watch(&mut host, &label, width, &render, &mut stdout)?;
                } else {
                    let content = std::fs::read_to_string(&file)
                        .with_context(|| format!("failed to read {}", file.display()))?;
                    let size = std::io::IsTerminal::is_terminal(&stdout)
                        .then(queue_view::terminal_size)
                        .flatten();
                    let columns = queue_view::view_width(width, size);
                    queue_view::print_once(&content, columns, &render, &mut stdout)?;
                }
                Ok(())
            }
            QueueAction::TreeStatus { file, line, json } => {
                let content = std::fs::read_to_string(&file)
                    .with_context(|| format!("failed to read {}", file.display()))?;
                // `#operatorshouldnneed`: URL headings the background observer recorded
                // merged or closed, read from the cache (never `gh`).
                let upstreams = agent_doc_preflight_io::upstream_state::heading_states_for(&file);
                let status = agent_doc_queue::tree_status::tree_status_with_upstreams(
                    &content, line, &upstreams,
                )
                .with_context(|| format!("no queue tree status for {}", file.display()))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    print!(
                        "{}",
                        agent_doc_queue::tree_status::render_text_for_file(
                            &status,
                            &file.display().to_string()
                        )
                    );
                }
                Ok(())
            }
            QueueAction::DeleteTree {
                file,
                line,
                apply,
                json,
            } => {
                let queue_effects = CliQueueCommandEffects;
                agent_doc_queue_io::queue_cmd::delete_tree(&queue_effects, &file, line, apply, json)
            }
            QueueAction::Brief {
                file,
                item,
                json,
                reserve_spawn,
            } => {
                let _dispatch_step = agent_doc_controller_io::dispatch_step::enter_dispatch_step(
                    &file,
                    agent_doc_controller_io::dispatch_step::DispatchStep::Brief,
                );
                let authorization =
                    agent_doc_queue_io::subagent_dispatch::subagent_authorization_for_item(
                        &file, &item,
                    )?;
                if let Some(generation) = reserve_spawn {
                    let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file)?;
                    let claim = ledger
                        .resolve_selector(&authorization.item)?
                        .filter(|claim| claim.generation == generation)
                        .context("native spawn requires the current claimed generation")?;
                    anyhow::ensure!(
                        agent_doc_queue_io::queue_claim::reserve_native_spawn(&file, claim)?,
                        "native spawn for generation {generation} requires the original harness result; bind its exact worker ID with queue start or record a confirmed no-launch receipt with queue release --requeue --spawn-failed"
                    );
                }
                if json {
                    println!("{}", serde_json::to_string_pretty(&authorization)?);
                } else {
                    print!("{}", authorization.subagent_prompt_preamble);
                }
                Ok(())
            }
            QueueAction::Claims { file } => {
                // `#claimownerliveness`: each claim carries whether the
                // coordinator session that made it is still alive.
                let queue_effects = CliQueueCommandEffects;
                let mut claims = agent_doc_queue_io::queue_cmd::claim_reports_with_effects(
                    &queue_effects,
                    &file,
                )?;
                if claims
                    .iter()
                    .any(|report| report.assessment == "structural_context")
                {
                    let receipts = agent_doc_queue_io::claim_release_receipt::load(&file)?;
                    for report in claims
                        .iter_mut()
                        .filter(|report| report.assessment == "structural_context")
                    {
                        let key = agent_doc_queue_io::queue_claim::completion_feedback_key(
                            &report.claim,
                        )?;
                        report.context_response = receipts
                            .receipts
                            .iter()
                            .find(|receipt| receipt.completion_key.as_deref() == Some(key.as_str()))
                            .and_then(|receipt| receipt.response.as_ref())
                            .filter(|response| response.response_id == key && response.is_valid())
                            .cloned();
                    }
                }
                println!("{}", serde_json::to_string_pretty(&claims)?);
                // `#subagentworkpool`: a lost attempt freed its pool slot.
                // Claims JSON stays on stdout; the refill goes to stderr.
                if claims.iter().any(|report| {
                    report.claim.state == agent_doc_queue::queue_claim::QueueClaimState::Lost
                }) {
                    emit_subagent_pool_refill(
                        &file,
                        agent_doc_queue::subagent_pool::PoolRefillTrigger::Lost,
                    );
                }
                Ok(())
            }
            QueueAction::Lineage {
                file,
                item,
                generation,
                json,
                verbose,
            } => {
                let report =
                    agent_doc_queue_io::queue_lineage::query(&file, item.as_deref(), generation)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else if verbose {
                    println!(
                        "{}",
                        agent_doc_queue_io::queue_lineage::render_verbose_text(&report)
                    );
                } else {
                    println!(
                        "{}",
                        agent_doc_queue_io::queue_lineage::render_text(&report)
                    );
                }
                Ok(())
            }
            QueueAction::LineageRecord {
                file,
                item,
                generation,
                event,
                worker_id,
                repo,
                source_repo,
                sink_repo,
                worktree,
                branch,
                base_sha,
                source_sha,
                pushed_ref,
                integration_sha,
                method,
                resolves,
                sink_ref,
                release_tag,
                release_state,
                detail,
                verification,
                deadline_secs,
                json,
            } => {
                let attempt = agent_doc_queue_io::queue_lineage::record_following_live_claim(
                    &file,
                    &item,
                    generation,
                    agent_doc_queue_io::queue_lineage::RecordRequest {
                        kind: agent_doc_queue_io::queue_lineage::QueueLineageEventKind::parse(
                            &event,
                        )?,
                        at_secs: None,
                        worker_id,
                        repo_path: repo,
                        source_repo_path: source_repo,
                        sink_repo_path: sink_repo,
                        worktree_path: worktree,
                        branch,
                        base_sha,
                        source_sha,
                        pushed_ref,
                        integration_sha,
                        integration_method: method
                            .as_deref()
                            .map(agent_doc_queue_io::queue_lineage::IntegrationMethod::parse)
                            .transpose()?,
                        resolves_sha: resolves,
                        sink_ref,
                        release_tag,
                        release_state: release_state
                            .as_deref()
                            .map(agent_doc_queue_io::queue_lineage::ReleaseState::parse)
                            .transpose()?,
                        detail,
                        verification,
                        deadline_secs,
                    },
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&attempt)?);
                } else {
                    let report = agent_doc_queue_io::queue_lineage::query(
                        &file,
                        Some(&attempt.item_text),
                        Some(generation),
                    )?;
                    println!(
                        "{}",
                        agent_doc_queue_io::queue_lineage::render_text(&report)
                    );
                }
                Ok(())
            }
            QueueAction::RecoverLost {
                file,
                json,
                max_git_versions,
                restore_patch,
            } => queue_recovery::run(&file, json, max_git_versions, restore_patch.as_deref()),
            QueueAction::Sync {
                file,
                plan,
                clean_slate,
            } => {
                let queue_effects = CliQueueCommandEffects;
                if plan {
                    agent_doc_queue_io::queue_cmd::plan_with_effects(&queue_effects, &file)
                } else if clean_slate {
                    let outcome = agent_doc_queue_io::queue_cmd::clean_slate_with_effects(
                        &queue_effects,
                        &file,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&outcome)?);
                    Ok(())
                } else {
                    agent_doc_queue_io::queue_cmd::sync_with_effects(&queue_effects, &file)
                }
            }
            QueueAction::Consume {
                file,
                count,
                force_disk,
                id,
                ack_id,
                ack_text,
                ack_occurrence,
                ack_owner,
                summary,
            } => {
                let queue_effects = CliQueueCommandEffects;
                if let Some(id) = id {
                    agent_doc_queue_io::queue_cmd::consume_orphan_id(&queue_effects, &file, &id)
                } else if let Some(id) = ack_id {
                    let attempt = ack_owner.as_deref().map(parse_ack_owner).transpose()?;
                    agent_doc_queue_io::queue_cmd::acknowledge_open_id(
                        &queue_effects,
                        &file,
                        &id,
                        attempt.as_ref(),
                    )
                } else if let Some(text) = ack_text {
                    let selector = ack_text_selector(ack_occurrence, ack_owner.as_deref())?;
                    agent_doc_queue_io::queue_cmd::acknowledge_paused_free_text(
                        &queue_effects,
                        &file,
                        &text,
                        selector.as_ref(),
                        summary.as_deref(),
                    )
                } else if ack_owner.is_some() {
                    anyhow::bail!(
                        "--ack-owner requires --ack-id or --ack-text; it does not consume a queue head on its own"
                    )
                } else {
                    agent_doc_queue_io::queue_cmd::consume_with_options(
                        &queue_effects,
                        &file,
                        count,
                        agent_doc_queue_io::queue_cmd::ConsumeOptions { force_disk },
                    )
                }
            }
            QueueAction::PruneNoise { file } => {
                let queue_effects = CliQueueCommandEffects;
                agent_doc_queue_io::queue_cmd::prune_noise(&queue_effects, &file)
            }
            QueueAction::Fail {
                file,
                item,
                reason,
                attempted,
            } => {
                let queue_effects = CliQueueCommandEffects;
                agent_doc_queue_io::queue_cmd::fail_row(
                    &queue_effects,
                    &file,
                    &item,
                    &reason,
                    &attempted,
                )
            }
            QueueAction::PruneDuplicates {
                file,
                apply,
                truncated_prefix_line,
                keep_rows,
                keep_copies,
            } => {
                let queue_effects = CliQueueCommandEffects;
                agent_doc_queue_io::queue_cmd::prune_duplicates(
                    &queue_effects,
                    &file,
                    apply,
                    truncated_prefix_line.map(std::num::NonZeroUsize::get),
                    &keep_rows,
                    &keep_copies,
                )
            }
        },
        Commands::ResolveGateCmd { gate_type, scope } => {
            // Determine scan root: explicit --scope, or cwd, or project root
            let scan_root = if let Some(s) = scope {
                s
            } else {
                let cwd = std::env::current_dir()?;
                agent_doc_fs::find_project_root(&cwd).unwrap_or(cwd)
            };
            let total = agent_doc_element_backlog_io::backlog_cmd::resolve_gate_scan(
                &gate_type, &scan_root,
            )?;
            if total == 0 {
                eprintln!(
                    "[resolve-gate] no [/{}] items found under {}",
                    gate_type,
                    scan_root.display()
                );
            } else {
                eprintln!(
                    "[resolve-gate] resolved {} total [/{}] item(s)",
                    total, gate_type
                );
            }
            Ok(())
        }
        Commands::Callback { action } => match action {
            CallbackAction::Request {
                file,
                operations,
                context,
                ttl,
            } => {
                let ops: Vec<&str> = operations.split(',').map(|s| s.trim()).collect();
                let request =
                    agent_doc_callback_io::create_request(&file, &ops, context.as_deref(), ttl)?;
                println!("{}", serde_json::to_string_pretty(&request)?);
                Ok(())
            }
            CallbackAction::Read { file } => {
                match agent_doc_callback_io::read_request(&file)? {
                    Some(request) => {
                        println!("{}", serde_json::to_string_pretty(&request)?);
                    }
                    None => {
                        println!("{{}}");
                        eprintln!("[callback] no pending request for {}", file.display());
                    }
                }
                Ok(())
            }
            CallbackAction::Respond {
                file,
                request_id,
                status,
                summary,
            } => {
                agent_doc_callback_io::write_response(&file, &request_id, &status, &summary, None)?;
                eprintln!("[callback] response written for request {}", request_id);
                Ok(())
            }
            CallbackAction::Gc { root } => {
                let cwd = std::env::current_dir()?;
                let root_path = root
                    .map(PathBuf::from)
                    .or_else(|| agent_doc_fs::find_project_root(&cwd))
                    .context("could not find project root")?;
                agent_doc_callback_io::cleanup_expired(&root_path, 300)
            }
        },
    }
}

#[cfg(test)]
mod controller_auto_start_policy_tests {
    use super::*;

    #[test]
    fn drain_lease_claim_requires_pane_authority_before_mutation() {
        let source = include_str!("main.rs");
        let arm = source
            .find("Commands::DrainClaim")
            .expect("drain-claim command arm");
        let arm = &source[arm..];
        let authority = arm
            .find("pane_execution_authority::require_in")
            .expect("drain claim pane-authority gate");
        let lease = arm
            .find("refresh_drain_owner_lease")
            .expect("drain lease mutation");
        assert!(
            authority < lease,
            "wrong-pane admission must reject before the drain lease is claimed"
        );
    }

    /// `#reexecptybridge` (GH #270): the replacement image of a supervisor
    /// `execve` must service the inherited PTY before ANY step that can wait on
    /// `state.db`. The CLI-entry stale-supervisor probe and config load run for
    /// every document command, including the replayed `start`; a bridge started
    /// after them leaves the pane frozen for the same busy-timeout steps.
    #[test]
    fn reexec_pty_bridge_starts_before_any_state_db_step() {
        let source = include_str!("main.rs");
        let body = &source[source.find("fn try_main()").expect("try_main")..];
        let bridge = body
            .find(concat!("start_early_reexec_pty_bridge", "_from_env("))
            .expect("try_main starts the reexec PTY bridge");
        for later in [
            "init_tracing();",
            "recycle_stale_supervisor_for_command(",
            "upgrade::warn_if_outdated();",
            "agent_doc_config::load()",
        ] {
            let at = body
                .find(later)
                .unwrap_or_else(|| panic!("{later} in try_main"));
            assert!(bridge < at, "the bridge must start before `{later}`");
        }
    }

    /// `#commitsilentfirstrun`: neither commit outcome may be silent.
    ///
    /// The CLI arm discarded `did_commit` with `.map(|_| ())`. A run that
    /// advanced nothing then printed zero bytes and exited 0 -- measured on
    /// 2026-09-20, where the first `agent-doc commit` of a stranded-write
    /// recovery produced 0 bytes / exit 0 and the immediately repeated identical
    /// invocation produced 1611 bytes / exit 1 about the same document.
    ///
    /// Asserting only the committed branch would have left the exact defect in
    /// place, because the silent branch is the no-op one.
    #[test]
    fn commit_reports_both_outcomes_distinguishably() {
        let file = Path::new("/tmp/session/plan.md");
        let committed = commit_outcome_message(true, file);
        let nothing = commit_outcome_message(false, file);

        for (label, message) in [("committed", &committed), ("no-op", &nothing)] {
            assert!(
                !message.trim().is_empty(),
                "the {label} outcome must say something; silence is the defect"
            );
            assert!(
                message.contains("plan.md"),
                "the {label} outcome must name the document: {message}"
            );
        }
        assert_ne!(
            committed, nothing,
            "a commit that advanced HEAD and one that did not must be distinguishable"
        );
        assert!(
            nothing.contains("nothing to commit"),
            "the no-op outcome must say so outright, or an operator reads it as a hang \
             and escalates to --force-disk: {nothing}"
        );
    }

    fn seed_recent_pane_losses(file: &Path, session_id: &str) {
        let root = file.parent().expect("document parent");
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        std::fs::write(file, "# Session\n").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        std::fs::write(
            root.join(".agent-doc/logs").join(format!("{session_id}.log")),
            format!(
                "[{}] supervisor_exit code=missing_pane pane=%41 reason=registered_pane_missing\n[{}] supervisor_exit code=missing_pane pane=%42 reason=registered_pane_missing\n",
                now.saturating_sub(30),
                now.saturating_sub(5),
            ),
        )
        .unwrap();
    }

    #[test]
    fn controller_focus_provision_consumes_route_pane_loss_circuit_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let session_id = "controller-focus-pane-loss";
        seed_recent_pane_losses(&file, session_id);

        let err = enforce_controller_auto_start_policy(
            &file,
            session_id,
            agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy::ProvisionOnly,
            None,
        )
        .expect_err("automatic focus recovery must fail closed after repeated pane loss");
        assert!(err.to_string().contains("unexpected pane-loss events"));
    }

    #[test]
    fn explicit_supervisor_recovery_is_not_reclassified_as_automatic_focus() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let session_id = "controller-explicit-pane-recovery";
        seed_recent_pane_losses(&file, session_id);

        enforce_controller_auto_start_policy(
            &file,
            session_id,
            agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy::WaitForReady,
            Some(agent_doc_controller_io::project_controller::ControllerMissingPaneObservation {
                pane_id: "%43",
                last_known_window: Some("@4"),
            }),
        )
        .expect("explicit supervisor recovery remains available");
    }

    #[test]
    fn controller_focus_records_each_observed_loss_before_deciding_to_provision() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let session_id = "controller-focus-observed-pane-loss";
        let log_dir = dir.path().join(".agent-doc/logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(&file, "# Session\n").unwrap();
        let log_path = log_dir.join(format!("{session_id}.log"));
        std::fs::write(
            &log_path,
            format!(
                "[1] session_start file={} pane=%51 session={} generation=1\n[2] codex_start mode=fresh restart_count=0\n",
                file.display(),
                session_id,
            ),
        )
        .unwrap();

        enforce_controller_auto_start_policy(
            &file,
            session_id,
            agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy::ProvisionOnly,
            Some(agent_doc_controller_io::project_controller::ControllerMissingPaneObservation {
                pane_id: "%51",
                last_known_window: Some("@5"),
            }),
        )
        .expect("one isolated focus loss may provision a replacement");

        use std::io::Write as _;
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap();
        writeln!(
            log,
            "[3] session_start file={} pane=%52 session={} generation=2\n[4] codex_start mode=resume restart_count=1",
            file.display(),
            session_id,
        )
        .unwrap();

        let err = enforce_controller_auto_start_policy(
            &file,
            session_id,
            agent_doc_controller_io::project_controller::ControllerRouteAutoStartPolicy::ProvisionOnly,
            Some(agent_doc_controller_io::project_controller::ControllerMissingPaneObservation {
                pane_id: "%52",
                last_known_window: Some("@6"),
            }),
        )
        .expect_err("the second observed focus loss must fail closed");
        assert!(err.to_string().contains("unexpected pane-loss events"));

        let log = std::fs::read_to_string(log_path).unwrap();
        assert_eq!(
            log.matches("reason=controller_focus_missing_pane").count(),
            2
        );
        assert!(log.contains("pane=%51"));
        assert!(log.contains("last_known_window=@5"));
        assert!(log.contains("pane=%52"));
        assert!(log.contains("last_known_window=@6"));
    }
}

#[cfg(test)]
mod terminal_error_report_tests {
    use super::*;

    fn bare_lf_positions(s: &str) -> Vec<usize> {
        s.as_bytes()
            .iter()
            .enumerate()
            .filter_map(|(idx, byte)| {
                if *byte == b'\n' && (idx == 0 || s.as_bytes()[idx - 1] != b'\r') {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn top_level_error_report_uses_crlf_for_anyhow_cause_chain() {
        let err = Err::<(), _>(anyhow::anyhow!("Connection reset by peer (os error 104)"))
            .context("failed to read project controller response")
            .unwrap_err();
        let mut rendered = Vec::new();

        write_terminal_error_report(&mut rendered, &format!("Error: {err:?}")).unwrap();

        let rendered = String::from_utf8(rendered).unwrap();
        assert!(rendered.starts_with("Error: failed to read project controller response"));
        assert!(rendered.contains("\r\n\r\nCaused by:\r\n"));
        assert!(
            bare_lf_positions(&rendered).is_empty(),
            "terminal report must not contain bare LF newlines: {rendered:?}"
        );
        assert!(rendered.ends_with("\r\n"));
    }

    /// `#binaryownedcli`: a retained CLI write deferral is routed out of the
    /// error report even under command context, and renders as a deferral —
    /// no `Error:` prefix, no dogfood fix prompt.
    #[test]
    fn retained_cli_write_deferral_is_reported_as_a_deferral_not_an_error() {
        let err = anyhow::Error::new(
            agent_doc_write_converge_io::retained_cli_write::RetainedCliWriteDeferred {
                file: "tasks/doc.md".to_string(),
                source: "queue_sync".to_string(),
                waited_ms: 30_000,
                cause: "the bounded convergence wait expired",
                refusal: "retained [recovery=await_editor_replica_no_disk_write] \
                          [retained=delivery_projection_pending]"
                    .to_string(),
            },
        )
        .context("queue sync: failed to write document");
        let deferral =
            agent_doc_write_converge_io::retained_cli_write::retained_cli_write_deferral(&err)
                .expect("main must find the deferral under command context");
        let rendered = render_retained_cli_write_deferral(deferral);
        assert!(rendered.starts_with("[agent-doc] deferred (exit 75): "));
        assert!(!rendered.contains("Error:"));
        assert!(!rendered.contains("ACTIONABLE_AGENT_DOC_FIX_PROMPT"));
        assert!(rendered.contains("Do NOT re-run this command"));
        assert_eq!(
            agent_doc_write_converge_io::retained_cli_write::RETAINED_CLI_WRITE_DEFERRED_EXIT_CODE,
            75
        );
    }

    /// `#respondfalsefail`: the refusals a durable captured response survives
    /// are recognized under command context; an unrelated failure, and the
    /// broad retained class without the narrow pending marker (an unreachable
    /// editor authority), are not.
    #[test]
    fn closeout_refusals_that_keep_a_captured_response_are_recognized() {
        let recap_settle = anyhow::anyhow!(
            "serialized_atomic_write: binary-owned write for tasks/doc.md remains retained while \
             the editor projection converges (content_hash=692c). [{}] [{}]",
            agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
            agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN,
        )
        .context("failed to drop the previous turn recap before commit for tasks/doc.md");
        assert!(closeout_refusal_retains_captured_response(&recap_settle));

        let receipt = anyhow::anyhow!(
            "socket_visible_write: {} for tasks/doc.md (canonical_hash=0eb4, editor_hash=0f6c, \
             waited_ms=12627, revisions=6, diverged_owned_cells=exchange); retained canonical \
             projection remains authoritative",
            agent_doc_ipc_protocol::EDITOR_RECEIPT_DIVERGENCE_REFUSAL,
        );
        assert!(closeout_refusal_retains_captured_response(&receipt));

        let controller = anyhow::anyhow!(
            "commit refused [{}]",
            agent_doc_controller_io::project_controller::CONTROLLER_COMMIT_AWAIT_PROJECTION_TOKEN
        );
        assert!(closeout_refusal_retains_captured_response(&controller));

        let unreachable = anyhow::anyhow!(
            "the attached editor replica is not registered [{}]",
            agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN,
        );
        assert!(!closeout_refusal_retains_captured_response(&unreachable));
        assert!(!closeout_refusal_retains_captured_response(
            &anyhow::anyhow!("session-check INTERRUPTED")
        ));
    }

    #[test]
    fn terminal_dogfood_notification_uses_the_effective_custom_action() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        std::fs::create_dir_all(tmp.path().join("tasks")).unwrap();
        std::fs::write(tmp.path().join(".agent-doc/config.toml"), "").unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"agent-doc\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        let document = tmp.path().join("tasks/session.md");
        std::fs::write(
            &document,
            "---\ndogfood:\n  prompt: File a GitHub issue; do not change code.\n---\n",
        )
        .unwrap();

        let (prompt, _, custom_prompt) =
            dogfood_terminal_issue_prompt(&document, "open_cycle retained").unwrap();

        assert!(custom_prompt);
        assert!(prompt.contains("File a GitHub issue; do not change code."));
        assert!(!prompt.contains("Diagnose and fix the underlying Agent Doc defect"));
        assert!(prompt.contains("ACTIONABLE_AGENT_DOC_FIX_PROMPT"));
        assert!(prompt.contains("obey no-resubmit/no-recycle guidance"));
    }

    #[test]
    fn top_level_error_report_trims_terminal_reset_carriage_return() {
        let mut rendered = Vec::new();

        write_terminal_error_report(&mut rendered, "Error: first\r\nsecond\r").unwrap();

        assert_eq!(
            String::from_utf8(rendered).unwrap(),
            "Error: first\r\nsecond\r\n"
        );
    }
}

#[cfg(test)]
mod recycle_force_tests {
    use super::*;

    /// `#recycleforce` — `--force` is a real flag (no `-- ` separator) and composes
    /// with the single-project form and `--all-projects`.
    ///
    /// The full `Cli` clap tree is large enough that the derive-generated parser
    /// overflows a test thread's default 2 MiB stack in a debug build (it parses
    /// fine on `main`'s 8 MiB stack). Parse on an explicit large-stack thread so the
    /// CLI-surface assertions are reliable.
    fn parse(args: &[&str]) -> Commands {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(&owned).expect("parse").command)
            .expect("spawn parse thread")
            .join()
            .expect("parse thread")
    }

    /// `#queueviewpane`: `queue view` takes the lens flags of `queue tree`,
    /// prints once by default, and refuses `--watch` with `--once`.
    #[test]
    fn queue_view_takes_the_lens_flags_and_watch_conflicts_with_once() {
        match parse(&[
            "agent-doc",
            "queue",
            "view",
            "plan.md",
            "--watch",
            "--mine",
            "--state",
            "waiting,running",
            "--group-by",
            "person",
            "--limit",
            "5",
            "--width",
            "60",
        ]) {
            Commands::Queue {
                action:
                    QueueAction::View {
                        file,
                        watch,
                        once,
                        interval_ms,
                        mine,
                        state,
                        group_by,
                        limit,
                        width,
                    },
            } => {
                assert_eq!(file, PathBuf::from("plan.md"));
                assert!(watch && !once && mine);
                assert_eq!(interval_ms, 500);
                assert_eq!(state, vec!["waiting", "running"]);
                assert_eq!(group_by.as_deref(), Some("person"));
                assert_eq!(limit, Some(5));
                assert_eq!(width, Some(60));
            }
            _ => panic!("expected queue view"),
        }
        assert!(matches!(
            parse(&["agent-doc", "queue", "view", "plan.md"]),
            Commands::Queue {
                action: QueueAction::View {
                    watch: false,
                    once: false,
                    ..
                }
            }
        ));
        let owned = ["agent-doc", "queue", "view", "plan.md", "--watch", "--once"]
            .map(str::to_string)
            .to_vec();
        let rejected = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(&owned).is_err())
            .expect("spawn parse thread")
            .join()
            .expect("parse thread");
        assert!(rejected, "--watch and --once conflict");
    }

    #[test]
    fn retained_write_repair_requires_exact_identity_and_explicit_loss_ack() {
        let resume = parse(&[
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--resume-retained-write",
            "--intent-id",
            "intent-1",
            "--target-hash",
            "hash-1",
        ]);
        assert!(matches!(
            resume,
            Commands::Repair {
                resume_retained_write: true,
                intent_id: Some(intent_id),
                target_hash: Some(target_hash),
                ..
            } if intent_id == "intent-1" && target_hash == "hash-1"
        ));

        let rejected = |args: Vec<&'static str>| {
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn(move || Cli::try_parse_from(args).is_err())
                .expect("spawn parse thread")
                .join()
                .expect("parse thread")
        };
        assert!(rejected(vec![
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--resume-retained-write",
        ]));
        assert!(rejected(vec![
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--abandon-retained-write",
            "--intent-id",
            "intent-1",
            "--target-hash",
            "hash-1",
        ]));

        let abandon = parse(&[
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--abandon-retained-write",
            "--intent-id",
            "intent-1",
            "--target-hash",
            "hash-1",
            "--accept-retained-target-loss",
        ]);
        assert!(matches!(
            abandon,
            Commands::Repair {
                abandon_retained_write: true,
                accept_retained_target_loss: true,
                ..
            }
        ));

        // `--dry-run` only qualifies `--restore-structure`.
        let restore = parse(&[
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--restore-structure",
            "--dry-run",
        ]);
        assert!(matches!(
            restore,
            Commands::Repair {
                restore_structure: true,
                dry_run: true,
                ..
            }
        ));
        assert!(rejected(vec![
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--dry-run",
        ]));
        assert!(rejected(vec![
            "agent-doc",
            "repair",
            "tasks/session.md",
            "--restore-structure",
            "--session-check-heal",
        ]));
    }

    #[test]
    fn tmux_start_parses_as_a_nonblocking_pane_dispatch() {
        match parse(&[
            "agent-doc",
            "tmux",
            "start",
            "tasks/plan.md",
            "--client-id",
            "vscode-pid:41",
        ]) {
            Commands::Tmux {
                action: TmuxAction::Start { file, client_id },
            } => {
                assert_eq!(file, PathBuf::from("tasks/plan.md"));
                assert_eq!(client_id.as_deref(), Some("vscode-pid:41"));
            }
            _ => panic!("expected tmux start"),
        }
    }

    /// `#queuemarkerlegend`: `queue --help` and every lifecycle subcommand's
    /// long help end with the generated marker legend.
    #[test]
    fn queue_help_carries_the_marker_legend() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let legend = agent_doc_frontmatter::frontmatter::queue_marker_legend_help();
                let mut cli = Cli::command();
                let queue = cli.find_subcommand_mut("queue").expect("queue subcommand");
                let help = queue.render_long_help().to_string();
                assert!(help.contains(&legend), "{help}");
                assert!(help.contains("🔄  needs reconcile"), "{help}");
                let claim_help = queue
                    .find_subcommand_mut("claim")
                    .expect("claim")
                    .render_long_help()
                    .to_string();
                let claim_help = claim_help.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(
                    claim_help.contains(
                        "the public `queue freeze` command immediately directs a fresh generation"
                    ),
                    "{claim_help}"
                );
                assert!(!claim_help.contains(concat!(
                    "including after a harness freeze whose worker resumes",
                    " through its transcript"
                )));
                for name in [
                    "claim",
                    "start",
                    "report-complete",
                    "repair-projection",
                    "release",
                    "brief",
                    "claims",
                    "recover-lost",
                ] {
                    let sub = queue.find_subcommand_mut(name).expect(name);
                    assert!(
                        sub.render_long_help().to_string().contains(&legend),
                        "queue {name} --help lacks the marker legend"
                    );
                }
                assert!(queue.find_subcommand_mut("legend").is_some());
            })
            .expect("spawn help thread")
            .join()
            .expect("help thread");
    }

    #[test]
    fn queue_legend_subcommand_parses_its_modes() {
        assert!(matches!(
            parse(&["agent-doc", "queue", "legend"]),
            Commands::Queue {
                action: QueueAction::Legend {
                    line: false,
                    markdown: false
                }
            }
        ));
        assert!(matches!(
            parse(&["agent-doc", "queue", "legend", "--line"]),
            Commands::Queue {
                action: QueueAction::Legend {
                    line: true,
                    markdown: false
                }
            }
        ));
    }

    #[test]
    fn queue_prune_duplicates_parses_the_exact_prefix_line_selector() {
        match parse(&[
            "agent-doc",
            "queue",
            "prune-duplicates",
            "tasks/session.md",
            "--apply",
            "--truncated-prefix-line",
            "17",
        ]) {
            Commands::Queue {
                action:
                    QueueAction::PruneDuplicates {
                        file,
                        apply,
                        truncated_prefix_line,
                        keep_rows,
                        keep_copies,
                    },
            } => {
                assert!(keep_copies.is_empty());
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert!(apply);
                assert_eq!(
                    truncated_prefix_line.map(std::num::NonZeroUsize::get),
                    Some(17)
                );
                assert!(keep_rows.is_empty());
            }
            _ => panic!("expected queue prune-duplicates"),
        }
    }

    #[test]
    fn queue_prune_duplicates_parses_repeated_keep_rows() {
        match parse(&[
            "agent-doc",
            "queue",
            "prune-duplicates",
            "tasks/session.md",
            "--keep-row",
            "q-68b3244de244",
            "--keep-row",
            "#q-9e92831a7369",
        ]) {
            Commands::Queue {
                action:
                    QueueAction::PruneDuplicates {
                        apply, keep_rows, ..
                    },
            } => {
                assert!(!apply);
                assert_eq!(keep_rows, vec!["q-68b3244de244", "#q-9e92831a7369"]);
            }
            _ => panic!("expected queue prune-duplicates"),
        }
    }

    #[test]
    fn queue_prune_duplicates_parses_repeated_keep_copies() {
        match parse(&[
            "agent-doc",
            "queue",
            "prune-duplicates",
            "tasks/session.md",
            "--keep-copy",
            "devflowcutover@main",
            "--keep-copy",
            "clidocsreleasecleanup@haiven-sdk-prs",
        ]) {
            Commands::Queue {
                action: QueueAction::PruneDuplicates { keep_copies, .. },
            } => assert_eq!(
                keep_copies,
                vec![
                    "devflowcutover@main",
                    "clidocsreleasecleanup@haiven-sdk-prs"
                ]
            ),
            _ => panic!("expected queue prune-duplicates"),
        }
    }

    #[test]
    fn queue_delete_tree_parses_line_apply_and_json() {
        match parse(&[
            "agent-doc",
            "queue",
            "delete-tree",
            "tasks/session.md",
            "--line",
            "811",
            "--apply",
        ]) {
            Commands::Queue {
                action:
                    QueueAction::DeleteTree {
                        file,
                        line,
                        apply,
                        json,
                    },
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert_eq!(line, 811);
                assert!(apply);
                assert!(!json);
            }
            _ => panic!("expected queue delete-tree"),
        }
    }

    #[test]
    fn version_subcommand_parses_with_and_without_json() {
        assert!(matches!(
            parse(&["agent-doc", "version"]),
            Commands::Version { json: false }
        ));
        assert!(matches!(
            parse(&["agent-doc", "version", "--json"]),
            Commands::Version { json: true }
        ));
    }

    #[test]
    fn queue_edit_parses_selectors_text_and_delete() {
        match parse(&[
            "agent-doc",
            "queue",
            "edit",
            "tasks/session.md",
            "--id",
            "main",
            "--row",
            "q-7174ad2918b2",
            "--find",
            "%% stale %%",
            "--text",
            "%% fresh %%",
        ]) {
            Commands::Queue {
                action:
                    QueueAction::Edit {
                        file,
                        id,
                        line,
                        row,
                        find,
                        expect,
                        text,
                        delete,
                        dry_run,
                        json,
                    },
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert_eq!(id.as_deref(), Some("main"));
                assert_eq!(line, None);
                assert_eq!(row.as_deref(), Some("q-7174ad2918b2"));
                assert_eq!(find.as_deref(), Some("%% stale %%"));
                assert_eq!(expect, None);
                assert_eq!(text.as_deref(), Some("%% fresh %%"));
                assert!(!delete && !dry_run && !json);
            }
            _ => panic!("expected queue edit"),
        }
        assert!(matches!(
            parse(&[
                "agent-doc",
                "queue",
                "edit",
                "f.md",
                "--line",
                "12",
                "--expect",
                "x",
                "--delete",
            ]),
            Commands::Queue {
                action: QueueAction::Edit {
                    line: Some(12),
                    delete: true,
                    text: None,
                    ..
                }
            }
        ));
        let cli = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn(move || Cli::try_parse_from(&owned).is_err())
                .expect("spawn parse thread")
                .join()
                .expect("parse thread")
        };
        assert!(
            cli(&["agent-doc", "queue", "edit", "f.md", "--line", "3"]),
            "needs --text or --delete"
        );
        assert!(cli(&[
            "agent-doc",
            "queue",
            "edit",
            "f.md",
            "--line",
            "3",
            "--row",
            "q-1",
            "--text",
            "x"
        ]));
        assert!(cli(&[
            "agent-doc",
            "queue",
            "edit",
            "f.md",
            "--line",
            "3",
            "--text",
            "x",
            "--delete"
        ]));
    }

    #[test]
    fn component_attr_parses_selector_and_repeatable_mutations() {
        match parse(&[
            "agent-doc",
            "component",
            "attr",
            "tasks/sdk/sdk-dev.md",
            "--component",
            "active",
            "--occurrence",
            "2",
            "--remove",
            "preset",
            "--remove",
            "go",
            "--dry-run",
        ]) {
            Commands::Component {
                action:
                    ComponentAction::Attr {
                        file,
                        component,
                        id,
                        occurrence,
                        set,
                        remove,
                        dry_run,
                    },
            } => {
                assert_eq!(file, PathBuf::from("tasks/sdk/sdk-dev.md"));
                assert_eq!(component, "active");
                assert_eq!(id, None);
                assert_eq!(occurrence, Some(2));
                assert!(set.is_empty());
                assert_eq!(remove, ["preset", "go"]);
                assert!(dry_run);
            }
            _ => panic!("expected component attr subcommand"),
        }
    }

    #[test]
    fn queue_attr_parses_exact_id_and_repeatable_mutations() {
        match parse(&[
            "agent-doc",
            "queue",
            "attr",
            "tasks/session.md",
            "--id",
            "issues",
            "--set",
            "interval=1h",
            "--set",
            "loop",
            "--remove",
            "time",
        ]) {
            Commands::Queue {
                action:
                    QueueAction::Attr {
                        file,
                        id,
                        set,
                        remove,
                    },
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert_eq!(id, "issues");
                assert_eq!(set, ["interval=1h", "loop"]);
                assert_eq!(remove, ["time"]);
            }
            _ => panic!("expected queue attr subcommand"),
        }
    }

    #[test]
    fn queue_disregard_parses_item_dispatch_and_the_default() {
        match parse(&["agent-doc", "queue", "disregard", "tasks/session.md"]) {
            Commands::Queue {
                action:
                    QueueAction::Disregard {
                        file,
                        item,
                        dispatch,
                    },
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert_eq!(item, None);
                assert!(!dispatch);
            }
            _ => panic!("expected queue disregard"),
        }
        match parse(&[
            "agent-doc",
            "queue",
            "disregard",
            "tasks/session.md",
            "--item",
            "#dep",
        ]) {
            Commands::Queue {
                action: QueueAction::Disregard { item, dispatch, .. },
            } => {
                assert_eq!(item.as_deref(), Some("#dep"));
                assert!(!dispatch);
            }
            _ => panic!("expected queue disregard --item"),
        }
        match parse(&[
            "agent-doc",
            "queue",
            "disregard",
            "tasks/session.md",
            "--dispatch",
        ]) {
            Commands::Queue {
                action: QueueAction::Disregard { item, dispatch, .. },
            } => {
                assert_eq!(item, None);
                assert!(dispatch);
            }
            _ => panic!("expected queue disregard --dispatch"),
        }
    }

    #[test]
    fn patch_parses_optional_component_id_selector() {
        match parse(&[
            "agent-doc",
            "patch",
            "tasks/session.md",
            "queue",
            "--id",
            "issues",
        ]) {
            Commands::Patch {
                file,
                component,
                id,
                mode,
                content,
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert_eq!(component, "queue");
                assert_eq!(id.as_deref(), Some("issues"));
                assert!(matches!(mode, PatchMode::Replace));
                assert_eq!(content, None);
            }
            _ => panic!("expected patch subcommand"),
        }
    }

    #[test]
    fn dogfood_policy_subcommand_parses_as_typed_query() {
        match parse(&[
            "agent-doc",
            "dogfood",
            "policy",
            "tasks/session.md",
            "--json",
        ]) {
            Commands::Dogfood {
                action: DogfoodAction::Policy { file, json },
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert!(json);
            }
            _ => panic!("expected dogfood policy query"),
        }
    }

    #[test]
    fn dogfood_set_subcommand_parses_typed_policy() {
        match parse(&[
            "agent-doc",
            "dogfood",
            "set",
            "tasks/session.md",
            "--path",
            "tasks/agent-doc/agent-doc-bugs.md",
            "--auto",
            "true",
            "--prompt",
            "File a GitHub issue instead of fixing the defect.",
        ]) {
            Commands::Dogfood {
                action:
                    DogfoodAction::Set {
                        file,
                        path,
                        auto,
                        prompt,
                    },
            } => {
                assert_eq!(file, PathBuf::from("tasks/session.md"));
                assert_eq!(
                    path,
                    Some(PathBuf::from("tasks/agent-doc/agent-doc-bugs.md"))
                );
                assert_eq!(auto, Some(true));
                assert_eq!(
                    prompt.as_deref(),
                    Some("File a GitHub issue instead of fixing the defect.")
                );
            }
            _ => panic!("expected dogfood set mutation"),
        }

        match parse(&["agent-doc", "dogfood", "set", "tasks/session.md"]) {
            Commands::Dogfood {
                action:
                    DogfoodAction::Set {
                        path, auto, prompt, ..
                    },
            } => {
                assert_eq!(path, None);
                assert_eq!(auto, None);
                assert_eq!(prompt, None);
            }
            _ => panic!("expected current-document dogfood set mutation"),
        }
    }

    #[test]
    fn extract_accepts_focused_selectors_without_adding_a_split_command() {
        let cmd = parse(&[
            "agent-doc",
            "extract",
            "tasks/sdk.md",
            "tasks/sdk/sdk-legal.md",
            "--ids",
            "legal1,legal2",
            "--exchange-node",
            "r:abc123",
            "--archive-locator",
            "archive:.agent-doc/archives/turns.md#2",
            "--components",
            "notes,review",
            "--apply",
            "--bypass-claim",
            "--coordinate-live-editors",
        ]);
        match cmd {
            Commands::Extract {
                source,
                target,
                component,
                ids,
                exchange_nodes,
                archive_locators,
                components,
                selection,
                apply,
                bypass_claim,
                coordinate_live_editors,
            } => {
                assert_eq!(source, PathBuf::from("tasks/sdk.md"));
                assert_eq!(target, PathBuf::from("tasks/sdk/sdk-legal.md"));
                assert_eq!(component, None);
                assert_eq!(ids, ["legal1", "legal2"]);
                assert_eq!(exchange_nodes, ["r:abc123"]);
                assert_eq!(archive_locators, ["archive:.agent-doc/archives/turns.md#2"]);
                assert_eq!(components, ["notes", "review"]);
                assert_eq!(selection, None);
                assert!(apply);
                assert!(bypass_claim);
                assert!(coordinate_live_editors);
            }
            _ => panic!("expected extract subcommand"),
        }

        let split_is_absent = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                Cli::try_parse_from(["agent-doc", "split", "source.md", "target.md"]).is_err()
            })
            .expect("spawn parse thread")
            .join()
            .expect("parse thread");
        assert!(
            split_is_absent,
            "focused extraction must not collide with tmux split terminology"
        );
    }

    #[test]
    fn coordinated_live_extract_requires_apply() {
        let rejected = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                Cli::try_parse_from([
                    "agent-doc",
                    "extract",
                    "source.md",
                    "target.md",
                    "--ids",
                    "legal1",
                    "--coordinate-live-editors",
                ])
                .is_err()
            })
            .expect("spawn parse thread")
            .join()
            .expect("parse thread");
        assert!(
            rejected,
            "live-editor coordination must never run for preview"
        );
    }

    #[test]
    fn extract_legacy_component_form_still_parses_without_focused_flags() {
        let cmd = parse(&[
            "agent-doc",
            "extract",
            "source.md",
            "target.md",
            "--component",
            "exchange",
        ]);
        match cmd {
            Commands::Extract {
                component,
                ids,
                exchange_nodes,
                archive_locators,
                components,
                apply,
                bypass_claim,
                ..
            } => {
                assert_eq!(component.as_deref(), Some("exchange"));
                assert!(ids.is_empty());
                assert!(exchange_nodes.is_empty());
                assert!(archive_locators.is_empty());
                assert!(components.is_empty());
                assert!(!apply);
                assert!(!bypass_claim);
            }
            _ => panic!("expected extract subcommand"),
        }
    }

    #[test]
    fn upgrade_auto_flags_parse_as_a_foreground_watcher() {
        let cmd = parse(&[
            "agent-doc",
            "upgrade",
            "--auto",
            "--interval-seconds",
            "120",
        ]);
        match cmd {
            Commands::Upgrade {
                auto,
                interval_seconds,
                reconcile_plugins_release,
                reconcile_plugins_mode,
            } => {
                assert!(auto);
                assert_eq!(interval_seconds, Some(120));
                assert_eq!(reconcile_plugins_release, None);
                assert_eq!(reconcile_plugins_mode, None);
            }
            _ => panic!("expected upgrade subcommand"),
        }
    }

    /// GH #113: the argv a replaced binary hands the freshly installed one must
    /// parse as the hidden plugin-reconcile entry point.
    #[test]
    fn upgrade_hidden_plugin_reconcile_flags_parse() {
        for (mode, expected) in [
            ("once", upgrade::ReconcileMode::Once),
            ("auto", upgrade::ReconcileMode::Auto),
        ] {
            let cmd = parse(&[
                "agent-doc",
                "upgrade",
                upgrade::RECONCILE_PLUGINS_RELEASE_FLAG,
                "0.35.443",
                upgrade::RECONCILE_PLUGINS_MODE_FLAG,
                mode,
            ]);
            match cmd {
                Commands::Upgrade {
                    auto,
                    reconcile_plugins_release,
                    reconcile_plugins_mode,
                    ..
                } => {
                    assert!(!auto);
                    assert_eq!(reconcile_plugins_release.as_deref(), Some("0.35.443"));
                    assert_eq!(reconcile_plugins_mode, Some(expected));
                }
                _ => panic!("expected upgrade subcommand"),
            }
        }
        let conflicting = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                Cli::try_parse_from([
                    "agent-doc",
                    "upgrade",
                    "--auto",
                    upgrade::RECONCILE_PLUGINS_RELEASE_FLAG,
                    "0.35.443",
                ])
                .is_err()
            })
            .expect("spawn parse thread")
            .join()
            .expect("parse thread");
        assert!(
            conflicting,
            "--auto must conflict with the hidden reconcile entry point"
        );
    }

    #[test]
    fn force_flag_parses_without_separator() {
        // `agent-doc admin recycle --force` — directly, no `-- --force`.
        let cmd = parse(&["agent-doc", "admin", "recycle", "--force"]);
        match cmd {
            Commands::Admin {
                action:
                    AdminAction::Recycle {
                        force,
                        all_projects,
                        target,
                        ..
                    },
            } => {
                assert!(force, "--force must be honored directly");
                assert!(!all_projects);
                assert!(target.is_none());
            }
            _ => panic!("expected admin recycle subcommand"),
        }
    }

    #[test]
    fn reregister_editor_parses_document_and_json() {
        let cmd = parse(&[
            "agent-doc",
            "admin",
            "reregister-editor",
            "tasks/session.md",
            "--json",
        ]);
        match cmd {
            Commands::Admin {
                action: AdminAction::ReregisterEditor { document, json },
            } => {
                assert_eq!(document, PathBuf::from("tasks/session.md"));
                assert!(json);
            }
            _ => panic!("expected admin reregister-editor subcommand"),
        }
    }

    #[test]
    fn init_session_parses_editor_context_options() {
        let cmd = parse(&[
            "agent-doc",
            "init-session",
            "tasks/new.md",
            "--position",
            "right",
        ]);
        match cmd {
            Commands::InitSession {
                file,
                title,
                position,
            } => {
                assert_eq!(file, PathBuf::from("tasks/new.md"));
                assert_eq!(title, None);
                assert_eq!(position.as_deref(), Some("right"));
            }
            _ => panic!("expected init-session subcommand"),
        }
    }

    #[test]
    fn init_artifact_parses_the_session_and_artifact_paths() {
        let cmd = parse(&[
            "agent-doc",
            "init",
            "sessions/plan-session.md",
            "Plan session",
            "--artifact",
            "plans/my-plan.md",
        ]);
        match cmd {
            Commands::Init {
                file,
                title,
                agent,
                mode,
                artifact,
            } => {
                assert_eq!(file.as_deref(), Some(Path::new("sessions/plan-session.md")));
                assert_eq!(title.as_deref(), Some("Plan session"));
                assert!(agent.is_none());
                assert!(mode.is_none());
                assert_eq!(artifact, vec![PathBuf::from("plans/my-plan.md")]);
            }
            _ => panic!("expected init subcommand"),
        }
    }

    #[test]
    fn artifact_bind_parses_repeated_paths() {
        let cmd = parse(&[
            "agent-doc",
            "artifact",
            "bind",
            "sessions/plan-session.md",
            "plans/one.md",
            "plans/two.md",
        ]);
        match cmd {
            Commands::Artifact { action } => match action {
                ArtifactAction::Bind { session, artifacts } => {
                    assert_eq!(session, PathBuf::from("sessions/plan-session.md"));
                    assert_eq!(
                        artifacts,
                        vec![PathBuf::from("plans/one.md"), PathBuf::from("plans/two.md")]
                    );
                }
                _ => panic!("expected artifact bind"),
            },
            _ => panic!("expected artifact subcommand"),
        }
    }

    #[test]
    fn resume_id_requires_the_producer_harness() {
        let owned = vec![
            "agent-doc".to_string(),
            "resume-id".to_string(),
            "plan.md".to_string(),
            "thread-id".to_string(),
        ];
        let parsed = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(&owned))
            .expect("spawn parse thread")
            .join()
            .expect("parse thread");
        assert!(
            parsed.is_err(),
            "resume-id must not infer its producer from document frontmatter"
        );
    }

    #[test]
    fn resume_id_carries_the_explicit_producer_harness() {
        let cmd = parse(&[
            "agent-doc",
            "resume-id",
            "plan.md",
            "thread-id",
            "--harness",
            "codex",
        ]);
        match cmd {
            Commands::ResumeId { file, id, harness } => {
                assert_eq!(file, PathBuf::from("plan.md"));
                assert_eq!(id, "thread-id");
                assert_eq!(harness, "codex");
            }
            _ => panic!("expected resume-id subcommand"),
        }
    }

    #[test]
    fn claim_new_pane_flag_selects_binary_owned_provisioning() {
        let cmd = parse(&["agent-doc", "claim", "plan.md", "--new-pane"]);
        match cmd {
            Commands::Claim {
                file,
                new_pane,
                force,
                position,
                pane,
                window,
                isolate,
                client_id,
            } => {
                assert_eq!(file, PathBuf::from("plan.md"));
                assert!(client_id.is_none());
                assert!(new_pane);
                assert!(!force);
                assert!(!isolate);
                assert!(position.is_none());
                assert!(pane.is_none());
                assert!(window.is_none());
            }
            _ => panic!("expected claim subcommand"),
        }
    }

    #[test]
    fn claim_new_pane_rejects_existing_pane_targeting_flags() {
        let owned = vec![
            "agent-doc".to_string(),
            "claim".to_string(),
            "plan.md".to_string(),
            "--new-pane".to_string(),
            "--pane".to_string(),
            "%7".to_string(),
        ];
        let parsed = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(&owned))
            .expect("spawn parse thread")
            .join()
            .expect("parse thread");
        assert!(parsed.is_err(), "--new-pane must not silently reuse --pane");
    }

    #[test]
    fn all_projects_recycle_json_reports_supervisor_fanout() {
        // #recycle-supervisor-fanout: an explicit `admin recycle --all-projects` must
        // schedule a recycle of every valid-state open supervisor in addition to
        // the controllers, and report both fan-out counts.
        let v = all_projects_recycle_json(2, 1, 3, 0, true);
        assert_eq!(v["recycled"], 2);
        assert_eq!(v["skipped"], 1);
        assert_eq!(v["supervisors_marked"], 3);
        assert_eq!(v["supervisors_skipped"], 0);
        assert_eq!(v["forced"], true);
    }

    #[test]
    fn force_composes_with_all_projects() {
        let cmd = parse(&["agent-doc", "admin", "recycle", "--all-projects", "--force"]);
        match cmd {
            Commands::Admin {
                action:
                    AdminAction::Recycle {
                        force,
                        all_projects,
                        ..
                    },
            } => {
                assert!(force);
                assert!(all_projects);
            }
            _ => panic!("expected admin recycle subcommand"),
        }
    }

    #[test]
    fn force_composes_with_target() {
        let cmd = parse(&["agent-doc", "admin", "recycle", "plan.md", "--force"]);
        match cmd {
            Commands::Admin {
                action:
                    AdminAction::Recycle {
                        force,
                        target,
                        all_projects,
                        ..
                    },
            } => {
                assert!(force);
                assert!(!all_projects);
                assert_eq!(target.as_deref(), Some(Path::new("plan.md")));
            }
            _ => panic!("expected admin recycle subcommand"),
        }
    }

    #[test]
    fn default_recycle_has_no_force() {
        // The `--force` *flag* still defaults to false; only the busy-pane interrupt
        // depends on it. Escalation to cold-start no longer requires it
        // (`#recycle-no-boundaries`).
        let cmd = parse(&["agent-doc", "admin", "recycle"]);
        match cmd {
            Commands::Admin {
                action: AdminAction::Recycle { force, .. },
            } => assert!(!force, "the --force flag default must remain false"),
            _ => panic!("expected admin recycle subcommand"),
        }
    }

    #[test]
    fn escalation_triggers_on_no_live_controller_with_a_document_path() {
        let doc = Path::new("plan.md");
        // `#recycle-no-boundaries`: no live controller + a session-document path →
        // escalate to a cold-start automatically, with or without `--force`.
        assert!(recycle_should_escalate_dead_supervisor(false, Some(doc)));
        // A live controller answered (recycled==true) → no escalation; the normal
        // recycle path handled it.
        assert!(!recycle_should_escalate_dead_supervisor(true, Some(doc)));
        // No positional target (e.g. `--project-root` form) → nothing to cold-start.
        assert!(!recycle_should_escalate_dead_supervisor(false, None));
    }

    #[test]
    fn escalation_rejects_a_directory_target() {
        // A bare project-root directory is not a session document; do not feed it to
        // `session restart-supervisor`.
        let dir = std::env::temp_dir();
        assert!(dir.is_dir());
        assert!(!recycle_should_escalate_dead_supervisor(
            false,
            Some(dir.as_path())
        ));
    }

    #[test]
    fn session_missing_supervisor_classifier_matches_real_clear_refusals() {
        // #supresilience Part C — the strings below are copied verbatim from the real
        // `session_actor_cmd::clear` / `ensure_supervisor_socket` refusal paths in
        // `src/session_actor_cmd.rs`. The classifier must fire on each one so the
        // ensure-or-cold-start escalation actually triggers in production.

        // ensure_supervisor_socket (no socket at all).
        let no_socket = anyhow::anyhow!(
            "no live supervisor socket for /repo/plan.md (expected /repo/.agent-doc/supervisor-abc.sock)"
        );
        assert!(session_error_is_missing_supervisor(&no_socket));

        // send_command context — a STALE socket left by a crashed supervisor (the
        // Part B crash case), surfaced through the anyhow context chain.
        let stale_socket = Err::<(), _>(anyhow::anyhow!("Connection refused (os error 111)"))
            .context("failed to contact supervisor for /repo/plan.md")
            .unwrap_err();
        assert!(session_error_is_missing_supervisor(&stale_socket));

        // legacy clear IPC + no live pane fallback.
        let legacy_no_pane = anyhow::anyhow!(
            "supervisor does not support clear IPC and no live pane is available for direct `/clear` submission for /repo/plan.md: legacy clear unsupported"
        );
        assert!(session_error_is_missing_supervisor(&legacy_no_pane));

        // NEGATIVE — the controller-connect timeout must NOT escalate (the escalation
        // path hits the same timeout and cannot help).
        let controller_timeout = anyhow::anyhow!(
            "timed out waiting for project controller at /repo/.agent-doc/controller.sock"
        );
        assert!(!session_error_is_missing_supervisor(&controller_timeout));

        // NEGATIVE — a response timeout happens after connect/accept. The clear
        // may already be delivered, so cold-starting and replaying it is unsafe.
        let response_timeout = Err::<(), _>(anyhow::anyhow!("supervisor response timeout (10.0s)"))
            .context("failed to contact supervisor for /repo/plan.md")
            .unwrap_err();
        assert!(!session_error_is_missing_supervisor(&response_timeout));

        // NEGATIVE — the broad contact context alone is not disconnect proof.
        let response_parse = Err::<(), _>(anyhow::anyhow!("failed to parse supervisor response"))
            .context("failed to contact supervisor for /repo/plan.md")
            .unwrap_err();
        assert!(!session_error_is_missing_supervisor(&response_parse));

        // NEGATIVE — the turn-scoped no-op report (real `cancel_turn` wording) must
        // stay fail-closed; never cold-start a supervisor to cancel a nonexistent turn.
        let no_turn = anyhow::anyhow!(
            "No active turn to cancel for /repo/plan.md (harness is idle; not sending an interrupt)."
        );
        assert!(!session_error_is_missing_supervisor(&no_turn));

        // NEGATIVE — an unrelated error must not escalate.
        let unrelated = anyhow::anyhow!("failed to read /repo/plan.md");
        assert!(!session_error_is_missing_supervisor(&unrelated));
    }
}

#[cfg(test)]
mod usage_error_report_tests {
    use super::*;

    /// A `queue claim` miss is a usage error with its own remedy, so the
    /// terminal report must not append the generic dogfood turn-failure
    /// notice; a real failure still gets it.
    #[test]
    fn queue_claim_miss_is_an_operator_usage_error() {
        let miss = agent_doc_queue::queue_claim::resolve_claim_target(
            "#nosuch",
            &["#subagents do [#preflightdeadline]".to_string()],
        )
        .unwrap_err();
        let err = anyhow::Error::new(miss).context("queue claim");
        assert!(is_operator_usage_error(&err));
        assert!(
            format!("{err:#}").contains("no live queue head matches \"#nosuch\"; live heads: ")
        );
        assert!(!is_operator_usage_error(&anyhow::anyhow!(
            "closeout failed"
        )));
    }

    /// A refused `queue claim --refresh` is likewise a usage error.
    #[test]
    fn queue_claim_refresh_refusal_is_an_operator_usage_error() {
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        let refused = ledger
            .refresh("do [#a]", "subagent:a", 100, 60)
            .unwrap_err();
        let err = anyhow::Error::new(refused).context("queue claim --refresh");
        assert!(is_operator_usage_error(&err));
        assert!(format!("{err:#}").contains("it is not claimed"));
    }

    #[test]
    fn unknown_read_component_is_an_operator_usage_error() {
        let err = anyhow::Error::new(read::UnknownReadComponent {
            requested: "nope1".to_string(),
            file: PathBuf::from("tasks/session.md"),
            valid_components: vec!["exchange".to_string(), "queue".to_string()],
        })
        .context("read component");

        assert!(is_operator_usage_error(&err));
        assert!(format!("{err:#}").contains("valid components: exchange, queue"));
    }
}

#[cfg(test)]
mod startup_critical_path_tests {
    use super::*;

    fn parse(args: &[&str]) -> Commands {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        // The full clap tree overflows a default test-thread stack in debug.
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(&owned).expect("parse").command)
            .expect("spawn parse thread")
            .join()
            .expect("parse thread")
    }

    #[test]
    fn plugin_prompt_restart_parses_delivery_evidence_options() {
        let command = parse(&[
            "agent-doc",
            "plugin",
            "prompt-restart",
            "--version",
            "0.2.963",
            "--reason",
            "modular package",
            "--json",
        ]);
        assert!(matches!(
            command,
            Commands::Plugin {
                action: PluginAction::PromptRestart {
                    version,
                    reason,
                    json: true,
                },
            } if version == "0.2.963" && reason == "modular package"
        ));
    }

    /// `#startupcriticalpath`: the editor bootstrap commands leave the
    /// stale-supervisor evaluation to the idle watch, the layout publication
    /// and the turn stages; every other document command still probes.
    #[test]
    fn editor_bootstrap_commands_skip_the_command_entry_supervisor_probe() {
        assert!(!command_entry_supervisor_probe_applies(&parse(&[
            "agent-doc",
            "tmux",
            "start",
            "plan.md",
        ])));
        assert!(!command_entry_supervisor_probe_applies(&parse(&[
            "agent-doc",
            "tmux",
            "ensure",
            "plan.md",
            "--ide-terminal",
            "--json",
        ])));
        assert!(command_entry_supervisor_probe_applies(&parse(&[
            "agent-doc",
            "preflight",
            "plan.md",
        ])));
        assert!(command_entry_supervisor_probe_applies(&parse(&[
            "agent-doc",
            "start",
            "plan.md",
        ])));
    }
}
