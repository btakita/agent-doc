//! Neovim `winlayout()` measured-layout derivation (`editors/SPEC.md` § 13).
//!
//! The Neovim client reports the current tabpage's `winlayout()` tree and
//! each window's buffer path. It does not decide columns. A leaf is
//! `["leaf", winid]`, a top-to-bottom split is `["col", children]`, and a
//! left-to-right split is `["row", children]`. Side-by-side windows are
//! separate columns. Stacked windows share columns, top to bottom.
//!
//! Incomplete evidence (a window whose path is still unknown, or a
//! non-markdown buffer the client did not classify) yields no columns. An
//! empty path is a placeholder and stays complete.

use serde::{Deserialize, Serialize};

use crate::SurfaceColumn;

/// One window the client could see.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct NvimWindowEvidence {
    pub id: i64,
    /// `None` (JSON null or absent) is an unknown path. `Some("")` is a
    /// window with no file.
    #[serde(default)]
    pub path: Option<String>,
    /// `Some(false)` is a buffer the client classified as non-markdown.
    /// Absent, the extension decides: `.md` / `.markdown` is markdown, and
    /// any other path is an unclassified mix.
    #[serde(default)]
    pub markdown: Option<bool>,
}

/// One `winlayout()` observation of the current tabpage.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct NvimWinlayoutEvidence {
    /// The `winlayout()` tree.
    #[serde(default)]
    pub layout: serde_json::Value,
    #[serde(default)]
    pub windows: Vec<NvimWindowEvidence>,
    #[serde(default)]
    pub focused: Option<i64>,
}

/// Columns the tree implies. `complete` is false when a window cannot be
/// placed; `columns` is then empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NvimWinlayoutResolution {
    pub complete: bool,
    pub columns: Vec<SurfaceColumn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone)]
enum Slot {
    File(String),
    Placeholder,
}

/// Turn one `winlayout()` observation into columns.
pub fn resolve_nvim_winlayout(evidence: &NvimWinlayoutEvidence) -> NvimWinlayoutResolution {
    let windows = evidence
        .windows
        .iter()
        .map(|window| (window.id, window))
        .collect::<std::collections::HashMap<_, _>>();
    match columns_of(&evidence.layout, &windows) {
        Ok(columns) => {
            let focus = evidence.focused.and_then(|id| {
                windows.get(&id).and_then(|window| match classify(window) {
                    Ok(Slot::File(path)) => Some(path),
                    _ => None,
                })
            });
            NvimWinlayoutResolution {
                complete: true,
                columns: columns
                    .into_iter()
                    .map(|files| SurfaceColumn {
                        files: files.into_iter().filter(|file| !file.is_empty()).collect(),
                    })
                    .collect(),
                focus,
                reason: None,
            }
        }
        Err(reason) => NvimWinlayoutResolution {
            complete: false,
            reason: Some(reason.to_string()),
            ..NvimWinlayoutResolution::default()
        },
    }
}

fn columns_of(
    node: &serde_json::Value,
    windows: &std::collections::HashMap<i64, &NvimWindowEvidence>,
) -> Result<Vec<Vec<String>>, &'static str> {
    let kind = node
        .get(0)
        .and_then(serde_json::Value::as_str)
        .ok_or("layout")?;
    if kind == "leaf" {
        let id = node
            .get(1)
            .and_then(serde_json::Value::as_i64)
            .ok_or("window")?;
        let window = windows.get(&id).copied().ok_or("unknown")?;
        return Ok(match classify(window)? {
            Slot::File(path) => vec![vec![path]],
            Slot::Placeholder => vec![vec![]],
        });
    }
    let children = node
        .get(1)
        .and_then(serde_json::Value::as_array)
        .ok_or("layout")?;
    let mut parts = Vec::with_capacity(children.len());
    for child in children {
        parts.push(columns_of(child, windows)?);
    }
    if kind == "row" {
        return Ok(parts.into_iter().flatten().collect());
    }
    if kind != "col" {
        return Err("layout");
    }
    let width = parts.iter().map(Vec::len).max().unwrap_or(0);
    let mut columns = vec![Vec::new(); width];
    for part in parts {
        for index in 0..width {
            match part.get(index) {
                Some(files) => columns[index].extend(files.iter().cloned()),
                None => {}
            }
        }
    }
    Ok(columns)
}

