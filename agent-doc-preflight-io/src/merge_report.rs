//! Operator merge reports (`#mergereport`).
//!
//! When a queue row reads `<pull URL> merged` (or a bare `merged` child sits
//! under a `### <pull URL>` heading), two things happen:
//!
//! - **Effect (admission reconcile)**: [`run_merge_reports_on_admitted_cut`]
//!   looks the pull request up at once, ignoring the cache TTL, and records the
//!   result in the GitHub state cache. It runs before blocker settlement and
//!   the prompt-event listener, so a matching `until=pr:merged` / `after=` row
//!   is released in the same reconcile. When the lookup fails (offline, `gh`
//!   missing) or observation is disabled, the operator's statement is recorded
//!   as `merged`. A GitHub answer of `open` or `closed` is recorded as observed
//!   and wins over the statement. Never writes the document.
//! - **Computed (preflight)**: [`merge_report_signals`] emits one
//!   `operator_reported_merge` signal per report, listing every live queue,
//!   backlog, todo, and review row that concerns the pull request
//!   ([`agent_doc_answer_ledger::graph::related_rows`]) and telling the agent
//!   to address each this turn. Reads the cache only; never runs `gh`.

use std::collections::BTreeSet;
use std::path::Path;

use agent_doc_answer_ledger::graph::{
    GithubUpstream, MergeReport, UpstreamState, merge_reports, related_rows,
};
use anyhow::Result;

use crate::upstream_state;

/// How many related rows one signal's action spells out; `ids` keeps them all.
const MAX_LISTED_ROWS: usize = 24;

/// One `operator_reported_merge` signal per distinct reported pull request.
pub fn merge_report_signals(file: &Path, content: &str) -> Vec<crate::TodoSignal> {
    let reports = merge_reports(content);
    if reports.is_empty() {
        return Vec::new();
    }
    let cache = upstream_state::load_for(file);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for report in &reports {
        if !seen.insert(report.upstream.clone()) {
            continue;
        }
        let rows = related_rows(content, &report.upstream);
        out.push(signal_for(
            file,
            report,
            &rows,
            cache.state_of(&report.upstream),
        ));
    }
    out
}

fn signal_for(
    file: &Path,
    report: &MergeReport,
    rows: &[agent_doc_answer_ledger::graph::RelatedRow],
    state: Option<UpstreamState>,
) -> crate::TodoSignal {
    let url = report.upstream.url();
    let observed = match state {
        Some(UpstreamState::Merged) => "The GitHub state cache records it merged.".to_string(),
        Some(UpstreamState::Open) => format!(
            "The GitHub state cache last observed it OPEN; admission reconcile re-checks it now. Confirm with `gh pr view {url} --json state,mergedAt` before striking rows the merge would finish."
        ),
        Some(UpstreamState::Closed) => format!(
            "The GitHub state cache observed it CLOSED without merging. Confirm with `gh pr view {url} --json state,mergedAt` and ask the operator before treating it as merged."
        ),
        None => "Admission reconcile records the merge in the GitHub state cache now (it checks GitHub first), which releases `until=pr:merged` / `after=` rows that wait on it.".to_string(),
    };
    let listed = if rows.is_empty() {
        " No live queue, backlog, todo, or review row in this document concerns it.".to_string()
    } else {
        let mut text = format!(" Related live rows ({}):", rows.len());
        for row in rows.iter().take(MAX_LISTED_ROWS) {
            text.push_str(&format!(
                " line {} [{}] ({}): {};",
                row.line,
                row.component,
                row.role.as_str(),
                row.text
            ));
        }
        if rows.len() > MAX_LISTED_ROWS {
            text.push_str(&format!(
                " and {} more (`agent-doc decision cites {url}`).",
                rows.len() - MAX_LISTED_ROWS
            ));
        }
        text
    };
    let mut ids = vec![url.clone()];
    for row in rows {
        for id in &row.ids {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
    }
    crate::TodoSignal {
        kind: "operator_reported_merge".to_string(),
        todo: url.clone(),
        ids,
        action: format!(
            "The operator reported {url} merged (line {line} of {file}). {observed}{listed} Address every related row this turn: run a row the merge unblocks, strike or close (`--done <id>`, `queue consume --ack-text … --summary …`) a row the merge finished, and update a row that still has work with what remains. Then strike the report line. Rows in other documents or projects: `agent-doc decision cites {url}`.",
            line = report.line,
            file = file.display(),
        ),
        ..crate::TodoSignal::default()
    }
}

/// What the admission pass recorded for one reported pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedReport {
    pub upstream: GithubUpstream,
    pub state: UpstreamState,
    /// `github` when the lookup answered, `operator` when it did not.
    pub source: &'static str,
}

