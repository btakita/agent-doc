//! `agent-doc plugin install|update|list` for the bridge-tier clients
//! (`editors/EDITOR-API.md` §4.1), run as the real binary against a private
//! `HOME`. When `nvim`, `vim` or `emacs` is on `PATH`, that editor then loads
//! the installed package from its default location, which proves the layout
//! and not only the copy.

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use std::path::{Path, PathBuf};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Variables that would point an editor or the installer outside the
/// private `HOME`.
const ISOLATE: &[&str] = &[
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "NVIM",
    "NVIM_APPNAME",
    "NVIM_LISTEN_ADDRESS",
    "VIMINIT",
    "EXINIT",
    "MYVIMRC",
    "VIM",
    "VIMRUNTIME_USER",
    "EMACS_SERVER_FILE",
    "EMACSLOADPATH",
];

fn isolated(mut command: Command, home: &Path) -> Command {
    for name in ISOLATE {
        command.env_remove(name);
    }
    command.env("HOME", home);
    command
}

fn agent_doc(home: &Path) -> Command {
    isolated(cargo_bin_cmd!("agent-doc"), home)
}

fn editor(program: &str, home: &Path) -> Command {
    let mut command = isolated(Command::new(program), home);
    command.current_dir(home);
    command
}

fn nvim_target(home: &Path) -> PathBuf {
    home.join(".local/share/nvim/site/pack/agent-doc/start/agent-doc")
}

fn vim_target(home: &Path) -> PathBuf {
    home.join(".vim/pack/agent-doc/start/agent-doc")
}

/// The `major.minor` of an editor on `PATH`, or `None` when it is absent.
fn editor_version(program: &str, prefix: &str) -> Option<(u32, u32)> {
    let output = std::process::Command::new(program)
        .arg("--version")
        .output()
        .ok()?;
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .to_string();
    let rest = first.strip_prefix(prefix)?;
    let mut parts = rest
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[test]
fn nvim_install_is_previewed_written_listed_and_then_current() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let target = nvim_target(home);

    agent_doc(home)
        .args(["plugin", "install", "nvim", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Would install the Neovim client v{VERSION} into {}",
            target.display()
        )));
    // The CLI keeps its own version cache under `~/.cache`; the editor
    // directories stay untouched.
    assert!(!home.join(".local").exists(), "--dry-run wrote nothing");

    agent_doc(home)
        .args(["plugin", "install", "neovim"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Installed the Neovim client"));
    assert!(target.join("plugin/agent-doc.lua").is_file());
    assert!(target.join("lua/agent-doc/init.lua").is_file());
    assert!(!target.join("test").exists());
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(target.join("agent-doc-package.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["kind"], "nvim");
    assert_eq!(manifest["version"], VERSION);

    agent_doc(home)
        .args(["plugin", "install", "nvim"])
        .assert()
        .success()
        .stdout(predicate::str::contains("is already current"));
    agent_doc(home)
        .args(["plugin", "update", "nvim"])
        .assert()
        .success()
        .stdout(predicate::str::contains("is already current"));

    agent_doc(home)
        .args(["plugin", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "nvim       v{VERSION}  {}",
            target.display()
        )));
}

#[test]
fn an_older_vim_install_is_listed_stale_and_update_replaces_it() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let target = vim_target(home);

    agent_doc(home)
        .args(["plugin", "update", "vim"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "no agent-doc Vim client is installed",
        ));

    agent_doc(home)
        .args(["plugin", "install", "vim"])
        .assert()
        .success();
    // Make it an older generation with a file the current client dropped.
    std::fs::write(
        target.join("agent-doc-package.json"),
        r#"{"kind":"vim","version":"0.35.1","files":["plugin/agent-doc.vim","autoload/obsolete.vim"]}"#,
    )
    .unwrap();
    std::fs::write(target.join("autoload/obsolete.vim"), "\" gone\n").unwrap();

    agent_doc(home)
        .args(["plugin", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "vim        v0.35.1  {}  (this agent-doc carries v{VERSION}",
            target.display()
        )));
    agent_doc(home)
        .args(["plugin", "update", "vim", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Would replace the Vim client v0.35.1",
        ));
    assert!(
        target.join("autoload/obsolete.vim").exists(),
        "--dry-run kept the old tree"
    );

    agent_doc(home)
        .args(["plugin", "update", "vim"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Replaced the Vim client v0.35.1 in {} with v{VERSION}",
            target.display()
        )));
    assert!(!target.join("autoload/obsolete.vim").exists());
}

#[test]
fn emacs_install_honours_plugins_dir_and_prints_its_init_lines() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = home.join("lisp/agent-doc");
    agent_doc(home)
        .args(["plugin", "install", "emacs", "--plugins-dir"])
        .arg(&dir)
        .assert()
        .success()
        .stdout(
            predicate::str::contains(format!("(add-to-list 'load-path \"{}\")", dir.display()))
                .and(predicate::str::contains("(require 'agent-doc)"))
                .and(predicate::str::contains("(agent-doc-global-mode 1)")),
        );
    assert!(dir.join("agent-doc.el").is_file());
    assert!(
        !home.join(".emacs.d").exists(),
        "--plugins-dir is the only write"
    );
}

