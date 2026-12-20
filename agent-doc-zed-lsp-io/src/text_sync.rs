//! Text synchronization between the editor buffer and the bridge replica
//! (`editors/EDITOR-API.md` sections 3.1 and 3.2).
//!
//! - LSP positions are `(line, character)`, where `character` counts UTF-8
//!   bytes or UTF-16 code units, as negotiated through `positionEncoding`.
//!   The replica counts Unicode code points. Every conversion goes through
//!   [`PositionEncoding`].
//! - An incremental `didChange` content change is one bounded splice of the
//!   editor buffer. [`rebase_editor_splice`] carries it onto the replica,
//!   which may already hold a remote delivery the editor has not shown yet,
//!   without diffing the buffer and without deleting that delivery.
//!
//! Lines end at `\n`. A `\r` before it is line content, as the bridge has
//! always treated it.

use serde::Deserialize;
use serde_json::{Value, json};

/// The LSP `PositionEncodingKind` the bridge negotiated with its client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PositionEncoding {
    Utf8,
    /// The LSP default, and the only encoding before `positionEncoding`.
    #[default]
    Utf16,
}

impl PositionEncoding {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "utf-8" => Some(Self::Utf8),
            "utf-16" => Some(Self::Utf16),
            _ => None,
        }
    }

    /// Pick `utf-8` when the client offers it, `utf-16` otherwise (LSP 3.17:
    /// a client that offers nothing supports only `utf-16`).
    pub(crate) fn negotiate(offered: &[String]) -> Self {
        if offered.iter().any(|offer| offer == Self::Utf8.as_str()) {
            Self::Utf8
        } else {
            Self::Utf16
        }
    }

    fn units(self, ch: char) -> u64 {
        match self {
            Self::Utf8 => ch.len_utf8() as u64,
            Self::Utf16 => ch.len_utf16() as u64,
        }
    }
}

/// An LSP `Position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct LspPosition {
    pub line: u64,
    pub character: u64,
}

/// An LSP `Range`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

/// One `TextDocumentContentChangeEvent`: a range splice, or (without a
/// range) the whole buffer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ContentChange {
    #[serde(default)]
    pub range: Option<LspRange>,
    pub text: String,
}

/// A point in a text, as a byte index and a code-point index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextPoint {
    pub byte: usize,
    pub char: usize,
}

/// The text point an LSP position names. A line past the end clamps to the
/// end of the text, and a character past the end of its line clamps to the
/// line end (LSP 3.17). A character inside a multi-unit code point resolves
/// to the start of that code point.
pub(crate) fn text_point_at(
    text: &str,
    encoding: PositionEncoding,
    position: LspPosition,
) -> TextPoint {
    let mut line = 0u64;
    let mut chars = 0usize;
    let mut iter = text.char_indices().peekable();
    while line < position.line {
        match iter.next() {
            Some((_, '\n')) => {
                line += 1;
                chars += 1;
            }
            Some(_) => chars += 1,
            None => {
                return TextPoint {
                    byte: text.len(),
                    char: chars,
                };
            }
        }
    }
    let mut units = 0u64;
    while let Some(&(byte, ch)) = iter.peek() {
        if ch == '\n' {
            return TextPoint { byte, char: chars };
        }
        let width = encoding.units(ch);
        if units + width > position.character {
            return TextPoint { byte, char: chars };
        }
        units += width;
        chars += 1;
        iter.next();
    }
    TextPoint {
        byte: text.len(),
        char: chars,
    }
}

/// The LSP position of a code-point offset.
pub(crate) fn lsp_position_at(text: &str, encoding: PositionEncoding, char_offset: usize) -> Value {
    let mut line = 0u64;
    let mut character = 0u64;
    for ch in text.chars().take(char_offset) {
        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += encoding.units(ch);
        }
    }
    json!({ "line": line, "character": character })
}

/// A splice in code points: delete `delete_len` at `offset`, insert `insert`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextDelta {
    pub offset: u32,
    pub delete_len: u32,
    pub insert: String,
}

impl TextDelta {
    fn start(&self) -> usize {
        self.offset as usize
    }

    fn end(&self) -> usize {
        self.offset as usize + self.delete_len as usize
    }

    fn is_noop(&self) -> bool {
        self.delete_len == 0 && self.insert.is_empty()
    }

