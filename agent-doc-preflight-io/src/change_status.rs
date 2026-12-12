//! Status markers on pull-request queue trees (`#prstatusmarker`), the I/O
//! half of [`agent_doc_answer_ledger::graph::merge_change_status_markers`].
//!
//! - **Source**: the upstream observation cache
//!   (`.agent-doc/state/github-upstream-state.json`, `crate::upstream_state`).
//!   A GitHub pull request is already watched as a live queue head's
//!   artifact. A GitLab merge request is cached in the same `upstreams` map
//!   under [`GitlabMergeRequest::node_id`] (`gitlab:<host>/<path>/merge_requests/<iid>`),
//!   with the same TTLs: terminal never refreshed, `open` after
//!   [`OPEN_TTL_SECS`], a failed lookup after [`FAILED_LOOKUP_TTL_SECS`].
//! - **Effect (lookup)**: [`refresh_gitlab_status`], a step of the existing
//!   observer passes (the admission reconcile's `upstream_observation` and
//!   the controller's scheduled refresh), never a separate poller: at most
//!   [`GITLAB_CALLS_PER_PASS`] `glab api` calls per pass, each bounded by the
//!   upstream reader's timeout, none started after [`PASS_BUDGET`].
//!   `AGENT_DOC_UPSTREAM_OBSERVATION=off` disables it; `AGENT_DOC_GLAB` names
//!   the program.
//! - **Effect (write)**: the marker is written by the blocker-settlement
//!   writer (`crate::blocker_settlement`), from the cache alone, through the
//!   same authority as the settlement markers. A failed or missing lookup
//!   leaves the row unchanged. [`DISABLE_ENV`] `=off` turns the marker off.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_doc_answer_ledger::graph::{
    ChangeRequest, GitlabMergeRequest, UpstreamState, gitlab_status_watches,
};
use anyhow::Result;

use crate::upstream_state::{
    CachedObservation, FAILED_LOOKUP_TTL_SECS, OPEN_TTL_SECS, PASS_BUDGET, UpstreamStateCache,
    load, run_gh, store,
};

/// `off` stops the status markers being written (lookups still run).
pub const DISABLE_ENV: &str = "AGENT_DOC_PR_STATUS_MARKERS";
/// `glab api` calls one pass may run.
pub const GITLAB_CALLS_PER_PASS: usize = 4;

/// A single merge-request lookup; `None` is a failed lookup.
pub type GitlabLookup<'a> = dyn Fn(&GitlabMergeRequest) -> Option<UpstreamState> + 'a;

/// Whether the status markers are turned off.
pub fn markers_disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

impl UpstreamStateCache {
    /// The last successful observation of a GitLab merge request.
    pub fn gitlab_state(&self, request: &GitlabMergeRequest) -> Option<UpstreamState> {
        self.upstreams
            .get(&request.node_id())
            .and_then(|entry| entry.state)
    }

    /// The last successful observation of `request`.
    pub fn change_state(&self, request: &ChangeRequest) -> Option<UpstreamState> {
        match request {
            ChangeRequest::Github(upstream) => self.state_of(upstream),
            ChangeRequest::Gitlab(request) => self.gitlab_state(request),
        }
    }

    /// When `request` is due: `0` when never looked up, `None` when terminal.
    fn gitlab_due_at(&self, request: &GitlabMergeRequest) -> Option<u64> {
        match self.upstreams.get(&request.node_id()) {
            None => Some(0),
            Some(entry) => match entry.state {
                Some(state) if state.is_terminal() => None,
                Some(_) => Some(entry.observed_at.saturating_add(OPEN_TTL_SECS)),
                None => Some(entry.observed_at.saturating_add(FAILED_LOOKUP_TTL_SECS)),
            },
        }
    }

    /// When the earliest merge request of `wanted` becomes due.
    pub fn gitlab_next_due(&self, wanted: &BTreeSet<GitlabMergeRequest>) -> Option<u64> {
        wanted
            .iter()
            .filter_map(|request| self.gitlab_due_at(request))
            .min()
    }

    /// The due merge requests of `wanted`, never-observed first, then oldest.
    pub fn plan_gitlab_refresh(
        &self,
        wanted: &BTreeSet<GitlabMergeRequest>,
        now: u64,
    ) -> Vec<GitlabMergeRequest> {
        let mut due: Vec<(u64, &GitlabMergeRequest)> = wanted
            .iter()
            .filter_map(|request| Some((self.gitlab_due_at(request)?, request)))
            .filter(|(due_at, _)| *due_at <= now)
            .collect();
        due.sort();
        due.into_iter()
            .map(|(_, request)| request.clone())
            .collect()
    }

    fn record_gitlab(
        &mut self,
        request: &GitlabMergeRequest,
        state: Option<UpstreamState>,
        now: u64,
    ) {
        let key = request.node_id();
        // A failed lookup never erases a known state; it only defers the retry.
        let state = state.or_else(|| self.upstreams.get(&key).and_then(|entry| entry.state));
        self.upstreams.insert(
            key,
            CachedObservation {
                state,
                observed_at: now,
            },
        );
    }
}

