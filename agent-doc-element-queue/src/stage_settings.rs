//! Per-stage launch settings on a ` |>` hand-off stage (`#stageagentharness`).
//!
//! A hand-off stage segment may end in bare `agent=<harness>`, `model=<id>`
//! and `effort=<level>` tokens, after its work text and before the row's
//! ` |>` operator and any binary-owned suffix:
//!
//! ```text
//! - #address |> #adversarial agent=codex
//! - #address agent=claude model=opus |>
//!   - #adversarial-pr agent=codex effort=xhigh
//! - #adversarial reviewers=claude+codex
//! ```
//!
//! `reviewers=` is a review roster (`#multiharnessreview`), not the harness
//! that runs the row. `+` joins names because a setting value cannot contain
//! a comma. `agent=` is unchanged and still names one worker.
//!
//! The tokens are stage settings, not work: [`strip_stage_settings`] removes
//! them before work identity and macro argument binding, so toggling one on a
//! row keeps its claim and `#gh-fix agent=codex` never binds `agent=codex` as
//! the macro's trailing word. A token is a setting only when it is a whole
//! whitespace-delimited word, outside any code span, in the run of setting
//! tokens that ends a segment (the authored end of the line, or a ` |>` /
//! ` |>:` hand-off boundary). A quoted or parenthesised literal
//! (`#x("agent=codex")`) is one other word and passes through.
//!
//! The same tokens on any other dispatched queue row are that row's settings
//! (`#agentownagent`): `- #review agent=codex` runs its worker on Codex.
//! Which rows the settings apply to (a ` |>` stage, a top-level row, never a
//! nested sub-prompt or a row inside a folded block) is decided by the queue
//! layer; this module is the text contract alone. An `agent=` word that is
//! not in a trailing run is reported by [`unread_agent_tokens`], so a token
//! that is present but not read is never silent.

use std::ops::Range;

/// The setting keys a stage segment may end with.
pub const STAGE_SETTING_KEYS: [&str; 5] = ["agent", "model", "effort", "keep", "reviewers"];

/// The launch settings a stage segment carries. `None` fields are unset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageSettings {
    /// `agent=<harness>`, verbatim (validation is the queue layer's).
    pub agent: Option<String>,
    /// `model=<id>`.
    pub model: Option<String>,
    /// `effort=<level>`.
    pub effort: Option<String>,
    /// Keep the completed worker view for inspection.
    pub keep: Option<String>,
    /// `reviewers=claude+codex` (`#multiharnessreview`). The raw `+`-joined
    /// value; canonicalization is the queue layer's. Not a launch harness.
    pub reviewers: Option<String>,
}

impl StageSettings {
    /// Whether no setting is present.
    pub fn is_empty(&self) -> bool {
        self.agent.is_none()
            && self.model.is_none()
            && self.effort.is_none()
            && self.keep.is_none()
            && self.reviewers.is_none()
    }

    fn set(&mut self, key: &str, value: &str) {
        let slot = match key {
            "agent" => &mut self.agent,
            "model" => &mut self.model,
            "effort" => &mut self.effort,
            "reviewers" => &mut self.reviewers,
            _ => &mut self.keep,
        };
        *slot = Some(value.to_string());
    }
}

/// `(key, value)` when `word` is one stage-setting token.
fn setting_token(word: &str) -> Option<(&'static str, &str)> {
    let (key, value) = word.split_once('=')?;
    let key = STAGE_SETTING_KEYS
        .into_iter()
        .find(|candidate| *candidate == key)?;
    if key == "keep" && !matches!(value, "0" | "1") {
        return None;
    }
    let mut chars = value.chars();
    let valid = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && chars.all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '-' | '_' | '.' | ':' | '/' | '@' | '+' | '[' | ']')
        });
    valid.then_some((key, value))
}

/// A word that ends a stage segment: the row-final ` |>` operator, or the
/// ` |>: ` join of a nest vector that runs through a hand-off row.
fn is_hand_off_boundary(word: &str) -> bool {
    matches!(word, "|>" | "|>:")
}

/// One run of setting tokens that ends a stage segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSettingRun {
    /// Bytes of the first line to remove with the run: the whitespace before
    /// its first token through its last token.
    pub range: Range<usize>,
    /// The settings the run carries (the rightmost token of a key wins).
    pub settings: StageSettings,
    /// Whether the run ends the line's authored text (the last segment).
    pub last_segment: bool,
}

/// The authored first line of `text`, its whitespace-delimited words, and
/// whether each word is a setting token outside every code span.
struct FirstLineWords<'a> {
    authored: &'a str,
    words: Vec<Range<usize>>,
    settings: Vec<bool>,
}

