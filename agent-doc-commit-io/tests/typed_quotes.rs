//! `#q-e6af1a5b0ab5`: a `>` line that reaches the document while
//! `agent-doc commit` runs. Drives the real commit in temp repositories, on a
//! closed document and on one held by an embedded live editor replica.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const EDITOR: &str = "typed-quote-editor";

/// Git runs this hook in the middle of the commit: `HEAD` has just moved, and
/// the post-commit cleanup has not read the document yet.
const HOOK: &str = "#!/bin/sh
[ \"$1\" = committed ] || exit 0
dir=$(dirname \"$0\")
[ -e \"$dir/armed\" ] || exit 0
rm \"$dir/armed\"
touch \"$dir/reached\"
i=0
while [ ! -e \"$dir/typed\" ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i + 1)); done
exit 0
";

const QUEUE_PROMPT: &str = "> **Queue prompt:**\n>\n> do [#one]\n\n";

fn document(exchange: &str) -> String {
    format!(
        "---\nagent_doc_session: typed-quotes\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
         <!-- agent:exchange patch=append -->\n{exchange}<!-- agent:boundary:typed-quotes -->\n<!-- /agent:exchange -->\n"
    )
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    file: PathBuf,
}

impl Fixture {
    /// `committed` are the document's commits, oldest first. `answered` is the
    /// checkpointed text that the test commits.
    fn new(committed: &[&str], answered: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.name", "Typed Quotes"]);
        git(root, &["config", "user.email", "t@example.invalid"]);
        let file = root.join("session.md");
        for exchange in committed {
            fs::write(&file, document(exchange)).unwrap();
            git(root, &["add", "session.md"]);
            git(root, &["commit", "-q", "-m", "earlier"]);
        }
        let answered = document(answered);
        fs::write(&file, &answered).unwrap();
        let file = file.canonicalize().unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &answered,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let hook = root.join(".git/hooks/reference-transaction");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, HOOK).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(hook.with_file_name("armed"), "").unwrap();
        Self { dir, file }
    }

    /// Commit, and call `edit` once `HEAD` has moved.
    fn commit_while(
        &self,
        commit: impl FnOnce(&Path) -> anyhow::Result<bool>,
        edit: impl FnOnce(&Path) + Send,
    ) {
        let hooks = self.dir.path().join(".git/hooks");
        std::thread::scope(|scope| {
            let editor = scope.spawn(|| {
                wait_until("the commit never moved HEAD", || {
                    hooks.join("reached").exists()
                });
                edit(&self.file);
                fs::write(hooks.join("typed"), "").unwrap();
            });
            let committed = commit(&self.file);
            assert!(committed.unwrap_or_else(|error| panic!("{error:#}")));
            editor.join().unwrap();
        });
    }

    /// Insert `typed` after `anchor` during a commit of the closed document.
    fn closed(&self, anchor: &str, typed: &str) -> String {
        self.commit_while(agent_doc_commit_io::commit, |file| {
            let text = fs::read_to_string(file).unwrap();
            assert!(text.contains(anchor), "{text}");
            fs::write(file, text.replacen(anchor, &format!("{anchor}{typed}"), 1)).unwrap();
        });
        fs::read_to_string(&self.file).unwrap()
    }

    /// Insert `typed` after `anchor` in the attached editor during a commit.
    /// The editor shows and saves every delivery. Returns its final text.
    fn attached(&self, anchor: &str, typed: &str) -> String {
        use agent_doc_reliable_sync_io::liveness::LivenessOp;
        let file = &self.file;
        // A write to an attached document is recorded by the project controller.
        agent_doc_controller_io::project_controller::ensure_state_actor_for_tests(self.dir.path())
            .unwrap();
        agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(file).unwrap();
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[LivenessOp::Open {
                document_hash: agent_doc_hash::document_id_for_path(file),
                pid: std::process::id().into(),
                tag: EDITOR.to_string(),
            }]);
        let (client_id, _) = agent_doc_crdt_relay_io::register_replica_for_file(file, EDITOR)
            .unwrap()
            .expect("editor replica attaches");
        let done = Arc::new(AtomicBool::new(false));
        let projector = std::thread::spawn({
            let (file, done) = (file.clone(), done.clone());
            move || {
                while !done.load(Ordering::SeqCst) {
                    show_and_save(&file);
                    std::thread::sleep(Duration::from_millis(5));
                }
                show_and_save(&file);
            }
        });
        // The controller commits a document that an editor holds.
        let commit = |file: &Path| {
            Ok(agent_doc_commit_io::commit_document_in_controller(file, false)?.did_commit)
        };
        self.commit_while(commit, |file| {
            let text = authority_text(file);
            let at = text.find(anchor).unwrap_or_else(|| panic!("{text}")) + anchor.len();
            let at = text[..at].chars().count() as u32;
            agent_doc_crdt_relay_io::with_hub(file, |hub| {
                hub.apply_local(client_id, at, 0, typed).unwrap();
            })
            .unwrap();
            // The operator saves.
            fs::write(file, authority_text(file)).unwrap();
        });
        done.store(true, Ordering::SeqCst);
        projector.join().unwrap();
        let text = authority_text(file);
        agent_doc_crdt_relay_io::deregister_replica_for_file(file, EDITOR).unwrap();
        text
    }

    fn head(&self) -> String {
        git(self.dir.path(), &["show", "HEAD:session.md"])
    }
}

fn show_and_save(file: &Path) {
    if let Ok(Some(pull)) = agent_doc_crdt_relay_io::pull_replica_updates_for_file(file, EDITOR)
        && let Some(update) = pull.updates.last()
    {
        agent_doc_crdt_relay_io::observe_replica_projection_for_file(
            file,
            EDITOR,
            &update.expected_content_hash,
        )
        .unwrap();
        fs::write(file, authority_text(file)).unwrap();
    }
}

fn authority_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

const FIRST: &str = "### Re: first\n\nFirst answer.\n";
const BOTH: &str = "### Re: first\n\nFirst answer.\n\n### Re: second\n\nSecond answer.\n";
const ANCHOR: &str = "Second answer.\n";

const TYPED: [&str; 3] = [
    "\n> The cache was cold.\n",
    "\n> Is this still true?\n",
    "\n> First quoted line\n> second quoted line\n>\n> a last paragraph\n",
];

#[test]
fn a_quote_typed_into_a_closed_document_survives_the_commit() {
    for typed in TYPED {
        let fixture = Fixture::new(&[FIRST], BOTH);
        let text = fixture.closed(ANCHOR, typed);
        assert_eq!(text.matches(typed).count(), 1, "{text}");
        assert!(fixture.head().contains(ANCHOR));
        assert!(!fixture.head().contains(typed), "it must stay a diff");
    }
}

#[test]
fn a_quote_typed_into_an_attached_editor_survives_the_commit() {
    for typed in TYPED {
        let fixture = Fixture::new(&[FIRST], BOTH);
        let text = fixture.attached(ANCHOR, typed);
        assert_eq!(text.matches(typed).count(), 1, "{text}");
        assert_eq!(fs::read_to_string(&fixture.file).unwrap(), text);
        assert!(fixture.head().contains(ANCHOR));
        assert!(!fixture.head().contains(typed), "it must stay a diff");
    }
}

/// The case the cleanup exists for: a late flush brings back the queue prompt
/// of an earlier cycle, which `HEAD` no longer has.
#[test]
fn a_queue_prompt_from_an_earlier_commit_is_still_removed() {
    let earlier = FIRST.replace("First answer.", &format!("{QUEUE_PROMPT}First answer."));
    let anchor = "### Re: first\n\n";
    for attached in [false, true] {
        let fixture = Fixture::new(&[&earlier, FIRST], BOTH);
        let text = if attached {
            fixture.attached(anchor, QUEUE_PROMPT)
        } else {
            fixture.closed(anchor, QUEUE_PROMPT)
        };
        assert!(
            !text.contains("Queue prompt"),
            "attached={attached}\n{text}"
        );
        for answer in ["First answer.\n", "Second answer.\n"] {
            assert_eq!(text.matches(answer).count(), 1, "{text}");
        }
    }
}
