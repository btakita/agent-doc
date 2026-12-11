//! Linking bare-number blocker citations.
//!
//! A stays-open blocker clause that cites only pull request or issue numbers
//! (`blocked behind the #385 decision`) never holds its row back. The planner
//! ([`agent_doc_queue::blocker_citation::plan`]) finds those numbers and
//! resolves each one's repository. This module is the IO around it:
//!
//! - **Effect** ([`run_blocker_citation_on_admitted_cut`]): a pass of the
//!   deferred admission reconcile (`#q-e9483473162d`), run before blocker
//!   settlement. It verifies each resolved number with one bounded
//!   `gh api graphql` lookup, rewrites it to the link form the blocker
//!   derivation reads (`#haiven-sdk-pr385 (<URL>)`) with a compare-and-swap
//!   fenced to the admitted cut, and records the observed state in the
//!   upstream observation cache (`.agent-doc/state/github-upstream-state.json`)
//!   so settlement releases an already-closed citation in the same reconcile.
//! - **Cache**: `.agent-doc/state/blocker-citation-lookups.txt`, one line per
//!   number (`owner/repo#N pull|issue|missing <unix>`). A number's kind never
//!   changes, so a found number is never looked up again; a missing one is
//!   looked up again after a day. An unavailable lookup (no `gh`, offline,
//!   timeout, `AGENT_DOC_UPSTREAM_OBSERVATION=off`) is not cached and changes
//!   nothing, so the next reconcile retries it.
//! - **Computed** ([`pending_questions`]): admission derives one operator
//!   question per ambiguous, unresolved, or known-missing number from the
//!   document and the cache alone. Admission never runs `gh`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_doc_answer_ledger::graph::{GithubUpstream, UpstreamState};
use agent_doc_queue::blocker_citation::{
    CitationKind, CitationLookup, GithubRepo, link_form_id, reconcile,
};
use anyhow::Result;

use crate::upstream_state;

/// Project-relative lookup cache path.
pub const CACHE_RELATIVE: &str = ".agent-doc/state/blocker-citation-lookups.txt";

/// A cached "missing" answer is looked up again after this long.
const MISSING_RECHECK_SECS: u64 = 24 * 60 * 60;

/// At most this many lookups per reconcile; the rest wait for the next one.
const LOOKUPS_PER_PASS: usize = 8;

/// Wall budget of one pass's lookups; no lookup starts after it.
const PASS_BUDGET: Duration = Duration::from_secs(30);

/// One lookup's answer: the citation verdict and, when found, the state to
/// record in the upstream observation cache.
pub type KindLookup<'a> = dyn Fn(&GithubRepo, u64) -> (CitationLookup, Option<UpstreamState>) + 'a;

/// The deferred-reconcile pass: link the bare-number citations of the
/// admitted cut `content`.
pub fn run_blocker_citation_on_admitted_cut(
    file: &Path,
    content: &str,
    fence: &dyn crate::PendingMaintenanceEffectFence,
) -> Result<Option<String>> {
    link_in_content(file, content, Some(fence), &github_kind)
}

/// Operator questions for the bare-number citations of `content` that cannot
/// be linked: ambiguous or unresolved repositories, and numbers the cache
/// already knows are missing. Reads the document text and the cache only.
pub fn pending_questions(file: &Path, content: &str) -> Vec<String> {
    if !may_cite(content) {
        return Vec::new();
    }
    let root = agent_doc_project_root_io::project_root_containing(file);
    let cache = LookupCache::load(root.as_deref());
    let now = upstream_state::now_secs();
    reconcile(content, |repo, number| {
        cache
            .cached(repo, number, now)
            .unwrap_or(CitationLookup::Unavailable)
    })
    .questions
}

/// Cheap text gate before any parse.
fn may_cite(content: &str) -> bool {
    content.to_ascii_lowercase().contains("stays open:")
}

