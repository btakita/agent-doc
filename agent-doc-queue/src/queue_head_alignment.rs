//! Edit alignment between two snapshots of a queue's heads (`#claimfollowedit`).
//!
//! One rule decides which line of a newer queue "is" a line of an older one,
//! shared by mid-turn steering (which reports `previous` -> `verbatim` edits)
//! and the queue-claim ledger (whose claims follow those same edits). Before
//! this was shared, steering forwarded an in-place edit of a claimed line to
//! its owner while the ledger, keyed by the line's text, dropped the claim and
//! re-offered the edited line as new dispatch work (GH #272 line, 2026-10-15).
//!
//! Pairing runs in two passes:
//!
//! 1. **Identity.** Myers over the heads' work identities
//!    ([`queue_head_identity`]) aligns the untouched run; a head whose identity
//!    survives outside that run (a moved line) still pairs with itself.
//! 2. **Edit.** Inside each Myers replace hunk, the lines left without an
//!    identity partner pair by text similarity ([`pair_replaced_lines`]): one
//!    contains the other, or their character-diff ratio is at least
//!    [`EDIT_SIMILARITY_THRESHOLD`]. Two rows that carry *different* tracked
//!    ids never pair, and a row that gains or loses its id pairs only by
//!    containment. URLs count as one character each in that ratio, so a
//!    shared forge prefix is not evidence of an edit.
//!
//! Anything else is a replacement, not an edit (`#krwr`): an old row with no
//! partner is a deletion and a new row with no partner is new work, even when
//! the new row sits in the old row's slot of an equal-count hunk. Position is
//! not identity. A claimed row replaced this way ends its claim through the
//! deletion path (`cancel_claimed`); the new row is unclaimed. A line deleted
//! in one hunk and a line added in another never pair either, so a consumed
//! head followed by an operator addition elsewhere is a delete plus an add.

use agent_doc_element_queue::{
    queue_head_identity, queue_prompt_stable_id, strip_generated_queue_prompt_id_annotation,
};

use crate::document_queue::strip_queue_effect_annotation;

/// Normalize a queue head for comparison: progress, pin and priority markers
/// are cosmetic and never read as an operator edit.
pub fn normalize_queue_head_text(text: &str) -> String {
    // `#pipeprompt`: a statement's stage glyphs are binary bookkeeping.
    let text = agent_doc_element_queue::pipe::strip_stage_glyphs(text);
    agent_doc_document::queue_projection::strip_priority_markers(
        &agent_doc_document::queue_projection::strip_in_progress_marker(&text),
    )
    .replace("\r\n", "\n")
    .trim()
    .to_string()
}

/// Authored work identity plus a generated `[#q-…]`, with `⟦effect:N⟧` removed.
///
/// Effect copies stay distinct because a present q-id is part of the key.
/// A row that has not yet been admitted a q-id shares the authored id with
/// the decorated successor only through [`pair_replaced_lines`], so one bare
/// `#address` is not an identity match for every effect sibling.
fn authored_alignment(norm: &str) -> (agent_doc_element_queue::QueueItemIdentity, Option<String>) {
    let without_effect = strip_queue_effect_annotation(norm);
    let qid = queue_prompt_stable_id(without_effect.trim()).filter(|id| id.starts_with("q-"));
    let authored = strip_generated_queue_prompt_id_annotation(&without_effect);
    (queue_head_identity(authored.trim()), qid)
}

/// The comparable work-identity key of a normalized head.
///
/// A generated `[#q-…]` on an id-backed row (`#address [#q-…]`) keys as that
/// authored id plus the occurrence id, so two preset siblings stay distinct
/// while a later snapshot of the same occurrence still matches. Effect-only
/// copies keep today's free-text key, which already includes `⟦effect:N⟧`.
fn identity_keys_intersect(old_keys: &[String], new_keys: &[String]) -> bool {
    let (small, large) = if old_keys.len() <= new_keys.len() {
        (old_keys, new_keys)
    } else {
        (new_keys, old_keys)
    };
    let small: std::collections::HashSet<&str> = small.iter().map(String::as_str).collect();
    large.iter().any(|key| small.contains(key.as_str()))
}

