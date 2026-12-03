//! Third-party discussion polling (`#thirdpartypoll`, agent-doc GH #481).
//!
//! A third-party wait (`#thirdpartywait`) that cites a GitHub or GitLab note
//! is decided by that note's discussion
//! ([`agent_doc_answer_ledger::graph::reevaluate_discussion_rows`]): a newer
//! note by the waiter hands the row to an agent, a resolved thread strikes
//! it, and a newer note by the operator's account that answers it strikes it.
//! This module is the I/O half, shaped like the upstream-state observation
//! (`crate::upstream_state`):
//!
//! - **Source**: `.agent-doc/state/discussion-state.json`, one cached
//!   observation per cited note (thread resolution plus the notes newer than
//!   the cited one, author and id only, plus `@`-mentions), keyed by
//!   [`DiscussionRef::node_id`], and one cached account login per forge host.
//! - **Effect**: [`run_discussion_poll_on_admitted_cut`], a pass of the
//!   deferred admission reconcile that the controller's per-document
//!   maintenance worker runs after an admission, never on the admission hook
//!   path. The watch set is only the notes live third-party rows cite
//!   ([`discussion_poll_watches`]). A due note is one never observed, observed
//!   more than [`DISCUSSION_TTL_SECS`] ago, or whose lookup failed more than
//!   [`FAILED_LOOKUP_TTL_SECS`] ago. One pass makes at most one batched
//!   `gh api graphql` call (up to [`GITHUB_NOTES_PER_CALL`] notes, plus the
//!   authenticated `viewer`) and at most [`GITLAB_CALLS_PER_PASS`] `glab api`
//!   calls, each bounded by the upstream reader's timeout, and starts no call
//!   after [`PASS_BUDGET`]. It then decides from the cache and persists with
//!   the admitted-authority fence.
//! - **Degrade**: a missing, unauthenticated, or offline `gh`/`glab` is a
//!   failed lookup. It never erases a known observation, it is retried after
//!   [`FAILED_LOOKUP_TTL_SECS`], and the row stays as it is.
//!   `AGENT_DOC_UPSTREAM_OBSERVATION=off` disables the lookups (the cache is
//!   still read). `AGENT_DOC_GH` and [`GLAB_ENV`] name the programs.
//!
//! # The operator's account
//!
//! Per forge host, from the first source that names one:
//!
//! 1. the project config, `[operator_accounts]` `"<host>" = "<login>"` in
//!    `.agent-doc/config.toml`;
//! 2. the account the forge CLI is authenticated as: GitHub's GraphQL
//!    `viewer { login }` (the login `gh api user` reports), read in the same
//!    batched call as the notes; GitLab's `glab api user` `username`. Cached
//!    for [`ACCOUNT_TTL_SECS`].
//!
//! With neither, the operator-answer transition does not fire; the resolved
//! and waiter-reply transitions still do.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_doc_answer_ledger::graph::{
    DiscussionForge, DiscussionNote, DiscussionNoteKind, DiscussionObservation, DiscussionPoll,
    DiscussionRef, DiscussionTarget, discussion_poll_watches, note_mentions,
    reevaluate_discussion_rows,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::upstream_state;

/// Project-relative cache path.
pub const CACHE_RELATIVE: &str = ".agent-doc/state/discussion-state.json";
/// An observed discussion is due again after this long, so an admission a
/// couple of minutes after the last one polls it again.
pub const DISCUSSION_TTL_SECS: u64 = 2 * 60;
/// A failed lookup (no `gh`/`glab`, offline, not found) is retried after this
/// long.
pub const FAILED_LOOKUP_TTL_SECS: u64 = 10 * 60;
/// A forge account login is looked up again after this long.
pub const ACCOUNT_TTL_SECS: u64 = 24 * 60 * 60;
/// Notes one batched GitHub call reads.
pub const GITHUB_NOTES_PER_CALL: usize = 20;
/// `glab api` calls one pass may run (account lookups included).
pub const GITLAB_CALLS_PER_PASS: usize = 4;
/// Wall budget of one pass; a call is not started after it.
pub const PASS_BUDGET: Duration = Duration::from_secs(20);
/// The `glab` program to run (default `glab`).
pub const GLAB_ENV: &str = "AGENT_DOC_GLAB";
/// Newer notes kept per discussion (the newest ones).
pub const NEWER_NOTES_KEPT: usize = 20;
/// The GitHub host key of [`DiscussionStateCache::accounts`] and
/// `[operator_accounts]`.
pub const GITHUB_HOST: &str = "github.com";

