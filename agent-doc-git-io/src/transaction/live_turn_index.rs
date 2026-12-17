//! Prepare and recover the real index for exact-path commits.
//!
//! Git's ref and index are independent files. Both publication paths hold
//! Git's index.lock and persist an intent before advancing the ref. Scheduled
//! publication records ownership before acquiring the native lock so its
//! recovery lease can prove an interrupted lock even during preparation.
//! Ordinary closeout uses Git's native lock lifetime and can resume after
//! Git's stale lock has been cleared.

use std::cell::Cell;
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
    original_hash: Option<String>,
    #[serde(default)]
    original_entry_hash: Option<String>,
    prepared_hash: String,
    #[serde(default)]
    additional_entries: Vec<IndexTarget>,
    #[serde(default)]
    native_closeout: bool,
}

#[derive(Deserialize, Serialize)]
struct IndexTarget {
    path: String,
    original_entry_hash: String,
}

impl IndexIntent {
    fn targets(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        std::iter::once((
            self.relative_path.as_str(),
            self.original_entry_hash.as_deref(),
        ))
        .chain(self.additional_entries.iter().map(|entry| {
            (
                entry.path.as_str(),
                Some(entry.original_entry_hash.as_str()),
            )
        }))
    }

    fn paths(&self) -> impl Iterator<Item = &str> {
        self.targets().map(|(path, _)| path)
    }
}

struct IndexPaths {
    index: PathBuf,
    lock: PathBuf,
    owner: PathBuf,
    scheduled_owner: PathBuf,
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
            scheduled_owner: sibling(".agent-doc-scheduled-owner"),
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
        owns_index_lock(&self.owner, &self.lock)
    }

    fn owns_scheduled_lock(&self) -> io::Result<bool> {
        owns_index_lock(&self.scheduled_owner, &self.lock)
    }

    fn clear_scheduled_owner(&self) -> Result<()> {
        if self.scheduled_owner.try_exists()? {
            // Persist removal of the native lock before forgetting which
            // inode owns it.
            sync_parent(&self.scheduled_owner)?;
            remove_if_present(&self.scheduled_owner)?;
        }
        Ok(())
    }

    fn release_owned_lock(&self) -> Result<()> {
        if self.owns_lock()? {
            remove_if_present(&self.lock)?;
        }
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        let owns_lock = self.owns_lock()? || self.owns_scheduled_lock()?;
        remove_if_present(&self.intent)?;
        remove_if_present(&self.owner)?;
        if owns_lock {
            remove_if_present(&self.lock)?;
        }
        self.clear_scheduled_owner()?;
        Ok(())
    }

    fn recover_locked(&self, git_root: &Path) -> Result<(), CommitTransactionError> {
        let intent: IndexIntent = match File::open(&self.intent) {
            Ok(file) => serde_json::from_reader(file).map_err(fatal)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.owns_scheduled_lock().map_err(fatal)? {
                    // The scheduled lease has been recovered and no ref could
                    // move before the intent was durable.
                    return self.clear().map_err(fatal);
                }
                self.clear_scheduled_owner().map_err(fatal)?;
                // A lone prepared link may remain from older cleanup. Clear
                // it under the real lock to exclude native closeout.
                return match fs::hard_link(&self.owner, &self.lock) {
                    Ok(()) => self.clear().map_err(fatal),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(lock_error(error, &self.lock)),
                };
            }
            Err(error) => return Err(fatal(error)),
        };
        // Native closeout owns no advisory lease. Its lock might still belong
        // to the closeout process, so only Git's stale-lock handling can clear
        // it. The persisted intent remains authoritative after it is gone.
        if intent.native_closeout && self.lock.try_exists().map_err(fatal)? {
            return Err(index_lock_held(&self.lock));
        }
        let head = crate::ref_cas::observe_ref(&crate::ref_cas::GitRefKey::new(git_root, "HEAD"))
            .map_err(|error| {
            fatal(anyhow::anyhow!("observe HEAD for index recovery: {error}"))
        })?;
        if head == crate::ref_cas::ZERO_OID {
            return self.clear().map_err(fatal);
        }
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
                        "cannot determine whether the exact-path commit landed ({ancestry})",
                    )));
                }
            }
        }
        if !index_entries_differ(git_root, &head, intent.paths())? {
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
                    "HEAD changed during exact-path index recovery: {head} → {observed}"
                ),
            });
        }
        if !index_entries_differ(git_root, head, intent.paths())? {
            return Ok(());
        }
        if head != intent.commit
            && git_differs(
                git(git_root)
                    .args([
                        "--literal-pathspecs",
                        "diff",
                        "--quiet",
                        &intent.commit,
                        head,
                        "--",
                    ])
                    .args(intent.paths()),
            )?
        {
            return Err(self.changed_index(intent, "HEAD changed a published index entry"));
        }
        if optional_index_bytes_hash(&self.index)? == intent.original_hash {
            if index_bytes_hash(&self.owner)? != intent.prepared_hash {
                return Err(
                    self.changed_index(intent, "the prepared index no longer matches its intent")
                );
            }
            return self.install().map_err(fatal);
        }
        for (path, original_entry_hash) in intent.targets() {
            if !index_entries_differ(git_root, head, [path])? {
                continue;
            }
            let original_entry_matches = match original_entry_hash {
                Some(hash) => index_entry_hash(git_root, path)? == hash,
                // Older scheduled intents did not record the entry. Their
                // parent is the source from which preparation checked it.
                None => !index_entries_differ(git_root, &format!("{}^", intent.commit), [path])?,
            };
            if !original_entry_matches {
                return Err(self.changed_index(
                    intent,
                    &format!("the index entry for {path:?} changed after publication"),
                ));
            }
        }

        let dir = self.index.parent().unwrap_or(git_root);
        let temp = tempfile::tempdir_in(dir).map_err(fatal)?;
        let repaired = temp.path().join("index");
        copy_index_with_timestamp(&self.index, &repaired).map_err(fatal)?;
        git_output_or_transaction_error(
            git(git_root)
                .env("GIT_INDEX_FILE", &repaired)
                .args([
                    "--literal-pathspecs",
                    "reset",
                    "--no-refresh",
                    &intent.commit,
                    "--",
                ])
                .args(intent.paths())
                .output()
                .map_err(fatal)?,
            "align interrupted paths in a copy of the current Git index",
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
                "exact-path recovery lost its real index lock",
            )));
        }
        fs::rename(&repaired, &self.index).map_err(fatal)?;
        sync_parent(&self.index).map_err(fatal)
    }

    fn install(&self) -> Result<()> {
        install_index(&self.owner, &self.lock, &self.index)
    }

    fn changed_index(&self, intent: &IndexIntent, reason: &str) -> CommitTransactionError {
        fatal(anyhow::anyhow!(
            "{reason}; index recovery left later staging intact. Inspect the staged changes for {:?} in Git, then finish or unstage them before retrying (intent: {})",
            intent.paths().collect::<Vec<_>>(),
            self.intent.display(),
        ))
    }
}

