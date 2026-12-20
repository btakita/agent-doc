use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static BINARY_INSTALL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn platform_lib_name() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "libagent_doc.so"
    }
    #[cfg(target_os = "macos")]
    {
        "libagent_doc.dylib"
    }
    #[cfg(target_os = "windows")]
    {
        "agent_doc.dll"
    }
}

fn platform_lib_ext() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "so"
    }
    #[cfg(target_os = "macos")]
    {
        "dylib"
    }
    #[cfg(target_os = "windows")]
    {
        "dll"
    }
}

pub fn versioned_lib_name(version: &str) -> String {
    #[cfg(target_os = "linux")]
    {
        format!("libagent_doc-{}.so", version)
    }
    #[cfg(target_os = "macos")]
    {
        format!("libagent_doc-{}.dylib", version)
    }
    #[cfg(target_os = "windows")]
    {
        format!("agent_doc-{}.dll", version)
    }
}

pub fn install_versioned(source: &Path, target_dir: &Path, version: &str) -> Result<PathBuf> {
    let versioned = versioned_lib_name(version);
    let dst = target_dir.join(&versioned);
    let symlink = target_dir.join(platform_lib_name());
    let tmp_symlink = target_dir.join(format!("{}.tmp", platform_lib_name()));

    // Atomic file replace: copy to temp, then rename. This creates a new inode
    // so any existing mmap (e.g., IDEA's FFI handle) remains valid on the old inode.
    let tmp_dst = target_dir.join(format!(".{}.tmp", versioned));
    std::fs::copy(source, &tmp_dst)
        .with_context(|| format!("copy {} -> {}", source.display(), tmp_dst.display()))?;
    std::fs::rename(&tmp_dst, &dst)
        .with_context(|| format!("rename {} -> {}", tmp_dst.display(), dst.display()))?;

    // Atomic symlink swap: create temp symlink, then rename over the real one.
    // Use relative target so the symlink works if the directory is moved.
    if tmp_symlink.exists() {
        std::fs::remove_file(&tmp_symlink)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&versioned, &tmp_symlink)
        .with_context(|| format!("symlink {} -> {}", tmp_symlink.display(), versioned))?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&versioned, &tmp_symlink)
        .with_context(|| format!("symlink {} -> {}", tmp_symlink.display(), versioned))?;

    std::fs::rename(&tmp_symlink, &symlink)
        .with_context(|| format!("rename {} -> {}", tmp_symlink.display(), symlink.display()))?;

    Ok(dst)
}

