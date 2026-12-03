//! `#thirdpartywait`: a queue row that waits on a person other than the
//! operator.
//!
//! A worker labels an action item it cannot do with its owner
//! (`#humanfollowupowner`): `operator: …` is the operator's own step, and
//! `human (<who>): …` names the person who acts. `queue report-complete`
//! tags both kinds `[operator-verify]`, so no agent drain scope runs either.
//! Before this module both also rested as `🙋` and were counted as the
//! operator's open work, so a pull request review owed by `tmstorm` or an
//! `fpe maintainer` sat in the operator's Decide/Do tally and in every
//! response's `k yours` count, although the operator could not finish it
//! (agent-doc GH #481).
//!
//! # Who is the operator
//!
//! [`waiter_is_operator`] decides from the label text alone, so every process
//! that reads the document (the CLI, the project controller, the editor
//! plugins through the FFI) classifies the same row the same way and no two
//! passes repaint it back and forth. `operator:` and `human:` (no person) are
//! the operator's. `human (<who>)` is the operator's only when `<who>` names
//! the operator: `operator`, `the operator`, `you`, `me`, `myself`, or `self`,
//! or a phrase that contains one of those words with no `other than`, `not`,
//! `except`, `besides`, or `apart from` before it (`operator or a
//! maintainer`). Any other person (`tmstorm`, `fpe maintainer`, `org owner`,
//! `haiven-sdk reviewer other than btakita`, `reviewer other than the
//! operator`) is a third party.
//!
//! The classifier errs toward the operator: a row it cannot attribute stays in
//! the operator's tally, where the operator sees it, rather than leaving it.
//!
//! # What changes for a third-party row
//!
//! The row keeps its `[operator-verify]` tag, so it stays out of every agent
//! drain scope and does not hold the turn (`#stopquiescentrows`). Only the
//! operator projections change:
//!
//! - it rests bare, not `🙋` (`#opverifyrest`,
//!   [`crate::queue_continuation::rest_operator_verify_text`]); the
//!   `human (<who>)` label in its text says who acts;
//! - the Loose ends digest lists it under **Waiting on others**, not Decide
//!   or Do, and a top-level row's open-work count says `waiting`
//!   ([`crate::loose_ends`], [`crate::open_count`]);
//! - a response's Remaining list renders it `⏳`, and the tally's `k yours`
//!   does not count it ([`crate::response_remaining`]);
//! - `queue tree-status` does not list it under `Next: you`
//!   ([`crate::tree_status`]).
//!
//! `#prverify` still strikes it once the pull request it names is merged or
//! closed, and preflight reports drift when a row that still reads as an
//! operator wait names a pull request or issue the binary already observed
//! settled (`agent_doc_answer_ledger::graph::operator_wait_drift`). A row that
//! cites a GitHub or GitLab discussion note follows that discussion
//! (`#thirdpartypoll`, `agent_doc_answer_ledger::graph::reevaluate_discussion_rows`):
//! a newer note by `<who>` hands it to an agent, and a resolved thread or a
//! newer answer by the operator's account strikes it.

use crate::followup_owner::{explicit_owner_label, followup_row_action_item};

/// Words that name the operator inside a `human (<who>)` label.
const OPERATOR_WORDS: &[&str] = &["operator", "you", "me", "myself", "self", "yourself"];

/// Phrases that turn a following operator word into its negation
/// (`reviewer other than the operator`).
const NEGATIONS: &[&str] = &[
    "other than",
    "not",
    "except",
    "besides",
    "apart from",
    "excluding",
];

/// Whether the person a `human (<who>)` label names is the operator.
///
/// `who` is the text inside the parentheses. See the module docs for the
/// rule; a `who` with no words (`human ():`, `human (…):`) is the operator,
/// like `human:`.
pub fn waiter_is_operator(who: &str) -> bool {
    let lower = who.trim().to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return true;
    }
    let Some(first_operator) = words.iter().position(|word| OPERATOR_WORDS.contains(word)) else {
        return false;
    };
    // A negation before the operator word names someone else.
    let before = format!(" {} ", words[..first_operator].join(" "));
    let negated = NEGATIONS
        .iter()
        .any(|negation| before.contains(&format!(" {negation} ")));
    !negated
}

/// The person a `human (<who>):` owner label at the start of `item` names,
/// when that person is not the operator. `None` for `agent:`, `operator:`,
/// `human:`, an operator `human (…)`, and an unlabelled item.
pub fn third_party_waiter(item: &str) -> Option<String> {
    explicit_owner_label(item)?;
    let emphasis = |c: char| c == '*' || c == '_';
    let rest = item.trim_start().trim_start_matches(emphasis);
    let word_end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    if !rest[..word_end].eq_ignore_ascii_case("human") {
        return None;
    }
    let tail = rest[word_end..].trim_start_matches(emphasis).trim_start();
    let inner = tail.strip_prefix('(')?;
    let who = inner[..inner.find(')')?].trim();
    (!waiter_is_operator(who)).then(|| who.to_string())
}

