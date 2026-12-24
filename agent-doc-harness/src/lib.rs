//! # Module: harness
//!
//! ## Spec
//! - Defines `HarnessConfig`: per-agent harness configuration for the supervisor.
//! - Parameterizes binary name, restart behavior, prompt patterns, trigger command,
//!   env vars to remove, and feature support flags.
//! - `RestartBehavior`: how the supervisor restarts after a crash — either append args
//!   to base_args (Claude/OpenCode: `--continue`) or prefix a resume subcommand while preserving
//!   the resolved base args (Codex: `resume --last` + resume-compatible sandbox/model flags).
//! - `HarnessConfig::claude()`, `HarnessConfig::codex()`, and `HarnessConfig::opencode()`
//!   provide defaults.
//! - `HarnessConfig::from_context()` resolves from frontmatter `agent` field,
//!   config `default_agent`, with Claude as fallback.
//!
//! ## Agentic Contracts
//! - `from_context` never fails — falls back to Claude defaults for unknown agents.
//! - `restart_args` returns the full arg list for a restart iteration.
//! - `trigger_command` substitutes the file path into the template.
//! - Codex authentication selectors and browser/device-code waits are blockers, not
//!   dispatch-ready prompts, even when the selector uses the normal `>` prompt glyph.

use agent_doc_config::Config;
use agent_doc_frontmatter::frontmatter::Frontmatter;
use agent_doc_turn_executor::codex_launch::codex_resume_restart_args;
pub use agent_doc_turn_executor_tmux::prompt::strip_ansi;
use agent_doc_turn_executor_tmux::prompt::{
    codex_idle_placeholder_candidate, codex_prompt_candidate_is_dim_placeholder,
    is_codex_footer_row, is_codex_idle_placeholder_prompt,
};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Codex's modal refusal when a resume id is still attached to another app.
/// Fresh route-owned panes may recover this exact state by choosing the TUI's
/// `f fork` action; ordinary existing-pane dispatch remains fail-closed.
pub const CODEX_CONVERSATION_OPEN_ELSEWHERE_BLOCKER: &str =
    "codex conversation open in another app";

/// Codex's startup "Update available · X → Y" dialog (`#codexupdateblocker`).
/// It swallows routed input until the operator picks Update now or Skip.
/// Route and supervisor never answer it: `enter` would run a global `npm
/// install`, and the busy-pane interrupt's `Escape` would silently skip it.
pub const CODEX_UPDATE_AVAILABLE_BLOCKER: &str = "codex update-available dialog";

mod grok;

pub use grok::{
    FollowUpComposer as GrokFollowUpComposer,
    enter_cancels_blocked_wait as grok_enter_cancels_blocked_wait,
    follow_up_composer as grok_follow_up_composer,
};
pub mod background_work;
pub mod behavior_contract;
pub mod held_queue;
pub mod managed_capability;
pub mod prompt_source;
pub mod queued_steering_wait;
pub mod spawn_program;
pub mod steering_delivery;
pub mod subagent_end;
pub mod timeout;
pub mod usage_limit;

/// How the supervisor builds args on restart after a crash.
#[derive(Debug, Clone, PartialEq)]
pub enum RestartBehavior {
    /// Append these args to base_args (Claude: `["--continue"]`).
    Append(Vec<String>),
    /// Prefix these args ahead of base_args (Codex: `["resume", "--last"]`).
    Prepend(Vec<String>),
}

/// How a harness expresses "resume conversation `<id>`" on its own CLI.
///
/// This is the id-addressed sibling of [`RestartBehavior`], which only knows how
/// to continue the *most recent* conversation. `agent-doc start --resume <ID>`
/// needs to name a specific one, and the harnesses disagree about the shape:
/// Claude takes a flag, Codex takes a subcommand argument.
#[derive(Debug, Clone, PartialEq)]
pub enum ResumeBehavior {
    /// `<binary> … <flag> <id>` (Claude: `--resume <id>`).
    AppendFlag(String),
    /// `<binary> <subcommand> <id> …` (Codex: `resume <id>`).
    PrependSubcommand(String),
    /// This harness has no id-addressed resume the binary can rely on, so
    /// `--resume <ID>` degrades to [`RestartBehavior`]'s continue-latest args
    /// rather than inventing a flag that may not exist.
    Unsupported,
}

/// What `agent-doc start --resume` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeRequest {
    /// Bare `--resume`: continue the most recent conversation.
    Latest,
    /// `--resume <ID>`: resume that specific conversation.
    Id(String),
}

/// What the supervisor should do after a clean child exit (code 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanExitBehavior {
    /// Show the local restart prompt and let the human choose.
    PromptUser,
    /// Immediately restart the harness in its resume/continue mode.
    RestartContinue,
}

/// Per-agent harness configuration for the supervisor.
#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub binary: String,
    pub restart_behavior: RestartBehavior,
    /// How `--resume <ID>` names a specific conversation on this harness.
    pub resume_behavior: ResumeBehavior,
    /// How this harness accepts a caller-chosen conversation id at launch.
    pub session_id_assignment: SessionIdAssignment,
    /// Where this harness records conversation transcripts, so a resume attempt
    /// can be checked before launch instead of discovered as a hard failure.
    pub session_transcript_layout: SessionTranscriptLayout,
    pub clean_exit_behavior: CleanExitBehavior,
    pub prompt_patterns: Vec<String>,
    /// Template for the trigger command sent via tmux send-keys.
    /// `{file}` is replaced with the document path.
    pub trigger_command_template: String,
    /// Env vars to remove from the child process (used by route.rs and agent backends).
    #[allow(dead_code)]
    pub env_remove: Vec<String>,
    /// Whether `--no-mcp` flag is supported (Claude-specific).
    pub supports_no_mcp: bool,
    /// Whether `ENABLE_TOOL_SEARCH` env var is supported (Claude-specific).
    pub supports_enable_tool_search: bool,
    /// Fallback tmux session name when not inside tmux and no config is set.
    pub tmux_session_fallback: String,
    /// Process names recognized as agent processes for lazy-claim gating.
    pub process_names: Vec<String>,
}

/// Resolve what a bare `--resume` should actually resume.
///
/// A session document records its harness conversation id in frontmatter
/// (`resume:`). That id is the ONLY thing agent-doc will ever resume.
///
/// `#resumenocontinue`: this deliberately does NOT fall back to the harness's
/// "continue the most recent conversation" mode. `claude --continue` resolves to
/// whatever ran most recently in that directory, which need not be this
/// document's conversation — operator-observed attaching to an unrelated
/// session. A fresh conversation is recoverable; hijacking someone else's is
/// not. So an unknown id starts fresh and says so, and `ResumeRequest::Latest`
/// survives only as "look it up", never as "continue whatever".
pub fn resolve_resume_request(
    requested: Option<&ResumeRequest>,
    frontmatter_resume: Option<&str>,
) -> Option<ResumeRequest> {
    match requested? {
        ResumeRequest::Id(id) => Some(ResumeRequest::Id(id.clone())),
        ResumeRequest::Latest => frontmatter_resume
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| ResumeRequest::Id(id.to_string())),
    }
}

/// Why a requested resume produced no resume args.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeDegrade {
    /// `--resume` was asked for but the document records no conversation id.
    NoRecordedId,
    /// The harness has no id-addressed resume agent-doc can rely on.
    HarnessUnsupported,
}

impl ResumeDegrade {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoRecordedId => {
                "no conversation id is recorded for this document (frontmatter `resume:`)"
            }
            Self::HarnessUnsupported => {
                "this harness has no id-addressed resume agent-doc can rely on"
            }
        }
    }
}

/// Fold a `--resume` request into a harness's launch args.
///
/// Pure so the arg shape is testable without a tmux pane or a live harness.
///
/// Returns `Some(ResumeDegrade)` when a resume was requested but could not be
/// expressed as an id. `#resumenocontinue`: the caller must then START FRESH and
/// warn. It must never substitute the harness's continue-latest mode.
///
/// Operator-supplied args win: if `base_args` already carries the resume flag or
/// subcommand (via `claude_args` / `agent_args`), nothing is added. This mirrors
/// the existing `--model` guard.
pub fn apply_resume_launch_args(
    harness: &HarnessConfig,
    base_args: &mut Vec<String>,
    resume: Option<&ResumeRequest>,
) -> Option<ResumeDegrade> {
    let resume = resume?;
    let id = match resume {
        // `Latest` reaching here means `resolve_resume_request` found no recorded
        // id, so there is nothing safe to resume.
        ResumeRequest::Latest => return Some(ResumeDegrade::NoRecordedId),
        ResumeRequest::Id(id) => id.as_str(),
    };
    match &harness.resume_behavior {
        ResumeBehavior::AppendFlag(flag) => {
            if !base_args.iter().any(|arg| arg == flag) {
                base_args.push(flag.clone());
                base_args.push(id.to_string());
            }
            None
        }
        ResumeBehavior::PrependSubcommand(subcommand) => {
            if !base_args.iter().any(|arg| arg == subcommand) {
                base_args.insert(0, subcommand.clone());
                base_args.insert(1, id.to_string());
            }
            None
        }
        ResumeBehavior::Unsupported => Some(ResumeDegrade::HarnessUnsupported),
    }
}

/// What to do about a `resume:` id that another document already claims.
///
/// `#resumeclaim`: a harness conversation belongs to exactly one document. Two
/// documents resuming the same id interleave their turns into one conversation
/// — the hijack, just arrived at from the other direction (a copy-pasted or
/// stale `resume:` instead of continue-latest). The claim is therefore checked
/// before launch, and a conflict is resolved in favour of the OWNER: the
/// intruding document loses the id and starts fresh, loudly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeClaimOutcome {
    /// Nothing to check, or this document already owns the id.
    Owned,
    /// Another document owns it. Start fresh instead, and warn.
    ConflictOverridden { id: String, owner: String },
}

impl ResumeClaimOutcome {
    /// The resume request to actually launch with.
    pub fn effective_request(&self, requested: Option<ResumeRequest>) -> Option<ResumeRequest> {
        match self {
            Self::Owned => requested,
            // Deliberately NOT `Latest`: falling back to continue-latest here
            // would re-introduce exactly the hijack this check exists to stop.
            Self::ConflictOverridden { .. } => None,
        }
    }

    pub fn warning(&self) -> Option<String> {
        match self {
            Self::Owned => None,
            Self::ConflictOverridden { id, owner } => Some(format!(
                "conversation id {id} is already claimed by {owner}; starting a fresh conversation \
                 instead of joining it. Remove `resume:` from this document, or resume it from {owner}."
            )),
        }
    }
}

/// Decide whether `document` may resume `id`, given the id's current owner.
///
/// `current_owner` is the document that already records this id, if any.
/// Comparison is on the caller-normalised document identity, so a document
/// always owns its own id.
pub fn resolve_resume_claim(
    document: &str,
    requested: Option<&ResumeRequest>,
    current_owner: Option<&str>,
) -> ResumeClaimOutcome {
    let Some(ResumeRequest::Id(id)) = requested else {
        return ResumeClaimOutcome::Owned;
    };
    match current_owner {
        Some(owner) if owner != document => ResumeClaimOutcome::ConflictOverridden {
            id: id.clone(),
            owner: owner.to_string(),
        },
        _ => ResumeClaimOutcome::Owned,
    }
}

/// How a harness lets the CALLER choose the conversation id up front.
///
/// `#resumecapture`: a harness launched in a tmux pane never reports its
/// conversation id back the way the `run`/`stream` backends do — it just talks
/// to a terminal. The first design here discovered the id afterwards by scanning
/// the harness's transcript directory, but that is a race: two sessions started
/// close together in one project produce two fresh transcripts, and "newest
/// wins" can adopt the wrong one. Since a mis-attributed id resumes someone
/// else's conversation, that is precisely the failure this work exists to
/// prevent.
///
/// Assigning the id removes the guess entirely: agent-doc mints the id, tells
/// the harness to use it, and records it — all deterministic, all at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionIdAssignment {
    /// `<binary> … <flag> <uuid>` (Claude: `--session-id <uuid>`).
    Flag(String),
    /// Not verified against a released CLI. Never guessed: a flag the harness
    /// rejects fails the launch, and one it ignores silently records an id that
    /// points at nothing.
    Unsupported,
}

/// Add the assigned conversation id to a harness's launch args.
///
/// Returns the id actually assigned, or `None` when this harness cannot take one
/// (or the operator already supplied the flag, in which case theirs wins).
///
/// Never combined with a resume: `--session-id` names a NEW conversation and
/// `--resume` continues an existing one, so passing both is contradictory.
pub fn apply_session_id_assignment(
    harness: &HarnessConfig,
    base_args: &mut Vec<String>,
    new_id: &str,
) -> Option<String> {
    let SessionIdAssignment::Flag(flag) = &harness.session_id_assignment else {
        return None;
    };
    if base_args.iter().any(|arg| arg == flag) {
        return None;
    }
    // A harness resuming an existing conversation must not also be told to start
    // a new one under a fresh id.
    if let ResumeBehavior::AppendFlag(resume_flag) = &harness.resume_behavior
        && base_args.iter().any(|arg| arg == resume_flag)
    {
        return None;
    }
    if let ResumeBehavior::PrependSubcommand(resume_sub) = &harness.resume_behavior
        && base_args.first().is_some_and(|arg| arg == resume_sub)
    {
        return None;
    }
    base_args.push(flag.clone());
    base_args.push(new_id.to_string());
    Some(new_id.to_string())
}

/// Remove a fresh-conversation id assignment before an exact resume.
///
/// A supervisor keeps `fresh_args` so it can restart without inheriting resume
/// selectors. For harnesses such as Claude those same args may carry the
/// deterministic id minted for the fresh conversation. Reusing that assignment
/// alongside an exact resume is contradictory (`--session-id` + `--resume`) and
/// causes the harness to exit before presenting a prompt.
fn strip_session_id_assignment(assignment: &SessionIdAssignment, args: &mut Vec<String>) {
    let SessionIdAssignment::Flag(flag) = assignment else {
        return;
    };
    let joined_prefix = format!("{flag}=");
    let mut retained = Vec::with_capacity(args.len());
    let mut iter = std::mem::take(args).into_iter();
    while let Some(arg) = iter.next() {
        if arg == *flag {
            // The assignment flag consumes its following id. A malformed bare
            // flag is removed too; exact resume supplies the only valid id.
            iter.next();
            continue;
        }
        if arg.starts_with(&joined_prefix) {
            continue;
        }
        retained.push(arg);
    }
    *args = retained;
}

/// Where a harness records the transcript of a conversation it can resume.
///
/// `#resumestale`: distinct from the discovery mechanism this replaced
/// (`#resumecapture`'s first draft, deleted for its race). This is not used to
/// GUESS an id — the id already comes from `resume:` frontmatter or an explicit
/// CLI argument. It is used only to check, for an id already in hand, whether a
/// resume attempt has any chance of succeeding: `claude --resume <id>` hard-exits
/// 1 ("No conversation found") when the transcript is gone — pruned, a cleared
/// `~/.claude`, or a document moved to a new machine — verified against the real
/// CLI. Defaulting `agent-doc start` to always attempt resume would turn that
/// into a start command that fails outright; checking first lets it degrade to
/// fresh instead, silently, before ever launching a doomed child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTranscriptLayout {
    /// `<home>/.claude/projects/<encoded-cwd>/<conversation-id>.jsonl`.
    ClaudeProjects,
    /// Layout not verified against a released CLI. An unverified layout must
    /// never assert a transcript is MISSING — that would degrade a possibly-good
    /// resume to fresh on a guess, the same class of mistake as guessing it
    /// exists.
    Unsupported,
}

/// Claude Code's per-project transcript directory name.
///
/// Both `/` and `.` become `-`, so `/home/u/.config/x` is `-home-u--config-x`
/// (the doubled dash is a literal `/.`, not a separator).
pub fn claude_project_dir_name(cwd: &str) -> String {
    cwd.chars()
        .map(|ch| if ch == '/' || ch == '.' { '-' } else { ch })
        .collect()
}

/// The directory holding this harness's conversation transcripts for `cwd`.
pub fn session_transcript_dir(
    layout: &SessionTranscriptLayout,
    home: &std::path::Path,
    cwd: &str,
) -> Option<std::path::PathBuf> {
    match layout {
        SessionTranscriptLayout::ClaudeProjects => Some(
            home.join(".claude")
                .join("projects")
                .join(claude_project_dir_name(cwd)),
        ),
        SessionTranscriptLayout::Unsupported => None,
    }
}

/// Whether `id`'s transcript exists at `dir/<id>.jsonl`.
///
/// `None` means "cannot determine" (an unverified layout, or the directory could
/// not be read) — callers must treat that as "proceed", not as "missing". Only a
/// verified layout that positively confirms the file is absent may downgrade a
/// resume to fresh.
pub fn resume_id_transcript_exists(dir: Option<&std::path::Path>, id: &str) -> Option<bool> {
    let dir = dir?;
    Some(dir.join(format!("{id}.jsonl")).is_file())
}

/// Keys that make a live harness pane exit cleanly back to its shell.
///
/// `#restartlivepane`: distinct from the operator INTERRUPT plan, which cancels
/// the current turn and leaves the harness running. This ends the PROCESS so a
/// supervisor can relaunch it under its own ownership.
///
/// `Escape` first, always: `C-d` only quits from an EMPTY composer. With draft
/// text present the harness treats it as delete-forward and the pane never
/// exits, which would strand a restart half-done.
/// Quit keys for a pane whose harness may be MID-TURN.
///
/// `#restartbusyquit`: `C-d` only quits an IDLE composer. A harness running a
/// turn ignores it entirely, so the first `#restartlivepane` implementation
/// timed out after 10s against a busy pane and reported a generic "did not exit
/// to a shell" — observed 2026-07-20 on a live restart. Interrupt first, then
/// quit.
///
/// Composes the real interrupt plan rather than restating it, so the
/// Codex `C-g`-opens-the-editor rule (`#codex-interrupt-clear-ctrl-g-opens-editor`)
/// cannot drift between the two paths.
pub fn operator_quit_key_plan_for_state(harness: &str, busy: bool) -> Vec<&'static str> {
    if !busy {
        return operator_quit_key_plan(harness);
    }
    let mut plan =
        agent_doc_turn_executor_tmux::context_clear::operator_interrupt_key_plan(harness, false);
    plan.extend(operator_quit_key_plan(harness));
    plan
}

pub fn operator_quit_key_plan(harness: &str) -> Vec<&'static str> {
    match harness {
        "grok" => vec!["C-q", "C-q"],
        // OpenCode needs the doubled Escape its interrupt plan uses before the
        // composer is genuinely empty.
        "opencode" => vec!["Escape", "Escape", "C-d"],
        _ => vec!["Escape", "C-d"],
    }
}

pub fn normalize_harness_name(raw: &str) -> String {
    match raw.trim() {
        "" => "default".to_string(),
        "claude" => "claude-code".to_string(),
        "grok-build" => "grok".to_string(),
        other => other.to_string(),
    }
}

pub fn document_harness_from_content(content: &str) -> Option<String> {
    agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .and_then(|(fm, _)| fm.agent)
        .map(|value| normalize_harness_name(&value))
}

impl HarnessConfig {
    pub fn grok() -> Self {
        Self {
            binary: "grok".into(),
            restart_behavior: RestartBehavior::Append(vec![]),
            resume_behavior: ResumeBehavior::AppendFlag("--resume".into()),
            session_id_assignment: SessionIdAssignment::Flag("--session-id".into()),
            session_transcript_layout: SessionTranscriptLayout::Unsupported,
            clean_exit_behavior: CleanExitBehavior::PromptUser,
            prompt_patterns: vec!["│ ❯".into()],
            trigger_command_template: "agent-doc {file}".into(),
            env_remove: vec!["GROK_SESSION_ID".into()],
            supports_no_mcp: false,
            supports_enable_tool_search: false,
            tmux_session_fallback: "grok".into(),
            process_names: vec!["agent-doc".into(), "grok".into(), "grok-build".into()],
        }
    }

    pub fn claude() -> Self {
        Self {
            binary: "claude".into(),
            restart_behavior: RestartBehavior::Append(vec!["--continue".into()]),
            resume_behavior: ResumeBehavior::AppendFlag("--resume".into()),
            session_id_assignment: SessionIdAssignment::Flag("--session-id".into()),
            session_transcript_layout: SessionTranscriptLayout::ClaudeProjects,
            clean_exit_behavior: CleanExitBehavior::PromptUser,
            prompt_patterns: vec!["❯".into(), "⏵".into()],
            trigger_command_template: "/agent-doc {file}".into(),
            env_remove: vec!["CLAUDECODE".into()],
            supports_no_mcp: true,
            supports_enable_tool_search: true,
            tmux_session_fallback: "claude".into(),
            process_names: vec!["agent-doc".into(), "claude".into(), "node".into()],
        }
    }

    pub fn codex() -> Self {
        Self {
            binary: "codex".into(),
            restart_behavior: RestartBehavior::Prepend(vec!["resume".into(), "--last".into()]),
            resume_behavior: ResumeBehavior::PrependSubcommand("resume".into()),
            // Codex's id-assignment flag is not verified against a released CLI.
            session_id_assignment: SessionIdAssignment::Unsupported,
            // `~/.codex/sessions` nests by date; naming is not verified here.
            session_transcript_layout: SessionTranscriptLayout::Unsupported,
            clean_exit_behavior: CleanExitBehavior::RestartContinue,
            prompt_patterns: vec!["❯".into(), ">".into(), "›".into()],
            trigger_command_template: "agent-doc {file}".into(),
            env_remove: vec!["CODEX_CLI".into(), "CODEX".into()],
            supports_no_mcp: false,
            supports_enable_tool_search: false,
            tmux_session_fallback: "codex".into(),
            process_names: vec!["agent-doc".into(), "codex".into(), "node".into()],
        }
    }

    pub fn opencode() -> Self {
        Self {
            binary: "opencode".into(),
            restart_behavior: RestartBehavior::Append(vec!["--continue".into()]),
            // OpenCode's id-addressed resume flag is not verified against a
            // released CLI, so `--resume <ID>` degrades to `--continue` rather
            // than guessing a flag that may not exist.
            resume_behavior: ResumeBehavior::Unsupported,
            session_id_assignment: SessionIdAssignment::Unsupported,
            // OpenCode's transcript layout is not verified here either.
            session_transcript_layout: SessionTranscriptLayout::Unsupported,
            clean_exit_behavior: CleanExitBehavior::RestartContinue,
            prompt_patterns: vec![">".into(), "›".into()],
            trigger_command_template: "/agent-doc {file}".into(),
            env_remove: vec!["OPENCODE_CLIENT".into()],
            supports_no_mcp: false,
            supports_enable_tool_search: false,
            tmux_session_fallback: "opencode".into(),
            process_names: vec![
                "agent-doc".into(),
                "opencode".into(),
                "bun".into(),
                "node".into(),
            ],
        }
    }

    /// Resolve harness config from frontmatter and global config.
    /// Precedence: `fm.agent` > `config.default_agent` > `"claude"`.
    pub fn from_context(fm: &Frontmatter, config: &Config) -> Self {
        let agent_name = fm
            .agent
            .as_deref()
            .or(config.default_agent.as_deref())
            .unwrap_or("claude");
        Self::from_agent_name(agent_name)
    }

    pub fn from_agent_name(name: &str) -> Self {
        match name {
            "grok" | "grok-build" => Self::grok(),
            "codex" => Self::codex(),
            "opencode" | "open-code" | "open_code" => Self::opencode(),
            _ => Self::claude(),
        }
    }

    /// Infer harness from a pane's `pane_current_command`. Returns `None` when
    /// the command is ambiguous (e.g. `node`, `agent-doc`) and the caller
    /// should fall back to the document's configured harness.
    pub fn from_pane_command(cmd: &str) -> Option<Self> {
        match cmd {
            "grok" | "grok-build" => Some(Self::grok()),
            "codex" => Some(Self::codex()),
            "opencode" => Some(Self::opencode()),
            "claude" => Some(Self::claude()),
            "bun" => Some(Self::opencode()),
            _ => None,
        }
    }

    pub fn is_tui_harness(&self) -> bool {
        matches!(
            self.binary.as_str(),
            "claude" | "codex" | "opencode" | "grok"
        )
    }

    pub fn supports_goal_command(&self, opencode_goal_extension_available: bool) -> bool {
        match self.binary.as_str() {
            "claude" | "codex" => true,
            "opencode" => opencode_goal_extension_available,
            _ => false,
        }
    }

