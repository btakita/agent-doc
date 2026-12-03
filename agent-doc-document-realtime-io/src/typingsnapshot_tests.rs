//! `#ownattemptsupersede`: a binary queue write that retries while the
//! operator types a new row retains each attempt as the successor of its own
//! earlier attempt, never as a composition with it.
//!
//! Measured on tasks/agent-doc/agent-doc-bugs.md, 2026-12-03T07:20:34Z-
//! 07:20:41Z (ops.log and the `document_write_deferred` facts in state.db).
//! `queue consume --ack-text` struck a follow-up row while the operator typed
//! `- #gh-fix https://github.com/btakita/agent-doc/issues/485` at the bottom of
//! the run queue. Each compare-and-swap lost to the next keystrokes, and each
//! retry re-derived the strike over the newer cut. The first attempt retained
//! a target carrying the cut `- #g`. The second retained the composition of
//! that target with its own re-derived target (`- #gh-fix`) over the chain's
//! pre-write base (`queue_consume_ack_text_deferred_write_composed`), so both
//! cuts were kept as rows; the third did the same again. The relay received
//! only the last attempt's target (one row), but the retained intent kept
//! `- #g`, `- #gh-fix` and the finished row. That intent never matched what the
//! editor held, so the controller re-projected it after the operator deleted
//! the finished PR tree (07:20:50), bringing back the two prefixes as rows and
//! the struck rows under the operator's line.
//!
//! These drive the real write path ([`apply_canonical_replace_if_attached`])
//! against an attached editor replica, typing one keystroke cut into the
//! editor inside each attempt, after the attempt retained its target and
//! before its compare-and-swap.
use super::chainedwrite_tests::{
    NOTE, OTHER, PR, WORK, consume_over, doc, ops_log, origin_id, project, queue_lines,
    report_complete, temp_doc,
};
use super::tests::{seed_reliable_sync_close, seed_reliable_sync_open};
use super::*;
use std::cell::RefCell;
use std::rc::Rc;

const IDENTITY: &str = "test-typingsnapshot";
const SOURCE: &str = "queue_consume_ack_text";
/// The operator's keystroke cuts of one new top-level row, as measured.
const CUTS: [&str; 3] = [
    "- #g\n",
    "- #gh-fix\n",
    "- #gh-fix https://github.com/acme/api/issues/485\n",
];
const QUEUE_CLOSE: &str = "<!-- /agent:queue -->";

/// A session document is mostly exchange history; the queue is a small part
/// of it. Without that shared text a three-way merge of these small fixtures
/// reads every side as a stale base and drops the agent's queue patch, which
/// is not what the measured 380 KB document did.
fn with_history(text: &str) -> String {
    let history: String = (0..120)
        .map(|turn| {
            format!(
                "### Re: turn {turn} — agent-doc\n\nChecked the deploy log for rollout {turn}; nothing failed.\n\n"
            )
        })
        .collect();
    assert_eq!(text.matches("❯ Keep going.\n").count(), 1);
    text.replacen("❯ Keep going.\n", &format!("❯ Keep going.\n{history}"), 1)
}

/// The live queue's other rows, above the PR tree the writes touch (the
/// measured queue held a dozen long rows above PR 483).
fn queue_history() -> Vec<String> {
    (0..24)
        .map(|row| {
            format!(
                "- ### 🙋 [#q-hist{row:02}] follow-up: operator: after the install reaches the Coder backend, confirm receipt {row} shows the handoff and a positive epoch. [operator-verify]\n"
            )
        })
        .collect()
}

/// The queue rows before the writes: the history, then the PR tree with the
/// claimed row, then the next PR.
fn base_rows(history: &[String], claimed: &str) -> Vec<String> {
    let mut rows = history.to_vec();
    rows.extend([PR, NOTE, claimed, OTHER].map(str::to_string));
    rows
}

struct Editor {
    file: std::path::PathBuf,
    client_id: u64,
    text: String,
}

