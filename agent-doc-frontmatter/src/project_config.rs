//! # Module: project_config
//!
//! Pure project-level configuration schema and parsing helpers.
//! File-backed `.agent-doc/config.toml` loading and saving lives in
//! `agent-doc-orchestration`.
//!
//! ## Spec
//! - Defines `ProjectConfig`: per-project settings (tmux_session, tmux_sessions, components).
//! - Defines `ComponentConfig`: per-component patch configuration (mode, timestamps, hooks).
//! - `parse_project_toml()` parses a TOML string into a `ProjectConfig`.
//! - `parse_legacy_components_toml()` parses legacy `components.toml` bodies.
//! - `is_agent_doc_document()` applies the pure document opt-in predicate from
//!   resolved config, relative path, and document content.
//!
//! ## Agentic Contracts
//! - No filesystem or current-directory access: callers provide config/document
//!   content and project-relative paths explicitly.
//! - Parse failures are returned as `Err`; defaulting and warning policy belongs
//!   to the orchestration IO adapter.
//! - Document opt-in evaluation is deterministic for a given config, path, and
//!   content.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::frontmatter::{
    FreeTextExecutionMode, Frontmatter, PendingCaptureGuardMode, TerminalHostPreference,
};

/// Project terminal presentation policy. The project `tmux_session` binding
/// remains the only session-name setting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTerminalConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<TerminalHostPreference>,
    /// External-terminal command template. `{tmux_command}` is substituted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Whether a missing tmux session may be created automatically. Defaults true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_start_tmux: Option<bool>,
    /// IDE attach command template. `{session}` and `{tmux_command}` are substituted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_command: Option<String>,
}

/// Optional publication policy for commits produced by agent-doc closeout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommitPushMode {
    /// Keep closeout commits local. This is the default.
    #[default]
    Off,
    /// Push the current branch to its configured upstream without force.
    FfOnly,
}

/// Project commit policy (`[commit]` in `.agent-doc/config.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitConfig {
    /// Optional post-closeout publication. Defaults to `off`.
    #[serde(default)]
    pub push: CommitPushMode,
}

impl CommitConfig {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Guard modes for `[guards]` in `.agent-doc/config.toml`.
///
/// `#guardkeyalias`: each field also accepts its **frontmatter** spelling as an
/// alias. The same guard is named `pending_done_guard` in document frontmatter
/// but `pending_done` here, and serde silently parses an unknown key to `None` —
/// so writing the frontmatter spelling into `[guards]` produced no error, no
/// warning, and no guard, and the next config rewrite dropped the key entirely
/// (observed live 2026-07-18: `pending_done_guard = "warn"` was accepted by the
/// file, ignored by the binary, then silently erased, and an agent had to
/// hand-edit the file to the canonical key).
///
/// Accepting both spellings makes the binary own the reconciliation: either key
/// parses, and serialization always re-emits the canonical short name, so the
/// file self-heals on the next write instead of needing a manual edit.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GuardConfig {
    #[serde(
        default,
        alias = "pending_capture_guard",
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_capture: Option<PendingCaptureGuardMode>,
    #[serde(
        default,
        alias = "pending_done_guard",
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_done: Option<PendingCaptureGuardMode>,
    #[serde(
        default,
        alias = "review_done_guard",
        skip_serializing_if = "Option::is_none"
    )]
    pub review_done: Option<PendingCaptureGuardMode>,
    #[serde(
        default,
        alias = "auto_done_guard",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_done: Option<bool>,
}

pub fn resolve_pending_capture_guard_mode(
    frontmatter: &Frontmatter,
    project_config: &ProjectConfig,
) -> PendingCaptureGuardMode {
    frontmatter
        .pending_capture_guard
        .or(project_config.guards.pending_capture)
        .unwrap_or_default()
}

pub fn resolve_pending_done_guard_mode(
    frontmatter: &Frontmatter,
    project_config: &ProjectConfig,
) -> PendingCaptureGuardMode {
    if let Some(mode) = frontmatter.pending_done_guard {
        return mode;
    }
    if let Some(mode) = project_config.guards.pending_done {
        return mode;
    }
    if frontmatter
        .session
        .as_deref()
        .is_some_and(|session| !session.trim().is_empty())
    {
        return PendingCaptureGuardMode::Strict;
    }
    PendingCaptureGuardMode::Warn
}

pub fn resolve_review_done_guard_mode(
    frontmatter: &Frontmatter,
    project_config: &ProjectConfig,
) -> PendingCaptureGuardMode {
    frontmatter
        .review_done_guard
        .or(project_config.guards.review_done)
        .unwrap_or(PendingCaptureGuardMode::Off)
}

pub fn resolve_auto_done(frontmatter: &Frontmatter, project_config: &ProjectConfig) -> bool {
    frontmatter
        .auto_done
        .or(project_config.guards.auto_done)
        .unwrap_or(false)
}

/// Resolve the default-off per-component convergence experiment.
pub fn resolve_per_component_convergence(
    frontmatter: &Frontmatter,
    project_config: &ProjectConfig,
) -> bool {
    frontmatter
        .per_component_convergence
        .or(project_config.agent_doc_per_component_convergence)
        .unwrap_or(false)
}

