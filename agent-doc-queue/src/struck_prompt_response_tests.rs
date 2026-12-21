use super::*;

#[test]
fn questions_and_short_answers_are_reply_shaped() {
    assert!(is_operator_reply_shape("Is this done?"));
    assert!(is_operator_reply_shape("👀 Is this done?"));
    assert!(is_operator_reply_shape("Apache-2.0"));
    assert!(is_operator_reply_shape(
        "~~Apache-2.0 — auto-struck: completed by #decideapi (#qftbklgstrike)~~"
    ));
    assert!(is_operator_reply_shape(
        "~~🗑\u{fe0f} Since we set up the token, can you use the workflow to add this now?~~"
    ));
    assert!(is_operator_reply_shape("yes [#q-0123456789ab]"));
    assert!(!is_operator_reply_shape(
        "Fix JB File Cache Conflict dialogs on every save"
    ));
    assert!(!is_operator_reply_shape("Repair cache duplication on save"));
}

#[test]
fn row_prose_strips_binary_decorations_only() {
    assert_eq!(
        row_prose("~~🗑\u{fe0f} Is this done? — auto-struck: completed by #x (#qftbklgstrike)~~"),
        "Is this done?"
    );
    assert_eq!(
        row_prose("Choose the license [operator-verify] [#q-6bbeb70951ea]"),
        "Choose the license"
    );
}

#[test]
fn abbreviated_response_is_one_tree_under_the_row() {
    let lines = abbreviated_strike_response_lines("Fix the parser", 2, "Already done:\n #fix.");
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("    - **Response [#r-"), "{lines:?}");
    assert!(
        agent_doc_markdown_ast::exchange_tree::is_compact_response_id(
            lines[0]
                .trim()
                .trim_start_matches("- **Response ")
                .trim_end_matches("**")
        )
    );
    assert_eq!(lines[1], "      - **Summary:** Already done: #fix.");
    assert_eq!(lines[2], "      - **State:** Complete.");
    assert_eq!(
        strike_response_id("Fix the parser"),
        strike_response_id(" Fix the parser ")
    );
}

/// The three live 2026-11-22 shapes (private names replaced): two operator
/// replies the `#qftbklgstrike` semantic strike buried as "completed by" an
/// unrelated id, and an operator question struck with no response at all.
const LIVE_SHAPES: &str = concat!(
    "## scratch <!-- agent:run id=\"scratch\" subagents keep go -->\n",
    "- ### 🙋 🔒 follow up: operator: decide whether code comments that cite private ids count as an IP issue. [operator-verify] [#q-5296275f2730]\n",
    "  - ~~Is this done? — auto-struck: completed by #installplugin (#qftbklgstrike)~~\n",
    "- ### Choose the C++ SDK license before the first cpp zip ships.\n",
    "  - ~~Apache-2.0 — auto-struck: completed by #decideapi (#qftbklgstrike)~~\n",
    "- ### 🙋 🔒 follow up: human (repository maintainer): set the token expiry variable. [operator-verify] [#q-ba8b54170b82]\n",
    "  - 🙋 Use the browser bridge to run the workflow with the current token. [operator-verify]\n",
    "    - ~~🗑\u{fe0f} Since we set up the token, can you use the workflow to add this now?~~\n",
    "- ### ~~How do I mint the token?~~\n",
    "  - **Response [#r-7ec8bf1541c3]**\n",
    "    - **Summary:** At the token settings page with only the repo scope.\n",
    "    - **State:** Complete.\n",
    "- ~~Fix JB File Cache Conflict dialogs on every save — auto-struck: completed by #jbcache (#qftbklgstrike)~~\n",
    "<!-- /agent:run -->\n",
);

#[test]
fn reports_every_unanswered_struck_operator_prompt_and_nothing_else() {
    let rows = unanswered_struck_prompt_rows(LIVE_SHAPES);
    let summary = rows
        .iter()
        .map(|row| (row.line, row.reason))
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            (3, UnansweredStruckReason::SemanticStrikeOfReply),
            (5, UnansweredStruckReason::SemanticStrikeOfReply),
            (8, UnansweredStruckReason::QuestionWithoutResponse),
        ],
        "{rows:#?}"
    );
    assert_eq!(
        rows[0].row,
        "- ~~Is this done? — auto-struck: completed by #installplugin (#qftbklgstrike)~~"
    );
    let rendered = rows[2].to_string();
    assert!(rendered.contains("#strucknoresponse"), "{rendered}");
    assert!(rendered.contains("line 8"), "{rendered}");
    assert!(rendered.contains("un-strikes"), "{rendered}");
}

