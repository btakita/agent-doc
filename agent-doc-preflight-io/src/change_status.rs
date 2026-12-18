//! Status markers on pull-request queue trees (`#prstatusmarker`), the I/O
//! half of [`agent_doc_answer_ledger::graph::merge_change_status_markers`].
//!
//! - **Source**: the `change_status` map of the upstream observation cache
//!   (`.agent-doc/state/github-upstream-state.json`, `crate::upstream_state`),
//!   one [`ChangeObservation`] (lifecycle, draft, review decision,
//!   unresolved threads, whether the head moved past a changes-requested
//!   review, head branch, title) per change request, keyed by the GitHub node id
//!   (`github:<owner>/<repo>/pull/<n>`) or [`GitlabMergeRequest::node_id`].
//!   A terminal observation is never refreshed, an open one after
//!   [`OPEN_TTL_SECS`], a failed lookup after [`FAILED_LOOKUP_TTL_SECS`]; a
//!   failed lookup never erases a known observation.
//! - **Effect (lookup)**: [`refresh_change_status`], a step of the existing
//!   observer passes (the admission reconcile's `upstream_observation` and
//!   the controller's scheduled refresh), never a separate poller. Its watch
//!   set is the unclaimed pull-request queue trees with children; a GitHub
//!   pull request the upstream cache already knows is terminal is not looked
//!   up. Per pass: at most [`GITHUB_CALLS_PER_PASS`] batched `gh api graphql`
//!   call of up to [`GITHUB_REQUESTS_PER_CALL`] pull requests, and at most
//!   [`GITLAB_REQUESTS_PER_PASS`] merge requests (two `glab api` calls each:
//!   the merge request, then its approvals), each call bounded by the
//!   upstream reader's timeout, none started after [`PASS_BUDGET`].
//!   `AGENT_DOC_UPSTREAM_OBSERVATION=off` disables it; `AGENT_DOC_GH` and
//!   `AGENT_DOC_GLAB` name the programs.
//! - **Effect (write)**: the marker is written by the blocker-settlement
//!   writer (`crate::blocker_settlement`), from the cache alone, through the
//!   same authority as the settlement markers. A request with no observation
//!   leaves its row unchanged. [`DISABLE_ENV`] `=off` turns the marker off.
//!
//! Platform mapping (see SPEC.md `#prstatusmarker` for the status table):
//!
//! | input | GitHub (`pullRequest`) | GitLab (REST) |
//! |---|---|---|
//! | lifecycle | `state` `OPEN`/`MERGED`/`CLOSED` | `state` `opened`/`locked` = open, `merged`, `closed` |
//! | draft | `isDraft` | `draft` (or `work_in_progress`) |
//! | decision | `reviewDecision`; when null, `latestOpinionatedReviews`: any `CHANGES_REQUESTED`, else any `APPROVED` | `detailed_merge_status` `requested_changes`; else approvals `approvals_left > 0` = review required; else `approved_by` non-empty = approved |
//! | unresolved threads | any `reviewThreads` node with `isResolved: false` (first 100) | `blocking_discussions_resolved: false` |
//! | head moved | `headRefOid` differs from every `latestOpinionatedReviews` `CHANGES_REQUESTED` `commit.oid` | not in the merge-request or approvals payload, so the flag stays unset |
//! | head branch | `headRefName` | `source_branch` |
//! | title | `title` | `title` |

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_doc_answer_ledger::graph::{
    ChangeLifecycle, ChangeMarkerFacts, ChangeObservation, ChangeRequest, ChangeStatus,
    GithubUpstream, GitlabMergeRequest, ReviewDecision, change_status_watches,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::upstream_state::{
    FAILED_LOOKUP_TTL_SECS, GH_ENV, OPEN_TTL_SECS, PASS_BUDGET, UpstreamStateCache, load, run_gh,
    store,
};

/// `off` stops the status markers being written (lookups still run).
pub const DISABLE_ENV: &str = "AGENT_DOC_PR_STATUS_MARKERS";
/// Batched `gh api graphql` calls one pass may run.
pub const GITHUB_CALLS_PER_PASS: usize = 1;
/// Pull requests one batched GitHub call reads.
pub const GITHUB_REQUESTS_PER_CALL: usize = 25;
/// Merge requests one pass may read (two `glab api` calls each).
pub const GITLAB_REQUESTS_PER_PASS: usize = 4;
/// Review threads one pull-request lookup reads.
pub const REVIEW_THREADS_PER_LOOKUP: usize = 100;

/// A batched GitHub lookup: one observation per pull request, in order.
pub type GithubStatusLookup<'a> = dyn Fn(&[GithubUpstream]) -> Vec<Option<ChangeObservation>> + 'a;
/// A single merge-request lookup; `None` is a failed lookup.
pub type GitlabStatusLookup<'a> = dyn Fn(&GitlabMergeRequest) -> Option<ChangeObservation> + 'a;

/// One cached status observation. `observation: None` is a failed lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedChangeObservation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ChangeObservation>,
    pub observed_at: u64,
    /// Branch spelling an earlier observation wrote, kept so a later marker
    /// pass can rewrite that child. Dropped when it equals the current branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_branch: Option<String>,
    /// Title an earlier observation wrote, kept so a later marker pass can
    /// rewrite that child. Dropped when it equals the current title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_title: Option<String>,
}

