//! Binary and installed-editor-plugin release upgrades.
//!
//! Manual mode checks once and reconciles installed editor plugins on every
//! run (GH #107), failing loudly when they cannot be updated. Auto mode is a foreground watcher that checks
//! immediately, polls the current platform's checksummed stable channel, retries transient failures, and
//! uses a per-user PID lock so only one watcher runs. Release archives are
//! installed only after verification against its archive-specific `.sha256`
//! sidecar and its target-channel digest. The aggregate `SHA256SUMS` remains the all-platform completion
//! marker and release-promotion gate for compatibility with older clients, not
//! the digest source used by this client for its selected archive (GH #363,
//! GH #369).
//!
//! GH #113: replacing the executable on disk does not replace the running
//! process image, so after a binary upgrade the plugin reconcile runs as a child
//! of the freshly installed executable (`upgrade --reconcile-plugins-release
//! <VERSION>`), pinned to the installed release. Otherwise every fix a release
//! makes to the plugin-install path would be skipped by the upgrade delivering it.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CRATE_NAME: &str = env!("CARGO_PKG_NAME");
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CACHE_TTL_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_AUTO_INTERVAL_SECS: u64 = 15 * 60;
pub const MIN_AUTO_INTERVAL_SECS: u64 = 60;
const GITHUB_REPO: &str = "btakita/agent-doc";
const TARGET_STABLE_CHANNEL_TAG: &str = "agent-doc-target-stable-v1";
const TARGET_STABLE_CHANNEL_SCHEMA: u64 = 1;
const EDITOR_PACKAGES_MANIFEST: &str = "EDITOR-PACKAGES.sha256";

#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct TargetStableManifest {
    schema: u64,
    target: String,
    version: String,
    release_tag: String,
    archive: String,
    archive_sha256: String,
    editor_manifest: String,
    editor_manifest_sha256: String,
}

/// GH #113: hidden `upgrade` flag that runs only the installed-plugin reconcile,
/// pinned to the given release. This is a cross-release contract: the binary an
/// upgrade installs is invoked with it by the binary being replaced, so future
/// releases must keep accepting it (and [`RECONCILE_PLUGINS_MODE_FLAG`]).
pub const RECONCILE_PLUGINS_RELEASE_FLAG: &str = "--reconcile-plugins-release";
pub const RECONCILE_PLUGINS_MODE_FLAG: &str = "--reconcile-plugins-mode";

/// Which upgrade flavor a plugin reconcile reports for: the one-shot command
/// fails loudly, the `--auto` watcher retries on its next poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ReconcileMode {
    Once,
    Auto,
}

