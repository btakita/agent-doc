//! `agent-doc queue view` (`#queueviewpane`): the condensed queue view in a
//! terminal pane.
//!
//! The view is the same text `agent-doc queue tree --compact` prints
//! ([`agent_doc_queue::queue_tree_compact`]), so a terminal pane, an editor
//! panel (`agent_doc_queue_view_json`) and the one-shot CLI never disagree.
//! This module owns only the pane: it fits the view to the terminal, redraws
//! it when the document or the terminal size changes, and keeps the last good
//! view on screen while a document does not parse mid-edit.
//!
//! Output is plain text plus three cursor controls (home, erase to end of
//! line, erase below), so it works in a tmux pane beside any agent harness.
//! There are no key bindings: Ctrl-C ends the watch, and `--once` (or a
//! stdout that is not a terminal) prints one frame with no control codes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Width used when the terminal does not report one.
pub(crate) const FALLBACK_COLUMNS: usize = 80;
/// Narrowest width the view is asked to fit.
pub(crate) const MIN_COLUMNS: usize = 24;
/// Shortest pause between two looks at the document.
pub(crate) const MIN_INTERVAL_MS: u64 = 50;

/// Terminal `(columns, rows)`, or `None` when it reports no size.
pub(crate) type PaneSize = Option<(usize, usize)>;

/// What one drawn frame showed: the document, the pane size and the problem.
type Drawn = (Option<String>, PaneSize, Option<String>);

const CURSOR_HOME: &str = "\x1b[H";
const ERASE_LINE_END: &str = "\x1b[K";
const ERASE_BELOW: &str = "\x1b[J";

/// What a watch loop reads from its surroundings. The terminal host is
/// [`TerminalHost`]; tests drive the loop with a scripted one.
pub(crate) trait ViewHost {
    /// The document text now.
    fn read(&mut self) -> Result<String>;
    /// Terminal `(columns, rows)`, or `None` when it reports no size.
    fn size(&mut self) -> PaneSize;
    /// Wall-clock `HH:MM:SS` for the status line.
    fn clock(&mut self) -> String;
    /// Pause one tick. `false` ends the watch.
    fn wait(&mut self) -> bool;
}

/// The width the view is fitted to: `--width` when given, else the terminal's
/// columns, never narrower than [`MIN_COLUMNS`].
pub(crate) fn view_width(explicit: Option<usize>, size: PaneSize) -> usize {
    explicit
        .or(size.map(|(columns, _)| columns))
        .unwrap_or(FALLBACK_COLUMNS)
        .max(MIN_COLUMNS)
}

/// `text` cut to `columns` terminal columns, ending in `…` when cut.
pub(crate) fn clip(text: &str, columns: usize) -> String {
    if UnicodeWidthStr::width(text) <= columns {
        return text.to_string();
    }
    let mut clipped = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width + 1 > columns {
            break;
        }
        clipped.push(ch);
        used += width;
    }
    clipped.push('…');
    clipped
}

/// One screen: the view's lines, cut to the pane's `(columns, rows)`, then
/// the status line. Without a pane size nothing is cut.
///
/// A view taller than the pane keeps its head (the summary and the first
/// groups) and says how many lines are hidden, so the pane never scrolls.
pub(crate) fn screen_lines(view: &str, status: &str, size: PaneSize) -> Vec<String> {
    // Every line is cut to the pane, whatever `--width` the rows were fitted
    // to, so a line never wraps and pushes the frame off screen.
    let columns = size.map_or(usize::MAX, |(columns, _)| columns);
    let rows = size.map(|(_, rows)| rows);
    let mut lines = view
        .trim_end_matches('\n')
        .split('\n')
        .map(|line| clip(line, columns))
        .collect::<Vec<_>>();
    if let Some(rows) = rows {
        // One row for the status line, one spare so the cursor never wraps.
        let room = rows.saturating_sub(2).max(1);
        if lines.len() > room {
            let hidden = lines.len() - (room - 1);
            lines.truncate(room - 1);
            lines.push(clip(
                &format!("… {hidden} more lines (narrow with --state, --mine or --limit)"),
                columns,
            ));
        }
    }
    lines.push(clip(status, columns));
    lines
}

