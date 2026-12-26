use super::*;

use crate::queue_tree::{QueueTreeOptions, queue_tree};
use crate::response_tree_sync::sync_response_trees_striking;
use crate::tree_status::{plan_delete_deletable, tree_status};

fn doc(body: &str) -> String {
    format!("<!-- agent:queue id=\"main\" -->\n{body}<!-- /agent:queue -->\n")
}

fn reply(text: &str, response_id: &str, state: &str) -> String {
    format!(
        "  - ~~🗑️ {text}~~\n    - **Response [#r-{response_id}]**\n      - **Timestamp:** 2026-12-01T07:32:06.000Z\n      - **Summary:** Recorded.\n      - **State:** {state}\n      - **Guidance:** ✅ Done.\n"
    )
}

const DECIDE_HEAD: &str = "- ### 🙋 🔒 [#q-aaaaaaaa0001] follow-up: operator: decide whether the widget rename fits the naming rule. [operator-verify] [#q-aaaaaaaa0002]\n";
const AUTHORIZE_HEAD: &str = "- ### 🙋 🔒 [#q-aaaaaaaa0001] follow-up: operator: authorize `#push` for an agent to open the release PR. [operator-verify] [#q-aaaaaaaa0003]\n";
const CHOOSE_HEAD: &str = "- ### 🙋 🔒 follow up on an action item from queue item “What is the policy?”: operator: choose the claims policy: C (recommended), A, B or D. Confirm the sample scope ([#q-aaaaaaaa0004]). [operator-verify] [#q-aaaaaaaa0005]\n";

fn sync(document: &str) -> String {
    sync_response_trees_striking(document, &|_| false)
        .map(|synced| synced.document)
        .unwrap_or_else(|| document.to_string())
}

fn gate_node(document: &str) -> crate::queue_tree::QueueTreeNode {
    let tree = queue_tree(document, &QueueTreeOptions::default()).unwrap();
    tree.nodes
        .into_iter()
        .find(|node| node.depth == 0)
        .expect("a top-level row")
}

#[test]
fn reply_question_shape() {
    assert!(reply_is_question("Should the sandbox cross teams?"));
    assert!(reply_is_question("Can we keep it? I have the PRs open."));
    assert!(reply_is_question(
        "Where is it forbidden? What is the excerpt? [#q-1]"
    ));
    assert!(!reply_is_question("authorized [#q-5b534c85f396]"));
    assert!(!reply_is_question(
        "There are no external users. Only internal testing."
    ));
    assert!(!reply_is_question(
        "see https://example.test/a?b=1 and ship it"
    ));
    assert!(!reply_is_question("ship it with `--flag?`"));
}

#[test]
fn answered_decision_reply_closes_the_gate_and_its_tree() {
    let document = doc(&format!(
        "{DECIDE_HEAD}{}- ### 📥 unrelated work [#other]\n",
        reply(
            "There are no external users. Only internal testing.",
            "aaaaaaaa0010",
            "Complete."
        )
    ));
    let node = gate_node(&document);
    assert_eq!(
        node.resolution,
        Some(crate::queue_tree::RowResolution::GateAnswered)
    );
    let status = tree_status(&document, 2).unwrap();
    assert!(status.you.is_empty(), "{status:?}");
    assert!(
        status.agent[0].action.contains("answered this gate"),
        "{status:?}"
    );

    let synced = sync(&document);
    assert!(
        synced.contains(
            "- ### ~~🗑️ [#q-aaaaaaaa0001] follow-up: operator: decide whether the widget rename fits the naming rule. [operator-verify] [#q-aaaaaaaa0002]~~\n"
        ),
        "{synced}"
    );
    assert!(!synced.contains("**Next:**"), "{synced}");
    assert!(synced.contains("- ### 📥 unrelated work [#other]\n"));
    // A second pass changes nothing.
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());

    // tree-status and delete-tree agree: the whole tree goes.
    let status = tree_status(&synced, 2).unwrap();
    assert!(
        status.you.is_empty() && status.agent.is_empty(),
        "{status:?}"
    );
    assert_eq!(status.deletable.len(), 1, "{status:?}");
    assert_eq!(status.deletable[0].line, 2);
    let plan = plan_delete_deletable(&synced, 2).unwrap();
    assert!(
        !plan.document.contains("widget rename"),
        "{}",
        plan.document
    );
    assert!(plan.document.contains("unrelated work [#other]"));
}

#[test]
fn authorization_reply_closes_the_gate() {
    let document = doc(&format!(
        "{AUTHORIZE_HEAD}{}",
        reply("authorized [#q-aaaaaaaa0011]", "aaaaaaaa0012", "Complete.")
    ));
    let synced = sync(&document);
    assert!(
        synced.contains("- ### ~~🗑️ [#q-aaaaaaaa0001] follow-up: operator: authorize"),
        "{synced}"
    );
}