/// One cached discussion observation. `observation: None` is a failed lookup
/// at `observed_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedDiscussion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<DiscussionObservation>,
    pub observed_at: u64,
}

/// One cached forge account. `login: None` is a failed lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAccount {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    pub observed_at: u64,
}

/// The project's discussion cache.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscussionStateCache {
    #[serde(default)]
    pub discussions: BTreeMap<String, CachedDiscussion>,
    /// Authenticated CLI account per forge host.
    #[serde(default)]
    pub accounts: BTreeMap<String, CachedAccount>,
}

impl DiscussionStateCache {
    /// The last successful observation of `discussion`.
    pub fn observation(&self, discussion: &DiscussionRef) -> Option<DiscussionObservation> {
        self.discussions
            .get(&discussion.node_id())
            .and_then(|entry| entry.observation.clone())
    }

    /// The last known authenticated login on `host`.
    pub fn account(&self, host: &str) -> Option<String> {
        self.accounts
            .get(host)
            .and_then(|entry| entry.login.clone())
    }

    /// Whether `discussion` needs a lookup at `now`.
    pub fn is_due(&self, discussion: &DiscussionRef, now: u64) -> bool {
        let Some(entry) = self.discussions.get(&discussion.node_id()) else {
            return true;
        };
        let age = now.saturating_sub(entry.observed_at);
        match entry.observation {
            Some(_) => age >= DISCUSSION_TTL_SECS,
            None => age >= FAILED_LOOKUP_TTL_SECS,
        }
    }

    /// Whether the account on `host` needs a lookup at `now`.
    pub fn account_due(&self, host: &str, now: u64) -> bool {
        let Some(entry) = self.accounts.get(host) else {
            return true;
        };
        let age = now.saturating_sub(entry.observed_at);
        match entry.login {
            Some(_) => age >= ACCOUNT_TTL_SECS,
            None => age >= FAILED_LOOKUP_TTL_SECS,
        }
    }

    fn record(
        &mut self,
        discussion: &DiscussionRef,
        observation: Option<DiscussionObservation>,
        now: u64,
    ) {
        let key = discussion.node_id();
        // A failed lookup never erases a known observation; it only defers
        // the retry.
        let observation = observation.or_else(|| {
            self.discussions
                .get(&key)
                .and_then(|entry| entry.observation.clone())
        });
        self.discussions.insert(
            key,
            CachedDiscussion {
                observation,
                observed_at: now,
            },
        );
    }

    fn record_account(&mut self, host: &str, login: Option<String>, now: u64) {
        let login = login.or_else(|| self.account(host));
        self.accounts.insert(
            host.to_string(),
            CachedAccount {
                login,
                observed_at: now,
            },
        );
    }

    /// Due discussions of `wanted`: never observed first, then the oldest.
    fn plan(&self, wanted: &BTreeSet<DiscussionRef>, now: u64) -> Vec<DiscussionRef> {
        let mut due: Vec<(u64, &DiscussionRef)> = wanted
            .iter()
            .filter(|discussion| self.is_due(discussion, now))
            .map(|discussion| {
                let seen = self
                    .discussions
                    .get(&discussion.node_id())
                    .map_or(0, |entry| entry.observed_at.saturating_add(1));
                (seen, discussion)
            })
            .collect();
        due.sort();
        due.into_iter()
            .map(|(_, discussion)| discussion.clone())
            .collect()
    }
}