#[cfg(unix)]
#[test]
fn a_linked_checkout_or_foreign_directory_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let checkout = home.join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let target = nvim_target(home);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&checkout, &target).unwrap();
    agent_doc(home)
        .args(["plugin", "install", "nvim"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("symbolic link"));
    assert_eq!(std::fs::read_dir(&checkout).unwrap().count(), 0);
    // A linked install is not a managed one.
    agent_doc(home)
        .args(["plugin", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nvim").not());

    let foreign = home.join("foreign");
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join("init.vim"), "\" mine\n").unwrap();
    agent_doc(home)
        .args(["plugin", "install", "vim", "--plugins-dir"])
        .arg(&foreign)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "without an agent-doc agent-doc-package.json",
        ));
    assert_eq!(
        std::fs::read_to_string(foreign.join("init.vim")).unwrap(),
        "\" mine\n"
    );
}

#[test]
fn dry_run_and_all_installed_are_scoped_to_their_editors() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    agent_doc(home)
        .args(["plugin", "install", "jetbrains", "--dry-run"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--dry-run applies to nvim, vim and emacs",
        ));
    agent_doc(home)
        .args(["plugin", "install", "vim", "--local", "--all-installed"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--all-installed is a JetBrains option",
        ));
    agent_doc(home)
        .args(["plugin", "install", "sublime"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Supported: jetbrains, vscode, cursor, nvim, vim, emacs",
        ));
}

#[test]
fn local_install_copies_the_checkout_client() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    agent_doc(home)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["plugin", "install", "vim", "--local"])
        .assert()
        .success();
    let target = vim_target(home);
    assert_eq!(
        std::fs::read(target.join("autoload/agent_doc.vim")).unwrap(),
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("editors/vim/autoload/agent_doc.vim")
        )
        .unwrap()
    );
    assert!(!target.join("test").exists());
}

/// A real Neovim with no init file loads the installed package from its
/// default packpath and defines the client's commands.
#[test]
fn a_real_nvim_loads_the_installed_client() {
    if !editor_version("nvim", "NVIM v").is_some_and(|version| version >= (0, 11)) {
        eprintln!("SKIPPED: nvim 0.11+ is not on PATH");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    agent_doc(home)
        .args(["plugin", "install", "nvim"])
        .assert()
        .success();
    editor("nvim", home)
        .args([
            "--headless",
            "-u",
            "NORC",
            "-i",
            "NONE",
            "-n",
            "-c",
            r#"lua io.stdout:write(('commands=%d,%d loaded=%s\n'):format(vim.fn.exists(':AgentDocRun'), vim.fn.exists(':AgentDocQueue'), tostring(package.loaded['agent-doc'] ~= nil)))"#,
            "-c",
            "qa!",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("commands=2,2 loaded=true"));
}

/// A real Vim 9.1+ with no vimrc loads the installed package from its
/// default packpath (`~/.vim`) and defines the client's commands.
#[test]
fn a_real_vim_loads_the_installed_client() {
    let has_features = std::process::Command::new("vim")
        .arg("--version")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .is_some_and(|text| {
            ["+channel", "+job", "+timers"]
                .iter()
                .all(|feature| text.contains(feature))
        });
    if !has_features
        || !editor_version("vim", "VIM - Vi IMproved ").is_some_and(|version| version >= (9, 1))
    {
        eprintln!("SKIPPED: vim 9.1+ with +channel +job +timers is not on PATH");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    agent_doc(home)
        .args(["plugin", "install", "vim"])
        .assert()
        .success();
    let out = home.join("vim-result.txt");
    editor("vim", home)
        .args(["-N", "-u", "NORC", "-i", "NONE", "-n", "-es", "-c", "packloadall", "-c"])
        .arg(format!(
            "call writefile([printf('commands=%d,%d', exists(':AgentDocRun'), exists(':AgentDocQueue'))], '{}')",
            out.display()
        ))
        .args(["-c", "qa!"])
        .assert()
        .success();
    assert_eq!(
        std::fs::read_to_string(&out).unwrap().trim(),
        "commands=2,2"
    );
}

/// A real Emacs 29+ loads the installed `agent-doc.el` from the directory
/// the install names.
#[test]
fn a_real_emacs_loads_the_installed_client() {
    if !editor_version("emacs", "GNU Emacs ").is_some_and(|version| version >= (29, 1)) {
        eprintln!("SKIPPED: emacs 29.1+ is not on PATH");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    agent_doc(home)
        .args(["plugin", "install", "emacs"])
        .assert()
        .success();
    let dir = home.join(".emacs.d/agent-doc");
    editor("emacs", home)
        .args(["--batch", "-Q", "--eval"])
        .arg(format!(
            "(progn (add-to-list 'load-path \"{}\") (require 'agent-doc) (princ (format \"loaded=%s mode=%s\" (featurep 'agent-doc) (fboundp 'agent-doc-global-mode))))",
            dir.display()
        ))
        .assert()
        .success()
        .stdout(predicate::str::contains("loaded=t mode=t"));
}