#[test]
fn question_only_replies_keep_the_gate_open_with_a_next_row() {
    let document = doc(&format!(
        "{CHOOSE_HEAD}{}{}",
        reply(
            "Should the sandbox cross teams? [#q-aaaaaaaa0013]",
            "aaaaaaaa0014",
            "Complete."
        ),
        reply(
            "Where is that forbidden? What is the excerpt? [#q-aaaaaaaa0015]",
            "aaaaaaaa0016",
            "Complete."
        )
    ));
    let node = gate_node(&document);
    assert_eq!(node.resolution, None);
    assert_eq!(
        node.gate_replies,
        Some(GateReplies {
            answer_line: None,
            questions: 2
        })
    );

    let synced = sync(&document);
    let next = "  - **Next:** you — choose the claims policy: C (recommended), A, B or D. Reply under this row with your answer (evidence: your 2 questions below are answered; delete them when read) ▫️ <!-- agent-doc:reply -->\n";
    assert!(
        synced.contains(&format!("{CHOOSE_HEAD}{next}")),
        "the Next row is the gate's first child:\n{synced}"
    );
    // The head stays a live gate; the Next row is not a queue row.
    assert!(
        synced.contains("- ### 🙋 🔒 follow up on an action item"),
        "{synced}"
    );
    let tree = queue_tree(&synced, &QueueTreeOptions::default()).unwrap();
    assert!(
        tree.nodes
            .iter()
            .all(|node| !node.text.contains("**Next:**")),
        "{:?}",
        tree.nodes
    );
    let entries = crate::document_queue::parse(
        synced
            .split_once("-->\n")
            .unwrap()
            .1
            .rsplit_once("<!-- /agent:queue")
            .unwrap()
            .0,
    )
    .unwrap();
    assert!(
        crate::document_queue::prompts(&entries)
            .iter()
            .all(|prompt| !prompt.text.contains("**Next:**")),
        "{entries:?}"
    );
    // A second pass changes nothing, and the reply-row normalizer keeps the
    // row byte-for-byte (`#barereplymarker`).
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
    assert_eq!(
        agent_doc_markdown_ast::reply_row::normalize_reply_rows(&synced),
        synced
    );

    let status = tree_status(&synced, 2).unwrap();
    assert_eq!(status.you.len(), 1, "{status:?}");
    assert!(
        status.you[0].action.contains("`**Next:**` row"),
        "{status:?}"
    );
    assert_eq!(status.deletable.len(), 2, "{status:?}");
}

#[test]
fn a_live_reply_removes_the_next_row_and_its_answer_closes_the_gate() {
    let open = sync(&doc(&format!(
        "{CHOOSE_HEAD}{}",
        reply(
            "Should the sandbox cross teams? [#q-aaaaaaaa0013]",
            "aaaaaaaa0014",
            "Complete."
        )
    )));
    assert!(
        open.contains("**Next:** you — choose the claims policy"),
        "{open}"
    );

    // The operator types the answer under the gate: the Next row goes.
    let typed = open.replace(
        "  - ~~🗑️ Should",
        "  - C, keep it studio-only.\n  - ~~🗑️ Should",
    );
    let synced = sync(&typed);
    assert!(!synced.contains("**Next:**"), "{synced}");
    assert!(synced.contains("  - C, keep it studio-only.\n"), "{synced}");

    // Once that answer is struck with a complete response, the gate closes.
    let answered = synced.replace(
        "  - C, keep it studio-only.\n",
        &reply("C, keep it studio-only.", "aaaaaaaa0017", "Complete."),
    );
    let closed = sync(&answered);
    assert!(
        closed.contains("- ### ~~🗑️ follow up on an action item"),
        "{closed}"
    );
    assert!(!closed.contains("**Next:**"), "{closed}");
}

#[test]
fn a_reply_whose_response_says_work_remains_leaves_the_gate_alone() {
    let document = doc(&format!(
        "{DECIDE_HEAD}{}",
        reply("Ship it as is.", "aaaaaaaa0018", "Follow-up work remains.")
    ));
    assert_eq!(gate_node(&document).gate_replies, None);
    let synced = sync(&document);
    assert!(synced.contains("- ### 🙋"), "{synced}");
    assert!(!synced.contains("**Next:**"), "{synced}");
}

#[test]
fn a_gate_without_replies_gets_no_next_row() {
    let document = doc(DECIDE_HEAD);
    assert_eq!(gate_node(&document).gate_replies, None);
    assert!(reconcile_gate_next_rows(&document).is_none());
}

#[test]
fn an_answered_gate_in_a_keep_queue_is_struck_and_deletable() {
    let document = format!(
        "## prs <!-- agent:run id=\"prs\" subagents keep -->\n- ### https://example.test/org/repo/pull/7\n  - %% draft %%\n{DECIDE_HEAD}{}<!-- /agent:run -->\n",
        reply("Ship it as is.", "aaaaaaaa0019", "Complete.")
    );
    let synced = sync(&document);
    assert!(
        synced.contains("- ### ~~🗑️ [#q-aaaaaaaa0001] follow-up: operator: decide whether"),
        "{synced}"
    );
    // The keep queue's own container row stays.
    assert!(
        synced.contains("- ### https://example.test/org/repo/pull/7\n"),
        "{synced}"
    );
    let line = synced
        .lines()
        .position(|line| line.contains("decide whether the widget rename"))
        .unwrap()
        + 1;
    let status = tree_status(&synced, line).unwrap();
    assert_eq!(status.deletable.len(), 1, "{status:?}");
    assert_eq!(status.deletable[0].line, line);
}

#[test]
fn agent_owned_and_third_party_rows_are_not_gates() {
    let agent = doc(&format!(
        "- ### 🙋 [#q-aaaaaaaa0001] follow-up: agent: after the two contract PRs merge, bump the lock file. [operator-verify] [#q-aaaaaaaa0020]\n{}",
        reply("Both contract PRs are merged.", "aaaaaaaa0021", "Complete.")
    ));
    assert_eq!(gate_node(&agent).gate_replies, None);
    assert!(sync(&agent).contains("- ### 🙋"));

    let third_party = doc(&format!(
        "- ### 🙋 [#q-aaaaaaaa0001] follow-up: human (sample reviewer): approve the pull request. [operator-verify] [#q-aaaaaaaa0022]\n{}",
        reply("Pinged them.", "aaaaaaaa0023", "Complete.")
    ));
    assert_eq!(gate_node(&third_party).gate_replies, None);
    // `#taskcomplete`: the finished reply is not a gate verdict, but the
    // wait's own work is done, so the row is struck and the agent is asked
    // whether the queue tree still needs children.
    let synced = sync(&third_party);
    assert!(
        synced.contains("~~🗑️ [#q-aaaaaaaa0001] follow-up: human (sample reviewer):"),
        "{synced}"
    );
    assert!(
        synced.contains("[#q-aaaaaaaa0022] follow-up: agent: the task is complete."),
        "{synced}"
    );
    assert!(!synced.contains("**Next:**"), "{synced}");
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
}