/// Workspace-level lint configuration (`[lint]` section in
/// `.agent-doc/config.toml`).
///
/// Currently exposes a single key, `dialect`, controlling the
/// `tagpath lint --dialect agent-doc` finalize gate. See
/// `crate::frontmatter::LintDialectMode` for the resolved semantics.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LintConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<crate::frontmatter::LintDialectMode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SshProfileConfig {
    /// Resolved SSH targets for a named profile.
    #[serde(default)]
    pub targets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SshDocConfig {
    /// Optional profile name to resolve for this document path.
    #[serde(default)]
    pub profile: Option<String>,
    /// Optional direct targets for this document path.
    #[serde(default)]
    pub targets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SshConfig {
    /// Named SSH profiles that expand to concrete targets.
    #[serde(default)]
    pub profiles: BTreeMap<String, SshProfileConfig>,
    /// Relative document paths that require SSH metadata resolution.
    #[serde(default)]
    pub docs: BTreeMap<String, SshDocConfig>,
}

/// Component patch configuration (mode, timestamps, max entries, hooks).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComponentConfig {
    /// Patch mode: "replace" (default), "append", "prepend".
    /// `patch` is the primary key; `mode` is a backward-compatible alias.
    #[serde(default = "default_patch_mode", alias = "mode")]
    pub patch: String,
    /// Merge strategy: "append-friendly" (default) or "strict".
    /// "append-friendly" auto-resolves conflicts where both sides only appended.
    /// "strict" preserves all conflict markers for manual resolution.
    /// Currently parsed for config validation; merge runs at document level.
    #[serde(default = "default_merge_strategy")]
    #[allow(dead_code)]
    pub merge_strategy: String,
    /// Auto-prefix entries with ISO timestamp (for append/prepend modes)
    #[serde(default)]
    pub timestamp: bool,
    /// Auto-trim old entries in append/prepend modes (0 = unlimited)
    #[serde(default)]
    pub max_entries: usize,
    /// Trim component content to the last N lines after patching (0 = unlimited).
    /// Currently used by template.rs post-patch processing.
    #[serde(default)]
    #[allow(dead_code)]
    pub max_lines: usize,
    /// Shell command to run before patching (stdin: content, stdout: transformed)
    #[serde(default)]
    pub pre_patch: Option<String>,
    /// Shell command to run after patching (fire-and-forget)
    #[serde(default)]
    pub post_patch: Option<String>,
}

fn default_patch_mode() -> String {
    "replace".to_string()
}

fn default_merge_strategy() -> String {
    "append-friendly".to_string()
}

/// Opt-in document gating (`[documents]` section in `.agent-doc/config.toml`).
///
/// Controls which `.md` files agent-doc may auto-convert into a session. By
/// default a plain `.md` is **not** an agent-doc document — it must opt in via
/// frontmatter (an `agent_doc_*` field), a matching `include` glob here, or the
/// `auto_session_for_all_md` escape hatch. See
/// [`is_agent_doc_document`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DocumentsConfig {
    /// Project-relative globs whose matching `.md` files are treated as
    /// agent-doc session documents (e.g. `["tasks/**/*.md", "plan.md"]`).
    #[serde(default)]
    pub include: Vec<String>,
    /// Legacy escape hatch restoring the old "every `.md` is a session"
    /// behavior. Default `false`.
    #[serde(default)]
    pub auto_session_for_all_md: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VisionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentVisionConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentVisionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl VisionConfig {
    pub fn agent_config(&self, agent_name: &str) -> Option<&AgentVisionConfig> {
        self.agents.get(agent_name)
    }

    pub fn effective_provider(&self, agent_name: Option<&str>) -> Option<&str> {
        if let Some(name) = agent_name
            && let Some(ac) = self.agents.get(name)
            && let Some(ref p) = ac.provider
        {
            return Some(p.as_str());
        }
        self.provider.as_deref()
    }

    pub fn effective_model(&self, agent_name: Option<&str>) -> Option<&str> {
        if let Some(name) = agent_name
            && let Some(ac) = self.agents.get(name)
            && let Some(ref m) = ac.model
        {
            return Some(m.as_str());
        }
        self.model.as_deref()
    }

    pub fn effective_api_key(&self, agent_name: Option<&str>) -> Option<&str> {
        if let Some(name) = agent_name
            && let Some(ac) = self.agents.get(name)
            && let Some(ref k) = ac.api_key
        {
            return Some(k.as_str());
        }
        self.api_key.as_deref()
    }

    pub fn agent_mode(&self, agent_name: &str) -> Option<&str> {
        self.agents
            .get(agent_name)
            .and_then(|ac| ac.mode.as_deref())
    }
}

