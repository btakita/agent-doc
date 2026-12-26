//! # Module: claim — Binding (explicit)
//!
//! `agent-doc claim` — create a **Binding** between a document and a tmux pane.
//!
//! **Ontology:** Claim creates a **Binding** (document→pane association) by registering
//! the session→pane mapping in the durable registry. Normal claim binds to an existing
//! pane; `--new-pane` explicitly delegates to **Provisioning** first. In normal editor
//! workflow, **Reconciliation** (`sync`) + **Provisioning** (`auto_start`) handle pane
//! creation automatically. Claim remains the explicit/manual assignment surface.
//!
//! Usage: `agent-doc claim <file.md> [--position left|right|top|bottom] [--pane %N] [--window @N]`
//!
//! Reads (or generates) the session UUID in the document's YAML frontmatter, resolves
//! the target pane, and registers the session→pane mapping in the durable registry. This
//! mapping is consumed by `agent-doc route` and the JetBrains/VS Code plugins to
//! direct commands to the correct tmux pane.
//!
//! ## Spec
//! - `run(file, options, effects)` is the sole public entry point.
//! - Canonicalises the file path to handle CWD drift (e.g. when called from a
//!   submodule directory), then resolves the document's store
//!   (`project_root_or_file_parent`: the nearest `.agent-doc` project, or the
//!   canonical parent for a rootless document), the store `start`, the route,
//!   and sync's recovered-owner bind use. Every registry/actor read and write,
//!   the config merge, and `claims.log` use that store, never the process cwd's
//!   (`#claimwrongstore`).
//! - Calls `validate_file_claim(file, store_root)` to remove dead-pane entries for
//!   this specific file and log why the re-claim was needed. Explicit claim never
//!   runs the global resync/prune path, so its latency is not proportional to
//!   unrelated live panes. A store that does not exist yet is not created.
//! - Window resolution when `--window` is provided:
//!   1. Window is alive → use it directly.
//!   2. Window is dead → search the document store's durable registry for an alive
//!      window whose entry `cwd` is the document's pane cwd (`resolve_pane_cwd`) via
//!      `find_alive_project_window`, never the process cwd's registry
//!      (`#cwdfallbackrest`). Falls through to no-window behaviour if none found.
//!   3. No `--window` → no window scoping.
//! - Ensures the session UUID exists in frontmatter via `frontmatter::ensure_session`;
//!   writes the UUID back to disk if it was freshly generated.
//! - Pane resolution priority: explicit `--pane` > `--position` (scoped to
//!   effective window if set) > process-owned `TMUX_PANE` evidence.
//! - `--new-pane`, or a claim with no explicit/process-owned pane evidence,
//!   bypasses cross-session validation and provisions exactly one pane in the
//!   project's authoritative tmux session. Ambient last-active tmux state is
//!   never treated as ownership proof.
//! - **Session validation:** After resolving `pane_id`, checks that the pane belongs to
//!   the document store's configured tmux session (`project_tmux_session_for_root`,
//!   never the process cwd's pin, `#loadprojectfordoccwd`). Cross-session
//!   mismatches fail closed while the configured session is still alive; stale
//!   configured sessions are auto-accepted, and explicit `--force` is required to
//!   override a live cross-session mismatch. `--force` additionally overrides the
//!   binding invariant (commandeering another document's pane). This prevents the
//!   stash/rescue routing dance that fires whenever a document's pane is in the
//!   wrong session (`pane_session != target_session` in `route.rs`).
//! - Sets `agent_doc_format=template` and `agent_doc_write=crdt` in frontmatter when
//!   neither `format`, `write_mode`, nor legacy `mode` is present.
//! - Scaffolds the canonical managed component sections when the document has none
//!   and format is `template`. Each `##` heading shares the component opening-tag
//!   line, and the runnable-work section is titled `## Run`.
//! - Merges default component configuration into the document store's
//!   `.agent-doc/config.toml` (under the `[components]` section) if the document is
//!   template format.
//! - Registers the session→pane mapping in the document's store using the pane's own
//!   PID (not the short-lived CLI process PID) via
//!   `sessions::register_with_pid_and_cwd_in`.
//! - Focuses the claimed pane via `tmux select-pane` (cross-window safe); warns but
//!   continues if the pane is not alive.
//! - Displays a 3-second tmux notification on the target pane.
//! - Appends a one-line entry to `.agent-doc/claims.log` for skill-side display.
//! - Lazy-starts the watch daemon via `agent_doc_watch_io::ensure_running` if not already running.
//! - `find_alive_window_in_registry` is pure (I/O-injected predicate) for unit testability.
//!
//! ## Agentic Contracts
//! - Claim is idempotent for an already-claimed live pane: re-claiming updates the
//!   registry entry and refocuses the pane without side-effects.
//! - **Binding invariant enforcement:** If the target pane is already claimed by a
//!   different session and the pane is alive, claim provisions a new pane for this
//!   document instead of erroring (SPEC §8.5: "never commandeer another document's
//!   pane"). Use `--force` to explicitly overwrite the existing claim.
//! - Stale claims (dead pane) are cleaned before the new claim is written; the
//!   caller never observes a registry with two entries for the same file.
//! - `agent_doc_format` and `agent_doc_write` are only set when ALL three of
//!   `format`, `write_mode`, and `mode` are absent — existing mode configuration
//!   is never overwritten.
//! - Component scaffolding is only applied when the document has no `status` or
//!   `exchange` component yet; existing components and their heading layout are
//!   preserved.
//! - **Snapshot initialization:** After registration, saves a snapshot with empty
//!   exchange content. Existing user text in the exchange becomes a diff on the
//!   next run, ensuring unresponded prompts are not absorbed into the baseline.
//! - `claims.log` failures are non-fatal: errors are logged to stderr and the claim
//!   itself succeeds.
//! - Watch daemon launch failure is non-fatal: a warning is emitted and claim succeeds.
//!
//! ## Evals
//! - find_alive_window_returns_first_alive_match: registry with three entries for same
//!   cwd where only `@3` is alive → returns `Some("@3")`.
//! - find_alive_window_skips_wrong_cwd: entry with matching window but wrong cwd is
//!   ignored; only the entry with the correct cwd is returned.
//! - find_alive_window_skips_empty_window: legacy entries with empty window field are
//!   skipped; entry with non-empty window is returned.
//! - find_alive_window_returns_none_when_all_dead: all windows report dead →
//!   returns `None`.
//! - find_alive_window_returns_none_for_empty_registry: empty registry → `None`.
//! - find_alive_window_returns_none_when_no_cwd_match: registry entries exist but none
//!   match the queried cwd → `None`.
//! - claim_generates_session_uuid: document without `agent_doc_session` frontmatter →
//!   after claim, file contains a valid UUID in frontmatter.
//! - claim_scaffolds_components: template document with no components → after claim,
//!   file contains `<!-- agent:status -->` and `<!-- agent:exchange -->` sections.
//! - claim_does_not_overwrite_existing_format: document with explicit `agent_doc_format`
//!   set → claim leaves the format field unchanged.
//! - test_cli_claim_from_another_project_binds_in_the_documents_project_store /
//!   test_cli_claim_of_a_rootless_document_binds_in_its_parent_store: a claim run
//!   from another project's cwd binds (actor + registry + config + `claims.log`) in
//!   the document's store and writes nothing into the cwd's (`#claimwrongstore`).
//! - test_cli_claim_dead_window_fallback_reads_the_documents_store_never_the_cwd: a dead
//!   `--window` falls back to the document store's live window, never the cwd project's
//!   (`#cwdfallbackrest`).
//! - test_cli_claim_from_another_project_sees_the_documents_store_pane_occupant: the
//!   occupancy check reads the store the bind writes, so a pane bound to another
//!   document of the same project makes the claim provision instead of evicting it.
use anyhow::{Context, Result};
use std::io::Write;
use std::path::Path;