pub fn cache_path(root: &Path) -> PathBuf {
    root.join(CACHE_RELATIVE)
}

/// The project's cache; missing or unreadable is empty.
pub fn load(root: &Path) -> DiscussionStateCache {
    std::fs::read_to_string(cache_path(root))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn store(root: &Path, cache: &DiscussionStateCache) -> Result<()> {
    let path = cache_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(cache)? + "\n")?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// One batched GitHub read: an observation per note of the batch, in order
/// (`None` fails that note), and the authenticated `viewer` login.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GithubDiscussions {
    pub observations: Vec<Option<DiscussionObservation>>,
    pub viewer: Option<String>,
}

/// The forge boundary. [`CliDiscussionReader`] runs `gh` and `glab`; tests
/// substitute a simulated forge.
pub trait DiscussionReader {
    /// One batched GitHub call for `batch` (possibly empty: viewer only).
    fn github(&self, batch: &[DiscussionRef]) -> GithubDiscussions;
    /// One GitLab call for the discussions of `discussion`'s merge request
    /// or issue.
    fn gitlab(&self, discussion: &DiscussionRef) -> Option<DiscussionObservation>;
    /// The account `glab` is authenticated as on `host`.
    fn gitlab_user(&self, host: &str) -> Option<String>;
}

/// The real reader: `gh api graphql` and `glab api`.
#[derive(Debug, Clone)]
pub struct CliDiscussionReader {
    pub gh: OsString,
    pub glab: OsString,
}

impl CliDiscussionReader {
    /// `gh` and `glab`, or the programs `AGENT_DOC_GH` / [`GLAB_ENV`] name.
    pub fn from_env() -> Self {
        Self {
            gh: std::env::var_os(upstream_state::GH_ENV).unwrap_or_else(|| "gh".into()),
            glab: std::env::var_os(GLAB_ENV).unwrap_or_else(|| "glab".into()),
        }
    }
}

impl DiscussionReader for CliDiscussionReader {
    fn github(&self, batch: &[DiscussionRef]) -> GithubDiscussions {
        let query = format!("query={}", github_discussion_query(batch));
        match upstream_state::run_gh(&self.gh, &["api", "graphql", "-f", &query]) {
            Some(stdout) => parse_github_discussions(batch, &stdout),
            None => GithubDiscussions {
                observations: vec![None; batch.len()],
                viewer: None,
            },
        }
    }

    fn gitlab(&self, discussion: &DiscussionRef) -> Option<DiscussionObservation> {
        let path = gitlab_discussions_path(discussion);
        let stdout = upstream_state::run_gh(
            &self.glab,
            &["api", "--hostname", &discussion.host, "--paginate", &path],
        )?;
        parse_gitlab_discussions(discussion, &stdout)
    }

    fn gitlab_user(&self, host: &str) -> Option<String> {
        let stdout = upstream_state::run_gh(&self.glab, &["api", "--hostname", host, "user"])?;
        parse_gitlab_user(&stdout)
    }
}

const GITHUB_NOTE_FIELDS: &str = "fullDatabaseId author{login} url body";

