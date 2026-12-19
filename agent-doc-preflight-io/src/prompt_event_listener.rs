//! Admission pass for a deferred agent action (`#prompteventlistener`).
//!
//! A live row such as `operator: after #1028 merges, re-run Preflight` is
//! rewritten to `agent:` with `until=pr:merged:<url>`, and `🙋` /
//! `[operator-verify]` are dropped. When the cache does not yet record the
//! condition true, the row is parked on a `wait-…` item so the drain does not
//! run it early. When the cache records it true, the row stays a pending
//! agent row and the next drain dispatches it. It is not struck done.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use agent_doc_answer_ledger::graph::{GithubUpstream, UpstreamState};
use agent_doc_element_queue::QueueItemIdentity;
use agent_doc_queue::external_blocker_handback::{ExternalBlocker, plan_external_blocker};
use agent_doc_queue::prompt_event_listener::{ParkableListener, parkable_listeners};
use agent_doc_queue::queue_blocked::{QueueBlockers, row_gate_id};
use agent_doc_queue::queue_claim::claim_identity;
use agent_doc_queue::until_condition::{
    self as until_condition, ObservedUpstream, UntilCondition, UntilGithubRef, UntilMet,
};
use anyhow::Result;

use crate::upstream_state::{self, UpstreamStateCache};

/// Rewrite listener rows on the admitted cut, refresh the pull requests and
/// issues they name, and park any whose condition is not yet true.
pub fn run_prompt_event_listeners_on_admitted_cut(
    file: &Path,
    content: &str,
    fence: &dyn crate::PendingMaintenanceEffectFence,
) -> Result<Option<String>> {
    run_prompt_event_listeners(file, content, Some(fence), &upstream_state::github_states)
}

pub(crate) fn run_prompt_event_listeners(
    file: &Path,
    content: &str,
    fence: Option<&dyn crate::PendingMaintenanceEffectFence>,
    lookup: &upstream_state::BatchLookup<'_>,
) -> Result<Option<String>> {
    let rewritten =
        match agent_doc_queue::prompt_event_listener::rewrite_prompt_event_listeners(content) {
            Ok(rewritten) => rewritten,
            Err(err) => {
                eprintln!(
                    "[preflight] prompt-event listener: not applied (rewrite failed): {err:#}"
                );
                None
            }
        };
    let current = rewritten.as_deref().unwrap_or(content);
    let listeners = match parkable_listeners(current) {
        Ok(listeners) => listeners,
        Err(err) => {
            eprintln!("[preflight] prompt-event listener: not parked (queue unreadable): {err:#}");
            Vec::new()
        }
    };
    let root = agent_doc_project_root_io::project_root_containing(file);
    if !listeners.is_empty()
        && let Some(root) = root.as_deref()
        && !upstream_state::disabled()
    {
        let wanted = listener_upstreams(&listeners);
        let now = upstream_state::now_secs();
        let due: BTreeSet<GithubUpstream> = wanted
            .into_iter()
            .filter(|upstream| upstream_state::load(root).is_due(upstream, now))
            .collect();
        if !due.is_empty()
            && let Err(err) = upstream_state::observe(
                root,
                &due,
                now,
                1,
                upstream_state::ARTIFACTS_PER_CALL,
                Duration::from_secs(10),
                lookup,
            )
        {
            eprintln!("[preflight] prompt-event listener: lookup not recorded: {err:#}");
        }
    }
    let cache = root
        .as_deref()
        .map(upstream_state::load)
        .unwrap_or_default();
    let mut doc = current.to_string();
    let mut parked = 0usize;
    let mut released: Vec<UntilMet> = Vec::new();
    for listener in &listeners {
        let unmet: Vec<&UntilCondition> = listener
            .conditions
            .iter()
            .filter(|condition| !condition_met(condition, &cache))
            .collect();
        if unmet.is_empty() {
            released.extend(row_gate_releases(&doc, listener, &cache));
            continue;
        }
        // `#untilcondition`: the row's own token already holds it; parking
        // still gives it the tracked `wait-…` item, so ask only whether one
        // does.
        if QueueBlockers::from_content(&doc).tracked_item_blocks_row(&listener.prompt) {
            continue;
        }
        match park_listener(&doc, listener, &unmet) {
            Ok(next) => {
                doc = next;
                parked += 1;
            }
            Err(err) => {
                eprintln!(
                    "[preflight] prompt-event listener: row not parked ({err:#}) (#prompteventlistener)"
                );
            }
        }
    }
    if let Some(next) = until_condition::merge_until_met_markers(&doc, &released) {
        doc = next;
    }
    if doc == content {
        return Ok(None);
    }
    if let Some(fence) = fence {
        fence.check(file)?;
    }
    let source = "preflight_prompt_event_listener";
    let admitted = fence.map(|_| agent_doc_hash::content_hash(content));
    let persisted = super::persist_queue_maintenance_doc_with_admitted_authority(
        file,
        &doc,
        content,
        root.as_deref(),
        source,
        admitted.as_deref(),
        fence,
        None,
    )?;
    eprintln!(
        "[preflight] prompt-event listener: encoded rows, parked {parked} (#prompteventlistener)"
    );
    Ok(Some(persisted))
}

