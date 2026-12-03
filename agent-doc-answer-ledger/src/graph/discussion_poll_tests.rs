use super::*;

const REVIEW: &str = "https://github.com/acme/widgets/pull/231#discussion_r4772970604";
const MR_NOTE: &str = "https://gitlab.example.com/platform/sdk/core/-/merge_requests/12#note_9001";

fn document(queue: &str) -> String {
    format!("<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n")
}

fn note(id: u64, author: &str) -> DiscussionNote {
    DiscussionNote {
        id,
        author: author.to_string(),
        url: Some(format!(
            "https://github.com/acme/widgets/pull/231#discussion_r{id}"
        )),
        mentions: Vec::new(),
    }
}

fn open_with(newer: Vec<DiscussionNote>) -> DiscussionObservation {
    DiscussionObservation {
        resolved: Some(false),
        newer,
    }
}

fn operator_btakita(_: &DiscussionRef) -> Option<String> {
    Some("btakita".to_string())
}

#[test]
fn github_and_gitlab_note_urls_are_cited_discussions() {
    let text = format!(
        "human (tmstorm): answer {REVIEW}, see also https://github.com/Acme/Widgets/issues/7#issuecomment-7368627650. \
         and https://github.com/acme/widgets/pull/231/files#r55 and ({MR_NOTE}) \
         and https://gitlab.com/g/p/-/issues/3#note_4"
    );
    let refs = discussion_refs(&text);
    let urls: Vec<String> = refs.iter().map(DiscussionRef::url).collect();
    assert_eq!(
        urls,
        vec![
            REVIEW.to_string(),
            "https://github.com/acme/widgets/issues/7#issuecomment-7368627650".to_string(),
            "https://github.com/acme/widgets/pull/231#discussion_r55".to_string(),
            MR_NOTE.to_string(),
            "https://gitlab.com/g/p/-/issues/3#note_4".to_string(),
        ]
    );
    assert_eq!(refs[0].kind, DiscussionNoteKind::ReviewComment);
    assert_eq!(refs[1].kind, DiscussionNoteKind::IssueComment);
    assert_eq!(refs[3].forge, DiscussionForge::Gitlab);
    assert_eq!(refs[3].project, "platform/sdk/core");
    assert_eq!(refs[3].target, DiscussionTarget::Change);
    assert_eq!(
        refs[3].node_id(),
        "gitlab:gitlab.example.com/platform/sdk/core/merge_requests/12#note_9001"
    );
    assert_eq!(
        refs[0].node_id(),
        "github:acme/widgets/pull/231#discussion_r4772970604"
    );
}

#[test]
fn a_url_that_is_not_a_note_is_not_a_discussion() {
    for text in [
        "approve https://github.com/acme/widgets/pull/231",
        "https://github.com/acme/widgets/issues/7#discussion_r5",
        "https://github.com/acme/widgets/pull/231#pullrequestreview-9",
        "https://gitlab.com/g/p/-/merge_requests/3",
        "https://gitlab.com/g/p/-/merge_requests/3#note_x",
        "https://example.com/docs#note_4",
    ] {
        assert!(discussion_refs(text).is_empty(), "{text}");
    }
}

#[test]
fn mentions_are_logins_not_emails() {
    assert_eq!(
        note_mentions("@TmStorm can you look? cc @org/team, mail me@example.com. thanks @bob."),
        vec!["tmstorm", "org", "bob"]
    );
}

#[test]
fn a_resolved_thread_wins_and_the_newest_relevant_note_decides() {
    let resolved = DiscussionObservation {
        resolved: Some(true),
        newer: vec![note(2, "tmstorm")],
    };
    assert_eq!(
        discussion_transition("tmstorm", Some("btakita"), &resolved),
        Some(DiscussionTransition::Resolved)
    );
    // Another reviewer and a bot are ignored; the waiter's reply flips.
    let replied = open_with(vec![
        note(2, "TmStorm"),
        note(3, "dependabot"),
        note(4, "alice"),
    ]);
    assert_eq!(
        discussion_transition("@tmstorm", Some("btakita"), &replied),
        Some(DiscussionTransition::Replied(note(2, "TmStorm")))
    );
    // The operator answered after the waiter: answered.
    let answered = open_with(vec![note(2, "tmstorm"), note(3, "btakita")]);
    assert_eq!(
        discussion_transition("tmstorm", Some("btakita"), &answered),
        Some(DiscussionTransition::Answered(note(3, "btakita")))
    );
    // The waiter replied after the operator: the agent's turn.
    let reply_after = open_with(vec![note(2, "btakita"), note(3, "tmstorm")]);
    assert!(matches!(
        discussion_transition("tmstorm", Some("btakita"), &reply_after),
        Some(DiscussionTransition::Replied(_))
    ));
    // An unknown operator account answers nothing.
    assert_eq!(
        discussion_transition("tmstorm", None, &open_with(vec![note(3, "btakita")])),
        None
    );
    // A role names no account: only resolution and the operator apply.
    assert_eq!(
        discussion_transition(
            "fpe maintainer",
            Some("btakita"),
            &open_with(vec![note(3, "carol")])
        ),
        None
    );
}