#[test]
fn a_struck_question_with_its_response_is_answered() {
    let document = concat!(
        "<!-- agent:queue -->\n",
        "- ~~Is this done?~~\n",
        "  - **Response [#r-0123456789ab]**\n",
        "    - **Summary:** Yes.\n",
        "<!-- /agent:queue -->\n",
    );
    assert!(unanswered_struck_prompt_rows(document).is_empty());

    let consumed = concat!(
        "<!-- agent:queue -->\n",
        "- ~~Is this done?~~\n",
        "  - **Consumed by:** [#r-0123456789ab]. You can delete this subtree.\n",
        "<!-- /agent:queue -->\n",
    );
    assert!(unanswered_struck_prompt_rows(consumed).is_empty());
}

#[test]
fn repair_leaves_a_semantic_strike_of_a_reply_reported() {
    let document = concat!(
        "<!-- agent:queue -->\n",
        "  - ~~Is this done? — auto-struck: completed by #other (#qftbklgstrike)~~\n",
        "<!-- /agent:queue -->\n",
    );
    assert!(repair_unanswered_struck_questions(document).is_none());
    assert_eq!(unanswered_struck_prompt_rows(document).len(), 1);
}

/// A struck question with no response gets a tree and an exchange record.
/// The tree has no `**State:**`, so it does not decide the question and does
/// not change how the parent gate reads the row.
#[test]
fn repair_attaches_a_non_deciding_response_and_exchange_record() {
    let document = concat!(
        "<!-- agent:exchange -->\n",
        "### Re: older\n\n",
        "Nothing about this row.\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue -->\n",
        "- ### 🙋 🔒 follow-up: operator: decide the scope. [operator-verify] [#q-0123456789ab]\n",
        "  - ~~Is this tree done?~~\n",
        "  - **Next:** you — decide the scope. Reply under this row with your answer ▫️ <!-- agent-doc:reply -->\n",
        "    - ~~The scope note is recorded.~~\n",
        "      - **Response [#r-1966d0964d8a]**\n",
        "        - **Summary:** The scope note is recorded.\n",
        "        - **State:** Complete.\n",
        "<!-- /agent:queue -->\n",
    );
    let before =
        crate::queue_tree::queue_tree(document, &crate::queue_tree::QueueTreeOptions::default())
            .unwrap();
    let before_gate = before
        .nodes
        .iter()
        .find(|node| node.full_text.contains("decide the scope"))
        .expect("gate");
    let before_question = before
        .nodes
        .iter()
        .find(|node| node.full_text.contains("Is this tree done?"))
        .expect("question");
    assert!(!before_question.response_open);
    assert!(!before_question.response_complete);
    let before_resolution = before_gate.resolution;

    let repaired = repair_unanswered_struck_questions(document).expect("repair");
    assert!(repair_unanswered_struck_questions(&repaired).is_none());
    assert!(unanswered_struck_prompt_rows(&repaired).is_empty());

    let question_at = repaired.find("~~Is this tree done?~~").unwrap();
    let next_at = repaired[question_at..].find("**Next:**").unwrap();
    let between = &repaired[question_at..question_at + next_at];
    assert!(between.contains("**Response [#r-"), "{between}");
    assert!(!between.contains("**State:**"), "{between}");
    assert!(
        between.contains("does not decide the question"),
        "{between}"
    );
    let id = between
        .split("[#")
        .nth(1)
        .unwrap()
        .split(']')
        .next()
        .unwrap();
    assert!(
        repaired.matches(id).count() >= 2,
        "the exchange record must carry {id}:\n{repaired}"
    );
    assert!(repaired.contains("### Re: Queue response:"), "{repaired}");

    let after =
        crate::queue_tree::queue_tree(&repaired, &crate::queue_tree::QueueTreeOptions::default())
            .unwrap();
    let after_gate = after
        .nodes
        .iter()
        .find(|node| node.full_text.contains("decide the scope"))
        .expect("gate");
    let after_question = after
        .nodes
        .iter()
        .find(|node| node.full_text.contains("Is this tree done?"))
        .expect("question");
    assert_eq!(after_gate.resolution, before_resolution);
    assert!(!after_question.response_open);
    assert!(!after_question.response_complete);

    let synced = crate::response_tree_sync::sync_response_trees_striking(&repaired, &|_| false);
    let settled = synced
        .as_ref()
        .map(|synced| synced.document.as_str())
        .unwrap_or(repaired.as_str());
    let question_at = settled
        .find("~~Is this tree done?~~")
        .expect("the question stays struck");
    let response_at = settled[question_at..]
        .find("**Response [#r-")
        .map(|at| question_at + at)
        .expect("the gap response stays");
    let response_line_start = settled[..response_at].rfind('\n').map_or(0, |at| at + 1);
    let response_indent = settled[response_line_start..]
        .chars()
        .take_while(|character| *character == ' ')
        .count();
    let mut end = response_line_start;
    for (offset, line) in settled[response_line_start..]
        .split_inclusive('\n')
        .enumerate()
    {
        if offset > 0 {
            let indent = line.len() - line.trim_start_matches(' ').len();
            if !line.trim().is_empty() && indent <= response_indent {
                break;
            }
        }
        end += line.len();
    }
    let gap = &settled[response_line_start..end];
    assert!(
        !gap.contains("**State:**"),
        "sync must not decide the question:\n{gap}"
    );
    assert!(crate::response_tree_sync::sync_response_trees_striking(settled, &|_| false).is_none());
}

