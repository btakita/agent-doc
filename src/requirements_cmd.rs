//! Explicit Markdown topic commands. Each invocation validates one authoritative
//! snapshot. Only apply writes, through the existing document authority.

use agent_doc_decision_io::{DecisionState, read_registry};
use agent_doc_document_realtime_io::{
    SESSION_ACTOR_WRITE_QUEUE, peek_current_document_content,
    persist_exact_operator_edit_through_authority,
};
use agent_doc_hash::content_hash;
use agent_doc_topic::requirements::{Record, Relation, Topic};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
use similar::TextDiff;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum RequirementsAction {
    /// Validate IDs, typed links, revision histories, reviews, and file evidence
    Validate { topic: PathBuf },
    /// Show the accepted requirements in force and their records
    Current { topic: PathBuf },
    /// Show revision ancestry, iteration questions, candidates, and observations
    History { topic: PathBuf },
    /// Show a record, its attached links and evidence, and the records linked to it
    Explain { topic: PathBuf, id: String },
    /// Find evidence-backed bindings and show their decision status
    Match { topic: PathBuf, pattern: String },
    /// Inspect a full Markdown proposal and obtain revisions for apply
    Preview { topic: PathBuf, proposal: PathBuf },
    /// Apply the exact proposal against the exact base shown in preview
    Apply {
        topic: PathBuf,
        proposal: PathBuf,
        #[arg(long)]
        base_revision: String,
        #[arg(long)]
        proposal_revision: String,
    },
}