impl Editor {
    /// Apply `next` as one local edit of the replica: the changed span only,
    /// as a keystroke burst would.
    fn edit(&mut self, next: &str) {
        self.text = relay_text(&self.file);
        let old: Vec<char> = self.text.chars().collect();
        let new: Vec<char> = next.chars().collect();
        let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(new[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let removed = (old.len() - prefix - suffix) as u32;
        let inserted: String = new[prefix..new.len() - suffix].iter().collect();
        agent_doc_crdt_relay_io::with_hub(&self.file, |hub| {
            hub.apply_local(self.client_id, prefix as u32, removed, &inserted)
                .unwrap();
        })
        .unwrap();
        self.text = next.to_string();
    }

    /// The operator's next keystroke cut of the row typed above the queue
    /// close: the first cut is inserted, each later one replaces the last.
    fn type_cut(&mut self, cut: usize) {
        self.text = relay_text(&self.file);
        let next = if cut == 0 {
            self.text
                .replacen(QUEUE_CLOSE, &format!("{}{QUEUE_CLOSE}", CUTS[0]), 1)
        } else {
            assert_eq!(self.text.matches(CUTS[cut - 1]).count(), 1);
            self.text.replacen(CUTS[cut - 1], CUTS[cut], 1)
        };
        self.edit(&next);
    }
}

/// Arm the deferred-write append seam to type the next cut each time the
/// write retains an attempt, until every cut is typed.
fn type_one_cut_per_attempt(editor: Rc<RefCell<Editor>>, cut: usize) {
    if cut >= CUTS.len() {
        return;
    }
    deferred_write_append_hook::install(move || {
        editor.borrow_mut().type_cut(cut);
        type_one_cut_per_attempt(editor.clone(), cut + 1);
    });
}

fn relay_text(file: &std::path::Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached relay's current text, got {other:?}"),
    }
}

/// One finished operator row and no keystroke cut of it as its own row.
fn assert_typed_row_once(label: &str, text: &str) {
    let lines = queue_lines(text);
    let typed: Vec<&&str> = lines.iter().filter(|line| line.contains("#g")).collect();
    assert_eq!(
        typed,
        vec![&CUTS[2].trim_end()],
        "{label}: the operator's row exists once, as typed, with no keystroke cut kept as a row:\n{text}"
    );
}

/// report-complete and the strike of its origin are retained and delivered;
/// the strike of the first follow-up then retries while the operator types.
struct Run {
    /// The relay text after the write.
    written: String,
    /// The pending retained target after the write.
    retained: String,
    /// The controller's projection of the retained intent over `written`.
    projected: String,
    log: String,
}

fn consume_retries_while_the_operator_types() -> Run {
    let claimed = format!("  - 🚧 [#subagent:jwtadopt#1] {WORK}\n");
    let rows = base_rows(&queue_history(), &claimed);
    let base_rows: Vec<&str> = rows.iter().map(String::as_str).collect();
    let base = with_history(&doc("", &base_rows));
    let (reported, followups) = report_complete(&base_rows);
    let reported = with_history(&reported);
    let (dir, file) = temp_doc(&base);
    seed_reliable_sync_open(&file, IDENTITY);
    let (client_id, _bootstrap) = test_support_register_replica_for_file(&file, IDENTITY)
        .unwrap()
        .expect("editor replica should attach");
    let editor = Rc::new(RefCell::new(Editor {
        file: file.clone(),
        client_id,
        text: base.clone(),
    }));
    editor.borrow_mut().edit(&reported);

    // The first strike: retained, and the editor shows it.
    let consumed = consume_over(&reported, &origin_id(&followups[0]));
    retain_deferred_document_write_target(
        &file,
        &reported,
        &consumed,
        SOURCE,
        DocumentWriteDeferredReason::EditorProjectionPending,
    )
    .unwrap();
    editor.borrow_mut().edit(&consumed);
    assert_eq!(
        relay_text(&file),
        consumed,
        "precondition: the editor shows the first strike"
    );

    // The second strike, derived over that cut.
    let first = format!("  - {}\n", followups[0]);
    assert_eq!(consumed.matches(&first).count(), 1, "{consumed}");
    let strike = consumed.replacen(&first, &format!("  - ~~{}~~\n", followups[0]), 1);

    type_one_cut_per_attempt(editor.clone(), 0);
    let write = apply_canonical_replace_if_attached(&file, &consumed, &strike, SOURCE);
    deferred_write_append_hook::clear();
    write.unwrap().expect("attached CRDT write");
    assert_eq!(
        editor.borrow().text.matches(CUTS[2]).count(),
        1,
        "precondition: every keystroke cut was typed inside the write's attempts"
    );

    let written = relay_text(&file);
    let retained = pending_document_write(&file)
        .expect("the write stays retained until the editor acknowledges it")
        .target_content;
    let projected = project(&file, &written);
    let log = ops_log(&dir);
    seed_reliable_sync_close(&file, IDENTITY);
    Run {
        written,
        retained,
        projected,
        log,
    }
}

#[test]
fn retried_queue_write_keeps_no_keystroke_cut_of_the_operators_row() {
    let Run {
        written,
        retained,
        log,
        ..
    } = consume_retries_while_the_operator_types();
    assert_typed_row_once("written", &written);
    assert_typed_row_once("retained", &retained);
    assert!(
        written.contains("  - ~~[#"),
        "the strike landed:\n{written}"
    );
    assert!(
        log.contains(&format!("{SOURCE}_deferred_write_supersedes_own_attempt")),
        "each retry replaced its own earlier attempt:\n{log}"
    );
    assert!(
        !log.contains(&format!("{SOURCE}_deferred_write_composed")),
        "a retry composed its own earlier attempt back in:\n{log}"
    );
}

/// The retained intent is what the relay received, so the controller reads it
/// as visible (its projection over the editor's text is a fixed point) and
/// never re-projects an older attempt over later operator edits.
#[test]
fn retried_queue_write_retains_exactly_what_it_wrote() {
    let run = consume_retries_while_the_operator_types();
    assert_eq!(
        run.retained, run.written,
        "the retained intent and the relay disagree; the controller would re-project the retained one"
    );
}

#[test]
fn retained_retried_queue_write_is_visible_in_the_editor_that_holds_it() {
    let run = consume_retries_while_the_operator_types();
    assert_eq!(
        run.projected, run.written,
        "the controller's projection of the retained intent over the editor holding the write changes nothing"
    );
}

/// The measured intent chain itself, without the relay: the first strike `Q`
/// is pending over the pre-write cut; each attempt of the second strike was
/// derived over a newer keystroke cut of the operator's row, and none of
/// those cuts carried the attempt before it.
struct Chain {
    _dir: tempfile::TempDir,
    file: std::path::PathBuf,
    /// The second strike re-derived over each keystroke cut.
    attempts: Vec<(String, String)>,
}

fn measured_chain() -> Chain {
    let claimed = format!("  - 🚧 [#subagent:jwtadopt#1] {WORK}\n");
    let rows = base_rows(&queue_history(), &claimed);
    let base_rows: Vec<&str> = rows.iter().map(String::as_str).collect();
    let (reported, followups) = report_complete(&base_rows);
    let reported = with_history(&reported);
    let (dir, file) = temp_doc(&reported);
    let consumed = consume_over(&reported, &origin_id(&followups[0]));
    retain_deferred_document_write_target(
        &file,
        &reported,
        &consumed,
        SOURCE,
        DocumentWriteDeferredReason::EditorProjectionPending,
    )
    .unwrap();
    let first = format!("  - {}\n", followups[0]);
    let struck = format!("  - ~~{}~~\n", followups[0]);
    let attempts = CUTS
        .iter()
        .map(|cut| {
            let cut_text = consumed.replacen(QUEUE_CLOSE, &format!("{cut}{QUEUE_CLOSE}"), 1);
            let target = cut_text.replacen(&first, &struck, 1);
            (cut_text, target)
        })
        .collect();
    Chain {
        _dir: dir,
        file,
        attempts,
    }
}

/// One write's retries: each attempt replaces the write's own earlier
/// attempt, so the retained target is the last attempt exactly.
#[test]
fn each_retry_of_one_write_replaces_its_own_retained_attempt() {
    let chain = measured_chain();
    let mut own = None;
    for (cut, target) in &chain.attempts {
        retain_attempt_superseding_own(
            &chain.file,
            cut,
            target,
            SOURCE,
            DocumentWriteDeferredReason::EditorProjectionPending,
            &mut own,
        )
        .unwrap();
    }
    let retained = pending_document_write(&chain.file)
        .expect("retained")
        .target_content;
    assert_typed_row_once("retained", &retained);
    assert_eq!(&retained, &chain.attempts[2].1);
}

/// Two different writers in a chain: the later write was derived over a newer
/// keystroke cut than the retained one. Its composition with the retained
/// target keeps only the newer cut of the operator's row, at any length.
#[test]
fn a_later_write_over_a_newer_keystroke_cut_drops_the_retained_cut() {
    let chain = measured_chain();
    for (index, (cut, target)) in chain.attempts.iter().enumerate() {
        let source = if index % 2 == 0 {
            SOURCE
        } else {
            "queue_subagent_completion_feedback"
        };
        retain_deferred_document_write_target(
            &chain.file,
            cut,
            target,
            source,
            DocumentWriteDeferredReason::EditorProjectionPending,
        )
        .unwrap();
        let retained = pending_document_write(&chain.file)
            .expect("retained")
            .target_content;
        let typed: Vec<&str> = queue_lines(&retained)
            .into_iter()
            .filter(|line| line.contains("#g"))
            .collect();
        assert_eq!(
            typed,
            vec![CUTS[index].trim_end()],
            "after attempt {index}: only the newest keystroke cut is a row:\n{retained}"
        );
    }
}
