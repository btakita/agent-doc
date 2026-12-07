//! The tmux-only projection of a persistent harness hub.
//!
//! Pane options carry identity across join-pane/break-pane. The document
//! layout keeps ownership of its panes and merely reserves a full window edge
//! for this separate view.

use anyhow::{Context, Result, bail};

const KEY: &str = "@agent-doc-hub";
const HOME: &str = "@agent-doc-hub-home";
const VISIBILITY: &str = "@agent-doc-hub-visibility";
const PLACEMENT: &str = "@agent-doc-hub-placement";
const SIZE: &str = "@agent-doc-hub-size";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    #[default]
    Auto,
    Bottom,
    Right,
    Window,
}

impl Placement {
    pub fn parse(value: &str) -> Self {
        match value {
            "bottom" => Self::Bottom,
            "right" => Self::Right,
            "window" => Self::Window,
            _ => Self::Auto,
        }
    }

    fn value(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Bottom => "bottom",
            Self::Right => "right",
            Self::Window => "window",
        }
    }

    pub fn resolve(self, columns: &[usize]) -> Self {
        if self != Self::Auto {
            return self;
        }
        match columns.iter().filter(|count| **count > 0).count() {
            0 => Self::Window,
            1 if columns.iter().any(|count| *count > 1) => Self::Right,
            _ if columns.iter().any(|count| *count > 1) => Self::Window,
            _ => Self::Bottom,
        }
    }
}

#[derive(Debug)]
pub struct Dock {
    pub document: String,
    pub pane: String,
    pub home_window: String,
    pub window: String,
    pub visible: bool,
    placement: Placement,
    size: u16,
}

