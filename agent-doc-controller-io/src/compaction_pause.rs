//! Compaction pauses the offered-head nudge (`#offeredheadnudge`).
//!
//! Compaction is required work. A Grok auto-compact often runs for a few
//! minutes, and Claude's compact does the same. That time does not count
//! toward the 90 seconds of no claim progress. The nudge is not sent while
//! compaction is in progress. When it finishes, the 90-second clock starts
//! from zero. The same pause applies to every harness whose compaction this
//! process can see: a `PreCompact` hook (Claude and Grok, and any harness
//! that emits that hook), a `SessionStart` whose source is `compact`, a Grok
//! `auto_compact_completed` / `auto_compact_cancelled` record, or a Claude
//! `compact_boundary` record.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

const KEY_PREFIX: &str = "offered-head-compaction:";
const TAIL_BYTES: u64 = 256 * 1024;
const SCAN_CHUNK_BYTES: u64 = 64 * 1024;

/// A start with no completion this long afterwards is treated as finished.
///
/// Observed compactions finish in a few minutes. This bound only covers a
/// lost end event, so a missing transcript cannot mute the nudge forever.
/// It is not the 90-second idle window and it is not the 5-second idle-watch
/// tick.
pub const COMPACTION_PAUSE_BACKSTOP_SECS: u64 = 15 * 60;

/// What compaction does to the no-claim-progress clock right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionClock {
    /// A compaction is still running. Do not nudge.
    pub in_progress: bool,
    /// When the latest compaction finished. Later than the last nudge, the
    /// 90-second clock starts here.
    pub finished_at_secs: Option<u64>,
}