    /// Harness-native command that starts a fresh conversation context.
    ///
    /// Claude Code and Codex use `/clear`; OpenCode has no `/clear` command and
    /// uses `/new` for the same operator-visible reset. Grok documents `/clear`
    /// as an alias of `/new`, and typing it starts a second session in the same
    /// process (`#grokclearfork`). Callers that own a supervisor replace the
    /// Grok child instead of submitting this command.
    pub fn context_clear_command(&self) -> &'static str {
        if self.binary == "opencode" {
            "/new"
        } else {
            "/clear"
        }
    }

    /// Build the full arg list for a restart iteration.
    /// On first run, returns `base_args` unchanged.
    /// On restart, applies the `restart_behavior`.
    /// Build an id-addressed resume launch from fresh, document-scoped args.
    ///
    /// Unlike [`Self::restart_args`], this never uses a process-global
    /// "latest conversation" selector. Codex also needs its fresh-launch
    /// sandbox flags translated into the shape accepted by `codex resume`.
    pub fn exact_resume_args(
        &self,
        fresh_args: &[String],
        id: &str,
    ) -> Result<Option<Vec<String>>> {
        let mut fresh_args = fresh_args.to_vec();
        strip_session_id_assignment(&self.session_id_assignment, &mut fresh_args);
        match &self.resume_behavior {
            ResumeBehavior::AppendFlag(flag) => {
                let mut args = fresh_args;
                args.push(flag.clone());
                args.push(id.to_string());
                Ok(Some(args))
            }
            ResumeBehavior::PrependSubcommand(subcommand) => {
                let prefix = vec![subcommand.clone(), id.to_string()];
                if self.binary == "codex" {
                    return Ok(Some(codex_resume_restart_args(&prefix, &fresh_args)?));
                }
                let mut args = prefix;
                args.extend(fresh_args);
                Ok(Some(args))
            }
            ResumeBehavior::Unsupported => Ok(None),
        }
    }

    pub fn restart_args(&self, base_args: &[String]) -> Result<Vec<String>> {
        match &self.restart_behavior {
            RestartBehavior::Append(extra) => {
                let mut args = base_args.to_vec();
                args.extend(extra.iter().cloned());
                Ok(args)
            }
            RestartBehavior::Prepend(prefix) => {
                if self.binary == "codex" {
                    return Ok(codex_resume_restart_args(prefix, base_args)?);
                }
                let mut args = prefix.clone();
                args.extend(base_args.iter().cloned());
                Ok(args)
            }
        }
    }

    /// Substitute `{file}` in the trigger command template.
    pub fn trigger_command(&self, file: &str) -> String {
        self.trigger_command_template.replace("{file}", file)
    }

    /// Force route reopen triggers to the portable bare `agent-doc <file>` form.
    ///
    /// `#runpromptverbose`: **no production caller, and adding one needs a reason.**
    /// The editor route used to call this whenever `plain_trigger` was set, which
    /// rewrote Claude's and OpenCode's `/agent-doc {file}` template to the bare
    /// form. That made the route and the supervisor idle drain disagree about what
    /// a reopen looks like for the same harness, and dropped the slash command's
    /// one real advantage: in a freshly-`/clear`ed pane `/agent-doc <file>` loads
    /// the skill deterministically, while the bare form relies on the agent
    /// inferring the workflow from ambient instructions.
    ///
    /// `plain_trigger` means "attach no prompt-bearing context", not "use a
    /// different trigger than this harness's own" — use
    /// [`HarnessConfig::trigger_command`] for any reopen. This stays only for a
    /// caller that genuinely needs the bare form from a non-Codex harness.
    pub fn apply_plain_trigger_override(&mut self) {
        self.trigger_command_template = "agent-doc {file}".to_string();
    }

    /// Check if a trimmed line matches any prompt pattern.
    pub fn matches_prompt(&self, trimmed_line: &str) -> bool {
        self.prompt_patterns
            .iter()
            .any(|p| trimmed_line == p || trimmed_line.ends_with(p))
    }

    /// Check if a line (potentially with ANSI codes) matches a prompt pattern.
    /// Used by route.rs for pane prompt detection.
    pub fn is_prompt_line(&self, line: &str) -> bool {
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
        let trimmed = stripped.trim();
        self.prompt_patterns.iter().any(|p| {
            trimmed == p
                || trimmed
                    .strip_prefix(p)
                    .and_then(|suffix| suffix.chars().next())
                    .is_some_and(char::is_whitespace)
        }) || (self.binary == "claude"
            && trimmed.starts_with("⏵⏵ ")
            && trimmed.contains("(shift+tab to cycle)"))
    }

    /// True when the line is a rendered composer placeholder rather than real
    /// operator input — an empty composer wearing hint text.
    pub fn is_idle_placeholder_prompt_line(&self, line: &str) -> bool {
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
        let trimmed = stripped.trim();
        match self.binary.as_str() {
            "claude" => {
                let normalized = claude_prompt_without_context_chip(trimmed);
                is_claude_idle_placeholder_prompt(&normalized)
            }
            "codex" => is_codex_idle_placeholder_prompt(trimmed),
            _ => false,
        }
    }

    /// Return true when the line represents an empty composer that route may
    /// safely inject into. Prompt lines with drafted user text are not idle for
    /// dispatch even if they still begin with the harness prompt glyph.
    /// True for a composer placeholder that proves the harness is BUSY and is
    /// QUEUEING operator input rather than executing it — Claude Code's
    /// `❯ Press up to edit queued messages`.
    ///
    /// `#clearqueuedcomposer`: this is a strict subset of
    /// [`Self::is_dispatch_ready_prompt_line`], and the two answer different
    /// questions. For *dispatch*, a queued composer is fine: the trigger was
    /// accepted and the harness runs it when the turn ends. For a command whose
    /// contract is an immediate state transition — `/clear` — acceptance into a
    /// queue is not execution, and conflating them reports "whether the clear
    /// ran is unknown" about a pane whose state is perfectly well known.
    ///
    /// Deliberately excludes `❯ describe a task for a new session`: that
    /// placeholder also renders in an empty composer, but it means IDLE.
    pub fn is_queued_input_placeholder_line(&self, line: &str) -> bool {
        if self.binary != "claude" {
            return false;
        }
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
        let normalized = claude_prompt_without_context_chip(stripped.trim());
        normalized
            .strip_prefix('\u{276f}')
            .map(str::trim_start)
            .is_some_and(|rest| rest == "Press up to edit queued messages")
    }

    pub fn is_dispatch_ready_prompt_line(&self, line: &str) -> bool {
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
        let trimmed = stripped.trim();
        match self.binary.as_str() {
            "grok" => trimmed
                .strip_prefix("│ ❯")
                .and_then(|s| s.strip_suffix('│'))
                .is_some_and(|s| s.trim().is_empty()),
            "claude" => {
                let normalized = claude_prompt_without_context_chip(trimmed);
                matches!(normalized.as_ref(), "❯" | "⏵")
                    || is_claude_idle_placeholder_prompt(&normalized)
                    || (normalized.starts_with("⏵⏵ ")
                        && normalized.contains("(shift+tab to cycle)"))
            }
            "codex" => {
                matches!(trimmed, "❯" | ">" | "›" | "› |")
                    || is_codex_idle_placeholder_prompt(trimmed)
            }
            "opencode" => matches!(trimmed, ">" | "›"),
            _ => self.matches_prompt(trimmed),
        }
    }

    /// `#runfrontendcrashed`: whether the pane's latest prompt is evidence of a
    /// LIVE harness strong enough to outweigh a bare-shell foreground command.
    ///
    /// A lone prompt glyph (`❯`, `>`, `›`, `$`, ...) is not: Powerlevel10k,
    /// starship and pure all render `❯` as the shell prompt character, which is
    /// byte-identical to an empty Claude composer. On 2026-10-10 that collision
    /// let route type `/agent-doc <file>` into a zsh pane three times after its
    /// harness had been killed. A bare glyph therefore only counts when the
    /// harness's composer frame is visible around it (a horizontal rule on the
    /// line above, as Claude/Codex render) or the harness's idle status chrome
    /// is on screen; harness-specific placeholders (`❯ Try "..."`, `⏵⏵ ...
    /// (shift+tab to cycle)`) count on their own.
    pub fn prompt_proves_harness_over_shell(&self, content: &str) -> bool {
        let Some(candidate) = self.last_prompt_candidate(content) else {
            return false;
        };
        if !self.is_dispatch_ready_prompt_line(&candidate) {
            return false;
        }
        if !is_shell_ambiguous_prompt_glyph(&candidate) {
            return true;
        }
        let lines: Vec<String> = content
            .lines()
            .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
            .map(|line| line.trim().to_string())
            .collect();
        let framed = lines
            .iter()
            .rposition(|line| *line == candidate)
            .and_then(|index| lines[..index].iter().rev().find(|line| !line.is_empty()))
            .is_some_and(|above| is_horizontal_rule_line(above));
        framed
            || lines
                .iter()
                .rev()
                .filter(|line| !line.is_empty())
                .take(12)
                .any(|line| self.is_idle_status_line(line))
    }

    /// Return true when the line is harness UI chrome that should not be treated as
    /// prompt-bearing user/agent output.
    pub fn is_ignorable_output_line(&self, line: &str) -> bool {
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            return true;
        }
        if is_managed_capability_proof_line(trimmed) {
            return true;
        }
        match self.binary.as_str() {
            "codex" => is_codex_footer_row(trimmed),
            "opencode" => is_opencode_idle_chrome_line(trimmed),
            // #jb-stale-busy-idle-footer: skip Claude's static model/context status
            // line (`Opus … ctx:N% … <cwd> <branch> <user>@<host>`) so a genuinely
            // idle pane resolves to the `❯`/`⏵⏵` composer below it. Only the static
            // status line — never the active-turn spinner — matches; combined with
            // the Claude busy cue (checked first in `live_pane_prompt_ready`), this
            // can only surface the composer for panes with no active turn.
            "claude" => {
                is_claude_status_chrome_line(trimmed)
                    || is_claude_artifact_attachment_line(trimmed)
                    || is_claude_permission_mode_chrome_line(trimmed)
                    || is_claude_composer_rule_line(trimmed)
                    || is_claude_background_task_row(trimmed)
            }
            _ => false,
        }
    }

    pub fn is_idle_status_line(&self, line: &str) -> bool {
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
        let trimmed = stripped.trim();
        match self.binary.as_str() {
            "codex" => is_context_usage_status_line(trimmed),
            "opencode" => {
                is_context_usage_status_line(trimmed)
                    || is_opencode_cwd_version_status_line(trimmed)
                    || is_opencode_footer_version_line(trimmed)
                    || is_opencode_mini_footer_line(trimmed)
            }
            _ => false,
        }
    }

    /// Return true when the visible pane contains only status/footer UI
    /// chrome and no busy cue or prompt input. This is not enough for route
    /// dispatch for Codex, but it is enough for operator status/clear to avoid
    /// trusting a stale projected busy state over a visibly idle terminal. For
    /// OpenCode, the TUI can render an idle composer as status chrome only, so
    /// callers may use this as a dispatch-ready signal.
    pub fn is_idle_chrome_only_output(&self, output: &str) -> bool {
        if !matches!(self.binary.as_str(), "codex" | "opencode") || self.has_busy_cue(output) {
            return false;
        }

        let mut saw_status = false;
        for line in output
            .lines()
            .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
        {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !self.is_ignorable_output_line(trimmed) {
                return false;
            }
            if self.is_idle_status_line(trimmed) || is_opencode_idle_splash_anchor_line(trimmed) {
                saw_status = true;
            }
        }
        saw_status
    }

    /// Bottom-N counterpart of [`is_idle_chrome_only_output`] for OpenCode
    /// post-turn idle detection. After a turn completes the pane keeps
    /// completed-turn output (bash commands, "Thought:", "Click to expand")
    /// in scrollback above the idle bottom chrome. The all-lines
    /// [`is_idle_chrome_only_output`] returns `false` because those
    /// scrollback lines are non-ignorable, but the bottom shows a genuine
    /// idle composer. This method mirrors the bottom-N strategy used
    /// by [`dispatch_blocker_reason`] for busy-cue detection, but instead
    /// of requiring every bottom line to be chrome, it checks for a
    /// contiguous idle chrome suffix of at least `min_chrome` lines
    /// containing at least one status/footer line.
    pub fn is_bottom_idle_chrome(&self, output: &str, bottom_n: usize) -> bool {
        if !matches!(self.binary.as_str(), "codex" | "opencode") || self.has_busy_cue(output) {
            return false;
        }

        let Some(scan) = self.scan_bottom_idle_chrome(output, bottom_n) else {
            return false;
        };

        if self.binary == "opencode" && is_opencode_mini_footer_line(&scan.recent[0]) {
            return scan.has_empty_opencode_mini_composer();
        }
        let min_chrome =
            if self.binary == "opencode" && !is_opencode_footer_version_line(&scan.recent[0]) {
                4
            } else {
                1
            };
        scan.satisfies(min_chrome)
    }

    /// One bounded bottom-of-pane idle-chrome observation, shared by
    /// [`Self::is_bottom_idle_chrome`] and
    /// [`Self::bottom_idle_chrome_suffix_present`] so the window definition
    /// cannot drift between the readiness and stale-busy-cue consumers.
    ///
    /// `#opencodeharnessswitch`: the window is bounded in *meaningful* rows,
    /// not raw terminal rows. tmux captures the full pane height, and OpenCode
    /// pads the gap between its composer box and the bottom
    /// `<cwd>:<branch> … <version>` status line with blank rows. Taking raw rows
    /// first spent the whole window on that padding and left a single chrome
    /// line — under `min_chrome` — so a genuinely idle cold-start pane never
    /// became dispatch-ready and the auto-trigger recorded `no_prompt_after_30s`
    /// after 30s. Filtering before `take` mirrors
    /// [`recent_normalized_bottom_lines`], which already normalizes trailing
    /// blank rows away for the busy-cue window.
    fn scan_bottom_idle_chrome(
        &self,
        output: &str,
        bottom_n: usize,
    ) -> Option<BottomIdleChromeScan> {
        let recent: Vec<String> = output
            .lines()
            .rev()
            .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .take(bottom_n)
            .collect();

        if recent.is_empty() {
            return None;
        }

        let mut chrome_count = 0usize;
        let mut has_status = false;
        let mut has_dispatch_ready_prompt = false;
        let mut composer_holds_draft = false;
        for line in &recent {
            if !self.is_ignorable_output_line(line) {
                if self.is_dispatch_ready_prompt_line(line) {
                    has_dispatch_ready_prompt = true;
                    chrome_count += 1;
                    continue;
                }
                // OpenCode's idle chrome sits *below* the composer — the box
                // rule, the build-plan line, the keybinding hints, and the
                // cwd/version status all render underneath it. Counting chrome
                // alone therefore reaches `min_chrome` before the scan ever sees
                // the composer, so a composer holding operator text would report
                // idle and route would inject over it. Only the padding-bounded
                // window hid that before; reject it explicitly instead.
                composer_holds_draft =
                    self.binary == "opencode" && is_opencode_composer_draft_line(line);
                break;
            }
            chrome_count += 1;
            if self.is_idle_status_line(line) || is_opencode_idle_splash_anchor_line(line) {
                has_status = true;
            }
        }

        Some(BottomIdleChromeScan {
            recent,
            chrome_count,
            has_status,
            has_dispatch_ready_prompt,
            composer_holds_draft,
        })
    }

    /// Return true when a captured child transcript shows an idle harness
    /// prompt or prompt-equivalent idle chrome.
    pub fn output_prompt_visible(&self, output: &str) -> bool {
        // Codex's first-run authentication selector uses the same leading `>`
        // glyph as its normal composer. Treating that selector as ready submits
        // the agent-doc reopen into the login UI and defeats the bounded
        // startup-miss path. The blocker stays active until a genuine composer
        // is rendered *after* the latest authentication marker, so completed
        // login scrollback cannot permanently suppress readiness.
        if self.codex_auth_screen_active(output) {
            return false;
        }
        // #opencode-idle-detection-post-turn: for OpenCode, check only the bottom
        // N lines for idle chrome instead of requiring the entire scrollback to be
        // ignorable chrome. After a turn completes the pane keeps completed-turn
        // output in scrollback above the idle bottom chrome; the all-lines
        // is_idle_chrome_only_output returns false for those non-ignorable
        // scrollback lines, preventing idle detection. The bottom-N approach
        // mirrors dispatch_blocker_reason's strategy.
        if self.binary == "opencode" && self.is_bottom_idle_chrome(output, 12) {
            return true;
        }
        // `#watcherbusyrestart`: Grok Build draws its composer as a box
        // (`│ ❯ … │`), so the bare-glyph prompt match below never fires and a
        // grok actor that left `Ready` (for example a supervisor restart
        // request) could never be observed idle again from its own output. The
        // structural projection is the same proof dispatch already uses: an
        // empty or ghost-only box followed only by idle footer chrome, with no
        // active-turn cue. A background watcher panel above the box is
        // scrollback, not a running turn.
        if self.binary == "grok"
            && matches!(
                project_pane_composer(output, self),
                PaneComposerProjection::ReadyEmpty { .. }
            )
        {
            return true;
        }
        if self.is_idle_chrome_only_output(output) {
            return true;
        }
        let Some(line) = self.last_prompt_candidate(output) else {
            return false;
        };
        let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(&line);
        let stripped = stripped.trim();
        self.matches_prompt(stripped)
            || (self.binary == "codex"
                && codex_prompt_candidate_is_dim_placeholder(output, stripped))
    }

    /// Same logic as [`is_bottom_idle_chrome`] but without the `has_busy_cue()`
    /// guard. Used by `dispatch_blocker_reason()` to detect stale busy cues:
    /// when the very bottom of the pane shows a contiguous idle-composer chrome
    /// suffix, any `esc to interrupt` in scrollback above is from a completed
    /// turn and must not block dispatch. (#jb-stale-busy-idle-footer)
    fn bottom_idle_chrome_suffix_present(&self, output: &str, bottom_n: usize) -> bool {
        if !matches!(self.binary.as_str(), "opencode" | "claude") {
            return false;
        }

        let Some(scan) = self.scan_bottom_idle_chrome(output, bottom_n) else {
            return false;
        };

        if self.binary == "opencode" && is_opencode_mini_footer_line(&scan.recent[0]) {
            return scan.has_empty_opencode_mini_composer();
        }
        let min_chrome = if self.binary == "opencode" { 4 } else { 2 };
        scan.satisfies(min_chrome)
    }

    /// Return true when recent pane output indicates the harness is present but
    /// not actually idle for a routed trigger yet.
    pub fn has_busy_cue(&self, output: &str) -> bool {
        self.dispatch_blocker_reason(output).is_some()
    }

    /// Return the recent pane line that proves an active turn — the interrupt
    /// hint (`esc to interrupt`) or a working spinner with an elapsed-seconds
    /// timer. Busy-guard refusals cite this concrete proof instead of the
    /// ambiguous composer/permission footer, which shows in both idle and busy
    /// states (#session-restart-refusal-shows-busy-proof). Returns the
    /// original-case, trimmed line, or None when no active-turn proof line is
    /// present (idle, or a non-turn blocker such as a permission prompt).
    pub fn busy_proof_line(&self, output: &str) -> Option<String> {
        output
            .lines()
            .rev()
            .take(CLAUDE_BUSY_CUE_SCAN_LINES)
            .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .find(|line| {
                let lower = line.to_ascii_lowercase();
                lower.contains("esc to interrupt") || is_claude_working_spinner_line(&lower)
            })
    }

    /// Proof that a busy ready-wait should stop instead of spending its budget.
    ///
    /// [`busy_proof_line`] only matches `esc to interrupt` and a Claude working
    /// spinner. Grok Build's live turn is `Ctrl+c:cancel` or a `[stop]` footer,
    /// so a dispatch-only route waited out the editor budget and Idea reported
    /// the unclassified deferral as a persistent failure. Permission prompts
    /// are not this proof: those can clear inside the wait.
    pub fn active_turn_budget_abort_cue(&self, output: &str) -> Option<String> {
        if self.binary == "grok"
            && let Some(reason) = grok::blocker(output)
        {
            return Some(reason);
        }
        self.busy_proof_line(output)
    }

    /// True when Codex's bottom active-turn window contains a live busy cue.
    ///
    /// Route admission and post-submit dispatch proof must share this exact
    /// observation. A broader scrollback scan can treat a completed turn as
    /// the baseline busy state and make a real idle -> busy edge unprovable.
    pub fn codex_active_turn_is_busy(&self, output: &str) -> bool {
        if self.binary != "codex" {
            return false;
        }
        let recent = recent_normalized_bottom_lines(output, 8);
        codex_active_turn_busy(&recent)
    }

    pub fn is_help_screen_output(&self, output: &str) -> bool {
        match self.binary.as_str() {
            "opencode" => is_opencode_help_screen(output),
            _ => false,
        }
    }

    /// Return a short reason when recent pane output shows that route should
    /// not inject a new trigger yet.
    pub fn dispatch_blocker_reason(&self, output: &str) -> Option<String> {
        if self.codex_auth_screen_active(output) {
            return Some("codex authentication screen".to_string());
        }

        if self.codex_conversation_open_elsewhere(output) {
            return Some(CODEX_CONVERSATION_OPEN_ELSEWHERE_BLOCKER.to_string());
        }

        if self.codex_update_dialog_active(output) {
            return Some(CODEX_UPDATE_AVAILABLE_BLOCKER.to_string());
        }

        if agent_doc_turn_executor_tmux::prompt::parse_prompt(output).active {
            return Some("active permission prompt".to_string());
        }

        if self.is_help_screen_output(output) {
            return Some("help/usage screen detected".to_string());
        }

        if self.binary == "grok" {
            return grok::blocker(output);
        }

        if self.binary == "opencode" {
            // #opencode-post-turn-false-active: check only the recent bottom
            // lines for a genuine busy cue instead of scanning the whole
            // capture for any non-idle line. After the first turn the pane
            // keeps completed-turn output in scrollback (bash commands,
            // "Thought:", "Click to expand") which is non-chrome but NOT an
            // active turn, and OpenCode's idle state renders no standalone `>`
            // prompt — so the old all-lines `has_non_idle_content &&
            // !has_ready_prompt` heuristic produced false "opencode active
            // turn" stalls on dispatch-only reopen. Mirror the Claude branch's
            // bottom-N busy-cue strategy.
            let recent = recent_normalized_bottom_lines(output, 12);
            if opencode_active_turn_busy(&recent) {
                // #jb-stale-busy-idle-footer: when `esc to interrupt` appears
                // in scrollback but the very bottom of the pane is a contiguous
                // idle-composer chrome suffix (ctrl+p commands, context %,
                // cwd/version status), the busy cue is stale — the turn has
                // completed and the TUI has redrawn the idle footer below the
                // old `Working` banner. Override the busy classification.
                if self.bottom_idle_chrome_suffix_present(output, 12) {
                    return None;
                }
                return Some("opencode active turn".to_string());
            }
            return None;
        }

        if self.binary == "claude" {
            // #jb-stale-busy-idle-footer part 1: give Claude a busy cue keyed on the
            // active-turn markers (interrupt hint or the working spinner with an
            // elapsed-seconds timer). This must fire before any composer/footer-based
            // idle inference so a live turn is never mis-read as idle once the static
            // status line becomes ignorable (part 2).
            // #jbsteerinterrupt: Claude's composer chrome is tall (blank row +
            // two box borders + composer + status + permissions hint = 6 rows)
            // and Claude Code renders transient rows above it (rotating `Tip:`
            // hints, `⎿` tool-result rows). A live capture put the spinner at
            // exactly row 8 — the last slot of the old window — so a single extra
            // transient row dropped the busy cue and the route dispatched into
            // the running turn. Scan deep enough to clear the chrome with margin;
            // `bottom_idle_chrome_suffix_present` below still cancels a stale
            // scrollback cue sitting above a redrawn idle footer.
            let recent = output
                .lines()
                .rev()
                .take(CLAUDE_BUSY_CUE_SCAN_LINES)
                .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
                .map(|line| line.trim().to_ascii_lowercase())
                .collect::<Vec<_>>();
            if claude_artifact_picker_open(&recent) {
                return Some("claude artifact picker open".to_string());
            }
            if claude_active_turn_busy(&recent) {
                // #jbsteerinterrupt: no idle-chrome override for Claude. The
                // `#jb-stale-busy-idle-footer` part-2 override cancelled a live
                // cue here, because the only thing it ever matched on a Claude
                // pane was `has_dispatch_ready_prompt` — the bare `❯` composer
                // and the `⏵⏵ … (shift+tab to cycle)` permissions hint. A live
                // capture proves Claude Code renders BOTH of those *during* an
                // active turn (it accepts type-ahead while working), so they are
                // static chrome, not idle evidence, and the override fired on
                // genuinely busy panes. That is what let the route promote a busy
                // actor to ready and dispatch into the running turn, which Claude
                // Code renders as "Interrupted".
                //
                // Unlike OpenCode's lingering `Working (21s - esc to interrupt)`
                // banner, Claude Code replaces the spinner row with the final
                // response when a turn ends, so there is no stale-spinner shape
                // to suppress. If a cue ever does linger in scrollback the result
                // is a deferred dispatch (queue behind the pane), which is the
                // safe direction: `#realtime-steering-verbatim` says the prompt is
                // already in the document and the running turn should consume it
                // as steering, so never interrupting is strictly correct.
                return Some("active claude turn".to_string());
            }
            return None;
        }

        if self.binary != "codex" {
            return None;
        }

        let recent = recent_normalized_bottom_lines(output, 8);

        if recent.iter().any(|line| {
            line == "tab to queue message"
                || line.starts_with("tab to queue message ")
                || line.contains(" tab to queue message")
        }) {
            return Some("queued draft in composer".to_string());
        }

        if self.codex_active_turn_is_busy(output) {
            return Some("active codex turn".to_string());
        }

        if recent.iter().any(|line| {
            line.contains("hook needs review") || line.contains("open /hooks to review")
        }) {
            return Some("codex hook review prompt".to_string());
        }

        if let Some(reason) = recent
            .first()
            .and_then(|line| codex_history_search_row(line))
        {
            return Some(reason.to_string());
        }

        recent
            .iter()
            .any(|line| line.contains("press enter to restart") && line.contains("to exit"))
            .then(|| "clean-exit restart prompt".to_string())
    }

    fn codex_auth_screen_active(&self, output: &str) -> bool {
        if self.binary != "codex" {
            return false;
        }

        let mut latest_auth_marker = None;
        let mut latest_ready_prompt = None;
        for (index, raw_line) in output.lines().enumerate() {
            let line = agent_doc_turn_executor_tmux::prompt::strip_ansi(raw_line);
            let trimmed = line.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("sign in with chatgpt")
                || lower.contains("provide your own api key")
                || lower.contains("finish signing in via your browser")
                || lower.contains("auth.openai.com/oauth")
                || lower.contains("sign in with device code")
            {
                latest_auth_marker = Some(index);
            }
            if self.is_dispatch_ready_prompt_line(trimmed) {
                latest_ready_prompt = Some(index);
            }
        }

        latest_auth_marker
            .is_some_and(|auth_index| latest_ready_prompt.is_none_or(|prompt| prompt <= auth_index))
    }

    fn codex_conversation_open_elsewhere(&self, output: &str) -> bool {
        if self.binary != "codex" {
            return false;
        }

        let mut latest_lock_marker = None;
        let mut latest_fork_action = None;
        let mut latest_ready_prompt = None;
        for (index, raw_line) in output.lines().enumerate() {
            let line = agent_doc_turn_executor_tmux::prompt::strip_ansi(raw_line);
            let trimmed = line.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("this conversation is open in another app") {
                latest_lock_marker = Some(index);
            }
            if lower.contains("r retry") && lower.contains("f fork") {
                latest_fork_action = Some(index);
            }
            if self.is_dispatch_ready_prompt_line(trimmed) {
                latest_ready_prompt = Some(index);
            }
        }

        latest_lock_marker
            .zip(latest_fork_action)
            .is_some_and(|(lock_index, fork_index)| {
                fork_index >= lock_index
                    && latest_ready_prompt.is_none_or(|prompt| prompt <= fork_index)
            })
    }

    fn codex_update_dialog_active(&self, output: &str) -> bool {
        if self.binary != "codex" {
            return false;
        }

        let mut latest_update_marker = None;
        let mut latest_dialog_action = None;
        let mut latest_ready_prompt = None;
        for (index, raw_line) in output.lines().enumerate() {
            let line = agent_doc_turn_executor_tmux::prompt::strip_ansi(raw_line);
            let trimmed = line.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("update available") {
                latest_update_marker = Some(index);
            }
            if lower.contains("enter continue") && lower.contains("esc skip") {
                latest_dialog_action = Some(index);
            }
            if self.is_dispatch_ready_prompt_line(trimmed) {
                latest_ready_prompt = Some(index);
            }
        }

        latest_update_marker.zip(latest_dialog_action).is_some_and(
            |(marker_index, action_index)| {
                action_index >= marker_index
                    && latest_ready_prompt.is_none_or(|prompt| prompt <= action_index)
            },
        )
    }

    /// Return a reason when the latest pane output shows live user input or
    /// another interactive composer state that must block replacement.
    pub fn protected_prompt_input_reason(&self, output: &str) -> Option<String> {
        self.protected_prompt_input_reason_at_cursor(output, None)
    }

    /// Cursor-aware counterpart to [`Self::protected_prompt_input_reason`].
    /// A dialog or queue hint can render below the cursor, so those still read
    /// the whole pane; only the composer is scoped, because a status line is
    /// user-configured and no row list can name every one of them
    /// (`#codexfooterrowcomposer`). Prefer this wherever a pane is at hand and
    /// a missed draft would be lost.
    pub fn protected_prompt_input_reason_at_cursor(
        &self,
        output: &str,
        cursor_y: Option<usize>,
    ) -> Option<String> {
        if let Some(reason) = self.dispatch_blocker_reason(output) {
            match reason.as_str() {
                "active permission prompt" => return Some(reason),
                CODEX_CONVERSATION_OPEN_ELSEWHERE_BLOCKER | CODEX_UPDATE_AVAILABLE_BLOCKER => {
                    return Some(reason);
                }
                "queued draft in composer"
                | "interactive shell reverse-i-search"
                | "interactive shell history search" => return Some(reason),
                _ => {}
            }
        }

        if self.binary != "codex" {
            return None;
        }

        let scoped = cursor_scoped_prompt_content(output, self, cursor_y);
        let candidate = self.last_prompt_candidate(&scoped)?;
        let trimmed = agent_doc_turn_executor_tmux::prompt::strip_ansi(&candidate);
        let trimmed = trimmed.trim();
        if !matches!(trimmed.chars().next(), Some('>' | '›' | '❯')) {
            return None;
        }
        if self.is_dispatch_ready_prompt_line(trimmed) {
            return None;
        }
        if codex_prompt_candidate_is_dim_placeholder(&scoped, trimmed) {
            return None;
        }
        if Self::agent_doc_session_control_prompt(trimmed) {
            return None;
        }

        Some("drafted prompt input".to_string())
    }

    fn agent_doc_session_control_prompt(line: &str) -> bool {
        let mut chars = line.chars();
        if !matches!(chars.next(), Some('>' | '›' | '❯')) {
            return false;
        }
        let payload = chars.as_str().trim_start();
        let mut parts = payload.split_whitespace();
        let Some(command) = parts.next() else {
            return false;
        };
        let command_name = command.rsplit(['/', '\\']).next().unwrap_or(command);
        if command_name != "agent-doc" || parts.next() != Some("session") {
            return false;
        }
        matches!(
            parts.next(),
            Some("clear" | "interrupt-clear" | "stop" | "restart" | "restart-supervisor")
        )
    }

    /// Return the most recent non-empty, non-footer line from a captured transcript.
    pub fn last_prompt_candidate(&self, output: &str) -> Option<String> {
        if self.binary == "grok" {
            return match project_pane_composer(output, self) {
                PaneComposerProjection::ReadyEmpty { evidence } => {
                    Some(evidence.compatibility_candidate())
                }
                PaneComposerProjection::OperatorDraft { preview } => {
                    Some(format!("│ ❯ {preview} │"))
                }
                PaneComposerProjection::AgentAddressed { .. }
                | PaneComposerProjection::Busy
                | PaneComposerProjection::Absent => None,
            };
        }
        let output = if self.binary == "codex" {
            codex_without_new_chat_trailer(output)
        } else {
            std::borrow::Cow::Borrowed(output)
        };
        let output = output.as_ref();
        if self.binary == "codex"
            && let Some(placeholder) = codex_idle_placeholder_candidate(output)
        {
            return Some(placeholder);
        }
        if matches!(self.binary.as_str(), "claude" | "codex") {
            let lines: Vec<String> = output
                .lines()
                .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
                .collect();
            // `#agentpanelghostdraft`: rows after Claude's bottom rule are
            // status lines and the agents panel, never the composer.
            let end = claude_composer_rows_end(self, &lines);
            let last = lines[..end]
                .iter()
                .rposition(|line| !self.is_ignorable_output_line(line))?;
            let first_row = if self.binary == "codex" {
                codex_composer_first_row(&lines, last)
            } else {
                claude_composer_first_row(&lines, last)
            };
            return Some(lines[first_row].trim().to_string());
        }
        output
            .lines()
            .rev()
            .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
            .map(|line| line.trim().to_string())
            .find(|line| !self.is_ignorable_output_line(line))
    }

    /// Check if a process name is recognized as an agent process for this harness.
    pub fn is_agent_process_name(&self, cmd: &str) -> bool {
        cmd.is_empty() || self.process_names.contains(&cmd.to_string())
    }

    /// Check if a command line (from ps) belongs to an agent session.
    #[allow(dead_code)]
    pub fn cmdline_is_agent(&self, cmdline: &str) -> bool {
        self.process_names.iter().any(|name| cmdline.contains(name))
    }
}

/// `#runfrontendcrashed`: prompt lines that common interactive shell prompts
/// render identically to an empty harness composer.
pub fn is_shell_ambiguous_prompt_glyph(line: &str) -> bool {
    let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
    matches!(
        stripped.trim(),
        "❯" | "⏵" | ">" | "›" | "$" | "%" | "#" | "λ" | "➜" | "→" | "»"
    )
}

fn is_horizontal_rule_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 8 && trimmed.chars().all(|c| matches!(c, '─' | '━' | '═' | '-'))
}

/// Result of one bounded bottom-of-pane idle-chrome scan.
///
/// `recent` is guaranteed non-empty (the scan returns `None` otherwise), so
/// callers may index `recent[0]` — the bottom-most meaningful row — when their
/// `min_chrome` policy depends on which footer shape the harness rendered.
struct BottomIdleChromeScan {
    recent: Vec<String>,
    chrome_count: usize,
    has_status: bool,
    has_dispatch_ready_prompt: bool,
    /// The scan stopped on an OpenCode composer row carrying operator text.
    /// Idle chrome below a drafted composer is not proof of an empty composer.
    composer_holds_draft: bool,
}

impl BottomIdleChromeScan {
    fn has_empty_opencode_mini_composer(&self) -> bool {
        !is_opencode_mini_busy_footer_line(&self.recent[0])
            && self
                .recent
                .get(1)
                .is_some_and(|line| line == "┃" || is_opencode_idle_splash_anchor_line(line))
    }

    fn satisfies(&self, min_chrome: usize) -> bool {
        if self.composer_holds_draft {
            return false;
        }
        (self.chrome_count >= min_chrome && self.has_status) || self.has_dispatch_ready_prompt
    }
}

/// The row holding the `›` of a Codex composer whose body ends at `last`.
///
/// A draft that wraps, or holds a newline, continues on rows indented to the
/// composer's text column and carrying no prompt glyph, so its last row says
/// nothing about being a composer (`#codexfooterrowcomposer`). The walk stops at
/// a blank row or an unindented row, which is where transcript text ends. `last`
/// comes back unchanged when no `›` joins it.
fn codex_composer_first_row(lines: &[String], last: usize) -> usize {
    let mut row = last;
    while row > 0 && lines[row].starts_with("  ") {
        row -= 1;
        let line = lines[row].trim_end();
        if line.starts_with('›') {
            return row;
        }
        if line.is_empty() {
            break;
        }
    }
    last
}

/// The `❯` row of a Claude composer whose body ends at `last`.
///
/// A draft that wraps, or holds a newline, continues on indented rows with no
/// prompt glyph (`#managedipcdraftguard`), so its last row reads as neither a
/// prompt nor a draft, and a route typed onto it. Claude frames its composer
/// between two rules, and paragraph breaks render as blank rows, so the walk
/// crosses those. The rule directly above the `❯` is what tells the composer
/// from an option menu, whose rows have the same shape. An empty `❯` row claims
/// nothing: text under it is a prompt suggestion as often as input, and resolving
/// to that row would read the composer as ready.
fn claude_composer_first_row(lines: &[String], last: usize) -> usize {
    let mut row = last;
    while row > 0 && (lines[row].starts_with("  ") || lines[row].trim().is_empty()) {
        row -= 1;
        if lines[row].starts_with('❯') {
            let framed = row > 0 && lines[row - 1].trim_start().starts_with(['─', '━']);
            let has_text = lines[row].trim() != "❯";
            return if framed && has_text { row } else { last };
        }
    }
    last
}

/// The rows of the composer Claude frames between two rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaudeComposerFrame {
    /// The `❯` row directly under the top rule.
    prompt_row: usize,
    /// The rule that closes the composer. Every row after it is chrome.
    bottom_rule: usize,
}

/// The bottom-most composer Claude framed between two rules, from ANSI-stripped
/// rows (`#agentpanelghostdraft`).
///
/// Claude draws its status lines, and, while subagents or shells run, an
/// agents panel (`● main`, `◯ general-purpose …`), below the composer's bottom
/// rule. When that panel has focus, Claude marks the selected row with the same
/// `❯` glyph its composer uses, so a reader that took the last row through the
/// cursor read `❯ ◯ general-purpose …` as an operator draft. The frame tells
/// them apart: the composer's `❯` sits at column 0 directly under a rule, its
/// draft continues on blank or indented rows, and a rule at column 0 closes it.
/// `None` when no frame closes, which includes a capture scoped to a cursor
/// inside the composer.
fn claude_composer_frame(lines: &[String]) -> Option<ClaudeComposerFrame> {
    let prompt_row = (1..lines.len()).rev().find(|&row| {
        lines[row].starts_with('❯') && lines[row - 1].trim_start().starts_with(['─', '━'])
    })?;
    for (row, line) in lines.iter().enumerate().skip(prompt_row + 1) {
        if line.starts_with(['─', '━']) {
            return Some(ClaudeComposerFrame {
                prompt_row,
                bottom_rule: row,
            });
        }
        if !(line.trim().is_empty() || line.starts_with("  ")) {
            return None;
        }
    }
    None
}

/// A row of the agents panel Claude draws below its composer while subagents
/// or shells run: `● main`, `◯ general-purpose  waiting on 1 shell · …`, and
/// the same rows behind the `❯` that marks the selection once the panel has
/// focus. Only meaningful below the composer's bottom rule: inside the
/// composer the same text is operator input.
fn is_claude_agents_panel_row(trimmed: &str) -> bool {
    let row = trimmed
        .strip_prefix('❯')
        .map_or(trimmed, |rest| rest.trim_start_matches(char::is_whitespace));
    let Some(rest) = ['●', '◯', '○', '◉', '◎']
        .iter()
        .find_map(|glyph| row.strip_prefix(*glyph))
    else {
        return false;
    };
    rest.starts_with(char::is_whitespace) && !rest.trim().is_empty()
}

/// Claude's context-size hint that shares the status area under the composer
/// (`new task? /clear to save 129.9k tokens`).
fn is_claude_clear_to_save_hint(trimmed: &str) -> bool {
    trimmed.contains("/clear to save") && trimmed.ends_with("tokens")
}