#[test]
fn a_question_mark_inside_a_sentence_still_asks() {
    assert!(is_question(
        "Will the release include private IP? It should not."
    ));
    assert!(is_question(
        "~~Will the release include private IP? It should not.~~"
    ));
    assert!(!is_question(
        "See https://example.com/path?foo=1 for the note."
    ));
    assert!(!is_operator_reply_shape(
        "Will the release include private IP? It should not."
    ));
}

/// `#strucknoresponse`: a question that states a conclusion after `?` still
/// gets the non-deciding gap when nothing answers it. The gap has no State.
#[test]
fn repair_covers_a_question_that_does_not_end_the_line() {
    let document = concat!(
        "<!-- agent:queue -->\n",
        "- ~~Will the release include private IP? It should not.~~\n",
        "<!-- /agent:queue -->\n",
    );
    let repaired = repair_unanswered_struck_questions(document).expect("repair");
    assert!(repair_unanswered_struck_questions(&repaired).is_none());
    let question_at = repaired
        .find("~~Will the release include private IP? It should not.~~")
        .expect("question");
    let tree = &repaired[question_at..];
    assert!(tree.contains("**Response [#r-"), "{tree}");
    assert!(tree.contains("does not decide the question"), "{tree}");
    assert!(!tree.contains("**State:**"), "{tree}");
}

/// `#strucknoresponse`: the live 2026-12-20 row (`tasks/agent-doc/agent-doc-bugs.md`,
/// `[#q-da4cecac6814]`). The ids are pinned from that document: the tree an
/// earlier binary wrote hashed the row with its open-work count token.
const LIVE_ROW: &str = "feature/bug fix iteration on agent-doc is starting to take a long time. Assess why the time to iterate is increasing. Create a plan to speed up iteration. [#q-da4cecac6814]";
const LIVE_ECHO_SUMMARY: &str = "Answered by a committed exchange echo of this row.";

#[test]
fn strike_id_ignores_the_open_work_count_token() {
    let counted = format!("(2 decisions, 1 action) {LIVE_ROW}");
    // A row without a token keeps the id every earlier binary gave it.
    assert_eq!(strike_response_id(LIVE_ROW), "r-5429f76b5503");
    assert_eq!(strike_response_id(&counted), strike_response_id(LIVE_ROW));
    // The id the live tree carries, from before the token was ignored.
    assert_eq!(raw_strike_response_id(&counted), "r-1b6eb49f3b9a");
    // Other projection stays part of the id; only the count is stripped.
    assert_ne!(
        strike_response_id(&format!("🔒 {LIVE_ROW}")),
        strike_response_id(LIVE_ROW)
    );
}

/// The row as the live document held it once a strike's heading was lost:
/// live again, with that strike's tree and the worker's response beneath it.
fn live_row_queue(heading: &str, trees: usize) -> String {
    let mut body = format!("- ### {heading}\n");
    for _ in 0..trees {
        body.push_str(concat!(
            "  - **Response [#r-1b6eb49f3b9a]**\n",
            "    - **Summary:** Answered by a committed exchange echo of this row.\n",
            "    - **State:** Complete.\n",
        ));
    }
    body.push_str(concat!(
        "  - **Response [#r-ceace41a5a07]**\n",
        "    - **Timestamp:** 2026-12-19T18:43:19.000Z\n",
        "    - **Summary:** The hosted CI `check` job is what slows each iteration.\n",
        "    - **State:** Complete.\n",
        "  - 🙋 [#q-ce77e58c72c4] follow-up: operator: run the sudo commands. [operator-verify] [#q-4e0cd0ec6fab]\n",
        "- do [#beta]\n",
    ));
    body
}