#[test]
fn agent_verification_followup_projects_next_and_routes_the_completion_reply() {
    let document = format!(
        "## Sample PRs <!-- agent:run id=\"sample-prs\" subagents keep priority -->\n\
         - ### 🙋 🔒 [#q-aaaaaaaa0001] follow-up: agent: after the two contract PRs merge, bump the lock and run `make generate`. [operator-verify] [#q-aaaaaaaa0020]\n\
         {}{}<!-- /agent:run -->\n",
        reply(
            "[#wait-sample] The two contract PRs are merged.",
            "aaaaaaaa0021",
            "Complete."
        ),
        reply(
            "What is next for this `🙋 🔒` item? [#q-aaaaaaaa0022]",
            "aaaaaaaa0023",
            "Complete."
        ),
    );
    let open = sync(&document);
    let next = "  - **Next:** you — verify the agent's work above. When verified, add a `- done` child at this indentation.";
    assert!(open.contains(next), "{open}");
    assert_eq!(open.matches("**Next:**").count(), 1, "{open}");
    assert_eq!(sync(&open), open);
    let parent = gate_node(&open);
    assert_eq!(parent.state, QueueNodeState::WaitingOnYou);
    assert_eq!(parent.gate_replies, None);

    use crate::finished_duplicate::reconcile_finished_rows;
    assert!(
        reconcile_finished_rows(&open, Some(&open), &|_| false)
            .unwrap()
            .is_none()
    );
    let answered = open.replace("<!-- /agent:run -->", "  - done\n<!-- /agent:run -->");
    let struck = reconcile_finished_rows(&answered, Some(&answered), &|_| false)
        .unwrap()
        .expect("the operator's completion reply closes the verification row");
    assert!(gate_node(&struck).closed, "{struck}");
    assert!(
        struck.contains("~~🗑️ [#q-aaaaaaaa0001] follow-up: agent:"),
        "{struck}"
    );
    assert!(
        struck.contains("operator answered “done” (#opdonereply)"),
        "{struck}"
    );
    assert!(!struck.contains("**Next:**"), "{struck}");
    let closed = sync(&struck);
    assert_eq!(sync(&closed), closed);
}

fn indented(block: &str) -> String {
    block
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect::<String>()
}

#[test]
fn gates_nested_under_a_pull_request_head_close_or_say_what_is_left() {
    let document = format!(
        "## prs <!-- agent:run id=\"prs\" subagents keep -->\n- ### https://example.test/org/repo/pull/7\n  - %% draft %%\n{}{}{}{}<!-- /agent:run -->\n",
        indented(&DECIDE_HEAD.replacen("- ### ", "- ", 1)),
        indented(&reply("Ship it as is.", "aaaaaaaa0024", "Complete.")),
        indented(&CHOOSE_HEAD.replacen("- ### ", "- ", 1)),
        indented(&reply(
            "Which one is cheaper? [#q-aaaaaaaa0025]",
            "aaaaaaaa0026",
            "Complete."
        )),
    );
    let synced = sync(&document);
    assert!(
        synced.contains("  - ~~🗑️ [#q-aaaaaaaa0001] follow-up: operator: decide whether"),
        "the answered nested gate is struck on its own:\n{synced}"
    );
    assert!(
        synced.contains("- ### 🔒 https://example.test/org/repo/pull/7\n"),
        "the pull-request head stays, cut at its 🗑️ rows:\n{synced}"
    );
    assert!(
        synced.contains("  - 🙋 follow up on an action item from queue item “What is the policy?”"),
        "the question-only nested gate stays open:\n{synced}"
    );
    assert!(
        synced.contains(
            "    - **Next:** you — choose the claims policy: C (recommended), A, B or D. Reply under this row with your answer (evidence: your question below is answered; delete it when read) ▫️ <!-- agent-doc:reply -->\n"
        ),
        "{synced}"
    );
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
}

const SANDBOX_HEAD: &str = "- ### 🙋 🔒 [#q-0a9feb386564] follow-up: operator: decide whether open testing also opens sandbox chat. Recommended: **no**. [operator-verify] [#q-0eaf3210de6e]\n";

fn under_next(block: &str) -> String {
    block.lines().map(|line| format!("  {line}\n")).collect()
}

/// The operator answered under the projected `**Next:**` row, which is what
/// that row tells them to do. A struck sibling with no response (`Is this
/// done?`) must not freeze the gate on `🙋 🔒` with the finished action still
/// showing.
#[test]
fn reply_under_the_next_row_closes_the_gate_and_flips_the_lock_to_wastebasket() {
    let document = doc(&format!(
        "{SANDBOX_HEAD}  - ~~Is this done?~~\n  - **Next:** you — decide whether open testing also opens sandbox chat. Reply under this row with your answer (evidence: your question below is answered; delete it when read) ▫️ <!-- agent-doc:reply -->\n{}{}",
        under_next(&reply(
            "Testing also opens sandbox chat. Please ensure this is compatible with preview.2.",
            "bf5d2b3a2c39",
            "Complete."
        )),
        reply(
            "Sandbox chat should be included for game testing? [#q-9048b1fc4e8c]",
            "f722c66c328d",
            "Complete."
        )
    ));
    let node = gate_node(&document);
    assert_eq!(
        node.resolution,
        Some(crate::queue_tree::RowResolution::GateAnswered),
        "the verdict under Next is a gate reply, not a child of `Is this done?`"
    );

    let synced = sync(&document);
    assert!(
        synced.contains("- ### ~~🗑️ [#q-0a9feb386564] follow-up: operator: decide whether open testing also opens sandbox chat."),
        "the lock becomes the wastebasket once the ask is settled:\n{synced}"
    );
    assert!(!synced.contains("🙋 🔒"), "{synced}");
    assert!(!synced.contains("**Next:**"), "{synced}");
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
}

