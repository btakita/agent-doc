//! # Module: plugin_bridge
//!
//! ## Spec
//! - `agent-doc plugin install|update|list` for the bridge-tier clients of
//!   `editors/EDITOR-API.md` §4.1: Neovim (`nvim`, alias `neovim`), Vim (`vim`)
//!   and Emacs (`emacs`).
//! - The binary carries every packaged file of `editors/<kind>/` (everything
//!   except `test/`), so an install needs no network and no checkout.
//!   `--local` copies the same file set from the checkout's `editors/<kind>/`.
//! - Default targets: Neovim `${XDG_DATA_HOME:-~/.local/share}/nvim/site/pack/agent-doc/start/agent-doc`;
//!   Vim `~/.vim/pack/agent-doc/start/agent-doc`, else the XDG
//!   `${XDG_CONFIG_HOME:-~/.config}/vim/...` when only that Vim directory exists;
//!   Emacs `~/.emacs.d/agent-doc`, else `${XDG_CONFIG_HOME:-~/.config}/emacs/agent-doc`
//!   when only that Emacs directory exists. A kind's existing managed install is
//!   kept as its target. `--plugins-dir` names the exact package directory.
//! - The package directory holds `agent-doc-package.json` (`kind`, `version`,
//!   `files`); the version is the binary's. A byte-identical tree is left
//!   untouched. Otherwise the new tree is staged beside the target and swapped
//!   in by rename, so dropped files do not survive and a failed write keeps the
//!   previous install.
//! - A target that is a symlink, a file, or a non-empty directory without an
//!   agent-doc manifest of that kind is refused before anything is written.
//! - `--dry-run` reports the plan and writes nothing.
//! - `list_lines` reports every managed install and whether it differs from the
//!   embedded client; `reconcile_installed` refreshes every managed install
//!   from the embedded client (the `agent-doc upgrade` reconcile).
//!
//! ## Agentic Contracts
//! - `install_into` returns `Err` for a refused target and writes nothing.
//! - `install_into(.., dry_run = true)` never creates, writes, or removes a path.
//! - `update_command` fails when the kind has no managed install.
//!
//! ## Evals
//! - embedded_files_match_the_checkout: the embedded list equals `editors/<kind>/` minus `test/`.
//! - install, reinstall, replace, refusal, dry run and list: unit tests below
//!   against a temp `HOME`, and `tests/plugin_bridge_install_cli.rs` against the
//!   real binary, including a real `nvim`/`vim`/`emacs` loading the install
//!   when that editor is on `PATH`.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The manifest an agent-doc managed client package carries at its root.
pub(crate) const MANIFEST_NAME: &str = "agent-doc-package.json";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

type EmbeddedFiles = &'static [(&'static str, &'static str)];

const NVIM_FILES: EmbeddedFiles = &[
    ("README.md", include_str!("../editors/nvim/README.md")),
    (
        "lua/agent-doc/init.lua",
        include_str!("../editors/nvim/lua/agent-doc/init.lua"),
    ),
    (
        "plugin/agent-doc.lua",
        include_str!("../editors/nvim/plugin/agent-doc.lua"),
    ),
];

const VIM_FILES: EmbeddedFiles = &[
    ("README.md", include_str!("../editors/vim/README.md")),
    (
        "autoload/agent_doc.vim",
        include_str!("../editors/vim/autoload/agent_doc.vim"),
    ),
    (
        "plugin/agent-doc.vim",
        include_str!("../editors/vim/plugin/agent-doc.vim"),
    ),
];

const EMACS_FILES: EmbeddedFiles = &[
    ("README.md", include_str!("../editors/emacs/README.md")),
    (
        "agent-doc.el",
        include_str!("../editors/emacs/agent-doc.el"),
    ),
];

/// A bridge-tier client `agent-doc plugin install` manages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeClient {
    Nvim,
    Vim,
    Emacs,
}

impl BridgeClient {
    pub(crate) const ALL: [Self; 3] = [Self::Nvim, Self::Vim, Self::Emacs];