/// Project-level configuration, read from `.agent-doc/config.toml` relative to CWD.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// Default agent backend for documents in this project. Document
    /// frontmatter and an explicit CLI `--agent` still take precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    /// Target tmux session name for this project.
    #[serde(default)]
    pub tmux_session: Option<String>,
    /// Allowed tmux sessions for multi-session projects (GH #17). Empty (the
    /// default) keeps the single-session model: `tmux_session` plus ambient
    /// auto-detect. When non-empty, route/start/sync/layout resolve each
    /// document to one of these sessions (explicit window, the document's
    /// existing pane, its `tmux_session` frontmatter binding, then the project
    /// pin) and refuse any target outside the list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmux_sessions: Vec<String>,
    /// How several editor installations on this project share tmux
    /// navigation (`#ideriderindependentnav`): `shared` (the default; one
    /// `agent-doc` window, driven by the most recently focused installation)
    /// or `per_installation` (each installation-scoped editor navigates its own
    /// lane session `<tmux_session>-<installation>`). Kept as the raw spelling
    /// so an unknown value can be reported instead of silently picking a mode;
    /// see `agent_doc_project_config_io::editor_navigation_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_navigation: Option<String>,
    /// Optional tmux client executable. Use an absolute path when GUI/IDE and
    /// terminal environments expose different tmux versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_bin: Option<String>,
    /// Project terminal policy. Session naming stays in `tmux_session` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<ProjectTerminalConfig>,
    /// Commit and publication policy. Publication is disabled unless explicitly
    /// configured as `[commit] push = "ff-only"`.
    #[serde(default, skip_serializing_if = "CommitConfig::is_default")]
    pub commit: CommitConfig,
    /// Explicit opt-in for automatic compaction/reload policies.
    /// Session-accretion heuristics never compact by themselves; omit to disable.
    #[serde(default, alias = "auto_compact")]
    pub agent_doc_auto_compact: Option<usize>,
    /// Explicit opt-in for the supervisor idle-queue watch to pre-emptively
    /// interleave a context-clear (`/clear`) before an active queue head when
    /// session accretion is unhealthy (`#nm1x-no-preempt-clear`). Off by default
    /// so a manual `Run Agent Doc` / auto-loop drain never fires a pre-emptive
    /// `/clear` that churns the session or is rejected mid-turn.
    #[serde(default, alias = "queue_context_reset")]
    pub agent_doc_queue_context_reset: Option<bool>,
    /// Explicit opt-in for terminal convergence scoped to retained-write-owned
    /// components. Omit to preserve whole-document equality.
    #[serde(default, alias = "per_component_convergence")]
    pub agent_doc_per_component_convergence: Option<bool>,
    /// Explicit opt-in for opportunistic gated-review auto-verification
    /// (`#optverify`). When true, preflight may auto-flip a gated `[/]` review
    /// item carrying a verify predicate to `[x]` once its proof marker is
    /// provable from `ops.log`. A per-document frontmatter
    /// `agent_doc_gate_autoverify` takes precedence. Off by default — never
    /// silently flip a human gate without this opt-in.
    #[serde(default, alias = "gate_autoverify")]
    pub agent_doc_gate_autoverify: Option<bool>,
    /// Project-default execution strategy for free text admitted from
    /// `agent:exchange` or `agent:queue` after the binary creates backlog items.
    /// Values: `auto` (prefer `/goal` when available), `goal` (use `/goal` when
    /// available, otherwise queue), `queue` (always queue).
    #[serde(default, alias = "free_text_execution")]
    pub agent_doc_free_text_execution: Option<FreeTextExecutionMode>,
    /// Project-default context-usage percentage (0–100) at or above which an
    /// opted-in editor pre-emptively runs `/clear` (`#clear-opt-in-threshold`).
    /// A per-document frontmatter `agent_doc_clear_threshold` takes precedence;
    /// absent here too, the built-in default of 50 applies.
    #[serde(default, alias = "clear_threshold")]
    pub agent_doc_clear_threshold: Option<u8>,
    /// Project-default quiet period in milliseconds before a mid-turn operator
    /// edit counts as settled steering (`#midturn-steering`). A per-document
    /// frontmatter `agent_doc_steering_debounce_ms` takes precedence; absent
    /// here too, the built-in default of 2500 applies.
    #[serde(default, alias = "steering_debounce_ms")]
    pub agent_doc_steering_debounce_ms: Option<u64>,
    /// Project-default hard max-hold in milliseconds for the steering
    /// typing-completion gate (`#steeringtypinggate`): an item that has not
    /// settled by then is delivered anyway, flagged `possibly_partial`.
    /// Absent, `agent_doc_debounce::edit_settle::DEFAULT_MAX_HOLD_MS` applies.
    #[serde(default, alias = "steering_max_hold_ms")]
    pub agent_doc_steering_max_hold_ms: Option<u64>,
    /// Window in milliseconds after a steering delivery in which a re-edit of
    /// the same item labels the delivery `premature` in the completion-gate
    /// decision log (`#steergatelog`). Absent, 45000 applies.
    #[serde(default, alias = "steering_label_window_ms")]
    pub agent_doc_steering_label_window_ms: Option<u64>,
    /// The online-learned typing-completion gate (`#steergateperceptron`).
    /// Absent, it is ON: its seeded weights are proven to decide exactly like
    /// the deterministic gate, and it learns from the decision log's labels.
    /// `false` keeps the deterministic gate only (the weights still learn).
    #[serde(default, alias = "steering_learned_gate")]
    pub agent_doc_steering_learned_gate: Option<bool>,
    /// Project-default age in seconds past which an active agent turn is
    /// reported as a runaway (`#runawayturnsurfaced`). Absent, the built-in
    /// `agent_doc_harness::DEFAULT_RUNAWAY_TURN_SECS` applies; `0` disables the
    /// report entirely.
    ///
    /// Surfacing only. agent-doc already refuses to dispatch over a live turn
    /// and defers indefinitely, so a turn that never finishes silently holds the
    /// queue — observed at **1h51m** on `tasks/fpe.md`, ended only because the
    /// operator noticed. This makes that visible; it never interrupts the turn,
    /// because a long turn can be perfectly legitimate.
    #[serde(default, alias = "runaway_turn_secs")]
    pub agent_doc_runaway_turn_secs: Option<u64>,
    /// Explicit opt-in for the in-process supervisor (`agent-doc start
    /// --route-owned`) to self-recycle onto a freshly-installed binary at a turn
    /// or inter-queue-item boundary (`#ctlrecycle` R3 / `#suprecyclequeue`). When
    /// true, a stale supervisor hot-reloads via `execve` (preserving the live agent
    /// child + pane) without a manual `agent-doc session restart-supervisor`.
    /// Resolution precedence: the env var `AGENT_DOC_SUPERVISOR_AUTO_RECYCLE`
    /// (truthy enables, `0`/`false`/`off` force-disables), then a per-document
    /// frontmatter `agent_doc_supervisor_auto_recycle` opt-in/opt-out, then this
    /// project value. Off by default — the image swap is high blast-radius, so
    /// projects opt in (dog-fooding repos that rebuild constantly set this so the
    /// supervisor always promotes the latest build automatically).
    #[serde(default, alias = "supervisor_auto_recycle")]
    pub agent_doc_supervisor_auto_recycle: Option<bool>,
    /// Per-project opt-in/opt-out for restart-agent on a harness change
    /// (`#agentreloadrestart`). When the resolved harness from current frontmatter
    /// (`agent:`) differs from the one the running supervisor launched with, true
    /// lets the supervisor auto-restart the agent at the next idle/turn boundary so
    /// changing `agent` (e.g. claude→opencode) takes effect without a manual
    /// restart. Resolution precedence: env `AGENT_DOC_AGENT_CHANGE_RESTART`, then
    /// per-document frontmatter `agent_doc_agent_change_restart`, then this project
    /// value, then the built-in default of ON.
    #[serde(default, alias = "agent_change_restart")]
    pub agent_doc_agent_change_restart: Option<bool>,
    /// Per-project opt-in/opt-out for supervisor auto-install (`#supautoinstall`).
    /// When a DOGFOODING supervisor finds agent-doc's own source newer than the
    /// installed binary at an idle boundary, this controls whether it rebuilds +
    /// installs (then the `#ctlrecycle` recycle promotes the new build) or only logs
    /// `supervisor_source_newer_detected`. Resolution precedence: env
    /// `AGENT_DOC_SUPERVISOR_AUTO_INSTALL` (truthy enables, `0`/`false`/`off`
    /// force-disables), then the per-document frontmatter
    /// `agent_doc_supervisor_auto_install`, then this project value, then the
    /// built-in default of ON. Never fires for a non-agent-doc dogfood session
    /// document, so the default is safe for ordinary users and ordinary project
    /// docs cannot force it on.
    #[serde(default, alias = "supervisor_auto_install")]
    pub agent_doc_supervisor_auto_install: Option<bool>,
    /// Optional supervisor stderr log path. Relative paths resolve from the
    /// project root; absolute paths are used as written. Empty values fall back
    /// to `.agent-doc/logs/supervisor-stderr.log`.
    #[serde(default, alias = "supervisor_stderr_log")]
    pub agent_doc_supervisor_stderr_log: Option<String>,
    /// Optional project-default document for `#agent-doc-bug` / dogfooding bug
    /// backlog capture. When absent or empty, bug backlog items stay in the
    /// current session document.
    #[serde(
        default,
        alias = "bug_target_document",
        alias = "agent_doc_bug_backlog_document"
    )]
    pub agent_doc_bug_target_document: Option<String>,
    /// `#skillinstallstalemirror`: project-owned directories that also carry
    /// copies of the bundled agent-doc runbooks (for example a superproject
    /// `runbooks/` that a project `CLAUDE.md` links to directly). `skill install`
    /// refreshes every bundled runbook into each listed directory and
    /// `audit-docs` blocks when one drifts from the running binary. Neither ever
    /// creates the directory and neither ever reaps a file agent-doc does not
    /// bundle, because these directories also hold project-owned runbooks.
    /// Paths are relative to the project root. Default empty — an unlisted
    /// directory is never written, so an unrelated `runbooks/commit.md` cannot
    /// be clobbered by opting in accidentally.
    #[serde(default, alias = "skill_runbook_mirrors")]
    pub agent_doc_skill_runbook_mirrors: Option<Vec<String>>,
    /// Guard behavior overrides (for example pending-capture enforcement).
    #[serde(default)]
    pub guards: GuardConfig,
    /// Lint behavior overrides for the agent-doc finalize lint gate.
    #[serde(default)]
    pub lint: LintConfig,
    /// Project-local SSH requirement mappings for known ops documents.
    #[serde(default)]
    pub ssh: SshConfig,
    /// Component-specific configuration (patch modes, timestamps, max_entries, hooks).
    #[serde(default)]
    pub components: BTreeMap<String, ComponentConfig>,
    /// Opt-in gating for which `.md` files become agent-doc session documents.
    #[serde(default)]
    pub documents: DocumentsConfig,
    /// `[workspace]` membership and mode (`#ghrecvpolicy`). Absent is
    /// single-user: only the workspace owner has a role.
    #[serde(
        default,
        skip_serializing_if = "crate::workspace_access::WorkspaceConfig::is_default"
    )]
    pub workspace: crate::workspace_access::WorkspaceConfig,
    /// `[receive]` recipient-side policy for what other principals may create
    /// on this workspace's documents (GH #40). Absent is permissive.
    #[serde(
        default,
        skip_serializing_if = "crate::workspace_access::ReceiveConfig::is_default"
    )]
    pub receive: crate::workspace_access::ReceiveConfig,
    /// Vision (describe-image) provider configuration.
    #[serde(default)]
    pub vision: VisionConfig,
    /// `#stash-session-ttl-prune`: idle TTL in seconds for stash-window agent-doc
    /// panes. When set (> 0), resync logs which panes *would* be reaped. Set
    /// `stash_session_ttl_prune_enabled = true` to enable destructive kill.
    /// Default 0 (disabled).
    #[serde(default)]
    pub stash_session_ttl_secs: u64,
    /// `#stash-session-ttl-prune`: enable destructive kill of idle stash panes
    /// that exceed `stash_session_ttl_secs`. Report-only when false.
    /// Default false.
    #[serde(default)]
    pub stash_session_ttl_prune_enabled: bool,
    /// `#thirdpartypoll`: the operator's account on each forge host, as
    /// `[operator_accounts]` `"<host>" = "<login>"` (`"github.com" =
    /// "octocat"`, `"gitlab.example.com" = "octo"`). Third-party discussion
    /// polling reads a newer note by this account as the operator's answer.
    /// A host with no entry falls back to the account the forge CLI is
    /// authenticated as (`gh`'s GraphQL `viewer`, the same login `gh api user`
    /// reports; `glab api user`'s `username`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub operator_accounts: BTreeMap<String, String>,
}

