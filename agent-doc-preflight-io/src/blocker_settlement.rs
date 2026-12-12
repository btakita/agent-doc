//! Preflight settlement of external blocker ids (`#blockergraph`).
//!
//! Each turn, rebuild the decision-graph links for stays-open ids that are
//! not tracked rows. A linked GitHub pull request or issue that is closed, or
//! a decision that names the id, settles that id. The result is the document
//! marker `<!-- agent-doc:blocker-settled ... -->`, which the queue derivation
//! reads. A failed lookup leaves the gate in place.
//!
//! The same pass settles typed `until=` conditions (`#untilcondition`, see
//! [`agent_doc_queue::until_condition`]): from the clock and the upstream
//! observation cache alone, never a `gh` call, it writes
//! `<!-- agent-doc:until-met <item> <condition> <observation> -->` for each
//! condition that turned true.
//!
//! It also keeps the `%% open %%` / `%% closed %%` / `%% merged %%` status
//! comment of every pull-request queue tree (`#prstatusmarker`, see
//! [`crate::change_status`]) equal to the cached state, from the cache alone.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use agent_doc_answer_ledger::extract::observe;
use agent_doc_answer_ledger::graph::{
    DecisionGraph, GithubUpstream, GithubUpstreamKind, UpstreamState, marker_ids,
    merge_settlement_marker,
};
use agent_doc_queue::until_condition::{self, ObservedUpstream, UntilGithubRef, UntilMet};
use anyhow::Result;

/// Settle external blockers already evidenced in `file`. Best-effort: a
/// failure changes nothing and never blocks admission.
pub fn run_blocker_settlement_maintenance(file: &Path) -> Result<bool> {
    let source = "preflight_blocker_settlement";
    let content = match super::current_text_via_preflight_authority_retrying(file, source)? {
        Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. }) => text,
        Some(agent_doc_crdt_relay_io::CurrentText::Detached) | None => {
            match std::fs::read_to_string(file) {
                Ok(text) => text,
                Err(_) => return Ok(false),
            }
        }
        Some(_) => return Ok(false),
    };
    let now = crate::upstream_state::now_secs();
    settle_blockers_in_content(file, &content, None, Lookup::Github, now)
        .map(|settled| settled.is_some())
}

/// Whether to ask GitHub about upstreams no cache records as closed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    /// Look up each unsettled upstream with `gh` (up to 15s each).
    Github,
    /// `#prblockerautoclear`: the caches only. The scheduled upstream refresh
    /// has just refreshed the observation cache in bulk.
    CacheOnly,
}

/// `#prblockerautoclear`: whether the observation caches alone settle an
/// external blocker `content` does not yet record as settled, or
/// (`#untilcondition`) whether a typed condition is true at `now`. No
/// authority read, no `gh`, no write: the scheduled refresh asks this of
/// every session document before it touches one.
pub fn cached_settlement_due(file: &Path, content: &str, now: u64) -> bool {
    let blocker_clause = content.to_ascii_lowercase().contains("stays open:");
    let conditions = until_condition::may_contain_conditions(content);
    let change_requests = agent_doc_answer_ledger::graph::may_cite_change_request(content);
    if !blocker_clause && !conditions && !change_requests {
        return false;
    }
    let root = agent_doc_project_root_io::project_root_containing(file);
    // `#prstatusmarker`: a pull-request queue tree whose status marker the
    // cache now changes.
    if change_requests
        && let Some(root) = root.as_deref()
        && crate::change_status::status_markers_for(&crate::upstream_state::load(root), content)
            .is_some()
    {
        return true;
    }
    if conditions && !until_met_for(root.as_deref(), content, now).is_empty() {
        return true;
    }
    if !blocker_clause {
        return false;
    }
    let settled = settlement_for(root.as_deref(), content, Lookup::CacheOnly);
    merge_settlement_marker(content, &settled).is_some()
}

