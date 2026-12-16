use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agent_doc_document::commit_normalization::canonicalize_answered_prompt_prefixes;
use agent_doc_document::transient_markers::{strip_guard_markers, strip_head_markers};
use agent_doc_git::{
    output_has_index_lock_contention, parent_submodule_pointer_commit_message, relative_to_root,
    render_git_process_output,
};
use anyhow::Context;

/// Lazily attempts for the parent submodule pointer ref effect.
const PARENT_POINTER_REF_ATTEMPTS: u32 = 3;

/// After a successful commit inside a submodule, stage and partial-commit the
/// updated submodule pointer in the superproject. Uses an explicit pathspec on
/// the commit so any other staged files in the parent index are preserved.
pub fn update_parent_submodule_pointer(
    super_root: &Path,
    submodule_root: &Path,
    msg: &str,
) -> anyhow::Result<()> {
    update_parent_submodule_pointer_inner(super_root, submodule_root, msg, None, None).with_context(
        || {
            "parent submodule pointer is not committed; run `agent-doc commit` to retry the idempotent parent-pointer closeout"
        },
    )
}

pub fn update_parent_submodule_pointer_with_fence(
    super_root: &Path,
    submodule_root: &Path,
    msg: &str,
    fence_target: &Path,
    fence: &dyn CommitTransactionFence,
) -> anyhow::Result<()> {
    update_parent_submodule_pointer_inner(
        super_root,
        submodule_root,
        msg,
        Some(fence_target),
        Some(fence),
    )
    .with_context(|| {
        "parent submodule pointer is not committed; run `agent-doc commit` to retry the idempotent parent-pointer closeout"
    })
}

fn update_parent_submodule_pointer_inner(
    super_root: &Path,
    submodule_root: &Path,
    msg: &str,
    fence_target: Option<&Path>,
    fence: Option<&dyn CommitTransactionFence>,
) -> anyhow::Result<()> {
    let rel = match submodule_root.strip_prefix(super_root) {
        Ok(r) => r,
        Err(_) => anyhow::bail!(
            "parent submodule pointer is not committed: cannot compute submodule relative path. Run `agent-doc commit` to retry the idempotent parent-pointer closeout."
        ),
    };
    let rel_str = rel.to_string_lossy().to_string();

    let parent_msg = parent_submodule_pointer_commit_message(msg);
    let submodule_oid = command_stdout(
        Command::new("git")
            .current_dir(submodule_root)
            .args(["rev-parse", "HEAD"]),
        "resolve committed submodule HEAD",
    )?;
    if let (Some(fence), Some(target)) = (fence, fence_target) {
        fence.ensure(target, CommitFencePhase::BeforeStage)?;
    }
    let add = crate::index::add_path(super_root, rel)?;
    anyhow::ensure!(
        add.status.success(),
        "git add {rel_str} failed: {}",
        String::from_utf8_lossy(&add.stderr).trim(),
    );
    let temp = tempfile::tempdir()?;
    let temp_index = temp.path().join("parent-index");
    // `#implementlazilyowned`: Lazily owns the parent ref effect. Each epoch's
    // commit is prepared over the authority Lazily expects; a moved parent HEAD
    // is a Lazily supersession that re-desires the pointer over the observed
    // HEAD, and the fence guards every comparator call.
    let mut prepare = |expected: &str| -> anyhow::Result<Option<String>> {
        command_success(
            Command::new("git")
                .current_dir(super_root)
                .env("GIT_INDEX_FILE", &temp_index)
                .args(["read-tree", expected]),
            "seed private parent index",
        )?;
        command_success(
            Command::new("git")
                .current_dir(super_root)
                .env("GIT_INDEX_FILE", &temp_index)
                .args([
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{submodule_oid},{rel_str}"),
                ]),
            "stage submodule pointer in private parent index",
        )?;
        let tree = command_stdout(
            Command::new("git")
                .current_dir(super_root)
                .env("GIT_INDEX_FILE", &temp_index)
                .args(["write-tree"]),
            "write private parent tree",
        )?;
        let expected_tree = command_stdout(
            Command::new("git")
                .current_dir(super_root)
                .args(["rev-parse", &format!("{expected}^{{tree}}")]),
            "resolve parent HEAD tree",
        )?;
        if tree == expected_tree {
            return Ok(None);
        }
        commit_tree(super_root, &tree, expected, &parent_msg).map(Some)
    };
    let guard = || -> anyhow::Result<()> {
        if let (Some(fence), Some(target)) = (fence, fence_target) {
            fence.ensure(target, CommitFencePhase::BeforeParentRefUpdate)?;
        }
        Ok(())
    };
    match crate::ref_cas::drive_ref_update(
        super_root,
        "HEAD",
        PARENT_POINTER_REF_ATTEMPTS,
        &mut prepare,
        &guard,
    )? {
        crate::ref_cas::GitRefDrive::Applied(_) => {
            if let (Some(fence), Some(target)) = (fence, fence_target) {
                fence.ref_updated(target);
            }
        }
        crate::ref_cas::GitRefDrive::Unchanged { .. } => {}
        crate::ref_cas::GitRefDrive::Exhausted { attempts, last } => anyhow::bail!(
            "parent submodule pointer is not committed: parent HEAD moved during {attempts} fenced ref-CAS attempts: {}",
            last.detail()
        ),
    }
    eprintln!("[commit] parent submodule pointer updated for {}", rel_str);
    Ok(())
}

