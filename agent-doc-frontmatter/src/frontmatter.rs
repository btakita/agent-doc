//! # Module: frontmatter
//!
//! ## Spec
//! - Defines the YAML frontmatter schema (`Frontmatter`) embedded between `---\n` delimiters at
//!   the top of agent-doc documents.
//! - `parse(content)` splits a document string into `(Frontmatter, body_str)`. Documents that do
//!   not start with `---\n` return a default `Frontmatter` and the full content as body.
//!   A UTF-8 BOM or horizontal whitespace before the opening marker is tolerated so
//!   editor-created session docs do not silently become unmanaged.
//!   Unterminated frontmatter (no closing `---`) returns `Err`.
//! - `parse_for_file(content, file)` is the path-aware variant: it wraps YAML parse failures with
//!   the document path, resolves project-local required SSH defaults from `.agent-doc/config.toml`,
//!   and fails closed when a configured SSH-dependent document cannot resolve any targets.
//! - `write(fm, body)` serialises `Frontmatter` to YAML and prepends it to `body`, producing a
//!   complete document string.
//! - `write_preserving(original, fm, body)` is the managed-write path (`#presetnullblank`): it
//!   emits the ORIGINAL BYTES of every top-level key whose value did not change — preserving the
//!   operator's quoting, comments, and a key typed without a value yet — re-rendering only the
//!   keys that actually changed. It falls back to `write` whenever the original cannot be
//!   accounted for byte-for-byte. Every parse → mutate one field → write wrapper below uses it.
//! - `set_session_id` / `set_resume_id` are convenience wrappers: parse → mutate one field →
//!   write. They create frontmatter when none exists.
//! - `ensure_session` is idempotent: if `session` is already set the document is returned
//!   unchanged; otherwise a UUID v4 is generated and written.
//! - `set_format_and_write` atomically sets `agent_doc_format` + `agent_doc_write` and clears
//!   the deprecated `agent_doc_mode` field.
//! - `merge_fields(content, yaml_fields)` applies additive key/value patches to the frontmatter;
//!   unknown keys are logged to stderr and discarded; the document body is preserved unchanged.
//! - `set_tmux_session` is retained for backward compatibility; `tmux_session` in frontmatter is
//!   deprecated — runtime session is now determined by `--window` or `current_tmux_session()`.
//! - `AgentDocFormat` (append | template) controls document structure; serialised as `inline` /
//!   `template` in YAML; `inline` and `append` are accepted as aliases on deserialise.
//! - `AgentDocWrite` (merge | crdt) controls the write/merge strategy.
//! - `ResolvedMode` is the canonical (format, write) pair after deprecation migration.
//!   `Frontmatter::resolve_mode()` applies a three-level priority: explicit `agent_doc_format` /
//!   `agent_doc_write` fields > deprecated `agent_doc_mode` string > defaults
//!   (format=template, write=crdt).
//! - Deprecated `agent_doc_mode` values: `"append"` → format=Append; `"template"` or `"stream"`
//!   → format=Template; all keep write=Crdt.
//! - `StreamConfig` carries optional CRDT stream parameters: polling/final-flush interval, ANSI stripping,
//!   target component, and chain-of-thought routing.
//! - `prompt_presets` stores reusable named prompt snippets for orchestrated tasks and round-trips
//!   exact preset names/values, including symbolic keys such as `#1`.
//! - `codex_network_access` stores an explicit Codex network policy (`inherit`, `enabled`,
//!   `disabled`) so agent-doc can own the `CODEX_SANDBOX_NETWORK_DISABLED` contract instead of
//!   silently inheriting an ambient launcher override.
//! - Field renames and aliases ensure backward compatibility:
//!   `session` / `agent_doc_session` → `session`;
//!   `mode` / `response_mode` / `agent_doc_mode` → `mode`.
//!
//! ## Agentic Contracts
//! - `parse` never panics; it returns `Err` only for an unterminated frontmatter block or a YAML
//!   deserialisation failure. All missing optional fields default to `None`.
//! - `write(parse(doc).0, parse(doc).1)` round-trips the document: re-parsing the result yields
//!   semantically equivalent `Frontmatter` and an identical body string, without accumulating
//!   blank lines at the start of the body.
//! - `ensure_session` is idempotent: calling it twice on the same document returns the same
//!   session ID and does not modify the document on the second call.
//! - `merge_fields` is additive: it never removes existing fields unless an explicit `null`
//!   value is supplied for that field in `yaml_fields`.
//! - `set_format_and_write` is the only function that actively clears a field (`mode = None`);
//!   all other helpers are strictly additive.
//! - `resolve_mode` is pure and total: it always returns a valid `ResolvedMode` regardless of
//!   which combination of deprecated and current fields are populated.
//! - `prompt_presets` is deterministic: parse/write preserves preset names and bodies exactly,
//!   including multiline values and symbolic names like `#1`.
//! - `codex_network_access` round-trips as a stable enum and is preserved across
//!   parse/write/merge cycles.
//! - Serialised YAML always uses the canonical field names (`agent_doc_session`,
//!   `agent_doc_mode`, `agent_doc_format`, `agent_doc_write`); legacy aliases are read-only.
//!
//! ## Evals
//! - parse_no_frontmatter: content without `---` prefix → default Frontmatter, full content as body
//! - parse_all_fields: document with all known fields → each field correctly populated
//! - parse_null_fields: YAML `null` values → all fields `None`
//! - parse_unterminated_frontmatter: `---` open with no close → `Err` "Unterminated frontmatter"
//! - parse_closing_at_eof: closing `---` without trailing newline → body = ""
//! - write_roundtrip: write then parse → identical Frontmatter and identical body
//! - repeated_parse_write_roundtrip_preserves_body_prefix: repeated parse/write cycles preserve
//!   the exact body prefix and do not accumulate blank lines before the first heading
//! - write_default_frontmatter: default Frontmatter → output starts with `---\n`, ends with `---\n`
//! - set_session_id_creates_frontmatter: plain doc → frontmatter added with correct session
//! - set_session_id_preserves_other_fields: existing fields not clobbered by session update
//! - ensure_session_no_frontmatter: plain doc → UUID generated, written, returned
//! - ensure_session_existing_session: session already set → content unchanged, same ID returned
//! - parse_legacy_session_field: `session:` alias → populates `fm.session`
//! - parse_mode_shorthand_alias: `mode:` alias → populates `fm.mode`
//! - write_uses_agent_doc_mode_field: deprecated mode serialised as `agent_doc_mode:`, not `mode:`
//! - write_uses_new_field_name: session serialised as `agent_doc_session:`, not `session:`
//! - resolve_mode_defaults: empty Frontmatter → format=Template, write=Crdt
//! - resolve_mode_new_fields_override_deprecated: both present → new fields win
//! - set_format_and_write_clears_deprecated_mode: deprecated `mode` cleared after migration
//! - merge_fields_adds_new_field: new key added without disturbing existing fields
//! - merge_fields_ignores_unknown: unknown key logged to stderr, not stored
//! - parse_prompt_presets_roundtrip: preset map with multiline values → parse/write preserves keys
//!   and bodies exactly
//! - parse_codex_network_access_field: `codex_network_access: enabled` → enum value
//! - resolve_harness_model: harness-specific model fields override `model`
//!   for `claude-code`, `codex`, and `opencode`
//! - parse_harness_model_fields: harness model fields round-trip through parse/write
//! - merge_fields_claude_model / merge_fields_codex_model / merge_fields_opencode_model:
//!   merge patches for harness model fields

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

use agent_doc_model_tier::Tier;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollaborationMode {
    #[default]
    SingleUser,
    Shared,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexNetworkAccess {
    #[default]
    Inherit,
    Enabled,
    Disabled,
}

/// Operator preference for where the project tmux client is presented.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalHostPreference {
    #[default]
    Auto,
    External,
    Ide,
    None,
}

/// Canonical queue activation control (`#queue-state-unify`).
///
/// The `queue:` frontmatter key subsumes the deprecated `queue_active:` boolean
/// and the `auto` attribute on the `agent:queue` marker. `start` (alias `go`)
/// activates the queue; `pause` holds it. Parsed leniently (case- and
/// whitespace-insensitive); unknown values resolve to `None` and are ignored so
/// a typo never silently flips activation.
///
/// `#queuestopremove`: there is no `stop`. A queue is either running (no
/// control, `go`, or `start`) or held (`pause`). A drained or halted queue
/// clears its control, so a head added later simply runs; a legacy
/// `queue: stop` reads as no control and disappears on the next write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueControl {
    /// `start` / `go` — activate the queue.
    Start,
    /// `pause` — the one visible hold.
    Pause,
}

impl QueueControl {
    /// Parse a raw `queue:` value. `start`/`go` → [`Start`], `pause` →
    /// [`Pause`]. Returns `None` for empty/unknown values and for the retired
    /// `stop` (see [`is_retired_queue_stop`]).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "start" | "go" => Some(Self::Start),
            "pause" => Some(Self::Pause),
            _ => None,
        }
    }

    /// Whether this control activates the queue.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Start)
    }
}

/// Document format: controls document structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AgentDocFormat {
    /// Alternating ## User / ## Assistant blocks (also known as "inline")
    #[clap(alias = "inline")]
    Append,
    /// In-place component patching with <!-- agent:name --> markers
    Template,
}

impl fmt::Display for AgentDocFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Append => write!(f, "inline"),
            Self::Template => write!(f, "template"),
        }
    }
}

impl Serialize for AgentDocFormat {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Append => serializer.serialize_str("inline"),
            Self::Template => serializer.serialize_str("template"),
        }
    }
}

impl<'de> Deserialize<'de> for AgentDocFormat {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "append" | "inline" => Ok(Self::Append),
            "template" => Ok(Self::Template),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["inline", "append", "template"],
            )),
        }
    }
}

/// Write strategy: controls how responses are merged into the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AgentDocWrite {
    /// 3-way merge via git merge-file
    Merge,
    /// CRDT-based conflict-free merge (yrs)
    Crdt,
}

impl fmt::Display for AgentDocWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Merge => write!(f, "merge"),
            Self::Crdt => write!(f, "crdt"),
        }
    }
}

/// Resolved mode pair — the canonical representation after deprecation migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedMode {
    pub format: AgentDocFormat,
    pub write: AgentDocWrite,
}

impl ResolvedMode {
    pub fn is_template(&self) -> bool {
        self.format == AgentDocFormat::Template
    }

    pub fn is_append(&self) -> bool {
        self.format == AgentDocFormat::Append
    }

    pub fn is_crdt(&self) -> bool {
        self.write == AgentDocWrite::Crdt
    }
}

/// Configuration for stream mode (real-time generation, one final CRDT write-back).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StreamConfig {
    /// Stream polling/final-flush interval in milliseconds (default: 200)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    /// Strip ANSI escape codes from agent output (default: true)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strip_ansi: Option<bool>,
    /// Target component name for stream output (default: "exchange")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Include chain-of-thought (thinking) blocks in output (default: false)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// Route thinking to a separate component (e.g., "log"). If unset, thinking
    /// is interleaved with response text in the target component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_target: Option<String>,
    /// Maximum lines for console capture (default: 50). Limits the content
    /// written to the console component to prevent indefinite growth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<usize>,
}

pub use agent_doc_queue_icons::{
    ALL_LIFECYCLE_STATES, ALL_QUEUE_MARKERS, QUEUE_MARKER_ANNOTATIONS, QUEUE_MARKER_LEGEND_ANCHOR,
    QUEUE_MARKER_LEGEND_LINE_PREFIX, QUEUE_MARKER_LEGEND_URL, QueueIconConfig, QueueIconSet,
    QueueLifecycleMarker, QueueMarker, QueueMarkerAnnotation, fused_lifecycle_word_token,
    install_queue_icon_config, is_queue_marker_legend_line, lifecycle_word_before_owner_annotation,
    queue_icons, queue_marker_legend_help, queue_marker_legend_help_for, queue_marker_legend_line,
    queue_marker_legend_line_for, queue_marker_legend_markdown_table,
};

/// Live finalize-pipeline state tracker (`#fm-run-id-step`, Phase 5 of
/// `tasks/agent-doc/plans/reentrant-finalize-pipeline.md`).
///
/// Surfaces the current cycle's identity and step directly in frontmatter so any
/// `agent-doc` invocation — or an editor plugin / JB `Run Agent Doc` action — can
/// read where a crashed or resumed cycle left off without replaying the git log or
/// parsing `.agent-doc/cycle_state`.
///
/// This is ephemeral runtime state, not user configuration: the orchestration layer
/// writes it at each phase transition and clears it once the cycle reaches a terminal
/// phase. `step` is a free-form string (the orchestration `CyclePhase` rendered
/// lowercase, e.g. `preflight_started` / `response_captured` / `write_applied` /
/// `committed`) so frontmatter parsing round-trips newer phase names without data
/// loss, and so this focused crate need not depend on the orchestration
/// `CyclePhase` enum.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDocPipeline {
    /// Logical turn identifier — the backlog/queue task ID driving this cycle
    /// (e.g. `#fm-run-id-step`), or an auto-generated id when the queue prompt has
    /// no backlog match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Cycle-state run identifier (the `cycle-<millis>` capture/cycle id) for
    /// correlating frontmatter state with the state-backbone cycle projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Current pipeline step — the orchestration `CyclePhase` rendered as a
    /// lowercase string. Free-form so a newer phase round-trips through an older
    /// core build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Backlog ID for the queued task, when the driving queue prompt resolved to
    /// (or created) a tracked backlog item. Distinct from `turn_id` only when the
    /// turn id is auto-generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_task_id: Option<String>,
}

impl AgentDocPipeline {
    /// True when no field is populated. Used by `skip_serializing_if` so a drained
    /// or terminal cycle leaves no `agent_doc_pipeline:` block behind in the document.
    pub fn is_empty(&self) -> bool {
        self.turn_id.is_none()
            && self.run_id.is_none()
            && self.step.is_none()
            && self.queue_task_id.is_none()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingCaptureGuardMode {
    #[default]
    Warn,
    #[serde(alias = "error")]
    Strict,
    Off,
}

/// Lint dialect mode for the `tagpath lint --dialect agent-doc` finalize gate.
///
/// Resolution precedence: CLI `--lint=...` > frontmatter
/// `agent_doc_lint_dialect` > workspace `.agent-doc/config.toml` `[lint]
/// dialect` > default (`warn`).
///
/// - `Warn` (default): lint runs; errors block the cycle, warnings surface on
///   stderr but do not block.
/// - `Strict`: warnings are promoted to errors.
/// - `Off`: lint gate is skipped entirely. Used to migrate documents with
///   historical malformed directives while staging fixes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LintDialectMode {
    #[default]
    Warn,
    #[serde(alias = "error")]
    Strict,
    Off,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FreeTextExecutionMode {
    /// Prefer `/goal` when the active harness supports it; otherwise use queue work.
    #[default]
    Auto,
    /// Use a native `/goal` command when available, falling back to queue work.
    Goal,
    /// Always execute admitted free-text work through `agent:queue`.
    Queue,
}

/// Per-harness conversation pointers stored under the `resume:` frontmatter key.
///
/// Keeping supported harnesses as explicit fields makes the persisted
/// contract closed and deterministic: a Claude id can never be selected by a
/// Codex or OpenCode launch merely because it is the only id in the document.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessResumeMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok: Option<String>,
}

impl HarnessResumeMap {
    fn is_empty(&self) -> bool {
        self.claude.is_none()
            && self.codex.is_none()
            && self.opencode.is_none()
            && self.grok.is_none()
    }

    fn get(&self, harness: &str) -> Option<&str> {
        match canonical_resume_harness(harness) {
            "codex" => self.codex.as_deref(),
            "opencode" => self.opencode.as_deref(),
            "grok" => self.grok.as_deref(),
            _ => self.claude.as_deref(),
        }
    }

    fn set(&mut self, harness: &str, id: Option<String>) {
        match canonical_resume_harness(harness) {
            "codex" => self.codex = id,
            "opencode" => self.opencode = id,
            "grok" => self.grok = id,
            _ => self.claude = id,
        }
    }

    fn ids(&self) -> impl Iterator<Item = &str> {
        [
            self.claude.as_deref(),
            self.codex.as_deref(),
            self.opencode.as_deref(),
            self.grok.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

/// Backward-compatible representation of `resume:`.
///
/// Old documents used a scalar. It remains readable, but any managed resume-id
/// write migrates it into [`HarnessResumeMap`] under the document's active
/// harness only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResumeState {
    Legacy(String),
    ByHarness(HarnessResumeMap),
}

fn canonical_resume_harness(raw: &str) -> &'static str {
    match raw.trim() {
        "codex" => "codex",
        "opencode" | "open-code" | "open_code" => "opencode",
        "grok" | "grok-build" => "grok",
        _ => "claude",
    }
}

/// A harness a multi-harness review roster may name (`#multiharnessreview`).
///
/// The same aliases as a stage `agent=` value. An unknown name is `None`,
/// never Claude: [`canonical_resume_harness`] maps unknowns to Claude and must
/// not be used for a review roster.
pub fn canonical_review_harness(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "grok" | "grok-build" => Some("grok"),
        "opencode" | "open-code" | "open_code" => Some("opencode"),
        _ => None,
    }
}

/// Canonical review harnesses in declaration order, plus the names that did
/// not match. Duplicates collapse. Empty names are skipped.
pub fn canonical_review_roster<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> (Vec<String>, Vec<String>) {
    let mut roster = Vec::new();
    let mut unknown = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        match canonical_review_harness(name) {
            Some(harness) if !roster.iter().any(|seen| seen == harness) => {
                roster.push(harness.to_string());
            }
            Some(_) => {}
            None => {
                if !unknown.iter().any(|seen| seen == name) {
                    unknown.push(name.to_string());
                }
            }
        }
    }
    (roster, unknown)
}

/// Per-session dogfood routing policy. A boolean is retained for compatibility;
/// a path opts in and names the markdown document that receives deduplicated
/// findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DogfoodConfig {
    Enabled(bool),
    Target(String),
    Options(DogfoodOptions),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DogfoodOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

impl DogfoodConfig {
    pub fn enabled(&self) -> bool {
        match self {
            Self::Enabled(enabled) => *enabled,
            Self::Target(target) => !target.trim().is_empty(),
            Self::Options(_) => true,
        }
    }

    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Target(target) if !target.trim().is_empty() => Some(target.trim()),
            Self::Options(options) => options
                .path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty()),
            _ => None,
        }
    }

    pub fn auto(&self) -> bool {
        matches!(self, Self::Options(DogfoodOptions { auto: true, .. }))
    }

    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Options(options) => options
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|prompt| !prompt.is_empty()),
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Frontmatter {
    /// Document/routing UUID — permanent identifier for tmux pane routing.
    /// Serialized as `agent_doc_session` in YAML; reads legacy `session` via alias.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_session",
        alias = "session"
    )]
    pub session: Option<String>,
    /// Harness-keyed agent conversation IDs used for exact resume.
    /// Separate from `session` so the routing key never changes. Legacy scalar
    /// values remain readable and migrate on the next managed id write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-harness model override for Claude Code sessions.
    /// When running under Claude Code, this takes precedence over `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_model: Option<String>,
    /// Per-harness model override for Codex sessions.
    /// When running under Codex, this takes precedence over `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_model: Option<String>,
    /// Per-harness model override for OpenCode sessions.
    /// When running under OpenCode, this takes precedence over `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_model: Option<String>,
    /// Default model for queue-dispatched subagents. A queue-local `model=`
    /// attribute or structured prompt-preset `model:` overrides this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<String>,
    /// Default reasoning effort for queue-dispatched subagents. A queue-local
    /// `effort=` attribute or structured prompt-preset `effort:` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_effort: Option<String>,
    /// Default harness for queue-dispatched subagents (`#stageagentharness`):
    /// `claude` or `codex`. A ` |>` stage's `agent=`, the selected queue's
    /// `agent=` attribute, or a structured prompt-preset `agent:` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// **Deprecated.** Tmux session name for pane affinity (e.g., "claude").
    /// Session is now determined at runtime by `--window` argument (sync) or
    /// `current_tmux_session()` (route/start). Still read for backward compatibility
    /// and auto-repaired by sync when it differs from the context session.
    /// Will be removed in a future version for single-session projects. In
    /// multi-session projects (`tmux_sessions` in `.agent-doc/config.toml`,
    /// GH #17) it is the document's topic-session binding and participates in
    /// route/start/sync session resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_session: Option<String>,
    /// Per-document terminal-host override. Project and global terminal config are
    /// consulted when this is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_host: Option<TerminalHostPreference>,
    /// **Deprecated.** Use `agent_doc_format` + `agent_doc_write` instead.
    /// Kept for backward compatibility. Values: "append", "template", "stream".
    /// Serialized as `agent_doc_mode` in YAML; reads legacy `response_mode` and shorthand `mode` via aliases.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_mode",
        alias = "mode",
        alias = "response_mode"
    )]
    pub mode: Option<String>,
    /// Document format: controls document structure (append | template).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_format"
    )]
    pub format: Option<AgentDocFormat>,
    /// Write strategy: controls merge behavior (merge | crdt).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_write"
    )]
    pub write_mode: Option<AgentDocWrite>,
    /// Stream mode configuration (used when write strategy is CRDT).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_stream"
    )]
    pub stream_config: Option<StreamConfig>,
    /// Additional CLI arguments to pass to the agent process (harness-neutral).
    /// Takes precedence over harness-specific aliases. Space-separated string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_args: Option<String>,
    /// Additional CLI arguments to pass to the `claude` process.
    /// Backward-compatible alias for `agent_args`. `agent_args` takes precedence when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_args: Option<String>,
    /// Additional CLI arguments to pass to the `codex` process.
    /// Codex-only alias for `agent_args`. `agent_args` takes precedence when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_args: Option<String>,
    /// Additional CLI arguments to pass to the `opencode` process.
    /// OpenCode-only alias for `agent_args`. `agent_args` takes precedence when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_args: Option<String>,
    /// Explicit Codex network policy. `inherit` keeps the launcher's ambient
    /// `CODEX_SANDBOX_NETWORK_DISABLED` setting, `enabled` removes it, and
    /// `disabled` forces it on for the child session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_network_access: Option<CodexNetworkAccess>,
    /// Required SSH targets that must be reachable for Codex-backed work to
    /// proceed. When present, agent-doc probes these targets before trusting a
    /// resumed Codex session and fails closed when the capability cannot be
    /// proven.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_ssh_targets: Vec<String>,
    /// Optional profile name resolved via project-local `.agent-doc/config.toml`
    /// SSH mappings when the document omits direct `required_ssh_targets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_ssh_profile: Option<String>,
    /// Explicit opt-in for the managed Codex capability proof. Omitted or
    /// false keeps the proof gate off even when the launch has network, SSH,
    /// or additional writable-root requirements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_proof: Option<bool>,
    /// Maximum number of managed-capability-proof attempts before the dispatch
    /// gate is set to `Failed`. A transient network blip is retried (with
    /// backoff) up to this many times so it no longer permanently wedges the
    /// session. `1` disables retry (legacy behavior). Default `3`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_proof_max_attempts: Option<u32>,
    /// Base back-off (seconds) between managed-capability-proof retries. The
    /// delay grows exponentially from this value, capped internally. Default `2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_proof_retry_backoff_secs: Option<u64>,
    /// Override for the managed-capability child network/writable-root probe
    /// timeout (seconds). Slow-network environments can raise it above the
    /// default `45`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_proof_probe_timeout_secs: Option<u64>,
    /// When true, passes `--no-mcp` to the `claude` process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_mcp: Option<bool>,
    /// When true, passes `--enable-tool-search` to the `claude` process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_tool_search: Option<bool>,
    /// Debounce duration in milliseconds for preflight mtime settling.
    /// Default: 2000ms. Set to 0 to disable debounce (run immediately).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_debounce"
    )]
    pub debounce_ms: Option<u64>,
    /// Linked resources: local file paths or URLs (relative to this document's directory).
    /// Changes in linked docs are surfaced during preflight.
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "related_docs")]
    pub links: Vec<String>,
    /// Explicit opt-in for automatic compaction/reload policies.
    /// Session-accretion heuristics never compact by themselves; omit to disable.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_auto_compact"
    )]
    pub auto_compact: Option<usize>,
    /// Explicit opt-in for the supervisor idle-queue watch to pre-emptively
    /// interleave a context-clear (`/clear`) before an active queue head when
    /// session accretion is unhealthy (`#nm1x-no-preempt-clear`). Off by default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_queue_context_reset"
    )]
    pub queue_context_reset: Option<bool>,
    /// `#splicectlcommit`: declares this document a deliberate scratch/proof
    /// document whose path is expected to be git-ignored. When — and only
    /// when — the commit candidate is an untracked path `.gitignore` matches,
    /// commit closes the cycle as a clean skip (`commit_skipped_ignored_scratch`)
    /// instead of logging `commit_error`. It never stages the ignored file, never
    /// changes the commit target, and has no effect on a tracked or non-ignored
    /// path: those commit normally.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_scratch"
    )]
    pub scratch: Option<bool>,
    /// Explicit opt-in for terminal convergence scoped to the components owned
    /// by retained agent write transitions. Off by default while the
    /// adversarial live-edit survival suite accumulates production evidence.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_per_component_convergence"
    )]
    pub per_component_convergence: Option<bool>,
    /// Explicit opt-in for opportunistic gated-review auto-verification
    /// (`#optverify`). When true, preflight may flip a gated `[/]` review item
    /// carrying a verify predicate to `[x]` once its proof marker is provable
    /// from `ops.log` (and no disproof marker fired). Off by default — without
    /// the opt-in, preflight only *surfaces* the provable/failed status and
    /// never silently flips a human gate.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_gate_autoverify"
    )]
    pub gate_autoverify: Option<bool>,
    /// Context-usage percentage (0–100) at or above which an opted-in editor
    /// (JB `Run Agent Doc`) pre-emptively runs `/clear` before the next dispatch
    /// (`#clear-opt-in-threshold`). Resolution: this frontmatter value, then the
    /// project config `.agent-doc/config.toml`, then the built-in default of 50.
    /// The threshold value is owned by the binary so all editors share it; the
    /// context-percentage comparison and the actual pre-emptive clear are the
    /// editor's responsibility.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_clear_threshold"
    )]
    pub clear_threshold: Option<u8>,
    /// Quiet period in milliseconds before a mid-turn operator edit counts as
    /// settled steering (`#midturn-steering`). Resolution: this frontmatter
    /// value, then the project config `agent_doc_steering_debounce_ms`, then
    /// the built-in default of 2500.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_steering_debounce_ms"
    )]
    pub steering_debounce_ms: Option<u64>,
    /// Explicit per-document opt-in/opt-out for supervisor auto-recycle
    /// (`#ctlrecycle` R3 / `#suprecyclequeue`). When the route-owned supervisor
    /// detects it is running a stale binary at an idle / inter-queue-item
    /// boundary, `true` lets it `execve` hot-reload onto the freshly-installed
    /// build (preserving the live agent child + pane); `false` force-disables
    /// that swap so a stale supervisor only logs `supervisor_binary_stale_detected`.
    /// Resolution: env `AGENT_DOC_SUPERVISOR_AUTO_RECYCLE`, then this frontmatter
    /// value, then the project config `agent_doc_supervisor_auto_recycle`, then
    /// the built-in default of ON.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_supervisor_auto_recycle"
    )]
    pub supervisor_auto_recycle: Option<bool>,
    /// Explicit per-document opt-in/opt-out for restart-agent on a harness change
    /// (`#agentreloadrestart`). When the resolved harness from current frontmatter
    /// (`agent:`) differs from the one the running supervisor launched with,
    /// `true` lets the supervisor auto-restart the agent at the next idle/turn
    /// boundary so changing `agent` (e.g. claude→opencode) takes effect without a
    /// manual restart; `false` disables that auto-restart (the change then applies
    /// only on the next manual restart). Resolution: env
    /// `AGENT_DOC_AGENT_CHANGE_RESTART`, then this frontmatter value, then the
    /// project config `agent_doc_agent_change_restart`, then the built-in default
    /// of ON.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_agent_change_restart"
    )]
    pub agent_change_restart: Option<bool>,
    /// Explicit per-document opt-in/opt-out for supervisor auto-install
    /// (`#supautoinstall`). When a DOGFOODING supervisor (an agent-doc session
    /// editing agent-doc's own source) finds the source newer than the installed
    /// binary at an idle boundary, `true` lets it `cargo build --release` +
    /// `cargo install` + `agent-doc lib-install` so the `#ctlrecycle` recycle then
    /// hot-reloads onto it; `false` force-disables that build so it only logs
    /// `supervisor_source_newer_detected`. Resolution: env
    /// `AGENT_DOC_SUPERVISOR_AUTO_INSTALL`, then this frontmatter value, then the
    /// project config `agent_doc_supervisor_auto_install`, then the built-in
    /// default of ON. Never fires for a non-agent-doc dogfood session document,
    /// even when this field is `true`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_supervisor_auto_install"
    )]
    pub supervisor_auto_install: Option<bool>,
    /// Document-level dogfood policy. When enabled, unsuccessful Agent Doc
    /// terminal outcomes surface an actionable product-fix prompt carrying a
    /// stable issue key. `false` explicitly disables inferred repository
    /// dogfooding for this document; absence preserves the legacy source/path
    /// inference for compatibility.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "dogfood",
        alias = "agent_doc_dogfood",
        alias = "dogfood_mode"
    )]
    pub dogfood_mode: Option<DogfoodConfig>,
    /// Required model tier for this document. When set, preflight emits this as
    /// `required_tier`, which the skill uses as a hard gate: if the running model's
    /// tier is below this value, the skill writes a switch prompt and stops.
    /// Values: `auto | low | med | high`. Default: absent (no gate).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_model_tier"
    )]
    pub model_tier: Option<Tier>,
    /// Pending-capture guard mode for `session-check`.
    /// Values: `warn` (default when absent), `strict`, `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_capture_guard: Option<PendingCaptureGuardMode>,
    /// Pending-done guard mode for `session-check`.
    /// Values: `warn` (default when absent), `strict`, `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_done_guard: Option<PendingCaptureGuardMode>,
    /// Review-done guard mode for `--done`.
    /// Values: `off` (default when absent), `warn`, `strict`/`error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_done_guard: Option<PendingCaptureGuardMode>,
    /// When true, closeout may auto-apply `--done` for clear completion signals.
    /// Default is absent/false; explicit `--done` and explicit `#id done`
    /// directives still work without this opt-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_done: Option<bool>,
    /// Lint dialect mode for the agent-doc finalize lint gate. Values:
    /// `warn` (default), `strict`, `off`. See `lint_gate` module for the
    /// full precedence chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_doc_lint_dialect: Option<LintDialectMode>,
    /// Document-level lifecycle hooks: shell commands executed at key events.
    ///
    /// Supported events: `session_start`, `post_write`, `post_commit`.
    /// Each event maps to a list of shell commands (run via `sh -c`).
    ///
    /// Template variables substituted before execution:
    /// - `{{session_id}}` — document session UUID
    /// - `{{file}}` — document file path
    /// - `{{agent}}` — agent name (or empty string)
    /// - `{{model}}` — model name (or empty string)
    ///
    /// Execution is best-effort: failures log to stderr and never block the session.
    ///
    /// Example:
    /// ```yaml
    /// hooks:
    ///   session_start:
    ///     - "curl -s -X POST https://api.example.com/sessions -d '{\"session_id\": \"{{session_id}}\"}'"
    ///   post_write:
    ///     - "notify-send 'agent-doc' 'Response written to {{file}}'"
    /// ```
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub hooks: std::collections::HashMap<String, Vec<String>>,
    /// Environment variables to inject into the Claude session.
    /// Keys are env var names, values are strings supporting shell expansion
    /// (`$(command)`, `$VAR`, `${VAR}`). Order is preserved: later values can
    /// reference earlier keys. A `null` value (YAML `KEY: null`) means "unset
    /// this key in the child env" — supported by every consumer (start.rs,
    /// run.rs, stream.rs, parallel.rs, supervisor/env.rs).
    #[serde(default, skip_serializing_if = "indexmap::IndexMap::is_empty")]
    pub env: indexmap::IndexMap<String, Option<String>>,
    /// Macros: reusable named prompt bodies that queue rows, prompt lines, marker
    /// attributes, and other macro bodies invoke by `#name` (`specs/macros.md`).
    ///
    /// Example:
    /// ```yaml
    /// macros:
    ///   "#1": |
    ///     Today is 2026-04-25.
    ///     Keep the work tree clean.
    ///   "#review":
    ///     default: Review the change and run focused tests.
    ///     codex: Review the change, run tests, and report the worktree branch.
    /// ```
    ///
    /// `macros:` is the canonical key; `prompt_presets:` and `presets:` are
    /// permanent aliases (`#presetsalias`). [`write_preserving`] writes the map
    /// back under the spelling the operator used, and a map written where no
    /// spelling exists yet is written as `macros:`. When a document carries more
    /// than one spelling, the maps are merged and the earlier spelling in
    /// [`MACRO_MAP_SPELLINGS`] wins on a name collision (see
    /// [`fold_macro_aliases`]).
    #[serde(
        default,
        skip_serializing_if = "PromptPresets::is_empty",
        rename = "macros",
        alias = "prompt_presets",
        alias = "presets"
    )]
    pub prompt_presets: PromptPresets,
    /// How free-text work admitted from `agent:exchange` or `agent:queue` should be
    /// executed after the binary creates backlog items. Values: `auto`, `goal`,
    /// `queue`. Project/global configs use the same key.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_free_text_execution",
        alias = "free_text_execution"
    )]
    pub free_text_execution: Option<FreeTextExecutionMode>,
    /// Lower-agent dispatch policy for planning/job-packet generation.
    /// Values are currently interpreted by `plan` as manual/auto/off text;
    /// unknown values round-trip so newer policy names do not break older binaries.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_dispatch"
    )]
    pub dispatch: Option<String>,
    /// Whether the supervisor starts from the parent process env before
    /// applying the `env:` overlay. Default `true` — the supervised claude
    /// child inherits PATH/HOME/TERM/TMUX/... from the shell that launched
    /// agent-doc, then frontmatter `env:` overrides/unsets specific keys.
    /// Set `false` for a sealed env (only the explicit `env:` keys, nothing
    /// from the parent). Consumed by `supervisor/env.rs::EnvSpec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_doc_env_inherit: Option<bool>,
    /// Explicit working directory for the supervised claude child process.
    /// Resolved relative to the document's parent directory if a relative path
    /// is given. When absent, the supervisor falls back to project-root detection
    /// (`.agent-doc/` walk) or the document's parent directory.
    /// See `src/agent-doc/specs/supervisor.md` § Core Invariants / CWD determinism.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_cwd"
    )]
    pub cwd: Option<String>,
    /// Canonical queue activation control (`#queue-state-unify`).
    /// `start` (alias `go`) activates the queue; `stop` deactivates it. This is
    /// the preferred surface and subsumes the deprecated `queue_active:` boolean
    /// and the `auto` marker attribute. [`normalize_queue_control`] folds an
    /// explicit value onto `queue_active` at parse time so every existing reader
    /// honors it; the canonical key wins over a stale `queue_active:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    /// **Deprecated** in favor of the canonical `queue:` control. Whether the
    /// queue is currently active (consuming prompts). Set to `true` when the
    /// queue is activated via `queue: start`/`go`, `auto`, a start fence, or
    /// `do queue`/`run queue`. Cleared when the queue drains to empty. Still read
    /// and written for backward compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_active: Option<bool>,
    /// Opt-in length threshold for the `#queue-prompt-echo-in-response` echo.
    /// When `Some(n)` and a consumed queue prompt is longer than `n` characters,
    /// the echo records a bounded summary (first line + truncation note + a
    /// pointer to the full `agent:queue` text) instead of copying the whole
    /// prompt verbatim. `None` (default) preserves the verbatim copy
    /// (`#queue-prompt-echo-summary`; the user deferred summarization with "for
    /// now, let's try copying the entire prompt", so it stays opt-in).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_queue_prompt_echo_max_chars"
    )]
    pub queue_prompt_echo_max_chars: Option<usize>,
    /// Collaboration scope for the document.
    /// `shared` opts the document into stricter cross-document security checks.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_collaboration"
    )]
    pub collaboration: Option<CollaborationMode>,
    /// Audit note / approval token for cross-document reads or transfers in shared mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "agent_doc_security_review"
    )]
    pub security_review: Option<String>,
    /// Live finalize-pipeline state tracker (`#fm-run-id-step`). Ephemeral runtime
    /// state written at each cycle phase transition and cleared at a terminal phase;
    /// surfaces `run_id` / `step` / `turn_id` / `queue_task_id` for crash re-entrancy
    /// and observability without a dedicated git commit. See [`AgentDocPipeline`].
    #[serde(
        default,
        skip_serializing_if = "AgentDocPipeline::is_empty",
        rename = "agent_doc_pipeline"
    )]
    pub pipeline: AgentDocPipeline,
}

