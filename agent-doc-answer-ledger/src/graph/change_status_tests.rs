use super::*;

const PR: &str = "https://github.com/acme/widgets/pull/12";
const MR: &str = "https://gitlab.example.com/platform/sdk/core/-/merge_requests/7";

fn document(queue: &str) -> String {
    format!("# Doc\n\n<!-- agent:queue id=prs -->\n{queue}<!-- /agent:queue -->\n")
}

fn always(found: ChangeStatus) -> impl Fn(&ChangeRequest) -> ChangeMarkerFacts {
    move |_| ChangeMarkerFacts {
        status: Some(found),
        ..ChangeMarkerFacts::default()
    }
}

fn facts_of(
    status: Option<ChangeStatus>,
    branch: Option<&str>,
    previous: Option<&str>,
) -> ChangeMarkerFacts {
    ChangeMarkerFacts {
        status,
        branch: branch.map(str::to_string),
        previous_branch: previous.map(str::to_string),
        ..ChangeMarkerFacts::default()
    }
}

fn merged(doc: &str, found: ChangeStatus) -> Option<String> {
    merge_change_status_markers(doc, &always(found)).map(|(text, _)| text)
}

#[test]
fn prstatusmarker_parses_bare_github_and_gitlab_urls() {
    assert_eq!(
        bare_change_request(PR),
        Some(ChangeRequest::Github(GithubUpstream::pull_request(
            "acme", "widgets", 12
        )))
    );
    assert_eq!(
        bare_change_request(&format!("<{PR}/files>")),
        Some(ChangeRequest::Github(GithubUpstream::pull_request(
            "acme", "widgets", 12
        )))
    );
    let Some(ChangeRequest::Gitlab(request)) = bare_change_request(MR) else {
        panic!("gitlab merge request must parse");
    };
    assert_eq!(request.project, "platform/sdk/core");
    assert_eq!(request.iid, 7);
    assert_eq!(request.url(), MR);
    assert_eq!(
        request.api_path(),
        "projects/platform%2Fsdk%2Fcore/merge_requests/7"
    );
    assert_eq!(
        request.node_id(),
        "gitlab:gitlab.example.com/platform/sdk/core/merge_requests/7"
    );
    assert_eq!(bare_change_request(&format!("{PR}: #review")), None);
    assert_eq!(
        bare_change_request("https://github.com/acme/widgets/issues/3"),
        None
    );
    assert_eq!(
        bare_change_request("integrate https://github.com/a/b/pull/1"),
        None
    );
}

#[test]
fn prstatusmarker_adds_after_leading_notes_and_before_prompts() {
    let doc = document(&format!(
        "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - #review\n"
    ));
    let (next, updates) =
        merge_change_status_markers(&doc, &always(ChangeStatus::Open)).expect("marker added");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - %% open %%\n  - #review\n"
        ))
    );
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].previous, None);
    assert_eq!(updates[0].url, PR);
}

#[test]
fn prstatusmarker_is_idempotent_and_replaces_in_place() {
    let doc = document(&format!("- {PR}\n  - #review\n"));
    let once = merged(&doc, ChangeStatus::Open).expect("added");
    assert_eq!(
        once,
        document(&format!("- {PR}\n  - %% open %%\n  - #review\n"))
    );
    assert_eq!(
        merged(&once, ChangeStatus::Open),
        None,
        "same state is a no-op"
    );
    let (twice, updates) =
        merge_change_status_markers(&once, &always(ChangeStatus::Merged)).expect("replaced");
    assert_eq!(
        twice,
        document(&format!("- {PR}\n  - %% merged %%\n  - #review\n"))
    );
    assert_eq!(updates[0].previous, Some(ChangeStatus::Open));
    assert_eq!(twice.matches("%% merged %%").count(), 1);
}

#[test]
fn prstatusmarker_keeps_operator_spelling_of_the_same_state() {
    let doc = document(&format!("- {PR}\n  - %%Merged%%\n"));
    assert_eq!(merged(&doc, ChangeStatus::Merged), None);
}

#[test]
fn prstatusmarker_unknown_state_writes_nothing() {
    let doc = document(&format!("- {PR}\n  - #review\n"));
    assert_eq!(
        merge_change_status_markers(&doc, &|_| ChangeMarkerFacts::default()),
        None
    );
}

#[test]
fn prstatusmarker_skips_childless_claimed_and_prose_heads() {
    // A childless URL is executable: a comment child would make it inert.
    let childless = document(&format!("- {PR}\n"));
    assert_eq!(merged(&childless, ChangeStatus::Open), None);
    let claimed = document(&format!("- 🔒 {PR} [#subagent:pr12#1]\n  - #review\n"));
    assert_eq!(merged(&claimed, ChangeStatus::Open), None);
    let prose = document(&format!("- integrate {PR} and install\n  - #review\n"));
    assert_eq!(merged(&prose, ChangeStatus::Open), None);
}

#[test]
fn prstatusmarker_ignores_a_struck_pull_example_inside_a_done_fence() {
    let fence = format!(
        "~~~done\nDiscuss a recorded queue example:\n\n- ### ~~{PR}~~\n  - %% open %%\n~~~\n"
    );
    let doc = document(&fence);
    assert_eq!(merged(&doc, ChangeStatus::Merged), None);
    assert!(change_status_watches(&doc).is_empty());

    let neighboring = format!("- ### ~~{MR}~~\n  - %% open %%\n");
    let doc = document(&format!("{fence}{neighboring}"));
    let watches = change_status_watches(&doc);
    assert_eq!(watches.len(), 1);
    assert!(watches.contains(&bare_change_request(MR).unwrap()));
    let next = merged(&doc, ChangeStatus::Merged).expect("neighboring heading transitions");
    assert_eq!(
        next,
        document(&format!(
            "{fence}{}",
            neighboring.replace("%% open %%", "%% merged %%")
        ))
    );
}

