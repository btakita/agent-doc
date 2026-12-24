//! Codex hook state-ledger persistence.

pub mod codex_code_mode_host;

use agent_doc_model_tier::context_transcript_io::{
    latest_codex_transcript, transcript_context_pct,
};
use agent_doc_model_tier::context_usage::{Harness, clear_decision};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Resolve the nearest agent-doc project root for `path`.
pub fn project_root_for(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    agent_doc_project_root_io::project_root_containing(&canonical)
}

/// Roots that should receive Codex hook state for `path`.
///
/// The nearest `.agent-doc` root is always first. When the path lives inside a
/// git worktree whose root also has `.agent-doc`, that git root is included as a
/// second state location so hooks remain visible from both nested and workspace
/// scopes.
pub fn project_roots_for(path: &Path) -> Vec<PathBuf> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let Some(nearest_root) = project_root_for(&canonical) else {
        return Vec::new();
    };
    let mut roots = vec![nearest_root.clone()];
    let Some(git_root) = find_git_root(&canonical) else {
        return roots;
    };
    if !nearest_root.starts_with(&git_root) {
        return roots;
    }
    if git_root.join(".agent-doc").is_dir() {
        push_unique_root(&mut roots, git_root);
    }
    roots
}

/// Roots that should be consulted or updated for a hook payload with a cwd and
/// optional document target.
pub fn tracking_roots(cwd: &Path, doc_path: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = project_roots_for(cwd);
    if let Some(doc_path) = doc_path {
        for root in project_roots_for(doc_path) {
            push_unique_root(&mut roots, root);
        }
    }
    roots
}

/// Append `root` once, preserving first-seen order.
pub fn push_unique_root(roots: &mut Vec<PathBuf>, root: PathBuf) {
    if !roots.iter().any(|existing| existing == &root) {
        roots.push(root);
    }
}

fn find_git_root(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut current = if canonical.is_file() {
        canonical.parent()
    } else {
        Some(canonical.as_path())
    };
    while let Some(path) = current {
        if path.join(".git").exists() {
            return Some(path.to_path_buf());
        }
        current = path.parent();
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionState {
    pub session_id: String,
    #[serde(default)]
    pub identity_origin: SessionIdentityOrigin,
    /// Harness whose `UserPromptSubmit` hook recorded this binding.
    ///
    /// Claude Code and Codex share this ledger, and both
    /// supply a `session_id`, but only a Codex thread id may ever reach
    /// `codex resume <id>`. `None` is a row written before the tag existed (or
    /// an external prompt); readers that launch a harness must treat it as
    /// unproven rather than as the caller's harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HookHarness>,
    pub doc_path: String,
    pub last_turn_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_queue_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_clear_at: Option<u64>,
    /// Cycle authority observed when `last_prompt` entered this exact Codex
    /// thread binding. A later terminal transition of the same cycle proves
    /// that the prompt's response already crossed the closeout boundary;
    /// observing an already-terminal cycle means the prompt is newer and must
    /// start another cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt_cycle: Option<PromptCycleObservation>,
    /// Receipt for this exact harness prompt, not authority over document work.
    /// None preserves legacy/non-trigger behavior; false fences refused admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_admitted: Option<bool>,
    /// First lines of the hook refusal for this prompt. Cleared when admission
    /// succeeds. Absent on rows written before the field existed (`#gh589`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_refusal_reason: Option<String>,
    /// `Some(true)` when the admitted contract reported `no_changes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_no_changes: Option<bool>,
    pub updated_at: u64,
}

/// Harness that delivered a `UserPromptSubmit` hook payload.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookHarness {
    Claude,
    Codex,
}

impl HookHarness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// Control prompts are keyed by document session, not by a Codex thread.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionIdentityOrigin {
    #[default]
    Legacy,
    HarnessHook,
    ExternalPrompt,
}

impl SessionState {
    /// Whether a Codex resume may consider this row.
    pub fn recorded_by_codex_or_legacy(&self) -> bool {
        matches!(self.harness, None | Some(HookHarness::Codex))
    }

    fn has_harness_identity(&self) -> bool {
        match self.identity_origin {
            SessionIdentityOrigin::HarnessHook => true,
            SessionIdentityOrigin::ExternalPrompt => false,
            // Before provenance was recorded, external /clear and /new rows
            // had no turn ID. Keep parked legacy bindings and real hook turns.
            SessionIdentityOrigin::Legacy => {
                !self.last_turn_id.is_empty() || !prompt_requests_clear(&self.last_prompt)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptCycleObservation {
    pub cycle_id: String,
    pub was_open: bool,
}

fn prompt_cycle_observation(file: &Path) -> Result<Option<PromptCycleObservation>> {
    Ok(
        agent_doc_cycle_state_io::load(file)?.map(|cycle| PromptCycleObservation {
            was_open: cycle.is_open(),
            cycle_id: cycle.cycle_id,
        }),
    )
}

/// Whether the exact Codex turn still owes a document writeback.
///
/// A clean agent-doc closeout parks the document binding instead of deleting
/// it, so a later ordinary prompt in the same Codex thread remains bound to the
/// session document. Only the prompt submitted for the exact Stop turn can
/// create debt; stale turns and harness-control prompts are inert.
pub fn prompt_writeback_debt<'a>(state: &'a SessionState, turn_id: &str) -> Option<&'a str> {
    if state.last_turn_id != turn_id {
        return None;
    }
    let prompt = state.last_prompt.trim();
    if prompt.is_empty()
        || prompt_requests_clear(prompt)
        || agent_doc_prompt_contract::harness_prompt::agent_doc_invocation_file_from_text(prompt)
            .is_some()
    {
        return None;
    }
    Some(prompt)
}

/// Preserve the exact-thread document binding after a clean closeout while
/// clearing all turn-scoped continuation debt.
pub fn parked_session_state(state: &SessionState, updated_at: u64) -> SessionState {
    SessionState {
        session_id: state.session_id.clone(),
        identity_origin: state.identity_origin,
        harness: state.harness,
        doc_path: state.doc_path.clone(),
        last_turn_id: String::new(),
        last_prompt: String::new(),
        last_auto_queue_head: None,
        last_context_clear_at: state.last_context_clear_at,
        last_prompt_cycle: None,
        preflight_admitted: None,
        preflight_refusal_reason: None,
        preflight_no_changes: None,
        updated_at,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSessionState {
    pub session_id: String,
    pub doc_path: String,
    pub last_turn_id: String,
    pub last_prompt: String,
    pub updated_at: u64,
}

const CODEX_HOOK_SESSION_PREFIX: &str = "codex_hook_session:";

fn session_state_key(session_id: &str) -> String {
    format!(
        "{CODEX_HOOK_SESSION_PREFIX}{}",
        agent_doc_hash::content_hash(session_id)
    )
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserPromptSubmitInput {
    pub session_id: String,
    /// Codex supplies a per-turn id; Claude Code does not. Session binding and
    /// Claude's continuation Stop guard only require the exact session id, so
    /// an absent turn id is a valid empty value for that harness.
    #[serde(default)]
    pub turn_id: String,
    pub cwd: String,
    pub prompt: String,
}

/// An exact repeated Codex trigger that may keep using its already-admitted cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SameTurnAdmittedInvocation {
    pub doc_path: PathBuf,
    pub cycle_id: String,
    pub kind: SameTurnRepeatKind,
}

/// Where the admitted turn's document cycle stood when Codex steered the
/// exact same trigger back into that turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameTurnRepeatKind {
    /// The turn's cycle is still `preflight_started` with nothing captured:
    /// the repeat re-enters the same response cycle.
    OpenPreflight,
    /// The turn's own closeout is in flight (`response_captured` or
    /// `write_applied`). A fresh preflight would refuse against that cycle
    /// ("previous cycle is still `write_applied`") and the refusal receipt
    /// would fence the Stop hook out of its queue continuation, stranding the
    /// operator's pending prompt (`#fixrunturn`). The repeat is coalesced
    /// instead: the turn keeps its admitted binding, finishes the closeout,
    /// and the Stop hook re-dispatches any pending prompt once it commits.
    CloseoutInFlight { phase: agent_doc_turn::CyclePhase },
}

impl SameTurnRepeatKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenPreflight => "same_turn_repeat",
            Self::CloseoutInFlight { .. } => "same_turn_repeat_closeout_in_flight",
        }
    }
}

/// Classify the document cycle an exact same-turn repeat lands on.
///
/// Pure so the shape boundary is unit-testable without a state store. Terminal
/// cycles return `None`: a fresh preflight admits a new cycle there, so the
/// ordinary admission path is already correct.
pub fn classify_same_turn_repeat(
    cycle: &agent_doc_cycle_state_io::CycleState,
) -> Option<SameTurnRepeatKind> {
    if !cycle.is_open() {
        return None;
    }
    if cycle.last_event == "preflight_started"
        && cycle.capture_id.is_none()
        && cycle.response_sha256.is_none()
    {
        return Some(SameTurnRepeatKind::OpenPreflight);
    }
    match cycle.phase {
        agent_doc_turn::CyclePhase::ResponseCaptured | agent_doc_turn::CyclePhase::WriteApplied => {
            Some(SameTurnRepeatKind::CloseoutInFlight { phase: cycle.phase })
        }
        _ => None,
    }
}