/// Resolve a user-authored prompt preset reference to the frontmatter key.
///
/// Exact keys win. As a convenience for command-like preset names, a bare
/// reference such as `preset review` also resolves to a `#review` key when
/// only the hashtag form is defined.
/// Reusable prompt snippets, preserving a key the operator has declared but not
/// yet given a value (`#presetnullblank`).
///
/// YAML `'#key':` with nothing after the colon is *incomplete operator input*, not
/// an empty preset. Reading it as `""` made the next frontmatter write emit
/// `'#key': ''` — an agent-authored value the operator never typed, which then
/// competed with, and could win over, the value they were still typing. Dropping
/// the key at parse instead is the same harm wearing a different hat: `write()`
/// would delete the half-typed line out from under them. So the null round-trips
/// as a null and the operator's line is left exactly as they left it.
///
/// [`Deref`](std::ops::Deref)s to the map of presets that actually have a value, so
/// every consumer keeps seeing exactly those — a key still being typed must never
/// resolve as a preset with an empty body.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptPresets {
    /// Every declared key in document order; `None` is "declared, no value yet".
    entries: indexmap::IndexMap<String, Option<PresetValue>>,
    /// The subset carrying a value — the [`Deref`](std::ops::Deref) target, kept in
    /// step with `entries` so consumers need no knowledge of this type.
    resolved: indexmap::IndexMap<String, String>,
    /// Parsed bodies (`specs/macros.md`) behind `resolved`, filled by nested
    /// resolution and inline definitions. A key absent here is parsed from its
    /// `resolved` text on demand ([`Self::pieces`]).
    pieces: indexmap::IndexMap<String, Vec<crate::macro_call::Piece>>,
}

impl PromptPresets {
    /// Whether nothing is declared at all. Deliberately keyed off `entries`, not
    /// `resolved`: a document holding only a half-typed key still has frontmatter
    /// content to write back, and must not be serialized away.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Keys declared with no value yet.
    pub fn unset_keys(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.as_str())
    }

    /// Merge project-level defaults into this document's declarations.
    ///
    /// Project presets are inherited at read time. A document declaration with
    /// the same name always wins, including a declaration whose value is still
    /// `null` while the operator is typing it. This keeps project defaults from
    /// unexpectedly resolving through an in-progress local override.
    ///
    /// Defaults are ordered first and document-only names follow in document
    /// order. Replacing a default by name preserves that name's project order.
    pub fn inherit_defaults(&mut self, defaults: &Self) {
        if defaults.entries.is_empty() {
            return;
        }
        let local = std::mem::take(&mut self.entries);
        self.entries = defaults.entries.clone();
        for (name, value) in local {
            self.entries.insert(name, value);
        }
        self.rebuild_resolved();
    }

    /// Resolve preset references inside preset bodies against this effective map.
    ///
    /// This runs after project defaults and document declarations have been
    /// merged, so a document-local value can parameterize a project preset. A
    /// declared hashtag token such as `#project` is interpolated when it appears
    /// in another preset body. Unknown hashtags remain literal text; callers can
    /// use the explicit `{{#name}}` form when an absent definition must be an
    /// error. Declared-but-unresolved values and reference cycles always fail
    /// closed.
    ///
    /// Only `resolved` is projected. `entries` retains the operator-authored
    /// source values so serialization and structured runbook metadata continue
    /// to round-trip unchanged.
    pub fn resolve_nested_references(&mut self) -> anyhow::Result<()> {
        self.resolve_nested_references_for_harness(None)
    }

    /// Resolve preset references after selecting the body for `harness`.
    ///
    /// Scalar presets apply to every harness. Structured presets may declare a
    /// `default:` body plus canonical harness overrides (`claude`, `codex`,
    /// `opencode`, or `grok`); an absent override falls back to `default`.
    /// Legacy structured `prompt:` bodies remain the fallback when `default:`
    /// is absent.
    pub fn resolve_nested_references_for_agent(&mut self, harness: &str) -> anyhow::Result<()> {
        self.resolve_nested_references_for_harness(Some(harness))
    }

    fn resolve_nested_references_for_harness(
        &mut self,
        harness: Option<&str>,
    ) -> anyhow::Result<()> {
        let declared = self
            .entries
            .keys()
            .map(|key| {
                let body = self.entries[key].as_ref().and_then(|value| match harness {
                    Some(harness) => value.body_for_agent(harness),
                    None => value.body(),
                });
                let declaration = DeclaredMacro {
                    body,
                    params: self.params(key),
                };
                (key.clone(), declaration)
            })
            .collect::<indexmap::IndexMap<_, _>>();
        let mut pieces = indexmap::IndexMap::new();
        let mut stack = Vec::new();

        for (key, declaration) in &declared {
            if declaration.body.is_none() {
                continue;
            }
            let body = resolve_nested_preset(key, &declared, &mut pieces, &mut stack)?;
            pieces.insert(key.clone(), body);
        }
        self.resolved = pieces
            .iter()
            .map(|(key, body)| {
                let has_params = matches!(declared[key].params, Ok(Some(_)));
                (
                    key.clone(),
                    crate::macro_call::render_pieces(body, has_params),
                )
            })
            .collect();
        self.pieces = pieces;
        Ok(())
    }

    /// Declared parameters of `key` (`specs/macros.md`): `Ok(None)` when the
    /// macro declares no `params:`, `Err` when the declaration is malformed
    /// (the macro then fails closed).
    pub fn params(&self, key: &str) -> Result<Option<Vec<crate::macro_call::Param>>, String> {
        let Some(Some(PresetValue::Structured(raw))) = self.entries.get(key) else {
            return Ok(None);
        };
        let Some(params) = raw
            .as_mapping()
            .and_then(|m| m.get(serde_yaml::Value::from("params")))
        else {
            return Ok(None);
        };
        let expected_signature =
            || "`params` must be a parenthesized signature such as `(pr, to=main)`".to_string();
        let parsed = match params {
            serde_yaml::Value::String(signature) => {
                let signature = signature
                    .trim()
                    .strip_prefix('(')
                    .and_then(|text| text.strip_suffix(')'))
                    .ok_or_else(expected_signature)?;
                crate::macro_call::parse_param_signature(signature)
            }
            serde_yaml::Value::Sequence(items) => {
                let mut entries = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        serde_yaml::Value::String(text) => entries.push(text.clone()),
                        serde_yaml::Value::Number(n) => entries.push(n.to_string()),
                        other => {
                            return Err(format!(
                                "`params` entry {other:?} is not `name` or `name=default`"
                            ));
                        }
                    }
                }
                crate::macro_call::parse_param_entries(entries.iter().map(String::as_str))
            }
            _ => return Err(expected_signature()),
        };
        parsed.map(Some).map_err(|err| err.to_string())
    }

    /// Declared parameters of `key`, empty when it declares none.
    pub fn macro_params(&self, key: &str) -> Result<Vec<crate::macro_call::Param>, String> {
        self.params(key).map(Option::unwrap_or_default)
    }

    /// What a call scanner needs to know about `key`, if it resolves.
    pub fn macro_shape(&self, key: &str) -> Option<crate::macro_call::MacroShape> {
        self.resolved.contains_key(key).then(|| {
            self.macro_params(key)
                .map(|params| crate::macro_call::MacroShape::of(&params))
                .unwrap_or_default()
        })
    }

    /// The parsed body of `key`: `{{param}}` placeholders are read only when
    /// it declares `params`.
    pub fn pieces(&self, key: &str) -> Option<Result<Vec<crate::macro_call::Piece>, String>> {
        if let Some(pieces) = self.pieces.get(key) {
            return Some(Ok(pieces.clone()));
        }
        let body = self.resolved.get(key)?;
        Some(match self.params(key) {
            Ok(Some(params)) => crate::macro_call::parse_template(body, &params),
            Ok(None) => Ok(vec![crate::macro_call::Piece::Text(body.clone())]),
            Err(err) => Err(err),
        })
    }

    /// The body of `key` with every parameter filled by its inert value.
    pub fn instantiate(
        &self,
        key: &str,
        bindings: &[crate::macro_call::Binding],
    ) -> Option<Result<String, String>> {
        self.pieces(key)
            .map(|pieces| pieces.map(|pieces| crate::macro_call::instantiate(&pieces, bindings)))
    }

    /// Select the prompt bodies visible to `harness` without interpolating
    /// nested preset references. Parsing uses this projection so every direct
    /// document-local consumer observes the active agent's guidance; effective
    /// project resolution uses [`Self::resolve_nested_references_for_agent`].
    pub fn select_agent(&mut self, harness: &str) {
        self.pieces.clear();
        self.resolved = self
            .entries
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_ref()
                    .and_then(|value| value.body_for_agent(harness))
                    .map(|body| (key.clone(), body))
            })
            .collect();
    }

    /// Define `name` with the verbatim scalar `body` on this effective map
    /// (`#runpresetunresolved`).
    ///
    /// A prompt component's `preset="#name: body"` attribute is an inline
    /// preset definition; resolvers overlay it onto a *clone* of the effective
    /// frontmatter map so the name resolves exactly like a frontmatter
    /// `prompt_presets` entry. The inline definition shadows a frontmatter entry
    /// of the same name. The body is the operator's literal text and is not
    /// interpolated, so the other presets' already-resolved bodies are kept
    /// rather than recomputed from `entries`. Never write a map carrying an
    /// overlay back to frontmatter.
    pub fn define_inline(&mut self, name: &str, body: &str) {
        self.entries
            .insert(name.to_string(), Some(PresetValue::Text(body.to_string())));
        self.resolved.insert(name.to_string(), body.to_string());
        self.pieces.shift_remove(name);
    }

    /// Define `name` from an inline signature, `preset="#name(sig): body"`
    /// (`specs/macros.md`). Like [`Self::define_inline`], the body is not
    /// interpolated; only its `{{param}}` placeholders are read. A malformed
    /// signature or an undeclared placeholder leaves `name` undefined, so the
    /// reference fails closed as unresolved.
    pub fn define_inline_with_params(
        &mut self,
        name: &str,
        signature: &str,
        body: &str,
    ) -> Result<(), String> {
        let params =
            crate::macro_call::parse_param_signature(signature).map_err(|err| err.to_string())?;
        let pieces = crate::macro_call::parse_template(body, &params)?;
        let mut mapping = serde_yaml::Mapping::new();
        mapping.insert(
            serde_yaml::Value::from("params"),
            serde_yaml::Value::from(format!("({signature})")),
        );
        mapping.insert(
            serde_yaml::Value::from("default"),
            serde_yaml::Value::from(body),
        );
        self.entries.insert(
            name.to_string(),
            Some(PresetValue::Structured(serde_yaml::Value::Mapping(mapping))),
        );
        self.resolved.insert(
            name.to_string(),
            crate::macro_call::render_pieces(&pieces, true),
        );
        self.pieces.insert(name.to_string(), pieces);
        Ok(())
    }

    /// Declare `name` with no value on this effective map, so it fails closed
    /// as unresolved. An inline definition that does not parse uses this to
    /// shadow a frontmatter entry of the same name. Never write a map carrying
    /// this overlay back to frontmatter.
    pub fn shadow_unset(&mut self, name: &str) {
        self.entries.insert(name.to_string(), None);
        self.resolved.shift_remove(name);
        self.pieces.shift_remove(name);
    }

    fn rebuild_resolved(&mut self) {
        self.pieces.clear();
        self.resolved = self
            .entries
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_ref()
                    .and_then(PresetValue::body)
                    .map(|body| (key.clone(), body))
            })
            .collect();
    }

    /// `#presetshape` (GH #69 §1): operator-readable problems with declared
    /// presets. A structured entry is accepted when it carries either a string
    /// `prompt:` (the legacy preset body) or a string `default:` fallback. The
    /// latter may be accompanied by canonical harness keys (`claude`, `codex`,
    /// `opencode`, and `grok`) whose string values override the fallback for
    /// that harness. Structured entries may also carry a string `runbook:`
    /// path; any other shape is preserved verbatim but
    /// does not resolve. These are warnings, never parse errors -- one
    /// malformed preset must not make `mode` / `session-check` unable to read
    /// the whole document.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (key, value) in &self.entries {
            let Some(PresetValue::Structured(raw)) = value else {
                continue;
            };
            let map = raw.as_mapping();
            let has_fallback = map.is_some_and(|m| {
                ["default", "prompt"].into_iter().any(|field| {
                    m.get(serde_yaml::Value::from(field))
                        .is_some_and(serde_yaml::Value::is_string)
                })
            });
            if !has_fallback {
                out.push(format!(
                    "macros.{key}: unsupported shape; a macro is `<name>: <string>`, `<name>: {{prompt: <string>}}`, or `<name>: {{default: <string>, <harness>: <string>}}` -- this entry is kept as written but does not resolve"
                ));
                continue;
            }
            for harness in ["claude", "codex", "opencode", "grok"] {
                if map
                    .and_then(|m| m.get(serde_yaml::Value::from(harness)))
                    .is_some_and(|value| !value.is_string())
                {
                    out.push(format!(
                        "macros.{key}.{harness}: harness guidance must be a string; the default fallback is used"
                    ));
                }
            }
            let ignored: Vec<String> = map
                .into_iter()
                .flat_map(|m| m.keys())
                .filter_map(|k| k.as_str().map(str::to_string))
                .filter(|k| {
                    !matches!(
                        k.as_str(),
                        "default"
                            | "prompt"
                            | "claude"
                            | "codex"
                            | "opencode"
                            | "grok"
                            | "runbook"
                            | "model"
                            | "effort"
                            | "agent"
                            | "params"
                            | "reviewers"
                    )
                })
                .collect();
            if !ignored.is_empty() {
                out.push(format!(
                    "macros.{key}: supported fields are `default`, `prompt`, `claude`, `codex`, `opencode`, `grok`, `runbook`, `model`, `effort`, `agent`, `params`, and `reviewers`; ignored field(s): {}",
                    ignored.join(", ")
                ));
            }
            if let Some(value) = map.and_then(|m| m.get(serde_yaml::Value::from("reviewers"))) {
                match value.as_sequence() {
                    Some(seq) => {
                        let mut names = Vec::new();
                        let mut bad = false;
                        for item in seq {
                            match item.as_str() {
                                Some(name) => names.push(name),
                                None => bad = true,
                            }
                        }
                        if bad {
                            out.push(format!(
                                "macros.{key}.reviewers: each entry must be a harness name; non-strings are dropped"
                            ));
                        }
                        let (_, unknown) = canonical_review_roster(names);
                        if !unknown.is_empty() {
                            out.push(format!(
                                "macros.{key}.reviewers: unknown harness(es) {} dropped; expected `claude`, `codex`, `grok`, or `opencode`",
                                unknown.join(", ")
                            ));
                        }
                    }
                    None => out.push(format!(
                        "macros.{key}.reviewers: must be a sequence of harness names; this value is ignored"
                    )),
                }
            }
            match self.params(key) {
                Err(err) => out.push(format!(
                    "macros.{key}.params: {err} -- this macro fails closed until the declaration is fixed"
                )),
                Ok(Some(_))
                    if map
                        .and_then(|m| m.get(serde_yaml::Value::from("params")))
                        .is_some_and(serde_yaml::Value::is_sequence) =>
                {
                    out.push(format!(
                        "macros.{key}.params: YAML sequences are deprecated; use a parenthesized signature such as `params: (pr, to=main)`"
                    ));
                }
                _ => {}
            }
        }
        out
    }

    /// The body of `key` as the operator wrote it, before nested references
    /// were spliced in (`#compositepreset`). A structured preset yields its
    /// `default` (or `prompt`) body. `None` for an undeclared or unset key.
    pub fn authored_body(&self, key: &str) -> Option<String> {
        self.entries.get(key)?.as_ref()?.body()
    }

    /// Project-relative runbook associated with a structured preset.
    pub fn runbook(&self, key: &str) -> Option<&str> {
        let PresetValue::Structured(raw) = self.entries.get(key)?.as_ref()? else {
            return None;
        };
        raw.as_mapping()?
            .get(serde_yaml::Value::from("runbook"))?
            .as_str()
    }

    /// Optional subagent model declared by a structured preset.
    pub fn model(&self, key: &str) -> Option<&str> {
        self.structured_string_field(key, "model")
    }

    /// Optional subagent reasoning effort declared by a structured preset.
    pub fn effort(&self, key: &str) -> Option<&str> {
        self.structured_string_field(key, "effort")
    }

    /// Optional subagent harness declared by a structured preset
    /// (`agent: codex`, `#stageagentharness`).
    pub fn agent(&self, key: &str) -> Option<&str> {
        self.structured_string_field(key, "agent")
    }

    /// `#multiharnessreview`: canonical harnesses named by a structured
    /// preset's `reviewers:` sequence, in declaration order. A missing field,
    /// a non-sequence, and unknown names contribute nothing (diagnostics warn).
    /// One name does not by itself require a multi-harness review.
    pub fn reviewers(&self, key: &str) -> Vec<String> {
        let Some(value) = self.structured_field(key, "reviewers") else {
            return Vec::new();
        };
        let Some(seq) = value.as_sequence() else {
            return Vec::new();
        };
        canonical_review_roster(seq.iter().filter_map(serde_yaml::Value::as_str)).0
    }

    fn structured_field(&self, key: &str, field: &str) -> Option<&serde_yaml::Value> {
        let PresetValue::Structured(raw) = self.entries.get(key)?.as_ref()? else {
            return None;
        };
        raw.as_mapping()?.get(serde_yaml::Value::from(field))
    }

    /// Whether any structured preset declares a subagent harness (`agent:`),
    /// the cheap gate of the refused-stage hold (`#stageagentharness`).
    pub fn any_agent(&self) -> bool {
        self.entries.keys().any(|key| self.agent(key).is_some())
    }

    fn structured_string_field(&self, key: &str, field: &str) -> Option<&str> {
        let PresetValue::Structured(raw) = self.entries.get(key)?.as_ref()? else {
            return None;
        };
        raw.as_mapping()?
            .get(serde_yaml::Value::from(field))?
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// Associate an existing resolved preset with a project-relative runbook.
    /// Scalar presets are promoted to the structured form without changing
    /// their prompt body; unrelated structured fields are preserved.
    pub fn set_runbook(&mut self, key: &str, runbook: String) -> anyhow::Result<()> {
        let value = self
            .entries
            .get_mut(key)
            .ok_or_else(|| anyhow::anyhow!("unknown macro {key:?}"))?;
        let current = value
            .take()
            .ok_or_else(|| anyhow::anyhow!("macro {key:?} has no value yet"))?;
        let mut mapping = match current {
            PresetValue::Text(prompt) => {
                let mut mapping = serde_yaml::Mapping::new();
                mapping.insert(
                    serde_yaml::Value::from("prompt"),
                    serde_yaml::Value::from(prompt),
                );
                mapping
            }
            PresetValue::Structured(serde_yaml::Value::Mapping(mapping)) => mapping,
            PresetValue::Structured(other) => {
                *value = Some(PresetValue::Structured(other));
                anyhow::bail!("macro {key:?} is not a mapping")
            }
        };
        mapping.insert(
            serde_yaml::Value::from("runbook"),
            serde_yaml::Value::from(runbook),
        );
        *value = Some(PresetValue::Structured(serde_yaml::Value::Mapping(mapping)));
        self.rebuild_resolved();
        Ok(())
    }
}

/// One declaration as nested resolution sees it: the harness-selected body and
/// the declared parameters (`specs/macros.md`).
struct DeclaredMacro {
    body: Option<String>,
    params: Result<Option<Vec<crate::macro_call::Param>>, String>,
}

fn resolve_nested_preset(
    key: &str,
    declared: &indexmap::IndexMap<String, DeclaredMacro>,
    resolved: &mut indexmap::IndexMap<String, Vec<crate::macro_call::Piece>>,
    stack: &mut Vec<String>,
) -> anyhow::Result<Vec<crate::macro_call::Piece>> {
    if let Some(body) = resolved.get(key) {
        return Ok(body.clone());
    }
    if let Some(cycle_start) = stack.iter().position(|active| active == key) {
        let mut cycle = stack[cycle_start..].to_vec();
        cycle.push(key.to_string());
        anyhow::bail!("macro reference cycle: {}", cycle.join(" -> "));
    }
    let declaration = declared
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("unknown nested macro reference {key}"))?;
    let body = declaration
        .body
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("nested macro reference {key} has no value"))?
        .clone();
    let params = declaration
        .params
        .clone()
        .map_err(|err| anyhow::anyhow!("macro {key}: params: {err}"))?;

    stack.push(key.to_string());
    let expanded =
        expand_nested_preset_body(key, &body, params.as_deref(), declared, resolved, stack);
    stack.pop();
    let expanded = expanded?;
    resolved.insert(key.to_string(), expanded.clone());
    Ok(expanded)
}

/// Parse `body` and splice every macro it references (`specs/macros.md`).
///
/// The body is parsed before anything is substituted: a call's argument
/// values are read as the caller's text (with the caller's `{{param}}`
/// placeholders when it declares `params`) and replace the callee's
/// parameters, so `#adversarial({{pr}})` passes the caller's `pr` through.
/// Placeholders and `\{{` are read only when `params` is `Some`.
fn expand_nested_preset_body(
    caller: &str,
    body: &str,
    params: Option<&[crate::macro_call::Param]>,
    declared: &indexmap::IndexMap<String, DeclaredMacro>,
    resolved: &mut indexmap::IndexMap<String, Vec<crate::macro_call::Piece>>,
    stack: &mut Vec<String>,
) -> anyhow::Result<Vec<crate::macro_call::Piece>> {
    use crate::macro_call::{CallArgs, Piece, extend_pieces, push_text};

    let mut out: Vec<Piece> = Vec::new();
    let mut cursor = 0usize;
    let callee_params = |key: &str| -> anyhow::Result<Vec<crate::macro_call::Param>> {
        match &declared[key].params {
            Ok(params) => Ok(params.clone().unwrap_or_default()),
            Err(err) => anyhow::bail!("macro {key}: params: {err}"),
        }
    };
    let lookup = |name: &str| {
        declared
            .get(name)
            .map(|declaration| match &declaration.params {
                Ok(Some(params)) => crate::macro_call::MacroShape::of(params),
                _ => crate::macro_call::MacroShape::default(),
            })
    };

    while cursor < body.len() {
        let rest = &body[cursor..];
        if params.is_some() && rest.starts_with("\\{{") {
            push_text(&mut out, "{{");
            cursor += 3;
            continue;
        }
        if let Some(explicit) = rest.strip_prefix("{{#") {
            let Some(close) = explicit.find("}}") else {
                anyhow::bail!("unterminated explicit nested macro reference");
            };
            let name = &explicit[..close];
            if name.is_empty() || !name.chars().all(crate::macro_call::is_name_char) {
                anyhow::bail!("invalid explicit nested macro reference `{{{{#{name}}}}}`");
            }
            let key = format!("#{name}");
            if !declared.contains_key(&key) {
                anyhow::bail!("unknown nested macro reference {key}");
            }
            let bindings =
                crate::macro_call::bind(&callee_params(&key)?, &CallArgs::Bare { trailing: None })
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "macro {caller}: `{{{{#{name}}}}}` {err}; call it as `{key}(...)`"
                        )
                    })?;
            let callee = resolve_nested_preset(&key, declared, resolved, stack)?;
            extend_pieces(&mut out, substitute_bindings(&callee, bindings, None)?);
            cursor += 3 + close + 2;
            continue;
        }
        if let Some(params) = params
            && let Some(found) = crate::macro_call::placeholder_at(rest)
        {
            let (name, len) = found
                .map_err(|raw| anyhow::anyhow!("macro {caller}: malformed placeholder `{raw}`"))?;
            if !params.iter().any(|param| param.name == name) {
                anyhow::bail!("macro {caller}: undeclared placeholder `{{{{{name}}}}}`");
            }
            out.push(Piece::Param(name.to_string()));
            cursor += len;
            continue;
        }
        if rest.starts_with('#')
            && let Some(call) = crate::macro_call::parse_call_at(body, cursor, lookup)
        {
            let bindings = crate::macro_call::bind(&callee_params(&call.name)?, &call.args)
                .map_err(|err| {
                    anyhow::anyhow!("macro {caller}: call `{}` {err}", call.text(body))
                })?;
            let callee = resolve_nested_preset(&call.name, declared, resolved, stack)?;
            extend_pieces(&mut out, substitute_bindings(&callee, bindings, params)?);
            cursor = call.end;
            continue;
        }

        let ch = rest
            .chars()
            .next()
            .expect("cursor is inside the preset body");
        let mut buf = [0u8; 4];
        push_text(&mut out, ch.encode_utf8(&mut buf));
        cursor += ch.len_utf8();
    }

    Ok(out)
}

/// The callee's pieces with its parameters replaced by the call's values. A
/// value from the call is the caller's text, read against `caller_params`
/// when the caller declares `params`; a default is literal text.
fn substitute_bindings(
    callee: &[crate::macro_call::Piece],
    bindings: Vec<crate::macro_call::Binding>,
    caller_params: Option<&[crate::macro_call::Param]>,
) -> anyhow::Result<Vec<crate::macro_call::Piece>> {
    let mut values = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let value = match caller_params {
            Some(params) if !binding.from_default => {
                crate::macro_call::parse_template(&binding.value, params)
                    .map_err(|err| anyhow::anyhow!("argument `{}`: {err}", binding.name))?
            }
            _ => vec![crate::macro_call::Piece::Text(binding.value)],
        };
        values.push((binding.name, value));
    }
    Ok(crate::macro_call::substitute(callee, &values))
}

/// One preset value: the plain string body, or a structured mapping kept
/// verbatim for round-trip (`#presetshape`).
#[derive(Debug, Clone, PartialEq)]
pub enum PresetValue {
    Text(String),
    Structured(serde_yaml::Value),
}

impl PresetValue {
    /// The body this preset expands to, if it has one.
    pub fn body(&self) -> Option<String> {
        match self {
            PresetValue::Text(text) => Some(text.clone()),
            PresetValue::Structured(raw) => {
                let mapping = raw.as_mapping()?;
                ["default", "prompt"]
                    .into_iter()
                    .find_map(|field| {
                        mapping
                            .get(serde_yaml::Value::from(field))
                            .and_then(serde_yaml::Value::as_str)
                    })
                    .map(str::to_string)
            }
        }
    }

    /// The body visible to one active agent harness.
    pub fn body_for_agent(&self, harness: &str) -> Option<String> {
        match self {
            PresetValue::Text(text) => Some(text.clone()),
            PresetValue::Structured(raw) => {
                let mapping = raw.as_mapping()?;
                let harness = canonical_resume_harness(harness);
                mapping
                    .get(serde_yaml::Value::from(harness))
                    .and_then(serde_yaml::Value::as_str)
                    .or_else(|| {
                        ["default", "prompt"].into_iter().find_map(|field| {
                            mapping
                                .get(serde_yaml::Value::from(field))
                                .and_then(serde_yaml::Value::as_str)
                        })
                    })
                    .map(str::to_string)
            }
        }
    }
}

impl serde::Serialize for PresetValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PresetValue::Text(text) => serializer.serialize_str(text),
            PresetValue::Structured(raw) => raw.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for PresetValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match serde_yaml::Value::deserialize(deserializer)? {
            serde_yaml::Value::String(text) => PresetValue::Text(text),
            // Scalars keep the old string reading (`'#n': 42` was `"42"`).
            serde_yaml::Value::Number(n) => PresetValue::Text(n.to_string()),
            serde_yaml::Value::Bool(b) => PresetValue::Text(b.to_string()),
            other => PresetValue::Structured(other),
        })
    }
}

impl From<indexmap::IndexMap<String, String>> for PromptPresets {
    fn from(resolved: indexmap::IndexMap<String, String>) -> Self {
        let entries = resolved
            .iter()
            .map(|(key, value)| (key.clone(), Some(PresetValue::Text(value.clone()))))
            .collect();
        Self {
            entries,
            resolved,
            pieces: indexmap::IndexMap::new(),
        }
    }
}

impl std::ops::Deref for PromptPresets {
    type Target = indexmap::IndexMap<String, String>;

    fn deref(&self) -> &Self::Target {
        &self.resolved
    }
}