/// Parse a TOML string into a [`ProjectConfig`]. Pure — no fs I/O.
///
/// File-based loading (with legacy `components.toml` migration) lives in
/// `agent-doc-project-config-io`.
pub fn parse_project_toml(content: &str) -> Result<ProjectConfig> {
    toml::from_str(content).map_err(anyhow::Error::from)
}

/// Parse a legacy `components.toml` body (flat `[name]` tables of
/// [`ComponentConfig`] fields) into a map. Used by the file-based migrator in
/// `agent-doc-project-config-io`.
pub fn parse_legacy_components_toml(content: &str) -> Result<BTreeMap<String, ComponentConfig>> {
    toml::from_str(content).map_err(anyhow::Error::from)
}

/// Opt-in predicate: is this `.md` an agent-doc session document?
///
/// Pure — takes the project-relative path, the document content (for
/// frontmatter inspection), and the resolved project config. Returns `true`
/// when ANY of the following hold (in cheapest-first order):
///
/// 1. `documents.auto_session_for_all_md = true` (legacy escape hatch).
/// 2. Frontmatter already carries any agent-doc-managed field (see
///    [`crate::frontmatter::Frontmatter::has_agent_doc_marker`]) — existing
///    sessions and harness/model/preset config stay sessions.
/// 3. The project-relative path matches a `documents.include` glob.
///
/// A plain `.md` with no agent-doc frontmatter, not matching any configured
/// glob, with the escape hatch off, returns `false` — callers must fail closed
/// instead of silently converting it.
pub fn is_agent_doc_document(rel_path: &str, content: &str, config: &ProjectConfig) -> bool {
    // `gvqv`: the generated dashboard projection is never a session, even under
    // the escape hatch or a `**/*.md` include glob.
    if crate::dashboard_projection::is_dashboard_projection(content) {
        return false;
    }
    if config.documents.auto_session_for_all_md {
        return true;
    }
    if let Ok((fm, _)) = crate::frontmatter::parse(content)
        && fm.has_agent_doc_marker()
    {
        return true;
    }
    let norm = rel_path.trim_start_matches("./");
    config
        .documents
        .include
        .iter()
        .any(|pattern| glob_match(pattern.trim_start_matches("./"), norm))
}

