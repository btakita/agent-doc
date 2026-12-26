//! Package one agent-doc session and its tracked archive siblings.
//!
//! The package is a directory another person can copy without cloning the
//! repository. It contains the session document, the tracked siblings beside
//! it (`<stem>.done.md`, `<stem>.exchange-archive.md`,
//! `<stem>.exchange-archive-YYYY-MM.md`, and `<stem>.response-index.md`), and
//! a `.done.md` file named by `agent:done archive=`. It leaves out
//! `.agent-doc/`, `.tsift/`, and every other repository file. Session bytes
//! are copied unchanged.
//!
//! Done-archive paths follow `resolve_done_archive_target` in
//! `agent-doc-element-backlog-io`: an empty `archive` is the sibling
//! `<stem>.done.md`, and any other value is project-relative unless it uses
//! an explicit `document:` or `project:` anchor.

use agent_doc_hash::bytes_hash;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const FORMAT: &str = "agent-doc-session-export";
pub const FORMAT_VERSION: u32 = 1;
pub const MANIFEST_FILE: &str = "agent-doc-session-export.json";

pub const ROLE_SESSION: &str = "session";
pub const ROLE_DONE_ARCHIVE: &str = "done-archive";
pub const ROLE_EXCHANGE_ARCHIVE: &str = "exchange-archive";
pub const ROLE_RESPONSE_INDEX: &str = "response-index";

/// A directory written by [`export_session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExportManifest {
    pub format: String,
    pub format_version: u32,
    pub document: String,
    pub files: Vec<ExportedFile>,
    pub omitted: Vec<OmittedScope>,
    pub open: String,
}

/// One file inside a session export, addressed relative to the package root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedFile {
    pub path: String,
    pub role: String,
    pub bytes: u64,
    pub sha256: String,
}

/// A class of source content this package never claims to carry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmittedScope {
    pub kind: String,
    pub reason: String,
}

/// What to package and where to write it.
#[derive(Debug)]
pub struct ExportRequest {
    pub document: PathBuf,
    pub output: PathBuf,
    pub force: bool,
}

/// The directory that was written and the manifest stored inside it.
#[derive(Debug)]
pub struct ExportReceipt {
    pub output: PathBuf,
    pub manifest: SessionExportManifest,
    /// The directory sits inside the source project. Send it; do not commit it
    /// in place of the handoff.
    pub inside_source_tree: bool,
}

struct CollectedFile {
    relative: String,
    role: &'static str,
    bytes: Vec<u8>,
    canonical: PathBuf,
}

/// Default package directory: `./<stem>.agent-doc-export` in the current directory.
pub fn default_output_directory(document: &Path) -> Result<PathBuf> {
    let stem = utf8_file_stem(document)?;
    Ok(std::env::current_dir()
        .context("failed to read the current directory")?
        .join(format!("{stem}.agent-doc-export")))
}

/// Copy `request.document` and its tracked archive siblings into `request.output`.
pub fn export_session(request: &ExportRequest) -> Result<ExportReceipt> {
    let (root, files) = collect_session(&request.document)?;
    let destination = canonical_destination(&request.output)?;
    ensure_output_disjoint(&destination, &files)?;
    let inside_source_tree = destination.starts_with(&root);
    let manifest = manifest_for(&files);
    // `destination` is absolute, so a relative name such as `handoff` still
    // has a parent for the staging directory.
    let staging = temporary_sibling(&destination)?;
    write_package(staging.path(), &manifest, &files)?;
    let existing = inspect_destination(&destination, request.force)?;
    publish(staging.path(), &destination, existing)?;
    Ok(ExportReceipt {
        output: destination,
        manifest,
        inside_source_tree,
    })
}

