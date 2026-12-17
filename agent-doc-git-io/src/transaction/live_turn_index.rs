//! Recover the real-index alignment of a scheduled exact-path commit.
//!
//! Git's ref and index are independent files. Before moving the ref, persist
//! the intended commit and the old and prepared index digests. A same-file
//! link proves ownership of Git's index.lock, and the separate index-scoped
//! lease distinguishes a live attempt from an interrupted one.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use agent_doc_hash::bytes_hash;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    CommitTransactionError, command_stdout, ensure_live_turn_git_available,
    git_output_or_transaction_error,
};

#[derive(Deserialize, Serialize)]
struct IndexIntent {
    commit: String,
    relative_path: String,
    original_hash: String,
    #[serde(default)]
    original_entry_hash: Option<String>,
    prepared_hash: String,
}

struct IndexPaths {
    index: PathBuf,
    lock: PathBuf,
    owner: PathBuf,
    intent: PathBuf,
    lease: PathBuf,
}

impl IndexPaths {
    fn resolve(git_root: &Path) -> Result<Self> {
        let index = PathBuf::from(command_stdout(
            Command::new("git").current_dir(git_root).args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index",
            ]),
            "resolve real Git index",
        )?);
        let sibling = |suffix: &str| {
            let mut path = index.as_os_str().to_os_string();
            path.push(suffix);
            PathBuf::from(path)
        };
        Ok(Self {
            lock: sibling(".lock"),
            owner: sibling(".agent-doc-prepared"),
            intent: sibling(".agent-doc-intent"),
            lease: sibling(".agent-doc-lease"),
            index,
        })
    }

    fn acquire(&self) -> Result<File, CommitTransactionError> {
        let lease = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lease)
            .map_err(fatal)?;
        fs2::FileExt::try_lock_exclusive(&lease).map_err(|error| lock_error(error, &self.lease))?;
        Ok(lease)
    }

    fn owns_lock(&self) -> io::Result<bool> {
        match same_file::is_same_file(&self.owner, &self.lock) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            result => result,
        }
    }

    fn release_owned_lock(&self) -> Result<()> {
        if self.owns_lock()? {
            remove_if_present(&self.lock)?;
        }
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        self.release_owned_lock()?;
        remove_if_present(&self.intent)?;
        remove_if_present(&self.owner)?;
        Ok(())
    }

    fn recover_locked(&self, git_root: &Path) -> Result<(), CommitTransactionError> {
        let intent: IndexIntent = match File::open(&self.intent) {
            Ok(file) => serde_json::from_reader(file).map_err(fatal)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Any attempt that reached the ref comparison first persisted
                // its intent. A bare owned lock can only be preparation.
                return self.clear().map_err(fatal);
            }
            Err(error) => return Err(fatal(error)),
        };
        let head = command_stdout(
            git(git_root).args(["rev-parse", "--verify", "HEAD"]),
            "read HEAD for live-turn index recovery",
        )
        .map_err(fatal)?;
        if head != intent.commit {
            let ancestry = git(git_root)
                .args(["merge-base", "--is-ancestor", &intent.commit, &head])
                .status()
                .map_err(fatal)?;
            match ancestry.code() {
                Some(1) => return self.clear().map_err(fatal),
                Some(0) => {}
                _ => {
                    return Err(fatal(anyhow::anyhow!(
                        "cannot determine whether the scheduled commit landed ({ancestry})",
                    )));
                }
            }
        }
        if !index_entry_differs(git_root, &head, &intent.relative_path)? {
            return self.clear().map_err(fatal);
        }
        // Git can acquire this lock only after a human removed our interrupted
        // lock. Reacquire from the same owned file before reading the index that
        // may now contain fresh staging.
        ensure_live_turn_git_available(git_root).map_err(fatal)?;
        if !self.owns_lock().map_err(fatal)? {
            let link = fs::hard_link(&self.owner, &self.lock);
            link.map_err(|error| lock_error(error, &self.lock))?;
        }
        if let Err(error) = self.recover_owned_index(git_root, &head, &intent) {
            if let Err(cleanup) = self.release_owned_lock() {
                return Err(fatal(anyhow::anyhow!(
                    "{error:?}; could not release the owned Git index lock: {cleanup:#}"
                )));
            }
            return Err(error);
        }
        self.clear().map_err(fatal)
    }

    fn recover_owned_index(
        &self,
        git_root: &Path,
        head: &str,
        intent: &IndexIntent,
    ) -> Result<(), CommitTransactionError> {
        // Recheck the target under Git's lock. In particular, a Git command may
        // have staged the committed entry while we were acquiring the lock.
        let observed = command_stdout(
            git(git_root).args(["rev-parse", "--verify", "HEAD"]),
            "confirm HEAD under the Git index lock",
        )
        .map_err(fatal)?;
        if observed != head {
            return Err(CommitTransactionError::RetryableHeadMoved {
                detail: format!(
                    "HEAD changed during live-turn index recovery: {head} → {observed}"
                ),
            });
        }
        let path = &intent.relative_path;
        if !index_entry_differs(git_root, head, path)? {
            return Ok(());
        }
        if head != intent.commit
            && git_differs(git(git_root).args([
                "--literal-pathspecs",
                "diff",
                "--quiet",
                &intent.commit,
                head,
                "--",
                path,
            ]))?
        {
            return Err(self.changed_index(intent, "HEAD changed the published document entry"));
        }
        if index_bytes_hash(&self.index)? == intent.original_hash {
            if index_bytes_hash(&self.owner)? != intent.prepared_hash {
                return Err(
                    self.changed_index(intent, "the prepared index no longer matches its intent")
                );
            }
            return self.install().map_err(fatal);
        }
        let original_entry_matches = match &intent.original_entry_hash {
            Some(hash) => index_entry_hash(git_root, path)? == *hash,
            // Older intents did not record the entry. Their single Git parent
            // is still the source from which preparation checked that entry.
            None => !index_entry_differs(git_root, &format!("{}^", intent.commit), path)?,
        };
        if !original_entry_matches {
            return Err(self.changed_index(
                intent,
                "the document's index entry changed after publication",
            ));
        }

        let dir = self.index.parent().unwrap_or(git_root);
        let temp = tempfile::tempdir_in(dir).map_err(fatal)?;
        let repaired = temp.path().join("index");
        fs::copy(&self.index, &repaired).map_err(fatal)?;
        git_output_or_transaction_error(
            git(git_root)
                .env("GIT_INDEX_FILE", &repaired)
                .args([
                    "--literal-pathspecs",
                    "reset",
                    "--no-refresh",
                    &intent.commit,
                    "--",
                    path,
                ])
                .output()
                .map_err(fatal)?,
            "align the interrupted document entry in a copy of the current Git index",
        )?;
        OpenOptions::new()
            .write(true)
            .open(&repaired)
            .and_then(|file| file.sync_all())
            .map_err(fatal)?;
        // Keep the proved lock intact through this replacement. If we stop
        // before the rename, the original prepared bytes are still recoverable.
        if !self.owns_lock().map_err(fatal)? {
            return Err(fatal(anyhow::anyhow!(
                "scheduled recovery lost its real index lock",
            )));
        }
        fs::rename(&repaired, &self.index).map_err(fatal)?;
        sync_parent(&self.index).map_err(fatal)
    }

    fn install(&self) -> Result<()> {
        anyhow::ensure!(
            self.owns_lock()?,
            "scheduled commit lost its real index lock"
        );
        fs::rename(&self.lock, &self.index)
            .context("align real Git index from the persisted scheduled-commit intent")?;
        sync_parent(&self.index)
    }

    fn changed_index(&self, intent: &IndexIntent, reason: &str) -> CommitTransactionError {
        fatal(anyhow::anyhow!(
            "{reason}; index recovery left later staging intact. Inspect the staged change for {:?} in Git, then finish or unstage that change before retrying (intent: {})",
            intent.relative_path,
            self.intent.display(),
        ))
    }
}