/// The end (exclusive) of the rows a composer read may use
/// (`#agentpanelghostdraft`).
///
/// When Claude's frame is visible and every row after its bottom rule is
/// chrome Claude draws there (status lines, the permission-mode footer, the
/// `/clear` hint, the agents panel), the read stops at that rule. Any other
/// row below it, such as a shell prompt after the harness died
/// (`#runfrontendcrashed`) or a user-configured status line, keeps every row
/// in play: only a cursor can bound a composer whose surroundings are unknown.
fn claude_composer_rows_end(harness: &HarnessConfig, lines: &[String]) -> usize {
    if harness.binary != "claude" {
        return lines.len();
    }
    let Some(frame) = claude_composer_frame(lines) else {
        return lines.len();
    };
    if claude_chrome_rows(harness, &lines[frame.bottom_rule + 1..]) {
        frame.bottom_rule
    } else {
        lines.len()
    }
}

/// True when every row is chrome Claude draws below its composer's bottom
/// rule: blank rows, status and permission-mode lines, the `/clear` hint, and
/// agents-panel rows.
fn claude_chrome_rows(harness: &HarnessConfig, rows: &[String]) -> bool {
    rows.iter().all(|line| {
        let trimmed = line.trim();
        trimmed.is_empty()
            || harness.is_ignorable_output_line(trimmed)
            || is_claude_clear_to_save_hint(trimmed)
            || is_claude_agents_panel_row(trimmed)
    })
}

/// Stable refusal text for [`claude_composer_unfocused_at_cursor`].
pub const CLAUDE_COMPOSER_UNFOCUSED_REASON: &str = "the Claude composer does not have focus; the cursor is below it, on a panel such as the agents panel";

/// True when the terminal cursor sits below the bottom rule of Claude's framed
/// composer (`#agentpanelghostdraft`).
///
/// Claude keeps the cursor in its composer while the composer has focus. A
/// cursor below the bottom rule means another surface, such as the agents
/// panel reached with `↓ to manage`, has focus, and keys typed into the pane go
/// to that surface. Callers must neither read the row under the cursor as a
/// draft nor type a trigger there: the composer is ready again once focus
/// returns to it. Every row from the bottom rule through the cursor must be
/// Claude chrome; a cursor on anything else below the frame (a shell prompt
/// after the harness died) is not a Claude surface and stays with the
/// existing readers.
pub fn claude_composer_unfocused_at_cursor(
    harness: &HarnessConfig,
    content: &str,
    cursor_y: Option<usize>,
) -> bool {
    if harness.binary != "claude" {
        return false;
    }
    let Some(cursor_y) = cursor_y else {
        return false;
    };
    let lines: Vec<String> = content
        .lines()
        .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
        .collect();
    let Some(frame) = claude_composer_frame(&lines) else {
        return false;
    };
    cursor_y > frame.bottom_rule
        && cursor_y < lines.len()
        && claude_chrome_rows(harness, &lines[frame.bottom_rule + 1..=cursor_y])
}

fn protected_prompt_draft_preview_from_candidate(
    candidate: &str,
    harness: &HarnessConfig,
) -> Option<String> {
    let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(candidate);
    let normalized = if harness.binary == "claude" {
        claude_prompt_without_context_chip(stripped.trim())
    } else {
        std::borrow::Cow::Borrowed(stripped.trim())
    };
    bounded_redacted_draft_preview(normalized.as_ref())
}

/// Bound and secret-redact composer text before it crosses a diagnostic or UI
/// boundary. Composer projections retain the complete text for ownership
/// decisions; callers must use this helper before surfacing that text.
pub fn bounded_redacted_draft_preview(text: &str) -> Option<String> {
    let redacted = agent_doc_secret_redact::redact(text);
    let preview = redacted.trim();
    if preview.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 160;
    let mut chars = preview.chars();
    let shortened: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{shortened}..."))
    } else {
        Some(shortened)
    }
}

/// Return an agent-doc diagnostic that was accidentally rendered inside the
/// harness composer. The prompt prefix proves this is current composer text;
/// the `[agent-doc] ` prefix proves its producer. It is therefore neither an
/// empty composer nor operator-owned draft text.
fn agent_owned_notice_from_prompt_candidate(
    candidate: &str,
    harness: &HarnessConfig,
) -> Option<String> {
    let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(candidate);
    let trimmed = stripped.trim();
    harness.prompt_patterns.iter().find_map(|prompt| {
        trimmed
            .strip_prefix(prompt)
            .map(str::trim_start)
            .filter(|suffix| suffix.starts_with("[agent-doc] "))
            .map(ToOwned::to_owned)
    })
}

pub fn protected_prompt_draft_preview(harness: &HarnessConfig, content: &str) -> Option<String> {
    protected_prompt_draft_preview_at_cursor(harness, content, None)
}

/// Cursor-aware counterpart to [`protected_prompt_draft_preview`].
pub fn protected_prompt_draft_preview_at_cursor(
    harness: &HarnessConfig,
    content: &str,
    cursor_y: Option<usize>,
) -> Option<String> {
    let scoped = cursor_scoped_prompt_content(content, harness, cursor_y);
    let candidate = harness.last_prompt_candidate(&scoped)?;
    protected_prompt_draft_preview_from_candidate(&candidate, harness)
}

/// Reactive projection of one ANSI-preserving pane-capture source observation.
///
/// Readiness, draft protection, and dynamic autosuggest handling consume this
/// single projection so they cannot classify the same snapshot differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneComposerReadinessEvidence {
    Prompt { rendered: String },
    CodexIdleStatusChrome,
    OpenCodeIdleStatusChrome,
    OpenCodeBottomIdleChrome,
}

impl PaneComposerReadinessEvidence {
    fn compatibility_candidate(self) -> String {
        match self {
            Self::Prompt { rendered } => rendered,
            Self::CodexIdleStatusChrome => "codex idle status chrome".to_string(),
            Self::OpenCodeIdleStatusChrome => "opencode idle status chrome".to_string(),
            Self::OpenCodeBottomIdleChrome => "bottom idle chrome".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneComposerProjection {
    ReadyEmpty {
        evidence: PaneComposerReadinessEvidence,
    },
    OperatorDraft {
        preview: String,
    },
    /// Claude's empty composer is targeting a subagent. This is chrome, not an
    /// operator draft, but it is never safe for a session-level route submit:
    /// Claude would deliver the injected trigger to the addressed subagent.
    AgentAddressed {
        target: String,
    },
    Busy,
    Absent,
}

/// Project the current ANSI pane snapshot into its composer state.
/// `#clearnewchattrailer`: after `/clear` ("clear the terminal and start a new
/// chat"), Codex 0.158 paints its composer at the top of the viewport and the
/// new-chat banner plus the previous chat's exit summary BELOW it:
///
/// ```text
/// › Ask Codex to do anything
///   GPT-5.6-Sol high · ~/work/btakita/agent-loop · Context 0% used
///   >_ OpenAI Codex (v0.158.0)
///      ~/work/btakita/agent-loop
///   Welcome back. Familiar territory or a fresh adventure?
/// Token usage: total=308,270 input=266,138 (+ 28,432,000 cached) output=42,132
/// To continue this session, run codex resume, then select Review lazily task (01a0…)
/// ```
///
/// The bottom-up prompt scan then resolved to the `codex resume` line, so the
/// idle cleared pane read as not dispatch-ready and the clear verifier reported
/// `submission_unobserved` for a clear that had run (observed 2026-09-29,
/// `tasks/software/lazily.md` pane `%33`). Drop that trailer — only when it
/// starts at the banner, holds nothing but banner/summary rows, and sits under
/// a composer line — so the composer above it is what readiness sees.
fn codex_without_new_chat_trailer(content: &str) -> std::borrow::Cow<'_, str> {
    let lines: Vec<&str> = content.lines().collect();
    let normalized: Vec<String> = lines
        .iter()
        .map(|line| {
            agent_doc_turn_executor_tmux::prompt::strip_ansi(line)
                .trim()
                .to_string()
        })
        .collect();
    let Some(banner) = normalized
        .iter()
        .rposition(|line| line.starts_with(">_ OpenAI Codex"))
    else {
        return std::borrow::Cow::Borrowed(content);
    };
    let is_footer = |line: &str| line.is_empty() || is_codex_footer_row(line);
    let mut in_exit_summary = false;
    for (offset, line) in normalized[banner + 1..].iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with("Token usage:") {
            in_exit_summary = true;
            continue;
        }
        if in_exit_summary {
            // Wrapped `Token usage` / `codex resume` continuation rows.
            continue;
        }
        let banner_path = offset <= 1 && (line.starts_with("~/") || line.starts_with('/'));
        if banner_path || line.starts_with("Welcome back") || line.starts_with("Welcome to Codex") {
            continue;
        }
        return std::borrow::Cow::Borrowed(content);
    }
    // Everything between the composer and the banner is footer chrome; cut the
    // frame right after the composer so the footer cannot pose as a candidate.
    let Some(composer) = normalized[..banner]
        .iter()
        .rposition(|line| !is_footer(line))
        .filter(|&index| normalized[index].starts_with('›'))
    else {
        return std::borrow::Cow::Borrowed(content);
    };
    std::borrow::Cow::Owned(lines[..=composer].join("\n"))
}

pub fn project_pane_composer(content: &str, harness: &HarnessConfig) -> PaneComposerProjection {
    let content = if harness.binary == "codex" {
        codex_without_new_chat_trailer(content)
    } else {
        std::borrow::Cow::Borrowed(content)
    };
    let content = content.as_ref();
    if harness.binary == "grok" {
        if !harness.has_busy_cue(content) {
            return grok::project(content);
        }
        // Claude, Codex and OpenCode report a draft over a busy cue. Without
        // this, Grok's reads as an empty running composer.
        return match grok::follow_up_composer(content) {
            grok::FollowUpComposer::Draft { preview } => {
                PaneComposerProjection::OperatorDraft { preview }
            }
            grok::FollowUpComposer::Empty
            | grok::FollowUpComposer::Unreadable
            | grok::FollowUpComposer::EnterCancels => PaneComposerProjection::Busy,
        };
    }
    // OpenCode renders its composer as a box instead of a standalone prompt
    // glyph. Inspect that bottom composer before the busy cue collapses the
    // whole pane to `Busy`, otherwise an injected multi-page draft that failed
    // to submit is indistinguishable from an empty composer.
    if harness.binary == "opencode"
        && let Some(scan) = harness.scan_bottom_idle_chrome(content, 12)
    {
        if scan.composer_holds_draft
            && let Some(preview) = scan.recent.iter().find_map(|line| {
                line.strip_prefix('┃')
                    .map(str::trim)
                    .filter(|draft| !draft.is_empty())
                    .map(ToOwned::to_owned)
            })
        {
            return PaneComposerProjection::OperatorDraft { preview };
        }
        if is_opencode_mini_footer_line(&scan.recent[0]) {
            // Mini prints submitted prompts with the regular prompt glyph in
            // scrollback, above the separate vertically-marked live composer.
            if harness.has_busy_cue(content) {
                return PaneComposerProjection::Busy;
            }
            if scan.has_empty_opencode_mini_composer() {
                return PaneComposerProjection::ReadyEmpty {
                    evidence: PaneComposerReadinessEvidence::OpenCodeBottomIdleChrome,
                };
            }
        }
    }
    let latest_prompt_candidate = harness.last_prompt_candidate(content);
    let latest_agent_addressed_target = (harness.binary == "claude")
        .then(|| {
            latest_prompt_candidate
                .as_deref()
                .and_then(claude_agent_addressed_target)
        })
        .flatten();
    if let Some(target) = latest_agent_addressed_target {
        return PaneComposerProjection::AgentAddressed { target };
    }
    let latest_prompt_is_dim_placeholder =
        latest_prompt_candidate.as_deref().is_some_and(|candidate| {
            harness.is_prompt_line(candidate)
                && agent_doc_turn_executor_tmux::prompt::prompt_candidate_is_dim_placeholder(
                    content, candidate,
                )
        });

    if let Some(candidate) = latest_prompt_candidate.as_deref()
        && harness.is_prompt_line(candidate)
        && !harness.is_dispatch_ready_prompt_line(candidate)
        && !latest_prompt_is_dim_placeholder
        && agent_owned_notice_from_prompt_candidate(candidate, harness).is_none()
        && let Some(preview) = protected_prompt_draft_preview_from_candidate(candidate, harness)
    {
        return PaneComposerProjection::OperatorDraft { preview };
    }

    let latest_dispatch_ready_prompt = latest_prompt_candidate.filter(|line| {
        harness.is_dispatch_ready_prompt_line(line) || latest_prompt_is_dim_placeholder
    });

    // A rendered placeholder is conclusive proof of an empty Claude composer,
    // even when stale busy scrollback remains visible above it. Dynamic
    // autosuggest text is recognized once here from its dim ANSI style; wording
    // is deliberately irrelevant.
    if harness.binary == "claude"
        && latest_dispatch_ready_prompt.as_deref().is_some_and(|line| {
            harness.is_idle_placeholder_prompt_line(line) || latest_prompt_is_dim_placeholder
        })
    {
        return PaneComposerProjection::ReadyEmpty {
            evidence: PaneComposerReadinessEvidence::Prompt {
                rendered: latest_dispatch_ready_prompt.expect("checked as present"),
            },
        };
    }

    if harness.has_busy_cue(content) {
        return PaneComposerProjection::Busy;
    }
    if harness.binary == "opencode" && harness.is_idle_chrome_only_output(content) {
        return PaneComposerProjection::ReadyEmpty {
            evidence: PaneComposerReadinessEvidence::OpenCodeIdleStatusChrome,
        };
    }
    if harness.binary == "codex" && harness.is_bottom_idle_chrome(content, 12) {
        return PaneComposerProjection::ReadyEmpty {
            evidence: latest_dispatch_ready_prompt.map_or(
                PaneComposerReadinessEvidence::CodexIdleStatusChrome,
                |rendered| PaneComposerReadinessEvidence::Prompt { rendered },
            ),
        };
    }
    if harness.binary == "opencode" && harness.is_bottom_idle_chrome(content, 12) {
        return PaneComposerProjection::ReadyEmpty {
            evidence: latest_dispatch_ready_prompt.map_or(
                PaneComposerReadinessEvidence::OpenCodeBottomIdleChrome,
                |rendered| PaneComposerReadinessEvidence::Prompt { rendered },
            ),
        };
    }
    match latest_dispatch_ready_prompt {
        Some(rendered) => PaneComposerProjection::ReadyEmpty {
            evidence: PaneComposerReadinessEvidence::Prompt { rendered },
        },
        None => PaneComposerProjection::Absent,
    }
}

/// Return the operator's unsent composer text projected from the current pane
/// snapshot. Empty, busy, and absent composers do not produce a draft.
pub fn pane_composer_draft(harness: &HarnessConfig, content: &str) -> Option<String> {
    match project_pane_composer(content, harness) {
        PaneComposerProjection::OperatorDraft { preview } => Some(preview),
        PaneComposerProjection::ReadyEmpty { .. }
        | PaneComposerProjection::AgentAddressed { .. }
        | PaneComposerProjection::Busy
        | PaneComposerProjection::Absent => None,
    }
}

/// Restrict prompt inspection to the portion of the visible pane at or above
/// the terminal cursor. Claude and Codex render configurable status chrome
/// below their composer, so that suffix cannot participate in readiness or
/// draft detection.
fn content_through_cursor(content: &str, cursor_y: usize) -> Option<String> {
    let lines = content.lines().collect::<Vec<_>>();
    (cursor_y < lines.len()).then(|| lines[..=cursor_y].join("\n"))
}

fn cursor_scoped_prompt_content<'a>(
    content: &'a str,
    harness: &HarnessConfig,
    cursor_y: Option<usize>,
) -> std::borrow::Cow<'a, str> {
    if matches!(harness.binary.as_str(), "claude" | "codex")
        && let Some(scoped) = cursor_y.and_then(|row| content_through_cursor(content, row))
    {
        return std::borrow::Cow::Owned(scoped);
    }
    std::borrow::Cow::Borrowed(content)
}

/// Operator text a route can move aside and put back, without the prompt glyph.
///
/// `None` unless the composer is an operator draft. Ghost suggestions, an empty
/// box, and a draft whose body cannot be read return `None` so the caller fails
/// closed instead of restoring a redacted or truncated preview. The text is not
/// secret-redacted.
pub fn restorable_composer_draft_text(
    harness: &str,
    output: &str,
    cursor_y: Option<usize>,
) -> Option<String> {
    if !matches!(
        steering_delivery::running_turn_follow_up_composer_at_cursor(harness, output, cursor_y),
        steering_delivery::RunningTurnFollowUpComposer::Draft { .. }
    ) {
        return None;
    }
    let config = HarnessConfig::from_agent_name(harness);
    let scoped = cursor_scoped_prompt_content(output, &config, cursor_y);
    let text = match config.binary.as_str() {
        "grok" => grok::follow_up_draft_text(scoped.as_ref())?,
        "opencode" => opencode_restorable_draft_text(scoped.as_ref())?,
        "claude" | "codex" => prompt_composer_restorable_draft_text(&config, scoped.as_ref())?,
        _ => return None,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn prompt_glyph_body(trimmed: &str) -> Option<String> {
    let mut chars = trimmed.chars();
    match chars.next() {
        Some('>' | '›' | '❯') => Some(chars.as_str().trim_start().to_string()),
        _ => None,
    }
}

fn prompt_composer_restorable_draft_text(harness: &HarnessConfig, output: &str) -> Option<String> {
    let lines: Vec<String> = output
        .lines()
        .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
        .collect();
    let end = claude_composer_rows_end(harness, &lines);
    let last = lines[..end]
        .iter()
        .rposition(|line| !harness.is_ignorable_output_line(line))?;
    let first = if harness.binary == "codex" {
        codex_composer_first_row(&lines, last)
    } else {
        claude_composer_first_row(&lines, last)
    };
    let head = lines[first].trim();
    let head = if harness.binary == "claude" {
        claude_prompt_without_context_chip(head)
    } else {
        std::borrow::Cow::Borrowed(head)
    };
    let mut body = prompt_glyph_body(head.as_ref())?;
    if body.is_empty() {
        return None;
    }
    if first < last {
        for line in &lines[first + 1..=last] {
            if harness.is_ignorable_output_line(line) {
                break;
            }
            let cont = line.trim();
            if !body.ends_with('\n') {
                body.push('\n');
            }
            if !cont.is_empty() {
                body.push_str(cont);
            }
        }
    }
    Some(body.trim_end_matches('\n').to_string())
}

/// The full unsent composer body, including wrapped continuation rows.
///
/// [`pane_composer_draft`] is a bounded first-line preview. A stay-active
/// paragraph wraps, so an exact command match has to see the joined body
/// (`#gh589`).
pub fn joined_prompt_composer_draft_text(
    harness: &HarnessConfig,
    content: &str,
    cursor_y: Option<usize>,
) -> Option<String> {
    let scoped = cursor_scoped_prompt_content(content, harness, cursor_y);
    prompt_composer_restorable_draft_text(harness, scoped.as_ref())
}

fn opencode_restorable_draft_text(output: &str) -> Option<String> {
    let lines: Vec<String> = output
        .lines()
        .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
        .collect();
    let mut start = None;
    let mut end = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if is_opencode_composer_draft_line(trimmed) && !is_opencode_idle_chrome_line(trimmed) {
            if start.is_none() {
                start = Some(index);
            }
            end = Some(index);
            continue;
        }
        if start.is_some() {
            let blank_in_box = trimmed.is_empty() || trimmed == "┃";
            if blank_in_box {
                continue;
            }
            break;
        }
    }
    let start = start?;
    let end = end?;
    let mut rows = Vec::new();
    for line in &lines[start..=end] {
        let trimmed = line.trim();
        if is_opencode_idle_chrome_line(trimmed) {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix('┃') {
            rows.push(rest.trim().to_string());
        } else if trimmed.is_empty() && !rows.is_empty() {
            rows.push(String::new());
        }
    }
    while rows.last().is_some_and(|row| row.is_empty()) {
        rows.pop();
    }
    let text = rows.join("\n");
    (!text.trim().is_empty()).then_some(text)
}

/// Project the cursor-scoped composer from one ANSI pane snapshot.
pub fn project_pane_composer_at_cursor(
    content: &str,
    harness: &HarnessConfig,
    cursor_y: Option<usize>,
) -> PaneComposerProjection {
    let scoped = cursor_scoped_prompt_content(content, harness, cursor_y);
    let projection = project_pane_composer(&scoped, harness);
    // `#agentpanelghostdraft`: an empty composer that does not have focus is
    // not ready. A trigger typed now goes to the focused surface (the agents
    // panel), so readiness waits until focus returns. A real draft, an
    // addressed composer and a running turn keep their own projection.
    if matches!(projection, PaneComposerProjection::ReadyEmpty { .. })
        && claude_composer_unfocused_at_cursor(harness, content, cursor_y)
    {
        return PaneComposerProjection::Absent;
    }
    projection
}

/// Return agent-doc-owned composer residue from the cursor-scoped pane.
/// Callers may clear this text automatically; it must never be presented as an
/// operator draft that the operator needs to submit or remove.
pub fn agent_owned_composer_notice_at_cursor(
    harness: &HarnessConfig,
    content: &str,
    cursor_y: Option<usize>,
) -> Option<String> {
    let scoped = cursor_scoped_prompt_content(content, harness, cursor_y);
    let candidate = harness.last_prompt_candidate(&scoped)?;
    harness
        .is_prompt_line(&candidate)
        .then(|| agent_owned_notice_from_prompt_candidate(&candidate, harness))
        .flatten()
}

fn claude_history_recall_label(line: &str) -> Option<String> {
    let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
    let core = stripped
        .trim()
        .trim_matches(|ch| matches!(ch, '─' | '━' | '═' | '-' | ' '));
    let position = core.strip_prefix("History ")?;
    let (current, total) = position.split_once('/')?;
    let current = current.parse::<usize>().ok()?;
    let total = total.parse::<usize>().ok()?;
    (current > 0 && current <= total && total > 0).then(|| format!("History {current}/{total}"))
}

/// Return Claude Code's prompt-history navigation label when the current
/// cursor-scoped composer holds a recalled entry rather than operator-authored
/// text. Claude renders the label immediately above the recalled composer row.
///
/// Callers may clear this transient UI state before routing. The adjacency and
/// `OperatorDraft` checks keep an old `History n/m` line in scrollback from
/// authorizing a clear of a real draft.
pub fn claude_history_recall_at_cursor(
    harness: &HarnessConfig,
    content: &str,
    cursor_y: Option<usize>,
) -> Option<String> {
    if harness.binary != "claude" {
        return None;
    }
    let scoped = cursor_scoped_prompt_content(content, harness, cursor_y);
    if !matches!(
        project_pane_composer(&scoped, harness),
        PaneComposerProjection::OperatorDraft { .. }
    ) {
        return None;
    }
    let lines = scoped.lines().collect::<Vec<_>>();
    // `#agentpanelghostdraft`: a focused agents-panel row also starts with
    // `❯`; the framed composer's own row is the one the label sits above.
    let stripped: Vec<String> = lines
        .iter()
        .map(|line| agent_doc_turn_executor_tmux::prompt::strip_ansi(line))
        .collect();
    let prompt_row = match claude_composer_frame(&stripped) {
        Some(frame) => frame.prompt_row,
        None => lines
            .iter()
            .rposition(|line| harness.is_prompt_line(line))?,
    };
    lines[..prompt_row]
        .iter()
        .rev()
        .find(|line| {
            !agent_doc_turn_executor_tmux::prompt::strip_ansi(line)
                .trim()
                .is_empty()
        })
        .and_then(|line| claude_history_recall_label(line))
}

/// Cursor-aware counterpart to [`pane_composer_draft`]. For Claude and Codex,
/// arbitrary user-configured status lines below the composer are excluded.
pub fn pane_composer_draft_at_cursor(
    harness: &HarnessConfig,
    content: &str,
    cursor_y: Option<usize>,
) -> Option<String> {
    match project_pane_composer_at_cursor(content, harness, cursor_y) {
        PaneComposerProjection::OperatorDraft { preview } => Some(preview),
        PaneComposerProjection::ReadyEmpty { .. }
        | PaneComposerProjection::AgentAddressed { .. }
        | PaneComposerProjection::Busy
        | PaneComposerProjection::Absent => None,
    }
}

fn codex_history_search_row(line: &str) -> Option<&'static str> {
    if line.starts_with("reverse-i-search:") || line.starts_with("(reverse-i-search)") {
        Some("interactive shell reverse-i-search")
    } else if line.starts_with("i-search:") && line.contains("accept") && line.contains("cancel") {
        Some("interactive shell history search")
    } else {
        None
    }
}

pub fn dispatch_only_blocker_reason(harness: &HarnessConfig, content: &str) -> Option<String> {
    if let Some(reason) = harness.dispatch_blocker_reason(content) {
        return Some(reason);
    }
    if harness.binary != "codex"
        || !matches!(
            project_pane_composer(content, harness),
            PaneComposerProjection::Absent | PaneComposerProjection::Busy
        )
    {
        return None;
    }

    content.lines().rev().find_map(|raw_line| {
        let line = agent_doc_turn_executor_tmux::prompt::strip_ansi(raw_line);
        codex_history_search_row(&line.trim().to_ascii_lowercase()).map(str::to_string)
    })
}

/// True when the pane's last prompt candidate is an idle, dispatch-ready harness
/// prompt (composer empty and waiting for input), not an active turn.
pub fn pane_idle_dispatch_ready(content: &str, harness: &HarnessConfig) -> bool {
    harness
        .last_prompt_candidate(content)
        .map(|line| harness.is_dispatch_ready_prompt_line(&line))
        .unwrap_or(false)
}

/// Return the latest captured prompt/chrome segment that proves the harness can
/// accept routed input.
pub fn ready_prompt_candidate(content: &str, harness: &HarnessConfig) -> Option<String> {
    match project_pane_composer(content, harness) {
        PaneComposerProjection::ReadyEmpty { evidence } => Some(evidence.compatibility_candidate()),
        PaneComposerProjection::OperatorDraft { .. }
        | PaneComposerProjection::AgentAddressed { .. }
        | PaneComposerProjection::Busy
        | PaneComposerProjection::Absent => None,
    }
}

/// Cursor-aware counterpart to [`ready_prompt_candidate`]. Claude and Codex
/// keep their editable composer at the terminal cursor and may render
/// user-configured status chrome below it. OpenCode retains its existing
/// bottom-chrome proof because its boxed composer cursor row is not itself a
/// prompt glyph.
pub fn ready_prompt_candidate_at_cursor(
    content: &str,
    harness: &HarnessConfig,
    cursor_y: Option<usize>,
) -> Option<String> {
    match project_pane_composer_at_cursor(content, harness, cursor_y) {
        PaneComposerProjection::ReadyEmpty { evidence } => Some(evidence.compatibility_candidate()),
        PaneComposerProjection::OperatorDraft { .. }
        | PaneComposerProjection::AgentAddressed { .. }
        | PaneComposerProjection::Busy
        | PaneComposerProjection::Absent => None,
    }
}

fn is_opencode_help_screen(output: &str) -> bool {
    let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(output);
    let subcommand_lines = stripped
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            trimmed.starts_with("opencode ") && trimmed.len() > 10
        })
        .count();
    subcommand_lines >= 3
}

fn is_context_usage_status_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("context ") && lower.contains("% use")
}

/// True for Claude Code's static model/context status line, e.g.
/// `Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@cachyos-x8664` or
/// `Opus 4.8 (1M context) ctx:23% ~/…/agent-loop/resume main brian@host`.
/// Keyed on the `ctx:N%` context indicator, which is unique to this chrome line —
/// it never appears on the `❯`/`⏵⏵` composer or the active-turn spinner — so
/// marking it ignorable cannot hide a real prompt or a busy cue.
/// (#jb-stale-busy-idle-footer)
/// True for Claude Code's permission-mode footer, e.g.
/// `⏵⏵ bypass permissions on (shift+tab to cycle)` or the shell-bearing variant
/// `⏵⏵ bypass permissions on · 1 shell · ← for agents`.
///
/// Keyed on the `⏵⏵ ` prefix rather than the trailing hint, because that hint
/// varies with pane state. `is_dispatch_ready_prompt_line` only ever recognized
/// the `(shift+tab to cycle)` spelling, so in every other variant this footer
/// became the "last prompt candidate" and masked the real `❯` composer below it
/// — making a genuinely idle pane read as never dispatch-ready and stranding
/// route with `timed_out` (`#panedraftunblocker`). Marking it ignorable resolves
/// the candidate down to the composer, where empty-vs-drafted is decided.
/// Busy panes stay protected by the separate Claude busy cue, which callers
/// check before the prompt candidate.
fn is_claude_permission_mode_chrome_line(trimmed: &str) -> bool {
    trimmed.starts_with("⏵⏵ ")
}

/// True for Claude Code composer text that is a rendered placeholder rather than
/// operator input, e.g. `❯ Press up to edit queued messages` (shown when input
/// was queued during a busy turn) or `❯ describe a task for a new session`
/// (shown as ghost hint text in a fresh, empty composer). In both cases the
/// composer itself is empty.
///
/// The Claude analogue of `is_codex_idle_placeholder_prompt`: such a line is
/// dispatch-ready, and must not be reported as an unsent operator draft — a
/// fresh pane whose empty composer wears this hint used to be refused with
/// `composer holds unsent operator input ("❯ describe a task for a new session")`
/// even though there was nothing to submit or clear (`#panedraftunblocker`).
fn is_claude_idle_placeholder_prompt(trimmed: &str) -> bool {
    const PLACEHOLDERS: &[&str] = &[
        "Press up to edit queued messages",
        "describe a task for a new session",
    ];
    let Some(rest) = trimmed.strip_prefix('❯').map(str::trim_start) else {
        return false;
    };
    PLACEHOLDERS.contains(&rest)
}

/// Remove Claude Code's IDE-context chip from the start of a composer body.
///
/// The chip is rendered inside the `❯` row (for example
/// `❯\u{a0}[⧉ In tasks/api.md]`) but is not part of the submitted prompt. Keep any
/// text after the closing bracket so a real operator draft remains protected.
fn claude_prompt_without_context_chip(trimmed: &str) -> std::borrow::Cow<'_, str> {
    let Some(after_prompt) = trimmed.strip_prefix('❯') else {
        return std::borrow::Cow::Borrowed(trimmed);
    };
    let body = after_prompt.trim_start();
    let Some(chip) = body.strip_prefix("[⧉") else {
        return std::borrow::Cow::Borrowed(trimmed);
    };
    let Some(close) = chip.find(']') else {
        return std::borrow::Cow::Borrowed(trimmed);
    };
    let suffix = chip[close + 1..].trim_start();
    if suffix.is_empty() {
        std::borrow::Cow::Borrowed("❯")
    } else {
        std::borrow::Cow::Owned(format!("❯ {suffix}"))
    }
}

/// Return the addressed subagent from Claude's empty-composer placeholder.
///
/// This intentionally recognizes only Claude's rendered chrome shape: prompt
/// glyph, whitespace (including U+00A0), `Message @`, a single non-whitespace
/// target, and a trailing ellipsis. Arbitrary operator prose remains a draft.
fn claude_agent_addressed_target(line: &str) -> Option<String> {
    let stripped = agent_doc_turn_executor_tmux::prompt::strip_ansi(line);
    let normalized = claude_prompt_without_context_chip(stripped.trim());
    let after_prompt = normalized.strip_prefix('❯')?;
    let after_spacing = after_prompt.trim_start_matches(char::is_whitespace);
    if after_spacing.len() == after_prompt.len() {
        return None;
    }
    let addressed = after_spacing.strip_prefix("Message @")?;
    let target = addressed
        .strip_suffix('…')
        .or_else(|| addressed.strip_suffix("..."))?;
    if target.is_empty() || target.chars().any(char::is_whitespace) {
        return None;
    }
    Some(format!("@{target}"))
}

/// True for the box-drawing rules Claude Code renders above and below the
/// composer. Skipping them lets the prompt candidate resolve to the composer
/// once the permission footer below it is also treated as chrome.
fn is_claude_composer_rule_line(trimmed: &str) -> bool {
    !trimmed.is_empty() && trimmed.chars().all(|c| c == '─')
}

