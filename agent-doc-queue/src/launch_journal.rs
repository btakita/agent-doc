//! Progress journal of a launched cross-vendor worker (`#agentownagent`).
//!
//! `agent-doc queue launch` runs another vendor's harness headless with
//! structured output (`codex exec --json`, `claude -p --output-format
//! stream-json`). The coordinator cannot see that child the way it sees a
//! native subagent, so the launcher keeps one bounded journal per attempt:
//! a `start` record naming the attempt, one `step` / `message` record per
//! child event that carries progress, the latest claim `heartbeat`, and one
//! `exit` record with the attempt's result class. `agent-doc queue watch`
//! streams it one short line per event, and the pool view reads its current
//! step and freshness.
//!
//! This module is the pure half: the record types, the bound, the per-event
//! summaries, and the watch line. Reading and writing the file is
//! `agent_doc_queue_io::launch_journal_io`.

use serde::{Deserialize, Serialize};

/// The most characters one record's `text` carries.
pub const JOURNAL_TEXT_MAX_CHARS: usize = 160;

/// The most `step` / `message` records a journal keeps; older ones are
/// dropped (the `start`, latest `heartbeat` and `exit` records always stay).
pub const JOURNAL_RECENT_MAX: usize = 64;

/// The file suffix of a launch journal.
pub const JOURNAL_SUFFIX: &str = ".journal.jsonl";

/// What a journal record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalKind {
    /// The launch bound its worker and started the child.
    Start,
    /// One tool call or step of the child.
    Step,
    /// The child's latest assistant message (first line).
    Message,
    /// The launcher renewed the claim heartbeat; proof of life, not progress.
    Heartbeat,
    /// The attempt ended; [`JournalRecord::class`] says how.
    Exit,
}

impl JournalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Step => "step",
            Self::Message => "message",
            Self::Heartbeat => "heartbeat",
            Self::Exit => "exit",
        }
    }
}

/// How a launched attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchExitClass {
    /// The final message was fed to `queue report-complete`.
    Reported,
    /// The worker finished, but its report is owed to the coordinator.
    ReportOwed,
    /// The worker ended without a result (frozen), or its launcher is gone.
    Stopped,
}

impl LaunchExitClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::ReportOwed => "report_owed",
            Self::Stopped => "stopped",
        }
    }
}

/// The attempt a journal belongs to, carried by its `start` record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchHeader {
    /// The session document, absolute.
    pub file: String,
    /// The claimed item text.
    pub item: String,
    /// The claim's item handle (what `--item` takes).
    pub handle: String,
    pub owner: String,
    pub generation: u64,
    /// The worker harness (`claude`, `codex`).
    pub harness: String,
    /// `queue-launch:<harness>:<pid>`.
    pub worker_id: String,
    /// The launcher process, which supervises the child for its whole life.
    pub pid: u32,
}

/// One journal line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    /// Monotonic within the attempt; a watcher resumes after the last seen.
    pub seq: u64,
    /// Unix seconds.
    pub at: u64,
    pub kind: JournalKind,
    /// One line, at most [`JOURNAL_TEXT_MAX_CHARS`] characters.
    pub text: String,
    /// Set on the `exit` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<LaunchExitClass>,
    /// Set on the `start` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<LaunchHeader>,
}

/// The bounded journal of one launch attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchJournal {
    records: Vec<JournalRecord>,
    next_seq: u64,
}

impl LaunchJournal {
    /// A journal whose `start` record names `header`.
    pub fn start(header: LaunchHeader, at: u64, text: &str) -> Self {
        let mut journal = Self::default();
        journal.push_record(JournalRecord {
            seq: 0,
            at,
            kind: JournalKind::Start,
            text: one_line(text),
            class: None,
            launch: Some(header),
        });
        journal
    }

    /// Parse a journal file's text. Lines that are not records are skipped,
    /// so a torn final line never hides the rest.
    pub fn parse(text: &str) -> Self {
        let records: Vec<JournalRecord> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let next_seq = records
            .iter()
            .map(|record| record.seq + 1)
            .max()
            .unwrap_or(0);
        Self { records, next_seq }
    }

