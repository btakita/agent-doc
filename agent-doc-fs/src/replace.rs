//! Replace a file by renaming a prepared sibling over it, without changing who
//! may access it (`#q-841d04c716aa`).
//!
//! # Spec
//! - An existing target keeps its permission bits (`0o777`), its group, and on
//!   Linux its POSIX access ACL. They are read again just before the caller's
//!   final check, so a `chmod` made while the content was prepared is kept.
//! - Where the group or the ACL cannot be kept, access is narrowed, never
//!   widened, and a warning says so.
//! - A new target gets what a plain `create` gives it (umask, or the
//!   directory's default ACL).
//! - [`ReplacementAccess::Private`] ignores all of that: the result is `0600`,
//!   whatever the target was.
//! - The sibling is never more readable than the target: until its content is
//!   complete, a replacement for an existing target is readable by its owner at
//!   most.
//! - Not preserved, as with any rename: the owner (the new file belongs to the
//!   writer), setuid/setgid/sticky, other extended attributes, and hard links.
//!   A symlink at the target path is itself replaced by a regular file, which
//!   takes the access of the file the link pointed at. A read-only target is
//!   replaced and stays read-only.
//! - Other platforms keep what the rename gives: the new file inherits the
//!   directory's access rules.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Who may access the replacement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplacementAccess {
    /// Whoever may access the target now, or what a plain `create` gives when
    /// there is none: a document, an archive, a config file.
    Keep,
    /// The owner only: runtime state. Has no effect off Unix.
    Private,
}

/// Complete content waiting in a sibling temp file. Dropping it without
/// [`commit_after`](Self::commit_after) removes the sibling.
#[must_use = "nothing is replaced until `commit_after`"]
pub struct PreparedReplacement {
    target: PathBuf,
    temp: TempPath,
    file: File,
    kind: ReplacementAccess,
    existing: Option<Access>,
}

impl PreparedReplacement {
    /// Write `contents` to a sibling of `target`. The directory must exist.
    pub fn new(target: &Path, contents: &[u8], kind: ReplacementAccess) -> Result<Self> {
        let existing = match kind {
            ReplacementAccess::Keep => Access::of(target)?,
            ReplacementAccess::Private => None,
        };
        let (temp, mut file) = create_sibling(target, create_mode(existing.as_ref(), kind))?;
        file.write_all(contents)
            .with_context(|| format!("failed to write temp file {}", temp.path.display()))?;
        Ok(Self {
            target: target.to_path_buf(),
            temp,
            file,
            kind,
            existing,
        })
    }

    /// Run `check`, then rename the sibling over the target. Nothing happens
    /// between the two, so a caller that compares the target in `check` leaves
    /// no wider window than the rename itself. An error from `check` leaves the
    /// target untouched.
    pub fn commit_after(mut self, check: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.kind == ReplacementAccess::Keep
            && let Some(access) = Access::of(&self.target)?.or(self.existing.take())
        {
            access.apply(&self.file, &self.target);
        }
        drop(self.file);
        check()?;
        std::fs::rename(&self.temp.path, &self.target).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                self.temp.path.display(),
                self.target.display()
            )
        })?;
        self.temp.renamed = true;
        Ok(())
    }
}