#[test]
fn prstatusmarker_preserves_fenced_examples_below_a_request() {
    let code = "  ```markdown\n  - %% open %%\n- %% open %%\n  ```\n";
    for head in [format!("- ### {PR}\n"), format!("- ### ~~{PR}~~\n")] {
        let doc = document(&format!("{head}  - %% open %%\n{code}"));
        assert_eq!(
            merged(&doc, ChangeStatus::Merged),
            Some(document(&format!("{head}  - %% merged %%\n{code}")))
        );

        let doc = document(&format!("{head}{code}  - %% open %%\n"));
        assert_eq!(
            merged(&doc, ChangeStatus::Merged),
            Some(document(&format!("{head}{code}  - %% merged %%\n")))
        );

        let doc = document(&format!("{head}{code}"));
        assert!(change_status_watches(&doc).is_empty());
        assert_eq!(merged(&doc, ChangeStatus::Merged), None);
    }
}

#[test]
fn prstatusmarker_keeps_state_on_a_struck_heading_with_tree_guidance() {
    for indicator in ["🗑️", "🔒"] {
        let head = format!("- ### ~~{indicator} {PR}~~");
        let before = document(&format!("{head}\n  - %% open %%\n"));
        assert_eq!(change_status_watches(&before).len(), 1, "{head}");
        assert_eq!(
            merged(&before, ChangeStatus::Merged),
            Some(document(&format!("{head}\n  - %% merged %%\n")))
        );
    }
}

#[test]
fn prstatusmarker_keeps_state_on_a_struck_heading_with_an_address_receipt() {
    let head = format!(
        "- ### ~~{PR} [#q-abc123] ⟦published⟧~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-12-24T00:00:00.000Z⟧"
    );
    let before = document(&format!("{head}\n  - %% open %%\n"));
    assert_eq!(change_status_watches(&before).len(), 1);
    assert_eq!(
        merged(&before, ChangeStatus::Merged),
        Some(document(&format!("{head}\n  - %% merged %%\n")))
    );
}

/// A struck pull or merge-request heading still carries its state comment
/// (`%% merged %%`, `%% closed %%`). The comment stays a comment: admission
/// does not mint a queue id on it or on the struck heading (`#prstatusmarker`).
#[test]
fn prstatusmarker_keeps_state_comment_on_a_struck_pull_or_merge_request() {
    let pull = document(&format!(
        "- ### ~~{PR}~~\n  - %% feat: add widgets %%\n  - %% author: someone %%\n"
    ));
    assert_eq!(change_status_watches(&pull).len(), 1);
    let next = merged(&pull, ChangeStatus::Merged).expect("struck pull heading gets its state");
    assert_eq!(
        next,
        document(&format!(
            "- ### ~~{PR}~~\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - %% merged %%\n"
        ))
    );
    let projected = agent_doc_queue::prompt_identity::project(&next, "prs");
    assert!(
        projected.assignments.is_empty(),
        "the state comment must not become a queue head: {projected:?}"
    );
    assert!(!projected.content.contains("[#q-"), "{}", projected.content);
    assert!(projected.content.contains("~~"));

    let review = document(&format!("- ~~{PR}~~\n  - #review\n"));
    let marked = merged(&review, ChangeStatus::Merged).expect("state before the prompt");
    assert_eq!(
        marked,
        document(&format!("- ~~{PR}~~\n  - %% merged %%\n  - #review\n"))
    );
    let admitted = agent_doc_queue::prompt_identity::project(&marked, "prs");
    assert!(
        admitted.content.contains("  - #review [#q-"),
        "the prompt child stays claimable: {}",
        admitted.content
    );
    assert!(
        !admitted.content.contains("%% merged %% [#q-")
            && !admitted.content.contains(&format!("~~{PR}~~ [#q-")),
        "the state comment and the struck heading stay unclaimed: {}",
        admitted.content
    );

    let request = document(&format!("- ### ~~{MR}~~\n  - %% fix: thing %%\n"));
    assert_eq!(change_status_watches(&request).len(), 1);
    let closed =
        merged(&request, ChangeStatus::Closed).expect("struck merge request gets its state");
    assert_eq!(
        closed,
        document(&format!(
            "- ### ~~{MR}~~\n  - %% fix: thing %%\n  - %% closed %%\n"
        ))
    );

    let claimed = document(&format!(
        "- 🔒 ~~{PR}~~ [#subagent:pr12#1]\n  - %% feat: add widgets %%\n"
    ));
    assert_eq!(merged(&claimed, ChangeStatus::Merged), None);
}

#[test]
fn prstatusmarker_marks_gitlab_and_lists_its_watch() {
    let doc = document(&format!("- {MR}\n  - %% fix: thing %%\n"));
    let watches = change_status_watches(&doc);
    assert_eq!(watches.len(), 1);
    let next = merged(&doc, ChangeStatus::Closed).expect("marker added");
    assert_eq!(
        next,
        document(&format!("- {MR}\n  - %% fix: thing %%\n  - %% closed %%\n"))
    );
    assert!(change_status_watches(&document(&format!("- {MR}\n"))).is_empty());
}