/// A finished first `**Next:**` whose reply is only a question stays `🙋 🔒`
/// and shows the action that remains, even when that projection is not the
/// first child.
#[test]
fn finished_question_under_the_next_row_shows_the_remaining_action_and_keeps_the_lock() {
    let document = doc(&format!(
        "{SANDBOX_HEAD}  - ~~Is this done?~~\n  - **Next:** you — stale action that already finished. Reply under this row with your answer (evidence: no answer yet) ▫️ <!-- agent-doc:reply -->\n{}",
        under_next(&reply(
            "Should sandbox chat stay private for open testing? [#q-aaaaaaaa0099]",
            "aaaaaaaa0098",
            "Complete."
        ))
    ));
    let node = gate_node(&document);
    assert_eq!(node.resolution, None);
    assert_eq!(
        node.gate_replies,
        Some(GateReplies {
            answer_line: None,
            questions: 1
        })
    );

    let synced = sync(&document);
    let next = "  - **Next:** you — decide whether open testing also opens sandbox chat. Reply under this row with your answer (evidence: your question below is answered; delete it when read) ▫️ <!-- agent-doc:reply -->\n";
    assert!(
        synced.contains(next),
        "the finished Next is replaced by the action that remains:\n{synced}"
    );
    assert_eq!(synced.matches("**Next:**").count(), 1, "{synced}");
    assert!(synced.contains("- ### 🙋 🔒 [#q-0a9feb386564]"), "{synced}");
    assert!(!synced.contains("~~🗑️ [#q-0a9feb386564]"), "{synced}");
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
}

const LICENSE_HEAD: &str = "- ### 🙋 🔒 [#q-aaaaaaaa0031] follow-up: operator (Product, owners and Legal): decide whether to keep license A alone, require B, or require C for outside contributions. Review the brief at notes/brief.md. [operator-verify] [#q-aaaaaaaa0032]\n";
const LICENSE_NEXT: &str = "  - **Next:** you — decide whether to keep license A alone, require B, or require C for outside contributions. Reply under this row with your answer (evidence: your 2 questions below are answered; delete them when read) ▫️ <!-- agent-doc:reply -->\n";

/// Every list line of the gate's subtree, with its indent, so a test can
/// say the tree has exactly one child level.
fn child_indents(document: &str) -> Vec<usize> {
    document
        .lines()
        .filter(|line| {
            line.trim_start().starts_with("- ~~") || line.trim_start().starts_with("- **Next:**")
        })
        .map(|line| line.len() - line.trim_start().len())
        .collect()
}

/// `#gatenext`: the operator asked a question under the projected
/// `**Next:**` row, then typed a new reply under the gate. Removing the
/// projection while that reply ran dropped only the `**Next:**` line, so the
/// earlier question kept its deeper indent with no parent row (seen live as
/// a malformed child tree under a `🙋 🔒` license decision).
#[test]
fn removing_the_next_row_lifts_the_reply_written_under_it() {
    let document = doc(&format!(
        "{LICENSE_HEAD}{LICENSE_NEXT}{}{}  - What are the next steps to release 0.0.3?\n",
        under_next(&reply(
            "What do you recommend? Should we bring this up with Product?",
            "aaaaaaaa0033",
            "Complete."
        )),
        reply("What is B and C?", "aaaaaaaa0034", "Complete."),
    ));
    let synced = sync(&document);
    assert!(!synced.contains("**Next:**"), "{synced}");
    assert!(
        synced.contains(&format!(
            "{LICENSE_HEAD}{}",
            reply(
                "What do you recommend? Should we bring this up with Product?",
                "aaaaaaaa0033",
                "Complete."
            )
        )),
        "the question answered under Next is a direct child again:\n{synced}"
    );
    assert_eq!(child_indents(&synced), vec![2, 2], "{synced}");

    // Once the new reply settles, the projection returns as the first child
    // and adopts nothing.
    let answered = synced.replace(
        "  - What are the next steps to release 0.0.3?\n",
        &reply(
            "What are the next steps to release 0.0.3? [#q-aaaaaaaa0036]",
            "aaaaaaaa0035",
            "Complete.",
        ),
    );
    let reopened = sync(&answered);
    let next = "  - **Next:** you — decide whether to keep license A alone, require B, or require C for outside contributions. Reply under this row with your answer (evidence: your 3 questions below are answered; delete them when read) ▫️ <!-- agent-doc:reply -->\n";
    assert!(
        reopened.contains(&format!(
            "{LICENSE_HEAD}{next}  - ~~🗑️ What do you recommend?"
        )),
        "{reopened}"
    );
    assert_eq!(child_indents(&reopened), vec![2, 2, 2, 2], "{reopened}");
    assert!(sync_response_trees_striking(&reopened, &|_| false).is_none());
}

