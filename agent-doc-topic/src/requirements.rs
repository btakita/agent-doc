//! Versioned requirement records and evidence links from Markdown frontmatter.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Revision,
    Iteration,
    Candidate,
    Observation,
    Decision,
    Regression,
    Contract,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    Revises,
    Evaluates,
    ObservedIn,
    ProducedBy,
    Supports,
    Contradicts,
    Crosses,
    Accepts,
    TestedBy,
    RealizedBy,
}

impl Relation {
    fn kinds(self) -> (Kind, Kind) {
        use Kind::*;
        match self {
            Self::Revises => (Revision, Revision),
            Self::Evaluates => (Iteration, Revision),
            Self::ObservedIn => (Observation, Iteration),
            Self::ProducedBy => (Observation, Candidate),
            Self::Supports | Self::Contradicts => (Observation, Revision),
            Self::Crosses => (Observation, Contract),
            Self::Accepts => (Decision, Revision),
            Self::TestedBy => (Revision, Regression),
            Self::RealizedBy => (Revision, Contract),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    Revision {
        requirement: String,
        behavior: String,
        rationale: String,
        check: String,
    },
    Iteration {
        question: String,
        baseline: String,
        check: String,
    },
    Candidate {
        policy: String,
    },
    Observation {
        result: String,
    },
    Decision {
        decision: String,
    },
    Regression {
        path: String,
        test: String,
    },
    Contract {
        path: String,
        contract: String,
    },
}

impl Record {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Revision { .. } => Kind::Revision,
            Self::Iteration { .. } => Kind::Iteration,
            Self::Candidate { .. } => Kind::Candidate,
            Self::Observation { .. } => Kind::Observation,
            Self::Decision { .. } => Kind::Decision,
            Self::Regression { .. } => Kind::Regression,
            Self::Contract { .. } => Kind::Contract,
        }
    }

    fn fields(&self) -> Vec<&str> {
        match self {
            Self::Revision {
                requirement,
                behavior,
                rationale,
                check,
            } => vec![requirement, behavior, rationale, check],
            Self::Iteration {
                question,
                baseline,
                check,
            } => vec![question, baseline, check],
            Self::Candidate { policy } => vec![policy],
            Self::Observation { result } => vec![result],
            Self::Decision { decision } => vec![decision],
            Self::Regression { path, test } => vec![path, test],
            Self::Contract { path, contract } => vec![path, contract],
        }
    }
}

/// In a topic link, `from` and `to` are record IDs. In a pattern they are role IDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub from: String,
    pub relation: Relation,
    pub to: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pattern {
    pub description: String,
    pub roles: BTreeMap<String, Kind>,
    pub requires: Vec<Link>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub pattern: String,
    pub bindings: BTreeMap<String, String>,
    pub decision: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Topic {
    pub schema: u32,
    pub topic: String,
    pub records: BTreeMap<String, Record>,
    pub links: Vec<Link>,
    #[serde(default)]
    pub patterns: BTreeMap<String, Pattern>,
    #[serde(default)]
    pub reviews: Vec<Review>,
}

#[derive(Debug, Serialize)]
pub struct Match<'a> {
    pub bindings: BTreeMap<&'a str, &'a str>,
    pub evidence: Vec<&'a Link>,
    pub decision: Option<&'a str>,
}

fn valid_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn validate_links(links: &[Link], kind: impl Fn(&str) -> Option<Kind>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for link in links {
        let (from_kind, to_kind) = link.relation.kinds();
        ensure!(
            kind(&link.from) == Some(from_kind) && kind(&link.to) == Some(to_kind),
            "invalid {:?} link {} -> {} (expected {from_kind:?} -> {to_kind:?})",
            link.relation,
            link.from,
            link.to
        );
        ensure!(seen.insert(link), "duplicate link {link:?}");
    }
    Ok(())
}