    pub(crate) fn parse(editor: &str) -> Option<Self> {
        match editor {
            "nvim" | "neovim" => Some(Self::Nvim),
            "vim" => Some(Self::Vim),
            "emacs" => Some(Self::Emacs),
            _ => None,
        }
    }

    /// The `--editor` kind, the `editors/<kind>/` directory and the manifest `kind`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Nvim => "nvim",
            Self::Vim => "vim",
            Self::Emacs => "emacs",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Nvim => "Neovim",
            Self::Vim => "Vim",
            Self::Emacs => "Emacs",
        }
    }

    const fn embedded(self) -> EmbeddedFiles {
        match self {
            Self::Nvim => NVIM_FILES,
            Self::Vim => VIM_FILES,
            Self::Emacs => EMACS_FILES,
        }
    }
}

/// The environment the default targets are resolved from.
#[derive(Debug, Clone, Default)]
pub(crate) struct BridgeEnv {
    pub home: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub windows: bool,
}

impl BridgeEnv {
    pub(crate) fn from_process() -> Self {
        // The XDG spec ignores an empty or relative value.
        let absolute = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let windows = cfg!(windows);
        let home = absolute("HOME").or_else(|| {
            if windows {
                absolute("USERPROFILE")
            } else {
                None
            }
        });
        Self {
            home,
            xdg_data_home: absolute("XDG_DATA_HOME"),
            xdg_config_home: absolute("XDG_CONFIG_HOME"),
            local_app_data: absolute("LOCALAPPDATA"),
            windows,
        }
    }

    fn home(&self) -> Result<&Path> {
        self.home
            .as_deref()
            .context("cannot resolve the editor directories: HOME is not set; pass --plugins-dir")
    }

    fn xdg_config(&self, home: &Path) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| home.join(".config"))
    }
}

/// One place a kind may be installed: the editor's own directory, whose
/// existence decides the default, and the package directory inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    editor_root: PathBuf,
    target: PathBuf,
}

fn pack_dir(root: &Path) -> PathBuf {
    root.join("pack")
        .join("agent-doc")
        .join("start")
        .join("agent-doc")
}

fn candidates(client: BridgeClient, env: &BridgeEnv) -> Result<Vec<Candidate>> {
    let home = env.home()?;
    let candidate = |editor_root: PathBuf, target: PathBuf| Candidate {
        editor_root,
        target,
    };
    Ok(match client {
        BridgeClient::Nvim => {
            let site_root = if env.windows {
                env.local_app_data
                    .clone()
                    .unwrap_or_else(|| home.join("AppData").join("Local"))
                    .join("nvim-data")
            } else {
                env.xdg_data_home
                    .clone()
                    .unwrap_or_else(|| home.join(".local").join("share"))
                    .join("nvim")
            };
            vec![candidate(
                site_root.clone(),
                pack_dir(&site_root.join("site")),
            )]
        }
        BridgeClient::Vim => {
            if env.windows {
                let root = home.join("vimfiles");
                vec![candidate(root.clone(), pack_dir(&root))]
            } else {
                let dot = home.join(".vim");
                let xdg = env.xdg_config(home).join("vim");
                vec![
                    candidate(dot.clone(), pack_dir(&dot)),
                    candidate(xdg.clone(), pack_dir(&xdg)),
                ]
            }
        }
        BridgeClient::Emacs => {
            let dot = home.join(".emacs.d");
            let xdg = env.xdg_config(home).join("emacs");
            vec![
                candidate(dot.clone(), dot.join("agent-doc")),
                candidate(xdg.clone(), xdg.join("agent-doc")),
            ]
        }
    })
}

/// Where `plugin install <kind>` writes without `--plugins-dir`: the kind's
/// managed install if it has one, else the first directory whose editor root
/// exists, else the first.
pub(crate) fn default_target(client: BridgeClient, env: &BridgeEnv) -> Result<PathBuf> {
    let candidates = candidates(client, env)?;
    if let Some(managed) = candidates.iter().find(|candidate| {
        matches!(
            inspect(client, &candidate.target),
            Ok(Installed::Managed { .. })
        )
    }) {
        return Ok(managed.target.clone());
    }
    let chosen = candidates
        .iter()
        .find(|candidate| candidate.editor_root.is_dir())
        .unwrap_or(&candidates[0]);
    Ok(chosen.target.clone())
}