impl CompactionClock {
    pub const fn idle() -> Self {
        Self {
            in_progress: false,
            finished_at_secs: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Record {
    #[serde(default)]
    started_at_secs: Option<u64>,
    #[serde(default)]
    finished_at_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactEvent {
    Started { at_secs: u64 },
    Finished { at_secs: u64 },
}

impl CompactEvent {
    const fn at_secs(self) -> u64 {
        match self {
            Self::Started { at_secs } | Self::Finished { at_secs } => at_secs,
        }
    }
}

/// `started` is open until `finished` is at least that instant, or the
/// backstop expires. An open compaction reports no finish time.
pub fn clock_from_bounds(
    started_at_secs: Option<u64>,
    finished_at_secs: Option<u64>,
    now_secs: u64,
) -> CompactionClock {
    let Some(started) = started_at_secs else {
        return CompactionClock {
            in_progress: false,
            finished_at_secs,
        };
    };
    let open = finished_at_secs.is_none_or(|finished| finished < started);
    if !open {
        return CompactionClock {
            in_progress: false,
            finished_at_secs,
        };
    }
    if now_secs.saturating_sub(started) >= COMPACTION_PAUSE_BACKSTOP_SECS {
        return CompactionClock {
            in_progress: false,
            finished_at_secs: Some(started.saturating_add(COMPACTION_PAUSE_BACKSTOP_SECS)),
        };
    }
    CompactionClock {
        in_progress: true,
        finished_at_secs: None,
    }
}

/// The document's compaction clock. A missing marker is idle. A transcript
/// named by the start hook supplies Grok's completion, which is not a
/// `SessionStart`. While that start is open, a finish at or after
/// `started_at` is taken from the end of the transcript even when later
/// bytes have pushed it out of the tail. A finish older than the open start
/// is ignored. `SessionStart` `source=compact` is unchanged. The 15-minute
/// backstop applies only when no such finish is found, and that synthetic
/// finish is persisted so later ticks do not reread the transcript.
pub fn observe(file: &Path, now_secs: u64) -> CompactionClock {
    let Ok(Some(mut record)) = load(file) else {
        return CompactionClock::idle();
    };
    if let Some(path) = record.transcript_path.clone() {
        let path = Path::new(&path);
        if let Some(tail) = read_tail(path)
            && let Some(event) = latest_compact_event(&tail)
        {
            apply_visible(file, &mut record, event);
        }
        if let Some(started) = open_started_at(&record) {
            if let Some(event) = scan_finish_at_or_after(path, started) {
                apply_visible(file, &mut record, event);
            } else if now_secs.saturating_sub(started) >= COMPACTION_PAUSE_BACKSTOP_SECS {
                apply_visible(
                    file,
                    &mut record,
                    CompactEvent::Finished {
                        at_secs: started.saturating_add(COMPACTION_PAUSE_BACKSTOP_SECS),
                    },
                );
            }
        }
    }
    clock_from_bounds(record.started_at_secs, record.finished_at_secs, now_secs)
}

/// `PreCompact`. Best-effort: compaction must not wait on this marker.
pub fn note_precompact_payload(payload: &str) {
    let cwd = hook_cwd(payload);
    let pane = std::env::var("TMUX_PANE").ok();
    let Ok(file) =
        agent_doc_session_registry_io::pane_document::resolve_pane_document(&cwd, pane.as_deref())
    else {
        return;
    };
    let transcript =
        transcript_path_from_payload(payload).or_else(|| grok_updates_fallback(payload));
    let _ = note_started(&file, transcript.as_deref(), wall_now_secs());
}

/// `SessionStart` with source `compact` is Claude's compaction-finished hook.
/// Any other payload is ignored.
pub fn note_session_start_payload(cwd: &Path, pane: &str, payload: &str) {
    if !session_start_source_is_compact(payload) {
        return;
    }
    let Ok(file) =
        agent_doc_session_registry_io::pane_document::resolve_pane_document(cwd, Some(pane))
    else {
        return;
    };
    let _ = note_finished(&file, wall_now_secs());
}

pub fn note_started(file: &Path, transcript: Option<&Path>, at_secs: u64) -> Result<()> {
    let mut record = load(file)?.unwrap_or(Record {
        started_at_secs: None,
        finished_at_secs: None,
        transcript_path: None,
    });
    record.started_at_secs = Some(at_secs);
    if let Some(path) = transcript {
        record.transcript_path = Some(path.display().to_string());
    }
    save(file, &record)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "offered_head_compaction_started file={} at={at_secs} (#offeredheadnudge)",
            file.display()
        ),
    );
    Ok(())
}

pub fn note_finished(file: &Path, at_secs: u64) -> Result<()> {
    let mut record = load(file)?.unwrap_or(Record {
        started_at_secs: None,
        finished_at_secs: None,
        transcript_path: None,
    });
    record.finished_at_secs = Some(
        record
            .finished_at_secs
            .map(|prior| prior.max(at_secs))
            .unwrap_or(at_secs),
    );
    save(file, &record)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "offered_head_compaction_finished file={} at={at_secs} (#offeredheadnudge)",
            file.display()
        ),
    );
    Ok(())
}

pub fn session_start_source_is_compact(payload: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload.trim()) else {
        return false;
    };
    let event = hook_str(&value, "hook_event_name").or_else(|| hook_str(&value, "hookEventName"));
    let session_start = matches!(event, Some("SessionStart" | "session_start"));
    session_start && hook_str(&value, "source") == Some("compact")
}

fn apply_event(record: &mut Record, event: CompactEvent) {
    match event {
        CompactEvent::Started { at_secs } => {
            if record
                .finished_at_secs
                .is_none_or(|finished| at_secs > finished)
            {
                record.started_at_secs = Some(at_secs);
            }
        }
        CompactEvent::Finished { at_secs } => {
            record.finished_at_secs = Some(
                record
                    .finished_at_secs
                    .map(|prior| prior.max(at_secs))
                    .unwrap_or(at_secs),
            );
        }
    }
}

/// Newest compaction transition in `tail`. A checkpoint is not a transition.
fn latest_compact_event(tail: &str) -> Option<CompactEvent> {
    let mut latest: Option<CompactEvent> = None;
    for line in tail.split('\n') {
        let Some(event) = parse_compact_line(line) else {
            continue;
        };
        latest = Some(match latest {
            Some(prior) if prior.at_secs() > event.at_secs() => prior,
            _ => event,
        });
    }
    latest
}