/// `#prblockerautoclear`: settle `file`'s external blockers from the
/// observation caches alone, outside any admitted turn. Reads the current
/// text through the same authority preflight uses and rebases the marker
/// write over the live cut. Returns the ids this write newly settled; a met
/// condition (`#untilcondition`) is listed as `until:<item>`.
pub fn run_cached_blocker_settlement(file: &Path, now: u64) -> Result<Option<Vec<String>>> {
    let source = "scheduled_blocker_settlement";
    let content = match super::current_text_via_preflight_authority_retrying(file, source)? {
        Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. }) => text,
        Some(agent_doc_crdt_relay_io::CurrentText::Detached) | None => {
            match std::fs::read_to_string(file) {
                Ok(text) => text,
                Err(_) => return Ok(None),
            }
        }
        Some(_) => return Ok(None),
    };
    settle_blockers_in_content(file, &content, None, Lookup::CacheOnly, now)
        .map(|settled| settled.map(|(_, ids)| ids))
}

/// `#q-e9483473162d`: blocker settlement as one step of the detached admission
/// reconcile, fenced to the admitted cut `content`. Each unsettled upstream
/// costs a `gh` lookup of up to 15s, so it never runs on the admission hook.
/// Returns the persisted document when a settlement marker was written.
pub fn run_blocker_settlement_maintenance_on_admitted_cut(
    file: &Path,
    content: &str,
    fence: &dyn super::PendingMaintenanceEffectFence,
) -> Result<Option<String>> {
    let now = crate::upstream_state::now_secs();
    settle_blockers_in_content(file, content, Some(fence), Lookup::Github, now)
        .map(|settled| settled.map(|(persisted, _)| persisted))
}

/// The external blocker ids `content` links to a settling upstream or
/// decision.
fn settlement_for(root: Option<&Path>, content: &str, lookup: Lookup) -> BTreeSet<String> {
    let observations = observe(content, &[]);
    let mut graph = DecisionGraph::default();
    graph.link_external_blockers(&observations, content);
    let upstreams = graph.blocker_upstreams();
    let closed = closed_upstreams(root, &upstreams, lookup);
    graph.settled_external_blocker_ids(&closed)
}

/// `#untilcondition`: the pending typed conditions of `content` that are
/// true at `now`, read from the clock and the upstream observation cache
/// alone. Never runs `gh`: the admission observation pass and the scheduled
/// refresh keep the cache fresh for every URL an open item cites, and the
/// scheduled refresh's probe step ([`crate::until_probe`]) for every pending
/// `issue:comment-after`, `ci:green` and `release:asset` condition.
pub fn until_met_for(root: Option<&Path>, content: &str, now: u64) -> Vec<UntilMet> {
    if !until_condition::may_contain_conditions(content) {
        return Vec::new();
    }
    let cache = root.map(crate::upstream_state::load).unwrap_or_default();
    let probe = crate::until_probe::probe_lookup(&cache);
    let lookup = |found: &UntilGithubRef, pull: bool| {
        let upstream = if pull {
            GithubUpstream::pull_request(&found.owner, &found.repo, found.number)
        } else {
            GithubUpstream::issue(&found.owner, &found.repo, found.number)
        };
        let entry = cache.upstreams.get(&upstream.node_id())?;
        let state = match entry.state? {
            UpstreamState::Open => ObservedUpstream::Open,
            UpstreamState::Merged => ObservedUpstream::Merged,
            UpstreamState::Closed => ObservedUpstream::Closed,
        };
        Some((state, entry.observed_at))
    };
    until_condition::newly_met_with(content, now, &lookup, &probe)
}