fn first_line_words(text: &str) -> Option<FirstLineWords<'_>> {
    let first = text.lines().next().unwrap_or("");
    if !first.contains('=') {
        return None;
    }
    let authored = crate::pipe::authored_prefix(first);
    let spans = crate::pipe::code_span_ranges(authored);
    let mut words: Vec<Range<usize>> = Vec::new();
    let mut start: Option<usize> = None;
    for (at, ch) in authored.char_indices() {
        if ch.is_whitespace() {
            if let Some(begin) = start.take() {
                words.push(begin..at);
            }
        } else if start.is_none() {
            start = Some(at);
        }
    }
    if let Some(begin) = start {
        words.push(begin..authored.len());
    }
    let in_code = |range: &Range<usize>| {
        spans
            .iter()
            .any(|span| span.start < range.end && range.start < span.end)
    };
    let settings = words
        .iter()
        .map(|range| !in_code(range) && setting_token(&authored[range.clone()]).is_some())
        .collect();
    Some(FirstLineWords {
        authored,
        words,
        settings,
    })
}

/// Every setting run on `text`'s first line, in source order.
pub fn stage_setting_runs(text: &str) -> Vec<StageSettingRun> {
    let Some(FirstLineWords {
        authored,
        words,
        settings: setting_words,
    }) = first_line_words(text)
    else {
        return Vec::new();
    };
    let is_setting = |index: usize| setting_words[index];
    let mut runs = Vec::new();
    // Each segment end: before a hand-off boundary word, and the line end
    // (read past one row-final `|>`).
    let mut ends: Vec<(usize, bool)> = words
        .iter()
        .enumerate()
        .filter(|(_, word)| is_hand_off_boundary(&authored[(*word).clone()]))
        .map(|(index, _)| (index, false))
        .collect();
    let last_end = match words.last() {
        Some(word) if authored[word.clone()] == *"|>" => words.len() - 1,
        _ => words.len(),
    };
    ends.retain(|(index, _)| *index != last_end);
    ends.push((last_end, true));
    for (end, last_segment) in ends {
        let mut first_setting = end;
        while first_setting > 0 && is_setting(first_setting - 1) {
            first_setting -= 1;
        }
        // A segment is never only settings: its work text comes first.
        if first_setting == end || first_setting == 0 {
            continue;
        }
        if is_hand_off_boundary(&authored[words[first_setting - 1].clone()]) {
            continue;
        }
        let mut settings = StageSettings::default();
        for word in &words[first_setting..end] {
            if let Some((key, value)) = setting_token(&authored[word.clone()]) {
                settings.set(key, value);
            }
        }
        runs.push(StageSettingRun {
            range: words[first_setting - 1].end..words[end - 1].end,
            settings,
            last_segment,
        });
    }
    runs.sort_by_key(|run| run.range.start);
    runs
}

/// The settings that end `row`'s own (last) segment: the stage the row
/// itself runs. A nest vector's earlier stages are not this row's.
pub fn stage_settings(row: &str) -> StageSettings {
    stage_setting_runs(row)
        .into_iter()
        .find(|run| run.last_segment)
        .map(|run| run.settings)
        .unwrap_or_default()
}

/// `#agentownagent`: every `agent=<harness>` word on `row`'s first line that
/// is a setting token outside a code span but sits in no trailing run, so no
/// dispatch reads it (`#review agent=codex now`, `agent=codex` alone). The
/// words are returned verbatim, in source order.
pub fn unread_agent_tokens(row: &str) -> Vec<String> {
    let Some(line) = first_line_words(row) else {
        return Vec::new();
    };
    let runs = stage_setting_runs(row);
    line.words
        .iter()
        .zip(&line.settings)
        .filter(|(range, setting)| {
            **setting
                && line.authored[(*range).clone()].starts_with("agent=")
                && !runs
                    .iter()
                    .any(|run| run.range.start < range.start && range.end <= run.range.end)
        })
        .map(|(range, _)| line.authored[range.clone()].to_string())
        .collect()
}

/// Whether `row`'s first line carries any stage-setting run.
pub fn has_stage_settings(row: &str) -> bool {
    !stage_setting_runs(row).is_empty()
}