/// Cheap when no scheduled index publication is outstanding. Both ordinary
/// closeout and another scheduled commit cross this recovery boundary before
/// starting their own Git transaction.
pub(super) fn recover(git_root: &Path) -> Result<(), CommitTransactionError> {
    let paths = IndexPaths::resolve(git_root).map_err(fatal)?;
    if !paths.owner.try_exists().map_err(fatal)? && !paths.intent.try_exists().map_err(fatal)? {
        return Ok(());
    }
    let _lease = paths.acquire()?;
    paths.recover_locked(git_root)
}

pub fn recover_live_turn_index(git_root: &Path) -> Result<()> {
    recover(git_root)
        .map_err(|error| anyhow::anyhow!("recover scheduled document index: {error:?}"))
}

pub(super) struct PreparedRealIndex {
    paths: IndexPaths,
    _lease: File,
    ref_may_have_moved: bool,
}

impl PreparedRealIndex {
    pub(super) fn new(
        git_root: &Path,
        expected: &str,
        commit: &str,
        rel_path: &str,
        cacheinfo: &str,
    ) -> Result<Self, CommitTransactionError> {
        let paths = IndexPaths::resolve(git_root).map_err(fatal)?;
        let lease = paths.acquire()?;
        paths.recover_locked(git_root)?;
        let prepared = Self {
            paths,
            _lease: lease,
            ref_may_have_moved: false,
        };
        let mut owner = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&prepared.paths.owner)
            .map_err(fatal)?;
        fs::hard_link(&prepared.paths.owner, &prepared.paths.lock)
            .map_err(|error| lock_error(error, &prepared.paths.lock))?;
        if index_entry_differs(git_root, expected, rel_path)? {
            return Err(fatal(anyhow::anyhow!(
                "live-turn commit requires the document's real-index entry to match its Git parent",
            )));
        }
        let original_hash = index_bytes_hash(&prepared.paths.index)?;
        let index_mode = fs::metadata(&prepared.paths.index)
            .map_err(fatal)?
            .permissions();
        owner.set_permissions(index_mode).map_err(fatal)?;
        let dir = prepared.paths.index.parent().unwrap_or(git_root);
        let temp = tempfile::tempdir_in(dir).map_err(fatal)?;
        let temp_index = temp.path().join("index");
        fs::copy(&prepared.paths.index, &temp_index).map_err(fatal)?;
        git_output_or_transaction_error(
            git(git_root)
                .env("GIT_INDEX_FILE", &temp_index)
                .args(["update-index", "--cacheinfo", cacheinfo])
                .output()
                .map_err(fatal)?,
            "prepare real index",
        )?;
        io::copy(&mut File::open(&temp_index).map_err(fatal)?, &mut owner)
            .and_then(|_| owner.sync_all())
            .map_err(fatal)?;
        let intent = IndexIntent {
            commit: commit.to_owned(),
            relative_path: rel_path.to_owned(),
            original_hash,
            original_entry_hash: Some(index_entry_hash(git_root, rel_path)?),
            prepared_hash: index_bytes_hash(&temp_index)?,
        };
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(fatal)?;
        serde_json::to_writer(file.as_file_mut(), &intent).map_err(fatal)?;
        file.flush()
            .and_then(|_| file.as_file().sync_all())
            .map_err(fatal)?;
        file.persist(&prepared.paths.intent).map_err(fatal)?;
        sync_parent(&prepared.paths.intent).map_err(fatal)?;
        Ok(prepared)
    }

    pub(super) fn begin_ref_update(&mut self) {
        self.ref_may_have_moved = true;
    }

    pub(super) fn ref_declined(&mut self) -> Result<()> {
        self.ref_may_have_moved = false;
        self.paths.clear()
    }

    pub(super) fn publish(&mut self) -> Result<()> {
        self.paths.install()?;
        self.ref_may_have_moved = false;
        self.paths.clear()
    }
}