/// Verify a directory written by [`export_session`].
///
/// Every listed file must exist at its relative path, with the recorded length
/// and SHA-256. A path that escapes the directory, and any file the manifest
/// does not list, fails the check.
pub fn check_session_export(package: &Path) -> Result<SessionExportManifest> {
    let package = package
        .canonicalize()
        .with_context(|| format!("session export not found: {}", package.display()))?;
    if !package.is_dir() {
        bail!(
            "session export package must be a directory: {}",
            package.display()
        );
    }
    let manifest_path = package.join(MANIFEST_FILE);
    require_regular_package_file(&manifest_path)?;
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let manifest: SessionExportManifest = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    if manifest.format != FORMAT || manifest.format_version != FORMAT_VERSION {
        bail!(
            "unsupported session export format {} version {}",
            manifest.format,
            manifest.format_version
        );
    }
    if manifest.document.is_empty() || manifest.files.is_empty() || manifest.open.is_empty() {
        bail!("session export manifest is missing its document");
    }

    let mut listed = BTreeSet::new();
    let mut saw_document = false;
    for file in &manifest.files {
        if !listed.insert(file.path.clone()) {
            bail!("duplicate path in session export manifest: {}", file.path);
        }
        if !known_role(&file.role) {
            bail!("unknown session export role `{}`", file.role);
        }
        if file.role == ROLE_SESSION && file.path == manifest.document {
            saw_document = true;
        }
        let relative = safe_relative(&file.path)?;
        let absolute = package.join(&relative);
        require_regular_package_file(&absolute)?;
        let canonical = absolute
            .canonicalize()
            .with_context(|| format!("session export file is missing: {}", file.path))?;
        if !canonical.starts_with(&package) {
            bail!("session export path escapes the package: {}", file.path);
        }
        let bytes = fs::read(&canonical)
            .with_context(|| format!("failed to read session export file {}", file.path))?;
        if bytes.len() as u64 != file.bytes {
            bail!("byte length mismatch for {}", file.path);
        }
        if !is_sha256_hex(&file.sha256) || bytes_hash(&bytes) != file.sha256 {
            bail!("sha256 mismatch for {}", file.path);
        }
    }
    if !saw_document {
        bail!(
            "session export document `{}` is not listed as a session file",
            manifest.document
        );
    }

    let mut present = package_files(&package, &listed)?;
    present.remove(MANIFEST_FILE);
    if present != listed {
        let unexpected: Vec<_> = present.difference(&listed).cloned().collect();
        let missing: Vec<_> = listed.difference(&present).cloned().collect();
        bail!(
            "session export contents do not match the manifest (unexpected: {unexpected:?}, missing: {missing:?})"
        );
    }
    Ok(manifest)
}

fn require_regular_package_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to read package file {}", path.display()))?;
    if !metadata.is_file() {
        bail!("package entry is not a regular file: {}", path.display());
    }
    Ok(())
}

fn collect_session(document: &Path) -> Result<(PathBuf, Vec<CollectedFile>)> {
    let document = document
        .canonicalize()
        .with_context(|| format!("session document not found: {}", document.display()))?;
    let meta = fs::metadata(&document)
        .with_context(|| format!("failed to read {}", document.display()))?;
    if !meta.is_file() {
        bail!("session document is not a file: {}", document.display());
    }
    assert_session_name(&document)?;
    let root = package_root(&document)?;
    if !document.starts_with(&root) {
        bail!(
            "session document is outside its project: {}",
            document.display()
        );
    }

    let stem = utf8_file_stem(&document)?;
    let dir = document
        .parent()
        .context("session document has no parent directory")?;
    let session = read_export_file(&root, &document, ROLE_SESSION)?;
    let text = std::str::from_utf8(&session.bytes).context("session document is not UTF-8")?;
    let archives = configured_done_archives(&document, text)?;

    let mut files = Vec::new();
    push_file(&mut files, session)?;
    for (name, role) in [
        (format!("{stem}.done.md"), ROLE_DONE_ARCHIVE),
        (format!("{stem}.exchange-archive.md"), ROLE_EXCHANGE_ARCHIVE),
        (format!("{stem}.response-index.md"), ROLE_RESPONSE_INDEX),
    ] {
        let path = dir.join(name);
        if path_exists(&path)? {
            push_file(&mut files, read_export_file(&root, &path, role)?)?;
        }
    }
    let mut shards = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if is_exchange_archive_shard(&stem, &name) {
            shards.push(name);
        }
    }
    shards.sort();
    for name in shards {
        let path = dir.join(name);
        push_file(
            &mut files,
            read_export_file(&root, &path, ROLE_EXCHANGE_ARCHIVE)?,
        )?;
    }
    for archive in archives {
        if path_exists(&archive)? {
            push_file(
                &mut files,
                read_export_file(&root, &archive, ROLE_DONE_ARCHIVE)?,
            )?;
        }
    }
    files.sort_by(|left, right| {
        role_rank(left.role)
            .cmp(&role_rank(right.role))
            .then(left.relative.cmp(&right.relative))
    });
    Ok((root, files))
}