/// The deferred admission reconcile pass (`#mergereport`). Read-only on the
/// document; logged as `operator_merge_report`.
pub fn run_merge_reports_on_admitted_cut(
    file: &Path,
    content: &str,
    _fence: &dyn crate::PendingMaintenanceEffectFence,
) -> Result<Option<String>> {
    let lookup = |batch: &[GithubUpstream]| {
        if upstream_state::disabled() {
            vec![None; batch.len()]
        } else {
            upstream_state::github_states(batch)
        }
    };
    for recorded in record_merge_reports(file, content, upstream_state::now_secs(), &lookup)? {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "operator_merge_report file={} url={} recorded={} source={} (#mergereport)",
                file.display(),
                recorded.upstream.url(),
                recorded.state.as_str(),
                recorded.source,
            ),
        );
    }
    Ok(None)
}

/// Look up every reported pull request the cache does not already hold
/// terminal, in one batched call, and record the result: GitHub's answer when
/// it gave one, else the operator's `merged`.
pub(crate) fn record_merge_reports(
    file: &Path,
    content: &str,
    now: u64,
    lookup: &upstream_state::BatchLookup<'_>,
) -> Result<Vec<RecordedReport>> {
    let reports = merge_reports(content);
    if reports.is_empty() {
        return Ok(Vec::new());
    }
    let Some(root) = agent_doc_project_root_io::project_root_containing(file) else {
        return Ok(Vec::new());
    };
    let cache = upstream_state::load(&root);
    let due: Vec<GithubUpstream> = reports
        .into_iter()
        .map(|report| report.upstream)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|upstream| {
            !cache
                .state_of(upstream)
                .is_some_and(UpstreamState::is_terminal)
        })
        .collect();
    if due.is_empty() {
        return Ok(Vec::new());
    }
    let mut recorded = Vec::new();
    for batch in due.chunks(upstream_state::ARTIFACTS_PER_CALL) {
        let states = lookup(batch);
        for (index, upstream) in batch.iter().enumerate() {
            let (state, source) = match states.get(index).copied().flatten() {
                Some(state) => (state, "github"),
                None => (UpstreamState::Merged, "operator"),
            };
            recorded.push(RecordedReport {
                upstream: upstream.clone(),
                state,
                source,
            });
        }
    }
    let observed: Vec<(GithubUpstream, UpstreamState)> = recorded
        .iter()
        .map(|report| (report.upstream.clone(), report.state))
        .collect();
    upstream_state::record_observations(&root, &observed, now)?;
    Ok(recorded)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PR: &str = "https://github.com/o/r/pull/535";

    fn project(doc: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let file = root.path().join("tasks/dev.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, doc).unwrap();
        (root, file)
    }

    fn doc() -> String {
        format!(
            "---\nagent_doc_session: s\n---\n\
             <!-- agent:run id=prs -->\n\
             - ### {PR}\n  - %% open %%\n  - merged\n  - [#child] agent: re-run the release check\n\
             <!-- /agent:run -->\n\
             <!-- agent:backlog -->\n\
             - [ ] [#wait] advance until=pr:merged:{PR}\n\
             - [ ] [#other] unrelated\n\
             <!-- /agent:backlog -->\n"
        )
    }

    #[test]
    fn the_signal_lists_every_related_row_and_tells_the_agent_to_address_them() {
        let (_root, file) = project(&doc());
        let signals = merge_report_signals(&file, &doc());
        assert_eq!(signals.len(), 1, "{signals:?}");
        let signal = &signals[0];
        assert_eq!(signal.kind, "operator_reported_merge");
        assert_eq!(signal.todo, PR);
        assert_eq!(
            signal.ids,
            vec![PR.to_string(), "child".into(), "wait".into()]
        );
        assert!(
            signal.action.contains("Related live rows (3)"),
            "{}",
            signal.action
        );
        assert!(
            signal.action.contains("(under_heading): - [#child]"),
            "{}",
            signal.action
        );
        assert!(
            signal.action.contains("(until): - [ ] [#wait]"),
            "{}",
            signal.action
        );
        assert!(!signal.action.contains("#other"), "{}", signal.action);
        assert!(
            signal
                .action
                .contains("Address every related row this turn")
        );
        assert!(
            signal.action.contains("records the merge"),
            "{}",
            signal.action
        );
    }

    #[test]
    fn no_report_no_signal() {
        let text = doc().replace("  - merged\n", "  - ~~merged~~\n");
        let (_root, file) = project(&text);
        assert!(merge_report_signals(&file, &text).is_empty());
    }

    #[test]
    fn admission_records_githubs_answer_and_releases_from_the_cache() {
        let (root, file) = project(&doc());
        let calls = std::cell::Cell::new(0);
        let lookup = |batch: &[GithubUpstream]| {
            calls.set(calls.get() + 1);
            vec![Some(UpstreamState::Merged); batch.len()]
        };
        let recorded = record_merge_reports(&file, &doc(), 1_000, &lookup).unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].source, "github");
        let pull = GithubUpstream::pull_request("o", "r", 535);
        assert_eq!(
            upstream_state::load(root.path()).state_of(&pull),
            Some(UpstreamState::Merged)
        );
        // A terminal entry is not looked up again.
        assert!(
            record_merge_reports(&file, &doc(), 2_000, &lookup)
                .unwrap()
                .is_empty()
        );
        assert_eq!(calls.get(), 1);
        // The preflight signal now reads the recorded state.
        let signals = merge_report_signals(&file, &doc());
        assert!(
            signals[0].action.contains("records it merged"),
            "{}",
            signals[0].action
        );
    }

    #[test]
    fn a_failed_lookup_records_the_operators_statement() {
        let (root, file) = project(&doc());
        let lookup = |batch: &[GithubUpstream]| vec![None; batch.len()];
        let recorded = record_merge_reports(&file, &doc(), 1_000, &lookup).unwrap();
        assert_eq!(recorded[0].source, "operator");
        assert_eq!(recorded[0].state, UpstreamState::Merged);
        let pull = GithubUpstream::pull_request("o", "r", 535);
        assert_eq!(
            upstream_state::load(root.path()).state_of(&pull),
            Some(UpstreamState::Merged)
        );
    }

    #[test]
    fn github_saying_open_wins_over_the_statement() {
        let (root, file) = project(&doc());
        let lookup = |batch: &[GithubUpstream]| vec![Some(UpstreamState::Open); batch.len()];
        let recorded = record_merge_reports(&file, &doc(), 1_000, &lookup).unwrap();
        assert_eq!(recorded[0].state, UpstreamState::Open);
        let pull = GithubUpstream::pull_request("o", "r", 535);
        assert_eq!(
            upstream_state::load(root.path()).state_of(&pull),
            Some(UpstreamState::Open)
        );
        let signals = merge_report_signals(&file, &doc());
        assert!(
            signals[0].action.contains("last observed it OPEN"),
            "{}",
            signals[0].action
        );
    }
}