/// The file tree a client package installs, manifest included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClientPackage {
    pub client: BridgeClient,
    pub version: String,
    pub files: BTreeMap<String, Vec<u8>>,
}

impl ClientPackage {
    fn new(client: BridgeClient, version: &str, mut files: BTreeMap<String, Vec<u8>>) -> Self {
        let paths: Vec<&String> = files.keys().collect();
        let manifest = json!({
            "kind": client.as_str(),
            "version": version,
            "files": paths,
        });
        let mut bytes = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
        bytes.push(b'\n');
        files.insert(MANIFEST_NAME.to_string(), bytes);
        Self {
            client,
            version: version.to_string(),
            files,
        }
    }
}

/// The client this binary carries.
pub(crate) fn embedded_package(client: BridgeClient) -> ClientPackage {
    let files = client
        .embedded()
        .iter()
        .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()))
        .collect();
    ClientPackage::new(client, CURRENT_VERSION, files)
}

/// The client in a checkout's `editors/<kind>/`.
pub(crate) fn local_package(client: BridgeClient, editors_dir: &Path) -> Result<ClientPackage> {
    let source = editors_dir.join(client.as_str());
    let files = packaged_files_in(&source)?;
    if files.is_empty() {
        bail!(
            "{} holds no {} client files",
            source.display(),
            client.label()
        );
    }
    Ok(ClientPackage::new(client, CURRENT_VERSION, files))
}

/// Every packaged file of a client source directory: all regular files, by
/// `/`-separated relative path, except the `test/` harness.
pub(crate) fn packaged_files_in(source: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    collect_files(source, source, &mut files, true)
        .with_context(|| format!("failed to read client sources in {}", source.display()))?;
    Ok(files)
}

fn collect_files(
    base: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
    skip_test: bool,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if skip_test && dir == base && entry.file_name() == "test" {
                continue;
            }
            collect_files(base, &path, files, skip_test)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(base)
                .expect("walked path is under its base")
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            files.insert(relative, fs::read(&path)?);
        }
    }
    Ok(())
}

/// What a target directory holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Installed {
    /// Nothing, or an empty directory.
    Absent,
    /// An agent-doc package of this kind.
    Managed {
        version: String,
        files: BTreeMap<String, Vec<u8>>,
    },
    /// Something agent-doc must not overwrite, and why.
    Foreign(String),
}

pub(crate) fn inspect(client: BridgeClient, target: &Path) -> Result<Installed> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Installed::Absent),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", target.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        let destination = fs::read_link(target)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "an unreadable destination".to_string());
        return Ok(Installed::Foreign(format!(
            "it is a symbolic link to {destination}"
        )));
    }
    if !metadata.is_dir() {
        return Ok(Installed::Foreign("it is not a directory".to_string()));
    }
    let mut files = BTreeMap::new();
    collect_files(target, target, &mut files, false)
        .with_context(|| format!("cannot read {}", target.display()))?;
    let has_entries = fs::read_dir(target)
        .with_context(|| format!("cannot read {}", target.display()))?
        .next()
        .is_some();
    if !has_entries {
        return Ok(Installed::Absent);
    }
    let manifest = files
        .get(MANIFEST_NAME)
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    match manifest {
        Some(manifest) if manifest["kind"].as_str() == Some(client.as_str()) => {
            Ok(Installed::Managed {
                version: manifest["version"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string(),
                files,
            })
        }
        Some(manifest) => Ok(Installed::Foreign(format!(
            "its {MANIFEST_NAME} is for {:?}, not {}",
            manifest["kind"].as_str().unwrap_or("an unknown kind"),
            client.as_str()
        ))),
        None => Ok(Installed::Foreign(format!(
            "it holds files without an agent-doc {MANIFEST_NAME}"
        ))),
    }
}