impl ReconcileMode {
    fn as_arg(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AutoUpgradePlan {
    upgrade_binary: bool,
    reconcile_plugins: bool,
}

#[derive(Debug)]
struct AutoUpgradeState {
    effective_version: String,
    reconciled_release: Option<String>,
    /// The executable a previous cycle installed. Once set, this watcher's own
    /// image is stale for the rest of its life, so every later reconcile runs
    /// in this executable instead (GH #113).
    upgraded_exe: Option<PathBuf>,
}

/// The executable path and installer provenance captured before an upgrade can
/// unlink the running image. Linux renders `/proc/self/exe` as `... (deleted)`
/// after replacement, so an auto-upgrade watcher must never rediscover this on
/// a later poll (GH #152).
#[derive(Clone, Debug, PartialEq, Eq)]
struct UpgradeTarget {
    executable: PathBuf,
    pip_entrypoint: Option<PathBuf>,
    installed_by_pip: bool,
}

impl UpgradeTarget {
    fn capture() -> Result<Self> {
        let executable = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .context("failed to resolve the current executable before upgrade")?;
        Ok(Self::from_executable(
            executable,
            std::env::var("AGENT_DOC_INSTALL_SOURCE").ok().as_deref(),
            std::env::var_os("AGENT_DOC_PYPI_ENTRYPOINT").map(PathBuf::from),
        ))
    }

    fn from_executable(
        executable: PathBuf,
        advertised_source: Option<&str>,
        pip_entrypoint: Option<PathBuf>,
    ) -> Self {
        let bootstrap_marker = executable
            .parent()
            .is_some_and(|directory| directory.join("SHA256").is_file());
        let installed_by_pip = advertised_source == Some("pypi") || bootstrap_marker;
        Self {
            executable,
            pip_entrypoint: installed_by_pip.then_some(pip_entrypoint).flatten(),
            installed_by_pip,
        }
    }

    fn pip_verification_executable(&self) -> Option<&Path> {
        self.installed_by_pip.then(|| {
            self.pip_entrypoint
                .as_deref()
                .unwrap_or(self.executable.as_path())
        })
    }
}

impl AutoUpgradeState {
    fn new(version: &str) -> Self {
        Self {
            effective_version: version.to_owned(),
            reconciled_release: None,
            upgraded_exe: None,
        }
    }

    fn plan(&self, latest: &str) -> AutoUpgradePlan {
        let channel_is_older = version_is_newer(&self.effective_version, latest);
        AutoUpgradePlan {
            upgrade_binary: version_is_newer(latest, &self.effective_version),
            reconcile_plugins: !channel_is_older
                && self.reconciled_release.as_deref() != Some(latest),
        }
    }

    fn binary_upgraded(&mut self, version: &str, installed_exe: PathBuf) {
        self.effective_version = version.to_owned();
        self.upgraded_exe = Some(installed_exe);
    }

    fn plugins_reconciled(&mut self, release: &str) {
        self.reconciled_release = Some(release.to_owned());
    }
}

struct AutoUpgradeLock {
    path: PathBuf,
    owner: String,
}

impl Drop for AutoUpgradeLock {
    fn drop(&mut self) {
        if fs::read_to_string(&self.path).ok().as_deref() == Some(self.owner.as_str()) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Print a best-effort startup warning at most once per cache TTL.
pub fn warn_if_outdated() {
    if let Some(latest) = check_for_update() {
        eprintln!(
            "Warning: {} v{} is available (you have v{}). Run `agent-doc upgrade` to update.",
            CRATE_NAME, latest, CURRENT_VERSION
        );
    }
}

/// Run one upgrade check, or watch releases continuously when `auto` is true.
///
/// `reconcile_plugins_release` is the hidden GH #113 child entry point: reconcile
/// installed editor plugins against that release in THIS (freshly installed)
/// process image, and do nothing else.
pub fn run(
    auto: bool,
    interval_seconds: Option<u64>,
    reconcile_plugins_release: Option<&str>,
    reconcile_mode: Option<ReconcileMode>,
) -> Result<()> {
    if let Some(release) = reconcile_plugins_release {
        crate::plugin::set_release_pin(Some(release));
        return reconcile_plugins_for_mode(release, reconcile_mode.unwrap_or(ReconcileMode::Once));
    }
    if auto {
        run_auto(interval_seconds.unwrap_or(DEFAULT_AUTO_INTERVAL_SECS))
    } else {
        run_once()
    }
}

fn run_once() -> Result<()> {
    run_once_with_lookup(fetch_latest_release_version)
}

fn run_once_with_lookup(lookup: impl FnOnce() -> Result<String>) -> Result<()> {
    eprintln!("Checking for updates...");
    // GH #581: a lookup failure is not "already current". Exit non-zero so
    // automation can tell the two apart; nothing has been changed yet.
    let latest = lookup().with_context(|| {
        format!(
            "could not determine the latest agent-doc release from GitHub Releases; the current binary remains v{CURRENT_VERSION}"
        )
    })?;
    if version_is_newer(CURRENT_VERSION, &latest) {
        eprintln!(
            "The stable channel is rolled back to v{latest}; keeping newer installed v{CURRENT_VERSION} binary and plugins unchanged."
        );
        return Ok(());
    }
    let upgraded_exe = if version_is_newer(&latest, CURRENT_VERSION) {
        eprintln!("New version available: v{latest} (current: v{CURRENT_VERSION})");
        let target = UpgradeTarget::capture()?;
        let Some(installed_exe) = upgrade_binary(&latest, &target) else {
            // Never move plugins ahead of a binary that stayed behind.
            print_manual_upgrade_instructions();
            bail!(
                "automatic upgrade to v{latest} failed; the current binary remains v{CURRENT_VERSION}"
            );
        };
        Some(installed_exe)
    } else {
        eprintln!("You are already on the latest version (v{CURRENT_VERSION}).");
        None
    };
    // GH #107: a release can split one fix across the binary and the editor
    // plugin, so the one-shot path reconciles installed plugins exactly like
    // `--auto` does — including when the binary is already current, which is
    // how a workspace left skewed by an older one-shot upgrade gets repaired.
    // GH #113: after a replacement it runs in the new executable's image.
    crate::plugin::set_release_pin(Some(&latest));
    let plugins = reconcile_plugins_in_image(
        upgraded_exe.as_deref(),
        &latest,
        ReconcileMode::Once,
        || reconcile_plugins_for_mode(&latest, ReconcileMode::Once),
    );
    reconcile_project_hooks_in_image(upgraded_exe.as_deref());
    plugins
}

/// `#nestedhookdrift`: ensure the agent-doc Claude-format hook set in every
/// known project root (live controllers plus this superproject's `.agent-doc`
/// submodules), in the image that owns the hook set: the upgraded executable
/// when one was installed, else this process. Warn-only: a settings file must
/// never fail an upgrade, and each drift it could not fix stays visible through
/// `agent-doc skill hooks`.
fn reconcile_project_hooks_in_image(upgraded_exe: Option<&Path>) {
    const ARGS: [&str; 4] = ["skill", "hooks", "--fix", "--known-projects"];
    if let Some(exe) = upgraded_exe {
        match std::process::Command::new(exe).args(ARGS).status() {
            Ok(status) if status.success() => return,
            Ok(status) => {
                eprintln!(
                    "WARNING: project hook reconcile by {} failed ({status}); run `agent-doc {}`",
                    exe.display(),
                    ARGS.join(" ")
                );
                return;
            }
            Err(error) => eprintln!(
                "WARNING: could not launch {} for the project hook reconcile ({error}); \
                 reconciling with this v{CURRENT_VERSION} process instead",
                exe.display()
            ),
        }
    }
    if let Err(error) = crate::skill::run_hooks_command(&[], true, true) {
        eprintln!(
            "WARNING: project hook reconcile failed: {error:#}; run `agent-doc {}`",
            ARGS.join(" ")
        );
    }
}

/// Reconcile installed editor plugins in this process image, reporting the way
/// `mode`'s upgrade flavor does.
fn reconcile_plugins_for_mode(release: &str, mode: ReconcileMode) -> Result<()> {
    match mode {
        ReconcileMode::Once => {
            reconcile_installed_plugins_once(release, crate::plugin::update_all_installed)
        }
        ReconcileMode::Auto => {
            reconcile_installed_plugins_auto(release, crate::plugin::update_all_installed)
        }
    }
}

/// GH #113: run the plugin reconcile in the process image that matches the
/// installed release. With no replacement this image IS that release, so
/// `in_process` runs. After a replacement the freshly installed executable is
/// spawned (stdio inherited) and its exit status propagates; only when it
/// cannot be launched at all does `in_process` run, behind a warning that the
/// OLD release's plugin code is what ran.
fn reconcile_plugins_in_image(
    upgraded_exe: Option<&Path>,
    release: &str,
    mode: ReconcileMode,
    in_process: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some(exe) = upgraded_exe else {
        return in_process();
    };
    eprintln!(
        "Reconciling installed editor plugins with the upgraded v{release} binary ({}).",
        exe.display()
    );
    match std::process::Command::new(exe)
        .args(reconcile_child_args(release, mode))
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => bail!(
            "the installed editor plugin reconcile run by the upgraded v{release} binary ({}) \
             failed ({status}); see its output above",
            exe.display()
        ),
        Err(error) => {
            eprintln!("{}", child_spawn_fallback_warning(exe, release, &error));
            in_process()
        }
    }
}

fn reconcile_child_args(release: &str, mode: ReconcileMode) -> [String; 5] {
    [
        "upgrade".to_owned(),
        RECONCILE_PLUGINS_RELEASE_FLAG.to_owned(),
        release.to_owned(),
        RECONCILE_PLUGINS_MODE_FLAG.to_owned(),
        mode.as_arg().to_owned(),
    ]
}

fn child_spawn_fallback_warning(exe: &Path, release: &str, error: &std::io::Error) -> String {
    format!(
        "WARNING: could not launch the upgraded v{release} binary at {} ({error}); reconciling \
         installed editor plugins in this process instead, which runs the OLD v{CURRENT_VERSION} \
         plugin-install code. Plugin fixes shipped in v{release} did not apply to this run; \
         re-run `agent-doc upgrade` to reconcile with the new binary.",
        exe.display()
    )
}

/// `--auto`'s reconcile reporting: success is quiet unless something changed,
/// and failure propagates to the watcher, which retries on its next poll.
/// GH #114: the auto watcher reports only cycles that changed something, from
/// the same per-target outcomes as the one-shot summary.
fn reconcile_installed_plugins_auto(
    release: &str,
    reconcile: impl FnOnce() -> Result<crate::plugin::PluginReconcileReport>,
) -> Result<()> {
    let report = reconcile()?;
    if report.changed() > 0 {
        crate::plugin::report_reconcile_summary(&report, release);
    }
    Ok(())
}

/// Reconcile installed editor plugins for a one-shot upgrade and fail loudly
/// when they cannot be brought to `latest`, so a partially delivered release
/// never reports success (GH #107).
///
/// GH #114: the closing summary is derived from per-target outcomes, so a
/// staged target is reported as needing a restart rather than as updated.
fn reconcile_installed_plugins_once(
    latest: &str,
    reconcile: impl FnOnce() -> Result<crate::plugin::PluginReconcileReport>,
) -> Result<()> {
    match reconcile() {
        Ok(report) => {
            crate::plugin::report_reconcile_summary(&report, latest);
            Ok(())
        }
        Err(error) => bail!(
            "v{latest} is NOT fully installed: installed editor plugin reconciliation failed: \
             {error:#}. The binary and plugin are now skewed; re-run `agent-doc upgrade` to retry \
             the plugin step, or install manually with `agent-doc plugin install <editor>`."
        ),
    }
}

fn run_auto(interval_seconds: u64) -> Result<()> {
    validate_auto_interval(interval_seconds)?;
    let _lock = acquire_auto_upgrade_lock()?;
    // Capture once, before the first poll can replace this process's inode.
    let target = UpgradeTarget::capture()?;
    let mut state = AutoUpgradeState::new(CURRENT_VERSION);
    eprintln!("Watching stable GitHub releases every {interval_seconds}s (Ctrl-C to stop).");
    loop {
        match fetch_latest_release_version() {
            Ok(latest) => run_auto_cycle(&latest, &mut state, &target),
            Err(error) => {
                eprintln!("Auto-upgrade check failed: {error:#}. Retrying on the next poll.")
            }
        }
        std::thread::sleep(Duration::from_secs(interval_seconds));
    }
}

fn run_auto_cycle(latest: &str, state: &mut AutoUpgradeState, target: &UpgradeTarget) {
    let plan = state.plan(latest);
    if plan.upgrade_binary {
        eprintln!(
            "New version available: v{latest} (effective: v{})",
            state.effective_version
        );
        if let Some(installed_exe) = upgrade_binary(latest, target) {
            // Replacing the executable does not update this running process's
            // compile-time version, so remember the effective version in memory.
            state.binary_upgraded(latest, installed_exe);
        } else {
            eprintln!("Binary auto-upgrade failed; retrying on the next poll.");
        }
    }
    if plan.reconcile_plugins {
        crate::plugin::set_release_pin(Some(latest));
        match reconcile_plugins_in_image(
            state.upgraded_exe.as_deref(),
            latest,
            ReconcileMode::Auto,
            || reconcile_plugins_for_mode(latest, ReconcileMode::Auto),
        ) {
            Ok(()) => {
                reconcile_project_hooks_in_image(state.upgraded_exe.as_deref());
                state.plugins_reconciled(latest)
            }
            Err(error) => eprintln!(
                "Installed editor plugin reconciliation failed: {error:#}. Retrying on the next poll."
            ),
        }
    }
}

fn validate_auto_interval(interval_seconds: u64) -> Result<()> {
    if interval_seconds < MIN_AUTO_INTERVAL_SECS {
        bail!(
            "--interval-seconds must be at least {MIN_AUTO_INTERVAL_SECS} to avoid excessive GitHub API traffic"
        );
    }
    Ok(())
}

/// Install `version` and return the exact executable path that now holds it
/// (GH #113: the plugin reconcile is spawned from that path, never a PATH
/// lookup that could resolve to a different install).
fn upgrade_binary(version: &str, target: &UpgradeTarget) -> Option<PathBuf> {
    let channel_managed = detect_target().is_some();
    match try_github_release_upgrade(version, &target.executable) {
        Ok(installed_exe) => {
            eprintln!("Successfully upgraded to v{version} via GitHub Releases.");
            crate::runtime_update::recycle_existing_runtimes_after_update("upgrade");
            return Some(installed_exe);
        }
        Err(error) => eprintln!("GitHub binary upgrade failed: {error:#}"),
    }
    if channel_managed {
        eprintln!(
            "Refusing an unpinned pip fallback for a target-channel upgrade; the channel may have changed or may lead PyPI. Retry after the verified release archive is available."
        );
        return None;
    }
    let Some(verification_executable) = target.pip_verification_executable() else {
        eprintln!(
            "Refusing to fall back to pip: {} is a standalone install. Repair that install or run the manual release installer.",
            target.executable.display(),
        );
        return None;
    };
    eprintln!("Trying: pip install --upgrade {CRATE_NAME}");
    if std::process::Command::new("pip")
        .args(["install", "--upgrade", CRATE_NAME])
        .status()
        .is_ok_and(|status| status.success())
    {
        if let Some(installed_exe) = executable_reporting_version(verification_executable, version)
        {
            eprintln!("Successfully upgraded to v{version} via pip.");
            crate::runtime_update::recycle_existing_runtimes_after_update("upgrade");
            return Some(installed_exe);
        }
        eprintln!(
            "pip completed but the recorded PyPI executable does not report v{version}; refusing to mark the upgrade complete"
        );
    }
    None
}

fn version_from_cli_output(output: &str) -> Option<&str> {
    output.split_whitespace().last()
}

/// The supplied executable path, if running it reports exactly `expected`.
fn executable_reporting_version(path: &Path, expected: &str) -> Option<PathBuf> {
    let output = std::process::Command::new(path)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let stdout = String::from_utf8(output.stdout).ok()?;
    (version_from_cli_output(&stdout) == Some(expected)).then(|| path.to_path_buf())
}

fn print_manual_upgrade_instructions() {
    eprintln!(
        "\nAutomatic upgrade failed. You can upgrade manually:\n\
         \n  curl -sSf https://raw.githubusercontent.com/{GITHUB_REPO}/main/install.sh | sh\n\
         \nor:\n\
         \n  pip install --upgrade {CRATE_NAME}\n"
    );
}

fn published_target_for(os: &str, arch: &str, env: &str) -> Option<String> {
    match (os, arch, env) {
        ("linux", "x86_64", "musl") => Some("x86_64-unknown-linux-musl".to_owned()),
        ("linux", "x86_64", "gnu") => Some("x86_64-unknown-linux-gnu".to_owned()),
        ("linux", "aarch64", "gnu") => Some("aarch64-unknown-linux-gnu".to_owned()),
        ("macos", "x86_64", _) => Some("x86_64-apple-darwin".to_owned()),
        ("macos", "aarch64", _) => Some("aarch64-apple-darwin".to_owned()),
        ("windows", "x86_64", _) => Some("x86_64-pc-windows-msvc".to_owned()),
        _ => None,
    }
}

fn archive_name_for_target(target: &str) -> String {
    let extension = if target.ends_with("windows-msvc") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("{CRATE_NAME}-{target}.{extension}")
}

fn detect_target() -> Option<String> {
    // A running Windows executable cannot safely replace itself. Windows keeps
    // the legacy global-stable/pip/manual path until a detached helper owns the
    // replacement and rollback protocol.
    if cfg!(windows) {
        return None;
    }
    let env = if cfg!(target_env = "musl") {
        "musl"
    } else {
        "gnu"
    };
    published_target_for(std::env::consts::OS, std::env::consts::ARCH, env)
}

fn release_asset_url(version: &str, asset_name: &str) -> String {
    format!("https://github.com/{GITHUB_REPO}/releases/download/v{version}/{asset_name}")
}

fn channel_asset_url(asset_name: &str) -> String {
    format!(
        "https://github.com/{GITHUB_REPO}/releases/download/{TARGET_STABLE_CHANNEL_TAG}/{asset_name}"
    )
}

fn download_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .header("User-Agent", CRATE_NAME)
        .call()
        .with_context(|| format!("failed to download {url}"))?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {url}"))?;
    Ok(bytes)
}

fn checksum_from_manifest<'a>(manifest: &'a str, asset_name: &str) -> Option<&'a str> {
    manifest.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let digest = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        (fields.next().is_none() && name == asset_name).then_some(digest)
    })
}