/// Return the existing admission only when Codex repeats the exact trigger in
/// the exact turn that already owns the document's still-open cycle — either
/// still uncaptured, or with its own closeout in flight.
///
/// Codex can steer another user message into an active turn. Re-running
/// preflight for that message makes the cycle look like a competing fresh turn
/// and fails closed against its own open state. The durable admission receipt
/// plus exact session/turn/prompt/document identity is the continuation edge:
/// anything less specific remains on normal admission.
///
/// `#fixrunturn` (infra.md, 2026-10-12): Run Agent Doc typed the trigger into a
/// busy Codex pane; Codex steered it into the turn while that turn's own
/// finalize had cycle `write_applied`. The fresh preflight refused, the refusal
/// receipt replaced the admitted binding, and the Stop hook then retired the
/// binding without its queue continuation — the operator's queued prompt was
/// never answered. [`SameTurnRepeatKind::CloseoutInFlight`] keeps the binding.
pub fn same_turn_admitted_invocation(
    input: &UserPromptSubmitInput,
) -> Result<Option<SameTurnAdmittedInvocation>> {
    if input.turn_id.trim().is_empty() {
        return Ok(None);
    }
    let cwd = PathBuf::from(&input.cwd);
    let Some(doc_path) = resolve_agent_doc_path(&input.prompt, &cwd) else {
        return Ok(None);
    };
    let roots = tracking_roots(&cwd, Some(&doc_path));
    let Some((_, state)) = load_state_any(&roots, &input.session_id)? else {
        return Ok(None);
    };
    let stored_doc = PathBuf::from(&state.doc_path);
    let stored_doc = stored_doc.canonicalize().unwrap_or(stored_doc);
    if !state.has_harness_identity()
        || state.last_turn_id != input.turn_id
        || state.last_prompt != input.prompt
        || state.preflight_admitted != Some(true)
        || stored_doc != doc_path
    {
        return Ok(None);
    }
    let Some(cycle) = agent_doc_cycle_state_io::load(&doc_path)? else {
        return Ok(None);
    };
    let Some(kind) = classify_same_turn_repeat(&cycle) else {
        return Ok(None);
    };
    Ok(Some(SameTurnAdmittedInvocation {
        doc_path,
        cycle_id: cycle.cycle_id,
        kind,
    }))
}

pub fn handle_user_prompt_submit() -> Result<()> {
    let payload = match read_stdin_payload() {
        Ok(payload) => payload,
        Err(err) => {
            eprintln!("[codex-hook] user-prompt-submit payload read failed: {err}");
            return Ok(());
        }
    };
    let input: UserPromptSubmitInput = match serde_json::from_str(&payload) {
        Ok(input) => input,
        Err(err) => {
            eprintln!("[codex-hook] user-prompt-submit JSON parse failed: {err}");
            return Ok(());
        }
    };
    apply_user_prompt_submit(&input)
}

/// Record a Codex `UserPromptSubmit` binding. Use
/// [`apply_user_prompt_submit_for_harness`] from any other harness's hook.
pub fn apply_user_prompt_submit(input: &UserPromptSubmitInput) -> Result<()> {
    apply_user_prompt_submit_for_harness(input, HookHarness::Codex)
}

/// Record the exact-session document binding, tagged with the harness whose
/// hook delivered it so a Claude Code session id can never be projected as a
/// Codex resume id after the document's `agent:` switches.
pub fn apply_user_prompt_submit_for_harness(
    input: &UserPromptSubmitInput,
    harness: HookHarness,
) -> Result<()> {
    let cwd = PathBuf::from(&input.cwd);
    let roots_for_cwd = project_roots_for(&cwd);
    let previous_state = load_state_any(&roots_for_cwd, &input.session_id)?.map(|(_, state)| state);
    let doc_path = resolve_agent_doc_path(&input.prompt, &cwd).or_else(|| {
        previous_state
            .as_ref()
            // A refused trigger never acquired this document for the Codex
            // thread. Reusing that path for an ordinary follow-up would turn
            // another pane's open cycle into this thread's Stop-hook debt.
            .filter(|state| state.preflight_admitted != Some(false))
            .map(|state| PathBuf::from(&state.doc_path))
            .filter(|path| path.is_file())
    });
    let Some(doc_path) = doc_path else {
        return Ok(());
    };
    let roots = tracking_roots(&cwd, Some(&doc_path));
    if roots.is_empty() {
        return Ok(());
    }

    let now = now_secs();
    let last_prompt_cycle = prompt_cycle_observation(&doc_path)?;
    let last_context_clear_at = if prompt_requests_clear(&input.prompt) {
        Some(now)
    } else {
        previous_state
            .as_ref()
            .and_then(|state| state.last_context_clear_at)
    };
    let state = SessionState {
        session_id: input.session_id.clone(),
        identity_origin: SessionIdentityOrigin::HarnessHook,
        harness: Some(harness),
        doc_path: doc_path.display().to_string(),
        last_turn_id: input.turn_id.clone(),
        last_prompt: input.prompt.clone(),
        last_auto_queue_head: None,
        last_context_clear_at,
        last_prompt_cycle,
        preflight_admitted: None,
        preflight_refusal_reason: None,
        preflight_no_changes: None,
        updated_at: now,
    };
    for root in roots {
        save_state(&root, &state)?;
    }
    Ok(())
}

const CHAT_PROMPT_LEDGER_PREFIX: &str = "chat_prompt_session:";
/// Chat prompts kept per session between two triggers. A burst longer than
/// this keeps the newest prompts; the notice is advisory, not a transcript.
const CHAT_PROMPT_LEDGER_CAP: usize = 8;

fn chat_prompt_ledger_key(session_id: &str) -> String {
    format!(
        "{CHAT_PROMPT_LEDGER_PREFIX}{}",
        agent_doc_hash::content_hash(session_id)
    )
}

/// One chat prompt a document-bound session received (`#chatprompt`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ChatPromptEntry {
    /// Operator text, as [`agent_doc_prompt_contract::chat_prompt::chat_prompt_text`]
    /// classified it.
    pub text: String,
    /// Epoch seconds the hook saw the prompt. Bounds the entry's lifetime
    /// ([`agent_doc_prompt_contract::chat_prompt::CHAT_PROMPT_LEDGER_TTL_SECS`])
    /// and decides whether a committed response cycle answered it.
    pub noted_at: u64,
    /// Harness turn the prompt opened.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub turn_id: String,
    /// Compact hook-issued identity used by the corresponding
    /// `#chatprompt:<id>` record in `agent:exchange`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub surrogate_id: String,
}

impl<'de> Deserialize<'de> for ChatPromptEntry {
    /// Ledgers written by 0.35.448 stored bare strings. Read them as entries
    /// seen now, so a genuine pending prompt survives one TTL and a harness
    /// envelope is still purged by the classifier on the next prune.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Legacy(String),
            Entry {
                text: String,
                #[serde(default)]
                noted_at: u64,
                #[serde(default)]
                turn_id: String,
                #[serde(default)]
                surrogate_id: String,
            },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Legacy(text) => ChatPromptEntry {
                text,
                noted_at: now_secs(),
                turn_id: String::new(),
                surrogate_id: String::new(),
            },
            Wire::Entry {
                text,
                noted_at,
                turn_id,
                surrogate_id,
            } => ChatPromptEntry {
                text,
                noted_at,
                turn_id,
                surrogate_id,
            },
        })
    }
}

fn chat_prompt_surrogate_id(
    session_id: &str,
    turn_id: &str,
    text: &str,
    noted_at: u64,
    salt: usize,
) -> String {
    let digest = agent_doc_hash::content_hash(&format!(
        "chat-prompt\0{session_id}\0{turn_id}\0{text}\0{noted_at}\0{salt}"
    ));
    digest[..12].to_string()
}

fn chat_prompt_ids_in_document(document: &str) -> std::collections::HashSet<String> {
    document
        .lines()
        .filter_map(agent_doc_prompt_lines::chat_prompt_record_surrogate_id)
        .map(str::to_string)
        .collect()
}

fn ensure_chat_prompt_ids(
    ledger: &mut ChatPromptLedger,
    session_id: &str,
    document: Option<&str>,
) -> bool {
    let mut changed = false;
    let mut occupied = document
        .map(chat_prompt_ids_in_document)
        .unwrap_or_default();
    for entry in &mut ledger.prompts {
        if !entry.surrogate_id.is_empty() && occupied.insert(entry.surrogate_id.clone()) {
            continue;
        }
        let mut salt = 0;
        loop {
            let candidate = chat_prompt_surrogate_id(
                session_id,
                &entry.turn_id,
                &entry.text,
                entry.noted_at,
                salt,
            );
            if occupied.insert(candidate.clone()) {
                entry.surrogate_id = candidate;
                changed = true;
                break;
            }
            salt += 1;
        }
    }
    changed
}

/// A newly noted chat prompt and the identity its document record must carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotedChatPrompt {
    pub document: PathBuf,
    pub surrogate_id: String,
}

/// Chat prompts a document-bound harness session received since its last
/// `agent-doc <FILE>` trigger (`#chatprompt`, GH #125).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatPromptLedger {
    pub doc_path: String,
    pub prompts: Vec<ChatPromptEntry>,
}

/// What a ledger prune knows about the bound document.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChatPromptPruneFacts<'a> {
    /// Current document content, when read.
    pub document: Option<&'a str>,
    /// `started_at` of the document's latest cycle when that cycle COMMITTED a
    /// response: the closeout of every chat turn noted strictly before it.
    pub committed_response_cycle_started_at: Option<u64>,
}

/// Ledger hygiene (`#chatprompt`, GH #125 gap 3). An entry is dropped once:
/// - the classifier no longer calls it a chat prompt (a harness envelope such
///   as `<task-notification>` recorded before the envelope filter existed is
///   purged retroactively);
/// - it is older than the TTL;
/// - the document records it (any recording, including the
///   `> **Chat prompt (#chatprompt):**` line);
/// - a response cycle opened after it committed: the agent's response for
///   that harness turn closed out. Both clocks are whole seconds, so a cycle
///   that opened in the SAME second as the prompt does not order the two: the
///   prompt may have arrived after the cycle opened (a chat turn right after a
///   fast closeout). The tie keeps the entry, because dropping it would lose an
///   unanswered chat prompt, while keeping it at worst carries an answered one
///   into one more contract (which then clears the ledger).
///
/// Then the newest [`CHAT_PROMPT_LEDGER_CAP`] entries are kept. Returns whether
/// anything was dropped.
pub fn prune_chat_prompt_ledger(
    ledger: &mut ChatPromptLedger,
    now: u64,
    facts: ChatPromptPruneFacts<'_>,
) -> bool {
    use agent_doc_prompt_contract::chat_prompt::{
        CHAT_PROMPT_LEDGER_TTL_SECS, chat_prompt_recorded, chat_prompt_text,
    };
    let before = ledger.prompts.len();
    ledger.prompts.retain(|entry| {
        chat_prompt_text(&entry.text).is_some()
            && now.saturating_sub(entry.noted_at) <= CHAT_PROMPT_LEDGER_TTL_SECS
            && !facts
                .document
                .is_some_and(|document| chat_prompt_recorded(document, &entry.text))
            && !facts
                .committed_response_cycle_started_at
                .is_some_and(|started_at| started_at > entry.noted_at)
    });
    if ledger.prompts.len() > CHAT_PROMPT_LEDGER_CAP {
        let excess = ledger.prompts.len() - CHAT_PROMPT_LEDGER_CAP;
        ledger.prompts.drain(..excess);
    }
    ledger.prompts.len() != before
}

