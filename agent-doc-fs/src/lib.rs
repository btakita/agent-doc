use anyhow::{Context, Result, bail};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

pub mod install_freshness;
pub mod jetbrains_install;
pub mod plugin_jar;
pub mod process_start;
pub mod root_ceiling;
pub mod rotating_log;
pub mod test_runtime_scope;

pub use root_ceiling::{
    ROOT_CEILING_ENV, agent_doc_ancestor, ancestors_within_root_ceiling,
    ensure_test_tmpdir_isolated, root_ceiling_directories,
};
pub use rotating_log::{SharedAppendLog, read_rotated_log, rotate_log_if_oversized};
pub use test_runtime_scope::{
    TEST_RUNTIME_SCOPE_ENV, guard_test_runtime_target, path_in_test_runtime_scope,
};

/// Current process descriptor count where the platform exposes a stable procfs
/// view. Kept separate from log-size telemetry because rotation cannot diagnose
/// or repair an unrelated descriptor leak.
#[cfg(target_os = "linux")]
pub fn open_file_descriptor_count() -> Option<usize> {
    let count = std::fs::read_dir("/proc/self/fd").ok()?.flatten().count();
    Some(count.saturating_sub(1)) // exclude the read_dir handle itself
}

#[cfg(not(target_os = "linux"))]
pub fn open_file_descriptor_count() -> Option<usize> {
    None
}

const SNAPSHOT_DIR: &str = ".agent-doc/snapshots";
const LOCK_DIR: &str = ".agent-doc/locks";
const RECOVERY_DIR: &str = ".agent-doc/recovery";
const STARTING_DIR: &str = ".agent-doc/starting";

/// Explicit opt-in for a home directory that is itself an agent-doc project.
pub const ALLOW_HOME_ROOT_ENV: &str = "AGENT_DOC_ALLOW_HOME_ROOT";

struct ProjectRootPolicy {
    home: Option<PathBuf>,
    temp: Vec<PathBuf>,
    allow_home: bool,
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| path.components().collect())
}

fn user_home() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
}

impl ProjectRootPolicy {
    fn new(home: Option<PathBuf>, temp: Vec<PathBuf>, allow_home: bool) -> Self {
        Self {
            home: home.as_deref().map(canonical_or_normalized),
            temp: temp
                .iter()
                .map(|path| canonical_or_normalized(path))
                .collect(),
            allow_home,
        }
    }

    fn allows(&self, path: &Path) -> bool {
        // `#strayskillroot`: an installed harness skill tree is never a project,
        // whichever spelling (a `~/.claude/skills` symlink alias or its target)
        // reaches it.
        if is_within_harness_skill_install_dir(path) {
            return false;
        }
        let path = canonical_or_normalized(path);
        if is_within_harness_skill_install_dir(&path) {
            return false;
        }
        (!path.has_root() || path.parent().is_some())
            && !self.temp.contains(&path)
            && (self.home.as_ref() != Some(&path) || self.allow_home || path.join(".git").exists())
    }
}

/// Harness skill/rule install trees, as `(parent, child)` directory-name pairs.
///
/// `#strayskillroot`: `agent-doc skill install` copies the SKILL and its runbooks
/// into these directories. They are installed artifacts, not session documents,
/// and the runbooks carry `<!-- agent:` markers as *documentation*. Before this
/// rule an editor edit of `.claude/skills/agent-doc/runbooks/respond.md` (rewritten
/// by `skill install`) found a stray state-only `runbooks/.agent-doc/` and lazily
/// launched a whole project controller for the skill folder (2026-11-22).
pub const HARNESS_SKILL_INSTALL_DIRS: &[(&str, &str)] = &[
    (".claude", "skills"),
    (".agents", "skills"),
    (".codex", "skills"),
    (".grok", "skills"),
    (".opencode", "skills"),
    (".cursor", "rules"),
];

/// Whether `path` is, or lies inside, a harness skill/rule install directory
/// ([`HARNESS_SKILL_INSTALL_DIRS`]). Purely lexical: callers that may hold a
/// symlink alias check the canonical spelling too.
pub fn is_within_harness_skill_install_dir(path: &Path) -> bool {
    let names: Vec<&std::ffi::OsStr> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    names.windows(2).any(|pair| {
        HARNESS_SKILL_INSTALL_DIRS
            .iter()
            .any(|(parent, child)| pair[0] == *parent && pair[1] == *child)
    })
}

/// Files inside `.agent-doc/` that mark a configured project rather than
/// runtime state some process happened to write there.
pub const PROJECT_MARKER_FILES: &[&str] = &["config.toml", "project.md", "sessions.json"];

/// Whether `dir` is a *marked* agent-doc project: its `.agent-doc/` holds
/// project configuration or a session registry ([`PROJECT_MARKER_FILES`]), or
/// `dir` is itself a git checkout (a repository owns its own project).
///
/// A `.agent-doc/` with none of these is state-only (`state.db`, `logs/`,
/// sockets): evidence that a process once resolved `dir` as a root, not that
/// anyone configured a project there.
pub fn is_marked_project_root(dir: &Path) -> bool {
    let state = dir.join(".agent-doc");
    PROJECT_MARKER_FILES
        .iter()
        .any(|marker| state.join(marker).is_file())
        || dir.join(".git").exists()
}

/// Whether a directory can own an agent-doc project. Filesystem and temp roots
/// are never projects. Home needs an explicit opt-in or its own Git worktree.
/// Harness skill install trees ([`HARNESS_SKILL_INSTALL_DIRS`]) are never
/// projects. These checks apply to the directory itself, including symlink
/// aliases.
pub fn project_root_allowed(path: &Path) -> bool {
    static POLICY: OnceLock<ProjectRootPolicy> = OnceLock::new();
    POLICY
        .get_or_init(|| {
            let mut temp = vec![std::env::temp_dir()];
            #[cfg(unix)]
            temp.extend([PathBuf::from("/tmp"), PathBuf::from("/var/tmp")]);
            ProjectRootPolicy::new(
                user_home(),
                temp,
                std::env::var_os(ALLOW_HOME_ROOT_ENV).as_deref() == Some(std::ffi::OsStr::new("1")),
            )
        })
        .allows(path)
}

/// User-level diagnostics live outside project state. Bounded discovery
/// never redirects logs into the user's state directory.
pub fn user_log_directory() -> Option<PathBuf> {
    if !root_ceiling_directories().is_empty() || std::env::var_os(TEST_RUNTIME_SCOPE_ENV).is_some()
    {
        return None;
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| user_home().map(|home| home.join(".local/state")))?;
    Some(state.join("agent-doc"))
}

/// Walk up the directory tree from `path` to find the directory containing
/// `.agent-doc` (the project root). Relative inputs are first anchored to the
/// process working directory so the returned root is never an empty relative
/// path. Returns `None` if no such ancestor exists.
///
/// `#strayskillroot`: the nearest *marked* project ([`is_marked_project_root`])
/// wins over a nearer state-only `.agent-doc/`, so a stray state dir left in a
/// subdirectory cannot capture that subdirectory's documents away from the
/// enclosing configured project. A state-only directory is still the root when
/// no marked project encloses it. When the walk finds nothing on the path as
/// spelled, it retries on the canonical path, so a symlink alias of a project
/// file (`~/.claude/skills/agent-doc` -> `<project>/.claude/skills/agent-doc`)
/// resolves to that project instead of falling back to the alias's parent.
pub fn find_project_root(path: &Path) -> Option<PathBuf> {
    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let start = if anchored.is_file() {
        anchored.parent()?
    } else {
        anchored.as_path()
    };
    // `#testisolationtests`: never climb above an `AGENT_DOC_ROOT_CEILING_DIRECTORIES`
    // entry (or a test binary's temp root), so a test tempdir cannot adopt
    // `$HOME/.agent-doc` as its project root.
    find_project_root_from_dir(start).or_else(|| {
        let canonical = start.canonicalize().ok()?;
        (canonical != start)
            .then(|| find_project_root_from_dir(&canonical))
            .flatten()
    })
}

fn find_project_root_from_dir(start: &Path) -> Option<PathBuf> {
    let mut nearest_state_only = None;
    for dir in ancestors_within_root_ceiling(start) {
        if !dir.join(".agent-doc").is_dir() || !project_root_allowed(&dir) {
            continue;
        }
        if is_marked_project_root(&dir) {
            return Some(dir);
        }
        nearest_state_only.get_or_insert(dir);
    }
    nearest_state_only
}

/// Canonicalize `path` first, then delegate to [`find_project_root`].
/// Returns `None` if canonicalization fails or no `.agent-doc` ancestor exists.
pub fn find_project_root_canonical(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    find_project_root(&canonical)
}

