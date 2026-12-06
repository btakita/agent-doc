//! Probe observations for typed `until=` conditions (`#untilcondition`).
//!
//! `pr:merged` and `issue:closed` read the pull request and issue states the
//! upstream observer (`crate::upstream_state`) already caches. The other
//! kinds need something else looked up:
//!
//! | condition | probe | observed |
//! |---|---|---|
//! | `issue:comment-after <url> <iso>` | `comments:<owner>/<repo>#<n>` | creation time of the newest conversation comment |
//! | `ci:green <owner>/<repo>@<ref>` | `ci:<owner>/<repo>@<ref>` | the `statusCheckRollup` state and commit of `<ref>` |
//! | `release:asset <owner>/<repo>@<tag> <glob>` | `release:<owner>/<repo>@<tag>` | the release's asset names, or no release |
//!
//! - **Source**: the `conditions` map of the same project cache
//!   (`.agent-doc/state/github-upstream-state.json`), keyed by
//!   [`UntilProbe::key`].
//! - **Effect**: [`refresh_condition_probes`], a step of the controller's
//!   scheduled upstream refresh (`run_scheduled_upstream_refresh`), never a
//!   model turn and never a separate poller. Its watch set is the probes of
//!   the *pending* conditions of every session document, so a met condition
//!   (its marker written) stops being looked up. It shares the refresh's
//!   limits: a probe is due again [`OPEN_TTL_SECS`] after a successful
//!   lookup and [`FAILED_LOOKUP_TTL_SECS`] after a failed one, at most
//!   [`PROBE_CALLS_PER_PASS`] batched `gh api graphql` calls of up to
//!   [`PROBES_PER_CALL`] probes per pass within [`PASS_BUDGET`], and the
//!   [`DISABLE_ENV`] opt-out skips it (the cache is still read).
//! - **Computed**: blocker settlement evaluates each pending condition from
//!   this cache alone ([`probe_lookup`]), so evaluation stays pure.
//!
//! [`OPEN_TTL_SECS`]: crate::upstream_state::OPEN_TTL_SECS
//! [`FAILED_LOOKUP_TTL_SECS`]: crate::upstream_state::FAILED_LOOKUP_TTL_SECS
//! [`PASS_BUDGET`]: crate::upstream_state::PASS_BUDGET
//! [`DISABLE_ENV`]: crate::upstream_state::DISABLE_ENV

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_doc_queue::until_condition::{self, CiState, ProbeObservation, UntilProbe};
use anyhow::Result;

use crate::upstream_state::{
    CachedProbeObservation, FAILED_LOOKUP_TTL_SECS, GH_ENV, OPEN_TTL_SECS, PASS_BUDGET,
    UpstreamStateCache, load, run_gh, store,
};

/// Batched probe calls one pass may run.
pub const PROBE_CALLS_PER_PASS: usize = 2;
/// Probes one batched GraphQL call looks up. Each probe is its own aliased
/// `repository` with a nested connection, so batches are smaller than the
/// upstream observer's.
pub const PROBES_PER_CALL: usize = 25;
/// Release assets one lookup reads.
pub const RELEASE_ASSETS_PER_LOOKUP: usize = 100;

/// A batched probe lookup: one observation per probe of the batch, in order.
/// `None` is a failed lookup of that probe only.
pub type ProbeBatchLookup<'a> = dyn Fn(&[UntilProbe]) -> Vec<Option<ProbeObservation>> + 'a;

impl UpstreamStateCache {
    /// The last successful observation of `probe` and when it was observed.
    pub fn probe_observation(&self, probe: &UntilProbe) -> Option<(ProbeObservation, u64)> {
        let entry = self.conditions.get(&probe.key())?;
        Some((entry.observation.clone()?, entry.observed_at))
    }

    /// When `probe` is due: `0` when never looked up.
    fn probe_due_at(&self, probe: &UntilProbe) -> u64 {
        match self.conditions.get(&probe.key()) {
            None => 0,
            Some(entry) if entry.observation.is_some() => {
                entry.observed_at.saturating_add(OPEN_TTL_SECS)
            }
            Some(entry) => entry.observed_at.saturating_add(FAILED_LOOKUP_TTL_SECS),
        }
    }

    /// When the earliest probe of `wanted` becomes due; `None` when `wanted`
    /// is empty.
    pub fn probe_next_due(&self, wanted: &BTreeSet<UntilProbe>) -> Option<u64> {
        wanted.iter().map(|probe| self.probe_due_at(probe)).min()
    }

    /// The due probes of `wanted`: never-observed first, then the oldest.
    pub fn plan_probe_refresh(&self, wanted: &BTreeSet<UntilProbe>, now: u64) -> Vec<UntilProbe> {
        let mut due: Vec<(u64, &UntilProbe)> = wanted
            .iter()
            .map(|probe| (self.probe_due_at(probe), probe))
            .filter(|(due_at, _)| *due_at <= now)
            .collect();
        due.sort();
        due.into_iter().map(|(_, probe)| probe.clone()).collect()
    }