use agent_doc_controller::claim::{
    CrossSessionDecision, cross_session_decision_with_current, cross_session_reject_marker,
};
use agent_doc_document::claim_scaffold::{
    default_format_and_write_content, merge_default_template_component_config,
    render_empty_template_scaffold_for_path, scaffold_default_template_components,
    should_scaffold_empty_markdown, uses_template_format,
};
use agent_doc_frontmatter::frontmatter;
use agent_doc_supervisor::claim_binding::{
    ClaimRegistryEntry, claimed_session_label, find_alive_window_in_registry,
    registry_entry_matches_claimed_document,
};

use agent_doc_project_config_io as project_config_io;
use agent_doc_session_registry_io::registration as sessions;
use agent_doc_workflow_io::document_init::EnsureFormattedSessionResult;

fn session_id_short(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

pub trait ClaimRuntimeEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String>;
    fn atomic_write(&self, file: &Path, content: &str) -> Result<()>;
    /// Record a missing session UUID in a formatted document, only over the text
    /// it was derived from (`#q-6d8e84ff9cf4`).
    fn ensure_session_uuid(&self, file: &Path) -> Result<EnsureFormattedSessionResult>;
    fn commit(&self, file: &Path) -> Result<bool>;

    fn provision_pane(
        &self,
        tmux: &tmux_router::Tmux,
        file: &Path,
        session_id: &str,
        file_path: &str,
        context_session: Option<&str>,
        col_args: &[String],
    ) -> Result<String>;
}

fn provision_authoritative_pane(
    effects: &dyn ClaimRuntimeEffects,
    tmux: &tmux_router::Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    configured_session: Option<&str>,
) -> Result<()> {
    effects
        .provision_pane(tmux, file, session_id, file_path, configured_session, &[])
        .map(|_| ())
}

/// Record who takes `file`'s session (`#ghrecvpolicy` phase 2). The workspace
/// owner drops any earlier member record for the document (an existence check
/// when no ledger exists, so a single-user claim writes nothing); any other
/// claimant asks the running project controller, which takes the principal
/// from the socket's kernel credentials and fails closed when it cannot.
fn record_claim_session_owner(file: &Path, store_root: &Path) -> Result<()> {
    use agent_doc_project_config_io::workspace_access as access;
    let claimant = access::current_principal();
    match access::store_owner(store_root) {
        Some(owner) if owner != claimant => {
            agent_doc_controller_io::project_controller::claim_session_owner(store_root, file)
        }
        _ => {
            let key = tmux_router::registry::canonical_registry_key_in(
                store_root,
                &file.to_string_lossy(),
            );
            access::update_session_owner(
                store_root,
                &key,
                agent_doc_frontmatter::workspace_access::SessionOwnerUpdate::Clear,
            )?;
            Ok(())
        }
    }
}

fn project_root_for_claim(file: &Path) -> Option<std::path::PathBuf> {
    agent_doc_project_root_io::project_root_containing(file)
        .or_else(|| file.parent().map(Path::to_path_buf))
}

/// The installation navigation lane session a claim acts for
/// (`#ideriderindependentnav` P6), without creating it. Only when the claim's
/// authoritative session is the project's own pin: a multi-session document
/// binding (GH #17) keeps its own session.
fn claim_requester_lane(
    file: &Path,
    configured_session: Option<&str>,
    client_id: Option<&str>,
) -> Option<String> {
    let client_id = client_id.map(str::trim).filter(|id| !id.is_empty())?;
    let root = project_root_for_claim(file)?;
    let (project_session, lane_session) =
        agent_doc_controller_io::project_controller::navigation_lane_session_name_for_client(
            &root, client_id,
        )?;
    (configured_session == Some(project_session.as_str())).then_some(lane_session)
}