/// Whether the status markers are turned off.
pub fn markers_disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

fn request_key(request: &ChangeRequest) -> String {
    match request {
        ChangeRequest::Github(upstream) => upstream.node_id(),
        ChangeRequest::Gitlab(request) => request.node_id(),
    }
}

impl UpstreamStateCache {
    /// The last successful status observation of `request`.
    pub fn change_observation(&self, request: &ChangeRequest) -> Option<ChangeObservation> {
        self.change_status
            .get(&request_key(request))
            .and_then(|entry| entry.observation.clone())
    }

    /// The status the marker of `request` shows: a terminal lifecycle from
    /// either the upstream observer or the status lookup wins, else the
    /// status lookup's observation; `None` when neither knows.
    pub fn change_status_of(&self, request: &ChangeRequest) -> Option<ChangeStatus> {
        let observed = self.change_observation(request).map(|found| found.status());
        if let ChangeRequest::Github(upstream) = request {
            match self.state_of(upstream) {
                Some(agent_doc_answer_ledger::graph::UpstreamState::Merged) => {
                    return Some(ChangeStatus::Merged);
                }
                Some(agent_doc_answer_ledger::graph::UpstreamState::Closed) => {
                    return observed
                        .filter(|status| *status == ChangeStatus::Merged)
                        .or(Some(ChangeStatus::Closed));
                }
                _ => {}
            }
        }
        observed
    }

    /// Whether `request` is known terminal, so no lookup is needed.
    fn change_terminal(&self, request: &ChangeRequest) -> bool {
        self.change_status_of(request)
            .is_some_and(ChangeStatus::is_terminal)
    }

    /// When `request` is due: `0` when never looked up, `None` when terminal.
    fn change_due_at(&self, request: &ChangeRequest) -> Option<u64> {
        if self.change_terminal(request) {
            return None;
        }
        match self.change_status.get(&request_key(request)) {
            None => Some(0),
            Some(entry) => match entry.observation {
                Some(_) => Some(entry.observed_at.saturating_add(OPEN_TTL_SECS)),
                None => Some(entry.observed_at.saturating_add(FAILED_LOOKUP_TTL_SECS)),
            },
        }
    }

    /// When the earliest request of `wanted` becomes due.
    pub fn change_next_due(&self, wanted: &BTreeSet<ChangeRequest>) -> Option<u64> {
        wanted
            .iter()
            .filter_map(|request| self.change_due_at(request))
            .min()
    }