struct TempPath {
    path: PathBuf,
    renamed: bool,
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.renamed {
            return;
        }
        if let Err(error) = std::fs::remove_file(&self.path) {
            eprintln!(
                "[agent-doc] warning: failed to clean up temp file {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Longest part of the target's name used in the sibling's name, so a long
/// document name still leaves room for the suffix within a 255-byte limit.
const MAX_STEM_BYTES: usize = 200;

fn create_sibling(target: &Path, mode: u32) -> Result<(TempPath, File)> {
    let dir = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut stem = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agent-doc-state");
    while stem.len() > MAX_STEM_BYTES {
        let mut chars = stem.chars();
        chars.next_back();
        stem = chars.as_str();
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    loop {
        let seq = crate::ATOMIC_WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!(".{stem}.tmp-{}-{seq}", std::process::id()));
        match options.open(&path) {
            Ok(file) => {
                let temp = TempPath {
                    path,
                    renamed: false,
                };
                return Ok((temp, file));
            }
            // Left by a dead process that had this pid. Never reuse it: its
            // mode is unknown and it may be a symlink.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to create temp file {}", path.display()));
            }
        }
    }
}

#[cfg(unix)]
fn create_mode(existing: Option<&Access>, kind: ReplacementAccess) -> u32 {
    match (existing, kind) {
        (Some(access), _) => access.mode & 0o600,
        (None, ReplacementAccess::Keep) => 0o666,
        (None, ReplacementAccess::Private) => 0o600,
    }
}

#[cfg(not(unix))]
fn create_mode(_existing: Option<&Access>, _kind: ReplacementAccess) -> u32 {
    0
}

#[cfg(not(unix))]
struct Access;

#[cfg(not(unix))]
impl Access {
    fn of(_target: &Path) -> Result<Option<Self>> {
        Ok(None)
    }

    fn apply(self, _file: &File, _target: &Path) {}
}

/// Who may access an existing file.
#[cfg(unix)]
struct Access {
    mode: u32,
    gid: u32,
    /// The raw POSIX access ACL. While one exists, the group bits of `mode` are
    /// its mask, not the group's own access.
    acl: Option<Vec<u8>>,
}

#[cfg(unix)]
impl Access {
    /// `None` when `target` does not exist.
    fn of(target: &Path) -> Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;

        let metadata = match std::fs::metadata(target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read access of {}", target.display()));
            }
        };
        let mut mode = metadata.mode() & 0o777;
        let acl = acl::read(target).unwrap_or_else(|error| {
            // The group bits may be a mask. Copying them could widen access.
            mode &= 0o700;
            warn(target, "its ACL could not be read", &error);
            None
        });
        Ok(Some(Self {
            mode,
            gid: metadata.gid(),
            acl,
        }))
    }

    /// Give `file` this access. A failure narrows access instead of failing the
    /// write: some filesystems refuse these calls, and writes there must work.
    fn apply(self, file: &File, target: &Path) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let Self { mut mode, gid, acl } = self;
        let current = match file.metadata() {
            Ok(current) => current,
            Err(error) => return warn(target, "the new file could not be inspected", &error),
        };
        let mut acl = acl;
        if current.gid() != gid
            && let Err(error) = std::os::unix::fs::fchown(file, None, Some(gid))
        {
            // The group bits would now name another group, and members of the
            // old group become "other": give both only what both had.
            let shared = (mode >> 3) & mode & 0o7;
            mode = if acl.take().is_some() {
                mode & 0o700
            } else {
                (mode & 0o700) | (shared << 3) | shared
            };
            warn(target, "its group could not be kept", &error);
        }
        if let Some(acl) = acl {
            // This also sets the permission bits: they are part of the ACL.
            match acl::write(file, &acl) {
                Ok(()) => return,
                Err(error) => {
                    mode &= 0o700;
                    warn(target, "its ACL could not be kept", &error);
                }
            }
        }
        // The directory's default ACL may have added entries the target lacks.
        // Raising the group bits would raise their mask.
        if let Err(error) = acl::remove(file) {
            mode &= 0o700;
            warn(target, "an inherited ACL could not be removed", &error);
        }
        if current.mode() & 0o777 != mode
            && let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(mode))
        {
            warn(target, "its mode could not be kept", &error);
        }
    }
}

#[cfg(unix)]
fn warn(target: &Path, what: &str, error: &std::io::Error) {
    eprintln!(
        "[agent-doc] warning: replacing {}: {what}, so access may be narrower than before: {error}",
        target.display()
    );
}

#[cfg(target_os = "linux")]
mod acl {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io::{Error, Result};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const NAME: &CStr = c"system.posix_acl_access";