/// Fail closed unless the document is opted in as an agent-doc session.
///
/// This is the pure policy/error-message layer for the document gate. Callers
/// provide already-resolved project config, project-relative document path, and
/// display string; no filesystem access happens here.
pub fn require_agent_doc_document(
    rel_path: &str,
    content: &str,
    config: &ProjectConfig,
    file_display: &str,
) -> Result<()> {
    // A malformed frontmatter block must surface its own contextual parse
    // error downstream (via session/frontmatter parsing) rather than be masked
    // by the opt-in message; only gate documents that parse cleanly.
    if crate::frontmatter::parse(content).is_err() {
        return Ok(());
    }
    if is_agent_doc_document(rel_path, content, config) {
        return Ok(());
    }
    anyhow::bail!(
        "{file_display} is not an agent-doc document. Run `agent-doc init {file_display}` to scaffold a session, \
add an `agent_doc_format: template` frontmatter field, or list it under `[documents] include` \
(or set `auto_session_for_all_md = true`) in `.agent-doc/config.toml` to opt in."
    );
}

/// Minimal path-glob matcher supporting `*` (any run of non-`/` chars), `?`
/// (one non-`/` char), and `**` (spans `/` boundaries, including zero
/// segments). Both inputs are `/`-separated, project-relative paths. Pure, no
/// I/O — avoids pulling in a glob crate for the small set of patterns
/// `[documents] include` needs.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let seg: Vec<&str> = path.split('/').collect();
    glob_match_segments(&pat, &seg)
}