/// The session a claim provisions a new pane in: the requester's lane session
/// (created on first use, never adopting a session agent-doc did not create)
/// when [`claim_requester_lane`] names one, else the authoritative session.
fn claim_provision_session(
    tmux: &tmux_router::Tmux,
    file: &Path,
    configured_session: Option<&str>,
    requester_lane: Option<&str>,
    client_id: Option<&str>,
) -> Result<Option<String>> {
    let (Some(_), Some(client_id)) = (requester_lane, client_id) else {
        return Ok(configured_session.map(str::to_string));
    };
    let Some(root) = project_root_for_claim(file) else {
        return Ok(configured_session.map(str::to_string));
    };
    let Some(lane) =
        agent_doc_controller_io::project_controller::navigation_lane_session_for_client(
            tmux, &root, client_id,
        )?
    else {
        return Ok(configured_session.map(str::to_string));
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "claim_navigation_lane_target file={} client={} session={} provisioned={}",
            file.display(),
            client_id,
            lane.session,
            lane.provisioned,
        ),
    );
    Ok(Some(lane.session))
}

fn enforce_cross_session_claim(
    file: &Path,
    pane_id: &str,
    pane_tmux_session: &str,
    configured: &str,
    decision: CrossSessionDecision,
) -> Result<()> {
    match decision {
        CrossSessionDecision::Accept => Ok(()),
        CrossSessionDecision::AcceptStale => {
            eprintln!(
                "[claim] configured session '{}' is not alive — accepting claim on pane {} in session '{}' (stale-session auto-force)",
                configured, pane_id, pane_tmux_session
            );
            Ok(())
        }
        CrossSessionDecision::AcceptForce => {
            eprintln!(
                "warning [--force]: registering cross-session pane {} (session '{}', configured '{}')",
                pane_id, pane_tmux_session, configured
            );
            Ok(())
        }
        CrossSessionDecision::Reject => {
            // Structured signal first so plugins can branch on the reject and
            // offer Force claim / Switch project session / Cancel instead of
            // rendering the raw exit-1 bail text. Human message preserved below.
            let marker = cross_session_reject_marker(pane_id, pane_tmux_session, configured);
            eprintln!("{}", marker);
            // #x9ds: the structured signal above is stderr-only (the plugin branch
            // channel) and invisible to the ops.log gate-verify scan. Also record
            // it to ops.log so the #4wxr reject behavior is provable from ops.log
            // when driven live (claim from a pane in a non-configured session).
            agent_doc_ops_log_io::log_op(file, &marker);
            anyhow::bail!(
                "pane {} is in tmux session '{}' but project session is '{}'; switch to the configured session or pass --force",
                pane_id,
                pane_tmux_session,
                configured
            )
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaimOptions<'a> {
    pub position: Option<&'a str>,
    pub pane: Option<&'a str>,
    pub window: Option<&'a str>,
    pub force: bool,
    pub isolate: bool,
    pub new_pane: bool,
    /// `#ideriderindependentnav` P6: the editor surface client the claim acts
    /// for (`--client-id`). In `per_installation` mode an installation-scoped
    /// client's provisioned pane starts in its own navigation lane session,
    /// and a pane already in that lane is accepted as in the project session.
    pub client_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimPaneSource<'a> {
    ProvisionNew,
    Explicit(&'a str),
    Position(&'a str),
    Environment(&'a str),
}

fn claim_pane_source<'a>(
    new_pane: bool,
    pane: Option<&'a str>,
    position: Option<&'a str>,
    environment_pane: Option<&'a str>,
) -> ClaimPaneSource<'a> {
    if new_pane {
        ClaimPaneSource::ProvisionNew
    } else if let Some(pane) = pane {
        ClaimPaneSource::Explicit(pane)
    } else if let Some(position) = position {
        ClaimPaneSource::Position(position)
    } else if let Some(pane) = environment_pane {
        ClaimPaneSource::Environment(pane)
    } else {
        ClaimPaneSource::ProvisionNew
    }
}

pub fn run(
    file: &Path,
    options: ClaimOptions<'_>,
    effects: &dyn ClaimRuntimeEffects,
) -> Result<()> {
    let ClaimOptions {
        position,
        pane,
        window,
        force,
        isolate,
        new_pane,
        client_id,
    } = options;
    // --isolate: spawn a fresh Claude Code process in a new tmux window scoped to
    // the nearest git repo root for this document (#8jzg).
    if isolate {
        return run_isolate(file);
    }
    // Canonicalize to handle CWD drift (e.g., when CWD is in a submodule)
    let file = &file
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("file not found: {}", file.display()))?;
    // `#claimwrongstore`: the document's store, never the process cwd's. The
    // claim's stale cleanup, pane-occupancy check, bind, config merge, and
    // `claims.log` all use it, as `start`, the route, and sync's recovered-owner
    // bind (`#syncnorootfallback`) do: the project's `.agent-doc/`, or for a
    // document with no `.agent-doc` ancestor its canonical parent's.
    let store_root = agent_doc_project_root_io::project_root_or_file_parent(file)?;

    // Check for stale claims on this specific file and log if found
    validate_file_claim(file, &store_root)?;

    // Validate --window if provided: if dead, fall back to a live project window
    let effective_window: Option<String> = if let Some(win) = window {
        let alive = is_window_alive(win);
        if alive {
            Some(win.to_string())
        } else {
            eprintln!(
                "warning: window {} is dead, searching for alive window",
                win
            );
            find_alive_project_window(file, &store_root)
        }
    } else {
        None
    };

    // Resolve the claiming pane and reject a cross-session claim BEFORE any file
    // mutation. `#claim-validate-before-scaffold`: the empty-file auto-scaffold
    // below writes + commits the document, so a cross-session reject that only
    // fired afterwards left a committed `agent-doc(<doc>)` scaffold for a file the
    // operator never opted into (JB repro: an empty `test.md` was scaffolded and
    // committed, then the claim failed with "pane %N is in tmux session '1' but
    // project session is '0'"). Pane validation needs only the pane id and the
    // configured session, so run it first and fail closed before the scaffold
    // touches disk. The `// Pane validated — now safe to modify files` invariant
    // below applies to the auto-scaffold too.
    let tmux = agent_doc_tmux_io::configured_tmux();
    let environment_pane = agent_doc_tmux_io::current_pane_id_from_env();
    let pane_source = claim_pane_source(new_pane, pane, position, environment_pane.as_deref());
    let provision_new = matches!(pane_source, ClaimPaneSource::ProvisionNew);
    let pane_id = match pane_source {
        ClaimPaneSource::ProvisionNew => None,
        ClaimPaneSource::Explicit(pane) | ClaimPaneSource::Environment(pane) => {
            Some(pane.to_string())
        }
        ClaimPaneSource::Position(pos) => {
            if let Some(ref win) = effective_window {
                // Scope position detection to the specified window
                Some(agent_doc_tmux_io::pane_by_position_in_window(
                    &tmux, pos, win,
                )?)
            } else {
                Some(agent_doc_tmux_io::pane_by_position(&tmux, pos)?)
            }
        }
    };

    // Multi-session projects (`tmux_sessions`, GH #17): the authoritative
    // session is the document's binding, else the claiming pane's own allowed
    // session, else the allowed project pin; a pane in a disallowed session is
    // refused before any file mutation (`--force` does not widen the list).
    // The single-session default keeps the project pin unchanged.
    // `#loadprojectfordoccwd`: the session policy and the `tmux_session` pin are
    // the document store's config, never the process cwd's (a rootless
    // document's store has none until it is created).
    let session_policy = agent_doc_sync_io::sync::tmux_session_policy_for_root(&store_root);
    let project_tmux_session = project_config_io::project_tmux_session_for_root(&store_root);
    let configured_session = if session_policy.is_multi_session() {
        let claiming_pane_session = pane_id
            .as_deref()
            .filter(|pane_id| tmux.pane_alive(pane_id))
            .and_then(|pane_id| agent_doc_tmux_io::target_session_name(&tmux, pane_id))
            .filter(|session| !session.is_empty());
        if let Some(session) = claiming_pane_session.as_deref() {
            session_policy
                .require(
                    session,
                    agent_doc_sync::LayoutSessionAuthority::FocusedActor,
                )
                .map_err(|refused| anyhow::anyhow!("[claim] {refused}"))?;
        }
        agent_doc_sync::start_session_target(
            &session_policy,
            claiming_pane_session.as_deref(),
            agent_doc_sync_io::sync::document_tmux_session_binding(file).as_deref(),
            project_tmux_session.as_deref(),
        )
        .map_err(|refused| anyhow::anyhow!("[claim] {refused}"))?
        .map(|target| target.session)
    } else {
        project_tmux_session
    };

    // `#ideriderindependentnav` P6: the requester's own navigation lane, when
    // the claim acts for an installation lane's client (not created here).
    let requester_lane = claim_requester_lane(file, configured_session.as_deref(), client_id);

    // tmux_session frontmatter field is deprecated — no longer written on claim.
    // Session targeting now uses current_tmux_session() at route time.
    // Validate claiming pane is in the configured target session.
    // Reject cross-session claims unless --force is passed.
    if let Some(pane_id) = pane_id.as_deref()
        && tmux.pane_alive(pane_id)
    {
        let pane_tmux_session =
            agent_doc_tmux_io::target_session_name(&tmux, pane_id).unwrap_or_default();
        let in_requester_lane = requester_lane.as_deref().is_some_and(|lane| {
            lane == pane_tmux_session
                && project_root_for_claim(file).is_some_and(|root| {
                    agent_doc_controller_io::project_controller::is_owned_navigation_lane_session(
                        &tmux, &root, lane,
                    )
                })
        });
        if in_requester_lane {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claim_navigation_lane_pane_accepted file={} pane={} session={} client={}",
                    file.display(),
                    pane_id,
                    pane_tmux_session,
                    client_id.unwrap_or("none"),
                ),
            );
        }
        if let Some(configured) = configured_session.as_deref()
            && !in_requester_lane
            && !pane_tmux_session.is_empty()
            && pane_tmux_session != configured
        {
            let configured_alive = tmux.session_alive(configured);
            // `#xdocsuper0`: before an `AcceptStale` auto-force can commandeer
            // this document, consult its supervisor lease. If a live foreign
            // supervisor still holds a fresh lease on the document, refuse the
            // auto-reclaim (require explicit `--force`) so two supervisors never
            // own one document. The lease lookup is keyed by the canonical
            // document path (the controller's `document_id`); errors / absent
            // state degrade to `false` (no guard fired).
            let fresh_foreign_lease = agent_doc_project_root_io::project_root_containing(file)
                .map(|project_root| {
                    agent_doc_controller_io::project_controller::fresh_foreign_supervisor_lease_holds_document(
                        &project_root,
                        &file.to_string_lossy(),
                        std::process::id(),
                        agent_doc_controller_io::project_controller::SUPERVISOR_LEASE_GUARD_STALE_AFTER,
                    )
                })
                .unwrap_or(false);
            enforce_cross_session_claim(
                file,
                pane_id,
                &pane_tmux_session,
                configured,
                cross_session_decision_with_current(
                    &pane_tmux_session,
                    configured,
                    configured_alive,
                    tmux.current_session().as_deref(),
                    force,
                    fresh_foreign_lease,
                ),
            )?;
        }
    }

    // `#ghrecvpolicy` phase 2: the claim takes the document's session, so its
    // owner is recorded before any file mutation. A member other than the
    // workspace owner asks the project controller, which refuses when another
    // principal holds the session.
    record_claim_session_owner(file, &store_root)?;

    // Auto-scaffold empty files with full template BEFORE ensure_session.
    // ensure_session only writes agent_doc_session — it doesn't set agent_doc_format
    // or add components. Empty files need the full template in one step.
    let mut content = {
        let raw = effects.current_document_content(file, "claim_empty_scaffold")?;
        let extension = file.extension().and_then(std::ffi::OsStr::to_str);
        if should_scaffold_empty_markdown(&raw, extension) {
            eprintln!("[claim] auto-scaffolding empty file: {}", file.display());
            let session_id = uuid::Uuid::new_v4();
            let scaffold = render_empty_template_scaffold_for_path(&session_id.to_string(), file);
            agent_doc_project_config_io::workspace_access::enforce_sender_created_components(
                file, &raw, &scaffold,
            )?;
            effects.atomic_write(file, &scaffold)?;
            agent_doc_snapshot_io::checkpoint_document_baseline(
                file,
                &scaffold,
                agent_doc_ops_log_io::log_op,
            )?;
            effects.commit(file).ok(); // best-effort commit
            scaffold
        } else {
            raw
        }
    };

    // Extract/generate session UUID from the authoritative document state. Once
    // claim has written a scaffold/default, keep that successful write as the
    // next baseline instead of re-querying an active editor that may still be in
    // a typing debounce window for our own mutation.
    let (updated_content, session_id) = frontmatter::ensure_session(&content)?;

    // Pane id, tmux handle, and the cross-session guard were resolved above,
    // before the auto-scaffold (`#claim-validate-before-scaffold`).

    // Pane validated — now safe to modify files
    if updated_content != content {
        effects
            .atomic_write(file, &updated_content)
            .with_context(|| format!("failed to write {}", file.display()))?;
        eprintln!("Generated session UUID: {}", session_id);
        content = updated_content;
    }

    // Persist before every provisioning branch: the new supervisor reads the
    // document, so an in-memory-only UUID would be replaced during startup.
    // Check if pane is already claimed by a different session.
    // Per the Binding invariant (SPEC §8.5): "document drives pane resolution —
    // find existing OR provision new, NEVER commandeer another document's pane."
    let file_str = file.to_string_lossy();
    if let Some(pane_id) = pane_id.as_deref() {
        // The store the bind below writes (and evicts this pane's other
        // entries from), so the occupancy check sees what the bind would
        // replace (`#claimwrongstore`).
        let registry =
            agent_doc_session_registry_io::load_existing_in(&store_root).unwrap_or_default();
        for (registry_key, entry) in &registry {
            let same_document = registry_entry_matches_claimed_document(
                file,
                &session_id,
                ClaimRegistryEntry {
                    registry_key,
                    session_id: &entry.session_id,
                    file: &entry.file,
                    cwd: &entry.cwd,
                    window: &entry.window,
                },
                agent_doc_git_io::dirs::resolve_canonical_or_absolute_file_path,
            );
            if entry.pane == pane_id && !same_document && tmux.pane_alive(pane_id) {
                let existing_label = claimed_session_label(ClaimRegistryEntry {
                    registry_key,
                    session_id: &entry.session_id,
                    file: &entry.file,
                    cwd: &entry.cwd,
                    window: &entry.window,
                });
                if force {
                    eprintln!(
                        "warning: overwriting claim on pane {} (was {} → {})",
                        pane_id,
                        existing_label,
                        session_id_short(&session_id)
                    );
                } else {
                    // Pane is occupied — provision a new pane instead of erroring.
                    // This enforces the Binding invariant: never commandeer.
                    eprintln!(
                        "[claim] pane {} is already claimed by {} (file: {}); provisioning a new pane",
                        pane_id, existing_label, entry.file
                    );
                    provision_authoritative_pane(
                        effects,
                        &tmux,
                        file,
                        &session_id,
                        &file_str,
                        claim_provision_session(
                            &tmux,
                            file,
                            configured_session.as_deref(),
                            requester_lane.as_deref(),
                            client_id,
                        )?
                        .as_deref(),
                    )?;
                    return Ok(());
                }
            }
        }
    }

    // Cross-root binding guard (SPEC §8.5): the calling root's durable registry
    // only records documents rooted under it, so the registry loop above cannot
    // see a pane owned by a document rooted in another project/submodule. Inspect
    // the pane's live process tree directly: if it runs an agent-doc/codex owner
    // session for a different document, never commandeer it — provision a new
    // pane. Without this, a new document claimed from inside another document's
    // live pane (e.g. a submodule Codex session) aliases onto that pane and no
    // real pane for the new document ever appears.
    if let Some(pane_id) = pane_id.as_deref()
        && !force
        && tmux.pane_alive(pane_id)
        && agent_doc_sync_io::sync::pane_runs_other_document_owner(&tmux, pane_id, file)
    {
        eprintln!(
            "[claim] pane {} runs a live agent-doc/codex session for another document; provisioning a new pane instead of commandeering it",
            pane_id
        );
        provision_authoritative_pane(
            effects,
            &tmux,
            file,
            &session_id,
            &file_str,
            claim_provision_session(
                &tmux,
                file,
                configured_session.as_deref(),
                requester_lane.as_deref(),
                client_id,
            )?
            .as_deref(),
        )?;
        return Ok(());
    }

    // Default to template+crdt if neither format nor write_mode nor legacy mode is set
    {
        if let Some(updated) = default_format_and_write_content(&content)? {
            effects.atomic_write(file, &updated).with_context(|| {
                format!(
                    "failed to write agent_doc_format/write to {}",
                    file.display()
                )
            })?;
            eprintln!(
                "set agent_doc_format=template, agent_doc_write=crdt in {}",
                file.display()
            );
            content = updated;
        }
    }

    // Scaffold default components for template documents
    {
        let is_template = uses_template_format(&content)?;
        if let Some(scaffolded) = scaffold_default_template_components(&content)? {
            // GH #40: the claim's default components follow the recipient's
            // `[receive]` policy when the claimant is not the workspace owner.
            agent_doc_project_config_io::workspace_access::enforce_sender_created_components(
                file,
                &content,
                &scaffolded,
            )?;
            effects.atomic_write(file, &scaffolded).with_context(|| {
                format!(
                    "failed to write component scaffolding to {}",
                    file.display()
                )
            })?;
            eprintln!("scaffolded default components in {}", file.display());
        }

        // Merge default components into the document's project
        // `.agent-doc/config.toml` if template format (`#claimwrongstore`: not
        // the process cwd's project).
        if is_template {
            let config_path = store_root.join(".agent-doc").join("config.toml");
            let mut proj_cfg = project_config_io::load_project_from(&config_path);

            merge_default_template_component_config(&mut proj_cfg);

            if let Err(e) = project_config_io::save_project_to(&proj_cfg, &config_path) {
                eprintln!("warning: failed to save config with components: {}", e);
            } else {
                eprintln!("merged default components into .agent-doc/config.toml");
            }
        }
    }

    if provision_new {
        eprintln!(
            "[claim] provisioning a new pane in authoritative session {}",
            requester_lane
                .as_deref()
                .or(configured_session.as_deref())
                .unwrap_or("(auto-detect)")
        );
        provision_authoritative_pane(
            effects,
            &tmux,
            file,
            &session_id,
            &file_str,
            claim_provision_session(
                &tmux,
                file,
                configured_session.as_deref(),
                requester_lane.as_deref(),
                client_id,
            )?
            .as_deref(),
        )?;
        return Ok(());
    }

    let pane_id = pane_id.context("claim pane resolution unexpectedly omitted a target")?;

    // Register session → pane (use the pane's actual PID, not our short-lived CLI PID)
    // Resolve cwd to the nearest git repo root for the document to avoid superproject
    // drift when claiming submodule-hosted documents (#tw4a).
    let pane_pid = agent_doc_tmux_io::pane_pid(&tmux, &pane_id).unwrap_or_else(std::process::id);
    let resolved_cwd = agent_doc_git_io::dirs::resolve_pane_cwd(file);
    eprintln!(
        "[claim] using cwd={} for registry entry",
        resolved_cwd.display()
    );
    sessions::register_with_pid_and_cwd_in(
        &store_root,
        &session_id,
        &pane_id,
        &file_str,
        pane_pid,
        &resolved_cwd.to_string_lossy(),
    )?;

    // Focus the claimed pane (select-window + select-pane for cross-window support)
    if tmux.pane_alive(&pane_id) {
        if let Err(e) = tmux.select_pane(&pane_id) {
            eprintln!("warning: failed to focus pane {}: {}", pane_id, e);
        } else {
            eprintln!("focused pane {}", pane_id);
        }
    } else {
        eprintln!("warning: pane {} is not alive, skipping focus", pane_id);
    }

    // Show a brief notification on the target pane
    let msg = format!("Claimed {} (pane {})", file_str, pane_id);
    if let Err(e) = agent_doc_tmux_io::show_message(&tmux, &pane_id, "3000", &msg) {
        eprintln!("warning: display-message failed: {}", e);
    }

    // Append to claims log so the skill can display it on next invocation
    let log_line = format!("Claimed {} for pane {}\n", file_str, pane_id);
    let log_path = store_root.join(".agent-doc/claims.log");
    if let Some(parent) = log_path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        eprintln!("warning: failed to create claims log dir: {}", e);
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(mut f) => {
            if let Err(e) = write!(f, "{}", log_line) {
                eprintln!("warning: failed to write claims log: {}", e);
            }
        }
        Err(e) => eprintln!("warning: failed to open claims log: {}", e),
    }

    eprintln!(
        "Claimed {} for pane {} (session {})",
        file.display(),
        pane_id,
        session_id_short(&session_id)
    );

    // Ensure the document has a snapshot + git baseline. If already initialized
    // (snapshot exists), this is a no-op.
    if let Err(e) = agent_doc_workflow_io::document_init::ensure_initialized(
        file,
        |file| effects.ensure_session_uuid(file),
        |file| effects.commit(file),
        agent_doc_ops_log_io::log_op,
    ) {
        eprintln!("warning: failed to initialize document: {}", e);
    }

    // Lazy-start watch daemon if not running
    match agent_doc_watch_io::ensure_running() {
        Ok(true) => eprintln!("Watch daemon started."),
        Ok(false) => {} // already running
        Err(e) => eprintln!("warning: could not start watch daemon: {}", e),
    }

    Ok(())
}