/// Resolve a path relative to the directory containing `document`, while
/// keeping the result inside the owning agent-doc project.
///
/// The target itself may not exist yet. Existing ancestors are canonicalized
/// so a symlink cannot redirect a new file outside the project root.
pub fn resolve_document_relative_path(document: &Path, relative: &Path) -> Result<PathBuf> {
    resolve_relative_path(document, relative, ProjectPathAnchor::Document)
}

/// Resolve a path relative to the project containing `document`, while keeping
/// the result inside that project.
pub fn resolve_project_relative_path(document: &Path, relative: &Path) -> Result<PathBuf> {
    resolve_relative_path(document, relative, ProjectPathAnchor::Project)
}

/// Base directory for a relative path constrained to an agent-doc project.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectPathAnchor {
    Document,
    Project,
}

/// Resolve a relative path that may carry an explicit `document:` or
/// `project:` anchor. Unprefixed paths use `default_anchor`.
pub fn resolve_anchored_project_path(
    document: &Path,
    configured: &str,
    default_anchor: ProjectPathAnchor,
) -> Result<PathBuf> {
    let (anchor, relative) = if let Some(relative) = configured.strip_prefix("document:") {
        (ProjectPathAnchor::Document, relative)
    } else if let Some(relative) = configured.strip_prefix("project:") {
        (ProjectPathAnchor::Project, relative)
    } else {
        (default_anchor, configured)
    };
    resolve_relative_path(document, Path::new(relative), anchor)
}

fn resolve_relative_path(
    document: &Path,
    relative: &Path,
    anchor: ProjectPathAnchor,
) -> Result<PathBuf> {
    let anchor_name = match anchor {
        ProjectPathAnchor::Document => "document",
        ProjectPathAnchor::Project => "project",
    };
    if relative.is_absolute() {
        bail!("path must be relative to the {anchor_name}");
    }

    let document = document
        .canonicalize()
        .unwrap_or_else(|_| document.to_path_buf());
    let root = find_project_root(&document)
        .with_context(|| format!("failed to find project root for {}", document.display()))?
        .canonicalize()
        .context("failed to canonicalize project root")?;
    let base = match anchor {
        ProjectPathAnchor::Document => document.parent().with_context(|| {
            format!(
                "document has no containing directory: {}",
                document.display()
            )
        })?,
        ProjectPathAnchor::Project => root.as_path(),
    };

    let mut target = base.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => target.push(part),
            Component::ParentDir => {
                if !target.pop() || !target.starts_with(&root) {
                    bail!("{anchor_name}-relative path escapes the project root");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("path must be relative to the {anchor_name}");
            }
        }
    }
    if !target.starts_with(&root) {
        bail!("{anchor_name}-relative path escapes the project root");
    }

    let mut existing = target.as_path();
    while !existing.exists() {
        existing = existing.parent().context("path has no existing ancestor")?;
    }
    let canonical_existing = existing
        .canonicalize()
        .with_context(|| format!("failed to canonicalize {}", existing.display()))?;
    if !canonical_existing.starts_with(&root) {
        bail!("{anchor_name}-relative path resolves outside the project root");
    }
    Ok(target)
}

/// Candidate `<stem>.done.md` archive paths for `file`, from its containing
/// directory through the owning project root.
///
/// This is document-identity policy as well as backlog discovery policy: an
/// editor/controller path transition must not mistake one of these archive
/// companions for a rename of a still-existing canonical document.
pub fn done_archive_candidates(file: &Path) -> Vec<PathBuf> {
    let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) else {
        return Vec::new();
    };
    let archive_name = format!("{stem}.done.md");
    let root = file
        .parent()
        .and_then(find_project_root)
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut dir = file.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        out.push(current.join(&archive_name));
        if current == root {
            break;
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    out
}

/// Whether `candidate` is one of [`done_archive_candidates`] for `file`.
pub fn is_done_archive_candidate(file: &Path, candidate: &Path) -> bool {
    done_archive_candidates(file)
        .iter()
        .any(|archive| archive == candidate)
}

/// Resolve the project-ledger key of a managed document.
///
/// Returns the project root, path hash, and canonical path text, or `None`
/// when the document has no project ledger.
pub fn project_document_state_identity(file: &Path) -> Result<Option<(PathBuf, String, String)>> {
    let Some(root) = find_project_root(file) else {
        return Ok(None);
    };
    let hash = agent_doc_hash::path_hash(file)
        .with_context(|| format!("canonicalize document path for hash: {}", file.display()))?;
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    Ok(Some((root, hash, canonical.to_string_lossy().into_owned())))
}

/// Compute the SHA-256 hex hash used to key per-document state sidecars.
pub fn document_state_hash(doc: &Path) -> Result<String> {
    let canonical = canonical_document_path(doc)?;
    Ok(agent_doc_hash::path_string_hash(
        &canonical.to_string_lossy(),
    ))
}

/// Compute the per-document state hash from an already-resolved path string.
///
/// This avoids filesystem access for paths that no longer exist, such as the
/// old document path during rename recovery.
pub fn document_state_hash_from_str(absolute_path: &str) -> String {
    agent_doc_hash::path_string_hash(absolute_path)
}

/// Compute the path where an older release may have left a markdown snapshot.
///
/// Production state must use the typed ledger. This helper remains only for
/// legacy-residue cleanup and tests. If no `.agent-doc` project root exists, it
/// preserves the historical relative fallback `.agent-doc/snapshots/<hash>.md`.
pub fn snapshot_path_for(doc: &Path) -> Result<PathBuf> {
    let canonical = canonical_document_path(doc)?;
    let filename = format!(
        "{}.md",
        agent_doc_hash::path_string_hash(&canonical.to_string_lossy())
    );
    if let Some(root) = find_project_root(&canonical) {
        return Ok(root.join(SNAPSHOT_DIR).join(filename));
    }
    Ok(PathBuf::from(SNAPSHOT_DIR).join(filename))
}

/// Compute `<project_root>/.agent-doc/locks/<hash>.lock` for a document.
pub fn state_lock_path_for(doc: &Path) -> Result<PathBuf> {
    hashed_state_path(doc, LOCK_DIR, "lock")
}

/// How long one document replacement waits for another to finish. A holder only
/// compares the document and renames one prepared file over it.
const DOCUMENT_REPLACE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Exclude every other agent-doc process while this one compares a document on
/// disk and renames its replacement over it (`#q-a1916b38ef89`).
///
/// Comparing and renaming are two steps. Without this, two writers can both
/// compare the same old document, and the second rename silently discards the
/// first one's change. Prepare the replacement first, then hold the returned
/// file across the compare and the rename only.
pub fn lock_document_replacement(doc: &Path) -> Result<Option<std::fs::File>> {
    lock_document(doc, "replace", DOCUMENT_REPLACE_WAIT, "replacing")
}

/// How long one `agent-doc notify` waits for others on the same document. A
/// holder writes, checkpoints and commits once.
const DOCUMENT_NOTIFY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Exclude every other `agent-doc notify` on this document (`#q-05743df60840`).
///
/// Comparing each write is not enough for them: a commit drops a blockquote that
/// is in the document and not in the baseline, so one notifier's commit could
/// delete a message whose sender had not checkpointed it yet. Hold the returned
/// file across the read, the write, the checkpoint and the commit.
pub fn lock_document_notify(doc: &Path) -> Result<Option<std::fs::File>> {
    lock_document(doc, "notify", DOCUMENT_NOTIFY_WAIT, "notifying")
}