fn run(tmux: &tmux_router::Tmux, args: &[&str]) -> Result<String> {
    let output = tmux.cmd().args(args).output().context("cannot run tmux")?;
    if !output.status.success() {
        bail!(
            "tmux {}: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn register(
    tmux: &tmux_router::Tmux,
    pane: &str,
    document: &str,
    home_window: &str,
    placement: Placement,
    size: u16,
) -> Result<()> {
    let size = size.clamp(10, 50).to_string();
    for (name, value) in [
        (HOME, home_window),
        (PLACEMENT, placement.value()),
        (SIZE, size.as_str()),
        (VISIBILITY, "hidden"),
        // Publish identity after the rest of the pane registration.
        (KEY, document),
    ] {
        run(tmux, &["set-option", "-p", "-t", pane, name, value])?;
    }
    Ok(())
}

pub fn list(tmux: &tmux_router::Tmux) -> Result<Vec<Dock>> {
    let format = format!(
        "#{{pane_id}}|#{{window_id}}|#{{{KEY}}}|#{{{HOME}}}|#{{{VISIBILITY}}}|#{{{PLACEMENT}}}|#{{{SIZE}}}"
    );
    Ok(run(tmux, &["list-panes", "-a", "-F", &format])?
        .lines()
        .filter_map(|line| {
            let [
                pane,
                window,
                document,
                home_window,
                visibility,
                placement,
                size,
            ] = line.split('|').collect::<Vec<_>>().try_into().ok()?;
            if document.is_empty() || !home_window.starts_with('@') {
                return None;
            }
            Some(Dock {
                document: document.to_string(),
                pane: pane.to_string(),
                window: window.to_string(),
                home_window: home_window.to_string(),
                visible: visibility == "active",
                placement: Placement::parse(placement),
                size: size.parse::<u16>().unwrap_or(30).clamp(10, 50),
            })
        })
        .collect())
}

pub fn set_visible(tmux: &tmux_router::Tmux, dock: &Dock, visible: bool) -> Result<()> {
    let value = if visible { "active" } else { "hidden" };
    run(
        tmux,
        &["set-option", "-p", "-t", &dock.pane, VISIBILITY, value],
    )?;
    if !visible {
        park(tmux, dock)?;
    }
    Ok(())
}

fn park(tmux: &tmux_router::Tmux, dock: &Dock) -> Result<()> {
    if dock.window != dock.home_window {
        run(
            tmux,
            &["join-pane", "-d", "-s", &dock.pane, "-t", &dock.home_window],
        )?;
    }
    Ok(())
}

/// Reconcile after the editor panes have been laid out. Every move is
/// detached, and the dock never supplies a destination/focus candidate.
pub fn reconcile(
    tmux: &tmux_router::Tmux,
    dock: &Dock,
    target_pane: &str,
    target_window: &str,
    columns: &[usize],
) -> Result<()> {
    if !dock.visible || dock.pane == target_pane {
        return Ok(());
    }
    let placement = dock.placement.resolve(columns);
    if placement == Placement::Window {
        let target_session = crate::target_session_name(tmux, target_pane)
            .context("cannot resolve the dock's destination session")?;
        let same_session = crate::target_session_name(tmux, &dock.pane)
            .is_some_and(|session| session == target_session);
        if same_session && dock.window != target_window {
            return Ok(());
        }
        return run(
            tmux,
            &[
                "break-pane",
                "-d",
                "-s",
                &dock.pane,
                "-t",
                &format!("{target_session}:"),
                "-n",
                "agent-doc-hub",
            ],
        )
        .map(|_| ());
    }
    let oriented = if placement == Placement::Bottom {
        "-v"
    } else {
        "-h"
    };
    let old = crate::display_message_value_nonempty(
        tmux,
        Some(&dock.pane),
        "#{@agent-doc-hub-last-edge}",
    );
    if dock.window == target_window && old.as_deref() == Some(oriented) {
        return Ok(());
    }
    if dock.window == target_window {
        park(tmux, dock)?;
    }
    run(
        tmux,
        &[
            "join-pane",
            "-d",
            "-f",
            oriented,
            "-l",
            &format!("{}%", dock.size),
            "-s",
            &dock.pane,
            "-t",
            target_pane,
        ],
    )?;
    run(
        tmux,
        &[
            "set-option",
            "-p",
            "-t",
            &dock.pane,
            "@agent-doc-hub-last-edge",
            oriented,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Placement::*, *};

    #[test]
    fn dock_uses_a_free_edge_or_a_dedicated_grid_window() {
        assert_eq!(Auto.resolve(&[1]), Bottom);
        assert_eq!(Auto.resolve(&[1, 1]), Bottom);
        assert_eq!(Auto.resolve(&[2]), Right);
        assert_eq!(Auto.resolve(&[2, 2]), Window);
        assert_eq!(Right.resolve(&[2, 2]), Right);
        assert_eq!(Window.resolve(&[1]), Window);
    }

    #[test]
    #[ignore = "live tmux: run through make tmux-ci"]
    fn isolated_test_server_hub_keeps_pane_identity_and_operator_focus() {
        let tmux = crate::isolated_test_tmux("hub-dock");
        let operator = run(
            &tmux,
            &[
                "new-session",
                "-d",
                "-s",
                "operator",
                "-P",
                "-F",
                "#{pane_id}",
                "sleep",
                "60",
            ],
        )
        .unwrap()
        .trim()
        .to_string();
        let window = crate::target_window_id(&*tmux, &operator).unwrap();
        let home = run(
            &tmux,
            &[
                "new-session",
                "-d",
                "-s",
                "home",
                "-P",
                "-F",
                "#{window_id}",
                "sleep",
                "60",
            ],
        )
        .unwrap()
        .trim()
        .to_string();
        let hub = run(
            &tmux,
            &[
                "new-window",
                "-d",
                "-t",
                "home:",
                "-P",
                "-F",
                "#{pane_id}",
                "sleep",
                "60",
            ],
        )
        .unwrap()
        .trim()
        .to_string();
        register(&tmux, &hub, "sample-doc", &home, Auto, 30).unwrap();
        let get = || list(&tmux).unwrap().pop().unwrap();
        set_visible(&tmux, &get(), true).unwrap();
        let geometry = || {
            run(
                &tmux,
                &[
                    "display-message",
                    "-p",
                    "-t",
                    &hub,
                    "#{pane_left}|#{pane_top}",
                ],
            )
            .unwrap()
            .trim()
            .to_string()
        };
        reconcile(&tmux, &get(), &operator, &window, &[1]).unwrap();
        assert_eq!(get().pane, hub);
        assert!(geometry().starts_with("0|") && geometry() != "0|0");
        reconcile(&tmux, &get(), &operator, &window, &[2]).unwrap();
        assert!(geometry().ends_with("|0") && geometry() != "0|0");
        reconcile(&tmux, &get(), &operator, &window, &[2, 2]).unwrap();
        assert_ne!(get().window, window);
        assert_ne!(get().window, home);
        let active = run(
            &tmux,
            &["display-message", "-p", "-t", "operator:", "#{pane_id}"],
        )
        .unwrap();
        assert_eq!(active.trim(), operator);
        set_visible(&tmux, &get(), false).unwrap();
        assert_eq!(get().window, home);
        assert_eq!(get().pane, hub);
    }
}