/// Validate the existing claim for a file: if the claimed pane is dead, log and
/// remove it so the new claim can proceed cleanly. This handles the common case
/// of stale claims after a machine restart (tmux pane IDs are reassigned).
///
/// This is intentionally file-scoped: explicit claim must not run the global
/// resync/prune path or wait on unrelated panes before it fences and mutates the
/// requested document.
///
/// `#claimwrongstore`: it cleans the document's store (`store_root`), the one
/// the claim then binds in, not the process cwd's. A store that does not exist
/// yet holds no claim and is not created here.
fn validate_file_claim(file: &Path, store_root: &Path) -> Result<()> {
    let file_str = file.to_string_lossy();
    let registry_path = agent_doc_session_registry_io::registry_path_in(store_root);
    if !registry_path.is_file() {
        return Ok(());
    }
    let _lock = agent_doc_session_registry_io::registry_lock::acquire(
        &registry_path,
        "validate a file claim",
    )
    .with_context(|| format!("failed to lock registry before claiming {}", file.display()))?;
    let registry = agent_doc_session_registry_io::load_in(store_root)
        .with_context(|| format!("failed to load registry before claiming {}", file.display()))?;

    let tmux = agent_doc_tmux_io::configured_tmux();

    // Find entries pointing to this file with dead panes
    let stale_keys: Vec<(String, String)> = registry
        .iter()
        .filter(|(registry_key, entry)| {
            registry_entry_matches_claimed_document(
                file,
                "",
                ClaimRegistryEntry {
                    registry_key,
                    session_id: &entry.session_id,
                    file: &entry.file,
                    cwd: &entry.cwd,
                    window: &entry.window,
                },
                agent_doc_git_io::dirs::resolve_canonical_or_absolute_file_path,
            ) && !agent_doc_supervisor_process::session_liveness::pane_owns_live_agent(
                &tmux,
                &entry.pane,
            )
        })
        .map(|(k, e)| (k.clone(), e.pane.clone()))
        .collect();

    if stale_keys.is_empty() {
        return Ok(());
    }

    // Remove stale entries and save
    let mut registry = registry;
    for (key, pane) in &stale_keys {
        eprintln!(
            "stale claim: {} was bound to pane {} with no live agent, replacing",
            file_str, pane
        );
        registry.remove(key);
    }
    agent_doc_session_registry_io::save_in(store_root, &registry).with_context(|| {
        format!(
            "failed to save stale-claim registry cleanup for {}",
            file.display()
        )
    })?;
    for (key, pane) in stale_keys {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "session_registry_metadata_removed caller=claim reason=stale_file_claim file={} registry_key={} pane={}",
                file.display(),
                key,
                pane,
            ),
        );
    }
    Ok(())
}