/// Take `<project_root>/.agent-doc/locks/<hash>.<extension>` exclusively. The
/// kernel releases it when the returned file is dropped or its process dies.
///
/// `None` means the document has no `.agent-doc` project, so no other agent-doc
/// process coordinates on it. The extension must not be `lock`, because `gc`
/// deletes old `.lock` files without checking for a holder.
fn lock_document(
    doc: &Path,
    extension: &str,
    wait: std::time::Duration,
    action: &str,
) -> Result<Option<std::fs::File>> {
    let Ok(canonical) = canonical_document_path(doc) else {
        return Ok(None);
    };
    if find_project_root(&canonical).is_none() {
        return Ok(None);
    }
    let path = hashed_state_path(&canonical, LOCK_DIR, extension)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create lock dir {}", parent.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let started = std::time::Instant::now();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(Some(file)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to lock {}", path.display()));
            }
        }
        if started.elapsed() >= wait {
            bail!(
                "another process has been {action} {} for {}s; nothing was written",
                doc.display(),
                wait.as_secs()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Compute `<project_root>/.agent-doc/starting` for a document.
///
/// Returns `None` when `doc` cannot be canonicalized or a root/fallback parent
/// cannot be resolved.
pub fn startup_starting_dir_for(doc: &Path) -> Option<PathBuf> {
    let canonical = doc.canonicalize().ok()?;
    let base =
        find_project_root(&canonical).or_else(|| canonical.parent().map(Path::to_path_buf))?;
    Some(base.join(STARTING_DIR))
}

/// Compute the startup lock filename for a tmux session.
pub fn startup_session_lock_name(session_name: &str) -> String {
    let hash = document_state_hash_from_str(&format!("session:{session_name}"));
    format!("session-{hash}.lock")
}

/// Compute `<project_root>/.agent-doc/starting/<hash>.lock` for a document.
///
/// Returns `None` when the startup directory cannot be resolved. Falls back to
/// hashing the input path text when the document hash cannot be derived from the
/// filesystem.
pub fn startup_document_lock_path_for(doc: &Path) -> Option<PathBuf> {
    let starting_dir = startup_starting_dir_for(doc)?;
    let hash = document_state_hash(doc)
        .unwrap_or_else(|_| document_state_hash_from_str(&doc.to_string_lossy()));
    Some(starting_dir.join(format!("{hash}.lock")))
}

/// Compute `<project_root>/.agent-doc/starting/session-<hash>.lock`.
pub fn startup_session_lock_path_for(doc: &Path, session_name: &str) -> Option<PathBuf> {
    Some(startup_starting_dir_for(doc)?.join(startup_session_lock_name(session_name)))
}

/// Rewrite `file_path` to be relative to `cwd` so a spawned command resolves
/// correctly when its working directory is narrowed to a submodule root.
///
/// When pane cwd resolution narrows to a submodule, a caller's super-root
/// relative path does not resolve inside that cwd. On any filesystem miss or
/// non-descendant path, the original string is returned unchanged.
pub fn rewrite_start_path(file: &Path, cwd: &Path, original: &str) -> String {
    let Ok(abs_file) = std::fs::canonicalize(file) else {
        return original.to_string();
    };
    let Ok(abs_cwd) = std::fs::canonicalize(cwd) else {
        return original.to_string();
    };
    match abs_file.strip_prefix(&abs_cwd) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => original.to_string(),
    }
}

/// The inode a process currently maps via `/proc/<pid>/exe`.
///
/// On Linux this magic symlink resolves to the real on-disk inode of the running
/// executable even after the install path has been replaced. Returns `None`
/// when `/proc` is unavailable, the process is gone, or the stat fails.
pub fn running_exe_inode_for_pid(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;

        std::fs::metadata(format!("/proc/{pid}/exe"))
            .ok()
            .map(|meta| meta.ino())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Inode of the on-disk file at `path`. Returns `None` on non-Unix platforms or
/// any stat error.
/// The build identity of an on-disk or mapped executable, for directional
/// staleness (`#supdirstale`): which file it is, when it was built, and whether
/// the running mapping's file has since been unlinked (replaced on disk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryBuild {
    pub inode: u64,
    /// Modification time in nanoseconds since the Unix epoch, when readable.
    pub modified_nanos: Option<u128>,
    /// `/proc/<pid>/exe` resolves to an inode with no remaining links (or names
    /// it with the compatible ` (deleted)` suffix) — the bytes this process
    /// runs are no longer on disk at that path.
    pub unlinked: bool,
}

fn modified_nanos(meta: &std::fs::Metadata) -> Option<u128> {
    meta.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_nanos())
}

#[cfg(target_os = "linux")]
fn linux_exe_is_unlinked(target: Option<&Path>, link_count: u64) -> bool {
    // procfs normally annotates an unlinked executable with ` (deleted)`, but
    // that presentation is not guaranteed across every backing filesystem.
    // The mapped inode's zero link count is the kernel-level identity proof.
    link_count == 0 || target.is_some_and(|target| target.to_string_lossy().ends_with(" (deleted)"))
}

/// Build identity of the executable at `path`.
pub fn binary_build_for_path(path: &Path) -> Option<BinaryBuild> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let meta = std::fs::metadata(path).ok()?;
        Some(BinaryBuild {
            inode: meta.ino(),
            modified_nanos: modified_nanos(&meta),
            unlinked: false,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Build identity of the executable `pid` is running. `stat` through
/// `/proc/<pid>/exe` reaches the mapped inode even after it was unlinked, so the
/// mtime is that of the bytes actually running.
pub fn running_exe_build_for_pid(pid: u32) -> Option<BinaryBuild> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;

        let exe = format!("/proc/{pid}/exe");
        let meta = std::fs::metadata(&exe).ok()?;
        let target = std::fs::read_link(&exe).ok();
        let unlinked = linux_exe_is_unlinked(target.as_deref(), meta.nlink());
        Some(BinaryBuild {
            inode: meta.ino(),
            modified_nanos: modified_nanos(&meta),
            unlinked,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

pub fn inode_of_path(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        std::fs::metadata(path).ok().map(|meta| meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub fn referenced_markdown_path(current_file: &Path, text: &str) -> Option<PathBuf> {
    referenced_markdown_path_checked(current_file, text)
        .ok()
        .flatten()
}

pub fn referenced_markdown_path_checked(
    current_file: &Path,
    text: &str,
) -> Result<Option<PathBuf>> {
    let current = normalize_path(current_file);
    let project_roots = project_roots_for(current_file);
    for raw in text.split_whitespace() {
        let candidate = raw.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | ':'
            )
        });
        if !candidate.ends_with(".md") {
            continue;
        }

        let path = Path::new(candidate);
        let mut possibilities = Vec::<PathBuf>::new();
        let has_project_prefix = first_component(path).is_some_and(|first| {
            project_roots.iter().any(|root| {
                root.file_name()
                    .is_some_and(|name| Component::Normal(name) == first)
            })
        });
        if path.is_absolute() {
            possibilities.push(path.to_path_buf());
        } else {
            for root in &project_roots {
                if let Some(stripped) = strip_redundant_project_prefix(root, path) {
                    possibilities.push(root.join(stripped));
                }
            }
            for root in &project_roots {
                possibilities.push(root.join(path));
                if let Some(stripped) = strip_redundant_project_prefix(root, path) {
                    possibilities.push(root.join(stripped));
                }
            }
            possibilities.push(
                current_file
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(path),
            );
        }

        let mut fallback = None;
        let mut matched_current = false;
        let mut existing = Vec::new();
        for resolved in possibilities {
            let resolved = normalize_path(&resolved);
            if resolved == current {
                matched_current = true;
                continue;
            }
            if resolved.exists() {
                if !existing.iter().any(|seen| seen == &resolved) {
                    existing.push(resolved);
                }
                continue;
            }
            fallback.get_or_insert(resolved);
        }
        if existing.len() > 1 {
            anyhow::bail!(
                "ambiguous markdown reference `{}` from {} matched multiple project roots: {}",
                candidate,
                current_file.display(),
                existing
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if let Some(resolved) = existing.into_iter().next() {
            return Ok(Some(resolved));
        }
        if has_project_prefix {
            let attempted = fallback
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| candidate.to_string());
            anyhow::bail!(
                "project-prefixed markdown reference `{}` from {} did not resolve to an existing file (first candidate: {})",
                candidate,
                current_file.display(),
                attempted
            );
        }
        if matched_current {
            continue;
        }
        if let Some(resolved) = fallback {
            return Ok(Some(resolved));
        }
    }
    Ok(None)
}

/// Process-local sequence so concurrent [`write_atomic`] calls never collide on
/// the same sibling temp-file name.
static ATOMIC_WRITE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Atomically write `contents` to `path` by writing a sibling temp file and
/// renaming it into place. `rename(2)` on the same filesystem is atomic, so a
/// crash or `execve` mid-write leaves either the previous file or the
/// fully-written new one — never a truncated/0-byte file. Creates the parent
/// directory if missing.
///
/// This is the write counterpart to [`read_optional_text`] and the fix for an
/// interrupted write (e.g. an `auto_install_reexec` recycle killed mid-write)
/// leaving a 0-byte controller-state file that then wedges every future read.
pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent dir for {}", path.display()))?;
    }
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("agent-doc-state");
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{stem}.tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, contents)
        .with_context(|| format!("failed to write temp file {}", tmp.display()))?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        // Best-effort cleanup so a failed rename does not litter temp files;
        // surface (never swallow) the original rename error.
        if let Err(cleanup) = std::fs::remove_file(&tmp) {
            eprintln!(
                "[agent-doc] warning: failed to clean up temp file {} after rename error: {cleanup}",
                tmp.display()
            );
        }
        return Err(err)
            .with_context(|| format!("failed to rename {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

pub fn read_optional_text(path: &Path) -> Result<Option<String>> {
    read_optional(path, |path| std::fs::read_to_string(path))
}

pub fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    read_optional(path, |path| std::fs::read(path))
}

fn read_optional<T, F>(path: &Path, read: F) -> Result<Option<T>>
where
    F: FnOnce(&Path) -> std::io::Result<T>,
{
    match read(path) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Read `path` and parse it with `parse`. Missing → `Ok(None)`. If the file
/// exists but is empty / whitespace-only / fails to parse (a *corrupt* state
/// file — e.g. a 0-byte `controller-state.json` left by a pre-[`write_atomic`]
/// interrupted write or an external truncation), quarantine the bad file by
/// renaming it aside and return `Ok(None)` so the caller reboots from a clean
/// slate instead of wedging on every future read.
///
/// This is the read counterpart to [`write_atomic`] (`#corrupt-state-quarantine`):
/// `write_atomic` stops *new* 0-byte files; this recovers automatically from an
/// *already-corrupt* one, so a partial write no longer manifests as the manual
/// `start "timed out waiting for project controller"` move-aside dance.
pub fn read_valid_or_quarantine<T, F>(path: &Path, parse: F) -> Result<Option<T>>
where
    F: FnOnce(&str) -> Option<T>,
{
    let Some(text) = read_optional_text(path)? else {
        return Ok(None);
    };
    if !text.trim().is_empty()
        && let Some(parsed) = parse(&text)
    {
        return Ok(Some(parsed));
    }
    quarantine_corrupt_file(path)?;
    Ok(None)
}

/// Rename a corrupt state file aside to a sibling `<name>.corrupt-<pid>-<seq>`
/// so it stops wedging reads while remaining available for forensics. A file
/// that raced away (already removed) is treated as success.
pub fn quarantine_corrupt_file(path: &Path) -> Result<()> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("agent-doc-state");
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let quarantine =
        path.with_file_name(format!("{file_name}.corrupt-{}-{seq}", std::process::id()));
    match std::fs::rename(path, &quarantine) {
        Ok(()) => {
            eprintln!(
                "[agent-doc] quarantined corrupt state file {} -> {}",
                path.display(),
                quarantine.display()
            );
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "failed to quarantine corrupt state file {} -> {}",
                path.display(),
                quarantine.display()
            )
        }),
    }
}

/// Preserve a buffer the merge is about to drop to a durable recovery sidecar at
/// `<project_root>/.agent-doc/recovery/<hash>.<pid>-<seq>.md`, so concurrent
/// operator text is recoverable instead of silently lost (`#qftlossdelta`).
/// Written atomically; returns the sidecar path. Best-effort by the caller —
/// this is a safety net alongside, not a replacement for, the merge decision.
pub fn preserve_dropped_operator_buffer(doc: &Path, content: &str) -> Result<PathBuf> {
    let (root, hash) = state_root_and_hash(doc)?;
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = root
        .join(RECOVERY_DIR)
        .join(format!("{hash}.{}-{seq}.md", std::process::id()));
    write_atomic(&path, content.as_bytes())?;
    Ok(path)
}

/// `#emptycanonicaldeadlock`: keep an audit copy of a fresh controller's
/// reseeded canonical that matches no committed revision, at
/// `<project_root>/.agent-doc/recovery/<doc-hash>.reseed-<content-hash>.md`.
///
/// That text is the editor's retained native replica. When the live buffer
/// then wins the registration (`AdoptOperatorBuffer`), text only the replica
/// held would otherwise be gone. The name is content-addressed, so a document
/// that reseeds the same text on every controller recycle writes it once.
/// Returns the sidecar path and whether this call wrote it.
pub fn preserve_unproven_reseed(doc: &Path, content: &str) -> Result<(PathBuf, bool)> {
    let (root, hash) = state_root_and_hash(doc)?;
    let path = root.join(RECOVERY_DIR).join(format!(
        "{hash}.reseed-{}.md",
        agent_doc_hash::short_content_hash(content)
    ));
    if path.exists() {
        return Ok((path, false));
    }
    write_atomic(&path, content.as_bytes())?;
    Ok((path, true))
}

fn first_component(path: &Path) -> Option<Component<'_>> {
    path.components().next()
}