    fn record_probe(
        &mut self,
        probe: &UntilProbe,
        observation: Option<ProbeObservation>,
        now: u64,
    ) {
        let key = probe.key();
        // A failed lookup never erases a known observation; it only defers
        // the retry.
        let observation = observation.or_else(|| {
            self.conditions
                .get(&key)
                .and_then(|entry| entry.observation.clone())
        });
        self.conditions.insert(
            key,
            CachedProbeObservation {
                observation,
                observed_at: now,
            },
        );
    }
}

/// The probe cache as [`until_condition::ProbeLookup`] reads it.
pub fn probe_lookup(
    cache: &UpstreamStateCache,
) -> impl Fn(&UntilProbe) -> Option<(ProbeObservation, u64)> + '_ {
    move |probe| cache.probe_observation(probe)
}

/// The probes the pending conditions of `documents` want.
pub fn wanted_probes(documents: &[(PathBuf, String)]) -> BTreeSet<UntilProbe> {
    documents
        .iter()
        .flat_map(|(_, content)| until_condition::pending_probes(content))
        .collect()
}

/// What one probe pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeRefreshReport {
    pub wanted: usize,
    pub observed: Vec<UntilProbe>,
    pub failed: Vec<UntilProbe>,
    /// Due but left for a later pass (call cap or wall budget).
    pub deferred: usize,
    pub calls: usize,
    /// When the next wanted probe becomes due; `None` when none is wanted.
    pub next_due: Option<u64>,
}

/// The scheduled refresh's probe step: look up the due probes the pending
/// conditions of `documents` want with `lookup`, within the call cap and
/// wall budget, and record them in the project cache. Probes no pending
/// condition wants any more are dropped from the cache. Never writes a
/// document.
pub fn refresh_condition_probes(
    root: &Path,
    documents: &[(PathBuf, String)],
    now: u64,
    lookup: &ProbeBatchLookup<'_>,
) -> Result<ProbeRefreshReport> {
    let wanted = wanted_probes(documents);
    refresh_probes(
        root,
        &wanted,
        now,
        PROBE_CALLS_PER_PASS,
        PROBES_PER_CALL,
        PASS_BUDGET,
        lookup,
    )
}

/// [`refresh_condition_probes`] over an explicit watch set and limits.
pub fn refresh_probes(
    root: &Path,
    wanted: &BTreeSet<UntilProbe>,
    now: u64,
    max_calls: usize,
    batch_size: usize,
    budget: Duration,
    lookup: &ProbeBatchLookup<'_>,
) -> Result<ProbeRefreshReport> {
    let cache = load(root);
    let planned = cache.plan_probe_refresh(wanted, now);
    let keys: BTreeSet<String> = wanted.iter().map(UntilProbe::key).collect();
    let stale = cache.conditions.keys().any(|key| !keys.contains(key));
    let mut report = ProbeRefreshReport {
        wanted: wanted.len(),
        ..ProbeRefreshReport::default()
    };
    let started = Instant::now();
    let mut results = Vec::new();
    for batch in planned.chunks(batch_size.max(1)) {
        if report.calls >= max_calls || started.elapsed() >= budget {
            report.deferred += batch.len();
            continue;
        }
        report.calls += 1;
        let observations = lookup(batch);
        for (index, probe) in batch.iter().enumerate() {
            let observation = observations.get(index).cloned().flatten();
            if observation.is_some() {
                report.observed.push(probe.clone());
            } else {
                report.failed.push(probe.clone());
            }
            results.push((probe.clone(), observation));
        }
    }
    let mut cache = cache;
    if !results.is_empty() || stale {
        // Re-read so a concurrent pass keeps its observations.
        cache = load(root);
        for (probe, observation) in results {
            cache.record_probe(&probe, observation, now);
        }
        cache.conditions.retain(|key, _| keys.contains(key));
        store(root, &cache)?;
    }
    report.next_due = cache.probe_next_due(wanted);
    Ok(report)
}