/// The damaged tree an older binary left: no `**Next:**`, the first reply
/// still one level too deep, its siblings and the follow-up rows of the last
/// reply after it. A sync lifts the orphan and puts the projection back.
#[test]
fn an_orphaned_first_reply_is_lifted_when_the_projection_returns() {
    let tail = "- [#q-aaaaaaaa0036] follow-up: human (owner): recreate the empty repository. [operator-verify] [#q-aaaaaaaa0037]\n- 🙋 [#q-aaaaaaaa0036] follow-up: operator: choose the release order. [operator-verify]\n";
    let document = doc(&format!(
        "{LICENSE_HEAD}{}{}{}{tail}",
        under_next(&reply(
            "What do you recommend? Should we bring this up with Product?",
            "aaaaaaaa0033",
            "Complete."
        )),
        reply("What is B and C?", "aaaaaaaa0034", "Complete."),
        reply(
            "What are the next steps to release 0.0.3? [#q-aaaaaaaa0036]",
            "aaaaaaaa0035",
            "Complete."
        ),
    ));
    let synced = sync(&document);
    let next = "  - **Next:** you — decide whether to keep license A alone, require B, or require C for outside contributions. Reply under this row with your answer (evidence: your 3 questions below are answered; delete them when read) ▫️ <!-- agent-doc:reply -->\n";
    assert!(
        synced.contains(&format!(
            "{LICENSE_HEAD}{next}{}",
            reply(
                "What do you recommend? Should we bring this up with Product?",
                "aaaaaaaa0033",
                "Complete."
            )
        )),
        "{synced}"
    );
    assert_eq!(child_indents(&synced), vec![2, 2, 2, 2], "{synced}");
    assert!(
        synced.contains(tail),
        "the follow-up rows stay top-level:\n{synced}"
    );
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
}

/// `#taskcomplete`: the 🔒 row from haiven-dev `tasks/fpe.md`
/// (2026-12-21, `#q-80611188175e`). A `human (Product)` wait in a `keep`
/// queue held one struck operator reply whose response said `✅ Done. 🗑️
/// Safe to delete this tree.`, and nothing else. The reply is not a gate
/// verdict (`Pinged them.` would not be one either). Once every nested row
/// is finished, sync strikes the row with `🗑️` and prompts the agent to
/// check the queue tree, without waiting for an operator `- done`.
#[test]
fn a_kept_third_party_wait_is_struck_and_the_agent_is_prompted() {
    let document = format!(
        "## api-prs <!-- agent:run id=\"api-prs\" subagents keep -->\n\
         - ### 🔒 [#q-aaaaaaaa0041] follow-up: human (Product): Specify how confidence weights the 30-day mix, or leave the formula [TBD]. Specify: an agent can implement the mix. [operator-verify] [#q-aaaaaaaa0042]\n\
         {}<!-- /agent:run -->\n",
        reply(
            "Leave the formula. Research better formulas and implement the rest |> #pr-ready. [#q-aaaaaaaa0043] ⟦published⟧",
            "aaaaaaaa0044",
            "Complete."
        )
    );
    let node = gate_node(&document);
    assert_eq!(node.gate_replies, None, "a third-party wait is not a gate");
    assert_eq!(
        node.resolution,
        Some(crate::queue_tree::RowResolution::ThirdPartySettled)
    );

    let closed = sync(&document);
    let prompt = "- [#q-aaaaaaaa0042] follow-up: agent: the task is complete. Check whether the queue tree is complete. If it is not, add child nodes with the next tasks.\n";
    assert!(
        closed.contains("- ### ~~🗑️ [#q-aaaaaaaa0041] follow-up: human (Product):"),
        "a finished third-party wait is struck even in a keep queue:\n{closed}"
    );
    assert!(
        closed.contains(prompt),
        "the agent is told the task is complete and asked about the queue tree:\n{closed}"
    );
    assert_eq!(closed.matches(prompt).count(), 1, "{closed}");
    assert!(!closed.contains("**Next:**"), "{closed}");
    assert!(sync_response_trees_striking(&closed, &|_| false).is_none());
    let status = tree_status(&closed, 2).unwrap();
    assert_eq!(status.deletable.len(), 1, "{status:?}");
    assert_eq!(status.deletable[0].line, 2, "{status:?}");
    let plan = plan_delete_deletable(&closed, 2).unwrap();
    assert!(
        !plan.document.contains("30-day mix"),
        "delete-tree removes the struck wait:\n{}",
        plan.document
    );
    assert!(
        plan.document.contains("the task is complete"),
        "the agent prompt is the next row, not part of the deleted tree:\n{}",
        plan.document
    );
}

/// `#taskcomplete`: outside a `keep` queue, a finished reply strikes the
/// third-party wait the same way and prompts the agent once.
#[test]
fn a_finished_third_party_wait_outside_a_keep_queue_is_struck() {
    let document = doc(&format!(
        "- ### [#q-aaaaaaaa0051] follow-up: human (sample reviewer): approve the pull request. [operator-verify] [#q-aaaaaaaa0052]\n{}",
        reply("Pinged them.", "aaaaaaaa0053", "Complete.")
    ));
    let synced = sync(&document);
    assert!(gate_node(&synced).closed, "{synced}");
    assert!(
        synced.contains("~~🗑️ [#q-aaaaaaaa0051] follow-up: human (sample reviewer):"),
        "{synced}"
    );
    assert!(
        synced.contains("[#q-aaaaaaaa0052] follow-up: agent: the task is complete."),
        "{synced}"
    );
    assert!(!synced.contains("**Next:**"), "{synced}");
    assert!(sync_response_trees_striking(&synced, &|_| false).is_none());
}