#[test]
fn prstatusmarker_marks_each_tree_by_its_own_state() {
    let other = "https://github.com/acme/widgets/pull/13";
    let doc = document(&format!(
        "- {PR}\n  - %% a %%\n- {other}\n  - %% b %%\n  - %% open %%\n"
    ));
    let lookup = |request: &ChangeRequest| match request {
        ChangeRequest::Github(upstream) if upstream.number == 12 => {
            facts_of(Some(ChangeStatus::Open), None, None)
        }
        ChangeRequest::Github(_) => facts_of(Some(ChangeStatus::Merged), None, None),
        ChangeRequest::Gitlab(_) => ChangeMarkerFacts::default(),
    };
    let (next, updates) = merge_change_status_markers(&doc, &lookup).expect("both change");
    assert_eq!(
        next,
        document(&format!(
            "- {PR}\n  - %% a %%\n  - %% open %%\n- {other}\n  - %% b %%\n  - %% merged %%\n"
        ))
    );
    assert_eq!(updates.len(), 2);
}

#[test]
fn prstatusmarker_preserves_crlf_and_nested_children() {
    let doc = format!(
        "<!-- agent:queue -->\r\n- {PR}\r\n  - %% merged %%\r\n  - #review\r\n    - detail\r\n<!-- /agent:queue -->\r\n"
    );
    let next = merged(&doc, ChangeStatus::Closed).expect("replaced");
    assert_eq!(
        next,
        doc.replace("%% merged %%", "%% closed %%"),
        "only the marker line changes"
    );
}

#[test]
fn prstatusmarker_review_states_replace_operator_aliases_in_place() {
    let doc = document(&format!("- {PR}\n  - %% unapproved %%\n  - #review\n"));
    // The alias names the observed status: nothing to rewrite.
    assert_eq!(merged(&doc, ChangeStatus::ReviewRequired), None);
    let (next, updates) =
        merge_change_status_markers(&doc, &always(ChangeStatus::ChangesRequested))
            .expect("replaced");
    assert_eq!(
        next,
        document(&format!(
            "- {PR}\n  - %% changes requested %%\n  - #review\n"
        ))
    );
    assert_eq!(updates[0].previous, Some(ChangeStatus::ReviewRequired));
    let approved = merged(&next, ChangeStatus::Approved).expect("replaced");
    assert_eq!(
        approved,
        document(&format!("- {PR}\n  - %% approved %%\n  - #review\n"))
    );
    assert_eq!(approved.matches("%%").count(), 2, "one marker");
}

#[test]
fn prstatusmarker_adds_the_branch_before_the_status_and_rewrites_it() {
    let doc = document(&format!(
        "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - #review\n"
    ));
    let (next, updates) = merge_change_status_markers(&doc, &|_| {
        facts_of(Some(ChangeStatus::Open), Some("feat/add-widgets"), None)
    })
    .expect("status and branch added");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - %% feat/add-widgets %%\n  - %% open %%\n  - #review\n"
        ))
    );
    assert_eq!(
        updates
            .iter()
            .filter_map(|update| update.branch_written.as_deref())
            .collect::<Vec<_>>(),
        vec!["feat/add-widgets"]
    );
    assert_eq!(
        merge_change_status_markers(&next, &|_| facts_of(
            Some(ChangeStatus::Open),
            Some("feat/add-widgets"),
            None
        ),),
        None,
        "the same branch and status write nothing"
    );

    let (renamed, updates) = merge_change_status_markers(&next, &|_| {
        facts_of(
            Some(ChangeStatus::Open),
            Some("feat/rename"),
            Some("feat/add-widgets"),
        )
    })
    .expect("branch rewritten");
    assert_eq!(
        renamed,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - %% feat/rename %%\n  - %% open %%\n  - #review\n"
        ))
    );
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].branch_written.as_deref(), Some("feat/rename"));
    assert_eq!(renamed.matches("feat/add-widgets").count(), 0);
}