/// The GraphQL query for `batch` and the viewer: one aliased `repository` per
/// repository (`r<i>`) and one aliased field per note (`a<j>`, `j` its index
/// in `batch`). A review comment reads its pull request's review threads; a
/// conversation comment reads the last 100 conversation comments.
pub fn github_discussion_query(batch: &[DiscussionRef]) -> String {
    let mut repos: Vec<(&str, Vec<usize>)> = Vec::new();
    for (index, discussion) in batch.iter().enumerate() {
        match repos
            .iter_mut()
            .find(|(project, _)| *project == discussion.project)
        {
            Some((_, indexes)) => indexes.push(index),
            None => repos.push((discussion.project.as_str(), vec![index])),
        }
    }
    let mut query = String::from("query{viewer{login}");
    for (repo_index, (project, indexes)) in repos.iter().enumerate() {
        let (owner, repo) = project.split_once('/').unwrap_or((project, ""));
        query.push_str(&format!(
            "r{repo_index}:repository(owner:{},name:{}){{",
            graphql_string(owner),
            graphql_string(repo)
        ));
        for &index in indexes {
            let discussion = &batch[index];
            let number = discussion.number;
            match discussion.kind {
                DiscussionNoteKind::ReviewComment => query.push_str(&format!(
                    "a{index}:pullRequest(number:{number}){{reviewThreads(first:100){{nodes{{isResolved comments(first:100){{nodes{{{GITHUB_NOTE_FIELDS}}}}}}}}}}}"
                )),
                _ => query.push_str(&format!(
                    "a{index}:issueOrPullRequest(number:{number}){{...on Issue{{comments(last:100){{nodes{{{GITHUB_NOTE_FIELDS}}}}}}}...on PullRequest{{comments(last:100){{nodes{{{GITHUB_NOTE_FIELDS}}}}}}}}}"
                )),
            }
        }
        query.push('}');
    }
    query.push('}');
    query
}