fn parse_compact_line(line: &str) -> Option<CompactEvent> {
    let line = line.trim();
    if line.is_empty() || !line.contains("compact") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value
        .get("isSidechain")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return None;
    }
    if let Some(update) = value.get("params").and_then(|params| params.get("update")) {
        let kind = update.get("sessionUpdate")?.as_str()?;
        let at_secs = value.get("timestamp")?.as_u64()?;
        return match kind {
            "auto_compact_started" => Some(CompactEvent::Started { at_secs }),
            "auto_compact_completed" | "auto_compact_cancelled" => {
                Some(CompactEvent::Finished { at_secs })
            }
            _ => None,
        };
    }
    if value.get("type").and_then(serde_json::Value::as_str) == Some("system")
        && value.get("subtype").and_then(serde_json::Value::as_str) == Some("compact_boundary")
    {
        let at_secs = value
            .get("timestamp")?
            .as_str()
            .and_then(agent_doc_turn::turn_status::parse_rfc3339_utc_secs)?;
        return Some(CompactEvent::Finished { at_secs });
    }
    None
}

fn transcript_path_from_payload(payload: &str) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_str(payload.trim()).ok()?;
    let raw = hook_str(&value, "transcript_path")
        .or_else(|| hook_str(&value, "transcriptPath"))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    match raw.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest)),
        None => Some(PathBuf::from(raw)),
    }
}

fn grok_updates_fallback(payload: &str) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_str(payload.trim()).ok()?;
    let cwd = hook_str(&value, "cwd")?;
    let session = hook_str(&value, "session_id").or_else(|| hook_str(&value, "sessionId"))?;
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home)
        .join(".grok/sessions")
        .join(percent_encode(cwd))
        .join(session)
        .join("updates.jsonl");
    path.is_file().then_some(path)
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn hook_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}

fn hook_cwd(payload: &str) -> PathBuf {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .and_then(|value| {
            hook_str(&value, "cwd")
                .filter(|cwd| !cwd.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn open_started_at(record: &Record) -> Option<u64> {
    let started = record.started_at_secs?;
    record
        .finished_at_secs
        .is_none_or(|finished| finished < started)
        .then_some(started)
}

fn apply_visible(file: &Path, record: &mut Record, event: CompactEvent) {
    if let CompactEvent::Finished { at_secs } = event
        && record
            .started_at_secs
            .is_some_and(|started| at_secs < started)
    {
        return;
    }
    let before = record.clone();
    apply_event(record, event);
    if *record != before {
        let _ = save(file, record);
    }
}

/// Newest finish at or after `started_at`, reading backward from EOF.
///
/// An older finish does not close the open start. The scan also stops at a
/// later start line, or at a line whose own timestamp is before `started_at`.
/// Append-only transcripts put that history earlier than the open compaction,
/// so the finish, when it was written, is closer to EOF than those lines.
fn scan_finish_at_or_after(path: &Path, started_at: u64) -> Option<CompactEvent> {
    let mut file = File::open(path).ok()?;
    let mut len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let mut pending: Vec<u8> = Vec::new();
    while len > 0 {
        let take = len.min(SCAN_CHUNK_BYTES);
        let start = len - take;
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; take as usize];
        file.read_exact(&mut buf).ok()?;
        len = start;
        buf.append(&mut pending);
        let body_at = if len == 0 {
            0
        } else {
            match buf.iter().position(|byte| *byte == b'\n') {
                Some(index) => {
                    pending = buf[..index].to_vec();
                    index + 1
                }
                None => {
                    pending = buf;
                    continue;
                }
            }
        };
        match finish_in_complete_lines(&buf[body_at..], started_at) {
            LineScan::Found(event) => return Some(event),
            LineScan::Stop => return None,
            LineScan::Continue => {}
        }
    }
    None
}

enum LineScan {
    Found(CompactEvent),
    Stop,
    Continue,
}

fn finish_in_complete_lines(bytes: &[u8], started_at: u64) -> LineScan {
    let text = String::from_utf8_lossy(bytes);
    for line in text.split('\n').rev() {
        if let Some(event) = parse_compact_line(line) {
            match event {
                CompactEvent::Finished { at_secs } if at_secs >= started_at => {
                    return LineScan::Found(event);
                }
                CompactEvent::Finished { .. } => {}
                CompactEvent::Started { .. } => return LineScan::Stop,
            }
        }
        if line_time_secs(line).is_some_and(|at_secs| at_secs < started_at) {
            return LineScan::Stop;
        }
    }
    LineScan::Continue
}

fn line_time_secs(line: &str) -> Option<u64> {
    if !line.contains("timestamp") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let stamp = value.get("timestamp")?;
    if let Some(secs) = stamp.as_u64() {
        return Some(secs);
    }
    stamp
        .as_str()
        .and_then(agent_doc_turn::turn_status::parse_rfc3339_utc_secs)
}

fn read_tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    if start > 0
        && let Some(index) = buf.find('\n')
    {
        buf.drain(..=index);
    }
    Some(buf)
}

fn load(file: &Path) -> Result<Option<Record>> {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return Ok(None);
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(None);
    }
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let Some(raw) =
        agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &key(file)?)?
    else {
        return Ok(None);
    };
    Ok(serde_json::from_str(&raw).ok())
}