    /// `text` with this splice applied; offsets past its end clamp to it.
    pub(crate) fn apply(&self, text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let start = self.start().min(chars.len());
        let end = self.end().clamp(start, chars.len());
        chars[..start]
            .iter()
            .copied()
            .chain(self.insert.chars())
            .chain(chars[end..].iter().copied())
            .collect()
    }
}

fn delta(offset: usize, delete_len: usize, insert: String) -> TextDelta {
    TextDelta {
        offset: offset.min(u32::MAX as usize) as u32,
        delete_len: delete_len.min(u32::MAX as usize) as u32,
        insert,
    }
}

/// An incremental content change applied to the editor buffer it was made
/// against: the bounded splice it is, and the buffer after it.
pub(crate) struct AppliedSplice {
    pub splice: TextDelta,
    pub text: String,
}

/// Apply one range content change to `text`.
pub(crate) fn apply_range_change(
    text: &str,
    encoding: PositionEncoding,
    range: LspRange,
    insert: &str,
) -> AppliedSplice {
    let start = text_point_at(text, encoding, range.start);
    let end = text_point_at(text, encoding, range.end);
    // A reversed range is a client bug; treat it as the empty range at its
    // earlier end rather than deleting backwards.
    let end = if end.byte < start.byte { start } else { end };
    let mut next = String::with_capacity(text.len() - (end.byte - start.byte) + insert.len());
    next.push_str(&text[..start.byte]);
    next.push_str(insert);
    next.push_str(&text[end.byte..]);
    AppliedSplice {
        splice: delta(start.char, end.char - start.char, insert.to_string()),
        text: next,
    }
}

/// Project one full-sync LSP observation into the smallest contiguous
/// code-point edit. This is the full-sync fallback for a client that cannot
/// send incremental changes, and the locator of the one span a pending
/// delivery changed.
pub(crate) fn minimal_text_delta(before: &str, after: &str) -> Option<TextDelta> {
    if before == after {
        return None;
    }
    let before_chars: Vec<char> = before.chars().collect();
    let after_chars: Vec<char> = after.chars().collect();
    let mut prefix = 0usize;
    while prefix < before_chars.len()
        && prefix < after_chars.len()
        && before_chars[prefix] == after_chars[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while prefix + suffix < before_chars.len()
        && prefix + suffix < after_chars.len()
        && before_chars[before_chars.len() - 1 - suffix]
            == after_chars[after_chars.len() - 1 - suffix]
    {
        suffix += 1;
    }
    Some(delta(
        prefix,
        before_chars.len() - prefix - suffix,
        after_chars[prefix..after_chars.len() - suffix]
            .iter()
            .collect(),
    ))
}

/// Carry an editor splice, made against the editor buffer, onto the
/// replica, which holds `pending` on top of that buffer: a remote delivery
/// whose `workspace/applyEdit` the editor has not shown yet.
///
/// Returns replica splices to apply in order. Without a pending delivery the
/// splice is unchanged. A splice wholly before or after the pending span is
/// shifted. A splice that overlaps it keeps the delivery: only the parts of
/// the deletion outside the span are deleted, and the insertion lands before
/// the span when the splice starts before it, otherwise after the delivered
/// text.
pub(crate) fn rebase_editor_splice(
    pending: Option<&TextDelta>,
    splice: &TextDelta,
) -> Vec<TextDelta> {
    let Some(pending) = pending.filter(|pending| !pending.is_noop()) else {
        return vec![splice.clone()];
    };
    let (ps, pe) = (pending.start(), pending.end());
    let delivered = pending.insert.chars().count();
    // Replica offset of a buffer offset at or after the pending span.
    let after = |offset: usize| offset + delivered - (pe - ps);
    let (ls, le) = (splice.start(), splice.end());
    if le <= ps {
        return vec![splice.clone()];
    }
    if ls >= pe {
        return vec![delta(after(ls), le - ls, splice.insert.clone())];
    }
    let mut splices = Vec::with_capacity(2);
    if le > pe {
        splices.push(delta(after(pe), le - pe, String::new()));
    }
    let local = if ls < ps {
        delta(ls, ps - ls, splice.insert.clone())
    } else {
        delta(ps + delivered, 0, splice.insert.clone())
    };
    if !local.is_noop() {
        splices.push(local);
    }
    splices
}

/// One content change of a `didChange` batch, applied to the buffer it was
/// made against: a bounded splice, or (full sync) the whole buffer.
pub(crate) enum BufferStep {
    Splice(AppliedSplice),
    Whole(String),
}

impl BufferStep {
    /// The buffer after this change.
    pub(crate) fn text(&self) -> &str {
        match self {
            Self::Splice(applied) => &applied.text,
            Self::Whole(text) => text,
        }
    }
}

/// What a run of content changes of one `didChange` is to the replica
/// (`editors/EDITOR-API.md` section 3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChangeRole {
    /// `changes` consecutive content changes whose result is the text the
    /// replica holds, or the expected text of the in-flight
    /// `workspace/applyEdit`: the echo of a delivery, however the client
    /// split it, which publishes nothing.
    Echo { changes: usize },
    /// One operator content change, carried over the delivery the editor
    /// does not show yet: the replica splices to apply, in order. Empty for a
    /// full-sync change that changed nothing.
    Operator { replica_splices: Vec<TextDelta> },
}

