//! `#reconcilerowverify`: the generated `Reconcile the reported work ...` row
//! follows the attempt of its parent item, at the turn-end gate and at
//! subagent dispatch.

use std::path::{Path, PathBuf};
use std::process::Command;

use agent_doc_queue::document_queue::{parse, render, settle_inert_group_parents};
use agent_doc_queue::transient_closeout::{
    QuiescentReason, TransientCloseoutAssessment, assess_transient_closeout,
};

use crate::queue_lineage::{
    DEFAULT_INTEGRATING_DEADLINE_SECS, IntegrationMethod, QueueLineageEventKind, RecordRequest,
    record_following_live_claim,
};
use crate::transient_closeout::closeout_evidence_at;

const RECONCILE: &str = "Reconcile the reported work, then complete the parent item.";
const LATER: &str = "[#q-ffffffffffff] later work";
const NOW: u64 = 1_000_000;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A worker's commit on its own branch, off `main` and not merged.
fn worker_commit(repo: &Path, name: &str) -> String {
    git(repo, &["checkout", "-qb", name, "main"]);
    std::fs::write(repo.join(name), name).unwrap();
    git(repo, &["add", name]);
    git(repo, &["commit", "-qm", name]);
    let source = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "-q", "main"]);
    source
}

/// One reported parent item and its worker's commit.
struct Parent {
    text: String,
    owner: String,
    source: String,
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    doc: PathBuf,
    parents: Vec<Parent>,
}

fn queue(rows: &str) -> String {
    format!(
        "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n## Run <!-- agent:run id=\"main\" subagents priority go -->\n{rows}<!-- /agent:run -->\n"
    )
}