/// What an install did, or would do under `--dry-run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    Unchanged,
    Installed,
    Replaced { from_version: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallOutcome {
    pub client: BridgeClient,
    pub target: PathBuf,
    pub version: String,
    pub change: Change,
    pub dry_run: bool,
}

impl InstallOutcome {
    pub(crate) fn message(&self) -> String {
        let (label, version, dir) = (self.client.label(), &self.version, self.target.display());
        let headline = match (&self.change, self.dry_run) {
            (Change::Unchanged, _) => {
                return format!("The {label} client v{version} in {dir} is already current.");
            }
            (Change::Installed, false) => {
                format!("Installed the {label} client v{version} into {dir}.")
            }
            (Change::Installed, true) => {
                format!("Would install the {label} client v{version} into {dir}.")
            }
            (Change::Replaced { from_version }, false) => {
                format!("Replaced the {label} client v{from_version} in {dir} with v{version}.")
            }
            (Change::Replaced { from_version }, true) => {
                format!(
                    "Would replace the {label} client v{from_version} in {dir} with v{version}."
                )
            }
        };
        if self.dry_run {
            return format!("{headline} Nothing was written (--dry-run).");
        }
        format!("{headline}\n{}", next_steps(self.client, &self.target))
    }
}

fn elisp_string(path: &Path) -> String {
    let raw = path.display().to_string();
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn next_steps(client: BridgeClient, target: &Path) -> String {
    match client {
        BridgeClient::Nvim => "Neovim loads it at its next start (a pack/*/start package on the default packpath). `agent-doc` must be on PATH.".to_string(),
        BridgeClient::Vim => "Vim 9.1+ loads it at its next start (a pack/*/start package on the default packpath); filetype detection must be on. `agent-doc` must be on PATH.".to_string(),
        BridgeClient::Emacs => format!(
            "Add these lines to your Emacs init file, then restart Emacs:\n  (add-to-list 'load-path {})\n  (require 'agent-doc)\n  (agent-doc-global-mode 1)\n`agent-doc` must be on exec-path.",
            elisp_string(target)
        ),
    }
}

/// Install `package` into `target`: refuse a foreign target, leave an
/// identical tree alone, and otherwise swap a staged tree in by rename.
pub(crate) fn install_into(
    package: &ClientPackage,
    target: &Path,
    dry_run: bool,
) -> Result<InstallOutcome> {
    let client = package.client;
    let change = match inspect(client, target)? {
        Installed::Foreign(reason) => bail!(
            "refusing to install the {} client into {}: {reason}. Remove it, or pass --plugins-dir with another directory.",
            client.label(),
            target.display()
        ),
        Installed::Managed { files, .. } if files == package.files => Change::Unchanged,
        Installed::Managed { version, .. } => Change::Replaced {
            from_version: version,
        },
        Installed::Absent => Change::Installed,
    };
    let outcome = InstallOutcome {
        client,
        target: target.to_path_buf(),
        version: package.version.clone(),
        change,
        dry_run,
    };
    if dry_run || outcome.change == Change::Unchanged {
        return Ok(outcome);
    }
    swap_in(package, target)?;
    Ok(outcome)
}

fn swap_in(package: &ClientPackage, target: &Path) -> Result<()> {
    let parent = target
        .parent()
        .with_context(|| format!("{} has no parent directory", target.display()))?;
    let name = target
        .file_name()
        .with_context(|| format!("{} has no directory name", target.display()))?
        .to_string_lossy()
        .into_owned();
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let pid = std::process::id();
    let staging = parent.join(format!(".{name}.agent-doc-staging-{pid}"));
    let previous = parent.join(format!(".{name}.agent-doc-previous-{pid}"));
    for stale in [&staging, &previous] {
        if stale.exists() {
            fs::remove_dir_all(stale)
                .with_context(|| format!("cannot remove {}", stale.display()))?;
        }
    }
    let staged = (|| -> Result<()> {
        for (relative, bytes) in &package.files {
            let path = staging.join(relative);
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&path, bytes).with_context(|| format!("cannot write {}", path.display()))?;
        }
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let had_previous = target.exists();
    if had_previous {
        fs::rename(target, &previous)
            .with_context(|| format!("cannot move {} aside", target.display()))?;
    }
    if let Err(error) = fs::rename(&staging, target) {
        if had_previous {
            let _ = fs::rename(&previous, target);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(error).with_context(|| format!("cannot install into {}", target.display()));
    }
    if had_previous {
        fs::remove_dir_all(&previous)
            .with_context(|| format!("cannot remove {}", previous.display()))?;
    }
    Ok(())
}

/// `agent-doc plugin install <kind>`.
pub(crate) fn install_command(
    client: BridgeClient,
    plugins_dir: Option<&Path>,
    editors_dir: Option<&Path>,
    dry_run: bool,
) -> Result<()> {
    let env = BridgeEnv::from_process();
    let target = match plugins_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_target(client, &env)?,
    };
    let package = match editors_dir {
        Some(editors_dir) => local_package(client, editors_dir)?,
        None => embedded_package(client),
    };
    println!("{}", install_into(&package, &target, dry_run)?.message());
    Ok(())
}

/// Every managed install of `client` in its default directories.
pub(crate) fn managed_installs(
    client: BridgeClient,
    env: &BridgeEnv,
) -> Vec<(PathBuf, String, bool)> {
    let embedded = embedded_package(client);
    let Ok(candidates) = candidates(client, env) else {
        return Vec::new();
    };
    candidates
        .into_iter()
        .filter_map(|candidate| match inspect(client, &candidate.target) {
            Ok(Installed::Managed { version, files }) => {
                Some((candidate.target, version, files == embedded.files))
            }
            _ => None,
        })
        .collect()
}

/// `agent-doc plugin update <kind>`: refresh every managed install of the kind
/// (or the one `--plugins-dir` names) from the client this binary carries.
pub(crate) fn update_command(
    client: BridgeClient,
    plugins_dir: Option<&Path>,
    dry_run: bool,
) -> Result<()> {
    let env = BridgeEnv::from_process();
    let targets = match plugins_dir {
        Some(dir) => match inspect(client, dir)? {
            Installed::Managed { .. } => vec![dir.to_path_buf()],
            _ => bail!(
                "{} holds no agent-doc {} client; run `agent-doc plugin install {} --plugins-dir {}`",
                dir.display(),
                client.label(),
                client.as_str(),
                dir.display()
            ),
        },
        None => managed_installs(client, &env)
            .into_iter()
            .map(|(target, ..)| target)
            .collect(),
    };
    if targets.is_empty() {
        bail!(
            "no agent-doc {} client is installed; run `agent-doc plugin install {}`",
            client.label(),
            client.as_str()
        );
    }
    let package = embedded_package(client);
    for target in targets {
        println!("{}", install_into(&package, &target, dry_run)?.message());
    }
    Ok(())
}

/// The `agent-doc plugin list` lines for every managed bridge-client install.
pub(crate) fn list_lines(env: &BridgeEnv) -> Vec<String> {
    let mut lines = Vec::new();
    for client in BridgeClient::ALL {
        for (target, version, current) in managed_installs(client, env) {
            let mut line = format!("{:<11}v{version}  {}", client.as_str(), target.display());
            if !current {
                if version == CURRENT_VERSION {
                    line.push_str(&format!(
                        "  (differs from the client this agent-doc carries; run `agent-doc plugin update {}`)",
                        client.as_str()
                    ));
                } else {
                    line.push_str(&format!(
                        "  (this agent-doc carries v{CURRENT_VERSION}; run `agent-doc plugin update {}`)",
                        client.as_str()
                    ));
                }
            }
            lines.push(line);
        }
    }
    lines
}

/// One refreshed or already-current install, for the upgrade reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReconciledInstall {
    pub client: BridgeClient,
    pub target: PathBuf,
    pub changed: bool,
}

/// The `agent-doc upgrade` reconcile: bring every managed install up to the
/// client this binary carries. Never installs into a new directory.
pub(crate) fn reconcile_installed(env: &BridgeEnv) -> (Vec<ReconciledInstall>, Vec<String>) {
    let mut done = Vec::new();
    let mut errors = Vec::new();
    for client in BridgeClient::ALL {
        let package = embedded_package(client);
        for (target, ..) in managed_installs(client, env) {
            match install_into(&package, &target, false) {
                Ok(outcome) => done.push(ReconciledInstall {
                    client,
                    target,
                    changed: outcome.change != Change::Unchanged,
                }),
                Err(error) => errors.push(format!("{}: {error:#}", target.display())),
            }
        }
    }
    (done, errors)
}

/// The label a reconcile report names a bridge-client install by.
pub(crate) fn target_label(client: BridgeClient, target: &Path) -> String {
    format!("{} client {}", client.label(), target.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_env() -> (tempfile::TempDir, BridgeEnv) {
        let temp = tempfile::tempdir().unwrap();
        let env = BridgeEnv {
            home: Some(temp.path().join("home")),
            ..BridgeEnv::default()
        };
        fs::create_dir_all(env.home.as_ref().unwrap()).unwrap();
        (temp, env)
    }

    fn checkout_editors() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("editors")
    }

    #[test]
    fn embedded_files_match_the_checkout() {
        for client in BridgeClient::ALL {
            let on_disk = packaged_files_in(&checkout_editors().join(client.as_str())).unwrap();
            let embedded: BTreeMap<String, Vec<u8>> = client
                .embedded()
                .iter()
                .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()))
                .collect();
            assert_eq!(
                on_disk.keys().collect::<Vec<_>>(),
                embedded.keys().collect::<Vec<_>>(),
                "editors/{}/ and the embedded file list of src/plugin_bridge.rs differ: add or remove the include_str! entry",
                client.as_str()
            );
            assert_eq!(on_disk, embedded, "{}", client.as_str());
            assert!(!on_disk.keys().any(|path| path.starts_with("test/")));
        }
    }

    #[test]
    fn default_targets_follow_xdg_and_existing_editor_directories() {
        let (_temp, mut env) = temp_env();
        let home = env.home.clone().unwrap();
        assert_eq!(
            default_target(BridgeClient::Nvim, &env).unwrap(),
            home.join(".local/share/nvim/site/pack/agent-doc/start/agent-doc")
        );
        env.xdg_data_home = Some(home.join("data"));
        assert_eq!(
            default_target(BridgeClient::Nvim, &env).unwrap(),
            home.join("data/nvim/site/pack/agent-doc/start/agent-doc")
        );

        // Vim and Emacs: the dot directory unless only the XDG one exists.
        assert_eq!(
            default_target(BridgeClient::Vim, &env).unwrap(),
            home.join(".vim/pack/agent-doc/start/agent-doc")
        );
        assert_eq!(
            default_target(BridgeClient::Emacs, &env).unwrap(),
            home.join(".emacs.d/agent-doc")
        );
        fs::create_dir_all(home.join(".config/vim")).unwrap();
        fs::create_dir_all(home.join(".config/emacs")).unwrap();
        assert_eq!(
            default_target(BridgeClient::Vim, &env).unwrap(),
            home.join(".config/vim/pack/agent-doc/start/agent-doc")
        );
        assert_eq!(
            default_target(BridgeClient::Emacs, &env).unwrap(),
            home.join(".config/emacs/agent-doc")
        );
        fs::create_dir_all(home.join(".emacs.d")).unwrap();
        assert_eq!(
            default_target(BridgeClient::Emacs, &env).unwrap(),
            home.join(".emacs.d/agent-doc")
        );

        // An existing managed install stays the target even when another
        // editor directory now wins.
        let xdg_emacs = home.join(".config/emacs/agent-doc");
        install_into(&embedded_package(BridgeClient::Emacs), &xdg_emacs, false).unwrap();
        assert_eq!(
            default_target(BridgeClient::Emacs, &env).unwrap(),
            xdg_emacs
        );

        let no_home = BridgeEnv::default();
        assert!(default_target(BridgeClient::Vim, &no_home).is_err());
    }

    #[test]
    fn install_writes_the_package_and_a_versioned_manifest_then_is_idempotent() {
        let (_temp, env) = temp_env();
        let target = default_target(BridgeClient::Nvim, &env).unwrap();
        let package = embedded_package(BridgeClient::Nvim);
        let first = install_into(&package, &target, false).unwrap();
        assert_eq!(first.change, Change::Installed);
        assert_eq!(
            fs::read_to_string(target.join("lua/agent-doc/init.lua")).unwrap(),
            include_str!("../editors/nvim/lua/agent-doc/init.lua")
        );
        let manifest: Value =
            serde_json::from_slice(&fs::read(target.join(MANIFEST_NAME)).unwrap()).unwrap();
        assert_eq!(manifest["kind"], "nvim");
        assert_eq!(manifest["version"], CURRENT_VERSION);
        assert_eq!(
            manifest["files"],
            json!([
                "README.md",
                "lua/agent-doc/init.lua",
                "plugin/agent-doc.lua"
            ])
        );

        let modified = fs::metadata(target.join("plugin/agent-doc.lua"))
            .unwrap()
            .modified()
            .unwrap();
        let again = install_into(&package, &target, false).unwrap();
        assert_eq!(again.change, Change::Unchanged);
        assert!(again.message().contains("already current"));
        assert_eq!(
            fs::metadata(target.join("plugin/agent-doc.lua"))
                .unwrap()
                .modified()
                .unwrap(),
            modified
        );
        let parent = target.parent().unwrap();
        assert_eq!(
            fs::read_dir(parent).unwrap().count(),
            1,
            "no staging directory is left behind"
        );
    }

    #[test]
    fn an_older_install_is_replaced_and_a_dropped_file_does_not_survive() {
        let (_temp, env) = temp_env();
        let target = default_target(BridgeClient::Vim, &env).unwrap();
        let mut old_files = BTreeMap::new();
        old_files.insert("plugin/agent-doc.vim".to_string(), b"\" old\n".to_vec());
        old_files.insert("autoload/obsolete.vim".to_string(), b"\" gone\n".to_vec());
        install_into(
            &ClientPackage::new(BridgeClient::Vim, "0.35.1", old_files),
            &target,
            false,
        )
        .unwrap();

        let outcome = install_into(&embedded_package(BridgeClient::Vim), &target, false).unwrap();
        assert_eq!(
            outcome.change,
            Change::Replaced {
                from_version: "0.35.1".to_string()
            }
        );
        assert!(
            outcome
                .message()
                .contains("Replaced the Vim client v0.35.1")
        );
        assert!(!target.join("autoload/obsolete.vim").exists());
        assert_eq!(
            fs::read_to_string(target.join("plugin/agent-doc.vim")).unwrap(),
            include_str!("../editors/vim/plugin/agent-doc.vim")
        );
    }

    #[test]
    fn a_symlink_a_file_or_foreign_files_are_refused_and_left_untouched() {
        let (temp, env) = temp_env();
        let package = embedded_package(BridgeClient::Nvim);
        let target = default_target(BridgeClient::Nvim, &env).unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();

        let checkout = temp.path().join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&checkout, &target).unwrap();
            let error = install_into(&package, &target, false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("symbolic link"), "{error}");
            assert_eq!(
                fs::read_dir(&checkout).unwrap().count(),
                0,
                "nothing written through the link"
            );
            fs::remove_file(&target).unwrap();
        }

        fs::write(&target, "x").unwrap();
        assert!(
            install_into(&package, &target, false)
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );
        fs::remove_file(&target).unwrap();

        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("mine.lua"), "-- operator file").unwrap();
        let error = install_into(&package, &target, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("without an agent-doc"), "{error}");
        assert_eq!(
            fs::read_to_string(target.join("mine.lua")).unwrap(),
            "-- operator file"
        );

        // A package of another kind is foreign too.
        let other = temp.path().join("other");
        install_into(&embedded_package(BridgeClient::Vim), &other, false).unwrap();
        assert!(
            install_into(&package, &other, false)
                .unwrap_err()
                .to_string()
                .contains("for \"vim\"")
        );

        // An empty directory is a fresh target.
        let empty = temp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            install_into(&package, &empty, false).unwrap().change,
            Change::Installed
        );
    }

    #[test]
    fn dry_run_reports_the_plan_and_writes_nothing() {
        let (_temp, env) = temp_env();
        let home = env.home.clone().unwrap();
        let target = default_target(BridgeClient::Emacs, &env).unwrap();
        let package = embedded_package(BridgeClient::Emacs);
        let outcome = install_into(&package, &target, true).unwrap();
        assert_eq!(outcome.change, Change::Installed);
        assert!(
            outcome
                .message()
                .starts_with("Would install the Emacs client")
        );
        assert!(outcome.message().contains("Nothing was written"));
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);

        install_into(&package, &target, false).unwrap();
        let message = install_into(&package, &target, false).unwrap();
        assert!(message.message().contains("already current"));
    }

    #[test]
    fn emacs_install_prints_its_load_path_lines() {
        let (_temp, env) = temp_env();
        let target = default_target(BridgeClient::Emacs, &env).unwrap();
        let message = install_into(&embedded_package(BridgeClient::Emacs), &target, false)
            .unwrap()
            .message();
        assert!(message.contains(&format!(
            "(add-to-list 'load-path \"{}\")",
            target.display()
        )));
        assert!(message.contains("(require 'agent-doc)"));
        assert!(message.contains("(agent-doc-global-mode 1)"));
        assert_eq!(
            elisp_string(Path::new("C:\\a \"b\"")),
            "\"C:\\\\a \\\"b\\\"\""
        );
    }

    #[test]
    fn local_install_copies_the_checkout_without_the_test_harness() {
        let (_temp, env) = temp_env();
        let target = default_target(BridgeClient::Vim, &env).unwrap();
        let package = local_package(BridgeClient::Vim, &checkout_editors()).unwrap();
        assert_eq!(package.files, embedded_package(BridgeClient::Vim).files);
        install_into(&package, &target, false).unwrap();
        assert!(!target.join("test").exists());
        assert!(target.join("autoload/agent_doc.vim").is_file());
    }

    #[test]
    fn list_and_reconcile_cover_managed_installs_only() {
        let (temp, env) = temp_env();
        assert!(list_lines(&env).is_empty());
        let nvim = default_target(BridgeClient::Nvim, &env).unwrap();
        install_into(&embedded_package(BridgeClient::Nvim), &nvim, false).unwrap();
        let vim = default_target(BridgeClient::Vim, &env).unwrap();
        let mut old = BTreeMap::new();
        old.insert("plugin/agent-doc.vim".to_string(), b"\" old\n".to_vec());
        install_into(
            &ClientPackage::new(BridgeClient::Vim, "0.35.1", old),
            &vim,
            false,
        )
        .unwrap();
        // A hand-made link is not a managed install, so neither list nor the
        // reconcile touches it.
        #[cfg(unix)]
        {
            let checkout = temp.path().join("checkout");
            fs::create_dir_all(&checkout).unwrap();
            let emacs = default_target(BridgeClient::Emacs, &env).unwrap();
            fs::create_dir_all(emacs.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&checkout, &emacs).unwrap();
        }

        let lines = list_lines(&env);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            format!("nvim       v{CURRENT_VERSION}  {}", nvim.display())
        );
        assert!(lines[1].starts_with("vim        v0.35.1  "), "{}", lines[1]);
        assert!(
            lines[1].contains(&format!("carries v{CURRENT_VERSION}")),
            "{}",
            lines[1]
        );

        let (done, errors) = reconcile_installed(&env);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            done,
            vec![
                ReconciledInstall {
                    client: BridgeClient::Nvim,
                    target: nvim,
                    changed: false
                },
                ReconciledInstall {
                    client: BridgeClient::Vim,
                    target: vim.clone(),
                    changed: true
                },
            ]
        );
        assert_eq!(
            fs::read_to_string(vim.join("plugin/agent-doc.vim")).unwrap(),
            include_str!("../editors/vim/plugin/agent-doc.vim")
        );
        assert!(
            list_lines(&env)
                .iter()
                .all(|line| !line.contains("carries"))
        );
    }
}