impl Drop for PreparedRealIndex {
    fn drop(&mut self) {
        if !self.ref_may_have_moved
            && let Err(error) = self.paths.clear()
        {
            eprintln!("[commit] could not clean up the scheduled index preparation: {error:#}");
        }
    }
}

fn git(git_root: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(git_root).env("GIT_OPTIONAL_LOCKS", "0");
    git
}

fn index_entry_differs(
    git_root: &Path,
    head: &str,
    rel_path: &str,
) -> Result<bool, CommitTransactionError> {
    git_differs(git(git_root).args([
        "--literal-pathspecs",
        "diff",
        "--cached",
        "--quiet",
        head,
        "--",
        rel_path,
    ]))
}

fn git_differs(command: &mut Command) -> Result<bool, CommitTransactionError> {
    let status = command.status().map_err(fatal)?;
    match status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(fatal(anyhow::anyhow!(
            "could not compare real-index document entry ({status})"
        ))),
    }
}

fn index_entry_hash(git_root: &Path, rel_path: &str) -> Result<String, CommitTransactionError> {
    let output = git_output_or_transaction_error(
        git(git_root)
            .args([
                "--literal-pathspecs",
                "ls-files",
                "-v",
                "--stage",
                "-z",
                "--",
                rel_path,
            ])
            .output()
            .map_err(fatal)?,
        "read the real-index document entry",
    )?;
    Ok(bytes_hash(&output.stdout))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn index_bytes_hash(path: &Path) -> Result<String, CommitTransactionError> {
    Ok(bytes_hash(&fs::read(path).map_err(fatal)?))
}

fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _path = path;
    Ok(())
}

fn fatal(error: impl Into<anyhow::Error>) -> CommitTransactionError {
    CommitTransactionError::Fatal(error.into())
}