/// Check if a tmux window is alive by listing its panes.
fn is_window_alive(window: &str) -> bool {
    let tmux = agent_doc_tmux_io::configured_tmux();
    agent_doc_tmux_io::list_panes(&tmux, Some(window), "#{pane_id}").is_ok()
}

/// Search the document store's durable registry for a live window of the
/// document's project.
///
/// Iterates the entries of `store_root`'s registry (the store this claim binds
/// in). For each entry whose `cwd` is the pane cwd a bind of `file` records
/// (`resolve_pane_cwd`, the document's nearest git root, as claim and the
/// route record it) and whose `window` is set, checks if the window is alive.
/// Returns the first alive match.
///
/// `#cwdfallbackrest`: never the process cwd's registry or cwd. Read from the
/// cwd, a `--window` fallback run from another project adopted a window of
/// that project's panes, and a store that does not exist yet was created.
fn find_alive_project_window(file: &Path, store_root: &Path) -> Option<String> {
    let registry = agent_doc_session_registry_io::load_existing_in(store_root).ok()?;
    let cwd = agent_doc_git_io::dirs::resolve_pane_cwd(file)
        .to_string_lossy()
        .to_string();
    let result = find_alive_window_in_registry(
        registry
            .iter()
            .map(|(registry_key, entry)| ClaimRegistryEntry {
                registry_key,
                session_id: &entry.session_id,
                file: &entry.file,
                cwd: &entry.cwd,
                window: &entry.window,
            }),
        &cwd,
        is_window_alive,
    );
    if let Some(window) = &result {
        eprintln!("found alive window {} from registry", window);
    }
    result
}