/// A live child means the wait is not finished: no strike, no prompt.
#[test]
fn a_third_party_wait_with_a_live_child_stays_open() {
    let document = doc(&format!(
        "- ### [#q-aaaaaaaa0061] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0062]\n{}  - the review is still open\n",
        reply("Pinged them.", "aaaaaaaa0063", "Complete.")
    ));
    let synced = sync(&document);
    assert!(!gate_node(&synced).closed, "{synced}");
    assert!(!synced.contains("the task is complete"), "{synced}");
    assert!(!synced.contains("**Next:**"), "{synced}");
}

/// A live claim blocks the strike. The row stays, and the `**Next:**` row
/// still tells the operator how to close it with `- done`.
#[test]
fn a_claimed_third_party_wait_stays_open_with_its_next_row() {
    let document = doc(&format!(
        "- ### [#q-aaaaaaaa0071] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0072]\n{}",
        reply("Pinged them.", "aaaaaaaa0073", "Complete.")
    ));
    let claimed = |row: &str| row.contains("[#q-aaaaaaaa0072]");
    let synced = sync_response_trees_striking(&document, &claimed)
        .expect("the next row is still projected")
        .document;
    assert!(
        synced.contains("🔒 [#q-aaaaaaaa0071] follow-up: human (Product):"),
        "the claimed wait stays live:\n{synced}"
    );
    assert!(
        !synced.contains("~~🗑️ [#q-aaaaaaaa0071]"),
        "a live claim is not struck:\n{synced}"
    );
    assert!(
        synced.contains(
            "  - **Next:** Product — approve the formula. This row waits on them, not on the finished rows below: once their part is settled, add a `- done` child at this indentation (evidence: 1 finished row below)"
        ),
        "{synced}"
    );
    assert!(!synced.contains("the task is complete"), "{synced}");
}

/// `#taskcomplete`: a nested heading wait (`  - ###`) is struck as
/// `~~🗑️ ### …~~`, not `### ~~…~~`. The second form parses as a live row
/// when it is nested, so the glyph stays inside the strike. The open parent
/// keeps `🔒`, the task-complete prompt is inserted once, and a bare wait
/// with no nested rows stays open.
#[test]
fn a_nested_heading_third_party_wait_keeps_the_strike_and_paints_delete() {
    let bare = doc(
        "- ### [#q-aaaaaaaa0081] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0082]\n",
    );
    let bare_synced = sync(&bare);
    assert_eq!(
        bare_synced, bare,
        "a bare wait is unchanged:\n{bare_synced}"
    );
    assert!(
        !gate_node(&bare).resolution.is_some(),
        "a bare wait is not settled"
    );

    let nested_reply: String = reply("Pinged them.", "aaaaaaaa0095", "Complete.")
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect();
    let nested = format!(
        "## api <!-- agent:run id=\"api\" subagents keep -->\n- ### [#q-aaaaaaaa0091] Implement the feature while Product decides. [#q-aaaaaaaa0092]\n  - the implementation is still open\n  - ### [#q-aaaaaaaa0093] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0094]\n{nested_reply}<!-- /agent:run -->\n"
    );
    let nested_synced = sync(&nested);
    assert!(
        nested_synced.contains("  - ~~🗑️ ### [#q-aaaaaaaa0093] follow-up: human (Product):"),
        "a nested heading wait stays struck and carries 🗑️ inside ~~:\n{nested_synced}"
    );
    assert!(
        !nested_synced.contains("  - ### ~~"),
        "a nested ### ~~ body would parse as live:\n{nested_synced}"
    );
    assert!(
        nested_synced.contains("- ### 🔒 [#q-aaaaaaaa0091]"),
        "the open parent keeps 🔒:\n{nested_synced}"
    );
    assert!(
        !nested_synced.contains("**Next:**"),
        "a settled nested wait does not project Next:\n{nested_synced}"
    );
    assert!(
        nested_synced.contains("\n  - the implementation is still open\n"),
        "the open sibling stays under the parent:\n{nested_synced}"
    );
    assert!(
        nested_synced.contains("\n  - [#q-aaaaaaaa0094] follow-up: agent: the task is complete."),
        "the prompt is a sibling under the open parent:\n{nested_synced}"
    );
    assert_eq!(
        nested_synced.matches("the task is complete").count(),
        1,
        "{nested_synced}"
    );
    assert!(
        !nested_synced.contains("~~🗑️ [#q-aaaaaaaa0091]"),
        "the open parent is not struck:\n{nested_synced}"
    );
    assert!(
        sync_response_trees_striking(&nested_synced, &|_| false).is_none(),
        "a second sync does not add another prompt:\n{nested_synced}"
    );

    let wait_line = nested_synced
        .lines()
        .position(|line| line.contains("~~🗑️ ### [#q-aaaaaaaa0093]"))
        .expect("struck wait")
        + 1;
    let status = tree_status(&nested_synced, wait_line).unwrap();
    assert!(
        status.deletable.iter().any(|row| row.line == wait_line),
        "{status:?}"
    );
    let plan = plan_delete_deletable(&nested_synced, wait_line).unwrap();
    assert!(
        !plan.document.contains("[#q-aaaaaaaa0093]"),
        "delete-tree removes the nested struck wait:\n{}",
        plan.document
    );
    assert!(
        plan.document.contains("[#q-aaaaaaaa0091]"),
        "delete-tree keeps the open parent:\n{}",
        plan.document
    );
    assert!(
        plan.document.contains("the task is complete"),
        "the agent prompt stays:\n{}",
        plan.document
    );

    let child = reply(
        "Leave the formula. [#q-aaaaaaaa0043]",
        "aaaaaaaa0044",
        "Complete.",
    );
    let next = "  - **Next:** Product — Specify how confidence weights the 30-day mix, or leave the formula [TBD]. This row waits on them, not on the finished rows below: once their part is settled, add a `- done` child at this indentation (evidence: 1 finished row below) ▫️ <!-- agent-doc:reply -->\n";
    let with_next = format!(
        "## api-prs <!-- agent:run id=\"api-prs\" subagents keep -->\n- ### 🔒 [#q-aaaaaaaa0041] follow-up: human (Product): Specify how confidence weights the 30-day mix, or leave the formula [TBD]. [operator-verify] [#q-aaaaaaaa0042]\n{next}{child}<!-- /agent:run -->\n"
    );
    let closed = sync(&with_next);
    assert!(
        closed.contains("~~🗑️ [#q-aaaaaaaa0041] follow-up: human (Product):"),
        "an existing Next row does not block the strike:\n{closed}"
    );
    assert!(
        !closed.contains("**Next:**"),
        "the stale Next row is removed:\n{closed}"
    );
    assert_eq!(
        closed.matches("the task is complete").count(),
        1,
        "{closed}"
    );
    assert!(sync_response_trees_striking(&closed, &|_| false).is_none());

    let claimed_doc = doc(&format!(
        "- ### [#q-aaaaaaaa0071] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0072]\n{}",
        reply("Pinged them.", "aaaaaaaa0073", "Complete.")
    ));
    let claimed = |row: &str| row.contains("[#q-aaaaaaaa0072]");
    let held = sync_response_trees_striking(&claimed_doc, &claimed)
        .expect("next row")
        .document;
    let answered = held.replace("<!-- /agent:queue -->", "  - done\n<!-- /agent:queue -->");
    let resolved =
        crate::finished_duplicate::reconcile_finished_rows(&answered, Some(&answered), &|_| false)
            .expect("done reply resolves");
    let struck = resolved.expect("the operator done child closes the claimed wait");
    assert!(
        struck.contains("~~") && struck.contains("[#q-aaaaaaaa0071]"),
        "done strikes the wait:\n{struck}"
    );
}