fn graphql_string(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

fn json_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    match value? {
        serde_json::Value::String(text) => text.parse().ok(),
        serde_json::Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

fn github_note(node: &serde_json::Value) -> Option<DiscussionNote> {
    let id = json_u64(
        node.get("fullDatabaseId")
            .or_else(|| node.get("databaseId")),
    )?;
    let author = node
        .get("author")
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("ghost")
        .to_ascii_lowercase();
    Some(DiscussionNote {
        id,
        author,
        url: node
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        mentions: node
            .get("body")
            .and_then(serde_json::Value::as_str)
            .map(note_mentions)
            .unwrap_or_default(),
    })
}

fn nodes(value: Option<&serde_json::Value>) -> Vec<&serde_json::Value> {
    value
        .and_then(|value| value.get("nodes"))
        .and_then(serde_json::Value::as_array)
        .map(|nodes| nodes.iter().collect())
        .unwrap_or_default()
}

fn newer_than(notes: Vec<DiscussionNote>, cited: u64) -> Vec<DiscussionNote> {
    let mut newer: Vec<DiscussionNote> = notes.into_iter().filter(|note| note.id > cited).collect();
    newer.sort_by_key(|note| note.id);
    let skip = newer.len().saturating_sub(NEWER_NOTES_KEPT);
    newer.split_off(skip)
}

/// The observations [`github_discussion_query`] returned for `batch`, in
/// order, and the viewer. A review comment whose thread is not among the
/// first 100 threads, a missing or forbidden repository, and a response with
/// no `data` fail that note only.
pub fn parse_github_discussions(batch: &[DiscussionRef], text: &str) -> GithubDiscussions {
    let failed = || GithubDiscussions {
        observations: vec![None; batch.len()],
        viewer: None,
    };
    let Ok(body) = serde_json::from_str::<serde_json::Value>(text) else {
        return failed();
    };
    let Some(data) = body.get("data").and_then(serde_json::Value::as_object) else {
        return failed();
    };
    let viewer = data
        .get("viewer")
        .and_then(|viewer| viewer.get("login"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_ascii_lowercase);
    let mut fields: BTreeMap<&str, &serde_json::Value> = BTreeMap::new();
    for (key, repo) in data {
        if key == "viewer" {
            continue;
        }
        if let Some(repo) = repo.as_object() {
            for (alias, field) in repo {
                fields.insert(alias.as_str(), field);
            }
        }
    }
    let observations = batch
        .iter()
        .enumerate()
        .map(|(index, discussion)| {
            let field = fields.get(format!("a{index}").as_str())?;
            if field.is_null() {
                return None;
            }
            match discussion.kind {
                DiscussionNoteKind::ReviewComment => nodes(field.get("reviewThreads"))
                    .into_iter()
                    .find_map(|thread| {
                        let notes: Vec<DiscussionNote> = nodes(thread.get("comments"))
                            .into_iter()
                            .filter_map(github_note)
                            .collect();
                        notes
                            .iter()
                            .any(|note| note.id == discussion.note_id)
                            .then(|| DiscussionObservation {
                                resolved: thread
                                    .get("isResolved")
                                    .and_then(serde_json::Value::as_bool),
                                newer: newer_than(notes, discussion.note_id),
                            })
                    }),
                _ => {
                    let comments = field.get("comments")?;
                    let notes = nodes(Some(comments))
                        .into_iter()
                        .filter_map(github_note)
                        .collect();
                    Some(DiscussionObservation {
                        resolved: None,
                        newer: newer_than(notes, discussion.note_id),
                    })
                }
            }
        })
        .collect();
    GithubDiscussions {
        observations,
        viewer,
    }
}

/// The REST path of the discussions of `discussion`'s merge request or issue
/// (the project path URL-encoded, as GitLab requires).
pub fn gitlab_discussions_path(discussion: &DiscussionRef) -> String {
    let encoded: String = discussion
        .project
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    let target = match discussion.target {
        DiscussionTarget::Change => "merge_requests",
        DiscussionTarget::Issue => "issues",
    };
    format!(
        "projects/{encoded}/{target}/{}/discussions?per_page=100",
        discussion.number
    )
}

/// The discussion that holds `discussion`'s note, from `glab api --paginate`
/// output (one JSON array per page, concatenated). System notes are skipped.
/// The discussion is resolvable when any of its notes is, and resolved when
/// every resolvable note is. `None` when the note is not found or the output
/// is not discussions (an error body).
pub fn parse_gitlab_discussions(
    discussion: &DiscussionRef,
    text: &str,
) -> Option<DiscussionObservation> {
    let mut pages = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    let base = discussion.target_url();
    while let Some(Ok(page)) = pages.next() {
        let threads = page.as_array()?;
        for thread in threads {
            let Some(notes) = thread.get("notes").and_then(serde_json::Value::as_array) else {
                continue;
            };
            if !notes
                .iter()
                .any(|note| json_u64(note.get("id")) == Some(discussion.note_id))
            {
                continue;
            }
            let human: Vec<&serde_json::Value> = notes
                .iter()
                .filter(|note| {
                    note.get("system").and_then(serde_json::Value::as_bool) != Some(true)
                })
                .collect();
            let resolvable: Vec<&&serde_json::Value> = human
                .iter()
                .filter(|note| {
                    note.get("resolvable").and_then(serde_json::Value::as_bool) == Some(true)
                })
                .collect();
            let resolved = (!resolvable.is_empty()).then(|| {
                resolvable.iter().all(|note| {
                    note.get("resolved").and_then(serde_json::Value::as_bool) == Some(true)
                })
            });
            let notes = human
                .iter()
                .filter_map(|note| {
                    let id = json_u64(note.get("id"))?;
                    Some(DiscussionNote {
                        id,
                        author: note
                            .get("author")
                            .and_then(|author| author.get("username"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("ghost")
                            .to_ascii_lowercase(),
                        url: Some(format!("{base}#note_{id}")),
                        mentions: note
                            .get("body")
                            .and_then(serde_json::Value::as_str)
                            .map(note_mentions)
                            .unwrap_or_default(),
                    })
                })
                .collect();
            return Some(DiscussionObservation {
                resolved,
                newer: newer_than(notes, discussion.note_id),
            });
        }
    }
    None
}

/// `username` of a `glab api user` body.
pub fn parse_gitlab_user(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .get("username")?
        .as_str()
        .map(str::to_ascii_lowercase)
}

/// What one refresh did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscussionRefreshReport {
    pub wanted: usize,
    pub observed: usize,
    pub failed: usize,
    /// Due but left for a later pass (call cap or wall budget).
    pub deferred: usize,
    /// Forge calls the pass ran (account lookups included).
    pub calls: usize,
}

/// `[operator_accounts]` of the project containing `file`, keyed by
/// lowercase host, logins lowercase.
pub fn configured_operator_accounts(file: &Path) -> BTreeMap<String, String> {
    agent_doc_project_config_io::load_project_for_doc(file)
        .operator_accounts
        .into_iter()
        .map(|(host, login)| {
            (
                host.trim().to_ascii_lowercase(),
                login.trim().trim_start_matches('@').to_ascii_lowercase(),
            )
        })
        .filter(|(host, login)| !host.is_empty() && !login.is_empty())
        .collect()
}

/// Refresh the due discussions of `watches`, and the forge accounts the
/// config does not name, with `reader`. The cache is re-read before the write
/// so a concurrent pass for another document keeps its observations.
pub fn refresh_discussions(
    root: &Path,
    watches: &BTreeSet<DiscussionRef>,
    configured: &BTreeMap<String, String>,
    now: u64,
    reader: &dyn DiscussionReader,
) -> Result<DiscussionRefreshReport> {
    let cache = load(root);
    let mut report = DiscussionRefreshReport {
        wanted: watches.len(),
        ..DiscussionRefreshReport::default()
    };
    let started = Instant::now();
    let mut results: Vec<(DiscussionRef, Option<DiscussionObservation>)> = Vec::new();
    let mut accounts: Vec<(String, Option<String>)> = Vec::new();
    let planned = cache.plan(watches, now);
    let (github_due, gitlab_due): (Vec<DiscussionRef>, Vec<DiscussionRef>) = planned
        .into_iter()
        .partition(|discussion| discussion.forge == DiscussionForge::Github);

    let github_batch: Vec<DiscussionRef> = github_due
        .iter()
        .take(GITHUB_NOTES_PER_CALL)
        .cloned()
        .collect();
    report.deferred += github_due.len() - github_batch.len();
    let needs_viewer = watches
        .iter()
        .any(|discussion| discussion.forge == DiscussionForge::Github)
        && !configured.contains_key(GITHUB_HOST)
        && cache.account_due(GITHUB_HOST, now);
    if !github_batch.is_empty() || needs_viewer {
        report.calls += 1;
        let read = reader.github(&github_batch);
        for (index, discussion) in github_batch.iter().enumerate() {
            results.push((
                discussion.clone(),
                read.observations.get(index).cloned().flatten(),
            ));
        }
        if needs_viewer || read.viewer.is_some() {
            accounts.push((GITHUB_HOST.to_string(), read.viewer));
        }
    }

    let mut gitlab_calls = 0usize;
    let mut may_call = |report: &mut DiscussionRefreshReport| {
        if gitlab_calls >= GITLAB_CALLS_PER_PASS || started.elapsed() >= PASS_BUDGET {
            return false;
        }
        gitlab_calls += 1;
        report.calls += 1;
        true
    };
    let gitlab_hosts: BTreeSet<&str> = watches
        .iter()
        .filter(|discussion| discussion.forge == DiscussionForge::Gitlab)
        .map(|discussion| discussion.host.as_str())
        .collect();
    for host in gitlab_hosts {
        if configured.contains_key(host) || !cache.account_due(host, now) {
            continue;
        }
        if may_call(&mut report) {
            accounts.push((host.to_string(), reader.gitlab_user(host)));
        }
    }
    for discussion in gitlab_due {
        if may_call(&mut report) {
            let observation = reader.gitlab(&discussion);
            results.push((discussion, observation));
        } else {
            report.deferred += 1;
        }
    }

    for (_, observation) in &results {
        if observation.is_some() {
            report.observed += 1;
        } else {
            report.failed += 1;
        }
    }
    if !results.is_empty() || !accounts.is_empty() {
        let mut cache = load(root);
        for (discussion, observation) in results {
            cache.record(&discussion, observation, now);
        }
        for (host, login) in accounts {
            cache.record_account(&host, login, now);
        }
        store(root, &cache)?;
    }
    Ok(report)
}

/// The deferred admission reconcile's discussion pass (`#thirdpartypoll`).
/// Logged as `third_party_discussion_poll` when it edits the document and
/// `third_party_discussion_observation` when it looked anything up.
pub fn run_discussion_poll_on_admitted_cut(
    file: &Path,
    content: &str,
    fence: &dyn crate::PendingMaintenanceEffectFence,
) -> Result<Option<String>> {
    settle_discussion_rows(
        file,
        content,
        Some(fence),
        &CliDiscussionReader::from_env(),
        upstream_state::now_secs(),
        !upstream_state::disabled(),
    )
}

pub(crate) fn settle_discussion_rows(
    file: &Path,
    content: &str,
    fence: Option<&dyn crate::PendingMaintenanceEffectFence>,
    reader: &dyn DiscussionReader,
    now: u64,
    observe: bool,
) -> Result<Option<String>> {
    const NOTE_FRAGMENTS: &[&str] = &[
        "#discussion_r",
        "#issuecomment-",
        "#note_",
        "files#r",
        "changes#r",
    ];
    if !content.contains("[operator-verify]")
        || !NOTE_FRAGMENTS
            .iter()
            .any(|fragment| content.contains(fragment))
    {
        return Ok(None);
    }
    let watches = match discussion_poll_watches(content) {
        Ok(watches) => watches,
        Err(err) => {
            eprintln!(
                "[preflight] third-party discussion: not applied (queue unreadable): {err:#}"
            );
            return Ok(None);
        }
    };
    if watches.is_empty() {
        return Ok(None);
    }
    let Some(root) = agent_doc_project_root_io::project_root_containing(file) else {
        return Ok(None);
    };
    let configured = configured_operator_accounts(file);
    if observe {
        match refresh_discussions(&root, &watches, &configured, now, reader) {
            Ok(report) if report.calls > 0 => agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "third_party_discussion_observation file={} wanted={} observed={} failed={} deferred={} calls={} (#thirdpartypoll)",
                    file.display(),
                    report.wanted,
                    report.observed,
                    report.failed,
                    report.deferred,
                    report.calls,
                ),
            ),
            Ok(_) => {}
            Err(err) => {
                eprintln!("[preflight] third-party discussion: lookup not recorded: {err:#}");
            }
        }
    }
    let cache = load(&root);
    let operator = |discussion: &DiscussionRef| {
        configured
            .get(&discussion.host)
            .cloned()
            .or_else(|| cache.account(&discussion.host))
    };
    let Some(DiscussionPoll {
        content: next,
        flipped,
        struck,
    }) = reevaluate_discussion_rows(
        content,
        &|discussion| cache.observation(discussion),
        &operator,
    )?
    else {
        return Ok(None);
    };
    if let Some(fence) = fence {
        fence.check(file)?;
    }
    let admitted = fence.map(|_| agent_doc_hash::content_hash(content));
    let persisted = super::persist_queue_maintenance_doc_with_admitted_authority(
        file,
        &next,
        content,
        Some(&root),
        "preflight_third_party_discussion",
        admitted.as_deref(),
        fence,
        None,
    )?;
    eprintln!(
        "[preflight] third-party discussion: handed {flipped} row{} to an agent, struck {struck} (#thirdpartypoll)",
        if flipped == 1 { "" } else { "s" }
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "third_party_discussion_poll file={} flipped={flipped} struck={struck} watched={} (#thirdpartypoll)",
            file.display(),
            watches.len(),
        ),
    );
    Ok(Some(persisted))
}

#[cfg(test)]
#[path = "discussion_poll_tests.rs"]
mod tests;
