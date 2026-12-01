//! `#grokresumeafterclear`: keep `resume.grok` on the conversation the
//! supervised Grok harness is actually running.
//!
//! Clear Session Context restarts a Grok child fresh (`#grokclearfork`) instead
//! of typing `/clear`. That launch uses fresh args, so Grok allocates a new
//! session id, while `resume.grok` still names the id minted at the previous
//! launch. A later `agent-doc <path>` then `--resume`s the pre-clear session.
//! Grok's own `/clear` (an alias of `/new`) does the same inside a live child:
//! a new id, and the supervisor's in-memory lineage still holds the old one.
//!
//! Both arrive as `SessionStart` source `new`. This capture records that id
//! through [`record_document_resume_id_for_harness`] only after
//! [`agent_doc_turn_status_io::resolve_grok_session_start_resume`] proves the
//! document and pane. Source `load` (a `--resume`) keeps the recorded id.
//! Every unprovable shape is a skip, never a guess.
//!
//! The frontmatter pointer does not reach a crash restart: that path resumes
//! the in-memory lineage and must not refresh it from frontmatter. The hook
//! therefore also records the proof — supervisor, generation, and exact harness
//! child (pid + kernel start time) — as a `grok_session_start_capture` row,
//! separate from Claude's row, and the respawning supervisor adopts it only
//! when that provenance names the child it just lost
//! ([`grok_respawn_session_start`]).

use std::path::Path;

pub use agent_doc_session_actor_io::{
    load_grok_session_start_from_db, record_grok_session_start_in_db,
};
use agent_doc_sqlite::state_store;
use agent_doc_supervisor::session_lineage::{
    GrokSessionStartCapture, HarnessChildIdentity, HarnessSessionLineage,
    claude_respawn_session_start_adoption,
};

use crate::record_document_resume_id_for_harness;

/// Outcome of one hook payload, for logging and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrokResumeCaptureOutcome {
    /// The payload is not a fresh-conversation `SessionStart` (most hooks).
    NotApplicable,
    /// A new conversation was reported but its ownership was not proven.
    Refused(&'static str),
    /// `resume.grok` now names the new id (`changed=false`: it already did).
    Recorded { changed: bool },
    /// The id reached realtime authority and its live editor projection owns
    /// the remaining persistence. No operator action is required.
    Deferred,
    /// Ownership was proven but the authority write failed.
    WriteFailed(String),
}

/// `turn-status idle` payload hook: record a proven new Grok conversation id
/// on the pane's document. Best-effort; never fails the harness hook.
pub fn capture_grok_session_start_resume(base: &Path, pane: &str, payload: &str) {
    let ancestors = agent_doc_turn_status_io::hook_process_ancestors();
    let _ = capture_grok_session_start_resume_with_process_view(
        base,
        pane,
        payload,
        &ancestors,
        &agent_doc_turn_status_io::process_start_ticks,
        now_ms(),
    );
}

/// [`capture_grok_session_start_resume`] with the hook process ancestry
/// injected; harness start times come from the live `/proc`.
pub fn capture_grok_session_start_resume_with_ancestors(
    base: &Path,
    pane: &str,
    payload: &str,
    ancestors: &[(u32, String)],
) -> GrokResumeCaptureOutcome {
    capture_grok_session_start_resume_with_process_view(
        base,
        pane,
        payload,
        ancestors,
        &agent_doc_turn_status_io::process_start_ticks,
        now_ms(),
    )
}