fn strip_redundant_project_prefix(root: &Path, path: &Path) -> Option<PathBuf> {
    let root_name = root.file_name()?;
    let mut components = path.components();
    let Component::Normal(first) = components.next()? else {
        return None;
    };
    if first != root_name {
        return None;
    }
    let stripped = components.as_path();
    (!stripped.as_os_str().is_empty()).then(|| stripped.to_path_buf())
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn same_document_path(left: &Path, right: &Path) -> bool {
    normalize_path(left) == normalize_path(right)
}

fn canonical_document_path(doc: &Path) -> Result<PathBuf> {
    doc.canonicalize()
        .with_context(|| format!("canonicalize document path for hash: {}", doc.display()))
}

fn state_root_and_hash(doc: &Path) -> Result<(PathBuf, String)> {
    let canonical = canonical_document_path(doc)?;
    let hash = agent_doc_hash::path_string_hash(&canonical.to_string_lossy());
    let root = find_project_root(&canonical)
        .unwrap_or_else(|| canonical.parent().unwrap_or(Path::new(".")).to_path_buf());
    Ok((root, hash))
}

fn hashed_state_path(doc: &Path, dir: &str, extension: &str) -> Result<PathBuf> {
    hashed_state_path_with_suffix(doc, dir, extension)
}

fn hashed_state_path_with_suffix(doc: &Path, dir: &str, suffix: &str) -> Result<PathBuf> {
    let (root, hash) = state_root_and_hash(doc)?;
    Ok(root.join(dir).join(format!("{}.{}", hash, suffix)))
}

fn project_roots_for(path: &Path) -> Vec<PathBuf> {
    let start = if path.is_dir() {
        path.to_path_buf()
    } else {
        match path.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Vec::new(),
        }
    };
    ancestors_within_root_ceiling(&start)
        .into_iter()
        .filter(|dir| dir.join(".agent-doc").is_dir())
        .map(|dir| normalize_path(&dir))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn root_policy_blocks_only_the_named_boundaries() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("home");
        let temp = fixture.path().join("temp");
        for dir in [&home, &temp] {
            std::fs::create_dir_all(dir.join("child/.agent-doc")).unwrap();
        }
        let policy = super::ProjectRootPolicy::new(Some(home.clone()), vec![temp.clone()], false);
        assert!(!policy.allows(&home));
        assert!(!policy.allows(&temp));
        assert!(!policy.allows(fixture.path().ancestors().last().unwrap()));
        assert!(policy.allows(&home.join("child")));
        assert!(policy.allows(&temp.join("child")));
        assert!(super::ProjectRootPolicy::new(Some(home.clone()), vec![], true).allows(&home));
        std::fs::create_dir(home.join(".git")).unwrap();
        assert!(policy.allows(&home));
    }

    #[cfg(unix)]
    #[test]
    fn root_policy_rejects_symlinks_to_protected_directories() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("home");
        let alias = fixture.path().join("home-alias");
        std::fs::create_dir_all(home.join("project")).unwrap();
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        let policy = super::ProjectRootPolicy::new(Some(home), vec![], false);
        assert!(!policy.allows(&alias));
        assert!(policy.allows(&alias.join("project")));
    }
    /// `#strayskillroot`: a state-only `.agent-doc/` (no config, no session
    /// registry, no checkout) inside an installed skill folder never becomes the
    /// root; its documents resolve to the enclosing configured project.
    #[test]
    fn stray_state_only_dir_in_skill_folder_resolves_to_enclosing_project() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
        std::fs::write(project.join(".agent-doc/config.toml"), "").unwrap();
        let runbooks = project.join(".claude/skills/agent-doc/runbooks");
        std::fs::create_dir_all(runbooks.join(".agent-doc/logs")).unwrap();
        std::fs::write(runbooks.join(".agent-doc/state.db"), "").unwrap();
        let doc = runbooks.join("respond.md");
        std::fs::write(&doc, "<!-- agent:exchange -->\n").unwrap();

        assert_eq!(super::find_project_root(&doc), Some(project.clone()));
        assert!(!super::project_root_allowed(&runbooks));
        // Even a configured `.agent-doc/` cannot make an install tree a project.
        std::fs::write(runbooks.join(".agent-doc/config.toml"), "").unwrap();
        assert_eq!(super::find_project_root(&doc), Some(project));
        for (parent, child) in super::HARNESS_SKILL_INSTALL_DIRS {
            let installed = fixture.path().join(format!("x/{parent}/{child}/agent-doc"));
            assert!(super::is_within_harness_skill_install_dir(&installed));
        }
        assert!(!super::is_within_harness_skill_install_dir(
            &fixture.path().join("x/.claude/settings")
        ));
        assert!(!super::is_within_harness_skill_install_dir(
            &fixture.path().join("x/skills/.claude")
        ));
    }

    /// With no skill tree involved, the nearest *marked* project still wins over
    /// a nearer state-only directory, and a nested configured project (or a
    /// nested checkout) keeps resolving to itself.
    #[test]
    fn marked_project_wins_over_nearer_state_only_dir() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
        std::fs::write(project.join(".agent-doc/config.toml"), "").unwrap();

        let stray = project.join("memory");
        std::fs::create_dir_all(stray.join(".agent-doc/logs")).unwrap();
        assert_eq!(
            super::find_project_root(&stray.join("note.md")),
            Some(project.clone())
        );

        for (name, marker) in [
            ("configured", ".agent-doc/config.toml"),
            ("described", ".agent-doc/project.md"),
            ("registered", ".agent-doc/sessions.json"),
        ] {
            let nested = project.join("src").join(name);
            std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
            std::fs::write(nested.join(marker), "").unwrap();
            assert_eq!(
                super::find_project_root(&nested.join("plan.md")),
                Some(nested.clone()),
                "{marker} marks a real nested project"
            );
        }
        let checkout = project.join("src/checkout");
        std::fs::create_dir_all(checkout.join(".agent-doc")).unwrap();
        std::fs::write(checkout.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(
            super::find_project_root(&checkout.join("plan.md")),
            Some(checkout)
        );
    }

    /// A state-only directory with no marked project above it is still a root:
    /// bare fixtures and unconfigured standalone projects keep resolving.
    #[test]
    fn state_only_dir_without_marked_ancestor_still_resolves() {
        let fixture = tempfile::tempdir().unwrap();
        let outer = fixture.path().join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(outer.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(inner.join(".agent-doc")).unwrap();
        assert_eq!(
            super::find_project_root(&inner.join("plan.md")),
            Some(inner)
        );
        assert_eq!(
            super::find_project_root(&outer.join("plan.md")),
            Some(outer)
        );
    }

    /// A symlink alias of a project's skill folder (`~/.claude/skills/agent-doc`
    /// -> `<project>/.claude/skills/agent-doc`) resolves to the project through
    /// the canonical path instead of finding nothing, which used to send callers
    /// to the alias's parent and create a stray state dir there.
    #[cfg(unix)]
    #[test]
    fn symlinked_skill_alias_resolves_to_the_target_project() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let skill = project.join(".claude/skills/agent-doc");
        std::fs::create_dir_all(skill.join("runbooks")).unwrap();
        std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
        std::fs::write(project.join(".agent-doc/config.toml"), "").unwrap();
        std::fs::write(skill.join("runbooks/respond.md"), "").unwrap();
        let user_skills = fixture.path().join("home/.claude/skills");
        std::fs::create_dir_all(&user_skills).unwrap();
        std::os::unix::fs::symlink(&skill, user_skills.join("agent-doc")).unwrap();

        let alias_doc = user_skills.join("agent-doc/runbooks/respond.md");
        assert_eq!(
            super::find_project_root(&alias_doc).map(|root| root.canonicalize().unwrap()),
            Some(project.canonicalize().unwrap())
        );
    }

    use super::{
        document_state_hash, document_state_hash_from_str, find_project_root, inode_of_path,
        preserve_dropped_operator_buffer, preserve_unproven_reseed, quarantine_corrupt_file,
        read_optional, read_valid_or_quarantine, referenced_markdown_path,
        referenced_markdown_path_checked, rewrite_start_path, running_exe_inode_for_pid,
        same_document_path, snapshot_path_for, startup_document_lock_path_for,
        startup_session_lock_name, startup_session_lock_path_for, startup_starting_dir_for,
        state_lock_path_for, write_atomic,
    };
    use std::path::Path;

    /// `#q-a1916b38ef89`: compare-then-rename under the replacement lock never
    /// loses an update, whichever writer gets there first.
    #[test]
    fn document_replacement_lock_makes_compare_and_rename_one_step() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "0").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut landed = 0;
                    while landed < 25 {
                        let base = std::fs::read_to_string(&doc).unwrap();
                        let next = (base.parse::<u32>().unwrap() + 1).to_string();
                        let _replacing = super::lock_document_replacement(&doc).unwrap().unwrap();
                        if std::fs::read_to_string(&doc).unwrap() == base {
                            write_atomic(&doc, next.as_bytes()).unwrap();
                            landed += 1;
                        }
                    }
                });
            }
        });
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), "100");
    }

    #[test]
    fn a_document_outside_a_project_has_no_replacement_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = tmp.path().join("plain.md");
        std::fs::write(&doc, "x").unwrap();
        assert!(super::lock_document_replacement(&doc).unwrap().is_none());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_atomic_creates_parent_and_writes_contents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("nested/dir/state.json");
        write_atomic(&path, b"{\"k\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"k\":1}");
    }

    // #corrupt-state-quarantine

    #[test]
    fn read_valid_or_quarantine_missing_is_none_no_side_effect() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("controller-state.json");
        let got: Option<String> = read_valid_or_quarantine(&path, |s| Some(s.to_string())).unwrap();
        assert!(got.is_none());
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
    }

    #[test]
    fn read_valid_or_quarantine_valid_returns_parsed_and_keeps_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("controller-state.json");
        std::fs::write(&path, "42").unwrap();
        let got: Option<u32> = read_valid_or_quarantine(&path, |s| s.trim().parse().ok()).unwrap();
        assert_eq!(got, Some(42));
        assert!(path.exists(), "valid file must be left intact");
    }

    #[test]
    fn read_valid_or_quarantine_zero_byte_quarantines_and_returns_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("controller-state.json");
        std::fs::write(&path, "").unwrap(); // 0-byte, the classic wedge
        let got: Option<u32> = read_valid_or_quarantine(&path, |s| s.trim().parse().ok()).unwrap();
        assert!(got.is_none(), "empty state must not parse");
        assert!(!path.exists(), "0-byte file must be moved aside");
        let quarantined: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(quarantined.len(), 1, "exactly one quarantine sibling");
    }

    #[test]
    fn read_valid_or_quarantine_unparseable_quarantines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("controller-state.json");
        std::fs::write(&path, "{not json").unwrap();
        let got: Option<u32> = read_valid_or_quarantine(&path, |s| s.trim().parse().ok()).unwrap();
        assert!(got.is_none());
        assert!(!path.exists(), "corrupt file must be moved aside");
    }

    #[test]
    fn quarantine_corrupt_file_missing_is_ok() {
        let tmp = tempfile::TempDir::new().unwrap();
        // A file that raced away is treated as success (idempotent recovery).
        quarantine_corrupt_file(&tmp.path().join("gone.json")).unwrap();
    }

    #[test]
    fn preserve_dropped_operator_buffer_writes_recovery_sidecar() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();
        let path =
            preserve_dropped_operator_buffer(&doc, "operator text that would be lost").unwrap();
        assert!(path.exists(), "recovery sidecar must be written");
        assert!(
            path.to_string_lossy().contains("/.agent-doc/recovery/"),
            "sidecar under .agent-doc/recovery: {}",
            path.display()
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "operator text that would be lost"
        );
    }

    #[test]
    fn preserve_unproven_reseed_is_content_addressed_and_written_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();
        let (path, wrote) = preserve_unproven_reseed(&doc, "replica-only text").unwrap();
        assert!(wrote);
        assert!(path.to_string_lossy().contains("/.agent-doc/recovery/"));
        assert!(path.to_string_lossy().contains(".reseed-"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replica-only text");
        let (again, wrote_again) = preserve_unproven_reseed(&doc, "replica-only text").unwrap();
        assert_eq!(again, path);
        assert!(!wrote_again, "the same reseed is preserved once");
        let (other, _) = preserve_unproven_reseed(&doc, "different text").unwrap();
        assert_ne!(other, path);
    }

    #[test]
    fn write_atomic_overwrites_existing_and_leaves_no_temp_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.json");
        write_atomic(&path, b"old").unwrap();
        write_atomic(&path, b"new-longer-content").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "new-longer-content"
        );
        // No sibling ".state.json.tmp-*" temp files should survive a successful write.
        let leftover = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp-"));
        assert!(!leftover, "temp file leaked after atomic write");
    }

    #[cfg(unix)]
    #[test]
    fn inode_of_path_reads_existing_file_inode() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("binary");
        std::fs::write(&path, b"agent-doc").unwrap();

        assert_eq!(
            inode_of_path(&path),
            Some(std::fs::metadata(&path).unwrap().ino())
        );
        assert_eq!(inode_of_path(&tmp.path().join("missing")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_exe_inode_for_pid_reads_current_process_inode() {
        use std::os::unix::fs::MetadataExt;

        let expected = std::fs::metadata(format!("/proc/{}/exe", std::process::id()))
            .unwrap()
            .ino();

        assert_eq!(
            running_exe_inode_for_pid(std::process::id()),
            Some(expected)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_exe_unlinked_detection_uses_inode_link_count_as_primary_proof() {
        assert!(crate::linux_exe_is_unlinked(
            Some(Path::new("/tmp/agent-doc")),
            0
        ));
        assert!(crate::linux_exe_is_unlinked(
            Some(Path::new("/tmp/agent-doc (deleted)")),
            1
        ));
        assert!(!crate::linux_exe_is_unlinked(
            Some(Path::new("/tmp/agent-doc")),
            1
        ));
        assert!(!crate::linux_exe_is_unlinked(None, 1));
    }

    #[test]
    fn read_optional_returns_none_on_not_found() {
        let value: Option<String> = read_optional(Path::new("missing"), |_| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        })
        .unwrap();
        assert!(value.is_none());
    }

    #[test]
    fn read_optional_preserves_other_errors() {
        let err = read_optional::<String, _>(Path::new("denied"), |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        let message = err.to_string().to_ascii_lowercase();
        assert!(
            message.contains("permission denied"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn document_state_hash_uses_canonical_path_string() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = tmp.path().join("doc.md");
        std::fs::write(&doc, "# doc\n").unwrap();
        let canonical = doc.canonicalize().unwrap();

        assert_eq!(
            document_state_hash(&doc).unwrap(),
            document_state_hash_from_str(&canonical.to_string_lossy())
        );
    }

    #[test]
    fn same_document_path_matches_equal_unresolved_paths() {
        assert!(same_document_path(
            Path::new("/tmp/agent-doc-same.md"),
            Path::new("/tmp/agent-doc-same.md")
        ));
        assert!(!same_document_path(
            Path::new("/tmp/agent-doc-left.md"),
            Path::new("/tmp/agent-doc-right.md")
        ));
    }

    #[test]
    fn snapshot_path_uses_project_root_when_available() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("nested").join("doc.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "# doc\n").unwrap();
        let hash = document_state_hash(&doc).unwrap();

        assert_eq!(
            snapshot_path_for(&doc).unwrap(),
            tmp.path()
                .join(".agent-doc")
                .join("snapshots")
                .join(format!("{hash}.md"))
        );
    }

    #[test]
    fn project_root_from_relative_file_is_absolute_and_non_empty() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("agent-doc-fs-relative-root")
            .tempdir_in(&cwd)
            .unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("nested").join("session.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(&doc, "# session\n").unwrap();
        let relative_doc = doc.strip_prefix(&cwd).unwrap();

        let root = find_project_root(relative_doc).unwrap();

        assert!(root.is_absolute(), "root should be absolute: {root:?}");
        assert!(!root.as_os_str().is_empty());
        assert_eq!(root, tmp.path().canonicalize().unwrap());
    }

    #[test]
    fn snapshot_path_preserves_relative_fallback_without_project_root() {
        let Some(tmp) = temp_dir_without_agent_doc_ancestor() else {
            return;
        };
        let doc = tmp.path().join("doc.md");
        std::fs::write(&doc, "# doc\n").unwrap();
        let hash = document_state_hash(&doc).unwrap();

        assert_eq!(
            snapshot_path_for(&doc).unwrap(),
            Path::new(".agent-doc")
                .join("snapshots")
                .join(format!("{hash}.md"))
        );
    }

    fn temp_dir_without_agent_doc_ancestor() -> Option<tempfile::TempDir> {
        for base in [
            std::path::PathBuf::from("/var/tmp"),
            std::path::PathBuf::from("/dev/shm"),
            std::env::temp_dir(),
        ] {
            if !base.is_dir() || has_agent_doc_ancestor(&base) {
                continue;
            }
            if let Ok(dir) = tempfile::Builder::new()
                .prefix("agent-doc-fs-no-root")
                .tempdir_in(base)
            {
                return Some(dir);
            }
        }
        None
    }

    fn has_agent_doc_ancestor(path: &Path) -> bool {
        let Ok(mut current) = path.canonicalize() else {
            return false;
        };
        loop {
            if current.join(".agent-doc").is_dir() {
                return true;
            }
            if !current.pop() {
                return false;
            }
        }
    }

    #[test]
    fn document_state_paths_share_hash_and_project_root() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("doc.md");
        std::fs::write(&doc, "# doc\n").unwrap();
        let hash = document_state_hash(&doc).unwrap();
        let agent_doc = tmp.path().join(".agent-doc");

        assert_eq!(
            state_lock_path_for(&doc).unwrap(),
            agent_doc.join("locks").join(format!("{hash}.lock"))
        );
    }

    #[test]
    fn startup_lock_paths_use_project_starting_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "content").unwrap();

        let starting_dir = startup_starting_dir_for(&doc).unwrap();
        assert_eq!(starting_dir, tmp.path().join(".agent-doc/starting"));

        let doc_hash = document_state_hash(&doc).unwrap();
        assert_eq!(
            startup_document_lock_path_for(&doc).unwrap(),
            starting_dir.join(format!("{doc_hash}.lock"))
        );
        assert_eq!(
            startup_session_lock_path_for(&doc, "session-a").unwrap(),
            starting_dir.join(startup_session_lock_name("session-a"))
        );
    }

    #[test]
    fn rewrite_start_path_narrows_to_submodule_relative() {
        let tmp = tempfile::TempDir::new().unwrap();
        let super_root = tmp.path();
        let sub_root = super_root.join("src").join("sub");
        let tasks_dir = sub_root.join("tasks");
        std::fs::create_dir_all(&tasks_dir).unwrap();
        let doc = tasks_dir.join("foo.md");
        std::fs::write(&doc, "# foo\n").unwrap();

        let rewritten = rewrite_start_path(&doc, &sub_root, "src/sub/tasks/foo.md");

        assert_eq!(
            rewritten,
            format!("tasks{}foo.md", std::path::MAIN_SEPARATOR)
        );
    }

    #[test]
    fn rewrite_start_path_noops_when_file_path_is_already_cwd_relative() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let doc = root.join("plan.md");
        std::fs::write(&doc, "# plan\n").unwrap();

        assert_eq!(rewrite_start_path(&doc, root, "plan.md"), "plan.md");
    }

    #[test]
    fn rewrite_start_path_falls_back_when_canonicalize_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ghost = tmp.path().join("does-not-exist.md");

        assert_eq!(
            rewrite_start_path(&ghost, tmp.path(), "does-not-exist.md"),
            "does-not-exist.md"
        );
    }

    #[test]
    fn rewrite_start_path_falls_back_when_file_not_under_cwd() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outside = tmp.path().join("outside.md");
        std::fs::write(&outside, "# outside\n").unwrap();
        let unrelated_cwd = tempfile::TempDir::new().unwrap();

        assert_eq!(
            rewrite_start_path(&outside, unrelated_cwd.path(), "outside.md"),
            "outside.md"
        );
    }

    #[test]
    fn referenced_markdown_path_ignores_self_reference() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        let file = dir.path().join("tasks/plan.md");
        std::fs::write(&file, "# plan\n").unwrap();
        assert_eq!(
            referenced_markdown_path(&file, "Update tasks/plan.md before closing"),
            None
        );
    }

    #[test]
    fn referenced_markdown_path_finds_other_doc_reference() {
        let file = Path::new("/tmp/tasks/plan.md");
        let path = referenced_markdown_path(file, "Follow tasks/other-plan.md next").unwrap();
        assert!(path.ends_with("tasks/other-plan.md"));
    }

    #[test]
    fn referenced_markdown_path_strips_redundant_project_prefix() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("agent-loop");
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(root.join("tasks/agent-doc")).unwrap();
        let current = root.join("tasks/software/tmux-router.md");
        let target = root.join("tasks/agent-doc/agent-doc-bugs2.md");
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::write(&current, "# source\n").unwrap();
        std::fs::write(&target, "# bugs\n").unwrap();

        let resolved = referenced_markdown_path(
            &current,
            "Add to the backlog of agent-loop/tasks/agent-doc/agent-doc-bugs2.md",
        )
        .unwrap();

        assert_eq!(resolved, target.canonicalize().unwrap());
    }

    #[test]
    fn referenced_markdown_path_resolves_parent_project_prefix_from_nested_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("agent-loop");
        let nested = root.join("src/session-share");
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(root.join("tasks/agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join("tasks/agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join("tasks")).unwrap();
        let current = nested.join("tasks/root.md");
        let parent_target = root.join("tasks/agent-doc/agent-doc-bugs2.md");
        let nested_target = nested.join("tasks/agent-doc/agent-doc-bugs2.md");
        std::fs::write(&current, "# root\n").unwrap();
        std::fs::write(&parent_target, "# parent bugs\n").unwrap();
        std::fs::write(&nested_target, "# nested bugs\n").unwrap();

        let resolved = referenced_markdown_path_checked(
            &current,
            "Add to the backlog of agent-loop/tasks/agent-doc/agent-doc-bugs2.md",
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved, parent_target.canonicalize().unwrap());
    }

    #[test]
    fn referenced_markdown_path_fails_on_ambiguous_nested_task_tree() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("agent-loop");
        let nested = root.join("src/session-share");
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(root.join("tasks/agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join("tasks/agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join("tasks")).unwrap();
        let current = nested.join("tasks/root.md");
        std::fs::write(&current, "# root\n").unwrap();
        std::fs::write(
            root.join("tasks/agent-doc/agent-doc-bugs2.md"),
            "# parent bugs\n",
        )
        .unwrap();
        std::fs::write(
            nested.join("tasks/agent-doc/agent-doc-bugs2.md"),
            "# nested bugs\n",
        )
        .unwrap();

        let err = referenced_markdown_path_checked(
            &current,
            "Add to the backlog of tasks/agent-doc/agent-doc-bugs2.md",
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("ambiguous markdown reference"),
            "{err:#}"
        );
    }

    #[test]
    fn referenced_markdown_path_fails_missing_project_prefixed_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("agent-loop");
        let nested = root.join("src/session-share");
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join("tasks")).unwrap();
        let current = nested.join("tasks/root.md");
        std::fs::write(&current, "# root\n").unwrap();

        let err = referenced_markdown_path_checked(
            &current,
            "Add to the backlog of agent-loop/tasks/agent-doc/missing.md",
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("project-prefixed markdown reference"),
            "{err:#}"
        );
    }
}