fn configured_done_archives(document: &Path, text: &str) -> Result<Vec<PathBuf>> {
    let components = agent_doc_element::element::parse(text)?;
    let mut archives = Vec::new();
    for component in components {
        if !agent_doc_element::element::is_backlog_done_component(&component.name) {
            continue;
        }
        let Some(archive) = component.attrs.get("archive") else {
            continue;
        };
        if archive.trim().is_empty() {
            continue;
        }
        archives.push(resolve_done_archive_target(document, archive)?);
    }
    Ok(archives)
}

/// Same path rules as `agent-doc-element-backlog-io`'s `resolve_done_archive_target`.
fn resolve_done_archive_target(file: &Path, archive_path: &str) -> Result<PathBuf> {
    let relative = if !archive_path.trim().is_empty() {
        PathBuf::from(archive_path)
    } else {
        PathBuf::from(format!("{}.done.md", utf8_file_stem(file)?))
    };
    let configured = relative.to_string_lossy();
    if !configured.ends_with(".done.md") {
        bail!("agent:done archive={archive_path} must point to a .done.md file");
    }
    agent_doc_fs::resolve_anchored_project_path(
        file,
        &configured,
        if archive_path.trim().is_empty() {
            agent_doc_fs::ProjectPathAnchor::Document
        } else {
            agent_doc_fs::ProjectPathAnchor::Project
        },
    )
    .with_context(|| {
        format!("agent:done archive={archive_path} must stay inside the document project")
    })
}

fn package_root(document: &Path) -> Result<PathBuf> {
    if let Some(root) = agent_doc_fs::find_project_root(document) {
        return root
            .canonicalize()
            .with_context(|| format!("failed to resolve project root {}", root.display()));
    }
    document
        .parent()
        .context("session document has no parent directory")
        .map(Path::to_path_buf)
}

fn read_export_file(root: &Path, logical: &Path, role: &'static str) -> Result<CollectedFile> {
    let canonical = logical
        .canonicalize()
        .with_context(|| format!("failed to resolve {}", logical.display()))?;
    let canonical_relative = canonical
        .strip_prefix(root)
        .with_context(|| format!("{} resolves outside the session project", logical.display()))?;
    slash_parts(canonical_relative)?;
    let meta = fs::metadata(&canonical)
        .with_context(|| format!("failed to read {}", logical.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", logical.display());
    }
    let relative = package_relative(root, logical)?;
    let bytes =
        fs::read(&canonical).with_context(|| format!("failed to read {}", logical.display()))?;
    Ok(CollectedFile {
        relative,
        role,
        bytes,
        canonical,
    })
}

fn push_file(files: &mut Vec<CollectedFile>, file: CollectedFile) -> Result<()> {
    if let Some(existing) = files
        .iter()
        .find(|existing| existing.relative == file.relative)
    {
        if existing.canonical == file.canonical && existing.role == file.role {
            return Ok(());
        }
        bail!("session export path is listed twice: {}", file.relative);
    }
    files.push(file);
    Ok(())
}

fn manifest_for(files: &[CollectedFile]) -> SessionExportManifest {
    let document = files
        .iter()
        .find(|file| file.role == ROLE_SESSION)
        .map(|file| file.relative.clone())
        .unwrap_or_default();
    SessionExportManifest {
        format: FORMAT.to_string(),
        format_version: FORMAT_VERSION,
        document,
        files: files
            .iter()
            .map(|file| ExportedFile {
                path: file.relative.clone(),
                role: file.role.to_string(),
                bytes: file.bytes.len() as u64,
                sha256: bytes_hash(&file.bytes),
            })
            .collect(),
        omitted: omitted_scopes(),
        open: "Use this directory as the project root. Run `git init` and `agent-doc init` there, then pass the manifest's document path to `agent-doc run`."
            .to_string(),
    }
}

fn omitted_scopes() -> Vec<OmittedScope> {
    vec![
        OmittedScope {
            kind: "runtime-state".to_string(),
            reason: ".agent-doc/ and .tsift/ stay on the source machine".to_string(),
        },
        OmittedScope {
            kind: "repository".to_string(),
            reason:
                "files other than this session and its tracked archive siblings are not included"
                    .to_string(),
        },
        OmittedScope {
            kind: "linked-files".to_string(),
            reason: "images and documents named by links are not copied".to_string(),
        },
        OmittedScope {
            kind: "unchanged-bytes".to_string(),
            reason: "session bytes are copied unchanged".to_string(),
        },
    ]
}

fn write_package(
    staging: &Path,
    manifest: &SessionExportManifest,
    files: &[CollectedFile],
) -> Result<()> {
    for file in files {
        let relative = safe_relative(&file.relative)?;
        let destination = staging.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        fs::write(&destination, &file.bytes)
            .with_context(|| format!("failed to write {}", destination.display()))?;
    }
    let raw =
        serde_json::to_vec_pretty(manifest).context("failed to encode the export manifest")?;
    let mut contents = raw;
    contents.push(b'\n');
    fs::write(staging.join(MANIFEST_FILE), contents)
        .context("failed to write the export manifest")?;
    Ok(())
}

enum ExistingOutput {
    Absent,
    EmptyDirectory,
    VerifiedExport(SessionExportManifest),
}

fn inspect_destination(output: &Path, force: bool) -> Result<ExistingOutput> {
    let metadata = match fs::symlink_metadata(output) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingOutput::Absent);
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", output.display()));
        }
    };
    if !metadata.is_dir() {
        bail!("output exists and is not a directory: {}", output.display());
    }
    if fs::read_dir(output)?.next().transpose()?.is_none() {
        return Ok(ExistingOutput::EmptyDirectory);
    }
    if !force {
        bail!(
            "output already exists: {} (pass --force to replace a session export)",
            output.display()
        );
    }
    let manifest = check_session_export(output).with_context(|| {
        format!(
            "refusing to replace {} because it is not an unchanged session export",
            output.display()
        )
    })?;
    Ok(ExistingOutput::VerifiedExport(manifest))
}