    /// The due requests of `wanted`, never-observed first, then oldest.
    pub fn plan_change_refresh(
        &self,
        wanted: &BTreeSet<ChangeRequest>,
        now: u64,
    ) -> Vec<ChangeRequest> {
        let mut due: Vec<(u64, &ChangeRequest)> = wanted
            .iter()
            .filter_map(|request| Some((self.change_due_at(request)?, request)))
            .filter(|(due_at, _)| *due_at <= now)
            .collect();
        due.sort();
        due.into_iter()
            .map(|(_, request)| request.clone())
            .collect()
    }

    pub(crate) fn record_change(
        &mut self,
        request: &ChangeRequest,
        observation: Option<ChangeObservation>,
        now: u64,
    ) {
        let key = request_key(request);
        let (old_branch, old_previous, old_title, old_previous_title, kept) = {
            let prior = self.change_status.get(&key);
            (
                prior
                    .and_then(|entry| entry.observation.as_ref())
                    .and_then(|found| found.branch.clone()),
                prior.and_then(|entry| entry.previous_branch.clone()),
                prior
                    .and_then(|entry| entry.observation.as_ref())
                    .and_then(|found| found.title.clone()),
                prior.and_then(|entry| entry.previous_title.clone()),
                prior.and_then(|entry| entry.observation.clone()),
            )
        };
        // A failed lookup never erases a known observation; it only defers
        // the retry.
        let observation = observation.or(kept);
        let new_branch = observation.as_ref().and_then(|found| found.branch.clone());
        let previous_branch = remember_previous(&new_branch, old_branch, old_previous);
        let new_title = observation.as_ref().and_then(|found| found.title.clone());
        let previous_title = remember_previous(&new_title, old_title, old_previous_title);
        self.change_status.insert(
            key,
            CachedChangeObservation {
                observation,
                observed_at: now,
                previous_branch,
                previous_title,
            },
        );
    }
}

/// The change requests the pull-request queue trees of `documents` name.
pub fn change_status_wanted(documents: &[(PathBuf, String)]) -> BTreeSet<ChangeRequest> {
    documents
        .iter()
        .flat_map(|(_, content)| change_status_watches(content))
        .collect()
}

/// What one status pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeStatusReport {
    pub wanted: usize,
    pub observed: Vec<(ChangeRequest, ChangeStatus)>,
    pub failed: Vec<ChangeRequest>,
    /// Due but left for a later pass (call cap or wall budget).
    pub deferred: usize,
    /// GitHub batched calls plus GitLab merge requests read.
    pub calls: usize,
    /// When the next wanted request becomes due.
    pub next_due: Option<u64>,
}

/// The per-pass limits of [`refresh_change_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeStatusLimits {
    pub github_calls: usize,
    pub github_per_call: usize,
    pub gitlab_requests: usize,
    pub budget: Duration,
}

impl Default for ChangeStatusLimits {
    fn default() -> Self {
        Self {
            github_calls: GITHUB_CALLS_PER_PASS,
            github_per_call: GITHUB_REQUESTS_PER_CALL,
            gitlab_requests: GITLAB_REQUESTS_PER_PASS,
            budget: PASS_BUDGET,
        }
    }
}