fn glob_match_segments(pat: &[&str], seg: &[&str]) -> bool {
    match pat.first() {
        None => seg.is_empty(),
        Some(&"**") => {
            // `**` matches zero or more whole path segments.
            if pat.len() == 1 {
                return true;
            }
            // Try consuming 0..=seg.len() leading segments.
            (0..=seg.len()).any(|skip| glob_match_segments(&pat[1..], &seg[skip..]))
        }
        Some(first) => match seg.first() {
            Some(s) if glob_match_segment(first, s) => glob_match_segments(&pat[1..], &seg[1..]),
            _ => false,
        },
    }
}

/// Match a single path segment against a pattern segment containing `*`/`?`
/// (neither of which may match a `/`, which never appears inside a segment).
fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti): (Option<usize>, usize) = (None, 0);
    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod guard_resolution_tests {
    use super::*;

    #[test]
    fn project_terminal_policy_deserializes_without_a_second_session_name() {
        let cfg = parse_project_toml(
            r#"
tmux_session = "project-session"

[terminal]
host = "external"
command = "kitty -- {tmux_command}"
auto_start_tmux = true
attach_command = "tmux attach-session -t {session}"
"#,
        )
        .expect("project terminal policy must parse");

        assert_eq!(cfg.tmux_session.as_deref(), Some("project-session"));
        let terminal = cfg.terminal.expect("terminal config");
        assert_eq!(terminal.host, Some(TerminalHostPreference::External));
        assert_eq!(terminal.command.as_deref(), Some("kitty -- {tmux_command}"));
        assert_eq!(terminal.auto_start_tmux, Some(true));
        assert_eq!(
            terminal.attach_command.as_deref(),
            Some("tmux attach-session -t {session}")
        );
    }

    #[test]
    fn allowed_tmux_sessions_list_parses_and_defaults_empty() {
        let cfg = parse_project_toml(
            r#"
tmux_session = "main"
tmux_sessions = ["main", "research"]
"#,
        )
        .expect("allowed tmux sessions must parse");
        assert_eq!(cfg.tmux_session.as_deref(), Some("main"));
        assert_eq!(cfg.tmux_sessions, vec!["main", "research"]);

        let single = parse_project_toml("tmux_session = \"main\"\n").unwrap();
        assert!(
            single.tmux_sessions.is_empty(),
            "omitting tmux_sessions keeps the single-session default"
        );
        let serialized = toml::to_string_pretty(&single).unwrap();
        assert!(
            !serialized.contains("tmux_sessions"),
            "an empty allowed list must not be written back: {serialized}"
        );
    }

    /// `#guardkeyalias`: the frontmatter spelling of each guard must parse in
    /// `[guards]` and round-trip back out as the canonical short key, so the
    /// binary reconciles the two names instead of an agent hand-editing the file.
    #[test]
    fn guard_config_accepts_frontmatter_key_spellings_and_normalizes_them() {
        let cfg: GuardConfig = toml::from_str(
            "pending_done_guard = \"warn\"\n\
             pending_capture_guard = \"strict\"\n",
        )
        .expect("frontmatter-spelled guard keys must parse");
        assert_eq!(cfg.pending_done, Some(PendingCaptureGuardMode::Warn));
        assert_eq!(cfg.pending_capture, Some(PendingCaptureGuardMode::Strict));

        // Serialization re-emits the canonical names, so the next config write
        // self-heals the file.
        let rendered = toml::to_string(&cfg).expect("guards must serialize");
        assert!(
            rendered.contains("pending_done = "),
            "canonical key expected, got: {rendered}"
        );
        assert!(
            !rendered.contains("pending_done_guard"),
            "alias must not be re-emitted, got: {rendered}"
        );

        // The canonical spelling keeps working unchanged.
        let canonical: GuardConfig =
            toml::from_str("pending_done = \"warn\"\n").expect("canonical key must parse");
        assert_eq!(canonical.pending_done, Some(PendingCaptureGuardMode::Warn));
    }

    fn project_guards(guards: GuardConfig) -> ProjectConfig {
        ProjectConfig {
            guards,
            ..Default::default()
        }
    }

    #[test]
    fn pending_capture_frontmatter_overrides_project_then_defaults_warn() {
        let fm = Frontmatter {
            pending_capture_guard: Some(PendingCaptureGuardMode::Strict),
            ..Default::default()
        };
        let cfg = project_guards(GuardConfig {
            pending_capture: Some(PendingCaptureGuardMode::Off),
            ..Default::default()
        });

        assert_eq!(
            resolve_pending_capture_guard_mode(&fm, &cfg),
            PendingCaptureGuardMode::Strict
        );
        assert_eq!(
            resolve_pending_capture_guard_mode(&Frontmatter::default(), &ProjectConfig::default()),
            PendingCaptureGuardMode::Warn
        );
    }

    #[test]
    fn pending_done_uses_project_before_session_strict_default() {
        let cfg = project_guards(GuardConfig {
            pending_done: Some(PendingCaptureGuardMode::Off),
            ..Default::default()
        });
        let fm = Frontmatter {
            session: Some("session-id".to_string()),
            ..Default::default()
        };

        assert_eq!(
            resolve_pending_done_guard_mode(&fm, &cfg),
            PendingCaptureGuardMode::Off
        );
        assert_eq!(
            resolve_pending_done_guard_mode(&fm, &ProjectConfig::default()),
            PendingCaptureGuardMode::Strict
        );
        assert_eq!(
            resolve_pending_done_guard_mode(&Frontmatter::default(), &ProjectConfig::default()),
            PendingCaptureGuardMode::Warn
        );
    }

    #[test]
    fn review_done_defaults_off_after_frontmatter_and_project() {
        let fm = Frontmatter {
            review_done_guard: Some(PendingCaptureGuardMode::Warn),
            ..Default::default()
        };
        let cfg = project_guards(GuardConfig {
            review_done: Some(PendingCaptureGuardMode::Strict),
            ..Default::default()
        });

        assert_eq!(
            resolve_review_done_guard_mode(&fm, &cfg),
            PendingCaptureGuardMode::Warn
        );
        assert_eq!(
            resolve_review_done_guard_mode(&Frontmatter::default(), &ProjectConfig::default()),
            PendingCaptureGuardMode::Off
        );
    }

    #[test]
    fn auto_done_frontmatter_overrides_project_then_defaults_false() {
        let fm = Frontmatter {
            auto_done: Some(false),
            ..Default::default()
        };
        let cfg = project_guards(GuardConfig {
            auto_done: Some(true),
            ..Default::default()
        });

        assert!(!resolve_auto_done(&fm, &cfg));
        assert!(resolve_auto_done(&Frontmatter::default(), &cfg));
        assert!(!resolve_auto_done(
            &Frontmatter::default(),
            &ProjectConfig::default()
        ));
    }

    #[test]
    fn per_component_convergence_is_default_off_and_frontmatter_overrides_project() {
        let fm = Frontmatter {
            per_component_convergence: Some(false),
            ..Default::default()
        };
        let cfg = ProjectConfig {
            agent_doc_per_component_convergence: Some(true),
            ..Default::default()
        };

        assert!(!resolve_per_component_convergence(&fm, &cfg));
        assert!(resolve_per_component_convergence(
            &Frontmatter::default(),
            &cfg
        ));
        assert!(!resolve_per_component_convergence(
            &Frontmatter::default(),
            &ProjectConfig::default()
        ));

        let parsed =
            parse_project_toml("per_component_convergence = true\n").expect("alias must parse");
        assert_eq!(parsed.agent_doc_per_component_convergence, Some(true));
    }
}