fn publish(staging: &Path, output: &Path, existing: ExistingOutput) -> Result<()> {
    match existing {
        ExistingOutput::Absent => move_package(staging, output),
        ExistingOutput::EmptyDirectory => {
            match fs::remove_dir(output) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to replace empty directory {}", output.display())
                    });
                }
            }
            move_package(staging, output)
        }
        ExistingOutput::VerifiedExport(expected) => {
            replace_verified_export(staging, output, &expected)
        }
    }
}

fn move_package(staging: &Path, output: &Path) -> Result<()> {
    // Staging is on the same filesystem. The directory rename also refuses a
    // nonempty destination created by another publisher after inspection.
    fs::rename(staging, output)
        .with_context(|| format!("failed to move export into {}", output.display()))
}

fn replace_verified_export(
    staging: &Path,
    output: &Path,
    expected: &SessionExportManifest,
) -> Result<()> {
    let backup = temporary_sibling(output)?;
    let saved = backup.path().join("previous");
    fs::rename(output, &saved).with_context(|| {
        format!(
            "failed to retain the previous export at {}",
            output.display()
        )
    })?;
    let replacement = (|| {
        if &check_session_export(&saved)? != expected {
            bail!(
                "the export at {} changed before replacement",
                output.display()
            );
        }
        move_package(staging, output)
    })();
    if let Err(err) = replacement {
        if let Err(restore_err) = fs::rename(&saved, output) {
            let retained = backup.keep().join("previous");
            return Err(err).context(format!(
                "could not restore {}: {restore_err}. Previous export retained at {}",
                output.display(),
                retained.display()
            ));
        }
        return Err(err);
    }
    Ok(())
}

fn ensure_output_disjoint(destination: &Path, files: &[CollectedFile]) -> Result<()> {
    for file in files {
        if destination == file.canonical || destination.starts_with(&file.canonical) {
            bail!(
                "output must not be inside a source file: {}",
                destination.display()
            );
        }
        if file.canonical.starts_with(destination) {
            bail!(
                "output would overwrite a source file: {}",
                destination.display()
            );
        }
    }
    Ok(())
}

fn canonical_destination(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("output path is empty");
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to read the current directory")?
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut missing = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .context("output path has no file name")?
            .to_os_string();
        missing.push(name);
        existing = existing
            .parent()
            .context("output path has no existing ancestor")?;
    }
    let mut canonical = existing
        .canonicalize()
        .with_context(|| format!("failed to resolve {}", existing.display()))?;
    for name in missing.iter().rev() {
        canonical.push(name);
    }
    Ok(canonical)
}

