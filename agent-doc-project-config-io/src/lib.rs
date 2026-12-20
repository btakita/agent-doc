//! Project-config I/O -- `&Path`-taking and `std::fs`-using wrappers around the
//! pure [`agent_doc_frontmatter::project_config`] surface. Kept out of
//! `agent-doc-frontmatter` so the focused crate stays parse-only.
//!
//! Orchestration and the CLI shell call this crate directly for file-backed
//! project configuration effects.

#![allow(dead_code)]

use anyhow::Result;
use std::path::{Path, PathBuf};

pub mod workspace_access;

use agent_doc_frontmatter::project_config::{
    ProjectConfig, parse_legacy_components_toml, parse_project_toml,
};

/// Why agent-doc selected a particular tmux executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxBinSource {
    Project,
    Global,
    Path,
}

impl TmuxBinSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "config:project",
            Self::Global => "config:global",
            Self::Path => "PATH",
        }
    }
}

/// Resolved tmux executable plus the precedence source that selected it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxBinResolution {
    pub binary: Option<String>,
    pub source: TmuxBinSource,
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Apply project-scoped defaults to the machine-wide configuration.
///
/// Only non-empty project values override the global setting, so an omitted or
/// whitespace-only project value preserves the user's machine default.
pub fn apply_project_defaults(
    mut global: agent_doc_config::Config,
    project: &ProjectConfig,
) -> agent_doc_config::Config {
    if let Some(agent) = nonempty(project.default_agent.as_deref()) {
        global.default_agent = Some(agent);
    }
    global
}

/// Resolve project override, then global machine override, then PATH.
pub fn resolve_tmux_bin(
    project_binary: Option<&str>,
    global_binary: Option<&str>,
) -> TmuxBinResolution {
    if let Some(binary) = nonempty(project_binary) {
        return TmuxBinResolution {
            binary: Some(binary),
            source: TmuxBinSource::Project,
        };
    }
    if let Some(binary) = nonempty(global_binary) {
        return TmuxBinResolution {
            binary: Some(binary),
            source: TmuxBinSource::Global,
        };
    }
    TmuxBinResolution {
        binary: None,
        source: TmuxBinSource::Path,
    }
}

/// Resolve the tmux executable for the current process working directory.
pub fn tmux_bin_resolution() -> TmuxBinResolution {
    let project = load_project();
    let global = match agent_doc_config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("warning: failed to load global agent-doc config: {error}");
            agent_doc_config::Config::default()
        }
    };
    resolve_tmux_bin(project.tmux_bin.as_deref(), global.tmux_bin.as_deref())
}

/// Load project config from `.agent-doc/config.toml` in CWD, or return defaults.
pub fn load_project() -> ProjectConfig {
    load_project_from(&project_config_path())
}

/// Load the config of the store that owns `file` ([`project_store_for_doc`]),
/// or defaults when that store has no config yet.
///
/// Never the process cwd's project (`#loadprojectfordoccwd`): a document with
/// no `.agent-doc` ancestor reads its canonical parent's store, the store start
/// (`#startcwdfallback`), claim (`#claimwrongstore`), the route and sync's
/// recovered-owner bind (`#syncnorootfallback`) bind it in. Until that store is
/// created its config is absent, so the document gets defaults; reading it
/// creates nothing.
pub fn load_project_for_doc(file: &Path) -> ProjectConfig {
    match project_store_for_doc(file) {
        Some(store) => load_project_for_root(&store),
        None => ProjectConfig::default(),
    }
}

/// The store that owns a document's project config:
/// [`agent_doc_project_root_io::project_root_or_file_parent`] (the nearest
/// `.agent-doc` project of the canonical document, else its canonical parent).
/// A path that cannot be canonicalized yet (a document not created) keeps the
/// lexical project walk ([`project_root_for_doc`]) and has no store when that
/// finds no project. Never the process cwd's project.
pub fn project_store_for_doc(file: &Path) -> Option<PathBuf> {
    agent_doc_project_root_io::project_root_or_file_parent(file)
        .ok()
        .or_else(|| project_root_for_doc(file))
}