/// The length and hash of a text, so that comparing every later content
/// change with the replica stays cheap for a long batch.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TextPrint(usize, u64);

impl TextPrint {
    fn of(text: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        Self(text.len(), hasher.finish())
    }
}

/// Classify the content changes of one `didChange` against the buffer the
/// bridge last saw (`shadow`), the replica's text, and the expected text of
/// the in-flight `workspace/applyEdit`, if any.
///
/// An echo is judged by result, not per content change: from each point of
/// the batch, the latest later change whose buffer shows the replica (or the
/// expected text) ends an echo, and every change up to it is part of that
/// echo. A client that reports one applied edit in several changes, or that
/// overshoots and trims it, therefore publishes nothing, and its
/// intermediate buffers are never read as operator input. Every other change
/// is an operator edit, kept as its own bounded splice; one before the echo
/// moves the text the echo must show, which the simulated replica tracks.
pub(crate) fn classify_did_change(
    shadow: &str,
    replica: &str,
    expected: Option<&str>,
    steps: &[BufferStep],
) -> Vec<ChangeRole> {
    let prints: Vec<TextPrint> = steps
        .iter()
        .map(|step| TextPrint::of(step.text()))
        .collect();
    let expected = expected.map(|text| (TextPrint::of(text), text));
    let mut shadow = shadow;
    let mut replica = replica.to_string();
    let mut roles = Vec::new();
    let mut index = 0;
    while index < steps.len() {
        let replica_print = TextPrint::of(&replica);
        let shows = |at: usize| {
            let text = steps[at].text();
            (prints[at] == replica_print && text == replica)
                || expected.is_some_and(|(print, expected)| prints[at] == print && text == expected)
        };
        if let Some(last) = (index..steps.len()).rev().find(|&at| shows(at)) {
            roles.push(ChangeRole::Echo {
                changes: last + 1 - index,
            });
            shadow = steps[last].text();
            index = last + 1;
            continue;
        }
        let step = &steps[index];
        let splice = match step {
            BufferStep::Splice(applied) => Some(applied.splice.clone()),
            // Full sync: the buffer diff is the client's only evidence of
            // what changed.
            BufferStep::Whole(next) => minimal_text_delta(shadow, next),
        };
        let replica_splices = splice.map_or_else(Vec::new, |splice| {
            // The replica may hold a delivery the editor has not shown;
            // carry the splice over it instead of overwriting it.
            let pending = minimal_text_delta(shadow, &replica);
            rebase_editor_splice(pending.as_ref(), &splice)
        });
        for splice in &replica_splices {
            replica = splice.apply(&replica);
        }
        roles.push(ChangeRole::Operator { replica_splices });
        shadow = step.text();
        index += 1;
    }
    roles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(line: u64, character: u64) -> LspPosition {
        LspPosition { line, character }
    }

    fn range(start: (u64, u64), end: (u64, u64)) -> LspRange {
        LspRange {
            start: position(start.0, start.1),
            end: position(end.0, end.1),
        }
    }

    #[test]
    fn negotiation_prefers_utf8_and_falls_back_to_utf16() {
        let offer = |values: &[&str]| {
            values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            PositionEncoding::negotiate(&offer(&["utf-16", "utf-8"])),
            PositionEncoding::Utf8
        );
        assert_eq!(
            PositionEncoding::negotiate(&offer(&["utf-32", "utf-16"])),
            PositionEncoding::Utf16
        );
        assert_eq!(PositionEncoding::negotiate(&[]), PositionEncoding::Utf16);
    }

    #[test]
    fn positions_count_the_negotiated_units() {
        let text = "first\nä😀x\nlast";
        // `x` is after `ä` (2 bytes, 1 unit) and `😀` (4 bytes, 2 units).
        let x = "first\nä😀".chars().count();
        assert_eq!(
            lsp_position_at(text, PositionEncoding::Utf8, x),
            json!({ "line": 1, "character": 6 })
        );
        assert_eq!(
            lsp_position_at(text, PositionEncoding::Utf16, x),
            json!({ "line": 1, "character": 3 })
        );
        for (encoding, character) in [(PositionEncoding::Utf8, 6), (PositionEncoding::Utf16, 3)] {
            let point = text_point_at(text, encoding, position(1, character));
            assert_eq!(point.char, x);
            assert_eq!(&text[point.byte..point.byte + 1], "x");
        }
    }

    #[test]
    fn out_of_range_positions_clamp() {
        let text = "ab\ncd";
        let end_of_first = text_point_at(text, PositionEncoding::Utf16, position(0, 99));
        assert_eq!(end_of_first, TextPoint { byte: 2, char: 2 });
        let past_end = text_point_at(text, PositionEncoding::Utf16, position(9, 0));
        assert_eq!(past_end, TextPoint { byte: 5, char: 5 });
        // Inside a surrogate pair: the start of the code point.
        let inside = text_point_at("😀z", PositionEncoding::Utf16, position(0, 1));
        assert_eq!(inside, TextPoint { byte: 0, char: 0 });
    }

    #[test]
    fn a_range_change_is_one_bounded_splice() {
        let text = "line one\nline two\n";
        let applied = apply_range_change(text, PositionEncoding::Utf16, range((1, 5), (1, 8)), "2");
        assert_eq!(applied.text, "line one\nline 2\n");
        assert_eq!(
            applied.splice,
            TextDelta {
                offset: 14,
                delete_len: 3,
                insert: "2".into()
            }
        );
        assert_eq!(applied.splice.apply(text), applied.text);
    }

    #[test]
    fn a_utf8_range_change_lands_after_multibyte_text() {
        let text = "日本\n";
        let applied = apply_range_change(text, PositionEncoding::Utf8, range((0, 6), (0, 6)), "語");
        assert_eq!(applied.text, "日本語\n");
        assert_eq!(applied.splice.offset, 2);
    }

    /// Every rebased result keeps the pending delivery's text and the
    /// operator's insertion, and equals applying both when they are disjoint.
    #[test]
    fn rebased_splices_keep_the_pending_delivery() {
        let buffer = "0123456789";
        let pending = TextDelta {
            offset: 4,
            delete_len: 2,
            insert: "AB C".into(),
        };
        let replica = pending.apply(buffer);
        assert_eq!(replica, "0123AB C6789");
        let apply = |splices: Vec<TextDelta>| {
            splices
                .iter()
                .fold(replica.clone(), |text, splice| splice.apply(&text))
        };
        // Before, touching the span start.
        let before = TextDelta {
            offset: 1,
            delete_len: 3,
            insert: "x".into(),
        };
        assert_eq!(
            apply(rebase_editor_splice(Some(&pending), &before)),
            "0xAB C6789"
        );
        // After, touching the span end.
        let after = TextDelta {
            offset: 6,
            delete_len: 2,
            insert: "y".into(),
        };
        assert_eq!(
            apply(rebase_editor_splice(Some(&pending), &after)),
            "0123AB Cy89"
        );
        // Covering the whole span: both outer parts go, the delivery stays.
        let covering = TextDelta {
            offset: 2,
            delete_len: 6,
            insert: "z".into(),
        };
        assert_eq!(
            apply(rebase_editor_splice(Some(&pending), &covering)),
            "01zAB C89"
        );
        // Starting inside the span: the insertion follows the delivery.
        let inside = TextDelta {
            offset: 5,
            delete_len: 3,
            insert: "w".into(),
        };
        assert_eq!(
            apply(rebase_editor_splice(Some(&pending), &inside)),
            "0123AB Cw89"
        );
        // No pending delivery: unchanged.
        assert_eq!(rebase_editor_splice(None, &inside), vec![inside.clone()]);
    }

    #[test]
    fn a_splice_across_a_pending_insertion_keeps_it() {
        let buffer = "abcdef";
        let pending = TextDelta {
            offset: 3,
            delete_len: 0,
            insert: "REMOTE".into(),
        };
        let replica = pending.apply(buffer);
        let splice = TextDelta {
            offset: 2,
            delete_len: 2,
            insert: "-".into(),
        };
        let result = rebase_editor_splice(Some(&pending), &splice)
            .iter()
            .fold(replica, |text, splice| splice.apply(&text));
        assert_eq!(result, "ab-REMOTEef");
        // A pure insertion at the delivery point lands before it.
        let at = TextDelta {
            offset: 3,
            delete_len: 0,
            insert: "!".into(),
        };
        let result = rebase_editor_splice(Some(&pending), &at)
            .iter()
            .fold(pending.apply(buffer), |text, splice| splice.apply(&text));
        assert_eq!(result, "abc!REMOTEdef");
    }

    /// Code-point splices `(offset, delete_len, insert)`, each made against
    /// the buffer the one before it left, as the steps of one `didChange`.
    fn steps(mut text: String, splices: &[(u32, u32, &str)]) -> Vec<BufferStep> {
        splices
            .iter()
            .map(|&(offset, delete_len, insert)| {
                let splice = TextDelta {
                    offset,
                    delete_len,
                    insert: insert.into(),
                };
                text = splice.apply(&text);
                BufferStep::Splice(AppliedSplice {
                    splice,
                    text: text.clone(),
                })
            })
            .collect()
    }

    fn operator(offset: u32, delete_len: u32, insert: &str) -> ChangeRole {
        ChangeRole::Operator {
            replica_splices: vec![TextDelta {
                offset,
                delete_len,
                insert: insert.into(),
            }],
        }
    }

    #[test]
    fn an_echo_split_across_changes_is_one_echo() {
        let shadow = "a\n";
        let replica = "a\nagent\n";
        let split = steps(shadow.into(), &[(2, 0, "ag"), (4, 0, "ent\n")]);
        assert_eq!(
            classify_did_change(shadow, replica, Some(replica), &split),
            vec![ChangeRole::Echo { changes: 2 }]
        );
        // Overshoot by a newline, then trim it.
        let trimmed = steps(shadow.into(), &[(2, 0, "agent\n\n"), (8, 1, "")]);
        assert_eq!(
            classify_did_change(shadow, replica, Some(replica), &trimmed),
            vec![ChangeRole::Echo { changes: 2 }]
        );
        // The replica moved on since the delivery: the expected text still
        // names the echo.
        assert_eq!(
            classify_did_change(shadow, "a\nagent\nmore\n", Some(replica), &split),
            vec![ChangeRole::Echo { changes: 2 }]
        );
    }

    #[test]
    fn operator_changes_around_a_split_echo_stay_bounded_splices() {
        let shadow = "alpha\n";
        let replica = "alpha\nagent\n";
        // Typed before the echo: the echo then shows the replica with the
        // operator's change on it.
        let before = steps(shadow.into(), &[(5, 0, "X"), (7, 0, "ag"), (9, 0, "ent\n")]);
        assert_eq!(
            classify_did_change(shadow, replica, Some(replica), &before),
            vec![operator(5, 0, "X"), ChangeRole::Echo { changes: 2 }]
        );
        // Typed after the echo, against the delivered text.
        let after = steps(shadow.into(), &[(6, 0, "ag"), (8, 0, "ent\n"), (5, 0, "Y")]);
        assert_eq!(
            classify_did_change(shadow, replica, Some(replica), &after),
            vec![ChangeRole::Echo { changes: 2 }, operator(5, 0, "Y")]
        );
    }

    #[test]
    fn operator_changes_without_an_echo_rebase_over_the_delivery() {
        // The editor has not shown the delivery: each change is carried over
        // it, in order.
        let shadow = "ab\n";
        let replica = "aREMOTEb\n";
        let typed = steps(shadow.into(), &[(0, 0, "x"), (4, 0, "y")]);
        assert_eq!(
            classify_did_change(shadow, replica, Some(replica), &typed),
            vec![operator(0, 0, "x"), operator(10, 0, "y")]
        );
        // Typing that leaves the buffer where it was publishes nothing.
        let undone = steps(shadow.into(), &[(1, 0, "x"), (1, 1, "")]);
        assert_eq!(
            classify_did_change(shadow, shadow, None, &undone),
            vec![ChangeRole::Echo { changes: 2 }]
        );
        // Full sync: the smallest delta against the buffer last seen.
        let whole = [BufferStep::Whole("abc\n".into())];
        assert_eq!(
            classify_did_change(shadow, shadow, None, &whole),
            vec![operator(2, 0, "c")]
        );
    }

    #[test]
    fn minimal_delta_is_none_for_equal_text() {
        assert_eq!(minimal_text_delta("same\n", "same\n"), None);
    }
}