fn identity_key(norm: &str) -> String {
    let (authored, qid) = authored_alignment(norm);
    match qid {
        Some(qid) if authored.is_id_backed() => format!("{authored:?}\n{qid}"),
        _ => format!("{:?}", queue_head_identity(norm)),
    }
}

/// How the heads of a newer queue snapshot pair with an older one.
#[derive(Debug, Clone)]
pub struct QueueHeadPairing {
    /// Per new head: the old head it continues, and whether the pair is an
    /// edit (replace-hunk paired) rather than an identity match.
    pub pair_of_new: Vec<Option<(usize, bool)>>,
    /// Per old head: whether some new head continues it.
    pub old_paired: Vec<bool>,
    /// The Myers ops over the identity keys, in order, for callers that emit
    /// the alignment as events.
    pub ops: Vec<similar::DiffOp>,
}

impl QueueHeadPairing {
    /// The new head that continues old head `old`, if any.
    pub fn new_index_of(&self, old: usize) -> Option<usize> {
        self.pair_of_new
            .iter()
            .position(|pair| matches!(pair, Some((o, _)) if *o == old))
    }
}

/// Pair the heads of `new` with the heads of `old` (both normalized with
/// [`normalize_queue_head_text`]).
pub fn pair_queue_heads(old: &[String], new: &[String]) -> QueueHeadPairing {
    let old_keys: Vec<String> = old.iter().map(|norm| identity_key(norm)).collect();
    let new_keys: Vec<String> = new.iter().map(|norm| identity_key(norm)).collect();
    // Identity keys are the document-model row ids. When the two snapshots
    // share none, Myers would walk the whole queue to prove there is no equal
    // run. That proof is the empty intersection.
    let ops = if old_keys.is_empty() && new_keys.is_empty() {
        Vec::new()
    } else if !identity_keys_intersect(&old_keys, &new_keys) {
        vec![similar::DiffOp::Replace {
            old_index: 0,
            old_len: old_keys.len(),
            new_index: 0,
            new_len: new_keys.len(),
        }]
    } else {
        similar::capture_diff_slices(similar::Algorithm::Myers, &old_keys, &new_keys)
    };
    let mut pair_of_new: Vec<Option<(usize, bool)>> = vec![None; new.len()];
    let mut old_paired = vec![false; old.len()];
    for op in &ops {
        if let similar::DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = *op
        {
            for offset in 0..len {
                pair_of_new[new_index + offset] = Some((old_index + offset, false));
                old_paired[old_index + offset] = true;
            }
        }
    }
    let mut unpaired_by_key: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    for (index, key) in old_keys.iter().enumerate() {
        if !old_paired[index] {
            unpaired_by_key.entry(key.as_str()).or_default().push(index);
        }
    }
    for n in 0..new.len() {
        if pair_of_new[n].is_some() {
            continue;
        }
        let Some(indices) = unpaired_by_key.get(new_keys[n].as_str()) else {
            continue;
        };
        // Indices were pushed in order, so the first still-unpaired one is the
        // same row the linear scan would have taken.
        if let Some(o) = indices.iter().copied().find(|&o| !old_paired[o]) {
            pair_of_new[n] = Some((o, false));
            old_paired[o] = true;
        }
    }
    for op in &ops {
        let similar::DiffOp::Replace {
            old_index,
            old_len,
            new_index,
            new_len,
        } = *op
        else {
            continue;
        };
        let olds: Vec<usize> = (old_index..old_index + old_len)
            .filter(|&o| !old_paired[o])
            .collect();
        let news: Vec<usize> = (new_index..new_index + new_len)
            .filter(|&n| pair_of_new[n].is_none())
            .collect();
        let old_texts: Vec<String> = olds.iter().map(|&o| old[o].clone()).collect();
        let new_texts: Vec<String> = news.iter().map(|&n| new[n].clone()).collect();
        for (po, pn) in pair_replaced_lines(&old_texts, &new_texts) {
            pair_of_new[news[pn]] = Some((olds[po], true));
            old_paired[olds[po]] = true;
        }
    }
    QueueHeadPairing {
        pair_of_new,
        old_paired,
        ops,
    }
}