/// Spawn a fresh Claude Code session in a new tmux window, with cwd set to the
/// nearest git repo root for the document. This scopes CLAUDE.md, memory, and
/// skills to that repo rather than the superproject (#8jzg).
fn run_isolate(file: &Path) -> Result<()> {
    let file = &file
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("file not found: {}", file.display()))?;

    // Resolve nearest git root for the document
    let cwd = agent_doc_git_io::dirs::resolve_pane_cwd(file);
    let file_str = file.to_string_lossy();

    eprintln!(
        "[claim --isolate] spawning Claude in new window: cwd={} file={}",
        cwd.display(),
        file_str
    );

    // Resolve the agent-doc binary path (same binary currently running)
    let agent_doc_bin = std::env::current_exe()
        .unwrap_or_else(|_| "agent-doc".into())
        .to_string_lossy()
        .to_string();

    // Create a new tmux window running claude in the submodule root
    let shell_cmd = format!(
        "cd {} && {} start {}",
        cwd.display(),
        agent_doc_bin,
        file_str,
    );

    let tmux = agent_doc_tmux_io::configured_tmux();
    agent_doc_tmux_io::new_window_in_cwd(
        &tmux,
        cwd.to_string_lossy().as_ref(),
        "agent-doc",
        &shell_cmd,
    )
    .context("failed to run tmux new-window")?;

    eprintln!(
        "[claim --isolate] new window spawned with cwd={}",
        cwd.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn session_id_abbreviation_is_short_and_utf8_safe() {
        assert_eq!(session_id_short("abc"), "abc");
        assert_eq!(session_id_short("123456789"), "12345678");
        assert_eq!(session_id_short("ééééééééé"), "éééééééé");
    }

    #[test]
    fn claim_pane_source_requires_explicit_ownership_evidence() {
        assert_eq!(
            claim_pane_source(false, Some("%explicit"), Some("left"), Some("%environment")),
            ClaimPaneSource::Explicit("%explicit")
        );
        assert_eq!(
            claim_pane_source(false, None, Some("left"), Some("%environment")),
            ClaimPaneSource::Position("left")
        );
        assert_eq!(
            claim_pane_source(false, None, None, Some("%environment")),
            ClaimPaneSource::Environment("%environment")
        );
        assert_eq!(
            claim_pane_source(false, None, None, None),
            ClaimPaneSource::ProvisionNew
        );
        assert_eq!(
            claim_pane_source(true, Some("%explicit"), Some("left"), Some("%environment")),
            ClaimPaneSource::ProvisionNew
        );
    }

    #[derive(Default)]
    struct RecordingEffects {
        provisions: Mutex<Vec<(Option<String>, Vec<String>)>>,
    }

    impl ClaimRuntimeEffects for RecordingEffects {
        fn current_document_content(&self, _file: &Path, _source: &str) -> Result<String> {
            unreachable!("not used by provisioning contract test")
        }

        fn atomic_write(&self, _file: &Path, _content: &str) -> Result<()> {
            unreachable!("not used by provisioning contract test")
        }

        fn ensure_session_uuid(&self, _file: &Path) -> Result<EnsureFormattedSessionResult> {
            unreachable!("not used by provisioning contract test")
        }

        fn commit(&self, _file: &Path) -> Result<bool> {
            unreachable!("not used by provisioning contract test")
        }

        fn provision_pane(
            &self,
            _tmux: &tmux_router::Tmux,
            _file: &Path,
            _session_id: &str,
            _file_path: &str,
            context_session: Option<&str>,
            col_args: &[String],
        ) -> Result<String> {
            self.provisions
                .lock()
                .unwrap()
                .push((context_session.map(str::to_owned), col_args.to_vec()));
            Ok("%new".to_string())
        }
    }

    #[test]
    fn new_pane_provisioning_targets_authoritative_session_once_without_column_reuse() {
        let effects = RecordingEffects::default();
        let tmux = agent_doc_tmux_io::configured_tmux();

        provision_authoritative_pane(
            &effects,
            &tmux,
            Path::new("/repo/plan.md"),
            "session-id",
            "/repo/plan.md",
            Some("project-session"),
        )
        .unwrap();

        assert_eq!(
            *effects.provisions.lock().unwrap(),
            vec![(Some("project-session".to_string()), Vec::new())]
        );
    }

    /// `#ideriderindependentnav` P6: a claim acts for its client's own lane
    /// only in `per_installation` mode, for an installation-scoped client, and
    /// when the claim's authoritative session is the project pin.
    #[test]
    fn claim_requester_lane_is_the_clients_lane_only_for_the_pinned_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let config = dir.path().join(".agent-doc/config.toml");
        std::fs::write(
            &config,
            "tmux_session = \"proj\"\neditor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let doc = dir.path().join("doc.md");
        std::fs::write(&doc, "x").unwrap();
        let idea = Some("jetbrains@IU.0a1b2c3d-pid:41");
        assert_eq!(
            claim_requester_lane(&doc, Some("proj"), idea).as_deref(),
            Some("proj-IU-0a1b2c3d")
        );
        assert_eq!(claim_requester_lane(&doc, Some("other"), idea), None);
        assert_eq!(claim_requester_lane(&doc, None, idea), None);
        assert_eq!(claim_requester_lane(&doc, Some("proj"), None), None);
        assert_eq!(
            claim_requester_lane(&doc, Some("proj"), Some("vscode-pid:9")),
            None
        );
        std::fs::write(&config, "tmux_session = \"proj\"\n").unwrap();
        assert_eq!(claim_requester_lane(&doc, Some("proj"), idea), None);
    }

    /// `#ideriderindependentnav` P6: a claim for a lane client provisions into
    /// that client's lane session (created on first use); without a lane the
    /// authoritative session is unchanged. Isolated tmux server only.
    #[test]
    #[ignore = "isolated tmux integration test; run make tmux-ci"]
    fn navigation_lane_requester_claim_provisions_into_the_clients_lane() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"proj\"\neditor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let doc = dir.path().join("doc.md");
        std::fs::write(&doc, "x").unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("claim-navigation-lane");
        tmux.new_session("proj", dir.path()).unwrap();
        let idea = Some("jetbrains@IU.0a1b2c3d-pid:41");
        let lane = claim_requester_lane(&doc, Some("proj"), idea);
        assert_eq!(
            claim_provision_session(&tmux, &doc, Some("proj"), lane.as_deref(), idea)
                .unwrap()
                .as_deref(),
            Some("proj-IU-0a1b2c3d")
        );
        assert!(tmux.session_alive("proj-IU-0a1b2c3d"));
        let root = project_root_for_claim(&doc).unwrap();
        assert!(
            agent_doc_controller_io::project_controller::is_owned_navigation_lane_session(
                &tmux,
                &root,
                "proj-IU-0a1b2c3d"
            ),
            "a pane in the requester's own lane passes the cross-session check"
        );
        assert!(
            !agent_doc_controller_io::project_controller::is_owned_navigation_lane_session(
                &tmux, &root, "proj"
            )
        );
        assert_eq!(
            claim_provision_session(&tmux, &doc, Some("proj"), None, idea)
                .unwrap()
                .as_deref(),
            Some("proj"),
            "no requester lane keeps the authoritative session"
        );
    }

    #[test]
    fn enforce_cross_session_claim_errors_on_reject() {
        let dir = tempfile::tempdir().unwrap();
        // find_project_root walks up for an `.agent-doc/` dir to resolve ops.log.
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("doc.md");
        std::fs::write(&doc, "x").unwrap();
        let err =
            enforce_cross_session_claim(&doc, "%12", "claude", "0", CrossSessionDecision::Reject)
                .expect_err("reject should fail closed");
        assert_eq!(
            err.to_string(),
            "pane %12 is in tmux session 'claude' but project session is '0'; switch to the configured session or pass --force"
        );
        // #x9ds: the reject marker is recorded to ops.log (not just stderr) so the
        // #4wxr behavior is provable from the ops.log gate-verify scan.
        let log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            log.contains(
                "[claim] cross-session-reject pane_id=%12 pane_session=claude configured=0"
            ),
            "reject marker should reach ops.log: {log}"
        );
    }
}