/// The action-item body of a queue row's text, any projection: the heading,
/// lifecycle and `🙋` glyphs, open-work count, attempt owner label,
/// provenance, and a follow-up row's origin are set aside.
pub fn row_action_body(text: &str) -> &str {
    let text = text.trim_start();
    let text = text.strip_prefix("### ").unwrap_or(text);
    let mut work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim_start();
    // A `[from:<source> key=<key>]` provenance tag is attribution.
    if let Some(rest) = work.strip_prefix(crate::queue_inbound::INBOUND_TAG_PREFIX)
        && let Some(close) = rest.find(']')
    {
        work = rest[close + 1..].trim_start();
    }
    if let Some(item) = followup_row_action_item(work) {
        return item;
    }
    // `follow-up: <item>` with no origin reference.
    if let Some(item) = work.strip_prefix("follow-up:") {
        return item.trim_start();
    }
    // `[#id] <item>` / `[#id]: <item>`: the row's own handle.
    if let Some(rest) = work.strip_prefix("[#")
        && let Some(close) = rest.find(']')
        && !rest[..close].is_empty()
        && rest[..close]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        let after = rest[close + 1..].trim_start();
        let after = after.strip_prefix(':').unwrap_or(after).trim_start();
        if explicit_owner_label(after).is_some() {
            return after;
        }
    }
    work
}

/// The third party a live queue row waits on, read from its own owner label
/// ([`third_party_waiter`] of [`row_action_body`]). A struck row waits on no
/// one.
pub fn row_third_party_waiter(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let unheaded = trimmed.strip_prefix("### ").unwrap_or(trimmed);
    if unheaded.trim_start().starts_with("~~") {
        return None;
    }
    third_party_waiter(row_action_body(text))
}

/// Whether a live queue row is a third-party wait: it waits by its own text
/// (`[operator-verify]`, no inline verdict,
/// [`crate::queue_continuation::head_awaits_operator_inline`]) and its owner
/// label names someone other than the operator.
pub fn is_third_party_wait_row(text: &str) -> bool {
    crate::queue_continuation::head_awaits_operator_inline(text)
        && row_third_party_waiter(text).is_some()
}

/// Whether a live queue row reads as the operator's own wait: painted `🙋`,
/// or carrying `[operator-verify]` with no inline verdict, and its owner
/// label does not name a third party. Preflight's drift report reads this
/// (`agent_doc_answer_ledger::graph::operator_wait_drift`).
pub fn row_reads_as_operator_wait(text: &str) -> bool {
    let trimmed = text.trim_start();
    let unheaded = trimmed.strip_prefix("### ").unwrap_or(trimmed);
    if unheaded.trim_start().starts_with("~~") {
        return false;
    }
    let operator_marked = agent_doc_document::queue_projection::operator_action_marked(unheaded)
        || crate::queue_continuation::head_awaits_operator_inline(unheaded);
    operator_marked && row_third_party_waiter(unheaded).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_words_name_the_operator_and_anyone_else_is_a_third_party() {
        for who in [
            "operator",
            "the operator",
            "Operator",
            "you",
            "me",
            "operator or a maintainer",
            "",
            // A placeholder names no one: it stays with the operator.
            "…",
        ] {
            assert!(waiter_is_operator(who), "{who:?}");
        }
        for who in [
            "tmstorm",
            "fpe maintainer",
            "org owner",
            "maintainer",
            "haiven-sdk reviewer other than btakita",
            "reviewer other than the operator",
            "someone who is not the operator",
        ] {
            assert!(!waiter_is_operator(who), "{who:?}");
        }
    }

    #[test]
    fn only_a_human_label_naming_another_person_is_a_third_party() {
        assert_eq!(
            third_party_waiter("human (tmstorm): approve PR 231"),
            Some("tmstorm".to_string())
        );
        assert_eq!(
            third_party_waiter("**human (fpe maintainer):** approve PR 231"),
            Some("fpe maintainer".to_string())
        );
        assert_eq!(
            third_party_waiter("human (operator): restart the IDE"),
            None
        );
        assert_eq!(third_party_waiter("human: restart the IDE"), None);
        assert_eq!(third_party_waiter("operator: decide the layout"), None);
        assert_eq!(third_party_waiter("agent: install the build"), None);
        assert_eq!(third_party_waiter("ask tmstorm to approve PR 231"), None);
    }

    #[test]
    fn a_row_is_read_through_every_projection() {
        let rows = [
            "### 🙋 [#q-origin] follow-up: human (tmstorm): approve PR 231. [operator-verify] [#q-gate]",
            "🙋 (1 action) follow up on an action item from `origin`: human (tmstorm): approve PR 231 [operator-verify]",
            "📥 follow-up: human (tmstorm): approve PR 231 [operator-verify]",
            "[from:recovery key=q-x-restore] [#q-origin] follow-up: human (tmstorm): approve [operator-verify]",
            "human (tmstorm): approve PR 231 [operator-verify]",
            "[#gate] human (tmstorm): approve PR 231 [operator-verify]",
        ];
        for row in rows {
            assert_eq!(
                row_third_party_waiter(row),
                Some("tmstorm".to_string()),
                "{row}"
            );
            assert!(is_third_party_wait_row(row), "{row}");
        }
        // Struck, operator-owned, and untagged rows are not third-party waits.
        assert_eq!(
            row_third_party_waiter("~~[#q-origin] follow-up: human (tmstorm): approve~~"),
            None
        );
        assert!(!is_third_party_wait_row(
            "🙋 [#q-origin] follow-up: operator: decide [operator-verify]"
        ));
        assert!(!is_third_party_wait_row(
            "[#q-origin] follow-up: human (tmstorm): approve PR 231"
        ));
        // An inline operator verdict hands the row back to an agent.
        assert!(!is_third_party_wait_row(
            "[#q-origin] follow-up: human (tmstorm): approve PR 231 [operator-verify]: approved"
        ));
    }
}

#[cfg(test)]
#[path = "third_party_wait_tests.rs"]
mod projection_tests;