use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Agent instruction surfaces (`#hookhashanchortags`)
//
// Lives here, once, because two consumers need the same answer: the
// `PreToolUse` coined-id guard and the post-commit `session-check` guard. Two
// copies of "which files define anchors" is exactly the drift this codebase
// keeps paying for -- the wording gets consolidated while the predicate quietly
// diverges -- so the file set has one home and both callers read it.
// ---------------------------------------------------------------------------

/// Glob-free list of the project's agent instruction surfaces.
///
/// Root instruction files, the runbook and spec directories, and every
/// installed harness skill directory. These are where agent-doc-style anchors
/// are DEFINED, so an id found here names a documented rule rather than
/// invented work.
pub fn instruction_surface_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ["AGENTS.md", "CLAUDE.md", "SKILL.md", "SPEC.md"]
        .iter()
        .map(|name| root.join(name))
        .collect();

    fn markdown_in(files: &mut Vec<PathBuf>, dir: PathBuf) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) == Some("md") {
                files.push(path);
            }
        }
    }

    markdown_in(&mut files, root.join("runbooks"));
    markdown_in(&mut files, root.join("specs"));
    for skills_dir in [
        root.join(".claude/skills"),
        root.join(".codex/skills"),
        root.join(".opencode/skills"),
    ] {
        let Ok(entries) = std::fs::read_dir(&skills_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            files.push(entry.path().join("SKILL.md"));
            markdown_in(&mut files, entry.path().join("runbooks"));
        }
    }
    markdown_in(&mut files, root.join(".cursor/rules"));
    files.extend(submodule_instruction_files(root));
    files
}