/// Minimum character-diff ratio at which two id-less rows of one replace hunk
/// read as one row's text edit rather than a delete plus an add.
pub const EDIT_SIMILARITY_THRESHOLD: f32 = 0.5;

/// Largest row a clause-level character ratio may see.
///
/// Containment already pairs a long row with the shorter row it still holds.
/// Past this, the rewrite is a replacement (`#krwr`), and `similar`'s
/// character Myers is quadratic in the row. A controller maintenance tick
/// stayed inside that diff for the whole sample (`#idedeferredspin`).
const MAX_CLAUSE_RATIO_BYTES: usize = 2048;

struct PreparedRow<'a> {
    text: &'a str,
    id_backed: bool,
    authored: agent_doc_element_queue::QueueItemIdentity,
    qid: Option<String>,
}

fn prepare_replaced_row(text: &str) -> PreparedRow<'_> {
    let (authored, qid) = authored_alignment(text);
    PreparedRow {
        text,
        id_backed: queue_head_identity(text).is_id_backed(),
        authored,
        qid,
    }
}

/// Pair a replaced block as row edits: `(old_offset, new_offset)`.
///
/// Two rows pair when one's text contains the other's (an annotation, a
/// trailing note) or their character-diff ratio is at least
/// [`EDIT_SIMILARITY_THRESHOLD`] (a typo fix, a reworded clause). The most
/// similar pairs win, one-to-one. Two rows that both carry a tracked id never
/// pair here: equal ids already paired by identity, so their ids differ and
/// they name different work. A row that gains or loses its tracked id pairs
/// only by containment (`[#a]` -> `[#a]: note`, `fix x` -> `do [#x] fix x`):
/// a character ratio between prose and an id slug is noise. The ratio
/// compares the rows with each URL collapsed to one character
/// (`#steerpairurl`): a long shared forge prefix is not an edit, while an
/// in-place URL edit inside otherwise unchanged text still is.
///
/// There is no positional fallback (`#krwr`). Every row left unpaired is a
/// deletion (old) or new work (new), even in an equal-count hunk where a new
/// row took a deleted row's slot. Deleting a claimed row while adding a
/// different one in its place therefore cancels the claim instead of handing
/// it to the new row as an edit; only a text edit of the same row, or the
/// same tracked id with rewritten prose, steers the owner.
pub fn pair_replaced_lines(old: &[String], new: &[String]) -> Vec<(usize, usize)> {
    let old_rows: Vec<PreparedRow<'_>> =
        old.iter().map(|text| prepare_replaced_row(text)).collect();
    let new_rows: Vec<PreparedRow<'_>> =
        new.iter().map(|text| prepare_replaced_row(text)).collect();
    let mut scored: Vec<(f32, usize, usize)> = Vec::new();
    // Both rows carry a tracked id: pair only the `#address` / `#address [#q-…]`
    // annotation, and only inside that authored id. Different ids name
    // different work and already failed the identity pass, so they are not a
    // cartesian product over the queue.
    let mut new_by_authored: std::collections::HashMap<
        agent_doc_element_queue::QueueItemIdentity,
        Vec<usize>,
    > = std::collections::HashMap::new();
    for (index, row) in new_rows.iter().enumerate() {
        if row.id_backed {
            new_by_authored
                .entry(row.authored.clone())
                .or_default()
                .push(index);
        }
    }
    for (o, old_row) in old_rows.iter().enumerate() {
        if !old_row.id_backed {
            continue;
        }
        let Some(candidates) = new_by_authored.get(&old_row.authored) else {
            continue;
        };
        for &n in candidates {
            let new_row = &new_rows[n];
            if !new_row.id_backed {
                continue;
            }
            let q_compatible =
                old_row.qid == new_row.qid || old_row.qid.is_none() || new_row.qid.is_none();
            if old_row.authored.is_id_backed() && q_compatible {
                scored.push((0.99, o, n));
            }
        }
    }
    let old_open: Vec<usize> = old_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.id_backed)
        .map(|(index, _)| index)
        .collect();
    let new_open: Vec<usize> = new_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.id_backed)
        .map(|(index, _)| index)
        .collect();
    let old_id: Vec<usize> = old_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.id_backed)
        .map(|(index, _)| index)
        .collect();
    let new_id: Vec<usize> = new_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.id_backed)
        .map(|(index, _)| index)
        .collect();
    let open_product = old_open.len().saturating_mul(new_open.len())
        + old_id.len().saturating_mul(new_open.len())
        + old_open.len().saturating_mul(new_id.len());
    let mut consider = |o: usize, n: usize| {
        let old_row = &old_rows[o];
        let new_row = &new_rows[n];
        if open_product > 4_096 && !open_rows_share_identity(old_row.text, new_row.text) {
            return;
        }
        let id_backed = [old_row.id_backed, new_row.id_backed];
        let contains = new_row.text.contains(old_row.text) || old_row.text.contains(new_row.text);
        let score = if contains {
            1.0
        } else if id_backed.contains(&true) {
            // A character ratio between prose and an id slug measures
            // nothing (`release + publish` vs `do [#ridernavp6republish]`
            // scores above the threshold).
            return;
        } else if open_product > 4_096
            || old_row.text.len() > MAX_CLAUSE_RATIO_BYTES
            || new_row.text.len() > MAX_CLAUSE_RATIO_BYTES
        {
            // A wide replace hunk is row identity, not a character diff of
            // every free-text pair. Shared wording (`### 🙋`, a forge host)
            // is not an edit. A multi-kilobyte row is the same replacement
            // (`#krwr`, `#idedeferredspin`): character Myers is quadratic in
            // the row and in the hunk.
            return;
        } else {
            // `#steerpairurl`: the forge URL prefix carried most of the
            // ratio, so a removed `#gh-fix .../issues/481` scored 0.65
            // against the unchanged `.../pull/483: #rebase | #adversarial-pr`.
            let (old_masked, new_masked) = (mask_urls(old_row.text), mask_urls(new_row.text));
            similar::TextDiff::from_chars(old_masked.as_str(), new_masked.as_str()).ratio()
        };
        if score >= EDIT_SIMILARITY_THRESHOLD {
            scored.push((score, o, n));
        }
    };
    for &o in &old_id {
        for &n in &new_open {
            consider(o, n);
        }
    }
    for &o in &old_open {
        for &n in &new_id {
            consider(o, n);
        }
        for &n in &new_open {
            consider(o, n);
        }
    }
    // A bare `#address` contained by two decorated siblings is not either of
    // them. Containment scores 1.0 and the q-id annotation scores 0.99; drop
    // both when one old row has more than one such candidate.
    let mut exact_counts = std::collections::HashMap::<usize, usize>::new();
    for (score, old_index, _) in &scored {
        if *score == 0.99 || *score == 1.0 {
            *exact_counts.entry(*old_index).or_insert(0) += 1;
        }
    }
    scored.retain(|(score, old_index, _)| {
        (*score != 0.99 && *score != 1.0) || exact_counts.get(old_index).copied().unwrap_or(0) == 1
    });
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (_, o, n) in scored {
        if !pairs.iter().any(|(po, pn)| *po == o || *pn == n) {
            pairs.push((o, n));
        }
    }
    pairs
}

