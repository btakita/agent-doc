//! `#thirdpartypoll` against a simulated forge.
//!
//! [`SimForge`] holds threads, notes, resolution, and accounts as a forge
//! would, and answers each call with the JSON body `gh api graphql` or
//! `glab api` would print, which then goes through the real parsers. Tests
//! change the forge between admissions and advance the clock, so the cache
//! TTLs, the call caps, and the offline path run for real.

use super::*;
use std::cell::{Cell, RefCell};

const REVIEW: &str = "https://github.com/acme/widgets/pull/231#discussion_r100";
const CONVERSATION: &str = "https://github.com/acme/widgets/issues/7#issuecomment-500";
const MR_NOTE: &str = "https://gitlab.example.com/platform/core/-/merge_requests/12#note_900";

struct SimNote {
    id: u64,
    author: &'static str,
    body: &'static str,
    resolvable: bool,
    system: bool,
}

fn sim_note(id: u64, author: &'static str, body: &'static str) -> SimNote {
    SimNote {
        id,
        author,
        body,
        resolvable: true,
        system: false,
    }
}

/// One thread: a GitHub review thread or conversation, or a GitLab
/// discussion, on the merge/pull request or issue `target_url`.
struct SimThread {
    target_url: String,
    resolved: bool,
    notes: Vec<SimNote>,
}

#[derive(Default)]
struct SimForge {
    threads: RefCell<Vec<SimThread>>,
    github_viewer: RefCell<Option<&'static str>>,
    gitlab_users: RefCell<BTreeMap<String, &'static str>>,
    online: Cell<bool>,
    github_calls: RefCell<Vec<usize>>,
    gitlab_calls: Cell<usize>,
    gitlab_user_calls: Cell<usize>,
}

impl SimForge {
    fn new() -> Self {
        let forge = Self::default();
        forge.online.set(true);
        forge
    }

    fn thread(&self, target_url: &str, notes: Vec<SimNote>) {
        self.threads.borrow_mut().push(SimThread {
            target_url: target_url.to_string(),
            resolved: false,
            notes,
        });
    }

    fn reply(&self, target_url: &str, note: SimNote) {
        let mut threads = self.threads.borrow_mut();
        let thread = threads
            .iter_mut()
            .find(|thread| thread.target_url == target_url)
            .expect("thread exists");
        thread.notes.push(note);
    }

    fn resolve(&self, target_url: &str) {
        let mut threads = self.threads.borrow_mut();
        for thread in threads
            .iter_mut()
            .filter(|thread| thread.target_url == target_url)
        {
            thread.resolved = true;
        }
    }

    fn github_note_json(
        note: &SimNote,
        target_url: &str,
        kind: DiscussionNoteKind,
    ) -> serde_json::Value {
        let fragment = match kind {
            DiscussionNoteKind::ReviewComment => format!("discussion_r{}", note.id),
            _ => format!("issuecomment-{}", note.id),
        };
        serde_json::json!({
            "fullDatabaseId": note.id.to_string(),
            "author": {"login": note.author},
            "url": format!("{target_url}#{fragment}"),
            "body": note.body,
        })
    }
}

impl DiscussionReader for SimForge {
    fn github(&self, batch: &[DiscussionRef]) -> GithubDiscussions {
        self.github_calls.borrow_mut().push(batch.len());
        if !self.online.get() {
            return parse_github_discussions(batch, "");
        }
        // The body GitHub returns for `github_discussion_query(batch)`.
        let mut data = serde_json::Map::new();
        data.insert(
            "viewer".to_string(),
            serde_json::json!({"login": *self.github_viewer.borrow()}),
        );
        let threads = self.threads.borrow();
        let mut repo = serde_json::Map::new();
        for (index, discussion) in batch.iter().enumerate() {
            let target = discussion.target_url();
            let mine = threads.iter().filter(|thread| thread.target_url == target);
            let field = match discussion.kind {
                DiscussionNoteKind::ReviewComment => serde_json::json!({
                    "reviewThreads": {"nodes": mine.map(|thread| serde_json::json!({
                        "isResolved": thread.resolved,
                        "comments": {"nodes": thread.notes.iter()
                            .map(|note| Self::github_note_json(note, &target, discussion.kind))
                            .collect::<Vec<_>>()},
                    })).collect::<Vec<_>>()},
                }),
                _ => serde_json::json!({
                    "comments": {"nodes": mine.flat_map(|thread| thread.notes.iter())
                        .map(|note| Self::github_note_json(note, &target, discussion.kind))
                        .collect::<Vec<_>>()},
                }),
            };
            repo.insert(format!("a{index}"), field);
        }
        data.insert("r0".to_string(), serde_json::Value::Object(repo));
        let body = serde_json::json!({ "data": data }).to_string();
        parse_github_discussions(batch, &body)
    }