impl RequirementsAction {
    pub(crate) fn run(self) -> Result<()> {
        let topic_file = match &self {
            Self::Validate { topic }
            | Self::Current { topic }
            | Self::History { topic }
            | Self::Explain { topic, .. }
            | Self::Match { topic, .. }
            | Self::Preview { topic, .. }
            | Self::Apply { topic, .. } => topic.canonicalize()?,
        };
        let root = topic_file
            .ancestors()
            .find(|path| path.join(".git").exists())
            .context("requirements topic must be in a Git checkout")?;
        let base = peek_current_document_content(&topic_file, "requirements_topic")?;
        let result = match self {
            Self::Apply {
                proposal,
                base_revision,
                proposal_revision,
                ..
            } => {
                let proposed = peek_current_document_content(&proposal, "requirements_proposal")?;
                ensure!(
                    content_hash(&base) == base_revision,
                    "requirements topic changed since preview; inspect a new preview"
                );
                ensure!(
                    content_hash(&proposed) == proposal_revision,
                    "requirements proposal changed since preview; inspect a new preview"
                );
                validate_proposal(root, &base, &proposed)?;
                let project = agent_doc_project_root_io::project_root_containing(&topic_file)
                    .unwrap_or_else(|| root.to_path_buf());
                agent_doc_queue_io::write_queue::DocumentWriteQueue::new(
                    &SESSION_ACTOR_WRITE_QUEUE,
                    &project,
                    &topic_file.to_string_lossy(),
                )
                .agent_write({
                    let topic_file = topic_file.clone();
                    move || {
                        persist_exact_operator_edit_through_authority(
                            &topic_file,
                            &base,
                            &proposed,
                            "requirements_apply",
                        )
                    }
                })?
                .context("apply the reviewed requirements topic against its exact base")?;
                json!({ "applied": proposal_revision })
            }
            Self::Preview { proposal, .. } => {
                let proposed = peek_current_document_content(&proposal, "requirements_proposal")?;
                validate_proposal(root, &base, &proposed)?;
                json!({
                    "base_revision": content_hash(&base),
                    "proposal_revision": content_hash(&proposed),
                    "diff": TextDiff::from_lines(&base, &proposed)
                        .unified_diff().header("topic", "proposal").to_string(),
                })
            }
            action => {
                let topic = Topic::parse(&base)?;
                let evidence = resolve_evidence(root, &topic)?;
                match action {
                    Self::Validate { .. } => json!({ "topic": topic.topic, "valid": true }),
                    Self::Current { .. } => {
                        let requirements: BTreeMap<_, _> = topic.current().into_iter().map(|(id, revision)| {
                            (id, json!({ "revision": revision, "record": topic.records[revision] }))
                        }).collect();
                        json!({ "topic": topic.topic, "requirements": requirements })
                    }
                    Self::History { .. } => {
                        json!({ "topic": topic, "resolved_evidence": evidence })
                    }
                    Self::Explain { id, .. } => explain(&topic, &id, &evidence)?,
                    Self::Match { pattern, .. } => {
                        let matches: Vec<_> = topic.matches(&pattern)?.into_iter().map(|candidate| {
                            let decision = candidate.decision.map(|id| &evidence[id]);
                            let status = decision.and_then(|record| record["state"].as_str()).unwrap_or("proposed");
                            json!({ "match": candidate, "status": status, "decision_record": decision })
                        }).collect();
                        json!({ "pattern": pattern, "matches": matches })
                    }
                    Self::Preview { .. } | Self::Apply { .. } => unreachable!(),
                }
            }
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
        Ok(())
    }
}

fn validate_proposal(root: &Path, base: &str, proposed: &str) -> Result<()> {
    let current = Topic::parse(base)?;
    let proposal = Topic::parse(proposed)?;
    current.validate_successor(&proposal)?;
    resolve_evidence(root, &proposal)?;
    Ok(())
}

fn explain(topic: &Topic, id: &str, evidence: &BTreeMap<String, Value>) -> Result<Value> {
    let record = topic
        .records
        .get(id)
        .with_context(|| format!("unknown record {id}"))?;
    let links: Vec<_> = topic
        .links
        .iter()
        .filter(|link| link.from == id || link.to == id)
        .collect();
    let related: BTreeSet<_> = links
        .iter()
        .map(|link| {
            if link.from == id {
                link.to.as_str()
            } else {
                link.from.as_str()
            }
        })
        .collect();
    let records: BTreeMap<_, _> = related
        .into_iter()
        .map(|related| {
            (
                related,
                json!({ "record": topic.records[related], "resolved": evidence.get(related) }),
            )
        })
        .collect();
    Ok(
        json!({ "id": id, "record": record, "resolved": evidence.get(id), "links": links, "related": records }),
    )
}

fn resolve_evidence(root: &Path, topic: &Topic) -> Result<BTreeMap<String, Value>> {
    let registry = read_registry(root)?;
    let mut resolved = BTreeMap::new();
    let current = topic.current();
    for (id, record) in &topic.records {
        let value = match record {
            Record::Decision { decision } => {
                let record = registry
                    .records
                    .get(decision)
                    .with_context(|| format!("{id} references unknown decision {decision}"))?;
                if topic.links.iter().any(|link| {
                    link.from == *id
                        && link.relation == Relation::Accepts
                        && current.values().any(|revision| *revision == link.to)
                }) {
                    ensure!(
                        record.state == DecisionState::Accepted,
                        "current requirement decision {decision} is {}",
                        record.state.as_str()
                    );
                }
                serde_json::to_value(record)?
            }
            Record::Regression { path, test } => evidence_location(root, path, |line| {
                line.trim_start()
                    .strip_prefix("fn ")
                    .and_then(|signature| signature.split_once('('))
                    .is_some_and(|(name, _)| name == test)
            })
            .with_context(|| format!("resolve regression {id} ({test})"))?,
            Record::Contract { path, contract } => {
                let marker = format!("<!-- contract: {contract} -->");
                evidence_location(root, path, |line| {
                    line.starts_with('#') && line.trim_end().ends_with(&marker)
                })
                .with_context(|| format!("resolve contract {id} ({contract})"))?
            }
            _ => continue,
        };
        resolved.insert(id.clone(), value);
    }
    for review in &topic.reviews {
        let record = registry
            .records
            .get(&review.decision)
            .with_context(|| format!("unknown pattern review decision {}", review.decision))?;
        resolved.insert(review.decision.clone(), serde_json::to_value(record)?);
    }
    Ok(resolved)
}

fn evidence_location(root: &Path, path: &str, matches: impl Fn(&str) -> bool) -> Result<Value> {
    let relative = Path::new(path);
    ensure!(
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_))),
        "evidence path must be project-relative: {path}"
    );
    let canonical = root
        .join(relative)
        .canonicalize()
        .with_context(|| format!("open evidence {path}"))?;
    ensure!(
        canonical.starts_with(root),
        "evidence path leaves the checkout: {path}"
    );
    let content = std::fs::read_to_string(&canonical)
        .with_context(|| format!("read checkout evidence {path}"))?;
    let mut lines = content
        .lines()
        .enumerate()
        .filter(|(_, line)| matches(line));
    let line = lines
        .next()
        .with_context(|| format!("no matching evidence in {path}"))?
        .0
        + 1;
    ensure!(lines.next().is_none(), "ambiguous evidence in {path}");
    Ok(json!({ "path": path, "line": line }))
}