/// Look up the due requests of `wanted` within `limits` and record them in
/// the project cache (re-read before the write). With `prune`, entries no
/// wanted request names are dropped (only a project-wide pass knows that).
/// Never writes a document.
pub fn refresh_change_status(
    root: &Path,
    wanted: &BTreeSet<ChangeRequest>,
    now: u64,
    limits: ChangeStatusLimits,
    prune: bool,
    github: &GithubStatusLookup<'_>,
    gitlab: &GitlabStatusLookup<'_>,
) -> Result<ChangeStatusReport> {
    let cache = load(root);
    let planned = cache.plan_change_refresh(wanted, now);
    let mut report = ChangeStatusReport {
        wanted: wanted.len(),
        ..ChangeStatusReport::default()
    };
    let started = Instant::now();
    let mut results: Vec<(ChangeRequest, Option<ChangeObservation>)> = Vec::new();
    let pulls: Vec<GithubUpstream> = planned
        .iter()
        .filter_map(|request| match request {
            ChangeRequest::Github(upstream) => Some(upstream.clone()),
            ChangeRequest::Gitlab(_) => None,
        })
        .collect();
    let mut github_calls = 0;
    for batch in pulls.chunks(limits.github_per_call.max(1)) {
        if github_calls >= limits.github_calls || started.elapsed() >= limits.budget {
            report.deferred += batch.len();
            continue;
        }
        github_calls += 1;
        let observations = github(batch);
        for (index, upstream) in batch.iter().enumerate() {
            let observation = observations.get(index).cloned().flatten();
            results.push((ChangeRequest::Github(upstream.clone()), observation));
        }
    }
    let mut gitlab_reads = 0;
    for request in planned.iter().filter_map(|request| match request {
        ChangeRequest::Gitlab(request) => Some(request),
        ChangeRequest::Github(_) => None,
    }) {
        if gitlab_reads >= limits.gitlab_requests || started.elapsed() >= limits.budget {
            report.deferred += 1;
            continue;
        }
        gitlab_reads += 1;
        results.push((ChangeRequest::Gitlab(request.clone()), gitlab(request)));
    }
    report.calls = github_calls + gitlab_reads;
    for (request, observation) in &results {
        match observation {
            Some(found) => report.observed.push((request.clone(), found.status())),
            None => report.failed.push(request.clone()),
        }
    }
    let keys: BTreeSet<String> = wanted.iter().map(request_key).collect();
    let stale = prune && cache.change_status.keys().any(|key| !keys.contains(key));
    let mut cache = cache;
    if !results.is_empty() || stale {
        cache = load(root);
        for (request, observation) in results {
            cache.record_change(&request, observation, now);
        }
        if prune {
            cache.change_status.retain(|key, _| keys.contains(key));
        }
        store(root, &cache)?;
    }
    report.next_due = cache.change_next_due(wanted);
    Ok(report)
}

fn graphql_string(text: &str) -> String {
    // A JSON string literal is a valid GraphQL string literal.
    serde_json::Value::String(text.to_string()).to_string()
}

/// The GraphQL query that reads every pull request of `batch` in one call:
/// one aliased `repository` per pull request (`p<i>`).
pub fn github_status_query(batch: &[GithubUpstream]) -> String {
    let mut query = String::from("query{");
    for (index, upstream) in batch.iter().enumerate() {
        query.push_str(&format!(
            "p{index}:repository(owner:{},name:{}){{pullRequest(number:{}){{state isDraft headRefName headRefOid title reviewDecision latestOpinionatedReviews(first:20){{nodes{{state commit{{oid}}}}}} reviewThreads(first:{REVIEW_THREADS_PER_LOOKUP}){{nodes{{isResolved}}}}}}}}",
            graphql_string(&upstream.owner),
            graphql_string(&upstream.repo),
            upstream.number,
        ));
    }
    query.push('}');
    query
}

/// The observations [`github_status_query`] returned for `batch`, in order.
/// A pull request that is `null` under its alias (missing, forbidden) fails
/// only itself.
pub fn parse_github_status_response(
    batch: &[GithubUpstream],
    text: &str,
) -> Vec<Option<ChangeObservation>> {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(text) else {
        return vec![None; batch.len()];
    };
    let Some(data) = body.get("data").and_then(serde_json::Value::as_object) else {
        return vec![None; batch.len()];
    };
    (0..batch.len())
        .map(|index| parse_github_pull(data.get(&format!("p{index}"))?.get("pullRequest")?))
        .collect()
}