/// A large free-text replace hunk only char-diffs rows that can be one edit.
///
/// Containment of a row of at least 8 characters requires the longer row to
/// hold the shorter row's first 8 characters. Shorter rows stay on the exact
/// comparison. Tracked ids never reach this check.
fn open_rows_share_identity(left: &str, right: &str) -> bool {
    fn prefix(text: &str, chars: usize) -> &str {
        match text.char_indices().nth(chars) {
            Some((index, _)) => &text[..index],
            None => text,
        }
    }
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    if short.len() < 8 {
        return true;
    }
    long.contains(prefix(short, 8))
}

/// `text` with each `http://` or `https://` URL collapsed to one placeholder
/// character, so URLs weigh one character in a similarity ratio.
fn mask_urls(text: &str) -> String {
    const URL_PLACEHOLDER: char = '\u{1}';
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        masked.push_str(&rest[..at]);
        masked.push(URL_PLACEHOLDER);
        let url = &rest[at..];
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | ']' | '"' | '\'' | '`'))
            .unwrap_or(url.len());
        rest = &url[end..];
    }
    masked.push_str(rest);
    masked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heads(lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .map(|line| normalize_queue_head_text(line))
            .collect()
    }

    #[test]
    fn an_in_place_url_edit_pairs_as_an_edit() {
        let old = heads(&[
            "#gh-fix https://github.com/btakita/agent-doc/issues/271",
            "#gh-fix https://github.com/btakita/agent-foc/issues/272",
            "release + publish",
        ]);
        let new = heads(&[
            "#gh-fix https://github.com/btakita/agent-doc/issues/271",
            "#gh-fix https://github.com/btakita/agent-doc/issues/272",
            "release + publish",
        ]);
        let pairing = pair_queue_heads(&old, &new);
        assert_eq!(pairing.pair_of_new[1], Some((1, true)));
        assert_eq!(pairing.new_index_of(1), Some(1));
        assert_eq!(pairing.new_index_of(0), Some(0));
        assert_eq!(pairing.new_index_of(2), Some(2));
    }

    #[test]
    fn markers_do_not_break_identity_pairing() {
        let old = heads(&["do [#a]", "#gh-fix https://x.test/issues/1"]);
        let new = heads(&["🚧 do [#a]", "🚧 #gh-fix https://x.test/issues/1"]);
        let pairing = pair_queue_heads(&old, &new);
        assert_eq!(
            pairing.pair_of_new,
            vec![Some((0, false)), Some((1, false))]
        );
    }

    /// `#krwr`: a different row in a deleted row's slot is a delete plus an
    /// add, never an edit, whether the ids or the prose differ.
    #[test]
    fn a_same_slot_replacement_is_a_delete_plus_an_add() {
        let pairing = pair_queue_heads(&heads(&["do [#a]"]), &heads(&["do [#b]"]));
        assert_eq!(pairing.pair_of_new, vec![None], "a different tracked id");
        assert_eq!(pairing.old_paired, vec![false]);

        let pairing = pair_queue_heads(
            &heads(&["rewrite the deployment guide"]),
            &heads(&["replace this with a wholly different request"]),
        );
        assert_eq!(pairing.pair_of_new, vec![None], "unrelated prose");
        assert_eq!(pairing.old_paired, vec![false]);

        let pairing = pair_queue_heads(
            &heads(&["current task", "do [#a]", "later work"]),
            &heads(&[
                "current task",
                "#gh-fix https://x.test/issues/380",
                "later work",
            ]),
        );
        assert_eq!(pairing.pair_of_new[1], None, "an id row replaced by prose");
        assert_eq!(pairing.new_index_of(1), None);
        assert_eq!(pairing.new_index_of(0), Some(0));
        assert_eq!(pairing.new_index_of(2), Some(2));
    }

    /// `#krwr`: the edits that still continue their row.
    #[test]
    fn same_row_edits_still_pair() {
        // Same tracked id, prose rewritten: identity.
        let pairing = pair_queue_heads(
            &heads(&["do [#a]"]),
            &heads(&["do [#a]: actually rewrite it as a migration instead"]),
        );
        assert_eq!(pairing.pair_of_new, vec![Some((0, false))]);

        // A free-text typo fix or reworded clause: similarity.
        let pairing = pair_queue_heads(
            &heads(&["fix the login redirect bug"]),
            &heads(&["fix the login redirect loop bug on Safari"]),
        );
        assert_eq!(pairing.pair_of_new, vec![Some((0, true))]);

        // A row that gains an annotation and so loses its tracked id.
        let pairing = pair_queue_heads(
            &heads(&["[#a]"]),
            &heads(&["[#a]: also cover the sibling queue"]),
        );
        assert_eq!(pairing.pair_of_new, vec![Some((0, true))]);
    }

    /// `#steerpairurl` (agent-doc-bugs.md 2026-12-03T07:13:42Z): the removed
    /// `#gh-fix .../issues/481` row and the unchanged PR 483 claim lineage
    /// share only the forge URL prefix (ratio 0.65). A URL weighs one
    /// character, so they no longer pair; an in-place URL edit inside
    /// unchanged text (`#claimfollowedit`) still does.
    #[test]
    fn a_shared_url_prefix_is_not_an_edit() {
        let review_482 = "follow-up: operator: review and merge \
             https://github.com/btakita/agent-doc/pull/482 when ready. [operator-verify]";
        let old = heads(&[
            review_482,
            "#gh-fix https://github.com/btakita/agent-doc/issues/481",
        ]);
        for lineage in [
            "https://github.com/btakita/agent-doc/pull/483: #rebase | #adversarial-pr",
            "https://github.com/btakita/agent-doc/pull/483: #rebase | #adversarial-pr [#q-49f5bc150174]",
        ] {
            let pairing = pair_queue_heads(&old, &heads(&[review_482, lineage]));
            assert_eq!(
                pairing.pair_of_new,
                vec![Some((0, false)), None],
                "{lineage}"
            );
            assert_eq!(pairing.old_paired, vec![true, false], "{lineage}");
        }
        let pairing = pair_queue_heads(
            &heads(&["#subagents: #gh-fix https://github.com/btakita/agent-doc/issues/120"]),
            &heads(&["#subagents: #gh-fix https://github.com/btakita/agent-doc/issues/121"]),
        );
        assert_eq!(pairing.pair_of_new, vec![Some((0, true))]);
        assert_eq!(
            mask_urls("see https://x.test/a/1, (https://x.test/b) and `http://y.test/c`"),
            "see \u{1} (\u{1}) and `\u{1}`"
        );
    }

    #[test]
    fn a_distant_add_is_not_an_edit() {
        // The claimed line is deleted and a similar line is added elsewhere:
        // two hunks, never one edit.
        let old = heads(&["inline task", "#gh-fix https://x.test/issues/7"]);
        let new = heads(&["#gh-fix https://x.test/issues/8", "inline task"]);
        let pairing = pair_queue_heads(&old, &new);
        assert_eq!(pairing.new_index_of(1), None);
        assert_eq!(pairing.new_index_of(0), Some(1));
    }

    #[test]
    fn a_semantic_pair_never_drags_its_neighbours_along() {
        let old = heads(&["current task", "later work"]);
        let new = heads(&["later work, plus docs", "new subagent work"]);
        let pairing = pair_queue_heads(&old, &new);
        assert_eq!(pairing.pair_of_new[0], Some((1, true)));
        assert_eq!(pairing.pair_of_new[1], None);
        assert_eq!(pairing.new_index_of(0), None);
    }

    #[test]
    fn duplicate_lines_pair_one_to_one() {
        let old = heads(&[
            "#gh-fix https://x.test/a/272",
            "#gh-fix https://x.test/a/272",
        ]);
        let new = heads(&[
            "#gh-fix https://x.test/b/272",
            "#gh-fix https://x.test/a/272",
        ]);
        let pairing = pair_queue_heads(&old, &new);
        let mut continued: Vec<usize> = (0..old.len())
            .filter_map(|o| pairing.new_index_of(o))
            .collect();
        continued.sort();
        assert_eq!(
            continued,
            vec![0, 1],
            "each copy continues exactly one line"
        );
    }

    /// Issue 394: admitting `[#q-…]` onto `#address` is the same row. Two
    /// different q-ids, and one bare row beside two decorated siblings, are not.
    #[test]
    fn generated_prompt_annotation_pairs_without_collapsing_siblings() {
        let paired = pair_replaced_lines(
            &heads(&["#address"]),
            &heads(&["#address [#q-3e3d37140e5a]"]),
        );
        assert_eq!(paired, vec![(0, 0)]);

        let effect = pair_replaced_lines(
            &heads(&["#address"]),
            &heads(&["#address ⟦effect:2⟧ [#q-3e3d37140e5a]"]),
        );
        assert_eq!(effect, vec![(0, 0)]);

        let distinct = pair_replaced_lines(
            &heads(&["#address [#q-3f7fdc3da31f]"]),
            &heads(&["#address [#q-096acdc5caca]"]),
        );
        assert!(
            distinct.is_empty(),
            "different q-ids are different occurrences: {distinct:?}"
        );

        let ambiguous = pair_replaced_lines(
            &heads(&["#address"]),
            &heads(&[
                "#address ⟦effect:1⟧ [#q-3f7fdc3da31f]",
                "#address ⟦effect:3⟧ [#q-096acdc5caca]",
            ]),
        );
        assert!(
            ambiguous.is_empty(),
            "one bare row is not either decorated sibling: {ambiguous:?}"
        );
    }

    /// A multi-kilobyte rewrite is a replacement, not a clause. Containment
    /// still pairs a long row that holds the old text. The ratio must not run.
    #[test]
    fn a_long_free_text_rewrite_is_not_a_character_diff() {
        let old = format!(
            "- resume the rollout and keep the current owner. {}",
            "alpha ".repeat(500)
        );
        let new = format!(
            "- resume the rollout and keep the current owner. {}",
            "beta ".repeat(500)
        );
        assert!(old.len() > 2_048 && new.len() > 2_048);
        let started = std::time::Instant::now();
        let pairs = pair_replaced_lines(&[old], &[new]);
        assert!(
            pairs.is_empty(),
            "a multi-kilobyte rewrite paired as an edit: {pairs:?}"
        );
        assert!(
            started.elapsed().as_millis() < 200,
            "long-row ratio took {:?}",
            started.elapsed()
        );

        let contained = pair_replaced_lines(
            &["- resume the rollout".to_string()],
            &[format!("- resume the rollout {}", "detail ".repeat(500))],
        );
        assert_eq!(contained, vec![(0, 0)]);
    }

    /// Bugs-shaped run rows are short and share a prefix (`### 🙋`, `follow-up`).
    /// A replace hunk wider than 4_096 pairs must not character-diff them.
    /// Containment still pairs a row that grew a suffix.
    #[test]
    fn a_wide_free_text_hunk_is_not_a_character_diff() {
        let old: Vec<String> = (0..80)
            .map(|index| {
                format!(
                    "followup shared prefix row {index:04} {}",
                    "alpha ".repeat(40)
                )
            })
            .collect();
        let rewritten: Vec<String> = (0..80)
            .map(|index| {
                format!(
                    "followup shared prefix row {index:04} {}",
                    "omega ".repeat(40)
                )
            })
            .collect();
        assert!(old[0].len() < 2_048 && rewritten[0].len() < 2_048);
        assert!(old.len() * rewritten.len() > 4_096);
        let started = std::time::Instant::now();
        let pairs = pair_replaced_lines(&old, &rewritten);
        assert!(
            pairs.is_empty(),
            "a wide free-text rewrite paired as an edit: {pairs:?}"
        );
        assert!(
            started.elapsed().as_millis() < 200,
            "wide-hunk ratio took {:?}",
            started.elapsed()
        );

        let mut grown = rewritten.clone();
        grown[3] = format!("{} trailing note", old[3]);
        let contained = pair_replaced_lines(&old, &grown);
        assert_eq!(contained, vec![(3, 3)]);
    }
}