/// `started_at` of `doc_path`'s latest cycle when it committed a response.
fn committed_response_cycle_started_at(doc_path: &Path) -> Option<u64> {
    agent_doc_cycle_state_io::load(doc_path)
        .ok()
        .flatten()
        .filter(|cycle| {
            cycle.phase == agent_doc_turn::CyclePhase::Committed && cycle.response_sha256.is_some()
        })
        .map(|cycle| cycle.started_at)
}

fn load_chat_prompt_ledger(
    roots: &[PathBuf],
    session_id: &str,
) -> Result<Option<ChatPromptLedger>> {
    for root in roots {
        let conn = agent_doc_sqlite::state_store::open_state_db(root)?;
        if let Some(content) = agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
            &conn,
            &chat_prompt_ledger_key(session_id),
        )? {
            return serde_json::from_str(&content)
                .context("parse chat prompt ledger")
                .map(Some);
        }
    }
    Ok(None)
}

/// Persist `ledger` (or drop it when empty) in every root.
fn store_chat_prompt_ledger(
    roots: &[PathBuf],
    session_id: &str,
    ledger: &ChatPromptLedger,
) -> Result<()> {
    let key = chat_prompt_ledger_key(session_id);
    let payload = serde_json::to_string(ledger)?;
    let now_ms = now_secs().saturating_mul(1000);
    for root in roots {
        let conn = agent_doc_sqlite::state_store::open_state_db(root)?;
        if ledger.prompts.is_empty() {
            agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(&conn, &key)?;
        } else {
            agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
                &conn, &key, &payload, now_ms,
            )?;
        }
    }
    Ok(())
}

fn same_document(lhs: &Path, rhs: &Path) -> bool {
    let left = lhs.canonicalize().unwrap_or_else(|_| lhs.to_path_buf());
    let right = rhs.canonicalize().unwrap_or_else(|_| rhs.to_path_buf());
    left == right
}

/// Record a chat-originated prompt for a document-bound session.
///
/// Call after [`apply_user_prompt_submit`]. Returns the bound document when the
/// prompt is a chat prompt (not an `agent-doc` trigger, not a harness slash
/// command) and session tracking bound it to a document; `None` otherwise.
/// The prompt is appended to the session's ledger so the next trigger cycle
/// can report it when it never reached the document. Entries already resolved
/// are pruned on the way ([`prune_chat_prompt_ledger`]).
pub fn note_chat_prompt_with_id(input: &UserPromptSubmitInput) -> Result<Option<NotedChatPrompt>> {
    let Some(chat) = agent_doc_prompt_contract::chat_prompt::chat_prompt_text(&input.prompt) else {
        return Ok(None);
    };
    let cwd = PathBuf::from(&input.cwd);
    let Some((_, state)) = load_state_any(&project_roots_for(&cwd), &input.session_id)? else {
        return Ok(None);
    };
    // Tracking stores the exact prompt it just bound; anything else means this
    // prompt was not bound to a document (no prior trigger in this session).
    if state.last_prompt != input.prompt {
        return Ok(None);
    }
    let doc_path = PathBuf::from(&state.doc_path);
    if !doc_path.is_file() {
        return Ok(None);
    }
    let roots = tracking_roots(&cwd, Some(&doc_path));
    let now = now_secs();
    let mut ledger = load_chat_prompt_ledger(&roots, &input.session_id)?
        .filter(|ledger| same_document(Path::new(&ledger.doc_path), &doc_path))
        .unwrap_or_else(|| ChatPromptLedger {
            doc_path: doc_path.display().to_string(),
            prompts: Vec::new(),
        });
    let document = std::fs::read_to_string(&doc_path).ok();
    prune_chat_prompt_ledger(
        &mut ledger,
        now,
        ChatPromptPruneFacts {
            document: document.as_deref(),
            committed_response_cycle_started_at: committed_response_cycle_started_at(&doc_path),
        },
    );
    ensure_chat_prompt_ids(&mut ledger, &input.session_id, document.as_deref());
    let occupied = ledger
        .prompts
        .iter()
        .map(|entry| entry.surrogate_id.clone())
        .chain(
            document
                .as_deref()
                .into_iter()
                .flat_map(chat_prompt_ids_in_document),
        )
        .collect::<std::collections::HashSet<_>>();
    let mut salt = 0;
    let surrogate_id = loop {
        let candidate =
            chat_prompt_surrogate_id(&input.session_id, &input.turn_id, &chat, now, salt);
        if !occupied.contains(&candidate) {
            break candidate;
        }
        salt += 1;
    };
    match ledger.prompts.iter_mut().find(|entry| entry.text == chat) {
        // A repeat refreshes the entry: it is the newest unanswered turn.
        Some(existing) => {
            existing.noted_at = now;
            existing.turn_id = input.turn_id.clone();
            existing.surrogate_id = surrogate_id.clone();
        }
        None => ledger.prompts.push(ChatPromptEntry {
            text: chat,
            noted_at: now,
            turn_id: input.turn_id.clone(),
            surrogate_id: surrogate_id.clone(),
        }),
    }
    prune_chat_prompt_ledger(&mut ledger, now, ChatPromptPruneFacts::default());
    store_chat_prompt_ledger(&roots, &input.session_id, &ledger)?;
    Ok(Some(NotedChatPrompt {
        document: doc_path,
        surrogate_id,
    }))
}

/// Compatibility wrapper for callers that only need the bound document.
pub fn note_chat_prompt(input: &UserPromptSubmitInput) -> Result<Option<PathBuf>> {
    Ok(note_chat_prompt_with_id(input)?.map(|noted| noted.document))
}

/// Chat prompts this session received since its last trigger that `document`
/// (the trigger's current content) still does not record. Prunes the ledger
/// first ([`prune_chat_prompt_ledger`]) and persists the pruned form, so a
/// resolved or stale prompt is never reported again; call
/// [`clear_chat_prompt_ledger`] once the prompts reached an admitted contract.
pub fn unrecorded_chat_prompts(
    input: &UserPromptSubmitInput,
    doc_path: &Path,
    document: &str,
) -> Result<Vec<String>> {
    Ok(unrecorded_chat_prompt_entries(input, doc_path, document)?
        .into_iter()
        .map(|entry| entry.text)
        .collect())
}

/// Unrecorded entries with the stable surrogate IDs the hook assigned them.
pub fn unrecorded_chat_prompt_entries(
    input: &UserPromptSubmitInput,
    doc_path: &Path,
    document: &str,
) -> Result<Vec<ChatPromptEntry>> {
    let roots = tracking_roots(Path::new(&input.cwd), Some(doc_path));
    let Some(mut ledger) = load_chat_prompt_ledger(&roots, &input.session_id)? else {
        return Ok(Vec::new());
    };
    if !same_document(Path::new(&ledger.doc_path), doc_path) {
        return Ok(Vec::new());
    }
    let mut changed = prune_chat_prompt_ledger(
        &mut ledger,
        now_secs(),
        ChatPromptPruneFacts {
            document: Some(document),
            committed_response_cycle_started_at: committed_response_cycle_started_at(doc_path),
        },
    );
    changed |= ensure_chat_prompt_ids(&mut ledger, &input.session_id, Some(document));
    if changed {
        store_chat_prompt_ledger(&roots, &input.session_id, &ledger)?;
    }
    Ok(ledger.prompts)
}

/// Drop the session's chat prompt ledger: each chat prompt is carried by
/// exactly one following admitted cycle (as its contract's `chat_prompts`),
/// never re-raised forever.
pub fn clear_chat_prompt_ledger(input: &UserPromptSubmitInput, doc_path: &Path) -> Result<()> {
    for root in tracking_roots(Path::new(&input.cwd), Some(doc_path)) {
        let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
        agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(
            &conn,
            &chat_prompt_ledger_key(&input.session_id),
        )?;
    }
    Ok(())
}

/// Does this prompt name an agent-doc document *by the same rule tracking uses*
/// to bind one?
///
/// `#hooksilentonmangledarg`: [`apply_user_prompt_submit`] binds its document
/// through [`resolve_agent_doc_path`], which is deliberately more permissive
/// than the strict admission parser
/// (`preflight_user_prompt_submit::invoked_document`) — the strict one refuses a
/// second positional argument so that `agent-doc compact exchange FILE` and
/// friends are left alone. That asymmetry is fine until tracking *fails*: the
/// failure guard asked the strict parser whether to report, so a prompt tracking
/// had recognized, tried to bind, and errored on was reported as though the hook
/// had never run. Exposing tracking's own predicate lets the guard ask the
/// parser that actually made the attempt.
pub fn prompt_names_agent_doc_document(prompt: &str) -> bool {
    agent_doc_prompt_contract::harness_prompt::agent_doc_invocation_file_from_text(prompt).is_some()
}

pub fn resolve_agent_doc_path(prompt: &str, cwd: &Path) -> Option<PathBuf> {
    let file =
        agent_doc_prompt_contract::harness_prompt::agent_doc_invocation_file_from_text(prompt)?;
    let path = PathBuf::from(file);
    let joined = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    // `#pastetriggeradmit`: a multi-line paste that names a document which does
    // not exist here is operator content, not a binding. Returning `None` lets
    // tracking keep the thread's previously admitted document instead of
    // failing on (or rebinding to) a path from another project root.
    if agent_doc_prompt_contract::harness_prompt::is_multi_line_prompt(prompt) && !joined.is_file()
    {
        return None;
    }
    Some(joined.canonicalize().unwrap_or(joined))
}

pub fn load_state_any(
    roots: &[PathBuf],
    session_id: &str,
) -> Result<Option<(PathBuf, SessionState)>> {
    for root in roots {
        if let Some(state) = load_state(root, session_id)? {
            return Ok(Some((root.clone(), state)));
        }
    }
    Ok(None)
}