fn parse_github_pull(pull: &serde_json::Value) -> Option<ChangeObservation> {
    let lifecycle = match pull.get("state")?.as_str()? {
        "OPEN" => ChangeLifecycle::Open,
        "MERGED" => ChangeLifecycle::Merged,
        "CLOSED" => ChangeLifecycle::Closed,
        _ => return None,
    };
    let draft = pull
        .get("isDraft")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let decision = match pull
        .get("reviewDecision")
        .and_then(serde_json::Value::as_str)
    {
        Some("APPROVED") => Some(ReviewDecision::Approved),
        Some("CHANGES_REQUESTED") => Some(ReviewDecision::ChangesRequested),
        Some("REVIEW_REQUIRED") => Some(ReviewDecision::ReviewRequired),
        _ => {
            // No required review (no branch protection): the latest
            // approving or change-requesting review of each reviewer.
            let states: Vec<&str> = pull
                .get("latestOpinionatedReviews")
                .and_then(|reviews| reviews.get("nodes"))
                .and_then(serde_json::Value::as_array)
                .map(|nodes| {
                    nodes
                        .iter()
                        .filter_map(|node| node.get("state")?.as_str())
                        .collect()
                })
                .unwrap_or_default();
            if states.contains(&"CHANGES_REQUESTED") {
                Some(ReviewDecision::ChangesRequested)
            } else if states.contains(&"APPROVED") {
                Some(ReviewDecision::Approved)
            } else {
                None
            }
        }
    };
    let unresolved_threads = pull
        .get("reviewThreads")
        .and_then(|threads| threads.get("nodes"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node.get("isResolved").and_then(serde_json::Value::as_bool) == Some(false)
            })
        });
    Some(ChangeObservation {
        lifecycle,
        draft,
        decision,
        unresolved_threads,
        head_moved_since_changes_requested: head_moved_since_changes_requested(pull),
        branch: branch_name(pull.get("headRefName")),
        title: observed_title(pull.get("title")),
    })
}

/// True when later commits exist past every current changes-requested review.
///
/// A missing head, or a changes-requested review with no commit, is not
/// evidence: the status stays `changes requested` rather than claiming the
/// review was addressed.
fn head_moved_since_changes_requested(pull: &serde_json::Value) -> bool {
    let Some(head) = pull
        .get("headRefOid")
        .and_then(serde_json::Value::as_str)
        .filter(|head| !head.is_empty())
    else {
        return false;
    };
    let Some(nodes) = pull
        .get("latestOpinionatedReviews")
        .and_then(|reviews| reviews.get("nodes"))
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    let mut saw_changes = false;
    for node in nodes {
        if node.get("state").and_then(serde_json::Value::as_str) != Some("CHANGES_REQUESTED") {
            continue;
        }
        let Some(oid) = node
            .get("commit")
            .and_then(|commit| commit.get("oid"))
            .and_then(serde_json::Value::as_str)
            .filter(|oid| !oid.is_empty())
        else {
            return false;
        };
        if oid == head {
            return false;
        }
        saw_changes = true;
    }
    saw_changes
}

fn branch_name(value: Option<&serde_json::Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty() && !text.contains(['\n', '\r'])).then(|| text.to_string())
}

fn observed_title(value: Option<&serde_json::Value>) -> Option<String> {
    agent_doc_element_queue::change_status::display_title(value?.as_str()?).map(str::to_string)
}

/// The spelling to rewrite in place when `new_value` replaces `old_value`.
fn remember_previous(
    new_value: &Option<String>,
    old_value: Option<String>,
    old_previous: Option<String>,
) -> Option<String> {
    if new_value.is_some() && old_value.is_some() && new_value != &old_value {
        old_value
    } else if old_previous.as_ref() != new_value.as_ref() {
        old_previous
    } else {
        None
    }
}

