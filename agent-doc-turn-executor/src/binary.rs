use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The explicit build pin (`#hermeticbuildpin`). When set, it names the exact
/// `agent-doc` executable this process and every `agent-doc` child it spawns
/// or re-execs must run. A pin never falls back to the running image, `PATH`,
/// or a home-relative install, even when the pinned file has disappeared: a
/// launch then fails naming the pin instead of silently running another build.
pub const AGENT_DOC_BIN_ENV: &str = "AGENT_DOC_BIN";

/// How a process may find the `agent-doc` build it and its children run
/// (`#hermeticbuildpin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryDiscovery {
    /// A shipped build: follow the running image, then argv0, `PATH`, and the
    /// usual home installs, so recycle and hot-reload reach a newer install.
    Installed,
    /// A build compiled for a test run (this crate's `test-support` feature,
    /// which Cargo unifies into the `agent-doc` binary a test target builds).
    /// It runs only its own image, or an explicit [`AGENT_DOC_BIN_ENV`] pin,
    /// and never discovers a binary on `PATH` or under `HOME`, so local test
    /// results cannot depend on whatever `agent-doc` happens to be installed.
    BuildUnderTest,
}

impl BinaryDiscovery {
    /// The discovery policy compiled into this image.
    pub const fn for_this_build() -> Self {
        if cfg!(feature = "test-support") {
            Self::BuildUnderTest
        } else {
            Self::Installed
        }
    }
}

/// The `agent-doc` build a process resolved, and how it was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentDocBinary {
    /// [`AGENT_DOC_BIN_ENV`] names this exact build.
    Pinned(PathBuf),
    /// A build under test running its own image.
    BuildUnderTest(PathBuf),
    /// Production discovery (running image, argv0, `PATH`, home installs).
    Discovered(PathBuf),
}

impl AgentDocBinary {
    pub fn path(&self) -> &Path {
        match self {
            Self::Pinned(path) | Self::BuildUnderTest(path) | Self::Discovered(path) => path,
        }
    }

    pub fn into_path(self) -> PathBuf {
        match self {
            Self::Pinned(path) | Self::BuildUnderTest(path) | Self::Discovered(path) => path,
        }
    }

    /// Whether every `agent-doc` child must run exactly this build.
    pub fn is_hermetic(&self) -> bool {
        !matches!(self, Self::Discovered(_))
    }

    /// Hand this identity to an `agent-doc` child explicitly, as an absolute
    /// [`AGENT_DOC_BIN_ENV`] pin, so the child (and its own recycles and
    /// handoffs) runs this same build whatever its cwd, `PATH`, or `HOME`.
    /// A production (discovered) identity passes nothing, which keeps
    /// "recycle onto the newer install" behavior for real installs.
    pub fn pin_child(&self, command: &mut std::process::Command) {
        if self.is_hermetic() {
            command.env(AGENT_DOC_BIN_ENV, self.path());
        }
    }
}

/// Resolve the `agent-doc` build this process runs, with how it was found.
pub fn resolve_current_agent_doc_binary() -> Result<AgentDocBinary> {
    let cwd = std::env::current_dir().context("failed to resolve current working directory")?;
    resolve_agent_doc_binary_with_discovery(
        BinaryDiscovery::for_this_build(),
        std::env::var_os(AGENT_DOC_BIN_ENV),
        std::env::current_exe().ok(),
        std::env::args_os().next(),
        std::env::var_os("PATH"),
        std::env::var_os("HOME"),
        &cwd,
    )
}

/// Resolve the freshly installed launchable `agent-doc` binary path.
///
/// An explicit [`AGENT_DOC_BIN_ENV`] pin wins and is never second-guessed. A
/// build under test then uses only its own image. A shipped build prefers a
/// launchable `current_exe`, but skips missing or deleted mapped inodes,
/// rejects host executables from embedded editor/plugin processes, and falls
/// back to argv0, PATH, and common user install locations so recycle and
/// child-process launch paths target the binary on disk.
pub fn current_agent_doc_binary() -> Result<PathBuf> {
    resolve_current_agent_doc_binary().map(AgentDocBinary::into_path)
}