/// The GitLab merge requests the pull-request queue trees of `documents`
/// name.
pub fn gitlab_wanted(documents: &[(PathBuf, String)]) -> BTreeSet<GitlabMergeRequest> {
    documents
        .iter()
        .flat_map(|(_, content)| gitlab_status_watches(content))
        .collect()
}

/// What one GitLab status pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitlabStatusReport {
    pub wanted: usize,
    pub observed: Vec<(GitlabMergeRequest, UpstreamState)>,
    pub failed: Vec<GitlabMergeRequest>,
    /// Due but left for a later pass (call cap or wall budget).
    pub deferred: usize,
    pub calls: usize,
    /// When the next wanted merge request becomes due.
    pub next_due: Option<u64>,
}

/// Look up the due merge requests of `wanted` with `lookup`, at most
/// `max_calls` calls, none started after `budget`, and record them in the
/// project cache (re-read before the write). Never writes a document.
pub fn refresh_gitlab_status(
    root: &Path,
    wanted: &BTreeSet<GitlabMergeRequest>,
    now: u64,
    max_calls: usize,
    budget: Duration,
    lookup: &GitlabLookup<'_>,
) -> Result<GitlabStatusReport> {
    let planned = load(root).plan_gitlab_refresh(wanted, now);
    let mut report = GitlabStatusReport {
        wanted: wanted.len(),
        ..GitlabStatusReport::default()
    };
    let started = Instant::now();
    let mut results = Vec::new();
    for request in planned {
        if report.calls >= max_calls || started.elapsed() >= budget {
            report.deferred += 1;
            continue;
        }
        report.calls += 1;
        let state = lookup(&request);
        match state {
            Some(state) => report.observed.push((request.clone(), state)),
            None => report.failed.push(request.clone()),
        }
        results.push((request, state));
    }
    let mut cache = load(root);
    if !results.is_empty() {
        for (request, state) in &results {
            cache.record_gitlab(request, *state, now);
        }
        store(root, &cache)?;
    }
    report.next_due = cache.gitlab_next_due(wanted);
    Ok(report)
}

/// GitLab's merge-request `state` (`opened`, `locked`, `merged`, `closed`).
pub fn parse_gitlab_merge_request_state(text: &str) -> Option<UpstreamState> {
    let body: serde_json::Value = serde_json::from_str(text).ok()?;
    match body.get("state")?.as_str()? {
        "opened" | "locked" => Some(UpstreamState::Open),
        "merged" => Some(UpstreamState::Merged),
        "closed" => Some(UpstreamState::Closed),
        _ => None,
    }
}

/// One `glab api` read of `request`. `None` when `glab` is missing,
/// unauthenticated, offline, times out, or prints no state.
pub fn gitlab_merge_request_state(request: &GitlabMergeRequest) -> Option<UpstreamState> {
    let program =
        std::env::var_os(crate::discussion_poll::GLAB_ENV).unwrap_or_else(|| "glab".into());
    gitlab_merge_request_state_with(&program, request)
}

/// [`gitlab_merge_request_state`] with an explicit `glab` program.
pub fn gitlab_merge_request_state_with(
    program: &std::ffi::OsStr,
    request: &GitlabMergeRequest,
) -> Option<UpstreamState> {
    let stdout = run_gh(
        program,
        &["api", "--hostname", &request.host, &request.api_path()],
    )?;
    parse_gitlab_merge_request_state(&stdout)
}

/// The observer step: refresh the GitLab merge requests `documents` want
/// with `glab`, within this module's call cap and the pass budget, and log
/// `gitlab_status_observation` when it looked anything up. Returns the
/// report (`None` when disabled or nothing is wanted).
pub fn run_gitlab_status_refresh(
    root: &Path,
    documents: &[(PathBuf, String)],
    now: u64,
) -> Result<Option<GitlabStatusReport>> {
    if crate::upstream_state::disabled() {
        return Ok(None);
    }
    let wanted = gitlab_wanted(documents);
    if wanted.is_empty() {
        return Ok(None);
    }
    let report = refresh_gitlab_status(
        root,
        &wanted,
        now,
        GITLAB_CALLS_PER_PASS,
        PASS_BUDGET,
        &gitlab_merge_request_state,
    )?;
    if report.calls > 0 || report.deferred > 0 {
        agent_doc_ops_log_io::log_op(
            root,
            &format!(
                "gitlab_status_observation root={} wanted={} observed={} failed={} deferred={} calls={} next_due={} (#prstatusmarker)",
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

/// `content` with its status markers set from `cache`, and the URLs whose
/// marker changed; `None` when nothing changes or the markers are off.
pub fn status_markers_for(
    cache: &UpstreamStateCache,
    content: &str,
) -> Option<(String, Vec<String>)> {
    if markers_disabled() || !agent_doc_answer_ledger::graph::may_cite_change_request(content) {
        return None;
    }
    let lookup = |request: &ChangeRequest| cache.change_state(request);
    let (next, updates) =
        agent_doc_answer_ledger::graph::merge_change_status_markers(content, &lookup)?;
    let urls = updates
        .into_iter()
        .map(|update| format!("{}={}", update.url, update.state.as_str()))
        .collect();
    Some((next, urls))
}

#[cfg(test)]
#[path = "change_status_tests.rs"]
mod tests;