/// Root instruction files of the git submodules this project declares.
///
/// A superproject's own surfaces do not define the anchors its submodules
/// document. In this repo `#ci-no-closeout-wait` and `#deploy-just-do-it` are
/// agent-doc *development* rules that live only in `src/agent-doc/AGENTS.md` and
/// never ship in the installed SKILL, so a response citing one was reported as
/// coining an id even after `#hookhashanchortags` landed.
///
/// Deliberately bounded on two axes, because this feeds a `PreToolUse` hook and
/// this superproject declares 70 submodules:
///
/// - only paths declared in `.gitmodules`, never a directory walk;
/// - only each submodule's ROOT instruction files, never its runbooks or specs,
///   which is where the bulk of the bytes live.
///
/// A path that is absolute or escapes the root is skipped: `.gitmodules` is
/// tracked content, and a surface set is not the place to follow it outward.
fn submodule_instruction_files(root: &Path) -> Vec<PathBuf> {
    let Ok(config) = std::fs::read_to_string(root.join(".gitmodules")) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for line in config.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "path" {
            continue;
        }
        let relative = Path::new(value.trim());
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            continue;
        }
        let submodule = root.join(relative);
        files.extend(
            ["AGENTS.md", "CLAUDE.md", "SKILL.md"]
                .iter()
                .map(|name| submodule.join(name)),
        );
    }
    files
}