#[test]
fn an_operator_nudge_to_the_waiter_keeps_the_wait() {
    let mut nudge = note(3, "btakita");
    nudge.mentions = vec!["tmstorm".to_string()];
    assert_eq!(
        discussion_transition("tmstorm", Some("btakita"), &open_with(vec![nudge])),
        None
    );
}

#[test]
fn a_reply_by_the_waiter_hands_the_row_to_an_agent_once() {
    let doc = document(&format!(
        "- ### [#q-origin] follow-up: human (tmstorm): answer the review question at {REVIEW} [operator-verify] [#q-0123456789ab]\n\
         - ### 🙋 follow-up: operator: decide whether to keep {REVIEW} [operator-verify] [#q-ba9876543210]\n"
    ));
    let observed = |_: &DiscussionRef| Some(open_with(vec![note(4772999999, "tmstorm")]));
    let poll = reevaluate_discussion_rows(&doc, &observed, &operator_btakita)
        .unwrap()
        .expect("the reply flips the third-party row");
    assert_eq!((poll.flipped, poll.struck), (1, 0));
    let flipped = poll
        .content
        .lines()
        .find(|line| line.contains("human (tmstorm)"))
        .unwrap();
    assert!(
        flipped.ends_with(
            "[#q-0123456789ab]: tmstorm replied https://github.com/acme/widgets/pull/231#discussion_r4772999999 (#thirdpartypoll)"
        ),
        "{flipped}"
    );
    let row = flipped.trim_start_matches("- ");
    assert!(
        !agent_doc_queue::queue_continuation::head_awaits_operator_inline(row),
        "the inline answer makes the row drainable: {row}"
    );
    assert!(!agent_doc_queue::third_party_wait::is_third_party_wait_row(
        row
    ));
    // The operator's own row is never polled.
    assert!(poll.content.contains("operator: decide whether"));
    assert!(
        reevaluate_discussion_rows(&poll.content, &observed, &operator_btakita)
            .unwrap()
            .is_none(),
        "a flipped row is no longer a third-party wait"
    );
    assert!(discussion_poll_watches(&poll.content).unwrap().is_empty());
}

#[test]
fn a_resolved_thread_or_an_operator_answer_strikes_the_row() {
    let doc = document(&format!(
        "- [#q-a] follow-up: human (tmstorm): answer {REVIEW} [operator-verify] [#q-0123456789ab]\n\
         - [#q-b] follow-up: human (octo): reply on {MR_NOTE} [operator-verify] [#q-ba9876543210]\n"
    ));
    let observed = |reference: &DiscussionRef| match reference.forge {
        DiscussionForge::Github => Some(DiscussionObservation {
            resolved: Some(true),
            newer: Vec::new(),
        }),
        DiscussionForge::Gitlab => Some(DiscussionObservation {
            resolved: Some(false),
            newer: vec![DiscussionNote {
                id: 9100,
                author: "brian".to_string(),
                url: Some(format!("{}#note_9100", reference.target_url())),
                mentions: Vec::new(),
            }],
        }),
    };
    let operator = |reference: &DiscussionRef| match reference.forge {
        DiscussionForge::Github => Some("btakita".to_string()),
        DiscussionForge::Gitlab => Some("brian".to_string()),
    };
    let poll = reevaluate_discussion_rows(&doc, &observed, &operator)
        .unwrap()
        .expect("both rows strike");
    assert_eq!((poll.flipped, poll.struck), (0, 2));
    assert!(
        poll.content
            .contains(&format!("done, {REVIEW} resolved (#thirdpartypoll)")),
        "{}",
        poll.content
    );
    assert!(
        poll.content.contains(
            "done, answered by brian at https://gitlab.example.com/platform/sdk/core/-/merge_requests/12#note_9100 (#thirdpartypoll)"
        ),
        "{}",
        poll.content
    );
    assert_eq!(poll.content.matches("~~").count(), 4, "{}", poll.content);
    assert!(
        reevaluate_discussion_rows(&poll.content, &observed, &operator)
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_unobserved_discussion_or_a_held_row_stays() {
    let other = "https://github.com/acme/widgets/pull/231#discussion_r42";
    let doc = document(&format!(
        "- [#q-a] follow-up: human (tmstorm): answer {REVIEW} and {other} [operator-verify] [#q-0123456789ab]\n\
         - 🚧 [#q-b] follow-up: human (tmstorm): answer {REVIEW} [operator-verify] [#q-ba9876543210]\n\
         - [#q-c] follow-up: human (tmstorm): answer {REVIEW} [#q-c:subagent:x#1] [operator-verify]\n"
    ));
    // Only REVIEW is observed (resolved); the other cited discussion is not.
    let observed = |reference: &DiscussionRef| {
        (reference.note_id == 4772970604).then(|| DiscussionObservation {
            resolved: Some(true),
            newer: Vec::new(),
        })
    };
    assert!(
        reevaluate_discussion_rows(&doc, &observed, &operator_btakita)
            .unwrap()
            .is_none()
    );
    let watches = discussion_poll_watches(&doc).unwrap();
    assert_eq!(watches.len(), 2, "{watches:?}");
}