fn classify(window: &NvimWindowEvidence) -> Result<Slot, &'static str> {
    let Some(path) = window.path.as_deref() else {
        return Err("unknown");
    };
    if path.is_empty() {
        return Ok(Slot::Placeholder);
    }
    match window.markdown {
        Some(false) => Ok(Slot::Placeholder),
        Some(true) => Ok(Slot::File(path.to_string())),
        None if markdown_extension(path) => Ok(Slot::File(path.to_string())),
        None => Err("unclassified"),
    }
}

fn markdown_extension(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

#[cfg(test)]
mod tests {
    use super::{NvimWinlayoutEvidence, resolve_nvim_winlayout};
    use serde_json::json;

    fn resolve(value: serde_json::Value) -> super::NvimWinlayoutResolution {
        let evidence: NvimWinlayoutEvidence = serde_json::from_value(value).unwrap();
        resolve_nvim_winlayout(&evidence)
    }

    #[test]
    fn side_by_side_windows_are_two_columns() {
        let resolution = resolve(json!({
            "layout": ["row", [["leaf", 1], ["leaf", 2]]],
            "windows": [
                {"id": 1, "path": "/repo/a.md"},
                {"id": 2, "path": "/repo/b.md", "markdown": true}
            ],
            "focused": 1
        }));
        assert!(resolution.complete);
        assert_eq!(
            resolution.columns,
            vec![
                crate::SurfaceColumn::new(["/repo/a.md"]),
                crate::SurfaceColumn::new(["/repo/b.md"]),
            ]
        );
        assert_eq!(resolution.focus.as_deref(), Some("/repo/a.md"));
    }

    #[test]
    fn stacked_windows_are_one_column() {
        let resolution = resolve(json!({
            "layout": ["col", [["leaf", 1], ["leaf", 2]]],
            "windows": [
                {"id": 1, "path": "/repo/a.md"},
                {"id": 2, "path": "/repo/b.md"}
            ],
            "focused": 2
        }));
        assert!(resolution.complete);
        assert_eq!(
            resolution.columns,
            vec![crate::SurfaceColumn::new(["/repo/a.md", "/repo/b.md"])]
        );
        assert_eq!(resolution.focus.as_deref(), Some("/repo/b.md"));
    }

    #[test]
    fn an_unknown_path_publishes_nothing() {
        let resolution = resolve(json!({
            "layout": ["row", [["leaf", 1], ["leaf", 2]]],
            "windows": [
                {"id": 1, "path": "/repo/a.md"},
                {"id": 2, "path": null}
            ]
        }));
        assert!(!resolution.complete);
        assert!(resolution.columns.is_empty());
        assert_eq!(resolution.reason.as_deref(), Some("unknown"));
    }

    #[test]
    fn an_unclassified_non_markdown_file_is_incomplete() {
        let resolution = resolve(json!({
            "layout": ["leaf", 1],
            "windows": [{"id": 1, "path": "/repo/notes.txt"}]
        }));
        assert!(!resolution.complete);
        assert!(resolution.columns.is_empty());
        assert_eq!(resolution.reason.as_deref(), Some("unclassified"));
    }

    #[test]
    fn an_empty_path_is_a_placeholder_column() {
        let resolution = resolve(json!({
            "layout": ["row", [["leaf", 1], ["leaf", 2]]],
            "windows": [
                {"id": 1, "path": "/repo/a.md"},
                {"id": 2, "path": "", "markdown": false}
            ],
            "focused": 1
        }));
        assert!(resolution.complete, "{resolution:?}");
        assert_eq!(resolution.columns.len(), 2);
        assert!(resolution.columns[1].files.is_empty());
        assert_eq!(resolution.focus.as_deref(), Some("/repo/a.md"));
    }
}