/// Anchors defined by the project's agent instruction surfaces.
///
/// Best-effort by construction: a file that will not read contributes nothing.
/// That is the right failure direction here — this set only ever *widens* what
/// is allowed, so an unreadable instruction file costs a false block at worst,
/// never a missed one. It is the mirror image of `known_ids_for_document`,
/// which fails closed because it is the primary ledger.
pub fn instruction_surface_anchors(root: &Path) -> BTreeSet<String> {
    let mut anchors = source_anchors();
    for file in instruction_surface_files(root) {
        if let Ok(content) = std::fs::read_to_string(&file) {
            anchors.extend(agent_doc_turn::coined_ids::extract_tags(&content));
        }
    }
    anchors
}

static SOURCE_ANCHORS: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Register the anchors agent-doc's OWN Rust comments define (GH 92).
///
/// A large share of the project's vocabulary is defined in `///`/`//!` doc
/// comments (`#coinedguardledgerasymmetry` lives in `done_archive.rs`), and the
/// markdown surfaces above never see it — so citing the codebase's own anchor
/// was reported as coining one, in every project, including ones that do not
/// carry agent-doc's source at all. The binary's build script extracts those
/// tokens from the same source set its build identity hashes and the binary
/// registers them here once at startup. Unregistered (unit tests, the cdylib)
/// means "no source anchors", which only ever narrows what is allowed.
pub fn register_source_anchors(tokens: &'static str) {
    let _ = SOURCE_ANCHORS.set(tokens);
}

/// Anchors registered via [`register_source_anchors`], parsed through the one
/// tag grammar (`extract_tags`) so the build script cannot define a looser one.
pub fn source_anchors() -> BTreeSet<String> {
    SOURCE_ANCHORS
        .get()
        .map(|tokens| agent_doc_turn::coined_ids::extract_tags(tokens))
        .unwrap_or_default()
}

/// Every markdown file in the project's own tracked-work namespace.
///
/// The one walk shared by the cross-document guards (transfer evidence and
/// coined-id citation): hidden dirs, `node_modules`, and `target` are skipped,
/// and a nested directory with its own `.agent-doc/` or `.git` is a different
/// project whose ledger is not this one's.
pub fn project_markdown_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') || name == "node_modules" || name == "target" {
                    continue;
                }
                if path.join(".agent-doc").is_dir() || path.join(".git").exists() {
                    continue;
                }
                dirs.push(path);
            } else if file_type.is_file()
                && path.extension().and_then(|extension| extension.to_str()) == Some("md")
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// Session documents under `root`: project markdown whose frontmatter declares
/// `agent_doc_session:` (GH 92).
///
/// An id tracked in a SIBLING session document is a reference, not invented
/// work — one blocker is routinely reached from several documents, and the
/// standing rule is to track a decision once. Only the first few KiB of each
/// file are read to test the frontmatter, so a tree of thousands of plain
/// markdown files costs a directory walk, not a content read. Callers run this
/// lazily, only once something is already about to be reported.
pub fn project_session_documents(root: &Path) -> Vec<PathBuf> {
    use std::io::Read;
    const FRONTMATTER_PROBE_BYTES: usize = 4096;
    project_markdown_files(root)
        .into_iter()
        .filter(|path| {
            let Ok(file) = std::fs::File::open(path) else {
                return false;
            };
            let mut head = Vec::with_capacity(FRONTMATTER_PROBE_BYTES);
            if file
                .take(FRONTMATTER_PROBE_BYTES as u64)
                .read_to_end(&mut head)
                .is_err()
            {
                return false;
            }
            is_session_frontmatter(&String::from_utf8_lossy(&head))
        })
        .collect()
}