/// Cheap when no exact-path index publication is outstanding. Both ordinary
/// closeout and another scheduled commit cross this recovery boundary before
/// starting their own Git transaction.
pub(super) fn recover(git_root: &Path) -> Result<(), CommitTransactionError> {
    let paths = IndexPaths::resolve(git_root).map_err(fatal)?;
    if !paths.owner.try_exists().map_err(fatal)?
        && !paths.intent.try_exists().map_err(fatal)?
        && !paths.scheduled_owner.try_exists().map_err(fatal)?
    {
        return Ok(());
    }
    let _lease = paths.acquire()?;
    paths.recover_locked(git_root)
}

pub fn recover_live_turn_index(git_root: &Path) -> Result<()> {
    recover(git_root).map_err(|error| anyhow::anyhow!("recover exact-path Git index: {error:?}"))
}

pub(super) struct PreparedRealIndex {
    paths: IndexPaths,
    owner: tempfile::NamedTempFile,
    _scheduled_recovery_lease: Option<File>,
    scheduled_owner_linked: bool,
    intent_written: bool,
    owner_linked: bool,
    ref_may_have_moved: Cell<bool>,
}

impl PreparedRealIndex {
    pub(super) fn new(
        git_root: &Path,
        scheduled_parent: Option<&str>,
        commit: &str,
        cacheinfos: &[(String, String)],
    ) -> Result<Self, CommitTransactionError> {
        let mut prepared = Self::lock_for_preparation(git_root, scheduled_parent.is_some())?;
        let [primary, additional @ ..] = cacheinfos else {
            return Err(fatal(anyhow::anyhow!("exact path selection is empty")));
        };
        if let Some(expected) = scheduled_parent
            && index_entries_differ(git_root, expected, [primary.0.as_str()])?
        {
            return Err(fatal(anyhow::anyhow!(
                "live-turn commit requires the document's real-index entry to match its Git parent",
            )));
        }
        let original_hash = optional_index_bytes_hash(&prepared.paths.index)?;
        let original_entry_hash = Some(index_entry_hash(git_root, &primary.0)?);
        let additional_entries = additional
            .iter()
            .map(|(path, _)| {
                Ok(IndexTarget {
                    path: path.clone(),
                    original_entry_hash: index_entry_hash(git_root, path)?,
                })
            })
            .collect::<Result<Vec<_>, CommitTransactionError>>()?;
        fill_owned_index(
            git_root,
            &prepared.paths.index,
            prepared.owner.as_file_mut(),
            cacheinfos,
        )?;
        let intent = IndexIntent {
            commit: commit.to_owned(),
            relative_path: primary.0.clone(),
            original_hash,
            original_entry_hash,
            prepared_hash: index_bytes_hash(prepared.owner.path())?,
            additional_entries,
            native_closeout: scheduled_parent.is_none(),
        };
        let dir = prepared.paths.index.parent().unwrap_or(git_root);
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(fatal)?;
        serde_json::to_writer(file.as_file_mut(), &intent).map_err(fatal)?;
        file.flush()
            .and_then(|_| file.as_file().sync_all())
            .map_err(fatal)?;
        file.persist_noclobber(&prepared.paths.intent)
            .map_err(fatal)?;
        prepared.intent_written = true;
        fs::hard_link(prepared.owner.path(), &prepared.paths.owner).map_err(fatal)?;
        prepared.owner_linked = true;
        sync_parent(&prepared.paths.intent).map_err(fatal)?;
        Ok(prepared)
    }