#[test]
fn prstatusmarker_puts_the_title_first_and_keeps_it_in_sync() {
    let mark = "<!-- agent-doc:pr-title -->";
    let titled = |title: Option<&str>, previous: Option<&str>| ChangeMarkerFacts {
        status: Some(ChangeStatus::Open),
        title: title.map(str::to_string),
        previous_title: previous.map(str::to_string),
        ..ChangeMarkerFacts::default()
    };
    let doc = document(&format!("- ### {PR}\n  - #review\n"));
    let (next, updates) =
        merge_change_status_markers(&doc, &|_| titled(Some("feat: add widgets"), None))
            .expect("title and status added");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %% {mark}\n  - %% open %%\n  - #review\n"
        ))
    );
    assert_eq!(
        updates
            .iter()
            .filter_map(|update| update.title_written.as_deref())
            .collect::<Vec<_>>(),
        vec!["feat: add widgets"]
    );

    let same = document(&format!(
        "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - #review\n"
    ));
    let (kept, updates) =
        merge_change_status_markers(&same, &|_| titled(Some("feat: add widgets"), None))
            .expect("status only; the hand-placed title stays");
    assert!(
        kept.contains("  - %% feat: add widgets %%\n  - %% author: someone %%\n  - %% open %%\n"),
        "{kept}"
    );
    assert!(updates.iter().all(|update| update.title_written.is_none()));

    let stale = document(&format!(
        "- ### {PR}\n  - %% feat: add widgets %%\n  - %% author: someone %%\n  - %% note stays %%\n  - #review\n"
    ));
    let (renamed, _) = merge_change_status_markers(&stale, &|_| {
        titled(Some("feat: rename widgets"), Some("feat: add widgets"))
    })
    .expect("title rewritten");
    assert_eq!(
        renamed,
        document(&format!(
            "- ### {PR}\n  - %% feat: rename widgets %% {mark}\n  - %% author: someone %%\n  - %% note stays %%\n  - %% open %%\n  - #review\n"
        ))
    );

    let author_first = document(&format!(
        "- ### {PR}\n  - %% author: someone %%\n  - %% feat/add-widgets %%\n"
    ));
    let (inserted, _) = merge_change_status_markers(&author_first, &|_| ChangeMarkerFacts {
        branch: Some("feat/add-widgets".to_string()),
        ..titled(Some("feat: add widgets"), None)
    })
    .expect("title inserted ahead of the author and branch");
    assert!(
        inserted.contains(&format!(
            "  - %% feat: add widgets %% {mark}\n  - %% author: someone %%\n  - %% feat/add-widgets %%\n"
        )),
        "{inserted}"
    );

    let branch_first = document(&format!(
        "- ### {PR}\n  - %% feat/add-widgets %%\n  - %% open %%\n  - #review\n"
    ));
    let (kept_branch, _) = merge_change_status_markers(&branch_first, &|_| ChangeMarkerFacts {
        branch: Some("feat/add-widgets".to_string()),
        status: Some(ChangeStatus::Open),
        ..titled(Some("feat: add widgets"), None)
    })
    .expect("title inserted; the branch comment stays");
    assert!(
        kept_branch.contains(&format!(
            "  - %% feat: add widgets %% {mark}\n  - %% feat/add-widgets %%\n  - %% open %%\n"
        )),
        "{kept_branch}"
    );
    assert_eq!(
        kept_branch.matches("feat/add-widgets").count(),
        1,
        "{kept_branch}"
    );

    assert_eq!(
        merge_change_status_markers(&next, &|_| titled(Some("feat: add widgets"), None)),
        None,
        "the same title writes nothing"
    );

    let gitlab = document(&format!("- {MR}\n  - %% fix: thing %%\n"));
    let next = merge_change_status_markers(&gitlab, &|_| {
        facts_of(Some(ChangeStatus::Draft), Some("bugfix/thing"), None)
    })
    .expect("gitlab branch")
    .0;
    assert_eq!(
        next,
        document(&format!(
            "- {MR}\n  - %% fix: thing %%\n  - %% bugfix/thing %%\n  - %% draft %%\n"
        ))
    );

    // A status word or the parked sentinel is not a branch comment.
    let held = document(&format!("- {PR}\n  - %% parked %%\n  - #review\n"));
    let next = merge_change_status_markers(&held, &|_| {
        facts_of(Some(ChangeStatus::Open), Some("parked"), None)
    })
    .expect("status only");
    assert!(next.0.contains("  - %% parked %%\n  - %% open %%\n"));
    assert_eq!(next.0.matches("%% parked %%").count(), 1);
}

#[test]
fn prstatusmarker_collapses_claimed_duplicate_titles() {
    let mark = "<!-- agent-doc:pr-title -->";
    let titled = |title: Option<&str>| ChangeMarkerFacts {
        status: Some(ChangeStatus::Open),
        title: title.map(str::to_string),
        ..ChangeMarkerFacts::default()
    };
    let doc = document(&format!(
        "- ### {PR}\n  - %% feat: add widgets %% {mark}\n  - 📥 %% feat: add widgets %% {mark}\n  - 👀 %% feat: add widgets %% {mark}\n  - %% feat/add-widgets %%\n  - #review\n"
    ));
    let (next, updates) = merge_change_status_markers(&doc, &|_| titled(Some("feat: add widgets")))
        .expect("duplicates dropped");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %% {mark}\n  - %% feat/add-widgets %%\n  - %% open %%\n  - #review\n"
        )),
        "{next}"
    );
    assert_eq!(
        updates
            .iter()
            .filter(|update| update.title_written.is_some())
            .count(),
        1
    );
    assert_eq!(
        merge_change_status_markers(&next, &|_| titled(Some("feat: add widgets"))),
        None,
        "the collapsed title writes nothing"
    );

    let claimed_only = document(&format!(
        "- ### {PR}\n  - 📥 %% feat: add widgets %% {mark}\n  - #review\n"
    ));
    let (healed, _) =
        merge_change_status_markers(&claimed_only, &|_| titled(Some("feat: add widgets")))
            .expect("claimed title healed");
    assert_eq!(
        healed,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %% {mark}\n  - %% open %%\n  - #review\n"
        )),
        "{healed}"
    );

    let hand = document(&format!(
        "- ### {PR}\n  - %% feat: add widgets %%\n  - 📥 %% feat: add widgets %% {mark}\n  - #review\n"
    ));
    let (kept, _) = merge_change_status_markers(&hand, &|_| titled(Some("feat: add widgets")))
        .expect("binary copy dropped");
    assert_eq!(
        kept,
        document(&format!(
            "- ### {PR}\n  - %% feat: add widgets %%\n  - %% open %%\n  - #review\n"
        )),
        "{kept}"
    );
    assert_eq!(kept.matches(mark).count(), 0, "{kept}");

    let grouped = document(&format!(
        "- ### {PR}\n  - 📥 %% feat: add widgets %% {mark}\n    - keep me\n  - 📥 %% feat: add widgets %% {mark}\n  - #review\n"
    ));
    let (grouped, _) =
        merge_change_status_markers(&grouped, &|_| titled(Some("feat: add widgets")))
            .expect("grouped title healed");
    assert_eq!(
        grouped,
        document(&format!(
            "- ### {PR}\n  - %% open %%\n  - %% feat: add widgets %% {mark}\n    - keep me\n  - #review\n"
        )),
        "{grouped}"
    );
}