/// Persist the settlement marker and the met-condition markers for
/// `content`. Returns the persisted document and the ids this write newly
/// settled (a met condition as `until:<item>`); `None` when nothing is new.
fn settle_blockers_in_content(
    file: &Path,
    content: &str,
    fence: Option<&dyn super::PendingMaintenanceEffectFence>,
    lookup: Lookup,
    now: u64,
) -> Result<Option<(String, Vec<String>)>> {
    let source = match lookup {
        Lookup::Github => "preflight_blocker_settlement",
        Lookup::CacheOnly => "scheduled_blocker_settlement",
    };
    let root = agent_doc_project_root_io::project_root_containing(file);
    let settled = settlement_for(root.as_deref(), content, lookup);
    let met = until_met_for(root.as_deref(), content, now);
    let settled_next = merge_settlement_marker(content, &settled);
    let until_next =
        until_condition::merge_until_met_markers(settled_next.as_deref().unwrap_or(content), &met);
    let wrote_settlement = settled_next.is_some();
    let marked = until_next.or(settled_next);
    // `#prstatusmarker`: pull-request queue tree status markers, from the
    // observation cache alone; an unobserved request leaves its row as is.
    let status = root.as_deref().and_then(|root| {
        crate::change_status::status_markers_for(
            &crate::upstream_state::load(root),
            marked.as_deref().unwrap_or(content),
        )
    });
    let (marked, status_urls) = match status {
        Some((next, urls)) => (Some(next), urls),
        None => (marked, Vec::new()),
    };
    let Some(next) = marked else {
        return Ok(None);
    };
    let already = marker_ids(content);
    let mut newly: Vec<String> = if wrote_settlement {
        settled
            .iter()
            .filter(|id| !already.contains(*id))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    for entry in &met {
        let id = format!("until:{}", entry.item);
        if !newly.contains(&id) {
            newly.push(id);
        }
    }
    if let Some(fence) = fence {
        // The lookups above can take seconds; prove the cut is still current
        // before the write rather than only at the compare-and-swap.
        fence.check(file)?;
    }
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
    if wrote_settlement {
        let listed = settled.into_iter().collect::<Vec<_>>().join(" ");
        if lookup == Lookup::Github {
            eprintln!("[preflight] blocker settlement: {listed} (#blockergraph)");
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "blocker_settlement_applied file={} ids={listed} source={source}",
                file.display()
            ),
        );
    }
    if !status_urls.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "pr_status_marker_applied file={} changes={} source={source} (#prstatusmarker)",
                file.display(),
                status_urls.join(" "),
            ),
        );
    }
    for entry in &met {
        if lookup == Lookup::Github {
            eprintln!(
                "[preflight] until condition met: [#{}] {} ({}) (#untilcondition)",
                entry.item, entry.key, entry.observation
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "until_condition_met file={} item={} condition={} observation={} source={source} (#untilcondition)",
                file.display(),
                entry.item,
                entry.key,
                entry.observation,
            ),
        );
    }
    Ok(Some((persisted, newly)))
}

fn closed_upstreams(
    root: Option<&Path>,
    upstreams: &[GithubUpstream],
    lookup: Lookup,
) -> Vec<GithubUpstream> {
    let cache_path = root.map(|root| root.join(".agent-doc/state/blocker-upstreams.txt"));
    let cached = cache_path
        .as_ref()
        .map(|path| read_cache(path))
        .unwrap_or_default();
    // `#operatorshouldnneed`: the tracked-work observer's terminal states settle a
    // blocker too, without a second lookup.
    let observed = root.map(crate::upstream_state::load).unwrap_or_default();
    let mut closed = Vec::new();
    let mut newly_closed = Vec::new();
    for upstream in upstreams {
        let key = upstream.node_id();
        if cached.contains(&key)
            || observed
                .state_of(upstream)
                .is_some_and(agent_doc_answer_ledger::graph::UpstreamState::is_terminal)
        {
            closed.push(upstream.clone());
            continue;
        }
        if lookup == Lookup::Github
            && let Some(true) = github_is_closed(upstream)
        {
            newly_closed.push(key);
            closed.push(upstream.clone());
        }
    }
    if let Some(path) = cache_path.as_ref()
        && !newly_closed.is_empty()
    {
        remember_closed(path, &newly_closed);
    }
    closed
}

fn read_cache(path: &Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn remember_closed(path: &Path, keys: &[String]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut existing = read_cache(path);
    let before = existing.len();
    existing.extend(keys.iter().cloned());
    if existing.len() == before {
        return;
    }
    let body = existing.into_iter().collect::<Vec<_>>().join("\n");
    let _ = std::fs::write(path, body + "\n");
}

fn github_is_closed(upstream: &GithubUpstream) -> Option<bool> {
    let kind = match upstream.kind {
        GithubUpstreamKind::Issue => "issue",
        GithubUpstreamKind::PullRequest => "pr",
    };
    let repo = format!("{}/{}", upstream.owner, upstream.repo);
    let output = Command::new("timeout")
        .args([
            "15",
            "gh",
            kind,
            "view",
            &upstream.number.to_string(),
            "--repo",
            &repo,
            "--json",
            "state",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    if text.contains("\"merged\"") || text.contains("\"closed\"") {
        Some(true)
    } else if text.contains("\"open\"") {
        Some(false)
    } else {
        None
    }
}