/// Resolve Cargo's binary install directory without consulting the currently
/// executing binary. The caller may be a just-built staging executable, so
/// `current_exe().parent()` would point at `target/`, not the live install.
pub fn default_binary_target_dir() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("CARGO_INSTALL_ROOT") {
        return Ok(PathBuf::from(root).join("bin"));
    }
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        return Ok(PathBuf::from(home).join("bin"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("cannot resolve Cargo binary directory: HOME/USERPROFILE is unset")?;
    Ok(PathBuf::from(home).join(".cargo").join("bin"))
}

pub(crate) fn platform_binary_name() -> &'static str {
    #[cfg(windows)]
    {
        "agent-doc.exe"
    }
    #[cfg(not(windows))]
    {
        "agent-doc"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ReleaseVersion {
    major: u64,
    minor: u64,
    patch: u64,
}

impl std::fmt::Display for ReleaseVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_release_version(output: &str) -> Option<ReleaseVersion> {
    output.split_whitespace().find_map(|token| {
        let core = token
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or(token);
        let mut parts = core.split('.');
        let version = ReleaseVersion {
            major: parts.next()?.parse().ok()?,
            minor: parts.next()?.parse().ok()?,
            patch: parts.next()?.parse().ok()?,
        };
        parts.next().is_none().then_some(version)
    })
}

fn installed_binary_version(destination: &Path) -> Option<ReleaseVersion> {
    if !destination.is_file() {
        return None;
    }
    let output = Command::new(destination).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_release_version(&String::from_utf8_lossy(&output.stdout))
        .or_else(|| parse_release_version(&String::from_utf8_lossy(&output.stderr)))
}

fn allow_binary_downgrade() -> bool {
    std::env::var("AGENT_DOC_ALLOW_DOWNGRADE")
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

fn ensure_binary_install_is_monotonic(source: &Path, destination: &Path) -> Result<()> {
    if allow_binary_downgrade() {
        return Ok(());
    }
    let Some(installed) = installed_binary_version(destination) else {
        return Ok(());
    };
    let candidate = installed_binary_version(source)
        .or_else(|| parse_release_version(env!("CARGO_PKG_VERSION")))
        .context("agent-doc package version is not a release triplet")?;
    if candidate >= installed {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to downgrade installed agent-doc from {installed} to {candidate}: \
         an older binary can replay stale closeout logic against live Lazily/editor state. \
         Build from the current checkout, or set AGENT_DOC_ALLOW_DOWNGRADE=1 for an \
         intentional compatibility test"
    );
}

/// Install an already-built agent-doc executable with a same-directory atomic
/// rename. Existing supervisors keep their old inode alive while new exec/spawn
/// calls see either the complete old binary or the complete new binary; there is
/// never a missing-path handoff window.
pub fn install_binary_atomic(source: &Path, target_dir: &Path) -> Result<PathBuf> {
    let metadata = std::fs::metadata(source)
        .with_context(|| format!("read built binary metadata {}", source.display()))?;
    if !metadata.is_file() {
        anyhow::bail!("built binary source is not a file: {}", source.display());
    }

    std::fs::create_dir_all(target_dir)
        .with_context(|| format!("create binary install directory {}", target_dir.display()))?;
    let destination = target_dir.join(platform_binary_name());
    ensure_binary_install_is_monotonic(source, &destination)?;
    let sequence = BINARY_INSTALL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = target_dir.join(format!(
        ".{}.install-{}-{sequence}",
        platform_binary_name(),
        std::process::id()
    ));

    let install_result = (|| -> Result<()> {
        std::fs::copy(source, &temporary).with_context(|| {
            format!(
                "copy staged binary {} -> {}",
                source.display(),
                temporary.display()
            )
        })?;
        std::fs::set_permissions(&temporary, metadata.permissions()).with_context(|| {
            format!("preserve executable permissions on {}", temporary.display())
        })?;
        std::fs::File::open(&temporary)
            .with_context(|| format!("open staged binary {} for sync", temporary.display()))?
            .sync_all()
            .with_context(|| format!("sync staged binary {}", temporary.display()))?;
        std::fs::rename(&temporary, &destination).with_context(|| {
            format!(
                "atomically replace installed binary {} -> {}",
                temporary.display(),
                destination.display()
            )
        })?;
        Ok(())
    })();

    if install_result.is_err() && temporary.exists() {
        let _ = std::fs::remove_file(&temporary);
    }
    install_result?;
    eprintln!(
        "[binary-install] {} -> {} (atomic rename; live process inodes preserved)",
        source.display(),
        destination.display()
    );
    Ok(destination)
}

pub fn run(source: Option<&str>, target_dir: Option<&str>, profile: &str) -> Result<()> {
    let source_path = source.map(PathBuf::from);
    let target_dir = target_dir.map(PathBuf::from);
    run_paths(
        source_path.as_deref(),
        target_dir.as_deref(),
        profile,
        INSTALLER_BUILD_ID,
    )
}

/// `expected_build_id` is the IPC build id of the binary this library will pair
/// with: [`INSTALLER_BUILD_ID`] for `agent-doc lib-install`, or the id embedded
/// in the freshly built binary for `self-install` (whose installer is the OLD
/// binary). See [`validate_build_identity_matches_installer`].
pub(crate) fn run_paths(
    source: Option<&Path>,
    target_dir: Option<&Path>,
    profile: &str,
    expected_build_id: &str,
) -> Result<()> {
    let version = env!("CARGO_PKG_VERSION");
    let ext = platform_lib_ext();
    let profile = normalized_profile(profile);

    let source_path = match source {
        Some(s) => s.to_path_buf(),
        None => {
            let cwd = std::env::current_dir()?;
            let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
            profile_lib_path(&cwd, cargo_target_dir.as_deref(), profile)
        }
    };

    if !source_path.exists() {
        anyhow::bail!(
            "[lib-install] source not found: {}\nBuild with: cargo build --profile {} --lib",
            source_path.display(),
            profile
        );
    }
    validate_required_editor_abi_symbols(&source_path)?;
    validate_build_identity_matches_installer(&source_path, expected_build_id)?;

    let target = match target_dir {
        Some(d) => d.to_path_buf(),
        None => {
            let exe = std::env::current_exe()?;
            exe.parent()
                .context("cannot determine binary directory")?
                .to_path_buf()
        }
    };

    let installed = install_versioned(&source_path, &target, version)?;
    eprintln!(
        "[lib-install] {} -> {} (symlink: libagent_doc.{})",
        source_path.display(),
        installed.display(),
        ext,
    );
    // `#gclibsoninstall` (GH #58): every install writes a new
    // `libagent_doc-<version>.so` beside the binary, and until now nothing ever
    // removed the predecessor — 14 superseded libraries / 425 MB on one
    // workspace, with 11 pid locks naming processes that had long since exited.
    // Reap here, where the current symlink is freshly correct, so the pile is
    // bounded by what is actually held rather than by release cadence. Stale
    // locks go with it: a lock naming a dead PID that is later reused would
    // otherwise make its version look held forever.
    crate::lib_gc::gc_libs_after_install(&target, "lib-install");
    // #autorecycle-on-install (upgrades #ctlrecycle R4 from print-only to action):
    // the JetBrains plugin hot-reloads this cdylib by mtime, but already-running
    // agent-doc controllers/supervisors keep serving the PRIOR binary until they
    // recycle. Instead of only printing the recycle hint, automatically mark every
    // running controller and open supervisor to recycle safely so the new
    // build goes live everywhere, not just in the editor cdylib. Controllers use
    // private-socket hydration, atomic promotion, and predecessor RPC drain;
    // supervisors remain turn-boundary gated. Opt out with a falsey
    // AGENT_DOC_RECYCLE_ON_INSTALL.
    crate::runtime_update::recycle_existing_runtimes_after_update("lib-install");

    // Proactively send the shared `reload_library` intent to editor adapters that
    // explicitly support safe hot reload. JetBrains uses a quiesce/drain/close
    // generation handoff; unknown adapters still require a process restart.
    signal_reload_after_install(version);

    Ok(())
}

fn signal_reload_after_install(version: &str) {
    let report = agent_doc_controller_io::project_controller::reload_library_all_projects(version);
    eprintln!(
        "[lib-install] reload_library intent: delivered {}/{} editor endpoints across {} projects ({} restart required, {} deferred mid-cycle, {} unavailable)",
        report.delivered,
        report.endpoints,
        report.projects,
        report.restart_required,
        report.deferred_cycle_open,
        report.failed
    );
    if report.deferred_cycle_open > 0 {
        // `#installstrandsreplica`: retiring the native generation that owns an
        // attached document's replica strands that document's own closeout. The
        // owning supervisor publishes the deferred reload at its next idle
        // boundary, so the editor reaches this build without an operator step.
        eprintln!(
            "[lib-install] {} editor endpoint(s) kept the previous native generation because an attached document is mid-cycle; the reload publishes at the next idle boundary",
            report.deferred_cycle_open
        );
    }
}

/// Deterministic report from [`reload_lib`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadLibReport {
    /// The cdylib version announced in the typed intent.
    pub lib_version: String,
    pub editor_projects: usize,
    pub editor_endpoints: usize,
    pub delivered: usize,
    pub restart_required: usize,
    pub failed: usize,
    /// `#installstrandsreplica` — endpoints that kept the previous generation
    /// because an attached document was mid-cycle.
    pub deferred_cycle_open: usize,
    /// GH #94 — the endpoints behind `failed`, each with its reason.
    pub failures: Vec<agent_doc_controller_io::project_controller::ReloadLibraryEndpointFailure>,
}

/// Send a typed `reload_library` intent to safe hot-reload editor members.
pub fn reload_lib() -> Result<ReloadLibReport> {
    let version = env!("CARGO_PKG_VERSION");
    let installed_library = std::env::current_exe()?
        .parent()
        .context("cannot determine agent-doc binary directory")?
        .join(platform_lib_name());
    validate_reload_library_matches_binary(&installed_library, INSTALLER_BUILD_ID)?;
    let fanout = agent_doc_controller_io::project_controller::reload_library_all_projects(version);
    Ok(ReloadLibReport {
        lib_version: version.to_string(),
        editor_projects: fanout.projects,
        editor_endpoints: fanout.endpoints,
        delivered: fanout.delivered,
        restart_required: fanout.restart_required,
        failed: fanout.failed,
        deferred_cycle_open: fanout.deferred_cycle_open,
        failures: fanout.failures,
    })
}

/// Refuse to announce a reload that cannot converge the editor with this
/// binary. The editor intent historically carried only the release version, so
/// a same-version binary-only install could be acknowledged while the installed
/// cdylib still belonged to an older source generation.
fn validate_reload_library_matches_binary(
    installed_library: &Path,
    binary_build_id: &str,
) -> Result<()> {
    if !installed_library.is_file() {
        anyhow::bail!(
            "[admin] reload-lib refused before sending an editor intent: installed library {} \
             is missing. Install the binary and library together with `make install` (or run a \
             matching `agent-doc lib-install`) before retrying.",
            installed_library.display(),
        );
    }
    if let Err(error) =
        validate_build_identity_matches_installer(installed_library, binary_build_id)
    {
        anyhow::bail!(
            "[admin] reload-lib refused before sending an editor intent: installed library {} \
             does not match the running agent-doc binary build {binary_build_id}; an acknowledged \
             semantic-version reload could not converge this pair. Install the binary and library \
             together with `make install` (or run a matching `agent-doc lib-install`) before \
             retrying. Validation detail: {error:#}",
            installed_library.display(),
        );
    }
    Ok(())
}

/// GH #94 — the exit verdict of `admin reload-lib`.
///
/// Success means every live endpoint acknowledged (or was reported as
/// restart-only). A deliberate mid-cycle deferral is safe for install fan-out,
/// but it is not success for the explicit operator command: that command is
/// also printed as a recovery step, and reporting success while the open cycle
/// prevents delivery creates a recovery loop. An endpoint that was unreachable or
/// refused the intent did NOT reload, so reporting `1 unavailable` with exit 0
/// let the attached-editor refusal's "run reload-lib, then retry" read as a
/// performed step. Name each endpoint and say plainly that the remedy is an
/// editor restart: reload-lib needs the very endpoint that is gone.
pub fn reload_lib_verdict(report: &ReloadLibReport) -> Result<()> {
    if report.failed == 0 && report.deferred_cycle_open == 0 {
        return Ok(());
    }
    if report.failed == 0 {
        anyhow::bail!(
            "[admin] reload-lib: cdylib v{} was safely deferred for {} editor endpoint(s) because a document cycle is open; the request is queued for that cycle's idle boundary, so reload-lib did not perform an immediate recovery. For an editor-owned document that must re-publish its current buffer, run `agent-doc admin reregister-editor <FILE>` or reopen its editor tab",
            report.lib_version,
            report.deferred_cycle_open,
        );
    }
    let mut named = report
        .failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let unnamed = report.failed.saturating_sub(named.len());
    if unnamed > 0 {
        named.push(format!("{unnamed} endpoint(s) without attribution"));
    }
    let editor_unreachable = report.failures.iter().any(|f| f.editor_pid.is_some()) || unnamed > 0;
    let controller_unreachable = report.failures.iter().any(|f| f.editor_pid.is_none());
    let mut remedies = Vec::new();
    if editor_unreachable {
        remedies.push(
            "reload-lib cannot be the remedy for an editor endpoint it cannot reach — first \
             bring that editor to the front and dismiss any open modal dialog (a modal blocks the \
             plugin's editor-thread work, so its endpoint accepts connections but never answers; \
             replicastrandreload) and rerun reload-lib; if it is still unreachable, restart \
             that editor (it holds the document but no longer serves its replica transport), \
             then retry the refused command",
        );
    }
    if controller_unreachable {
        remedies.push(
            "a project controller did not answer its reliable-sync status, so its editor \
             registrations were never enumerated — run `agent-doc admin recycle <FILE>` for \
             that project, then rerun reload-lib",
        );
    }
    anyhow::bail!(
        "[admin] reload-lib: cdylib v{} did not reach {} of {} editor endpoint(s): {}. {} (GH #94).",
        report.lib_version,
        report.failed,
        report.editor_endpoints,
        named.join("; "),
        remedies.join("; "),
    );
}

fn normalized_profile(profile: &str) -> &str {
    match profile.trim() {
        "" => "release",
        trimmed => trimmed,
    }
}

pub(crate) fn profile_lib_path(
    cwd: &Path,
    cargo_target_dir: Option<&Path>,
    profile: &str,
) -> PathBuf {
    let target_root = cargo_target_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.join("target"));
    target_root
        .join(normalized_profile(profile))
        .join(platform_lib_name())
}

const REQUIRED_EDITOR_ABI_SYMBOLS: &[&str] = &[
    "agent_doc_lazily_current_observed_v1",
    "agent_doc_editor_content_applied_for_editor_v1",
    "agent_doc_editor_patch_applied",
    "agent_doc_editor_patch_rejected",
    "agent_doc_document_closed_for_editor",
];

fn validate_required_editor_abi_symbols(source: &Path) -> Result<()> {
    let bytes = std::fs::read(source)
        .with_context(|| format!("read shared library {}", source.display()))?;
    let missing: Vec<&str> = REQUIRED_EDITOR_ABI_SYMBOLS
        .iter()
        .copied()
        .filter(|symbol| !contains_ascii_symbol(&bytes, symbol.as_bytes()))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "[lib-install] source {} is missing required editor authority ABI symbol(s): {}. Rebuild the current checkout with `cargo build --lib` before installing.",
        source.display(),
        missing.join(", ")
    );
}