fn package_files(root: &Path, listed: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let expected_dirs: BTreeSet<_> = listed
        .iter()
        .flat_map(|path| {
            path.match_indices('/')
                .map(move |(index, _)| &path[..index])
        })
        .collect();
    let mut files = BTreeSet::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("package walk escaped at {}", path.display()))?;
            let relative = slash_parts(relative)?;
            if meta.is_dir() {
                if !expected_dirs.contains(relative.as_str()) {
                    bail!("unexpected directory in session export: {relative}");
                }
                dirs.push(path);
                continue;
            }
            files.insert(relative);
        }
    }
    Ok(files)
}

fn temporary_sibling(output: &Path) -> Result<tempfile::TempDir> {
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("output path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    tempfile::Builder::new()
        .prefix(".agent-doc-export-")
        .tempdir_in(parent)
        .with_context(|| format!("failed to stage an export beside {}", output.display()))
}

fn path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn package_relative(root: &Path, logical: &Path) -> Result<String> {
    let logical = if logical.is_absolute() {
        normalize_lexical(logical)
    } else {
        normalize_lexical(
            &std::env::current_dir()
                .context("failed to read the current directory")?
                .join(logical),
        )
    };
    if let Ok(relative) = logical.strip_prefix(root) {
        return slash_parts(relative);
    }
    let canonical = logical
        .canonicalize()
        .with_context(|| format!("failed to resolve {}", logical.display()))?;
    let relative = canonical
        .strip_prefix(root)
        .with_context(|| format!("{} is outside the session project", logical.display()))?;
    slash_parts(relative)
}

fn safe_relative(path: &str) -> Result<PathBuf> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        bail!("invalid session export path `{path}`");
    }
    slash_to_path(path)
}

fn slash_parts(relative: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().context("session export path is not UTF-8")?;
                if part == ".agent-doc" || part == ".tsift" {
                    bail!("session export path includes local runtime state");
                }
                parts.push(part.to_string());
            }
            Component::CurDir => {}
            _ => bail!("session export path escapes the package"),
        }
    }
    if parts.is_empty() {
        bail!("session export path is empty");
    }
    Ok(parts.join("/"))
}

fn slash_to_path(path: &str) -> Result<PathBuf> {
    let relative = Path::new(path);
    if relative.is_absolute() {
        bail!("invalid session export path `{path}`");
    }
    let mut out = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().context("session export path is not UTF-8")?;
                if part == ".agent-doc" || part == ".tsift" {
                    bail!("session export path `{path}` includes local runtime state");
                }
                out.push(part);
            }
            Component::CurDir => {}
            _ => bail!("session export path `{path}` escapes the package"),
        }
    }
    if out.as_os_str().is_empty() {
        bail!("invalid session export path `{path}`");
    }
    Ok(out)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn assert_session_name(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("session document name is not UTF-8")?;
    if !name.ends_with(".md") {
        bail!("session export expects a .md document");
    }
    if name.ends_with(".done.md")
        || name.ends_with(".response-index.md")
        || name.contains(".exchange-archive")
    {
        bail!("{name} is a session archive sibling, not a session document");
    }
    Ok(())
}

fn utf8_file_stem(path: &Path) -> Result<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .context("session document name is not UTF-8")
        .map(str::to_string)
}