impl serde::Serialize for PromptPresets {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (key, value) in &self.entries {
            // `None` serializes as a YAML null, so `'#key':` round-trips to
            // `'#key':` rather than gaining a value the operator never wrote.
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for PromptPresets {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = indexmap::IndexMap::<String, Option<PresetValue>>::deserialize(deserializer)?;
        let mut presets = Self {
            entries,
            resolved: indexmap::IndexMap::new(),
            pieces: indexmap::IndexMap::new(),
        };
        presets.rebuild_resolved();
        Ok(presets)
    }
}

pub fn resolve_prompt_preset_key(
    prompt_presets: &indexmap::IndexMap<String, String>,
    requested: &str,
) -> Option<String> {
    let requested = requested.trim();
    if prompt_presets.contains_key(requested) {
        return Some(requested.to_string());
    }
    if !requested.starts_with('#') {
        let hashtag_key = format!("#{requested}");
        if prompt_presets.contains_key(hashtag_key.as_str()) {
            return Some(hashtag_key);
        }
    }
    None
}

impl Frontmatter {
    /// Canonical harness selected by this document, defaulting to Claude for
    /// backward compatibility with documents that predate `agent:`.
    pub fn active_resume_harness(&self) -> &'static str {
        canonical_resume_harness(self.agent.as_deref().unwrap_or("claude"))
    }

    /// Exact conversation id for `harness`.
    ///
    /// A legacy scalar is visible only to the document's active harness. A map
    /// lookup always reads only the requested harness key.
    pub fn resume_for_harness(&self, harness: &str) -> Option<&str> {
        let requested = canonical_resume_harness(harness);
        match self.resume.as_ref()? {
            ResumeState::Legacy(id)
                if self.agent.is_none() || requested == self.active_resume_harness() =>
            {
                Some(id.as_str())
            }
            ResumeState::Legacy(_) => None,
            ResumeState::ByHarness(map) => map.get(requested),
        }
        .map(str::trim)
        .filter(|id| !id.is_empty())
    }

    pub fn active_resume_id(&self) -> Option<&str> {
        self.resume_for_harness(self.active_resume_harness())
    }

    /// Whether any harness entry (or a legacy scalar) claims `id`.
    /// Ownership checks intentionally inspect all keys even though launches read
    /// only the active one.
    pub fn claims_resume_id(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        match self.resume.as_ref() {
            Some(ResumeState::Legacy(value)) => value.trim() == id,
            Some(ResumeState::ByHarness(map)) => map.ids().any(|value| value.trim() == id),
            None => false,
        }
    }

    /// Record `id` for one harness, preserving every other harness entry.
    /// Legacy scalar state migrates under the document's active harness only.
    pub fn set_resume_for_harness(&mut self, harness: &str, id: impl Into<String>) {
        let active = self
            .agent
            .as_deref()
            .map(canonical_resume_harness)
            .unwrap_or_else(|| canonical_resume_harness(harness));
        let mut map = match self.resume.take() {
            Some(ResumeState::ByHarness(map)) => map,
            Some(ResumeState::Legacy(legacy)) => {
                let mut map = HarnessResumeMap::default();
                map.set(active, Some(legacy));
                map
            }
            None => HarnessResumeMap::default(),
        };
        map.set(harness, Some(id.into()));
        self.resume = Some(ResumeState::ByHarness(map));
    }

    /// Clear only one harness's pointer, preserving the other harness histories.
    pub fn clear_resume_for_harness(&mut self, harness: &str) {
        let active = self
            .agent
            .as_deref()
            .map(canonical_resume_harness)
            .unwrap_or_else(|| canonical_resume_harness(harness));
        let next = match self.resume.take() {
            Some(ResumeState::Legacy(id)) if canonical_resume_harness(harness) != active => {
                Some(ResumeState::Legacy(id))
            }
            Some(ResumeState::Legacy(_)) => None,
            Some(ResumeState::ByHarness(mut map)) => {
                map.set(harness, None);
                (!map.is_empty()).then_some(ResumeState::ByHarness(map))
            }
            None => None,
        };
        self.resume = next;
    }

    /// True only when `harness` already has a map entry equal to `id`.
    /// Legacy scalars deliberately return false so a normal write migrates them.
    pub fn has_harness_resume_entry(&self, harness: &str, id: &str) -> bool {
        matches!(
            self.resume.as_ref(),
            Some(ResumeState::ByHarness(map))
                if map.get(harness).map(str::trim) == Some(id.trim())
        )
    }

    /// Does this frontmatter carry any agent-doc-managed field?
    ///
    /// Used by the opt-in document gate
    /// ([`crate::project_config::is_agent_doc_document`]) to recognize a `.md`
    /// that the user clearly authored as an agent-doc session. Plain
    /// notes/README frontmatter (title/date/tags) carries none of these, so it
    /// is not auto-converted. This is the single source of truth — keep it in
    /// sync when adding new session-defining frontmatter fields.
    pub fn has_agent_doc_marker(&self) -> bool {
        self.session.is_some()
            || self.format.is_some()
            || self.write_mode.is_some()
            || self.mode.is_some()
            || self.stream_config.is_some()
            || self.agent.is_some()
            || self.resume.is_some()
            || self.model.is_some()
            || self.claude_model.is_some()
            || self.codex_model.is_some()
            || self.opencode_model.is_some()
            || self.subagent_model.is_some()
            || self.subagent_effort.is_some()
            || self.subagent_agent.is_some()
            || self.agent_args.is_some()
            || self.claude_args.is_some()
            || self.codex_args.is_some()
            || self.opencode_args.is_some()
            || self.branch.is_some()
            || self.tmux_session.is_some()
            || self.free_text_execution.is_some()
            || self.queue_active.is_some()
            || self.dispatch.is_some()
            || self.collaboration.is_some()
            || self.dogfood_mode.is_some()
            || !self.prompt_presets.is_empty()
            || !self.pipeline.is_empty()
    }

    /// Whether initialization should assign `agent_doc_session` to this
    /// frontmatter.
    ///
    /// This intentionally mirrors the historical snapshot initialization rule:
    /// only documents with an explicit `agent_doc_format` are auto-assigned here,
    /// and documents that already carry a session remain unchanged.
    pub fn needs_session_for_formatted_document(&self) -> bool {
        self.format.is_some() && self.session.is_none()
    }

    /// Resolve the canonical (format, write) pair from all three fields.
    ///
    /// Priority:
    /// 1. Explicit `agent_doc_format` / `agent_doc_write` fields (highest)
    /// 2. Deprecated `agent_doc_mode` field (auto-migrated)
    /// 3. Defaults: format=template, write=crdt
    pub fn resolve_mode(&self) -> ResolvedMode {
        // Start with defaults
        let mut format = AgentDocFormat::Template;
        let mut write = AgentDocWrite::Crdt;

        // Apply deprecated mode if present (lowest priority)
        if let Some(ref mode_str) = self.mode {
            match mode_str.as_str() {
                "append" => {
                    format = AgentDocFormat::Append;
                    // write stays crdt (user preference: always crdt)
                }
                "template" => {
                    format = AgentDocFormat::Template;
                    // write stays crdt
                }
                "stream" => {
                    format = AgentDocFormat::Template;
                    write = AgentDocWrite::Crdt;
                }
                _ => {} // unknown mode, use defaults
            }
        }

        // Override with explicit new fields (highest priority)
        if let Some(f) = self.format {
            format = f;
        }
        if let Some(w) = self.write_mode {
            write = w;
        }

        ResolvedMode { format, write }
    }

    /// Resolve the effective model for attribution, given the active harness.
    ///
    /// Priority: harness-specific field (`claude_model` / `codex_model` / `opencode_model`)
    /// over generic `model`.
    /// Harness mapping: `"claude-code"` uses `claude_model`, `"codex"` uses `codex_model`,
    /// and `"opencode"` uses `opencode_model`.
    /// Values that name an agent-doc harness are rejected: `model: codex` is
    /// not an alias for `agent: codex` and must never become
    /// `claude --model codex` through the generic fallback.
    pub fn resolve_harness_model(&self, harness: &str) -> Option<&str> {
        let harness_specific = match harness {
            "claude-code" => self.claude_model.as_deref(),
            "codex" => self.codex_model.as_deref(),
            "opencode" => self.opencode_model.as_deref(),
            _ => None,
        };
        harness_specific
            .or(self.model.as_deref())
            .filter(|model| !agent_doc_model_tier::is_known_harness_selector(model))
    }

    pub fn collaboration_mode(&self) -> CollaborationMode {
        self.collaboration.unwrap_or_default()
    }

    pub fn has_security_review(&self) -> bool {
        self.security_review
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
    }
}

/// Fold the canonical `queue:` control onto the deprecated `queue_active`
/// boolean (`#queue-state-unify`). An explicit, recognized `queue:` value wins
/// over any stale `queue_active:` already present, so the canonical key is the
/// single source of truth. Unrecognized/empty `queue:` values leave
/// `queue_active` untouched. Callers run this immediately after deserializing
/// frontmatter so every downstream reader of `queue_active` honors `queue:`.
pub fn normalize_queue_control(fm: &mut Frontmatter) {
    // `#queuestopremove`: a legacy `queue: stop` (and the lone legacy
    // `queue_active: false` it was folded from) is no control at all — the
    // default `go` — so a queue the binary once halted runs again.
    if fm.queue.as_deref().is_some_and(is_retired_queue_stop) {
        fm.queue = None;
        if fm.queue_active == Some(false) {
            fm.queue_active = None;
        }
    }
    if fm.queue.is_none() && fm.queue_active == Some(false) {
        fm.queue_active = None;
    }
    if let Some(control) = fm.queue.as_deref().and_then(QueueControl::parse) {
        fm.queue_active = Some(control.is_active());
    }
}

/// Project prompt presets onto the document's active harness.
///
/// Keep this beside the other post-deserialization normalization so every
/// direct frontmatter consumer sees the same agent-specific body.
fn select_active_prompt_presets(fm: &mut Frontmatter) {
    let harness = fm.active_resume_harness();
    fm.prompt_presets.select_agent(harness);
}

/// `#queuestopremove`: whether a raw `queue:` value is the retired `stop`.
pub fn is_retired_queue_stop(raw: &str) -> bool {
    raw.trim().eq_ignore_ascii_case("stop")
}

/// Compare frontmatter values while allowing only the runtime `agent` field to differ.
pub fn frontmatter_agent_only_equivalent(snapshot: &Frontmatter, current: &Frontmatter) -> bool {
    normalized_frontmatter_without_agent(snapshot)
        .zip(normalized_frontmatter_without_agent(current))
        .is_some_and(|(snapshot, current)| snapshot == current)
}

/// Serialize frontmatter into a YAML value with the runtime `agent` key removed.
pub fn normalized_frontmatter_without_agent(
    frontmatter: &Frontmatter,
) -> Option<serde_yaml::Value> {
    let mut value = serde_yaml::to_value(frontmatter).ok()?;
    if let serde_yaml::Value::Mapping(map) = &mut value {
        map.remove(serde_yaml::Value::String("agent".to_string()));
    }
    Some(value)
}

/// Return the raw YAML bytes from a document's leading frontmatter block.
///
/// This intentionally preserves the legacy byte-level behavior used by
/// orchestration drift checks: the opening marker must be exactly `---\n` at
/// byte zero, the closing marker is the first `\n---`, and missing or
/// unterminated frontmatter returns `None`.
pub fn raw_frontmatter_yaml(content: &str) -> Option<&str> {
    let rest = content.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

/// Project-level frontmatter defaults accumulated from outermost to nearest
/// project root.
///
/// Layers retain raw top-level key presence rather than merging typed
/// [`Frontmatter`] values. That distinction matters for explicit empty lists or
/// maps: `links: []` and `env: {}` are declarations that mask a project default,
/// not an absent value that should inherit it. Every layer is still validated
/// through the normal typed deserializer before it can contribute defaults.
#[derive(Debug, Clone, Default)]
pub struct FrontmatterDefaults {
    merged: serde_yaml::Mapping,
}

impl FrontmatterDefaults {
    /// Overlay one default document. Callers add farther ancestors first and
    /// nearer project roots last.
    pub fn overlay_document(&mut self, content: &str) -> Result<()> {
        let Some((yaml, _)) = split_frontmatter(content)? else {
            return Ok(());
        };
        // Validate each source independently so a malformed farther project
        // file cannot be hidden by a valid nearer/document declaration.
        deserialize_frontmatter_yaml(yaml)?;
        let layer = canonical_frontmatter_mapping(yaml)?;
        overlay_frontmatter_mapping(&mut self.merged, layer);
        Ok(())
    }

    /// Parse a document with these project defaults. Document declarations win
    /// by top-level frontmatter key. Prompt presets retain their established
    /// per-name inheritance semantics.
    pub fn parse<'a>(&self, content: &'a str) -> Result<(Frontmatter, &'a str)> {
        let Some((yaml, body)) = split_frontmatter(content)? else {
            let mut fm: Frontmatter =
                serde_yaml::from_value(serde_yaml::Value::Mapping(self.merged.clone()))?;
            normalize_queue_control(&mut fm);
            select_active_prompt_presets(&mut fm);
            return Ok((fm, content));
        };
        // Preserve the normal document-local diagnostics before combining it
        // with defaults.
        deserialize_frontmatter_yaml(yaml)?;
        let local = canonical_frontmatter_mapping(yaml)?;
        let mut merged = self.merged.clone();
        overlay_frontmatter_mapping(&mut merged, local);
        let mut fm: Frontmatter = serde_yaml::from_value(serde_yaml::Value::Mapping(merged))?;
        normalize_queue_control(&mut fm);
        select_active_prompt_presets(&mut fm);
        Ok((fm, body))
    }
}

fn canonical_frontmatter_mapping(yaml: &str) -> Result<serde_yaml::Mapping> {
    let value = serde_yaml::from_str::<serde_yaml::Value>(yaml)?;
    let serde_yaml::Value::Mapping(mut mapping) = value else {
        anyhow::bail!("frontmatter must be a YAML mapping");
    };

    // Canonicalize every read-only serde alias before cross-layer overlay so a
    // local legacy spelling masks the same canonical project key (and vice
    // versa). Keep this table beside the schema aliases above.
    for (alias, canonical) in [
        ("session", "agent_doc_session"),
        ("mode", "agent_doc_mode"),
        ("response_mode", "agent_doc_mode"),
        ("related_docs", "links"),
        ("agent_doc_dogfood", "dogfood"),
        ("dogfood_mode", "dogfood"),
        ("free_text_execution", "agent_doc_free_text_execution"),
    ] {
        move_alias_to_canonical(&mut mapping, alias, canonical);
    }
    fold_macro_aliases_mapping(&mut mapping);
    Ok(mapping)
}

fn move_alias_to_canonical(mapping: &mut serde_yaml::Mapping, alias: &str, canonical: &str) {
    let alias_key = serde_yaml::Value::from(alias);
    let canonical_key = serde_yaml::Value::from(canonical);
    if let Some(value) = mapping.remove(&alias_key) {
        mapping.entry(canonical_key).or_insert(value);
    }
}

/// Fold every spelling of the macro map into one `macros` entry, in
/// [`MACRO_MAP_SPELLINGS`] precedence. Returns whether any spelling was present.
fn fold_macro_aliases_mapping(mapping: &mut serde_yaml::Mapping) -> bool {
    let mut merged: Option<serde_yaml::Value> = None;
    for spelling in MACRO_MAP_SPELLINGS {
        let Some(value) = mapping.remove(serde_yaml::Value::from(spelling)) else {
            continue;
        };
        let Some(current) = merged.as_mut() else {
            merged = Some(value);
            continue;
        };
        // A null winner (still being typed) takes a later spelling's entries;
        // a scalar winner is kept as written and fails the typed parse as before.
        if current.is_null() && value.is_mapping() {
            *current = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        }
        if let (serde_yaml::Value::Mapping(current), serde_yaml::Value::Mapping(value)) =
            (current, value)
        {
            for (name, body) in value {
                if !current.contains_key(&name) {
                    current.insert(name, body);
                }
            }
        }
    }
    let Some(merged) = merged else {
        return false;
    };
    mapping.insert(serde_yaml::Value::from(MACROS_KEY), merged);
    true
}

fn overlay_frontmatter_mapping(base: &mut serde_yaml::Mapping, overlay: serde_yaml::Mapping) {
    let presets_key = serde_yaml::Value::from(MACROS_KEY);
    for (key, value) in overlay {
        if key == presets_key {
            match value {
                serde_yaml::Value::Mapping(overlay_presets) => {
                    if let Some(serde_yaml::Value::Mapping(base_presets)) = base.get_mut(&key) {
                        for (name, preset) in overlay_presets {
                            base_presets.insert(name, preset);
                        }
                    } else {
                        base.insert(key, serde_yaml::Value::Mapping(overlay_presets));
                    }
                }
                value => {
                    base.insert(key, value);
                }
            }
            continue;
        }
        base.insert(key, value);
    }
}

/// Parse YAML frontmatter from a document. Returns (frontmatter, body).
/// If no frontmatter block is present, returns defaults and the full content as body.
pub fn parse(content: &str) -> Result<(Frontmatter, &str)> {
    let Some((yaml, body)) = split_frontmatter(content)? else {
        return Ok((Frontmatter::default(), content));
    };
    let mut fm = deserialize_frontmatter_yaml(yaml)?;
    normalize_queue_control(&mut fm);
    select_active_prompt_presets(&mut fm);
    Ok((fm, body))
}

/// `#splicectlcommit`: whether `content` declares itself a scratch/proof
/// document (`agent_doc_scratch: true`). Malformed or absent frontmatter is not
/// a declaration, so an unparsable document keeps the strict ignored-path
/// refusal receipts.
pub fn declares_scratch_document(content: &str) -> bool {
    parse(content).is_ok_and(|(fm, _)| fm.scratch == Some(true))
}

/// Canonical frontmatter key for macros (`specs/macros.md`).
pub const MACROS_KEY: &str = "macros";
/// Permanent alias for [`MACROS_KEY`]: the original canonical key.
pub const PROMPT_PRESETS_KEY: &str = "prompt_presets";
/// Permanent operator-facing alias for [`MACROS_KEY`] (`#presetsalias`).
pub const PROMPT_PRESETS_ALIAS_KEY: &str = "presets";
/// Every spelling of the macro map, in precedence order: when a document spells
/// more than one, the earlier spelling's entry wins a name collision, and a
/// changed map is written back under the earliest spelling present.
pub const MACRO_MAP_SPELLINGS: [&str; 3] =
    [MACROS_KEY, PROMPT_PRESETS_KEY, PROMPT_PRESETS_ALIAS_KEY];

/// Deserialize a raw frontmatter YAML region (no `---` fences) into the typed
/// [`Frontmatter`], folding the macro map's spellings (`macros:`,
/// `prompt_presets:`, `presets:`) into one map when a document spells more than
/// one. Serde's `alias` alone rejects that as a duplicate field, which would make
/// the WHOLE document unreadable over a macro spelling.
pub fn deserialize_frontmatter_yaml(yaml: &str) -> Result<Frontmatter, serde_yaml::Error> {
    match serde_yaml::from_str::<Frontmatter>(yaml) {
        Ok(fm) => Ok(fm),
        Err(err) => match fold_macro_aliases(yaml) {
            Some(folded) => serde_yaml::from_value(folded),
            None => Err(err),
        },
    }
}

/// `#presetsalias`: when a frontmatter mapping spells the macro map more than
/// once (`macros:`, `prompt_presets:`, `presets:`), merge them into one `macros`
/// map.
///
/// Decision: precedence follows [`MACRO_MAP_SPELLINGS`] (`macros` >
/// `prompt_presets` > `presets`). The winning spelling's entries come first, in
/// document order, and on a name collision its value is kept. Entries of later
/// spellings with names not already present are appended after them. A value
/// that is not a mapping (null while being typed, or a scalar) adds nothing.
/// Returns `None` when the region is not a mapping or spells the map at most
/// once.
pub fn fold_macro_aliases(yaml: &str) -> Option<serde_yaml::Value> {
    let serde_yaml::Value::Mapping(mut map) =
        serde_yaml::from_str::<serde_yaml::Value>(yaml).ok()?
    else {
        return None;
    };
    let spelled = MACRO_MAP_SPELLINGS
        .iter()
        .filter(|spelling| map.contains_key(serde_yaml::Value::from(**spelling)))
        .count();
    if spelled < 2 {
        return None;
    }
    fold_macro_aliases_mapping(&mut map);
    Some(serde_yaml::Value::Mapping(map))
}

/// Return whether document content resolves to the CRDT write strategy.
///
/// Parse failures are treated as non-CRDT so callers can safely choose the
/// conservative non-CRDT path without swallowing a user-facing parse error from
/// their primary validation flow.
pub fn content_uses_crdt_write(content: &str) -> bool {
    parse(content)
        .map(|(fm, _)| fm.resolve_mode().is_crdt())
        .unwrap_or(false)
}

/// Read the document session id from frontmatter content.
///
/// Returns `None` when the document has no parseable session field. This is a
/// pure content helper; file-backed callers should read the document bytes
/// before calling it.
pub fn session_id_from_content(content: &str) -> Option<String> {
    let (fm, _) = parse(content).ok()?;
    fm.session
}

/// Attempt basic, semantics-preserving repairs of malformed frontmatter YAML so a
/// recoverable formatting slip does not block startup (operator bug 2026-07-03:
/// "if the frontmatter is not well formatted, the supervisor does not open").
///
/// Conservative by design — only fixes that cannot change the intended values:
/// - leading TAB indentation → two spaces (YAML forbids tabs for indentation, and
///   a tab there is almost always an accidental editor insert),
/// - a stray duplicate closing `---` fence line inside the block (a merge/edit
///   artifact) is dropped.
///
/// Returns `Some(repaired_yaml)` only when the repaired text actually parses AND
/// differs from the input; `None` when nothing safe recovered it (the caller then
/// surfaces a user-facing message via [`contextualize_parse_error`]).
pub fn repair_frontmatter_yaml(yaml: &str) -> Option<String> {
    if deserialize_frontmatter_yaml(yaml).is_ok() {
        return None; // already valid — nothing to repair
    }
    let mut repaired = String::with_capacity(yaml.len());
    for line in yaml.lines() {
        // Convert leading tabs to two spaces each (indentation only).
        let leading_tabs = line.chars().take_while(|c| *c == '\t').count();
        if leading_tabs > 0 {
            for _ in 0..leading_tabs {
                repaired.push_str("  ");
            }
            repaired.push_str(&line[leading_tabs..]);
        } else if line.trim() == "---" {
            // A stray fence line inside the YAML block — drop it.
            continue;
        } else {
            repaired.push_str(line);
        }
        repaired.push('\n');
    }
    if repaired != yaml && deserialize_frontmatter_yaml(&repaired).is_ok() {
        Some(repaired)
    } else {
        None
    }
}

/// Repair a leading frontmatter block whose closing fence gained exactly one
/// stray character (for example `9---`).
///
/// This is deliberately narrower than accepting a fuzzy fence in [`parse`]. It
/// removes one ASCII alphanumeric prefix only when the bytes before that line
/// already deserialize as a complete [`Frontmatter`] mapping and the resulting
/// whole document parses cleanly. Longer prefixes and ambiguous YAML remain
/// operator-visible failures.
pub fn repair_single_char_prefixed_closing_fence(content: &str) -> Option<String> {
    if parse(content).is_ok() {
        return None;
    }
    let rest = content.strip_prefix("---\n")?;
    let mut offset = 0usize;
    for line_with_ending in rest.split_inclusive('\n') {
        let line = line_with_ending
            .strip_suffix('\n')
            .unwrap_or(line_with_ending);
        let Some(prefix) = line.strip_suffix("---") else {
            offset += line_with_ending.len();
            continue;
        };
        if prefix.len() != 1 || !prefix.as_bytes()[0].is_ascii_alphanumeric() {
            offset += line_with_ending.len();
            continue;
        }
        let yaml = rest[..offset].trim_end_matches('\n');
        if deserialize_frontmatter_yaml(yaml).is_err() {
            offset += line_with_ending.len();
            continue;
        }

        let prefix_start = "---\n".len() + offset;
        let mut repaired = content.to_string();
        repaired.replace_range(prefix_start..prefix_start + prefix.len(), "");
        if parse(&repaired).is_ok() {
            return Some(repaired);
        }
        offset += line_with_ending.len();
    }
    None
}

/// Outcome of a startup-tolerant frontmatter parse: the supervisor must never
/// silently fail to open on malformed frontmatter — it either basic-repairs the
/// YAML or surfaces a clear, user-facing message.
#[derive(Debug)]
pub enum StartupFrontmatter {
    /// Parsed cleanly (or no frontmatter block present).
    Ok(Frontmatter),
    /// Parsed after a basic repair; `note` explains what was fixed so the caller
    /// can persist the repaired document and/or inform the operator.
    Repaired {
        frontmatter: Frontmatter,
        repaired_yaml: String,
        note: String,
    },
    /// Not repairable — carries the user-facing message to surface to the operator
    /// (via pane/editor) instead of a silent no-open.
    Unrepairable { message: String },
}

/// Parse frontmatter tolerantly for startup: clean parse → `Ok`; a
/// basic-repairable formatting slip → `Repaired`; otherwise → `Unrepairable` with
/// the user-facing [`contextualize_parse_error`] message.
pub fn parse_for_startup(file_display: &str, content: &str) -> StartupFrontmatter {
    match parse(content) {
        Ok((fm, _)) => StartupFrontmatter::Ok(fm),
        Err(err) => {
            let Some(yaml) = raw_frontmatter_yaml(content) else {
                // No parseable block boundary at all — surface the message.
                return StartupFrontmatter::Unrepairable {
                    message: contextualize_parse_error(file_display, err).to_string(),
                };
            };
            match repair_frontmatter_yaml(yaml) {
                Some(repaired_yaml) => match deserialize_frontmatter_yaml(&repaired_yaml) {
                    Ok(mut fm) => {
                        normalize_queue_control(&mut fm);
                        select_active_prompt_presets(&mut fm);
                        StartupFrontmatter::Repaired {
                            frontmatter: fm,
                            repaired_yaml,
                            note:
                                "repaired malformed frontmatter (tabs/stray fence) before startup"
                                    .to_string(),
                        }
                    }
                    Err(err2) => StartupFrontmatter::Unrepairable {
                        message: contextualize_parse_error(file_display, err2.into()).to_string(),
                    },
                },
                None => StartupFrontmatter::Unrepairable {
                    message: contextualize_parse_error(file_display, err).to_string(),
                },
            }
        }
    }
}

/// Wrap a frontmatter parse failure with the target document display string
/// and a repair hint.
pub fn contextualize_parse_error(file_display: &str, err: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "invalid YAML frontmatter in {}: {}\n\nFix the frontmatter between the opening and closing --- markers, then rerun the command. For an `agent_doc_write: crdt` document, frontmatter is read from CRDT state, so after fixing the file run `agent-doc reset {} --from-current --preserve-session` to rebuild that state from the visible markdown (add `--force-disk` when no editor has the document open).",
        file_display,
        err,
        file_display
    )
}

/// Pure SSH-resolver context for [`parse_with_ssh_resolver`] / [`ensure_session_with_ssh_resolver`].
///
/// Callers in the orchestration layer pre-compute the project config + canonical
/// relative path before invoking the pure parse path, so this module never has
/// to touch `std::fs::canonicalize` or walk the project root from a `&Path`.
pub struct SshResolverContext<'a> {
    /// Resolved project config (already loaded from `.agent-doc/config.toml`).
    pub project: &'a crate::project_config::ProjectConfig,
    /// Path of the document relative to the project root, forward-slashed
    /// (e.g. `tasks/agent-doc/plan.md`). Empty string when no project root.
    pub doc_relative: &'a str,
    /// Display string for the document path — used only for error messages.
    pub file_display: &'a str,
}

/// Parse frontmatter using a pre-resolved SSH-defaults context.
///
/// Pure: no `&Path`, no `std::fs`. The file-based `parse_for_file` wrapper
/// in `agent_doc::frontmatter_io` resolves the context and delegates here.
pub fn parse_with_ssh_resolver<'a>(
    content: &'a str,
    ctx: &SshResolverContext<'_>,
) -> Result<(Frontmatter, &'a str)> {
    let Some((yaml, body)) = split_frontmatter(content)? else {
        let mut fm = Frontmatter::default();
        apply_required_ssh_defaults(&mut fm, ctx)?;
        return Ok((fm, content));
    };
    match serde_yaml::from_str(yaml) {
        Ok(mut fm) => {
            normalize_queue_control(&mut fm);
            select_active_prompt_presets(&mut fm);
            apply_required_ssh_defaults(&mut fm, ctx)?;
            Ok((fm, body))
        }
        Err(err) => Err(contextualize_yaml_parse_error(ctx.file_display, yaml, err)),
    }
}

/// Ensure a session id using a pre-resolved SSH-defaults context.
pub fn ensure_session_with_ssh_resolver(
    content: &str,
    ctx: &SshResolverContext<'_>,
) -> Result<(String, String)> {
    let (mut fm, body) = parse_with_ssh_resolver(content, ctx)?;
    if let Some(existing) = fm.session.clone() {
        return Ok((content.to_string(), existing));
    }
    let session_id = Uuid::new_v4().to_string();
    fm.session = Some(session_id.clone());
    let updated = write_preserving(content, &fm, body)?;
    Ok((updated, session_id))
}

/// Write frontmatter back into a document, preserving the body.
///
/// `#writer-emits-deprecated-queue-active-false`: emit the canonical `queue:`
/// control, never the deprecated `queue_active:` line — regardless of which path
/// set the queue state. Any caller that set `queue_active` directly (then called
/// `write()`) has it folded onto `queue` here, and a `queue_active` carried over
/// from a parse (where `normalize_queue_control` mirrors `queue:` onto it) is
/// dropped so it is not double-emitted alongside the canonical key. Readers still
/// resolve both forms (`normalize_queue_control` folds `queue:` back onto
/// `queue_active` on parse), and a doc with no queue state writes neither.
pub fn write(fm: &Frontmatter, body: &str) -> Result<String> {
    let fm = canonical_for_write(fm);
    let yaml = fence_safe_yaml(serde_yaml::to_string(fm.as_ref())?, fm.as_ref());
    Ok(format!("---\n{}---\n{}", yaml, body))
}

/// The YAML region `parse` will read back from `---\n{yaml}---\n`: the closing
/// fence is found at the `\n---` that ends the last line, so the region stops
/// BEFORE that final line break.
fn region_as_parsed(yaml: &str) -> &str {
    yaml.strip_suffix('\n').unwrap_or(yaml)
}

/// Whether `yaml`, read back the way `parse` reads it, records exactly `fm`.
fn yaml_reads_back_as(yaml: &str, fm: &Frontmatter) -> bool {
    let Ok(parsed) = deserialize_frontmatter_yaml(region_as_parsed(yaml)) else {
        return false;
    };
    matches!(
        (serde_yaml::to_value(&parsed), serde_yaml::to_value(fm)),
        (Ok(read), Ok(written)) if read == written
    )
}

/// `#netadv7` fuzz crasher: a value ending in a line break (a multi-line prompt
/// preset) serialises as a `|` block scalar whose final line break is the one
/// `parse` strips with the closing fence, so the value lost its trailing `\n`
/// on every write → parse cycle that left it as the last key. A blank line
/// before the fence keeps the block's final line break inside the region. It
/// is only added when needed, so ordinary documents are byte-identical.
fn fence_safe_yaml(yaml: String, fm: &Frontmatter) -> String {
    if yaml_reads_back_as(&yaml, fm) {
        yaml
    } else {
        format!("{yaml}\n")
    }
}

/// Fold the deprecated `queue_active` flag onto the canonical `queue` control
/// before serialisation. Shared by [`write`] and [`write_preserving`] so both
/// write paths emit the same canonical key set.
fn canonical_for_write(fm: &Frontmatter) -> std::borrow::Cow<'_, Frontmatter> {
    if fm.queue_active.is_none() {
        return std::borrow::Cow::Borrowed(fm);
    }
    // `#netadv7` fuzz crasher: a `queue:` value that is not a control
    // (`queue: e`, or one being typed) does not win at parse time —
    // `normalize_queue_control` leaves the legacy flag in force. Dropping the
    // flag here therefore changed the queue state on the next read. Keep both
    // keys until `queue:` holds a real control; never rewrite the operator's
    // `queue:` text.
    if fm
        .queue
        .as_deref()
        .is_some_and(|raw| QueueControl::parse(raw).is_none())
    {
        return std::borrow::Cow::Borrowed(fm);
    }
    let mut canonical = fm.clone();
    // `#queuestopremove`: an inactive legacy flag writes no control at all.
    if canonical.queue.is_none() && fm.queue_active == Some(true) {
        canonical.queue = Some("start".to_string());
    }
    canonical.queue_active = None;
    std::borrow::Cow::Owned(canonical)
}