/// The IPC build identity this binary puts on the wire (`src/main.rs`,
/// `src/ffi.rs`): `<version>+<workspace source digest>`.
pub(crate) const INSTALLER_BUILD_ID: &str =
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("AGENT_DOC_BUILD_ID"));

/// `#installbuildskew`: refuse a cdylib built from different sources than the
/// binary installing it.
///
/// The IPC handshake rejects any peer whose build id differs, and the editor's
/// `reload_library` recovery reloads the INSTALLED library — so a skewed pair
/// can never converge: every editor intent (compact, response delivery, native
/// save) is refused until the next install. The pair skewed on 2026-09-29 when
/// `make install` built the binary and the cdylib in two cargo invocations
/// while another session edited the shared tree between them.
fn validate_build_identity_matches_installer(
    source: &Path,
    installer_build_id: &str,
) -> Result<()> {
    let bytes = std::fs::read(source)
        .with_context(|| format!("read shared library {}", source.display()))?;
    if contains_ascii_symbol(&bytes, installer_build_id.as_bytes()) {
        return Ok(());
    }
    anyhow::bail!(
        "[lib-install] source {} was not built from the same sources as this agent-doc binary \
         (build {installer_build_id}); installing it would make every editor IPC handshake fail \
         with `IPC build mismatch`. Build the binary and the library in ONE cargo invocation \
         (`cargo build --bin agent-doc --lib`), install the binary, then run lib-install with it \
         (`make install` does this).",
        source.display(),
    );
}