    fn gitlab(&self, discussion: &DiscussionRef) -> Option<DiscussionObservation> {
        self.gitlab_calls.set(self.gitlab_calls.get() + 1);
        if !self.online.get() {
            return None;
        }
        let target = discussion.target_url();
        let threads = self.threads.borrow();
        let discussions: Vec<serde_json::Value> = threads
            .iter()
            .filter(|thread| thread.target_url == target)
            .map(|thread| {
                serde_json::json!({
                    "id": "abc",
                    "notes": thread.notes.iter().map(|note| serde_json::json!({
                        "id": note.id,
                        "author": {"username": note.author},
                        "body": note.body,
                        "system": note.system,
                        "resolvable": note.resolvable,
                        "resolved": note.resolvable && thread.resolved,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        // `--paginate`: one array per page, concatenated.
        let (first, second) = discussions.split_at(discussions.len() / 2);
        let body = format!(
            "{}{}",
            serde_json::Value::Array(first.to_vec()),
            serde_json::Value::Array(second.to_vec())
        );
        parse_gitlab_discussions(discussion, &body)
    }

    fn gitlab_user(&self, host: &str) -> Option<String> {
        self.gitlab_user_calls.set(self.gitlab_user_calls.get() + 1);
        if !self.online.get() {
            return None;
        }
        let user = *self.gitlab_users.borrow().get(host)?;
        parse_gitlab_user(&serde_json::json!({"id": 1, "username": user}).to_string())
    }
}

fn document(queue: &str) -> String {
    format!("<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n")
}

fn project(content: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/state")).unwrap();
    let doc = dir.path().join("session.md");
    std::fs::write(&doc, content).unwrap();
    (dir, doc)
}

struct Allow;

impl crate::PendingMaintenanceEffectFence for Allow {
    fn check(&self, _file: &Path) -> Result<()> {
        Ok(())
    }
}

/// One admission's discussion pass at `now`, returning the document after it.
fn admit(file: &Path, forge: &SimForge, now: u64) -> String {
    let content = std::fs::read_to_string(file).unwrap();
    settle_discussion_rows(file, &content, Some(&Allow), forge, now, true).unwrap();
    std::fs::read_to_string(file).unwrap()
}

#[test]
fn a_reply_by_the_waiter_flips_the_row_on_the_admission_after_it_appears() {
    let doc = document(&format!(
        "- [#q-origin] follow-up: human (tmstorm): answer the review question at {REVIEW} [operator-verify] [#q-0123456789ab]\n"
    ));
    let (_dir, file) = project(&doc);
    let forge = SimForge::new();
    *forge.github_viewer.borrow_mut() = Some("btakita");
    forge.thread(
        "https://github.com/acme/widgets/pull/231",
        vec![sim_note(100, "btakita", "@tmstorm does this still hold?")],
    );

    // Admission 1: the thread holds only the cited note.
    let now = 1_000_000;
    assert_eq!(admit(&file, &forge, now), doc);
    assert_eq!(*forge.github_calls.borrow(), vec![1]);
    let cache = load(file.parent().unwrap());
    assert_eq!(cache.account(GITHUB_HOST).as_deref(), Some("btakita"));

    // An admission inside the TTL reads the cache only.
    forge.reply(
        "https://github.com/acme/widgets/pull/231",
        sim_note(150, "TmStorm", "yes, it does"),
    );
    assert_eq!(admit(&file, &forge, now + 10), doc);
    assert_eq!(forge.github_calls.borrow().len(), 1, "fresh: no lookup");

    // Past the TTL the reply is read and the row is handed to an agent.
    let after = admit(&file, &forge, now + DISCUSSION_TTL_SECS);
    assert_eq!(forge.github_calls.borrow().len(), 2);
    assert!(
        after.contains(
            "[#q-0123456789ab]: tmstorm replied https://github.com/acme/widgets/pull/231#discussion_r150 (#thirdpartypoll)"
        ),
        "{after}"
    );
    // The flipped row is agent work: it is no longer watched.
    assert!(discussion_poll_watches(&after).unwrap().is_empty());
    let unchanged = admit(&file, &forge, now + 10 * DISCUSSION_TTL_SECS);
    assert_eq!(unchanged, after);
    assert_eq!(forge.github_calls.borrow().len(), 2);
}

#[test]
fn a_resolved_gitlab_thread_strikes_the_row() {
    let doc = document(&format!(
        "- [#q-origin] follow-up: human (octo): reply on {MR_NOTE} [operator-verify] [#q-0123456789ab]\n"
    ));
    let (_dir, file) = project(&doc);
    let forge = SimForge::new();
    forge
        .gitlab_users
        .borrow_mut()
        .insert("gitlab.example.com".to_string(), "brian");
    let mr = "https://gitlab.example.com/platform/core/-/merge_requests/12";
    forge.thread(
        mr,
        vec![
            sim_note(900, "brian", "@octo is the schema final?"),
            SimNote {
                system: true,
                resolvable: false,
                ..sim_note(901, "octo", "changed the description")
            },
        ],
    );
    let now = 2_000_000;
    assert_eq!(
        admit(&file, &forge, now),
        doc,
        "a system note is not a reply"
    );
    assert_eq!(forge.gitlab_user_calls.get(), 1);
    assert_eq!(forge.gitlab_calls.get(), 1);

    forge.resolve(mr);
    let after = admit(&file, &forge, now + DISCUSSION_TTL_SECS);
    assert!(
        after.contains(&format!("done, {MR_NOTE} resolved (#thirdpartypoll)")),
        "{after}"
    );
    assert!(after.contains("~~"), "{after}");
    assert_eq!(forge.gitlab_user_calls.get(), 1, "the account is cached");
}

#[test]
fn an_operator_answer_strikes_and_the_config_names_the_operator() {
    let doc = document(&format!(
        "- [#q-a] follow-up: human (tmstorm): answer {CONVERSATION} [operator-verify] [#q-0123456789ab]\n"
    ));
    let (dir, file) = project(&doc);
    // The CLI is authenticated as an agent account; the config names the
    // operator's own login.
    std::fs::write(
        dir.path().join(".agent-doc/config.toml"),
        "[operator_accounts]\n\"github.com\" = \"@BTakita\"\n",
    )
    .unwrap();
    let forge = SimForge::new();
    *forge.github_viewer.borrow_mut() = Some("agent-bot");
    let issue = "https://github.com/acme/widgets/issues/7";
    forge.thread(
        issue,
        vec![
            sim_note(500, "tmstorm", "Which release does this target?"),
            sim_note(510, "agent-bot", "Looking into it."),
        ],
    );
    let now = 3_000_000;
    assert_eq!(
        admit(&file, &forge, now),
        doc,
        "the CLI account is not the operator"
    );

    forge.reply(issue, sim_note(520, "btakita", "0.36, shipping Friday."));
    let after = admit(&file, &forge, now + DISCUSSION_TTL_SECS);
    assert!(
        after.contains(
            "done, answered by btakita at https://github.com/acme/widgets/issues/7#issuecomment-520 (#thirdpartypoll)"
        ),
        "{after}"
    );
}

#[test]
fn an_offline_forge_leaves_the_row_and_backs_off() {
    let doc = document(&format!(
        "- [#q-a] follow-up: human (tmstorm): answer {REVIEW} [operator-verify] [#q-0123456789ab]\n\
         - [#q-b] follow-up: human (octo): reply on {MR_NOTE} [operator-verify] [#q-ba9876543210]\n"
    ));
    let (dir, file) = project(&doc);
    let forge = SimForge::new();
    forge.online.set(false);
    let now = 4_000_000;
    assert_eq!(admit(&file, &forge, now), doc);
    assert_eq!(forge.github_calls.borrow().len(), 1);
    // One account lookup plus one discussion lookup on the GitLab host.
    assert_eq!(forge.gitlab_user_calls.get() + forge.gitlab_calls.get(), 2);
    let cache = load(dir.path());
    assert_eq!(cache.discussions.len(), 2);
    assert!(
        cache
            .discussions
            .values()
            .all(|entry| entry.observation.is_none())
    );

    // Back online, but the failed lookups wait out their backoff.
    forge.online.set(true);
    assert_eq!(admit(&file, &forge, now + DISCUSSION_TTL_SECS), doc);
    assert_eq!(forge.github_calls.borrow().len(), 1);
    assert_eq!(forge.gitlab_calls.get(), 1);
}

#[test]
fn a_failed_lookup_keeps_the_known_observation() {
    let dir = tempfile::tempdir().unwrap();
    let discussion = agent_doc_answer_ledger::graph::discussion_refs(REVIEW)
        .pop()
        .unwrap();
    let watches = BTreeSet::from([discussion.clone()]);
    let forge = SimForge::new();
    *forge.github_viewer.borrow_mut() = Some("btakita");
    forge.thread(
        "https://github.com/acme/widgets/pull/231",
        vec![sim_note(100, "btakita", ""), sim_note(120, "tmstorm", "")],
    );
    let configured = BTreeMap::new();
    refresh_discussions(dir.path(), &watches, &configured, 10, &forge).unwrap();
    forge.online.set(false);
    let report = refresh_discussions(
        dir.path(),
        &watches,
        &configured,
        10 + DISCUSSION_TTL_SECS,
        &forge,
    )
    .unwrap();
    assert_eq!((report.failed, report.calls), (1, 1));
    let cache = load(dir.path());
    let observation = cache.observation(&discussion).expect("still known");
    assert_eq!(observation.newer.len(), 1);
    assert_eq!(cache.account(GITHUB_HOST).as_deref(), Some("btakita"));
}

#[test]
fn one_github_call_reads_a_batch_and_gitlab_calls_are_capped() {
    let dir = tempfile::tempdir().unwrap();
    let mut text = String::new();
    for id in 1..=(GITHUB_NOTES_PER_CALL as u64 + 3) {
        text.push_str(&format!(
            "https://github.com/acme/widgets/pull/1#discussion_r{id} "
        ));
    }
    for id in 1..=6 {
        text.push_str(&format!(
            "https://gitlab.com/g/p/-/merge_requests/{id}#note_{id} "
        ));
    }
    let watches: BTreeSet<DiscussionRef> = agent_doc_answer_ledger::graph::discussion_refs(&text)
        .into_iter()
        .collect();
    let forge = SimForge::new();
    let configured = BTreeMap::from([("gitlab.com".to_string(), "brian".to_string())]);
    let report = refresh_discussions(dir.path(), &watches, &configured, 10, &forge).unwrap();
    assert_eq!(*forge.github_calls.borrow(), vec![GITHUB_NOTES_PER_CALL]);
    assert_eq!(
        forge.gitlab_user_calls.get(),
        0,
        "the config names the account"
    );
    assert_eq!(forge.gitlab_calls.get(), GITLAB_CALLS_PER_PASS);
    assert_eq!(report.calls, 1 + GITLAB_CALLS_PER_PASS);
    assert_eq!(report.deferred, 3 + (6 - GITLAB_CALLS_PER_PASS));
}

#[test]
fn the_query_reads_threads_for_review_comments_and_the_conversation_otherwise() {
    let refs = agent_doc_answer_ledger::graph::discussion_refs(&format!(
        "{REVIEW} {CONVERSATION} https://github.com/other/repo/pull/2#discussion_r3"
    ));
    let query = github_discussion_query(&refs);
    assert!(
        query.starts_with("query{viewer{login}r0:repository(owner:\"acme\",name:\"widgets\"){")
    );
    assert!(query.contains("a0:pullRequest(number:231){reviewThreads(first:100){nodes{isResolved comments(first:100){nodes{fullDatabaseId author{login} url body}}}}}"), "{query}");
    assert!(
        query.contains("a1:issueOrPullRequest(number:7){...on Issue{comments(last:100)"),
        "{query}"
    );
    assert!(
        query.contains("r1:repository(owner:\"other\",name:\"repo\"){a2:pullRequest(number:2)"),
        "{query}"
    );
    assert_eq!(github_discussion_query(&[]), "query{viewer{login}}");
    assert_eq!(
        gitlab_discussions_path(
            &agent_doc_answer_ledger::graph::discussion_refs(MR_NOTE)
                .pop()
                .unwrap()
        ),
        "projects/platform%2Fcore/merge_requests/12/discussions?per_page=100"
    );
}

#[cfg(unix)]
fn fake_program(dir: &Path, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The real reader against fake `gh` and `glab` executables: the arguments
/// each is run with, and their output read back.
#[cfg(unix)]
#[test]
fn the_cli_reader_runs_gh_and_glab_and_degrades_when_they_are_missing() {
    let dir = tempfile::tempdir().unwrap();
    let gh_args = dir.path().join("gh-args");
    let glab_args = dir.path().join("glab-args");
    let gh_body = r#"{"data":{"viewer":{"login":"BTakita"},"r0":{"a0":{"reviewThreads":{"nodes":[{"isResolved":false,"comments":{"nodes":[{"fullDatabaseId":"7","author":{"login":"x"},"url":"u7","body":""}]}},{"isResolved":true,"comments":{"nodes":[{"fullDatabaseId":"100","author":{"login":"btakita"},"url":"u100","body":"@tmstorm?"},{"fullDatabaseId":"101","author":null,"url":"u101","body":""}]}}]}}}}}"#;
    let gh = fake_program(
        dir.path(),
        "gh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat <<'EOF'\n{gh_body}\nEOF\n",
            gh_args.display()
        ),
    );
    let glab = fake_program(
        dir.path(),
        "glab",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncase \"$4\" in\n  user) echo '{{\"username\":\"Brian\"}}' ;;\n  *) echo '[{{\"notes\":[{{\"id\":1}}]}}]'; echo '[{{\"notes\":[{{\"id\":900,\"author\":{{\"username\":\"brian\"}},\"resolvable\":true,\"resolved\":false,\"body\":\"q\"}},{{\"id\":905,\"author\":{{\"username\":\"Octo\"}},\"resolvable\":true,\"resolved\":false,\"body\":\"a\"}}]}}]' ;;\nesac\n",
            glab_args.display()
        ),
    );
    let reader = CliDiscussionReader {
        gh: gh.into_os_string(),
        glab: glab.into_os_string(),
    };
    let review = agent_doc_answer_ledger::graph::discussion_refs(REVIEW)
        .pop()
        .unwrap();
    let read = reader.github(std::slice::from_ref(&review));
    assert_eq!(read.viewer.as_deref(), Some("btakita"));
    let observation = read.observations[0].clone().expect("thread found");
    assert_eq!(observation.resolved, Some(true));
    assert_eq!(observation.newer.len(), 1);
    assert_eq!(observation.newer[0].author, "ghost");
    assert_eq!(
        std::fs::read_to_string(&gh_args).unwrap(),
        format!(
            "api\ngraphql\n-f\nquery={}\n",
            github_discussion_query(std::slice::from_ref(&review))
        )
    );

    let mr = agent_doc_answer_ledger::graph::discussion_refs(MR_NOTE)
        .pop()
        .unwrap();
    assert_eq!(
        reader.gitlab_user("gitlab.example.com").as_deref(),
        Some("brian")
    );
    let observation = reader.gitlab(&mr).expect("discussion found on page two");
    assert_eq!(observation.resolved, Some(false));
    assert_eq!(observation.newer[0].author, "octo");
    assert_eq!(
        observation.newer[0].url.as_deref(),
        Some("https://gitlab.example.com/platform/core/-/merge_requests/12#note_905")
    );
    assert_eq!(
        std::fs::read_to_string(&glab_args).unwrap(),
        "api\n--hostname\ngitlab.example.com\nuser\n\
         api\n--hostname\ngitlab.example.com\n--paginate\nprojects/platform%2Fcore/merge_requests/12/discussions?per_page=100\n"
    );

    let missing = CliDiscussionReader {
        gh: dir.path().join("no-gh").into_os_string(),
        glab: dir.path().join("no-glab").into_os_string(),
    };
    assert_eq!(
        missing.github(std::slice::from_ref(&review)),
        GithubDiscussions {
            observations: vec![None],
            viewer: None
        }
    );
    assert_eq!(missing.gitlab(&mr), None);
    assert_eq!(missing.gitlab_user("gitlab.example.com"), None);
}