/// Load exact-thread hook state with a caller-owned SQLite contention bound.
///
/// Lifecycle hooks have a smaller wall-clock budget than ordinary recovery.
/// They must fail closed while leaving enough time to emit that decision, not
/// inherit the state store's normal 30-second repair-oriented busy timeout.
pub fn load_state_any_with_timeout(
    roots: &[PathBuf],
    session_id: &str,
    busy_timeout: std::time::Duration,
) -> Result<Option<(PathBuf, SessionState)>> {
    for root in roots {
        if let Some(state) = load_state_with_timeout(root, session_id, busy_timeout)? {
            return Ok(Some((root.clone(), state)));
        }
    }
    Ok(None)
}

/// Persist the admission receipt in the existing exact-thread hook envelope.
/// A newer prompt supersedes this receipt; it must never inherit a stale refusal.
pub fn record_preflight_admission(input: &UserPromptSubmitInput, admitted: bool) -> Result<()> {
    record_preflight_outcome(input, admitted, None, None)
}

/// One line of a hook refusal, bounded so the ledger stays a receipt rather
/// than a transcript (`#gh589`).
pub fn single_line_refusal_reason(reason: &str) -> String {
    let joined = reason
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("; ");
    const MAX_CHARS: usize = 400;
    let mut chars = joined.chars();
    let shortened: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{shortened}...")
    } else {
        shortened
    }
}

/// Record admission, and the refusal text or `no_changes` flag when this call
/// has them. A pessimistic `admitted: false` before preflight passes no reason
/// and leaves a reason already stored for this same prompt.
pub fn record_preflight_outcome(
    input: &UserPromptSubmitInput,
    admitted: bool,
    refusal_reason: Option<&str>,
    no_changes: Option<bool>,
) -> Result<()> {
    let cwd = Path::new(&input.cwd);
    let roots = project_roots_for(cwd);
    let Some((loaded_root, mut state)) = load_state_any(&roots, &input.session_id)? else {
        return Ok(());
    };
    if state.last_prompt != input.prompt || state.last_turn_id != input.turn_id {
        return Ok(());
    }
    state.preflight_admitted = Some(admitted);
    if admitted {
        state.preflight_refusal_reason = None;
        state.preflight_no_changes = no_changes;
    } else {
        state.preflight_no_changes = None;
        if let Some(reason) = refusal_reason {
            let line = single_line_refusal_reason(reason);
            state.preflight_refusal_reason = (!line.is_empty()).then_some(line);
        }
    }
    let roots = tracking_roots(cwd, Some(Path::new(&state.doc_path)));
    save_state_across_roots(&roots, &loaded_root, &state)
}

pub fn clear_state_across_roots(
    roots: &[PathBuf],
    loaded_root: &Path,
    session_id: &str,
) -> Result<()> {
    let mut all_roots = roots.to_vec();
    push_unique_root(&mut all_roots, loaded_root.to_path_buf());
    for root in all_roots {
        clear_state(&root, session_id)?;
    }
    Ok(())
}

pub fn save_state_across_roots(
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
) -> Result<()> {
    let mut all_roots = roots.to_vec();
    push_unique_root(&mut all_roots, loaded_root.to_path_buf());
    for root in all_roots {
        save_state(&root, state)?;
    }
    Ok(())
}

pub fn load_state(root: &Path, session_id: &str) -> Result<Option<SessionState>> {
    let conn = agent_doc_sqlite::state_store::open_state_db(root)?;
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
        &conn,
        &session_state_key(session_id),
    )?
    .map(|content| serde_json::from_str(&content).context("parse Codex hook session state"))
    .transpose()
}

pub fn load_state_with_timeout(
    root: &Path,
    session_id: &str,
    busy_timeout: std::time::Duration,
) -> Result<Option<SessionState>> {
    let conn = agent_doc_sqlite::state_store::open_state_db_with_timeout(root, busy_timeout)?;
    agent_doc_sqlite::state_store::load_project_runtime_state_from_db(
        &conn,
        &session_state_key(session_id),
    )?
    .map(|content| serde_json::from_str(&content).context("parse Codex hook session state"))
    .transpose()
}

pub fn load_prompt_for_current_session(file: &Path) -> Result<Option<String>> {
    let Some(state) = load_active_session_for_current_file(file)? else {
        return Ok(None);
    };
    if state.last_prompt.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(state.last_prompt))
}

/// Load the newest file-scoped prompt for explicit document recovery.
///
/// Do not use this from an ambient Codex hook: it deliberately ignores the
/// current thread and may return another thread's document binding.
pub fn load_latest_prompt_for_file(file: &Path) -> Result<Option<String>> {
    let Some(state) = load_latest_file_state_matching(file, |_| true)? else {
        return Ok(None);
    };
    if state.last_prompt.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(state.last_prompt))
}

/// Load the newest file-scoped state for explicit cold resume/route recovery.
///
/// Ambient hooks must instead use their exact payload `session_id`.
///
/// Every caller resumes or proves a *Codex* thread, so a row another harness's
/// hook recorded (a Claude Code session on the same document before its
/// `agent:` switched to codex) is never a candidate: `codex resume <claude-id>`
/// hard-fails with "No saved session found". Untagged legacy
/// rows remain candidates; the start runtime additionally rejects an id that
/// owns a Claude transcript.
pub fn load_latest_prompt_state_for_file(file: &Path) -> Result<Option<ActiveSessionState>> {
    load_latest_file_state_matching(file, |state| {
        state.has_harness_identity() && state.recorded_by_codex_or_legacy()
    })
}

pub fn prompt_requests_clear(prompt: &str) -> bool {
    matches!(prompt.trim(), "/clear" | "/new")
}

pub fn agent_doc_mcp_configured_for(file: &Path) -> bool {
    project_roots_for(file).iter().any(|root| {
        let config_path = root.join(".codex/config.toml");
        let Ok(content) = std::fs::read_to_string(&config_path) else {
            return false;
        };
        let Ok(config) = toml::from_str::<toml::Value>(&content) else {
            return false;
        };
        config
            .get("mcp_servers")
            .and_then(toml::Value::as_table)
            .and_then(|servers| servers.get("agent-doc"))
            .and_then(toml::Value::as_table)
            .map(|server| {
                server.get("command").and_then(toml::Value::as_str) == Some("agent-doc")
                    || server.get("url").and_then(toml::Value::as_str).is_some()
            })
            .unwrap_or(false)
    })
}

pub fn is_context_clear_prompt(prompt: &str) -> bool {
    agent_doc_queue::queue_command::is_context_clear_command(prompt)
}

thread_local! {
    static CODEX_HOME_OVERRIDE: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous thread-scoped Codex home on drop.
#[doc(hidden)]
pub struct CodexHomeOverrideGuard(Option<std::path::PathBuf>);

impl Drop for CodexHomeOverrideGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        CODEX_HOME_OVERRIDE.with(|cell| *cell.borrow_mut() = previous);
    }
}

/// Test seam: resolve the Codex transcript home (`<home>/.codex/sessions`)
/// from `home` instead of `$HOME`, for the CURRENT THREAD only. Tests must
/// never scan the operator's real `~/.codex/sessions` (14 GB / ~8k transcripts
/// on the dev box made every opted-in Stop-hook test take minutes and time out
/// under load), and mutating process-wide `HOME` races parallel test threads.
#[doc(hidden)]
pub fn override_codex_home_for_current_thread(home: &Path) -> CodexHomeOverrideGuard {
    let previous = CODEX_HOME_OVERRIDE.with(|cell| cell.replace(Some(home.to_path_buf())));
    CodexHomeOverrideGuard(previous)
}

/// `#clearcodex`: resolve the Codex Stop-hook continuation context-reset reason
/// and emit the structured proof lines an operator greps for in ops.log.
pub fn codex_live_context_pct(file: &Path) -> Option<f64> {
    let home = CODEX_HOME_OVERRIDE
        .with(|cell| cell.borrow().clone())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|h| !h.is_empty())
                .map(std::path::PathBuf::from)
        })?;
    let project_dir = project_roots_for(file)
        .into_iter()
        .next()
        .or_else(|| std::env::current_dir().ok())?;
    let transcript = latest_codex_transcript(Path::new(&home), &project_dir)?;
    transcript_context_pct(Harness::Codex, &transcript, "codex")
}

pub fn codex_queue_context_reset_reason(
    file: &Path,
    last_context_clear_at: Option<u64>,
) -> Result<Option<String>> {
    let mut reason = agent_doc_session_accretion_io::queue_context_reset_reason_if_opted_in(
        file,
        last_context_clear_at,
    )?;
    if agent_doc_session_accretion_io::queue_context_reset_opted_in(file) {
        let threshold = agent_doc_session_accretion_io::clear_threshold_for_doc(file);
        let pct = codex_live_context_pct(file);
        let decision = clear_decision(true, pct, threshold);
        if reason.is_none() && decision.clear {
            reason = Some(format!(
                "transcript context {:.1}% >= clear threshold {}% (#clearcodex)",
                pct.unwrap_or_default(),
                threshold
            ));
        }
    }
    Ok(reason)
}

pub fn codex_continuation_clear_reason(
    file: &Path,
    last_context_clear_at: Option<u64>,
) -> Option<String> {
    let reason = match codex_queue_context_reset_reason(file, last_context_clear_at) {
        Ok(reason) => reason,
        Err(err) => {
            eprintln!(
                "[agent-doc] codex stop hook: failed to resolve queue context-reset reason for {}: {err:#}",
                file.display()
            );
            None
        }
    };
    if agent_doc_session_accretion_io::queue_context_reset_opted_in(file) {
        let threshold = agent_doc_session_accretion_io::clear_threshold_for_doc(file);
        let pct = codex_live_context_pct(file);
        let decision = clear_decision(true, pct, threshold);
        agent_doc_ops_log_io::log_op(file, &decision.diagnostic);
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "[clearcodex] codex-continuation optIn=true reason={:?} clear_instructed=false background_clear_suppressed={}",
                reason.as_deref().unwrap_or(""),
                reason.is_some()
            ),
        );
    }
    reason
}

pub fn log_codex_stop_queue_continuation(file: &Path, prompt: &str, source: &str) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_queue_continuation file={} source={} mcp_configured={} prompt_bytes={} prompt_sha256={}",
            file.display(),
            source,
            agent_doc_mcp_configured_for(file),
            prompt.len(),
            agent_doc_hash::content_hash(prompt),
        ),
    );
}