fn is_claude_status_chrome_line(trimmed: &str) -> bool {
    // A composer row is never chrome, whatever the operator typed into it.
    if trimmed.starts_with('❯') || trimmed.starts_with('⏵') {
        return false;
    }
    claude_ctx_usage_token_present(trimmed) || is_claude_status_chrome_line_without_ctx(trimmed)
}

/// True when the line carries Claude's `ctx:N%` context-usage token.
fn claude_ctx_usage_token_present(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    let Some(pos) = lower.find("ctx:") else {
        return false;
    };
    let rest = &lower.as_bytes()[pos + "ctx:".len()..];
    let mut j = 0;
    while j < rest.len() && rest[j].is_ascii_digit() {
        j += 1;
    }
    j > 0 && j < rest.len() && rest[j] == b'%'
}

/// True for Claude's built-in status line when the `ctx:N%` segment is absent
/// (`#freshclaudectxless`).
///
/// A **fresh** session has no meaningful context usage, so Claude omits that
/// token entirely and renders `Opus 5 ~/…/src/sample-app main alex@workstation`.
/// Keying the chrome test on `ctx:` alone therefore classified the fresh-session
/// status line as ordinary output. Because it sits *below* the composer, it then
/// won `last_prompt_candidate` and masked the `❯` prompt above it, so every
/// non-cursor-scoped readiness check (`output_prompt_visible`, and through it
/// `current_child_prompt_visible` / `idle_queue_prompt_visibility`) reported a
/// genuinely idle, dispatch-ready pane as never-ready — until the session
/// accumulated enough context for `ctx:N%` to appear. That is why the defect
/// reproduced only on freshly spawned harnesses (`agent_restart_performed`)
/// and never on an established session.
///
/// Matched structurally rather than by model name, because the leading segment
/// varies with model and effort: the line must end in a `user@host` token and
/// carry a filesystem-path token, and must not be a composer row (checked by the
/// caller). Ordinary prose that merely mentions a host (`ssh brian@host`) lacks
/// the path token and is left alone. A false positive here is bounded — it only
/// skips one line while scanning upward for the prompt candidate, and busy cues
/// are classified separately by `has_busy_cue` over the whole capture.
fn is_claude_status_chrome_line_without_ctx(trimmed: &str) -> bool {
    let mut tokens = trimmed.split_whitespace();
    let Some(first) = tokens.next() else {
        return false;
    };
    let rest: Vec<&str> = tokens.collect();
    // `<model…> <path> [branch] <user@host>` — at least a model, a path and a host.
    if rest.len() < 2 {
        return false;
    }
    let Some(last) = rest.last() else {
        return false;
    };
    if !is_user_at_host_token(last) {
        return false;
    }
    // The path segment never leads the line (the model name does).
    std::iter::once(first)
        .chain(rest.iter().copied())
        .skip(1)
        .any(is_filesystem_path_token)
}

/// `user@host` with exactly one `@`, non-empty on both sides, and no path
/// separator (which would make it a URL or an scp-style remote path).
fn is_user_at_host_token(token: &str) -> bool {
    let mut parts = token.split('@');
    let (Some(user), Some(host), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !user.is_empty() && !host.is_empty() && !token.contains('/') && !token.contains(':')
}

/// A displayed working-directory token: absolute, `~`-relative, or elided
/// (`~/…/src/sample-app`).
fn is_filesystem_path_token(token: &str) -> bool {
    token.starts_with('/') || token == "~" || token.starts_with("~/")
}

/// True when any of the recent (already lower-cased, trimmed) OpenCode pane
/// lines shows a genuine active turn. The active-turn cue is the working banner
/// `Working (Ns - esc to interrupt)`; keying on `esc to interrupt` (with the
/// "to") deliberately excludes the idle keybinding hint `esc interrupt` (no
/// "to") and never matches completed-turn scrollback like `Thought:` or
/// `Click to expand` (#opencode-post-turn-false-active).
fn opencode_active_turn_busy(recent_lower: &[String]) -> bool {
    recent_lower
        .iter()
        .any(|line| line.contains("esc to interrupt") || is_opencode_mini_busy_footer_line(line))
}

/// True when any of the recent (already lower-cased, trimmed) Codex pane lines
/// shows a live turn. Codex can expose an input prompt while a background
/// terminal is still running; that prompt queues text instead of dispatching it.
fn codex_active_turn_busy(recent_lower: &[String]) -> bool {
    recent_lower.iter().any(|line| {
        (line.starts_with("working (")
            || line.starts_with("• working (")
            || line.starts_with("waiting for background terminal")
            || line.starts_with("• waiting for background terminal"))
            && line.contains("esc to interrupt")
    })
}

/// Normalize the meaningful bottom of a terminal viewport before taking a
/// bounded active-card window. tmux captures the full pane height, including
/// blank rows below Codex's footer after a resize or a shorter redraw. Counting
/// those rows would push a live `Working` cue outside the shared admission /
/// dispatch-proof window even though it is still adjacent to the composer.
fn recent_normalized_bottom_lines(output: &str, max_lines: usize) -> Vec<String> {
    let mut normalized = output
        .lines()
        .map(agent_doc_turn_executor_tmux::prompt::strip_ansi)
        .map(|line| line.trim().to_ascii_lowercase())
        .collect::<Vec<_>>();
    while normalized.last().is_some_and(|line| line.is_empty()) {
        normalized.pop();
    }
    normalized.into_iter().rev().take(max_lines).collect()
}

/// True when any of the recent (already lower-cased, trimmed) Claude pane lines
/// shows an active turn: the interrupt hint (`esc to interrupt`) or a working
/// spinner with an elapsed-seconds timer (e.g. `· roosting… (14s · ↓ 487 tokens
/// · thinking with high effort)`). (#jb-stale-busy-idle-footer part 1)
/// `#clearqueuedliveturn`: a Claude Code background-task row, which Claude
/// renders BELOW the idle composer footer while background subagents or
/// shells run (`◯ general-purpose  Checking DecisionFeed.jsx …  6m 10s · ↓ 95.4k
/// tokens`, haiven-dev `tasks/api.md` pane %165, 2026-10-11). It is idle
/// chrome, not a foreground turn and not composer input: background agents
/// never hold a clear or a dispatch (`specs/15-turn-lifecycle.md`). Before
/// this, the row hid the `❯` composer from the ready-prompt scan, so the
/// supervisor never saw the idle boundary and a queued Clear Session Context
/// never fired. Narrow by shape: a hollow task glyph, then a description with a
/// bare elapsed token (`12s`, `6m`), never the parenthesised spinner timer or
/// the interrupt hint of a live foreground turn.
pub(crate) fn is_claude_background_task_row(line: &str) -> bool {
    let Some(rest) = ['◯', '○', '◉', '◎']
        .iter()
        .find_map(|glyph| line.strip_prefix(*glyph))
    else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    let lower = rest.to_ascii_lowercase();
    if lower.contains("esc to interrupt") || contains_elapsed_seconds_timer(&lower) {
        return false;
    }
    rest.split_whitespace().any(|token| {
        let Some(unit) = token.chars().last() else {
            return false;
        };
        matches!(unit, 'h' | 'm' | 's')
            && token.len() > 1
            && token[..token.len() - 1].chars().all(|c| c.is_ascii_digit())
    })
}

fn claude_active_turn_busy(recent_lower: &[String]) -> bool {
    recent_lower
        .iter()
        .any(|line| line.contains("esc to interrupt") || is_claude_working_spinner_line(line))
}

/// Claude's online-artifact chooser occupies the composer even though no model
/// turn is running. Treat it as a typed dispatch blocker so routed prompts can
/// queue behind the operator-owned modal instead of attempting repair or
/// injecting the trigger as an artifact selection.
fn claude_artifact_picker_open(recent_lower: &[String]) -> bool {
    recent_lower
        .iter()
        .take(3)
        .any(|line| line.starts_with("https://claude.ai/code/artifact/"))
        && recent_lower
            .iter()
            .take(5)
            .any(|line| line.contains("enter to open"))
}

/// A completed Claude online artifact remains attached to the idle composer as
/// a `⧉ <label>` chip. The label is session-owned and arbitrary; the icon is the
/// stable UI shape. This is idle composer chrome, unlike the artifact picker,
/// whose separate `Enter to open` + artifact URL shape remains a typed blocker.
fn is_claude_artifact_attachment_line(line: &str) -> bool {
    line.strip_prefix('⧉').is_some_and(|label| {
        let label = label.trim();
        !label.is_empty() && !label.to_ascii_lowercase().contains("enter to open")
    })
}

/// How many bottom pane rows to scan for a Claude active-turn cue.
///
/// `#jbsteerinterrupt`: Claude Code's idle composer chrome alone is 6 rows and it
/// renders transient rows (rotating `Tip:` hints, `⎿` tool-result lines) between
/// the spinner and that chrome. A live busy capture put the spinner at row 8, so
/// the previous 8-row window had zero margin.
const CLAUDE_BUSY_CUE_SCAN_LINES: usize = 16;

/// True for a Claude working-spinner line: a spinner glyph at the start, a gerund
/// ellipsis (`…`), and an elapsed timer (`(<N>s`, `(<N>m <N>s`, `(<N>h <N>m <N>s`).
/// Requiring all three keeps the idle composer, status, and permissions lines from
/// matching.
///
/// `#jbsteerinterrupt`: the leading glyph is matched structurally (first
/// non-whitespace char is not alphanumeric) rather than against a hardcoded frame
/// list. Claude Code cycles through more spinner frames than any fixed set
/// captured — a live busy pane rendered `✽ Cooking… (3m 43s · ↓ 9.5k tokens)`,
/// whose `✽` (U+273D) was absent from the old `· ✶ ✳ ✻ ● *` set, so a genuinely
/// busy pane read as idle. The `…` + elapsed-timer pair already carries the
/// discrimination; prose and status lines start with a letter and are rejected.
fn is_claude_working_spinner_line(line: &str) -> bool {
    let has_spinner = line
        .trim_start()
        .chars()
        .next()
        .is_some_and(|c| !c.is_alphanumeric());
    has_spinner && line.contains('…') && contains_elapsed_seconds_timer(line)
}

/// True if `line` contains an elapsed timer token: `(<digits>s` (e.g. the `(14s`
/// in a Claude spinner) or an hour/minute-qualified form such as `(3m 43s` /
/// `(1h 2m 3s`. Byte-scanned so it is safe across the multi-byte glyphs that
/// surround it.
///
/// `#jbsteerinterrupt`: the minute/hour forms are why a long-running Claude turn
/// used to read as idle. Claude Code switches from `(47s` to `(1m 3s` once a turn
/// passes a minute; the old scanner required the digit run to be followed
/// immediately by `s`, so every turn running longer than 60 seconds lost its busy
/// cue and the route promoted the actor to ready mid-turn.
fn contains_elapsed_seconds_timer(line: &str) -> bool {
    elapsed_seconds_in_busy_cue(line).is_some()
}

/// How long the turn in `line`'s busy cue has been running, in seconds.
///
/// Reads the same `(<digits><unit>` chain [`contains_elapsed_seconds_timer`]
/// detects — `(14s`, `(3m 43s`, `(1h 2m 3s` — and sums it. The predicate is
/// defined as "this returned a value" so the scanner exists once: a second
/// hand-rolled scan of the same token is how the minute form was lost the first
/// time (`#jbsteerinterrupt`), and a duplicate would be free to drift again.
///
/// Byte-scanned, so the multi-byte glyphs harnesses wrap the cue in
/// (`•`, `…`, `·`) cannot split a boundary. Returns the FIRST complete chain, so
/// a trailing context-percentage or token count later in the line cannot be read
/// as an elapsed time.
pub fn elapsed_seconds_in_busy_cue(line: &str) -> Option<u64> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'(' {
            let mut j = i + 1;
            let mut total: u64 = 0;
            loop {
                let digits_start = j;
                let mut value: u64 = 0;
                while j < b.len() && b[j].is_ascii_digit() {
                    value = value
                        .saturating_mul(10)
                        .saturating_add((b[j] - b'0') as u64);
                    j += 1;
                }
                if j == digits_start || j >= b.len() {
                    break;
                }
                // `s` closes the chain; the coarser units only continue it. A
                // chain that never reaches `s` is not an elapsed timer — that is
                // what keeps `(50% used)` and `(3m)` from counting.
                let multiplier = match b[j] {
                    b's' => {
                        return Some(total.saturating_add(value));
                    }
                    b'm' => 60,
                    b'h' => 3_600,
                    b'd' => 86_400,
                    _ => break,
                };
                total = total.saturating_add(value.saturating_mul(multiplier));
                j += 1;
                while j < b.len() && b[j] == b' ' {
                    j += 1;
                }
            }
        }
        i += 1;
    }
    None
}

/// Default age past which an active turn is reported as a runaway.
///
/// `#runawayturnsurfaced`: agent-doc already refuses to dispatch over a live
/// turn and will defer indefinitely, so a turn that never finishes silently
/// holds the whole queue. Observed 2026-09-11: a `tasks/fpe.md` turn ran
/// **1h51m** and ended only because the operator noticed and killed it; nothing
/// in the logs, the queue, or the editor said anything was wrong.
///
/// Surfacing only — agent-doc never interrupts the turn. A long turn can be
/// legitimate (a large refactor, a slow test suite), so the threshold buys
/// visibility, not a policy about whose work may run.
pub const DEFAULT_RUNAWAY_TURN_SECS: u64 = 900;

/// Whether a busy cue describes a turn that has outlived `threshold_secs`.
///
/// A cue with no readable elapsed timer is never a runaway: absence of evidence
/// is not evidence of a long turn (`#idlerevisionreactive`), and treating an
/// unparsed cue as overdue would report every harness whose spinner format
/// changed.
pub fn format_turn_age(secs: u64) -> String {
    let (h, m, s) = (secs / 3_600, (secs % 3_600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

pub fn busy_cue_is_runaway(cue: &str, threshold_secs: u64) -> bool {
    elapsed_seconds_in_busy_cue(cue).is_some_and(|secs| secs >= threshold_secs)
}

fn is_opencode_idle_chrome_line(trimmed: &str) -> bool {
    if is_context_usage_status_line(trimmed)
        || is_opencode_idle_splash_anchor_line(trimmed)
        || is_opencode_cwd_version_status_line(trimmed)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("tab agents") && lower.contains("ctrl+p commands") {
        return true;
    }
    // OpenCode 2's mini composer draws its banner and provider/model footer
    // next to the same vertically-marked Ask anything placeholder.
    if lower.starts_with("▪ oc mini v") || is_opencode_mini_footer_line(trimmed) {
        return true;
    }
    if trimmed.contains("Build ·") || trimmed.starts_with("● Tip ") {
        return true;
    }
    if is_opencode_idle_keybinding_hint_line(trimmed) {
        return true;
    }
    is_opencode_box_art_line(trimmed) || is_opencode_context_bar_line(trimmed)
}

fn is_opencode_mini_footer_line(trimmed: &str) -> bool {
    trimmed.ends_with(" · ctrl+p menu")
}

fn is_opencode_mini_busy_footer_line(trimmed: &str) -> bool {
    is_opencode_mini_footer_line(trimmed) && trimmed.contains("esc interrupt ·")
}

fn is_opencode_idle_splash_anchor_line(trimmed: &str) -> bool {
    trimmed.contains("Ask anything")
}

/// True for an OpenCode composer row (`┃ …`) that carries operator text rather
/// than a rendered placeholder or the box's own chrome.
///
/// Rows whose content is chrome — the `Ask anything...` placeholder, the
/// `Build · <model>` plan line, a `● Tip` hint — are already ignorable and never
/// reach this check; only a row the operator typed into does.
fn is_opencode_composer_draft_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('┃') else {
        return false;
    };
    !rest.trim().is_empty()
}

/// True for the combined OpenCode footer line that bundles the idle keybinding
/// hints and version number, e.g. `⬝⬝⬝⬝⬝⬝⬝⬝  esc interrupt  ctrl+p commands  OpenCode 1.15.13`.
fn is_opencode_footer_version_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if !lower.contains("esc interrupt") || lower.contains("esc to interrupt") {
        return false;
    }
    lower.contains("opencode")
        && lower.split_whitespace().next_back().is_some_and(|last| {
            let mut parts = last.split('.');
            parts
                .next()
                .is_some_and(|p| p.chars().all(|c| c.is_ascii_digit()))
                && parts
                    .next()
                    .is_some_and(|p| p.chars().all(|c| c.is_ascii_digit()))
                && parts
                    .next()
                    .is_some_and(|p| p.chars().all(|c| c.is_ascii_digit()))
                && parts.next().is_none()
        })
}

fn is_opencode_cwd_version_status_line(trimmed: &str) -> bool {
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(last) = trimmed.split_whitespace().next_back() else {
        return false;
    };
    if !(first.starts_with("~/") || first.starts_with('/')) || !first.contains(':') {
        return false;
    }
    let mut segments = last.split('.');
    let Some(major) = segments.next() else {
        return false;
    };
    let Some(minor) = segments.next() else {
        return false;
    };
    let Some(patch) = segments.next() else {
        return false;
    };
    segments.next().is_none()
        && major.chars().all(|ch| ch.is_ascii_digit())
        && minor.chars().all(|ch| ch.is_ascii_digit())
        && patch.chars().all(|ch| ch.is_ascii_digit())
}

/// True for the idle keybinding hint `esc interrupt` (without "to").
/// The active-turn busy cue is `esc to interrupt`; the idle hint lacks "to".
/// Matches lines like `esc interrupt  ctrl+p commands  OpenCode 1.15.13`.
fn is_opencode_idle_keybinding_hint_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("esc interrupt") && !lower.contains("esc to interrupt")
}

/// True for lines consisting solely of the context-usage bar fill character ⬝
/// (U+2B0D) and whitespace. OpenCode renders context usage as a bar of ⬝
/// characters at the bottom of the idle TUI.
fn is_opencode_context_bar_line(trimmed: &str) -> bool {
    let mut saw_bar = false;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '⬝' {
            saw_bar = true;
            continue;
        }
        return false;
    }
    saw_bar
}

/// True for a line drawn entirely from OpenCode's box/block glyph set: the
/// composer box rules, the splash separator, and the `opencode` wordmark.
///
/// `#opencodeharnessswitch`: `█` (U+2588 FULL BLOCK) is part of the wordmark
/// OpenCode 1.18.x renders on its cold-start splash. Omitting it left those rows
/// non-ignorable, so the all-lines idle scan rejected an unused splash and
/// `last_prompt_candidate` resolved to a wordmark row. Requiring *every*
/// non-whitespace character to be an art glyph keeps this from swallowing real
/// output.
fn is_opencode_box_art_line(trimmed: &str) -> bool {
    let mut saw_art = false;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if matches!(
            ch,
            '┃' | '╹'
                | '▀'
                | '▄'
                | '█'
                | '─'
                | '│'
                | '┌'
                | '┐'
                | '└'
                | '┘'
                | '═'
                | '╔'
                | '╗'
                | '╚'
                | '╝'
        ) {
            saw_art = true;
            continue;
        }
        return false;
    }
    saw_art
}

fn is_managed_capability_proof_line(trimmed: &str) -> bool {
    trimmed.contains("_capability_proof status=")
}

/// Return true when an OpenCode project/config root exposes an agent-doc
/// compatible `/goal` command extension.
pub fn opencode_goal_extension_available(file: &Path, project_root: Option<&Path>) -> bool {
    opencode_goal_extension_roots(file, project_root)
        .into_iter()
        .any(|root| {
            [
                root.join(".opencode/commands/goal.md"),
                root.join(".opencode/plugin/goal.js"),
                root.join(".opencode/plugin/agent-doc-goal.js"),
                root.join("commands/goal.md"),
                root.join("plugin/goal.js"),
                root.join("plugin/agent-doc-goal.js"),
            ]
            .into_iter()
            .any(|path| path.is_file())
        })
}