#[cfg(test)]
mod documents_gate_tests {
    use super::*;

    fn cfg(include: &[&str], all_md: bool) -> ProjectConfig {
        ProjectConfig {
            documents: DocumentsConfig {
                include: include.iter().map(|s| s.to_string()).collect(),
                auto_session_for_all_md: all_md,
            },
            ..Default::default()
        }
    }

    #[test]
    fn parses_agent_doc_bug_target_document() {
        let cfg = parse_project_toml(
            r#"
agent_doc_bug_target_document = "tasks/agent-doc/agent-doc-bugs2.md"
"#,
        )
        .unwrap();

        assert_eq!(
            cfg.agent_doc_bug_target_document.as_deref(),
            Some("tasks/agent-doc/agent-doc-bugs2.md")
        );
    }

    #[test]
    fn parses_supervisor_stderr_log_path_and_alias() {
        let cfg = parse_project_toml(
            r#"
agent_doc_supervisor_stderr_log = "var/log/agent-doc-supervisor.log"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.agent_doc_supervisor_stderr_log.as_deref(),
            Some("var/log/agent-doc-supervisor.log")
        );

        let alias = parse_project_toml(
            r#"
supervisor_stderr_log = "/tmp/agent-doc-supervisor.log"
"#,
        )
        .unwrap();
        assert_eq!(
            alias.agent_doc_supervisor_stderr_log.as_deref(),
            Some("/tmp/agent-doc-supervisor.log")
        );
    }

    #[test]
    fn parses_free_text_execution_mode() {
        let cfg = parse_project_toml(
            r#"
agent_doc_free_text_execution = "queue"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.agent_doc_free_text_execution,
            Some(FreeTextExecutionMode::Queue)
        );

        let alias = parse_project_toml(
            r#"
free_text_execution = "goal"
"#,
        )
        .unwrap();
        assert_eq!(
            alias.agent_doc_free_text_execution,
            Some(FreeTextExecutionMode::Goal)
        );
    }