/// `#presetnullblank`: write frontmatter back into a document while preserving
/// the ORIGINAL BYTES of every top-level key whose value did not change.
///
/// [`write`] re-serialises the whole `Frontmatter` struct, so a cycle that only
/// touched (say) `agent_doc_pipeline` still rewrote every other line: quoting was
/// normalised (`agent: 'claude'` → `agent: claude`) and a key the operator had
/// typed without a value yet (`'#k':`) came back as `'#k': null`. Same YAML
/// document, different bytes — agent-doc was editing lines the operator is
/// mid-keystroke on, which is how a half-typed preset gets clobbered.
///
/// This path diffs the parsed old mapping against the newly serialised one
/// key-by-key:
/// - value unchanged → the original block's bytes are emitted verbatim (quoting,
///   a bare `key:` with no value, comments, and indentation all survive);
/// - value changed → only that key's block is re-rendered, in place;
/// - key gone from the new mapping → its block is dropped (same as [`write`],
///   which is how deprecated keys like `queue_active` are retired);
/// - key new → rendered and appended before the closing fence.
///
/// It is deliberately conservative: anything it cannot account for byte-for-byte
/// (no frontmatter region, unparseable YAML, duplicate top-level keys, a block
/// whose own bytes do not round-trip to the parsed value) falls back to [`write`].
/// Note the trap recorded with the bug: dropping null-valued keys at parse time
/// is NOT the fix — `write()` would then delete the operator's half-typed line,
/// which is the same data loss wearing a different hat.
pub fn write_preserving(original: &str, fm: &Frontmatter, body: &str) -> Result<String> {
    match preserved_frontmatter_yaml(original, fm) {
        Some(yaml) => Ok(format!("---\n{}---\n{}", yaml, body)),
        None => {
            let written = write(fm, body)?;
            Ok(match original_macro_spelling(original) {
                Some(spelling) if spelling != MACROS_KEY => {
                    respell_macros_key(&written, spelling).unwrap_or(written)
                }
                _ => written,
            })
        }
    }
}

/// The earliest [`MACRO_MAP_SPELLINGS`] entry the original frontmatter region
/// spells as a top-level key, read line by line so it works on a region that no
/// longer parses.
fn original_macro_spelling(original: &str) -> Option<&'static str> {
    let (yaml, _) = split_frontmatter(original).ok()??;
    let blocks = key_block_text(yaml);
    MACRO_MAP_SPELLINGS
        .into_iter()
        .find(|spelling| blocks.iter().any(|b| b.key.as_deref() == Some(*spelling)))
}

/// `#presetsalias`: rename the full re-serialisation's top-level `macros:` line
/// to the operator's spelling. Only the column-0 key line is touched (block
/// scalars are indented, so no value line can match). Returns `None` when the
/// written document has no such line or the respelled text reads back
/// differently.
fn respell_macros_key(written: &str, spelling: &str) -> Option<String> {
    let (yaml, body) = split_frontmatter(written).ok()??;
    let mut region = String::with_capacity(yaml.len() + spelling.len());
    let mut renamed = false;
    for line in yaml.split_inclusive('\n') {
        if !renamed && let Some(tail) = line.strip_prefix("macros:") {
            region.push_str(spelling);
            region.push(':');
            region.push_str(tail);
            renamed = true;
        } else {
            region.push_str(line);
        }
    }
    if !renamed {
        return None;
    }
    let (expected, _) = parse(written).ok()?;
    let respelled = format!("---\n{region}\n---\n{body}");
    let (read, read_body) = parse(&respelled).ok()?;
    (read_body == body
        && serde_yaml::to_value(&read).ok()? == serde_yaml::to_value(&expected).ok()?)
    .then_some(respelled)
}

/// One top-level region of a raw frontmatter block: a `key:` line plus every
/// continuation line under it (indented children, comments, blank lines), or a
/// keyless preamble of comments/blank lines before the first key.
struct FrontmatterBlock {
    key: Option<String>,
    text: String,
}

/// Render the preserved YAML region (without `---` fences), or `None` when the
/// original cannot be preserved byte-precisely and the caller should fall back
/// to full re-serialisation.
fn preserved_frontmatter_yaml(original: &str, fm: &Frontmatter) -> Option<String> {
    // `#netadv7` fuzz crasher: this used `raw_frontmatter_yaml`, whose splitter
    // disagrees with `parse` on an EMPTY block (`---\n---\n`, which clearing the
    // last key legitimately leaves). `raw_frontmatter_yaml` skipped the empty
    // block and ran to the next `\n---` in the BODY (any markdown rule line), so
    // the body up to that rule was re-emitted as frontmatter AND kept as body.
    // Split with the same function `parse` uses, so the region this rewrites is
    // exactly the region `parse` read `fm` from.
    let (old_yaml, _) = split_frontmatter(original).ok()??;
    if has_non_lf_yaml_line_break(old_yaml) {
        return None;
    }
    let canonical = canonical_for_write(fm);
    let mut new_map = match serde_yaml::to_value(canonical.as_ref()).ok()? {
        serde_yaml::Value::Mapping(m) => m,
        _ => return None,
    };
    let (blocks, old_map) = match serde_yaml::from_str::<serde_yaml::Value>(old_yaml) {
        Ok(serde_yaml::Value::Mapping(m)) => (split_top_level_key_blocks(old_yaml, &m)?, m),
        Ok(serde_yaml::Value::Null) => {
            let m = serde_yaml::Mapping::new();
            (split_top_level_key_blocks(old_yaml, &m)?, m)
        }
        Ok(_) => return None,
        // `#presetrevert`: the region does not parse as a YAML value, typically
        // a key repeated mid-edit inside a nested map (an operator copying a
        // `prompt_presets` line to rename it). The typed parse still read it, so
        // compare each key's typed value before and after the write instead: a
        // key the writer did not change keeps the operator's bytes, unparsable
        // or not. Re-serialising here dropped the pasted line and every other
        // preset's quotes in the middle of the operator's edit.
        Err(_) => {
            let (parsed, _) = parse(original).ok()?;
            let old_map = match serde_yaml::to_value(&parsed).ok()? {
                serde_yaml::Value::Mapping(m) => m,
                _ => return None,
            };
            (split_unparsed_key_blocks(old_yaml)?, old_map)
        }
    };

    let keep_verbatim = macro_key_spelling(original, &blocks, fm, &mut new_map)?;

    let mut out: Vec<String> = Vec::with_capacity(blocks.len() + new_map.len());
    let mut emitted: Vec<String> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let Some(key) = block.key.clone() else {
            out.push(block.text);
            continue;
        };
        if keep_verbatim.contains(&key) {
            out.push(block.text);
            emitted.push(key);
            continue;
        }
        let key_value = serde_yaml::Value::String(key.clone());
        match new_map.get(&key_value) {
            // Unchanged — keep the operator's bytes exactly as typed.
            Some(new_v) if old_map.get(&key_value) == Some(new_v) => out.push(block.text),
            // Changed — re-render just this key, in place.
            Some(new_v) => out.push(render_frontmatter_key(&key, new_v)?),
            // Retired — drop the block (matches `write`'s key set).
            None => {}
        }
        emitted.push(key);
    }
    for (key, value) in &new_map {
        let key_str = key.as_str()?;
        if emitted.iter().any(|k| k == key_str) {
            continue;
        }
        out.push(render_frontmatter_key(key_str, value)?);
    }
    let preserved = if out.is_empty() {
        String::new()
    } else {
        format!("{}\n", out.join("\n"))
    };
    // `#netadv7`: the byte-preserving splice is only trusted when it re-parses
    // to exactly what `write` would have recorded. Anything else (a key block
    // boundary the line splitter misread) falls back to full re-serialisation,
    // which is always self-consistent.
    yaml_reads_back_as(&preserved, canonical.as_ref()).then_some(preserved)
}

/// `#netadv7` fuzz crasher: YAML (libyaml, YAML 1.1) breaks lines on a bare
/// `\r`, NEL, LS and PS as well as `\n`, but the key-block splitter here works
/// on `\n` lines. A value holding a bare `\r` (`agent: e\rs:`) hid the `agent`
/// key from the splitter, which then appended a second `agent:` block and made
/// the document unparsable (`duplicate field agent`). Such a region cannot be
/// preserved byte-for-byte by a `\n` splitter, so it is re-serialised instead.
fn has_non_lf_yaml_line_break(yaml: &str) -> bool {
    let bytes = yaml.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(index, byte)| *byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'))
        || yaml.contains(['\u{85}', '\u{2028}', '\u{2029}'])
}

/// `#presetsalias`: keep the operator's spelling of the macro map's key.
///
/// The typed [`Frontmatter`] always serialises the map as `macros`, so without
/// this a document written with `prompt_presets:` or `presets:` would have that
/// block dropped as "retired" and a `macros:` copy appended on the first
/// unrelated write. Acts only when the original spells the map with an alias
/// (any spelling but a lone `macros:`):
/// - map unchanged by the write → every spelled block keeps its original bytes;
///   the returned keys are emitted verbatim;
/// - map changed → the new map is written under the earliest spelling present
///   in [`MACRO_MAP_SPELLINGS`] order, in place, and any other spelled block is
///   retired (one key, no ambiguity).
///
/// A map written where the original spells none is written as `macros:`.
/// Returns `None` (fall back to [`write`]) when the original no longer parses.
fn macro_key_spelling(
    original: &str,
    blocks: &[FrontmatterBlock],
    fm: &Frontmatter,
    new_map: &mut serde_yaml::Mapping,
) -> Option<Vec<String>> {
    let spelled: Vec<&str> = MACRO_MAP_SPELLINGS
        .into_iter()
        .filter(|name| blocks.iter().any(|b| b.key.as_deref() == Some(*name)))
        .collect();
    if spelled.is_empty() || spelled == [MACROS_KEY] {
        return Some(Vec::new());
    }
    let canonical_key = serde_yaml::Value::from(MACROS_KEY);
    let (old_fm, _) = parse(original).ok()?;
    if old_fm.prompt_presets == fm.prompt_presets {
        new_map.remove(&canonical_key);
        return Some(spelled.into_iter().map(str::to_string).collect());
    }
    if let Some(value) = new_map.remove(&canonical_key) {
        new_map.insert(serde_yaml::Value::from(spelled[0]), value);
    }
    Some(Vec::new())
}

/// Serialise a single `key: value` pair as YAML lines (no trailing newline).
fn render_frontmatter_key(key: &str, value: &serde_yaml::Value) -> Option<String> {
    let mut single = serde_yaml::Mapping::new();
    single.insert(serde_yaml::Value::String(key.to_string()), value.clone());
    let rendered = serde_yaml::to_string(&serde_yaml::Value::Mapping(single)).ok()?;
    Some(rendered.trim_end_matches('\n').to_string())
}

/// Split a raw frontmatter YAML region into per-top-level-key byte blocks.
///
/// Returns `None` — meaning "cannot preserve, re-serialise instead" — when a
/// top-level key repeats, when a block's own bytes do not round-trip to the value
/// the whole region parsed to (a multi-line flow collection starting at column 0,
/// say), or when the keyless preamble carries data rather than comments.
fn split_top_level_key_blocks(
    yaml: &str,
    old_map: &serde_yaml::Mapping,
) -> Option<Vec<FrontmatterBlock>> {
    let blocks = key_block_text(yaml);

    let last = blocks.len().saturating_sub(1);
    let mut seen: Vec<&str> = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.iter().enumerate() {
        // Every block but the last is followed by a newline inside the region.
        // Block scalars clip differently with and without it, so parse the block
        // exactly as the region presents it.
        let source = if index == last {
            block.text.clone()
        } else {
            format!("{}\n", block.text)
        };
        let Some(key) = block.key.as_deref() else {
            // Preamble must be comments/blank only — never data.
            if !block.text.trim().is_empty()
                && !matches!(
                    serde_yaml::from_str::<serde_yaml::Value>(&source).ok()?,
                    serde_yaml::Value::Null
                )
            {
                return None;
            }
            continue;
        };
        if seen.contains(&key) {
            return None;
        }
        seen.push(key);
        let parsed = match serde_yaml::from_str::<serde_yaml::Value>(&source).ok()? {
            serde_yaml::Value::Mapping(m) => m,
            _ => return None,
        };
        if parsed.len() != 1 {
            return None;
        }
        let (parsed_key, parsed_value) = parsed.into_iter().next()?;
        if parsed_key.as_str() != Some(key) {
            return None;
        }
        if old_map.get(&parsed_key) != Some(&parsed_value) {
            return None;
        }
    }
    Some(blocks)
}

/// Split a raw frontmatter YAML region into per-top-level-key text blocks,
/// without validating them.
fn key_block_text(yaml: &str) -> Vec<FrontmatterBlock> {
    let mut blocks: Vec<FrontmatterBlock> = Vec::new();
    let mut current: Option<FrontmatterBlock> = None;
    for line in yaml.split('\n') {
        match top_level_key(line) {
            Some(key) => {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                current = Some(FrontmatterBlock {
                    key: Some(key),
                    text: line.to_string(),
                });
            }
            None => match current.as_mut() {
                Some(block) => {
                    block.text.push('\n');
                    block.text.push_str(line);
                }
                None => {
                    current = Some(FrontmatterBlock {
                        key: None,
                        text: line.to_string(),
                    });
                }
            },
        }
    }
    if let Some(block) = current.take() {
        blocks.push(block);
    }
    blocks
}

/// `#presetrevert`: split a region that does not parse as one YAML value.
///
/// Only the block boundaries are trusted: every top-level key must be unique
/// (a repeated TOP-level key cannot be attributed safely) and the keyless
/// preamble must be comments or blank lines.
fn split_unparsed_key_blocks(yaml: &str) -> Option<Vec<FrontmatterBlock>> {
    let blocks = key_block_text(yaml);
    let mut seen: Vec<&str> = Vec::with_capacity(blocks.len());
    for block in &blocks {
        match block.key.as_deref() {
            Some(key) => {
                if seen.contains(&key) {
                    return None;
                }
                seen.push(key);
            }
            None => {
                if block
                    .text
                    .lines()
                    .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
                {
                    return None;
                }
            }
        }
    }
    Some(blocks)
}

/// Identify a line that opens a top-level frontmatter key, returning its name.
///
/// Column-0, non-comment, non-sequence lines are offered to the YAML parser
/// rather than pattern-matched, so quoted keys (`'#k':`), keys with `:` in the
/// value, and block-scalar headers are all classified correctly.
fn top_level_key(line: &str) -> Option<String> {
    let first = line.as_bytes().first()?;
    if matches!(first, b' ' | b'\t' | b'#' | b'-') {
        return None;
    }
    let parsed = match serde_yaml::from_str::<serde_yaml::Value>(line).ok()? {
        serde_yaml::Value::Mapping(m) => m,
        _ => return None,
    };
    if parsed.len() != 1 {
        return None;
    }
    let (key, _) = parsed.into_iter().next()?;
    key.as_str().map(|s| s.to_string())
}

/// Update the session ID in a document string. Creates frontmatter if missing.
pub fn set_session_id(content: &str, session_id: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    fm.session = Some(session_id.to_string());
    write_preserving(content, &fm, body)
}

/// Update the resume (agent conversation) ID in a document string.
pub fn set_resume_id(content: &str, resume_id: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    let harness = fm.active_resume_harness();
    fm.set_resume_for_harness(harness, resume_id);
    write_preserving(content, &fm, body)
}

/// Update one harness's resume id while preserving the other harness entries.
pub fn set_resume_id_for_harness(content: &str, harness: &str, resume_id: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    fm.set_resume_for_harness(harness, resume_id);
    write_preserving(content, &fm, body)
}

/// Update the live finalize-pipeline tracker in a document's frontmatter,
/// preserving every other field and the body (`#fm-run-id-step`).
///
/// Each `Some` argument overwrites that field; each `None` leaves the existing
/// value untouched. Use [`clear_pipeline_state`] to drop the whole
/// `agent_doc_pipeline:` block at a terminal cycle phase.
pub fn set_pipeline_state(
    content: &str,
    run_id: Option<&str>,
    step: Option<&str>,
    turn_id: Option<&str>,
    queue_task_id: Option<&str>,
) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    if let Some(v) = run_id {
        fm.pipeline.run_id = Some(v.to_string());
    }
    if let Some(v) = step {
        fm.pipeline.step = Some(v.to_string());
    }
    if let Some(v) = turn_id {
        fm.pipeline.turn_id = Some(v.to_string());
    }
    if let Some(v) = queue_task_id {
        fm.pipeline.queue_task_id = Some(v.to_string());
    }
    write_preserving(content, &fm, body)
}

/// Drop the live finalize-pipeline tracker from a document's frontmatter,
/// preserving every other field and the body (`#fm-run-id-step`).
///
/// Called at a terminal cycle phase so a drained cycle leaves no stale
/// `agent_doc_pipeline:` block behind. No-op when the block is already absent.
pub fn clear_pipeline_state(content: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    fm.pipeline = AgentDocPipeline::default();
    write_preserving(content, &fm, body)
}

/// `#queue-active-deprecated-line-stuck`: byte-precise removal of the deprecated
/// top-level `queue_active:` line from the leading `--- ... ---` frontmatter
/// region, but ONLY when the canonical `queue:` control is also present (so the
/// queue state is never lost). Every other byte is preserved verbatim.
///
/// This is the migration counterpart to [`merge_queue_state`]/[`write`], which
/// drop `queue_active` when they re-serialize. Those never fire on a doc whose
/// hot path preserves frontmatter byte-precisely, and the diff layer classifies
/// any `queue_active:` line as managed state (so its removal reads as a no-op and
/// is never committed) — leaving a legacy `queue_active: true|false` line stuck
/// in the file forever. Preflight repair calls this once to drop it directly on
/// disk + snapshot so the canonical `queue:` becomes the sole queue control.
/// Returns the input unchanged when there is no leading frontmatter region, no
/// `queue:` line, or no deprecated `queue_active:` line.
pub fn strip_deprecated_queue_active_line(content: &str) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return content.to_string();
    }
    let Some(close_idx) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| l.trim_end() == "---")
        .map(|(i, _)| i)
    else {
        return content.to_string();
    };
    let fm_lines = &lines[1..close_idx];
    let has_canonical_queue = fm_lines
        .iter()
        .any(|l| l.trim_start().starts_with("queue:"));
    let has_deprecated = fm_lines
        .iter()
        .any(|l| l.trim_start().starts_with("queue_active:"));
    if !has_canonical_queue || !has_deprecated {
        return content.to_string();
    }
    let out: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(i, line)| {
            // Only drop the deprecated line inside the frontmatter region.
            !(*i > 0 && *i < close_idx && line.trim_start().starts_with("queue_active:"))
        })
        .map(|(_, line)| *line)
        .collect();
    out.join("\n")
}

/// #22a8 (Phase 5b write-side): byte-precise removal of the `agent_doc_pipeline:`
/// block (its key line plus indented children) from the leading `--- ... ---`
/// frontmatter region. Every other byte is preserved verbatim — unlike
/// [`clear_pipeline_state`], this never re-serializes the rest of the
/// frontmatter, so it cannot reorder or reformat other fields. Returns the input
/// unchanged when there is no leading frontmatter region or no block.
pub fn strip_pipeline_block_lines(content: &str) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return content.to_string();
    }
    let Some(close_idx) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| l.trim_end() == "---")
        .map(|(i, _)| i)
    else {
        return content.to_string();
    };
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut skipping = false;
    for (i, line) in lines.iter().enumerate() {
        if i == 0 || i >= close_idx {
            skipping = false;
            out.push(line);
            continue;
        }
        if skipping {
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            skipping = false;
        }
        if line.trim_start().starts_with("agent_doc_pipeline:") {
            skipping = true;
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

/// #22a8 (Phase 5b write-side): byte-precise mirror of the `agent_doc_pipeline:`
/// block into a document's frontmatter. Removes any existing block, then — when
/// `pipeline` is non-empty — renders a fresh block (via the struct's canonical
/// serializer, so `#`-prefixed ids are correctly quoted) and splices it in just
/// before the closing `---`. All other frontmatter bytes are preserved, so the
/// diff layer's matching strip cancels the write to `no_changes`. Clears the
/// block (leaving nothing behind) when `pipeline.is_empty()`.
pub fn splice_pipeline_block(content: &str, pipeline: &AgentDocPipeline) -> Result<String> {
    let stripped = strip_pipeline_block_lines(content);
    if pipeline.is_empty() {
        return Ok(stripped);
    }
    #[derive(serde::Serialize)]
    struct Wrap<'a> {
        agent_doc_pipeline: &'a AgentDocPipeline,
    }
    let rendered = serde_yaml::to_string(&Wrap {
        agent_doc_pipeline: pipeline,
    })
    .map_err(|e| anyhow::anyhow!("serialize agent_doc_pipeline block: {e}"))?;
    let block_lines: Vec<&str> = rendered.trim_end_matches('\n').split('\n').collect();

    let lines: Vec<&str> = stripped.split('\n').collect();
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return Ok(stripped);
    }
    let Some(close_idx) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| l.trim_end() == "---")
        .map(|(i, _)| i)
    else {
        return Ok(stripped);
    };
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + block_lines.len());
    for (i, line) in lines.iter().enumerate() {
        if i == close_idx {
            for bl in &block_lines {
                out.push((*bl).to_string());
            }
        }
        out.push((*line).to_string());
    }
    Ok(out.join("\n"))
}

/// Set both agent_doc_format and agent_doc_write, clearing deprecated agent_doc_mode.
pub fn set_format_and_write(
    content: &str,
    format: AgentDocFormat,
    write_mode: AgentDocWrite,
) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    fm.format = Some(format);
    fm.write_mode = Some(write_mode);
    fm.mode = None;
    write_preserving(content, &fm, body)
}