/// Whether this process may only ever run one exact `agent-doc` build: an
/// explicit pin is set, or the image was compiled for a test run. Supervisor
/// re-exec uses this to drop its `PATH` fallback candidate.
pub fn binary_resolution_is_hermetic() -> bool {
    std::env::var_os(AGENT_DOC_BIN_ENV).is_some_and(|raw| !raw.is_empty())
        || BinaryDiscovery::for_this_build() == BinaryDiscovery::BuildUnderTest
}

/// Resolve the installed `agent-doc` command without considering the currently
/// mapped executable image. Supervisor hot-reload uses this path because a
/// launchable source-build `current_exe` can still be stale relative to the
/// binary installed on `PATH`. A pinned process and a build under test have
/// no "installed" build other than their own, so they resolve exactly as
/// [`current_agent_doc_binary`] does (`#hermeticbuildpin`).
pub fn installed_agent_doc_binary() -> Result<PathBuf> {
    if binary_resolution_is_hermetic() {
        return current_agent_doc_binary();
    }
    let cwd = std::env::current_dir().context("failed to resolve current working directory")?;
    resolve_installed_agent_doc_binary_from_env(
        std::env::var_os(AGENT_DOC_BIN_ENV),
        std::env::var_os("PATH"),
        std::env::var_os("HOME"),
        &cwd,
    )
}

pub fn resolve_installed_agent_doc_binary_from_env(
    override_bin: Option<OsString>,
    path_env: Option<OsString>,
    home: Option<OsString>,
    cwd: &Path,
) -> Result<PathBuf> {
    resolve_agent_doc_binary_from_env(
        override_bin,
        None,
        Some(OsString::from("agent-doc")),
        path_env,
        home,
        cwd,
    )
}

/// The explicit pin in `raw`, made absolute against `cwd`. A pin that does
/// not name an `agent-doc` executable is refused rather than ignored, because
/// ignoring it would fall through to discovery and run some other build.
fn pinned_agent_doc_binary(raw: Option<&OsStr>, cwd: &Path) -> Result<Option<PathBuf>> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let path = Path::new(raw);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if !path_looks_like_agent_doc_binary(&candidate) {
        anyhow::bail!(
            "{AGENT_DOC_BIN_ENV}={} does not name an agent-doc executable; a pinned build is never replaced by discovery (#hermeticbuildpin)",
            candidate.display()
        );
    }
    Ok(Some(candidate))
}

/// The running image of a build under test, or the error that names why it
/// cannot be found. A Linux `current_exe` whose file was replaced by a rebuild
/// reads `<path> (deleted)`; the same path is the rebuilt build under test.
fn own_build_under_test_image(
    current_exe: Option<PathBuf>,
    argv0: Option<OsString>,
    cwd: &Path,
) -> Result<PathBuf> {
    if let Some(path) = current_exe.as_ref() {
        if launchable_agent_doc_binary(path) {
            return Ok(path.clone());
        }
        if let Some(rebuilt) = path
            .to_str()
            .and_then(|raw| raw.strip_suffix(" (deleted)"))
            .map(PathBuf::from)
            && launchable_agent_doc_binary(&rebuilt)
        {
            return Ok(rebuilt);
        }
    }
    if let Some(raw_argv0) = argv0.as_deref() {
        let argv0_path = Path::new(raw_argv0);
        if has_path_separator(argv0_path) {
            let candidate = if argv0_path.is_absolute() {
                argv0_path.to_path_buf()
            } else {
                cwd.join(argv0_path)
            };
            if launchable_agent_doc_binary(&candidate) {
                return Ok(candidate);
            }
        }
    }
    let running = current_exe
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    anyhow::bail!(
        "this agent-doc image was compiled for a test run and cannot locate its own build (running image {running}); \
         set {AGENT_DOC_BIN_ENV} to the build under test. A build under test never falls back to an agent-doc on PATH or under HOME (#hermeticbuildpin)"
    )
}