/// `#taskcomplete`: a follow-up that only names its origin (`[#work]
/// follow-up: …`) has no trailing `[#q-…]` yet. Striking it must still hand
/// the agent the task-complete prompt. A second sync adds none.
#[test]
fn an_origin_reference_wait_without_its_own_id_still_prompts_the_agent() {
    let document = doc(&format!(
        "- [#work] follow-up: human (Product): approve the formula. [operator-verify]\n{}",
        reply("Pinged them.", "aaaaaaaa0101", "Complete.")
    ));
    let tree = queue_tree(&document, &QueueTreeOptions::default()).unwrap();
    let wait = tree
        .nodes
        .iter()
        .find(|node| node.full_text.contains("approve the formula"))
        .expect("wait");
    assert!(
        wait.id.is_none(),
        "the origin reference is not the row id: {wait:?}"
    );
    assert_eq!(
        wait.resolution,
        Some(crate::queue_tree::RowResolution::ThirdPartySettled),
        "{wait:?}"
    );
    let synced = sync(&document);
    let wait_line = synced
        .lines()
        .find(|line| line.contains("approve the formula"))
        .expect("struck wait");
    assert!(
        wait_line.contains("~~"),
        "the id-less wait is struck:\n{synced}"
    );
    assert!(
        synced.contains("the task is complete"),
        "the handoff is not dropped when the wait has no [#q-] id:\n{synced}"
    );
    assert_eq!(
        synced.matches("the task is complete").count(),
        1,
        "{synced}"
    );
    assert!(
        !synced.contains("[#work] follow-up: agent:"),
        "the origin id is not reused as this row's identity:\n{synced}"
    );
    assert!(
        sync_response_trees_striking(&synced, &|_| false).is_none(),
        "{synced}"
    );
}

/// `#taskcomplete`: the follow-up is part of the tree the first indicator
/// pass reads. A heading whose only child is a settled wait must not be
/// painted 🗑️ once that live prompt exists, and the struck wait carries 🗑️
/// on that same pass. A second sync is byte-for-byte idle.
#[test]
fn the_first_sync_paints_the_cut_with_the_task_complete_prompt_in_place() {
    let child = reply("Pinged them.", "aaaaaaaa0111", "Complete.")
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect::<String>();
    let document = doc(&format!(
        "- ### [#q-aaaaaaaa0112] Implement the feature while Product decides. [#q-aaaaaaaa0113]\n  - ### [#q-aaaaaaaa0114] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0115]\n{child}"
    ));
    let synced = sync(&document);
    let parent = synced
        .lines()
        .find(|line| line.contains("[#q-aaaaaaaa0112]"))
        .expect("parent");
    let wait = synced
        .lines()
        .find(|line| line.contains("[#q-aaaaaaaa0114]"))
        .expect("wait");
    assert!(
        !parent.contains('🗑'),
        "the parent is not the delete cut while the prompt is live:\n{parent}\n{synced}"
    );
    assert!(
        parent.contains('🔒'),
        "the open cut keeps the parent:\n{parent}\n{synced}"
    );
    assert!(
        wait.contains('🗑'),
        "the struck wait carries delete on the first pass:\n{wait}\n{synced}"
    );
    assert!(
        synced.contains("[#q-aaaaaaaa0115] follow-up: agent: the task is complete."),
        "{synced}"
    );
    assert!(
        sync_response_trees_striking(&synced, &|_| false).is_none(),
        "the first pass is already idempotent:\n{synced}"
    );
}