fn listener_upstreams(listeners: &[ParkableListener]) -> BTreeSet<GithubUpstream> {
    let mut wanted = BTreeSet::new();
    for listener in listeners {
        for condition in &listener.conditions {
            if let Some(upstream) = upstream_of(condition) {
                wanted.insert(upstream);
            }
        }
    }
    wanted
}

fn upstream_of(condition: &UntilCondition) -> Option<GithubUpstream> {
    match condition {
        UntilCondition::PrMerged(pull) => Some(GithubUpstream::pull_request(
            &pull.owner,
            &pull.repo,
            pull.number,
        )),
        UntilCondition::IssueClosed(issue) => Some(GithubUpstream::issue(
            &issue.owner,
            &issue.repo,
            issue.number,
        )),
        _ => None,
    }
}

fn condition_met(condition: &UntilCondition, cache: &UpstreamStateCache) -> bool {
    condition_observation(condition, cache).is_some()
}

/// `#untilcondition`: a listener row the cache already records true is not
/// parked, but its own `until=` token still holds it until a marker records
/// the condition met. Record that marker under the row's gate id in this same
/// write, so the row returns to pending now instead of at the next
/// settlement. A row a tracked item holds is released by that item instead.
fn row_gate_releases(
    doc: &str,
    listener: &ParkableListener,
    cache: &UpstreamStateCache,
) -> Vec<UntilMet> {
    let blockers = QueueBlockers::from_content(doc);
    if !blockers.blocks_row(&listener.prompt) || blockers.tracked_item_blocks_row(&listener.prompt)
    {
        return Vec::new();
    }
    let Some(item) = row_gate_id(&listener.prompt) else {
        return Vec::new();
    };
    listener
        .conditions
        .iter()
        .filter_map(|condition| {
            Some(UntilMet {
                item: item.clone(),
                key: condition.key(),
                observation: condition_observation(condition, cache)?,
            })
        })
        .collect()
}

fn condition_observation(condition: &UntilCondition, cache: &UpstreamStateCache) -> Option<String> {
    let lookup = |found: &UntilGithubRef, pull: bool| {
        let upstream = if pull {
            GithubUpstream::pull_request(&found.owner, &found.repo, found.number)
        } else {
            GithubUpstream::issue(&found.owner, &found.repo, found.number)
        };
        let entry = cache.upstreams.get(&upstream.node_id())?;
        let state = entry.state?;
        let observed = match state {
            UpstreamState::Open => ObservedUpstream::Open,
            UpstreamState::Merged => ObservedUpstream::Merged,
            UpstreamState::Closed => ObservedUpstream::Closed,
        };
        Some((observed, entry.observed_at))
    };
    condition.evaluate(0, &lookup)
}

fn park_listener(
    doc: &str,
    listener: &ParkableListener,
    unmet: &[&UntilCondition],
) -> Result<String> {
    let mut doc = doc.to_string();
    let mut identity = claim_identity(&listener.prompt);
    let mut row = listener.prompt.clone();
    for condition in unmet {
        if QueueBlockers::from_content(&doc).tracked_item_blocks_row(&row)
            && matches!(identity, QueueItemIdentity::FreeText(_))
        {
            break;
        }
        let blocker = ExternalBlocker {
            id: blocker_id(condition),
            reason: blocker_reason(condition),
            until: Some((*condition).clone()),
        };
        let plan = plan_external_blocker(&doc, &identity, &row, &blocker)?;
        doc = plan.content;
        if let Some((_, new_row)) = plan.relinked_row {
            row = new_row;
        }
        identity = QueueItemIdentity::Id(plan.tracked_id);
    }
    Ok(doc)
}

