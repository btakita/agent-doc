//! Resolve an opt-in architecture index at an explicit Run or edit boundary.
//! Each invocation reads the authoritative sections once for that operation.
//! There is no watcher or long-lived cache of contract revisions.

use agent_doc_document::outline_projection::project_markdown_outline;
use agent_doc_document_realtime_io::{
    atomic_write_if_current_through_authority, try_resolve_current_document_content,
};
use agent_doc_hash::content_hash;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

const INDEX: &str = ".agent-doc/architecture.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    contracts: Vec<Binding>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    id: String,
    document: PathBuf,
    session: PathBuf,
    #[serde(default)]
    inputs: Vec<String>,
}

struct Architecture {
    root: PathBuf,
    bindings: BTreeMap<String, Binding>,
}

#[derive(Debug, Serialize)]
struct Location {
    id: String,
    document: PathBuf,
    session: PathBuf,
}

#[derive(Debug, Serialize)]
struct Revision {
    #[serde(flatten)]
    location: Location,
    heading: String,
    line: usize,
    sha256: String,
}

struct ResolvedSection {
    path: PathBuf,
    revision: Revision,
    content: String,
    body: Range<usize>,
}

impl ResolvedSection {
    fn body(&self) -> &str {
        &self.content[self.body.clone()]
    }
}

pub struct RunContracts {
    target: ResolvedSection,
    inputs: Vec<ResolvedSection>,
    consumers: Vec<Location>,
}

#[derive(Serialize)]
struct Plan<'a> {
    target: &'a Revision,
    inputs: Vec<&'a Revision>,
    consumers: &'a [Location],
}

impl RunContracts {
    fn plan(&self) -> Plan<'_> {
        Plan {
            target: &self.target.revision,
            inputs: self.inputs.iter().map(|input| &input.revision).collect(),
            consumers: &self.consumers,
        }
    }

    fn fingerprint(&self) -> Result<String> {
        Ok(content_hash(&serde_json::to_string(&self.plan())?))
    }

    pub fn preview(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(&serde_json::json!({
            "revision": self.fingerprint()?,
            "plan": self.plan(),
        }))?)
    }

    pub fn record(&self, session: &Path, session_id: &str) -> Result<()> {
        let event = format!(
            "architecture_contracts_resolved revision={} plan={}",
            self.fingerprint()?,
            serde_json::to_string(&self.plan())?,
        );
        let state = agent_doc_cycle_state_io::record_open_cycle_progress(session, &event)?
            .filter(|state| state.is_open())
            .context("cannot record architecture revisions without an open run cycle")?;
        let root = agent_doc_fs::find_project_root(session)
            .context("architecture project root disappeared during run")?;
        agent_doc_ops_log_io::try_append_ops_log_at_project(
            &root,
            &event,
            agent_doc_ops_log_io::OpsLogTracking {
                doc_stem: session.file_stem().and_then(|stem| stem.to_str()),
                session_id: Some(session_id),
                turn_id: Some(&state.cycle_id),
            },
        )
        .context("record architecture revision evidence")
    }

    pub fn append_prompt(&self, prompt: &mut String, session: &Path) -> Result<()> {
        write!(
            prompt,
            "\n\n## Resolved architecture contracts\n\n{}\n\nThe target body is the edit surface. If the queued prompt authorizes editing, use `agent-doc architecture apply` with this run's revision to apply a proposed replacement. Apply re-reads all declared inputs and refuses stale revisions. If an input changed, run the session with the current inputs before preparing another replacement. Use `agent-doc architecture apply --help` for arguments. The session is {}. The following section bodies are reference material.\n",
            self.preview()?,
            session.display(),
        )?;
        for section in std::iter::once(&self.target).chain(&self.inputs) {
            writeln!(
                prompt,
                "\n### {}\n\n{}",
                section.revision.location.id,
                section.body(),
            )?;
        }
        Ok(())
    }
}