impl Topic {
    pub fn parse(markdown: &str) -> Result<Self> {
        let mut lines = markdown.lines();
        ensure!(lines.next() == Some("---"), "topic needs YAML frontmatter");
        let yaml = lines
            .by_ref()
            .take_while(|line| *line != "---")
            .collect::<Vec<_>>();
        // A closing delimiter may end the file, so count lines independently of the body.
        ensure!(
            markdown.lines().nth(yaml.len() + 1) == Some("---"),
            "unclosed topic frontmatter"
        );
        let value: serde_yaml::Value =
            serde_yaml::from_str(&yaml.join("\n")).context("parse requirements topic YAML")?;
        let topic: Self = serde_yaml::from_value(value).context("parse requirements topic")?;
        topic.validate()?;
        Ok(topic)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.schema == 1, "unsupported topic schema {}", self.schema);
        ensure!(valid_id(&self.topic), "invalid topic ID {}", self.topic);
        ensure!(!self.records.is_empty(), "topic has no records");
        for (id, record) in &self.records {
            ensure!(valid_id(id) && id != &self.topic, "invalid record ID {id}");
            ensure!(
                record.fields().iter().all(|field| !field.trim().is_empty()),
                "empty field on {id}"
            );
        }
        validate_links(&self.links, |id| self.records.get(id).map(Record::kind))?;
        self.validate_revisions()?;
        for (id, record) in &self.records {
            if record.kind() == Kind::Observation {
                for relation in [Relation::ObservedIn, Relation::ProducedBy] {
                    ensure!(
                        self.links
                            .iter()
                            .filter(|link| link.from == *id && link.relation == relation)
                            .count()
                            == 1,
                        "observation {id} needs exactly one {relation:?} link"
                    );
                }
            }
        }
        for (id, pattern) in &self.patterns {
            ensure!(
                valid_id(id) && id != &self.topic && !self.records.contains_key(id),
                "invalid or reused pattern ID {id}"
            );
            ensure!(
                !pattern.description.trim().is_empty() && !pattern.requires.is_empty(),
                "empty pattern {id}"
            );
            validate_links(&pattern.requires, |role| pattern.roles.get(role).copied())
                .with_context(|| format!("pattern {id}"))?;
            for role in pattern.roles.keys() {
                ensure!(
                    valid_id(role)
                        && pattern
                            .requires
                            .iter()
                            .any(|link| link.from == *role || link.to == *role),
                    "invalid or unused role {role} in {id}"
                );
            }
        }
        let mut seen = BTreeSet::new();
        for review in &self.reviews {
            let pattern = self
                .patterns
                .get(&review.pattern)
                .with_context(|| format!("unknown pattern {}", review.pattern))?;
            ensure!(
                seen.insert((&review.pattern, &review.bindings)),
                "duplicate review for {} {:?}",
                review.pattern,
                review.bindings
            );
            ensure!(
                review.bindings.len() == pattern.roles.len(),
                "incomplete bindings for {}",
                review.pattern
            );
            for link in &pattern.requires {
                let from = review
                    .bindings
                    .get(&link.from)
                    .context("review missing source role")?;
                let to = review
                    .bindings
                    .get(&link.to)
                    .context("review missing target role")?;
                ensure!(
                    self.links.iter().any(|fact| fact.relation == link.relation
                        && fact.from == *from
                        && fact.to == *to),
                    "review for {} lacks evidence for {:?} {} -> {}",
                    review.pattern,
                    link.relation,
                    from,
                    to
                );
            }
        }
        Ok(())
    }

    fn requirement(&self, id: &str) -> &str {
        match &self.records[id] {
            Record::Revision { requirement, .. } => requirement,
            _ => unreachable!("revision link types have been checked"),
        }
    }

    fn validate_revisions(&self) -> Result<()> {
        let mut parent = BTreeMap::new();
        let mut roots = BTreeSet::new();
        let mut accepted = BTreeSet::new();
        let mut accepted_children = BTreeSet::new();
        for link in &self.links {
            match link.relation {
                Relation::Revises => {
                    ensure!(
                        self.requirement(&link.from) == self.requirement(&link.to),
                        "{} revises a different requirement ({})",
                        link.from,
                        link.to
                    );
                    ensure!(
                        parent
                            .insert(link.from.as_str(), link.to.as_str())
                            .is_none(),
                        "multiple predecessors for {}",
                        link.from
                    );
                }
                Relation::Accepts => {
                    ensure!(
                        accepted.insert(link.to.as_str()),
                        "multiple acceptance decisions for {}",
                        link.to
                    );
                    for (relation, incoming) in [
                        (Relation::Supports, true),
                        (Relation::TestedBy, false),
                        (Relation::RealizedBy, false),
                    ] {
                        ensure!(
                            self.links.iter().any(|fact| fact.relation == relation
                                && if incoming {
                                    fact.to == link.to
                                } else {
                                    fact.from == link.to
                                }),
                            "accepted revision {} is missing {relation:?} evidence",
                            link.to
                        );
                    }
                }
                _ => {}
            }
        }
        for (id, record) in &self.records {
            let Record::Revision { requirement, .. } = record else {
                continue;
            };
            ensure!(
                valid_id(requirement),
                "invalid requirement ID {requirement}"
            );
            if !parent.contains_key(id.as_str()) {
                ensure!(
                    roots.insert(requirement),
                    "multiple root revisions for {requirement}"
                );
            }
            let mut cursor = id.as_str();
            let mut visited = BTreeSet::new();
            let mut nearest_accepted = None;
            while let Some(&prior) = parent.get(cursor) {
                ensure!(
                    visited.insert(cursor),
                    "revision ancestry cycle at {cursor}"
                );
                if nearest_accepted.is_none() && accepted.contains(prior) {
                    nearest_accepted = Some(prior);
                }
                cursor = prior;
            }
            if accepted.contains(id.as_str()) {
                ensure!(
                    accepted_children.insert((requirement, nearest_accepted)),
                    "competing accepted revisions for {requirement}"
                );
            }
        }
        Ok(())
    }

    pub fn current(&self) -> BTreeMap<&str, &str> {
        let mut current = BTreeMap::new();
        let mut superseded = BTreeSet::new();
        let parent: BTreeMap<_, _> = self
            .links
            .iter()
            .filter(|link| link.relation == Relation::Revises)
            .map(|link| (link.from.as_str(), link.to.as_str()))
            .collect();
        let accepted: Vec<_> = self
            .links
            .iter()
            .filter(|link| link.relation == Relation::Accepts)
            .map(|link| link.to.as_str())
            .collect();
        for &id in &accepted {
            let mut cursor = id;
            while let Some(&prior) = parent.get(cursor) {
                superseded.insert(prior);
                cursor = prior;
            }
        }
        for id in accepted {
            if !superseded.contains(id) {
                current.insert(self.requirement(id), id);
            }
        }
        current
    }

    pub fn matches(&self, id: &str) -> Result<Vec<Match<'_>>> {
        let pattern = self
            .patterns
            .get(id)
            .with_context(|| format!("unknown pattern {id}"))?;
        let mut rows = vec![(BTreeMap::new(), Vec::new())];
        // Join each required relationship against actual links, retaining the links as evidence.
        for required in &pattern.requires {
            let mut next = Vec::new();
            for (bindings, evidence) in &rows {
                for fact in self
                    .links
                    .iter()
                    .filter(|fact| fact.relation == required.relation)
                {
                    let mut bound = bindings.clone();
                    if bind(&mut bound, &required.from, &fact.from)
                        && bind(&mut bound, &required.to, &fact.to)
                    {
                        let mut proof = evidence.clone();
                        proof.push(fact);
                        next.push((bound, proof));
                    }
                }
            }
            rows = next;
        }
        rows.sort_by(|(left, _), (right, _)| left.cmp(right));
        Ok(rows
            .into_iter()
            .map(|(bindings, evidence)| {
                let decision = self
                    .reviews
                    .iter()
                    .find(|review| {
                        review.pattern == id
                            && bindings.iter().all(|(role, entity)| {
                                review
                                    .bindings
                                    .get(*role)
                                    .is_some_and(|value| value == entity)
                            })
                    })
                    .map(|review| review.decision.as_str());
                Match {
                    bindings,
                    evidence,
                    decision,
                }
            })
            .collect())
    }

    pub fn validate_successor(&self, proposal: &Self) -> Result<()> {
        ensure!(
            proposal.topic == self.topic,
            "proposal changes the topic ID"
        );
        for (id, record) in &self.records {
            ensure!(
                proposal.records.get(id) == Some(record),
                "proposal rewrites record {id}; add a revision or observation"
            );
        }
        for (id, pattern) in &self.patterns {
            ensure!(
                proposal.patterns.get(id) == Some(pattern),
                "proposal rewrites pattern {id}; add a new pattern ID"
            );
        }
        for link in &self.links {
            ensure!(
                proposal.links.contains(link),
                "proposal removes link {link:?}"
            );
        }
        for review in &self.reviews {
            ensure!(
                proposal
                    .reviews
                    .iter()
                    .any(|entry| entry.pattern == review.pattern
                        && entry.bindings == review.bindings
                        && entry.decision == review.decision),
                "proposal removes a recorded review for {}",
                review.pattern
            );
        }
        Ok(())
    }
}