fn blocker_id(condition: &UntilCondition) -> String {
    match condition {
        UntilCondition::PrMerged(pull) => format!("pr{}", pull.number),
        UntilCondition::IssueClosed(issue) => format!("issue{}", issue.number),
        _ => "listener".to_string(),
    }
}

fn blocker_reason(condition: &UntilCondition) -> String {
    match condition {
        UntilCondition::PrMerged(pull) => format!(
            "waiting on https://github.com/{}/{}/pull/{} to merge",
            pull.owner, pull.repo, pull.number
        ),
        UntilCondition::IssueClosed(issue) => format!(
            "waiting on https://github.com/{}/{}/issues/{} to close",
            issue.owner, issue.repo, issue.number
        ),
        other => format!("waiting on {}", other.key()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::Path;

    fn document(queue: &str) -> String {
        format!(
            "<!-- agent:queue id=\"main\" -->\n{queue}<!-- /agent:queue -->\n\n<!-- agent:backlog -->\n<!-- /agent:backlog -->\n"
        )
    }

    const BUG: &str = "\
- ### https://github.com/other/tools/pull/2
- ### https://github.com/haiven-dev/haiven-api/pull/1006
  - 🙋 [#q-9de94fe993f6] follow-up: operator: after #1028 merges, re-run Preflight on haiven-api #1006. [operator-verify] [#q-3eba8a96803b]
";

    fn project(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/state")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, content).unwrap();
        (dir, doc)
    }

    fn write_state(root: &Path, owner: &str, repo: &str, number: u64, state: &str) {
        let cache = format!(
            "{{\n  \"upstreams\": {{\n    \"github:{owner}/{repo}/pull/{number}\": {{\n      \"state\": \"{state}\",\n      \"observed_at\": {}\n    }}\n  }}\n}}\n",
            upstream_state::now_secs()
        );
        std::fs::write(
            root.join(".agent-doc/state/github-upstream-state.json"),
            cache,
        )
        .unwrap();
    }

    struct Allow;

    impl crate::PendingMaintenanceEffectFence for Allow {
        fn check(&self, _file: &Path) -> Result<()> {
            Ok(())
        }
    }

    fn row(content: &str) -> &str {
        content
            .lines()
            .find(|line| line.contains("re-run Preflight"))
            .unwrap_or(content)
    }

    #[test]
    fn an_unmerged_pull_request_parks_the_listener_row() {
        let doc = document(BUG);
        let (dir, file) = project(&doc);
        write_state(dir.path(), "haiven-dev", "haiven-api", 1028, "open");
        let calls = RefCell::new(0usize);
        let lookup = |batch: &[GithubUpstream]| {
            *calls.borrow_mut() += 1;
            assert!(
                batch.is_empty(),
                "a fresh open cache entry is not due: {batch:?}"
            );
            Vec::new()
        };
        let persisted = run_prompt_event_listeners(&file, &doc, Some(&Allow), &lookup)
            .unwrap()
            .expect("the row is encoded and parked");
        assert_eq!(*calls.borrow(), 0);
        let line = row(&persisted);
        assert!(line.contains("follow-up: agent:"), "{line}");
        assert!(
            line.contains("until=pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028"),
            "{line}"
        );
        assert!(!line.contains("pull/1006"), "{line}");
        assert!(!line.contains("[operator-verify]"), "{line}");
        assert!(!line.contains('🙋'), "{line}");
        assert!(line.contains("[#wait-pr1028]"), "{line}");
        assert!(
            persisted.contains(
                "(stays open: until pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028"
            ),
            "{persisted}"
        );
        let blockers = QueueBlockers::from_content(&persisted);
        assert!(
            blockers.blocks_row(line.trim().trim_start_matches("- ").trim()),
            "{line}"
        );
        assert!(
            run_prompt_event_listeners(&file, &persisted, Some(&Allow), &lookup)
                .unwrap()
                .is_none(),
            "a parked listener is unchanged on the next pass"
        );
    }

    #[test]
    fn a_merged_pull_request_leaves_a_pending_agent_row() {
        let doc = document(BUG);
        let (dir, file) = project(&doc);
        write_state(dir.path(), "haiven-dev", "haiven-api", 1028, "merged");
        let lookup = |batch: &[GithubUpstream]| {
            panic!("a merged cache entry is not looked up: {batch:?}");
        };
        let persisted = run_prompt_event_listeners(&file, &doc, Some(&Allow), &lookup)
            .unwrap()
            .expect("the merged pull request releases the row");
        let line = row(&persisted);
        assert!(line.contains("follow-up: agent:"), "{line}");
        assert!(
            line.contains("until=pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028"),
            "{line}"
        );
        assert!(!line.contains("[operator-verify]"), "{line}");
        assert!(!line.contains('🙋'), "{line}");
        assert!(!line.contains("wait-pr1028"), "{line}");
        assert!(!persisted.contains("stays open"), "{persisted}");
        assert!(!persisted.contains("~~"), "{persisted}");
        let prompt = line.trim().trim_start_matches("- ").trim();
        assert!(
            persisted.contains(
                "<!-- agent-doc:until-met q-3eba8a96803b pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028 merged@"
            ),
            "`#untilcondition`: the row's own token is released in the same write: {persisted}"
        );
        assert!(
            !QueueBlockers::from_content(&persisted).blocks_row(prompt),
            "{prompt}"
        );
        assert!(
            run_prompt_event_listeners(&file, &persisted, Some(&Allow), &lookup)
                .unwrap()
                .is_none(),
            "a released listener is unchanged on the next pass"
        );
    }

    /// `#untilcondition`: the live 2026-12-19 follow-up minted under the closed
    /// `[#wait-pr536-2]` park link. Its own PR 534 token already holds it, and
    /// admission still parks it on a fresh `wait-…` item, never the closed one.
    const MINTED_UNDER_CLOSED_WAIT: &str = "\
<!-- agent-doc:until-met wait-pr536-2 pr:merged:https://github.com/btakita/agent-doc/pull/536 merged@2026-12-19T07:42:25Z -->

<!-- agent:queue id=\"main\" -->
- ### https://github.com/btakita/agent-doc/pull/536
  - ~~[#wait-pr536-2] [#q-c9679877db5a] follow-up: agent: after PR 536 merges, rebase PR 538. until=pr:merged:https://github.com/btakita/agent-doc/pull/536 [#q-a8833db2468c]~~
  - 👀 [#wait-pr536-2] follow-up: agent: merge PR 538 once PR 534 has landed. It must not merge before then. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-8825029964d8]
<!-- /agent:queue -->

<!-- agent:backlog -->
- [x] [#wait-pr536-2] Run queue row once its outside dependency resolves. (stays open: until pr:merged:https://github.com/btakita/agent-doc/pull/536)
<!-- /agent:backlog -->
";

    #[test]
    fn a_follow_up_its_own_token_holds_is_still_parked_on_a_fresh_wait_item() {
        let (dir, file) = project(MINTED_UNDER_CLOSED_WAIT);
        write_state(dir.path(), "btakita", "agent-doc", 534, "open");
        let lookup = |batch: &[GithubUpstream]| {
            assert!(batch.is_empty(), "a fresh open entry is not due: {batch:?}");
            Vec::new()
        };
        let minted = "👀 [#wait-pr536-2] follow-up: agent: merge PR 538 once PR 534 has landed. It must not merge before then. until=pr:merged:https://github.com/btakita/agent-doc/pull/534 [#q-8825029964d8]";
        assert!(QueueBlockers::from_content(MINTED_UNDER_CLOSED_WAIT).blocks_row(minted));
        let persisted =
            run_prompt_event_listeners(&file, MINTED_UNDER_CLOSED_WAIT, Some(&Allow), &lookup)
                .unwrap()
                .expect("the row is parked");
        let line = persisted
            .lines()
            .find(|line| line.contains("merge PR 538 once"))
            .unwrap();
        assert!(
            line.contains("👀 [#wait-pr534] [#wait-pr536-2] follow-up:"),
            "{line}"
        );
        assert!(
            persisted.contains("- [ ] [#wait-pr534] Run queue row"),
            "{persisted}"
        );
        let prompt = line.trim().trim_start_matches("- ").trim();
        let blockers = QueueBlockers::from_content(&persisted);
        assert!(blockers.tracked_item_blocks_row(prompt), "{prompt}");
    }
}