    fn lock_for_preparation(
        git_root: &Path,
        scheduled: bool,
    ) -> Result<Self, CommitTransactionError> {
        let paths = IndexPaths::resolve(git_root).map_err(fatal)?;
        let lease = if scheduled {
            let lease = paths.acquire()?;
            paths.recover_locked(git_root)?;
            Some(lease)
        } else {
            None
        };
        let dir = paths.index.parent().unwrap_or(git_root);
        let owner = tempfile::NamedTempFile::new_in(dir).map_err(fatal)?;
        let mut prepared = Self {
            paths,
            owner,
            _scheduled_recovery_lease: lease,
            scheduled_owner_linked: false,
            intent_written: false,
            owner_linked: false,
            ref_may_have_moved: Cell::new(false),
        };
        if scheduled {
            fs::hard_link(prepared.owner.path(), &prepared.paths.scheduled_owner).map_err(fatal)?;
            prepared.scheduled_owner_linked = true;
            sync_parent(&prepared.paths.scheduled_owner).map_err(fatal)?;
        }
        fs::hard_link(prepared.owner.path(), &prepared.paths.lock)
            .map_err(|error| lock_error(error, &prepared.paths.lock))?;
        if prepared.paths.intent.try_exists().map_err(fatal)?
            || prepared.paths.owner.try_exists().map_err(fatal)?
        {
            return Err(index_lock_held(&prepared.paths.intent));
        }
        Ok(prepared)
    }

    pub(super) fn begin_ref_update(&self) -> Result<()> {
        anyhow::ensure!(
            self.paths.owns_lock()?,
            "exact-path commit lost its real Git index lock before publication"
        );
        self.ref_may_have_moved.set(true);
        Ok(())
    }

    pub(super) fn ref_declined(&mut self) -> Result<()> {
        self.ref_may_have_moved.set(false);
        self.clear()
    }

    pub(super) fn publish(&mut self) -> Result<()> {
        self.paths.install()?;
        self.clear()?;
        self.ref_may_have_moved.set(false);
        Ok(())
    }

    fn clear(&mut self) -> Result<()> {
        if owns_index_lock(self.owner.path(), &self.paths.lock)? {
            if self.intent_written {
                remove_if_present(&self.paths.intent)?;
                self.intent_written = false;
            }
            if self.owner_linked {
                remove_if_present(&self.paths.owner)?;
                self.owner_linked = false;
            }
            remove_if_present(&self.paths.lock)?;
        }
        if self.scheduled_owner_linked {
            self.paths.clear_scheduled_owner()?;
            self.scheduled_owner_linked = false;
        }
        Ok(())
    }
}

impl Drop for PreparedRealIndex {
    fn drop(&mut self) {
        if !self.ref_may_have_moved.get()
            && let Err(error) = self.clear()
        {
            eprintln!("[commit] could not clean up the exact-path index preparation: {error:#}");
        }
    }
}