pub fn log_codex_background_context_clear_suppressed(
    file: &Path,
    prompt: &str,
    source: &str,
    reason: &str,
) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_background_context_clear_suppressed file={} source={} result=in_pane_continuation prompt_bytes={} prompt_sha256={} reason={:?}",
            file.display(),
            source,
            prompt.len(),
            agent_doc_hash::content_hash(prompt),
            reason,
        ),
    );
}

pub fn record_external_prompt_for_file(file: &Path, session_id: &str, prompt: &str) -> Result<()> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let state = SessionState {
        session_id: session_id.to_string(),
        identity_origin: SessionIdentityOrigin::ExternalPrompt,
        harness: None,
        doc_path: canonical.display().to_string(),
        last_turn_id: String::new(),
        last_prompt: prompt.to_string(),
        last_auto_queue_head: None,
        last_context_clear_at: prompt_requests_clear(prompt).then(now_secs),
        last_prompt_cycle: prompt_cycle_observation(&canonical)?,
        preflight_admitted: None,
        preflight_refusal_reason: None,
        preflight_no_changes: None,
        updated_at: now_secs(),
    };
    for root in project_roots_for(&canonical) {
        save_state(&root, &state)?;
    }
    Ok(())
}

pub fn load_active_session_for_current_file(file: &Path) -> Result<Option<ActiveSessionState>> {
    let Some(session_id) = current_session_id() else {
        return Ok(None);
    };
    let roots = project_roots_for(file);
    let Some((_, state)) = load_state_any(&roots, &session_id)? else {
        return Ok(None);
    };
    let state_file = PathBuf::from(&state.doc_path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(&state.doc_path));
    let current_file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    if state_file != current_file {
        return Ok(None);
    }
    Ok(Some(active_session_state(state)))
}

pub fn save_state(root: &Path, state: &SessionState) -> Result<()> {
    let conn = agent_doc_sqlite::state_store::open_state_db(root)?;
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &session_state_key(&state.session_id),
        &serde_json::to_string(state)?,
        state.updated_at.saturating_mul(1000),
    )
}

pub fn clear_state(root: &Path, session_id: &str) -> Result<()> {
    let conn = agent_doc_sqlite::state_store::open_state_db(root)?;
    agent_doc_sqlite::state_store::clear_project_runtime_state_in_db(
        &conn,
        &session_state_key(session_id),
    )
}

fn read_stdin_payload() -> Result<String> {
    use std::io::Read;

    let mut payload = String::new();
    std::io::stdin()
        .read_to_string(&mut payload)
        .context("read hook payload from stdin")?;
    Ok(payload)
}

thread_local! {
    static CODEX_SESSION_ID_OVERRIDE: std::cell::RefCell<Option<Option<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous thread-scoped Codex session id on drop.
#[doc(hidden)]
pub struct CodexSessionIdOverrideGuard(Option<Option<String>>);

impl Drop for CodexSessionIdOverrideGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        CODEX_SESSION_ID_OVERRIDE.with(|cell| *cell.borrow_mut() = previous);
    }
}

/// Test seam (`#stopreopenflake`): pin the active Codex session id that
/// [`current_session_id`] reports, for the CURRENT THREAD only. `None` pins
/// "no active Codex session" regardless of the process environment.
///
/// `CODEX_THREAD_ID` is process-global: a test that sets it (even under a
/// lock) is observed by every unlocked test running in parallel, and a test
/// run from inside a Codex pane inherits the operator's real thread id. Either
/// way an unrelated test's active-session drift classification flips. Tests
/// must pin the session id here instead of mutating the environment.
#[doc(hidden)]
pub fn override_codex_session_id_for_current_thread(
    session_id: Option<&str>,
) -> CodexSessionIdOverrideGuard {
    let previous =
        CODEX_SESSION_ID_OVERRIDE.with(|cell| cell.replace(Some(session_id.map(str::to_string))));
    CodexSessionIdOverrideGuard(previous)
}

pub fn current_session_id() -> Option<String> {
    if let Some(pinned) = CODEX_SESSION_ID_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return pinned;
    }
    std::env::var("CODEX_THREAD_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("CODEX_SESSION_ID")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

/// Return the newest durable Codex thread binding observed for `file`.
///
/// This controller-side ledger is the lifecycle authority used by an explicit
/// document resume to recover an exact conversation when frontmatter projection
/// lags or is absent. It is not an ambient-hook lookup: those must remain keyed
/// to the exact current Codex thread.
pub fn load_latest_state_for_file(file: &Path) -> Result<Option<ActiveSessionState>> {
    load_latest_file_state_matching(file, SessionState::has_harness_identity)
}

/// Return the other document that owns an exact Codex conversation id.
///
/// This is a cold-start admission lookup. The hook ledger is the durable seed
/// for the controller-owned conversation binding, and can remain authoritative
/// after frontmatter has advanced to a newer id. Selecting only by sibling
/// frontmatter would then admit two live supervisors for the same Codex thread.
///
/// Roots are written with one shared `updated_at`, but a process interruption
/// can leave equal-generation rows split across roots. At the newest observed
/// timestamp, any foreign claimant wins over `file`; starting fresh is safer
/// than asking Codex to open one conversation in two apps.
pub fn resume_id_owner_for_file(file: &Path, session_id: &str) -> Result<Option<String>> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Ok(None);
    }
    let current_file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let mut newest_updated_at = None;
    let mut newest_claimants = Vec::new();

    for root in project_roots_for(file) {
        let Some(state) = load_state(&root, session_id)? else {
            continue;
        };
        if !state.has_harness_identity() {
            continue;
        }
        let claimant = PathBuf::from(&state.doc_path)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(&state.doc_path));
        match newest_updated_at {
            Some(updated_at) if state.updated_at < updated_at => continue,
            Some(updated_at) if state.updated_at == updated_at => {}
            _ => {
                newest_updated_at = Some(state.updated_at);
                newest_claimants.clear();
            }
        }
        if !newest_claimants.contains(&claimant) {
            newest_claimants.push(claimant);
        }
    }

    Ok(newest_claimants
        .into_iter()
        .find(|claimant| claimant != &current_file)
        .map(|claimant| claimant.to_string_lossy().to_string()))
}

fn load_latest_file_state_matching(
    file: &Path,
    include: impl Fn(&SessionState) -> bool,
) -> Result<Option<ActiveSessionState>> {
    Ok(load_latest_session_matching(file, include)?.map(active_session_state))
}

/// Newest Codex hook receipt for `file`, including the admission reason.
///
/// The supervisor uses this to avoid sending a stay-active reminder or an
/// `agent-doc <FILE>` invocation Codex has already received (`#gh589`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexPromptReceiptRecord {
    pub last_prompt: String,
    pub preflight_admitted: Option<bool>,
    pub preflight_refusal_reason: Option<String>,
    pub preflight_no_changes: Option<bool>,
    /// Unix seconds of the hook row. A later delivery compares this with the
    /// second it submitted so an older turn is not this attempt (`#gh589`).
    pub updated_at: u64,
}

pub fn load_latest_codex_prompt_receipt(file: &Path) -> Result<Option<CodexPromptReceiptRecord>> {
    let Some(state) = load_latest_session_matching(file, |state| {
        state.recorded_by_codex_or_legacy()
            && state.has_harness_identity()
            && !state.last_prompt.trim().is_empty()
    })?
    else {
        return Ok(None);
    };
    Ok(Some(CodexPromptReceiptRecord {
        last_prompt: state.last_prompt,
        preflight_admitted: state.preflight_admitted,
        preflight_refusal_reason: state.preflight_refusal_reason,
        preflight_no_changes: state.preflight_no_changes,
        updated_at: state.updated_at,
    }))
}

fn load_latest_session_matching(
    file: &Path,
    include: impl Fn(&SessionState) -> bool,
) -> Result<Option<SessionState>> {
    let current_file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let mut latest: Option<SessionState> = None;

    for root in project_roots_for(file) {
        let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
        for (_, content, _) in agent_doc_sqlite::state_store::list_project_runtime_state_from_db(
            &conn,
            CODEX_HOOK_SESSION_PREFIX,
        )? {
            let Ok(state) = serde_json::from_str::<SessionState>(&content) else {
                continue;
            };
            if !include(&state) {
                continue;
            }
            let state_file = PathBuf::from(&state.doc_path)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(&state.doc_path));
            if state_file != current_file {
                continue;
            }
            let is_newer = latest
                .as_ref()
                .is_none_or(|best| state.updated_at >= best.updated_at);
            if is_newer {
                latest = Some(state);
            }
        }
    }

    Ok(latest)
}

/// Retire a proven-missing Codex thread binding from every state root for the
/// document so a later bare resume cannot select it again.
pub fn clear_session_state_for_file(file: &Path, session_id: &str) -> Result<()> {
    for root in project_roots_for(file) {
        clear_state(&root, session_id)?;
    }
    Ok(())
}

fn active_session_state(state: SessionState) -> ActiveSessionState {
    ActiveSessionState {
        session_id: state.session_id,
        doc_path: state.doc_path,
        last_turn_id: state.last_turn_id,
        last_prompt: state.last_prompt,
        updated_at: state.updated_at,
    }
}

#[derive(Debug, Serialize)]
struct BlockedStopPayloadRecord<'a> {
    captured_at: u64,
    file: String,
    kind: &'a str,
    reason: &'a str,
    payload_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_assistant_message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_prompt: Option<&'a str>,
}