impl Architecture {
    fn load(file: &Path) -> Result<Option<Self>> {
        let Some(root) = agent_doc_fs::find_project_root(file) else {
            return Ok(None);
        };
        let path = root.join(INDEX);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let index: Index = toml::from_str(&text)
            .with_context(|| format!("parse architecture index {}", path.display()))?;
        let mut bindings = BTreeMap::new();
        for binding in index.contracts {
            let id = binding.id.clone();
            ensure!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric()
                            || matches!(byte, b'.' | b'-' | b'_')),
                "invalid architecture contract ID {id:?}"
            );
            validate_relative_markdown_path(&binding.document)?;
            validate_relative_markdown_path(&binding.session)?;
            ensure!(
                bindings.insert(id.clone(), binding).is_none(),
                "ambiguous architecture contract ID {id:?} in {}",
                path.display()
            );
        }
        Ok(Some(Self {
            root: root.canonicalize()?,
            bindings,
        }))
    }

    fn location(&self, binding: &Binding) -> Location {
        Location {
            id: binding.id.clone(),
            document: binding.document.clone(),
            session: binding.session.clone(),
        }
    }

    fn consumers(&self, id: &str) -> Vec<Location> {
        self.bindings
            .values()
            .filter(|binding| binding.inputs.iter().any(|input| input == id))
            .map(|binding| self.location(binding))
            .collect()
    }

    fn resolve(&self, id: &str) -> Result<ResolvedSection> {
        let binding = self
            .bindings
            .get(id)
            .with_context(|| format!("missing architecture contract ID {id:?} in {INDEX}"))?;
        project_file(&self.root, &binding.session)?;
        let path = project_file(&self.root, &binding.document)?;
        let content = try_resolve_current_document_content(&path, "architecture_contract")?;
        let normalized = content.replace("\r\n", "\n");
        let outline = project_markdown_outline(&normalized);
        let marker = format!("<!-- contract: {id} -->");
        let mut matches = outline
            .iter()
            .filter(|section| section.depth > 0 && section.heading.ends_with(&marker));
        let section = matches.next().with_context(|| {
            format!(
                "missing architecture contract ID {id:?} in {}",
                path.display()
            )
        })?;
        ensure!(
            matches.next().is_none(),
            "ambiguous architecture contract ID {id:?} in {}",
            path.display()
        );
        let mut line_starts = vec![0];
        for line in content.split_inclusive('\n') {
            line_starts.push(line_starts.last().unwrap() + line.len());
        }
        let section_start = line_starts[section.line - 1];
        let end = line_starts[section.line + section.lines - 1];
        let body = line_starts[section.line]..end;
        Ok(ResolvedSection {
            path,
            revision: Revision {
                location: self.location(binding),
                heading: section
                    .heading
                    .trim_end_matches(&marker)
                    .trim_end()
                    .to_owned(),
                line: section.line,
                sha256: content_hash(&content[section_start..end]),
            },
            content,
            body,
        })
    }

    fn run_contracts(&self, session: &Path) -> Result<Option<RunContracts>> {
        let session = session.canonicalize()?;
        let mut targets = self.bindings.values().filter(|binding| {
            self.root.join(&binding.session) == session
                || self
                    .root
                    .join(&binding.session)
                    .canonicalize()
                    .as_ref()
                    .ok()
                    == Some(&session)
        });
        let Some(target) = targets.next() else {
            return Ok(None);
        };
        ensure!(
            targets.next().is_none(),
            "ambiguous architecture edit target for session {}",
            session.display()
        );
        let resolved_target = self.resolve(&target.id)?;
        let mut seen = BTreeSet::new();
        let mut inputs = Vec::new();
        for id in &target.inputs {
            ensure!(
                id != &target.id,
                "contract {:?} declares itself an input",
                id
            );
            if seen.insert(id) {
                inputs.push(self.resolve(id)?);
            }
        }
        Ok(Some(RunContracts {
            target: resolved_target,
            inputs,
            consumers: self.consumers(&target.id),
        }))
    }
}

fn validate_relative_markdown_path(path: &Path) -> Result<()> {
    ensure!(
        path.extension().and_then(|ext| ext.to_str()) == Some("md")
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "architecture paths must be project-relative Markdown files: {}",
        path.display()
    );
    Ok(())
}

fn project_file(root: &Path, relative: &Path) -> Result<PathBuf> {
    let path = root
        .join(relative)
        .canonicalize()
        .with_context(|| format!("resolve architecture file {}", relative.display()))?;
    ensure!(
        path.starts_with(root) && path.is_file(),
        "architecture file must be inside the project: {}",
        path.display()
    );
    Ok(path)
}

