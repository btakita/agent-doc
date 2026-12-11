//! `#q-7f92b345a50c`: a binary write whose target carries a keystroke cut of a
//! row the operator then revised (a typo backspaced) keeps one row.
//!
//! Measured on haiven-dev `tasks/sdk/sdk-dev.md`, 2026-12-06T13:15:10Z-
//! 13:15:26Z (ops.log). The legacy `serialized_atomic_write` derived the
//! agent's target over the editor cut holding the operator's new `agent:run`
//! row at `- … Should we unify the appss ` and rebased it from the disk
//! projection, which had no such row. While it retried
//! (`serialized_atomic_write_crdt_write_coalesced_retry`), the operator
//! backspaced the stray `s` and finished the row. The cut was no prefix of
//! the finished row, so the rebase read it as an agent row and the relay
//! received both (`crdt_cp_write … content_len=965359`: the relay text plus
//! the 180-byte cut row).
//!
//! This drives the real write path ([`apply_canonical_replace_if_attached`])
//! against an attached editor replica, finishing the row inside the write's
//! first attempt, after it retained its target and before its
//! compare-and-swap.
use super::chainedwrite_tests::{ops_log, temp_doc};
use super::tests::{seed_reliable_sync_close, seed_reliable_sync_open};
use super::*;

const IDENTITY: &str = "test-lineagedup";
const SOURCE: &str = "serialized_atomic_write";
const RUN_CLOSE: &str = "<!-- /agent:run -->";
/// The operator's keystroke cut: `apps` mistyped `appss`, then a space.
const TYPO_CUT: &str = "- Haiven's db has an apps table, but the public route is games. Haiven is primarily for games. Non-game apps are possible but not necessarily supported. Should we unify the appss \n";
/// The finished row: the stray `s` backspaced, then typed on.
const FINISHED: &str = "- Haiven's db has an apps table, but the public route is games. Haiven is primarily for games. Non-game apps are possible but not necessarily supported. Should we unify the apps table name with the /games route?\n";
const RESPONSE: &str =
    "### Re: /games\n\nKeep `/games`; ADR 0063 already plans `/v1/games/{app_id}`.\n\n";

/// A session document: exchange history, then the run queue the operator
/// types into. The shared history keeps the three-way merge anchored, as in
/// the measured 940 KB document.
fn session(exchange: &str, run_tail: &str) -> String {
    let history: String = (0..120)
        .map(|turn| {
            format!(
                "### Re: turn {turn} — agent-doc\n\nChecked the deploy log for rollout {turn}; nothing failed.\n\n"
            )
        })
        .collect();
    format!(
        concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Should we rename /games?\n",
            "{}{}",
            "<!-- /agent:exchange -->\n\n",
            "## scratch <!-- agent:run id=\"scratch\" subagents keep go -->\n",
            "- ### ~~Should we deprecate `/games/{{id}}` with `/apps/{{id}}`? [#q-c41e44ccd5a4]~~\n",
            "- 🙋 [#q-c41e44ccd5a4] follow-up: operator: confirm \"keep `/games`\". [operator-verify]\n",
            "{}",
            "{}\n",
        ),
        history, exchange, run_tail, RUN_CLOSE,
    )
}

fn relay_text(file: &std::path::Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached relay's current text, got {other:?}"),
    }
}

/// Apply `next` to the editor replica as one local edit of the changed span.
fn edit(file: &std::path::Path, client_id: u64, next: &str) {
    let current = relay_text(file);
    let old: Vec<char> = current.chars().collect();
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
    agent_doc_crdt_relay_io::with_hub(file, |hub| {
        hub.apply_local(client_id, prefix as u32, removed, &inserted)
            .unwrap();
    })
    .unwrap();
}

/// The rows of the run queue the operator typed (`Should we unify`).
fn typed_rows(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.contains("Should we unify"))
        .collect()
}