fn bind<'a>(bindings: &mut BTreeMap<&'a str, &'a str>, role: &'a str, entity: &'a str) -> bool {
    *bindings.entry(role).or_insert(entity) == entity
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEERING: &str = include_str!("../../docs/topics/steering-handoff.md");

    #[test]
    fn rejects_duplicate_ids_missing_evidence_and_invalid_link_types() {
        let duplicate = STEERING.replace("  round-one:\n", "  round-one: {}\n  round-one:\n");
        assert!(
            Topic::parse(&duplicate)
                .unwrap_err()
                .to_string()
                .contains("YAML")
        );
        let absent = STEERING.replace(
            "relation: tested_by, to: handoff-replay",
            "relation: tested_by, to: missing",
        );
        assert!(
            Topic::parse(&absent)
                .unwrap_err()
                .to_string()
                .contains("invalid TestedBy link")
        );
        let wrong_kind = STEERING.replace(
            "relation: tested_by, to: handoff-replay",
            "relation: tested_by, to: round-one",
        );
        assert!(
            Topic::parse(&wrong_kind)
                .unwrap_err()
                .to_string()
                .contains("invalid TestedBy link")
        );
        let no_regression = STEERING
            .lines()
            .filter(|line| !line.contains("relation: tested_by"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            Topic::parse(&no_regression)
                .unwrap_err()
                .to_string()
                .contains("missing TestedBy evidence")
        );
    }

    #[test]
    fn review_is_bound_to_one_evidence_backed_match() {
        let reviewed = STEERING.replace(
            "\n---\n# Steering",
            "\nreviews:\n  - pattern: result-crosses-ownership\n    decision: DEC-example-review\n    bindings: {result: round-two-buffered, requirement: reference-delivery-v2, boundary: compact-reference-handoff}\n---\n# Steering",
        );
        let topic = Topic::parse(&reviewed).unwrap();
        let matches = topic.matches("result-crosses-ownership").unwrap();
        assert_eq!(matches[0].decision, Some("DEC-example-review"));
        assert_eq!(matches[1].decision, None);
        let wrong = reviewed.replace(
            "bindings: {result: round-two-buffered,",
            "bindings: {result: round-one-buffered,",
        );
        assert!(
            Topic::parse(&wrong)
                .unwrap_err()
                .to_string()
                .contains("lacks evidence")
        );
    }

    #[test]
    fn rejects_cycles_and_keeps_observations_inspectable() {
        let cycle = STEERING.replace(
            "patterns:",
            "  - {from: authored-order-v1, relation: revises, to: reference-delivery-v2}\npatterns:",
        );
        assert!(
            Topic::parse(&cycle)
                .unwrap_err()
                .to_string()
                .contains("ancestry cycle")
        );
        let topic = Topic::parse(STEERING).unwrap();
        let changed =
            STEERING.replace("Delivered 1, 2, 4, 5, 6, 3.", "Delivered 1, 2, 3, 4, 5, 6.");
        let proposal = Topic::parse(&changed).unwrap();
        assert!(
            topic
                .validate_successor(&proposal)
                .unwrap_err()
                .to_string()
                .contains("rewrites record round-two-immediate")
        );
    }
}