/// [`capture_grok_session_start_resume`] with the whole process view injected
/// (tests): the hook's ancestry, each pid's kernel start time, and the clock.
pub fn capture_grok_session_start_resume_with_process_view(
    base: &Path,
    pane: &str,
    payload: &str,
    ancestors: &[(u32, String)],
    start_ticks: &dyn Fn(u32) -> Option<u64>,
    recorded_at_ms: u64,
) -> GrokResumeCaptureOutcome {
    let capture = match agent_doc_turn_status_io::resolve_grok_session_start_resume(
        base, pane, payload, ancestors,
    ) {
        Ok(capture) => capture,
        Err(skip) => {
            let Some(candidate) = skip.candidate else {
                return GrokResumeCaptureOutcome::NotApplicable;
            };
            let line = format!(
                "grok_session_start_resume_refused pane={pane} id={} source={} reason={}",
                candidate.session_id, candidate.source, skip.reason
            );
            eprintln!("[turn-status] {line}");
            if let Some(document) = skip.document.as_deref() {
                agent_doc_ops_log_io::log_op(document, &line);
            }
            return GrokResumeCaptureOutcome::Refused(skip.reason);
        }
    };
    // Provenance first: a crash right after the new session starts must resume
    // it even when the frontmatter write below stalls or fails.
    record_session_start_provenance(base, pane, &capture, start_ticks, recorded_at_ms);
    match record_document_resume_id_for_harness(&capture.document, "grok", &capture.session_id) {
        Ok(changed) => {
            agent_doc_ops_log_io::log_op(
                &capture.document,
                &format!(
                    "grok_session_start_resume_recorded pane={pane} id={} source={} changed={changed}",
                    capture.session_id, capture.source
                ),
            );
            GrokResumeCaptureOutcome::Recorded { changed }
        }
        Err(err) => {
            let error = format!("{err:#}").replace('\n', "\\n");
            if agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&error) {
                let line = format!(
                    "grok_session_start_resume_record_deferred pane={pane} id={} source={} recovery=retained_async_editor_delivery operator_action=none",
                    capture.session_id, capture.source,
                );
                eprintln!("[turn-status] {line}");
                agent_doc_ops_log_io::log_op(&capture.document, &line);
                return GrokResumeCaptureOutcome::Deferred;
            }
            let line = format!(
                "grok_session_start_resume_record_failed pane={pane} id={} source={} error={error}",
                capture.session_id, capture.source
            );
            eprintln!("[turn-status] {line}");
            agent_doc_ops_log_io::log_op(&capture.document, &line);
            GrokResumeCaptureOutcome::WriteFailed(error)
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Persist the hook's proof as a [`GrokSessionStartCapture`]. An unreadable
/// harness start time leaves no record (a respawn then keeps its lineage).
fn record_session_start_provenance(
    base: &Path,
    pane: &str,
    capture: &agent_doc_turn_status_io::GrokResumeCapture,
    start_ticks: &dyn Fn(u32) -> Option<u64>,
    recorded_at_ms: u64,
) {
    let outcome = start_ticks(capture.harness_pid)
        .ok_or_else(|| "harness_start_time_unreadable".to_string())
        .and_then(|harness_start_ticks| {
            let record = GrokSessionStartCapture {
                session_id: capture.session_id.clone(),
                source: capture.source.to_string(),
                supervisor_pid: capture.supervisor_pid,
                generation: capture.generation,
                pane: Some(pane.to_string()),
                harness_pid: capture.harness_pid,
                harness_start_ticks,
                recorded_at_ms,
            };
            state_store::open_state_db(base)
                .and_then(|conn| {
                    record_grok_session_start_in_db(&conn, &capture.document_id, &record)
                })
                .map_err(|err| format!("{err:#}").replace('\n', "\\n"))
        });
    if let Err(reason) = outcome {
        let line = format!(
            "grok_session_start_provenance_unrecorded pane={pane} id={} harness_pid={} reason={reason}",
            capture.session_id, capture.harness_pid
        );
        eprintln!("[turn-status] {line}");
        agent_doc_ops_log_io::log_op(&capture.document, &line);
    }
}

/// Outcome of [`grok_respawn_session_start`], for the supervisor's logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrokRespawnSessionStart {
    /// No proven capture for this document (the common case): keep lineage.
    NoCapture,
    /// A capture exists but its provenance does not name the exited child.
    Refused {
        reason: &'static str,
        capture_id: String,
    },
    /// The lineage now names the exited child's own conversation.
    Adopted {
        id: String,
        prior: Option<String>,
        changed: bool,
    },
    /// `state.db` could not be read; lineage kept (fail closed).
    Unreadable(String),
}

/// `#grokresumeafterclear`: at the respawn edge of a Grok child, re-read the
/// durably recorded `SessionStart` capture and adopt it into the supervisor's
/// lineage when its provenance names the child that just exited.
///
/// The child-identity check is [`claude_respawn_session_start_adoption`]. Only
/// the `grok_session_start_capture` row is loaded, so a Claude capture on the
/// same document cannot redirect this restart.
pub fn grok_respawn_session_start(
    project_root: &Path,
    document_id: &str,
    supervisor_pid: u32,
    exited_child: Option<HarnessChildIdentity>,
    lineage: &mut HarnessSessionLineage,
) -> GrokRespawnSessionStart {
    let loaded = state_store::open_state_db(project_root).and_then(|conn| {
        let capture = load_grok_session_start_from_db(&conn, document_id)?;
        let lease_pid = match capture {
            Some(_) => state_store::load_document_actor_supervisor_from_db(&conn, document_id)?
                .and_then(|actor| actor.supervisor_pid),
            None => None,
        };
        Ok((capture, lease_pid))
    });
    let (capture, lease_pid) = match loaded {
        Ok(loaded) => loaded,
        Err(err) => {
            return GrokRespawnSessionStart::Unreadable(format!("{err:#}").replace('\n', "\\n"));
        }
    };
    let Some(capture) = capture else {
        return GrokRespawnSessionStart::NoCapture;
    };
    match claude_respawn_session_start_adoption(
        Some(&capture),
        supervisor_pid,
        lease_pid,
        exited_child,
    ) {
        Ok(id) => {
            let prior = lineage.active_id().map(str::to_string);
            let changed = lineage.adopt_exited_child_session_start(id);
            GrokRespawnSessionStart::Adopted {
                id: id.to_string(),
                prior,
                changed,
            }
        }
        Err(reason) => GrokRespawnSessionStart::Refused {
            reason,
            capture_id: capture.session_id,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_frontmatter::frontmatter;

    const OLD_ID: &str = "01900000-0000-7000-8000-000000000001";
    const NEW_ID: &str = "01900000-0000-7000-8000-000000000002";

    fn seed(base: &Path, doc: &Path, pane: &str, supervisor_pid: u32, harness_id: &str) {
        let conn = agent_doc_sqlite::state_store::open_state_db(base).unwrap();
        let id = doc.to_string_lossy().into_owned();
        conn.execute(
            "INSERT INTO documents (document_id, canonical_path, session_id, generation, pane_id, \
             window_id, harness_id, actor_state) VALUES (?1, ?1, 'doc-session', 3, ?2, '@1', ?3, 'ready')",
            (&id, pane, harness_id),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO supervisor_leases (document_id, generation, supervisor_pid) VALUES (?1, 3, ?2)",
            (&id, supervisor_pid),
        )
        .unwrap();
    }

    /// Deterministic `/proc` view: harness pid `p` started at tick `p + 1000`.
    fn ticks(pid: u32) -> Option<u64> {
        Some(u64::from(pid) + 1000)
    }

    fn hook(
        base: &Path,
        pane: &str,
        payload: &str,
        ancestors: &[(u32, String)],
    ) -> GrokResumeCaptureOutcome {
        capture_grok_session_start_resume_with_process_view(
            base, pane, payload, ancestors, &ticks, 1_000,
        )
    }

    fn child(pid: u32) -> Option<HarnessChildIdentity> {
        ticks(pid).map(|start_ticks| HarnessChildIdentity { pid, start_ticks })
    }

    fn chain(entries: &[(u32, &str)]) -> Vec<(u32, String)> {
        entries
            .iter()
            .map(|(pid, comm)| (*pid, comm.to_string()))
            .collect()
    }

    fn stored(base: &Path, doc: &Path) -> Option<GrokSessionStartCapture> {
        let conn = state_store::open_state_db(base).unwrap();
        load_grok_session_start_from_db(&conn, &doc.to_string_lossy()).unwrap()
    }

    fn claude_stored(base: &Path, doc: &Path) -> bool {
        let conn = state_store::open_state_db(base).unwrap();
        crate::load_claude_session_start_from_db(&conn, &doc.to_string_lossy())
            .unwrap()
            .is_some()
    }

    fn respawn(
        base: &Path,
        doc: &Path,
        supervisor_pid: u32,
        exited: Option<HarnessChildIdentity>,
        lineage: &mut HarnessSessionLineage,
    ) -> GrokRespawnSessionStart {
        grok_respawn_session_start(
            base,
            &doc.to_string_lossy(),
            supervisor_pid,
            exited,
            lineage,
        )
    }

    fn transcript(id: &str) -> String {
        format!("/home/x/.grok/sessions/cwd/{id}/updates.jsonl")
    }

    fn payload(source: &str, id: &str) -> String {
        let transcript = transcript(id);
        format!(
            r#"{{"hook_event_name":"SessionStart","hookEventName":"session_start","source":"{source}","session_id":"{id}","sessionId":"{id}","transcript_path":"{transcript}","transcriptPath":"{transcript}"}}"#
        )
    }

    fn resume_ids(doc: &Path) -> (Option<String>, Option<String>) {
        let content = std::fs::read_to_string(doc).unwrap();
        let (fm, _) = frontmatter::parse(&content).unwrap();
        (
            fm.resume_for_harness("grok").map(str::to_string),
            fm.resume_for_harness("claude").map(str::to_string),
        )
    }

    fn fixture(harness_id: &str) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join(".agent-doc")).unwrap();
        let doc = base.join("session.md");
        std::fs::write(
            &doc,
            format!(
                "---\nagent: grok\nresume:\n  grok: {OLD_ID}\n  claude: keep-claude\n---\n\n# Session\n"
            ),
        )
        .unwrap();
        seed(&base, &doc, "%2", 1605424, harness_id);
        (dir, base, doc)
    }

    /// `#grokresumeafterclear`: Clear Session Context starts a new Grok id.
    /// The document must follow that id and leave every other harness slot
    /// alone. Reopening the saved session (`load`) must not move the pointer.
    #[test]
    fn new_session_start_moves_resume_grok_to_the_new_conversation() {
        let (_dir, base, doc) = fixture("grok-build");
        let from_harness = chain(&[(2909304, "grok"), (1605424, "agent-doc")]);

        assert_eq!(
            hook(&base, "%2", &payload("new", NEW_ID), &from_harness),
            GrokResumeCaptureOutcome::Recorded { changed: true }
        );
        assert_eq!(
            resume_ids(&doc),
            (Some(NEW_ID.into()), Some("keep-claude".into())),
            "the new session moves only the Grok pointer"
        );
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .ends_with("# Session\n")
        );
        assert!(!claude_stored(&base, &doc));
        assert_eq!(
            stored(&base, &doc),
            Some(GrokSessionStartCapture {
                session_id: NEW_ID.into(),
                source: "new".into(),
                supervisor_pid: 1605424,
                generation: 3,
                pane: Some("%2".to_string()),
                harness_pid: 2909304,
                harness_start_ticks: 2909304 + 1000,
                recorded_at_ms: 1_000,
            })
        );

        assert_eq!(
            hook(&base, "%2", &payload("load", OLD_ID), &from_harness),
            GrokResumeCaptureOutcome::NotApplicable
        );
        assert_eq!(resume_ids(&doc).0.as_deref(), Some(NEW_ID));

        // The id Grok reports for the session we just recorded is a no-op.
        assert_eq!(
            hook(&base, "%2", &payload("new", NEW_ID), &from_harness),
            GrokResumeCaptureOutcome::Recorded { changed: false }
        );

        // CamelCase-only envelope (no snake_case event name) is the same proof.
        let camel_id = "01900000-0000-7000-8000-000000000003";
        let camel = format!(
            r#"{{"hookEventName":"session_start","source":"new","sessionId":"{camel_id}","transcriptPath":"{}"}}"#,
            transcript(camel_id)
        );
        assert_eq!(
            hook(&base, "%2", &camel, &from_harness),
            GrokResumeCaptureOutcome::Recorded { changed: true }
        );
        assert_eq!(resume_ids(&doc).0.as_deref(), Some(camel_id));

        // A present wrong `hook_event_name` does not fall back to `hookEventName`.
        let stopped = format!(
            r#"{{"hook_event_name":"Stop","hookEventName":"session_start","source":"new","session_id":"{NEW_ID}","transcript_path":"{}"}}"#,
            transcript(NEW_ID)
        );
        assert_eq!(
            hook(&base, "%2", &stopped, &from_harness),
            GrokResumeCaptureOutcome::NotApplicable
        );
        assert_eq!(resume_ids(&doc).0.as_deref(), Some(camel_id));

        // No transcript (a daemon route that omitted it) fails closed.
        let bare = format!(
            r#"{{"hook_event_name":"SessionStart","source":"new","session_id":"{NEW_ID}"}}"#
        );
        assert_eq!(
            hook(&base, "%2", &bare, &from_harness),
            GrokResumeCaptureOutcome::NotApplicable
        );
    }

    /// A nested `grok -p` shares `$TMUX_PANE` and must not move the pointer or
    /// leave a capture a later respawn could adopt.
    #[test]
    fn nested_grok_session_start_never_moves_resume_grok() {
        let (_dir, base, doc) = fixture("grok");
        let nested = chain(&[(40, "grok"), (35, "zsh"), (20, "grok"), (10, "agent-doc")]);
        // Reseed the supervisor pid to match this chain. The fixture leased 1605424.
        let conn = state_store::open_state_db(&base).unwrap();
        conn.execute("UPDATE supervisor_leases SET supervisor_pid = 10", ())
            .unwrap();
        drop(conn);
        assert_eq!(
            hook(&base, "%2", &payload("new", NEW_ID), &nested),
            GrokResumeCaptureOutcome::Refused("hook_not_from_pane_supervisor_harness")
        );
        assert_eq!(resume_ids(&doc).0.as_deref(), Some(OLD_ID));
        assert_eq!(stored(&base, &doc), None);
    }

    /// The pane's actor has to be Grok. A Claude actor on the same pane keeps
    /// its own capture path.
    #[test]
    fn non_grok_actor_refuses_the_grok_capture() {
        let (_dir, base, doc) = fixture("claude-code");
        let from_harness = chain(&[(20, "claude"), (1605424, "agent-doc")]);
        assert_eq!(
            hook(&base, "%2", &payload("new", NEW_ID), &from_harness),
            GrokResumeCaptureOutcome::Refused("pane_actor_not_grok")
        );
        assert_eq!(resume_ids(&doc).0.as_deref(), Some(OLD_ID));
        assert_eq!(stored(&base, &doc), None);
    }

    /// After Clear Session Context the supervisor's lineage is the pre-clear
    /// id (or empty, after `begin_fresh`). The respawn must resume the id the
    /// exited child reported, and must refuse a capture that names a different
    /// child.
    #[test]
    fn crash_respawn_after_clear_resumes_the_session_start_id() {
        let (_dir, base, doc) = fixture("grok");
        let supervisor = 1605424;
        let mut lineage = HarnessSessionLineage::new(Some(OLD_ID.into()), None);
        let first_child = 2909304;

        assert_eq!(
            respawn(&base, &doc, supervisor, child(first_child), &mut lineage),
            GrokRespawnSessionStart::NoCapture
        );
        assert_eq!(lineage.active_id(), Some(OLD_ID));

        let from_first = chain(&[(31, "sh"), (first_child, "grok"), (supervisor, "agent-doc")]);
        assert_eq!(
            hook(&base, "%2", &payload("new", NEW_ID), &from_first),
            GrokResumeCaptureOutcome::Recorded { changed: true }
        );
        assert_eq!(
            respawn(&base, &doc, supervisor, child(first_child), &mut lineage),
            GrokRespawnSessionStart::Adopted {
                id: NEW_ID.into(),
                prior: Some(OLD_ID.into()),
                changed: true,
            }
        );
        assert_eq!(lineage.active_id(), Some(NEW_ID));

        let second_child = 3000001;
        assert_eq!(
            respawn(&base, &doc, supervisor, child(second_child), &mut lineage),
            GrokRespawnSessionStart::Refused {
                reason: "capture_from_other_harness_child",
                capture_id: NEW_ID.into(),
            }
        );
        assert_eq!(lineage.active_id(), Some(NEW_ID));

        // Another supervisor, an unsampled child, and a recycled pid all keep
        // the running lineage.
        let refused = |reason| GrokRespawnSessionStart::Refused {
            reason,
            capture_id: NEW_ID.into(),
        };
        assert_eq!(
            respawn(&base, &doc, 11, child(first_child), &mut lineage),
            refused("capture_from_other_supervisor")
        );
        assert_eq!(
            respawn(&base, &doc, supervisor, None, &mut lineage),
            refused("exited_child_identity_unknown")
        );
        assert_eq!(lineage.active_id(), Some(NEW_ID));

        // An unreadable harness start time still moves frontmatter and leaves
        // no row for a respawn to adopt.
        let doc_id = "01900000-0000-7000-8000-000000000004";
        assert_eq!(
            capture_grok_session_start_resume_with_process_view(
                &base,
                "%2",
                &payload("new", doc_id),
                &from_first,
                &|_| None,
                1_000,
            ),
            GrokResumeCaptureOutcome::Recorded { changed: true }
        );
        assert_eq!(resume_ids(&doc).0.as_deref(), Some(doc_id));
        // The previous row remains: a failed provenance write does not delete
        // the last proven capture. Respawn of the child that wrote it still
        // adopts that earlier id, not the unproven one.
        assert_eq!(stored(&base, &doc).unwrap().session_id, NEW_ID);
    }
}