fn opencode_goal_extension_roots(file: &Path, project_root: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = project_root {
        roots.push(root.to_path_buf());
    }
    if let Some(parent) = file.parent() {
        roots.push(parent.to_path_buf());
    }
    if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
        roots.push(PathBuf::from(config_home).join("opencode"));
    } else if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".config/opencode"));
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_harness_name_maps_empty_and_claude() {
        assert_eq!(normalize_harness_name(""), "default");
        assert_eq!(normalize_harness_name("   "), "default");
        assert_eq!(normalize_harness_name("claude"), "claude-code");
        assert_eq!(normalize_harness_name(" codex "), "codex");
    }

    #[test]
    fn document_harness_from_content_reads_and_normalizes_agent_frontmatter() {
        let content = "---\nagent: claude\n---\n# Plan\n";
        assert_eq!(
            document_harness_from_content(content),
            Some("claude-code".to_string())
        );
        assert_eq!(
            document_harness_from_content("---\nagent: codex\n---\n# Plan\n"),
            Some("codex".to_string())
        );
        assert_eq!(document_harness_from_content("# No frontmatter\n"), None);
    }

    #[test]
    fn manifest_does_not_depend_on_orchestration() {
        let manifest = include_str!("../Cargo.toml");
        assert!(
            !manifest.contains("agent-doc-orchestration"),
            "agent-doc-harness must stay below orchestration"
        );
    }

    #[test]
    fn claude_defaults() {
        let h = HarnessConfig::claude();
        assert_eq!(h.binary, "claude");
        assert!(h.supports_no_mcp);
        assert!(h.supports_enable_tool_search);
        assert_eq!(
            h.restart_behavior,
            RestartBehavior::Append(vec!["--continue".into()])
        );
        assert_eq!(h.clean_exit_behavior, CleanExitBehavior::PromptUser);
        assert!(h.env_remove.contains(&"CLAUDECODE".to_string()));
        assert_eq!(h.tmux_session_fallback, "claude");
        assert!(h.process_names.contains(&"claude".to_string()));
        assert!(h.process_names.contains(&"node".to_string()));
    }

    #[test]
    fn codex_defaults() {
        let h = HarnessConfig::codex();
        assert_eq!(h.binary, "codex");
        assert!(!h.supports_no_mcp);
        assert!(!h.supports_enable_tool_search);
        assert_eq!(
            h.restart_behavior,
            RestartBehavior::Prepend(vec!["resume".into(), "--last".into()])
        );
        assert_eq!(h.clean_exit_behavior, CleanExitBehavior::RestartContinue);
        assert!(h.env_remove.contains(&"CODEX_CLI".to_string()));
        assert!(h.env_remove.contains(&"CODEX".to_string()));
        assert_eq!(h.tmux_session_fallback, "codex");
        assert!(h.process_names.contains(&"codex".to_string()));
    }

    #[test]
    fn opencode_defaults() {
        let h = HarnessConfig::opencode();
        assert_eq!(h.binary, "opencode");
        assert!(!h.supports_no_mcp);
        assert!(!h.supports_enable_tool_search);
        assert_eq!(
            h.restart_behavior,
            RestartBehavior::Append(vec!["--continue".into()])
        );
        assert_eq!(h.clean_exit_behavior, CleanExitBehavior::RestartContinue);
        assert!(h.env_remove.contains(&"OPENCODE_CLIENT".to_string()));
        assert_eq!(h.tmux_session_fallback, "opencode");
        assert!(h.process_names.contains(&"opencode".to_string()));
    }

    #[test]
    fn is_tui_harness() {
        assert!(HarnessConfig::claude().is_tui_harness());
        assert!(HarnessConfig::codex().is_tui_harness());
        assert!(HarnessConfig::opencode().is_tui_harness());
    }

    #[test]
    fn goal_command_support_is_harness_and_extension_aware() {
        assert!(HarnessConfig::claude().supports_goal_command(false));
        assert!(HarnessConfig::codex().supports_goal_command(false));
        assert!(!HarnessConfig::opencode().supports_goal_command(false));
        assert!(HarnessConfig::opencode().supports_goal_command(true));
    }

    #[test]
    fn opencode_goal_extension_detects_project_command() {
        let root = unique_temp_dir("agent-doc-harness-goal-project");
        std::fs::create_dir_all(root.join(".opencode/commands")).unwrap();
        std::fs::write(root.join(".opencode/commands/goal.md"), "# goal").unwrap();
        let file = root.join("session.md");

        assert!(opencode_goal_extension_available(&file, Some(&root)));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn opencode_goal_extension_detects_document_parent_plugin() {
        let root = unique_temp_dir("agent-doc-harness-goal-parent");
        std::fs::create_dir_all(root.join("plugin")).unwrap();
        std::fs::write(root.join("plugin/agent-doc-goal.js"), "// goal").unwrap();
        let file = root.join("session.md");

        assert!(opencode_goal_extension_available(&file, None));

        let _ = std::fs::remove_dir_all(root);
    }

    fn unique_temp_dir(name: &str) -> std::path::PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn from_agent_name_claude() {
        let h = HarnessConfig::from_agent_name("claude");
        assert_eq!(h.binary, "claude");
    }

    #[test]
    fn from_agent_name_codex() {
        let h = HarnessConfig::from_agent_name("codex");
        assert_eq!(h.binary, "codex");
    }

    #[test]
    fn from_agent_name_opencode() {
        let h = HarnessConfig::from_agent_name("opencode");
        assert_eq!(h.binary, "opencode");
    }

    #[test]
    fn from_agent_name_unknown_defaults_to_claude() {
        let h = HarnessConfig::from_agent_name("junie");
        assert_eq!(h.binary, "claude");
    }

    #[test]
    fn from_pane_command_unambiguous_binaries() {
        assert_eq!(
            HarnessConfig::from_pane_command("codex").unwrap().binary,
            "codex"
        );
        assert_eq!(
            HarnessConfig::from_pane_command("opencode").unwrap().binary,
            "opencode"
        );
        assert_eq!(
            HarnessConfig::from_pane_command("claude").unwrap().binary,
            "claude"
        );
        assert_eq!(
            HarnessConfig::from_pane_command("bun").unwrap().binary,
            "opencode"
        );
    }

    #[test]
    fn from_pane_command_ambiguous_returns_none() {
        assert!(HarnessConfig::from_pane_command("node").is_none());
        assert!(HarnessConfig::from_pane_command("agent-doc").is_none());
        assert!(HarnessConfig::from_pane_command("zsh").is_none());
    }

    #[test]
    fn from_context_uses_frontmatter_agent() {
        let fm = Frontmatter {
            agent: Some("codex".into()),
            ..Default::default()
        };
        let config = Config::default();
        let h = HarnessConfig::from_context(&fm, &config);
        assert_eq!(h.binary, "codex");
    }

    #[test]
    fn from_context_picks_up_mid_session_agent_change_for_next_dispatch() {
        // `#agentchange` — the operator's scenario, modelable WITHOUT a live pane:
        // the supervisor re-reads CURRENT frontmatter at each restart/dispatch
        // boundary, so editing `agent:` between turns makes the NEXT dispatch
        // resolve the NEW harness. This is the single source of truth — the only
        // input that changes is the frontmatter `agent:` value.
        let config = Config::default();

        // Turn N: frontmatter says `claude`.
        let fm_turn_n = Frontmatter {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let resolved_turn_n = HarnessConfig::from_context(&fm_turn_n, &config);
        assert_eq!(resolved_turn_n.binary, "claude");

        // Operator edits `agent:` to `codex` between turns.
        let fm_turn_n_plus_1 = Frontmatter {
            agent: Some("codex".into()),
            ..Default::default()
        };

        // Turn N+1: re-resolution from the CURRENT frontmatter reflects the new
        // agent (not the value cached at supervisor startup).
        let resolved_turn_n_plus_1 = HarnessConfig::from_context(&fm_turn_n_plus_1, &config);
        assert_eq!(
            resolved_turn_n_plus_1.binary, "codex",
            "next dispatch must resolve the NEW agent from current frontmatter"
        );
    }

    #[test]
    fn from_context_unchanged_agent_is_inert_across_turns() {
        // INERTNESS guard: an unchanged `agent:` re-resolves to the SAME harness
        // across turns (the same-harness restart path keeps seeing byte-identical
        // harness identity).
        let config = Config::default();
        let fm = Frontmatter {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let turn_n = HarnessConfig::from_context(&fm, &config);
        let turn_n_plus_1 = HarnessConfig::from_context(&fm, &config);
        assert_eq!(turn_n.binary, turn_n_plus_1.binary);
    }

    #[test]
    fn from_context_falls_back_to_config_default_agent() {
        let fm = Frontmatter::default();
        let config = Config {
            default_agent: Some("codex".into()),
            ..Default::default()
        };
        let h = HarnessConfig::from_context(&fm, &config);
        assert_eq!(h.binary, "codex");
    }

    #[test]
    fn from_context_falls_back_to_claude() {
        let fm = Frontmatter::default();
        let config = Config::default();
        let h = HarnessConfig::from_context(&fm, &config);
        assert_eq!(h.binary, "claude");
    }

    #[test]
    fn restart_args_append() {
        let h = HarnessConfig::claude();
        let base = vec!["--flag".to_string()];
        let args = h.restart_args(&base).unwrap();
        assert_eq!(args, vec!["--flag", "--continue"]);
    }

    #[test]
    fn restart_args_prepend() {
        let h = HarnessConfig::codex();
        let base = vec!["--some-flag".to_string()];
        let args = h.restart_args(&base).unwrap();
        assert_eq!(args, vec!["resume", "--last", "--some-flag"]);
    }

    #[test]
    fn codex_restart_translates_sandbox_for_resume() {
        let h = HarnessConfig::codex();
        let base = vec![
            "-s".to_string(),
            "danger-full-access".to_string(),
            "--model".to_string(),
            "gpt-5".to_string(),
        ];
        let args = h.restart_args(&base).unwrap();
        assert_eq!(
            args,
            vec![
                "resume",
                "--last",
                "-c",
                "sandbox_mode=\"danger-full-access\"",
                "--model",
                "gpt-5",
            ]
        );
    }

    #[test]
    fn codex_restart_strips_add_dir_for_resume() {
        let h = HarnessConfig::codex();
        let base = vec![
            "-s".to_string(),
            "danger-full-access".to_string(),
            "--add-dir".to_string(),
            "/tmp/project/.git/modules/sub".to_string(),
            "--add-dir=/tmp/project".to_string(),
        ];
        let args = h.restart_args(&base).unwrap();
        assert_eq!(
            args,
            vec![
                "resume",
                "--last",
                "-c",
                "sandbox_mode=\"danger-full-access\"",
            ]
        );
    }

    #[test]
    fn codex_restart_rejects_conflicting_sandbox_modes() {
        let h = HarnessConfig::codex();
        let base = vec![
            "-s".to_string(),
            "danger-full-access".to_string(),
            "-c".to_string(),
            "sandbox_mode=\"workspace-write\"".to_string(),
        ];
        let err = h.restart_args(&base).unwrap_err().to_string();
        assert!(
            err.contains("conflicting sandbox modes"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn codex_restart_rejects_missing_sandbox_value() {
        let h = HarnessConfig::codex();
        let base = vec!["-s".to_string()];
        let err = h.restart_args(&base).unwrap_err().to_string();
        assert!(
            err.contains("provided without a sandbox mode"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn trigger_command_substitution_claude() {
        let h = HarnessConfig::claude();
        assert_eq!(h.trigger_command("plan.md"), "/agent-doc plan.md");
    }

    #[test]
    fn trigger_command_substitution_codex() {
        let h = HarnessConfig::codex();
        assert_eq!(h.trigger_command("plan.md"), "agent-doc plan.md");
    }

    // #jb-stale-busy-idle-footer — live captures from a real Claude Code session.

    // Idle Claude pane: composer + status + permissions. No active-turn marker.
    const CLAUDE_IDLE_PANE: &str = concat!(
        "────────────────────────────────────────\n",
        "❯\n",
        "────────────────────────────────────────\n",
        "  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@cachyos-x8664\n",
        "  ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
    );

    // Idle Claude pane whose composer holds an unsent operator draft. Captured
    // live from pane %38 on 2026-07-19: the turn had finished, the operator had
    // typed a follow-up, and route reported `wait_for_dispatch_ready_prompt` —
    // an unblocker no amount of waiting can satisfy (#panedraftunblocker).
    const CLAUDE_DRAFTED_PANE: &str = concat!(
        "  Pushed as 9c492fd to btakita/acadian-take-home.\n",
        "✻ Churned for 2m 33s · 1 shell still running\n",
        "────────────────────────────────────────\n",
        "❯ keep the uv.lock\n",
        "────────────────────────────────────────\n",
        "  Opus 4.8 ctx:18% ~/work/btakita/agent-loop main brian@cachyos-x8664\n",
        "  ⏵⏵ bypass permissions on · 1 shell · ← for agents\n",
    );

    // Same idle pane as CLAUDE_IDLE_PANE, but with the shell-bearing permission
    // footer variant that omits `(shift+tab to cycle)`.
    const CLAUDE_IDLE_PANE_SHELL_FOOTER: &str = concat!(
        "────────────────────────────────────────\n",
        "❯\n",
        "────────────────────────────────────────\n",
        "  Opus 4.8 ctx:18% ~/work/btakita/agent-loop main brian@cachyos-x8664\n",
        "  ⏵⏵ bypass permissions on · 1 shell · ← for agents\n",
    );

    /// `#clearqueuedliveturn`: haiven-dev `tasks/api.md` pane %165: an idle
    /// composer with background subagents running renders a task row below the
    /// footer. The composer is still the dispatch-ready prompt, and the row is
    /// neither a busy cue nor a draft.
    #[test]
    fn background_task_row_below_the_footer_keeps_the_idle_composer_ready() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "────────────────────────────────────────\n",
            "❯\n",
            "────────────────────────────────────────\n",
            "  Opus 4.8 ctx:18% ~/work/btakita/agent-loop main brian@cachyos-x8664\n",
            "  ⏵⏵ bypass permissions on · 1 shell · ← 4 agents\n",
            "  ◯ general-purpose  Checking DecisionFeed.jsx for chat-safety status                         6m 10s · ↓ 95.4k tokens\n",
        );
        assert!(ready_prompt_candidate(pane, &h).is_some());
        assert_eq!(h.dispatch_blocker_reason(pane), None);
        assert_eq!(pane_composer_draft(&h, pane), None);
        assert!(h.is_ignorable_output_line("◯ general-purpose  Exploring tests  12s"));
        assert!(
            !h.is_ignorable_output_line("✶ Generating… (3s · esc to interrupt)"),
            "a live foreground spinner is never background chrome"
        );
        assert!(!h.is_ignorable_output_line("◯ general-purpose (14s · esc to interrupt)"));
        assert!(
            !h.is_ignorable_output_line("◯ plan the release"),
            "no elapsed token"
        );
    }

    #[test]
    fn idle_pane_is_dispatch_ready_under_every_permission_footer_variant() {
        let h = HarnessConfig::claude();
        // Regression: this footer variant used to mask the `❯` composer, so an
        // idle pane read as never dispatch-ready and route stranded on timed_out.
        let candidate = h
            .last_prompt_candidate(CLAUDE_IDLE_PANE_SHELL_FOOTER)
            .unwrap();
        assert_eq!(candidate, "❯", "footer must not mask the composer");
        assert!(h.is_dispatch_ready_prompt_line(&candidate));
        assert!(ready_prompt_candidate(CLAUDE_IDLE_PANE_SHELL_FOOTER, &h).is_some());
        assert_eq!(pane_composer_draft(&h, CLAUDE_IDLE_PANE_SHELL_FOOTER), None);
    }

    #[test]
    fn pane_composer_draft_reports_unsent_operator_input() {
        let h = HarnessConfig::claude();
        assert_eq!(
            pane_composer_draft(&h, CLAUDE_DRAFTED_PANE).as_deref(),
            Some("❯ keep the uv.lock"),
        );
        // The draft is what makes the pane non-dispatchable, so the safety guard
        // and the reported unblocker must agree.
        assert!(ready_prompt_candidate(CLAUDE_DRAFTED_PANE, &h).is_none());
    }

    #[test]
    fn pane_composer_draft_ignores_empty_and_busy_composers() {
        let h = HarnessConfig::claude();
        // Empty composer: dispatch-ready, so there is no draft to clear.
        assert_eq!(pane_composer_draft(&h, CLAUDE_IDLE_PANE), None);
        // Busy pane: the blocker is an active turn, not an operator draft, so
        // scrollback must never be reported as unsent input.
        assert_eq!(pane_composer_draft(&h, CLAUDE_BUSY_PANE), None);
        // A rendered placeholder is an empty composer, not operator input.
        assert!(!h.is_ignorable_output_line("❯ Press up to edit queued messages"));
        assert!(h.is_dispatch_ready_prompt_line("❯ Press up to edit queued messages"));
        assert_eq!(
            pane_composer_draft(
                &h,
                "────────\n❯ Press up to edit queued messages\n⏵⏵ bypass permissions on · 1 shell\n"
            ),
            None
        );
        // A fresh Claude pane renders `❯ describe a task for a new session` as
        // ghost hint text in an empty composer. It is dispatch-ready, not an
        // unsent operator draft (`#panedraftunblocker`) — dispatch-only reopen
        // must inject rather than refuse with "composer holds unsent operator
        // input".
        assert!(h.is_dispatch_ready_prompt_line("❯ describe a task for a new session"));
        assert_eq!(
            pane_composer_draft(
                &h,
                "────────\n❯ describe a task for a new session\n⏵⏵ bypass permissions on · 1 shell\n"
            ),
            None
        );

        // Codex 0.73 renders an empty composer as `› |`, where the bar is its
        // cursor placeholder rather than operator input. This exact live shape
        // must remain dispatch-ready; classifying it as a draft strands an
        // otherwise idle pane behind `submit_or_clear_pane_draft`.
        let codex = HarnessConfig::codex();
        assert!(codex.is_dispatch_ready_prompt_line("› |"));
        assert_eq!(
            pane_composer_draft(&codex, "› |\n  gpt-5.6-sol xhigh · Context 7% used\n"),
            None
        );
    }

    #[test]
    fn claude_agent_addressed_placeholders_are_chrome_not_operator_drafts() {
        let h = HarnessConfig::claude();
        for placeholder in [
            "❯ Message @general-purpose…",
            "❯\u{a0}Message @general-purpose…",
            "❯\tMessage @explore...",
            "\x1b[2m❯\u{a0}Message @plan…\x1b[22m",
        ] {
            let pane = format!("────────\n{placeholder}\n⏵⏵ bypass permissions on\n");
            assert_eq!(
                project_pane_composer(&pane, &h),
                PaneComposerProjection::AgentAddressed {
                    target: if placeholder.contains("@explore") {
                        "@explore".to_string()
                    } else if placeholder.contains("@plan") {
                        "@plan".to_string()
                    } else {
                        "@general-purpose".to_string()
                    },
                },
                "recognized addressed-composer chrome must remain a typed non-draft state: {placeholder:?}",
            );
            assert_eq!(pane_composer_draft(&h, &pane), None);
            assert_eq!(ready_prompt_candidate(&pane, &h), None);
        }
    }

    #[test]
    fn claude_operator_text_that_only_resembles_addressing_remains_a_draft() {
        let h = HarnessConfig::claude();
        for typed in [
            "❯ Message @general-purpose",
            "❯ Message @general-purpose please review",
            "❯ I sent a Message @general-purpose…",
        ] {
            assert!(matches!(
                project_pane_composer(typed, &h),
                PaneComposerProjection::OperatorDraft { .. }
            ));
        }
    }

    /// A *populated, dynamic* Claude autosuggest hint (dim SGR `2`) is an empty
    /// composer, not unsent operator input. The static placeholder allow-list
    /// cannot cover this — the suggested text varies with context — so the dim
    /// styling is the discriminator. Real (normal-intensity) operator input at
    /// the same prompt must still be protected as a draft.
    #[test]
    fn dim_autosuggest_ghost_text_is_not_an_operator_draft() {
        let h = HarnessConfig::claude();
        let ghost = concat!(
            "────────\n",
            "\x1b[2m❯ yes, compact it\x1b[22m\n",
            "⏵⏵ bypass permissions on · 1 shell\n",
        );
        assert_eq!(
            pane_composer_draft(&h, ghost),
            None,
            "dim autosuggest ghost text must not be reported as an unsent draft"
        );
        assert!(matches!(
            project_pane_composer(ghost, &h),
            PaneComposerProjection::ReadyEmpty { .. }
        ));
        assert!(
            ready_prompt_candidate(ghost, &h).is_some(),
            "dim autosuggest ghost text is an empty composer and must project dispatch-ready"
        );

        // Same wording at normal intensity = genuine operator input: still a draft.
        let typed = concat!(
            "────────\n",
            "❯ yes, compact it\n",
            "⏵⏵ bypass permissions on · 1 shell\n",
        );
        assert!(
            pane_composer_draft(&h, typed).is_some(),
            "real (non-dim) operator input must still be protected as a draft"
        );
        assert!(matches!(
            project_pane_composer(typed, &h),
            PaneComposerProjection::OperatorDraft { .. }
        ));
        assert_eq!(
            ready_prompt_candidate(typed, &h),
            None,
            "real operator input must not project dispatch-ready"
        );
    }

    // Busy Claude pane (mid-turn): spinner with elapsed timer above the composer;
    // the permissions line drops `(shift+tab to cycle)` for `· N shell`.
    const CLAUDE_BUSY_PANE: &str = concat!(
        "· Roosting… (14s · ↓ 487 tokens · thinking with high effort)\n",
        "────────────────────────────────────────\n",
        "❯\n",
        "────────────────────────────────────────\n",
        "  Opus 4.8 (1M context) ctx:23% ~/work/btakita/agent-loop/resume main brian@cachyos-x8664\n",
        "  ⏵⏵ bypass permissions on · 1 shell\n",
    );

    #[test]
    fn claude_busy_pane_spinner_is_a_busy_cue() {
        let h = HarnessConfig::claude();
        assert!(
            h.has_busy_cue(CLAUDE_BUSY_PANE),
            "mid-turn spinner with elapsed timer must read as busy"
        );
        assert_eq!(
            h.dispatch_blocker_reason(CLAUDE_BUSY_PANE).as_deref(),
            Some("active claude turn")
        );
    }

    #[test]
    fn claude_esc_to_interrupt_is_a_busy_cue() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "✶ Generating… (3s · esc to interrupt)\n",
            "❯\n",
            "  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host\n",
            "  ⏵⏵ bypass permissions on · 1 shell\n",
        );
        assert!(h.has_busy_cue(pane), "esc to interrupt must read as busy");
    }

    // #jbsteerinterrupt — reproduced row-for-row from a live busy Claude Code
    // pane (2026-07-18). Two properties this capture pins that the older
    // synthetic fixtures missed: the elapsed timer is minute-qualified
    // (`3m 43s`), and the spinner glyph is `✽` (U+273D), which was absent from
    // the old hardcoded frame list. Either alone made a genuinely busy pane read
    // as idle, which let `route_eager_busy_cue_recovery` promote the actor to
    // ready and dispatch the trigger into the running turn — the "Interrupted"
    // the operator saw after JB `Run Agent Doc`.
    const CLAUDE_BUSY_PANE_LONG_RUNNING: &str = concat!(
        "Some earlier tool output line here\n",
        "✽ Cooking… (3m 43s · ↓ 9.5k tokens)\n",
        "  ⎏ ⏵ Tip: Use /voice to enable push-to-talk dictation\n",
        "\n",
        "────────────────────────────────────────\n",
        "❯\n",
        "────────────────────────────────────────\n",
        "  Opus 4.8 ctx:13% ~/…/src/agent-doc main brian@cachyos-x8664\n",
        "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n",
    );

    #[test]
    fn claude_long_running_turn_is_a_busy_cue() {
        let h = HarnessConfig::claude();
        assert!(
            h.has_busy_cue(CLAUDE_BUSY_PANE_LONG_RUNNING),
            "a turn running past a minute must still read as busy (#jbsteerinterrupt)"
        );
        assert_eq!(
            h.dispatch_blocker_reason(CLAUDE_BUSY_PANE_LONG_RUNNING)
                .as_deref(),
            Some("active claude turn")
        );
        assert!(
            h.busy_proof_line(CLAUDE_BUSY_PANE_LONG_RUNNING)
                .is_some_and(|line| line.contains("Cooking")),
            "busy-guard refusals must cite the live spinner as proof"
        );
    }

    #[test]
    fn claude_elapsed_timer_accepts_minute_and_hour_forms() {
        assert!(contains_elapsed_seconds_timer("(14s · ↓ 200 tokens)"));
        assert!(contains_elapsed_seconds_timer("(3m 43s · ↓ 9.5k tokens)"));
        assert!(contains_elapsed_seconds_timer("(1h 2m 3s)"));
        // No elapsed timer: minutes alone never render without a seconds field.
        assert!(!contains_elapsed_seconds_timer("(shift+tab to cycle)"));
        assert!(!contains_elapsed_seconds_timer("ctx:13% (1M context)"));
    }

    /// `#runawayturnsurfaced`: the detector already scanned this token and threw
    /// the value away. Now that the value is load-bearing, pin the arithmetic —
    /// including the real cue that went unreported for 1h51m.
    #[test]
    fn a_busy_cue_reports_how_long_its_turn_has_been_running() {
        assert_eq!(
            elapsed_seconds_in_busy_cue("(14s · ↓ 200 tokens)"),
            Some(14)
        );
        assert_eq!(
            elapsed_seconds_in_busy_cue("• Working (6m 14s • esc to interrupt)"),
            Some(374)
        );
        assert_eq!(elapsed_seconds_in_busy_cue("(1h 2m 3s)"), Some(3_723));
        assert_eq!(
            elapsed_seconds_in_busy_cue("• Working (1h 51m 0s • esc to interrupt)"),
            Some(6_660)
        );

        // A chain that never closes with `s` is not an elapsed timer. Without
        // this, a context-usage or token row would be read as a turn age and
        // every idle pane would report a runaway.
        assert_eq!(elapsed_seconds_in_busy_cue("(shift+tab to cycle)"), None);
        assert_eq!(elapsed_seconds_in_busy_cue("ctx:13% (1M context)"), None);

        // The predicate is defined AS this scanner, so the two cannot disagree.
        for line in [
            "(14s · ↓ 200 tokens)",
            "(3m 43s · ↓ 9.5k tokens)",
            "(1h 2m 3s)",
            "(shift+tab to cycle)",
            "ctx:13% (1M context)",
        ] {
            assert_eq!(
                contains_elapsed_seconds_timer(line),
                elapsed_seconds_in_busy_cue(line).is_some(),
                "the busy predicate and the age reader must read {line:?} the same way"
            );
        }
    }

    /// An unreadable cue is never a runaway.
    ///
    /// `#idlerevisionreactive`: "I could not measure it" is not "it is old". A
    /// harness whose spinner format we do not parse would otherwise report every
    /// turn as overdue the moment the format changed.
    #[test]
    fn an_unmeasurable_turn_is_not_reported_as_a_runaway() {
        assert!(busy_cue_is_runaway(
            "• Working (20m 0s • esc to interrupt)",
            DEFAULT_RUNAWAY_TURN_SECS
        ));
        assert!(!busy_cue_is_runaway(
            "• Working (5m 0s • esc to interrupt)",
            DEFAULT_RUNAWAY_TURN_SECS
        ));
        assert!(!busy_cue_is_runaway(
            "• Working • esc to interrupt",
            DEFAULT_RUNAWAY_TURN_SECS
        ));
        // The threshold is the boundary, and it is inclusive.
        assert!(busy_cue_is_runaway("(15m 0s)", 900));
        assert!(!busy_cue_is_runaway("(14m 59s)", 900));
    }

    #[test]
    fn turn_age_reads_as_a_duration_an_operator_can_act_on() {
        assert_eq!(format_turn_age(45), "45s");
        assert_eq!(format_turn_age(374), "6m 14s");
        assert_eq!(format_turn_age(6_660), "1h 51m 0s");
    }

    #[test]
    fn claude_spinner_matches_unlisted_frame_glyphs() {
        // Claude Code cycles more frames than any fixed set we captured; the
        // `…` + elapsed-timer pair carries the discrimination.
        for glyph in ['·', '✶', '✳', '✻', '✽', '✢', '∗', '●', '*'] {
            let line = format!("{glyph} thinking… (12s · ↓ 4 tokens)");
            assert!(
                is_claude_working_spinner_line(&line),
                "spinner frame {glyph:?} must read as busy (#jbsteerinterrupt)"
            );
        }
        // Prose and status rows start with a letter and must not match.
        assert!(!is_claude_working_spinner_line(
            "Opus 4.8 ctx:13% … running (12s)"
        ));
    }

    #[test]
    fn claude_busy_cue_survives_transient_rows_above_the_composer() {
        let h = HarnessConfig::claude();
        // Two extra tool-result rows push the spinner past the old 8-row window.
        let pane = concat!(
            "✽ Cooking… (2m 7s · ↓ 9.5k tokens)\n",
            "  ⎿ Read agent-doc-harness/src/lib.rs (120 lines)\n",
            "  ⎿ Ran cargo test -p agent-doc-harness\n",
            "  ⎏ ⏵ Tip: Use /voice to enable push-to-talk dictation\n",
            "\n",
            "────────────────────────────────────────\n",
            "❯\n",
            "────────────────────────────────────────\n",
            "  Opus 4.8 ctx:13% ~/…/src/agent-doc main brian@cachyos-x8664\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n",
        );
        assert!(
            h.has_busy_cue(pane),
            "transient rows above the composer must not drop the busy cue (#jbsteerinterrupt)"
        );
    }

    #[test]
    fn claude_idle_pane_has_no_busy_cue() {
        let h = HarnessConfig::claude();
        assert!(
            !h.has_busy_cue(CLAUDE_IDLE_PANE),
            "idle composer pane must not read as busy"
        );
    }

    #[test]
    fn claude_artifact_picker_is_a_typed_dispatch_blocker() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "❯\n",
            "Opus 4.8 ctx:24% ~/work/btakita/agent-loop/tasks/recruit/haiven main brian@host\n",
            "⏵⏵ bypass permissions on (shift+tab to cycle)\n",
            "hub-benchmarks · Enter to open\n",
            "https://claude.ai/code/artifact/02561a6e-9d8b-462a-82f3-685b92470e57\n",
        );

        assert_eq!(
            h.dispatch_blocker_reason(pane).as_deref(),
            Some("claude artifact picker open")
        );
        assert!(
            !h.is_dispatch_ready_prompt_line("hub-benchmarks · Enter to open"),
            "artifact selection must never be treated as an injectable composer"
        );
    }

    #[test]
    fn claude_attached_artifact_chip_is_idle_composer_chrome() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "────────────────────────────────────────\n",
            "❯\n",
            "────────────────────────────────────────\n",
            "  Opus 4.8 ctx:24% ~/work/project main brian@host\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n",
            "  ⧉  arbitrary-session-artifact-label\n",
        );

        assert!(h.is_ignorable_output_line("⧉ arbitrary label"));
        assert_eq!(h.dispatch_blocker_reason(pane), None);
        let candidate = h.last_prompt_candidate(pane).unwrap();
        assert!(
            h.is_dispatch_ready_prompt_line(&candidate),
            "attachment chip must be skipped to the idle composer: {candidate:?}"
        );
    }

    #[test]
    fn claude_inline_context_chip_is_empty_composer_chrome() {
        let h = HarnessConfig::claude();
        let captured_rows = [
            "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/api.md]\x1b[0m",
            "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉\x1b[38;5;74m In\x1b[38;5;74m tasks/api.md]\x1b[0m",
        ];

        for row in captured_rows {
            assert!(matches!(
                project_pane_composer(row, &h),
                PaneComposerProjection::ReadyEmpty { .. }
            ));
            assert_eq!(pane_composer_draft(&h, row), None);
        }
    }

    #[test]
    fn claude_context_chip_preserves_typed_draft_and_ignores_dim_hint() {
        let h = HarnessConfig::claude();
        let typed =
            "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/api.md] \x1b[39mkeep this draft\x1b[0m";
        assert_eq!(
            project_pane_composer(typed, &h),
            PaneComposerProjection::OperatorDraft {
                preview: "❯ keep this draft".to_string(),
            }
        );

        let dim_hint = "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/api.md] \x1b[2m\x1b[39mcontinue the prior task\x1b[0m";
        assert!(matches!(
            project_pane_composer(dim_hint, &h),
            PaneComposerProjection::ReadyEmpty { .. }
        ));

        let queued = "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/api.md] \x1b[2m\x1b[39mPress up to edit queued messages\x1b[0m";
        assert!(h.is_queued_input_placeholder_line(queued));
        assert!(matches!(
            project_pane_composer(queued, &h),
            PaneComposerProjection::ReadyEmpty { .. }
        ));
    }

    #[test]
    fn restorable_composer_draft_text_keeps_the_operator_body() {
        let busy = "\
✶ Generating… (3s · esc to interrupt)
────────────────────────────────────────
❯ keep this draft
────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle)
  Opus 4.8 ctx:40% ~/work/repo main user@host
";
        assert_eq!(
            restorable_composer_draft_text("claude", busy, Some(2)).as_deref(),
            Some("keep this draft")
        );

        let typed =
            "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/api.md] \x1b[39mkeep this draft\x1b[0m";
        assert_eq!(
            restorable_composer_draft_text("claude", typed, None).as_deref(),
            Some("keep this draft")
        );
        let dim_hint = "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/api.md] \x1b[2m\x1b[39mcontinue the prior task\x1b[0m";
        assert_eq!(
            restorable_composer_draft_text("claude", dim_hint, None),
            None
        );
        assert_eq!(restorable_composer_draft_text("claude", "❯", None), None);

        let grok = "\
╭────────────────────────╮
│ ❯ keep this draft │
╰──── Grok 4.6 (high) ───╯
Shift+Tab:mode  │  Ctrl+x:shortcuts
";
        assert_eq!(
            restorable_composer_draft_text("grok", grok, None).as_deref(),
            Some("keep this draft")
        );
        let ghost = "\
╭────────────────────────╮
│ ❯ \x1b[3;38;2;88;88;88mkeep this draft\x1b[0m │
╰──── Grok 4.6 (high) ───╯
Shift+Tab:mode  │  Ctrl+x:shortcuts
";
        assert_eq!(restorable_composer_draft_text("grok", ghost, None), None);

        let codex = "\
• Working (1m 34s • esc to interrupt)

› first page of steering
  second page
tab to queue message
gpt-5.4 high · Context 54% used
";
        assert_eq!(
            restorable_composer_draft_text("codex", codex, None).as_deref(),
            Some("first page of steering\nsecond page")
        );

        let opencode = "\
┃ keep this draft
┃
┃ Build · GLM
";
        assert_eq!(
            restorable_composer_draft_text("opencode", opencode, None).as_deref(),
            Some("keep this draft")
        );
        assert_eq!(
            restorable_composer_draft_text("opencode", "┃ Build · GLM\n", None),
            None
        );
    }

    #[test]
    fn busy_proof_line_returns_active_turn_line_not_footer() {
        // #session-restart-refusal-shows-busy-proof: surface the interrupt/working
        // line, not the ambiguous permission footer.
        let h = HarnessConfig::claude();
        let pane = concat!(
            "• Working (7m 47s · esc to interrupt)\n",
            "› Summarize recent commits\n",
            "  gpt-5.5 xhigh · ~/work/btakita/agent-loop/src/sample-app · Context 60% used\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n",
        );
        assert_eq!(
            h.busy_proof_line(pane).as_deref(),
            Some("• Working (7m 47s · esc to interrupt)")
        );
    }

    #[test]
    fn busy_proof_line_is_none_for_idle_pane() {
        let h = HarnessConfig::claude();
        assert!(
            h.busy_proof_line(CLAUDE_IDLE_PANE).is_none(),
            "idle composer/permission footer is not a busy-proof line"
        );
    }

    #[test]
    fn grok_live_turn_aborts_the_busy_ready_wait_without_treating_idle_as_busy() {
        let grok = HarnessConfig::grok();
        assert!(
            grok.active_turn_budget_abort_cue("Shift+Tab:mode │ Ctrl+x:shortcuts\n")
                .is_none(),
            "an idle Grok footer is not a live turn"
        );
        assert_eq!(
            grok.active_turn_budget_abort_cue(
                "Shift+Tab:mode │ Ctrl+c:cancel │ Ctrl+x:shortcuts\n"
            )
            .as_deref(),
            Some("active Grok Build turn")
        );
        assert_eq!(
            grok.active_turn_budget_abort_cue("Waiting for response… 1.0s [stop]\n")
                .as_deref(),
            Some("active Grok Build turn")
        );
        assert!(
            grok.active_turn_budget_abort_cue("Authorize this tool?\n❯ 1. Yes\n")
                .is_none(),
            "a permission prompt can still clear inside the ready-wait"
        );
        assert!(
            grok.busy_proof_line("Shift+Tab:mode │ Ctrl+c:cancel │ Ctrl+x:shortcuts\n")
                .is_none(),
            "the interrupt-hint scan still misses Grok's footer"
        );

        let claude = HarnessConfig::claude();
        assert!(
            claude
                .active_turn_budget_abort_cue("• Working (1s · esc to interrupt)\n")
                .is_some()
        );
    }

    #[test]
    fn claude_status_chrome_line_is_ignorable_but_composer_is_not() {
        let h = HarnessConfig::claude();
        assert!(h.is_ignorable_output_line(
            "  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host"
        ));
        assert!(h.is_ignorable_output_line("Opus 4.8 (1M context) ctx:23% ~/x/resume main b@h"));
        // The composer itself must NEVER be ignorable — it is where
        // empty-vs-drafted is decided.
        assert!(!h.is_ignorable_output_line("❯"));
        assert!(!h.is_ignorable_output_line("❯ keep the uv.lock"));
        // The permission-mode footer IS chrome, in every hint variant. It used
        // to stand in for the composer, but a proxy one line below the real
        // composer cannot see an operator draft parked in it — route would read
        // the footer as dispatch-ready and inject over unsent input. Skipping it
        // resolves the candidate to the `❯` line above (#panedraftunblocker).
        assert!(h.is_ignorable_output_line("⏵⏵ bypass permissions on (shift+tab to cycle)"));
        assert!(h.is_ignorable_output_line("⏵⏵ bypass permissions on · 1 shell"));
        assert!(h.is_ignorable_output_line("⏵⏵ bypass permissions on · 1 shell · ← for agents"));
        // Box-drawing rules that frame the composer are chrome too.
        assert!(h.is_ignorable_output_line("────────────────────────"));
        // The active-turn spinner must NEVER be ignorable.
        assert!(!h.is_ignorable_output_line(
            "· Roosting… (14s · ↓ 487 tokens · thinking with high effort)"
        ));
    }

    /// `#freshclaudectxless`: a FRESH Claude session renders its built-in status
    /// line WITHOUT the `ctx:N%` segment (0% context is omitted), e.g.
    /// `Opus 5 ~/…/src/sample-app main alex@workstation`. Keying the chrome
    /// test on `ctx:` alone left that line non-ignorable, so it became the last
    /// prompt candidate and masked the `❯` composer directly above it — a
    /// genuinely idle, dispatch-ready fresh pane read as never-ready.
    ///
    /// Captured live from `claude --dangerously-skip-permissions` in a 50-row
    /// pane at t=10s; the established-session counterpart carries `ctx:20%`.
    #[test]
    fn fresh_claude_status_line_without_ctx_is_chrome_not_a_prompt_candidate() {
        let h = HarnessConfig::claude();
        let fresh = "  Opus 5 ~/…/src/sample-app main alex@workstation";
        let established = "  Opus 5 ctx:20% ~/…/src/sample-app main alex@workstation";

        assert!(
            h.is_ignorable_output_line(established),
            "established status line must stay chrome"
        );
        assert!(
            h.is_ignorable_output_line(fresh),
            "fresh (ctx-less) status line must also be chrome: {fresh:?}"
        );
    }

    /// The whole point of the above: the composer must win over the status line.
    /// This is the exact bottom-of-pane shape captured from a fresh Claude pane.
    #[test]
    fn fresh_claude_pane_composer_is_dispatch_ready_without_cursor_scoping() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "                    ● high · /effort\n",
            "────────────────────────────────────────\n",
            "❯ \n",
            "────────────────────────────────────────\n",
            "  Opus 5 ~/…/src/sample-app main alex@workstation\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 1 agent\n",
        );

        let candidate = h
            .last_prompt_candidate(pane)
            .expect("a fresh Claude pane must yield a prompt candidate");
        assert!(
            h.is_dispatch_ready_prompt_line(&candidate),
            "fresh Claude composer must be dispatch-ready, got {candidate:?}"
        );
        assert!(
            h.output_prompt_visible(pane),
            "a fresh, idle Claude pane must read as prompt-visible"
        );
    }

    /// `#startupmiss9row`: the SHORT-pane fresh-Claude geometry, which
    /// `#freshclaudectxless` never covered and could not explain.
    ///
    /// The operator's 30s `no_prompt` startup-miss happened in a 9-row JB-layout
    /// pane. The `#freshclaudectxless` fix keys on the status line masking the
    /// composer — but at 9 rows Claude Code suppresses the custom status line
    /// entirely, so there is nothing to mask and that mechanism cannot apply.
    /// Verified 2026-08-08 by sampling a live restart-fresh Claude spawn every
    /// 250ms in a real 9-row pane: 0 of 237 captures contained the status line,
    /// and the composer was dispatch-ready 3.3s after spawn.
    ///
    /// These are the exact bytes of that capture at t=3.281s (9 rows x 106 cols,
    /// composer trailing U+00A0 as Claude renders it). Pinning them keeps the
    /// short-pane shape covered by a real fixture, so a future chrome-predicate
    /// change cannot regress the geometry whose only symptom is a 30s startup
    /// timeout in production.
    #[test]
    fn fresh_claude_nine_row_pane_has_no_status_line_and_stays_dispatch_ready() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "│       brian.takita@gmail.com's Organization        │ /release-notes for more     │\n",
            "│                     /tmp/adm9r                     │                             │\n",
            "╰──────────────────────────────────────────────────────────────────────────────────╯\n",
            "\n",
            " ⚠ 1 MCP server needs authentication · run /mcp\n",
            "                                                            ● high · /effort\n",
            "────────────────────────────────────────────────────────────────────────────────────\n",
            "❯\u{a0}\n",
            "────────────────────────────────────────────────────────────────────────────────────\n",
        );

        assert!(
            !pane.lines().any(|line| line.contains("ctx:")),
            "the 9-row geometry must stay status-line-free — that is what makes \
             #freshclaudectxless inapplicable here"
        );
        assert!(
            !h.has_busy_cue(pane),
            "a freshly rendered composer is not an active turn"
        );

        let candidate = h
            .last_prompt_candidate(pane)
            .expect("the 9-row fresh Claude pane must yield a prompt candidate");
        assert!(
            h.is_dispatch_ready_prompt_line(&candidate),
            "9-row fresh Claude composer must be dispatch-ready, got {candidate:?}"
        );
        assert!(
            h.output_prompt_visible(pane),
            "a 9-row fresh, idle Claude pane must read as prompt-visible"
        );
        assert!(
            ready_prompt_candidate_at_cursor(pane, &h, Some(7)).is_some(),
            "the cursor-scoped path must also accept the 9-row composer row"
        );
    }

    /// Guard the widened rule: it must not swallow a real composer, a busy cue,
    /// or ordinary agent output that merely mentions a `user@host`.
    #[test]
    fn claude_status_chrome_rule_does_not_swallow_prompts_or_output() {
        let h = HarnessConfig::claude();
        for line in [
            "❯ Opus 5 ~/…/src/sample-app main alex@workstation",
            "⏵ deploy ~/src main brian@host",
            "✻ Cooked for 8m 45s",
            "· Roosting… (14s · ↓ 487 tokens)",
            "ssh brian@cachyos-x8664",
            "Connected to brian@cachyos-x8664",
        ] {
            assert!(
                !h.is_ignorable_output_line(line),
                "must not be treated as status chrome: {line:?}"
            );
        }
    }

    /// `#runfrontendcrashed`: the pane captured at 2026-10-10 18:16:04 — the
    /// killed Claude's composer remnant above, then zsh with a Powerlevel10k
    /// `❯` prompt. The trailing `❯` is the SHELL, not an empty composer.
    #[test]
    fn powerlevel10k_shell_prompt_is_not_proof_of_a_live_claude() {
        let harness = HarnessConfig::claude();
        let pane = "\
✻ Baked for 2m 37s · done 11:52 PM

───────────────────────────────────────────────
❯ [1]    1989646 terminated  /home/brian/.cargo/bin/agent-doc start --route-owned
───────────────────────────────────────────────
~/work/btakita/agent-loop/src/haiven-dev docs/fpe-ser…emporal-plan ⇡1302 !4 ?1        ✘ TERM 11s 14:15:56
                                                                                        ❯
";
        assert_eq!(harness.last_prompt_candidate(pane).as_deref(), Some("❯"));
        assert!(
            harness.is_dispatch_ready_prompt_line("❯"),
            "the glyph alone is byte-identical to an empty Claude composer"
        );
        assert!(!harness.prompt_proves_harness_over_shell(pane));
    }

    #[test]
    fn framed_or_placeholder_claude_composer_still_proves_a_live_harness() {
        let harness = HarnessConfig::claude();
        let framed = "\
● done

───────────────────────────────────────────────
❯\u{a0}
───────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle)
";
        assert!(
            harness.prompt_proves_harness_over_shell(framed),
            "candidate={:?}",
            harness.last_prompt_candidate(framed)
        );
        assert!(!harness.prompt_proves_harness_over_shell("$ ls\nfoo\n$\n"));
        assert!(is_shell_ambiguous_prompt_glyph("\u{1b}[35m❯\u{1b}[0m"));
        assert!(!is_shell_ambiguous_prompt_glyph(
            "❯ Try \"fix lint errors\""
        ));
    }

    #[test]
    fn last_prompt_candidate_skips_claude_status_line_to_composer() {
        // The plan's question-1 state: the static status line is the last
        // meaningful line. Skipping it must surface the `⏵⏵` composer below.
        let h = HarnessConfig::claude();
        let pane = concat!(
            "❯\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
            "  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host\n",
        );
        let candidate = h.last_prompt_candidate(pane).unwrap();
        assert!(
            h.is_dispatch_ready_prompt_line(&candidate),
            "status line must be skipped so the composer is the candidate: {candidate:?}"
        );
    }

    #[test]
    fn cursor_scoped_ready_prompt_ignores_arbitrary_claude_status_suffix() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "completed response\n",
            "────────────────────────────────────────────────────────────────\n",
            "❯\n",
            "────────────────────────────────────────────────────────────────\n",
            "anything the user's status command chooses to print\n",
            "a second arbitrary status line\n",
        );

        assert!(
            ready_prompt_candidate(pane, &h).is_none(),
            "the compatibility parser cannot understand arbitrary status text"
        );
        assert_eq!(
            ready_prompt_candidate_at_cursor(pane, &h, Some(2)).as_deref(),
            Some("❯")
        );
    }

    #[test]
    fn cursor_scoped_draft_detection_ignores_arbitrary_codex_status_suffix() {
        let h = HarnessConfig::codex();
        let pane = concat!(
            "completed response\n",
            "› do not overwrite this operator draft\n",
            "custom status component one\n",
            "custom status component two\n",
        );

        assert_eq!(
            pane_composer_draft_at_cursor(&h, pane, Some(1)).as_deref(),
            Some("› do not overwrite this operator draft")
        );
    }

    #[test]
    fn cursor_scoped_draft_detection_accepts_claude_non_breaking_prompt_space() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "completed response\n",
            "❯\u{a0}do #haivenask\n",
            "custom model and context status\n",
            "custom permission-mode status\n",
        );

        assert!(h.is_prompt_line("❯\u{a0}do #haivenask"));
        assert_eq!(
            pane_composer_draft_at_cursor(&h, pane, Some(1)).as_deref(),
            Some("❯\u{a0}do #haivenask")
        );
    }

    /// GH #98: foreground supervisor stderr once landed in Claude's composer.
    /// Agent-owned residue is blocking until cleared, but is never an operator
    /// draft and must not trigger the "submit or clear your draft" refusal.
    #[test]
    fn cursor_scoped_agent_doc_notice_is_owned_residue_not_operator_draft() {
        let h = HarnessConfig::claude();
        let pane = concat!(
            "completed response\n",
            "❯\u{a0}[agent-doc] idle-queue watch: reconciled stale busy actor to ready\n",
            "custom model and context status\n",
        );

        assert_eq!(
            agent_owned_composer_notice_at_cursor(&h, pane, Some(1)).as_deref(),
            Some("[agent-doc] idle-queue watch: reconciled stale busy actor to ready")
        );
        assert_eq!(
            project_pane_composer_at_cursor(pane, &h, Some(1)),
            PaneComposerProjection::Absent,
            "owned residue must remain non-ready until route clears it"
        );
        assert_eq!(pane_composer_draft_at_cursor(&h, pane, Some(1)), None);
    }

    #[test]
    fn claude_history_recall_is_cursor_anchored_non_operator_residue() {
        let h = HarnessConfig::claude();
        let recalled = concat!(
            "completed response\n",
            "\x1b[38;5;240m─── History 93/100 ───\x1b[0m\n",
            "\x1b[38;5;153m❯\u{a0}/agent-doc /workspace/other.md\x1b[0m\n",
            "────────\n",
            "  ⏵⏵ auto mode on (shift+tab to cycle)\n",
        );
        assert_eq!(
            claude_history_recall_at_cursor(&h, recalled, Some(2)).as_deref(),
            Some("History 93/100"),
        );

        let typed = concat!(
            "─── History 93/100 ───\n",
            "old output\n",
            "────────\n",
            "❯\u{a0}do not clear this operator draft\n",
        );
        assert_eq!(
            claude_history_recall_at_cursor(&h, typed, Some(3)),
            None,
            "a stale history label in scrollback must not authorize clearing a real draft",
        );
    }

    #[test]
    fn claude_idle_pane_resolves_to_ready_composer() {
        // End-to-end at the harness layer: idle pane is not busy and its last
        // candidate is the dispatch-ready `⏵⏵ … (shift+tab to cycle)` composer.
        let h = HarnessConfig::claude();
        assert!(!h.has_busy_cue(CLAUDE_IDLE_PANE));
        let candidate = h.last_prompt_candidate(CLAUDE_IDLE_PANE).unwrap();
        assert!(h.is_dispatch_ready_prompt_line(&candidate), "{candidate:?}");
    }

    #[test]
    fn trigger_command_substitution_opencode() {
        let h = HarnessConfig::opencode();
        assert_eq!(h.trigger_command("plan.md"), "/agent-doc plan.md");
    }

    #[test]
    fn matches_prompt_exact() {
        let h = HarnessConfig::claude();
        assert!(h.matches_prompt("❯"));
        assert!(h.matches_prompt("⏵"));
    }

    #[test]
    fn matches_prompt_suffix() {
        let h = HarnessConfig::claude();
        assert!(h.matches_prompt("path/to/dir ❯"));
    }

    #[test]
    fn matches_prompt_no_match() {
        let h = HarnessConfig::claude();
        assert!(!h.matches_prompt("some random text"));
    }

    #[test]
    fn is_prompt_line_unicode() {
        let h = HarnessConfig::claude();
        assert!(h.is_prompt_line("❯"));
        assert!(h.is_prompt_line("❯ "));
        assert!(h.is_prompt_line("  ❯  "));
        assert!(h.is_prompt_line("⏵⏵ bypass permissions on (shift+tab to cycle)"));
    }

    #[test]
    fn is_prompt_line_with_ansi() {
        let h = HarnessConfig::claude();
        assert!(h.is_prompt_line("\x1b[32m❯\x1b[0m"));
        assert!(h.is_prompt_line("\x1b[1m⏵\x1b[0m"));
    }

    #[test]
    fn is_prompt_line_codex_patterns() {
        let h = HarnessConfig::codex();
        assert!(h.is_prompt_line("❯"));
        assert!(h.is_prompt_line(">"));
        assert!(h.is_prompt_line("> "));
        assert!(h.is_prompt_line("  >  "));
        assert!(h.is_prompt_line("›"));
        assert!(h.is_prompt_line("› "));
    }

    #[test]
    fn is_prompt_line_opencode_patterns() {
        let h = HarnessConfig::opencode();
        assert!(h.is_prompt_line(">"));
        assert!(h.is_prompt_line("> "));
        assert!(h.is_prompt_line("  >  "));
        assert!(h.is_prompt_line("›"));
        assert!(h.is_prompt_line("› "));
        assert!(!h.is_prompt_line("❯"));
    }

    #[test]
    fn is_dispatch_ready_prompt_line_rejects_drafted_codex_text() {
        let h = HarnessConfig::codex();
        assert!(h.is_dispatch_ready_prompt_line("›"));
        assert!(h.is_dispatch_ready_prompt_line("> "));
        assert!(!h.is_dispatch_ready_prompt_line("> agent-doc /tmp/session.md"));
        assert!(!h.is_dispatch_ready_prompt_line("› investigate this issue"));
    }

    #[test]
    fn is_dispatch_ready_prompt_line_accepts_idle_codex_placeholders() {
        let h = HarnessConfig::codex();
        assert!(h.is_dispatch_ready_prompt_line("› Run /review on my current changes"));
        assert!(h.is_dispatch_ready_prompt_line("› Find and fix a bug in @filename"));
        assert!(h.is_dispatch_ready_prompt_line("› Improve documentation in @filename"));
        assert!(h.is_dispatch_ready_prompt_line("› Explain this module in @filename"));
        assert!(h.is_dispatch_ready_prompt_line("› Implement {feature}"));
    }

    #[test]
    fn is_dispatch_ready_prompt_line_accepts_claude_composer_hint() {
        let h = HarnessConfig::claude();
        assert!(h.is_dispatch_ready_prompt_line("❯"));
        assert!(h.is_dispatch_ready_prompt_line("⏵⏵ bypass permissions on (shift+tab to cycle)"));
        assert!(!h.is_dispatch_ready_prompt_line("❯ investigate this issue"));
    }

    #[test]
    fn last_prompt_candidate_skips_codex_footer() {
        let h = HarnessConfig::codex();
        let output = "\
›
gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used
";
        assert_eq!(h.last_prompt_candidate(output).as_deref(), Some("›"));
    }

    #[test]
    fn last_prompt_candidate_uses_latest_codex_prompt_after_shell_command() {
        let h = HarnessConfig::codex();
        let output = r#"
$ exec /bin/sh -c 'printf "Starting codex...\n"; printf "› \n"'
Starting codex...
›
gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used
"#;

        assert_eq!(h.last_prompt_candidate(output).as_deref(), Some("›"));
    }

    #[test]
    fn idle_chrome_only_output_accepts_codex_status_footer_without_prompt() {
        let h = HarnessConfig::codex();
        let output = "\
gpt-5.5 high · ~/work/btakita/agent-loop · Context 69% used
";

        assert!(h.is_idle_chrome_only_output(output));
    }

    #[test]
    fn idle_chrome_only_output_accepts_codex_context_use_suffix() {
        let h = HarnessConfig::codex();
        let output = "\
gpt-5.5 xhigh · ~/work/btakita/agent-loop · Context 0% use
";

        assert!(h.is_idle_chrome_only_output(output));
    }

    #[test]
    fn idle_chrome_only_output_accepts_opencode_status_after_capability_proof() {
        let h = HarnessConfig::opencode();
        let output = "\
[start] managed opencode capability proof: opencode_capability_proof status=proven network=proven network_probe=child_dns_https ssh_targets=0 writable_roots=0 timings_ms=network_host_dns:8,network_child:18812,ssh:not_required,writable_launcher:not_required,writable_child:not_required,total:18820
zai/glm-5 · ~/work/btakita/agent-loop · context 0% used
";

        assert!(h.is_idle_chrome_only_output(output));
        assert!(h.last_prompt_candidate(output).is_none());
    }

    #[test]
    fn idle_chrome_only_output_accepts_opencode_idle_splash_without_prompt_glyph() {
        let h = HarnessConfig::opencode();
        let output = "\
                                                                                                      ▄
                                                                                                     ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▄ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀
                                                                                   ┃
                                                                                   ┃  Ask anything... \"What is the tech stack of this project?\"
                                                                                   ┃
                                                                                   ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                   ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                                   tab agents  ctrl+p commands
                                                                                        ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";

        assert!(h.is_idle_chrome_only_output(output));
        assert!(h.last_prompt_candidate(output).is_none());
    }

    #[test]
    fn idle_chrome_only_output_rejects_opencode_working_text() {
        let h = HarnessConfig::opencode();
        let output = "\
Working (21s - esc to interrupt)
zai/glm-5 · ~/work/btakita/agent-loop · context 0% used
";

        assert!(!h.is_idle_chrome_only_output(output));
    }

    #[test]
    fn dispatch_blocker_reason_detects_opencode_active_turn() {
        let h = HarnessConfig::opencode();
        let output = "\
Working (21s - esc to interrupt)
zai/glm-5 · ~/work/btakita/agent-loop · context 0% used
";

        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("opencode active turn")
        );
    }

    #[test]
    fn dispatch_blocker_reason_post_turn_output_with_idle_bottom() {
        // #opencode-post-turn-false-active: after a turn completes the pane
        // keeps completed-turn output in scrollback (bash commands, "Thought:",
        // "Click to expand") ABOVE the idle bottom chrome. None of that is an
        // active turn, so dispatch must be allowed (None). The old all-lines
        // scan flagged the scrollback as "opencode active turn".
        let h = HarnessConfig::opencode();
        let output = "\
$ cargo test -p agent-doc-orchestration
   Compiling agent-doc-orchestration
    Finished test profile
Thought: 7.6s
Click to expand
The change is complete and all tests pass.
                                                                                   ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                   ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
  ~/work/btakita/agent-loop:main                                              esc interrupt                          26.6K (13%)  ctrl+p commands  OpenCode 1.15.13
";

        assert_eq!(
            h.dispatch_blocker_reason(output),
            None,
            "completed-turn scrollback above idle bottom chrome must not read as an active turn"
        );
    }

    #[test]
    fn dispatch_blocker_reason_post_turn_with_active_working_bottom() {
        // The complement: completed-turn scrollback but the BOTTOM shows the
        // live `Working (Ns - esc to interrupt)` banner — still a real active
        // turn, must block dispatch.
        let h = HarnessConfig::opencode();
        let output = "\
$ cargo test
Thought: 3.1s
Click to expand
Working (30s - esc to interrupt)
";

        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("opencode active turn")
        );
    }

    #[test]
    fn dispatch_blocker_reason_allows_opencode_idle_build_chrome() {
        // #opencode-build-chrome-stall: the post-turn OpenCode TUI keeps a
        // `Build · MODEL` status line (and box/footer chrome) without redrawing
        // the `>` prompt glyph. That static chrome must NOT be read as an active
        // turn — only the live `Working (Ns - esc to interrupt)` cue blocks
        // dispatch. Without this, route reported "opencode active turn" forever
        // and the queued preset (#opencode-preset-not-dispatched) never injected.
        let h = HarnessConfig::opencode();
        let output = "\
                                                                                   ┃
                                                                                   ┃  Ask anything... \"What is the tech stack of this project?\"
                                                                                   ┃
                                                                                   ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                   ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                                   tab agents  ctrl+p commands
                                                                                        ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";

        assert_eq!(
            h.dispatch_blocker_reason(output),
            None,
            "idle Build chrome must not be classified as an active turn"
        );
    }

    #[test]
    fn idle_chrome_only_output_rejects_codex_status_with_busy_output() {
        let h = HarnessConfig::codex();
        let output = "\
exploring repository
gpt-5.5 high · ~/work/btakita/agent-loop · Context 69% used
";

        assert!(!h.is_idle_chrome_only_output(output));
    }

    #[test]
    fn is_bottom_idle_chrome_accepts_opencode_post_turn_with_scrollback() {
        let h = HarnessConfig::opencode();
        let output = "\
$ cargo test -p agent-doc-orchestration
   Compiling agent-doc-orchestration
    Finished test profile
     Running unittests src/lib.rs
test result: ok. 2219 passed; 0 failed
Thought: 7.6s
Click to expand
The change is complete and all tests pass. Here is a summary.
src/harness.rs: added is_bottom_idle_chrome method (bottom-N idle detection)
src/harness.rs: tests for is_bottom_idle_chrome (4 tests)
src/start.rs: updated child_output_prompt_visible to use bottom-N for OpenCode
src/start.rs: test for post-turn idle detection
cargo test -p agent-doc-orchestration — 2219 passed, 0 failed
cargo check --bin agent-doc — clean
cargo install — installed agent-doc 0.34.0
                                                                                   ┃
                                                                                   ┃  Ask anything... \"What is the tech stack of this project?\"
                                                                                   ┃
                                                                                   ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                   ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                    tab agents  ctrl+p commands
                                                                                         ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";

        assert!(
            h.is_bottom_idle_chrome(output, 12),
            "post-turn scrollback above idle bottom chrome must still pass bottom-N idle detection"
        );
        assert!(
            !h.is_idle_chrome_only_output(output),
            "same output must fail the all-lines scan (scrollback is non-ignorable)"
        );
    }

    #[test]
    fn opencode_mini_idle_composer_and_draft_are_distinct() {
        let harness = HarnessConfig::opencode();
        let idle = "▪ oc mini v2.2.5 · ~/src/sample-app\n┃ Ask anything, / for commands, @ for context…\nDefault · gpt-5.4-mini · opencode · ctrl+p menu\n";
        assert!(matches!(
            project_pane_composer(idle, &harness),
            PaneComposerProjection::ReadyEmpty { .. }
        ));
        let finished = "▪ oc mini v2.2.5 · ~/src/sample-app\n› say hello\nhello\nBuild · Sample · 2.4s\n┃\nBuild · Sample · 9.3K (5%) · OpenCode · ctrl+p menu\n";
        assert!(matches!(
            project_pane_composer(finished, &harness),
            PaneComposerProjection::ReadyEmpty { .. }
        ));
        let busy = "▪ oc mini v2.2.5 · ~/src/sample-app\n› say hello\n┃\n🯧 esc interrupt · Build · Sample · OpenCode · ctrl+p menu\n";
        assert_eq!(
            project_pane_composer(&format!("{busy}{}", "\n".repeat(16)), &harness),
            PaneComposerProjection::Busy
        );
        let draft = idle.replace(
            "Ask anything, / for commands, @ for context…",
            "unfinished draft",
        );
        assert!(matches!(
            project_pane_composer(&draft, &harness),
            PaneComposerProjection::OperatorDraft { .. }
        ));
    }

    /// Verbatim shape of the OpenCode 1.18.x cold-start splash captured from a
    /// live tmux pane (`#opencodeharnessswitch`). Two properties of the real
    /// screen are load-bearing and were absent from the older hand-written
    /// 1.14.x fixtures: the wordmark is drawn with `█` full blocks, and the
    /// renderer leaves a tall run of blank rows between the composer box and
    /// the bottom `<cwd>:<branch> … <version>` status line.
    const OPENCODE_1_18_COLD_START_SPLASH: &str = "\
\n\n\n\n
                                                                                                  ▄
                                                                 █▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█
                                                                 █  █ █  █ █▀▀▀ █  █ █    █  █ █  █ █▀▀▀
                                                                 ▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀


                                               ┃
                                               ┃  Ask anything... \"Fix a TODO in the codebase\"
                                               ┃
                                               ┃  Build · GLM-5.2 Z.AI Coding Plan
                                               ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                               tab agents  ctrl+p commands
















  /workspace/src/sample-app:main                                                                                                1.18.14