/// One batched `gh api graphql` call for `batch`. Every pull request fails
/// when `gh` is missing, unauthenticated, times out, or prints no `data`.
pub fn github_change_observations(batch: &[GithubUpstream]) -> Vec<Option<ChangeObservation>> {
    let program = std::env::var_os(GH_ENV).unwrap_or_else(|| "gh".into());
    github_change_observations_with(&program, batch)
}

/// [`github_change_observations`] with an explicit `gh` program.
pub fn github_change_observations_with(
    program: &std::ffi::OsStr,
    batch: &[GithubUpstream],
) -> Vec<Option<ChangeObservation>> {
    if batch.is_empty() {
        return Vec::new();
    }
    let query = format!("query={}", github_status_query(batch));
    match run_gh(program, &["api", "graphql", "-f", &query]) {
        Some(stdout) => parse_github_status_response(batch, &stdout),
        None => vec![None; batch.len()],
    }
}

/// A GitLab merge request (`GET projects/:id/merge_requests/:iid`) plus, for
/// an open one, its approvals (`.../approvals`). `None` when the merge
/// request does not parse, or when an open one's approvals do not.
pub fn parse_gitlab_change(
    merge_request: &str,
    approvals: Option<&str>,
) -> Option<ChangeObservation> {
    let body: serde_json::Value = serde_json::from_str(merge_request).ok()?;
    let lifecycle = match body.get("state")?.as_str()? {
        "opened" | "locked" => ChangeLifecycle::Open,
        "merged" => ChangeLifecycle::Merged,
        "closed" => ChangeLifecycle::Closed,
        _ => return None,
    };
    if lifecycle != ChangeLifecycle::Open {
        let mut observation = ChangeObservation::lifecycle_only(lifecycle);
        observation.branch = branch_name(body.get("source_branch"));
        observation.title = observed_title(body.get("title"));
        return Some(observation);
    }
    let flag = |key: &str| body.get(key).and_then(serde_json::Value::as_bool);
    let draft = flag("draft")
        .or_else(|| flag("work_in_progress"))
        .unwrap_or(false);
    let unresolved_threads = flag("blocking_discussions_resolved") == Some(false);
    let approvals: serde_json::Value = serde_json::from_str(approvals?).ok()?;
    let approvals_left = approvals
        .get("approvals_left")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let approved_by = approvals
        .get("approved_by")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|by| !by.is_empty());
    let decision = if body
        .get("detailed_merge_status")
        .and_then(serde_json::Value::as_str)
        == Some("requested_changes")
    {
        Some(ReviewDecision::ChangesRequested)
    } else if approvals_left > 0 {
        Some(ReviewDecision::ReviewRequired)
    } else if approved_by {
        Some(ReviewDecision::Approved)
    } else {
        None
    };
    Some(ChangeObservation {
        lifecycle,
        draft,
        decision,
        unresolved_threads,
        // The merge request and approvals payloads do not include the commit
        // a change request was made on, so a GitLab request stays
        // `changes requested` until that commit is visible.
        head_moved_since_changes_requested: false,
        branch: branch_name(body.get("source_branch")),
        title: observed_title(body.get("title")),
    })
}

/// Read `request` with `glab api`. `None` when `glab` is missing,
/// unauthenticated, offline, times out, or prints no state.
pub fn gitlab_change_observation(request: &GitlabMergeRequest) -> Option<ChangeObservation> {
    let program =
        std::env::var_os(crate::discussion_poll::GLAB_ENV).unwrap_or_else(|| "glab".into());
    gitlab_change_observation_with(&program, request)
}