impl Fixture {
    /// `count` parent items, each claimed, worked, committed and reported.
    fn reported(count: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Reconcile Row"]);
        std::fs::write(root.join(".gitignore"), ".agent-doc/\n").unwrap();
        let doc = root.join("session.md");
        let texts = (0..count)
            .map(|index| {
                format!("[#q-0a15e627891{index}] follow-up: agent: fix part {index} [#q-7c5335b746d{index}]")
            })
            .collect::<Vec<_>>();
        let rows = texts
            .iter()
            .map(|text| format!("- ### {text}\n"))
            .collect::<String>();
        std::fs::write(&doc, queue(&format!("{rows}- {LATER}\n"))).unwrap();
        git(&root, &["add", ".gitignore", "session.md"]);
        git(&root, &["commit", "-qm", "base"]);
        let parents = texts
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                let owner = format!("subagent:part{index}");
                crate::queue_claim::claim(&doc, &text, &owner, 600).unwrap();
                crate::queue_claim::start_attempt(
                    &doc,
                    &text,
                    &owner,
                    &format!("worker{index}"),
                    600,
                    1,
                )
                .unwrap();
                let source = worker_commit(&root, &format!("work{index}"));
                record_following_live_claim(
                    &doc,
                    &text,
                    1,
                    RecordRequest {
                        kind: QueueLineageEventKind::Committed,
                        source_repo_path: Some(root.clone()),
                        sink_repo_path: Some(root.clone()),
                        source_sha: Some(source.clone()),
                        ..RecordRequest::default()
                    },
                )
                .unwrap();
                crate::queue_claim::report_attempt(&doc, &text, Some(1)).unwrap();
                Parent {
                    text,
                    owner,
                    source,
                }
            })
            .collect();
        Self {
            _dir: dir,
            root,
            doc,
            parents,
        }
    }

    /// The document after settlement moved each reported marker onto the
    /// generated child: the child is minted by the production code.
    fn settled(&self) -> String {
        let rows = self
            .parents
            .iter()
            .map(|parent| {
                format!(
                    "- ### ☑️ [#{}#1] {}\n  - **Response [#r-d56944ec99d8]**\n    - **Summary:** Done.\n    - **State:** Complete.\n",
                    parent.owner, parent.text
                )
            })
            .collect::<String>();
        let entries = parse(&format!("{rows}- {LATER}\n")).unwrap();
        let settled = settle_inert_group_parents(&entries, &Default::default())
            .expect("settlement moves the reported marker onto a child");
        let content = queue(&render(&settled));
        assert_eq!(
            content.matches(RECONCILE).count(),
            self.parents.len(),
            "{content}"
        );
        self.write(content)
    }

    fn write(&self, content: String) -> String {
        std::fs::write(&self.doc, &content).unwrap();
        content
    }

    fn child_row(&self, index: usize) -> String {
        format!("☑️ [#{}#1] {RECONCILE}", self.parents[index].owner)
    }

    /// Merge the worker's commit into a candidate branch, off `main`.
    fn candidate(&self, index: usize) -> String {
        let source = &self.parents[index].source;
        git(&self.root, &["checkout", "-qB", "candidate", "main"]);
        git(
            &self.root,
            &["merge", "-q", "--no-ff", "-m", "merge", source],
        );
        let candidate = git(&self.root, &["rev-parse", "HEAD"]);
        git(&self.root, &["checkout", "-q", "main"]);
        candidate
    }

    fn integrating(&self, index: usize, at_secs: u64, deadline_secs: Option<u64>) {
        let candidate = self.candidate(index);
        record_following_live_claim(
            &self.doc,
            &self.parents[index].text,
            1,
            RecordRequest {
                kind: QueueLineageEventKind::Integrating,
                at_secs: Some(at_secs),
                deadline_secs,
                repo_path: Some(self.root.clone()),
                source_sha: Some(self.parents[index].source.clone()),
                integration_sha: Some(candidate),
                verification: Some("make check".to_string()),
                ..RecordRequest::default()
            },
        )
        .unwrap();
    }

    fn integrated(&self, index: usize) {
        let source = &self.parents[index].source;
        git(
            &self.root,
            &["merge", "-q", "--no-ff", "-m", "merge", source],
        );
        record_following_live_claim(
            &self.doc,
            &self.parents[index].text,
            1,
            RecordRequest {
                kind: QueueLineageEventKind::Integrated,
                source_sha: Some(self.parents[index].source.clone()),
                integration_sha: Some(git(&self.root, &["rev-parse", "HEAD"])),
                integration_method: Some(IntegrationMethod::Merge),
                sink_ref: Some(git(&self.root, &["branch", "--show-current"])),
                ..RecordRequest::default()
            },
        )
        .unwrap();
    }

    fn assess_at(&self, content: &str, now: u64) -> TransientCloseoutAssessment {
        let mut assessment =
            assess_transient_closeout(content, &closeout_evidence_at(&self.doc, content, now))
                .unwrap();
        // The unrelated pending row is not under test.
        assessment.debts.retain(|debt| !debt.row.contains(LATER));
        assessment
    }

    /// The heads the work pool offers for a new worker.
    fn offered(&self, content: &str) -> Vec<String> {
        crate::subagent_dispatch::observe_subagent_dispatch_candidates_for_content(
            &self.doc, content,
        )
        .unwrap()
    }
}

fn debt_rows(assessment: &TransientCloseoutAssessment) -> Vec<&str> {
    assessment
        .debts
        .iter()
        .map(|debt| debt.row.as_str())
        .collect()
}

/// 2026-12-26 `tasks/agent-doc/agent-doc-bugs.md` (`subagent:journal-test#1`):
/// the parent's `integrating` record was accepted, but the gate still refused
/// the generated child and the pool offered it to a second worker.
#[test]
fn reconcilerowverify_a_live_verification_holds_the_child_quiescent_and_undispatched() {
    let fixture = Fixture::reported(1);
    let settled = fixture.settled();
    fixture.integrating(0, NOW, None);

    let row = fixture.child_row(0);
    let answered = settled.replace(
        &format!("{row}\n"),
        &format!(
            "{row}\n    - **Response [#r-cb9b52d78ed4]**\n      - **Summary:** The worker reported.\n      - **State:** Complete.\n"
        ),
    );
    assert_ne!(answered, settled);
    let pending = settled.replace(&row, &format!("📥 {RECONCILE}"));
    assert_ne!(pending, settled);
    for content in [settled, answered, pending] {
        let content = fixture.write(content);
        let assessment = fixture.assess_at(&content, NOW + 60);
        assert!(assessment.debts.is_empty(), "{content}\n{assessment:#?}");
        assert_eq!(assessment.quiescent.len(), 1, "{assessment:#?}");
        assert_eq!(
            assessment.quiescent[0].reason,
            QuiescentReason::WaitingOnIntegration
        );
        assert_eq!(fixture.offered(&content), [LATER], "{content}");
    }
}