fn is_exchange_archive_shard(stem: &str, name: &str) -> bool {
    let Some(rest) = name.strip_prefix(stem) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(".exchange-archive-") else {
        return false;
    };
    let Some(month) = rest.strip_suffix(".md") else {
        return false;
    };
    let mut parts = month.split('-');
    let year = parts.next();
    let mon = parts.next();
    parts.next().is_none()
        && year.is_some_and(|value| {
            value.len() == 4 && value.bytes().all(|byte| byte.is_ascii_digit())
        })
        && mon.is_some_and(|value| {
            value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn known_role(role: &str) -> bool {
    matches!(
        role,
        ROLE_SESSION | ROLE_DONE_ARCHIVE | ROLE_EXCHANGE_ARCHIVE | ROLE_RESPONSE_INDEX
    )
}

fn role_rank(role: &str) -> u8 {
    match role {
        ROLE_SESSION => 0,
        ROLE_DONE_ARCHIVE => 1,
        ROLE_EXCHANGE_ARCHIVE => 2,
        ROLE_RESPONSE_INDEX => 3,
        _ => 9,
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const TOKEN: &str = "sk-proj-abcdefghijklmnopqrstuv";

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            fs::create_dir(root.join(".agent-doc")).unwrap();
            fs::create_dir(root.join("tasks")).unwrap();
            Self { _dir: dir, root }
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
            path
        }
    }

    fn sample(fixture: &Fixture) -> PathBuf {
        fixture.write(
            "tasks/sample.md",
            &format!(
                "# Sample\n\n{TOKEN}\n\n## Done\n\n<!-- agent:done archive=\"tasks/history.done.md\" -->\n<!-- /agent:done -->\n\n## Exchange\n\n<!-- agent:exchange -->\n❯ Keep the sample note.\n<!-- /agent:exchange -->\n"
            ),
        )
    }

    fn export_to(document: &Path, output: &Path) -> ExportReceipt {
        export_session(&ExportRequest {
            document: document.to_path_buf(),
            output: output.to_path_buf(),
            force: false,
        })
        .unwrap()
    }

    #[test]
    fn export_copies_the_session_and_tracked_siblings_only() {
        let fixture = Fixture::new();
        let document = sample(&fixture);
        fixture.write("tasks/sample.done.md", "sibling done\n");
        fixture.write("tasks/sample.exchange-archive.md", "archive\n");
        fixture.write("tasks/sample.response-index.md", "index\n");
        fixture.write("tasks/sample.exchange-archive-2026-12.md", "shard\n");
        fixture.write("tasks/sample.exchange-archive-notes.md", "not a shard\n");
        fixture.write("tasks/sample.exchange-archive-2026-1.md", "short month\n");
        fixture.write("tasks/history.done.md", "external done\n");
        fixture.write("tasks/other.md", "other session\n");
        fixture.write("tasks/other.done.md", "other done\n");
        fixture.write("README.md", "repo readme\n");
        fixture.write(".agent-doc/state.db", "runtime\n");
        fs::create_dir(fixture.root.join(".tsift")).unwrap();
        fixture.write(".tsift/memory.db", "local memory\n");

        let output = fixture.root.join("handoff");
        let receipt = export_to(&document, &output);
        assert!(receipt.inside_source_tree);
        assert_eq!(receipt.manifest.document, "tasks/sample.md");
        let paths: Vec<_> = receipt
            .manifest
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "tasks/sample.md",
                "tasks/history.done.md",
                "tasks/sample.done.md",
                "tasks/sample.exchange-archive-2026-12.md",
                "tasks/sample.exchange-archive.md",
                "tasks/sample.response-index.md",
            ]
        );
        let packaged = fs::read_to_string(output.join("tasks/sample.md")).unwrap();
        assert!(packaged.contains(TOKEN));
        assert_eq!(
            fs::read_to_string(document).unwrap(),
            packaged,
            "export must not change the source session"
        );
        assert!(!output.join("README.md").exists());
        assert!(!output.join(".agent-doc").exists());
        assert!(!output.join(".tsift").exists());
        assert!(!output.join("tasks/other.md").exists());
        assert!(
            !output
                .join("tasks/sample.exchange-archive-notes.md")
                .exists()
        );
        let checked = check_session_export(&output).unwrap();
        assert_eq!(checked, receipt.manifest);
        assert!(
            receipt
                .manifest
                .omitted
                .iter()
                .any(|item| item.kind == "unchanged-bytes")
        );
    }

    #[test]
    fn export_outside_the_source_tree_is_not_marked_inside() {
        let fixture = Fixture::new();
        let document = sample(&fixture);
        fixture.write("tasks/history.done.md", "external done\n");
        let outside = tempfile::tempdir().unwrap();
        let output = outside.path().join("handoff");
        let receipt = export_to(&document, &output);
        assert!(!receipt.inside_source_tree);
        assert!(output.join("tasks/history.done.md").is_file());
    }

    #[test]
    fn missing_named_done_archive_is_empty_until_the_first_archived_item() {
        let fixture = Fixture::new();
        let document = sample(&fixture);
        let output = fixture.root.join("handoff");
        let receipt = export_to(&document, &output);
        assert_eq!(receipt.manifest.files.len(), 1);
        assert_eq!(
            fs::read(output.join("tasks/sample.md")).unwrap(),
            fs::read(document).unwrap()
        );
    }

    #[test]
    fn fenced_archive_marker_is_not_a_real_archive() {
        let fixture = Fixture::new();
        let document = fixture.write(
            "tasks/sample.md",
            "```\n<!-- agent:done archive=\"tasks/missing.done.md\" -->\n```\n",
        );
        let output = fixture.root.join("handoff");
        let receipt = export_to(&document, &output);
        assert_eq!(receipt.manifest.files.len(), 1);
    }

    #[test]
    fn document_anchor_done_archive_is_included() {
        let fixture = Fixture::new();
        let document = fixture.write(
            "tasks/sample.md",
            "<!-- agent:done archive=\"document:beside.done.md\" -->\n<!-- /agent:done -->\n",
        );
        fixture.write("tasks/beside.done.md", "beside\n");
        let output = fixture.root.join("handoff");
        let receipt = export_to(&document, &output);
        assert!(
            receipt
                .manifest
                .files
                .iter()
                .any(|file| file.path == "tasks/beside.done.md" && file.role == ROLE_DONE_ARCHIVE)
        );
    }

    #[test]
    fn escaping_done_archive_is_refused() {
        let fixture = Fixture::new();
        let document = fixture.write(
            "tasks/sample.md",
            "<!-- agent:done archive=\"../outside.done.md\" -->\n<!-- /agent:done -->\n",
        );
        let error = export_session(&ExportRequest {
            document,
            output: fixture.root.join("handoff"),
            force: false,
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("must stay inside") || error.to_string().contains("escapes"),
            "{error:?}"
        );
    }

    #[test]
    fn archive_sibling_is_not_a_session() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.done.md", "done\n");
        let error = export_session(&ExportRequest {
            document,
            output: fixture.root.join("handoff"),
            force: false,
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("not a session document"),
            "{error:?}"
        );
    }

    #[test]
    fn non_project_session_uses_its_directory_as_the_package_root() {
        let dir = tempfile::tempdir().unwrap();
        let document = dir.path().join("notes.md");
        fs::write(&document, "# Notes\n").unwrap();
        fs::write(dir.path().join("notes.done.md"), "done\n").unwrap();
        fs::write(dir.path().join("other.md"), "nope\n").unwrap();
        let output = tempfile::tempdir().unwrap();
        let destination = output.path().join("handoff");
        let receipt = export_to(&document, &destination);
        assert_eq!(receipt.manifest.document, "notes.md");
        assert!(destination.join("notes.done.md").is_file());
        assert!(!destination.join("other.md").exists());
    }

    #[test]
    fn force_replaces_an_export_and_refuses_an_unrelated_directory() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        let output = fixture.root.join("handoff");
        export_to(&document, &output);
        let error = export_session(&ExportRequest {
            document: document.clone(),
            output: output.clone(),
            force: false,
        })
        .unwrap_err();
        assert!(error.to_string().contains("--force"), "{error:?}");
        export_session(&ExportRequest {
            document: document.clone(),
            output: output.clone(),
            force: true,
        })
        .unwrap();
        check_session_export(&output).unwrap();

        let unrelated = fixture.root.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("README.md"), "keep\n").unwrap();
        let error = export_session(&ExportRequest {
            document,
            output: unrelated,
            force: true,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not an unchanged session export"),
            "{error:?}"
        );
    }

    #[test]
    fn force_preserves_a_package_after_the_recipient_starts_working_in_it() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        let output = fixture.root.join("handoff");
        export_to(&document, &output);
        fs::create_dir(output.join(".git")).unwrap();

        let error = export_session(&ExportRequest {
            document,
            output: output.clone(),
            force: true,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not an unchanged session export"),
            "{error:?}"
        );
        assert!(output.join(".git").is_dir());
        assert!(output.join("tasks/sample.md").is_file());
    }

    #[test]
    fn publishing_keeps_a_competing_export_without_force() {
        let fixture = Fixture::new();
        let first = fixture.write("tasks/first.md", "# First\n");
        let second = fixture.write("tasks/second.md", "# Second\n");
        for (name, initially_empty) in [("absent", false), ("empty", true)] {
            let output = fixture.root.join(name);
            if initially_empty {
                fs::create_dir(&output).unwrap();
            }
            let prior = inspect_destination(&output, false).unwrap();
            let staging = temporary_sibling(&output).unwrap();
            let (_, files) = collect_session(&second).unwrap();
            write_package(staging.path(), &manifest_for(&files), &files).unwrap();
            export_to(&first, &output);

            assert!(publish(staging.path(), &output, prior).is_err());
            assert_eq!(
                check_session_export(&output).unwrap().document,
                "tasks/first.md"
            );
            assert!(staging.path().join("tasks/second.md").is_file());
        }
    }

    #[test]
    fn force_restores_an_export_edited_after_destination_inspection() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        let output = fixture.root.join("handoff");
        export_to(&document, &output);
        let prior = inspect_destination(&output, true).unwrap();
        let staging = temporary_sibling(&output).unwrap();
        let (_, files) = collect_session(&document).unwrap();
        write_package(staging.path(), &manifest_for(&files), &files).unwrap();
        let saved_document = output.join("tasks/sample.md");
        fs::write(&saved_document, "# Local edits\n").unwrap();

        assert!(publish(staging.path(), &output, prior).is_err());
        assert_eq!(
            fs::read_to_string(saved_document).unwrap(),
            "# Local edits\n"
        );
    }

    #[test]
    fn output_that_would_overwrite_the_session_is_refused() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        let error = export_session(&ExportRequest {
            document,
            output: fixture.root.clone(),
            force: true,
        })
        .unwrap_err();
        assert!(error.to_string().contains("overwrite"), "{error:?}");
    }

    #[test]
    fn check_rejects_tampering_and_path_escape() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        let output = fixture.root.join("handoff");
        export_to(&document, &output);
        let session = output.join("tasks/sample.md");
        fs::write(&session, "# Changed\n").unwrap();
        assert!(check_session_export(&output).is_err());

        let package = tempfile::tempdir().unwrap();
        fs::write(
            package.path().join(MANIFEST_FILE),
            r#"{"format":"agent-doc-session-export","format_version":1,"document":"../secret.md","files":[{"path":"../secret.md","role":"session","bytes":1,"sha256":"00"}],"omitted":[],"open":"open"}"#,
        )
        .unwrap();
        let error = check_session_export(package.path()).unwrap_err();
        assert!(
            error.to_string().contains("escapes") || error.to_string().contains("invalid"),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_outside_the_project_is_refused() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.md");
        fs::write(&secret, "secret\n").unwrap();
        std::os::unix::fs::symlink(&secret, fixture.root.join("tasks/sample.done.md")).unwrap();
        let error = export_session(&ExportRequest {
            document,
            output: fixture.root.join("handoff"),
            force: false,
        })
        .unwrap_err();
        assert!(error.to_string().contains("outside"), "{error:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_the_project_is_copied_at_the_sibling_path() {
        let fixture = Fixture::new();
        let document = fixture.write("tasks/sample.md", "# Sample\n");
        fixture.write("tasks/real-done.md", "done bytes\n");
        std::os::unix::fs::symlink("real-done.md", fixture.root.join("tasks/sample.done.md"))
            .unwrap();
        let output = fixture.root.join("handoff");
        export_to(&document, &output);
        assert_eq!(
            fs::read_to_string(output.join("tasks/sample.done.md")).unwrap(),
            "done bytes\n"
        );
        assert!(!output.join("tasks/real-done.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn configured_archive_and_sibling_alias_keep_both_package_paths() {
        let fixture = Fixture::new();
        let document = sample(&fixture);
        fixture.write("tasks/history.done.md", "done bytes\n");
        std::os::unix::fs::symlink("history.done.md", fixture.root.join("tasks/sample.done.md"))
            .unwrap();
        let output = fixture.root.join("handoff");
        export_to(&document, &output);
        for name in ["sample.done.md", "history.done.md"] {
            assert_eq!(
                fs::read_to_string(output.join("tasks").join(name)).unwrap(),
                "done bytes\n"
            );
        }
        check_session_export(&output).unwrap();
    }

    #[test]
    fn default_output_uses_the_document_stem() {
        let path = default_output_directory(Path::new("tasks/sample.md")).unwrap();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("sample.agent-doc-export")
        );
    }
}