#[test]
fn prstatusmarker_folds_claimed_struck_and_duplicate_titles() {
    let mark = "<!-- agent-doc:pr-title -->";
    let title = "feat: add widgets";
    let titled = ChangeMarkerFacts {
        status: Some(ChangeStatus::UnresolvedThreads),
        title: Some(title.to_string()),
        ..ChangeMarkerFacts::default()
    };
    let doc = document(&format!(
        "- ### {PR}\n  - 📥 %% {title} %% {mark}\n  - 📥 %% {title} %% {mark}\n  - 📥 %% {title} %% {mark} [#q-0123456789ab]\n  - ~~🗑️ %% {title} %% {mark}~~\n  - %% feat/example %%\n  - %% unresolved threads %%\n"
    ));
    let (next, updates) =
        merge_change_status_markers(&doc, &|_| titled.clone()).expect("duplicates folded");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% {title} %% {mark}\n  - %% feat/example %%\n  - %% unresolved threads %%\n"
        )),
        "{next}"
    );
    assert_eq!(next.matches(mark).count(), 1, "{next}");
    assert!(!next.contains('📥'), "{next}");
    assert!(!next.contains("~~"), "{next}");
    assert!(!next.contains("#q-"), "{next}");
    assert_eq!(
        updates
            .iter()
            .filter(|update| update.title_written.as_deref() == Some(title))
            .count(),
        1
    );
    assert_eq!(
        merge_change_status_markers(&next, &|_| titled.clone()),
        None,
        "the folded title writes nothing"
    );

    let struck = document(&format!(
        "- ### {PR}\n  - ~~%% {title} %% {mark}~~\n  - %% feat/example %%\n"
    ));
    let (unstruck, _) = merge_change_status_markers(&struck, &|_| ChangeMarkerFacts {
        title: Some(title.to_string()),
        ..ChangeMarkerFacts::default()
    })
    .expect("strike removed");
    assert_eq!(
        unstruck,
        document(&format!(
            "- ### {PR}\n  - %% {title} %% {mark}\n  - %% feat/example %%\n"
        )),
        "{unstruck}"
    );

    let grouped = document(&format!(
        "- ### {PR}\n  - 📥 %% {title} %% {mark}\n  - ~~%% {title} %% {mark} [#q-abcdef012345]~~\n    - kept child\n  - ~~🗑️ %% {title} %% {mark}~~\n  - %% unresolved threads %%\n"
    ));
    let (grouped, _) =
        merge_change_status_markers(&grouped, &|_| titled.clone()).expect("grouped title healed");
    assert_eq!(
        grouped,
        document(&format!(
            "- ### {PR}\n  - %% {title} %% {mark}\n    - kept child\n  - %% unresolved threads %%\n"
        )),
        "{grouped}"
    );

    let inside = document(&format!(
        "- ### {PR}\n  - %% {title} %%\n  - %% {title} {mark} %%\n  - %% unresolved threads %%\n"
    ));
    let (inside, _) =
        merge_change_status_markers(&inside, &|_| titled.clone()).expect("inside mark dropped");
    assert_eq!(
        inside,
        document(&format!(
            "- ### {PR}\n  - %% {title} %%\n  - %% unresolved threads %%\n"
        )),
        "{inside}"
    );
    assert_eq!(inside.matches(mark).count(), 0, "{inside}");
}

#[test]
fn prstatusmarker_rename_folds_every_marked_copy_of_an_older_title() {
    let mark = "<!-- agent-doc:pr-title -->";
    let titled = |previous: Option<&str>| ChangeMarkerFacts {
        status: Some(ChangeStatus::UnresolvedThreads),
        title: Some("new title".to_string()),
        previous_title: previous.map(str::to_string),
        ..ChangeMarkerFacts::default()
    };
    let doc = document(&format!(
        "- ### {PR}\n  - 📥 %% old title %% {mark}\n  - ~~%% old title %% {mark}~~\n  - %% unresolved threads %%\n"
    ));
    for previous in [None, Some("old title")] {
        let (next, updates) =
            merge_change_status_markers(&doc, &|_| titled(previous)).expect("renamed and folded");
        assert_eq!(
            next,
            document(&format!(
                "- ### {PR}\n  - %% new title %% {mark}\n  - %% unresolved threads %%\n"
            )),
            "{previous:?}: {next}"
        );
        assert_eq!(
            updates
                .iter()
                .filter(|update| update.title_written.as_deref() == Some("new title"))
                .count(),
            1
        );
        assert_eq!(
            merge_change_status_markers(&next, &|_| titled(previous)),
            None,
            "{previous:?}: the folded rename writes nothing"
        );
    }

    // A marked copy that has children keeps them and takes the new title.
    // Every marked leaf goes, whatever its title. Ordinary notes stay.
    let grouped = document(&format!(
        "- ### {PR}\n  - 📥 %% old title %% {mark}\n  - ~~%% older title %% {mark}~~\n    - kept child\n  - %% keep this note %%\n  - 📥 %% claimed note %%\n  - %% unresolved threads %%\n"
    ));
    let (next, _) = merge_change_status_markers(&grouped, &|_| titled(Some("old title")))
        .expect("grouped rename folded");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% new title %% {mark}\n    - kept child\n  - %% keep this note %%\n  - 📥 %% claimed note %%\n  - %% unresolved threads %%\n"
        )),
        "{next}"
    );
    assert_eq!(next.matches(mark).count(), 1, "{next}");
    assert_eq!(
        merge_change_status_markers(&next, &|_| titled(Some("old title"))),
        None,
        "the folded grouped rename writes nothing"
    );

    // A hand-placed previous-title note is the one rewritten; marked leaves
    // of any title go, and an unmarked note is not touched.
    let hand = document(&format!(
        "- ### {PR}\n  - %% old title %%\n  - 📥 %% older title %% {mark}\n  - %% keep this note %%\n  - %% unresolved threads %%\n"
    ));
    let (next, _) = merge_change_status_markers(&hand, &|_| titled(Some("old title")))
        .expect("hand rename folded");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% new title %% {mark}\n  - %% keep this note %%\n  - %% unresolved threads %%\n"
        )),
        "{next}"
    );
    assert_eq!(
        merge_change_status_markers(&next, &|_| titled(Some("old title"))),
        None,
        "the folded hand rename writes nothing"
    );
}