fn strike_live_row(body: &str) -> String {
    let entries = crate::document_queue::parse(body).unwrap();
    let index = entries
        .iter()
        .position(
            |entry| matches!(entry, QueueEntry::Prompt(p) if p.text.ends_with("[#q-da4cecac6814]")),
        )
        .expect("live row");
    let QueueEntry::Prompt(row) = &entries[index] else {
        unreachable!()
    };
    let row = row.clone();
    let mut out = entries[..index].to_vec();
    out.push(QueueEntry::Completed(row.clone()));
    out.extend(strike_response_entries_for_row(
        &entries,
        index,
        &row.text,
        row.indent,
        LIVE_ECHO_SUMMARY,
    ));
    out.extend_from_slice(&entries[index + 1..]);
    crate::document_queue::render(&out)
}

/// The re-rendered count token made the row text, and so the strike id,
/// identical to the strike before it: the second strike wrote a byte-equal
/// second tree. A strike that finds its tree under the row writes none.
#[test]
fn restrike_with_rerendered_count_token_keeps_one_tree() {
    let body = live_row_queue(&format!("(2 decisions, 1 action) {LIVE_ROW}"), 1);
    let struck = strike_live_row(&body);
    assert_eq!(
        struck.matches("**Response [#r-1b6eb49f3b9a]**").count(),
        1,
        "{struck}"
    );
    assert_eq!(struck.matches("**Response [#r-").count(), 2, "{struck}");
    assert!(
        struck.contains(&format!("- ### ~~(2 decisions, 1 action) {LIVE_ROW}~~")),
        "{struck}"
    );
}

/// The operator deleted the token: the row text no longer hashes to the
/// tree's id. The tree is still this strike's, by its Summary.
#[test]
fn restrike_after_operator_deleted_count_token_keeps_one_tree() {
    let struck = strike_live_row(&live_row_queue(LIVE_ROW, 1));
    assert_eq!(
        struck.matches("**Response [#r-1b6eb49f3b9a]**").count(),
        1,
        "{struck}"
    );
    assert!(!struck.contains("r-5429f76b5503"), "{struck}");
    assert!(
        struck.contains(&format!("- ### ~~{LIVE_ROW}~~")),
        "{struck}"
    );
}

/// A row with no strike tree still gets one: the guard only skips a copy.
#[test]
fn first_strike_still_writes_its_tree() {
    let body = format!("- ### {LIVE_ROW}\n- do [#beta]\n");
    let struck = strike_live_row(&body);
    assert!(
        struck.contains(&format!(
            "- ### ~~{LIVE_ROW}~~\n  - **Response [#r-5429f76b5503]**\n    - **Summary:** {LIVE_ECHO_SUMMARY}\n    - **State:** Complete.\n"
        )),
        "{struck}"
    );
    // A different strike's tree (another summary, another id) is not this one.
    let other = format!(
        "- ### {LIVE_ROW}\n  - **Response [#r-0123456789ab]**\n    - **Summary:** Already done: `#x` completed this work.\n    - **State:** Complete.\n- do [#beta]\n"
    );
    assert_eq!(
        strike_live_row(&other).matches("**Response [#r-").count(),
        2
    );
}

/// The already-doubled shape (commit b0e577cc8a): queue sync's self-repair
/// collapses the same-id copies to one, and a strike after it adds none.
#[test]
fn sync_collapses_the_doubled_live_tree_and_a_restrike_keeps_it_single() {
    let document = format!(
        "<!-- agent:run id=\"main\" -->\n{}<!-- /agent:run -->\n",
        live_row_queue(LIVE_ROW, 2)
    );
    let (repaired, repairs) =
        crate::self_repair::self_repair_document(&document, &|_, _| false, &|_| true)
            .expect("the duplicate tree collapses");
    assert!(
        repairs.iter().any(|repair| repair.kind
            == crate::self_repair::SelfRepairKind::DuplicateResponseTree
            && repair.detail == "[#r-1b6eb49f3b9a]"),
        "{repairs:?}"
    );
    assert_eq!(
        repaired.matches("**Response [#r-1b6eb49f3b9a]**").count(),
        1,
        "{repaired}"
    );
    assert_eq!(
        repaired.matches("**Response [#r-ceace41a5a07]**").count(),
        1,
        "{repaired}"
    );
    let components = agent_doc_element::element::parse(&repaired).unwrap();
    let queue = components
        .iter()
        .find(|c| c.name == "queue")
        .expect("queue");
    let struck = strike_live_row(queue.content(&repaired));
    assert_eq!(
        struck.matches("**Response [#r-1b6eb49f3b9a]**").count(),
        1,
        "{struck}"
    );
    assert_eq!(struck.matches("**Response [#r-").count(), 2, "{struck}");
}