fn command_stdout(command: &mut Command, action: &str) -> anyhow::Result<String> {
    let output = command.output()?;
    anyhow::ensure!(
        output.status.success(),
        "{action} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim(),
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn command_success(command: &mut Command, action: &str) -> anyhow::Result<()> {
    let output = command.output()?;
    anyhow::ensure!(
        output.status.success(),
        "{action} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim(),
    );
    Ok(())
}

fn commit_tree(repo: &Path, tree: &str, parent: &str, message: &str) -> anyhow::Result<String> {
    let mut child = Command::new("git")
        .current_dir(repo)
        .args(["commit-tree", tree, "-p", parent])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("open git commit-tree stdin")?
        .write_all(message.as_bytes())?;
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "git commit-tree failed: {}",
        String::from_utf8_lossy(&output.stderr).trim(),
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Debug)]
pub enum CommitTransactionError {
    RetryableIndexLock { phase: &'static str, detail: String },
    RetryableHeadMoved { detail: String },
    IgnoredPath { path: String },
    Fatal(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitFencePhase {
    BeforeStage,
    BeforeRefUpdate,
    BeforeParentRefUpdate,
    BeforeSiblingRefUpdate,
}

/// Borrowed authority checked at the actual private-index transaction
/// boundaries. Implementations are minted by the owning coordination layer;
/// git-io only invokes the proof and never reconstructs it from scalar ids.
pub trait CommitTransactionFence {
    fn ensure(&self, target: &Path, phase: CommitFencePhase) -> anyhow::Result<()>;
    fn ref_updated(&self, target: &Path);

    fn apply_ref_update(
        &self,
        apply: &mut dyn FnMut() -> anyhow::Result<crate::ref_cas::GitRefCas>,
    ) -> anyhow::Result<crate::ref_cas::GitRefCas> {
        apply()
    }
}

fn git_path_is_tracked(
    git_root: &Path,
    rel_path: &Path,
) -> std::result::Result<bool, CommitTransactionError> {
    crate::status::is_repo_path_tracked(git_root, rel_path).map_err(CommitTransactionError::Fatal)
}

fn git_path_is_ignored(
    git_root: &Path,
    rel_path: &Path,
) -> std::result::Result<bool, CommitTransactionError> {
    crate::status::is_repo_path_ignored(git_root, rel_path).map_err(CommitTransactionError::Fatal)
}

fn git_path_is_ignored_untracked(
    git_root: &Path,
    rel_path: &Path,
) -> std::result::Result<bool, CommitTransactionError> {
    if git_path_is_tracked(git_root, rel_path)? {
        return Ok(false);
    }
    git_path_is_ignored(git_root, rel_path)
}

/// Produce the exact document surface selected by private-index commit
/// transactions.
pub fn normalize_session_document_content(content: &str) -> String {
    strip_guard_markers(&strip_head_markers(&canonicalize_answered_prompt_prefixes(
        content,
    )))
}

fn staged_blob_for_commit(
    git_root: &Path,
    resolved: &Path,
    exact_content: Option<&str>,
) -> std::result::Result<(String, String), CommitTransactionError> {
    let rel_path = relative_to_root(resolved, git_root);
    if git_path_is_ignored_untracked(git_root, &rel_path)? {
        return Err(CommitTransactionError::IgnoredPath {
            path: rel_path.to_string_lossy().into_owned(),
        });
    }

    let disk;
    let staged_content = match exact_content {
        Some(content) => content,
        None => {
            disk = std::fs::read_to_string(resolved).map_err(|err| {
                CommitTransactionError::Fatal(anyhow::anyhow!(
                    "failed to read commit path {}: {err}",
                    resolved.display()
                ))
            })?;
            &disk
        }
    };
    let hash = crate::index::hash_object(git_root, staged_content)
        .map_err(CommitTransactionError::Fatal)?;
    Ok((hash, rel_path.to_string_lossy().into_owned()))
}

fn git_output_or_transaction_error(
    output: Output,
    phase: &'static str,
) -> std::result::Result<Output, CommitTransactionError> {
    if output.status.success() {
        return Ok(output);
    }
    let detail = render_git_process_output(&output);
    if output_has_index_lock_contention(&output) {
        return Err(CommitTransactionError::RetryableIndexLock { phase, detail });
    }
    Err(CommitTransactionError::Fatal(anyhow::anyhow!(
        "git {phase} failed: {detail}"
    )))
}

pub fn stage_and_commit_once(
    git_root: &Path,
    resolved: &Path,
    snapshot_content: Option<&str>,
    msg: &str,
) -> std::result::Result<Output, CommitTransactionError> {
    stage_and_commit_exact_paths_once(git_root, resolved, snapshot_content, &[], msg)
}

/// Commit the session document and its explicitly typed binary-owned side
/// effects from one private index.
///
/// `additional_paths` must never be populated from generic repository status:
/// callers identify the exact files their mutation owns (for example the
/// configured external done archive). This preserves unrelated staged and
/// working-tree changes while keeping one logical closeout atomic.
pub fn stage_and_commit_exact_paths_once(
    git_root: &Path,
    resolved: &Path,
    snapshot_content: Option<&str>,
    additional_paths: &[PathBuf],
    msg: &str,
) -> std::result::Result<Output, CommitTransactionError> {
    stage_and_commit_exact_paths_once_with_fence(
        git_root,
        resolved,
        snapshot_content,
        additional_paths,
        msg,
        None,
    )
}

pub fn stage_and_commit_exact_paths_once_with_fence(
    git_root: &Path,
    resolved: &Path,
    snapshot_content: Option<&str>,
    additional_paths: &[PathBuf],
    msg: &str,
    fence: Option<&dyn CommitTransactionFence>,
) -> std::result::Result<Output, CommitTransactionError> {
    let normalized = snapshot_content.map(normalize_session_document_content);
    stage_and_commit_paths_once(
        git_root,
        resolved,
        normalized.as_deref(),
        additional_paths,
        msg,
        fence,
        None,
    )
    .map(|receipt| receipt.output)
}

/// Commit a verified, immutable operator cut byte for byte through the same
/// private-index transaction as session closeout.
pub fn stage_and_commit_operator_cut_once(
    git_root: &Path,
    resolved: &Path,
    cut: &str,
    msg: &str,
    fence: &dyn CommitTransactionFence,
) -> std::result::Result<Output, CommitTransactionError> {
    stage_and_commit_paths_once(git_root, resolved, Some(cut), &[], msg, Some(fence), None)
        .map(|receipt| receipt.output)
}

/// Publish a scheduled live-turn cut only with prepared index alignment and
/// the reviewed parent that supplied its committed exchange.
pub fn stage_and_commit_live_turn_cut_once(
    git_root: &Path,
    resolved: &Path,
    cut: &str,
    msg: &str,
    expected_parent: &str,
    fence: &dyn CommitTransactionFence,
) -> std::result::Result<crate::ref_cas::GitRefReceipt, CommitTransactionError> {
    stage_and_commit_paths_once(
        git_root,
        resolved,
        Some(cut),
        &[],
        msg,
        Some(fence),
        Some(expected_parent),
    )
}

fn stage_and_commit_paths_once(
    git_root: &Path,
    resolved: &Path,
    exact_content: Option<&str>,
    additional_paths: &[PathBuf],
    msg: &str,
    fence: Option<&dyn CommitTransactionFence>,
    expected_parent: Option<&str>,
) -> std::result::Result<crate::ref_cas::GitRefReceipt, CommitTransactionError> {
    if let Some(fence) = fence {
        fence
            .ensure(resolved, CommitFencePhase::BeforeStage)
            .map_err(CommitTransactionError::Fatal)?;
    }
    let (blob_hash, rel_path) = staged_blob_for_commit(git_root, resolved, exact_content)?;
    let base = if let Some(parent) = expected_parent {
        Some(parent.to_string())
    } else {
        let output = Command::new("git")
            .current_dir(git_root)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .map_err(|err| CommitTransactionError::Fatal(err.into()))?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let mode = if let Some(parent) = expected_parent {
        let entry = command_stdout(
            Command::new("git").current_dir(git_root).args([
                "--literal-pathspecs",
                "ls-tree",
                parent,
                "--",
                &rel_path,
            ]),
            "read committed document's file mode",
        )
        .map_err(CommitTransactionError::Fatal)?;
        match entry.split_ascii_whitespace().next() {
            Some("100644") => "100644",
            Some("100755") => "100755",
            _ => {
                return Err(CommitTransactionError::Fatal(anyhow::anyhow!(
                    "live-turn commit requires a regular tracked file",
                )));
            }
        }
    } else {
        "100644"
    };
    let mut cacheinfos = vec![format!("{mode},{blob_hash},{rel_path}")];
    for path in additional_paths {
        let (side_effect_hash, side_effect_rel_path) =
            staged_blob_for_commit(git_root, path, None)?;
        if side_effect_rel_path == rel_path {
            continue;
        }
        cacheinfos.push(format!("100644,{side_effect_hash},{side_effect_rel_path}"));
    }

    // Build the commit from a private index rooted at the exact observed HEAD.
    // The user's real index may contain unrelated staged work (or conflicts) and
    // must remain outside the agent-doc transaction.
    let temp_dir = tempfile::tempdir().map_err(|err| CommitTransactionError::Fatal(err.into()))?;
    let temp_index = temp_dir.path().join("index");
    let mut read_tree = Command::new("git");
    read_tree
        .current_dir(git_root)
        .env("GIT_INDEX_FILE", &temp_index)
        .arg("read-tree");
    if let Some(base) = base.as_deref() {
        read_tree.arg(base);
    } else {
        read_tree.arg("--empty");
    }
    git_output_or_transaction_error(
        read_tree
            .output()
            .map_err(|err| CommitTransactionError::Fatal(err.into()))?,
        "read-tree",
    )?;

    for cacheinfo in &cacheinfos {
        git_output_or_transaction_error(
            Command::new("git")
                .current_dir(git_root)
                .env("GIT_INDEX_FILE", &temp_index)
                .args(["update-index", "--add", "--cacheinfo", cacheinfo])
                .output()
                .map_err(|err| CommitTransactionError::Fatal(err.into()))?,
            "update-index",
        )?;
    }
    let tree_output = git_output_or_transaction_error(
        Command::new("git")
            .current_dir(git_root)
            .env("GIT_INDEX_FILE", &temp_index)
            .arg("write-tree")
            .output()
            .map_err(|err| CommitTransactionError::Fatal(err.into()))?,
        "write-tree",
    )?;
    let tree = String::from_utf8_lossy(&tree_output.stdout)
        .trim()
        .to_string();

    let mut commit_tree = Command::new("git");
    commit_tree
        .current_dir(git_root)
        .args(["commit-tree", &tree]);
    if let Some(base) = base.as_deref() {
        commit_tree.args(["-p", base]);
    }
    let commit_output = git_output_or_transaction_error(
        commit_tree
            .args(["-m", msg])
            .output()
            .map_err(|err| CommitTransactionError::Fatal(err.into()))?,
        "commit-tree",
    )?;
    let commit_oid = String::from_utf8_lossy(&commit_output.stdout)
        .trim()
        .to_string();

    let expected = base
        .as_deref()
        .unwrap_or(crate::ref_cas::ZERO_OID)
        .to_string();
    let mut prepared_index = expected_parent
        .is_some()
        .then(|| PreparedRealIndex::new(git_root, &expected, &rel_path, &cacheinfos[0]))
        .transpose()?;
    // `#implementlazilyowned`: the HEAD CAS is one Lazily-owned effect epoch;
    // the fence guards the comparator after the Lazily claim.
    let guard = || -> anyhow::Result<()> {
        if let Some(fence) = fence {
            fence.ensure(resolved, CommitFencePhase::BeforeRefUpdate)?;
        }
        Ok(())
    };
    let mut update = || {
        let result = crate::ref_cas::compare_and_update_ref(
            git_root,
            "HEAD",
            &commit_oid,
            &expected,
            &guard,
        )?;
        if matches!(&result, crate::ref_cas::GitRefCas::Applied(_))
            && let Some(index) = prepared_index.as_mut()
            && let Err(error) = index.publish()
        {
            // Undo only our own ref movement. A later Git writer may already
            // own HEAD, in which case its work must remain intact.
            let rollback = crate::ref_cas::compare_and_update_ref(
                git_root,
                "HEAD",
                &expected,
                &commit_oid,
                &|| Ok(()),
            );
            anyhow::bail!(
                "could not publish the prepared real index: {error:#}; HEAD rollback: {rollback:?}",
            );
        }
        Ok(result)
    };
    let receipt = match match fence {
        Some(fence) => fence.apply_ref_update(&mut update),
        None => update(),
    }
    .map_err(CommitTransactionError::Fatal)?
    {
        crate::ref_cas::GitRefCas::Applied(receipt) => receipt,
        crate::ref_cas::GitRefCas::Superseded { detail, .. } => {
            return Err(CommitTransactionError::RetryableHeadMoved { detail });
        }
        crate::ref_cas::GitRefCas::Retryable(crate::ref_cas::GitRefFailure {
            kind: crate::ref_cas::GitRefFailureKind::IndexLock,
            detail,
        }) => {
            return Err(CommitTransactionError::RetryableIndexLock {
                phase: crate::ref_cas::UPDATE_REF_PHASE,
                detail,
            });
        }
        crate::ref_cas::GitRefCas::Retryable(failure) => {
            return Err(CommitTransactionError::RetryableHeadMoved {
                detail: failure.detail,
            });
        }
        crate::ref_cas::GitRefCas::Rejected(failure) => {
            return Err(CommitTransactionError::Fatal(anyhow::anyhow!(
                "git {} failed: {failure}",
                crate::ref_cas::UPDATE_REF_PHASE
            )));
        }
    };
    if let Some(fence) = fence {
        fence.ref_updated(resolved);
    }
    if expected_parent.is_some() {
        return Ok(receipt);
    }

    // Advance only the typed transaction paths in the real index to their new
    // committed blobs. Every unrelated staged entry remains byte-for-byte intact.
    for cacheinfo in &cacheinfos {
        match crate::index::update_index_cacheinfo(git_root, cacheinfo) {
            Ok(output) if output.status.success() => {}
            Ok(output) => eprintln!(
                "[commit] warning: committed exact path but could not align its real-index entry: {}",
                render_git_process_output(&output)
            ),
            Err(err) => eprintln!(
                "[commit] warning: committed exact path but could not align its real-index entry: {err}"
            ),
        }
    }
    Ok(receipt)
}

/// A scheduled commit can wait if Git or the operator owns the real index.
/// The standard lock lets us prepare the exact replacement and preserves
/// unrelated staging while the private-index ref comparison is in flight.
struct PreparedRealIndex {
    path: PathBuf,
    lock: PathBuf,
    lock_file: Option<std::fs::File>,
    published: bool,
}

impl PreparedRealIndex {
    fn new(
        git_root: &Path,
        expected: &str,
        rel_path: &str,
        cacheinfo: &str,
    ) -> Result<Self, CommitTransactionError> {
        let path = command_stdout(
            Command::new("git").current_dir(git_root).args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index",
            ]),
            "resolve real Git index",
        )
        .map(PathBuf::from)
        .map_err(CommitTransactionError::Fatal)?;
        let mut lock = path.as_os_str().to_os_string();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        let lock_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    CommitTransactionError::RetryableIndexLock {
                        phase: "prepare real index",
                        detail: lock.display().to_string(),
                    }
                } else {
                    CommitTransactionError::Fatal(error.into())
                }
            })?;
        let mut prepared = Self {
            path,
            lock,
            lock_file: Some(lock_file),
            published: false,
        };
        let git = || {
            let mut git = Command::new("git");
            git.current_dir(git_root).env("GIT_OPTIONAL_LOCKS", "0");
            git
        };
        let status = git()
            .args([
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--quiet",
                expected,
                "--",
                rel_path,
            ])
            .status()
            .map_err(|error| CommitTransactionError::Fatal(error.into()))?;
        if !status.success() {
            return Err(CommitTransactionError::Fatal(anyhow::anyhow!(
                "live-turn commit requires the document's real-index entry to match its Git parent ({status})",
            )));
        }
        let dir = tempfile::tempdir_in(prepared.path.parent().unwrap_or(git_root))
            .map_err(|error| CommitTransactionError::Fatal(error.into()))?;
        let temp_index = dir.path().join("index");
        std::fs::copy(&prepared.path, &temp_index)
            .map_err(|error| CommitTransactionError::Fatal(error.into()))?;
        git_output_or_transaction_error(
            git()
                .env("GIT_INDEX_FILE", &temp_index)
                .args(["update-index", "--cacheinfo", cacheinfo])
                .output()
                .map_err(|error| CommitTransactionError::Fatal(error.into()))?,
            "prepare real index",
        )?;
        let mut new_index = std::fs::File::open(temp_index)
            .map_err(|error| CommitTransactionError::Fatal(error.into()))?;
        let lock_file = prepared
            .lock_file
            .as_mut()
            .expect("prepared index owns its lock");
        std::io::copy(&mut new_index, lock_file)
            .and_then(|_| lock_file.sync_all())
            .map_err(|error| CommitTransactionError::Fatal(error.into()))?;
        Ok(prepared)
    }

    fn publish(&mut self) -> std::io::Result<()> {
        drop(self.lock_file.take());
        std::fs::rename(&self.lock, &self.path)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for PreparedRealIndex {
    fn drop(&mut self) {
        drop(self.lock_file.take());
        if !self.published
            && let Err(error) = std::fs::remove_file(&self.lock)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "[commit] could not release {}: {error}",
                self.lock.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RejectParentRefFence {
        parent_checks: AtomicUsize,
        ref_updates: AtomicUsize,
    }

    impl CommitTransactionFence for RejectParentRefFence {
        fn ensure(&self, _target: &Path, phase: CommitFencePhase) -> anyhow::Result<()> {
            if phase == CommitFencePhase::BeforeParentRefUpdate {
                self.parent_checks.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("simulated closeout owner loss at parent ref CAS");
            }
            Ok(())
        }

        fn ref_updated(&self, _target: &Path) {
            self.ref_updates.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        command_success(
            Command::new("git")
                .current_dir(path)
                .args(["init", "-q", "--initial-branch=main"]),
            "init test repo",
        )
        .unwrap();
        command_success(
            Command::new("git").current_dir(path).args([
                "config",
                "user.email",
                "test@example.com",
            ]),
            "configure test email",
        )
        .unwrap();
        command_success(
            Command::new("git")
                .current_dir(path)
                .args(["config", "user.name", "Test"]),
            "configure test name",
        )
        .unwrap();
    }

    fn commit_all(repo: &Path, message: &str) {
        command_success(
            Command::new("git").current_dir(repo).args(["add", "-A"]),
            "stage test repo",
        )
        .unwrap();
        command_success(
            Command::new("git")
                .current_dir(repo)
                .args(["commit", "-q", "-m", message]),
            "commit test repo",
        )
        .unwrap();
    }

    #[test]
    fn fenced_parent_submodule_rejects_loss_after_tree_before_ref_cas() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let child_source = tmp.path().join("child-source");
        init_repo(&parent);
        init_repo(&child_source);
        std::fs::write(parent.join("README.md"), "parent\n").unwrap();
        commit_all(&parent, "parent initial");
        std::fs::write(child_source.join("child.txt"), "one\n").unwrap();
        commit_all(&child_source, "child initial");
        command_success(
            Command::new("git").current_dir(&parent).args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                child_source.to_str().unwrap(),
                "child",
            ]),
            "add test submodule",
        )
        .unwrap();
        commit_all(&parent, "add child");
        let child = parent.join("child");
        command_success(
            Command::new("git").current_dir(&child).args([
                "config",
                "user.email",
                "test@example.com",
            ]),
            "configure submodule email",
        )
        .unwrap();
        command_success(
            Command::new("git")
                .current_dir(&child)
                .args(["config", "user.name", "Test"]),
            "configure submodule name",
        )
        .unwrap();
        std::fs::write(child.join("child.txt"), "two\n").unwrap();
        commit_all(&child, "child update");
        let parent_before = command_stdout(
            Command::new("git")
                .current_dir(&parent)
                .args(["rev-parse", "HEAD"]),
            "read parent before",
        )
        .unwrap();
        let fence = RejectParentRefFence {
            parent_checks: AtomicUsize::new(0),
            ref_updates: AtomicUsize::new(0),
        };
        let session_doc = child.join("child.txt");
        let result = update_parent_submodule_pointer_with_fence(
            &parent,
            &child,
            "child closeout",
            &session_doc,
            &fence,
        );
        assert!(result.is_err());
        assert_eq!(fence.parent_checks.load(Ordering::SeqCst), 1);
        assert_eq!(fence.ref_updates.load(Ordering::SeqCst), 0);
        assert_eq!(
            command_stdout(
                Command::new("git")
                    .current_dir(&parent)
                    .args(["rev-parse", "HEAD"]),
                "read parent after rejection",
            )
            .unwrap(),
            parent_before
        );
        update_parent_submodule_pointer(&parent, &child, "child closeout").unwrap();
        assert_ne!(
            command_stdout(
                Command::new("git")
                    .current_dir(&parent)
                    .args(["rev-parse", "HEAD"]),
                "read parent successor",
            )
            .unwrap(),
            parent_before
        );
    }
}