/// Resolve the nearest project root for a document by walking up to `.agent-doc/`.
/// Delegates to [`agent_doc_fs::find_project_root`].
pub fn project_root_for_doc(file: &Path) -> Option<PathBuf> {
    agent_doc_fs::find_project_root(file)
}

/// Resolve the optional project-default document used for dogfooding
/// `#agent-doc-bug` backlog capture. Relative configured paths are interpreted
/// with the same project-root / redundant-project-prefix rules as explicit
/// markdown backlog targets. `None` means "use the current document".
pub fn agent_doc_bug_target_document_for_doc(file: &Path) -> Result<Option<PathBuf>> {
    let config = load_project_for_doc(file);
    let Some(target) = config.agent_doc_bug_target_document.as_deref() else {
        return Ok(None);
    };
    let target = target.trim();
    if target.is_empty() {
        return Ok(None);
    }
    agent_doc_fs::referenced_markdown_path_checked(file, target)
}

/// Load project config from an explicit path. On absence, I/O error, or
/// parse error, returns `ProjectConfig::default()` and emits a warning
/// to stderr (never panics). Performs one-time migration from legacy
/// `components.toml` if present.
pub fn load_project_from(path: &Path) -> ProjectConfig {
    let mut config = if path.exists() {
        match std::fs::read_to_string(path) {
            Ok(content) => match parse_project_toml(&content) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("warning: failed to parse {}: {}", path.display(), e);
                    ProjectConfig::default()
                }
            },
            Err(e) => {
                eprintln!("warning: failed to read {}: {}", path.display(), e);
                ProjectConfig::default()
            }
        }
    } else {
        ProjectConfig::default()
    };

    if let Some(parent) = path.parent() {
        let legacy_path = parent.join("components.toml");
        if legacy_path.exists()
            && let Ok(legacy_content) = std::fs::read_to_string(&legacy_path)
        {
            match parse_legacy_components_toml(&legacy_content) {
                Ok(legacy_components) => {
                    let mut migrated = 0usize;
                    for (name, comp) in legacy_components {
                        config.components.entry(name).or_insert_with(|| {
                            migrated += 1;
                            comp
                        });
                    }
                    if let Err(e) = save_project_to(&config, path) {
                        eprintln!("warning: failed to save migrated config: {}", e);
                    } else if let Err(e) = std::fs::remove_file(&legacy_path) {
                        eprintln!(
                            "warning: failed to remove legacy {}: {}",
                            legacy_path.display(),
                            e
                        );
                    } else {
                        eprintln!(
                            "[config] migrated {} component(s) from components.toml → config.toml",
                            migrated
                        );
                    }
                }
                Err(e) => {
                    eprintln!(
                        "warning: failed to parse legacy {}: {}",
                        legacy_path.display(),
                        e
                    );
                }
            }
        }
    }

    config
}

/// The project's editor navigation mode (`editor_navigation`,
/// `#ideriderindependentnav`), plus the raw value when it was set but not
/// recognized. An absent or unknown value is [`NavigationMode::Shared`], the
/// pre-lane behavior, so a typo never enables per-installation lanes; the
/// caller reports the rejected spelling.
///
/// [`NavigationMode::Shared`]: agent_doc_editor_surface::NavigationMode::Shared
pub fn editor_navigation_mode(
    config: &ProjectConfig,
) -> (agent_doc_editor_surface::NavigationMode, Option<String>) {
    match config
        .editor_navigation
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => (agent_doc_editor_surface::NavigationMode::Shared, None),
        Some(value) => match agent_doc_editor_surface::NavigationMode::parse(value) {
            Some(mode) => (mode, None),
            None => (
                agent_doc_editor_surface::NavigationMode::Shared,
                Some(value.to_string()),
            ),
        },
    }
}

/// Whether `config` opts into per-installation navigation lanes, i.e. whether
/// installation lane sessions derived from an allowed session are allowed.
pub fn editor_navigation_lanes(config: &ProjectConfig) -> bool {
    editor_navigation_mode(config).0 == agent_doc_editor_surface::NavigationMode::PerInstallation
}

/// [`editor_navigation_mode`] for the project rooted at `project_root`.
pub fn editor_navigation_mode_for_root(
    project_root: &Path,
) -> (agent_doc_editor_surface::NavigationMode, Option<String>) {
    editor_navigation_mode(&load_project_from(
        &project_root.join(".agent-doc").join("config.toml"),
    ))
}