fn save(file: &Path, record: &Record) -> Result<()> {
    let Some(root) = agent_doc_fs::find_project_root(file) else {
        return Ok(());
    };
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let now = wall_now_secs();
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &key(file)?,
        &serde_json::to_string(record)?,
        now.saturating_mul(1_000),
    )
}

fn key(file: &Path) -> Result<String> {
    let document = file
        .canonicalize()
        .unwrap_or_else(|_| file.to_path_buf())
        .display()
        .to_string();
    Ok(format!("{KEY_PREFIX}{document}"))
}

fn wall_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_compaction_pauses_until_it_finishes_or_the_backstop() {
        assert!(clock_from_bounds(Some(1_000), None, 1_100).in_progress);
        assert!(!clock_from_bounds(Some(1_000), Some(1_050), 1_100).in_progress);
        assert_eq!(
            clock_from_bounds(Some(1_000), Some(1_050), 1_100).finished_at_secs,
            Some(1_050)
        );
        let expired = clock_from_bounds(Some(1_000), None, 1_000 + COMPACTION_PAUSE_BACKSTOP_SECS);
        assert!(!expired.in_progress);
        assert_eq!(
            expired.finished_at_secs,
            Some(1_000 + COMPACTION_PAUSE_BACKSTOP_SECS)
        );
    }

    #[test]
    fn a_newer_start_reopens_after_an_older_finish() {
        let clock = clock_from_bounds(Some(2_000), Some(1_500), 2_010);
        assert!(clock.in_progress);
        assert_eq!(clock.finished_at_secs, None);
    }

    #[test]
    fn grok_and_claude_tails_name_the_latest_transition() {
        let grok = concat!(
            r#"{"timestamp":100,"params":{"update":{"sessionUpdate":"auto_compact_started"}}}"#,
            "\n",
            r#"{"timestamp":110,"params":{"update":{"sessionUpdate":"compaction_checkpoint"}}}"#,
            "\n",
            r#"{"timestamp":180,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
            "\n",
        );
        assert_eq!(
            latest_compact_event(grok),
            Some(CompactEvent::Finished { at_secs: 180 })
        );
        let cancelled =
            r#"{"timestamp":50,"params":{"update":{"sessionUpdate":"auto_compact_cancelled"}}}"#;
        assert_eq!(
            latest_compact_event(cancelled),
            Some(CompactEvent::Finished { at_secs: 50 })
        );
        let claude = r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-12-14T05:30:33.454Z"}"#;
        assert_eq!(
            latest_compact_event(claude),
            Some(CompactEvent::Finished {
                at_secs: agent_doc_turn::turn_status::parse_rfc3339_utc_secs(
                    "2026-12-14T05:30:33.454Z"
                )
                .unwrap()
            })
        );
        let side = r#"{"type":"system","subtype":"compact_boundary","isSidechain":true,"timestamp":"2026-12-14T05:30:33.454Z"}"#;
        assert_eq!(latest_compact_event(side), None);
    }

    #[test]
    fn only_a_compact_session_start_finishes_the_pause() {
        assert!(session_start_source_is_compact(
            r#"{"hook_event_name":"SessionStart","source":"compact"}"#
        ));
        assert!(session_start_source_is_compact(
            r#"{"hookEventName":"session_start","source":"compact"}"#
        ));
        assert!(!session_start_source_is_compact(
            r#"{"hook_event_name":"SessionStart","source":"clear"}"#
        ));
        assert!(!session_start_source_is_compact(
            r#"{"hook_event_name":"PreCompact","source":"auto"}"#
        ));
    }

    #[test]
    fn a_transcript_completion_ends_the_pause_and_starts_the_clock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        std::fs::write(&file, "# Plan\n").unwrap();
        let updates = root.join("updates.jsonl");
        std::fs::write(
            &updates,
            r#"{"timestamp":2000,"params":{"update":{"sessionUpdate":"auto_compact_started"}}}"#,
        )
        .unwrap();
        note_started(&file, Some(&updates), 2000).unwrap();
        assert!(observe(&file, 2050).in_progress);
        std::fs::write(
            &updates,
            concat!(
                r#"{"timestamp":2000,"params":{"update":{"sessionUpdate":"auto_compact_started"}}}"#,
                "\n",
                r#"{"timestamp":2180,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let done = observe(&file, 2180);
        assert!(!done.in_progress);
        assert_eq!(done.finished_at_secs, Some(2180));
    }

    #[test]
    fn grok_session_directories_percent_encode_the_cwd() {
        assert_eq!(percent_encode("/tmp/x"), "%2Ftmp%2Fx");
    }

    fn project_file() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        std::fs::write(&file, "# Plan\n").unwrap();
        (dir, file)
    }

    fn past_tail(line: &str) -> String {
        let mut body = String::new();
        body.push_str(line);
        if !line.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&"x".repeat(TAIL_BYTES as usize + 64));
        body.push('\n');
        body
    }

    #[test]
    fn a_finish_past_the_tail_still_ends_an_open_compaction() {
        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        let completed = concat!(
            r#"{"timestamp":2000,"params":{"update":{"sessionUpdate":"auto_compact_started"}}}"#,
            "\n",
            r#"{"timestamp":2180,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
            "\n",
        );
        std::fs::write(&updates, past_tail(completed)).unwrap();
        note_started(&file, Some(&updates), 2000).unwrap();
        let done = observe(&file, 2180);
        assert!(!done.in_progress);
        assert_eq!(done.finished_at_secs, Some(2180));
        std::fs::write(&updates, past_tail("")).unwrap();
        let again = observe(&file, 2300);
        assert!(!again.in_progress);
        assert_eq!(again.finished_at_secs, Some(2180));
    }

    #[test]
    fn a_cancelled_or_claude_finish_past_the_tail_ends_the_pause() {
        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        std::fs::write(
            &updates,
            past_tail(
                r#"{"timestamp":50,"params":{"update":{"sessionUpdate":"auto_compact_cancelled"}}}"#,
            ),
        )
        .unwrap();
        note_started(&file, Some(&updates), 40).unwrap();
        let cancelled = observe(&file, 60);
        assert!(!cancelled.in_progress);
        assert_eq!(cancelled.finished_at_secs, Some(50));

        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        let at = agent_doc_turn::turn_status::parse_rfc3339_utc_secs("2026-12-14T05:30:33.454Z")
            .unwrap();
        std::fs::write(
            &updates,
            past_tail(
                r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-12-14T05:30:33.454Z"}"#,
            ),
        )
        .unwrap();
        note_started(&file, Some(&updates), at - 5).unwrap();
        let boundary = observe(&file, at);
        assert!(!boundary.in_progress);
        assert_eq!(boundary.finished_at_secs, Some(at));
    }

    #[test]
    fn an_older_finish_past_the_tail_does_not_end_the_open_start() {
        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        std::fs::write(
            &updates,
            past_tail(
                r#"{"timestamp":1000,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
            ),
        )
        .unwrap();
        note_started(&file, Some(&updates), 5000).unwrap();
        let open = observe(&file, 5100);
        assert!(open.in_progress);
        assert_eq!(open.finished_at_secs, None);
        let expired = observe(&file, 5000 + COMPACTION_PAUSE_BACKSTOP_SECS);
        assert!(!expired.in_progress);
        assert_eq!(
            expired.finished_at_secs,
            Some(5000 + COMPACTION_PAUSE_BACKSTOP_SECS)
        );
        std::fs::write(
            &updates,
            past_tail(
                r#"{"timestamp":99999,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
            ),
        )
        .unwrap();
        let persisted = observe(&file, 5000 + COMPACTION_PAUSE_BACKSTOP_SECS + 10);
        assert!(!persisted.in_progress);
        assert_eq!(
            persisted.finished_at_secs,
            Some(5000 + COMPACTION_PAUSE_BACKSTOP_SECS)
        );
    }

    #[test]
    fn a_real_finish_already_past_the_tail_wins_over_the_backstop() {
        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        std::fs::write(
            &updates,
            past_tail(
                r#"{"timestamp":5200,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
            ),
        )
        .unwrap();
        note_started(&file, Some(&updates), 5000).unwrap();
        let done = observe(&file, 5000 + COMPACTION_PAUSE_BACKSTOP_SECS + 10);
        assert!(!done.in_progress);
        assert_eq!(done.finished_at_secs, Some(5200));
    }

    #[test]
    fn a_later_start_keeps_a_buried_finish_from_closing_the_pause() {
        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        let lines = concat!(
            r#"{"timestamp":2000,"params":{"update":{"sessionUpdate":"auto_compact_started"}}}"#,
            "\n",
            r#"{"timestamp":2100,"params":{"update":{"sessionUpdate":"auto_compact_completed"}}}"#,
            "\n",
            r#"{"timestamp":3000,"params":{"update":{"sessionUpdate":"auto_compact_started"}}}"#,
            "\n",
        );
        std::fs::write(&updates, past_tail(lines)).unwrap();
        note_started(&file, Some(&updates), 2000).unwrap();
        let open = observe(&file, 2500);
        assert!(open.in_progress);
        assert_eq!(open.finished_at_secs, None);
        assert_eq!(open.finished_at_secs, None);
    }

    #[test]
    fn a_finish_split_across_a_scan_chunk_is_still_found() {
        let finish = "{\"timestamp\":5200,\"params\":{\"update\":{\"sessionUpdate\":\"auto_compact_completed\"}}}\n";
        let padding = "x".repeat(SCAN_CHUNK_BYTES as usize - 15);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("updates.jsonl");
        std::fs::write(&path, format!("{finish}{padding}\n")).unwrap();
        assert!(finish.len() > 15);
        assert_eq!(
            scan_finish_at_or_after(&path, 5000),
            Some(CompactEvent::Finished { at_secs: 5200 })
        );
        assert_eq!(scan_finish_at_or_after(&path, 5300), None);
    }

    #[test]
    fn older_history_before_a_buried_finish_does_not_hide_it() {
        let (_dir, file) = project_file();
        let updates = file.parent().unwrap().join("updates.jsonl");
        let mut body = String::new();
        body.push_str(
            "{\"timestamp\":1000,\"params\":{\"update\":{\"sessionUpdate\":\"agent_thought_chunk\"}}}\n",
        );
        body.push_str(
            "{\"timestamp\":5200,\"params\":{\"update\":{\"sessionUpdate\":\"auto_compact_completed\"}}}\n",
        );
        std::fs::write(&updates, past_tail(&body)).unwrap();
        note_started(&file, Some(&updates), 5000).unwrap();
        let done = observe(&file, 5300);
        assert!(!done.in_progress);
        assert_eq!(done.finished_at_secs, Some(5200));
    }
}