/// The guard is not weakened: with no integration recorded the child refuses,
/// it is still the coordinator's merge and no worker's, and the refusal names
/// the item and generation that `queue lineage-record` accepts.
#[test]
fn reconcilerowverify_an_unrecorded_integration_still_refuses_and_names_the_parent() {
    let fixture = Fixture::reported(1);
    let settled = fixture.settled();
    let pending = settled.replace(&fixture.child_row(0), &format!("📥 {RECONCILE}"));
    for content in [pending, settled] {
        let content = fixture.write(content);
        let assessment = fixture.assess_at(&content, NOW);
        assert!(assessment.quiescent.is_empty(), "{assessment:#?}");
        assert_eq!(assessment.debts.len(), 1, "{assessment:#?}");
        let debt = &assessment.debts[0];
        assert!(debt.owed.contains("--event integrating"), "{debt:#?}");
        assert!(debt.holds_turn_through_recursive_stop(), "{debt:#?}");
        let refusal =
            agent_doc_queue::transient_closeout::normal_closeout_failure_for(&assessment).unwrap();
        assert!(
            refusal.contains(&format!(
                "--item '{}' --generation 1",
                fixture.parents[0].text
            )),
            "{refusal}"
        );
        assert_eq!(fixture.offered(&content), [LATER], "{content}");
    }

    // The item the refusal names is one the ledger accepts.
    let source = fixture.parents[0].source.clone();
    record_following_live_claim(
        &fixture.doc,
        &fixture.parents[0].text,
        1,
        RecordRequest {
            kind: QueueLineageEventKind::Integrating,
            at_secs: Some(NOW),
            repo_path: Some(fixture.root.clone()),
            source_sha: Some(source),
            integration_sha: Some(fixture.candidate(0)),
            verification: Some("make check".to_string()),
            ..RecordRequest::default()
        },
    )
    .unwrap();
    let content = std::fs::read_to_string(&fixture.doc).unwrap();
    assert!(fixture.assess_at(&content, NOW + 1).debts.is_empty());
}

/// An expired deadline surfaces the child again, and so does a failed
/// verification: the coordinator replaces the record with one that ends now.
#[test]
fn reconcilerowverify_an_expired_or_failed_verification_surfaces_the_child_again() {
    let fixture = Fixture::reported(1);
    let content = fixture.settled();
    fixture.integrating(0, NOW, None);

    let late = fixture.assess_at(&content, NOW + DEFAULT_INTEGRATING_DEADLINE_SECS);
    assert_eq!(debt_rows(&late), [fixture.child_row(0)], "{late:#?}");
    assert!(
        late.debts[0].owed.contains("passed its deadline"),
        "{late:#?}"
    );
    assert!(late.quiescent.is_empty(), "{late:#?}");

    assert!(fixture.assess_at(&content, NOW + 60).debts.is_empty());
    fixture.integrating(0, NOW + 60, Some(1));
    let failed = fixture.assess_at(&content, NOW + 61);
    assert_eq!(debt_rows(&failed), [fixture.child_row(0)], "{failed:#?}");
    // The merge stays the coordinator's: no second worker is offered it.
    assert_eq!(fixture.offered(&content), [LATER]);
}