/// Get the project's configured tmux session (convenience helper).
pub fn project_tmux_session() -> Option<String> {
    load_project().tmux_session
}

/// The `.agent-doc/config.toml` of the project rooted at `project_root`.
pub fn project_config_path_for_root(project_root: &Path) -> PathBuf {
    project_root.join(".agent-doc").join("config.toml")
}

/// Load the config of the project rooted at `project_root` (default when absent).
///
/// A caller that already resolved a document's store
/// (`project_root_or_file_parent`) reads that store's config, even when the
/// store has no config yet (`#startcwdfallback`); [`load_project_for_doc`]
/// resolves the store itself.
pub fn load_project_for_root(project_root: &Path) -> ProjectConfig {
    load_project_from(&project_config_path_for_root(project_root))
}

/// [`project_tmux_session`] for the project rooted at `project_root`.
pub fn project_tmux_session_for_root(project_root: &Path) -> Option<String> {
    load_project_for_root(project_root).tmux_session
}

/// Get the resolved tmux executable (project, then global; `None` means PATH).
pub fn project_tmux_bin() -> Option<String> {
    tmux_bin_resolution().binary
}

/// Save project config to `.agent-doc/config.toml`.
pub fn save_project(config: &ProjectConfig) -> Result<()> {
    save_project_to(config, &project_config_path())
}

