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
/// `SessionStart`.
pub fn observe(file: &Path, now_secs: u64) -> CompactionClock {
    let Ok(Some(mut record)) = load(file) else {
        return CompactionClock::idle();
    };
    if let Some(path) = record.transcript_path.clone() {
        if let Some(tail) = read_tail(Path::new(&path)) {
            if let Some(event) = latest_compact_event(&tail) {
                let before = record.clone();
                apply_event(&mut record, event);
                if record != before {
                    let _ = save(file, &record);
                }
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
}