/// `integrated` ends the wait, so the child owes the strike like its parent
/// would. Striking the parent closes the child.
#[test]
fn reconcilerowverify_the_child_closes_with_its_parent() {
    let fixture = Fixture::reported(1);
    let content = fixture.settled();
    fixture.integrating(0, NOW, None);
    fixture.integrated(0);
    let integrated = fixture.assess_at(&content, NOW + 60);
    assert_eq!(debt_rows(&integrated), [fixture.child_row(0)]);
    assert_eq!(fixture.offered(&content), [LATER]);

    let text = &fixture.parents[0].text;
    let struck = fixture.write(content.replace(&format!("### {text}"), &format!("### ~~{text}~~")));
    assert_ne!(struck, content);
    let closed = fixture.assess_at(&struck, NOW + 60);
    assert!(closed.debts.is_empty(), "{closed:#?}");
    assert!(closed.quiescent.is_empty(), "{closed:#?}");
    assert_eq!(fixture.offered(&struck), [LATER], "{struck}");

    // The next maintenance pass strikes the child, once.
    let settle = |content: &str| {
        let components = agent_doc_element::element::parse(content).unwrap();
        let body = components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap()
            .content(content);
        settle_inert_group_parents(&parse(body).unwrap(), &Default::default())
            .map(|entries| render(&entries))
    };
    let settled = settle(&struck).expect("the child closes with its item");
    assert!(
        settled.contains(&format!("  - ~~{RECONCILE}~~\n")),
        "{settled}"
    );
    assert_eq!(settle(&queue(&settled)), None, "{settled}");
}

/// Several reported parents at once: each child follows its own parent.
#[test]
fn reconcilerowverify_several_children_each_follow_their_own_parent() {
    let fixture = Fixture::reported(4);
    let content = fixture.settled();
    fixture.integrating(0, NOW, None);
    // Part 1 has no record. Part 2's record expired. Part 3 is closed.
    fixture.integrating(2, NOW, Some(30));
    let text = &fixture.parents[3].text;
    let content =
        fixture.write(content.replace(&format!("### {text}"), &format!("### ~~{text}~~")));

    let assessment = fixture.assess_at(&content, NOW + 60);
    assert_eq!(
        debt_rows(&assessment),
        [fixture.child_row(1), fixture.child_row(2)],
        "{assessment:#?}"
    );
    assert_eq!(assessment.quiescent.len(), 1, "{assessment:#?}");
    assert_eq!(assessment.quiescent[0].row, fixture.child_row(0));
    assert_eq!(fixture.offered(&content), [LATER], "{content}");
}

/// An item nested under a group heading claims under its nest vector, which
/// changes once the generated child sits under it. The child still finds it.
#[test]
fn reconcilerowverify_the_child_of_a_nested_item_follows_it() {
    let mut fixture = Fixture::reported(0);
    let text = "fix the nested part".to_string();
    let owner = "subagent:nested".to_string();
    fixture.write(queue(&format!("- Release train\n  - {text}\n- {LATER}\n")));
    let item = format!("Release train: {text}");
    crate::queue_claim::claim(&fixture.doc, &item, &owner, 600).unwrap();
    crate::queue_claim::start_attempt(&fixture.doc, &item, &owner, "nested", 600, 1).unwrap();
    let source = worker_commit(&fixture.root, "nested");
    record_following_live_claim(
        &fixture.doc,
        &item,
        1,
        RecordRequest {
            kind: QueueLineageEventKind::Committed,
            source_repo_path: Some(fixture.root.clone()),
            sink_repo_path: Some(fixture.root.clone()),
            source_sha: Some(source.clone()),
            ..RecordRequest::default()
        },
    )
    .unwrap();
    crate::queue_claim::report_attempt(&fixture.doc, &item, Some(1)).unwrap();
    fixture.parents.push(Parent {
        text: item,
        owner,
        source,
    });
    let content = fixture.write(queue(&format!(
        "- Release train\n  - {text}\n    - **Response [#r-d56944ec99d8]**\n      - **State:** Complete.\n    - {}\n- {LATER}\n",
        fixture.child_row(0)
    )));

    let unrecorded = fixture.assess_at(&content, NOW);
    assert_eq!(debt_rows(&unrecorded), [fixture.child_row(0)]);
    assert_eq!(fixture.offered(&content), [LATER], "{content}");
    fixture.integrating(0, NOW, None);
    let live = fixture.assess_at(&content, NOW + 60);
    assert!(live.debts.is_empty(), "{live:#?}");
    assert_eq!(live.quiescent.len(), 1, "{live:#?}");
}