pub fn save_blocked_stop_payload(
    file: &Path,
    payload: &str,
    reason: &str,
    kind: &str,
    last_prompt: Option<&str>,
) -> Result<PathBuf> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let root = agent_doc_project_root_io::project_root_containing(&canonical)
        .or_else(|| canonical.parent().map(Path::to_path_buf))
        .context("resolve project root for blocked stop payload")?;
    let dir = root.join(".agent-doc/codex-hooks/blocked-stop");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("create blocked-stop dir {}", dir.display()))?;
    let filename = format!(
        "{}-{}.json",
        agent_doc_hash::content_hash(canonical.to_string_lossy().as_ref()),
        now_millis()
    );
    let path = dir.join(filename);
    let record = BlockedStopPayloadRecord {
        captured_at: now_secs(),
        file: canonical.display().to_string(),
        kind,
        reason,
        payload_sha256: agent_doc_hash::content_hash(payload),
        last_assistant_message: (!payload.trim().is_empty()).then_some(payload),
        last_prompt: last_prompt.filter(|prompt| !prompt.trim().is_empty()),
    };
    let json = serde_json::to_string_pretty(&record)?;
    std::fs::write(&path, json)
        .with_context(|| format!("write blocked stop payload {}", path.display()))?;
    Ok(path)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tempdir_without_agent_doc_ancestor() -> tempfile::TempDir {
        for base in [
            Path::new("/var/tmp"),
            Path::new("/dev/shm"),
            Path::new("/tmp"),
        ] {
            if !base.is_dir() || agent_doc_project_root_io::project_root_containing(base).is_some()
            {
                continue;
            }
            if let Ok(dir) = tempfile::Builder::new()
                .prefix("agent-doc-codex-hook-io-")
                .tempdir_in(base)
                && agent_doc_project_root_io::project_root_containing(dir.path()).is_none()
            {
                return dir;
            }
        }
        panic!("no writable temp base without a .agent-doc ancestor");
    }

    #[test]
    fn saves_blocked_stop_payload_under_project_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("task.md");
        std::fs::write(&doc, "---\n---\n").unwrap();

        let path = save_blocked_stop_payload(
            &doc,
            "assistant response",
            "component dump",
            "blocked_replay_payload",
            Some("agent-doc task.md"),
        )
        .unwrap();

        assert!(path.starts_with(root.join(".agent-doc/codex-hooks/blocked-stop")));
        let json = std::fs::read_to_string(path).unwrap();
        assert!(json.contains("\"kind\": \"blocked_replay_payload\""));
        assert!(json.contains("\"reason\": \"component dump\""));
        assert!(json.contains("\"last_assistant_message\": \"assistant response\""));
        assert!(json.contains("\"last_prompt\": \"agent-doc task.md\""));
    }

    #[test]
    fn falls_back_to_file_parent_without_project_root() {
        let dir = tempdir_without_agent_doc_ancestor();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "---\n---\n").unwrap();

        let path =
            save_blocked_stop_payload(&doc, "", "missing response", "missing", None).unwrap();

        assert!(path.starts_with(dir.path().join(".agent-doc/codex-hooks/blocked-stop")));
        let json = std::fs::read_to_string(path).unwrap();
        assert!(json.contains("\"kind\": \"missing\""));
        assert!(!json.contains("last_assistant_message"));
        assert!(!json.contains("last_prompt"));
    }

    #[test]
    fn project_roots_for_returns_nearest_then_git_root_when_both_have_agent_doc() {
        let dir = tempfile::tempdir().unwrap();
        let git_root = dir.path();
        std::fs::create_dir_all(git_root.join(".git")).unwrap();
        std::fs::create_dir_all(git_root.join(".agent-doc")).unwrap();
        let nested = git_root.join("nested");
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        // `#strayskillroot`: a nested project is a configured one; a state-only
        // `.agent-doc/` under the git root would yield to it.
        std::fs::write(nested.join(".agent-doc/config.toml"), "").unwrap();
        let doc = nested.join("task.md");
        std::fs::write(&doc, "---\n---\n").unwrap();

        assert_eq!(
            project_roots_for(&doc),
            vec![nested, git_root.to_path_buf()]
        );
    }

    #[test]
    fn tracking_roots_merges_cwd_and_document_roots_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("tasks/task.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "---\n---\n").unwrap();

        assert_eq!(tracking_roots(root, Some(&doc)), vec![root.to_path_buf()]);
    }

    fn setup_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        dir
    }

    fn write_doc(dir: &tempfile::TempDir) -> PathBuf {
        let doc = dir.path().join("task.md");
        fs::write(&doc, "---\nsession: sid\n---\n\n## User\n\nHello\n").unwrap();
        doc
    }

    fn track_doc(dir: &tempfile::TempDir, doc: &Path, turn_id: &str) {
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: turn_id.to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        })
        .unwrap();
    }

    #[test]
    fn user_prompt_submit_tracks_agent_doc_file() {
        let dir = setup_project();
        let doc = write_doc(&dir);

        track_doc(&dir, &doc, "turn-1");

        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(PathBuf::from(state.doc_path), doc);
        assert_eq!(state.last_turn_id, "turn-1");
        assert_eq!(state.last_prompt, format!("agent-doc {}", doc.display()));
    }

    #[test]
    fn preflight_refusal_reason_round_trips_and_clears_when_admitted() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let input = UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };
        apply_user_prompt_submit(&input).unwrap();
        record_preflight_outcome(
            &input,
            false,
            Some("abandoned cycle with snapshot drift\npending editor reconciliation"),
            None,
        )
        .unwrap();
        let receipt = load_latest_codex_prompt_receipt(&doc).unwrap().unwrap();
        let reason = receipt.preflight_refusal_reason.expect("refusal reason");
        assert_eq!(receipt.preflight_admitted, Some(false));
        assert!(reason.contains("abandoned cycle with snapshot drift"));
        assert!(reason.contains("pending editor reconciliation"));
        assert!(!reason.contains('\n'));

        record_preflight_outcome(&input, true, None, Some(true)).unwrap();
        let receipt = load_latest_codex_prompt_receipt(&doc).unwrap().unwrap();
        assert_eq!(receipt.preflight_admitted, Some(true));
        assert_eq!(receipt.preflight_refusal_reason, None);
        assert_eq!(receipt.preflight_no_changes, Some(true));
    }

    #[test]
    fn session_state_without_refusal_fields_still_loads() {
        let state: SessionState = serde_json::from_str(
            r#"{"session_id":"s","doc_path":"d","last_turn_id":"t","updated_at":1}"#,
        )
        .unwrap();
        assert_eq!(state.preflight_admitted, None);
        assert_eq!(state.preflight_refusal_reason, None);
        assert_eq!(state.preflight_no_changes, None);
    }

    fn chat_input(dir: &tempfile::TempDir, turn_id: &str, prompt: &str) -> UserPromptSubmitInput {
        UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: turn_id.to_string(),
            cwd: dir.path().display().to_string(),
            prompt: prompt.to_string(),
        }
    }

    /// GH #125 (`#chatprompt`): a preset key typed in chat in a document-bound
    /// session is recorded, then reported on the next trigger while the
    /// document does not carry it.
    #[test]
    fn chat_prompt_in_a_bound_session_is_reported_on_the_next_trigger() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");

        let chat = chat_input(&dir, "turn-2", "#upgrade");
        apply_user_prompt_submit(&chat).unwrap();
        let noted = note_chat_prompt_with_id(&chat).unwrap().unwrap();
        assert_eq!(noted.document, doc);
        assert_eq!(noted.surrogate_id.len(), 12);
        assert!(
            noted
                .surrogate_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        );

        let trigger = chat_input(&dir, "turn-3", &format!("agent-doc {}", doc.display()));
        apply_user_prompt_submit(&trigger).unwrap();
        assert_eq!(
            note_chat_prompt(&trigger).unwrap(),
            None,
            "a trigger is not chat"
        );
        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            unrecorded_chat_prompts(&trigger, &doc, &content).unwrap(),
            vec!["#upgrade".to_string()]
        );
        let entries = unrecorded_chat_prompt_entries(&trigger, &doc, &content).unwrap();
        assert_eq!(entries[0].surrogate_id, noted.surrogate_id);

        // Reported on exactly one admitted cycle.
        clear_chat_prompt_ledger(&trigger, &doc).unwrap();
        assert!(
            unrecorded_chat_prompts(&trigger, &doc, &content)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn repeated_chat_prompt_turns_receive_distinct_surrogate_ids() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");

        let first = chat_input(&dir, "turn-2", "same words");
        apply_user_prompt_submit(&first).unwrap();
        let first_id = note_chat_prompt_with_id(&first)
            .unwrap()
            .unwrap()
            .surrogate_id;

        let second = chat_input(&dir, "turn-3", "same words");
        apply_user_prompt_submit(&second).unwrap();
        let second_id = note_chat_prompt_with_id(&second)
            .unwrap()
            .unwrap()
            .surrogate_id;

        assert_ne!(first_id, second_id);
        let entries = ledger_entries(&dir, &doc);
        assert_eq!(
            entries.len(),
            1,
            "duplicate text remains ledger-deduplicated"
        );
        assert_eq!(entries[0].surrogate_id, second_id);
    }

    fn ledger_entries(dir: &tempfile::TempDir, doc: &Path) -> Vec<ChatPromptEntry> {
        let roots = tracking_roots(dir.path(), Some(doc));
        load_chat_prompt_ledger(&roots, "codex-session")
            .unwrap()
            .map(|ledger| ledger.prompts)
            .unwrap_or_default()
    }

    /// GH #125 gap 3: once the document records a prompt (the canonical
    /// `> **Chat prompt (#chatprompt):**` line counts) the ledger forgets it,
    /// durably, instead of re-reporting it on every later trigger.
    #[test]
    fn a_recorded_chat_prompt_is_cleared_from_the_ledger() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");
        let chat = chat_input(&dir, "turn-2", "#upgrade");
        apply_user_prompt_submit(&chat).unwrap();
        note_chat_prompt(&chat).unwrap();
        assert_eq!(ledger_entries(&dir, &doc).len(), 1);

        let content = fs::read_to_string(&doc).unwrap();
        let recorded = format!("{content}\n> **Chat prompt (#chatprompt):** #upgrade\n");
        let trigger = chat_input(&dir, "turn-3", &format!("agent-doc {}", doc.display()));
        assert!(
            unrecorded_chat_prompts(&trigger, &doc, &recorded)
                .unwrap()
                .is_empty()
        );
        assert!(
            ledger_entries(&dir, &doc).is_empty(),
            "the recorded prompt must leave the ledger, not just the notice"
        );
        assert!(
            unrecorded_chat_prompts(&trigger, &doc, &content)
                .unwrap()
                .is_empty(),
            "a later trigger must not re-report the recorded prompt"
        );
    }

    /// GH #125 gap 3: a `<task-notification>` that a pre-filter binary wrote
    /// into the ledger kept reappearing on every later trigger. It is purged
    /// retroactively, as is a bare-string (0.35.448) ledger entry.
    #[test]
    fn harness_envelopes_already_in_a_ledger_are_purged_retroactively() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let roots = tracking_roots(dir.path(), Some(&doc));
        let legacy = serde_json::json!({
            "doc_path": doc.display().to_string(),
            "prompts": [
                "<task-notification>\n<task-id>af0c40c5</task-id>\n<status>completed</status>\n</task-notification>",
                "#upgrade",
            ],
        });
        for root in &roots {
            let conn = agent_doc_sqlite::state_store::open_state_db(root).unwrap();
            agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
                &conn,
                &chat_prompt_ledger_key("codex-session"),
                &legacy.to_string(),
                0,
            )
            .unwrap();
        }
        let trigger = chat_input(&dir, "turn-3", &format!("agent-doc {}", doc.display()));
        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            unrecorded_chat_prompts(&trigger, &doc, &content).unwrap(),
            vec!["#upgrade".to_string()]
        );
        let entries = ledger_entries(&dir, &doc);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].text, "#upgrade");
    }

    /// GH #139: a Codex collaboration hand-back is model output, not operator
    /// chat intent. It must never enter the chat-prompt ledger that preempts a
    /// queue drain on the next trigger.
    #[test]
    fn subagent_handback_is_not_recorded_as_operator_chat() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");

        let handback = chat_input(
            &dir,
            "turn-2",
            "<agent-message from=\"/root/worker\">\nSubagent hand-back: done.\n</agent-message>\nThis is model output, NOT a message from the user.",
        );
        apply_user_prompt_submit(&handback).unwrap();
        assert_eq!(note_chat_prompt(&handback).unwrap(), None);
        assert!(ledger_entries(&dir, &doc).is_empty());
    }

    /// GH #125 gap 3: TTL, the closeout of the turn's response, and the cap.
    #[test]
    fn ledger_prune_drops_expired_closed_out_and_overflow_entries() {
        use agent_doc_prompt_contract::chat_prompt::CHAT_PROMPT_LEDGER_TTL_SECS;
        let now = 1_000_000;
        let entry = |text: &str, noted_at: u64| ChatPromptEntry {
            text: text.to_string(),
            noted_at,
            turn_id: String::new(),
            surrogate_id: String::new(),
        };
        let mut ledger = ChatPromptLedger {
            doc_path: "doc.md".to_string(),
            prompts: vec![
                entry("expired", now - CHAT_PROMPT_LEDGER_TTL_SECS - 1),
                entry("answered", now - 100),
                entry("fresh", now - 10),
            ],
        };
        // A response cycle opened at `now - 50` committed: it closed out the
        // turn noted at `now - 100`, not the one noted after it opened.
        assert!(prune_chat_prompt_ledger(
            &mut ledger,
            now,
            ChatPromptPruneFacts {
                document: None,
                committed_response_cycle_started_at: Some(now - 50),
            },
        ));
        assert_eq!(
            ledger
                .prompts
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["fresh"]
        );

        ledger.prompts = (0..CHAT_PROMPT_LEDGER_CAP + 3)
            .map(|i| entry(&format!("prompt {i}"), now))
            .collect();
        assert!(prune_chat_prompt_ledger(
            &mut ledger,
            now,
            ChatPromptPruneFacts::default()
        ));
        assert_eq!(ledger.prompts.len(), CHAT_PROMPT_LEDGER_CAP);
        assert_eq!(ledger.prompts[0].text, "prompt 3", "the newest are kept");
        assert!(!prune_chat_prompt_ledger(
            &mut ledger,
            now,
            ChatPromptPruneFacts::default()
        ));

        // A cycle that opened in the same second as the prompt does not order
        // the two: the chat prompt may have arrived right after a fast
        // closeout, so it stays unanswered.
        ledger.prompts = vec![entry("same second", now - 50)];
        assert!(!prune_chat_prompt_ledger(
            &mut ledger,
            now,
            ChatPromptPruneFacts {
                document: None,
                committed_response_cycle_started_at: Some(now - 50),
            },
        ));
        assert_eq!(ledger.prompts.len(), 1);
    }

    #[test]
    fn chat_prompt_without_a_bound_document_is_not_recorded() {
        let dir = setup_project();
        let chat = chat_input(&dir, "turn-1", "#upgrade");
        apply_user_prompt_submit(&chat).unwrap();
        assert_eq!(note_chat_prompt(&chat).unwrap(), None);

        // Harness slash commands are never chat prompts, even when bound.
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-2");
        let clear = chat_input(&dir, "turn-3", "/clear");
        apply_user_prompt_submit(&clear).unwrap();
        assert_eq!(note_chat_prompt(&clear).unwrap(), None);
    }

    #[test]
    fn ordinary_prompt_ignores_stale_nonexistent_document_binding() {
        let dir = setup_project();
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                session_id: "codex-session".to_string(),
                identity_origin: SessionIdentityOrigin::HarnessHook,
                harness: None,
                doc_path: dir.path().join("session-check").display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: "agent-doc session-check tasks/frontend.md".to_string(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: now_secs(),
            },
        )
        .unwrap();

        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "What is going on? I cannot run anything".to_string(),
        })
        .unwrap();

        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_turn_id, "turn-1");
    }

    #[test]
    fn exact_same_turn_trigger_reuses_admitted_open_preflight() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let input = UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };

        apply_user_prompt_submit(&input).unwrap();
        let content = fs::read_to_string(&doc).unwrap();
        let cycle = agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content))
            .unwrap();
        record_preflight_admission(&input, true).unwrap();

        assert_eq!(
            same_turn_admitted_invocation(&input).unwrap(),
            Some(SameTurnAdmittedInvocation {
                doc_path: doc,
                cycle_id: cycle.cycle_id,
                kind: SameTurnRepeatKind::OpenPreflight,
            })
        );
    }

    /// `#fixrunturn` (infra.md, 2026-10-12): Run Agent Doc steered the exact
    /// trigger into the Codex turn while that turn's own finalize had the cycle
    /// at `write_applied`. The repeat must keep the turn's admission instead of
    /// falling through to a fresh preflight that refuses against its own
    /// in-flight closeout and fences the Stop hook's continuation.
    #[test]
    fn exact_same_turn_trigger_during_own_closeout_is_coalesced_not_refused() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let input = UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };
        apply_user_prompt_submit(&input).unwrap();
        let content = fs::read_to_string(&doc).unwrap();
        let cycle = agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content))
            .unwrap();
        record_preflight_admission(&input, true).unwrap();

        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&content),
            Some(&content),
            "sha-response",
            None,
        )
        .unwrap();
        assert_eq!(
            same_turn_admitted_invocation(&input).unwrap(),
            Some(SameTurnAdmittedInvocation {
                doc_path: doc.clone(),
                cycle_id: cycle.cycle_id.clone(),
                kind: SameTurnRepeatKind::CloseoutInFlight {
                    phase: agent_doc_turn::CyclePhase::ResponseCaptured,
                },
            })
        );

        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&content),
            Some(&content),
        )
        .unwrap();
        let repeat = same_turn_admitted_invocation(&input).unwrap().unwrap();
        assert_eq!(
            repeat.kind,
            SameTurnRepeatKind::CloseoutInFlight {
                phase: agent_doc_turn::CyclePhase::WriteApplied,
            }
        );
        assert_eq!(repeat.kind.as_str(), "same_turn_repeat_closeout_in_flight");

        // The coalesced repeat leaves the admitted exact-thread binding intact,
        // which is what lets the Stop hook own the continuation.
        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.preflight_admitted, Some(true));
        assert_eq!(state.last_turn_id, "turn-1");
    }

    #[test]
    fn same_turn_repeat_classification_covers_every_cycle_phase() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let content = fs::read_to_string(&doc).unwrap();
        let open = agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content))
            .unwrap();
        assert_eq!(
            classify_same_turn_repeat(&open),
            Some(SameTurnRepeatKind::OpenPreflight)
        );
        for phase in [
            agent_doc_turn::CyclePhase::ResponseCaptured,
            agent_doc_turn::CyclePhase::WriteApplied,
        ] {
            let mut cycle = open.clone();
            cycle.phase = phase;
            cycle.last_event = phase.as_str().to_string();
            cycle.capture_id = Some(cycle.cycle_id.clone());
            cycle.response_sha256 = Some("sha".to_string());
            assert_eq!(
                classify_same_turn_repeat(&cycle),
                Some(SameTurnRepeatKind::CloseoutInFlight { phase })
            );
        }
        // Terminal cycles stay on ordinary admission: a fresh preflight admits.
        for phase in [
            agent_doc_turn::CyclePhase::Committed,
            agent_doc_turn::CyclePhase::Abandoned,
        ] {
            let mut cycle = open.clone();
            cycle.phase = phase;
            cycle.last_event = phase.as_str().to_string();
            assert_eq!(classify_same_turn_repeat(&cycle), None);
        }
        // A `preflight_started` phase that already moved past the bare
        // admission event is neither shape; stay fail-closed.
        let mut drifted = open.clone();
        drifted.last_event = "preflight_queue_maintenance".to_string();
        assert_eq!(classify_same_turn_repeat(&drifted), None);
    }

    #[test]
    fn same_turn_reuse_rejects_changed_prompt_turn_or_refused_admission() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let input = UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };
        apply_user_prompt_submit(&input).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, None, None).unwrap();
        record_preflight_admission(&input, true).unwrap();

        let mut changed = input.clone();
        changed.turn_id = "turn-2".to_string();
        assert!(same_turn_admitted_invocation(&changed).unwrap().is_none());
        changed = input.clone();
        changed.prompt.push_str(" again");
        assert!(same_turn_admitted_invocation(&changed).unwrap().is_none());

        record_preflight_admission(&input, false).unwrap();
        assert!(same_turn_admitted_invocation(&input).unwrap().is_none());
    }

    #[test]
    fn claude_user_prompt_payload_may_omit_turn_id() {
        let input: UserPromptSubmitInput = serde_json::from_value(serde_json::json!({
            "session_id": "claude-session",
            "cwd": "/tmp/project",
            "prompt": "/agent-doc task.md",
            "hook_event_name": "UserPromptSubmit"
        }))
        .unwrap();

        assert_eq!(input.turn_id, "");
        assert_eq!(input.session_id, "claude-session");
    }

    #[test]
    fn user_prompt_submit_does_not_track_ambient_ancestor_root() {
        let ambient = tempfile::tempdir().unwrap();
        fs::create_dir_all(ambient.path().join(".agent-doc")).unwrap();
        let project = ambient.path().join("project");
        fs::create_dir_all(project.join(".agent-doc")).unwrap();
        let doc = project.join("task.md");
        fs::write(&doc, "---\nsession: sid\n---\n\n## User\n\nHello\n").unwrap();

        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: project.display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        })
        .unwrap();

        let project_state = load_state(&project, "codex-session").unwrap();
        let ambient_state = load_state(ambient.path(), "codex-session").unwrap();
        assert!(
            project_state.is_some(),
            "nearest project root should receive Codex hook state"
        );
        assert!(
            ambient_state.is_none(),
            "ambient ancestor .agent-doc roots must not receive shared hook state"
        );
    }

    #[test]
    fn user_prompt_submit_tracks_same_line_agent_doc_body() {
        let dir = setup_project();
        let doc = write_doc(&dir);

        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {} #code-review", doc.display()),
        })
        .unwrap();

        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(PathBuf::from(&state.doc_path), doc);
        assert_eq!(
            state.last_prompt,
            format!("agent-doc {} #code-review", doc.display())
        );

        let _lock = agent_doc_harness::prompt_source::TEST_ENV_LOCK.lock();
        let prev = std::env::var("CODEX_THREAD_ID").ok();
        unsafe { std::env::set_var("CODEX_THREAD_ID", "codex-session") };
        let loaded = agent_doc_harness::prompt_source::prompt_body_for_file(
            &doc,
            load_prompt_for_current_session,
        )
        .unwrap();
        if let Some(value) = prev {
            unsafe { std::env::set_var("CODEX_THREAD_ID", value) };
        } else {
            unsafe { std::env::remove_var("CODEX_THREAD_ID") };
        }

        assert_eq!(loaded, Some("#code-review".to_string()));
    }

    #[test]
    fn resolve_agent_doc_path_prefers_real_invocation_after_instruction_preamble() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let prompt = format!(
            "# AGENTS.md instructions for {}\n\
\n\
```\n\
agent-doc <FILE>\n\
agent-doc compact <FILE>\n\
```\n\
\n\
Use the harness-native entrypoint below.\n\
\n\
agent-doc {}\n",
            dir.path().display(),
            doc.display()
        );

        let resolved = resolve_agent_doc_path(&prompt, dir.path()).expect("doc path");

        assert_eq!(resolved, doc);
    }

    #[test]
    fn resolve_agent_doc_path_accepts_session_invocation_with_trailing_body() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let prompt = format!("agent-doc {} #agent-doc-bug", doc.display());

        let resolved = resolve_agent_doc_path(&prompt, dir.path()).expect("doc path");

        assert_eq!(resolved, doc);
    }

    #[test]
    fn load_prompt_for_current_session_uses_codex_thread_id() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");

        let _lock = agent_doc_harness::prompt_source::TEST_ENV_LOCK.lock();
        let prev = std::env::var("CODEX_THREAD_ID").ok();
        unsafe { std::env::set_var("CODEX_THREAD_ID", "codex-session") };
        let loaded = load_prompt_for_current_session(&doc).unwrap();
        if let Some(value) = prev {
            unsafe { std::env::set_var("CODEX_THREAD_ID", value) };
        } else {
            unsafe { std::env::remove_var("CODEX_THREAD_ID") };
        }

        assert_eq!(loaded, Some(format!("agent-doc {}", doc.display())));
    }

    #[test]
    fn load_latest_prompt_for_file_picks_most_recent_matching_state() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let root = project_root_for(dir.path()).unwrap();

        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session-old".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: format!("agent-doc {}", doc.display()),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 10,
            },
        )
        .unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session-new".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-2".to_string(),
                last_prompt: "/clear".to_string(),
                last_auto_queue_head: None,
                last_context_clear_at: Some(20),
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        let loaded = load_latest_prompt_for_file(&doc).unwrap();
        assert_eq!(loaded.as_deref(), Some("/clear"));
    }

    #[test]
    fn resume_id_owner_for_file_detects_a_foreign_hook_binding() {
        let dir = setup_project();
        let current = write_doc(&dir);
        let owner = dir.path().join("tasks").join("owner.md");
        std::fs::create_dir_all(owner.parent().unwrap()).unwrap();
        std::fs::write(&owner, "---\nagent_doc_format: template\n---\n").unwrap();
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "shared-codex-session".to_string(),
                doc_path: owner.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: String::new(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        assert_eq!(
            resume_id_owner_for_file(&current, "shared-codex-session").unwrap(),
            Some(owner.canonicalize().unwrap().display().to_string())
        );
    }

    #[test]
    fn resume_id_owner_for_file_allows_the_same_document_binding() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "owned-codex-session".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: String::new(),
                last_auto_queue_head: None,
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        assert_eq!(
            resume_id_owner_for_file(&doc, "owned-codex-session").unwrap(),
            None
        );
    }

    #[test]
    fn load_latest_prompt_for_file_skips_malformed_ledger_rows() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let root = project_root_for(dir.path()).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
        agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
            &conn,
            &format!("{CODEX_HOOK_SESSION_PREFIX}bad"),
            "{",
            1,
        )
        .unwrap();

        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session-good".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: "/clear".to_string(),
                last_auto_queue_head: None,
                last_context_clear_at: Some(20),
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        let loaded = load_latest_prompt_for_file(&doc).unwrap();
        assert_eq!(loaded.as_deref(), Some("/clear"));
    }

    #[test]
    fn external_clear_records_prompt_without_replacing_codex_resume_identity() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");
        record_external_prompt_for_file(&doc, "document-session", "/clear").unwrap();
        let mut external = load_state(dir.path(), "document-session").unwrap().unwrap();
        external.updated_at += 1;
        save_state(dir.path(), &external).unwrap();

        assert_eq!(
            load_latest_prompt_for_file(&doc).unwrap().as_deref(),
            Some("/clear")
        );
        let resume = load_latest_prompt_state_for_file(&doc).unwrap().unwrap();
        assert_eq!(resume.session_id, "codex-session");
        let args = agent_doc_harness::HarnessConfig::codex()
            .exact_resume_args(&[], &resume.session_id)
            .unwrap()
            .unwrap();
        assert!(args.iter().any(|arg| arg == "codex-session"));
        assert!(!args.iter().any(|arg| arg == "document-session"));

        // Replaying a legacy external row (no provenance field) also cannot
        // override the real thread, even though it is the newest prompt.
        let mut legacy = serde_json::to_value(&external).unwrap();
        legacy.as_object_mut().unwrap().remove("identity_origin");
        let legacy: SessionState = serde_json::from_value(legacy).unwrap();
        save_state(dir.path(), &legacy).unwrap();
        assert_eq!(
            load_latest_prompt_state_for_file(&doc)
                .unwrap()
                .unwrap()
                .session_id,
            "codex-session"
        );
    }

    /// Claude Code and Codex share this ledger. A row the
    /// Claude hook wrote must never be the Codex resume projection, even when it
    /// is the newest binding for the document; the tag survives parking and a
    /// legacy row without the field still parses.
    #[test]
    fn codex_resume_projection_skips_claude_tagged_bindings() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "turn-1");
        let codex = load_state(dir.path(), "codex-session").unwrap().unwrap();
        assert_eq!(codex.harness, Some(HookHarness::Codex));

        apply_user_prompt_submit_for_harness(
            &UserPromptSubmitInput {
                session_id: "claude-session".into(),
                turn_id: String::new(),
                cwd: dir.path().display().to_string(),
                prompt: format!("agent-doc {}", doc.display()),
            },
            HookHarness::Claude,
        )
        .unwrap();
        let mut claude = load_state(dir.path(), "claude-session").unwrap().unwrap();
        assert_eq!(claude.harness, Some(HookHarness::Claude));
        claude.updated_at = codex.updated_at + 10;
        save_state(dir.path(), &claude).unwrap();
        assert_eq!(
            parked_session_state(&claude, claude.updated_at).harness,
            Some(HookHarness::Claude)
        );

        assert_eq!(
            load_latest_prompt_state_for_file(&doc)
                .unwrap()
                .unwrap()
                .session_id,
            "codex-session",
            "the newer Claude binding must not become a Codex resume id"
        );
        // Ownership lookups still see every harness's binding.
        assert_eq!(
            load_latest_state_for_file(&doc)
                .unwrap()
                .unwrap()
                .session_id,
            "claude-session"
        );

        let mut legacy = serde_json::to_value(&codex).unwrap();
        legacy.as_object_mut().unwrap().remove("harness");
        let legacy: SessionState = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.harness, None);
        assert!(legacy.recorded_by_codex_or_legacy());
        assert!(!claude.recorded_by_codex_or_legacy());
    }

    #[test]
    fn turnless_hook_and_parked_hook_retain_harness_identity() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        track_doc(&dir, &doc, "");
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".into(),
            turn_id: String::new(),
            cwd: dir.path().display().to_string(),
            prompt: "/clear".into(),
        })
        .unwrap();
        let hook = load_state(dir.path(), "codex-session").unwrap().unwrap();
        assert!(hook.has_harness_identity());
        let parked = parked_session_state(&hook, hook.updated_at + 1);
        save_state(dir.path(), &parked).unwrap();
        record_external_prompt_for_file(&doc, "document-session", "/new").unwrap();
        assert_eq!(
            load_latest_prompt_state_for_file(&doc)
                .unwrap()
                .unwrap()
                .session_id,
            "codex-session"
        );
    }

    #[test]
    fn document_without_a_hook_cannot_resume_an_external_prompt_identity() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        record_external_prompt_for_file(&doc, "document-session", "/clear").unwrap();
        assert!(load_latest_prompt_state_for_file(&doc).unwrap().is_none());
        assert_eq!(
            load_latest_prompt_for_file(&doc).unwrap().as_deref(),
            Some("/clear")
        );
    }

    #[test]
    fn prompt_requests_clear_matches_only_exact_builtin() {
        assert!(prompt_requests_clear("/clear"));
        assert!(prompt_requests_clear("  /clear  "));
        assert!(prompt_requests_clear("/new"));
        assert!(!prompt_requests_clear("agent-doc tasks/foo.md"));
        assert!(!prompt_requests_clear("/clear please"));
    }
}
