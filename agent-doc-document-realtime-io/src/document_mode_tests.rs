//! `#q-841d04c716aa`: a detached write keeps who may access the document.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn document(dir: &Path, mode: u32) -> PathBuf {
    std::fs::create_dir_all(dir.join(".agent-doc")).unwrap();
    let doc = dir.join("plan.md");
    std::fs::write(&doc, "before\n").unwrap();
    std::fs::set_permissions(&doc, std::fs::Permissions::from_mode(mode)).unwrap();
    doc
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// The mode a plain `create` gets here, whatever this process's umask is.
fn default_mode(dir: &Path) -> u32 {
    let probe = dir.join("probe");
    std::fs::write(&probe, "").unwrap();
    mode(&probe)
}

#[test]
fn detached_writes_keep_the_document_mode() {
    for expected in [0o644, 0o600, 0o664, 0o640, 0o444, 0o755] {
        let dir = tempfile::tempdir().unwrap();
        let doc = document(dir.path(), expected);

        crate::atomic_write_through_authority(&doc, "one\n").unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), "one\n");
        assert_eq!(mode(&doc), expected, "plain write of {expected:o}");

        crate::atomic_write_if_current_through_authority(&doc, "two\n", "one\n", "mode_test")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), "two\n");
        assert_eq!(mode(&doc), expected, "compared write of {expected:o}");

        crate::atomic_write_force_disk_through_authority(&doc, "three\n").unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), "three\n");
        assert_eq!(mode(&doc), expected, "forced write of {expected:o}");
    }
}

#[test]
fn a_new_document_gets_the_default_mode_and_a_sidecar_is_always_private() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
    let expected = default_mode(dir.path());

    let doc = dir.path().join("new.md");
    crate::atomic_write_through_authority(&doc, "new\n").unwrap();
    assert_eq!(mode(&doc), expected);

    let sidecar = dir.path().join(".agent-doc/state.md");
    for _ in 0..2 {
        crate::atomic_write_through_authority(&sidecar, "private\n").unwrap();
        assert_eq!(mode(&sidecar), 0o600);
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn a_refused_compared_write_changes_neither_the_document_nor_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let doc = document(dir.path(), 0o640);
    crate::atomic_write_if_current_through_authority(&doc, "mine\n", "stale\n", "mode_test")
        .unwrap_err();
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), "before\n");
    assert_eq!(mode(&doc), 0o640);
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains("tmp"))
        .collect();
    assert!(left.is_empty(), "temp file left behind: {left:?}");
}