";

    /// `#opencodeharnessswitch`: the bounded bottom window must be measured in
    /// meaningful rows, not raw terminal rows. OpenCode pads the gap between
    /// its composer box and the bottom status line with blank rows, so a
    /// `take(bottom_n)` over raw lines consumed the whole window on padding and
    /// left a single chrome line — below `min_chrome` — making a genuinely idle
    /// cold-start pane look like it never reached a prompt. That is the
    /// `auto_trigger_timeout harness=opencode reason=no_prompt_after_30s`
    /// startup miss seen after switching a document from codex to opencode.
    #[test]
    fn is_bottom_idle_chrome_accepts_opencode_cold_start_splash_padded_with_blank_rows() {
        let h = HarnessConfig::opencode();
        let output = OPENCODE_1_18_COLD_START_SPLASH;

        assert!(
            output
                .lines()
                .rev()
                .take(12)
                .filter(|line| !line.trim().is_empty())
                .count()
                < 4,
            "fixture must keep the blank-row padding that collapses a raw-row bottom window"
        );
        assert!(
            h.is_bottom_idle_chrome(output, 12),
            "blank renderer padding must not push OpenCode idle chrome outside the bounded bottom window"
        );
    }

    /// The same capture must reach `ReadyEmpty` through every consumer of the
    /// dispatch-ready chain that route/startup and the supervisor auto-trigger
    /// use, or the pane still never becomes dispatch-ready.
    #[test]
    fn opencode_cold_start_splash_projects_ready_empty_composer() {
        let h = HarnessConfig::opencode();
        let output = OPENCODE_1_18_COLD_START_SPLASH;

        assert!(
            h.output_prompt_visible(output),
            "supervisor child-PTY readiness must see the OpenCode cold-start splash as an idle prompt"
        );
        assert!(
            matches!(
                project_pane_composer(output, &h),
                PaneComposerProjection::ReadyEmpty { .. }
            ),
            "pane composer projection must classify the cold-start splash as an empty composer"
        );
        assert!(
            ready_prompt_candidate_at_cursor(output, &h, None).is_some(),
            "pane_ready_prompt_candidate must accept the cold-start splash"
        );
    }

    /// The `█` full block is part of the OpenCode wordmark. Leaving it out of
    /// the box-art glyph set made the wordmark rows non-ignorable, so the
    /// all-lines idle scan failed and `last_prompt_candidate` resolved to a
    /// wordmark row instead of reporting no prompt.
    #[test]
    fn opencode_wordmark_rows_are_idle_box_art_chrome() {
        let h = HarnessConfig::opencode();
        let output = OPENCODE_1_18_COLD_START_SPLASH;

        assert!(h.is_ignorable_output_line("█▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█"));
        assert!(
            h.is_idle_chrome_only_output(output),
            "an unused cold-start splash contains only chrome, so the all-lines scan must accept it"
        );
        assert!(
            h.last_prompt_candidate(output).is_none(),
            "the wordmark must not be reported as the latest prompt candidate"
        );
    }

    /// Guard the widened window. OpenCode renders its idle chrome — box rule,
    /// build-plan line, keybinding hints, cwd/version status — *below* the
    /// composer, so chrome alone reaches `min_chrome` before the scan ever sees
    /// the composer. Once blank padding no longer truncates the window, a
    /// composer holding operator text would report idle and route would inject
    /// over it. Captured verbatim from a live pane after typing `hello`.
    #[test]
    fn is_bottom_idle_chrome_rejects_opencode_composer_holding_operator_text() {
        let h = HarnessConfig::opencode();
        let output = "\
\n\n\n\n
                                                                                                  ▄
                                                                 █▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█
                                                                 █  █ █  █ █▀▀▀ █  █ █    █  █ █  █ █▀▀▀
                                                                 ▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀


                                               ┃
                                               ┃  hello
                                               ┃
                                               ┃  Build · GLM-5.2 Z.AI Coding Plan
                                               ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                               tab agents  ctrl+p commands
















  /workspace/src/sample-app:main                                                                                                1.18.14


";

        assert!(
            !h.is_bottom_idle_chrome(output, 12),
            "a composer holding unsent operator text must never report idle chrome"
        );
        assert!(
            !h.output_prompt_visible(output),
            "a drafted composer must not satisfy child-PTY prompt visibility"
        );
        assert!(
            !matches!(
                project_pane_composer(output, &h),
                PaneComposerProjection::ReadyEmpty { .. }
            ),
            "a drafted composer must not project as an empty composer"
        );
        assert!(
            ready_prompt_candidate_at_cursor(output, &h, None).is_none(),
            "route must not accept a drafted composer as dispatch-ready"
        );
    }

    /// The composer-draft reject is scoped to composer rows: post-turn
    /// scrollback above the composer box is ordinary output and must keep the
    /// existing bottom-N idle proof working.
    #[test]
    fn opencode_composer_draft_line_only_matches_composer_rows() {
        assert!(is_opencode_composer_draft_line("┃  investigate this"));
        assert!(!is_opencode_composer_draft_line("┃"));
        assert!(!is_opencode_composer_draft_line("┃   "));
        assert!(!is_opencode_composer_draft_line(
            "The change is complete and all tests pass."
        ));
    }

    #[test]
    fn is_bottom_idle_chrome_rejects_opencode_active_turn_bottom() {
        let h = HarnessConfig::opencode();
        let output = "\
$ cargo test
Thought: 3.1s
Click to expand
Working (30s - esc to interrupt)
";

        assert!(
            !h.is_bottom_idle_chrome(output, 12),
            "active working banner in bottom lines must fail idle detection"
        );
    }

    #[test]
    fn is_bottom_idle_chrome_rejects_non_opencode() {
        let h = HarnessConfig::claude();
        assert!(!h.is_bottom_idle_chrome("anything", 12));
    }

    #[test]
    fn is_bottom_idle_chrome_accepts_codex_post_turn_with_scrollback() {
        let h = HarnessConfig::codex();
        let output = "\
Some turn output from Codex
Completed running tests
gpt-5.5 high · ~/work/btakita/agent-loop · Context 69% used
›
";

        assert!(
            h.is_bottom_idle_chrome(output, 12),
            "post-turn Codex output with context status and idle prompt must pass bottom-N idle detection"
        );
    }

    #[test]
    fn is_bottom_idle_chrome_accepts_codex_context_status_only() {
        let h = HarnessConfig::codex();
        let output = "\
Previous turn scrollback line
Another scrollback line
gpt-5.5 high · ~/work/btakita/agent-loop · Context 45% used

";

        assert!(
            h.is_bottom_idle_chrome(output, 12),
            "Codex context status line at bottom must pass idle detection"
        );
    }

    #[test]
    fn is_bottom_idle_chrome_rejects_codex_active_turn() {
        let h = HarnessConfig::codex();
        let output = "\
Some output
Working (45s - esc to interrupt)
";

        assert!(
            !h.is_bottom_idle_chrome(output, 12),
            "active Codex turn must fail idle detection"
        );
    }

    #[test]
    fn codex_active_turn_busy_ignores_blank_terminal_padding_below_footer() {
        let h = HarnessConfig::codex();
        let mut output = "\
› agent-doc /work/sample-app/tasks/session.md

• I’m opening the session document.

• Working (3s • esc to interrupt)


› Write tests for @filename

gpt-5.6 · ~/work/sample-app · 40% left"
            .to_string();
        output.push_str(&"\n".repeat(12));

        assert!(
            h.codex_active_turn_is_busy(&output),
            "blank tmux viewport rows below Codex chrome must not hide a live active-turn cue"
        );
    }

    #[test]
    fn ready_prompt_candidate_accepts_codex_bottom_idle_chrome() {
        let h = HarnessConfig::codex();
        let output = "\
Previous turn output
gpt-5.5 high · ~/work/btakita/agent-loop · Context 45% used
";

        assert_eq!(
            ready_prompt_candidate(output, &h),
            Some("codex idle status chrome".to_string())
        );
    }

    #[test]
    fn ready_prompt_candidate_rejects_codex_busy_footer() {
        let h = HarnessConfig::codex();
        let output = "\
Working (12s - esc to interrupt)
gpt-5.5 high · ~/work/btakita/agent-loop · Context 45% used
";

        assert_eq!(ready_prompt_candidate(output, &h), None);
    }

    #[test]
    fn ready_prompt_candidate_accepts_opencode_idle_splash() {
        let h = HarnessConfig::opencode();
        let output = "\
▄
▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▄ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀
┃
┃  Ask anything... \"What is the tech stack of this project?\"
┃
┃  Build · GLM-5.1 Z.AI Coding Plan
╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
tab agents  ctrl+p commands
● Tip Toggle username display in chat via command palette (Ctrl+P)
~/work/btakita/agent-loop:main                                                                                                                               1.14.48
";

        assert_eq!(
            ready_prompt_candidate(output, &h),
            Some("opencode idle status chrome".to_string())
        );
    }

    #[test]
    fn is_bottom_idle_chrome_rejects_empty_output() {
        let h = HarnessConfig::opencode();
        assert!(!h.is_bottom_idle_chrome("", 12));
    }

    #[test]
    fn output_prompt_visible_uses_latest_nonempty_line() {
        let h = HarnessConfig::codex();
        let output = "\
old output
❯
resumed child still printing
";
        assert!(
            !h.output_prompt_visible(output),
            "an earlier prompt in the current child transcript should not count once newer non-prompt output follows it"
        );
    }

    #[test]
    fn output_prompt_visible_accepts_prompt_from_current_child_output() {
        let h = HarnessConfig::codex();
        let output = "\
resumed child ready
❯
";
        assert!(h.output_prompt_visible(output));
    }

    #[test]
    fn output_prompt_visible_handles_suffix_prompt_line() {
        let h = HarnessConfig::codex();
        assert!(h.output_prompt_visible("/tmp/project ❯\n"));
    }

    #[test]
    fn output_prompt_visible_skips_codex_footer_line() {
        let h = HarnessConfig::codex();
        let output = "\
›
gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used
";
        assert!(h.output_prompt_visible(output));
    }

    #[test]
    fn codex_auth_selector_is_not_a_dispatch_ready_prompt() {
        let h = HarnessConfig::codex();
        let output = "\
Welcome to Codex, OpenAI's command-line coding agent
Sign in with ChatGPT to use Codex
> 1. Sign in with ChatGPT
2. Sign in with Device Code
3. Provide your own API key
Press enter to continue
";
        assert!(!h.output_prompt_visible(output));
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("codex authentication screen")
        );
        assert_eq!(ready_prompt_candidate(output, &h), None);
    }

    #[test]
    fn codex_browser_auth_wait_is_not_a_dispatch_ready_prompt() {
        let h = HarnessConfig::codex();
        let output = "\
Welcome to Codex, OpenAI's command-line coding agent
Finish signing in via your browser
https://auth.openai.com/oauth/authorize?client_id=example
On a remote or headless machine? Press esc and choose Sign in with Device Code.
Press esc to cancel
";
        assert!(!h.output_prompt_visible(output));
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("codex authentication screen")
        );
        assert_eq!(ready_prompt_candidate(output, &h), None);
    }

    #[test]
    fn codex_prompt_after_auth_scrollback_is_dispatch_ready() {
        let h = HarnessConfig::codex();
        let output = "\
Welcome to Codex, OpenAI's command-line coding agent
Finish signing in via your browser
https://auth.openai.com/oauth/authorize?client_id=example
›
gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used
";
        assert!(h.output_prompt_visible(output));
        assert_eq!(h.dispatch_blocker_reason(output), None);
        assert_eq!(ready_prompt_candidate(output, &h), Some("›".to_string()));
    }

    #[test]
    fn output_prompt_visible_rejects_busy_output_above_codex_footer() {
        let h = HarnessConfig::codex();
        let output = "\
›
resumed child still printing
gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used
";
        assert!(!h.output_prompt_visible(output));
    }

    #[test]
    fn output_prompt_visible_accepts_opencode_status_chrome_without_proof_output() {
        let h = HarnessConfig::opencode();
        assert!(
            h.output_prompt_visible("zai/glm-5 · ~/work/btakita/agent-loop · context 0% used\n")
        );
    }

    #[test]
    fn output_prompt_visible_accepts_opencode_idle_splash_without_prompt_glyph() {
        let h = HarnessConfig::opencode();
        let output = "\
                                                                                                 ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▄ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀
                                                                               ┃  Ask anything... \"What is the tech stack of this project?\"
                                                                               ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                               ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                               tab agents  ctrl+p commands
                                                                                    ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";
        assert!(h.output_prompt_visible(output));
    }

    #[test]
    fn output_prompt_visible_detects_opencode_post_turn_idle() {
        let h = HarnessConfig::opencode();
        let output = "\
$ cargo test -p agent-doc-orchestration
   Compiling agent-doc-orchestration
Finished test profile
 Running unittests src/lib.rs
test result: ok. 2219 passed; 0 failed
Thought: 7.6s
Click to expand
The change is complete and all tests pass.
src/harness.rs: added is_bottom_idle_chrome method
src/harness.rs: tests for is_bottom_idle_chrome
src/start.rs: updated child_output_prompt_visible
src/start.rs: test for post-turn idle detection
cargo test -p agent-doc-orchestration -- 2219 passed
cargo check --bin agent-doc -- clean
cargo install -- installed agent-doc 0.34.0
                                                                               ┃
                                                                               ┃  Ask anything... \"What is the tech stack of this project?\"
                                                                               ┃
                                                                               ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                               ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                tab agents  ctrl+p commands
                                                                                     ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";
        assert!(
            h.output_prompt_visible(output),
            "post-turn OpenCode pane with idle bottom chrome must be detected as prompt-visible"
        );
    }

    #[test]
    fn dispatch_blocker_reason_opencode_stale_busy_with_idle_footer() {
        // #jb-stale-busy-idle-footer: the `Working (Ns - esc to interrupt)`
        // banner from a completed turn stays in scrollback within the bottom 12
        // lines, but the actual pane bottom shows idle chrome (box art, Build
        // status, ctrl+p footer, cwd/version line). The busy cue is stale —
        // the turn has completed and the TUI has redrawn the idle footer below
        // the old `Working` banner. The busy guard must NOT block.
        let h = HarnessConfig::opencode();
        let output = "\
previous turn output line 1
previous turn output line 2
Working (21s - esc to interrupt)
                                                                                    ┃
                                                                                    ┃  Ask anything... \"What is the tech stack?\"
                                                                                    ┃
                                                                                    ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                    ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                    tab agents  ctrl+p commands
                                                                                         ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";

        assert_eq!(
            h.dispatch_blocker_reason(output),
            None,
            "stale Working banner above idle footer must not block dispatch (#jb-stale-busy-idle-footer)"
        );
    }

    #[test]
    fn dispatch_blocker_reason_opencode_active_turn_no_idle_footer() {
        // Complement: when `Working (Ns - esc to interrupt)` is the actual
        // bottom (no idle footer suffix below it), it IS a real active turn.
        let h = HarnessConfig::opencode();
        let output = "\
previous output
Working (21s - esc to interrupt)
";

        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("opencode active turn"),
            "real active Working banner without idle footer must still block"
        );
    }

    #[test]
    fn dispatch_blocker_reason_opencode_stale_busy_with_context_footer() {
        // #jb-stale-busy-idle-footer variant: stale `esc to interrupt` in
        // scrollback, but the bottom lines are the full idle footer (box art,
        // ctrl+p, cwd/version status, tip line).
        let h = HarnessConfig::opencode();
        let output = "\
output from previous turn
more previous turn output
Working (15s - esc to interrupt)
thought output
                                                                                    ┃
                                                                                    ┃  Ask anything...
                                                                                    ┃
                                                                                    ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                         ● Tip some tip text
                                                                                                                    tab agents  ctrl+p commands
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";

        assert_eq!(
            h.dispatch_blocker_reason(output),
            None,
            "stale esc to interrupt with idle context footer must not block (#jb-stale-busy-idle-footer)"
        );
    }

    #[test]
    fn bottom_idle_chrome_suffix_present_opencode_with_stale_busy() {
        let h = HarnessConfig::opencode();
        let output = "\
Working (21s - esc to interrupt)
                                                                                    ┃  Ask anything...
                                                                                    ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                    ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                    tab agents  ctrl+p commands
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";
        assert!(
            h.bottom_idle_chrome_suffix_present(output, 12),
            "idle footer below stale Working banner must be detected"
        );
    }

    /// `#freshclaudebusyinject`: a **busy** fresh Claude pane must stay blocked.
    ///
    /// `satisfies` short-circuits on `has_dispatch_ready_prompt`, and Claude
    /// renders its `❯` composer during an active turn too. Once the ctx-less
    /// status line became ignorable chrome (`#freshclaudectxless`), the
    /// bottom-up scan could walk *past* it, reach that composer, and report an
    /// idle footer — which cancels the live busy cue in
    /// `dispatch_blocker_reason` and lets the idle-queue watch inject
    /// `agent-doc <FILE>` into a pane whose turn is still running.
    ///
    /// The pre-existing active-turn guard covers OpenCode only, so nothing
    /// caught this for Claude.
    #[test]
    fn busy_fresh_claude_pane_is_not_dispatchable() {
        let h = HarnessConfig::claude();
        let busy = concat!(
            "✶ Deciphering… (15s · ↓ 865 tokens)\n",
            "────────────────────────────────────────\n",
            "❯ \n",
            "────────────────────────────────────────\n",
            "  Opus 5 ~/…/src/sample-app main alex@workstation\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 1 agent\n",
        );

        assert!(
            h.has_busy_cue(busy),
            "a live Claude spinner must register as busy"
        );
        assert!(
            h.dispatch_blocker_reason(busy).is_some(),
            "a running turn must block dispatch on a fresh (ctx-less) Claude pane"
        );
        assert_eq!(
            project_pane_composer(busy, &h),
            PaneComposerProjection::Busy,
            "the composer projection must be Busy, not ReadyEmpty"
        );
    }

    /// `#managedipcdraftguard`: rows taken from real captures. A Claude draft
    /// that wraps ends on an indented row with no `❯`, and read as no composer.
    #[test]
    fn a_claude_draft_of_several_rows_resolves_to_its_prompt_row() {
        const RULE: &str = "────────────────────────────────────────\n";
        const FOOTER: &str = "  Opus 5 ctx:20% ~/w main alex@host\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n";
        let h = HarnessConfig::claude();
        let is_first_row = |projection: PaneComposerProjection| {
            matches!(projection, PaneComposerProjection::OperatorDraft { preview }
                if preview.ends_with("first row"))
        };

        for body in [
            "❯ first row\n  second row\n",
            "❯\u{a0}first row\n  second row\n  third row\n\n",
            "❯ first row\n\n  a second paragraph\n",
        ] {
            let frame = format!("⏺ done\n{RULE}{body}{RULE}{FOOTER}");
            let cursor = 1 + body.trim_end().lines().count();
            assert!(
                is_first_row(project_pane_composer_at_cursor(&frame, &h, Some(cursor))),
                "{body:?}"
            );
            assert!(is_first_row(project_pane_composer(&frame, &h)), "{body:?}");
            let busy = format!("✶ Generating… (3s · esc to interrupt)\n{RULE}{body}{RULE}{FOOTER}");
            assert!(
                is_first_row(project_pane_composer_at_cursor(&busy, &h, Some(cursor))),
                "{body:?}"
            );
        }
    }

    /// Which agents-panel row Claude marks as selected, if the panel has focus.
    #[derive(Clone, Copy, Debug)]
    enum AgentsPanelFocus {
        None,
        Main,
        Subagent,
    }

    const AGENTS_PANEL_PROMPT_ROW: usize = 3;
    const AGENTS_PANEL_MAIN_ROW: usize = 9;
    const AGENTS_PANEL_SUBAGENT_ROW: usize = 10;
    const AGENTS_PANEL_WAITING_SUBAGENT: &str =
        "waiting on 1 shell · #445 adversarial review + push · since Friday 12:03 AM";

    /// `#agentpanelghostdraft`: the bottom of a real Claude Code capture
    /// (`capture-pane -e`), with the agents panel Claude draws below the
    /// composer's bottom rule and status lines while a subagent runs. With the
    /// panel focused (`↓ to manage`), Claude marks the selected row with `❯`.
    fn claude_agents_panel_pane(draft: &str, focus: AgentsPanelFocus, subagent: &str) -> String {
        const RULE: &str =
            "\x1b[38;5;244m───────────────────────────────────────────────────────────────";
        let pointer = |selected: bool| {
            if selected {
                "\x1b[38;5;153m❯\x1b[39m "
            } else {
                "  "
            }
        };
        [
            "\x1b[38;5;246m✻\x1b[39m \x1b[38;5;246mBrewed for 4m 0s · done 9:01 AM · 2 shells still running\x1b[39m".to_string(),
            String::new(),
            RULE.to_string(),
            format!("\x1b[39m❯\u{a0}{draft}"),
            RULE.to_string(),
            "\x1b[39m  \x1b[35mOpus 5.5\x1b[38;5;246m \x1b[34mctx:13%\x1b[38;5;246m \x1b[33m~/…/src/sample-app\x1b[38;5;246m \x1b[36mfeature-branch\x1b[38;5;246m \x1b[32malex@workstation\x1b[39m".to_string(),
            "  \x1b[38;5;211m⏵⏵ bypass permissions on\x1b[38;5;246m · \x1b[38;5;44m2 shells\x1b[38;5;246m · ← 3 agents · ↓ to manage\x1b[39m".to_string(),
            "                                        \x1b[38;5;246mnew task? \x1b[38;5;153m/clear\x1b[38;5;246m to save \x1b[38;5;153m129.9k tokens\x1b[39m".to_string(),
            String::new(),
            format!(
                "{}\x1b[1m● main\x1b[0m",
                pointer(matches!(focus, AgentsPanelFocus::Main))
            ),
            format!(
                "{}\x1b[38;5;246m◯ general-purpose\x1b[39m  \x1b[38;5;246m{subagent}\x1b[39m",
                pointer(matches!(focus, AgentsPanelFocus::Subagent))
            ),
            String::new(),
            String::new(),
        ]
        .join("\n")
    }

    /// `#agentpanelghostdraft`: rows below Claude's bottom rule are chrome. The
    /// agents panel must not hide the empty composer above it, with or without a
    /// cursor (the supervisor's own screen read has none).
    #[test]
    fn the_claude_agents_panel_below_the_composer_is_chrome() {
        let h = HarnessConfig::claude();
        let pane =
            claude_agents_panel_pane("", AgentsPanelFocus::None, AGENTS_PANEL_WAITING_SUBAGENT);

        assert!(matches!(
            project_pane_composer_at_cursor(&pane, &h, Some(AGENTS_PANEL_PROMPT_ROW)),
            PaneComposerProjection::ReadyEmpty { .. }
        ));
        assert!(
            matches!(
                project_pane_composer(&pane, &h),
                PaneComposerProjection::ReadyEmpty { .. }
            ),
            "the cursorless read must resolve to the composer, not the agents panel: {:?}",
            project_pane_composer(&pane, &h)
        );
        assert!(!claude_composer_unfocused_at_cursor(
            &h,
            &pane,
            Some(AGENTS_PANEL_PROMPT_ROW)
        ));
    }

    /// `#agentpanelghostdraft` (2026-12-06): Run Agent Doc deferred on
    /// `draft_preview="❯ ◯ general-purpose  waiting on 1 shell · …"` while the
    /// composer was empty. With the agents panel focused the cursor sits on the
    /// selected row, which Claude marks with `❯`. That row is neither a draft
    /// nor a ready composer: keys typed now go to the panel.
    #[test]
    fn a_focused_claude_agents_panel_row_is_not_an_operator_draft() {
        let h = HarnessConfig::claude();
        for (focus, cursor, subagent) in [
            (
                AgentsPanelFocus::Subagent,
                AGENTS_PANEL_SUBAGENT_ROW,
                AGENTS_PANEL_WAITING_SUBAGENT,
            ),
            // The `❯ ● main` preview: a subagent row with a running timer is
            // ignorable chrome, so `main` was the last row read.
            (
                AgentsPanelFocus::Main,
                AGENTS_PANEL_MAIN_ROW,
                "Checking make check test progress  12m 54s · ↓ 180.8k tokens",
            ),
        ] {
            let pane = claude_agents_panel_pane("", focus, subagent);
            let label = format!("{focus:?} cursor={cursor}");

            assert_eq!(
                project_pane_composer_at_cursor(&pane, &h, Some(cursor)),
                PaneComposerProjection::Absent,
                "{label}: an unfocused empty composer is not ready and not a draft"
            );
            assert_eq!(
                pane_composer_draft_at_cursor(&h, &pane, Some(cursor)),
                None,
                "{label}"
            );
            assert_eq!(
                protected_prompt_draft_preview_at_cursor(&h, &pane, Some(cursor)).as_deref(),
                Some("❯"),
                "{label}: the preview names the composer row, never the panel row"
            );
            assert_eq!(
                restorable_composer_draft_text("claude", &pane, Some(cursor)),
                None,
                "{label}"
            );
            assert!(
                claude_composer_unfocused_at_cursor(&h, &pane, Some(cursor)),
                "{label}"
            );
            assert!(
                !claude_composer_unfocused_at_cursor(&h, &pane, Some(AGENTS_PANEL_PROMPT_ROW)),
                "{label}"
            );
            assert!(
                matches!(
                    project_pane_composer(&pane, &h),
                    PaneComposerProjection::ReadyEmpty { .. }
                ),
                "{label}: the cursorless read sees the empty composer"
            );
            assert!(
                matches!(
                    steering_delivery::running_turn_follow_up_composer_at_cursor(
                        "claude",
                        &pane,
                        Some(cursor)
                    ),
                    steering_delivery::RunningTurnFollowUpComposer::Blocked { .. }
                ),
                "{label}: a follow-up typed now would land in the panel"
            );
        }
    }

    /// `#agentpanelghostdraft`: a cursor below a dead Claude frame, on a shell
    /// prompt, is not a Claude surface, so the unfocused rule leaves it alone.
    #[test]
    fn a_shell_prompt_below_a_claude_frame_is_not_an_unfocused_composer() {
        let harness = HarnessConfig::claude();
        let rule = "────────────────────────────────────────";
        let pane = format!(
            "{rule}\n❯ \n{rule}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\nalex@workstation ~/sample-app $ \n"
        );
        assert!(!claude_composer_unfocused_at_cursor(
            &harness,
            &pane,
            Some(4)
        ));
        assert!(claude_composer_unfocused_at_cursor(
            &harness,
            &pane,
            Some(3)
        ));
        assert!(!claude_composer_unfocused_at_cursor(
            &harness,
            &pane,
            Some(9)
        ));
        assert!(!claude_composer_unfocused_at_cursor(
            &harness,
            &pane,
            Some(1)
        ));
    }

    /// `#agentpanelghostdraft`: focus elsewhere does not hide operator text in
    /// the composer. The draft is the composer's body, never the panel row.
    #[test]
    fn a_claude_draft_stays_a_draft_while_the_agents_panel_has_focus() {
        let h = HarnessConfig::claude();
        let pane = claude_agents_panel_pane(
            "keep this draft",
            AgentsPanelFocus::Subagent,
            AGENTS_PANEL_WAITING_SUBAGENT,
        );

        for cursor in [
            Some(AGENTS_PANEL_SUBAGENT_ROW),
            Some(AGENTS_PANEL_PROMPT_ROW),
            None,
        ] {
            match project_pane_composer_at_cursor(&pane, &h, cursor) {
                PaneComposerProjection::OperatorDraft { preview } => {
                    assert!(
                        preview.ends_with("keep this draft"),
                        "{cursor:?}: {preview:?}"
                    )
                }
                other => panic!("{cursor:?}: expected the composer draft, got {other:?}"),
            }
        }
        assert_eq!(
            restorable_composer_draft_text("claude", &pane, Some(AGENTS_PANEL_SUBAGENT_ROW))
                .as_deref(),
            Some("keep this draft")
        );
    }

    /// The walk above must not turn an option menu, whose rows have the same
    /// shape, or the transcript into a draft.
    #[test]
    fn the_claude_draft_walk_needs_the_composer_rule_above_its_prompt() {
        const RULE: &str = "────────────────────────────────────────\n";
        let h = HarnessConfig::claude();

        let menu = " Pick one\n❯ 1. First option\n  2. Second option\n  3. Third option\n";
        assert_eq!(
            h.last_prompt_candidate(menu).as_deref(),
            Some("3. Third option")
        );

        let echoed_prompt = format!("{RULE}❯ an old prompt\n⏺ an answer\n  that wraps\n");
        assert_eq!(
            h.last_prompt_candidate(&echoed_prompt).as_deref(),
            Some("that wraps")
        );

        let empty = format!("❯ an old prompt\n  that wrapped\n{RULE}❯ \n{RULE}");
        assert_eq!(h.last_prompt_candidate(&empty).as_deref(), Some("❯"));

        let suggestion = format!("{RULE}❯\u{a0}\n  Persist and finalize this cycle.\n");
        assert_eq!(
            h.last_prompt_candidate(&suggestion).as_deref(),
            Some("Persist and finalize this cycle.")
        );
    }

    /// The established-session counterpart, to prove the guard is not merely
    /// keyed on the absence of `ctx:`.
    #[test]
    fn busy_established_claude_pane_is_not_dispatchable() {
        let h = HarnessConfig::claude();
        let busy = concat!(
            "✶ Deciphering… (15s · ↓ 865 tokens)\n",
            "────────────────────────────────────────\n",
            "❯ \n",
            "────────────────────────────────────────\n",
            "  Opus 5 ctx:20% ~/…/src/sample-app main alex@workstation\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 1 agent\n",
        );

        assert!(h.dispatch_blocker_reason(busy).is_some());
        assert_eq!(
            project_pane_composer(busy, &h),
            PaneComposerProjection::Busy
        );
    }

    #[test]
    fn bottom_idle_chrome_suffix_present_rejects_active_turn() {
        let h = HarnessConfig::opencode();
        let output = "\
previous output
Working (21s - esc to interrupt)
";
        assert!(
            !h.bottom_idle_chrome_suffix_present(output, 12),
            "active Working banner with no idle footer must not match"
        );
    }

    #[test]
    fn last_prompt_candidate_preserves_busy_codex_output_above_footer() {
        let h = HarnessConfig::codex();
        let output = "\
›
Working...
gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("Working...")
        );
    }

    #[test]
    fn last_prompt_candidate_detects_wrapped_codex_idle_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Run /review on my current