fn verify_release_archive(asset_name: &str, bytes: &[u8], manifest: &str) -> Result<()> {
    let expected = checksum_from_manifest(manifest, asset_name)
        .with_context(|| format!("checksum sidecar has no entry for {asset_name}"))?;
    let actual = agent_doc_hash::bytes_hash(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        bail!(
            "integrity check failed for {asset_name}: expected {expected}, got {actual}; refusing to install"
        );
    }
    Ok(())
}

fn parse_target_stable_manifest(
    target: &str,
    bytes: &[u8],
    sidecar: &str,
) -> Result<TargetStableManifest> {
    let asset_name = format!("stable-{target}.json");
    verify_release_archive(&asset_name, bytes, sidecar)
        .context("target stable-channel manifest integrity check failed")?;
    let manifest: TargetStableManifest = serde_json::from_slice(bytes)
        .context("target stable-channel manifest is not valid JSON")?;
    let expected_archive = archive_name_for_target(target);
    if manifest.schema != TARGET_STABLE_CHANNEL_SCHEMA
        || manifest.target != target
        || manifest.release_tag != format!("v{}", manifest.version)
        || manifest.archive != expected_archive
        || manifest.editor_manifest != EDITOR_PACKAGES_MANIFEST
        || !valid_sha256(&manifest.archive_sha256)
        || !valid_sha256(&manifest.editor_manifest_sha256)
        || !valid_release_version(&manifest.version)
    {
        bail!("target stable-channel manifest is incompatible with {target}");
    }
    Ok(manifest)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_release_version(version: &str) -> bool {
    let mut parts = version.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if [a, b, c].into_iter().all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    )
}