/// `#taskcomplete`: a nested wait whose own response says work remains is
/// not settled. Sync does not strike it and does not announce completion.
#[test]
fn a_nested_wait_with_an_open_response_is_not_settled() {
    let child = reply("Pinged them.", "aaaaaaaa0121", "Complete.")
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect::<String>();
    let document = doc(&format!(
        "- ### [#q-aaaaaaaa0122] Implement the feature. [#q-aaaaaaaa0123]\n  - the implementation is still open\n  - ### [#q-aaaaaaaa0124] follow-up: human (Product): approve the formula. [operator-verify] [#q-aaaaaaaa0125]\n    - **Response [#r-aaaaaaaa0126]**\n      - **Timestamp:** 2026-12-01T07:32:06.000Z\n      - **Summary:** Recorded.\n      - **State:** Follow-up work remains.\n      - **Guidance:** More work remains.\n{child}"
    ));
    let tree = queue_tree(&document, &QueueTreeOptions::default()).unwrap();
    let wait = tree
        .nodes
        .iter()
        .find(|node| node.full_text.contains("approve the formula"))
        .expect("wait");
    assert!(wait.response_open, "{wait:?}");
    assert_ne!(
        wait.resolution,
        Some(crate::queue_tree::RowResolution::ThirdPartySettled),
        "an open response keeps the wait eligible:\n{wait:?}"
    );
    let synced = sync(&document);
    let wait_line = synced
        .lines()
        .find(|line| line.contains("approve the formula"))
        .expect("wait line");
    assert!(
        !wait_line.contains("~~"),
        "the nested wait stays live:\n{wait_line}\n{synced}"
    );
    assert!(!synced.contains("the task is complete"), "{synced}");
    assert!(synced.contains("Follow-up work remains."), "{synced}");
}

#[test]
fn live_prompt_blocker_shows_and_refreshes_its_next_action() {
    let todo = "Run the package migration as the release agent";
    let document = format!(
        "{}<!-- agent:review -->
<!-- agent-doc:prompt-blocker -->
- [/] [#prompt-blocker-widget] The registry needs a migration.
  - **Complete by:** {todo}
  - **Prompt:** do [#publish-widget]
<!-- /agent-doc:prompt-blocker -->
<!-- /agent:review -->
",
        doc(concat!(
            "- ### ⛔ ⟦blocked by prompt-blocker-widget⟧ do [#publish-widget]: keep this note
",
            "- ### 📥 do [#publish-other]
",
        )),
    );
    let synchronized = sync(&document);
    let action = format!("  - **Next actions:** {todo} {PROMPT_BLOCKER_NEXT_MARKER}");
    assert!(synchronized.contains(&action), "{synchronized}");
    assert_eq!(synchronized.matches(PROMPT_BLOCKER_NEXT_MARKER).count(), 1);
    assert_eq!(gate_node(&synchronized).state, QueueNodeState::Blocked);
    assert!(gate_node(&synchronized).tooltip.contains(todo));
    let tree = queue_tree(&synchronized, &QueueTreeOptions::default()).unwrap();
    assert_eq!(tree.nodes.len(), 2, "{synchronized}");
    assert!(
        crate::loose_ends::node_loose_end(&synchronized, &tree.nodes, 0)
            .unwrap()
            .text
            .contains(todo)
    );
    assert_eq!(sync(&synchronized), synchronized);

    let edited = synchronized.replace(
        &format!("**Complete by:** {todo}"),
        "**Complete by:** Confirm the migrated packages",
    );
    let refreshed = sync(&edited);
    assert!(!refreshed.contains(todo));
    assert_eq!(refreshed.matches(PROMPT_BLOCKER_NEXT_MARKER).count(), 1);
    assert!(refreshed.contains("**Next actions:** Confirm the migrated packages"));

    let settled = refreshed.replace(
        "- [/] [#prompt-blocker-widget]",
        "- [x] [#prompt-blocker-widget]",
    );
    let released = sync(&settled);
    assert!(!released.contains(PROMPT_BLOCKER_NEXT_MARKER), "{released}");
    assert!(released.contains("do [#publish-widget]: keep this note"));
    assert_eq!(sync(&released), released);
}

#[test]
fn external_blocker_projects_under_its_exact_nested_prompt() {
    let body = concat!(
        "- ### Linux release
",
        "  - 📥 Publish package [#q-111111111111]
",
        "- ### Windows release
",
        "  - 📥 Publish package [#q-222222222222]
",
    );
    let entries = crate::document_queue::parse(body).unwrap();
    let prompt = crate::document_queue::lineage_claim_text(&entries, 3).unwrap();
    let mut blocker = crate::prompt_pressure::PromptBlocker {
        id: String::new(),
        incomplete: "The Windows registry is unavailable".into(),
        complete_by: "Registry operator restores the Windows endpoint".into(),
        prompt: String::new(),
        evidence: Some("Windows endpoint returned an outage response".into()),
    };
    blocker.bind_external_hold(&prompt);
    let document = crate::prompt_pressure::hoist_prompt_blocker(&doc(body), &blocker);
    let synchronized = sync(&document);
    assert!(
        synchronized.contains(concat!(
            "  - 📥 Publish package [#q-222222222222]
",
            "    - **Next actions:** Registry operator restores the Windows endpoint",
        )),
        "{synchronized}"
    );
    assert_eq!(synchronized.matches(PROMPT_BLOCKER_NEXT_MARKER).count(), 1);
    let tree = queue_tree(&synchronized, &QueueTreeOptions::default()).unwrap();
    assert_eq!(tree.nodes.len(), 4);
    assert_eq!(tree.nodes[1].state, QueueNodeState::Pending);
    assert_eq!(tree.nodes[3].state, QueueNodeState::Blocked);
    assert_eq!(sync(&synchronized), synchronized);

    let changed = synchronized.replace(
        "Windows endpoint returned an outage response",
        "Windows endpoint is healthy",
    );
    assert!(!sync(&changed).contains(PROMPT_BLOCKER_NEXT_MARKER));
}