fn fill_owned_index(
    git_root: &Path,
    index: &Path,
    owner: &mut File,
    cacheinfos: &[(String, String)],
) -> Result<(), CommitTransactionError> {
    let dir = index.parent().unwrap_or(git_root);
    let temp = tempfile::tempdir_in(dir).map_err(fatal)?;
    let temp_index = temp.path().join("index");
    match copy_index_with_timestamp(index, &temp_index) {
        Ok(metadata) => owner
            .set_permissions(metadata.permissions())
            .map_err(fatal)?,
        // On the first commit Git can create an index with no previous file.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(fatal(error)),
    }
    let mut command = git(git_root);
    command
        .env("GIT_INDEX_FILE", &temp_index)
        .args(["update-index", "--add"]);
    for (_, cacheinfo) in cacheinfos {
        command.args(["--cacheinfo", cacheinfo]);
    }
    git_output_or_transaction_error(command.output().map_err(fatal)?, "prepare real index")?;
    let mut prepared = File::open(&temp_index).map_err(fatal)?;
    let timestamp = prepared
        .metadata()
        .and_then(|file| file.modified())
        .map_err(fatal)?;
    io::copy(&mut prepared, owner)
        .and_then(|_| owner.set_modified(timestamp))
        .and_then(|_| owner.sync_all())
        .map_err(fatal)?;
    Ok(())
}

fn copy_index_with_timestamp(source: &Path, destination: &Path) -> io::Result<fs::Metadata> {
    let mut source = File::open(source)?;
    let metadata = source.metadata()?;
    let mut destination = File::create(destination)?;
    io::copy(&mut source, &mut destination)?;
    // Git compares its index timestamp with cached worktree stats to decide
    // which entries need hashing. A newer copy can hide a same-timestamp edit.
    destination.set_modified(metadata.modified()?)?;
    destination.set_permissions(metadata.permissions())?;
    Ok(metadata)
}

fn owns_index_lock(owner: &Path, lock: &Path) -> io::Result<bool> {
    match same_file::is_same_file(owner, lock) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result,
    }
}

fn install_index(owner: &Path, lock: &Path, index: &Path) -> Result<()> {
    anyhow::ensure!(
        owns_index_lock(owner, lock)?,
        "exact-path commit lost its real Git index lock"
    );
    let temp = tempfile::tempdir_in(index.parent().context("Git index has no parent")?)?;
    let aligned = temp.path().join("index");
    fs::hard_link(owner, &aligned)?;
    // Keep the native lock until the shared intent and prepared link have
    // been cleared, so a publisher cannot clean up the next transaction's
    // journal. The scheduled lock proof survives that cleanup.
    fs::rename(aligned, index).context("install the prepared Git index")?;
    sync_parent(index)
}

fn git(git_root: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(git_root).env("GIT_OPTIONAL_LOCKS", "0");
    git
}

fn index_entries_differ<'a>(
    git_root: &Path,
    head: &str,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<bool, CommitTransactionError> {
    git_differs(
        git(git_root)
            .args([
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--quiet",
                head,
                "--",
            ])
            .args(paths),
    )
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

fn optional_index_bytes_hash(path: &Path) -> Result<Option<String>, CommitTransactionError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes_hash(&bytes))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(fatal(error)),
    }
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