    #[test]
    fn glob_match_literal_and_star() {
        assert!(glob_match("plan.md", "plan.md"));
        assert!(!glob_match("plan.md", "other.md"));
        assert!(glob_match("*.md", "notes.md"));
        assert!(!glob_match("*.md", "notes.txt"));
        // `*` does not cross a path separator.
        assert!(!glob_match("*.md", "tasks/notes.md"));
    }

    #[test]
    fn glob_match_doublestar_spans_dirs() {
        assert!(glob_match("tasks/**/*.md", "tasks/agent-doc/bugs.md"));
        assert!(glob_match("tasks/**/*.md", "tasks/a/b/c/deep.md"));
        // `**` matches zero segments too.
        assert!(glob_match("tasks/**/*.md", "tasks/flat.md"));
        assert!(!glob_match("tasks/**/*.md", "other/flat.md"));
        assert!(glob_match("**/*.md", "anything/here.md"));
        assert!(glob_match("**", "anything/at/all.md"));
    }

    #[test]
    fn glob_match_question_mark() {
        assert!(glob_match("plan?.md", "plan1.md"));
        assert!(!glob_match("plan?.md", "plan.md"));
        assert!(!glob_match("plan?.md", "plan12.md"));
    }

    #[test]
    fn plain_md_is_not_a_session_by_default() {
        let c = cfg(&[], false);
        assert!(!is_agent_doc_document("notes.md", "# Just notes\n", &c));
        assert!(!is_agent_doc_document(
            "tasks/foo.md",
            "---\ntitle: foo\n---\nbody\n",
            &c
        ));
    }

    #[test]
    fn require_agent_doc_document_rejects_plain_md_with_opt_in_hint() {
        let c = cfg(&[], false);
        let err =
            require_agent_doc_document("notes.md", "# Just notes\n", &c, "notes.md").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("notes.md is not an agent-doc document"));
        assert!(message.contains("agent_doc_format: template"));
        assert!(message.contains("[documents] include"));
    }

    #[test]
    fn require_agent_doc_document_defers_malformed_frontmatter() {
        let c = cfg(&[], false);
        assert!(
            require_agent_doc_document(
                "notes.md",
                "---\nagent_doc_session: [unterminated\n---\nBody\n",
                &c,
                "notes.md",
            )
            .is_ok()
        );
    }

    #[test]
    fn frontmatter_agent_doc_field_opts_in() {
        let c = cfg(&[], false);
        assert!(is_agent_doc_document(
            "notes.md",
            "---\nagent_doc_format: template\n---\nbody\n",
            &c
        ));
        assert!(is_agent_doc_document(
            "notes.md",
            "---\nagent_doc_session: 123\n---\nbody\n",
            &c
        ));
        assert!(is_agent_doc_document(
            "notes.md",
            "---\nsession: legacy-id\n---\nbody\n",
            &c
        ));
        assert!(is_agent_doc_document(
            "notes.md",
            "---\nagent_doc_write: crdt\n---\nbody\n",
            &c
        ));
    }

    #[test]
    fn include_glob_opts_in() {
        let c = cfg(&["tasks/**/*.md", "plan.md"], false);
        assert!(is_agent_doc_document("tasks/agent-doc/x.md", "plain\n", &c));
        assert!(is_agent_doc_document("plan.md", "plain\n", &c));
        assert!(is_agent_doc_document("./plan.md", "plain\n", &c));
        assert!(!is_agent_doc_document("README.md", "plain\n", &c));
    }

    #[test]
    fn escape_hatch_opts_in_everything() {
        let c = cfg(&[], true);
        assert!(is_agent_doc_document("README.md", "plain notes\n", &c));
        assert!(is_agent_doc_document("anywhere/file.md", "plain\n", &c));
    }

    #[test]
    fn dashboard_projection_is_never_a_session_document() {
        let dashboard =
            "<!-- agent-doc-dashboard v1 scope=project all=false -->\n# Agent Doc dashboard\n";
        assert!(!is_agent_doc_document(
            ".agent-doc/dashboard.md",
            dashboard,
            &cfg(&[], true)
        ));
        assert!(!is_agent_doc_document(
            "docs/dashboard.md",
            dashboard,
            &cfg(&["**/*.md"], false)
        ));
    }

    #[test]
    fn post_closeout_push_is_off_by_default() {
        assert_eq!(ProjectConfig::default().commit.push, CommitPushMode::Off);
        let serialized = toml::to_string(&ProjectConfig::default()).unwrap();
        assert!(!serialized.contains("[commit]"));
    }

    #[test]
    fn parses_ff_only_post_closeout_push() {
        let parsed = parse_project_toml("[commit]\npush = \"ff-only\"\n").unwrap();
        assert_eq!(parsed.commit.push, CommitPushMode::FfOnly);

        let explicitly_off = parse_project_toml("[commit]\npush = \"off\"\n").unwrap();
        assert_eq!(explicitly_off.commit.push, CommitPushMode::Off);
    }
}