/// [`gitlab_change_observation`] with an explicit `glab` program.
pub fn gitlab_change_observation_with(
    program: &std::ffi::OsStr,
    request: &GitlabMergeRequest,
) -> Option<ChangeObservation> {
    let path = request.api_path();
    let merge_request = run_gh(program, &["api", "--hostname", &request.host, &path])?;
    let open = serde_json::from_str::<serde_json::Value>(&merge_request)
        .ok()
        .and_then(|body| {
            body.get("state")
                .and_then(serde_json::Value::as_str)
                .map(|state| matches!(state, "opened" | "locked"))
        })?;
    if !open {
        // Terminal (or unknown): the approvals do not matter.
        return parse_gitlab_change(&merge_request, None);
    }
    let approvals = run_gh(
        program,
        &[
            "api",
            "--hostname",
            &request.host,
            &format!("{path}/approvals"),
        ],
    )?;
    parse_gitlab_change(&merge_request, Some(&approvals))
}

/// The observer step: refresh the change requests `documents` want with
/// `gh` and `glab`, within [`ChangeStatusLimits::default`], and log
/// `change_status_observation` when it looked anything up. `prune` as in
/// [`refresh_change_status`]. `None` when disabled or nothing is wanted.
pub fn run_change_status_refresh(
    root: &Path,
    documents: &[(PathBuf, String)],
    now: u64,
    prune: bool,
) -> Result<Option<ChangeStatusReport>> {
    if crate::upstream_state::disabled() {
        return Ok(None);
    }
    let wanted = change_status_wanted(documents);
    if wanted.is_empty() && !prune {
        return Ok(None);
    }
    let report = refresh_change_status(
        root,
        &wanted,
        now,
        ChangeStatusLimits::default(),
        prune,
        &github_change_observations,
        &gitlab_change_observation,
    )?;
    if report.calls > 0 || report.deferred > 0 {
        agent_doc_ops_log_io::log_op(
            root,
            &format!(
                "change_status_observation root={} wanted={} observed={} failed={} deferred={} calls={} next_due={} (#prstatusmarker)",
                root.display(),
                report.wanted,
                report.observed.len(),
                report.failed.len(),
                report.deferred,
                report.calls,
                report
                    .next_due
                    .map_or_else(|| "never".to_string(), |due| due.to_string()),
            ),
        );
    }
    Ok(Some(report))
}

/// `content` with its status markers set from `cache`, and `url=status` for
/// each marker that changed; `None` when nothing changes or the markers are
/// off.
pub fn status_markers_for(
    cache: &UpstreamStateCache,
    content: &str,
) -> Option<(String, Vec<String>)> {
    if markers_disabled() || !agent_doc_answer_ledger::graph::may_cite_change_request(content) {
        return None;
    }
    let lookup = |request: &ChangeRequest| marker_facts(cache, request);
    let (next, updates) =
        agent_doc_answer_ledger::graph::merge_change_status_markers(content, &lookup)?;
    let urls = updates
        .into_iter()
        .flat_map(|update| {
            let mut urls = Vec::new();
            if update.branch_written.is_none() && update.title_written.is_none() {
                urls.push(format!(
                    "{}={}",
                    update.url,
                    update.state.as_str().replace(' ', "_")
                ));
            }
            if let Some(branch) = update.branch_written {
                urls.push(format!("{}=branch:{branch}", update.url));
            }
            if let Some(title) = update.title_written {
                urls.push(format!("{}=title:{title}", update.url));
            }
            urls
        })
        .collect();
    Some((next, urls))
}

fn marker_facts(cache: &UpstreamStateCache, request: &ChangeRequest) -> ChangeMarkerFacts {
    let entry = cache.change_status.get(&request_key(request));
    ChangeMarkerFacts {
        status: cache.change_status_of(request),
        branch: entry
            .and_then(|entry| entry.observation.as_ref())
            .and_then(|observation| observation.branch.clone()),
        previous_branch: entry.and_then(|entry| entry.previous_branch.clone()),
        title: entry
            .and_then(|entry| entry.observation.as_ref())
            .and_then(|observation| observation.title.clone()),
        previous_title: entry.and_then(|entry| entry.previous_title.clone()),
    }
}

#[cfg(test)]
#[path = "change_status_tests.rs"]
mod tests;