fn index_lock_held(path: &Path) -> CommitTransactionError {
    CommitTransactionError::RetryableIndexLock {
        phase: "prepare or recover real index",
        detail: format!(
            "{}: exact-path index publication is pending",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(repo: &Path, args: &[&str]) -> String {
        command_stdout(Command::new("git").current_dir(repo).args(args), "test git").unwrap()
    }

    fn leave_interrupted_commit(native_closeout: bool) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "Test"]);
        run(root, &["config", "user.email", "test@example.org"]);
        run(root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("session.md"), "old queue\n").unwrap();
        fs::write(root.join("second.md"), "second original\n").unwrap();
        fs::write(root.join("archive.md"), "old archive\n").unwrap();
        run(root, &["add", "session.md", "second.md", "archive.md"]);
        run(root, &["commit", "-qm", "old"]);
        let parent = run(root, &["rev-parse", "HEAD"]);
        fs::write(root.join("session.md"), "new queue\n").unwrap();
        run(root, &["add", "session.md"]);
        let new_blob = run(root, &["rev-parse", ":session.md"]);
        let mut selected = vec![(
            "session.md".to_owned(),
            format!("100644,{new_blob},session.md"),
        )];
        if native_closeout {
            fs::write(root.join("archive.md"), "new archive\n").unwrap();
            run(root, &["add", "archive.md"]);
            let archive_blob = run(root, &["rev-parse", ":archive.md"]);
            selected.push((
                "archive.md".to_owned(),
                format!("100644,{archive_blob},archive.md"),
            ));
        }
        let tree = run(root, &["write-tree"]);
        let commit = run(root, &["commit-tree", &tree, "-p", &parent, "-m", "new"]);
        run(root, &["reset", "-q", "--", "session.md", "archive.md"]);
        fs::write(root.join("unrelated"), "operator staging\n").unwrap();
        run(root, &["add", "unrelated"]);

        let prepared = PreparedRealIndex::new(
            root,
            (!native_closeout).then_some(parent.as_str()),
            &commit,
            &selected,
        )
        .unwrap();
        prepared.begin_ref_update().unwrap();
        run(root, &["update-ref", "HEAD", &commit, &parent]);
        // End at the recorded crash boundary. The process lease is released,
        // leaving the durable intent and lock exactly as on abrupt exit.
        drop(prepared);
        repo
    }

    #[test]
    fn exact_path_commit_preserves_a_racy_unrelated_worktree_edit() {
        use std::time::{Duration, UNIX_EPOCH};

        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "Test"]);
        run(root, &["config", "user.email", "test@example.org"]);
        run(root, &["config", "commit.gpgsign", "false"]);
        run(root, &["config", "core.trustctime", "false"]);
        run(root, &["config", "core.checkStat", "minimal"]);
        let timestamp = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let session = root.join("session.md");
        let unrelated = root.join("unrelated.md");
        fs::write(&session, "old session\n").unwrap();
        fs::write(&unrelated, "old news\n").unwrap();
        File::options()
            .write(true)
            .open(&unrelated)
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
        run(root, &["add", "session.md", "unrelated.md"]);
        run(root, &["commit", "-qm", "initial"]);
        File::options()
            .write(true)
            .open(root.join(".git/index"))
            .unwrap()
            .set_modified(timestamp)
            .unwrap();

        fs::write(&unrelated, "new news\n").unwrap();
        File::options()
            .write(true)
            .open(&unrelated)
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
        let unrelated_status = [
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--",
            "unrelated.md",
        ];
        assert_eq!(run(root, &unrelated_status), "M unrelated.md");

        fs::write(&session, "new session\n").unwrap();
        super::super::stage_and_commit_exact_paths_once(
            root,
            &session,
            Some("new session\n"),
            &[],
            "exact session closeout",
        )
        .unwrap();
        assert_eq!(run(root, &["show", "HEAD:session.md"]), "new session");
        assert_eq!(run(root, &["show", ":unrelated.md"]), "old news");
        assert_eq!(run(root, &unrelated_status), "M unrelated.md");
    }

    #[test]
    fn live_turn_index_recovers_an_interruption_during_preparation() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "Test"]);
        run(root, &["config", "user.email", "test@example.org"]);
        run(root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("session.md"), "old queue\n").unwrap();
        run(root, &["add", "session.md"]);
        run(root, &["commit", "-qm", "old"]);
        let head = run(root, &["rev-parse", "HEAD"]);
        let paths = IndexPaths::resolve(root).unwrap();
        let index = fs::read(&paths.index).unwrap();

        let preparing = PreparedRealIndex::lock_for_preparation(root, true).unwrap();
        assert!(paths.owns_scheduled_lock().unwrap());
        assert!(!paths.owner.exists() && !paths.intent.exists());
        assert!(matches!(
            recover(root),
            Err(CommitTransactionError::RetryableIndexLock { .. })
        ));
        assert!(paths.owns_scheduled_lock().unwrap());
        // The process exits after taking Git's lock and before writing the
        // intent. Skip transaction cleanup while releasing the process lease.
        preparing.ref_may_have_moved.set(true);
        drop(preparing);

        recover_live_turn_index(root).unwrap();
        assert!(!paths.lock.exists() && !paths.scheduled_owner.exists());
        assert_eq!(run(root, &["rev-parse", "HEAD"]), head);
        assert_eq!(fs::read(&paths.index).unwrap(), index);
        fs::write(root.join("unrelated"), "operator staging\n").unwrap();
        run(root, &["add", "unrelated"]);
        assert_eq!(run(root, &["show", ":unrelated"]), "operator staging");
        drop(PreparedRealIndex::lock_for_preparation(root, true).unwrap());
        assert!(!paths.lock.exists() && !paths.scheduled_owner.exists());
    }

    #[test]
    fn live_turn_index_recovery_leaves_an_unrelated_native_lock_in_place() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        run(root, &["init", "-q"]);
        let paths = IndexPaths::resolve(root).unwrap();
        let native = PreparedRealIndex::lock_for_preparation(root, false).unwrap();
        assert!(owns_index_lock(native.owner.path(), &paths.lock).unwrap());
        // A scheduler can stop after leaving proof and before attempting to
        // link it into the real lock path that native closeout already holds.
        fs::write(&paths.scheduled_owner, "abandoned owner").unwrap();
        assert!(!paths.owns_scheduled_lock().unwrap());

        recover_live_turn_index(root).unwrap();
        assert!(!paths.scheduled_owner.exists());
        assert!(owns_index_lock(native.owner.path(), &paths.lock).unwrap());
        assert!(matches!(
            PreparedRealIndex::lock_for_preparation(root, true),
            Err(CommitTransactionError::RetryableIndexLock { .. })
        ));
        assert!(!paths.scheduled_owner.exists());
        assert!(owns_index_lock(native.owner.path(), &paths.lock).unwrap());
        drop(native);
        assert!(!paths.lock.exists());
    }

    #[test]
    fn live_turn_index_recovers_after_prepared_state_has_been_cleared() {
        let repo = leave_interrupted_commit(false);
        let root = repo.path();
        let paths = IndexPaths::resolve(root).unwrap();

        paths.install().unwrap();
        fs::remove_file(&paths.intent).unwrap();
        fs::remove_file(&paths.owner).unwrap();
        assert!(paths.owns_scheduled_lock().unwrap());

        recover_live_turn_index(root).unwrap();
        assert!(!paths.lock.exists() && !paths.scheduled_owner.exists());
        assert_eq!(run(root, &["show", ":session.md"]), "new queue");
        assert_eq!(run(root, &["diff", "--cached", "--name-only"]), "unrelated");
    }

    #[test]
    fn live_turn_index_recovers_an_interrupted_ref_update_only_with_owned_lock() {
        let repo = leave_interrupted_commit(false);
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
        assert!(!paths.scheduled_owner.exists());
    }

    #[test]
    fn live_turn_index_recovery_preserves_later_operator_staging() {
        let repo = leave_interrupted_commit(false);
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
        let repo = leave_interrupted_commit(false);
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

    #[test]
    fn exact_path_closeout_recovers_all_selected_entries_after_an_interrupted_ref_update() {
        let repo = leave_interrupted_commit(true);
        let root = repo.path();
        let paths = IndexPaths::resolve(root).unwrap();
        assert!(paths.owns_lock().unwrap());
        assert_eq!(run(root, &["show", "HEAD:session.md"]), "new queue");
        assert_eq!(run(root, &["show", ":session.md"]), "old queue");
        assert_eq!(run(root, &["show", ":archive.md"]), "old archive");
        assert!(matches!(
            recover(root),
            Err(CommitTransactionError::RetryableIndexLock { .. })
        ));
        assert!(paths.owns_lock().unwrap());

        // Ordinary publication uses Git's native stale-lock boundary. Once
        // Git's stale lock is cleared, the exact-path intent still owns the
        // two inverse entries, even with intervening unrelated staging.
        fs::remove_file(&paths.lock).unwrap();
        fs::write(root.join("unrelated"), "later unrelated stage\n").unwrap();
        run(root, &["add", "unrelated"]);
        let second = root.join("second.md");
        fs::write(&second, "another closeout\n").unwrap();
        super::super::stage_and_commit_exact_paths_once(
            root,
            &second,
            Some("another closeout\n"),
            &[],
            "close second document",
        )
        .unwrap();
        assert_eq!(run(root, &["show", ":session.md"]), "new queue");
        assert_eq!(run(root, &["show", ":archive.md"]), "new archive");
        assert_eq!(run(root, &["show", ":second.md"]), "another closeout");
        assert_eq!(run(root, &["diff", "--cached", "--name-only"]), "unrelated");
        assert_eq!(run(root, &["show", ":unrelated"]), "later unrelated stage");
        assert!(!paths.intent.exists() && !paths.owner.exists() && !paths.lock.exists());
    }
}