pub(crate) fn link_in_content(
    file: &Path,
    content: &str,
    fence: Option<&dyn crate::PendingMaintenanceEffectFence>,
    lookup: &KindLookup<'_>,
) -> Result<Option<String>> {
    if !may_cite(content) || agent_doc_queue::blocker_citation::plan(content).is_empty() {
        return Ok(None);
    }
    let root = agent_doc_project_root_io::project_root_containing(file);
    let mut cache = LookupCache::load(root.as_deref());
    let now = upstream_state::now_secs();
    let started = std::time::Instant::now();
    let mut lookups = 0usize;
    let mut observed: Vec<(GithubUpstream, UpstreamState)> = Vec::new();
    let result = reconcile(content, |repo, number| {
        if let Some(cached) = cache.cached(repo, number, now) {
            return cached;
        }
        if upstream_state::disabled()
            || lookups >= LOOKUPS_PER_PASS
            || started.elapsed() >= PASS_BUDGET
        {
            return CitationLookup::Unavailable;
        }
        lookups += 1;
        let (answer, state) = lookup(repo, number);
        if let (CitationLookup::Found { kind, .. }, Some(state)) = (answer, state) {
            observed.push((upstream_of(repo, kind, number), state));
        }
        cache.remember(repo, number, answer, now);
        answer
    });
    cache.save();
    if let Some(root) = root.as_deref()
        && !observed.is_empty()
        && let Err(err) = upstream_state::record_observations(root, &observed, now)
    {
        eprintln!("[preflight] blocker citations: observation not recorded: {err:#}");
    }
    for question in &result.questions {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "blocker_citation_unresolved file={} question={}",
                file.display(),
                question.replace('\n', " ")
            ),
        );
    }
    let Some(next) = result.content else {
        return Ok(None);
    };
    if let Some(fence) = fence {
        // The lookups above can take seconds; prove the cut is still current
        // before the write rather than only at the compare-and-swap.
        fence.check(file)?;
    }
    let source = "preflight_blocker_citation";
    let admitted = fence.map(|_| agent_doc_hash::content_hash(content));
    let persisted = super::persist_queue_maintenance_doc_with_admitted_authority(
        file,
        &next,
        content,
        root.as_deref(),
        source,
        admitted.as_deref(),
        fence,
        None,
    )?;
    let listed = result
        .linked
        .iter()
        .map(|(citation, repo, kind, _)| {
            format!(
                "{}:#{}->{}",
                citation.item_id,
                citation.number,
                link_form_id(repo, *kind, citation.number)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!("[preflight] blocker citations: linked {listed}");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "blocker_citation_linked file={} links={listed} source={source}",
            file.display()
        ),
    );
    Ok(Some(persisted))
}

fn upstream_of(repo: &GithubRepo, kind: CitationKind, number: u64) -> GithubUpstream {
    match kind {
        CitationKind::PullRequest => GithubUpstream::pull_request(&repo.owner, &repo.repo, number),
        CitationKind::Issue => GithubUpstream::issue(&repo.owner, &repo.repo, number),
    }
}

/// Cached lookups, one line per number: `owner/repo#N pull|issue|missing <unix>`.
struct LookupCache {
    path: Option<PathBuf>,
    entries: BTreeMap<String, (String, u64)>,
    dirty: bool,
}

impl LookupCache {
    fn load(root: Option<&Path>) -> Self {
        let path = root.map(|root| root.join(CACHE_RELATIVE));
        let mut entries = BTreeMap::new();
        if let Some(text) = path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
        {
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                let (Some(key), Some(kind)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let at = parts.next().and_then(|at| at.parse().ok()).unwrap_or(0);
                entries.insert(key.to_string(), (kind.to_string(), at));
            }
        }
        Self {
            path,
            entries,
            dirty: false,
        }
    }

    fn key(repo: &GithubRepo, number: u64) -> String {
        format!("{}#{number}", repo.slug())
    }

    /// The cached answer, or `None` when a lookup is due.
    fn cached(&self, repo: &GithubRepo, number: u64, now: u64) -> Option<CitationLookup> {
        let (kind, at) = self.entries.get(&Self::key(repo, number))?;
        match kind.as_str() {
            "pull" => Some(CitationLookup::Found {
                kind: CitationKind::PullRequest,
                open: None,
            }),
            "issue" => Some(CitationLookup::Found {
                kind: CitationKind::Issue,
                open: None,
            }),
            "missing" if now.saturating_sub(*at) < MISSING_RECHECK_SECS => {
                Some(CitationLookup::Missing)
            }
            _ => None,
        }
    }

    fn remember(&mut self, repo: &GithubRepo, number: u64, answer: CitationLookup, now: u64) {
        let kind = match answer {
            CitationLookup::Found {
                kind: CitationKind::PullRequest,
                ..
            } => "pull",
            CitationLookup::Found {
                kind: CitationKind::Issue,
                ..
            } => "issue",
            CitationLookup::Missing => "missing",
            CitationLookup::Unavailable => return,
        };
        self.entries
            .insert(Self::key(repo, number), (kind.to_string(), now));
        self.dirty = true;
    }