/// [`resolve_agent_doc_binary_from_env`] under an explicit discovery policy.
pub fn resolve_agent_doc_binary_with_discovery(
    discovery: BinaryDiscovery,
    override_bin: Option<OsString>,
    current_exe: Option<PathBuf>,
    argv0: Option<OsString>,
    path_env: Option<OsString>,
    home: Option<OsString>,
    cwd: &Path,
) -> Result<AgentDocBinary> {
    if let Some(pin) = pinned_agent_doc_binary(override_bin.as_deref(), cwd)? {
        return Ok(AgentDocBinary::Pinned(pin));
    }
    match discovery {
        BinaryDiscovery::BuildUnderTest => {
            own_build_under_test_image(current_exe, argv0, cwd).map(AgentDocBinary::BuildUnderTest)
        }
        BinaryDiscovery::Installed => {
            discover_agent_doc_binary(current_exe, argv0, path_env, home, cwd)
                .map(AgentDocBinary::Discovered)
        }
    }
}

/// Production resolution: an explicit pin wins, otherwise discovery.
pub fn resolve_agent_doc_binary_from_env(
    override_bin: Option<OsString>,
    current_exe: Option<PathBuf>,
    argv0: Option<OsString>,
    path_env: Option<OsString>,
    home: Option<OsString>,
    cwd: &Path,
) -> Result<PathBuf> {
    resolve_agent_doc_binary_with_discovery(
        BinaryDiscovery::Installed,
        override_bin,
        current_exe,
        argv0,
        path_env,
        home,
        cwd,
    )
    .map(AgentDocBinary::into_path)
}