#[test]
fn prstatusmarker_folds_older_title_copies_beside_the_current_title() {
    let mark = "<!-- agent-doc:pr-title -->";
    let titled = |previous: Option<&str>| ChangeMarkerFacts {
        status: Some(ChangeStatus::UnresolvedThreads),
        title: Some("new title".to_string()),
        previous_title: previous.map(str::to_string),
        ..ChangeMarkerFacts::default()
    };
    // The layout an earlier rename left behind: the first copy took the new
    // title and the other marked copies kept the old one.
    let doc = document(&format!(
        "- ### {PR}\n  - %% new title %% {mark}\n  - ~~%% old title %% {mark}~~\n  - 📥 %% old title %% {mark}\n  - %% keep this note %%\n  - %% unresolved threads %%\n"
    ));
    for previous in [None, Some("old title")] {
        let (next, updates) =
            merge_change_status_markers(&doc, &|_| titled(previous)).expect("older copies folded");
        assert_eq!(
            next,
            document(&format!(
                "- ### {PR}\n  - %% new title %% {mark}\n  - %% keep this note %%\n  - %% unresolved threads %%\n"
            )),
            "{previous:?}: {next}"
        );
        assert_eq!(
            updates
                .iter()
                .filter(|update| update.title_written.as_deref() == Some("new title"))
                .count(),
            1
        );
        assert_eq!(
            merge_change_status_markers(&next, &|_| titled(previous)),
            None,
            "{previous:?}: the folded title writes nothing"
        );
    }

    // An older-title copy that has children takes the new title and keeps
    // them; then the current-title leaf goes as well.
    let grouped = document(&format!(
        "- ### {PR}\n  - %% new title %% {mark}\n  - ~~%% old title %% {mark}~~\n    - kept child\n  - %% unresolved threads %%\n"
    ));
    let (next, _) =
        merge_change_status_markers(&grouped, &|_| titled(None)).expect("grouped copy healed");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% new title %% {mark}\n    - kept child\n  - %% unresolved threads %%\n"
        )),
        "{next}"
    );
    assert_eq!(merge_change_status_markers(&next, &|_| titled(None)), None);

    // A hand-placed current-title note shows the title, so every marked
    // leaf goes, whatever its title, and the hand note stays.
    let hand = document(&format!(
        "- ### {PR}\n  - %% new title %%\n  - 📥 %% old title %% {mark}\n  - %% unresolved threads %%\n"
    ));
    let (next, _) =
        merge_change_status_markers(&hand, &|_| titled(None)).expect("marked leaf dropped");
    assert_eq!(
        next,
        document(&format!(
            "- ### {PR}\n  - %% new title %%\n  - %% unresolved threads %%\n"
        )),
        "{next}"
    );
    assert_eq!(merge_change_status_markers(&next, &|_| titled(None)), None);
}

/// An older binary claimed title copies, wrote response
/// trees under them, and synthesized `Complete the remaining work for the
/// parent item.` beneath. Those copies fold back to one bare title comment
/// and lose that debris. A response tree directly under the heading stays.
#[test]
fn prstatusmarker_folds_title_copies_that_only_hold_debris() {
    let mark = "<!-- agent-doc:pr-title -->";
    let title = "fix(queue): keep a struck pull-request title comment inert";
    let titled = ChangeMarkerFacts {
        status: Some(ChangeStatus::Open),
        title: Some(title.to_string()),
        ..ChangeMarkerFacts::default()
    };
    let head_response = "  - **Response [#r-446854801f3e]**\n    - **Summary:** Answered by a committed exchange echo of this row.\n    - **State:** Complete.\n";
    let debris = "    - **Response [#r-efb879f11139]**\n      - **Timestamp:** 2026-12-18T23:59:40.000Z\n      - **Summary:** The live title already matches, so no edit was made.\n      - **State:** Complete.\n      - **Guidance:** ✅ Done. 🔒 Keep: 1 open — `%% fix(queue)`.\n    - 📥 Complete the remaining work for the parent item.\n";
    let tail = "  - %% fix/pr-title-comment-inert %%\n  - %% open %%\n  - #review\n";
    let want = document(&format!(
        "- ### {PR}\n  - %% {title} %% {mark}\n{head_response}{tail}"
    ));
    for copies in [
        // A struck leaf copy, then a copy that holds only debris.
        format!(
            "  - ~~%% {title} %% {mark}~~\n{head_response}  - %% {title} %% {mark} [#q-e9f63241280f]\n{debris}"
        ),
        // A fresh bare copy beside a reported claim that holds only debris.
        format!(
            "  - %% {title} %% {mark}\n  - ☑️ [#subagent:pr533title#2] %% {title} %% {mark} [#q-fb664ef05c28]\n{debris}{head_response}"
        ),
        // Two copies that each hold debris.
        format!(
            "  - ☑️ [#subagent:pr533title#3] %% {title} %% {mark} ⟦effect:1⟧ [#q-ec22d0cf3846]\n{debris}{head_response}  - ~~🗑️ %% {title} %% {mark} ⟦effect:2⟧ [#q-eeb3c641be8c]~~\n{debris}"
        ),
    ] {
        let doc = document(&format!("- ### {PR}\n{copies}{tail}"));
        let (next, updates) =
            merge_change_status_markers(&doc, &|_| titled.clone()).expect("debris folded");
        assert_eq!(next, want, "{copies}\n---\n{next}");
        assert_eq!(next.matches(mark).count(), 1, "{next}");
        assert!(!next.contains("Complete the remaining work"), "{next}");
        assert!(!next.contains("#r-efb879f11139"), "{next}");
        assert!(
            updates
                .iter()
                .any(|update| update.title_written.as_deref() == Some(title)),
            "{updates:?}"
        );
        assert_eq!(
            merge_change_status_markers(&next, &|_| titled.clone()),
            None,
            "the folded title writes nothing"
        );
    }

    // A child an operator wrote, or a follow-up a worker still holds, is not
    // debris: that copy keeps its children.
    for kept in [
        "    - please rename this to mention the strike\n",
        "    - 🚧 [#subagent:x#1] Complete the remaining work for the parent item.\n",
    ] {
        let doc = document(&format!(
            "- ### {PR}\n  - %% {title} %% {mark}\n  - ☑️ [#subagent:t#2] %% {title} %% {mark} [#q-fb664ef05c28]\n{kept}{tail}"
        ));
        let (next, _) = merge_change_status_markers(&doc, &|_| titled.clone()).expect("folded");
        assert!(next.contains(kept), "{kept}\n---\n{next}");
        assert_eq!(next.matches(mark).count(), 1, "{next}");
    }
}