fn verify_target_release_evidence(
    agent: &ureq::Agent,
    manifest: &TargetStableManifest,
) -> Result<()> {
    let editor_url = release_asset_url(&manifest.version, &manifest.editor_manifest);
    let editor_bytes = download_bytes(agent, &editor_url)
        .context("promoted target is missing its coupled editor-package manifest")?;
    verify_editor_manifest_evidence(manifest, Some(&editor_bytes))
}

fn verify_editor_manifest_evidence(
    manifest: &TargetStableManifest,
    editor_bytes: Option<&[u8]>,
) -> Result<()> {
    let editor_bytes =
        editor_bytes.context("promoted target is missing its coupled editor-package manifest")?;
    let actual = agent_doc_hash::bytes_hash(editor_bytes);
    if !actual.eq_ignore_ascii_case(&manifest.editor_manifest_sha256) {
        bail!(
            "editor-package manifest integrity check failed for v{}; refusing the target promotion",
            manifest.version
        );
    }
    Ok(())
}

fn verify_promoted_archive(
    manifest: &TargetStableManifest,
    requested_version: &str,
    target: &str,
    archive_bytes: &[u8],
) -> Result<()> {
    if manifest.version != requested_version {
        bail!(
            "the {target} stable channel changed from v{requested_version} to v{} during upgrade; retrying is safe",
            manifest.version
        );
    }
    let actual = agent_doc_hash::bytes_hash(archive_bytes);
    if !actual.eq_ignore_ascii_case(&manifest.archive_sha256) {
        bail!("archive does not match the checksummed {target} stable-channel promotion");
    }
    Ok(())
}

fn fetch_target_stable_manifest(target: &str) -> Result<TargetStableManifest> {
    let asset_name = format!("stable-{target}.json");
    let sidecar_name = format!("{asset_name}.sha256");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    // Fetch the checksum first. During a channel replacement, any old/new pair
    // mismatch fails closed and the next manual/auto poll retries it.
    let sidecar_bytes = download_bytes(&agent, &channel_asset_url(&sidecar_name))?;
    let manifest_bytes = download_bytes(&agent, &channel_asset_url(&asset_name))?;
    let sidecar = std::str::from_utf8(&sidecar_bytes)
        .with_context(|| format!("{sidecar_name} is not UTF-8"))?;
    let manifest = parse_target_stable_manifest(target, &manifest_bytes, sidecar)?;
    verify_target_release_evidence(&agent, &manifest)?;
    Ok(manifest)
}

fn fetch_target_stable_release_version(target: &str) -> Result<String> {
    Ok(fetch_target_stable_manifest(target)?.version)
}

/// Replace the captured install path with `version` and return that same path.
/// The caller resolves it once before any auto-upgrade poll can unlink the
/// running image; this function never consults `/proc/self/exe` (GH #152).
fn try_github_release_upgrade(version: &str, exe_path: &Path) -> Result<PathBuf> {
    let target = detect_target().context("no prebuilt archive for this platform")?;
    let archive_name = archive_name_for_target(&target);
    let promotion = fetch_target_stable_manifest(&target)?;
    let archive_url = release_asset_url(version, &archive_name);
    // GH #363: platform jobs publish each archive and its sidecar before the
    // aggregate SHA256SUMS completion marker exists. Requiring that aggregate
    // made the latest release temporarily impossible to install even though
    // this platform's complete, verifiable pair was already public.
    let sidecar_name = format!("{archive_name}.sha256");
    let sidecar_url = release_asset_url(version, &sidecar_name);
    eprintln!("Downloading from GitHub Releases...\n  {archive_url}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_recv_body(Some(Duration::from_secs(30)))
        .timeout_send_body(Some(Duration::from_secs(10)))
        .build()
        .into();
    let archive_bytes = download_bytes(&agent, &archive_url)?;
    let sidecar_bytes = download_bytes(&agent, &sidecar_url)?;
    let sidecar = std::str::from_utf8(&sidecar_bytes)
        .with_context(|| format!("{sidecar_name} is not UTF-8"))?;
    verify_release_archive(&archive_name, &archive_bytes, sidecar)?;
    verify_promoted_archive(&promotion, version, &target, &archive_bytes)?;

    install_release_archive(&archive_bytes, exe_path, version)?;
    Ok(exe_path.to_path_buf())
}

/// Install a verified release archive beside `exe_path` (GH #132).
///
/// The archive was previously extracted straight into the install directory,
/// so tar wrote `libagent_doc.so` as a PLAIN FILE over the `lib-install`
/// symlink — non-atomically, with no versioned copy — and `gc-libs` could never
/// match "the installed library" again. Now everything is extracted into a
/// private staging directory on the same filesystem, the cdylib is installed
/// through [`crate::lib_install::install_versioned`] (versioned file + atomic
/// symlink swap, which also migrates a plain-file canonical library by
/// `rename(2)` over it, so there is never a moment with no library), the binary
/// is renamed into place, and superseded libraries are reaped. A reap failure
/// only warns; it never fails an install that already succeeded.
fn install_release_archive(archive_bytes: &[u8], exe_path: &Path, version: &str) -> Result<()> {
    let exe_dir = exe_path
        .parent()
        .context("current executable has no parent directory")?;
    let staging = exe_dir.join(format!(".{CRATE_NAME}-upgrade-{}.d", std::process::id()));
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .with_context(|| format!("failed to clear {}", staging.display()))?;
    }
    fs::create_dir(&staging).with_context(|| format!("failed to create {}", staging.display()))?;
    let outcome = install_from_staging(archive_bytes, exe_path, exe_dir, &staging, version);
    let _ = fs::remove_dir_all(&staging);
    let library_installed = outcome?;
    if library_installed {
        crate::lib_gc::gc_libs_after_install(exe_dir, "upgrade");
    }
    Ok(())
}