/// The control-code form of one screen: redraw in place, without clearing
/// first, so an unchanged row does not flicker.
pub(crate) fn paint(lines: &[String]) -> String {
    let mut out = String::from(CURSOR_HOME);
    for line in lines {
        out.push_str(line);
        out.push_str(ERASE_LINE_END);
        out.push_str("\r\n");
    }
    out.push_str(ERASE_BELOW);
    out
}

/// Print one frame as plain text (`--once`).
pub(crate) fn print_once(
    document: &str,
    width: usize,
    render: &dyn Fn(&str, usize) -> Result<String>,
    out: &mut dyn Write,
) -> Result<()> {
    let view = render(document, width)?;
    out.write_all(view.as_bytes())?;
    if !view.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// Redraw the view each time the document or the terminal size changes, until
/// the host stops waiting. Returns how many frames were drawn.
///
/// A document that cannot be read or does not parse keeps the last good view
/// on screen and names the problem in the status line; the next good read
/// replaces both.
pub(crate) fn watch(
    host: &mut dyn ViewHost,
    label: &str,
    explicit_width: Option<usize>,
    render: &dyn Fn(&str, usize) -> Result<String>,
    out: &mut dyn Write,
) -> Result<usize> {
    let mut drawn: Option<Drawn> = None;
    let mut view = String::new();
    let mut frames = 0;
    loop {
        let size = host.size();
        let width = view_width(explicit_width, size);
        let (document, problem) = match host.read() {
            Ok(document) => match render(&document, width) {
                Ok(rendered) => {
                    view = rendered;
                    (Some(document), None)
                }
                Err(error) => (Some(document), Some(format!("{error:#}"))),
            },
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        let state = (document, size, problem.clone());
        if drawn.as_ref() != Some(&state) {
            let status = match &problem {
                None => format!("{label} · {} · Ctrl-C to quit", host.clock()),
                Some(problem) => format!("{label} · showing the last good view: {problem}"),
            };
            let lines = screen_lines(&view, &status, size);
            out.write_all(paint(&lines).as_bytes())?;
            out.flush()?;
            frames += 1;
            drawn = Some(state);
        }
        if !host.wait() {
            return Ok(frames);
        }
    }
}

/// The real terminal: reads the file when its size or modification time
/// moved, asks crossterm for the pane size, and sleeps `interval` per tick.
pub(crate) struct TerminalHost {
    file: PathBuf,
    interval: Duration,
    seen: Option<(SystemTime, u64)>,
    text: String,
}

impl TerminalHost {
    pub(crate) fn new(file: &Path, interval_ms: u64) -> Self {
        Self {
            file: file.to_path_buf(),
            interval: Duration::from_millis(interval_ms.max(MIN_INTERVAL_MS)),
            seen: None,
            text: String::new(),
        }
    }
}

impl ViewHost for TerminalHost {
    fn read(&mut self) -> Result<String> {
        let meta = std::fs::metadata(&self.file)
            .with_context(|| format!("failed to read {}", self.file.display()))?;
        let stamp = (
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            meta.len(),
        );
        if self.seen != Some(stamp) {
            self.text = std::fs::read_to_string(&self.file)
                .with_context(|| format!("failed to read {}", self.file.display()))?;
            self.seen = Some(stamp);
        }
        Ok(self.text.clone())
    }

    fn size(&mut self) -> PaneSize {
        terminal_size()
    }

    fn clock(&mut self) -> String {
        format!(
            "{} UTC",
            clock_of(&agent_doc_log_time::current_human_timestamp())
        )
    }

    fn wait(&mut self) -> bool {
        std::thread::sleep(self.interval);
        true
    }
}

/// The time of day (`HH:MM:SS`) in a `current_human_timestamp` value, or the
/// whole value when it has none.
pub(crate) fn clock_of(timestamp: &str) -> String {
    timestamp
        .split([' ', 'T'])
        .find(|part| part.len() >= 8 && part.as_bytes()[2] == b':' && part.as_bytes()[5] == b':')
        .map(|part| part[..8].to_string())
        .unwrap_or_else(|| timestamp.to_string())
}

/// The terminal's `(columns, rows)`, when stdout is one.
pub(crate) fn terminal_size() -> PaneSize {
    crossterm::terminal::size()
        .ok()
        .filter(|(columns, rows)| *columns > 0 && *rows > 0)
        .map(|(columns, rows)| (columns as usize, rows as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// One tick: the document (or why it cannot be read) and the pane size.
    type Step = (Result<String, String>, PaneSize);
    type StepInput<'a> = (Result<&'a str, &'a str>, PaneSize);

    /// A scripted host: one step per tick.
    struct Script {
        steps: VecDeque<Step>,
        current: Option<Step>,
    }

    impl Script {
        fn new(steps: Vec<StepInput<'_>>) -> Self {
            let mut steps = steps
                .into_iter()
                .map(|(doc, size)| (doc.map(str::to_string).map_err(str::to_string), size))
                .collect::<VecDeque<_>>();
            let current = steps.pop_front();
            Self { steps, current }
        }
    }

    impl ViewHost for Script {
        fn read(&mut self) -> Result<String> {
            match &self.current.as_ref().expect("a step").0 {
                Ok(doc) => Ok(doc.clone()),
                Err(error) => Err(anyhow::anyhow!(error.clone())),
            }
        }
        fn size(&mut self) -> PaneSize {
            self.current.as_ref().expect("a step").1
        }
        fn clock(&mut self) -> String {
            "12:00:00".to_string()
        }
        fn wait(&mut self) -> bool {
            match self.steps.pop_front() {
                Some(step) => {
                    self.current = Some(step);
                    true
                }
                None => false,
            }
        }
    }

    /// Renders `<width>|<document>`, and refuses a document holding `broken`.
    fn echo(document: &str, width: usize) -> Result<String> {
        if document.contains("broken") {
            anyhow::bail!("the document does not parse");
        }
        Ok(format!("{width}|{document}\n"))
    }

    fn run(script: Script, width: Option<usize>) -> (usize, String) {
        let mut host = script;
        let mut out = Vec::new();
        let frames = watch(&mut host, "plan.md", width, &echo, &mut out).unwrap();
        (frames, String::from_utf8(out).unwrap())
    }

    #[test]
    fn an_unchanged_document_is_drawn_once() {
        let size = Some((40, 10));
        let (frames, out) = run(
            Script::new(vec![
                (Ok("one"), size),
                (Ok("one"), size),
                (Ok("one"), size),
            ]),
            None,
        );
        assert_eq!(frames, 1);
        assert_eq!(out.matches(CURSOR_HOME).count(), 1);
        assert!(out.contains("40|one"), "{out:?}");
    }

    #[test]
    fn a_changed_document_redraws_in_place() {
        let size = Some((40, 10));
        let (frames, out) = run(
            Script::new(vec![(Ok("one"), size), (Ok("two"), size)]),
            None,
        );
        assert_eq!(frames, 2);
        assert!(out.contains("40|two"), "{out:?}");
        assert!(
            out.ends_with(ERASE_BELOW),
            "every frame erases what is below it"
        );
        assert!(
            !out.contains("\x1b[2J"),
            "a redraw never clears the whole screen"
        );
    }

    #[test]
    fn a_resized_terminal_refits_the_same_document() {
        let (frames, out) = run(
            Script::new(vec![
                (Ok("one"), Some((40, 10))),
                (Ok("one"), Some((60, 10))),
            ]),
            None,
        );
        assert_eq!(frames, 2);
        assert!(out.contains("40|one") && out.contains("60|one"), "{out:?}");
    }

    #[test]
    fn an_explicit_width_wins_over_the_terminal() {
        let (_, out) = run(Script::new(vec![(Ok("one"), Some((40, 10)))]), Some(30));
        assert!(out.contains("30|one"), "{out:?}");
    }

    #[test]
    fn a_document_that_stops_parsing_keeps_the_last_good_view() {
        let size = Some((80, 10));
        let (frames, out) = run(
            Script::new(vec![
                (Ok("good"), size),
                (Ok("broken"), size),
                (Err("no such file"), size),
                (Ok("better"), size),
            ]),
            None,
        );
        assert_eq!(frames, 4);
        let last_frames = out.split(CURSOR_HOME).collect::<Vec<_>>();
        assert!(last_frames[2].contains("80|good"), "{out:?}");
        assert!(
            last_frames[2].contains("showing the last good view: the document does not parse"),
            "{out:?}"
        );
        assert!(last_frames[3].contains("80|good"), "{out:?}");
        assert!(last_frames[3].contains("no such file"), "{out:?}");
        assert!(last_frames[4].contains("80|better"), "{out:?}");
        assert!(last_frames[4].contains("Ctrl-C to quit"), "{out:?}");
    }

    #[test]
    fn a_view_taller_than_the_pane_keeps_its_head_and_counts_the_rest() {
        let view = "a\nb\nc\nd\ne\nf\n";
        let lines = screen_lines(view, "status", Some((80, 6)));
        assert_eq!(
            lines,
            vec![
                "a",
                "b",
                "c",
                "… 3 more lines (narrow with --state, --mine or --limit)",
                "status"
            ]
        );
        let all = screen_lines(view, "status", Some((80, 40)));
        assert_eq!(all.len(), 7);
        let unknown = screen_lines(view, "status", None);
        assert_eq!(unknown.len(), 7);
    }

    #[test]
    fn every_line_is_cut_to_the_pane_not_to_the_fitted_width() {
        let lines = screen_lines(
            "a row fitted to twenty\n",
            "a long status line",
            Some((10, 40)),
        );
        assert_eq!(lines, vec!["a row fit…", "a long st…"]);
        let uncut = screen_lines("a row fitted to twenty\n", "a long status line", None);
        assert_eq!(uncut, vec!["a row fitted to twenty", "a long status line"]);
    }

    #[test]
    fn an_explicit_width_narrower_than_the_pane_leaves_the_status_line_whole() {
        let (_, out) = run(Script::new(vec![(Ok("one"), Some((80, 10)))]), Some(30));
        assert!(
            out.contains("plan.md · 12:00:00 · Ctrl-C to quit"),
            "{out:?}"
        );
    }

    #[test]
    fn clip_counts_wide_glyphs_as_two_columns() {
        assert_eq!(clip("plain", 10), "plain");
        assert_eq!(clip("abcdefghij", 6), "abcde…");
        // `🙋` is two columns wide: four of them need eight.
        assert_eq!(clip("🙋🙋🙋🙋", 8), "🙋🙋🙋🙋");
        assert_eq!(clip("🙋🙋🙋🙋", 7), "🙋🙋🙋…");
    }

    #[test]
    fn width_falls_back_and_has_a_floor() {
        assert_eq!(view_width(None, None), FALLBACK_COLUMNS);
        assert_eq!(view_width(None, Some((120, 40))), 120);
        assert_eq!(view_width(Some(10), Some((120, 40))), MIN_COLUMNS);
    }

    #[test]
    fn the_clock_is_the_time_of_day_of_a_timestamp() {
        assert_eq!(clock_of("2026-01-02 03:04:05"), "03:04:05");
        assert_eq!(clock_of("2026-01-02T03:04:05Z"), "03:04:05");
        assert_eq!(clock_of("no time here"), "no time here");
    }

    #[test]
    fn once_prints_plain_text_with_no_control_codes() {
        let mut out = Vec::new();
        print_once("doc", 50, &echo, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "50|doc\n");
    }
}