fn is_session_frontmatter(head: &str) -> bool {
    let Some(body) = head
        .strip_prefix("---\n")
        .or_else(|| head.strip_prefix("---\r\n"))
    else {
        return false;
    };
    for line in body.lines() {
        if line.trim_end() == "---" {
            return false;
        }
        if line.starts_with("agent_doc_session:") {
            return true;
        }
    }
    false
}
#[cfg(test)]
mod instruction_surface_tests {
    use super::*;

    /// GH 92: sibling session documents are found by frontmatter, a nested
    /// project and hidden/build dirs are not walked, and a plain markdown file
    /// that merely mentions the key in its body is not a session document.
    #[test]
    fn project_session_documents_finds_siblings_by_frontmatter_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let session = "---\nagent_doc_session: abc\n---\n\nbody\n";
        std::fs::create_dir_all(root.join("tasks/pmt2")).unwrap();
        std::fs::write(root.join("tasks/pmt2/offline-mode.md"), session).unwrap();
        std::fs::write(root.join("tasks/a.md"), session).unwrap();
        std::fs::write(
            root.join("tasks/notes.md"),
            "# notes\nagent_doc_session: not frontmatter\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tasks/other-front.md"),
            "---\ntitle: x\n---\nagent_doc_session: after fence\n",
        )
        .unwrap();
        for skipped in ["node_modules", "target", ".hidden", "nested", "submodule"] {
            std::fs::create_dir_all(root.join(skipped)).unwrap();
            std::fs::write(root.join(skipped).join("doc.md"), session).unwrap();
        }
        std::fs::create_dir_all(root.join("nested/.agent-doc")).unwrap();
        std::fs::write(root.join("submodule/.git"), "gitdir: ../.git/modules/x\n").unwrap();

        let found = project_session_documents(root);
        assert_eq!(
            found,
            vec![
                root.join("tasks/a.md"),
                root.join("tasks/pmt2/offline-mode.md")
            ]
        );
    }

    #[test]
    fn anchors_come_from_every_instruction_surface() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("AGENTS.md"), "rule (`#fromagents`)\n").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "rule (`#fromclaude`)\n").unwrap();
        std::fs::create_dir_all(root.join("runbooks")).unwrap();
        std::fs::write(root.join("runbooks/commit.md"), "`#fromrunbook`\n").unwrap();
        std::fs::create_dir_all(root.join("specs")).unwrap();
        std::fs::write(root.join("specs/07-commands.md"), "`#fromspec`\n").unwrap();
        std::fs::create_dir_all(root.join(".claude/skills/agent-doc/runbooks")).unwrap();
        std::fs::write(
            root.join(".claude/skills/agent-doc/SKILL.md"),
            "`#fromskill`\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".claude/skills/agent-doc/runbooks/respond.md"),
            "`#fromskillrunbook`\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".cursor/rules")).unwrap();
        std::fs::write(root.join(".cursor/rules/agent-doc.md"), "`#fromcursor`\n").unwrap();

        let anchors = instruction_surface_anchors(root);
        for expected in [
            "fromagents",
            "fromclaude",
            "fromrunbook",
            "fromspec",
            "fromskill",
            "fromskillrunbook",
            "fromcursor",
        ] {
            assert!(
                anchors.contains(expected),
                "missing {expected}: {anchors:?}"
            );
        }
    }

    /// Best-effort by construction: this set only ever WIDENS what a guard
    /// allows, so an unreadable or absent surface must degrade to "no anchors"
    /// rather than erroring. A directory where a file belongs is the nastiest
    /// version of that.
    #[test]
    fn an_unreadable_surface_contributes_nothing_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("AGENTS.md")).unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "`#stillfound`\n").unwrap();

        let anchors = instruction_surface_anchors(dir.path());
        assert!(anchors.contains("stillfound"), "{anchors:?}");
    }

    /// `#anchorsubmodulesurfaces`: a superproject does not define the anchors its
    /// submodules document. Confirmed live — `#ci-no-closeout-wait` is an
    /// agent-doc development rule that exists only in `src/agent-doc/AGENTS.md`
    /// and nowhere under the agent-loop root.
    #[test]
    fn anchors_include_declared_submodule_instruction_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("AGENTS.md"), "`#fromsuperproject`\n").unwrap();
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"src/agent-doc\"]\n\tpath = src/agent-doc\n\turl = git@example.test:a.git\n\
             [submodule \"src/other\"]\n\tpath = src/other\n\turl = git@example.test:b.git\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src/agent-doc")).unwrap();
        std::fs::write(
            root.join("src/agent-doc/AGENTS.md"),
            "External CI is observed (`#cinocloseoutwait`)\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src/other")).unwrap();
        std::fs::write(root.join("src/other/SKILL.md"), "`#fromothersub`\n").unwrap();

        let anchors = instruction_surface_anchors(root);
        assert!(anchors.contains("fromsuperproject"), "{anchors:?}");
        assert!(anchors.contains("cinocloseoutwait"), "{anchors:?}");
        assert!(anchors.contains("fromothersub"), "{anchors:?}");
    }

    /// Only the submodule's ROOT instruction files are read. Its runbooks and
    /// specs are where the bytes are, and this feeds a hook that runs on every
    /// Edit.
    #[test]
    fn submodule_runbooks_and_specs_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitmodules"), "\tpath = sub\n").unwrap();
        std::fs::create_dir_all(root.join("sub/runbooks")).unwrap();
        std::fs::create_dir_all(root.join("sub/specs")).unwrap();
        std::fs::write(root.join("sub/AGENTS.md"), "`#subroot`\n").unwrap();
        std::fs::write(root.join("sub/runbooks/commit.md"), "`#subrunbook`\n").unwrap();
        std::fs::write(root.join("sub/specs/07.md"), "`#subspec`\n").unwrap();

        let anchors = instruction_surface_anchors(root);
        assert!(anchors.contains("subroot"), "{anchors:?}");
        assert!(!anchors.contains("subrunbook"), "{anchors:?}");
        assert!(!anchors.contains("subspec"), "{anchors:?}");
    }

    /// `.gitmodules` is tracked content; a surface set must not follow it out of
    /// the project.
    #[test]
    fn a_submodule_path_escaping_the_root_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "`#outsidetheroot`\n").unwrap();
        std::fs::write(
            root.join(".gitmodules"),
            "\tpath = ../\n\tpath = /etc\n\tpath = sub\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/AGENTS.md"), "`#insidetheroot`\n").unwrap();

        let anchors = instruction_surface_anchors(&root);
        assert!(anchors.contains("insidetheroot"), "{anchors:?}");
        assert!(!anchors.contains("outsidetheroot"), "{anchors:?}");
    }

    /// A project with no `.gitmodules` behaves exactly as before.
    #[test]
    fn a_project_without_submodules_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "`#onlysurface`\n").unwrap();
        let anchors = instruction_surface_anchors(dir.path());
        assert_eq!(anchors.len(), 1, "{anchors:?}");
        assert!(anchors.contains("onlysurface"));
    }

    #[test]
    fn an_empty_project_yields_no_anchors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(instruction_surface_anchors(dir.path()).is_empty());
    }

    /// Only Markdown is read from the surface directories, so a stray script or
    /// binary in `runbooks/` cannot inject an anchor.
    #[test]
    fn only_markdown_is_read_from_surface_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("runbooks")).unwrap();
        std::fs::write(dir.path().join("runbooks/notes.txt"), "`#notmarkdown`\n").unwrap();
        std::fs::write(dir.path().join("runbooks/real.md"), "`#ismarkdown`\n").unwrap();

        let anchors = instruction_surface_anchors(dir.path());
        assert!(anchors.contains("ismarkdown"), "{anchors:?}");
        assert!(!anchors.contains("notmarkdown"), "{anchors:?}");
    }
}

#[cfg(test)]
mod done_archive_candidate_tests {
    use super::*;

    #[test]
    fn candidates_cover_the_document_directory_through_the_project_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(root.join("tasks/nested")).unwrap();
        let document = root.join("tasks/nested/session.md");

        assert_eq!(
            done_archive_candidates(&document),
            vec![
                root.join("tasks/nested/session.done.md"),
                root.join("tasks/session.done.md"),
                root.join("session.done.md"),
            ],
        );
        assert!(is_done_archive_candidate(
            &document,
            &root.join("tasks/session.done.md"),
        ));
        assert!(!is_done_archive_candidate(
            &document,
            &root.join("tasks/other.done.md"),
        ));
    }

    #[test]
    fn an_independent_done_document_keeps_its_own_identity() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let document = dir.path().join("session.done.md");

        assert!(!is_done_archive_candidate(&document, &document));
        assert_eq!(
            done_archive_candidates(&document),
            vec![dir.path().join("session.done.done.md")],
        );
    }
}