    fn save(&self) {
        let Some(path) = self.path.as_ref().filter(|_| self.dirty) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body: String = self
            .entries
            .iter()
            .map(|(key, (kind, at))| format!("{key} {kind} {at}\n"))
            .collect();
        let tmp = path.with_extension(format!("txt.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// The GraphQL query for one number: its type and state. GitHub's
/// `issueOrPullRequest` answers for both kinds.
fn kind_query(repo: &GithubRepo, number: u64) -> String {
    let string = |text: &str| serde_json::Value::String(text.to_string()).to_string();
    format!(
        "query{{r:repository(owner:{},name:{}){{a:issueOrPullRequest(number:{number}){{__typename ...on Issue{{state}} ...on PullRequest{{state}}}}}}}}",
        string(&repo.owner),
        string(&repo.repo),
    )
}

/// Parse [`kind_query`]'s response. A missing repository or number is `null`
/// under its alias; no `data` at all is an unavailable lookup.
fn parse_kind_response(text: &str) -> (CitationLookup, Option<UpstreamState>) {
    let unavailable = (CitationLookup::Unavailable, None);
    let Ok(body) = serde_json::from_str::<serde_json::Value>(text) else {
        return unavailable;
    };
    let Some(data) = body.get("data").filter(|data| data.is_object()) else {
        return unavailable;
    };
    let artifact = data.get("r").and_then(|repo| repo.get("a"));
    let Some(artifact) = artifact.filter(|artifact| artifact.is_object()) else {
        return (CitationLookup::Missing, None);
    };
    let kind = match artifact
        .get("__typename")
        .and_then(serde_json::Value::as_str)
    {
        Some("PullRequest") => CitationKind::PullRequest,
        Some("Issue") => CitationKind::Issue,
        _ => return unavailable,
    };
    let state = artifact
        .get("state")
        .and_then(serde_json::Value::as_str)
        .and_then(UpstreamState::parse_gh_state);
    (
        CitationLookup::Found {
            kind,
            open: state.map(|state| state == UpstreamState::Open),
        },
        state,
    )
}

/// One bounded `gh api graphql` call (`AGENT_DOC_GH` selects the program).
fn github_kind(repo: &GithubRepo, number: u64) -> (CitationLookup, Option<UpstreamState>) {
    let program = std::env::var_os(upstream_state::GH_ENV).unwrap_or_else(|| "gh".into());
    let query = format!("query={}", kind_query(repo, number));
    match upstream_state::run_gh(&program, &["api", "graphql", "-f", &query]) {
        Some(stdout) => parse_kind_response(&stdout),
        None => (CitationLookup::Unavailable, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn lookup_responses_parse_kind_state_and_absence() {
        assert_eq!(
            parse_kind_response(
                r#"{"data":{"r":{"a":{"__typename":"PullRequest","state":"MERGED"}}}}"#
            ),
            (
                CitationLookup::Found {
                    kind: CitationKind::PullRequest,
                    open: Some(false)
                },
                Some(UpstreamState::Merged)
            )
        );
        assert_eq!(
            parse_kind_response(r#"{"data":{"r":{"a":{"__typename":"Issue","state":"OPEN"}}}}"#),
            (
                CitationLookup::Found {
                    kind: CitationKind::Issue,
                    open: Some(true)
                },
                Some(UpstreamState::Open)
            )
        );
        assert_eq!(
            parse_kind_response(r#"{"data":{"r":{"a":null}},"errors":[{"type":"NOT_FOUND"}]}"#).0,
            CitationLookup::Missing
        );
        assert_eq!(
            parse_kind_response(r#"{"data":{"r":null},"errors":[{"type":"NOT_FOUND"}]}"#).0,
            CitationLookup::Missing
        );
        assert_eq!(
            parse_kind_response("").0,
            CitationLookup::Unavailable,
            "no gh output is never read as missing"
        );
        assert_eq!(
            parse_kind_response(r#"{"errors":[{"message":"Bad credentials"}]}"#).0,
            CitationLookup::Unavailable
        );
    }

    #[test]
    fn the_cache_answers_found_numbers_forever_and_rechecks_missing_ones() {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = GithubRepo::new("acme", "api");
        let mut cache = LookupCache::load(Some(dir.path()));
        let pull = CitationLookup::Found {
            kind: CitationKind::PullRequest,
            open: Some(true),
        };
        cache.remember(&repo, 7, pull, 100);
        cache.remember(&repo, 8, CitationLookup::Unavailable, 100);
        cache.remember(&repo, 9, CitationLookup::Missing, 100);
        cache.save();

        let cache = LookupCache::load(Some(dir.path()));
        let found = Some(CitationLookup::Found {
            kind: CitationKind::PullRequest,
            open: None,
        });
        assert_eq!(cache.cached(&repo, 7, u64::MAX), found);
        assert_eq!(
            cache.cached(&repo, 8, 100),
            None,
            "unavailable is never cached"
        );
        assert_eq!(
            cache.cached(&repo, 9, 100 + 60),
            Some(CitationLookup::Missing)
        );
        assert_eq!(
            cache.cached(&repo, 9, 100 + MISSING_RECHECK_SECS),
            None,
            "a missing answer is looked up again after a day"
        );
    }

    fn project_with(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/locks")).unwrap();
        Command::new("git")
            .current_dir(dir.path())
            .args(["init", "-q"])
            .output()
            .ok();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, content).unwrap();
        (dir, doc)
    }

    /// haiven-dev `tasks/sdk/sdk-dev.md`, 2026-12-11: `#guidederrors1903`'s
    /// clause cited `#385` and `haiven-contracts #223` as bare numbers, so the
    /// row never waited. The reconcile pass links both and the queue holds
    /// the row; a number already merged reaches the observation cache, so
    /// settlement releases it; a missing number stays and is asked about.
    #[test]
    fn the_reconcile_pass_links_bare_numbers_and_the_row_is_held() {
        let content = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n",
            "presets:\n  '#repo': 'haiven-dev/haiven-sdk'\n---\n\n",
            "<!-- agent:queue -->\n",
            "- do [#guidederrors1903]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [/] [#guidederrors1903] Fixes https://github.com/haiven-dev/haiven-sdk/pull/404. ",
            "(stays open: blocked behind the #385 decision; waits on haiven-contracts #223; ",
            "SDK release #999)\n",
            "<!-- /agent:backlog -->\n",
        );
        let (dir, doc) = project_with(content);
        assert_eq!(
            pending_questions(&doc, content),
            Vec::<String>::new(),
            "admission asks nothing it has not looked up"
        );
        let asked = std::cell::RefCell::new(Vec::new());
        let lookup = |repo: &GithubRepo, number: u64| {
            asked.borrow_mut().push(format!("{}#{number}", repo.slug()));
            match number {
                385 => (
                    CitationLookup::Found {
                        kind: CitationKind::PullRequest,
                        open: Some(true),
                    },
                    Some(UpstreamState::Open),
                ),
                223 => (
                    CitationLookup::Found {
                        kind: CitationKind::PullRequest,
                        open: Some(false),
                    },
                    Some(UpstreamState::Merged),
                ),
                _ => (CitationLookup::Missing, None),
            }
        };
        let persisted = link_in_content(&doc, content, None, &lookup)
            .unwrap()
            .expect("linked");
        assert_eq!(
            *asked.borrow(),
            [
                "haiven-dev/haiven-sdk#385",
                "haiven-dev/haiven-contracts#223",
                "haiven-dev/haiven-sdk#999",
            ]
        );
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(updated, persisted);
        assert!(
            updated.contains(
                "the #haiven-sdk-pr385 (https://github.com/haiven-dev/haiven-sdk/pull/385) decision"
            ),
            "{updated}"
        );
        assert!(
            updated.contains(
                "waits on #haiven-contracts-pr223 (https://github.com/haiven-dev/haiven-contracts/pull/223);"
            ),
            "{updated}"
        );
        assert!(updated.contains("SDK release #999)"), "{updated}");
        let blockers = agent_doc_queue::queue_blocked::QueueBlockers::from_content(&updated);
        assert_eq!(
            blockers.blockers_for_id("guidederrors1903"),
            Some(
                &[
                    "haiven-sdk-pr385".to_string(),
                    "haiven-contracts-pr223".to_string()
                ][..]
            )
        );
        let observed = upstream_state::load(dir.path());
        assert_eq!(
            observed.state_of(&GithubUpstream::pull_request(
                "haiven-dev",
                "haiven-contracts",
                223
            )),
            Some(UpstreamState::Merged)
        );

        // Admission now asks about the missing number, from the cache alone.
        let questions = pending_questions(&doc, &updated);
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(questions[0].contains("`#999`"), "{}", questions[0]);
        assert!(questions[0].contains("[#guidederrors1903]"));

        // A second pass looks nothing up again and changes nothing.
        let never = |_: &GithubRepo, _: u64| -> (CitationLookup, Option<UpstreamState>) {
            panic!("every answer is cached")
        };
        assert_eq!(link_in_content(&doc, &updated, None, &never).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), updated);
    }

    #[test]
    fn an_unavailable_lookup_changes_nothing_and_is_retried() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#gate] Fix https://github.com/acme/api/pull/1. ",
            "(stays open: blocked behind #12)\n",
            "<!-- /agent:backlog -->\n",
        );
        let (dir, doc) = project_with(content);
        let offline = |_: &GithubRepo, _: u64| (CitationLookup::Unavailable, None);
        assert_eq!(
            link_in_content(&doc, content, None, &offline).unwrap(),
            None
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert!(pending_questions(&doc, content).is_empty());
        assert!(!dir.path().join(CACHE_RELATIVE).exists());
    }
}