#[test]
fn a_write_over_a_backspaced_typo_cut_keeps_the_operators_row_once() {
    let disk = session("", "");
    let (dir, file) = temp_doc(&disk);
    seed_reliable_sync_open(&file, IDENTITY);
    let (client_id, _bootstrap) = test_support_register_replica_for_file(&file, IDENTITY)
        .unwrap()
        .expect("editor replica should attach");

    // The operator has typed the row up to the typo; the agent's target is
    // derived over that cut, its base is the disk projection.
    let typo_cut = session("", TYPO_CUT);
    edit(&file, client_id, &typo_cut);
    let target = session(RESPONSE, TYPO_CUT);

    // Inside the write's first attempt the operator backspaces the stray `s`
    // and finishes the row.
    let finished = session("", FINISHED);
    let finish_file = file.clone();
    deferred_write_append_hook::install(move || edit(&finish_file, client_id, &finished));
    let write = apply_canonical_replace_if_attached(&file, &disk, &target, SOURCE);
    deferred_write_append_hook::clear();
    write.unwrap().expect("attached CRDT write");

    let written = relay_text(&file);
    let retained = pending_document_write(&file).map(|pending| pending.target_content);
    let log = ops_log(&dir);
    seed_reliable_sync_close(&file, IDENTITY);

    assert!(
        log.contains(&format!("{SOURCE}_crdt_write_coalesced_retry"))
            || log.contains(&format!("{SOURCE}_crdt_write_held_for_editor_ops")),
        "precondition: the operator finished the row while the write was in flight:\n{log}"
    );
    assert_eq!(
        typed_rows(&written),
        vec![FINISHED.trim_end()],
        "the operator's row exists once, as finished, with no keystroke cut kept as a row:\n{written}"
    );
    assert!(
        written.contains(RESPONSE.trim_end()),
        "the response landed:\n{written}"
    );
    if let Some(retained) = retained {
        assert_eq!(
            typed_rows(&retained),
            vec![FINISHED.trim_end()],
            "the retained target keeps no keystroke cut either:\n{retained}"
        );
    }
}

/// `#q-409fe052d204`: the operator's `pull/495` tree as the agent's target
/// saw it (the keystroke cut, trailing space included) and as the operator
/// finished it: ` into haiven-sdk#495` inserted mid-row, `?` typed, the
/// trailing space deleted, and a `%%` title comment added above the row.
const PR495: &str = "- ### https://github.com/haiven-dev/haiven-sdk/pull/495\n";
const MERGE_CUT: &str = "  - Can we merge in https://github.com/haiven-dev/haiven-sdk/pull/496 and close https://github.com/haiven-dev/haiven-sdk/pull/496 \n";
const MERGE_TITLE: &str =
    "  - %% fix(release): plan a multi-commit rebase merge and read the integration branch %%\n";
const MERGE_FINISHED: &str = "  - Can we merge in https://github.com/haiven-dev/haiven-sdk/pull/496 into haiven-sdk#495 and close https://github.com/haiven-dev/haiven-sdk/pull/496?\n";

/// Measured on haiven-dev `tasks/sdk/sdk-dev.md`, 2026-12-11T07:13:04Z-
/// 07:13:41Z (ops.log): the legacy `serialized_atomic_write` derived its
/// target over the editor cut holding `MERGE_CUT` and retried
/// (`compare_and_swap_raced`) while the operator revised the row in the
/// MIDDLE. Its CP write grew the relay by exactly the cut row's 131 bytes
/// (`content_len=1923780` -> `1923911`), and the resurrected pre-edit row
/// dispatched as a duplicate prompt beside the finished one.
#[test]
fn a_write_over_a_mid_row_revised_cut_keeps_the_operators_row_once() {
    fn merge_rows(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|line| line.contains("Can we merge in"))
            .collect()
    }
    let disk = session("", "");
    let (dir, file) = temp_doc(&disk);
    seed_reliable_sync_open(&file, IDENTITY);
    let (client_id, _bootstrap) = test_support_register_replica_for_file(&file, IDENTITY)
        .unwrap()
        .expect("editor replica should attach");

    let cut_tail = format!("{PR495}{MERGE_CUT}");
    edit(&file, client_id, &session("", &cut_tail));
    let target = session(RESPONSE, &cut_tail);

    let finished = session("", &format!("{PR495}{MERGE_TITLE}{MERGE_FINISHED}"));
    let finish_file = file.clone();
    deferred_write_append_hook::install(move || edit(&finish_file, client_id, &finished));
    let write = apply_canonical_replace_if_attached(&file, &disk, &target, SOURCE);
    deferred_write_append_hook::clear();
    write.unwrap().expect("attached CRDT write");

    let written = relay_text(&file);
    let retained = pending_document_write(&file).map(|pending| pending.target_content);
    let log = ops_log(&dir);
    seed_reliable_sync_close(&file, IDENTITY);

    assert!(
        log.contains(&format!("{SOURCE}_crdt_write_coalesced_retry"))
            || log.contains(&format!("{SOURCE}_crdt_write_held_for_editor_ops")),
        "precondition: the operator revised the row while the write was in flight:\n{log}"
    );
    assert_eq!(
        merge_rows(&written),
        vec![MERGE_FINISHED.trim_end()],
        "the operator's row exists once, as finished; the pre-edit cut is not resurrected as a new row:\n{written}"
    );
    assert!(
        written.contains(MERGE_TITLE.trim_end()),
        "the operator's title comment survives:\n{written}"
    );
    assert!(
        written.contains(RESPONSE.trim_end()),
        "the response landed:\n{written}"
    );
    if let Some(retained) = retained {
        assert_eq!(
            merge_rows(&retained),
            vec![MERGE_FINISHED.trim_end()],
            "the retained target keeps no pre-edit cut either:\n{retained}"
        );
    }
}