fn discover_agent_doc_binary(
    current_exe: Option<PathBuf>,
    argv0: Option<OsString>,
    path_env: Option<OsString>,
    home: Option<OsString>,
    cwd: &Path,
) -> Result<PathBuf> {
    let stale_current_exe = match current_exe {
        Some(path) if launchable_agent_doc_binary(&path) => return Ok(path),
        other => other,
    };

    let mut path_search_names = Vec::new();
    if let Some(raw_argv0) = argv0.as_deref() {
        let argv0_path = Path::new(raw_argv0);
        if has_path_separator(argv0_path) {
            let candidate = if argv0_path.is_absolute() {
                argv0_path.to_path_buf()
            } else {
                cwd.join(argv0_path)
            };
            if launchable_agent_doc_binary(&candidate) {
                return Ok(candidate);
            }
        } else if !raw_argv0.is_empty() && token_looks_like_agent_doc_binary(raw_argv0) {
            path_search_names.push(raw_argv0.to_os_string());
        }
    }
    if !path_search_names
        .iter()
        .any(|name| name == OsStr::new("agent-doc"))
    {
        path_search_names.push(OsString::from("agent-doc"));
    }

    if let Some(path_env) = path_env {
        for dir in std::env::split_paths(&path_env) {
            for name in &path_search_names {
                let candidate = dir.join(name);
                if launchable_agent_doc_binary(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    if let Some(home) = home {
        let home = PathBuf::from(home);
        for candidate in [
            home.join("bin/agent-doc"),
            home.join(".local/bin/agent-doc"),
            home.join(".cargo/bin/agent-doc"),
            PathBuf::from("/usr/local/bin/agent-doc"),
        ] {
            if launchable_agent_doc_binary(&candidate) {
                return Ok(candidate);
            }
        }
    } else {
        let candidate = PathBuf::from("/usr/local/bin/agent-doc");
        if launchable_agent_doc_binary(&candidate) {
            return Ok(candidate);
        }
    }

    let stale = stale_current_exe
        .as_ref()
        .map(|path| format!("; skipped missing current_exe {}", path.display()))
        .unwrap_or_default();
    anyhow::bail!("failed to locate launchable agent-doc binary{stale}");
}

fn launchable_agent_doc_binary(path: &Path) -> bool {
    !path_has_deleted_mapping_suffix(path)
        && path_looks_like_agent_doc_binary(path)
        && launchable_file(path)
}

fn launchable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

fn path_looks_like_agent_doc_binary(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("agent-doc"))
}

fn path_has_deleted_mapping_suffix(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(" (deleted)"))
}

fn token_looks_like_agent_doc_binary(token: &OsStr) -> bool {
    Path::new(token)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("agent-doc"))
}

fn has_path_separator(path: &Path) -> bool {
    path.is_absolute() || path.components().count() > 1
}

pub fn internal_command_spawn_context(command: &str, exe: &Path) -> String {
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|err| format!("<unavailable: {err}>"));
    let path_present = std::env::var_os("PATH").is_some();
    format!(
        "failed to spawn `agent-doc {command}` (binary={}, cwd={}, PATH_present={})",
        exe.display(),
        cwd,
        path_present
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agent-doc-turn-executor-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn agent_doc_binary_resolution_works_without_path_when_current_exe_exists() {
        let dir = temp_dir("current");
        let current = dir.join("agent-doc-current");
        std::fs::write(&current, "binary").unwrap();

        let resolved =
            resolve_agent_doc_binary_from_env(None, Some(current.clone()), None, None, None, &dir)
                .unwrap();

        assert_eq!(resolved, current);
    }

    #[test]
    fn agent_doc_binary_resolution_falls_back_when_current_exe_is_stale() {
        let dir = temp_dir("fallback");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fallback = bin_dir.join("agent-doc");
        std::fs::write(&fallback, "binary").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(dir.join("agent-doc (deleted)")),
            Some(OsString::from("agent-doc")),
            Some(bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, fallback);
    }

    #[test]
    fn controller_binary_resolution_prefers_existing_current_exe() {
        let dir = temp_dir("prefer-current");
        let current = dir.join("agent-doc-current");
        let path_bin_dir = dir.join("bin");
        let path_bin = path_bin_dir.join("agent-doc");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::write(&current, "current").unwrap();
        std::fs::write(&path_bin, "path").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(current.clone()),
            Some(OsString::from("agent-doc")),
            Some(path_bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, current);
    }

    #[test]
    fn installed_binary_resolution_uses_path_instead_of_a_launchable_current_image() {
        let dir = temp_dir("installed-not-current");
        let source_build = dir.join("agent-doc-source-build");
        let path_bin_dir = dir.join("bin");
        let installed = path_bin_dir.join("agent-doc");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::write(&source_build, "source build").unwrap();
        std::fs::write(&installed, "installed").unwrap();

        let resolved = resolve_installed_agent_doc_binary_from_env(
            None,
            Some(path_bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, installed);
        assert_ne!(resolved, source_build);
    }

    #[test]
    fn controller_binary_resolution_falls_back_to_path_when_current_exe_is_missing() {
        let dir = temp_dir("missing-current");
        let path_bin_dir = dir.join("bin");
        let path_bin = path_bin_dir.join("agent-doc");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::write(&path_bin, "path").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(dir.join("deleted-agent-doc")),
            Some(OsString::from("agent-doc")),
            Some(path_bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, path_bin);
    }

    #[test]
    fn controller_binary_resolution_skips_deleted_proc_self_exe_suffix() {
        let dir = temp_dir("deleted-suffix");
        let path_bin_dir = dir.join("bin");
        let path_bin = path_bin_dir.join("agent-doc");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::write(&path_bin, "fresh").unwrap();

        let deleted_exe = dir.join("agent-doc (deleted)");
        assert!(!deleted_exe.exists());

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(deleted_exe),
            Some(OsString::from("agent-doc")),
            Some(path_bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, path_bin);
    }

    #[test]
    fn controller_binary_resolution_skips_existing_deleted_proc_self_exe_suffix() {
        let dir = temp_dir("existing-deleted-suffix");
        let path_bin_dir = dir.join("bin");
        let path_bin = path_bin_dir.join("agent-doc");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::write(&path_bin, "fresh").unwrap();

        let deleted_exe = dir.join("agent-doc (deleted)");
        std::fs::write(&deleted_exe, "old mapped executable").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(deleted_exe),
            Some(OsString::from("agent-doc")),
            Some(path_bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, path_bin);
    }

    #[test]
    fn controller_binary_resolution_rejects_embedded_ide_current_exe() {
        let dir = temp_dir("embedded-ide");
        let idea = dir.join("idea");
        let path_bin_dir = dir.join("bin");
        let path_bin = path_bin_dir.join("agent-doc");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::write(&idea, "ide").unwrap();
        std::fs::write(&path_bin, "agent-doc").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(idea),
            Some(OsString::from("idea")),
            Some(path_bin_dir.into_os_string()),
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, path_bin);
    }

    #[test]
    fn controller_binary_resolution_uses_explicit_agent_doc_override() {
        let dir = temp_dir("override");
        let override_bin = dir.join("agent-doc-dev");
        let current = dir.join("idea");
        std::fs::write(&override_bin, "agent-doc").unwrap();
        std::fs::write(&current, "ide").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            Some(override_bin.clone().into_os_string()),
            Some(current),
            Some(OsString::from("idea")),
            None,
            None,
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, override_bin);
    }

    #[test]
    fn controller_binary_resolution_uses_home_install_when_ide_path_is_sparse() {
        let dir = temp_dir("home-install");
        let home = dir.join("home");
        let home_bin = home.join(".cargo/bin");
        let agent_doc = home_bin.join("agent-doc");
        std::fs::create_dir_all(&home_bin).unwrap();
        std::fs::write(&agent_doc, "agent-doc").unwrap();
        let current = dir.join("idea");
        std::fs::write(&current, "ide").unwrap();

        let resolved = resolve_agent_doc_binary_from_env(
            None,
            Some(current),
            Some(OsString::from("idea")),
            None,
            Some(home.into_os_string()),
            &dir,
        )
        .unwrap();

        assert_eq!(resolved, agent_doc);
    }

    /// `#hermeticbuildpin`: a stub that stands in for "whatever is installed".
    fn installed_stubs(dir: &Path) -> (OsString, OsString) {
        let path_bin = dir.join("path-bin");
        let home = dir.join("home");
        std::fs::create_dir_all(&path_bin).unwrap();
        std::fs::create_dir_all(home.join(".cargo/bin")).unwrap();
        std::fs::write(path_bin.join("agent-doc"), "installed").unwrap();
        std::fs::write(home.join(".cargo/bin/agent-doc"), "installed").unwrap();
        (path_bin.into_os_string(), home.into_os_string())
    }

    #[test]
    fn a_pin_whose_build_disappeared_never_falls_back_to_discovery() {
        // The leaked-test-controller shape: `AGENT_DOC_BIN` named a worktree
        // build that was later removed, and the next recycle ran the
        // installed binary from PATH instead.
        let dir = temp_dir("pin-gone");
        let (path_env, home) = installed_stubs(&dir);
        let pin = dir.join("removed-worktree/target/debug/agent-doc");
        let current = dir.join("agent-doc-current");
        std::fs::write(&current, "binary").unwrap();
        for discovery in [BinaryDiscovery::Installed, BinaryDiscovery::BuildUnderTest] {
            let resolved = resolve_agent_doc_binary_with_discovery(
                discovery,
                Some(pin.clone().into_os_string()),
                Some(current.clone()),
                Some(OsString::from("agent-doc")),
                Some(path_env.clone()),
                Some(home.clone()),
                &dir,
            )
            .unwrap();
            assert_eq!(
                resolved,
                AgentDocBinary::Pinned(pin.clone()),
                "{discovery:?}"
            );
        }
    }

    #[test]
    fn a_pin_that_names_no_agent_doc_binary_is_refused_not_ignored() {
        let dir = temp_dir("pin-bad-name");
        let (path_env, home) = installed_stubs(&dir);
        let err = resolve_agent_doc_binary_with_discovery(
            BinaryDiscovery::Installed,
            Some(OsString::from("/usr/bin/true")),
            None,
            Some(OsString::from("agent-doc")),
            Some(path_env),
            Some(home),
            &dir,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("#hermeticbuildpin"), "{err:#}");
    }

    #[test]
    fn a_relative_pin_becomes_absolute_for_children_in_another_cwd() {
        let dir = temp_dir("pin-relative");
        let resolved = resolve_agent_doc_binary_with_discovery(
            BinaryDiscovery::Installed,
            Some(OsString::from("target/debug/agent-doc")),
            None,
            None,
            None,
            None,
            &dir,
        )
        .unwrap();
        assert_eq!(
            resolved,
            AgentDocBinary::Pinned(dir.join("target/debug/agent-doc"))
        );
    }

    #[test]
    fn a_build_under_test_runs_its_own_image() {
        let dir = temp_dir("under-test-own");
        let (path_env, home) = installed_stubs(&dir);
        let own = dir.join("target/debug/agent-doc");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, "build under test").unwrap();
        let resolved = resolve_agent_doc_binary_with_discovery(
            BinaryDiscovery::BuildUnderTest,
            None,
            Some(own.clone()),
            Some(own.clone().into_os_string()),
            Some(path_env.clone()),
            Some(home.clone()),
            &dir,
        )
        .unwrap();
        assert_eq!(resolved, AgentDocBinary::BuildUnderTest(own.clone()));

        // A rebuild replaced the file: Linux reports `<path> (deleted)` and
        // the rebuilt build under test lives at the same path.
        let resolved = resolve_agent_doc_binary_with_discovery(
            BinaryDiscovery::BuildUnderTest,
            None,
            Some(PathBuf::from(format!("{} (deleted)", own.display()))),
            Some(OsString::from("agent-doc")),
            Some(path_env),
            Some(home),
            &dir,
        )
        .unwrap();
        assert_eq!(resolved, AgentDocBinary::BuildUnderTest(own));
    }

    #[test]
    fn a_build_under_test_never_discovers_an_agent_doc_on_path_or_under_home() {
        let dir = temp_dir("under-test-no-discovery");
        let (path_env, home) = installed_stubs(&dir);
        // Its own image is gone (worktree removed), or it is a test harness
        // whose image is not an `agent-doc` binary at all.
        for current_exe in [
            dir.join("removed/target/debug/agent-doc (deleted)"),
            dir.join("target/debug/deps/test_cli-0123456789abcdef"),
        ] {
            if current_exe.to_string_lossy().contains("deps") {
                std::fs::create_dir_all(current_exe.parent().unwrap()).unwrap();
                std::fs::write(&current_exe, "harness").unwrap();
            }
            let err = resolve_agent_doc_binary_with_discovery(
                BinaryDiscovery::BuildUnderTest,
                None,
                Some(current_exe.clone()),
                Some(OsString::from("agent-doc")),
                Some(path_env.clone()),
                Some(home.clone()),
                &dir,
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("never falls back"),
                "{}: {err:#}",
                current_exe.display()
            );
        }
    }

    #[test]
    fn only_a_hermetic_identity_pins_its_children() {
        let path = PathBuf::from("/w/target/debug/agent-doc");
        for (binary, pinned) in [
            (AgentDocBinary::Pinned(path.clone()), true),
            (AgentDocBinary::BuildUnderTest(path.clone()), true),
            (AgentDocBinary::Discovered(path.clone()), false),
        ] {
            let mut command = std::process::Command::new("true");
            binary.pin_child(&mut command);
            let env = command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(AGENT_DOC_BIN_ENV))
                .and_then(|(_, value)| value.map(PathBuf::from));
            assert_eq!(env, pinned.then(|| path.clone()), "{binary:?}");
        }
    }

    #[test]
    fn internal_spawn_context_names_binary_cwd_and_path_presence() {
        let context = internal_command_spawn_context("finalize", Path::new("/tmp/agent-doc"));
        assert!(context.contains("agent-doc finalize"));
        assert!(context.contains("binary=/tmp/agent-doc"));
        assert!(context.contains("cwd="));
        assert!(context.contains("PATH_present="));
    }
}