/// Returns whether the archive carried a shared library that was installed.
fn install_from_staging(
    archive_bytes: &[u8],
    exe_path: &Path,
    exe_dir: &Path,
    staging: &Path,
    version: &str,
) -> Result<bool> {
    let tmp_archive = staging.join("release.tar.gz");
    fs::write(&tmp_archive, archive_bytes)
        .with_context(|| format!("failed to write {}", tmp_archive.display()))?;
    let tar_status = std::process::Command::new("tar")
        .args(["xzf"])
        .arg(&tmp_archive)
        .arg("-C")
        .arg(staging)
        .status()
        .context("failed to run tar")?;
    if !tar_status.success() {
        bail!("tar exited with {tar_status}");
    }
    let staged_binary = staging.join(CRATE_NAME);
    if !staged_binary.is_file() {
        bail!("release archive is missing {CRATE_NAME}");
    }

    // Library first: a library failure aborts before the binary moves, so the
    // install is never left as a new binary paired with an old library.
    let staged_library = staging.join(crate::lib_install::platform_lib_name());
    let library_installed = if staged_library.is_file() {
        let installed = crate::lib_install::install_versioned(&staged_library, exe_dir, version)
            .context("failed to install the release shared library")?;
        eprintln!(
            "[upgrade] {} -> {} (symlink: {})",
            crate::lib_install::platform_lib_name(),
            installed.display(),
            crate::lib_install::platform_lib_name(),
        );
        true
    } else {
        false
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_binary, fs::Permissions::from_mode(0o755))?;
    }
    if fs::rename(&staged_binary, exe_path).is_err() {
        fs::copy(&staged_binary, exe_path).with_context(|| {
            format!(
                "failed to replace {} with {}",
                exe_path.display(),
                staged_binary.display()
            )
        })?;
    }
    Ok(library_installed)
}

fn agent_doc_cache_dir() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("XDG_CACHE_HOME")
        && !path.trim().is_empty()
    {
        return Some(PathBuf::from(path).join("agent-doc"));
    }
    Some(PathBuf::from(std::env::var("HOME").ok()?).join(".cache/agent-doc"))
}

fn cache_path() -> Option<PathBuf> {
    Some(agent_doc_cache_dir()?.join("version-cache.json"))
}

fn acquire_auto_upgrade_lock() -> Result<AutoUpgradeLock> {
    let path = agent_doc_cache_dir()
        .context("auto-upgrade requires HOME or XDG_CACHE_HOME")?
        .join("auto-upgrade.lock");
    fs::create_dir_all(path.parent().expect("lock path has parent"))?;
    let owner = std::process::id().to_string();
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(owner.as_bytes())?;
                file.sync_all()?;
                return Ok(AutoUpgradeLock { path, owner });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing = fs::read_to_string(&path).unwrap_or_default();
                if existing
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .is_some_and(process_is_alive)
                {
                    bail!(
                        "an agent-doc auto-upgrade watcher is already running (PID {})",
                        existing.trim()
                    );
                }
                let _ = fs::remove_file(&path);
            }
            Err(error) => return Err(error).context("failed to create auto-upgrade lock"),
        }
    }
    bail!("could not acquire the agent-doc auto-upgrade watcher lock")
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    if pid == 0 || pid > libc::pid_t::MAX as u32 {
        return false;
    }
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .any(|field| field == pid.to_string())
        })
}

#[cfg(not(any(unix, windows)))]
fn process_is_alive(_pid: u32) -> bool {
    false
}

fn check_for_update() -> Option<String> {
    let channel = upgrade_channel_key();
    if let Some(cached) = read_cache(&channel) {
        return version_is_newer(&cached, CURRENT_VERSION).then_some(cached);
    }
    let latest = fetch_latest_release_version().ok()?;
    let _ = write_cache(&channel, &latest);
    version_is_newer(&latest, CURRENT_VERSION).then_some(latest)
}

fn upgrade_channel_key() -> String {
    detect_target()
        .map(|target| format!("target-stable-v1:{target}"))
        .unwrap_or_else(|| "legacy-global-stable".to_owned())
}

fn read_cache(channel: &str) -> Option<String> {
    let content = fs::read_to_string(cache_path()?).ok()?;
    let cache: Value = serde_json::from_str(&content).ok()?;
    let timestamp = cache.get("timestamp")?.as_u64()?;
    let version = cache.get("version")?.as_str()?;
    let cached_channel = cache.get("channel")?.as_str()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    (cached_channel == channel && now.saturating_sub(timestamp) < CACHE_TTL_SECS)
        .then(|| version.to_owned())
}

fn write_cache(channel: &str, version: &str) -> Option<()> {
    let path = cache_path()?;
    fs::create_dir_all(path.parent()?).ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let cache = serde_json::json!({ "channel": channel, "version": version, "timestamp": now });
    fs::write(path, serde_json::to_string_pretty(&cache).ok()?).ok()?;
    Some(())
}

fn release_version_from_response(body: &Value) -> Option<String> {
    let version = body.get("tag_name")?.as_str()?.trim_start_matches('v');
    (!version.is_empty()).then(|| version.to_owned())
}

fn fetch_latest_release_version() -> Result<String> {
    if let Some(target) = detect_target() {
        return fetch_target_stable_release_version(&target)
            .with_context(|| format!("failed to resolve the stable channel for {target}"));
    }
    fetch_legacy_global_release_version()
}

fn fetch_legacy_global_release_version() -> Result<String> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let request = agent
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", CRATE_NAME);
    let request = if let Some(token) = ["GITHUB_TOKEN", "GH_TOKEN"].into_iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    }) {
        request.header("Authorization", &format!("Bearer {token}"))
    } else {
        request
    };
    let response = request
        .call()
        .context("GitHub latest-release request failed")?;
    let body: Value = response
        .into_body()
        .read_json()
        .context("failed to parse GitHub latest-release response")?;
    release_version_from_response(&body).context("GitHub release has no valid tag_name")
}