/// `text` with every stage-setting run on its first line removed. Later
/// lines are kept. Text without settings is returned unchanged.
pub fn strip_stage_settings(text: &str) -> String {
    let runs = stage_setting_runs(text);
    if runs.is_empty() {
        return text.to_string();
    }
    let mut out = text.to_string();
    for run in runs.into_iter().rev() {
        out.replace_range(run.range, "");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(agent: Option<&str>, model: Option<&str>, effort: Option<&str>) -> StageSettings {
        StageSettings {
            agent: agent.map(str::to_string),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            keep: None,
            reviewers: None,
        }
    }

    #[test]
    fn reviewers_token_is_a_setting_and_not_the_launch_agent() {
        let row = "#adversarial agent=codex reviewers=claude+codex";
        let settings = stage_settings(row);
        assert_eq!(settings.agent.as_deref(), Some("codex"));
        assert_eq!(settings.reviewers.as_deref(), Some("claude+codex"));
        assert_eq!(strip_stage_settings(row), "#adversarial");
        assert_eq!(
            stage_settings("#address |> #adversarial reviewers=grok+opencode"),
            StageSettings {
                reviewers: Some("grok+opencode".to_string()),
                ..StageSettings::default()
            }
        );
    }

    #[test]
    fn trailing_tokens_of_a_stage_row_are_its_settings() {
        assert_eq!(
            stage_settings("#adversarial agent=codex"),
            settings(Some("codex"), None, None)
        );
        assert_eq!(
            stage_settings("#address agent=claude model=opus |>"),
            settings(Some("claude"), Some("opus"), None)
        );
        assert_eq!(
            stage_settings("#adversarial-pr agent=codex effort=xhigh [#q-0123456789ab]"),
            settings(Some("codex"), None, Some("xhigh"))
        );
        assert_eq!(
            stage_settings("~~#adversarial agent=codex~~ — auto-struck: done"),
            settings(Some("codex"), None, None)
        );
        assert_eq!(
            stage_settings("#address model=claude-opus-4-5[1m] |> ⟦effect:2⟧"),
            settings(None, Some("claude-opus-4-5[1m]"), None)
        );
    }

    #[test]
    fn a_nest_vector_reads_only_its_own_stage() {
        let vector = "#address agent=claude |>: #adversarial agent=codex";
        assert_eq!(stage_settings(vector), settings(Some("codex"), None, None));
        assert_eq!(strip_stage_settings(vector), "#address |>: #adversarial");
        let earlier_only = "#address agent=claude |>: #adversarial";
        assert_eq!(stage_settings(earlier_only), StageSettings::default());
        assert_eq!(
            strip_stage_settings(earlier_only),
            "#address |>: #adversarial"
        );
    }

    #[test]
    fn inline_hand_off_segments_each_end_in_their_own_settings() {
        let row = "#address agent=claude |> #adversarial agent=codex model=gpt-5";
        let runs = stage_setting_runs(row);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].settings, settings(Some("claude"), None, None));
        assert!(!runs[0].last_segment);
        assert_eq!(
            runs[1].settings,
            settings(Some("codex"), Some("gpt-5"), None)
        );
        assert_eq!(strip_stage_settings(row), "#address |> #adversarial");
    }

    #[test]
    fn literals_prose_and_code_spans_are_not_settings() {
        for row in [
            "#x(\"agent=codex\")",
            "#gh-fix \"agent=codex\"",
            "run `agent=codex`",
            "agent=codex",
            "set agent=codex now",
            "#review agent=",
            "#review agent==codex",
            "#review provider=codex",
            "#review agent=-codex",
        ] {
            assert!(!has_stage_settings(row), "{row}");
            assert_eq!(strip_stage_settings(row), row, "{row}");
        }
    }

    #[test]
    fn strip_keeps_the_operator_suffixes_and_later_lines() {
        assert_eq!(
            strip_stage_settings("#address agent=codex |> [#q-0123456789ab]\n  - child"),
            "#address |> [#q-0123456789ab]\n  - child"
        );
        assert_eq!(
            strip_stage_settings("#gh-fix https://x/1 agent=codex"),
            "#gh-fix https://x/1"
        );
    }

    /// `#agentownagent`: an `agent=` word a dispatch does not read is
    /// reported; a trailing one, a literal, and a code span are not.
    #[test]
    fn unread_agent_tokens_are_the_ones_outside_a_trailing_run() {
        assert_eq!(
            unread_agent_tokens("#review agent=codex now"),
            vec!["agent=codex".to_string()]
        );
        assert_eq!(
            unread_agent_tokens("agent=codex"),
            vec!["agent=codex".to_string()]
        );
        assert_eq!(
            unread_agent_tokens("#a agent=claude |> #b agent=codex"),
            Vec::<String>::new()
        );
        for row in [
            "#review agent=codex",
            "#review agent=codex model=gpt-5 [#q-0123456789ab]",
            "#review model=opus now",
            "run `agent=codex` now",
            "#x(\"agent=codex\") now",
            "#review agent= now",
            "#review",
        ] {
            assert!(unread_agent_tokens(row).is_empty(), "{row}");
        }
    }

    #[test]
    fn rightmost_token_of_a_key_wins() {
        assert_eq!(
            stage_settings("#review agent=claude agent=codex"),
            settings(Some("codex"), None, None)
        );
    }
}