/// The IPC build ids (`<major>.<minor>.<patch>+<16 hex>`) embedded in a built
/// artifact. A binary carries exactly one; used by `self-install`, which must
/// pair the library with the binary it just built rather than with itself.
pub(crate) fn embedded_build_ids(bytes: &[u8]) -> std::collections::BTreeSet<String> {
    const HEX_LEN: usize = 16;
    let mut ids = std::collections::BTreeSet::new();
    for (plus, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'+') {
        let Some(hex) = bytes.get(plus + 1..plus + 1 + HEX_LEN) else {
            continue;
        };
        if !hex
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            continue;
        }
        if bytes
            .get(plus + 1 + HEX_LEN)
            .is_some_and(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let start = bytes[..plus]
            .iter()
            .rposition(|b| !(b.is_ascii_digit() || *b == b'.'))
            .map_or(0, |index| index + 1);
        let version = &bytes[start..plus];
        let parts: Vec<&[u8]> = version.split(|b| *b == b'.').collect();
        if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
            continue;
        }
        ids.insert(String::from_utf8_lossy(&bytes[start..plus + 1 + HEX_LEN]).into_owned());
    }
    ids
}

fn contains_ascii_symbol(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Whether this executable lives inside a Cargo build tree.
///
/// `target/release/agent-doc` and `target/<triple>/release/agent-doc` are the
/// two shapes `cargo build` produces; anything else is an installed copy.
pub(crate) fn executable_is_in_cargo_target_dir(exe: &Path) -> bool {
    let Some(profile_dir) = exe.parent() else {
        return false;
    };
    let profile = profile_dir.file_name().and_then(|name| name.to_str());
    if !matches!(profile, Some("debug" | "release")) {
        return false;
    }
    // `target/<profile>` or `target/<triple>/<profile>`.
    let mut ancestor = profile_dir.parent();
    for _ in 0..2 {
        let Some(dir) = ancestor else {
            return false;
        };
        if dir.file_name().and_then(|name| name.to_str()) == Some("target") {
            return true;
        }
        ancestor = dir.parent();
    }
    false
}

/// The remedy printed when the FFI library is not a sibling of the binary.
///
/// GH #52: the remedy used to be `build with: cargo build --release`
/// unconditionally. `lib-path` resolves the cdylib as a sibling of the
/// executable, and until 0.35.363 no release asset shipped one at all — so the
/// audience that actually saw this line was someone who downloaded a tarball or
/// `pip install`ed agent-doc, who has neither a Rust toolchain nor a source
/// tree. Branch on how the binary was installed and name a remedy that audience
/// can run.
pub(crate) fn missing_library_remedy(exe: &Path, lib_name: &str) -> Vec<String> {
    if executable_is_in_cargo_target_dir(exe) {
        return vec![
            "build with: cargo build --release".to_string(),
            "or install binary + library together with: make install".to_string(),
        ];
    }
    vec![
        format!(
            "this agent-doc was installed as a package, so there is no source tree to build from; \
             re-install from a release asset that ships {lib_name} beside the binary \
             (https://github.com/btakita/agent-doc/releases/latest — assets from v0.35.363 onward include it)"
        ),
        format!(
            "or point agent-doc at a copy you already have: agent-doc lib-install --source <dir containing {lib_name}>"
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn reload_report(
        delivered: usize,
        failures: Vec<agent_doc_controller_io::project_controller::ReloadLibraryEndpointFailure>,
    ) -> ReloadLibReport {
        ReloadLibReport {
            lib_version: "0.35.431".to_string(),
            editor_projects: 5,
            editor_endpoints: delivered + failures.len(),
            delivered,
            restart_required: 0,
            failed: failures.len(),
            deferred_cycle_open: 0,
            failures,
        }
    }

    /// GH #94: `reload-lib` reported `1 unavailable` and exited 0, so the
    /// attached-editor refusal's "run reload-lib, then retry" looked performed.
    #[test]
    fn reload_lib_verdict_fails_and_names_an_unreachable_endpoint() {
        use agent_doc_controller_io::project_controller::{
            ReloadLibraryEndpointFailure, ReloadLibraryFailureReason,
        };
        let report = reload_report(
            0,
            vec![ReloadLibraryEndpointFailure {
                project_root: PathBuf::from("/work/project"),
                editor_pid: Some(836968),
                reason: ReloadLibraryFailureReason::EndpointUnavailable {
                    project_endpoints: 1,
                },
            }],
        );
        let err = reload_lib_verdict(&report).expect_err("an unreachable endpoint must fail");
        let message = format!("{err:#}");
        assert!(message.contains("editor pid 836968"), "{message}");
        assert!(message.contains("endpoint unavailable"), "{message}");
        assert!(message.contains("restart that editor"), "{message}");
        // `replicastrandreload`: the unwedge that actually worked on 2026-12-03 was
        // dismissing a modal dialog in the IDE, not a restart.
        assert!(message.contains("modal dialog"), "{message}");
        assert!(message.contains("1 of 1"), "{message}");
        assert!(!message.contains("admin recycle"), "{message}");
    }

    #[test]
    fn reload_lib_verdict_fails_on_a_refused_endpoint() {
        use agent_doc_controller_io::project_controller::{
            ReloadLibraryEndpointFailure, ReloadLibraryFailureReason,
        };
        let report = reload_report(
            1,
            vec![ReloadLibraryEndpointFailure {
                project_root: PathBuf::from("/work/project"),
                editor_pid: Some(42),
                reason: ReloadLibraryFailureReason::Refused {
                    error: "connection refused".to_string(),
                },
            }],
        );
        let message = format!("{:#}", reload_lib_verdict(&report).unwrap_err());
        assert!(
            message.contains("editor pid 42") && message.contains("connection refused"),
            "{message}"
        );
    }

    #[test]
    fn reload_lib_verdict_succeeds_when_every_live_endpoint_acknowledged() {
        assert!(reload_lib_verdict(&reload_report(2, Vec::new())).is_ok());
        let mut idle = reload_report(0, Vec::new());
        idle.editor_endpoints = 0;
        assert!(
            reload_lib_verdict(&idle).is_ok(),
            "no editors is not a failure"
        );
    }

    #[test]
    fn reload_lib_verdict_reports_mid_cycle_deferral_as_unperformed() {
        let mut deferred = reload_report(0, Vec::new());
        deferred.editor_endpoints = 1;
        deferred.deferred_cycle_open = 1;
        let message = format!("{:#}", reload_lib_verdict(&deferred).unwrap_err());
        assert!(message.contains("safely deferred"), "{message}");
        assert!(
            message.contains("did not perform an immediate recovery"),
            "{message}"
        );
        assert!(
            message.contains("admin reregister-editor <FILE>"),
            "{message}"
        );
    }

    #[test]
    fn cargo_build_tree_keeps_the_source_checkout_remedy() {
        for exe in [
            Path::new("/src/agent-doc/target/release/agent-doc"),
            Path::new("/src/agent-doc/target/debug/agent-doc"),
            Path::new("/src/agent-doc/target/x86_64-unknown-linux-gnu/release/agent-doc"),
        ] {
            assert!(executable_is_in_cargo_target_dir(exe), "{}", exe.display());
            let remedy = missing_library_remedy(exe, "libagent_doc.so").join("\n");
            assert!(remedy.contains("cargo build --release"), "{remedy}");
        }
    }

    /// GH #52: `cargo build --release` is unusable advice for someone who
    /// installed from a release tarball or PyPI — no toolchain, no source tree.
    #[test]
    fn package_install_gets_a_remedy_it_can_actually_run() {
        for exe in [
            Path::new("/home/coder/.local/bin/agent-doc"),
            Path::new("/tmp/pkgonly/agent-doc"),
            Path::new("/venv/bin/agent-doc"),
            // A `target` directory that is not a Cargo profile dir is still a
            // package install.
            Path::new("/opt/target/agent-doc"),
        ] {
            assert!(!executable_is_in_cargo_target_dir(exe), "{}", exe.display());
            let remedy = missing_library_remedy(exe, "libagent_doc.so").join("\n");
            assert!(
                !remedy.contains("cargo build"),
                "package installs must not be told to run cargo: {remedy}"
            );
            assert!(remedy.contains("lib-install"), "{remedy}");
            assert!(remedy.contains("releases/latest"), "{remedy}");
        }
    }

    #[test]
    fn binary_install_atomically_replaces_existing_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("new-agent-doc");
        let target_dir = tmp.path().join("bin");
        fs::create_dir_all(&target_dir).unwrap();
        let destination = target_dir.join(platform_binary_name());
        fs::write(&destination, b"old complete binary").unwrap();
        fs::write(&source, b"new complete binary").unwrap();

        let installed = install_binary_atomic(&source, &target_dir).unwrap();

        assert_eq!(installed, destination);
        assert_eq!(fs::read(&installed).unwrap(), b"new complete binary");
        assert!(
            fs::read_dir(&target_dir).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".install-")),
            "successful swap must not leave staging files"
        );
    }

    #[test]
    fn binary_install_failure_preserves_existing_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("bin");
        fs::create_dir_all(&target_dir).unwrap();
        let destination = target_dir.join(platform_binary_name());
        fs::write(&destination, b"old complete binary").unwrap();

        let error = install_binary_atomic(&tmp.path().join("missing"), &target_dir).unwrap_err();

        assert!(error.to_string().contains("read built binary metadata"));
        assert_eq!(fs::read(destination).unwrap(), b"old complete binary");
    }

    #[test]
    fn release_version_parser_accepts_cli_output_and_suffixes() {
        assert_eq!(
            parse_release_version("agent-doc 0.35.24\n"),
            Some(ReleaseVersion {
                major: 0,
                minor: 35,
                patch: 24,
            })
        );
        assert_eq!(
            parse_release_version("v1.2.3-rc.1"),
            Some(ReleaseVersion {
                major: 1,
                minor: 2,
                patch: 3,
            })
        );
        assert_eq!(parse_release_version("agent-doc development"), None);
    }

    #[test]
    fn release_version_order_rejects_only_downgrades() {
        let older = parse_release_version("0.35.9").unwrap();
        let current = parse_release_version("0.35.24").unwrap();
        let newer = parse_release_version("0.36.0").unwrap();

        assert!(older < current);
        assert!(current >= current);
        assert!(newer > current);
    }

    #[test]
    fn versioned_name_includes_version() {
        let name = versioned_lib_name("0.33.4");
        assert!(name.contains("0.33.4"));
        assert!(name.starts_with("libagent_doc-") || name.starts_with("agent_doc-"));
    }

    #[test]
    fn install_creates_versioned_file_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join(platform_lib_name());
        fs::write(&source, b"fake library content").unwrap();

        let target_dir = tmp.path().join("install");
        fs::create_dir(&target_dir).unwrap();

        let installed = install_versioned(&source, &target_dir, "1.2.3").unwrap();

        // Versioned file exists with correct content
        assert!(installed.exists());
        assert_eq!(fs::read(&installed).unwrap(), b"fake library content");
        assert!(
            installed
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .contains("1.2.3")
        );

        // Symlink exists and resolves to the versioned file
        let symlink = target_dir.join(platform_lib_name());
        assert!(symlink.exists());
        assert!(symlink.is_symlink());
        let target = fs::read_link(&symlink).unwrap();
        assert_eq!(target.to_str().unwrap(), versioned_lib_name("1.2.3"));
    }

    #[test]
    fn lib_install_refuses_a_library_built_from_other_sources() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("libagent_doc.so");
        std::fs::write(&source, b"\x7fELF..0.35.419+c7a28f9544034eaf..").unwrap();

        let error = validate_build_identity_matches_installer(&source, "0.35.419+3d7dff1545faf0b4")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not built from the same sources"), "{error}");
        assert!(error.contains("0.35.419+3d7dff1545faf0b4"), "{error}");
    }

    #[test]
    fn lib_install_accepts_a_library_from_the_installers_build() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("libagent_doc.so");
        std::fs::write(&source, format!("\x7fELF..{INSTALLER_BUILD_ID}..")).unwrap();

        validate_build_identity_matches_installer(&source, INSTALLER_BUILD_ID).unwrap();
    }

    #[test]
    fn reload_lib_refuses_binary_library_build_skew_before_fanout() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join(platform_lib_name());
        std::fs::write(&installed, b"\x7fELF..0.35.573+c7cffb5616e9897f..").unwrap();

        let error = validate_reload_library_matches_binary(&installed, "0.35.573+104de4120cdc9b0b")
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("refused before sending an editor intent"),
            "{error}"
        );
        assert!(error.contains("0.35.573+104de4120cdc9b0b"), "{error}");
        assert!(error.contains("make install"), "{error}");
    }

    #[test]
    fn reload_lib_accepts_the_running_binarys_library_build() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join(platform_lib_name());
        std::fs::write(&installed, format!("\x7fELF..{INSTALLER_BUILD_ID}..")).unwrap();

        validate_reload_library_matches_binary(&installed, INSTALLER_BUILD_ID).unwrap();
    }

    #[test]
    fn embedded_build_ids_finds_the_wire_identity_only() {
        let ids = embedded_build_ids(
            b"x\x000.35.419+3d7dff1545faf0b4\x00a+b 1.2+0123456789abcdef 1.2.3+0123456789abcdef0 9.9.9+0123456789ABCDEF",
        );
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec!["0.35.419+3d7dff1545faf0b4".to_string()]
        );
    }

    #[test]
    fn make_install_builds_binary_and_library_in_one_cargo_invocation() {
        let makefile = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Makefile"),
        )
        .unwrap();
        for target in ["install:", "install-full:"] {
            let body: Vec<&str> = makefile
                .split(&format!("\n{target}"))
                .nth(1)
                .unwrap_or_else(|| panic!("Makefile has no {target} target"))
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with('\t'))
                .collect();
            let builds: Vec<&&str> = body
                .iter()
                .filter(|line| line.contains("$(CARGO_CMD) build"))
                .collect();
            assert_eq!(builds.len(), 1, "{target} must build once: {builds:?}");
            assert!(
                builds[0].contains("--bin agent-doc") && builds[0].contains("--lib"),
                "{target} must build the binary and cdylib together: {}",
                builds[0]
            );
            assert!(
                builds[0].contains("scripts/with-cargo-cache")
                    || makefile.lines().any(|line| {
                        line.starts_with("CARGO_CMD ?=")
                            && line.ends_with("./scripts/with-cargo-cache cargo")
                    }),
                "{target} must preserve worktree-local targets while enabling optional sccache"
            );
            let binary_install = body
                .iter()
                .position(|line| line.contains("binary-install --source"))
                .unwrap_or_else(|| panic!("{target} must install the built binary"));
            let library_install = body
                .iter()
                .position(|line| line.contains("lib-install --profile"))
                .unwrap_or_else(|| panic!("{target} must install the paired library"));
            let skill_install = body
                .iter()
                .position(|line| line.contains("skill install --all"))
                .unwrap_or_else(|| panic!("{target} must install generated skills"));
            assert!(
                binary_install < library_install && library_install < skill_install,
                "{target} must install the paired library before interruptible skill/hook work: \
                 binary={binary_install}, library={library_install}, skills={skill_install}"
            );
            assert!(
                body[library_install].contains("--target-dir \"$(CARGO_INSTALL_BIN_DIR_ABS)\""),
                "{target} must install the library beside the canonical Cargo binary, not beside \
                 the staging executable: {}",
                body[library_install],
            );
        }
    }

    #[test]
    fn lib_install_rejects_source_missing_editor_authority_abi() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join(platform_lib_name());
        fs::write(&source, b"fake library content").unwrap();

        let err = validate_required_editor_abi_symbols(&source).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("missing required editor authority ABI"));
        assert!(message.contains("agent_doc_lazily_current_observed_v1"));
    }

    #[test]
    fn lib_install_accepts_source_with_editor_authority_abi() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join(platform_lib_name());
        fs::write(&source, REQUIRED_EDITOR_ABI_SYMBOLS.to_vec().join("\n")).unwrap();

        validate_required_editor_abi_symbols(&source).unwrap();
    }

    #[test]
    fn profile_lib_path_uses_profile_and_cargo_target_dir() {
        let cwd = PathBuf::from("/tmp/agent-doc");

        assert_eq!(
            profile_lib_path(&cwd, None, "release-local"),
            cwd.join("target")
                .join("release-local")
                .join(platform_lib_name())
        );
        assert_eq!(
            profile_lib_path(
                &cwd,
                Some(Path::new("target/local-install")),
                "release-local"
            ),
            PathBuf::from("target/local-install")
                .join("release-local")
                .join(platform_lib_name())
        );
        assert_eq!(
            profile_lib_path(&cwd, None, " "),
            cwd.join("target").join("release").join(platform_lib_name())
        );
    }

    #[test]
    fn install_swaps_symlink_on_version_change() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("install");
        fs::create_dir(&target_dir).unwrap();

        // First version
        let source_v1 = tmp.path().join("v1.so");
        fs::write(&source_v1, b"v1 content").unwrap();
        install_versioned(&source_v1, &target_dir, "1.0.0").unwrap();

        let symlink = target_dir.join(platform_lib_name());
        assert_eq!(
            fs::read_link(&symlink).unwrap().to_str().unwrap(),
            versioned_lib_name("1.0.0")
        );

        // Second version
        let source_v2 = tmp.path().join("v2.so");
        fs::write(&source_v2, b"v2 content").unwrap();
        install_versioned(&source_v2, &target_dir, "2.0.0").unwrap();

        // Symlink now points to v2
        assert_eq!(
            fs::read_link(&symlink).unwrap().to_str().unwrap(),
            versioned_lib_name("2.0.0")
        );

        // v1 versioned file still exists (for GC later)
        assert!(target_dir.join(versioned_lib_name("1.0.0")).exists());

        // Symlink resolves to v2 content
        assert_eq!(fs::read(&symlink).unwrap(), b"v2 content");
    }

    #[test]
    fn same_version_reinstall_creates_new_inode() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("install");
        fs::create_dir(&target_dir).unwrap();

        let source_v1 = tmp.path().join("v1.so");
        fs::write(&source_v1, b"original content").unwrap();
        install_versioned(&source_v1, &target_dir, "1.0.0").unwrap();

        let versioned_path = target_dir.join(versioned_lib_name("1.0.0"));
        let ino_before = fs::metadata(&versioned_path).unwrap().ino();

        // Reinstall same version with different content
        let source_v1b = tmp.path().join("v1b.so");
        fs::write(&source_v1b, b"updated content").unwrap();
        install_versioned(&source_v1b, &target_dir, "1.0.0").unwrap();

        let ino_after = fs::metadata(&versioned_path).unwrap().ino();

        // Atomic rename must produce a new inode — old mmap stays valid on old inode
        assert_ne!(
            ino_before, ino_after,
            "same-version reinstall must create new inode"
        );
        assert_eq!(fs::read(&versioned_path).unwrap(), b"updated content");
    }

    #[test]
    fn install_replaces_regular_file_with_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("install");
        fs::create_dir(&target_dir).unwrap();

        // Pre-existing unversioned file (legacy install)
        let legacy = target_dir.join(platform_lib_name());
        fs::write(&legacy, b"old unversioned").unwrap();
        assert!(!legacy.is_symlink());

        let source = tmp.path().join("new.so");
        fs::write(&source, b"versioned content").unwrap();
        install_versioned(&source, &target_dir, "3.0.0").unwrap();

        // Now it's a symlink
        assert!(legacy.is_symlink());
        assert_eq!(fs::read(&legacy).unwrap(), b"versioned content");
    }
}