fn version_is_newer(latest: &str, current: &str) -> bool {
    let parse = |version: &str| -> Option<(u64, u64, u64)> {
        let mut parts = version.split('.');
        let parsed = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        parts.next().is_none().then_some(parsed)
    };
    matches!((parse(latest), parse(current)), (Some(left), Some(right)) if left > right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_target_mapping_distinguishes_gnu_musl_macos_and_windows() {
        assert_eq!(
            published_target_for("linux", "x86_64", "gnu").as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            published_target_for("linux", "x86_64", "musl").as_deref(),
            Some("x86_64-unknown-linux-musl")
        );
        assert_eq!(
            published_target_for("linux", "aarch64", "gnu").as_deref(),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            published_target_for("macos", "x86_64", "").as_deref(),
            Some("x86_64-apple-darwin")
        );
        assert_eq!(
            published_target_for("macos", "aarch64", "").as_deref(),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(
            published_target_for("windows", "x86_64", "msvc").as_deref(),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(published_target_for("linux", "riscv64", "gnu"), None);
        assert_eq!(published_target_for("linux", "aarch64", "musl"), None);
        assert_eq!(
            archive_name_for_target("x86_64-pc-windows-msvc"),
            "agent-doc-x86_64-pc-windows-msvc.zip"
        );
    }

    fn target_manifest_bytes(target: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "target": target,
            "version": "1.2.3",
            "release_tag": "v1.2.3",
            "archive": archive_name_for_target(target),
            "archive_sha256": "a".repeat(64),
            "editor_manifest": EDITOR_PACKAGES_MANIFEST,
            "editor_manifest_sha256": "b".repeat(64),
        }))
        .unwrap()
    }

    #[test]
    fn target_stable_manifest_is_checksummed_and_target_bound() {
        let target = "x86_64-unknown-linux-musl";
        let bytes = target_manifest_bytes(target);
        let asset = format!("stable-{target}.json");
        let sidecar = format!("{}  {asset}\n", agent_doc_hash::bytes_hash(&bytes));
        let manifest = parse_target_stable_manifest(target, &bytes, &sidecar).unwrap();
        assert_eq!(manifest.version, "1.2.3");

        let error = parse_target_stable_manifest(
            "x86_64-unknown-linux-gnu",
            &bytes,
            &format!(
                "{}  stable-x86_64-unknown-linux-gnu.json\n",
                agent_doc_hash::bytes_hash(&bytes)
            ),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("incompatible"));

        let error =
            parse_target_stable_manifest(target, &bytes, &format!("{}  {asset}\n", "0".repeat(64)))
                .unwrap_err();
        assert!(format!("{error:#}").contains("integrity check failed"));
    }

    #[test]
    fn promoted_target_selects_bound_version_archive_and_editor_evidence() {
        let target = "x86_64-unknown-linux-gnu";
        let bytes = target_manifest_bytes(target);
        let asset = format!("stable-{target}.json");
        let sidecar = format!("{}  {asset}\n", agent_doc_hash::bytes_hash(&bytes));
        let mut manifest = parse_target_stable_manifest(target, &bytes, &sidecar).unwrap();
        let archive = b"promoted archive";
        let editors = b"bound editor package manifest";
        manifest.archive_sha256 = agent_doc_hash::bytes_hash(archive);
        manifest.editor_manifest_sha256 = agent_doc_hash::bytes_hash(editors);

        verify_promoted_archive(&manifest, "1.2.3", target, archive).unwrap();
        verify_editor_manifest_evidence(&manifest, Some(editors)).unwrap();
        assert_eq!(manifest.version, "1.2.3");

        let missing = verify_editor_manifest_evidence(&manifest, None).unwrap_err();
        assert!(format!("{missing:#}").contains("missing its coupled"));
        let mismatched = verify_editor_manifest_evidence(&manifest, Some(b"other")).unwrap_err();
        assert!(format!("{mismatched:#}").contains("integrity check failed"));
    }

    #[test]
    fn channel_swap_or_rollback_mismatch_cannot_install() {
        let target = "x86_64-unknown-linux-musl";
        let bytes = target_manifest_bytes(target);
        let asset = format!("stable-{target}.json");
        let sidecar = format!("{}  {asset}\n", agent_doc_hash::bytes_hash(&bytes));
        let mut manifest = parse_target_stable_manifest(target, &bytes, &sidecar).unwrap();
        let archive = b"archive selected before pointer swap";
        manifest.archive_sha256 = agent_doc_hash::bytes_hash(archive);

        let swapped = verify_promoted_archive(&manifest, "1.2.4", target, archive).unwrap_err();
        assert!(format!("{swapped:#}").contains("changed from v1.2.4 to v1.2.3"));
        let replaced =
            verify_promoted_archive(&manifest, "1.2.3", target, b"replacement").unwrap_err();
        assert!(format!("{replaced:#}").contains("does not match"));
    }

    /// A gzip tarball shaped like a release asset: `agent-doc` + the cdylib.
    #[cfg(unix)]
    fn release_archive(dir: &Path, binary: &str, library: Option<&str>) -> Vec<u8> {
        let src = dir.join("archive-src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join(CRATE_NAME), binary).unwrap();
        let mut members = vec![CRATE_NAME.to_string()];
        if let Some(library) = library {
            let lib_name = crate::lib_install::platform_lib_name();
            fs::write(src.join(lib_name), library).unwrap();
            members.push(lib_name.to_string());
        }
        let archive = dir.join("release.tar.gz");
        let status = std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(&members)
            .status()
            .unwrap();
        assert!(status.success());
        fs::read(archive).unwrap()
    }

    #[cfg(unix)]
    fn install_dir(tmp: &Path) -> (PathBuf, PathBuf) {
        let bin = tmp.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(CRATE_NAME);
        fs::write(&exe, "old binary").unwrap();
        (bin, exe)
    }

    /// GH #132: the release path must produce the same shape as `lib-install`
    /// — a versioned library plus a canonical symlink — not a plain file.
    #[cfg(unix)]
    #[test]
    fn release_install_writes_versioned_library_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let (bin, exe) = install_dir(tmp.path());
        let archive = release_archive(tmp.path(), "new binary", Some("new library"));

        install_release_archive(&archive, &exe, "9.9.9").unwrap();

        let versioned = bin.join(crate::lib_install::versioned_lib_name("9.9.9"));
        let canonical = bin.join(crate::lib_install::platform_lib_name());
        assert_eq!(fs::read_to_string(&versioned).unwrap(), "new library");
        assert!(
            canonical.is_symlink(),
            "canonical library must be a symlink"
        );
        assert_eq!(
            fs::read_link(&canonical).unwrap(),
            PathBuf::from(crate::lib_install::versioned_lib_name("9.9.9"))
        );
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new binary");
        let leftovers: Vec<_> = fs::read_dir(&bin)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "staging debris: {leftovers:?}");
    }

    /// An install upgraded by the pre-fix path holds a PLAIN `libagent_doc.so`.
    /// The next upgrade must migrate it to the symlink layout and reap the
    /// superseded, unheld versioned pile — while a library a live process
    /// holds survives.
    #[cfg(unix)]
    #[test]
    fn release_install_migrates_plain_file_library_and_reaps_superseded() {
        let tmp = tempfile::tempdir().unwrap();
        let (bin, exe) = install_dir(tmp.path());
        let canonical = bin.join(crate::lib_install::platform_lib_name());
        fs::write(&canonical, "plain old library").unwrap();
        let stale = bin.join(crate::lib_install::versioned_lib_name("1.0.0"));
        fs::write(&stale, "v1").unwrap();
        let held = bin.join(crate::lib_install::versioned_lib_name("1.5.0"));
        fs::write(&held, "v1.5").unwrap();
        let held_lock = bin.join(format!(
            "{}.pid.{}",
            crate::lib_install::versioned_lib_name("1.5.0"),
            std::process::id()
        ));
        fs::write(&held_lock, "").unwrap();
        let archive = release_archive(tmp.path(), "new binary", Some("new library"));

        install_release_archive(&archive, &exe, "2.0.0").unwrap();

        assert!(canonical.is_symlink(), "plain file was not migrated");
        assert_eq!(fs::read_to_string(&canonical).unwrap(), "new library");
        assert!(
            !stale.exists(),
            "auto gc-libs did not reap the superseded library"
        );
        assert!(
            held.exists(),
            "auto gc-libs reaped a library a live process holds"
        );
        assert!(held_lock.exists());
    }

    /// An archive without a library (a binary-only asset) still installs the
    /// binary and leaves the existing library alone.
    #[cfg(unix)]
    #[test]
    fn release_install_without_library_leaves_existing_library() {
        let tmp = tempfile::tempdir().unwrap();
        let (bin, exe) = install_dir(tmp.path());
        let canonical = bin.join(crate::lib_install::platform_lib_name());
        fs::write(&canonical, "existing").unwrap();
        let archive = release_archive(tmp.path(), "new binary", None);

        install_release_archive(&archive, &exe, "2.0.0").unwrap();

        assert_eq!(fs::read_to_string(&exe).unwrap(), "new binary");
        assert_eq!(fs::read_to_string(&canonical).unwrap(), "existing");
    }

    #[test]
    fn one_shot_plugin_reconciliation_fails_loudly_on_error() {
        let error = reconcile_installed_plugins_once("0.35.441", || {
            Err(anyhow::anyhow!("JetBrains: download refused"))
        })
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("v0.35.441 is NOT fully installed"),
            "{message}"
        );
        assert!(message.contains("JetBrains: download refused"), "{message}");
    }

    /// GH #233: an IDE whose build no published package declares is reported
    /// as a warning and the one-shot upgrade still succeeds (exit 0), so a
    /// script gating on the status cannot mistake it for a failed install.
    #[test]
    fn one_shot_plugin_reconciliation_succeeds_on_unsupported_build() {
        let result = reconcile_installed_plugins_once("0.35.482", || {
            Ok(crate::plugin::PluginReconcileReport {
                targets: vec![crate::plugin::PluginTargetReport {
                    family: crate::plugin::PluginEditorFamily::JetBrains,
                    label: "IntelliJIdea2026.3".to_string(),
                    version: "0.2.508".to_string(),
                    outcome: crate::plugin::PluginTargetOutcome::UnsupportedPlatform { build: 263 },
                    replaced_unreleased: None,
                }],
            })
        });
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn one_shot_plugin_reconciliation_runs_and_succeeds() {
        let mut called = false;
        reconcile_installed_plugins_once("0.35.441", || {
            called = true;
            Ok(crate::plugin::PluginReconcileReport {
                targets: vec![crate::plugin::PluginTargetReport {
                    family: crate::plugin::PluginEditorFamily::JetBrains,
                    label: "IntelliJIdea2026.3".to_string(),
                    version: "0.2.481".to_string(),
                    outcome: crate::plugin::PluginTargetOutcome::HotUpgraded,
                    replaced_unreleased: None,
                }],
            })
        })
        .unwrap();
        assert!(
            called,
            "the one-shot upgrade must reconcile installed plugins"
        );
        reconcile_installed_plugins_once("0.35.441", || {
            Ok(crate::plugin::PluginReconcileReport::default())
        })
        .unwrap();
    }

    /// A stand-in "new binary": records its argv to `argv.txt` and exits with
    /// `exit_code`.
    #[cfg(unix)]
    fn fake_upgraded_binary(dir: &Path, exit_code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("agent-doc");
        let record = dir.join("argv.txt");
        fs::write(
            &exe,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit {exit_code}\n",
                record.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        exe
    }

    #[cfg(unix)]
    #[test]
    fn replaced_binary_reconciles_plugins_in_the_new_image_pinned_to_the_release() {
        for mode in [ReconcileMode::Once, ReconcileMode::Auto] {
            let dir = tempfile::tempdir().unwrap();
            let exe = fake_upgraded_binary(dir.path(), 0);
            let mut in_process_ran = false;
            reconcile_plugins_in_image(Some(&exe), "0.35.443", mode, || {
                in_process_ran = true;
                Ok(())
            })
            .unwrap();
            assert!(!in_process_ran, "the old image's reconcile must not run");
            let argv = fs::read_to_string(dir.path().join("argv.txt")).unwrap();
            assert_eq!(
                argv.lines().collect::<Vec<_>>(),
                [
                    "upgrade",
                    RECONCILE_PLUGINS_RELEASE_FLAG,
                    "0.35.443",
                    RECONCILE_PLUGINS_MODE_FLAG,
                    mode.as_arg(),
                ]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn replaced_binary_reconcile_failure_propagates() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_upgraded_binary(dir.path(), 3);
        let mut in_process_ran = false;
        let error = reconcile_plugins_in_image(Some(&exe), "0.35.443", ReconcileMode::Once, || {
            in_process_ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(
            !in_process_ran,
            "a child failure must not be retried in the old image"
        );
        let message = format!("{error:#}");
        assert!(message.contains("upgraded v0.35.443 binary"), "{message}");
        assert!(
            message.contains('3'),
            "exit status must be reported: {message}"
        );
    }

    #[test]
    fn already_current_binary_reconciles_in_process() {
        let mut in_process_ran = false;
        reconcile_plugins_in_image(None, "0.35.443", ReconcileMode::Once, || {
            in_process_ran = true;
            Ok(())
        })
        .unwrap();
        assert!(in_process_ran);
        let error = reconcile_plugins_in_image(None, "0.35.443", ReconcileMode::Auto, || {
            Err(anyhow::anyhow!("download refused"))
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("download refused"));
    }

    #[test]
    fn unlaunchable_upgraded_binary_falls_back_in_process_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("vanished-agent-doc");
        let mut in_process_ran = false;
        reconcile_plugins_in_image(Some(&missing), "0.35.443", ReconcileMode::Once, || {
            in_process_ran = true;
            Ok(())
        })
        .unwrap();
        assert!(
            in_process_ran,
            "spawn failure must fall back to the in-process reconcile"
        );
        // The fallback's result is what propagates.
        assert!(
            reconcile_plugins_in_image(Some(&missing), "0.35.443", ReconcileMode::Once, || {
                Err(anyhow::anyhow!("old code failed"))
            })
            .is_err()
        );
        let warning = child_spawn_fallback_warning(
            &missing,
            "0.35.443",
            &std::io::Error::from(std::io::ErrorKind::NotFound),
        );
        assert!(warning.starts_with("WARNING:"), "{warning}");
        assert!(
            warning.contains(&missing.display().to_string()),
            "{warning}"
        );
        assert!(
            warning.contains(&format!("OLD v{CURRENT_VERSION} plugin-install code")),
            "{warning}"
        );
    }

    #[test]
    fn auto_reconcile_reporting_propagates_failure() {
        let release = "0.35.442";
        reconcile_installed_plugins_auto(release, || {
            Ok(crate::plugin::PluginReconcileReport::default())
        })
        .unwrap();
        assert!(
            reconcile_installed_plugins_auto(release, || Err(anyhow::anyhow!("refused"))).is_err()
        );
    }

    /// GH #581: a failed stable-channel lookup (for example a TLS
    /// `UnknownIssuer` while fetching the checksum sidecar) must exit non-zero,
    /// so automation can tell it from an already-current installation. It
    /// fails before any binary or plugin change.
    #[test]
    fn one_shot_upgrade_fails_when_the_stable_channel_lookup_fails() {
        let error = run_once_with_lookup(|| {
            Err(anyhow::anyhow!("invalid peer certificate: UnknownIssuer"))
                .context("failed to download https://github.com/btakita/agent-doc/releases/download/agent-doc-target-stable-v1/stable-x86_64-unknown-linux-gnu.json.sha256")
                .context("failed to resolve the stable channel for x86_64-unknown-linux-gnu")
        })
        .expect_err("a failed stable-channel lookup must not report success");
        let message = format!("{error:#}");
        assert!(
            message.contains("could not determine the latest agent-doc release"),
            "{message}"
        );
        assert!(message.contains("UnknownIssuer"), "{message}");
        assert!(message.contains(CURRENT_VERSION), "{message}");
    }

    #[test]
    fn version_comparison_orders_semver_triples() {
        assert!(version_is_newer("2.0.0", "1.0.0"));
        assert!(version_is_newer("1.2.0", "1.1.0"));
        assert!(version_is_newer("1.0.2", "1.0.1"));
        assert!(!version_is_newer("1.0.0", "1.0.0"));
        assert!(!version_is_newer("0.9.0", "1.0.0"));
        assert!(!version_is_newer("abc", "1.0.0"));
        assert!(!version_is_newer("1.0", "1.0.0"));
    }

    #[test]
    fn cli_version_parser_reads_the_exact_reported_version() {
        assert_eq!(
            version_from_cli_output("agent-doc 0.35.437\n"),
            Some("0.35.437")
        );
        assert_eq!(version_from_cli_output(""), None);
    }

    #[test]
    fn auto_upgrade_target_survives_replaced_current_executable() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("agent-doc");
        fs::write(&executable, "old image").unwrap();
        let target = UpgradeTarget::from_executable(executable.clone(), None, None);

        fs::rename(&executable, dir.path().join("agent-doc.deleted")).unwrap();

        assert_eq!(target.executable, executable);
        assert!(!target.executable.exists());
        assert_eq!(target.pip_verification_executable(), None);
    }

    #[test]
    fn only_pypi_bootstrap_installs_allow_pip_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let cache_install = dir.path().join("0.35.464/x86_64-unknown-linux-gnu");
        fs::create_dir_all(&cache_install).unwrap();
        fs::write(cache_install.join("SHA256"), "digest\n").unwrap();
        let executable = cache_install.join("agent-doc");
        let entrypoint = dir.path().join("bin/agent-doc");
        let target = UpgradeTarget::from_executable(executable, None, Some(entrypoint.clone()));

        assert!(target.installed_by_pip);
        assert_eq!(
            target.pip_verification_executable(),
            Some(entrypoint.as_path())
        );

        let standalone = UpgradeTarget::from_executable(
            PathBuf::from("/home/u/.cargo/bin/agent-doc"),
            None,
            Some(entrypoint),
        );
        assert!(!standalone.installed_by_pip);
        assert_eq!(standalone.pip_verification_executable(), None);
    }

    #[test]
    fn auto_plan_does_not_repeat_work_in_the_old_running_process() {
        let mut state = AutoUpgradeState::new("1.0.0");
        assert_eq!(
            state.plan("1.1.0"),
            AutoUpgradePlan {
                upgrade_binary: true,
                reconcile_plugins: true,
            }
        );
        state.binary_upgraded("1.1.0", PathBuf::from("/opt/agent-doc"));
        assert_eq!(
            state.upgraded_exe.as_deref(),
            Some(Path::new("/opt/agent-doc")),
            "later cycles must reconcile in the installed executable, not this stale image"
        );
        state.plugins_reconciled("1.1.0");
        assert_eq!(
            state.plan("1.1.0"),
            AutoUpgradePlan {
                upgrade_binary: false,
                reconcile_plugins: false,
            }
        );
        assert!(state.plan("1.2.0").upgrade_binary);
        assert!(state.plan("1.2.0").reconcile_plugins);
        assert_eq!(
            state.plan("1.0.9"),
            AutoUpgradePlan {
                upgrade_binary: false,
                reconcile_plugins: false,
            },
            "a rolled-back channel must not downgrade plugins in a newer installation"
        );
    }

    #[test]
    fn auto_interval_has_a_rate_limit_floor() {
        assert!(validate_auto_interval(MIN_AUTO_INTERVAL_SECS).is_ok());
        assert!(validate_auto_interval(MIN_AUTO_INTERVAL_SECS - 1).is_err());
    }

    #[test]
    fn checksum_manifest_accepts_text_and_binary_markers() {
        let manifest = "abcd  agent-doc-linux.tar.gz\nef01 *agent-doc-macos.tar.gz\n";
        assert_eq!(
            checksum_from_manifest(manifest, "agent-doc-linux.tar.gz"),
            Some("abcd")
        );
        assert_eq!(
            checksum_from_manifest(manifest, "agent-doc-macos.tar.gz"),
            Some("ef01")
        );
        assert_eq!(checksum_from_manifest(manifest, "missing"), None);
    }

    #[test]
    fn archive_verification_accepts_per_archive_sidecar_and_fails_closed() {
        let name = "agent-doc-linux.tar.gz";
        let digest = agent_doc_hash::bytes_hash(b"payload");
        let sidecar = format!("{digest}  {name}\n");
        verify_release_archive(name, b"payload", &sidecar).unwrap();
        assert!(verify_release_archive(name, b"tampered", &sidecar).is_err());
        assert!(verify_release_archive(name, b"payload", "").is_err());
    }

    #[test]
    fn detects_supported_target_and_formats_release_url() {
        let target = detect_target().expect("test platform should have a release archive");
        let name = format!("{CRATE_NAME}-{target}.tar.gz");
        let url = release_asset_url("1.2.3", &name);
        assert!(url.starts_with("https://github.com/btakita/agent-doc/releases/download/v1.2.3/"));
        assert!(url.ends_with(".tar.gz"));
        assert_eq!(
            release_asset_url("1.2.3", &format!("{name}.sha256")),
            format!("{url}.sha256")
        );
    }

    #[test]
    fn release_version_normalizes_a_leading_v() {
        assert_eq!(
            release_version_from_response(&serde_json::json!({ "tag_name": "v1.2.3" })).as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn stale_lock_owned_by_dead_pid_is_recoverable() {
        assert!(!process_is_alive(u32::MAX));
    }

    #[test]
    fn lock_guard_only_removes_its_own_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        fs::write(&path, "other").unwrap();
        drop(AutoUpgradeLock {
            path: path.clone(),
            owner: "owner".to_string(),
        });
        assert_eq!(fs::read_to_string(path).unwrap(), "other");
    }
}