changes
gpt-5.4 high · ~/work/btakita/agent-loop · Context 20% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Run /review on my current changes")
        );
    }

    #[test]
    fn last_prompt_candidate_detects_new_codex_idle_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Improve documentation in @filename
gpt-5.4 medium · ~/work/btakita/agent-loop · Context 0% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Improve documentation in @filename")
        );
    }

    #[test]
    fn last_prompt_candidate_detects_codex_write_tests_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Write tests for @filename
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Write tests for @filename")
        );
        assert!(h.is_dispatch_ready_prompt_line("› Write tests for @filename"));
    }

    #[test]
    fn last_prompt_candidate_detects_future_codex_idle_placeholder_shape() {
        let h = HarnessConfig::codex();
        let output = "\
› Explain this module in @filename
gpt-5.4 medium · ~/work/btakita/agent-loop · Context 0% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Explain this module in @filename")
        );
    }

    #[test]
    fn last_prompt_candidate_detects_codex_codebase_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Explain this codebase
gpt-5.5 high · ~/work/btakita/agent-loop · Context 27% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Explain this codebase")
        );
        assert!(h.is_dispatch_ready_prompt_line("› Explain this codebase"));
    }

    #[test]
    fn last_prompt_candidate_rejects_codex_drafted_filename_text() {
        let h = HarnessConfig::codex();
        let output = "\
› investigate this module in @filename
gpt-5.4 medium · ~/work/btakita/agent-loop · Context 0% used
";
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› investigate this module in @filename")
        );
        assert!(!h.is_dispatch_ready_prompt_line("› investigate this module in @filename"));
    }

    #[test]
    fn has_busy_cue_detects_codex_queue_message_footer() {
        let h = HarnessConfig::codex();
        let output = "\
›
tab to queue message
gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used
";
        assert!(h.has_busy_cue(output));
    }

    #[test]
    fn has_busy_cue_detects_codex_working_status_with_idle_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
• Working (1m 34s • esc to interrupt)

› Write tests for @filename
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("active codex turn")
        );
        assert!(h.has_busy_cue(output));
    }

    #[test]
    fn has_busy_cue_detects_codex_background_terminal_with_idle_prompt() {
        let h = HarnessConfig::codex();
        let output = "\
• Waiting for background terminal (18m 36s • esc to interrupt) · 1 background terminal running. /ps to view
  make install

›
29% context left
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("active codex turn")
        );
        assert_eq!(
            h.busy_proof_line(output).as_deref(),
            Some(
                "• Waiting for background terminal (18m 36s • esc to interrupt) · 1 background terminal running. /ps to view"
            )
        );
        assert!(h.has_busy_cue(output));
    }

    #[test]
    fn dispatch_blocker_reason_detects_codex_hook_review_prompt() {
        let h = HarnessConfig::codex();
        let output = "\
Starting codex...
⚠ 1 hook needs review before it can run. Open /hooks to review it.

› [start] managed codex capability proof: codex_capability_proof status=proven network=proven network_probe=child_dns_https ssh_targets=0 writable_roots=0 timings_ms=network_host_dns:8,network_child:9806,ssh:not_required,writable_launcher:not_required,writable_child:not_required,total:9815
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("codex hook review prompt")
        );
        assert!(
            !h.is_idle_chrome_only_output(output),
            "hook review chrome requires operator action and must not count as idle"
        );
    }

    #[test]
    fn dispatch_blocker_reason_detects_codex_conversation_open_elsewhere() {
        let h = HarnessConfig::codex();
        let locked = "\
🔒 This conversation is open in another app
Close it there and press R to continue here.
r retry   f fork   esc/ctrl+c/q exit
";
        assert_eq!(
            h.dispatch_blocker_reason(locked).as_deref(),
            Some(CODEX_CONVERSATION_OPEN_ELSEWHERE_BLOCKER)
        );
        assert_eq!(
            h.protected_prompt_input_reason(locked).as_deref(),
            Some(CODEX_CONVERSATION_OPEN_ELSEWHERE_BLOCKER),
            "existing-pane dispatch must not interrupt or overwrite the modal"
        );

        let recovered = format!("{locked}\n› Ask Codex to do anything\n");
        assert_eq!(
            h.dispatch_blocker_reason(&recovered),
            None,
            "a later idle composer supersedes the lock screen left in scrollback"
        );
    }

    #[test]
    fn protected_prompt_input_reason_detects_drafted_codex_text() {
        let h = HarnessConfig::codex();
        let output = "\
› investigate this issue
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("drafted prompt input")
        );
    }

    #[test]
    fn protected_prompt_input_reason_ignores_agent_doc_session_control_commands() {
        let h = HarnessConfig::codex();
        for prompt in [
            "❯ agent-doc session clear tasks/sampleorders.md",
            "› agent-doc session interrupt-clear tasks/sampleorders.md",
            "> /usr/local/bin/agent-doc session stop tasks/sampleorders.md",
        ] {
            let output =
                format!("{prompt}\ngpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used\n");
            assert_eq!(
                h.protected_prompt_input_reason(&output),
                None,
                "{prompt} should be treated as operator control input"
            );
        }
    }

    #[test]
    fn protected_prompt_input_reason_keeps_agent_doc_non_control_text_protected() {
        let h = HarnessConfig::codex();
        let output = "\
› agent-doc should inspect this session clear bug
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("drafted prompt input")
        );
    }

    #[test]
    fn protected_prompt_input_reason_detects_non_dim_codex_text_with_ansi() {
        let h = HarnessConfig::codex();
        let output = "\
\x1b[1m›\x1b[0m investigate this issue
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("drafted prompt input")
        );
    }

    #[test]
    fn protected_prompt_input_reason_does_not_treat_rgb_color_as_dim() {
        let h = HarnessConfig::codex();
        let output = "\
\x1b[1m›\x1b[0m \x1b[38;2;128;128;128minvestigate this issue\x1b[0m
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("drafted prompt input")
        );
    }

    #[test]
    fn protected_prompt_input_reason_ignores_dim_codex_placeholder_text() {
        let h = HarnessConfig::codex();
        let output = "\
\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m
gpt-5.5 high · ~/work/btakita/agent-loop · Context 21% used
";
        assert_eq!(h.protected_prompt_input_reason(output), None);
    }

    #[test]
    fn protected_prompt_input_reason_ignores_unlisted_dim_codex_suggestion() {
        let h = HarnessConfig::codex();
        let output = "\
\x1b[1m›\x1b[0m \x1b[2mSummarize recent commits\x1b[0m
gpt-5.6-sol xhigh · ~/work/btakita/agent-loop · Context 0% used
";
        assert_eq!(h.protected_prompt_input_reason(output), None);
        assert!(
            h.output_prompt_visible(output),
            "the current-child PTY keeps SGR-2, so an unlisted dim Codex suggestion must prove the fresh composer is ready"
        );
        assert!(!h.is_dispatch_ready_prompt_line("› Summarize recent commits"));
    }

    #[test]
    fn protected_prompt_input_reason_detects_queue_state() {
        let h = HarnessConfig::codex();
        let output = "\
›
tab to queue message
gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used
";
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("queued draft in composer")
        );
    }

    #[test]
    fn protected_prompt_input_reason_ignores_active_codex_turn() {
        let h = HarnessConfig::codex();
        let output = "\
• Working (1m 34s • esc to interrupt)

› Write tests for @filename
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("active codex turn")
        );
        assert_eq!(h.protected_prompt_input_reason(output), None);
    }

    #[test]
    fn protected_prompt_input_reason_ignores_idle_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Explain this module in @filename
gpt-5.4 medium · ~/work/btakita/agent-loop · Context 0% used
";
        assert_eq!(h.protected_prompt_input_reason(output), None);
    }

    #[test]
    fn protected_prompt_input_reason_ignores_codebase_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Explain this codebase
gpt-5.5 high · ~/work/btakita/agent-loop · Context 27% used
";
        assert_eq!(h.protected_prompt_input_reason(output), None);
    }

    #[test]
    fn protected_prompt_input_reason_ignores_default_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