/// A reconcile row whose item has no live reported claim follows nothing: it
/// keeps refusing and stays claimable, so orphaned work is never hidden.
#[test]
fn reconcilerowverify_a_child_without_a_reported_claim_is_not_hidden() {
    let fixture = Fixture::reported(0);
    let content = fixture.write(queue(&format!(
        "- ### [#q-7c5335b746d9] no claim\n  - ☑️ [#subagent:gone#1] {RECONCILE}\n- {LATER}\n"
    )));
    let assessment = fixture.assess_at(&content, NOW);
    assert_eq!(assessment.debts.len(), 1, "{assessment:#?}");
    assert_eq!(fixture.offered(&content).len(), 2, "{content}");
}

struct DiskEffects;

impl crate::queue_consume::QueueConsumeWriteEffects for DiskEffects {
    fn current_document_content(&self, file: &Path, _source: &str) -> anyhow::Result<String> {
        Ok(std::fs::read_to_string(file)?)
    }
    fn atomic_write(&self, file: &Path, content: &str) -> anyhow::Result<()> {
        Ok(std::fs::write(file, content)?)
    }
    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        _source_content: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
        Ok(std::fs::write(file, target_content)?)
    }
}

/// `queue consume --ack-text` closes the whole attempt from either row: the
/// item's own text (which refused, because the child was open under it) or the
/// child's (which struck only the child and skipped the integration proof).
#[test]
fn reconcilerowverify_consuming_either_row_closes_both_after_the_integration_proof() {
    for named_by_child in [false, true] {
        let fixture = Fixture::reported(2);
        let content = fixture.settled();
        let item = &fixture.parents[0].text;
        let head = if named_by_child {
            format!("{item}: {RECONCILE}")
        } else {
            item.clone()
        };
        let owner = crate::queue_consume::AckTextSelector::Owner(
            agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: fixture.parents[0].owner.clone(),
                generation: 1,
            },
        );
        let consume = |selector| {
            crate::queue_consume::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
                &fixture.doc,
                &head,
                selector,
                &DiskEffects,
            )
        };
        let read = || std::fs::read_to_string(&fixture.doc).unwrap();

        // A live verification is not integration proof.
        fixture.integrating(0, NOW, None);
        let refusal = format!("{:#}", consume(Some(&owner)).expect_err(&head));
        assert!(refusal.contains("is not integrated"), "{refusal}");
        // A reported claim is closed only by its exact attempt, whichever row
        // was named, and the refusal says how.
        let unfenced = format!("{:#}", consume(None).expect_err(&head));
        assert!(
            unfenced.contains("--ack-owner 'subagent:part0#1'"),
            "{unfenced}"
        );
        assert_eq!(read(), content);

        fixture.integrated(0);
        let consumed = consume(Some(&owner)).unwrap().expect(&head);
        assert_eq!(&consumed.consumed_text, item);
        let after = read();
        assert!(after.contains(&format!("### ~~{item}~~\n")), "{after}");
        assert_eq!(
            after.matches(&format!("  - ~~{RECONCILE}~~\n")).count(),
            1,
            "{after}"
        );
        // The other item and its child are untouched.
        assert!(after.contains(&fixture.child_row(1)), "{after}");
        let claims = crate::queue_claim::load_ledger(&fixture.doc)
            .unwrap()
            .claims;
        assert_eq!(claims.len(), 1, "{claims:#?}");
        assert_eq!(claims[0].item_text, fixture.parents[1].text);
        assert_eq!(fixture.offered(&after), [LATER]);
    }
}