    /// The journal as JSON lines.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for record in &self.records {
            match serde_json::to_string(record) {
                Ok(line) => {
                    out.push_str(&line);
                    out.push('\n');
                }
                Err(err) => {
                    eprintln!("[queue] launch journal: cannot serialize a record: {err}");
                }
            }
        }
        out
    }

    /// Append one record and keep the bound: a `heartbeat` replaces the
    /// previous one, and only the last [`JOURNAL_RECENT_MAX`] step/message
    /// records stay. Returns the record's `seq`.
    pub fn push(
        &mut self,
        at: u64,
        kind: JournalKind,
        text: &str,
        class: Option<LaunchExitClass>,
    ) -> u64 {
        self.push_record(JournalRecord {
            seq: 0,
            at,
            kind,
            text: one_line(text),
            class,
            launch: None,
        })
    }

    fn push_record(&mut self, mut record: JournalRecord) -> u64 {
        record.seq = self.next_seq;
        self.next_seq += 1;
        if record.kind == JournalKind::Heartbeat {
            self.records
                .retain(|existing| existing.kind != JournalKind::Heartbeat);
        }
        let seq = record.seq;
        self.records.push(record);
        let progress = |record: &JournalRecord| {
            matches!(record.kind, JournalKind::Step | JournalKind::Message)
        };
        let excess = self
            .records
            .iter()
            .filter(|record| progress(record))
            .count()
            .saturating_sub(JOURNAL_RECENT_MAX);
        if excess > 0 {
            let mut dropped = 0;
            self.records.retain(|record| {
                if dropped < excess && progress(record) {
                    dropped += 1;
                    false
                } else {
                    true
                }
            });
        }
        seq
    }

    pub fn records(&self) -> &[JournalRecord] {
        &self.records
    }

    /// The attempt this journal belongs to.
    pub fn header(&self) -> Option<&LaunchHeader> {
        self.records
            .iter()
            .find_map(|record| record.launch.as_ref())
    }

    /// The `exit` record, once the attempt ended.
    pub fn exit(&self) -> Option<&JournalRecord> {
        self.records
            .iter()
            .find(|record| record.kind == JournalKind::Exit)
    }

    /// Unix seconds of the newest record of any kind (heartbeats included).
    pub fn last_event_at(&self) -> Option<u64> {
        self.records.iter().map(|record| record.at).max()
    }

    /// The newest step or message: what the worker is doing now.
    pub fn current_step(&self) -> Option<&str> {
        self.records
            .iter()
            .rev()
            .find(|record| matches!(record.kind, JournalKind::Step | JournalKind::Message))
            .map(|record| record.text.as_str())
    }

    /// Records a watcher prints after `last_seen` (exclusive): every kind
    /// except heartbeats, which are proof of life, not progress.
    pub fn progress_after(&self, last_seen: Option<u64>) -> Vec<&JournalRecord> {
        self.records
            .iter()
            .filter(|record| last_seen.is_none_or(|seen| record.seq > seen))
            .filter(|record| record.kind != JournalKind::Heartbeat)
            .collect()
    }

    /// The highest `seq` recorded.
    pub fn last_seq(&self) -> Option<u64> {
        self.records.iter().map(|record| record.seq).max()
    }
}

/// `text`'s first non-empty line with whitespace collapsed, cut to
/// [`JOURNAL_TEXT_MAX_CHARS`] characters (ending in `…` when cut).
pub fn one_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, JOURNAL_TEXT_MAX_CHARS)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The journal's file name for an attempt: `<item slug>-g<N>.journal.jsonl`.
pub fn journal_file_name(item: &str, generation: u64) -> String {
    format!("{}-g{generation}{JOURNAL_SUFFIX}", attempt_slug(item))
}

/// The file-name slug of a launched item (shared with its report and log).
pub fn attempt_slug(item: &str) -> String {
    let mut out = String::new();
    for ch in item.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The journal records one structured child event line becomes: none for an
/// event that carries no progress (thread/turn bookkeeping, reasoning, tool
/// results), one per tool call or step, one for an assistant message.
pub fn summarize_event(harness: &str, line: &str) -> Vec<(JournalKind, String)> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return Vec::new();
    };
    match harness {
        "codex" => summarize_codex_event(&json),
        "claude" => summarize_claude_event(&json),
        "grok" if str_field(&json, "type") == Some("result") => str_field(&json, "text")
            .into_iter()
            .map(|text| (JournalKind::Message, text.to_string()))
            .collect(),
        "opencode" => summarize_opencode_event(&json),
        _ => Vec::new(),
    }
    .into_iter()
    .filter(|(_, text)| !text.trim().is_empty())
    .map(|(kind, text)| (kind, one_line(&text)))
    .collect()
}