› Ask Codex to do anything
gpt-5.5 high · ~/work/btakita/agent-loop · Context 55% used
";
        assert_eq!(h.protected_prompt_input_reason(output), None);
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Ask Codex to do anything")
        );
        assert!(h.is_dispatch_ready_prompt_line("› Ask Codex to do anything"));
    }

    #[test]
    fn protected_prompt_input_reason_ignores_startup_feature_placeholder() {
        let h = HarnessConfig::codex();
        let output = "\
╭─────────────────────────────────────────────╮
│ >_ OpenAI Codex (v0.142.5)                  │
│                                             │
│ model:     gpt-5.5 xhigh   /model to change │
│ directory: ~/work/sample                    │
╰─────────────────────────────────────────────╯

› Implement {feature}

gpt-5.5 xhigh · ~/work/sample · Context 0% used
";
        assert_eq!(h.protected_prompt_input_reason(output), None);
        assert_eq!(
            h.last_prompt_candidate(output).as_deref(),
            Some("› Implement {feature}")
        );
        assert!(h.is_dispatch_ready_prompt_line("› Implement {feature}"));
    }

    #[test]
    fn protected_prompt_input_reason_skips_non_codex_harnesses() {
        let opencode_output = "\
› investigate this issue
gpt-5.5 high · ~/work/btakita/agent-loop · Context 28% used
";
        assert_eq!(
            HarnessConfig::opencode().protected_prompt_input_reason(opencode_output),
            None,
            "OpenCode harness must not trigger Codex-specific draft detection"
        );
        assert_eq!(
            HarnessConfig::claude().protected_prompt_input_reason(opencode_output),
            None,
            "Claude harness must not trigger Codex-specific draft detection"
        );
    }

    #[test]
    fn dispatch_blocker_reason_detects_codex_reverse_history_search() {
        let h = HarnessConfig::codex();
        let output = "\
gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used
reverse-i-search: bugs enter accept · esc cancel
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("interactive shell reverse-i-search")
        );
    }

    #[test]
    fn codex_history_search_does_not_block_a_redrawn_idle_composer() {
        let h = HarnessConfig::codex();
        let output = concat!(
            "reverse-i-search: notes enter accept · esc cancel\n",
            "› \n",
            "gpt-5.4 high · ~/work/sample-app · Context 0% used\n",
            "\n",
        );
        assert_eq!(h.dispatch_blocker_reason(output), None);
        assert!(ready_prompt_candidate(output, &h).is_some());
        assert_eq!(dispatch_only_blocker_reason(&h, output), None);
        assert_eq!(
            h.dispatch_blocker_reason("reverse-i-search:\n\n")
                .as_deref(),
            Some("interactive shell reverse-i-search")
        );
        let mention = "the transcript mentions reverse-i-search\n";
        assert_eq!(h.dispatch_blocker_reason(mention), None);
        assert_eq!(dispatch_only_blocker_reason(&h, mention), None);
    }

    #[test]
    fn dispatch_only_blocker_reason_scans_full_codex_capture_for_shell_search() {
        let h = HarnessConfig::codex();
        let output = "\
reverse-i-search: bugs enter accept · esc cancel
pane row 1
pane row 2
pane row 3
pane row 4
pane row 5
pane row 6
pane row 7
pane row 8
pane row 9
";

        assert_eq!(
            h.dispatch_blocker_reason(output),
            None,
            "the normal blocker classifier only inspects recent pane lines"
        );
        assert_eq!(
            dispatch_only_blocker_reason(&h, output).as_deref(),
            Some("interactive shell reverse-i-search")
        );
    }

    #[test]
    fn dispatch_blocker_reason_detects_codex_interactive_history_search() {
        let h = HarnessConfig::codex();
        let output = "\
gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used
i-search: bug accept · cancel
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("interactive shell history search")
        );
    }

    /// `#codexupdateblocker`: live capture of pane `%40`. The dialog's
    /// `› 1. Update now` row uses the composer glyph, so without this the pane
    /// read as `alive-busy` with `recognized_blocker=none`.
    #[test]
    fn dispatch_blocker_reason_detects_codex_update_available_dialog() {
        let h = HarnessConfig::codex();
        let dialog = "\
  Update available · 0.158.0 → 0.159.0
  Release notes: https://github.com/openai/codex/releases/latest

› 1. Update now (runs `npm install -g @openai/codex`)
  2. Skip
↓
  enter continue · esc skip

";
        assert_eq!(
            h.dispatch_blocker_reason(dialog).as_deref(),
            Some(CODEX_UPDATE_AVAILABLE_BLOCKER)
        );
        assert_eq!(
            dispatch_only_blocker_reason(&h, dialog).as_deref(),
            Some(CODEX_UPDATE_AVAILABLE_BLOCKER)
        );
        assert_eq!(
            h.protected_prompt_input_reason(dialog).as_deref(),
            Some(CODEX_UPDATE_AVAILABLE_BLOCKER),
            "routed input must never answer the update dialog"
        );
        assert!(!pane_idle_dispatch_ready(dialog, &h));

        let dismissed = format!("{dialog}\n› Ask Codex to do anything\n");
        assert_eq!(
            h.dispatch_blocker_reason(&dismissed),
            None,
            "a later idle composer supersedes the dismissed dialog in scrollback"
        );
    }

    /// `#clearnewchattrailer`: exact post-`/clear` frame from pane `%33`.
    #[test]
    fn codex_post_clear_new_chat_trailer_reads_as_idle_composer() {
        let h = HarnessConfig::codex();
        let mut frame = String::from(
            "\u{1b}[1m›\u{1b}[0m \u{1b}[2mAsk Codex to do anything\u{1b}[0m\n\
\n\
  GPT-5.6-Sol high · ~/work/btakita/agent-loop · Context 0% used\n\
  \u{1b}[1m?\u{1b}[0m for shortcuts                         ⚠ 3 warnings · f2 to view\n\
\n\
  >_ OpenAI Codex (v0.158.0)\n\
     ~/work/btakita/agent-loop\n\
\n\
  Welcome back. Familiar territory or a fresh adventure?\n\
\n\
Token usage: total=308,270 input=266,138 (+ 28,432,000 cached) output=42,132\n\
(reasoning 14,324)\n\
To continue this session, run codex resume, then select Review lazily task\n\
(01a0ebfe-eb3f-71f1-9bc5-0015867b7663)\n",
        );
        frame.push_str(&"\n".repeat(40));

        assert!(
            ready_prompt_candidate(&frame, &h).is_some(),
            "a cleared idle Codex pane must read as dispatch-ready"
        );
        assert!(matches!(
            project_pane_composer_at_cursor(&frame, &h, None),
            PaneComposerProjection::ReadyEmpty { .. }
        ));

        // Real output after the banner is not a trailer: stay fail-closed.
        let not_trailer = frame.replacen("Token usage:", "• Ran cargo test\nTokens:", 1);
        assert!(ready_prompt_candidate(&not_trailer, &h).is_none());

        // No composer above the banner (cold start still loading): not ready.
        let no_composer = frame
            .replacen("Ask Codex to do anything", "loading", 1)
            .replacen("\u{1b}[1m›\u{1b}[0m", "", 1);
        assert!(ready_prompt_candidate(&no_composer, &h).is_none());
    }

    #[test]
    fn dispatch_blocker_reason_detects_codex_clean_exit_restart_prompt() {
        let h = HarnessConfig::codex();
        let output = "\
Press Enter to restart, or 'q' to exit.
";
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("clean-exit restart prompt")
        );
    }

    #[test]
    fn has_busy_cue_detects_active_permission_prompt() {
        let h = HarnessConfig::claude();
        let output = r#"
  ⎿  Running…

────────────────────────────────────────────────────────
 Bash command

   tmux capture-pane -t %73 -p
   Capture pane content

 Do you want to proceed?
   [1] Yes
 ❯ [2] Yes, and don't ask again for: tmux capture-pane:*
   [3] No

 Esc to cancel · ctrl+e to explain
"#;
        assert!(h.has_busy_cue(output));
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("active permission prompt")
        );
    }

    #[test]
    fn dispatch_blocker_reason_detects_opencode_permission_prompt() {
        let h = HarnessConfig::opencode();
        let output = r#"
   ⠙[[[Dd ~/work/btakita/corky/pyproject.toml
┃                                                                                                                       ┃  △ Permission required
┃    ← Access external directory ~/work/btakita/corky/.github/workflows                                                 ┃
┃  Patterns                                                                                                             ┃
┃  - /home/brian/work/btakita/corky/.github/workflows/*                                                                 ┃
┃                                                                                                                       ┃   Allow once   Allow always   Reject                                 ctrl+f fullscreen  ⇆ select  enter confirm
┃
"#;
        assert_eq!(
            h.dispatch_blocker_reason(output).as_deref(),
            Some("active permission prompt")
        );
        assert_eq!(
            h.protected_prompt_input_reason(output).as_deref(),
            Some("active permission prompt")
        );
    }

    #[test]
    fn is_prompt_line_rejects_non_prompt() {
        let h = HarnessConfig::claude();
        assert!(!h.is_prompt_line("Starting claude..."));
        assert!(!h.is_prompt_line(""));
        assert!(!h.is_prompt_line("  "));
        assert!(!h.is_prompt_line("## User"));
    }

    #[test]
    fn is_agent_process_name_claude() {
        let h = HarnessConfig::claude();
        assert!(h.is_agent_process_name("claude"));
        assert!(h.is_agent_process_name("node"));
        assert!(h.is_agent_process_name("agent-doc"));
        assert!(h.is_agent_process_name(""));
        assert!(!h.is_agent_process_name("vim"));
        assert!(!h.is_agent_process_name("codex"));
    }

    #[test]
    fn is_agent_process_name_codex() {
        let h = HarnessConfig::codex();
        assert!(h.is_agent_process_name("codex"));
        assert!(h.is_agent_process_name("node"));
        assert!(h.is_agent_process_name("agent-doc"));
        assert!(!h.is_agent_process_name("claude"));
    }

    #[test]
    fn is_agent_process_name_opencode() {
        let h = HarnessConfig::opencode();
        assert!(h.is_agent_process_name("opencode"));
        assert!(h.is_agent_process_name("bun"));
        assert!(h.is_agent_process_name("node"));
        assert!(h.is_agent_process_name("agent-doc"));
        assert!(!h.is_agent_process_name("claude"));
        assert!(!h.is_agent_process_name("codex"));
    }

    #[test]
    fn cmdline_is_agent_claude() {
        let h = HarnessConfig::claude();
        assert!(h.cmdline_is_agent("claude -p --output-format stream-json"));
        assert!(h.cmdline_is_agent("agent-doc start plan.md"));
        assert!(!h.cmdline_is_agent("vim plan.md"));
    }

    #[test]
    fn cmdline_is_agent_codex() {
        let h = HarnessConfig::codex();
        assert!(h.cmdline_is_agent("codex exec --json"));
        assert!(h.cmdline_is_agent("agent-doc start plan.md"));
        assert!(!h.cmdline_is_agent("claude -p"));
    }

    #[test]
    fn cmdline_is_agent_opencode() {
        let h = HarnessConfig::opencode();
        assert!(h.cmdline_is_agent("opencode --model zai/glm-5"));
        assert!(h.cmdline_is_agent("agent-doc start plan.md"));
        assert!(!h.cmdline_is_agent("codex exec --json"));
    }

    // --- Multi-harness isolation tests ---

    #[test]
    fn harness_isolation_no_shared_binary() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        assert_ne!(claude.binary, codex.binary);
        assert_ne!(claude.binary, opencode.binary);
        assert_ne!(codex.binary, opencode.binary);
    }

    #[test]
    fn harness_isolation_no_shared_tmux_session() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        assert_ne!(claude.tmux_session_fallback, codex.tmux_session_fallback);
        assert_ne!(claude.tmux_session_fallback, opencode.tmux_session_fallback);
        assert_ne!(codex.tmux_session_fallback, opencode.tmux_session_fallback);
    }

    #[test]
    fn harness_isolation_env_remove_disjoint() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        for var in &claude.env_remove {
            assert!(
                !codex.env_remove.contains(var),
                "env_remove overlap: {var} in both claude and codex"
            );
        }
        for var in &codex.env_remove {
            assert!(
                !claude.env_remove.contains(var),
                "env_remove overlap: {var} in both codex and claude"
            );
        }
        for var in &opencode.env_remove {
            assert!(
                !claude.env_remove.contains(var) && !codex.env_remove.contains(var),
                "env_remove overlap: {var} in opencode and another harness"
            );
        }
    }

    #[test]
    fn harness_isolation_process_names_no_cross_claim() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        assert!(
            claude.is_agent_process_name("claude"),
            "claude harness should claim 'claude'"
        );
        assert!(
            !claude.is_agent_process_name("codex"),
            "claude harness must not claim 'codex'"
        );
        assert!(
            codex.is_agent_process_name("codex"),
            "codex harness should claim 'codex'"
        );
        assert!(
            !codex.is_agent_process_name("claude"),
            "codex harness must not claim 'claude'"
        );
        assert!(
            opencode.is_agent_process_name("opencode"),
            "opencode harness should claim 'opencode'"
        );
        assert!(
            !opencode.is_agent_process_name("claude") && !opencode.is_agent_process_name("codex"),
            "opencode harness must not claim claude/codex"
        );
    }

    #[test]
    fn harness_isolation_shared_agent_doc_process() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        assert!(claude.is_agent_process_name("agent-doc"));
        assert!(codex.is_agent_process_name("agent-doc"));
        assert!(opencode.is_agent_process_name("agent-doc"));
    }

    #[test]
    fn harness_isolation_trigger_commands_both_route_file() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        let claude_cmd = claude.trigger_command("tasks/bugs.md");
        let codex_cmd = codex.trigger_command("tasks/bugs.md");
        let opencode_cmd = opencode.trigger_command("tasks/bugs.md");
        assert_eq!(claude_cmd, "/agent-doc tasks/bugs.md");
        assert_eq!(codex_cmd, "agent-doc tasks/bugs.md");
        assert_eq!(opencode_cmd, "/agent-doc tasks/bugs.md");
    }

    #[test]
    fn plain_trigger_override_uses_bare_agent_doc_reopen_for_route() {
        let mut claude = HarnessConfig::claude();
        claude.apply_plain_trigger_override();
        assert_eq!(claude.trigger_command("test.md"), "agent-doc test.md");

        let mut opencode = HarnessConfig::opencode();
        opencode.apply_plain_trigger_override();
        assert_eq!(opencode.trigger_command("test.md"), "agent-doc test.md");
    }

    #[test]
    fn protected_prompt_draft_preview_redacts_and_bounds_latest_draft() {
        let harness = HarnessConfig::codex();
        let draft = format!(
            "Implement feature using OPENAI_API_KEY=sk-proj-{} and then {}",
            "a".repeat(32),
            "continue ".repeat(40)
        );
        let content = format!(
            "\
history
› {}
gpt-5.5 xhigh · ~/work/btakita/agent-loop · Context 0% used
",
            draft
        );

        let preview = protected_prompt_draft_preview(&harness, &content).unwrap();

        assert!(preview.starts_with("› Implement feature"), "{preview}");
        assert!(
            preview.contains("OPENAI_API_KEY=[REDACTED]"),
            "preview must redact secrets before surfacing draft text: {preview}"
        );
        assert!(
            !preview.contains("sk-proj-"),
            "raw secret must not leak into route diagnostics: {preview}"
        );
        assert!(preview.ends_with("..."), "{preview}");
        assert!(
            preview.chars().count() <= 163,
            "preview should be bounded plus ellipsis: {preview}"
        );
    }

    #[test]
    fn pane_idle_dispatch_ready_distinguishes_non_dispatch_from_fast_submit() {
        let h = HarnessConfig::claude();
        assert!(
            pane_idle_dispatch_ready("prior output\n\n❯\n", &h),
            "empty composer at an idle prompt is a non-dispatch"
        );
        assert!(
            !pane_idle_dispatch_ready("❯ agent-doc tasks/x.md\n", &h),
            "a drafted trigger in the composer is not idle"
        );
        assert!(
            !pane_idle_dispatch_ready("Working… (esc to interrupt)\n", &h),
            "a processing pane is not idle"
        );
    }

    #[test]
    fn harness_isolation_restart_behavior_types_differ() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let base = vec!["--flag".to_string()];
        let claude_args = claude.restart_args(&base).unwrap();
        let codex_args = codex.restart_args(&base).unwrap();
        assert!(
            claude_args.contains(&"--flag".to_string()),
            "claude appends to base"
        );
        assert!(
            codex_args.contains(&"--flag".to_string()),
            "codex preserves base args across resume"
        );
        assert_eq!(
            codex_args[..2],
            ["resume".to_string(), "--last".to_string()],
            "codex restart still prefixes resume mode"
        );
        assert_eq!(claude.clean_exit_behavior, CleanExitBehavior::PromptUser);
        assert_eq!(
            codex.clean_exit_behavior,
            CleanExitBehavior::RestartContinue
        );
    }

    #[test]
    fn harness_isolation_cmdline_cross_rejection() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        assert!(claude.cmdline_is_agent("claude -p --output-format stream-json"));
        assert!(!claude.cmdline_is_agent("codex exec --json"));
        assert!(codex.cmdline_is_agent("codex exec --json"));
        assert!(!codex.cmdline_is_agent("claude -p --output-format stream-json"));
    }

    #[test]
    fn multi_harness_from_context_independent_resolution() {
        let fm_claude = Frontmatter {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let fm_codex = Frontmatter {
            agent: Some("codex".into()),
            ..Default::default()
        };
        let fm_opencode = Frontmatter {
            agent: Some("opencode".into()),
            ..Default::default()
        };
        let config = Config::default();
        let h1 = HarnessConfig::from_context(&fm_claude, &config);
        let h2 = HarnessConfig::from_context(&fm_codex, &config);
        let h3 = HarnessConfig::from_context(&fm_opencode, &config);
        assert_eq!(h1.binary, "claude");
        assert_eq!(h2.binary, "codex");
        assert_eq!(h3.binary, "opencode");
        assert_ne!(h1.tmux_session_fallback, h2.tmux_session_fallback);
        assert_ne!(h2.tmux_session_fallback, h3.tmux_session_fallback);
    }

    #[test]
    fn multi_harness_config_default_overridden_by_frontmatter() {
        let fm_claude = Frontmatter {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let config = Config {
            default_agent: Some("codex".into()),
            ..Default::default()
        };
        let h = HarnessConfig::from_context(&fm_claude, &config);
        assert_eq!(
            h.binary, "claude",
            "frontmatter agent overrides config default_agent"
        );
    }

    #[test]
    fn multi_harness_prompt_pattern_overlap_is_intentional() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        let opencode = HarnessConfig::opencode();
        // Both share ❯ — that's fine, it just means both detect it
        assert!(claude.matches_prompt("❯"));
        assert!(codex.matches_prompt("❯"));
        assert!(!opencode.matches_prompt("❯"));
        // > is codex-only
        assert!(!claude.matches_prompt(">"));
        assert!(codex.matches_prompt(">"));
        assert!(opencode.matches_prompt(">"));
        // ⏵ is claude-only
        assert!(claude.matches_prompt("⏵"));
        assert!(!codex.matches_prompt("⏵"));
        assert!(!opencode.matches_prompt("⏵"));
    }

    #[test]
    fn multi_harness_feature_flags_exclusive() {
        let claude = HarnessConfig::claude();
        let codex = HarnessConfig::codex();
        assert!(claude.supports_no_mcp);
        assert!(claude.supports_enable_tool_search);
        assert!(!codex.supports_no_mcp);
        assert!(!codex.supports_enable_tool_search);
    }

    /// `--resume <ID>` must produce each harness's own id-addressed shape:
    /// Claude takes a trailing flag, Codex takes a leading subcommand argument.
    /// Getting this backwards launches a harness that ignores the id and starts
    /// a fresh conversation, which is silent context loss.
    #[test]
    fn resume_id_uses_each_harness_own_arg_shape() {
        let mut claude_args = vec!["--model".to_string(), "opus".to_string()];
        assert_eq!(
            apply_resume_launch_args(
                &HarnessConfig::claude(),
                &mut claude_args,
                Some(&ResumeRequest::Id("conv-42".into())),
            ),
            None
        );
        assert_eq!(claude_args, ["--model", "opus", "--resume", "conv-42"]);

        let mut codex_args = vec!["--model".to_string(), "gpt-5".to_string()];
        assert_eq!(
            apply_resume_launch_args(
                &HarnessConfig::codex(),
                &mut codex_args,
                Some(&ResumeRequest::Id("conv-42".into())),
            ),
            None
        );
        assert_eq!(codex_args, ["resume", "conv-42", "--model", "gpt-5"]);
    }

    #[test]
    fn exact_codex_resume_uses_bound_id_and_resume_compatible_args() {
        let fresh = vec![
            "-s".to_string(),
            "danger-full-access".to_string(),
            "--add-dir".to_string(),
            "/tmp/orchard".to_string(),
            "--model".to_string(),
            "gpt-5".to_string(),
        ];

        let args = HarnessConfig::codex()
            .exact_resume_args(&fresh, "thread-orchard")
            .unwrap()
            .unwrap();

        assert_eq!(
            args,
            [
                "resume",
                "thread-orchard",
                "-c",
                "sandbox_mode=\"danger-full-access\"",
                "--model",
                "gpt-5",
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--last"));
    }

    /// `#resumenocontinue`: agent-doc must NEVER emit a continue-latest flag.
    /// `claude --continue` resolves to whatever ran most recently in the
    /// directory, which need not be this document's conversation — that is how a
    /// resume hijacks an unrelated session. An unknown id starts FRESH and
    /// reports why.
    #[test]
    fn unknown_resume_id_starts_fresh_and_never_continues_latest() {
        for harness in [
            HarnessConfig::claude(),
            HarnessConfig::codex(),
            HarnessConfig::opencode(),
        ] {
            let mut args = vec!["--model".to_string(), "opus".to_string()];
            let degrade =
                apply_resume_launch_args(&harness, &mut args, Some(&ResumeRequest::Latest));
            assert_eq!(
                degrade,
                Some(ResumeDegrade::NoRecordedId),
                "{} must report why it could not resume",
                harness.binary
            );
            assert_eq!(
                args,
                ["--model", "opus"],
                "{} must add NO resume args when the id is unknown",
                harness.binary
            );
            for banned in ["--continue", "-c", "--last", "resume"] {
                assert!(
                    !args.iter().any(|arg| arg == banned),
                    "{} must never fall back to continue-latest ({banned})",
                    harness.binary
                );
            }
        }
    }

    /// A harness with no verified id-addressed resume must start fresh and say
    /// so — not guess a flag, and not silently continue-latest.
    #[test]
    fn unsupported_resume_harness_starts_fresh_and_reports() {
        let mut args: Vec<String> = Vec::new();
        assert_eq!(
            apply_resume_launch_args(
                &HarnessConfig::opencode(),
                &mut args,
                Some(&ResumeRequest::Id("conv-42".into())),
            ),
            Some(ResumeDegrade::HarnessUnsupported)
        );
        assert!(
            args.is_empty(),
            "an unsupported resume must add no args at all: {args:?}"
        );
    }

    /// No `--resume` at all must not touch the launch args.
    #[test]
    fn absent_resume_leaves_args_untouched() {
        let mut args = vec!["--model".to_string(), "opus".to_string()];
        assert_eq!(
            apply_resume_launch_args(&HarnessConfig::claude(), &mut args, None),
            None
        );
        assert_eq!(args, ["--model", "opus"]);
    }

    /// Operator-supplied args win. If `claude_args`/`agent_args` already carries
    /// the resume flag or subcommand, adding a second one would either duplicate
    /// the flag or contradict the operator's explicit id.
    #[test]
    fn resume_does_not_duplicate_operator_supplied_args() {
        let mut claude_args = vec!["--resume".to_string(), "operator-id".to_string()];
        apply_resume_launch_args(
            &HarnessConfig::claude(),
            &mut claude_args,
            Some(&ResumeRequest::Id("conv-42".into())),
        );
        assert_eq!(claude_args, ["--resume", "operator-id"]);

        let mut codex_args = vec!["resume".to_string(), "operator-id".to_string()];
        apply_resume_launch_args(
            &HarnessConfig::codex(),
            &mut codex_args,
            Some(&ResumeRequest::Id("conv-42".into())),
        );
        assert_eq!(codex_args, ["resume", "operator-id"]);
    }

    /// Bare `--resume` is a LOOKUP of the document's own recorded id, never
    /// "continue whatever ran last". With no recorded id it resolves to nothing.
    #[test]
    fn bare_resume_resolves_only_to_the_documents_own_recorded_id() {
        assert_eq!(
            resolve_resume_request(Some(&ResumeRequest::Latest), Some("doc-conv-7")),
            Some(ResumeRequest::Id("doc-conv-7".into()))
        );
        assert_eq!(
            resolve_resume_request(Some(&ResumeRequest::Latest), None),
            None,
            "no recorded id must resolve to no resume, not to continue-latest"
        );
        assert_eq!(
            resolve_resume_request(Some(&ResumeRequest::Latest), Some("   ")),
            None,
            "blank frontmatter is not an id"
        );
    }

    /// An explicit id always wins over frontmatter, and no `--resume` stays None.
    #[test]
    fn explicit_resume_id_overrides_frontmatter() {
        assert_eq!(
            resolve_resume_request(Some(&ResumeRequest::Id("cli-id".into())), Some("fm-id")),
            Some(ResumeRequest::Id("cli-id".into()))
        );
        assert_eq!(resolve_resume_request(None, Some("fm-id")), None);
    }

    /// `#resumeclaim`: a conversation belongs to ONE document. A stale or
    /// copy-pasted `resume:` pointing at another document's conversation must
    /// lose — two documents resuming one id interleave their turns into it.
    #[test]
    fn resume_id_claimed_by_another_document_is_overridden_with_a_warning() {
        let outcome = resolve_resume_claim(
            "tasks/mine.md",
            Some(&ResumeRequest::Id("conv-42".into())),
            Some("tasks/theirs.md"),
        );
        assert_eq!(
            outcome,
            ResumeClaimOutcome::ConflictOverridden {
                id: "conv-42".into(),
                owner: "tasks/theirs.md".into(),
            }
        );
        let warning = outcome.warning().expect("a conflict must warn");
        assert!(
            warning.contains("conv-42"),
            "warning must name the id: {warning}"
        );
        assert!(
            warning.contains("tasks/theirs.md"),
            "warning must name the owner so the operator can act: {warning}"
        );
        // The override must start FRESH, never continue-latest — that would be
        // the same hijack arrived at from the other direction.
        assert_eq!(
            outcome.effective_request(Some(ResumeRequest::Id("conv-42".into()))),
            None
        );
    }

    /// A document always owns its own id, and an unclaimed id is free.
    #[test]
    fn resume_claim_allows_the_owning_document_and_unclaimed_ids() {
        let requested = ResumeRequest::Id("conv-42".into());
        for owner in [Some("tasks/mine.md"), None] {
            let outcome = resolve_resume_claim("tasks/mine.md", Some(&requested), owner);
            assert_eq!(outcome, ResumeClaimOutcome::Owned, "owner={owner:?}");
            assert!(outcome.warning().is_none());
            assert_eq!(
                outcome.effective_request(Some(requested.clone())),
                Some(requested.clone())
            );
        }
    }

    /// The encoding is literal character substitution: BOTH `/` and `.` become
    /// `-`, so a dotfile directory yields a doubled dash that is a real `/.`, not
    /// a separator. Getting this wrong points the existence check at a directory
    /// that does not exist, and every resume silently degrades to fresh.
    #[test]
    fn claude_project_dir_name_replaces_slashes_and_dots() {
        assert_eq!(
            claude_project_dir_name("/home/brian/work/btakita/agent-loop"),
            "-home-brian-work-btakita-agent-loop"
        );
        assert_eq!(
            claude_project_dir_name("/home/brian/.claude-mem/observer-sessions"),
            "-home-brian--claude-mem-observer-sessions"
        );
    }

    #[test]
    fn session_transcript_dir_resolves_only_for_verified_layouts() {
        let home = std::path::Path::new("/home/u");
        assert_eq!(
            session_transcript_dir(&SessionTranscriptLayout::ClaudeProjects, home, "/w/proj"),
            Some(std::path::PathBuf::from("/home/u/.claude/projects/-w-proj"))
        );
        assert_eq!(
            session_transcript_dir(&SessionTranscriptLayout::Unsupported, home, "/w/proj"),
            None,
            "an unverified layout must never produce a guessed path"
        );
    }

    /// `#resumestale`: an unverified layout must never assert MISSING — that is
    /// still a guess, just phrased as a negative instead of a positive one, and
    /// would degrade a possibly-good resume to fresh on no evidence at all.
    #[test]
    fn transcript_existence_is_unknown_for_unverified_layouts() {
        assert_eq!(resume_id_transcript_exists(None, "any-id"), None);
    }

    #[test]
    fn transcript_existence_checks_the_real_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("present.jsonl"), b"{}").unwrap();
        assert_eq!(
            resume_id_transcript_exists(Some(dir.path()), "present"),
            Some(true)
        );
        assert_eq!(
            resume_id_transcript_exists(Some(dir.path()), "absent"),
            Some(false)
        );
    }

    /// `#resumecapture`: agent-doc mints the conversation id and tells the
    /// harness to use it, so the document knows its own id deterministically at
    /// launch. The discarded alternative — discovering the id afterwards from the
    /// harness's transcript directory — races whenever two sessions start close
    /// together in one project, and adopting the wrong transcript resumes someone
    /// else's conversation.
    #[test]
    fn session_id_is_assigned_at_launch_for_harnesses_that_accept_one() {
        let mut args = vec!["--model".to_string(), "opus".to_string()];
        assert_eq!(
            apply_session_id_assignment(&HarnessConfig::claude(), &mut args, "new-uuid"),
            Some("new-uuid".to_string())
        );
        assert_eq!(args, ["--model", "opus", "--session-id", "new-uuid"]);
    }

    /// An unverified harness must not be handed a guessed flag: one it rejects
    /// fails the launch, one it ignores records an id pointing at nothing.
    #[test]
    fn session_id_assignment_is_skipped_for_unverified_harnesses() {
        for harness in [HarnessConfig::codex(), HarnessConfig::opencode()] {
            let mut args: Vec<String> = Vec::new();
            assert_eq!(
                apply_session_id_assignment(&harness, &mut args, "new-uuid"),
                None,
                "{} must not receive a guessed id flag",
                harness.binary
            );
            assert!(args.is_empty(), "{} args must be untouched", harness.binary);
        }
    }

    /// `--session-id` starts a NEW conversation and `--resume` continues an
    /// existing one. Passing both is contradictory, and would either fail the
    /// launch or silently abandon the conversation being resumed.
    #[test]
    fn session_id_is_not_assigned_when_resuming() {
        let mut args = vec!["--resume".to_string(), "existing-conv".to_string()];
        assert_eq!(
            apply_session_id_assignment(&HarnessConfig::claude(), &mut args, "new-uuid"),
            None
        );
        assert_eq!(args, ["--resume", "existing-conv"]);
        assert!(!args.iter().any(|a| a == "--session-id"));
    }

    /// The supervisor's reusable fresh launch args carry the id minted for that
    /// fresh conversation. Exact resume owns the next launch identity and must
    /// remove both split and joined forms before appending `--resume`.
    #[test]
    fn exact_claude_resume_removes_fresh_session_id_assignment() {
        for fresh in [
            vec![
                "--model".to_string(),
                "opus".to_string(),
                "--session-id".to_string(),
                "fresh-uuid".to_string(),
            ],
            vec![
                "--model".to_string(),
                "opus".to_string(),
                "--session-id=fresh-uuid".to_string(),
            ],
        ] {
            let args = HarnessConfig::claude()
                .exact_resume_args(&fresh, "existing-uuid")
                .unwrap()
                .unwrap();
            assert_eq!(
                args,
                ["--model", "opus", "--resume", "existing-uuid"],
                "exact resume must contain one conversation selector"
            );
        }
    }

    /// An operator-supplied `--session-id` wins, like every other launch arg.
    #[test]
    fn session_id_assignment_defers_to_operator_supplied_flag() {
        let mut args = vec!["--session-id".to_string(), "operator-uuid".to_string()];
        assert_eq!(
            apply_session_id_assignment(&HarnessConfig::claude(), &mut args, "new-uuid"),
            None
        );
        assert_eq!(args, ["--session-id", "operator-uuid"]);
    }

    /// `#restartbusyquit`: a mid-turn harness ignores `C-d` outright, so a quit
    /// plan that does not interrupt first can only ever time out. Observed on a
    /// live restart: 10s of `Escape`,`C-d` against a busy pane did nothing.
    #[test]
    fn busy_quit_plan_interrupts_before_quitting() {
        for harness in ["claude", "codex", "opencode"] {
            let busy = operator_quit_key_plan_for_state(harness, true);
            let idle = operator_quit_key_plan_for_state(harness, false);
            assert_eq!(
                idle,
                operator_quit_key_plan(harness),
                "{harness} idle plan must be the plain quit plan"
            );
            assert_eq!(
                busy.last(),
                Some(&"C-d"),
                "{harness} busy plan must still end by quitting"
            );
            assert!(
                busy.len() > idle.len(),
                "{harness} busy plan must add interrupt keys, got {busy:?}"
            );
            let interrupt =
                agent_doc_turn_executor_tmux::context_clear::operator_interrupt_key_plan(
                    harness, false,
                );
            assert!(
                busy.starts_with(&interrupt),
                "{harness} busy plan must lead with the real interrupt plan {interrupt:?}, got {busy:?}"
            );
        }
    }

    /// The busy plan must compose the shared interrupt plan, not restate it, so
    /// the Codex `C-g`-opens-the-editor rule cannot drift between the paths.
    #[test]
    fn busy_quit_plan_never_sends_ctrl_g_to_a_codex_composer() {
        assert!(
            !operator_quit_key_plan_for_state("codex", true).contains(&"C-g"),
            "C-g opens the external editor in the Codex composer"
        );
    }

    /// `#restartlivepane`: `C-d` only quits from an EMPTY composer    /// `#restartlivepane`: `C-d` only quits from an EMPTY composer — with draft
    /// text it deletes forward and the pane never exits, stranding a restart
    /// half-done. Every plan must clear the composer first.
    #[test]
    fn operator_quit_key_plan_always_clears_the_composer_before_ctrl_d() {
        for harness in ["claude", "codex", "opencode", "unknown"] {
            let plan = operator_quit_key_plan(harness);
            assert_eq!(
                plan.last(),
                Some(&"C-d"),
                "{harness} quit plan must end by quitting"
            );
            assert_eq!(
                plan.first(),
                Some(&"Escape"),
                "{harness} quit plan must clear the composer before C-d"
            );
        }
        assert_eq!(
            operator_quit_key_plan("opencode"),
            vec!["Escape", "Escape", "C-d"]
        );
    }

    #[test]
    fn context_clear_command_uses_new_for_opencode_only() {
        assert_eq!(HarnessConfig::claude().context_clear_command(), "/clear");
        assert_eq!(HarnessConfig::codex().context_clear_command(), "/clear");
        assert_eq!(HarnessConfig::opencode().context_clear_command(), "/new");
    }

    #[test]
    fn opencode_help_screen_detected() {
        let h = HarnessConfig::opencode();
        let help_output = "\
opencode [project]           start opencode tui                                          [default]
opencode attach <url>        attach to a running opencode server
opencode run [message..]     run opencode with a message
opencode debug               debugging and troubleshooting tools
opencode providers           manage AI providers and credentials                   [aliases: auth]
";
        assert!(h.is_help_screen_output(help_output));
    }

    #[test]
    fn opencode_help_screen_with_ansi_detected() {
        let h = HarnessConfig::opencode();
        let help_output = "\
\x1b[1mopencode\x1b[0m [project]           start opencode tui
\x1b[1mopencode\x1b[0m run [message..]     run opencode with a message
\x1b[1mopencode\x1b[0m debug               debugging and troubleshooting tools
";
        assert!(h.is_help_screen_output(help_output));
    }

    #[test]
    fn opencode_help_screen_rejects_normal_output() {
        let h = HarnessConfig::opencode();
        assert!(!h.is_help_screen_output("opencode is running\n>"));
        assert!(!h.is_help_screen_output("some output\nmore output\n>"));
        assert!(!h.is_help_screen_output(""));
    }

    #[test]
    fn opencode_help_screen_dispatch_blocker() {
        let h = HarnessConfig::opencode();
        let help_output = "\
opencode [project]           start opencode tui
opencode run [message..]     run opencode with a message
opencode debug               debugging and troubleshooting tools
";
        assert_eq!(
            h.dispatch_blocker_reason(help_output),
            Some("help/usage screen detected".to_string())
        );
    }

    #[test]
    fn claude_help_screen_not_detected() {
        let h = HarnessConfig::claude();
        let help_output =
            "opencode [project]           start opencode tui\nopencode run\nopencode debug\n";
        assert!(!h.is_help_screen_output(help_output));
    }

    #[test]
    fn opencode_context_bar_line_recognized() {
        assert!(is_opencode_context_bar_line("⬝⬝⬝⬝⬝⬝⬝⬝"));
        assert!(is_opencode_context_bar_line("  ⬝⬝⬝⬝  "));
        assert!(!is_opencode_context_bar_line("⬝⬝⬝ some text"));
        assert!(!is_opencode_context_bar_line(""));
    }

    #[test]
    fn opencode_idle_keybinding_hint_line_recognized() {
        assert!(is_opencode_idle_keybinding_hint_line(
            "esc interrupt  ctrl+p commands  OpenCode 1.15.13"
        ));
        assert!(is_opencode_idle_keybinding_hint_line("esc interrupt"));
        assert!(!is_opencode_idle_keybinding_hint_line("esc to interrupt"));
        assert!(!is_opencode_idle_keybinding_hint_line(
            "Working (14s - esc to interrupt)"
        ));
    }

    #[test]
    fn opencode_idle_chrome_line_with_context_bar() {
        assert!(is_opencode_idle_chrome_line("⬝⬝⬝⬝⬝⬝⬝⬝"));
        assert!(is_opencode_idle_chrome_line(
            "esc interrupt  ctrl+p commands  OpenCode 1.15.13"
        ));
    }

    #[test]
    fn opencode_bottom_idle_chrome_with_context_bar_and_scrollback() {
        let h = HarnessConfig::opencode();
        let output = "\
Thought: checking files
Click to expand
  ~/work/btakita/agent-loop:main                                        1.15.13
⬝⬝⬝⬝⬝⬝⬝⬝  esc interrupt  ctrl+p commands  OpenCode 1.15.13
";
        assert!(h.is_bottom_idle_chrome(output, 12));
        assert!(!h.is_idle_chrome_only_output(output));
    }
}