/// Log a probe pass that looked anything up as
/// `until_probe_observation_scheduled`.
pub fn log_probe_refresh(root: &Path, report: &ProbeRefreshReport) {
    if report.calls == 0 && report.deferred == 0 {
        return;
    }
    agent_doc_ops_log_io::log_op(
        root,
        &format!(
            "until_probe_observation_scheduled root={} wanted={} observed={} failed={} deferred={} calls={} next_due={} (#untilcondition)",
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

fn graphql_string(text: &str) -> String {
    // A JSON string literal is a valid GraphQL string literal.
    serde_json::Value::String(text.to_string()).to_string()
}

const CI_COMMIT_FIELDS: &str = "...on Commit{oid statusCheckRollup{state}}";

/// The GraphQL query that looks up every probe of `batch` in one call: one
/// aliased `repository` per probe (`p<i>`, `i` its index in `batch`).
pub fn probe_graphql_query(batch: &[UntilProbe]) -> String {
    let mut query = String::from("query{");
    for (index, probe) in batch.iter().enumerate() {
        let (owner, repo) = match probe {
            UntilProbe::IssueComments(issue) => (&issue.owner, &issue.repo),
            UntilProbe::CiStatus { repo, .. } | UntilProbe::ReleaseAssets { repo, .. } => {
                (&repo.owner, &repo.repo)
            }
        };
        query.push_str(&format!(
            "p{index}:repository(owner:{},name:{}){{",
            graphql_string(owner),
            graphql_string(repo)
        ));
        match probe {
            UntilProbe::IssueComments(issue) => query.push_str(&format!(
                "issueOrPullRequest(number:{}){{...on Issue{{comments(last:1){{nodes{{createdAt}}}}}}...on PullRequest{{comments(last:1){{nodes{{createdAt}}}}}}}}",
                issue.number
            )),
            UntilProbe::CiStatus { git_ref, .. } => query.push_str(&format!(
                "object(expression:{}){{{CI_COMMIT_FIELDS}...on Tag{{target{{{CI_COMMIT_FIELDS}}}}}}}",
                graphql_string(git_ref)
            )),
            UntilProbe::ReleaseAssets { tag, .. } => query.push_str(&format!(
                "release(tagName:{}){{releaseAssets(first:{RELEASE_ASSETS_PER_LOOKUP}){{nodes{{name}}}}}}",
                graphql_string(tag)
            )),
        }
        query.push('}');
    }
    query.push('}');
    query
}

/// The observations [`probe_graphql_query`] returned for `batch`, in order.
/// A missing repository or artifact (`null` under its alias, with an
/// `errors` entry) fails only that probe. A ref that resolves to nothing is
/// observed as [`CiState::NoCommit`], and a missing release as no release.
pub fn parse_probe_graphql_response(
    batch: &[UntilProbe],
    text: &str,
) -> Vec<Option<ProbeObservation>> {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(text) else {
        return vec![None; batch.len()];
    };
    let Some(data) = body.get("data").and_then(serde_json::Value::as_object) else {
        return vec![None; batch.len()];
    };
    batch
        .iter()
        .enumerate()
        .map(|(index, probe)| {
            let repo = data.get(&format!("p{index}"))?.as_object()?;
            parse_probe(probe, repo)
        })
        .collect()
}

fn parse_probe(
    probe: &UntilProbe,
    repo: &serde_json::Map<String, serde_json::Value>,
) -> Option<ProbeObservation> {
    match probe {
        UntilProbe::IssueComments(_) => {
            let artifact = repo.get("issueOrPullRequest")?.as_object()?;
            let nodes = artifact.get("comments")?.get("nodes")?.as_array()?;
            let at = match nodes.last() {
                None => None,
                Some(node) => Some(until_condition::parse_instant(
                    node.get("createdAt")?.as_str()?,
                )?),
            };
            Some(ProbeObservation::LatestComment { at })
        }
        UntilProbe::CiStatus { .. } => {
            let object = repo.get("object")?;
            if object.is_null() {
                return Some(ProbeObservation::Ci {
                    state: CiState::NoCommit,
                    commit: None,
                });
            }
            let commit = match object.get("target") {
                Some(target) => target,
                None => object,
            };
            let Some(oid) = commit.get("oid").and_then(serde_json::Value::as_str) else {
                // A tag of a tree or blob, or an unexpected shape.
                return Some(ProbeObservation::Ci {
                    state: CiState::NoCommit,
                    commit: None,
                });
            };
            let state = match commit.get("statusCheckRollup") {
                None | Some(serde_json::Value::Null) => CiState::NoChecks,
                Some(rollup) => CiState::parse_rollup(rollup.get("state")?.as_str()?)?,
            };
            Some(ProbeObservation::Ci {
                state,
                commit: Some(oid.to_string()),
            })
        }
        UntilProbe::ReleaseAssets { .. } => {
            let release = repo.get("release")?;
            if release.is_null() {
                return Some(ProbeObservation::Release { assets: None });
            }
            let nodes = release.get("releaseAssets")?.get("nodes")?.as_array()?;
            let assets = nodes
                .iter()
                .filter_map(|node| node.get("name")?.as_str().map(str::to_string))
                .collect();
            Some(ProbeObservation::Release {
                assets: Some(assets),
            })
        }
    }
}

/// One batched `gh api graphql` call for `batch`. Every probe fails when
/// `gh` is missing, unauthenticated, times out, or prints no `data`.
pub fn github_probe_observations(batch: &[UntilProbe]) -> Vec<Option<ProbeObservation>> {
    let program = std::env::var_os(GH_ENV).unwrap_or_else(|| "gh".into());
    github_probe_observations_with(&program, batch)
}

/// [`github_probe_observations`] with an explicit `gh` program.
pub fn github_probe_observations_with(
    program: &std::ffi::OsStr,
    batch: &[UntilProbe],
) -> Vec<Option<ProbeObservation>> {
    if batch.is_empty() {
        return Vec::new();
    }
    let query = format!("query={}", probe_graphql_query(batch));
    match run_gh(program, &["api", "graphql", "-f", &query]) {
        Some(stdout) => parse_probe_graphql_response(batch, &stdout),
        None => vec![None; batch.len()],
    }
}

#[cfg(test)]
#[path = "until_probe_tests.rs"]
mod tests;