fn str_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// `opencode run --format json`: assistant text, tool use and errors.
fn summarize_opencode_event(json: &serde_json::Value) -> Vec<(JournalKind, String)> {
    let part = &json["part"];
    match str_field(json, "type") {
        Some("text") => {
            str_field(part, "text").map(|text| (JournalKind::Message, text.to_string()))
        }
        Some("tool_use") => {
            str_field(part, "tool").map(|tool| (JournalKind::Step, format!("tool: {tool}")))
        }
        Some("error") => str_field(&json["error"]["data"], "message")
            .or_else(|| str_field(&json["error"], "message"))
            .map(|error| (JournalKind::Step, format!("error: {error}"))),
        _ => None,
    }
    .into_iter()
    .collect()
}

/// `codex exec --json`: `item.started` / `item.completed` / `turn.failed` /
/// `error` events.
fn summarize_codex_event(json: &serde_json::Value) -> Vec<(JournalKind, String)> {
    let event = str_field(json, "type").unwrap_or("");
    let item = json.get("item").unwrap_or(&serde_json::Value::Null);
    let item_type = str_field(item, "type").unwrap_or("");
    let step = |text: String| vec![(JournalKind::Step, text)];
    match (event, item_type) {
        ("item.started", "command_execution") => step(format!(
            "run: {}",
            str_field(item, "command").unwrap_or("command")
        )),
        ("item.completed", "command_execution") => {
            match item.get("exit_code").and_then(|code| code.as_i64()) {
                Some(code) if code != 0 => step(format!(
                    "failed (exit {code}): {}",
                    str_field(item, "command").unwrap_or("command")
                )),
                _ => Vec::new(),
            }
        }
        ("item.started", "mcp_tool_call") => step(format!(
            "tool: {}.{}",
            str_field(item, "server").unwrap_or("mcp"),
            str_field(item, "tool").unwrap_or("tool")
        )),
        ("item.started" | "item.completed", "web_search") => match str_field(item, "query") {
            Some(query) if event == "item.started" => step(format!("search: {query}")),
            _ => Vec::new(),
        },
        ("item.completed", "file_change") => {
            let paths = item
                .get("changes")
                .and_then(|changes| changes.as_array())
                .map(|changes| {
                    changes
                        .iter()
                        .filter_map(|change| str_field(change, "path"))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            step(format!(
                "edit: {}",
                if paths.is_empty() { "files" } else { &paths }
            ))
        }
        ("item.completed", "agent_message") => str_field(item, "text")
            .map(|text| vec![(JournalKind::Message, text.to_string())])
            .unwrap_or_default(),
        ("item.completed", "error") => step(format!(
            "error: {}",
            str_field(item, "message").unwrap_or("error")
        )),
        ("turn.failed", _) => step(format!(
            "error: {}",
            json.get("error")
                .and_then(|error| str_field(error, "message"))
                .unwrap_or("turn failed")
        )),
        ("error", _) => step(format!(
            "error: {}",
            str_field(json, "message").unwrap_or("error")
        )),
        _ => Vec::new(),
    }
}

/// `claude -p --output-format stream-json --verbose`: the `system` init
/// event and each `assistant` message's `tool_use` / `text` blocks.
fn summarize_claude_event(json: &serde_json::Value) -> Vec<(JournalKind, String)> {
    match str_field(json, "type").unwrap_or("") {
        "system" if str_field(json, "subtype") == Some("init") => vec![(
            JournalKind::Step,
            match str_field(json, "model") {
                Some(model) => format!("session started ({model})"),
                None => "session started".to_string(),
            },
        )],
        "assistant" => json
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(|content| content.as_array())
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| match str_field(block, "type")? {
                        "tool_use" => {
                            let name = str_field(block, "name").unwrap_or("tool");
                            let input = block.get("input").unwrap_or(&serde_json::Value::Null);
                            let detail = [
                                "command",
                                "file_path",
                                "path",
                                "pattern",
                                "url",
                                "query",
                                "description",
                            ]
                            .iter()
                            .find_map(|key| str_field(input, key));
                            Some((
                                JournalKind::Step,
                                match detail {
                                    Some(detail) => format!("{name}: {detail}"),
                                    None => name.to_string(),
                                },
                            ))
                        }
                        "text" => str_field(block, "text")
                            .map(|text| (JournalKind::Message, text.to_string())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Claude's and Codex's composer row glyphs.
const COMPOSER_GLYPHS: &[&str] = &["❯", "›"];

/// `#agentownagent`: the worker's latest visible activity in a plain
/// (ANSI-free) pane capture of an interactive TUI: the last meaningful line
/// above the composer row. Busy-timer lines (`esc to interrupt`), rules and
/// blank lines are skipped, so a ticking timer never reads as a new step.
pub fn pane_activity_line(plain: &str, prompt_patterns: &[String]) -> Option<String> {
    let lines: Vec<&str> = plain.lines().collect();
    // The composer glyphs first: a footer row can also start with a prompt
    // pattern (Claude's `⏵⏵ accept edits on`), and it sits below the composer.
    let composer = COMPOSER_GLYPHS
        .iter()
        .copied()
        .chain(prompt_patterns.iter().map(String::as_str))
        .filter(|pattern| !pattern.is_empty())
        .find_map(|pattern| {
            lines
                .iter()
                .rposition(|line| line.trim_start().starts_with(pattern))
        })?;
    lines[..composer]
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| {
            !line.is_empty()
                && line.chars().any(char::is_alphanumeric)
                && !line.to_ascii_lowercase().contains("to interrupt")
        })
        .map(one_line)
}

/// One `queue watch` line: `<harness> <handle>: <kind>: <text>`, with the
/// exit's class.
pub fn watch_line(header: &LaunchHeader, record: &JournalRecord) -> String {
    let handle = truncate_chars(&one_line(&header.handle), 48);
    match (record.kind, record.class) {
        (JournalKind::Exit, Some(class)) => format!(
            "{} {handle}: exit {}: {}",
            header.harness,
            class.as_str(),
            record.text
        ),
        (kind, _) => format!(
            "{} {handle}: {}: {}",
            header.harness,
            kind.as_str(),
            record.text
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> LaunchHeader {
        LaunchHeader {
            file: "/doc.md".to_string(),
            item: "do [#x]".to_string(),
            handle: "do [#x]".to_string(),
            owner: "subagent:x".to_string(),
            generation: 2,
            harness: "codex".to_string(),
            worker_id: "queue-launch:codex:42".to_string(),
            pid: 42,
        }
    }

    #[test]
    fn the_journal_is_bounded_and_round_trips() {
        let mut journal = LaunchJournal::start(header(), 10, "started");
        for index in 0..(JOURNAL_RECENT_MAX + 10) {
            journal.push(11, JournalKind::Step, &format!("step {index}"), None);
            journal.push(12, JournalKind::Heartbeat, "claim refreshed", None);
        }
        journal.push(
            20,
            JournalKind::Exit,
            "reported",
            Some(LaunchExitClass::Reported),
        );
        let kinds = |kind| {
            journal
                .records()
                .iter()
                .filter(|record| record.kind == kind)
                .count()
        };
        assert_eq!(kinds(JournalKind::Start), 1);
        assert_eq!(kinds(JournalKind::Heartbeat), 1);
        assert_eq!(kinds(JournalKind::Step), JOURNAL_RECENT_MAX);
        assert_eq!(kinds(JournalKind::Exit), 1);
        assert_eq!(journal.current_step(), Some("step 73"));
        assert_eq!(journal.header(), Some(&header()));
        assert_eq!(journal.last_event_at(), Some(20));
        let parsed = LaunchJournal::parse(&journal.render());
        assert_eq!(parsed, journal);
        // A torn final line never hides the rest.
        let torn = format!("{}{{\"seq\":", journal.render());
        assert_eq!(LaunchJournal::parse(&torn), journal);
        // Seq keeps rising after a parse.
        let mut resumed = parsed;
        let seq = resumed.push(21, JournalKind::Step, "late", None);
        assert_eq!(Some(seq), resumed.last_seq());
        assert!(seq > journal.last_seq().unwrap());
    }

    #[test]
    fn watchers_see_progress_after_their_last_seq_without_heartbeats() {
        let mut journal = LaunchJournal::start(header(), 1, "started");
        let first = journal.push(2, JournalKind::Step, "run: ls", None);
        journal.push(3, JournalKind::Heartbeat, "claim refreshed", None);
        journal.push(4, JournalKind::Message, "done", None);
        let after: Vec<_> = journal
            .progress_after(Some(first))
            .into_iter()
            .map(|record| record.kind)
            .collect();
        assert_eq!(after, vec![JournalKind::Message]);
        assert_eq!(journal.progress_after(None).len(), 3);
    }

    #[test]
    fn codex_events_summarize_to_one_line_steps() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"t"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.started","item":{"type":"command_execution","command":"bash -lc 'cargo test'","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"bash -lc 'cargo test'","exit_code":0}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"false","exit_code":1}}"#,
            r#"{"type":"item.completed","item":{"type":"reasoning","text":"thinking"}}"#,
            r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"path":"src/a.rs","kind":"update"},{"path":"src/b.rs"}]}}"#,
            r#"{"type":"item.started","item":{"type":"mcp_tool_call","server":"gh","tool":"pr_view"}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"**Summary** fixed it\n\nmore"}}"#,
            r#"{"type":"turn.completed"}"#,
            r#"{"type":"turn.failed","error":{"message":"rate limited"}}"#,
            "not json",
        ];
        let summaries: Vec<_> = lines
            .iter()
            .flat_map(|line| summarize_event("codex", line))
            .collect();
        assert_eq!(
            summaries,
            vec![
                (JournalKind::Step, "run: bash -lc 'cargo test'".to_string()),
                (JournalKind::Step, "failed (exit 1): false".to_string()),
                (JournalKind::Step, "edit: src/a.rs, src/b.rs".to_string()),
                (JournalKind::Step, "tool: gh.pr_view".to_string()),
                (JournalKind::Message, "**Summary** fixed it".to_string()),
                (JournalKind::Step, "error: rate limited".to_string()),
            ]
        );
    }

    #[test]
    fn claude_events_summarize_tool_calls_and_messages() {
        let lines = [
            r#"{"type":"system","subtype":"init","model":"claude-opus"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking."},{"type":"tool_use","name":"Bash","input":{"command":"make check","description":"run"}},{"type":"tool_use","name":"Read","input":{"file_path":"/a.rs"}},{"type":"tool_use","name":"TodoWrite","input":{}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"result","result":"done","is_error":false}"#,
        ];
        let summaries: Vec<_> = lines
            .iter()
            .flat_map(|line| summarize_event("claude", line))
            .collect();
        assert_eq!(
            summaries,
            vec![
                (
                    JournalKind::Step,
                    "session started (claude-opus)".to_string()
                ),
                (JournalKind::Message, "Looking.".to_string()),
                (JournalKind::Step, "Bash: make check".to_string()),
                (JournalKind::Step, "Read: /a.rs".to_string()),
                (JournalKind::Step, "TodoWrite".to_string()),
            ]
        );
    }

    #[test]
    fn pane_activity_is_the_last_line_above_the_composer() {
        let patterns = vec!["❯".to_string(), "›".to_string()];
        let pane = "• Ran cargo test\n  └ ok\n\n✶ Working (3s · esc to interrupt)\n────\n› \n  gpt-5 high · 80% left\n";
        assert_eq!(pane_activity_line(pane, &patterns).as_deref(), Some("└ ok"));
        let claude = vec!["❯".to_string(), "⏵".to_string()];
        let pane = "• Ran cargo test -p sdk\n✶ Generating… (3s · esc to interrupt)\n────\n❯ \n────\n  Opus 4.8 ctx:40%\n  ⏵⏵ accept edits on\n";
        assert_eq!(
            pane_activity_line(pane, &claude).as_deref(),
            Some("• Ran cargo test -p sdk")
        );
        assert_eq!(pane_activity_line("no composer here", &patterns), None);
    }

    #[test]
    fn text_is_one_short_line() {
        let long = "x".repeat(400);
        let line = one_line(&format!("\n\n  {long}\nsecond"));
        assert_eq!(line.chars().count(), JOURNAL_TEXT_MAX_CHARS);
        assert!(line.ends_with('…'));
        assert_eq!(one_line("a   b\tc"), "a b c");
    }

    #[test]
    fn watch_lines_name_the_harness_item_and_kind() {
        let mut journal = LaunchJournal::start(header(), 1, "started");
        journal.push(2, JournalKind::Step, "run: ls", None);
        journal.push(
            3,
            JournalKind::Exit,
            "fed to report-complete",
            Some(LaunchExitClass::Reported),
        );
        let lines: Vec<_> = journal
            .progress_after(Some(0))
            .into_iter()
            .map(|record| watch_line(&header(), record))
            .collect();
        assert_eq!(
            lines,
            vec![
                "codex do [#x]: step: run: ls".to_string(),
                "codex do [#x]: exit reported: fed to report-complete".to_string(),
            ]
        );
    }

    #[test]
    fn file_names_slug_the_item_and_generation() {
        assert_eq!(
            journal_file_name("do [#abc] fix it", 3),
            "do-abc-fix-it-g3.journal.jsonl"
        );
        assert_eq!(attempt_slug("!!!"), "item");
        assert!(attempt_slug(&"x".repeat(200)).len() <= 48);
    }
}