fn lock_error(error: io::Error, path: &Path) -> CommitTransactionError {
    if matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::WouldBlock
    ) || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
    {
        return CommitTransactionError::RetryableIndexLock {
            phase: "prepare or recover real index",
            detail: format!("{}: {error}", path.display()),
        };
    }
    fatal(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(repo: &Path, args: &[&str]) -> String {
        command_stdout(Command::new("git").current_dir(repo).args(args), "test git").unwrap()
    }

    fn leave_interrupted_commit() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "Test"]);
        run(root, &["config", "user.email", "test@example.org"]);
        run(root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("session.md"), "old queue\n").unwrap();
        fs::write(root.join("second.md"), "second original\n").unwrap();
        run(root, &["add", "session.md", "second.md"]);
        run(root, &["commit", "-qm", "old"]);
        let parent = run(root, &["rev-parse", "HEAD"]);
        fs::write(root.join("session.md"), "new queue\n").unwrap();
        run(root, &["add", "session.md"]);
        let new_blob = run(root, &["rev-parse", ":session.md"]);
        let tree = run(root, &["write-tree"]);
        let commit = run(root, &["commit-tree", &tree, "-p", &parent, "-m", "new"]);
        run(root, &["reset", "-q", "--", "session.md"]);
        fs::write(root.join("unrelated"), "operator staging\n").unwrap();
        run(root, &["add", "unrelated"]);

        let mut prepared = PreparedRealIndex::new(
            root,
            &parent,
            &commit,
            "session.md",
            &format!("100644,{new_blob},session.md"),
        )
        .unwrap();
        prepared.begin_ref_update();
        run(root, &["update-ref", "HEAD", &commit, &parent]);
        // End at the recorded crash boundary. The process lease is released,
        // leaving the durable intent and lock exactly as on abrupt exit.
        drop(prepared);
        repo
    }

    #[test]
    fn live_turn_index_recovers_an_interrupted_ref_update_only_with_owned_lock() {
        let repo = leave_interrupted_commit();
        let root = repo.path();
        let paths = IndexPaths::resolve(root).unwrap();
        assert!(paths.owns_lock().unwrap());
        assert_eq!(run(root, &["show", ":session.md"]), "old queue");
        fs::remove_file(&paths.lock).unwrap();
        fs::write(&paths.lock, "foreign lock").unwrap();
        assert!(matches!(
            recover(root),
            Err(CommitTransactionError::RetryableIndexLock { .. })
        ));
        assert_eq!(fs::read_to_string(&paths.lock).unwrap(), "foreign lock");
        fs::remove_file(&paths.lock).unwrap();
        recover(root).unwrap();
        assert_eq!(run(root, &["show", ":session.md"]), "new queue");
        assert_eq!(run(root, &["diff", "--cached", "--name-only"]), "unrelated");
        assert_eq!(run(root, &["show", ":unrelated"]), "operator staging");
        assert!(!paths.intent.exists() && !paths.owner.exists() && !paths.lock.exists());
    }

    #[test]
    fn live_turn_index_recovery_preserves_later_operator_staging() {
        let repo = leave_interrupted_commit();
        let root = repo.path();
        let paths = IndexPaths::resolve(root).unwrap();
        fs::remove_file(&paths.lock).unwrap();
        fs::write(root.join("session.md"), "later operator stage\n").unwrap();
        run(root, &["add", "session.md"]);
        let before = fs::read(&paths.index).unwrap();
        assert!(matches!(
            recover(root),
            Err(CommitTransactionError::Fatal(_))
        ));
        assert_eq!(fs::read(&paths.index).unwrap(), before);
        assert!(!paths.lock.exists());
        assert!(paths.intent.exists());
        run(root, &["reset", "-q", "--", "session.md"]);
        recover(root).unwrap();
        assert!(!paths.intent.exists());
    }

    #[test]
    fn live_turn_index_recovery_repairs_only_its_entry_after_unrelated_staging() {
        let repo = leave_interrupted_commit();
        let root = repo.path();
        let paths = IndexPaths::resolve(root).unwrap();
        fs::remove_file(&paths.lock).unwrap();
        fs::write(root.join("unrelated"), "new unrelated staging\n").unwrap();
        run(root, &["add", "unrelated"]);
        fs::write(root.join("unrelated"), "unrelated working edit\n").unwrap();

        let second = root.join("second.md");
        fs::write(&second, "second closeout response\n").unwrap();
        super::super::stage_and_commit_exact_paths_once(
            root,
            &second,
            Some("second closeout response\n"),
            &[],
            "close another document",
        )
        .unwrap();
        assert_eq!(run(root, &["show", ":session.md"]), "new queue");
        assert_eq!(
            run(root, &["show", "HEAD:second.md"]),
            "second closeout response"
        );
        assert_eq!(run(root, &["diff", "--cached", "--name-only"]), "unrelated");
        assert_eq!(run(root, &["show", ":unrelated"]), "new unrelated staging");
        assert_eq!(
            fs::read_to_string(root.join("unrelated")).unwrap(),
            "unrelated working edit\n",
        );
        assert!(!paths.intent.exists() && !paths.owner.exists() && !paths.lock.exists());
    }
}