/// Merge YAML key/value pairs into a document's frontmatter.
///
/// Takes a YAML string of fields to merge (additive — never removes keys).
/// Only known frontmatter fields are applied; unknown keys are ignored.
/// Returns the updated document content.
pub fn merge_fields(content: &str, yaml_fields: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    let patch: serde_yaml::Value = serde_yaml::from_str(yaml_fields)
        .unwrap_or(serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    let mapping = patch
        .as_mapping()
        .unwrap_or(&serde_yaml::Mapping::new())
        .clone();

    for (key, value) in &mapping {
        let key_str = key.as_str().unwrap_or("");
        let val_str = || value.as_str().map(|s| s.to_string());
        match key_str {
            "agent_doc_session" | "session" => fm.session = val_str(),
            "resume" => fm.resume = serde_yaml::from_value(value.clone()).ok(),
            "agent" => fm.agent = val_str(),
            "model" => fm.model = val_str(),
            "claude_model" => fm.claude_model = val_str(),
            "codex_model" => fm.codex_model = val_str(),
            "opencode_model" => fm.opencode_model = val_str(),
            "subagent_model" => fm.subagent_model = val_str(),
            "subagent_effort" => fm.subagent_effort = val_str(),
            "subagent_agent" => fm.subagent_agent = val_str(),
            "branch" => fm.branch = val_str(),
            "tmux_session" => fm.tmux_session = val_str(),
            "agent_doc_mode" | "mode" | "response_mode" => fm.mode = val_str(),
            "agent_doc_format" => {
                if let Some(s) = value.as_str()
                    && let Ok(f) = serde_yaml::from_str::<AgentDocFormat>(&format!("\"{}\"", s))
                {
                    fm.format = Some(f);
                }
            }
            "agent_doc_write" => {
                if let Some(s) = value.as_str()
                    && let Ok(w) = serde_yaml::from_str::<AgentDocWrite>(&format!("\"{}\"", s))
                {
                    fm.write_mode = Some(w);
                }
            }
            "pending_capture_guard" => {
                if let Some(s) = value.as_str()
                    && let Ok(mode) =
                        serde_yaml::from_str::<PendingCaptureGuardMode>(&format!("\"{}\"", s))
                {
                    fm.pending_capture_guard = Some(mode);
                }
            }
            "pending_done_guard" => {
                if let Some(s) = value.as_str()
                    && let Ok(mode) =
                        serde_yaml::from_str::<PendingCaptureGuardMode>(&format!("\"{}\"", s))
                {
                    fm.pending_done_guard = Some(mode);
                }
            }
            "review_done_guard" => {
                if let Some(s) = value.as_str()
                    && let Ok(mode) =
                        serde_yaml::from_str::<PendingCaptureGuardMode>(&format!("\"{}\"", s))
                {
                    fm.review_done_guard = Some(mode);
                }
            }
            "auto_done" => {
                if let Some(enabled) = value.as_bool() {
                    fm.auto_done = Some(enabled);
                }
            }
            // `#presetsalias`: a patch may spell the map any way.
            "macros" | "prompt_presets" | "presets" => {
                // `#presetnullblank`: parse through `PromptPresets` so a key the
                // operator has declared but not yet given a value stays a null and
                // is written back as one. Coercing it to `""` here is what made the
                // next write emit an agent-authored empty value over the one they
                // were still typing.
                if let Ok(presets) = serde_yaml::from_value::<PromptPresets>(value.clone()) {
                    fm.prompt_presets = presets;
                }
            }
            "agent_doc_free_text_execution" | "free_text_execution" => {
                if let Some(s) = value.as_str()
                    && let Ok(mode) =
                        serde_yaml::from_str::<FreeTextExecutionMode>(&format!("\"{}\"", s))
                {
                    fm.free_text_execution = Some(mode);
                }
            }
            "agent_args" => fm.agent_args = val_str(),
            "claude_args" => fm.claude_args = val_str(),
            "codex_args" => fm.codex_args = val_str(),
            "opencode_args" => fm.opencode_args = val_str(),
            "codex_network_access" => {
                if let Some(s) = value.as_str()
                    && let Ok(mode) =
                        serde_yaml::from_str::<CodexNetworkAccess>(&format!("\"{}\"", s))
                {
                    fm.codex_network_access = Some(mode);
                }
            }
            "required_ssh_targets" => {
                if let Ok(targets) = serde_yaml::from_value::<Vec<String>>(value.clone()) {
                    fm.required_ssh_targets = targets;
                }
            }
            "required_ssh_profile" => fm.required_ssh_profile = val_str(),
            "managed_proof" => {
                if let Some(enabled) = value.as_bool() {
                    fm.managed_proof = Some(enabled);
                }
            }
            "queue" => {
                fm.queue = val_str();
                normalize_queue_control(&mut fm);
            }
            "queue_active" => {
                fm.queue_active = value.as_bool();
            }
            "agent_doc_collaboration" => {
                if let Some(s) = value.as_str()
                    && let Ok(mode) =
                        serde_yaml::from_str::<CollaborationMode>(&format!("\"{}\"", s))
                {
                    fm.collaboration = Some(mode);
                }
            }
            "agent_doc_security_review" => fm.security_review = val_str(),
            _ => {
                eprintln!("[frontmatter] ignoring unknown patch field: {}", key_str);
            }
        }
    }

    write_preserving(content, &fm, body)
}

/// Persist the canonical `queue:` activation control (`#queue-state-unify`
/// phase 4), clearing the deprecated `queue_active:` line so `queue:` is the
/// single written source of truth.
///
/// `active` keeps an already-running control, materializes the default `go` on
/// a queue with none, and lifts a `pause` to `start` (an explicit activation is
/// the operator's go-ahead). `!active` — a drain or halt — clears the control
/// (`#queuestopremove`): the binary never writes a `stop`, so a head added
/// later simply runs. An operator `pause` survives (`#queueeditgo`). A hold
/// the binary itself must persist goes through [`merge_queue_hold`].
pub fn merge_queue_state(content: &str, active: bool) -> Result<String> {
    if !active {
        return clear_queue_control(content);
    }
    let (mut fm, body) = parse(content)?;
    // `#queuegodefault`: activating a queue that carries no `queue:` control
    // materializes its default `go`, never `start` — `start` would silently
    // downgrade it to a first-head-only drain.
    let default_go = fm.queue.is_none() && fm.queue_active.is_none();
    // `#queuegokeep`: activating an already-active control keeps it. Rewriting
    // `go` as `start` downgraded the in-session drain to the supervisor-scoped
    // first-head trigger.
    let already_active = fm
        .queue
        .as_deref()
        .and_then(QueueControl::parse)
        .is_some_and(QueueControl::is_active);
    if !already_active {
        fm.queue = Some(if default_go { "go" } else { "start" }.to_string());
    }
    fm.queue_active = None;
    write_preserving(content, &fm, body)
}

/// `#queuestopretire` / `#queuestopremove`: a drain or halt removes the queue
/// control. A queue with no control is in its default `go` mode
/// (`#queuegodefault`), and an empty queue has nothing to run, so the cleared
/// state is idle until a head is added — and then it simply runs. An operator
/// `pause` is kept (`#queueeditgo`).
pub fn clear_queue_control(content: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    if fm.queue.as_deref().and_then(QueueControl::parse) == Some(QueueControl::Pause) {
        fm.queue_active = None;
        return write_preserving(content, &fm, body);
    }
    fm.queue = None;
    fm.queue_active = None;
    write_preserving(content, &fm, body)
}

/// `#queuestopremove`: persist the one visible hold, `queue: pause`.
///
/// Only for a hold the binary must keep across cycles because no later state
/// edge would otherwise stop the drain: an operator stop fence it consumed, a
/// wedged owner pane, an operator command preempting an active drain. The
/// operator lifts it by deleting the line or writing `go`.
pub fn merge_queue_hold(content: &str) -> Result<String> {
    merge_queue_control(content, "pause")
}

/// Lift a hold back to the default `go`: remove the `queue:` control even when
/// it is `pause`. Only the binary's own [`merge_queue_hold`] owner may call
/// this (an operator command preemption resuming).
pub fn lift_queue_hold(content: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    fm.queue = None;
    fm.queue_active = None;
    write_preserving(content, &fm, body)
}

/// Persist an explicit canonical `queue:` control value, clearing the deprecated
/// `queue_active:` line so the queue marker/frontmatter binding has one written
/// frontmatter source.
pub fn merge_queue_control(content: &str, control: &str) -> Result<String> {
    let normalized = match control.trim().to_ascii_lowercase().as_str() {
        "go" => "go",
        "start" => "start",
        "pause" => "pause",
        "stop" => anyhow::bail!(
            "`queue: stop` was removed (#queuestopremove): a drained queue clears its control; hold a queue with `pause`"
        ),
        other => anyhow::bail!("unsupported queue control `{other}`"),
    };
    let (mut fm, body) = parse(content)?;
    fm.queue = Some(normalized.to_string());
    fm.queue_active = None;
    write_preserving(content, &fm, body)
}

/// Update the tmux_session name in a document string.
///
/// **Deprecated.** `tmux_session` in frontmatter is deprecated — session is now
/// determined at runtime. This function is retained for backward compatibility
/// (claim and sync still write it so older binaries can read it).
pub fn set_tmux_session(content: &str, session_name: &str) -> Result<String> {
    let (mut fm, body) = parse(content)?;
    fm.tmux_session = Some(session_name.to_string());
    write_preserving(content, &fm, body)
}

/// Ensure the document has a session ID. If no frontmatter exists, creates one
/// with a new UUID v4. If frontmatter exists but session is None/null, generates
/// a UUID and sets it. If session already exists, returns as-is.
/// Returns (updated_content, session_id).
pub fn ensure_session(content: &str) -> Result<(String, String)> {
    let (fm, _body) = parse(content)?;
    if let Some(ref session_id) = fm.session {
        // Session already set — return content unchanged
        return Ok((content.to_string(), session_id.clone()));
    }
    let session_id = Uuid::new_v4().to_string();
    let updated = set_session_id(content, &session_id)?;
    Ok((updated, session_id))
}

fn split_frontmatter(content: &str) -> Result<Option<(&str, &str)>> {
    let (opening_end, rest) = if let Some(rest) = content.strip_prefix("---\n") {
        (4, rest)
    } else {
        let without_bom = content.strip_prefix('\u{feff}').unwrap_or(content);
        let bom_len = content.len() - without_bom.len();
        let horizontal_ws_len = without_bom
            .bytes()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        let marker_start = bom_len + horizontal_ws_len;
        if (bom_len == 0 && horizontal_ws_len == 0) || !content[marker_start..].starts_with("---\n")
        {
            return Ok(None);
        }
        (marker_start + 4, &content[marker_start + 4..])
    };
    // An empty block (`---\n---`) is valid: clearing the last key (for
    // example the queue control, `#queuestopremove`) leaves exactly this.
    if let Some(body) = rest.strip_prefix("---\n") {
        return Ok(Some(("", body)));
    }
    if rest == "---" {
        return Ok(Some(("", "")));
    }
    let (end, closing_len) = rest
        .find("\n---\n")
        .map(|end| (end, 5))
        .or_else(|| rest.find("\n---").map(|end| (end, 4)))
        .ok_or_else(|| anyhow::anyhow!("Unterminated frontmatter block"))?;
    let yaml = &rest[..end];
    let body_start = opening_end + end + closing_len; // opening marker + yaml + closing marker
    let body = if body_start <= content.len() {
        &content[body_start..]
    } else {
        ""
    };
    Ok(Some((yaml, body)))
}

/// Split a document into `(Some(yaml_without_fences), body)` or `(None, content)`.
///
/// Merge-path convenience wrapper over the internal splitter that never errors:
/// an unterminated / malformed leading block is treated as "no frontmatter" so a
/// convergence merge degrades gracefully instead of panicking. `body` is the
/// document text after the closing `---` fence (the same slice [`parse`] returns).
pub fn split_frontmatter_parts(content: &str) -> (Option<&str>, &str) {
    match split_frontmatter(content) {
        Ok(Some((yaml, body))) => (Some(yaml), body),
        _ => (None, content),
    }
}

/// Top-level frontmatter keys that agent-doc itself manages as runtime state
/// (`#fmreset`). On a *same-key* conflict — both the agent side (`ours`) and the
/// operator side (`theirs`) changed the key relative to `base` — the AGENT value
/// wins for these keys so a routine managed write (session/resume identity,
/// pipeline tracker) is not clobbered. Every other key is operator-authoritative.
/// Operator-only or agent-only edits always apply to their own key regardless of
/// this set, so an operator's frontmatter edit is never reverted.
///
/// Note: `queue` / `queue_active` are intentionally NOT here — the operator owns
/// `queue: start|stop`, and an agent-only drain flip still applies because it is
/// an agent-only change (operator did not touch it).
pub fn is_agent_managed_frontmatter_key(key: &str) -> bool {
    matches!(
        key,
        "agent_doc_session" | "session" | "resume" | "agent_doc_pipeline"
    )
}

/// Field-level three-way merge of the YAML frontmatter region (`#fmreset`).
///
/// Inputs are the raw YAML blocks (WITHOUT the `---` fences) for the merge base,
/// the agent side (`ours`), and the operator side (`theirs`); `None` means that
/// side had no frontmatter. Returns the merged block WITH fences and a trailing
/// newline (ready to prepend to a body), or `None` when no side had frontmatter.
///
/// Resolution per top-level key:
/// - changed on only one side → that side's value (operator edits and agent
///   managed writes both apply to their own keys; this is what stops the operator
///   frontmatter "reset");
/// - changed on both sides to the same value → that value (convergent);
/// - changed on both sides differently → operator (`theirs`) wins, EXCEPT for the
///   agent-managed keys ([`is_agent_managed_frontmatter_key`]) where the agent
///   value wins;
/// - unchanged on both → base value.
///
/// Unknown / operator-authored keys are preserved verbatim because the merge runs
/// over a `serde_yaml` mapping, never the typed [`Frontmatter`] struct (which would
/// silently drop unmodeled keys). A side with no frontmatter is treated as "did
/// not touch frontmatter" (its keys mirror base) so a transient absent side can
/// never delete operator keys. When any present side does not parse as a YAML
/// mapping, the merge falls back conservatively to the whole operator block when
/// the operator changed it, else the agent block.
pub fn merge_frontmatter_3way(
    base_yaml: Option<&str>,
    ours_yaml: Option<&str>,
    theirs_yaml: Option<&str>,
) -> Option<String> {
    if base_yaml.is_none() && ours_yaml.is_none() && theirs_yaml.is_none() {
        return None;
    }

    let wrap = |yaml: &str| {
        let trimmed = yaml.trim_end_matches('\n');
        if trimmed.is_empty() {
            "---\n---\n".to_string()
        } else {
            format!("---\n{trimmed}\n---\n")
        }
    };

    // Parse each present side as a YAML mapping. `Some(None)` = absent side;
    // `Some(Some(map))` = parsed mapping; `None` = present but not a mapping.
    let parse = |yaml: Option<&str>| -> Option<Option<serde_yaml::Mapping>> {
        match yaml {
            None => Some(None),
            Some(s) if s.trim().is_empty() => Some(Some(serde_yaml::Mapping::new())),
            Some(s) => match serde_yaml::from_str::<serde_yaml::Value>(s) {
                Ok(serde_yaml::Value::Mapping(m)) => Some(Some(m)),
                Ok(serde_yaml::Value::Null) => Some(Some(serde_yaml::Mapping::new())),
                _ => None,
            },
        }
    };

    // `#fmquotepreserve`: a side whose block is byte-identical to base changed
    // nothing, so the merge IS the other side, byte for byte. Re-serialising the
    // merged mapping here stripped the operator's quoting from every key nobody
    // touched (`'#repo': 'https://…'` became `'#repo': https://…`) whenever an
    // agent managed write (a resume id) rebased over a live editor cut, and that
    // re-serialised block then differed from the editor buffer on lines the
    // operator never edited (agent-doc-bugs.md, 2026-10-28 12:57:10).
    if let (Some(base), Some(ours), Some(theirs)) = (base_yaml, ours_yaml, theirs_yaml) {
        let same = |a: &str, b: &str| a.trim_end_matches('\n') == b.trim_end_matches('\n');
        if same(theirs, base) {
            return Some(wrap(ours));
        }
        if same(ours, base) || same(ours, theirs) {
            return Some(wrap(theirs));
        }
    }

    let (base_m, ours_m, theirs_m) = match (parse(base_yaml), parse(ours_yaml), parse(theirs_yaml))
    {
        (Some(b), Some(o), Some(t)) => (b, o, t),
        _ => {
            // Conservative whole-block fallback: operator wins if it changed
            // the block; otherwise keep the agent block, else operator, else base.
            let operator_changed = base_yaml != theirs_yaml;
            let chosen = if operator_changed {
                theirs_yaml
            } else {
                ours_yaml.or(theirs_yaml)
            };
            return chosen.or(base_yaml).map(wrap);
        }
    };

    let base_m = base_m.unwrap_or_default();
    // A side with no frontmatter at all is treated as "unchanged from base" so it
    // cannot spuriously delete keys the other side authored.
    let ours_m = ours_m.unwrap_or_else(|| base_m.clone());
    let theirs_m = theirs_m.unwrap_or_else(|| base_m.clone());

    let key_str = |k: &serde_yaml::Value| k.as_str().map(|s| s.to_string());

    // Key order: operator first (operator owns layout), then agent-only, then base-only.
    let mut order: Vec<serde_yaml::Value> = Vec::new();
    let push_unique = |order: &mut Vec<serde_yaml::Value>, k: &serde_yaml::Value| {
        if !order.iter().any(|o| o == k) {
            order.push(k.clone());
        }
    };
    for k in theirs_m.keys() {
        push_unique(&mut order, k);
    }
    for k in ours_m.keys() {
        push_unique(&mut order, k);
    }
    for k in base_m.keys() {
        push_unique(&mut order, k);
    }

    let mut merged = serde_yaml::Mapping::new();
    for key in &order {
        let b = base_m.get(key);
        let o = ours_m.get(key);
        let t = theirs_m.get(key);

        let agent_changed = o != b;
        let operator_changed = t != b;

        let chosen: Option<&serde_yaml::Value> = if !agent_changed && !operator_changed {
            b.or(o).or(t)
        } else if agent_changed && operator_changed {
            if o == t {
                t
            } else if key_str(key)
                .as_deref()
                .is_some_and(is_agent_managed_frontmatter_key)
            {
                o
            } else {
                t
            }
        } else if operator_changed {
            t
        } else {
            o
        };

        if let Some(v) = chosen {
            merged.insert(key.clone(), v.clone());
        }
    }

    if merged.is_empty() {
        return Some("---\n---\n".to_string());
    }
    // `#fmquotepreserve`: emit each key from the bytes of a side that holds
    // exactly the chosen value (operator first, since the operator owns layout),
    // re-rendering only a key no side spells that way.
    let sides = [
        (theirs_yaml, &theirs_m),
        (ours_yaml, &ours_m),
        (base_yaml, &base_m),
    ];
    if let Some(yaml) = render_merged_frontmatter_preserving(&merged, &sides) {
        return Some(wrap(&yaml));
    }
    let yaml = serde_yaml::to_string(&serde_yaml::Value::Mapping(merged)).ok()?;
    Some(wrap(&yaml))
}

/// `#fmquotepreserve`: render a merged frontmatter mapping from the original key
/// blocks of the merge's sides, in `sides` priority order.
///
/// A key is emitted verbatim from the first side whose own value for it equals
/// the merged value and whose block bytes provably round-trip to that value
/// ([`split_top_level_key_blocks`]); any other key is re-rendered on its own.
/// The keyless preamble (comments before the first key) comes from the first
/// side that has one. `None` when a key cannot be rendered or the result does
/// not read back as exactly `merged`: the caller then re-serialises the whole
/// mapping, which is always self-consistent.
fn render_merged_frontmatter_preserving(
    merged: &serde_yaml::Mapping,
    sides: &[(Option<&str>, &serde_yaml::Mapping)],
) -> Option<String> {
    let side_blocks: Vec<(Vec<FrontmatterBlock>, &serde_yaml::Mapping)> = sides
        .iter()
        .filter_map(|(yaml, map)| {
            let yaml = (*yaml)?.trim_end_matches('\n');
            Some((split_top_level_key_blocks(yaml, map)?, *map))
        })
        .collect();
    let mut out: Vec<String> = Vec::with_capacity(merged.len() + 1);
    if let Some(preamble) = side_blocks.iter().find_map(|(blocks, _)| {
        blocks
            .iter()
            .find(|block| block.key.is_none() && !block.text.is_empty())
    }) {
        out.push(preamble.text.clone());
    }
    for (key, value) in merged {
        let key_str = key.as_str()?;
        let verbatim = side_blocks.iter().find_map(|(blocks, map)| {
            if map.get(key) != Some(value) {
                return None;
            }
            blocks
                .iter()
                .find(|block| block.key.as_deref() == Some(key_str))
                .map(|block| block.text.clone())
        });
        match verbatim {
            Some(text) => out.push(text),
            None => out.push(render_frontmatter_key(key_str, value)?),
        }
    }
    let yaml = format!("{}\n", out.join("\n"));
    match serde_yaml::from_str::<serde_yaml::Value>(&yaml).ok()? {
        serde_yaml::Value::Mapping(read) if &read == merged => Some(yaml),
        _ => None,
    }
}

/// Apply required-SSH defaults to a frontmatter using a pre-resolved context.
///
/// Pure: no `&Path`, no `std::fs`. The caller is responsible for resolving
/// the project config and computing the document's project-relative path
/// before invoking.
pub fn apply_required_ssh_defaults(
    fm: &mut Frontmatter,
    ctx: &SshResolverContext<'_>,
) -> Result<()> {
    if !fm.required_ssh_targets.is_empty() {
        fm.required_ssh_targets = normalize_required_ssh_targets(&fm.required_ssh_targets);
        return Ok(());
    }

    if ctx.doc_relative.is_empty() {
        return Ok(());
    }

    let resolved = if let Some(profile_name) = fm.required_ssh_profile.as_deref() {
        resolve_required_ssh_profile_targets(&ctx.project.ssh, profile_name, ctx.file_display)?
    } else if let Some(doc_cfg) = ctx.project.ssh.docs.get(ctx.doc_relative) {
        let mut targets = doc_cfg.targets.clone();
        if let Some(profile_name) = doc_cfg.profile.as_deref() {
            targets.extend(resolve_required_ssh_profile_targets(
                &ctx.project.ssh,
                profile_name,
                ctx.file_display,
            )?);
        }
        if targets.is_empty() {
            anyhow::bail!(
                "document {} is configured as SSH-dependent in .agent-doc/config.toml but no required_ssh_targets resolved for `{}`.\n\nAdd direct targets under [ssh.docs.\"{}\"] or define a valid profile under [ssh.profiles.<name>].",
                ctx.file_display,
                ctx.doc_relative,
                ctx.doc_relative
            );
        }
        targets
    } else {
        Vec::new()
    };

    fm.required_ssh_targets = normalize_required_ssh_targets(&resolved);
    Ok(())
}

fn resolve_required_ssh_profile_targets(
    ssh: &crate::project_config::SshConfig,
    profile_name: &str,
    file_display: &str,
) -> Result<Vec<String>> {
    let profile = ssh.profiles.get(profile_name).ok_or_else(|| {
        anyhow::anyhow!(
            "document {} requires SSH profile `{}` but .agent-doc/config.toml has no matching [ssh.profiles.{}] entry.",
            file_display,
            profile_name,
            profile_name
        )
    })?;
    if profile.targets.is_empty() {
        anyhow::bail!(
            "document {} requires SSH profile `{}` but [ssh.profiles.{}] has no targets.",
            file_display,
            profile_name,
            profile_name
        );
    }
    Ok(profile.targets.clone())
}

fn normalize_required_ssh_targets(targets: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for target in targets {
        let trimmed = target.trim();
        if trimmed.is_empty() || normalized.iter().any(|existing| existing == trimmed) {
            continue;
        }
        normalized.push(trimmed.to_string());
    }
    normalized
}

fn contextualize_yaml_parse_error(
    file_display: &str,
    yaml: &str,
    err: serde_yaml::Error,
) -> anyhow::Error {
    let err_text = err.to_string();
    // The scan error stays `found character that cannot start any token`. Name
    // the rejected character beside it when a tab or other invisible character
    // is what the scanner refused. A space is ordinary indentation and is not
    // named. Strict parsing is unchanged: a tab is still not YAML indentation.
    let name_rejected_invisible = err_text.contains("found character that cannot start any token");
    let excerpt = err.location().and_then(|location| {
        render_frontmatter_excerpt(
            yaml,
            location.line(),
            location.column(),
            name_rejected_invisible,
        )
    });
    let mut message = format!("invalid YAML frontmatter in {file_display}: {err_text}");
    if let Some(excerpt) = excerpt {
        if let Some(rejected) = &excerpt.rejected_invisible {
            message.push_str("\n\n");
            message.push_str(rejected);
        }
        message.push_str("\n\nFrontmatter excerpt:\n");
        message.push_str(&excerpt.text);
    }
    message.push_str(
        "\n\nFix the frontmatter between the opening and closing --- markers, then rerun the command.",
    );
    // `#resetclosedactor` (GH #69 §2): a crdt-write document reads frontmatter
    // from CRDT state, so a file edit alone is not enough -- name the rebuild.
    message.push_str(&format!(
        " For an `agent_doc_write: crdt` document, frontmatter is read from CRDT state, so after fixing the file run `agent-doc reset {file_display} --from-current --preserve-session` to rebuild that state from the visible markdown (add `--force-disk` when no editor has the document open)."
    ));
    anyhow::anyhow!(message)
}

struct RenderedFrontmatterExcerpt {
    text: String,
    /// `tab at line N column M`, or `U+XXXX at line N column M` for another
    /// invisible character the scanner refused. Absent for ordinary characters.
    rejected_invisible: Option<String>,
}

fn render_frontmatter_excerpt(
    yaml: &str,
    line: usize,
    column: usize,
    name_rejected_invisible: bool,
) -> Option<RenderedFrontmatterExcerpt> {
    let lines: Vec<&str> = yaml.lines().collect();
    if line == 0 || lines.is_empty() {
        return None;
    }
    // An end-of-input syntax error (an unclosed `[`, `{`, or quote) is reported
    // one line past the block; point at the last line, where the unclosed
    // construct actually is, instead of dropping the excerpt.
    let (line, column) = if line > lines.len() {
        (lines.len(), lines[lines.len() - 1].len() + 1)
    } else {
        (line, column)
    };

    let rejected_invisible = if name_rejected_invisible {
        lines
            .get(line - 1)
            .and_then(|source| source.chars().nth(column.saturating_sub(1)))
            .and_then(|ch| invisible_blocker_phrase(ch, line, column))
    } else {
        None
    };

    let start = line.saturating_sub(1).max(1);
    let end = (line + 1).min(lines.len());
    let width = end.to_string().len();
    let mut rendered = Vec::new();

    for current in start..=end {
        let marker = if current == line { '>' } else { ' ' };
        let source = lines[current - 1];
        rendered.push(format!(
            "{} {:>width$} | {}",
            marker,
            current,
            render_excerpt_source_line(source),
            width = width
        ));
        if current == line {
            let mut caret = format!(
                "  {:>width$} | {}^",
                "",
                " ".repeat(excerpt_caret_indent(source, column)),
                width = width
            );
            if let Some(rejected) = &rejected_invisible {
                caret.push(' ');
                caret.push_str(rejected);
            }
            rendered.push(caret);
        }
    }

    Some(RenderedFrontmatterExcerpt {
        text: rendered.join("\n"),
        rejected_invisible,
    })
}

/// A tab paints as a blank column, so the excerpt shows a literal `\t`. Any
/// other invisible character that cannot start a token is shown as `\u{XXXX}`.
/// An ordinary space is indentation and is left unchanged.
fn render_excerpt_source_line(line: &str) -> String {
    let mut rendered = String::with_capacity(line.len());
    for ch in line.chars() {
        if let Some(marker) = invisible_excerpt_marker(ch) {
            rendered.push_str(&marker);
        } else {
            rendered.push(ch);
        }
    }
    rendered
}

fn excerpt_caret_indent(line: &str, column: usize) -> usize {
    let target = column.saturating_sub(1);
    let mut indent = 0usize;
    let mut seen = 0usize;
    for ch in line.chars() {
        if seen >= target {
            return indent;
        }
        indent += invisible_excerpt_marker(ch)
            .map(|marker| marker.chars().count())
            .unwrap_or(1);
        seen += 1;
    }
    indent + target.saturating_sub(seen)
}

fn invisible_blocker_phrase(ch: char, line: usize, column: usize) -> Option<String> {
    let name = if ch == '\t' {
        "tab".to_string()
    } else if is_invisible_non_space(ch) {
        format!("U+{:04X}", ch as u32)
    } else {
        return None;
    };
    Some(format!("{name} at line {line} column {column}"))
}

fn invisible_excerpt_marker(ch: char) -> Option<String> {
    if ch == '\t' {
        Some("\\t".to_string())
    } else if is_invisible_non_space(ch) {
        Some(format!("\\u{{{:04X}}}", ch as u32))
    } else {
        None
    }
}

fn is_invisible_non_space(ch: char) -> bool {
    if ch == ' ' {
        return false;
    }
    ch.is_control() || ch.is_whitespace() || is_format_invisible(ch)
}

/// Format characters that occupy no column. They are not YAML indentation and,
/// when the scanner rejects one, the excerpt names the code point.
fn is_format_invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#netadv7` fuzz crasher (minimized): an empty frontmatter block followed
    /// by a body whose first lines read as YAML (`key: value`) and then a
    /// markdown rule. `write_preserving` split the document with a different
    /// function than `parse` and copied the body up to the rule into the
    /// frontmatter, duplicating it.
    #[test]
    fn write_preserving_empty_block_with_body_rule_keeps_body_once() {
        let content = "---\n---\nintro: notes\n---\nmore\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(body, "intro: notes\n---\nmore\n");
        let written = write_preserving(content, &fm, body).unwrap();
        let (_, rebody) = parse(&written).unwrap();
        assert_eq!(rebody, body, "body must survive exactly once:\n{written}");
        assert_eq!(written.matches("intro").count(), 1, "{written}");

        let claimed = set_session_id(content, "sample-session").unwrap();
        let (claimed_fm, claimed_body) = parse(&claimed).unwrap();
        assert_eq!(claimed_fm.session.as_deref(), Some("sample-session"));
        assert_eq!(
            claimed_body, body,
            "claim must not duplicate the body:\n{claimed}"
        );
    }

    /// `#netadv7` fuzz crasher (minimized): a bare `\r` inside a value is a YAML
    /// line break, so `agent: e\rs:` is two keys to libyaml but one line to the
    /// key-block splitter. `write_preserving` then appended a second `agent:`
    /// and the written document no longer parsed (`duplicate field agent`).
    #[test]
    fn write_preserving_bare_cr_line_break_stays_parseable() {
        let content = "---\nagent_doc_session: 0\nagent: e\rs:\n  '#p':\n  '#p':\n---\n";
        let (fm, body) = parse(content).unwrap();
        let written = write_preserving(content, &fm, body).unwrap();
        let (reparsed, rebody) = parse(&written)
            .unwrap_or_else(|err| panic!("written document must parse: {err}\n{written:?}"));
        assert_eq!(rebody, body);
        assert_eq!(reparsed.agent, fm.agent);
        assert_eq!(reparsed.session, fm.session);

        let claimed = set_session_id(content, "sample-session").unwrap();
        let (claimed_fm, _) = parse(&claimed).unwrap();
        assert_eq!(claimed_fm.session.as_deref(), Some("sample-session"));
        assert_eq!(claimed_fm.agent, fm.agent);
    }

    /// `#netadv7` fuzz crasher (minimized): a multi-line preset that was NOT the
    /// last key keeps its trailing line break, but `write` emits it last as a
    /// `|` block whose final line break the closing fence swallowed, so every
    /// write → parse cycle changed the preset text.
    #[test]
    fn write_keeps_trailing_line_break_of_a_last_block_scalar() {
        let content = "---\nprompt_presets:\n  '#a': |\n    line\nagent: claude\n---\nbody\n";
        let (fm, body) = parse(content).unwrap();
        let preset = |fm: &Frontmatter| {
            serde_yaml::to_value(fm).unwrap()["macros"]["#a"]
                .as_str()
                .map(str::to_string)
        };
        assert_eq!(preset(&fm).as_deref(), Some("line\n"));
        let written = write(&fm, body).unwrap();
        let (reparsed, rebody) = parse(&written).unwrap();
        assert_eq!(rebody, body);
        assert_eq!(preset(&reparsed), preset(&fm), "{written:?}");
        assert_eq!(
            write(&reparsed, rebody).unwrap(),
            written,
            "write is a fixed point"
        );

        let preserved = write_preserving(content, &fm, body).unwrap();
        let (reparsed, _) = parse(&preserved).unwrap();
        assert_eq!(preset(&reparsed), preset(&fm), "{preserved:?}");
    }

    /// `#netadv7` fuzz crasher (minimized): an unparseable `queue:` value beside
    /// the legacy `queue_active:` flag. `parse` keeps the flag in force, but
    /// `write` dropped it, so one write changed the queue state.
    #[test]
    fn write_keeps_legacy_queue_flag_beside_unparseable_queue_value() {
        for flag in ["true", "false"] {
            let content = format!("---\nqueue: e\nqueue_active: {flag}\n---\n");
            let (fm, body) = parse(&content).unwrap();
            assert_eq!(fm.queue_active, Some(flag == "true"));
            for written in [
                write(&fm, body).unwrap(),
                write_preserving(&content, &fm, body).unwrap(),
            ] {
                let (reparsed, _) = parse(&written).unwrap();
                assert_eq!(reparsed.queue_active, fm.queue_active, "{written:?}");
                assert_eq!(reparsed.queue.as_deref(), Some("e"), "{written:?}");
            }
        }
    }

    #[test]
    fn harness_resume_map_reads_only_requested_harness() {
        let content = concat!(
            "---\n",
            "agent: codex\n",
            "resume:\n",
            "  claude: claude-thread\n",
            "  codex: codex-thread\n",
            "  opencode: opencode-thread\n",
            "---\n\nbody\n",
        );
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.resume_for_harness("claude"), Some("claude-thread"));
        assert_eq!(fm.resume_for_harness("codex"), Some("codex-thread"));
        assert_eq!(fm.resume_for_harness("open-code"), Some("opencode-thread"));
    }

    #[test]
    fn grok_resume_preserves_other_harnesses_and_migrates_legacy() {
        let source = "---\nagent: grok-build\nresume: old-grok\n---\n\nbody\n";
        let updated = set_resume_id_for_harness(source, "claude", "claude-thread").unwrap();
        let updated = set_resume_id_for_harness(&updated, "grok-build", "grok-thread").unwrap();
        let (mut fm, _) = parse(&updated).unwrap();
        assert_eq!(fm.resume_for_harness("grok"), Some("grok-thread"));
        assert_eq!(fm.resume_for_harness("claude"), Some("claude-thread"));
        assert_eq!(fm.active_resume_harness(), "grok");
        assert!(fm.claims_resume_id("grok-thread"));
        fm.clear_resume_for_harness("grok-build");
        assert_eq!(fm.resume_for_harness("grok"), None);
        assert!(!fm.claims_resume_id("grok-thread"));
        assert_eq!(fm.resume_for_harness("claude"), Some("claude-thread"));
    }

    #[test]
    fn legacy_resume_migrates_only_into_document_active_harness() {
        let source = "---\nagent: codex\nresume: old-codex\n---\n\nbody\n";
        let updated = set_resume_id_for_harness(source, "codex", "new-codex").unwrap();
        let (fm, _) = parse(&updated).unwrap();
        assert_eq!(fm.resume_for_harness("codex"), Some("new-codex"));
        assert_eq!(fm.resume_for_harness("claude"), None);
        assert!(updated.contains("resume:\n  codex: new-codex\n"));
    }

    #[test]
    fn cross_harness_resume_write_preserves_other_harness_history() {
        let source = concat!(
            "---\n",
            "agent: codex\n",
            "resume:\n",
            "  claude: claude-thread\n",
            "---\n\nbody\n",
        );
        let updated = set_resume_id_for_harness(source, "codex", "codex-thread").unwrap();
        let (fm, _) = parse(&updated).unwrap();
        assert_eq!(fm.resume_for_harness("claude"), Some("claude-thread"));
        assert_eq!(fm.resume_for_harness("codex"), Some("codex-thread"));
        assert!(fm.claims_resume_id("claude-thread"));
        assert!(fm.claims_resume_id("codex-thread"));
    }

    #[test]
    fn legacy_resume_is_not_visible_to_a_different_harness() {
        let (fm, _) = parse("---\nagent: claude\nresume: claude-thread\n---\n").unwrap();
        assert_eq!(fm.resume_for_harness("claude"), Some("claude-thread"));
        assert_eq!(fm.resume_for_harness("codex"), None);
    }

    #[test]
    fn legacy_resume_without_agent_uses_the_caller_resolved_harness() {
        let source = "---\nresume: old-thread\n---\n";
        let (fm, _) = parse(source).unwrap();
        assert_eq!(fm.resume_for_harness("codex"), Some("old-thread"));

        let updated = set_resume_id_for_harness(source, "codex", "new-thread").unwrap();
        let (fm, _) = parse(&updated).unwrap();
        assert_eq!(fm.resume_for_harness("codex"), Some("new-thread"));
        assert_eq!(fm.resume_for_harness("claude"), None);
    }

    // ---- startup-tolerant frontmatter parse (malformed fm must not block open) ----

    #[test]
    fn parse_for_startup_clean_frontmatter_is_ok() {
        let content = "---\nagent_doc_format: template\n---\n\nbody\n";
        assert!(matches!(
            parse_for_startup("plan.md", content),
            StartupFrontmatter::Ok(_)
        ));
    }

    #[test]
    fn parse_for_startup_repairs_tab_indentation() {
        // A tab-indented nested key is invalid YAML (tabs forbidden for indent) —
        // the supervisor must repair rather than fail to open.
        let content = "---\nagent_doc_stream:\n\tinterval: 200\n---\n\nbody\n";
        assert!(
            parse(content).is_err(),
            "precondition: tabs break the parse"
        );
        match parse_for_startup("plan.md", content) {
            StartupFrontmatter::Repaired { repaired_yaml, .. } => {
                assert!(!repaired_yaml.contains('\t'));
            }
            other => panic!("expected Repaired, got {other:?}"),
        }
    }

    #[test]
    fn parse_for_startup_unrepairable_surfaces_user_message() {
        // Genuinely broken YAML (unterminated flow mapping) → a user-facing message,
        // not a silent no-open.
        let content = "---\nagent: {unterminated\n---\n\nbody\n";
        match parse_for_startup("plan.md", content) {
            StartupFrontmatter::Unrepairable { message } => {
                assert!(message.contains("plan.md"));
                assert!(message.contains("frontmatter"));
            }
            other => panic!("expected Unrepairable, got {other:?}"),
        }
    }

    // ---- #fmreset: field-level frontmatter 3-way merge ----

    fn yaml_of(merged: &str) -> serde_yaml::Mapping {
        let (y, _) = split_frontmatter_parts(merged);
        serde_yaml::from_str(y.unwrap()).unwrap()
    }

    #[test]
    fn fm3way_operator_only_edit_wins_not_reverted() {
        let base = "agent_doc_format: template\nclaude_model: sonnet";
        let ours = base; // agent untouched
        let theirs = "agent_doc_format: template\nclaude_model: opus"; // operator edit
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert_eq!(m["claude_model"].as_str(), Some("opus"));
    }

    #[test]
    fn fm3way_agent_only_managed_write_applies() {
        let base = "agent_doc_session: sid\nclaude_model: sonnet";
        let ours = "agent_doc_session: sid\nresume: conv-1\nclaude_model: sonnet";
        let theirs = base; // operator untouched
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert_eq!(m["resume"].as_str(), Some("conv-1"));
        assert_eq!(m["claude_model"].as_str(), Some("sonnet"));
    }

    #[test]
    fn frontmatter_agent_only_equivalent_allows_agent_difference() {
        let mut snapshot = Frontmatter {
            agent: Some("claude-code".to_string()),
            session: Some("sid".to_string()),
            model: Some("opus".to_string()),
            ..Frontmatter::default()
        };
        let mut current = snapshot.clone();
        current.agent = Some("codex".to_string());

        assert!(frontmatter_agent_only_equivalent(&snapshot, &current));

        snapshot.agent = None;
        current.agent = Some("opencode".to_string());
        assert!(frontmatter_agent_only_equivalent(&snapshot, &current));
    }

    #[test]
    fn frontmatter_agent_only_equivalent_rejects_non_agent_difference() {
        let snapshot = Frontmatter {
            agent: Some("claude-code".to_string()),
            session: Some("sid".to_string()),
            model: Some("opus".to_string()),
            ..Frontmatter::default()
        };
        let current = Frontmatter {
            agent: Some("codex".to_string()),
            session: Some("sid".to_string()),
            model: Some("sonnet".to_string()),
            ..Frontmatter::default()
        };

        assert!(!frontmatter_agent_only_equivalent(&snapshot, &current));
    }

    #[test]
    fn agent_only_normalized_frontmatter_without_agent_removes_only_agent_key() {
        let frontmatter = Frontmatter {
            agent: Some("claude-code".to_string()),
            session: Some("sid".to_string()),
            model: Some("opus".to_string()),
            ..Frontmatter::default()
        };

        let normalized = normalized_frontmatter_without_agent(&frontmatter).unwrap();
        let serde_yaml::Value::Mapping(map) = normalized else {
            panic!("frontmatter should serialize as a mapping");
        };

        assert!(!map.contains_key(serde_yaml::Value::String("agent".to_string())));
        assert_eq!(
            map.get(serde_yaml::Value::String("agent_doc_session".to_string()))
                .and_then(serde_yaml::Value::as_str),
            Some("sid")
        );
        assert_eq!(
            map.get(serde_yaml::Value::String("model".to_string()))
                .and_then(serde_yaml::Value::as_str),
            Some("opus")
        );
    }

    #[test]
    fn fm3way_concurrent_operator_edit_and_agent_managed_write_field_wise() {
        let base = "agent_doc_session: sid\nclaude_model: sonnet";
        let ours = "agent_doc_session: sid\nresume: conv-1\nclaude_model: sonnet"; // agent wrote resume
        let theirs = "agent_doc_session: sid\nclaude_model: opus"; // operator edited model
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert_eq!(m["resume"].as_str(), Some("conv-1"), "agent write kept");
        assert_eq!(
            m["claude_model"].as_str(),
            Some("opus"),
            "operator edit kept"
        );
    }

    #[test]
    fn fm3way_same_key_conflict_operator_wins_for_operator_key() {
        // Both changed claude_model differently → operator (theirs) wins.
        let base = "claude_model: sonnet";
        let ours = "claude_model: haiku"; // agent
        let theirs = "claude_model: opus"; // operator
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert_eq!(m["claude_model"].as_str(), Some("opus"));
    }

    #[test]
    fn fm3way_same_key_conflict_agent_wins_for_managed_key() {
        // Both changed resume differently → agent (ours) wins (managed key).
        let base = "resume: c0";
        let ours = "resume: agent-new"; // agent
        let theirs = "resume: operator-typo"; // operator (rare/unintended)
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert_eq!(m["resume"].as_str(), Some("agent-new"));
    }

    #[test]
    fn fm3way_operator_adds_unknown_key_preserved() {
        let base = "agent_doc_format: template";
        let ours = base;
        let theirs = "agent_doc_format: template\nmy_custom_key: hello";
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert_eq!(m["my_custom_key"].as_str(), Some("hello"));
    }

    #[test]
    fn fm3way_operator_deletes_key() {
        let base = "agent_doc_format: template\nbranch: feature";
        let ours = base; // agent untouched
        let theirs = "agent_doc_format: template"; // operator removed branch
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        let m = yaml_of(&merged);
        assert!(
            !m.contains_key("branch"),
            "operator deletion honored: {merged}"
        );
        assert!(m.contains_key("agent_doc_format"));
    }

    #[test]
    fn fm3way_none_when_no_frontmatter() {
        assert!(merge_frontmatter_3way(None, None, None).is_none());
    }

    /// The operator's frontmatter of agent-doc-bugs.md, 2026-10-28.
    const QUOTED_PRESETS_FM: &str = concat!(
        "agent_doc_session: 3f069c68\n",
        "resume:\n",
        "  claude: 5c496cf2\n",
        "  codex: 01a17616\n",
        "agent: claude\n",
        "claude_model: opus\n",
        "presets:\n",
        "  '#agent-doc-causes': 'Fix agent-doc causes'\n",
        "  '#repo': 'https://github.com/btakita/agent-doc'\n",
        "  '#self': 'agent-doc-bugs.md'\n",
        "queue: go\n",
    );

    /// `#fmquotepreserve` (live agent-doc-bugs.md, 2026-10-28 12:57:10): the
    /// resume-id capture rebased over the operator's live typing. The operator
    /// never touched the frontmatter, yet every preset lost its quotes because
    /// the field-wise merge re-serialised the whole block.
    #[test]
    fn fm3way_agent_only_write_keeps_operator_bytes_on_untouched_keys() {
        let base = QUOTED_PRESETS_FM;
        let ours = base.replace("claude: 5c496cf2", "claude: 1e5af625");
        let theirs = base;
        let merged = merge_frontmatter_3way(Some(base), Some(&ours), Some(theirs)).unwrap();
        assert_eq!(merged, format!("---\n{ours}---\n"));
        assert!(merged.contains("  '#repo': 'https://github.com/btakita/agent-doc'\n"));
    }

    /// `#fmquotepreserve`: with both sides changed, every key a side left
    /// untouched keeps that side's bytes; only the changed keys move.
    #[test]
    fn fm3way_concurrent_edits_keep_quoting_on_every_key_kept_verbatim() {
        let base = QUOTED_PRESETS_FM;
        let ours = base.replace("claude: 5c496cf2", "claude: 1e5af625");
        let theirs = base.replace("claude_model: opus", "claude_model: 'sonnet'");
        let merged = merge_frontmatter_3way(Some(base), Some(&ours), Some(&theirs)).unwrap();
        assert_eq!(
            merged,
            format!(
                "---\n{}---\n",
                base.replace("claude: 5c496cf2", "claude: 1e5af625")
                    .replace("claude_model: opus", "claude_model: 'sonnet'")
            ),
            "only the two changed keys differ from base, byte for byte"
        );
        let m = yaml_of(&merged);
        assert_eq!(m["resume"]["claude"].as_str(), Some("1e5af625"));
        assert_eq!(m["claude_model"].as_str(), Some("sonnet"));
    }

    /// `#fmquotepreserve`: an operator comment above the first key survives a
    /// concurrent merge, and a key no side spells with the merged value is
    /// re-rendered on its own line without disturbing the others.
    #[test]
    fn fm3way_preserving_render_keeps_preamble_and_renders_only_new_values() {
        let base = "# operator note\nagent: 'claude'\nqueue: go\n";
        let ours = "# operator note\nagent: 'claude'\nqueue: go\nresume: conv-1\n";
        let theirs = "# operator note\nagent: 'claude'\nqueue: stop\n";
        let merged = merge_frontmatter_3way(Some(base), Some(ours), Some(theirs)).unwrap();
        assert_eq!(
            merged,
            "---\n# operator note\nagent: 'claude'\nqueue: stop\nresume: conv-1\n---\n"
        );
    }

    #[test]
    fn parse_no_frontmatter() {
        let content = "# Hello\n\nBody text.\n";
        let (fm, body) = parse(content).unwrap();
        assert!(fm.session.is_none());
        assert!(fm.agent.is_none());
        assert!(fm.model.is_none());
        assert!(fm.branch.is_none());
        assert_eq!(body, content);
    }

    #[test]
    fn raw_frontmatter_yaml_no_frontmatter() {
        assert_eq!(raw_frontmatter_yaml("# Hello\n\nBody\n"), None);
        assert_eq!(
            raw_frontmatter_yaml(" ---\nagent_doc_session: abc-123\n---\nBody\n"),
            None
        );
    }

    #[test]
    fn raw_frontmatter_yaml_valid_block() {
        let content = "---\nagent_doc_session: abc-123\nagent: codex\n---\nBody\n";
        assert_eq!(
            raw_frontmatter_yaml(content),
            Some("agent_doc_session: abc-123\nagent: codex")
        );
    }

    #[test]
    fn raw_frontmatter_yaml_unterminated_no_close() {
        assert_eq!(raw_frontmatter_yaml("---\nsession: abc\nBody\n"), None);
    }

    #[test]
    fn repair_single_char_prefixed_closing_fence_recovers_valid_frontmatter() {
        let malformed =
            "---\nagent_doc_session: session-api\nagent: codex\nqueue: go\n9---\nBody\n";
        let repaired = repair_single_char_prefixed_closing_fence(malformed).unwrap();

        assert_eq!(
            repaired,
            "---\nagent_doc_session: session-api\nagent: codex\nqueue: go\n---\nBody\n"
        );
        let (frontmatter, body) = parse(&repaired).unwrap();
        assert_eq!(frontmatter.session.as_deref(), Some("session-api"));
        assert_eq!(frontmatter.agent.as_deref(), Some("codex"));
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn repair_single_char_prefixed_closing_fence_rejects_ambiguous_prefix() {
        let malformed = "---\nagent_doc_session: session-api\nagent: codex\noops---\nBody\n";
        assert!(repair_single_char_prefixed_closing_fence(malformed).is_none());
    }

    #[test]
    fn parse_tolerates_leading_horizontal_space_before_frontmatter() {
        let content = " ---\nagent_doc_session: abc-123\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc-123"));
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn parse_tolerates_bom_before_frontmatter() {
        let content = "\u{feff}---\nagent_doc_session: abc-123\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc-123"));
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn parse_keeps_leading_blank_line_as_body_not_frontmatter() {
        let content = "\n---\nagent_doc_session: abc-123\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert!(fm.session.is_none());
        assert_eq!(body, content);
    }

    #[test]
    fn parse_all_fields() {
        let content = "---\nsession: abc-123\nagent: claude\nmodel: opus\nbranch: main\nterminal_host: external\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc-123"));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert_eq!(fm.model.as_deref(), Some("opus"));
        assert_eq!(fm.branch.as_deref(), Some("main"));
        assert_eq!(fm.terminal_host, Some(TerminalHostPreference::External));
        assert!(body.contains("Body"));
    }

    #[test]
    fn queue_control_parse_aliases() {
        assert_eq!(QueueControl::parse("start"), Some(QueueControl::Start));
        assert_eq!(QueueControl::parse("go"), Some(QueueControl::Start));
        // `#queuestopremove`: `stop` is retired, not an alias.
        assert_eq!(QueueControl::parse("STOP"), None);
        assert_eq!(QueueControl::parse("  Start  "), Some(QueueControl::Start));
        assert_eq!(QueueControl::parse("pause"), Some(QueueControl::Pause));
        assert_eq!(QueueControl::parse("auto"), None);
        assert_eq!(QueueControl::parse(""), None);
        assert!(QueueControl::Start.is_active());
        assert!(!QueueControl::Pause.is_active());
    }

    #[test]
    fn parse_queue_start_activates() {
        // `queue: start` (canonical) folds onto the deprecated queue_active bool
        // so every existing reader honors it (#queue-state-unify).
        let (fm, _) = parse("---\nagent_doc_format: template\nqueue: start\n---\n\n").unwrap();
        assert_eq!(fm.queue.as_deref(), Some("start"));
        assert_eq!(fm.queue_active, Some(true));
    }

    #[test]
    fn parse_queue_go_alias_activates() {
        let (fm, _) = parse("---\nqueue: go\n---\n\n").unwrap();
        assert_eq!(fm.queue_active, Some(true));
    }

    #[test]
    fn parse_retired_queue_stop_is_no_control() {
        // `#queuestopremove`: a legacy `queue: stop` reads as no control (the
        // default `go`), so a queue the binary once halted runs again.
        let (fm, _) = parse("---\nqueue: stop\n---\n\n").unwrap();
        assert_eq!(fm.queue, None);
        assert_eq!(fm.queue_active, None);
        let (fm, _) = parse("---\nqueue_active: false\n---\n\n").unwrap();
        assert_eq!(
            fm.queue_active, None,
            "a lone legacy inactive flag is no control"
        );
        let (fm, _) = parse("---\nqueue: pause\n---\n\n").unwrap();
        assert_eq!(fm.queue_active, Some(false), "pause is the hold");
    }

    #[test]
    fn parse_queue_canonical_wins_over_stale_queue_active() {
        // An explicit `queue:` control overrides a stale `queue_active:` line.
        let (fm, _) = parse("---\nqueue: pause\nqueue_active: true\n---\n\n").unwrap();
        assert_eq!(fm.queue_active, Some(false));

        let (fm, _) = parse("---\nqueue: start\nqueue_active: false\n---\n\n").unwrap();
        assert_eq!(fm.queue_active, Some(true));
    }

    #[test]
    fn pipeline_is_empty_default() {
        let p = AgentDocPipeline::default();
        assert!(p.is_empty());
    }

    #[test]
    fn parse_pipeline_all_fields() {
        let content = "---\nagent_doc_pipeline:\n  turn_id: \"#fm-run-id-step\"\n  run_id: cycle-1780600334196\n  step: response_captured\n  queue_task_id: \"#fm-run-id-step\"\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.pipeline.turn_id.as_deref(), Some("#fm-run-id-step"));
        assert_eq!(fm.pipeline.run_id.as_deref(), Some("cycle-1780600334196"));
        assert_eq!(fm.pipeline.step.as_deref(), Some("response_captured"));
        assert_eq!(
            fm.pipeline.queue_task_id.as_deref(),
            Some("#fm-run-id-step")
        );
        assert!(!fm.pipeline.is_empty());
    }

    #[test]
    fn empty_pipeline_is_not_serialized() {
        // A drained/terminal cycle must leave no `agent_doc_pipeline:` block behind.
        let fm = Frontmatter {
            session: Some("abc".to_string()),
            ..Default::default()
        };
        let out = write(&fm, "Body\n").unwrap();
        assert!(!out.contains("agent_doc_pipeline"));
    }

    #[test]
    fn set_pipeline_state_merges_without_disturbing_other_fields() {
        let content =
            "---\nagent_doc_session: abc-123\nagent: claude\nqueue: start\n---\n\n## Body\n";
        // Set run_id + step, leave turn_id/queue_task_id untouched.
        let updated =
            set_pipeline_state(content, Some("cycle-99"), Some("write_applied"), None, None)
                .unwrap();
        let (fm, body) = parse(&updated).unwrap();
        assert_eq!(fm.pipeline.run_id.as_deref(), Some("cycle-99"));
        assert_eq!(fm.pipeline.step.as_deref(), Some("write_applied"));
        assert!(fm.pipeline.turn_id.is_none());
        // Other frontmatter fields and the body survive untouched.
        assert_eq!(fm.session.as_deref(), Some("abc-123"));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert_eq!(fm.queue_active, Some(true));
        assert!(body.contains("## Body"));

        // A second merge updates step + turn_id while preserving the prior run_id.
        let updated2 = set_pipeline_state(
            &updated,
            None,
            Some("committed"),
            Some("#fm-run-id-step"),
            None,
        )
        .unwrap();
        let (fm2, _) = parse(&updated2).unwrap();
        assert_eq!(fm2.pipeline.run_id.as_deref(), Some("cycle-99"));
        assert_eq!(fm2.pipeline.step.as_deref(), Some("committed"));
        assert_eq!(fm2.pipeline.turn_id.as_deref(), Some("#fm-run-id-step"));
    }

    #[test]
    fn splice_pipeline_block_is_byte_precise_and_strip_cancels() {
        // #22a8: the write-side splice must touch ONLY the pipeline block, and
        // the diff-side strip must cancel it back to the original bytes.
        let base = "---\nagent_doc_session: abc-123\nagent: claude\nprompt_presets:\n  '#x': do the thing\nqueue: start\n---\n\n## Body\n- item\n";
        let pipeline = AgentDocPipeline {
            run_id: Some("cycle-99".into()),
            step: Some("response_captured".into()),
            turn_id: Some("#22a8".into()),
            queue_task_id: None,
        };
        let spliced = splice_pipeline_block(base, &pipeline).unwrap();
        // The block is present and parseable…
        assert!(spliced.contains("agent_doc_pipeline:"));
        let (fm, _) = parse(&spliced).unwrap();
        assert_eq!(fm.pipeline.run_id.as_deref(), Some("cycle-99"));
        assert_eq!(fm.pipeline.turn_id.as_deref(), Some("#22a8"));
        // …every non-block field/byte is preserved (presets, order, body).
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        // Stripping the block yields the ORIGINAL bytes exactly.
        assert_eq!(strip_pipeline_block_lines(&spliced), base);
        // Clearing (empty pipeline) also returns the original bytes.
        assert_eq!(
            splice_pipeline_block(&spliced, &AgentDocPipeline::default()).unwrap(),
            base
        );
        // Idempotent: re-splicing the same state does not stack blocks.
        let twice = splice_pipeline_block(&spliced, &pipeline).unwrap();
        assert_eq!(twice.matches("agent_doc_pipeline:").count(), 1);
    }

    #[test]
    fn clear_pipeline_state_drops_block_only() {
        let content = "---\nagent_doc_session: abc-123\nagent_doc_pipeline:\n  run_id: cycle-1\n  step: response_captured\n---\n\nBody\n";
        let cleared = clear_pipeline_state(content).unwrap();
        assert!(!cleared.contains("agent_doc_pipeline"));
        let (fm, body) = parse(&cleared).unwrap();
        assert!(fm.pipeline.is_empty());
        assert_eq!(fm.session.as_deref(), Some("abc-123"));
        assert!(body.contains("Body"));
    }

    #[test]
    fn parse_queue_unknown_value_leaves_queue_active_untouched() {
        // A typo must never silently flip activation.
        let (fm, _) = parse("---\nqueue: bogus\nqueue_active: true\n---\n\n").unwrap();
        assert_eq!(fm.queue_active, Some(true));
        let (fm, _) = parse("---\nqueue: bogus\n---\n\n").unwrap();
        assert_eq!(fm.queue_active, None);
    }

    #[test]
    fn parse_free_text_execution_mode() {
        let (fm, _) = parse("---\nagent_doc_free_text_execution: queue\n---\n\n").unwrap();
        assert_eq!(fm.free_text_execution, Some(FreeTextExecutionMode::Queue));
        let (fm, _) = parse("---\nfree_text_execution: goal\n---\n\n").unwrap();
        assert_eq!(fm.free_text_execution, Some(FreeTextExecutionMode::Goal));
    }

    #[test]
    fn write_emits_canonical_queue_for_direct_set_queue_active() {
        // #writer-emits-deprecated-queue-active-false: a path that sets
        // `queue_active` directly on the struct (bypassing merge_queue_state) and
        // then calls write() must still emit the canonical `queue:` control, never
        // the deprecated `queue_active:` line.
        let mut fm = Frontmatter {
            queue_active: Some(true),
            ..Default::default()
        };
        let out = write(&fm, "body\n").unwrap();
        assert!(out.contains("queue: start"), "{out}");
        assert!(!out.contains("queue_active:"), "{out}");

        fm.queue_active = Some(false);
        let out = write(&fm, "body\n").unwrap();
        assert!(
            !out.contains("queue:"),
            "an inactive flag writes no control: {out}"
        );
        assert!(!out.contains("queue_active:"), "{out}");

        // A doc parsed from canonical `queue:` (queue_active mirrored on) must
        // not double-emit the deprecated line on re-serialize.
        let (fm, body) =
            parse("---\nagent_doc_format: template\nqueue: start\n---\n\nx\n").unwrap();
        let out = write(&fm, body).unwrap();
        assert!(out.contains("queue: start"), "{out}");
        assert!(!out.contains("queue_active:"), "{out}");

        // No queue state → neither key is emitted.
        let fm = Frontmatter::default();
        let out = write(&fm, "body\n").unwrap();
        assert!(
            !out.contains("queue_active:") && !out.contains("queue:"),
            "{out}"
        );
    }

    #[test]
    fn merge_queue_state_writes_canonical_and_drops_legacy() {
        // #queue-state-unify phase 4: writer emits `queue: start|stop` and
        // removes any legacy `queue_active:` line so `queue:` is the sole field.
        let legacy = "---\nagent_doc_format: template\nqueue_active: true\n---\n\nbody\n";
        let active = merge_queue_state(legacy, true).unwrap();
        assert!(active.contains("queue: start"), "{active}");
        assert!(!active.contains("queue_active:"), "{active}");

        let stopped = merge_queue_state(legacy, false).unwrap();
        assert!(
            !stopped.contains("queue:"),
            "a drain clears the control: {stopped}"
        );

        // `#queuegodefault`: no control at all activates to `go`, not `start`.
        let bare = "---\nagent_doc_format: template\n---\n\nbody\n";
        let armed = merge_queue_state(bare, true).unwrap();
        assert!(armed.contains("queue: go"), "{armed}");
        assert!(!stopped.contains("queue_active:"), "{stopped}");

        // Round-trips back to the internal queue_active for readers.
        let (fm, _) = parse(&active).unwrap();
        assert_eq!(fm.queue_active, Some(true));
        let (fm, _) = parse(&stopped).unwrap();
        assert_eq!(fm.queue_active, None);
    }

    /// `#queuestopremove`: no writer ever emits `queue: stop`; the only hold is
    /// `pause`, and `merge_queue_control` refuses `stop`.
    #[test]
    fn clearing_the_only_key_leaves_a_parsable_empty_block() {
        let out = clear_queue_control("---\nqueue: go\n---\n\nbody\n").unwrap();
        let (fm, body) = parse(&out).unwrap();
        assert_eq!(fm.queue, None);
        assert_eq!(body, "\nbody\n");
        assert_eq!(parse("---\n---").unwrap().1, "");
    }

    #[test]
    fn no_writer_emits_queue_stop() {
        let base = "---\nagent: claude\nqueue: go\n---\nBody\n";
        for out in [
            merge_queue_state(base, false).unwrap(),
            clear_queue_control(base).unwrap(),
            merge_queue_hold(base).unwrap(),
            lift_queue_hold(&merge_queue_hold(base).unwrap()).unwrap(),
        ] {
            assert!(!out.contains("stop"), "{out}");
        }
        assert!(merge_queue_hold(base).unwrap().contains("queue: pause\n"));
        assert!(merge_queue_control(base, "stop").is_err());
        let legacy = "---\nagent: claude\nqueue: stop\n---\nBody\n";
        assert_eq!(
            merge_queue_state(legacy, false).unwrap(),
            "---\nagent: claude\n---\nBody\n",
            "a legacy stop is dropped on the next write"
        );
    }

    #[test]
    fn merge_queue_state_drain_keeps_operator_pause() {
        // #queueeditgo: `pause` is operator-owned; a drain/halt writes `stop`
        // everywhere else but must not lift a pause.
        let paused = "---\nagent_doc_format: template\nqueue: pause\n---\n\nbody\n";
        let drained = merge_queue_state(paused, false).unwrap();
        assert!(drained.contains("queue: pause"), "{drained}");
        let (fm, _) = parse(&drained).unwrap();
        assert_eq!(fm.queue_active, Some(false));

        let pause = merge_queue_control("---\nqueue: go\n---\n\nbody\n", "pause").unwrap();
        assert!(pause.contains("queue: pause"), "{pause}");
    }

    #[test]
    fn clear_queue_control_removes_both_spellings_but_keeps_pause() {
        // #queuestopretire: a drain leaves no control, so the queue reads as its
        // default `go` and an added head runs without a stale `stop`.
        for doc in [
            "---\nagent_doc_format: template\nqueue: start\n---\n\nbody\n",
            "---\nagent_doc_format: template\nqueue: go\n---\n\nbody\n",
            "---\nagent_doc_format: template\nqueue_active: true\n---\n\nbody\n",
        ] {
            let cleared = clear_queue_control(doc).unwrap();
            assert_eq!(cleared, "---\nagent_doc_format: template\n---\n\nbody\n");
            let (fm, _) = parse(&cleared).unwrap();
            assert_eq!(fm.queue, None);
            assert_eq!(fm.queue_active, None);
        }
        let paused = "---\nagent_doc_format: template\nqueue: pause\n---\n\nbody\n";
        let kept = clear_queue_control(paused).unwrap();
        assert!(kept.contains("queue: pause"), "{kept}");
    }

    #[test]
    fn strip_deprecated_queue_active_line_drops_legacy_when_canonical_present() {
        // #queue-active-deprecated-line-stuck: a doc carrying BOTH `queue:` and the
        // deprecated `queue_active:` (the stuck shape the diff layer never lets a
        // normal write remove) has the legacy line dropped byte-precisely, leaving
        // every other field untouched.
        let stuck = "---\nagent: claude\nqueue: start\nqueue_active: true\n---\n\nbody\n";
        let out = strip_deprecated_queue_active_line(stuck);
        assert_eq!(
            out, "---\nagent: claude\nqueue: start\n---\n\nbody\n",
            "legacy line dropped, canonical queue + other fields preserved"
        );
        // Idempotent.
        assert_eq!(strip_deprecated_queue_active_line(&out), out);
    }

    #[test]
    fn strip_deprecated_queue_active_line_keeps_legacy_without_canonical() {
        // Without a canonical `queue:` the legacy line is the only state — never
        // drop it (that would lose the queue state).
        let legacy_only = "---\nqueue_active: true\n---\n\nbody\n";
        assert_eq!(strip_deprecated_queue_active_line(legacy_only), legacy_only);
        // No frontmatter at all → unchanged.
        assert_eq!(
            strip_deprecated_queue_active_line("no frontmatter\nqueue_active: true\n"),
            "no frontmatter\nqueue_active: true\n"
        );
    }

    #[test]
    fn parse_legacy_queue_active_still_honored() {
        // Back-compat: docs without the canonical key keep working.
        let (fm, _) = parse("---\nqueue_active: true\n---\n\n").unwrap();
        assert_eq!(fm.queue.as_deref(), None);
        assert_eq!(fm.queue_active, Some(true));
    }

    #[test]
    fn parse_partial_fields() {
        let content = "---\nsession: xyz\n---\n# Doc\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("xyz"));
        assert!(fm.agent.is_none());
        assert!(body.contains("# Doc"));
    }

    #[test]
    fn parse_model_tier_high() {
        let content = "---\nagent_doc_model_tier: high\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.model_tier, Some(Tier::High));
    }

    #[test]
    fn parse_collaboration_mode_shared() {
        let content = "---\nagent_doc_collaboration: shared\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.collaboration_mode(), CollaborationMode::Shared);
    }

    #[test]
    fn parse_security_review_roundtrip() {
        let content = "---\nagent_doc_collaboration: shared\nagent_doc_security_review: sec-2026-04-29\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.collaboration_mode(), CollaborationMode::Shared);
        assert_eq!(fm.security_review.as_deref(), Some("sec-2026-04-29"));
        assert!(fm.has_security_review());
        let written = write(&fm, "Body\n").unwrap();
        assert!(written.contains("agent_doc_collaboration: shared"));
        assert!(written.contains("agent_doc_security_review: sec-2026-04-29"));
    }

    #[test]
    fn parse_model_tier_low() {
        let content = "---\nagent_doc_model_tier: low\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.model_tier, Some(Tier::Low));
    }

    #[test]
    fn parse_model_tier_med() {
        let content = "---\nagent_doc_model_tier: med\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.model_tier, Some(Tier::Med));
    }

    #[test]
    fn parse_model_tier_auto() {
        let content = "---\nagent_doc_model_tier: auto\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.model_tier, Some(Tier::Auto));
    }

    #[test]
    fn parse_model_tier_absent() {
        let content = "---\nagent: claude\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.model_tier, None);
    }

    #[test]
    fn parse_pending_capture_guard_strict() {
        let content = "---\npending_capture_guard: strict\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(
            fm.pending_capture_guard,
            Some(PendingCaptureGuardMode::Strict)
        );
    }

    #[test]
    fn parse_pending_capture_guard_invalid_rejected() {
        let content = "---\npending_capture_guard: loudly\n---\nBody\n";
        assert!(parse(content).is_err());
    }

    #[test]
    fn parse_pending_done_guard_strict() {
        let content = "---\npending_done_guard: strict\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.pending_done_guard, Some(PendingCaptureGuardMode::Strict));
    }

    #[test]
    fn parse_pending_done_guard_invalid_rejected() {
        let content = "---\npending_done_guard: loudly\n---\nBody\n";
        assert!(parse(content).is_err());
    }

    #[test]
    fn parse_model_tier_invalid_rejected() {
        let content = "---\nagent_doc_model_tier: ultra\n---\nBody\n";
        let result = parse(content);
        assert!(result.is_err(), "invalid tier value should fail to parse");
    }

    #[test]
    fn write_model_tier_roundtrip() {
        let fm = Frontmatter {
            model_tier: Some(Tier::High),
            ..Default::default()
        };
        let doc = write(&fm, "Body\n").unwrap();
        let (parsed, _) = parse(&doc).unwrap();
        assert_eq!(parsed.model_tier, Some(Tier::High));
        assert!(doc.contains("agent_doc_model_tier: high"));
    }

    #[test]
    fn parse_null_fields() {
        let content = "---\nsession: null\nagent: null\nmodel: null\nbranch: null\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert!(fm.session.is_none());
        assert!(fm.agent.is_none());
        assert!(fm.model.is_none());
        assert!(fm.branch.is_none());
        assert!(body.contains("Body"));
    }

    #[test]
    fn parse_unterminated_frontmatter() {
        let content = "---\nsession: abc\nno closing block";
        let err = parse(content).unwrap_err();
        assert!(err.to_string().contains("Unterminated frontmatter"));
    }

    #[test]
    fn parse_closing_at_eof() {
        let content = "---\nsession: abc\n---";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc"));
        assert_eq!(body, "");
    }

    #[test]
    fn parse_empty_body() {
        let content = "---\nsession: abc\n---\n";
        let (fm, _body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc"));
    }

    #[test]
    fn write_roundtrip() {
        // Start from write output to ensure consistent formatting
        let fm = Frontmatter {
            session: Some("test-id".to_string()),
            resume: Some(ResumeState::Legacy("resume-id".to_string())),
            agent: Some("claude".to_string()),
            model: Some("opus".to_string()),
            claude_model: None,
            codex_model: None,
            opencode_model: None,
            subagent_model: None,
            subagent_effort: None,
            subagent_agent: None,
            branch: Some("dev".to_string()),
            tmux_session: None,
            terminal_host: None,
            mode: None,
            format: None,
            write_mode: None,
            stream_config: None,
            agent_args: None,
            claude_args: None,
            codex_args: None,
            opencode_args: None,
            codex_network_access: None,
            required_ssh_targets: Vec::new(),
            required_ssh_profile: None,
            managed_proof: None,
            managed_proof_max_attempts: None,
            managed_proof_retry_backoff_secs: None,
            managed_proof_probe_timeout_secs: None,
            no_mcp: None,
            enable_tool_search: None,
            debounce_ms: None,
            links: vec![],
            auto_compact: None,
            queue_context_reset: None,
            scratch: None,
            per_component_convergence: None,
            gate_autoverify: None,
            clear_threshold: None,
            steering_debounce_ms: None,
            supervisor_auto_recycle: None,
            agent_change_restart: None,
            supervisor_auto_install: None,
            dogfood_mode: None,
            model_tier: None,
            pending_capture_guard: None,
            pending_done_guard: None,
            review_done_guard: None,
            auto_done: None,
            agent_doc_lint_dialect: None,
            hooks: std::collections::HashMap::new(),
            env: indexmap::IndexMap::new(),
            prompt_presets: PromptPresets::default(),
            free_text_execution: None,
            dispatch: None,
            agent_doc_env_inherit: None,
            cwd: None,
            queue: None,
            queue_active: None,
            queue_prompt_echo_max_chars: None,
            collaboration: None,
            security_review: None,
            pipeline: AgentDocPipeline::default(),
        };
        let body = "# Hello\n\nBody text.\n";
        let written = write(&fm, body).unwrap();
        let (fm2, body2) = parse(&written).unwrap();
        assert_eq!(fm2.session, fm.session);
        assert_eq!(fm2.agent, fm.agent);
        assert_eq!(fm2.model, fm.model);
        assert_eq!(fm2.claude_model, fm.claude_model);
        assert_eq!(fm2.codex_model, fm.codex_model);
        assert_eq!(fm2.opencode_model, fm.opencode_model);
        assert_eq!(fm2.branch, fm.branch);
        assert_eq!(fm2.collaboration, fm.collaboration);
        assert_eq!(fm2.security_review, fm.security_review);
        assert_eq!(body2, body);
    }

    #[test]
    fn repeated_parse_write_roundtrip_preserves_body_prefix() {
        let fm = Frontmatter {
            session: Some("abc".to_string()),
            agent: Some("codex".to_string()),
            ..Default::default()
        };
        let original = write(&fm, "## Status\n\nBody\n").unwrap();
        let mut current = original.clone();

        for _ in 0..3 {
            let (fm, body) = parse(&current).unwrap();
            assert_eq!(body, "## Status\n\nBody\n");
            current = write(&fm, body).unwrap();
        }

        let (fm, body) = parse(&current).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc"));
        assert_eq!(fm.agent.as_deref(), Some("codex"));
        assert_eq!(body, "## Status\n\nBody\n");
        assert_eq!(current, original);
    }

    #[test]
    fn write_default_frontmatter() {
        let fm = Frontmatter::default();
        let result = write(&fm, "body\n").unwrap();
        assert!(result.starts_with("---\n"));
        assert!(result.ends_with("---\nbody\n"));
    }

    #[test]
    fn write_preserves_body_content() {
        let fm = Frontmatter::default();
        let body = "# Title\n\nSome **markdown** with `code`.\n";
        let result = write(&fm, body).unwrap();
        assert!(result.contains("# Title"));
        assert!(result.contains("Some **markdown** with `code`."));
    }

    #[test]
    fn set_session_id_creates_frontmatter() {
        let content = "# No frontmatter\n\nJust body.\n";
        let result = set_session_id(content, "new-session").unwrap();
        let (fm, body) = parse(&result).unwrap();
        assert_eq!(fm.session.as_deref(), Some("new-session"));
        assert!(body.contains("# No frontmatter"));
    }

    #[test]
    fn set_session_id_updates_existing() {
        let content = "---\nsession: old-id\nagent: claude\n---\nBody\n";
        let result = set_session_id(content, "new-id").unwrap();
        let (fm, body) = parse(&result).unwrap();
        assert_eq!(fm.session.as_deref(), Some("new-id"));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert!(body.contains("Body"));
    }

    #[test]
    fn set_session_id_preserves_other_fields() {
        let content = "---\nsession: old\nagent: claude\nmodel: opus\nbranch: dev\n---\nBody\n";
        let result = set_session_id(content, "new").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.session.as_deref(), Some("new"));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert_eq!(fm.model.as_deref(), Some("opus"));
        assert_eq!(fm.branch.as_deref(), Some("dev"));
    }

    #[test]
    fn ensure_session_no_frontmatter() {
        let content = "# Hello\n\nBody.\n";
        let (updated, sid) = ensure_session(content).unwrap();
        // Should have generated a UUID
        assert_eq!(sid.len(), 36); // UUID v4 string length
        let (fm, body) = parse(&updated).unwrap();
        assert_eq!(fm.session.as_deref(), Some(sid.as_str()));
        assert!(body.contains("# Hello"));
    }

    #[test]
    fn ensure_session_null_session() {
        let content = "---\nsession:\nagent: claude\n---\nBody\n";
        let (updated, sid) = ensure_session(content).unwrap();
        assert_eq!(sid.len(), 36);
        let (fm, body) = parse(&updated).unwrap();
        assert_eq!(fm.session.as_deref(), Some(sid.as_str()));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert!(body.contains("Body"));
    }

    #[test]
    fn ensure_session_existing_session() {
        let content = "---\nagent_doc_session: existing-id\nagent: claude\n---\nBody\n";
        let (updated, sid) = ensure_session(content).unwrap();
        assert_eq!(sid, "existing-id");
        // Content should be unchanged
        assert_eq!(updated, content);
    }

    #[test]
    fn formatted_document_session_predicate_matches_init_rule() {
        let (needs, _) = parse("---\nagent_doc_format: template\n---\nBody\n").unwrap();
        assert!(needs.needs_session_for_formatted_document());

        let (existing, _) =
            parse("---\nagent_doc_session: existing\nagent_doc_format: template\n---\nBody\n")
                .unwrap();
        assert!(!existing.needs_session_for_formatted_document());

        let (plain, _) = parse("---\ntitle: notes\n---\nBody\n").unwrap();
        assert!(!plain.needs_session_for_formatted_document());
    }

    #[test]
    fn session_id_from_content_reads_canonical_and_legacy_fields() {
        assert_eq!(
            session_id_from_content("---\nagent_doc_session: canonical\n---\nBody\n").as_deref(),
            Some("canonical")
        );
        assert_eq!(
            session_id_from_content("---\nsession: legacy\n---\nBody\n").as_deref(),
            Some("legacy")
        );
    }

    #[test]
    fn session_id_from_content_returns_none_without_parseable_session() {
        assert_eq!(session_id_from_content("# Plain notes\n"), None);
        assert_eq!(
            session_id_from_content("---\nagent_doc_session: [unterminated\n---\nBody\n"),
            None
        );
    }

    #[test]
    fn parse_legacy_session_field() {
        // Old `session:` field should still parse via serde alias
        let content = "---\nsession: legacy-id\nagent: claude\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.session.as_deref(), Some("legacy-id"));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert!(body.contains("Body"));
    }

    #[test]
    fn parse_agent_doc_mode_canonical() {
        let content = "---\nagent_doc_mode: template\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.mode.as_deref(), Some("template"));
    }

    #[test]
    fn parse_mode_shorthand_alias() {
        let content = "---\nmode: template\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.mode.as_deref(), Some("template"));
    }

    #[test]
    fn parse_response_mode_legacy_alias() {
        let content = "---\nresponse_mode: template\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.mode.as_deref(), Some("template"));
    }

    #[test]
    fn write_uses_agent_doc_mode_field() {
        #[allow(deprecated)]
        let fm = Frontmatter {
            mode: Some("template".to_string()),
            ..Default::default()
        };
        let result = write(&fm, "body\n").unwrap();
        assert!(result.contains("agent_doc_mode:"));
        assert!(!result.contains("response_mode:"));
        assert!(!result.contains("\nmode:"));
    }

    #[test]
    fn write_uses_new_field_name() {
        let fm = Frontmatter {
            session: Some("test-id".to_string()),
            ..Default::default()
        };
        let result = write(&fm, "body\n").unwrap();
        assert!(result.contains("agent_doc_session:"));
        assert!(!result.contains("\nsession:"));
    }

    #[test]
    fn write_pending_capture_guard_roundtrip() {
        let fm = Frontmatter {
            pending_capture_guard: Some(PendingCaptureGuardMode::Strict),
            ..Default::default()
        };
        let written = write(&fm, "body\n").unwrap();
        assert!(written.contains("pending_capture_guard: strict"));
        let (parsed, _) = parse(&written).unwrap();
        assert_eq!(
            parsed.pending_capture_guard,
            Some(PendingCaptureGuardMode::Strict)
        );
    }

    #[test]
    fn write_pending_done_guard_roundtrip() {
        let fm = Frontmatter {
            pending_done_guard: Some(PendingCaptureGuardMode::Strict),
            ..Default::default()
        };
        let written = write(&fm, "body\n").unwrap();
        assert!(written.contains("pending_done_guard: strict"));
        let (parsed, _) = parse(&written).unwrap();
        assert_eq!(
            parsed.pending_done_guard,
            Some(PendingCaptureGuardMode::Strict)
        );
    }

    #[test]
    fn parse_review_done_guard_error_alias() {
        let content = "---\nreview_done_guard: error\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.review_done_guard, Some(PendingCaptureGuardMode::Strict));
    }

    #[test]
    fn write_review_done_guard_roundtrip() {
        let fm = Frontmatter {
            review_done_guard: Some(PendingCaptureGuardMode::Strict),
            ..Default::default()
        };
        let written = write(&fm, "body\n").unwrap();
        assert!(written.contains("review_done_guard: strict"));
        let (parsed, _) = parse(&written).unwrap();
        assert_eq!(
            parsed.review_done_guard,
            Some(PendingCaptureGuardMode::Strict)
        );
    }

    #[test]
    fn parse_auto_done_bool() {
        let content = "---\nauto_done: true\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.auto_done, Some(true));
    }

    #[test]
    fn per_component_convergence_round_trips_with_canonical_default_off_key() {
        let content = "---\nagent_doc_per_component_convergence: true\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(fm.per_component_convergence, Some(true));
        assert_eq!(body, "Body\n");

        let written = write(&fm, body).unwrap();
        assert!(written.contains("agent_doc_per_component_convergence: true"));
        assert_eq!(
            parse(&written).unwrap().0.per_component_convergence,
            Some(true)
        );
        assert_eq!(Frontmatter::default().per_component_convergence, None);
    }

    #[test]
    fn write_auto_done_roundtrip() {
        let fm = Frontmatter {
            auto_done: Some(true),
            ..Default::default()
        };
        let written = write(&fm, "Body\n").unwrap();
        assert!(written.contains("auto_done: true"));
        let (parsed, _) = parse(&written).unwrap();
        assert_eq!(parsed.auto_done, Some(true));
    }

    #[test]
    fn parse_prompt_presets_roundtrip() {
        let content = "---\nprompt_presets:\n  \"#1\": |\n    Today is 2026-04-25.\n    Keep the work tree clean.\n  release-check: |\n    Run cargo test.\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert_eq!(body, "Body\n");
        assert_eq!(
            fm.prompt_presets.get("#1").map(String::as_str),
            Some("Today is 2026-04-25.\nKeep the work tree clean.\n")
        );
        assert_eq!(
            fm.prompt_presets.get("release-check").map(String::as_str),
            Some("Run cargo test.")
        );

        let written = write(&fm, body).unwrap();
        let (parsed, body2) = parse(&written).unwrap();
        assert_eq!(body2, "Body\n");
        assert_eq!(parsed.prompt_presets, fm.prompt_presets);
    }

    #[test]
    fn prompt_presets_inherit_defaults_with_document_declarations_winning() {
        let (defaults, _) = parse(
            "---\npresets:\n  '#shared': project\n  '#project-only':\n    prompt: project body\n    runbook: runbooks/project.md\n---\n",
        )
        .unwrap();
        let (mut document, _) = parse(
            "---\npresets:\n  '#shared': document\n  '#project-only':\n  '#document-only': local\n---\n",
        )
        .unwrap();

        document
            .prompt_presets
            .inherit_defaults(&defaults.prompt_presets);

        assert_eq!(
            document.prompt_presets.get("#shared").map(String::as_str),
            Some("document")
        );
        assert!(document.prompt_presets.get("#project-only").is_none());
        assert_eq!(
            document.prompt_presets.unset_keys().collect::<Vec<_>>(),
            vec!["#project-only"]
        );
        assert_eq!(
            document
                .prompt_presets
                .get("#document-only")
                .map(String::as_str),
            Some("local")
        );
        assert_eq!(
            document.prompt_presets.keys().cloned().collect::<Vec<_>>(),
            vec!["#shared", "#document-only"]
        );
    }

    #[test]
    fn project_frontmatter_defaults_cover_all_fields_and_preserve_explicit_empty_overrides() {
        let mut defaults = FrontmatterDefaults::default();
        defaults
            .overlay_document(
                "---\nagent: claude\nmodel: outer-model\nagent_doc_mode: template\nlinks:\n  - outer.md\nenv:\n  OUTER: yes\npresets:\n  '#outer': outer\n  '#shared': outer\n---\n",
            )
            .unwrap();
        defaults
            .overlay_document(
                "---\nagent: codex\nmodel: nearest-model\nprompt_presets:\n  '#near': near\n  '#shared': near\n---\n",
            )
            .unwrap();

        let (fm, body) = defaults
            .parse(
                "---\nresponse_mode: append\nlinks: []\nenv: {}\npresets:\n  '#shared': document\n---\nBody\n",
            )
            .unwrap();

        assert_eq!(fm.agent.as_deref(), Some("codex"));
        assert_eq!(fm.model.as_deref(), Some("nearest-model"));
        assert_eq!(fm.mode.as_deref(), Some("append"));
        assert!(fm.links.is_empty(), "explicit empty list masks the default");
        assert!(fm.env.is_empty(), "explicit empty map masks the default");
        assert_eq!(
            fm.prompt_presets.get("#outer").map(String::as_str),
            Some("outer")
        );
        assert_eq!(
            fm.prompt_presets.get("#near").map(String::as_str),
            Some("near")
        );
        assert_eq!(
            fm.prompt_presets.get("#shared").map(String::as_str),
            Some("document")
        );
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn malformed_project_frontmatter_cannot_be_hidden_by_document_override() {
        let mut defaults = FrontmatterDefaults::default();
        let err = defaults
            .overlay_document("---\nagent_doc_format: definitely-invalid\n---\n")
            .unwrap_err();
        assert!(err.to_string().contains("definitely-invalid"));
    }

    #[test]
    fn effective_prompt_presets_interpolate_declared_values_recursively() {
        let (mut fm, _) = parse(
            "---\npresets:\n  '#generic': 'Check JIRA tickets for #project on {{#board}}'\n  '#project': AGENT\n  '#board': Core\n  '#literal': 'Keep #unknown and GH #123 literal'\n---\n",
        )
        .unwrap();

        fm.prompt_presets.resolve_nested_references().unwrap();

        assert_eq!(
            fm.prompt_presets.get("#generic").map(String::as_str),
            Some("Check JIRA tickets for AGENT on Core")
        );
        assert_eq!(
            fm.prompt_presets.get("#literal").map(String::as_str),
            Some("Keep #unknown and GH #123 literal")
        );
    }

    #[test]
    fn nested_prompt_preset_references_fail_closed_on_missing_unset_and_cycles() {
        let (mut missing, _) =
            parse("---\npresets:\n  '#generic': 'Use {{#missing}}'\n---\n").unwrap();
        let err = missing
            .prompt_presets
            .resolve_nested_references()
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown nested macro reference #missing"),
            "{err:#}"
        );

        let (mut unset, _) =
            parse("---\npresets:\n  '#generic': 'Use #project'\n  '#project':\n---\n").unwrap();
        let err = unset
            .prompt_presets
            .resolve_nested_references()
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("nested macro reference #project has no value"),
            "{err:#}"
        );

        let (mut cyclic, _) = parse(
            "---\npresets:\n  '#first': '#second'\n  '#second': '#third'\n  '#third': '#first'\n---\n",
        )
        .unwrap();
        let err = cyclic
            .prompt_presets
            .resolve_nested_references()
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("#first -> #second -> #third -> #first"),
            "{err:#}"
        );
    }

    /// A tab-only line between `presets:` and the next map entry is not YAML
    /// indentation. The scan error stays `found character that cannot start any
    /// token`, and both the error text and the excerpt name the tab at the
    /// reported line and column instead of painting a blank line.
    #[test]
    fn tab_only_line_between_presets_and_the_next_map_entry_names_the_tab() {
        let content = "\
---
agent_doc_session: sample
agent: grok
queue: stop
model: haiku
presets:
\t
  '#a': stay
---
body
";
        assert!(
            parse(content).is_err(),
            "a tab is not legal YAML indentation"
        );
        let spaced = content.replacen('\t', "  ", 1);
        assert!(
            parse(&spaced).is_ok(),
            "a space remains ordinary indentation: {spaced:?}"
        );
        match parse_for_startup("doc.md", content) {
            StartupFrontmatter::Repaired { repaired_yaml, .. } => {
                assert!(
                    !repaired_yaml.contains('\t'),
                    "startup recovery still rewrites a leading tab: {repaired_yaml:?}"
                );
            }
            other => panic!("startup recovery must still repair a leading tab, got {other:?}"),
        }

        let project = crate::project_config::ProjectConfig::default();
        let ctx = SshResolverContext {
            project: &project,
            doc_relative: "",
            file_display: "doc.md",
        };
        let message = parse_with_ssh_resolver(content, &ctx)
            .unwrap_err()
            .to_string();
        let (error_text, excerpt) = message
            .split_once("Frontmatter excerpt:\n")
            .unwrap_or_else(|| panic!("missing excerpt:\n{message}"));
        assert!(
            error_text.contains("found character that cannot start any token"),
            "{message}"
        );
        assert!(error_text.contains("tab at line 6 column 1"), "{message}");
        assert!(excerpt.contains("> 6 | \\t"), "{message}");
        assert!(excerpt.contains("tab at line 6 column 1"), "{message}");
        assert!(
            message.contains("add `--force-disk` when no editor has the document open"),
            "{message}"
        );
        assert!(
            !excerpt.lines().any(|line| line.trim_end() == "> 6 |"),
            "{message}"
        );
    }

    /// Another invisible character the scanner refuses is named by its code
    /// point. A space on a neighboring line stays ordinary indentation.
    #[test]
    fn excerpt_names_a_non_tab_invisible_character_by_code_point() {
        let yaml = "presets:\n\u{000C}\n  '#a': stay\n";
        let excerpt = render_frontmatter_excerpt(yaml, 2, 1, true).unwrap();
        assert!(excerpt.text.contains("> 2 | \\u{000C}"), "{}", excerpt.text);
        assert_eq!(
            excerpt.rejected_invisible.as_deref(),
            Some("U+000C at line 2 column 1")
        );
        assert!(
            excerpt.text.contains("U+000C at line 2 column 1"),
            "{}",
            excerpt.text
        );

        let spaced = render_frontmatter_excerpt("presets:\n  '#a': stay\n", 2, 3, true).unwrap();
        assert!(
            spaced.text.contains("> 2 |   '#a': stay"),
            "{}",
            spaced.text
        );
        assert!(spaced.rejected_invisible.is_none(), "{}", spaced.text);
        assert!(!spaced.text.contains('\\'), "{}", spaced.text);
    }

    /// `#resetclosedactor` (GH #69 §2): the invalid-frontmatter error names the
    /// only command that can apply a fix to a crdt-write document.
    #[test]
    fn invalid_frontmatter_error_names_reset_from_current() {
        let err = parse("---\nagent_doc_session: [unclosed\n---\nBody\n").unwrap_err();
        let message = contextualize_parse_error("doc.md", err).to_string();
        assert!(
            message.contains("agent-doc reset doc.md --from-current --preserve-session"),
            "{message}"
        );
    }

    /// `#presetshape` (GH #69 §1): the reported structured preset used to be a
    /// fatal `invalid type: map, expected a string` that made `mode` and
    /// `session-check` unable to read the document. It now parses, resolves
    /// its `prompt:` as the body, round-trips verbatim, and warns about the
    /// fields it does not use.
    #[test]
    fn a_structured_prompt_preset_parses_and_round_trips() {
        let content = "---\nagent_doc_session: s\nprompt_presets:\n  triage:\n    prompt: |\n      Triage {issue}.\n    response: |\n      {issue}\n  plain: do it\n  odd:\n    - a list\n---\nBody\n";
        let (fm, body) = parse(content).expect("structured preset must not be fatal");
        assert_eq!(
            fm.prompt_presets.get("triage").map(String::as_str),
            Some("Triage {issue}.\n")
        );
        assert_eq!(
            fm.prompt_presets.get("plain").map(String::as_str),
            Some("do it")
        );
        assert!(
            fm.prompt_presets.get("odd").is_none(),
            "unsupported shape does not resolve"
        );

        let diagnostics = fm.prompt_presets.diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|d| d.contains("triage") && d.contains("response")),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.contains("odd") && d.contains("{prompt: <string>}")),
            "{diagnostics:?}"
        );

        let written = write(&fm, body).unwrap();
        let (reparsed, _) = parse(&written).unwrap();
        assert_eq!(reparsed.prompt_presets, fm.prompt_presets, "{written}");
        assert!(
            written.contains("response"),
            "structured form kept: {written}"
        );
    }

    #[test]
    fn agent_specific_prompt_presets_select_override_and_fallback() {
        let codex = "---\nagent: codex\npresets:\n  '#scalar': all agents\n  '#review':\n    default: shared review\n    codex: codex review\n    claude: claude review\n  '#legacy':\n    prompt: legacy fallback\n    codex: codex legacy\n---\nBody\n";
        let (codex_fm, body) = parse(codex).unwrap();
        assert_eq!(
            codex_fm.prompt_presets.get("#scalar").map(String::as_str),
            Some("all agents")
        );
        assert_eq!(
            codex_fm.prompt_presets.get("#review").map(String::as_str),
            Some("codex review")
        );
        assert_eq!(
            codex_fm.prompt_presets.get("#legacy").map(String::as_str),
            Some("codex legacy")
        );
        assert!(codex_fm.prompt_presets.diagnostics().is_empty());

        let written = write(&codex_fm, body).unwrap();
        assert!(written.contains("default: shared review"), "{written}");
        assert!(written.contains("claude: claude review"), "{written}");

        let grok = codex.replacen("agent: codex", "agent: grok", 1);
        let (grok_fm, _) = parse(&grok).unwrap();
        assert_eq!(
            grok_fm.prompt_presets.get("#review").map(String::as_str),
            Some("shared review")
        );
        assert_eq!(
            grok_fm.prompt_presets.get("#legacy").map(String::as_str),
            Some("legacy fallback")
        );
    }

    #[test]
    fn invalid_agent_specific_guidance_warns_and_uses_default() {
        let content = "---\nagent: codex\npresets:\n  '#review':\n    default: shared review\n    codex:\n      - not text\n    other: ignored\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(
            fm.prompt_presets.get("#review").map(String::as_str),
            Some("shared review")
        );
        let diagnostics = fm.prompt_presets.diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|warning| warning.contains("#review.codex") && warning.contains("string")),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|warning| warning.contains("ignored field(s): other")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn reviewers_sequence_is_a_roster_and_unknown_names_drop() {
        let content = "---\npresets:\n  '#adversarial':\n    default: review the tree\n    reviewers:\n      - claude\n      - Codex\n      - nope\n      - claude\n  '#bad':\n    default: review\n    reviewers: claude+codex\n  '#typed':\n    default: review\n    reviewers:\n      - grok\n      - 1\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(
            fm.prompt_presets.reviewers("#adversarial"),
            vec!["claude".to_string(), "codex".to_string()]
        );
        assert!(fm.prompt_presets.reviewers("#missing").is_empty());
        let diagnostics = fm.prompt_presets.diagnostics();
        assert!(
            diagnostics.iter().any(|warning| {
                warning.contains("#adversarial.reviewers") && warning.contains("nope")
            }),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|warning| warning.contains("#bad.reviewers") && warning.contains("sequence")),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|warning| warning.contains("#typed.reviewers")
                    && warning.contains("non-strings")),
            "{diagnostics:?}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|warning| warning.contains("ignored field(s): reviewers")),
            "{diagnostics:?}"
        );
        assert_eq!(
            fm.prompt_presets.reviewers("#typed"),
            vec!["grok".to_string()]
        );
    }

    #[test]
    fn structured_preset_runbook_is_metadata_and_scalar_promotion_preserves_prompt() {
        let content = "---\npresets:\n  '#release': release + publish\n  '#review':\n    prompt: review carefully\n    runbook: runbooks/review.md\n---\nBody\n";
        let (mut fm, body) = parse(content).unwrap();
        assert_eq!(
            fm.prompt_presets.runbook("#review"),
            Some("runbooks/review.md")
        );
        assert!(fm.prompt_presets.diagnostics().is_empty());

        fm.prompt_presets
            .set_runbook("#release", "runbooks/release.md".into())
            .unwrap();
        assert_eq!(
            fm.prompt_presets.get("#release").unwrap(),
            "release + publish"
        );
        assert_eq!(
            fm.prompt_presets.runbook("#release"),
            Some("runbooks/release.md")
        );

        let written = write_preserving(content, &fm, body).unwrap();
        assert!(
            written.contains("presets:"),
            "operator spelling preserved: {written}"
        );
        let (reparsed, _) = parse(&written).unwrap();
        assert_eq!(reparsed.prompt_presets, fm.prompt_presets);
    }

    #[test]
    fn a_preset_key_typed_without_a_value_never_gains_one() {
        // `#presetnullblank`, reported 2026-09-11: the operator wrote a
        // `prompt_presets` entry and agent-doc reverted the value they were typing
        // to the empty string. Reading YAML null as `""` made the next write emit
        // `'#key': ''` — an agent-authored value competing with the real one.
        let content = "---\nprompt_presets:\n  '#rebase-conflicts':\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();

        assert!(
            fm.prompt_presets.get("#rebase-conflicts").is_none(),
            "a key still being typed is not a preset with an empty body"
        );
        assert_eq!(
            fm.prompt_presets.unset_keys().collect::<Vec<_>>(),
            vec!["#rebase-conflicts"],
            "but the key itself must survive — dropping it would delete the \
             operator's half-typed line on the next write"
        );

        let written = write(&fm, body).unwrap();
        assert!(
            !written.contains("''"),
            "no empty value may be materialized: {written}"
        );

        // And it is stable: re-parsing the written form yields the same state, so
        // repeated cycles never drift the operator's line.
        let (reparsed, _) = parse(&written).unwrap();
        assert_eq!(reparsed.prompt_presets, fm.prompt_presets);
        assert_eq!(write(&reparsed, body).unwrap(), written);
    }

    #[test]
    fn a_managed_write_leaves_untouched_frontmatter_bytes_alone() {
        // `#presetnullblank`, remaining half: a cycle that only advances the
        // pipeline tracker must not rewrite lines the operator is mid-keystroke
        // on. `write()` re-serialized the whole struct, so it stripped the
        // operator's quoting and turned the bare `'#k':` they had just typed into
        // `'#k': null` — same YAML document, different bytes, still racing the
        // value being typed.
        let content = concat!(
            "---\n",
            "# session notes\n",
            "agent_doc_session: abc-123\n",
            "agent: 'claude'\n",
            "prompt_presets:\n",
            "  '#rebase-conflicts':\n",
            "  '#release': |\n",
            "    Run cargo test.\n",
            "queue: start\n",
            "---\n",
            "Body\n"
        );
        let updated =
            set_pipeline_state(content, Some("cycle-1"), Some("preflight"), None, None).unwrap();

        assert!(
            updated.contains("agent: 'claude'"),
            "operator quoting preserved: {updated}"
        );
        assert!(
            updated.contains("  '#rebase-conflicts':\n"),
            "half-typed preset key preserved verbatim: {updated}"
        );
        assert!(
            !updated.contains("null"),
            "no agent-authored null materialized: {updated}"
        );
        assert!(
            updated.contains("# session notes"),
            "frontmatter comment preserved: {updated}"
        );
        assert!(updated.contains("run_id: cycle-1"), "{updated}");

        // The pipeline block is the ONLY difference: clearing it returns the
        // document to its original bytes.
        assert_eq!(clear_pipeline_state(&updated).unwrap(), content);
    }

    #[test]
    fn a_changed_key_is_rerendered_in_place_and_a_new_key_is_appended() {
        let content = "---\nagent_doc_session: 'old-id'\nagent: claude\n---\nBody\n";
        let updated = set_session_id(content, "new-id").unwrap();
        assert_eq!(
            updated, "---\nagent_doc_session: new-id\nagent: claude\n---\nBody\n",
            "the changed key is re-rendered in place; the rest is untouched"
        );

        let with_tmux = set_tmux_session(&updated, "sess").unwrap();
        assert_eq!(
            with_tmux,
            "---\nagent_doc_session: new-id\nagent: claude\ntmux_session: sess\n---\nBody\n",
            "a key the document did not have is appended before the closing fence"
        );
    }

    #[test]
    fn a_retired_key_is_still_dropped_by_the_preserving_write() {
        // `queue_active` is deliberately folded onto the canonical `queue` control
        // on write. Byte preservation must not resurrect it.
        let content = "---\nqueue_active: true\nagent: claude\n---\nBody\n";
        let updated = merge_queue_state(content, true).unwrap();
        assert!(!updated.contains("queue_active"), "{updated}");
        assert!(updated.contains("queue: start"), "{updated}");
        assert!(updated.contains("agent: claude"), "{updated}");
    }

    #[test]
    fn an_unpreservable_frontmatter_falls_back_to_full_reserialization() {
        // A multi-line flow collection starting at column 0 cannot be attributed to
        // a single key block byte-for-byte, so the write path falls back to
        // `write()` rather than guess which bytes belong to whom.
        let content =
            "---\nrequired_ssh_targets: [\n  alpha,\n  beta,\n]\nagent: claude\n---\nBody\n";
        let updated = set_session_id(content, "id-1").unwrap();
        let (parsed, body) = parse(&updated).unwrap();
        assert_eq!(body, "Body\n");
        assert_eq!(parsed.session.as_deref(), Some("id-1"));
        assert_eq!(parsed.required_ssh_targets, vec!["alpha", "beta"]);
        assert_eq!(parsed.agent.as_deref(), Some("claude"));

        // And a document with no frontmatter at all still gets one created.
        let created = set_session_id("Body only\n", "id-2").unwrap();
        assert!(
            created.starts_with("---\nagent_doc_session: id-2\n"),
            "{created}"
        );
        assert!(created.ends_with("Body only\n"), "{created}");
    }

    /// `#queuegokeep`: activating a queue that is already `go` keeps `go`. The
    /// free-text strike (`#ftstrike`) strips the marker token and then
    /// re-activates through `merge_queue_state(.., true)`, which rewrote
    /// `queue: go` as `start`, the supervisor-scoped first-head trigger, so the
    /// in-session drain stopped once the marker token was gone.
    #[test]
    fn activating_a_go_queue_keeps_go() {
        let go = "---\nagent: claude\nqueue: go\n---\nBody\n";
        assert_eq!(merge_queue_state(go, true).unwrap(), go);
        let start = "---\nagent: claude\nqueue: start\n---\nBody\n";
        assert_eq!(merge_queue_state(start, true).unwrap(), start);
        let stopped = "---\nagent: claude\nqueue: stop\n---\nBody\n";
        assert!(
            merge_queue_state(stopped, true)
                .unwrap()
                .contains("queue: go\n"),
            "a legacy stop is no control, so activation materializes the default go"
        );
        assert!(
            !merge_queue_state(go, false).unwrap().contains("queue:"),
            "a drain clears the control (#queuestopremove)"
        );
    }

    /// `#presetrevert`: an operator copying a `prompt_presets` line to rename it
    /// briefly repeats a NESTED key. Queue maintenance writing `queue:` in that
    /// window used to fall back to full re-serialisation, which dropped the
    /// pasted line and the quotes on every other preset, so the operator's next
    /// keystrokes landed in the original line.
    #[test]
    fn a_queue_write_keeps_a_mid_edit_duplicate_preset_line() {
        let content = concat!(
            "---\n",
            "agent: claude\n",
            "prompt_presets:\n",
            "  '#do-backlog': '/goal do backlog items'\n",
            "  '#gh-fix': 'fix then close'\n",
            "  '#gh-fix': 'fix then close'\n",
            "  '#self': agent-doc-bugs.md\n",
            "queue: start\n",
            "---\n",
            "Body\n",
        );
        for updated in [
            merge_queue_state(content, true).unwrap(),
            merge_queue_control(content, "go").unwrap(),
            clear_queue_control(content).unwrap(),
        ] {
            let expected_presets = concat!(
                "prompt_presets:\n",
                "  '#do-backlog': '/goal do backlog items'\n",
                "  '#gh-fix': 'fix then close'\n",
                "  '#gh-fix': 'fix then close'\n",
                "  '#self': agent-doc-bugs.md\n",
            );
            assert!(updated.contains(expected_presets), "{updated}");
            assert!(updated.starts_with("---\nagent: claude\n"), "{updated}");
            assert!(updated.ends_with("---\nBody\n"), "{updated}");
        }
        assert!(
            merge_queue_control(content, "go")
                .unwrap()
                .contains("queue: go\n---")
        );
        assert!(!clear_queue_control(content).unwrap().contains("queue:"));
    }

    #[test]
    fn repeated_managed_writes_never_drift_the_operators_frontmatter() {
        let content = concat!(
            "---\n",
            "agent_doc_session: abc-123\n",
            "agent: 'claude'\n",
            "prompt_presets:\n",
            "  '#half-typed':\n",
            "---\n",
            "Body\n"
        );
        let mut current = content.to_string();
        for i in 0..5 {
            current = set_pipeline_state(&current, Some(&format!("cycle-{i}")), None, None, None)
                .unwrap();
            current = clear_pipeline_state(&current).unwrap();
        }
        assert_eq!(current, content, "five managed cycles left the bytes alone");
    }

    #[test]
    fn an_explicitly_empty_preset_is_kept_distinct_from_an_unset_one() {
        // The operator CAN deliberately write an empty preset. That is a value they
        // typed, so it must survive as one and must not be confused with a key that
        // has no value yet.
        let content = "---\nprompt_presets:\n  '#deliberate': ''\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();

        assert_eq!(
            fm.prompt_presets.get("#deliberate").map(String::as_str),
            Some("")
        );
        assert!(fm.prompt_presets.unset_keys().next().is_none());

        let written = write(&fm, body).unwrap();
        assert!(written.contains("''"), "{written}");
        let (reparsed, _) = parse(&written).unwrap();
        assert_eq!(reparsed.prompt_presets, fm.prompt_presets);
    }

    #[test]
    fn an_unset_preset_key_does_not_hide_the_ones_around_it() {
        let content =
            "---\nprompt_presets:\n  '#a': done\n  '#half':\n  '#b': also done\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();

        assert_eq!(
            fm.prompt_presets.get("#a").map(String::as_str),
            Some("done")
        );
        assert_eq!(
            fm.prompt_presets.get("#b").map(String::as_str),
            Some("also done")
        );
        assert_eq!(fm.prompt_presets.len(), 2, "only valued presets resolve");
        assert_eq!(
            fm.prompt_presets.unset_keys().collect::<Vec<_>>(),
            vec!["#half"]
        );
        assert!(
            !fm.prompt_presets.is_empty(),
            "a document holding only declared keys still has frontmatter to write"
        );
    }

    #[test]
    fn a_frontmatter_holding_only_an_unset_preset_key_is_not_serialized_away() {
        // `is_empty` keys off declared entries, not resolved ones: otherwise
        // `skip_serializing_if` would drop the operator's line entirely.
        let content = "---\nprompt_presets:\n  '#half':\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();

        let written = write(&fm, body).unwrap();
        assert!(
            written.contains("#half"),
            "operator line deleted: {written}"
        );
    }

    #[test]
    fn resolve_prompt_preset_key_accepts_bare_hashtag_alias() {
        let mut prompt_presets = indexmap::IndexMap::new();
        prompt_presets.insert("#spec-test".to_string(), "Run checks.".to_string());
        prompt_presets.insert("release-check".to_string(), "Publish.".to_string());

        assert_eq!(
            resolve_prompt_preset_key(&prompt_presets, "spec-test").as_deref(),
            Some("#spec-test")
        );
        assert_eq!(
            resolve_prompt_preset_key(&prompt_presets, "#spec-test").as_deref(),
            Some("#spec-test")
        );
        assert_eq!(
            resolve_prompt_preset_key(&prompt_presets, "release-check").as_deref(),
            Some("release-check")
        );
        assert!(resolve_prompt_preset_key(&prompt_presets, "missing").is_none());
    }

    // --- resolve_mode tests ---

    #[test]
    fn resolve_mode_defaults() {
        let fm = Frontmatter::default();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Template);
        assert_eq!(resolved.write, AgentDocWrite::Crdt);
    }

    #[test]
    fn resolve_mode_from_deprecated_append() {
        let content = "---\nagent_doc_mode: append\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Append);
        assert_eq!(resolved.write, AgentDocWrite::Crdt);
    }

    #[test]
    fn resolve_mode_from_deprecated_template() {
        let content = "---\nagent_doc_mode: template\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Template);
        assert_eq!(resolved.write, AgentDocWrite::Crdt);
    }

    #[test]
    fn resolve_mode_from_deprecated_stream() {
        let content = "---\nagent_doc_mode: stream\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Template);
        assert_eq!(resolved.write, AgentDocWrite::Crdt);
    }

    #[test]
    fn resolve_mode_new_fields_override_deprecated() {
        let content = "---\nagent_doc_mode: append\nagent_doc_format: template\nagent_doc_write: merge\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Template);
        assert_eq!(resolved.write, AgentDocWrite::Merge);
    }

    #[test]
    fn resolve_mode_explicit_new_fields_only() {
        let content = "---\nagent_doc_format: append\nagent_doc_write: crdt\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Append);
        assert_eq!(resolved.write, AgentDocWrite::Crdt);
    }

    #[test]
    fn resolve_mode_partial_new_field_format_only() {
        let content = "---\nagent_doc_format: append\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Append);
        assert_eq!(resolved.write, AgentDocWrite::Crdt); // default
    }

    #[test]
    fn resolve_mode_partial_new_field_write_only() {
        let content = "---\nagent_doc_write: merge\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        let resolved = fm.resolve_mode();
        assert_eq!(resolved.format, AgentDocFormat::Template); // default
        assert_eq!(resolved.write, AgentDocWrite::Merge);
    }

    #[test]
    fn resolve_mode_helper_methods() {
        let fm = Frontmatter::default();
        let resolved = fm.resolve_mode();
        assert!(resolved.is_template());
        assert!(!resolved.is_append());
        assert!(resolved.is_crdt());
    }

    #[test]
    fn content_uses_crdt_write_for_append_mode() {
        let content = "---\nagent_doc_mode: append\n---\nBody\n";
        assert!(content_uses_crdt_write(content));
    }

    #[test]
    fn content_uses_crdt_write_for_template_mode() {
        let content = "---\nagent_doc_mode: template\n---\nBody\n";
        assert!(content_uses_crdt_write(content));
    }

    #[test]
    fn content_uses_crdt_write_for_explicit_crdt() {
        let content = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\nBody\n";
        assert!(content_uses_crdt_write(content));
    }

    #[test]
    fn content_uses_crdt_write_false_for_merge() {
        let content = "---\nagent_doc_format: template\nagent_doc_write: merge\n---\nBody\n";
        assert!(!content_uses_crdt_write(content));
    }

    #[test]
    fn content_uses_crdt_write_false_on_parse_failure() {
        let content = "---\nagent_doc_write: [\n---\nBody\n";
        assert!(!content_uses_crdt_write(content));
    }

    #[test]
    fn parse_new_format_field() {
        let content = "---\nagent_doc_format: template\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.format, Some(AgentDocFormat::Template));
    }

    #[test]
    fn parse_new_write_field() {
        let content = "---\nagent_doc_write: crdt\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.write_mode, Some(AgentDocWrite::Crdt));
    }

    #[test]
    fn write_uses_new_format_write_fields() {
        let fm = Frontmatter {
            format: Some(AgentDocFormat::Template),
            write_mode: Some(AgentDocWrite::Crdt),
            ..Default::default()
        };
        let result = write(&fm, "body\n").unwrap();
        assert!(result.contains("agent_doc_format:"));
        assert!(result.contains("agent_doc_write:"));
        assert!(!result.contains("agent_doc_mode:"));
    }

    #[test]
    fn set_format_and_write_clears_deprecated_mode() {
        let content = "---\nagent_doc_mode: stream\n---\nBody\n";
        let result =
            set_format_and_write(content, AgentDocFormat::Template, AgentDocWrite::Crdt).unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert!(fm.mode.is_none());
        assert_eq!(fm.format, Some(AgentDocFormat::Template));
        assert_eq!(fm.write_mode, Some(AgentDocWrite::Crdt));
    }

    // --- merge_fields tests ---

    #[test]
    fn merge_fields_adds_new_field() {
        let content = "---\nagent_doc_session: abc\n---\nBody\n";
        let result = merge_fields(content, "model: opus").unwrap();
        let (fm, body) = parse(&result).unwrap();
        assert_eq!(fm.session.as_deref(), Some("abc"));
        assert_eq!(fm.model.as_deref(), Some("opus"));
        assert!(body.contains("Body"));
    }

    #[test]
    fn merge_fields_updates_existing_field() {
        let content = "---\nagent_doc_session: abc\nmodel: sonnet\n---\nBody\n";
        let result = merge_fields(content, "model: opus").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.model.as_deref(), Some("opus"));
        assert_eq!(fm.session.as_deref(), Some("abc"));
    }

    #[test]
    fn merge_fields_multiple_fields() {
        let content = "---\nagent_doc_session: abc\n---\nBody\n";
        let result = merge_fields(content, "model: opus\nagent: claude\nbranch: main").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.model.as_deref(), Some("opus"));
        assert_eq!(fm.agent.as_deref(), Some("claude"));
        assert_eq!(fm.branch.as_deref(), Some("main"));
    }

    #[test]
    fn merge_fields_format_enum() {
        let content = "---\nagent_doc_session: abc\n---\nBody\n";
        let result = merge_fields(content, "agent_doc_format: append").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.format, Some(AgentDocFormat::Append));
    }

    #[test]
    fn merge_fields_write_enum() {
        let content = "---\nagent_doc_session: abc\n---\nBody\n";
        let result = merge_fields(content, "agent_doc_write: merge").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.write_mode, Some(AgentDocWrite::Merge));
    }

    #[test]
    fn merge_fields_ignores_unknown() {
        let content = "---\nagent_doc_session: abc\n---\nBody\n";
        let result = merge_fields(content, "unknown_field: value\nmodel: opus").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.model.as_deref(), Some("opus"));
    }

    #[test]
    fn merge_fields_preserves_body() {
        let content = "---\nagent_doc_session: abc\n---\n# Title\n\nSome **markdown** content.\n";
        let result = merge_fields(content, "model: opus").unwrap();
        assert!(result.contains("# Title"));
        assert!(result.contains("Some **markdown** content."));
    }

    #[test]
    fn set_format_and_write_clears_deprecated() {
        let content = "---\nagent_doc_mode: append\n---\nBody\n";
        let result =
            set_format_and_write(content, AgentDocFormat::Template, AgentDocWrite::Crdt).unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert!(fm.mode.is_none());
        assert_eq!(fm.format, Some(AgentDocFormat::Template));
        assert_eq!(fm.write_mode, Some(AgentDocWrite::Crdt));
    }

    #[test]
    fn hooks_roundtrip() {
        let content = "---\nhooks:\n  session_start:\n    - \"echo start {{session_id}}\"\n  post_write:\n    - \"notify {{file}}\"\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(
            fm.hooks.get("session_start"),
            Some(&vec!["echo start {{session_id}}".to_string()])
        );
        assert_eq!(
            fm.hooks.get("post_write"),
            Some(&vec!["notify {{file}}".to_string()])
        );
    }

    #[test]
    fn hooks_omitted_when_empty() {
        let fm = Frontmatter::default();
        let result = write(&fm, "body\n").unwrap();
        assert!(!result.contains("hooks"));
    }

    #[test]
    fn hooks_absent_parses_as_empty() {
        let content = "---\nsession: abc\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert!(fm.hooks.is_empty());
    }

    #[test]
    fn parse_no_mcp_field() {
        let content = "---\nno_mcp: true\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.no_mcp, Some(true));
    }

    #[test]
    fn parse_enable_tool_search_field() {
        let content = "---\nenable_tool_search: true\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.enable_tool_search, Some(true));
    }

    #[test]
    fn parse_missing_flags_default_none() {
        let content = "---\nsession: abc\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert!(fm.no_mcp.is_none());
        assert!(fm.enable_tool_search.is_none());
    }

    #[test]
    fn parse_env_map() {
        let content = "---\nenv:\n  FOO: bar\n  BAZ: \"$(echo hello)\"\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.env.len(), 2);
        assert_eq!(fm.env["FOO"], Some("bar".to_string()));
        assert_eq!(fm.env["BAZ"], Some("$(echo hello)".to_string()));
        // Verify order is preserved
        let keys: Vec<&String> = fm.env.keys().collect();
        assert_eq!(keys, vec!["FOO", "BAZ"]);
    }

    #[test]
    fn parse_env_empty_default() {
        let content = "---\nsession: abc\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert!(fm.env.is_empty());
    }

    #[test]
    fn parse_env_unset_via_null() {
        let content = "---\nenv:\n  SET_ME: value\n  UNSET_ME: null\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.env.len(), 2);
        assert_eq!(fm.env["SET_ME"], Some("value".to_string()));
        assert_eq!(fm.env["UNSET_ME"], None);
    }

    #[test]
    fn write_roundtrip_with_env() {
        let mut env: indexmap::IndexMap<String, Option<String>> = indexmap::IndexMap::new();
        env.insert("KEY1".to_string(), Some("value1".to_string()));
        env.insert("KEY2".to_string(), Some("$KEY1".to_string()));
        env.insert("KEY3".to_string(), None);
        let fm = Frontmatter {
            env,
            ..Default::default()
        };
        let written = write(&fm, "body\n").unwrap();
        let (fm2, _) = parse(&written).unwrap();
        assert_eq!(fm2.env.len(), 3);
        assert_eq!(fm2.env["KEY1"], Some("value1".to_string()));
        assert_eq!(fm2.env["KEY2"], Some("$KEY1".to_string()));
        assert_eq!(fm2.env["KEY3"], None);
    }

    #[test]
    fn parse_agent_args_field() {
        let content = "---\nagent_args: \"--json -s workspace-write\"\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.agent_args.as_deref(), Some("--json -s workspace-write"));
        assert!(fm.claude_args.is_none());
        assert!(fm.codex_args.is_none());
        assert!(fm.opencode_args.is_none());
    }

    #[test]
    fn parse_agent_args_and_harness_aliases() {
        let content = "---\nagent_args: \"--json\"\nclaude_args: \"--dangerously-skip-permissions\"\ncodex_args: \"-s danger-full-access\"\nopencode_args: \"--dangerously-skip-permissions\"\ncodex_network_access: enabled\nrequired_ssh_targets:\n  - sampleorders-server\nmanaged_proof: true\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.agent_args.as_deref(), Some("--json"));
        assert_eq!(
            fm.claude_args.as_deref(),
            Some("--dangerously-skip-permissions")
        );
        assert_eq!(fm.codex_args.as_deref(), Some("-s danger-full-access"));
        assert_eq!(
            fm.opencode_args.as_deref(),
            Some("--dangerously-skip-permissions")
        );
        assert_eq!(fm.codex_network_access, Some(CodexNetworkAccess::Enabled));
        assert_eq!(
            fm.required_ssh_targets,
            vec!["sampleorders-server".to_string()]
        );
        assert_eq!(fm.managed_proof, Some(true));
    }

    #[test]
    fn write_roundtrip_agent_args() {
        let fm = Frontmatter {
            agent_args: Some("--json -s workspace-write".to_string()),
            codex_args: Some("-s danger-full-access".to_string()),
            opencode_args: Some("--dangerously-skip-permissions".to_string()),
            codex_network_access: Some(CodexNetworkAccess::Enabled),
            required_ssh_targets: vec!["sampleorders-server".to_string()],
            managed_proof: Some(true),
            ..Default::default()
        };
        let written = write(&fm, "body\n").unwrap();
        let (fm2, _) = parse(&written).unwrap();
        assert_eq!(fm2.agent_args.as_deref(), Some("--json -s workspace-write"));
        assert_eq!(fm2.codex_args.as_deref(), Some("-s danger-full-access"));
        assert_eq!(
            fm2.opencode_args.as_deref(),
            Some("--dangerously-skip-permissions")
        );
        assert_eq!(fm2.codex_network_access, Some(CodexNetworkAccess::Enabled));
        assert_eq!(
            fm2.required_ssh_targets,
            vec!["sampleorders-server".to_string()]
        );
        assert_eq!(fm2.managed_proof, Some(true));
    }

    #[test]
    fn merge_fields_agent_args() {
        let content = "---\nclaude_args: old\ncodex_args: old-codex\nopencode_args: old-opencode\n---\nBody\n";
        let result = merge_fields(content, "agent_args: new").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.agent_args.as_deref(), Some("new"));
        assert_eq!(fm.claude_args.as_deref(), Some("old"));
        assert_eq!(fm.codex_args.as_deref(), Some("old-codex"));
        assert_eq!(fm.opencode_args.as_deref(), Some("old-opencode"));
    }

    #[test]
    fn merge_fields_codex_args() {
        let content = "---\nagent_args: old\n---\nBody\n";
        let result = merge_fields(content, "codex_args: new").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.agent_args.as_deref(), Some("old"));
        assert_eq!(fm.codex_args.as_deref(), Some("new"));
    }

    #[test]
    fn merge_fields_opencode_args() {
        let content = "---\nagent_args: old\n---\nBody\n";
        let result = merge_fields(content, "opencode_args: new").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.agent_args.as_deref(), Some("old"));
        assert_eq!(fm.opencode_args.as_deref(), Some("new"));
    }

    #[test]
    fn merge_fields_codex_network_access() {
        let content = "Body\n";
        let result = merge_fields(content, "codex_network_access: disabled").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.codex_network_access, Some(CodexNetworkAccess::Disabled));
    }

    #[test]
    fn merge_fields_required_ssh_targets() {
        let content = "Body\n";
        let result = merge_fields(
            content,
            "required_ssh_targets:\n  - sampleorders-server\n  - root@50.28.2.199",
        )
        .unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(
            fm.required_ssh_targets,
            vec![
                "sampleorders-server".to_string(),
                "root@50.28.2.199".to_string(),
            ]
        );
    }

    #[test]
    fn merge_fields_managed_proof() {
        let result = merge_fields("Body\n", "managed_proof: true").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.managed_proof, Some(true));
    }

    #[test]
    fn merge_fields_required_ssh_profile() {
        let content = "Body\n";
        let result = merge_fields(content, "required_ssh_profile: sampleorders").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.required_ssh_profile.as_deref(), Some("sampleorders"));
    }

    // --- resolve_harness_model tests ---

    #[test]
    fn resolve_harness_model_claude_code_uses_claude_model() {
        let fm = Frontmatter {
            model: Some("gpt-5".to_string()),
            claude_model: Some("opus".to_string()),
            codex_model: Some("o3-pro".to_string()),
            ..Default::default()
        };
        assert_eq!(fm.resolve_harness_model("claude-code"), Some("opus"));
    }

    #[test]
    fn resolve_harness_model_codex_uses_codex_model() {
        let fm = Frontmatter {
            model: Some("gpt-5".to_string()),
            claude_model: Some("opus".to_string()),
            codex_model: Some("o3-pro".to_string()),
            opencode_model: Some("zai/glm-5".to_string()),
            ..Default::default()
        };
        assert_eq!(fm.resolve_harness_model("codex"), Some("o3-pro"));
    }

    #[test]
    fn resolve_harness_model_opencode_uses_opencode_model() {
        let fm = Frontmatter {
            model: Some("gpt-5".to_string()),
            claude_model: Some("opus".to_string()),
            codex_model: Some("o3-pro".to_string()),
            opencode_model: Some("zai/glm-5".to_string()),
            ..Default::default()
        };
        assert_eq!(fm.resolve_harness_model("opencode"), Some("zai/glm-5"));
    }

    #[test]
    fn resolve_harness_model_falls_back_to_generic() {
        let fm = Frontmatter {
            model: Some("gpt-5".to_string()),
            ..Default::default()
        };
        assert_eq!(fm.resolve_harness_model("claude-code"), Some("gpt-5"));
        assert_eq!(fm.resolve_harness_model("codex"), Some("gpt-5"));
        assert_eq!(fm.resolve_harness_model("opencode"), Some("gpt-5"));
        assert_eq!(fm.resolve_harness_model("default"), Some("gpt-5"));
    }

    #[test]
    fn resolve_harness_model_rejects_agent_selector_as_model() {
        let generic = Frontmatter {
            model: Some("codex".to_string()),
            ..Default::default()
        };
        assert_eq!(generic.resolve_harness_model("claude-code"), None);
        assert_eq!(generic.resolve_harness_model("codex"), None);

        let harness_specific = Frontmatter {
            claude_model: Some("opencode".to_string()),
            model: Some("opus".to_string()),
            ..Default::default()
        };
        assert_eq!(harness_specific.resolve_harness_model("claude-code"), None);
    }

    #[test]
    fn resolve_harness_model_none_when_no_model() {
        let fm = Frontmatter::default();
        assert_eq!(fm.resolve_harness_model("claude-code"), None);
    }

    #[test]
    fn resolve_harness_model_unknown_harness_uses_generic() {
        let fm = Frontmatter {
            model: Some("sonnet".to_string()),
            claude_model: Some("opus".to_string()),
            ..Default::default()
        };
        assert_eq!(fm.resolve_harness_model("unknown"), Some("sonnet"));
    }

    #[test]
    fn parse_harness_model_fields() {
        let content = "---\nmodel: gpt-5\nclaude_model: opus\ncodex_model: o3-pro\nopencode_model: zai/glm-5\n---\nBody\n";
        let (fm, _) = parse(content).unwrap();
        assert_eq!(fm.model.as_deref(), Some("gpt-5"));
        assert_eq!(fm.claude_model.as_deref(), Some("opus"));
        assert_eq!(fm.codex_model.as_deref(), Some("o3-pro"));
        assert_eq!(fm.opencode_model.as_deref(), Some("zai/glm-5"));
    }

    #[test]
    fn write_roundtrip_harness_model_fields() {
        let fm = Frontmatter {
            model: Some("gpt-5".to_string()),
            claude_model: Some("opus".to_string()),
            codex_model: Some("o3-pro".to_string()),
            opencode_model: Some("zai/glm-5".to_string()),
            ..Default::default()
        };
        let doc = write(&fm, "Body\n").unwrap();
        let (fm2, body) = parse(&doc).unwrap();
        assert_eq!(fm2.model.as_deref(), Some("gpt-5"));
        assert_eq!(fm2.claude_model.as_deref(), Some("opus"));
        assert_eq!(fm2.codex_model.as_deref(), Some("o3-pro"));
        assert_eq!(fm2.opencode_model.as_deref(), Some("zai/glm-5"));
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn merge_fields_claude_model() {
        let content = "---\nmodel: gpt-5\n---\nBody\n";
        let result = merge_fields(content, "claude_model: opus").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.model.as_deref(), Some("gpt-5"));
        assert_eq!(fm.claude_model.as_deref(), Some("opus"));
    }

    #[test]
    fn merge_fields_codex_model() {
        let content = "---\nmodel: gpt-5\n---\nBody\n";
        let result = merge_fields(content, "codex_model: o3-pro").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.model.as_deref(), Some("gpt-5"));
        assert_eq!(fm.codex_model.as_deref(), Some("o3-pro"));
    }

    #[test]
    fn merge_fields_opencode_model() {
        let content = "---\nmodel: gpt-5\n---\nBody\n";
        let result = merge_fields(content, "opencode_model: zai/glm-5").unwrap();
        let (fm, _) = parse(&result).unwrap();
        assert_eq!(fm.model.as_deref(), Some("gpt-5"));
        assert_eq!(fm.opencode_model.as_deref(), Some("zai/glm-5"));
    }

    #[test]
    fn dogfood_mode_round_trips_with_public_spelling_and_accepts_legacy_aliases() {
        let legacy = "---\nagent_doc_dogfood: true\n---\n\nBody\n";
        let (frontmatter, body) = parse(legacy).unwrap();
        assert_eq!(frontmatter.dogfood_mode, Some(DogfoodConfig::Enabled(true)));
        let rewritten = write(&frontmatter, body).unwrap();
        assert!(rewritten.contains("dogfood: true"));
        assert!(!rewritten.contains("agent_doc_dogfood:"));
        assert!(!rewritten.contains("dogfood_mode:"));

        let (aliased, _) = parse("---\ndogfood_mode: false\n---\n").unwrap();
        assert_eq!(aliased.dogfood_mode, Some(DogfoodConfig::Enabled(false)));

        let (targeted, _) =
            parse("---\ndogfood: tasks/agent-doc/agent-doc-bugs.md\n---\n").unwrap();
        assert_eq!(
            targeted.dogfood_mode,
            Some(DogfoodConfig::Target(
                "tasks/agent-doc/agent-doc-bugs.md".to_string()
            ))
        );
        let (options, _) = parse(
            "---\ndogfood:\n  path: tasks/agent-doc/agent-doc-bugs.md\n  auto: true\n  prompt: File a GitHub issue instead of fixing the defect.\n---\n",
        )
        .unwrap();
        assert_eq!(
            options.dogfood_mode,
            Some(DogfoodConfig::Options(DogfoodOptions {
                path: Some("tasks/agent-doc/agent-doc-bugs.md".to_string()),
                auto: true,
                prompt: Some("File a GitHub issue instead of fixing the defect.".to_string()),
            }))
        );
        assert_eq!(
            options
                .dogfood_mode
                .as_ref()
                .and_then(DogfoodConfig::prompt),
            Some("File a GitHub issue instead of fixing the defect.")
        );

        let (blank_prompt, _) = parse("---\ndogfood:\n  prompt: '   '\n---\n").unwrap();
        assert_eq!(
            blank_prompt
                .dogfood_mode
                .as_ref()
                .and_then(DogfoodConfig::prompt),
            None
        );
    }

    /// `#presetsalias`: `presets:` parses exactly like `prompt_presets:`.
    #[test]
    fn presets_alias_parses_like_prompt_presets() {
        let aliased = "---\npresets:\n  '#ship': run checks then push\n  plain: do it\n---\nBody\n";
        let canonical =
            "---\nprompt_presets:\n  '#ship': run checks then push\n  plain: do it\n---\nBody\n";
        let (a, _) = parse(aliased).unwrap();
        let (c, _) = parse(canonical).unwrap();
        assert_eq!(a.prompt_presets, c.prompt_presets);
        assert_eq!(
            a.prompt_presets.get("#ship").map(String::as_str),
            Some("run checks then push")
        );
        assert_eq!(
            resolve_prompt_preset_key(&a.prompt_presets, "ship").as_deref(),
            Some("#ship")
        );
        // A patch may spell the key either way too.
        let patched =
            merge_fields("---\nagent: claude\n---\nBody\n", "presets:\n  '#x': y\n").unwrap();
        let (p, _) = parse(&patched).unwrap();
        assert_eq!(p.prompt_presets.get("#x").map(String::as_str), Some("y"));
    }

    /// `#presetsalias`: a write that changes ANOTHER key keeps the operator's
    /// `presets:` block byte-for-byte — no rename to `prompt_presets:`, no
    /// duplicate key appended.
    #[test]
    fn presets_alias_spelling_survives_an_unrelated_frontmatter_write() {
        let content = concat!(
            "---\n",
            "agent: 'claude'\n",
            "presets:\n",
            "  '#ship': \"run checks then push\"\n",
            "  '#half':\n",
            "queue: start\n",
            "---\n",
            "Body\n",
        );
        for updated in [
            merge_queue_control(content, "go").unwrap(),
            clear_queue_control(content).unwrap(),
            set_session_id(content, "abc-123").unwrap(),
        ] {
            assert!(
                updated.contains("presets:\n  '#ship': \"run checks then push\"\n  '#half':\n"),
                "{updated}"
            );
            assert!(!updated.contains("prompt_presets"), "{updated}");
            assert_eq!(updated.matches("presets:").count(), 1, "{updated}");
            assert!(updated.contains("agent: 'claude'\n"), "{updated}");
        }
    }

    /// `#presetsalias`: when the presets map itself changes, the new map is
    /// written under the operator's `presets:` spelling, in place.
    #[test]
    fn presets_alias_spelling_survives_a_presets_change() {
        let content = "---\npresets:\n  '#a': one\nagent: claude\n---\nBody\n";
        let updated = merge_fields(content, "prompt_presets:\n  '#a': one\n  '#b': two\n").unwrap();
        assert!(!updated.contains("prompt_presets"), "{updated}");
        assert!(updated.starts_with("---\npresets:\n"), "{updated}");
        let (fm, _) = parse(&updated).unwrap();
        assert_eq!(fm.prompt_presets.get("#b").map(String::as_str), Some("two"));
    }

    /// `#presetsalias` decision: both keys present is NOT a parse error (serde's
    /// bare `alias` rejects it as a duplicate field, which would make the whole
    /// document unreadable). The maps merge; `prompt_presets` wins a name
    /// collision; alias-only names are appended. An unrelated write keeps both
    /// blocks verbatim.
    #[test]
    fn presets_and_prompt_presets_both_present_merge_with_prompt_presets_winning() {
        let content = concat!(
            "---\n",
            "prompt_presets:\n",
            "  '#shared': canonical body\n",
            "  '#only-canonical': c\n",
            "presets:\n",
            "  '#shared': alias body\n",
            "  '#only-alias': a\n",
            "queue: start\n",
            "---\n",
            "Body\n",
        );
        let (fm, _) = parse(content).unwrap();
        assert_eq!(
            fm.prompt_presets.keys().collect::<Vec<_>>(),
            vec!["#shared", "#only-canonical", "#only-alias"]
        );
        assert_eq!(
            fm.prompt_presets.get("#shared").map(String::as_str),
            Some("canonical body")
        );
        assert!(matches!(
            parse_for_startup("doc.md", content),
            StartupFrontmatter::Ok(_)
        ));
        // A null `presets:` (still being typed) contributes nothing.
        let (half, _) = parse("---\nprompt_presets:\n  '#a': x\npresets:\n---\n").unwrap();
        assert_eq!(half.prompt_presets.len(), 1);

        let updated = merge_queue_control(content, "go").unwrap();
        assert!(
            updated.contains(concat!(
                "prompt_presets:\n",
                "  '#shared': canonical body\n",
                "  '#only-canonical': c\n",
                "presets:\n",
                "  '#shared': alias body\n",
                "  '#only-alias': a\n",
            )),
            "{updated}"
        );

        // Changing the presets collapses both spellings into the canonical key.
        let changed = merge_fields(content, "prompt_presets:\n  '#new': n\n").unwrap();
        assert_eq!(changed.matches("presets:").count(), 1, "{changed}");
        assert!(
            changed.contains("prompt_presets:\n  '#new': n\n"),
            "{changed}"
        );
    }

    /// `#thinkmacrosense`: `macros:` is the canonical spelling and parses
    /// exactly like `prompt_presets:` and `presets:`.
    #[test]
    fn macros_key_parses_like_every_alias() {
        let bodies = "  '#ship': run checks then push\n  plain: do it\n";
        let parsed: Vec<_> = MACRO_MAP_SPELLINGS
            .iter()
            .map(|key| {
                parse(&format!("---\n{key}:\n{bodies}---\nBody\n"))
                    .unwrap()
                    .0
            })
            .collect();
        assert_eq!(parsed[0].prompt_presets, parsed[1].prompt_presets);
        assert_eq!(parsed[0].prompt_presets, parsed[2].prompt_presets);
        assert_eq!(
            parsed[0].prompt_presets.get("#ship").map(String::as_str),
            Some("run checks then push")
        );
        let patched =
            merge_fields("---\nagent: claude\n---\nBody\n", "macros:\n  '#x': y\n").unwrap();
        let (p, _) = parse(&patched).unwrap();
        assert_eq!(p.prompt_presets.get("#x").map(String::as_str), Some("y"));
        assert!(patched.contains("macros:\n  '#x': y\n"), "{patched}");
    }

    /// `#thinkmacrosense`: a map written where the document spells none is
    /// written as `macros:`.
    #[test]
    fn a_new_macro_map_is_written_as_macros() {
        let fm = Frontmatter {
            prompt_presets: serde_yaml::from_str("'#a': one\n").unwrap(),
            ..Default::default()
        };
        let written = write(&fm, "Body\n").unwrap();
        assert!(written.contains("macros:\n  '#a': one\n"), "{written}");
        assert!(!written.contains("prompt_presets"), "{written}");
        let updated = write_preserving("---\nagent: claude\n---\nBody\n", &fm, "Body\n").unwrap();
        assert!(updated.contains("macros:\n  '#a': one\n"), "{updated}");
    }

    /// `#thinkmacrosense`: each alias spelling survives an unrelated write and a
    /// change to the map itself, so `prompt_presets:` documents are never
    /// renamed behind the operator's back.
    #[test]
    fn every_macro_spelling_is_written_back_under_the_operators_key() {
        for key in MACRO_MAP_SPELLINGS {
            let content = format!("---\n{key}:\n  '#a': \"one\"\nagent: claude\n---\nBody\n");
            let unrelated = set_session_id(&content, "abc-123").unwrap();
            assert!(
                unrelated.contains(&format!("{key}:\n  '#a': \"one\"\n")),
                "{key}: {unrelated}"
            );
            let changed = merge_fields(&content, "macros:\n  '#a': one\n  '#b': two\n").unwrap();
            assert!(
                changed.starts_with(&format!("---\n{key}:\n")),
                "{key}: {changed}"
            );
            for other in MACRO_MAP_SPELLINGS.iter().filter(|other| **other != key) {
                assert!(
                    !changed
                        .lines()
                        .any(|line| line.starts_with(&format!("{other}:"))),
                    "{key}: {changed}"
                );
            }
            let (fm, _) = parse(&changed).unwrap();
            assert_eq!(fm.prompt_presets.get("#b").map(String::as_str), Some("two"));
        }
    }

    /// `#thinkmacrosense`: when the byte-preserving splice must fall back to a
    /// full re-serialisation (a bare `\r` inside a value, `#netadv7`), the macro
    /// map still keeps the operator's spelling.
    #[test]
    fn full_rewrite_fallback_keeps_the_operators_macro_spelling() {
        let content = "---\nprompt_presets:\n  '#a': one\nagent_doc_session: 'x\ry'\n---\nBody\n";
        let (fm, body) = parse(content).unwrap();
        assert!(preserved_frontmatter_yaml(content, &fm).is_none());
        let written = write_preserving(content, &fm, body).unwrap();
        assert!(written.contains("prompt_presets:\n"), "{written}");
        assert!(!written.contains("macros:"), "{written}");
        let (read, _) = parse(&written).unwrap();
        assert_eq!(read.prompt_presets, fm.prompt_presets);
        assert_eq!(
            respell_macros_key("---\nmacros:\n  '#a': one\n---\nBody\n", "presets").as_deref(),
            Some("---\npresets:\n  '#a': one\n---\nBody\n")
        );
    }

    /// `#thinkmacrosense` decision: `macros` > `prompt_presets` > `presets` on a
    /// name collision, and a changed map collapses into the earliest spelling.
    #[test]
    fn all_three_macro_spellings_merge_in_precedence_order() {
        let content = concat!(
            "---\n",
            "presets:\n",
            "  '#shared': presets body\n",
            "  '#p': p\n",
            "prompt_presets:\n",
            "  '#shared': prompt_presets body\n",
            "  '#pp': pp\n",
            "macros:\n",
            "  '#shared': macros body\n",
            "  '#m': m\n",
            "---\n",
            "Body\n",
        );
        let (fm, _) = parse(content).unwrap();
        assert_eq!(
            fm.prompt_presets.keys().collect::<Vec<_>>(),
            vec!["#shared", "#m", "#pp", "#p"]
        );
        assert_eq!(
            fm.prompt_presets.get("#shared").map(String::as_str),
            Some("macros body")
        );
        let unrelated = set_session_id(content, "abc").unwrap();
        assert!(
            unrelated.contains("presets:\n  '#shared': presets body\n"),
            "{unrelated}"
        );
        let changed = merge_fields(content, "presets:\n  '#new': n\n").unwrap();
        assert!(changed.contains("macros:\n  '#new': n\n"), "{changed}");
        assert_eq!(changed.matches("presets:").count(), 0, "{changed}");
    }

    #[test]
    fn scratch_declaration_requires_explicit_true() {
        // `#splicectlcommit`: only an explicit `agent_doc_scratch: true` turns an
        // ignored-path commit refusal into a clean skip.
        assert!(declares_scratch_document(
            "---\nagent_doc_session: s\nagent_doc_scratch: true\n---\nbody\n"
        ));
        assert!(!declares_scratch_document(
            "---\nagent_doc_session: s\nagent_doc_scratch: false\n---\nbody\n"
        ));
        assert!(!declares_scratch_document(
            "---\nagent_doc_session: s\n---\nbody\n"
        ));
        assert!(!declares_scratch_document("no frontmatter\n"));
        assert!(!declares_scratch_document(
            "---\nagent_doc_scratch: [\n---\nbody\n"
        ));
    }
}

#[cfg(test)]
#[path = "frontmatter_macro_tests.rs"]
mod macro_tests;