    /// No ACL, or a filesystem without them.
    fn is_absent(error: &Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(libc::ENODATA | libc::EOPNOTSUPP | libc::ENOSYS)
        )
    }

    pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // The kernel's limit for one extended attribute.
        let mut value = vec![0u8; 65536];
        // SAFETY: both names are NUL-terminated, and the kernel writes at most
        // `value.len()` bytes into `value`.
        let length = unsafe {
            libc::getxattr(
                path.as_ptr(),
                NAME.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        let Ok(length) = usize::try_from(length) else {
            let error = Error::last_os_error();
            return if is_absent(&error) {
                Ok(None)
            } else {
                Err(error)
            };
        };
        value.truncate(length);
        Ok(Some(value))
    }

    pub(super) fn write(file: &File, value: &[u8]) -> Result<()> {
        // SAFETY: the descriptor is open, the name is NUL-terminated, and the
        // kernel reads exactly `value.len()` bytes.
        let result = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                NAME.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(Error::last_os_error())
        }
    }

    pub(super) fn remove(file: &File) -> Result<()> {
        // SAFETY: the descriptor is open and the name is NUL-terminated.
        if unsafe { libc::fremovexattr(file.as_raw_fd(), NAME.as_ptr()) } == 0 {
            return Ok(());
        }
        let error = Error::last_os_error();
        if is_absent(&error) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

/// macOS ACLs are separate from the mode bits, so the bits alone are exact.
#[cfg(all(unix, not(target_os = "linux")))]
mod acl {
    use std::fs::File;
    use std::io::Result;
    use std::path::Path;

    pub(super) fn read(_path: &Path) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    pub(super) fn write(_file: &File, _value: &[u8]) -> Result<()> {
        Ok(())
    }

    pub(super) fn remove(_file: &File) -> Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::write_atomic;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    fn file_with_mode(path: &Path, mode: u32) {
        std::fs::write(path, "old").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn siblings(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains(".tmp-"))
            .collect()
    }

    #[test]
    fn write_atomic_keeps_the_mode_of_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        for expected in [0o644, 0o600, 0o664, 0o640, 0o666, 0o444, 0o400, 0o755] {
            let path = dir.path().join(format!("{expected:o}.md"));
            file_with_mode(&path, expected);
            write_atomic(&path, b"new").unwrap();
            assert_eq!(mode(&path), expected, "{expected:o}");
        }
        assert!(siblings(dir.path()).is_empty());
    }

    #[test]
    fn a_new_file_is_default_or_private_as_asked() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "").unwrap();

        let default = dir.path().join("default");
        write_atomic(&default, b"x").unwrap();
        assert_eq!(mode(&default), mode(&plain));

        // Private state is private whether or not it was before.
        let private = dir.path().join("private");
        for _ in 0..2 {
            PreparedReplacement::new(&private, b"x", ReplacementAccess::Private)
                .unwrap()
                .commit_after(|| Ok(()))
                .unwrap();
            assert_eq!(mode(&private), 0o600);
            file_with_mode(&private, 0o644);
        }
    }

    #[test]
    fn the_sibling_is_never_more_readable_than_the_target() {
        let dir = tempfile::tempdir().unwrap();
        for (existing, while_preparing) in [(0o644, 0o600), (0o600, 0o600), (0o440, 0o400)] {
            let path = dir.path().join(format!("{existing:o}.md"));
            file_with_mode(&path, existing);
            let prepared =
                PreparedReplacement::new(&path, b"new", ReplacementAccess::Keep).unwrap();
            let sibling = prepared.temp.path.clone();
            assert_eq!(mode(&sibling), while_preparing);
            prepared
                .commit_after(|| {
                    assert_eq!(mode(&sibling), existing);
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn a_chmod_made_while_preparing_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        file_with_mode(&path, 0o644);
        let prepared = PreparedReplacement::new(&path, b"new", ReplacementAccess::Keep).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        prepared.commit_after(|| Ok(())).unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_failed_check_leaves_the_target_and_no_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        file_with_mode(&path, 0o640);
        PreparedReplacement::new(&path, b"new", ReplacementAccess::Keep)
            .unwrap()
            .commit_after(|| anyhow::bail!("raced"))
            .unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(mode(&path), 0o640);
        assert!(siblings(dir.path()).is_empty());
    }

    #[test]
    fn a_symlink_is_replaced_by_a_file_with_its_targets_mode() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.md");
        let link = dir.path().join("link.md");
        file_with_mode(&real, 0o640);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"new").unwrap();
        assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(mode(&link), 0o640);
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "old");
    }

    #[test]
    fn a_name_near_the_length_limit_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.md", "é".repeat(125)));
        file_with_mode(&path, 0o644);
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    /// Needs a second group this user belongs to; says so when there is none.
    #[test]
    fn the_group_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        file_with_mode(&path, 0o640);
        let own = std::fs::metadata(&path).unwrap().gid();
        let mut groups = vec![0; 256];
        // SAFETY: `groups` has room for the number of entries passed.
        let count = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(count).unwrap_or(0));
        let Some(other) = groups
            .into_iter()
            .find(|gid| *gid != own && std::os::unix::fs::chown(&path, None, Some(*gid)).is_ok())
        else {
            eprintln!("skipped: no second group");
            return;
        };
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().gid(), other);
        assert_eq!(mode(&path), 0o640);
    }

    /// Only root may give a file to a group it is not in, so for anyone else
    /// this is the refused case.
    #[test]
    fn a_group_that_cannot_be_kept_narrows_access() {
        // SAFETY: takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: running as root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for (before, after) in [(0o640, 0o600), (0o664, 0o644), (0o604, 0o600)] {
            let path = dir.path().join(format!("{before:o}"));
            file_with_mode(&path, 0o600);
            Access {
                mode: before,
                gid: 3_999_999_999,
                acl: None,
            }
            .apply(&File::open(&path).unwrap(), &path);
            assert_eq!(mode(&path), after, "{before:o}");
        }
    }

    #[cfg(target_os = "linux")]
    mod with_acl {
        use super::*;

        const USER_OBJ: u16 = 0x01;
        const USER: u16 = 0x02;
        const GROUP_OBJ: u16 = 0x04;
        const MASK: u16 = 0x10;
        const OTHER: u16 = 0x20;

        /// Owner `rw`, one named user `r`, the owning group nothing, mask `r`.
        fn named_reader() -> Vec<u8> {
            let mut value = 2u32.to_le_bytes().to_vec();
            for (tag, permission, id) in [
                (USER_OBJ, 6u16, u32::MAX),
                (USER, 4, 12345),
                (GROUP_OBJ, 0, u32::MAX),
                (MASK, 4, u32::MAX),
                (OTHER, 0, u32::MAX),
            ] {
                value.extend(tag.to_le_bytes());
                value.extend(permission.to_le_bytes());
                value.extend(id.to_le_bytes());
            }
            value
        }

        #[test]
        fn an_access_acl_is_kept() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("doc.md");
            file_with_mode(&path, 0o600);
            if let Err(error) = acl::write(&File::open(&path).unwrap(), &named_reader()) {
                eprintln!("skipped: no ACLs here: {error}");
                return;
            }
            // The group bits show the mask, not what the group may do.
            assert_eq!(mode(&path), 0o640);
            write_atomic(&path, b"new").unwrap();
            assert_eq!(acl::read(&path).unwrap(), Some(named_reader()));
            assert_eq!(mode(&path), 0o640);
        }

        #[test]
        fn an_inherited_default_acl_does_not_widen_the_target() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("doc.md");
            file_with_mode(&path, 0o640);
            let directory = std::ffi::CString::new(dir.path().to_str().unwrap()).unwrap();
            let value = named_reader();
            // SAFETY: both strings are NUL-terminated and `value` is live.
            let set = unsafe {
                libc::setxattr(
                    directory.as_ptr(),
                    c"system.posix_acl_default".as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            };
            if set != 0 {
                eprintln!("skipped: no ACLs here");
                return;
            }
            write_atomic(&path, b"new").unwrap();
            assert_eq!(acl::read(&path).unwrap(), None);
            assert_eq!(mode(&path), 0o640);
        }
    }
}