/// A row an operator typed inside a debris response tree is operator text,
/// not debris: the queue reads it as a prompt or as the answer to a
/// Remaining entry. The copy keeps every child, at any depth. A response tree
/// that holds only generated rows, a `🙋 operator:` Remaining entry included,
/// still folds.
#[test]
fn prstatusmarker_keeps_operator_rows_under_a_debris_response() {
    let mark = "<!-- agent-doc:pr-title -->";
    let detail = "<!-- agent-doc:response-detail -->";
    let title = "fix(queue): keep a struck pull-request title comment inert";
    let titled = ChangeMarkerFacts {
        status: Some(ChangeStatus::Open),
        title: Some(title.to_string()),
        ..ChangeMarkerFacts::default()
    };
    let tail = "  - %% fix/x %%\n  - %% open %%\n  - #review\n";
    let copy = format!(
        "  - %% {title} %% {mark}\n  - ☑️ [#subagent:t#2] %% {title} %% {mark} [#q-fb664ef05c28]\n"
    );
    let follow_up = "    - 📥 Complete the remaining work for the parent item.\n";
    let rerun = "**Response [#r-0123456789ab]** please rerun";
    let remaining = format!(
        "    - **Response [#r-efb879f11139]**\n      - **State:** Waiting on operator.\n      - **Remaining:**\n        - 🙋 operator: confirm the title wording {detail}\n"
    );
    for (label, response, operator_row) in [
        (
            "a direct child of the Response row",
            "    - **Response [#r-efb879f11139]**\n      - **Summary:** No edit was made.\n      - **State:** Complete.\n      - please also rename the branch\n".to_string(),
            "      - please also rename the branch\n",
        ),
        (
            "an answer under a Remaining entry",
            format!("{remaining}          - yes, keep it\n"),
            "          - yes, keep it\n",
        ),
        // A response header with text after it is not the header the binary
        // writes: the queue's response-row parser rejects it, so it is a
        // prompt, whether it sits inside the response or beside it.
        (
            "a response header with operator text inside the response",
            format!(
                "    - **Response [#r-efb879f11139]**\n      - **State:** Complete.\n      - {rerun}\n"
            ),
            "      - **Response [#r-0123456789ab]** please rerun\n",
        ),
        (
            "a response header with operator text beside the response",
            format!(
                "    - **Response [#r-efb879f11139]**\n      - **State:** Complete.\n    - {rerun}\n"
            ),
            "    - **Response [#r-0123456789ab]** please rerun\n",
        ),
    ] {
        let children = format!("{response}{follow_up}");
        let body = format!("- ### {PR}\n{copy}{children}{tail}");
        if operator_row.contains(rerun) {
            let entries = agent_doc_queue::document_queue::parse(&body).unwrap();
            assert!(
                agent_doc_queue::document_queue::prompts(&entries)
                    .iter()
                    .any(|prompt| prompt.text == rerun),
                "{label}: the row is work before the pass\n---\n{body}"
            );
        }
        let doc = document(&body);
        let next = merge_change_status_markers(&doc, &|_| titled.clone())
            .map_or(doc.clone(), |(next, _)| next);
        assert!(next.contains(operator_row), "{label}\n---\n{next}");
        assert!(next.contains(&children), "{label}: every child kept\n---\n{next}");
        assert_eq!(
            merge_change_status_markers(&next, &|_| titled.clone()),
            None,
            "{label}: a second pass writes nothing"
        );
    }

    // Without the operator's answer the same Remaining tree is generated
    // debris and folds.
    let doc = document(&format!("- ### {PR}\n{copy}{remaining}{follow_up}{tail}"));
    let (next, _) = merge_change_status_markers(&doc, &|_| titled.clone()).expect("debris folded");
    assert_eq!(
        next,
        document(&format!("- ### {PR}\n  - %% {title} %% {mark}\n{tail}")),
        "{next}"
    );
}