/// Save project config to an explicit path. Used by `save_project()` and tests.
///
/// `#q-37663a4c78fa`: the save replaces the file by rename, never by
/// truncate-then-write. Other agent-doc processes read this file at any
/// moment (every claim of a template document saves it while the starts of
/// documents claimed just before are reading it), and a reader that caught the
/// truncated file loaded the default config: `editor_navigation` became
/// `shared` and `tmux_session` vanished for that read. A save that would not
/// change the file does not touch it. A symlinked config is replaced at its
/// target, so the link survives.
pub fn save_project_to(config: &ProjectConfig, path: &Path) -> Result<()> {
    let content = toml::to_string_pretty(config)?;
    if std::fs::read_to_string(path).is_ok_and(|current| current == content) {
        return Ok(());
    }
    let target = if path.is_symlink() {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    agent_doc_fs::write_atomic(&target, content.as_bytes())
}

/// Update the project's configured tmux session.
pub fn update_project_tmux_session(new_session: &str) -> Result<()> {
    update_project_tmux_session_at(&project_config_path(), new_session)
}

/// [`update_project_tmux_session`] for the project rooted at `project_root`.
pub fn update_project_tmux_session_for_root(project_root: &Path, new_session: &str) -> Result<()> {
    update_project_tmux_session_at(&project_config_path_for_root(project_root), new_session)
}

fn update_project_tmux_session_at(path: &Path, new_session: &str) -> Result<()> {
    let mut config = load_project_from(path);
    let old = config.tmux_session.clone();
    config.tmux_session = Some(new_session.to_string());
    save_project_to(&config, path)?;
    eprintln!(
        "[config] updated tmux_session: {} → {}",
        old.as_deref().unwrap_or("(none)"),
        new_session
    );
    Ok(())
}

/// Clear the project's configured tmux session.
pub fn clear_project_tmux_session() -> Result<()> {
    let mut config = load_project();
    let old = config.tmux_session.clone();
    config.tmux_session = None;
    save_project(&config)?;
    eprintln!(
        "[config] cleared tmux_session: {} → (auto-detect)",
        old.as_deref().unwrap_or("(none)"),
    );
    Ok(())
}

/// Resolve the path to `.agent-doc/config.toml`, walking up from CWD.
fn project_config_path() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        // `#testisolationtests`: bounded by `AGENT_DOC_ROOT_CEILING_DIRECTORIES`.
        if let Some(root) = agent_doc_fs::find_project_root(&cwd) {
            return root.join(".agent-doc").join("config.toml");
        }
        cwd.join(".agent-doc").join("config.toml")
    } else {
        PathBuf::from(".agent-doc").join("config.toml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_frontmatter::project_config::ComponentConfig;
    use tempfile::TempDir;

    fn setup_project(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir.join(".agent-doc")).unwrap();
        dir.join(".agent-doc").join("config.toml")
    }

    #[test]
    fn agent_doc_bug_target_document_resolves_relative_to_project_root() {
        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());
        std::fs::create_dir_all(dir.path().join("tasks/agent-doc")).unwrap();
        std::fs::create_dir_all(dir.path().join("tasks/software")).unwrap();
        let current = dir.path().join("tasks/software/source.md");
        let target = dir.path().join("tasks/agent-doc/agent-doc-bugs2.md");
        std::fs::write(&current, "# source\n").unwrap();
        std::fs::write(&target, "# bugs\n").unwrap();
        std::fs::write(
            &config_path,
            r#"agent_doc_bug_target_document = "tasks/agent-doc/agent-doc-bugs2.md"
"#,
        )
        .unwrap();

        let resolved = agent_doc_bug_target_document_for_doc(&current)
            .unwrap()
            .unwrap();

        assert_eq!(resolved, target.canonicalize().unwrap());
    }

    #[test]
    fn editor_navigation_defaults_to_shared_and_reports_unknown_values() {
        use agent_doc_editor_surface::NavigationMode;

        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());
        // Absent: shared, nothing to report.
        assert_eq!(
            editor_navigation_mode_for_root(dir.path()),
            (NavigationMode::Shared, None)
        );
        for (raw, expected) in [
            ("shared", NavigationMode::Shared),
            ("per_installation", NavigationMode::PerInstallation),
            ("per-installation", NavigationMode::PerInstallation),
            ("", NavigationMode::Shared),
        ] {
            std::fs::write(
                &config_path,
                format!("tmux_session = \"p\"\neditor_navigation = \"{raw}\"\n"),
            )
            .unwrap();
            assert_eq!(
                editor_navigation_mode_for_root(dir.path()),
                (expected, None),
                "{raw}"
            );
        }
        // Unknown: fall back to shared and hand the spelling back for a warning.
        std::fs::write(&config_path, "editor_navigation = \"per_window\"\n").unwrap();
        assert_eq!(
            editor_navigation_mode_for_root(dir.path()),
            (NavigationMode::Shared, Some("per_window".to_string()))
        );
        // The raw value round-trips through save, and is omitted when unset.
        let cfg = load_project_from(&config_path);
        save_project_to(&cfg, &config_path).unwrap();
        assert!(
            std::fs::read_to_string(&config_path)
                .unwrap()
                .contains("editor_navigation = \"per_window\"")
        );
        save_project_to(&ProjectConfig::default(), &config_path).unwrap();
        assert!(
            !std::fs::read_to_string(&config_path)
                .unwrap()
                .contains("editor_navigation")
        );
    }

    #[test]
    fn load_missing_config_returns_defaults() {
        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());
        let cfg = load_project_from(&config_path);
        assert!(cfg.tmux_session.is_none());
        assert!(cfg.components.is_empty());
    }

    #[test]
    fn load_valid_config() {
        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());
        std::fs::write(
            &config_path,
            "default_agent = \"codex\"\ntmux_session = \"test\"\ntmux_bin = \"/opt/tmux/bin/tmux\"\nagent_doc_auto_compact = 240\n\n[components.exchange]\npatch = \"append\"\n",
        )
        .unwrap();
        let cfg = load_project_from(&config_path);
        assert_eq!(cfg.default_agent.as_deref(), Some("codex"));
        assert_eq!(cfg.tmux_session.as_deref(), Some("test"));
        assert_eq!(cfg.tmux_bin.as_deref(), Some("/opt/tmux/bin/tmux"));
        assert_eq!(cfg.agent_doc_auto_compact, Some(240));
        assert_eq!(cfg.components["exchange"].patch, "append");
    }

    #[test]
    fn project_default_agent_overrides_global_when_nonempty() {
        let global = agent_doc_config::Config {
            default_agent: Some("grok".to_string()),
            ..Default::default()
        };
        let project = ProjectConfig {
            default_agent: Some(" codex ".to_string()),
            ..Default::default()
        };
        assert_eq!(
            apply_project_defaults(global, &project)
                .default_agent
                .as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn absent_or_blank_project_default_agent_preserves_global() {
        for project_agent in [None, Some("   ".to_string())] {
            let global = agent_doc_config::Config {
                default_agent: Some("grok".to_string()),
                ..Default::default()
            };
            let project = ProjectConfig {
                default_agent: project_agent,
                ..Default::default()
            };
            assert_eq!(
                apply_project_defaults(global, &project)
                    .default_agent
                    .as_deref(),
                Some("grok")
            );
        }
    }

    #[test]
    fn tmux_bin_precedence_is_project_then_global_then_path() {
        let project = resolve_tmux_bin(Some(" /project/tmux "), Some("/global/tmux"));
        assert_eq!(project.binary.as_deref(), Some("/project/tmux"));
        assert_eq!(project.source, TmuxBinSource::Project);

        let global = resolve_tmux_bin(Some("  "), Some(" /global/tmux "));
        assert_eq!(global.binary.as_deref(), Some("/global/tmux"));
        assert_eq!(global.source, TmuxBinSource::Global);

        let path = resolve_tmux_bin(None, None);
        assert_eq!(path.binary, None);
        assert_eq!(path.source, TmuxBinSource::Path);
    }

    #[test]
    fn project_root_for_doc_walks_up() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::create_dir_all(dir.path().join("nested/deep")).unwrap();
        let doc = dir.path().join("nested/deep/file.md");
        let root = project_root_for_doc(&doc).unwrap();
        assert_eq!(root, dir.path());
    }

    /// Serializes the tests that move the process cwd (`#loadprojectfordoccwd`).
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ScopedCurrentDir {
        previous: PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl ScopedCurrentDir {
        fn set(path: &Path) -> Self {
            let lock = CWD_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(path).unwrap();
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for ScopedCurrentDir {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.previous);
        }
    }

    /// `#loadprojectfordoccwd`: a document's config is its store's, never the
    /// process cwd's project. A rootless document's store is its canonical
    /// parent (the store start, claim, the route and sync bind it in), which has
    /// no config until it is created, so the document reads defaults even from
    /// inside another configured project, and the read creates no store.
    #[test]
    fn load_project_for_doc_reads_the_document_store_never_the_cwd_project() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let cwd_project = base.join("cwd-project");
        std::fs::write(
            setup_project(&cwd_project),
            "default_agent = \"codex\"\ntmux_session = \"cwd-pin\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(cwd_project.join("sub")).unwrap();
        let doc_project = base.join("doc-project");
        std::fs::write(setup_project(&doc_project), "tmux_session = \"doc-pin\"\n").unwrap();
        std::fs::create_dir_all(doc_project.join("tasks")).unwrap();
        let tracked = doc_project.join("tasks/doc.md");
        std::fs::write(&tracked, "# tracked\n").unwrap();
        let notes = base.join("notes/deep");
        std::fs::create_dir_all(&notes).unwrap();
        let rootless = notes.join("rootless.md");
        std::fs::write(&rootless, "# rootless\n").unwrap();
        let unborn = notes.join("unborn.md");
        assert!(
            agent_doc_fs::find_project_root(&notes).is_none(),
            "fixture document must have no .agent-doc ancestor"
        );

        let _cwd = ScopedCurrentDir::set(&cwd_project.join("sub"));
        assert_eq!(
            load_project().tmux_session.as_deref(),
            Some("cwd-pin"),
            "fixture: the process cwd is inside a configured project"
        );

        assert_eq!(project_store_for_doc(&rootless), Some(notes.clone()));
        let rootless_config = load_project_for_doc(&rootless);
        assert_eq!(rootless_config.tmux_session, None);
        assert_eq!(rootless_config.default_agent, None);
        assert_eq!(project_store_for_doc(&unborn), None);
        assert_eq!(load_project_for_doc(&unborn).tmux_session, None);
        assert!(
            !notes.join(".agent-doc").exists(),
            "reading a rootless document's config must not create its store"
        );

        assert_eq!(project_store_for_doc(&tracked), Some(doc_project.clone()));
        assert_eq!(
            load_project_for_doc(&tracked).tmux_session.as_deref(),
            Some("doc-pin")
        );
        assert_eq!(
            load_project_for_doc(&doc_project.join("tasks/unborn.md"))
                .tmux_session
                .as_deref(),
            Some("doc-pin"),
            "a not-yet-created document still reads its project's config"
        );
    }

    #[test]
    fn save_and_reload_roundtrip() {
        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());

        let mut cfg = ProjectConfig {
            tmux_session: Some("rt".to_string()),
            tmux_bin: Some("/opt/tmux/bin/tmux".to_string()),
            ..Default::default()
        };
        cfg.components.insert(
            "status".to_string(),
            ComponentConfig {
                patch: "replace".to_string(),
                ..Default::default()
            },
        );

        save_project_to(&cfg, &config_path).unwrap();
        let loaded = load_project_from(&config_path);
        assert_eq!(loaded.tmux_session.as_deref(), Some("rt"));
        assert_eq!(loaded.tmux_bin.as_deref(), Some("/opt/tmux/bin/tmux"));
        assert_eq!(loaded.components["status"].patch, "replace");
    }

    #[test]
    fn legacy_components_toml_migrates() {
        let dir = TempDir::new().unwrap();
        let _ = setup_project(dir.path());
        let legacy = dir.path().join(".agent-doc/components.toml");
        std::fs::write(
            &legacy,
            "[exchange]\npatch = \"append\"\n[status]\npatch = \"replace\"\n",
        )
        .unwrap();

        let cfg = load_project_from(&dir.path().join(".agent-doc/config.toml"));
        assert_eq!(cfg.components["exchange"].patch, "append");
        assert_eq!(cfg.components["status"].patch, "replace");
        assert!(!legacy.exists());
    }

    /// `#q-37663a4c78fa`: every claim of a template document merges the
    /// default components into `.agent-doc/config.toml` and saves it while
    /// the `agent-doc start` processes of documents claimed a moment earlier
    /// read the same file. A truncate-then-write save let such a reader see an
    /// empty (or half-written) file, which loads as the default config:
    /// `editor_navigation` fell back to `shared`, so a start in a navigation
    /// lane skipped its lane check (the flaky "the start in %3 never reached
    /// its session check" in `tests/cross_editor_simworld.rs`). A reader must
    /// only ever see a complete config, the old one or the new one.
    #[test]
    fn concurrent_save_never_shows_a_reader_a_partial_config() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());
        std::fs::write(
            &config_path,
            "tmux_session = \"proj\"\neditor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let writer = {
            let path = config_path.clone();
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                // Each save changes the content (as a claim's component merge
                // does), so no save can be skipped as a no-op.
                for round in 0..2_000u64 {
                    let mut config = load_project_from(&path);
                    config.stash_session_ttl_secs = round;
                    save_project_to(&config, &path).unwrap();
                }
                done.store(true, Ordering::SeqCst);
            })
        };
        let mut reads = 0u64;
        let mut partial = 0u64;
        while !done.load(Ordering::SeqCst) {
            let config = load_project_from(&config_path);
            reads += 1;
            if !editor_navigation_lanes(&config) || config.tmux_session.as_deref() != Some("proj") {
                partial += 1;
            }
        }
        writer.join().unwrap();
        assert_eq!(
            partial, 0,
            "{partial} of {reads} concurrent reads saw a partial config"
        );
        let final_config = load_project_from(&config_path);
        assert_eq!(final_config.stash_session_ttl_secs, 1_999);
        let leftovers: Vec<_> = std::fs::read_dir(config_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "config.toml")
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_a_symlinked_config_a_symlink() {
        let dir = TempDir::new().unwrap();
        let config_path = setup_project(dir.path());
        let real = dir.path().join("shared-config.toml");
        std::fs::write(&real, "tmux_session = \"proj\"\n").unwrap();
        std::os::unix::fs::symlink(&real, &config_path).unwrap();

        let mut config = load_project_from(&config_path);
        config.stash_session_ttl_secs = 7;
        save_project_to(&config, &config_path).unwrap();

        assert!(config_path.is_symlink());
        assert_eq!(load_project_from(&real).stash_session_ttl_secs, 7);
        assert_eq!(
            load_project_from(&real).tmux_session.as_deref(),
            Some("proj")
        );
    }
}