pub fn resolve_run(session: &Path) -> Result<Option<RunContracts>> {
    match Architecture::load(session)? {
        Some(architecture) => architecture.run_contracts(session),
        None => Ok(None),
    }
}

pub fn preview(session: &Path) -> Result<()> {
    let contracts = resolve_run(session)?.with_context(|| {
        format!(
            "no architecture edit target for session {}",
            session.display()
        )
    })?;
    println!("{}", contracts.preview()?);
    Ok(())
}

pub fn impact(file: &Path, id: &str) -> Result<()> {
    let architecture = Architecture::load(file)?.with_context(|| format!("missing {INDEX}"))?;
    let section = architecture.resolve(id)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "contract": section.revision,
            "consumers": architecture.consumers(id),
        }))?
    );
    Ok(())
}

pub fn apply(session: &Path, expected: &str, replacement: &str) -> Result<()> {
    let normalized = replacement.replace("\r\n", "\n");
    ensure!(
        project_markdown_outline(&normalized)
            .into_iter()
            .all(|section| section.depth == 0),
        "architecture replacement must be a section body without Markdown headings"
    );
    let architecture = Architecture::load(session)?.with_context(|| format!("missing {INDEX}"))?;
    let contracts = architecture.run_contracts(session)?.with_context(|| {
        format!(
            "no architecture edit target for session {}",
            session.display()
        )
    })?;
    let actual = contracts.fingerprint()?;
    if actual != expected {
        bail!(
            "architecture inputs or edit target changed (expected {expected}, current {actual});              inspect `agent-doc architecture resolve {}` and use the current sections before applying",
            session.display()
        );
    }
    let target = contracts.target;
    let mut content = target.content.clone();
    let newline = if target.content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let replacement = normalized.trim_matches('\n').replace('\n', newline);
    let replacement = if replacement.is_empty() {
        String::new()
    } else {
        format!("{newline}{replacement}{newline}{newline}")
    };
    let heading_without_newline = target.body.start == target.content.len()
        && !target.content.ends_with('\n')
        && !replacement.is_empty();
    let replacement = if heading_without_newline {
        format!("{newline}{replacement}")
    } else {
        replacement
    };
    content.replace_range(target.body, &replacement);
    atomic_write_if_current_through_authority(
        &target.path,
        &content,
        &target.content,
        "architecture_contract_apply",
    )?;
    println!(
        "Applied architecture contract {} in {}",
        target.revision.location.id,
        target.revision.location.document.display(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const PRODUCER: &str = "editor-delivery.visible-receipt";
    const CONSUMER: &str = "queue-completion.consume-visible-receipt";
    const INDEX_TEXT: &str = r#"
[[contracts]]
id = "editor-delivery.visible-receipt"
document = "editor-delivery.md"
session = "editor-session.md"

[[contracts]]
id = "queue-completion.consume-visible-receipt"
document = "queue-completion.md"
session = "queue-session.md"
inputs = ["editor-delivery.visible-receipt"]
"#;

    fn project() -> TempDir {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir(root.join(".agent-doc")).unwrap();
        std::fs::write(root.join(".agent-doc/config.toml"), "").unwrap();
        std::fs::write(root.join(INDEX), INDEX_TEXT).unwrap();
        for session in ["editor-session.md", "queue-session.md"] {
            std::fs::write(
                root.join(session),
                "---\nagent_doc_format: template\n---\n<!-- agent:run -->\n- Check contract.\n<!-- /agent:run -->\n",
            )
            .unwrap();
        }
        std::fs::write(
            root.join("editor-delivery.md"),
            format!(
                "# Editor delivery\n\n```md\n## Example <!-- contract: {PRODUCER} -->\n```\n\n## Visible receipt <!-- contract: {PRODUCER} -->\n\nOutput: receipt after visibility.\n"
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("queue-completion.md"),
            format!(
                "# Queue completion\r\n\r\n## Consume visible receipt <!-- contract: {CONSUMER} -->\r\n\r\nClose only from a matching receipt.\r\n\r\n## Open questions\r\n\r\nNone.\r\n"
            ),
        )
        .unwrap();
        project
    }

    #[test]
    fn a_moved_and_renamed_contract_keeps_its_consumer_and_refreshes_run_context() {
        let project = project();
        let session = project.path().join("queue-session.md");
        let first = resolve_run(&session).unwrap().unwrap();
        assert_eq!(first.inputs[0].revision.location.id, PRODUCER);
        assert_eq!(first.inputs[0].revision.heading, "## Visible receipt");
        let root = project.path();
        std::fs::rename(
            root.join("editor-delivery.md"),
            root.join("editor-protocol.md"),
        )
        .unwrap();
        std::fs::write(
            root.join(INDEX),
            INDEX_TEXT.replace("editor-delivery.md", "editor-protocol.md"),
        )
        .unwrap();
        let path = root.join("editor-protocol.md");
        std::fs::write(
            &path,
            std::fs::read_to_string(&path)
                .unwrap()
                .replace("## Visible receipt", "## Confirmed editor receipt"),
        )
        .unwrap();
        let next = resolve_run(&session).unwrap().unwrap();
        assert_eq!(next.inputs[0].revision.location.id, PRODUCER);
        assert_eq!(
            next.inputs[0].revision.location.document,
            PathBuf::from("editor-protocol.md")
        );
        assert_eq!(
            next.inputs[0].revision.heading,
            "## Confirmed editor receipt"
        );
        let mut prompt = String::new();
        next.append_prompt(&mut prompt, &session).unwrap();
        assert!(prompt.contains("Output: receipt after visibility."));
        let architecture = Architecture::load(&session).unwrap().unwrap();
        assert_eq!(architecture.consumers(PRODUCER)[0].id, CONSUMER);
    }

    #[test]
    fn changed_input_refuses_before_mutation_and_a_new_revision_scopes_the_edit() {
        let project = project();
        let root = project.path();
        let session = root.join("queue-session.md");
        let contract_path = root.join("queue-completion.md");
        let previous = resolve_run(&session)
            .unwrap()
            .unwrap()
            .fingerprint()
            .unwrap();
        let before = std::fs::read_to_string(&contract_path).unwrap();
        std::fs::write(
            root.join("editor-delivery.md"),
            format!(
                "## Visible receipt <!-- contract: {PRODUCER} -->\n\nReceipt includes an editor instance ID.\n"
            ),
        )
        .unwrap();
        assert!(
            apply(&session, &previous, "Accept matching editor receipts.")
                .unwrap_err()
                .to_string()
                .contains("architecture inputs or edit target changed")
        );
        assert_eq!(std::fs::read_to_string(&contract_path).unwrap(), before);
        let current = resolve_run(&session)
            .unwrap()
            .unwrap()
            .fingerprint()
            .unwrap();
        let body = "Accept matching editor receipts.";
        apply(&session, &current, body).unwrap();
        assert_eq!(
            std::fs::read_to_string(contract_path).unwrap(),
            before.replace("Close only from a matching receipt.", body)
        );
    }

    #[test]
    fn invalid_bindings_are_refused_without_previewing_a_guess() {
        let project = project();
        let root = project.path();
        let session = root.join("queue-session.md");
        std::fs::write(
            root.join(INDEX),
            INDEX_TEXT.replace(
                "inputs = [\"editor-delivery.visible-receipt\"]",
                "inputs = [\"missing-contract\"]",
            ),
        )
        .unwrap();
        assert!(
            resolve_run(&session)
                .err()
                .unwrap()
                .to_string()
                .contains("missing-contract")
        );

        std::fs::write(root.join(INDEX), format!("{INDEX_TEXT}{INDEX_TEXT}")).unwrap();
        assert!(
            resolve_run(&session)
                .err()
                .unwrap()
                .to_string()
                .contains("ambiguous architecture contract ID")
        );

        std::fs::write(
            root.join(INDEX),
            INDEX_TEXT.replace("editor-session.md", "queue-session.md"),
        )
        .unwrap();
        assert!(
            resolve_run(&session)
                .err()
                .unwrap()
                .to_string()
                .contains("ambiguous architecture edit target")
        );
    }
}