/// Repeated maintenance passes never mint `⟦effect:N⟧` copies of a title
/// comment. An older binary read the bare title beside a struck copy as a
/// repeated free-text effect, so every cycle added `⟦effect:2⟧`, `⟦effect:3⟧`,
/// and so on, each a new pending row. Here each pass runs the title pass,
/// lifecycle convergence (alias collapse and effect annotation), and
/// inert-parent settling, the passes preflight and queue sync run.
#[test]
fn prstatusmarker_repeated_passes_mint_no_effect_copies() {
    use agent_doc_queue::document_queue as queue;

    let mark = "<!-- agent-doc:pr-title -->";
    let title = "feat(queue): request a re-review after an address response";
    let titled = ChangeMarkerFacts {
        status: Some(ChangeStatus::Open),
        title: Some(title.to_string()),
        ..ChangeMarkerFacts::default()
    };
    let open = "<!-- agent:queue id=prs -->\n";
    let close = "<!-- /agent:queue -->\n";
    let body_of = |doc: &str| -> String {
        let start = doc.find(open).expect("queue open") + open.len();
        let end = doc.find(close).expect("queue close");
        doc[start..end].to_string()
    };
    let tail = "  - %% fix/address-rereview %%\n  - %% open %%\n  - #review\n";
    for start in [
        // A clean tree.
        format!("- ### {PR}\n  - %% {title} %% {mark}\n{tail}"),
        // A bare copy beside a struck copy: the shape that minted effect ids.
        format!("- ### {PR}\n  - %% {title} %% {mark}\n  - ~~%% {title} %% {mark}~~\n{tail}"),
        // The damaged live shape: claimed, struck and effect copies, a response
        // tree, and a synthesized follow-up.
        format!(
            "- ### {PR}\n  - 👀 %% {title} %% {mark}\n  - ~~%% {title} %% {mark} ⟦effect:2⟧ [#q-0689e79a5b0f]~~\n  - 📥 %% {title} %% {mark} ⟦effect:3⟧ [#q-5b0bba7e5c95]\n  - ☑️ [#subagent:pr530title#3] %% {title} %% {mark} ⟦effect:1⟧ [#q-ec22d0cf3846]\n    - **Response [#r-bf18f2079fcd]**\n      - **State:** Complete.\n    - 📥 Complete the remaining work for the parent item.\n{tail}"
        ),
    ] {
        let mut doc = document(&start);
        let mut snapshot = queue::parse(&body_of(&doc)).unwrap();
        for pass in 0..6 {
            if let Some((next, _)) = merge_change_status_markers(&doc, &|_| titled.clone()) {
                doc = next;
            }
            let mut entries = queue::parse(&body_of(&doc)).unwrap();
            if let Some(converged) =
                queue::converge_queue_via_lifecycle(&entries, &snapshot, &Default::default())
            {
                entries = converged;
            }
            if let Some(settled) = queue::settle_inert_group_parents(&entries, &Default::default())
            {
                entries = settled;
            }
            let body = queue::render(&entries);
            doc = document(&body);
            snapshot = entries.clone();
            let titles = doc.lines().filter(|line| line.contains(mark)).count();
            assert_eq!(titles, 1, "pass {pass} from\n{start}\n---\n{doc}");
            assert!(
                !doc.contains("⟦effect:"),
                "pass {pass} from\n{start}\n---\n{doc}"
            );
            assert!(
                !doc.contains("Complete the remaining work"),
                "pass {pass} from\n{start}\n---\n{doc}"
            );
            let executable = queue::prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                executable,
                vec!["#review".to_string()],
                "pass {pass}\n{doc}"
            );
        }
        assert_eq!(
            doc,
            document(&format!("- ### {PR}\n  - %% {title} %% {mark}\n{tail}")),
            "from\n{start}"
        );
    }
}

/// `#blanksubitem`: a blank subitem under a pull-request URL is the operator's
/// placeholder, like `%%%%`. The pass fills the title, branch, and status
/// above it, keeps the blank last, and lists the request as a watch. An
/// editor that stripped the trailing space (`  -`) is the same placeholder.
#[test]
fn prstatusmarker_fills_a_blank_subitem_placeholder() {
    for leaf in ["  - \n", "  -\n", "  - %%%%\n"] {
        let doc = document(&format!("- {PR}\n{leaf}"));
        assert!(
            change_status_watches(&doc)
                .iter()
                .any(|request| request.url() == PR),
            "a URL whose only child is {leaf:?} is a pull-request tree to watch"
        );
        let (next, _) = merge_change_status_markers(&doc, &|_| ChangeMarkerFacts {
            status: Some(ChangeStatus::ReviewRequired),
            branch: Some("docs/sdk-handcoding-links".to_string()),
            title: Some("feat(studio): show SDK handcoding guides".to_string()),
            ..ChangeMarkerFacts::default()
        })
        .expect("title, branch, and status written");
        assert_eq!(
            next,
            document(&format!(
                "- {PR}\n  - %% feat(studio): show SDK handcoding guides %% <!-- agent-doc:pr-title -->\n  - %% docs/sdk-handcoding-links %%\n  - %% review required %%\n{leaf}"
            )),
            "placeholder {leaf:?}"
        );
        assert_eq!(
            merge_change_status_markers(&next, &|_| ChangeMarkerFacts {
                status: Some(ChangeStatus::ReviewRequired),
                branch: Some("docs/sdk-handcoding-links".to_string()),
                title: Some("feat(studio): show SDK handcoding guides".to_string()),
                ..ChangeMarkerFacts::default()
            }),
            None,
            "a second pass writes nothing for {leaf:?}"
        );
    }
}
