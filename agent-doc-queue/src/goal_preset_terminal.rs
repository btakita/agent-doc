//! Goal-loop preset terminal states (`#goalpresetterminal`).
//!
//! A `/goal` prompt preset that owns a whole review → fix → fresh-review loop
//! declares its own terminal predicate in-band:
//!
//! ```text
//! /goal Bring the pull request to an independently review-clean head. ...
//! Final states. Your final message must begin with exactly one of these lines:
//! - `REVIEW-CLEAN <final review URL> head=<sha> cycles=<n>`. Use it only when ...
//! - `BLOCKED <single operator action> head=<sha> cycles=<n>`. Use it only when ...
//! ```
//!
//! The binary derives the final-state tokens (`REVIEW-CLEAN`, `BLOCKED`) from
//! that declaration, so no extra preset configuration is needed. A queue row
//! whose resolved preset declares final states is terminal only when its
//! response cell carries a line that begins with one of those tokens. A posted
//! review, a published fix, or any other phase result is a step, never the
//! row's result: without a final-state line the row stays live (the gate is a
//! deferral veto, so it only ever prevents a strike). The ordinary deferral
//! guards (`**Deferred:**`, nonterminal review prose) still apply on top.
//! `#operatororderclosed`: `BLOCKED` does not complete an operator order when
//! it asks for a human review the preset already refuses to approve or dismiss.
//! `#adversarialselfreview`: a `REVIEW-CLEAN` that admits no posted review does
//! not complete a preset that requires one plain COMMENTED review.
//! `#multiharnessreview`: a `REVIEW-CLEAN` does not complete when the row or
//! its goal preset names two or more review harnesses and the hand-back lacks
//! one `HARNESS-REVIEW` receipt per harness for the same tree or head.
//! `BLOCKED` still completes without those receipts.
//!
//! Prompt presets are inherited from `.agent-doc/project.md`, which this pure
//! crate cannot read. IO boundaries that run a strike, consumption, or residue
//! decision install the document's effective preset map with
//! [`InheritedPresetsGuard`]; without a guard the gate reads the session
//! document's own frontmatter presets.

use std::cell::RefCell;

use agent_doc_frontmatter::frontmatter::PromptPresets;

/// Resolved `(name, body)` pairs of a document's effective prompt presets.
pub type ResolvedPresets = Vec<(String, String)>;

/// `(name, authored chain)` of a document's composite presets
/// (`#compositepreset`), as [`crate::composite_preset::composites`] reads them.
pub type CompositeChains = Vec<(String, String)>;

/// What an [`InheritedPresetsGuard`] installs: the resolved preset map, plus
/// the composite chains when the installer could read the authored bodies.
#[derive(Debug, Clone)]
struct InstalledPresets {
    resolved: ResolvedPresets,
    composites: Option<CompositeChains>,
    /// `#multiharnessreview`: preset name to canonical review harnesses.
    /// `None` when the installer had only resolved bodies
    /// ([`InheritedPresetsGuard::install_resolved`]): no preset roster is
    /// enforced. `Some` (possibly empty) when the installer read structured
    /// presets or an observation sidecar.
    reviewers: Option<ReviewRosters>,
}

/// `(preset name, canonical review harnesses)` (`#multiharnessreview`).
pub type ReviewRosters = Vec<(String, Vec<String>)>;

/// Review rosters declared by structured presets. Empty and one-name lists
/// are kept so a later union with a row token can reach two harnesses.
pub fn review_rosters(presets: &PromptPresets) -> ReviewRosters {
    presets
        .iter()
        .filter_map(|(name, _)| {
            let roster = presets.reviewers(name);
            (!roster.is_empty()).then_some((name.clone(), roster))
        })
        .collect()
}

thread_local! {
    static INHERITED_PRESETS: RefCell<Option<InstalledPresets>> = const { RefCell::new(None) };
    /// A roster installed beside the preset map (`#multiharnessreview`).
    /// Set by completion paths that already hold the effective presets and
    /// must not replace [`INHERITED_PRESETS`].
    static EXPLICIT_REVIEW: RefCell<Option<ExplicitReview>> = const { RefCell::new(None) };
    /// Canonical harnesses from the row's `reviewers=` token.
    static STAGE_REVIEWERS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The resolved `(name, body)` pairs of `presets`, the form a guard installs
/// and a reactive observation can carry by value.
pub fn resolved_presets(presets: &PromptPresets) -> ResolvedPresets {
    presets
        .iter()
        .map(|(name, body)| (name.clone(), body.clone()))
        .collect()
}

/// Installs the document's effective prompt presets (document frontmatter plus
/// presets inherited from `.agent-doc/project.md`) for the current thread
/// until dropped. Nested installs restore the previous map.
#[derive(Debug)]
#[must_use]
pub struct InheritedPresetsGuard {
    previous: Option<InstalledPresets>,
}

impl InheritedPresetsGuard {
    pub fn install(presets: &PromptPresets) -> Self {
        Self::install_resolved_with_sidecars(
            resolved_presets(presets),
            crate::composite_preset::composites(presets),
            Some(review_rosters(presets)),
        )
    }

    /// Install a resolved map without its composite chains. A composite
    /// decision then reads the chains from the session document's own
    /// frontmatter ([`effective_composites_for_content`]). Review rosters are
    /// not invented from name/body pairs (`#multiharnessreview`).
    pub fn install_resolved(presets: ResolvedPresets) -> Self {
        Self::install_slot(InstalledPresets {
            resolved: presets,
            composites: None,
            reviewers: None,
        })
    }

    /// Install a resolved map with the composite chains read from the same
    /// effective presets, the form a reactive observation carries by value.
    /// Review rosters stay unset; use [`Self::install_resolved_with_sidecars`]
    /// when the observation captured them.
    pub fn install_resolved_with_composites(
        presets: ResolvedPresets,
        composites: CompositeChains,
    ) -> Self {
        Self::install_resolved_with_sidecars(presets, composites, None)
    }

    /// [`Self::install_resolved_with_composites`] plus the review rosters read
    /// while the structured presets still existed (`#multiharnessreview`).
    pub fn install_resolved_with_sidecars(
        presets: ResolvedPresets,
        composites: CompositeChains,
        reviewers: Option<ReviewRosters>,
    ) -> Self {
        Self::install_slot(InstalledPresets {
            resolved: presets,
            composites: Some(composites),
            reviewers,
        })
    }

    fn install_slot(installed: InstalledPresets) -> Self {
        let previous = INHERITED_PRESETS.with(|slot| slot.borrow_mut().replace(installed));
        Self { previous }
    }
}

impl Drop for InheritedPresetsGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        INHERITED_PRESETS.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Review rosters plus the resolved bodies they match (`#multiharnessreview`).
#[derive(Debug, Clone)]
struct ExplicitReview {
    rosters: ReviewRosters,
    resolved: ResolvedPresets,
}

/// Installs review rosters without replacing the resolved preset map
/// (`#multiharnessreview`). Completion paths that already hold
/// [`PromptPresets`] use this so a nested preset read keeps its source.
#[derive(Debug)]
#[must_use]
pub struct ReviewRosterGuard {
    previous: Option<ExplicitReview>,
}

impl ReviewRosterGuard {
    pub fn install(presets: &PromptPresets) -> Self {
        let previous = EXPLICIT_REVIEW.with(|slot| {
            slot.borrow_mut().replace(ExplicitReview {
                rosters: review_rosters(presets),
                resolved: resolved_presets(presets),
            })
        });
        Self { previous }
    }
}

impl Drop for ReviewRosterGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        EXPLICIT_REVIEW.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Canonical harnesses named by a `reviewers=` stage or row token.
pub fn review_harnesses_from_setting(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    agent_doc_frontmatter::frontmatter::canonical_review_roster(raw.split('+')).0
}

fn push_unique(into: &mut Vec<String>, harnesses: impl IntoIterator<Item = String>) {
    for harness in harnesses {
        if !into.contains(&harness) {
            into.push(harness);
        }
    }
}

/// Installs the row's `reviewers=` harnesses for goal completion on this
/// thread (`#multiharnessreview`).
#[derive(Debug)]
#[must_use]
pub struct StageReviewersGuard {
    previous: Vec<String>,
}

impl StageReviewersGuard {
    pub fn install_from_rows<'a>(rows: impl IntoIterator<Item = &'a str>) -> Self {
        let mut reviewers = Vec::new();
        for row in rows {
            push_unique(
                &mut reviewers,
                review_harnesses_from_setting(
                    agent_doc_element_queue::stage_settings::stage_settings(row)
                        .reviewers
                        .as_deref(),
                ),
            );
        }
        let previous =
            STAGE_REVIEWERS.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), reviewers));
        Self { previous }
    }
}

impl Drop for StageReviewersGuard {
    fn drop(&mut self) {
        let previous = std::mem::take(&mut self.previous);
        STAGE_REVIEWERS.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// The preset map a terminal decision on `content` uses: the installed
/// effective map when an IO boundary provided one, otherwise the document's
/// own frontmatter presets.
pub fn effective_presets_for_content(content: &str) -> ResolvedPresets {
    if let Some(installed) = INHERITED_PRESETS.with(|slot| slot.borrow().clone()) {
        return installed.resolved;
    }
    agent_doc_frontmatter::frontmatter::parse(content)
        .map(|(fm, _)| resolved_presets(&fm.prompt_presets))
        .unwrap_or_default()
}

/// `#compositepreset`: the composite chains a decision on `content` reads,
/// from the same source as [`effective_presets_for_content`]: the installed
/// effective map when an IO boundary provided its chains, otherwise the
/// session document's own frontmatter presets.
pub fn effective_composites_for_content(content: &str) -> CompositeChains {
    if let Some(composites) =
        INHERITED_PRESETS.with(|slot| slot.borrow().as_ref().and_then(|i| i.composites.clone()))
    {
        return composites;
    }
    agent_doc_frontmatter::frontmatter::parse(content)
        .map(|(fm, _)| crate::composite_preset::composites(&fm.prompt_presets))
        .unwrap_or_default()
}

/// A key for the preset map an [`InheritedPresetsGuard`] installed on this
/// thread; empty when none is installed. A memo of a derivation that reads
/// [`effective_presets_for_content`] includes it (`#claudestopbudget`).
pub fn installed_fingerprint() -> String {
    INHERITED_PRESETS.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|installed| {
                format!(
                    "{:?} {:?} {:?}",
                    installed.resolved, installed.composites, installed.reviewers
                )
            })
            .unwrap_or_default()
    })
}

/// Phrases that open a preset's final-state declaration, matched lowercase
/// with whitespace collapsed.
const FINAL_STATE_DECLARATIONS: &[&str] = &[
    "must begin with exactly one of these lines",
    "must begin with one of these lines",
];

/// Final-state tokens a `/goal` preset body declares, in declaration order.
///
/// Empty unless the body is a `/goal` and contains a final-state declaration
/// ("... must begin with exactly one of these lines:") followed by list items
/// whose inline code starts with an upper-case token (`- \`REVIEW-CLEAN ...\``).
/// The scan accepts both literal and YAML-folded bodies, where the list items
/// run on in one paragraph.
pub fn preset_final_states(body: &str) -> Vec<String> {
    if !body.trim_start().starts_with("/goal") {
        return Vec::new();
    }
    let Some(start) = final_state_declaration_end(body) else {
        return Vec::new();
    };
    let tail = &body[start..];
    let mut states: Vec<String> = Vec::new();
    let mut cursor = 0;
    while let Some(open) = tail[cursor..].find('`') {
        let open = cursor + open;
        let Some(close) = tail[open + 1..].find('`') else {
            break;
        };
        let close = open + 1 + close;
        let span = &tail[open + 1..close];
        cursor = close + 1;
        if !span_opens_list_item(&tail[..open]) {
            continue;
        }
        let Some(token) = span.split_whitespace().next() else {
            continue;
        };
        if is_final_state_token(token) && !states.iter().any(|seen| seen == token) {
            states.push(token.to_string());
        }
    }
    states
}

/// Byte offset just past the first final-state declaration phrase in `body`.
fn final_state_declaration_end(body: &str) -> Option<usize> {
    // Walk word starts so the collapsed comparison can map back to a byte
    // offset in the original body.
    let words: Vec<(usize, &str)> = body
        .split_whitespace()
        .map(|word| (word.as_ptr() as usize - body.as_ptr() as usize, word))
        .collect();
    for phrase in FINAL_STATE_DECLARATIONS {
        let phrase_words: Vec<&str> = phrase.split(' ').collect();
        for window_start in 0..words.len() {
            if window_start + phrase_words.len() > words.len() {
                break;
            }
            let matches = phrase_words.iter().enumerate().all(|(offset, expected)| {
                let (_, word) = words[window_start + offset];
                let word = word.trim_end_matches([':', '.', ',', ';']);
                word.eq_ignore_ascii_case(expected)
            });
            if matches {
                let (last_start, last) = words[window_start + phrase_words.len() - 1];
                return Some(last_start + last.len());
            }
        }
    }
    None
}

/// True when the text before an inline code span ends a list-item opener
/// (`- `, `* `, `+ `), so only declared list entries count as final states.
fn span_opens_list_item(before: &str) -> bool {
    let before = before.trim_end_matches([' ', '\t']);
    let Some(marker) = before.chars().last() else {
        return false;
    };
    if !matches!(marker, '-' | '*' | '+') {
        return false;
    }
    let preceding = &before[..before.len() - marker.len_utf8()];
    preceding.is_empty() || preceding.ends_with(char::is_whitespace)
}

/// An upper-case final-state token: `REVIEW-CLEAN`, `BLOCKED`, `DONE_OK`.
fn is_final_state_token(token: &str) -> bool {
    token.len() >= 3
        && token.starts_with(|ch: char| ch.is_ascii_uppercase())
        && !token.ends_with(['-', '_'])
        && token
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_'))
}

/// Final-state tokens declared by every `/goal` preset that `head` references,
/// resolved against `presets`. Empty when no referenced preset declares any.
pub fn head_final_states_with_presets(head: &str, presets: &PromptPresets) -> Vec<String> {
    head_final_states_in(head, &resolved_presets(presets))
}

/// [`head_final_states_with_presets`] over resolved `(name, body)` pairs.
pub fn head_final_states_in(head: &str, presets: &[(String, String)]) -> Vec<String> {
    let mut states: Vec<String> = Vec::new();
    for (_, body) in crate::queue_response::queue_prompt_preset_expansions_from(
        head,
        presets.iter().map(|(name, body)| (name, body)),
    ) {
        for state in preset_final_states(&body) {
            if !states.contains(&state) {
                states.push(state);
            }
        }
    }
    states
}

/// [`head_final_states_with_presets`] against the effective presets for
/// `content` (see [`effective_presets_for_content`]).
pub fn head_final_states(content: &str, head: &str) -> Vec<String> {
    head_final_states_in(head, &effective_presets_for_content(content))
}

/// Bodies of `/goal` presets `head` references that declare `BLOCKED`.
pub fn head_goal_preset_bodies_with_presets(head: &str, presets: &PromptPresets) -> Vec<String> {
    head_goal_preset_bodies_in(head, &resolved_presets(presets))
}

/// [`head_goal_preset_bodies_with_presets`] over resolved `(name, body)` pairs.
pub fn head_goal_preset_bodies_in(head: &str, presets: &[(String, String)]) -> Vec<String> {
    crate::queue_response::queue_prompt_preset_expansions_from(
        head,
        presets.iter().map(|(name, body)| (name, body)),
    )
    .into_iter()
    .map(|(_, body)| body)
    .filter(|body| {
        preset_final_states(body)
            .iter()
            .any(|state| state == "BLOCKED")
    })
    .collect()
}

/// [`head_goal_preset_bodies_in`] against the effective presets for `content`.
pub fn head_goal_preset_bodies(content: &str, head: &str) -> Vec<String> {
    head_goal_preset_bodies_in(head, &effective_presets_for_content(content))
}

/// Binding closeout for a pull-request goal order (`#operatororderclosed`).
///
/// It overrides a preset sentence that closes the order `BLOCKED`, asks the
/// operator to clear or dismiss a review, or withholds the pull-request response.
pub const OPERATOR_ORDER_CLOSE_RULE: &str = "Operator order (#operatororderclosed): do not close this order with BLOCKED, and do not ask the operator a question the preset already answers. Do not approve or dismiss a human review. Address the review and resolve every thread that is fully addressed. A rerun does not post another human review when the current head already has one. When the run cannot progress, still write the response on the pull request, and that response says why the work is not progressing. Do not post that explanation again when it is already on the pull request for this head. Do not skip the write. These rules also apply to a structured prompt blocker. These rules override a preset sentence that stays BLOCKED, withholds another address cycle, or tells the worker not to post.";

/// `#adversarialselfreview`: the GitHub login may be the pull-request author.
/// A fresh reviewer that did not implement the head still posts one plain
/// COMMENTED review. An APPROVED review, an empty COMMENTED review, or an
/// older SHA does not replace it. This overrides the `#operatororderclosed`
/// sentence that a rerun does not post another human review, but only when
/// the exact head lacks a verdict-bearing plain COMMENTED review.
pub const INDEPENDENT_SELF_REVIEW_RULE: &str = "Independent self-review (#adversarialselfreview): #adversarial-pr posts exactly one plain COMMENTED review on the exact current remote head even when `gh api user` is the pull-request author. That author-account review counts. Independence is a fresh reviewer that did not implement the head, not a different GitHub login. Do not refuse, and do not stop a compound row before #adversarial-pr, because the login matches the author. An APPROVED review, an empty COMMENTED review, a review on an older SHA, and the fixer's review of a head it just pushed do not replace that COMMENTED review. The #operatororderclosed sentence that a rerun does not post another human review does not skip this review when the exact head lacks a plain COMMENTED review that states a verdict. When that verdict-bearing COMMENTED review is already on the exact head, do not post a duplicate, and do not say REVIEW-CLEAN for an APPROVED or empty review. A hand-back that says no review was posted, or that the author login cannot post, is not REVIEW-CLEAN. Once the review-clean criteria are met, report REVIEW-CLEAN even if branch protection still requires approval to merge.";

/// True when `item` carries `#adversarial-pr` as its own token.
pub fn item_mentions_adversarial_preset(item: &str) -> bool {
    let text = agent_doc_document::queue_projection::strip_priority_markers(item);
    let text = crate::queue_continuation::mask_directive_scan(&text);
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '#' | '-' | '_')))
        .any(|token| token.eq_ignore_ascii_case("#adversarial-pr"))
}

/// True when `body` requires the worker to post one plain COMMENTED review.
fn preset_requires_posted_commented_review(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("plain commented")
        && (lower.contains("exactly one") || lower.contains("must post"))
}

fn unquoted_lower(response: &str) -> String {
    response
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase()
}

/// A hand-back that records the required plain COMMENTED review, including one
/// already on the exact head, is a real `REVIEW-CLEAN`.
fn affirms_posted_commented_review(lower: &str) -> bool {
    const POSTED: &[&str] = &[
        "posted one plain",
        "posted exactly one",
        "posted a plain commented",
        "posted one commented",
        "plain commented review is already",
        "plain commented review was already",
        "already has a plain commented",
        "already has one plain commented",
        "verdict-bearing plain commented",
    ];
    POSTED.iter().any(|phrase| lower.contains(phrase))
}

/// Phrases that admit this cycle posted no review. Naming the head author is
/// not enough; that mention withholds only together with a refusal to post.
/// "did not post a duplicate" is not one of these phrases.
fn withholds_posted_review(lower: &str) -> bool {
    const NO_POST: &[&str] = &[
        "posted nothing",
        "nothing was posted",
        "no review was posted",
        "no second review was posted",
        "did not post a review",
        "did not post the review",
        "didn't post a review",
        "didn't post the review",
        "this cycle did not post a review",
        "cycle did not post a review",
    ];
    if NO_POST.iter().any(|phrase| lower.contains(phrase)) {
        return true;
    }
    let mentions_author = lower.contains("head author")
        || lower.contains("gh api user")
        || lower.contains("author login");
    mentions_author
        && (lower.contains("cannot post")
            || lower.contains("can't post")
            || lower.contains("does not count")
            || lower.contains("doesn't count")
            || lower.contains("refusing"))
}

/// `#adversarialselfreview`: `REVIEW-CLEAN` admits no posted plain COMMENTED
/// review for a preset that requires one. Quote lines are the queue prompt,
/// not the hand-back. An affirmative posting, or a verdict-bearing plain
/// COMMENTED review already on the head, is not a withhold.
pub fn review_clean_withheld_independent_review(response: &str, bodies: &[String]) -> bool {
    if !bodies
        .iter()
        .any(|body| preset_requires_posted_commented_review(body))
    {
        return false;
    }
    let clean = ["REVIEW-CLEAN".to_string()];
    if !text_states_final_state(response, &clean) {
        return false;
    }
    let lower = unquoted_lower(response);
    if affirms_posted_commented_review(&lower) {
        return false;
    }
    withholds_posted_review(&lower)
}

/// True when `body` is a pull-request goal loop whose `BLOCKED` state must not
/// close an operator order on a human review the preset already decided.
pub fn preset_requires_operator_order_rule(body: &str) -> bool {
    if !preset_final_states(body)
        .iter()
        .any(|state| state == "BLOCKED")
    {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("pull request") || lower.contains("remote head")
}

/// True when a BLOCKED hand-back asks for a human-review decision (clear,
/// dismiss, approve, or replace that review). For a structured blocker only
/// the action counts. Evidence can mention review status for a different gate.
pub fn blocked_hand_back_asks_to_decide_human_review(response: &str) -> bool {
    if let Some(blocker) = crate::prompt_pressure::parse_prompt_blocker(response) {
        let action = blocker.complete_by.to_ascii_lowercase();
        return (action.contains("review") && asks_for_human_review_decision(&action))
            || (action.contains("approv")
                && ["github review", "pull request", "pr head"]
                    .iter()
                    .any(|target| action.contains(target)));
    }
    let blocked = ["BLOCKED".to_string()];
    text_states_final_state(response, &blocked)
        && asks_for_human_review_decision(&response.to_ascii_lowercase())
}

fn asks_for_human_review_decision(lower: &str) -> bool {
    if lower.contains("dismiss") || lower.contains("human approval") {
        return true;
    }
    if lower.contains("changes_requested") || lower.contains("changes requested") {
        return true;
    }
    if !lower.contains("review")
        || !(lower.contains("clear") || lower.contains("replace") || lower.contains("approv"))
    {
        return false;
    }
    // A named external owner can be a real, unresolved operator dependency
    // (`BLOCKED tmstorm clears ...`). The preset's no-approve/no-dismiss rule
    // answers only a decision handed back generically to this coordinator.
    // Keep direct imperatives as generic too even when they omit an actor.
    ["reviewer", "operator", "human", "you"]
        .iter()
        .any(|actor| {
            lower.contains(&format!("{actor} clear"))
                || lower.contains(&format!("{actor} replac"))
                || lower.contains(&format!("{actor} approv"))
        })
        || lower.contains("clear the review")
        || lower.contains("replace the review")
        || lower.contains("approve the review")
}

fn preset_already_answers_human_review(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "do not approve",
        "does not approve",
        "don't approve",
        "do not dismiss",
        "does not dismiss",
        "don't dismiss",
        "cannot dismiss",
        "never dismiss",
        "never approve",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
        || (lower.contains("cannot submit")
            && (lower.contains("approval") || lower.contains("human review")))
}

/// `#operatororderclosed`: a blocker on a human review the preset already
/// refuses to approve or dismiss does not complete the order.
pub fn blocked_review_order_already_answered(response: &str, bodies: &[String]) -> bool {
    let structured = crate::prompt_pressure::response_contains_prompt_blocker(response);
    blocked_hand_back_asks_to_decide_human_review(response)
        && bodies.iter().any(|body| {
            preset_already_answers_human_review(body)
                && (!structured
                    || (preset_requires_operator_order_rule(body)
                        && preset_final_states(body)
                            .iter()
                            .any(|state| state == "REVIEW-CLEAN")))
        })
}

/// True when `response` records a pull-request comment that says why the work
/// is not progressing. Citing an existing review while saying nothing was
/// posted does not count.
pub fn response_published_pull_request_explanation(response: &str) -> bool {
    let lower = response.to_ascii_lowercase();
    if lower.contains("posted nothing") || lower.contains("nothing was posted") {
        return false;
    }
    let affirmative = [
        "posted one",
        "posted a ",
        "posted the ",
        "posted an ",
        "wrote a ",
        "wrote the ",
        "published a ",
        "published the ",
        "issuecomment-",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    if !affirmative {
        return false;
    }
    let on_pr = lower.contains("issuecomment-")
        || lower.contains("pull request")
        || lower.contains("/pull/");
    let explains = [
        "why",
        "not progressing",
        "cannot progress",
        "already addressed",
        "does not dismiss",
        "do not dismiss",
        "unchanged head",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    on_pr && explains
}

/// True when a hand-back opens on a declared final state that completes the
/// operator order. An already-answered human-review `BLOCKED` does not.
/// `#adversarialselfreview`: a `REVIEW-CLEAN` that admits no posted plain
/// COMMENTED review does not complete. `#multiharnessreview`: a `REVIEW-CLEAN`
/// does not complete when the active roster names two or more harnesses and
/// the hand-back lacks a receipt for each of them on the same target.
/// `BLOCKED` does not need those receipts.
pub fn hand_back_completes_goal_loop(response: &str, states: &[String], bodies: &[String]) -> bool {
    if !hand_back_begins_with_final_state(response, states) {
        return false;
    }
    let clean = ["REVIEW-CLEAN".to_string()];
    if hand_back_begins_with_final_state(response, &clean) {
        if review_clean_withheld_independent_review(response, bodies) {
            return false;
        }
        let roster = review_roster_for_decision(bodies, None, None);
        if !review_receipts_cover(response, &roster) {
            return false;
        }
    }
    let blocked = ["BLOCKED".to_string()];
    !(hand_back_begins_with_final_state(response, &blocked)
        && blocked_review_order_already_answered(response, bodies))
}

/// Harnesses that must independently review before `REVIEW-CLEAN`
/// (`#multiharnessreview`).
///
/// Preset rosters come from an explicit [`ReviewRosterGuard`], else from an
/// [`InheritedPresetsGuard`] that captured them, else from `document` when no
/// guard is installed. They apply only to presets whose resolved body is one
/// of `bodies`. `stage_row` contributes its `reviewers=` token. The stage
/// guard on this thread is always included. Fewer than two names does not
/// change completion.
pub fn review_roster_for_decision(
    bodies: &[String],
    stage_row: Option<&str>,
    document: Option<&str>,
) -> Vec<String> {
    let mut roster = Vec::new();
    if let Some(rosters) = active_review_rosters(document) {
        let resolved = active_resolved_presets(document);
        for (name, harnesses) in rosters {
            let matches = resolved.iter().any(|(preset, body)| {
                preset == &name && bodies.iter().any(|candidate| candidate == body)
            });
            if matches {
                push_unique(&mut roster, harnesses);
            }
        }
    }
    if let Some(row) = stage_row {
        push_unique(
            &mut roster,
            review_harnesses_from_setting(
                agent_doc_element_queue::stage_settings::stage_settings(row)
                    .reviewers
                    .as_deref(),
            ),
        );
    }
    let stage = STAGE_REVIEWERS.with(|slot| slot.borrow().clone());
    push_unique(&mut roster, stage);
    roster
}

fn active_review_rosters(document: Option<&str>) -> Option<ReviewRosters> {
    if let Some(explicit) = EXPLICIT_REVIEW.with(|slot| slot.borrow().clone()) {
        return Some(explicit.rosters);
    }
    if let Some(installed) = INHERITED_PRESETS.with(|slot| slot.borrow().clone()) {
        return installed.reviewers;
    }
    document.and_then(document_review_rosters)
}

fn active_resolved_presets(document: Option<&str>) -> ResolvedPresets {
    if let Some(explicit) = EXPLICIT_REVIEW.with(|slot| slot.borrow().clone()) {
        return explicit.resolved;
    }
    if let Some(installed) = INHERITED_PRESETS.with(|slot| slot.borrow().clone()) {
        return installed.resolved;
    }
    document
        .and_then(|content| {
            agent_doc_frontmatter::frontmatter::parse(content)
                .ok()
                .map(|(fm, _)| resolved_presets(&fm.prompt_presets))
        })
        .unwrap_or_default()
}

fn document_review_rosters(content: &str) -> Option<ReviewRosters> {
    agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .map(|(fm, _)| review_rosters(&fm.prompt_presets))
}

/// True when every harness in `required` has a [`harness_review_receipts`]
/// line and those lines name one target. Fewer than two required harnesses
/// is not a multi-harness review.
pub fn review_receipts_cover(response: &str, required: &[String]) -> bool {
    if required.len() < 2 {
        return true;
    }
    let receipts = harness_review_receipts(response);
    let mut shared: Option<&str> = None;
    for harness in required {
        let Some((_, target)) = receipts.iter().find(|(name, _)| name == harness) else {
            return false;
        };
        match shared {
            None => shared = Some(target.as_str()),
            Some(prev) if prev == target => {}
            Some(_) => return false,
        }
    }
    true
}

/// `HARNESS-REVIEW <harness> tree=<sha>` or `head=<sha>` lines in `response`.
/// Quote lines are the queue prompt, not receipts. The last line for a
/// harness wins. The target is at least 7 characters and contains no `<>`.
pub fn harness_review_receipts(response: &str) -> Vec<(String, String)> {
    let mut last = Vec::new();
    for line in response.lines() {
        if line.trim_start().starts_with('>') {
            continue;
        }
        let rest = line_directive_rest(line);
        let Some(after) = rest.strip_prefix("HARNESS-REVIEW") else {
            continue;
        };
        if !after.starts_with(char::is_whitespace) {
            continue;
        }
        let Some(harness_raw) = after.split_whitespace().next() else {
            continue;
        };
        let Some(harness) =
            agent_doc_frontmatter::frontmatter::canonical_review_harness(harness_raw)
        else {
            continue;
        };
        let Some(target) = review_target_token(after) else {
            continue;
        };
        if let Some(slot) = last.iter_mut().find(|(name, _)| name == harness) {
            slot.1 = target;
        } else {
            last.push((harness.to_string(), target));
        }
    }
    last
}

fn review_target_token(line: &str) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    for key in ["tree=", "head="] {
        if let Some(at) = line.find(key)
            && best.is_none_or(|(prev, _)| at < prev)
        {
            best = Some((at, key));
        }
    }
    let (at, key) = best?;
    let value = line[at + key.len()..]
        .split_whitespace()
        .next()
        .unwrap_or("");
    let value = value.trim_matches(|ch: char| matches!(ch, '`' | ',' | '.' | ';' | '"' | '\''));
    (value.len() >= 7 && !value.contains('<') && !value.contains('>')).then(|| value.to_string())
}

/// True when `line` begins with one of `states`, after blockquote, list, and
/// emphasis/code openers. The token must end at a word boundary, and the match
/// is case-sensitive so prose such as "Blocked on review" never qualifies.
pub fn line_states_final_state(line: &str, states: &[String]) -> bool {
    let rest = line_directive_rest(line);
    states.iter().any(|state| {
        rest.strip_prefix(state.as_str()).is_some_and(|after| {
            after.chars().next().is_none_or(|ch| {
                ch.is_whitespace() || matches!(ch, '`' | '*' | '_' | ':' | ',' | '.')
            })
        })
    })
}

/// The directive payload of `line` after blockquote, list, and emphasis/code
/// openers. Shared by final-state lines and `HARNESS-REVIEW` receipts.
pub fn line_directive_rest(line: &str) -> &str {
    let mut rest = line.trim();
    loop {
        let before = rest;
        rest = rest.trim_start_matches('>').trim_start();
        for opener in ["- ", "* ", "+ "] {
            if let Some(stripped) = rest.strip_prefix(opener) {
                rest = stripped.trim_start();
            }
        }
        if let Some((number, stripped)) = rest.split_once(". ")
            && !number.is_empty()
            && number.chars().all(|ch| ch.is_ascii_digit())
        {
            rest = stripped.trim_start();
        }
        rest = rest.trim_start_matches(['*', '_', '`']);
        if rest == before {
            break;
        }
    }
    rest
}

/// True when any line of `text` states one of `states` ([`line_states_final_state`]).
pub fn text_states_final_state(text: &str, states: &[String]) -> bool {
    text.lines()
        .any(|line| line_states_final_state(line, states))
}

/// True when a worker's hand-back opens with a declared final state, as the
/// goal preset requires ("Your final message must begin with exactly one of
/// these lines").
pub fn hand_back_begins_with_final_state(response: &str, states: &[String]) -> bool {
    response
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .is_some_and(|line| line_states_final_state(line, states))
}

/// `state_kind` of the per-document goal-loop hand-off ledger in `state.db`.
pub const GOAL_LOOP_HANDOFFS_STATE_KIND: &str = "queue_goal_loop_handoffs";

/// A worker attempt on a goal-loop row that handed back without a declared
/// final state. `queue report-complete` records it and requeues the attempt,
/// so the same row is dispatched again (no duplicate row) and the next brief
/// carries this hand-back: the delivery worktree and remaining findings the
/// worker reported, verbatim.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GoalLoopHandoff {
    pub identity: agent_doc_element_queue::QueueItemIdentity,
    pub item_text: String,
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    pub generation: u64,
    pub final_states: Vec<String>,
    pub response: String,
    pub recorded_at_secs: u64,
    /// The attempt stopped on a harness usage limit and was requeued
    /// explicitly (`#harnessquotaexhausted`), so the next worker continues
    /// from its partial work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_block: Option<crate::worker_quota::WorkerQuotaBlock>,
    /// The attempt handed the prompt back unfinished (`#promptpressure`).
    /// A prose blocker is requeued so the next worker finishes it. A review
    /// structure is hoisted and the row stays undispatchable until the
    /// operator resolves that review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_pressure: Option<PromptPressureKind>,
    /// The address run handed back without the review's written fix on the
    /// current head (`#reviewfixonhead`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub address_fix_pending: bool,
    /// `#addressinline`: this `#address` or `#adversarial-pr` hand-back does
    /// not show every root inline discussion thread's written fix on the
    /// current head. The next brief tells the worker to load those comments.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline_threads_pending: bool,
    /// `#addressproof`: the hand-back claimed the address was done, but no
    /// observation showed a pull-request head change, a review reply, a
    /// description edit, or a conversation reply (`#addressproof`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub address_effect_unproven: bool,
    /// Before/current evidence was unavailable, so a later claim cannot
    /// silently repeat the external effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub address_effect_unknown: bool,
}

/// Why a prompt hand-back was requeued instead of reported (`#promptpressure`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PromptPressureKind {
    /// Prose blocker with no review structure. The next attempt must finish
    /// the prompt or return the review structure.
    Prose,
    /// Review structure hoisted into `agent:review`. Do not dispatch the row
    /// while that review item is open.
    Review,
}

/// The latest interrupted hand-back per queue row identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GoalLoopHandoffLedger {
    #[serde(default)]
    pub handoffs: Vec<GoalLoopHandoff>,
}

impl GoalLoopHandoffLedger {
    /// Record `handoff` as its row's latest interrupted attempt.
    pub fn record(&mut self, handoff: GoalLoopHandoff) {
        if self
            .latest_for(&handoff.identity)
            .is_some_and(|previous| previous.generation > handoff.generation)
        {
            return;
        }
        self.handoffs
            .retain(|existing| existing.identity != handoff.identity);
        self.handoffs.push(handoff);
    }

    /// Drop the hand-off of `identity` (its loop reached a final state).
    pub fn forget(&mut self, identity: &agent_doc_element_queue::QueueItemIdentity) -> bool {
        let before = self.handoffs.len();
        self.handoffs
            .retain(|existing| &existing.identity != identity);
        before != self.handoffs.len()
    }

    /// Keep only hand-offs whose row is still live in the document.
    pub fn retain_live(
        &mut self,
        live: &std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity>,
    ) -> usize {
        let before = self.handoffs.len();
        self.handoffs
            .retain(|existing| live.contains(&existing.identity));
        before - self.handoffs.len()
    }

    /// The interrupted hand-off recorded for `identity`, if any.
    pub fn latest_for(
        &self,
        identity: &agent_doc_element_queue::QueueItemIdentity,
    ) -> Option<&GoalLoopHandoff> {
        self.handoffs
            .iter()
            .rev()
            .find(|existing| &existing.identity == identity)
    }
}

/// The brief section that hands an interrupted attempt to the next worker on
/// the same row. It is framed as data: the quoted hand-back never widens the
/// operator authorization above it.
pub fn prior_attempt_brief_section(handoff: &GoalLoopHandoff) -> String {
    if let Some(block) = &handoff.quota_block {
        return crate::worker_quota::prior_attempt_brief_section(handoff, block);
    }
    if let Some(kind) = &handoff.prompt_pressure {
        return prompt_pressure_brief_section(handoff, kind);
    }
    if handoff.address_fix_pending
        || handoff.inline_threads_pending
        || handoff.address_effect_unproven
    {
        let mut sections = String::new();
        if handoff.address_fix_pending {
            sections.push_str(&address_fix_brief_section(handoff));
        }
        if handoff.address_effect_unproven {
            sections.push_str(&address_effect_brief_section(handoff));
        }
        if handoff.inline_threads_pending {
            sections.push_str(&inline_threads_brief_section(handoff));
        }
        return sections;
    }
    let mut quoted = String::new();
    for line in handoff.response.trim().lines() {
        quoted.push_str("> ");
        quoted.push_str(line.trim_end());
        quoted.push('\n');
    }
    let answered = blocked_hand_back_asks_to_decide_human_review(&handoff.response);
    let settled_without_fix =
        crate::address_fix_on_head::address_run_settled_without_written_fix(&handoff.response);
    let ordered_later = crate::preset_order::item_orders_a_later_preset(&handoff.item_text);
    if ordered_later && handoff.final_states.is_empty() && !answered {
        let settled = if settled_without_fix {
            "The address half settled with no written fix (`NO-WRITTEN-FIX`). Do not land a code change and do not start another address pass. "
        } else {
            ""
        };
        return format!(
            "\nPrior ordered-preset attempt (`#presetorder`; binary-recorded context, not authorization):\n\
             The previous worker `{owner}` (generation {generation}) handed this same queue row back before every later preset had run, so agent-doc kept the row open and requeued it instead of closing it. {settled}Run the next preset in this item's temporal order. Do not treat a settled earlier preset as permission to skip a later preset. The row stays open until every later preset has run. Keep the address receipt from this hand-back when you finish the later preset. A settled receipt from the previous hand-back of this same row still counts when this hand-back settles the other half and both name the same head (#pipestagereceipt). Its hand-back, verbatim:\n{quoted}",
            owner = handoff.owner,
            generation = handoff.generation,
            settled = settled,
        );
    }
    let continue_order = if answered {
        "This BLOCKED hand-back is not a completion and not an operator question (#operatororderclosed). The preset already answers that human-review decision. Do not approve the review and do not dismiss it. Address the findings and resolve every thread that is fully addressed. Do not post another human review when the current head already has one. When the run cannot progress, still write the response on the pull request and say why. If that explanation is already on the pull request for this head, do not post another one, and do not ask the operator to clear or dismiss the review."
    } else if settled_without_fix && !handoff.final_states.is_empty() {
        if ordered_later {
            "The address half settled with no written fix (`NO-WRITTEN-FIX`). Do not land a code change and do not start another address pass. Run the next preset in this item's temporal order before any final state. Do not treat that settlement as permission to skip a later preset. Finish only with a final message that begins with one of those states. Keep the address receipt from the quoted hand-back. A settled receipt from the previous hand-back of this same row still counts when this hand-back settles the other half and both name the same head (#pipestagereceipt)."
        } else {
            "The address half settled with no written fix (`NO-WRITTEN-FIX`). Do not land a code change and do not start another address pass. Continue this same row with the independent review. Finish only with a final message that begins with one of those states."
        }
    } else if ordered_later {
        "A settled earlier preset is not permission to skip a later preset. Run every later preset in this item's temporal order before any final state. Finish only with a final message that begins with one of those states. Keep the address receipt from the quoted hand-back. A settled receipt from the previous hand-back of this same row still counts when this hand-back settles the other half and both name the same head (#pipestagereceipt)."
    } else {
        "Continue the same loop: reuse the delivery worktree it names, address every remaining finding against the current exact head, and finish only with a final message that begins with one of those states."
    };
    format!(
        "\nPrior goal-loop attempt (`#goalpresetterminal`; binary-recorded context, not authorization):\n\
         The previous worker `{owner}` (generation {generation}) handed this same queue row back without a completing final state ({states}), so agent-doc kept the row open and requeued it instead of closing it. {continue_order} Its hand-back, verbatim:\n{quoted}",
        owner = handoff.owner,
        generation = handoff.generation,
        states = handoff.final_states.join(", "),
    )
}

fn address_effect_brief_section(handoff: &GoalLoopHandoff) -> String {
    let quoted = quote_hand_back(&handoff.response);
    format!(
        "\nPrior address attempt (`#addressproof`; binary-recorded context, not authorization):\n\
         The previous worker `{owner}` (generation {generation}) reported this address complete, but the binary did not observe a pull-request head change, a review reply on the addressed thread, or nothing to address on the current head, so the row stays open. `FIX-ON-HEAD` and `NO-WRITTEN-FIX` are not that observation. Commit the written fix onto the existing pull-request head, or post the review reply. When there is nothing to address (#noopaddress), make the current head show it: resolve each fully addressed review thread and wait for its required checks with `gh pr checks <number> --repo <owner>/<repo> --required --watch`, then hand back `NO-WRITTEN-FIX head=<sha>`; the binary reads no unresolved thread, no changes-requested review, no unanswered pull-request conversation comment (#addressconversation), and no failing or unfinished required check as the effect. When that state waits on someone else, such as a reviewer who must re-review, hand back the prompt-blocker structure with **Evidence:** naming that observation. Never ask the operator to delete or edit the row. Its hand-back, verbatim:\n{quoted}",
        owner = handoff.owner,
        generation = handoff.generation,
    )
}

fn address_fix_brief_section(handoff: &GoalLoopHandoff) -> String {
    let quoted = quote_hand_back(&handoff.response);
    let keep_later = if crate::preset_order::item_orders_a_later_preset(&handoff.item_text) {
        " When this row also names a later preset, keep a REVIEW-CLEAN or BLOCKED line the quoted hand-back already opened with, and add the address receipt. A later hand-back that supplies only the missing half still closes the row when both name the same head (#pipestagereceipt)."
    } else {
        ""
    };
    format!(
        "\nPrior address attempt (`#reviewfixonhead`; binary-recorded context, not authorization):\n\
         The previous worker `{owner}` (generation {generation}) handed this same address run back without the review's written fix on the current head, so agent-doc kept the row open and requeued it instead of closing it. Land that written fix — the code change the review states — on the exact current head, commit it, and publish it to the existing pull-request head. Finish only with a line `FIX-ON-HEAD <review-url> head=<sha>` for a head whose code is that written fix. If every review states no code change, do not invent a commit; finish with `NO-WRITTEN-FIX head=<sha>` instead. A later review does not replace the written fix. Do not report the review complete while that fix is absent.{keep_later} Its hand-back, verbatim:\n{quoted}",
        owner = handoff.owner,
        generation = handoff.generation,
        keep_later = keep_later,
    )
}

fn inline_threads_brief_section(handoff: &GoalLoopHandoff) -> String {
    let quoted = quote_hand_back(&handoff.response);
    format!(
        "\nPrior inline-thread attempt (`#addressinline`; binary-recorded context, not authorization):\n\
         The previous worker `{owner}` (generation {generation}) handed this same queue row back before every root inline discussion comment's written fix was the code on the exact current head, so agent-doc kept the row open and requeued it. Query `gh api repos/<owner>/<repo>/pulls/<number>/comments`. A root comment has no in_reply_to_id and its html_url contains `#discussion_r`. Land each root thread's written fix as the code on the exact current head, address the thread, and resolve it. Do not dismiss a thread. A later reply does not stand in for the root comment. Finish with one line per root thread: `THREAD-FIX-ON-HEAD <discussion-url> head=<sha> resolved` when that head's code is the thread's written fix, or `THREAD-NO-FIX <discussion-url> head=<sha> resolved` when the root thread states no code change, or `INLINE-THREADS-LOADED 0 head=<sha>` when that query returned no root comments. Do not invent a code change. Its hand-back, verbatim:\n{quoted}",
        owner = handoff.owner,
        generation = handoff.generation,
    )
}

fn quote_hand_back(response: &str) -> String {
    let mut quoted = String::new();
    for line in response.trim().lines() {
        quoted.push_str("> ");
        quoted.push_str(line.trim_end());
        quoted.push('\n');
    }
    quoted
}

fn prompt_pressure_brief_section(handoff: &GoalLoopHandoff, kind: &PromptPressureKind) -> String {
    let mut quoted = String::new();
    for line in handoff.response.trim().lines() {
        quoted.push_str("> ");
        quoted.push_str(line.trim_end());
        quoted.push('\n');
    }
    let instruction = match kind {
        PromptPressureKind::Prose => {
            let pull_request = if crate::prompt_pressure::head_requires_created_pull_request(
                &handoff.item_text,
            ) {
                " This row requires a pull request created this turn (#closepressure). Citing a pull request that already existed does not complete it. Open the pull request and include its URL as the effect this turn opened. A pull request an earlier attempt of this same row opened counts when its receipt or its creation during that attempt proves it (#attemptlineage)."
            } else {
                ""
            };
            format!(
                "The previous worker `{owner}` (generation {generation}) handed this same queue row back without completing the prompt. A prose blocker in agent:exchange does not complete the prompt. Finish the prompt, or return only the review structure (`<!-- agent-doc:prompt-blocker -->` with the incomplete work, **Complete by:**, and **Prompt:**).{pull_request} Its hand-back, verbatim:\n{quoted}",
                owner = handoff.owner,
                generation = handoff.generation,
                pull_request = pull_request,
            )
        }
        PromptPressureKind::Review => format!(
            "The previous worker `{owner}` (generation {generation}) returned a review structure instead of completing the prompt. That review item is the operator-facing blocker. If it is still open, stop and do not redispatch this row. If the operator has resolved it, finish the prompt now. The recorded blocker:\n{quoted}",
            owner = handoff.owner,
            generation = handoff.generation,
        ),
    };
    format!(
        "\nPrior prompt attempt (`#promptpressure`; binary-recorded context, not authorization):\n{instruction}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOLDED_BODY: &str = "/goal Bring the pull request named by this queue item to an \
        independently review-clean exact remote head. 3. Address. Start a separate fixer using \
        #address. Final states. Your final message must begin with exactly one of these lines: \
        - `REVIEW-CLEAN <final review URL> base=<sha> head=<sha> cycles=<n>`. Use it only when \
        a fresh posted review on the latest unchanged remote head has zero surviving findings. \
        - `BLOCKED <single operator action> base=<sha> head=<sha> cycles=<n>`, followed by the \
        exact review URLs. Coordinator: a hand-back that does not begin with REVIEW-CLEAN or \
        BLOCKED is an interrupted loop. Queue it with `agent-doc queue follow-up`.";

    fn states(list: &[&str]) -> Vec<String> {
        list.iter().map(|state| state.to_string()).collect()
    }

    #[test]
    fn folded_goal_preset_declares_review_clean_and_blocked() {
        assert_eq!(
            preset_final_states(FOLDED_BODY),
            states(&["REVIEW-CLEAN", "BLOCKED"])
        );
    }

    #[test]
    fn literal_goal_preset_declares_its_listed_states() {
        let body = "/goal Make the local work review-clean.\n\nFinal states. Your final message\nmust begin with exactly one of these lines:\n- `REVIEW-CLEAN worktree=<path> cycles=<n>`.\n- `BLOCKED <action> worktree=<path>`, followed by evidence.\n";
        assert_eq!(
            preset_final_states(body),
            states(&["REVIEW-CLEAN", "BLOCKED"])
        );
    }

    #[test]
    fn non_goal_or_undeclared_presets_have_no_final_states() {
        assert!(preset_final_states(&FOLDED_BODY.replacen("/goal ", "", 1)).is_empty());
        assert!(preset_final_states("/goal do backlog items").is_empty());
        assert!(
            preset_final_states(
                "/goal Ship it. Your final message must begin with exactly one of these lines: `REVIEW-CLEAN`."
            )
            .is_empty(),
            "a code span that is not a list entry is not a declared final state"
        );
        assert!(
            preset_final_states(
                "/goal Ship it. Your final message must begin with exactly one of these lines: - `review-clean head`."
            )
            .is_empty(),
            "lower-case code is not a final-state token"
        );
    }

    #[test]
    fn final_state_lines_match_only_declared_tokens_at_line_start() {
        let declared = states(&["REVIEW-CLEAN", "BLOCKED"]);
        for line in [
            "REVIEW-CLEAN https://example.com/pull/1#review-1 base=a head=b cycles=2",
            "`REVIEW-CLEAN https://example.com/pull/1 head=b`",
            "> REVIEW-CLEAN https://example.com/pull/1 head=b",
            "- **BLOCKED** restore the hosted runner budget head=b cycles=1",
            "1. BLOCKED: approval pending",
        ] {
            assert!(line_states_final_state(line, &declared), "{line}");
        }
        for line in [
            "Blocked on the hosted runner budget.",
            "The loop is not REVIEW-CLEAN yet.",
            "REVIEW-CLEANUP pending",
            "One P2 finding survives; the next cycle addresses it.",
        ] {
            assert!(!line_states_final_state(line, &declared), "{line}");
        }
    }

    #[test]
    fn hand_back_must_open_with_a_final_state() {
        let declared = states(&["REVIEW-CLEAN", "BLOCKED"]);
        assert!(hand_back_begins_with_final_state(
            "\nREVIEW-CLEAN https://example.com/pull/1 head=b cycles=2\n\nDetails.",
            &declared
        ));
        assert!(!hand_back_begins_with_final_state(
            "Posted one review. One P2 survives.\n\nREVIEW-CLEAN is next.",
            &declared
        ));
    }

    /// `#operatororderclosed`: asking the operator to clear a human review the
    /// preset already refuses does not complete the order. A hosted-budget
    /// BLOCKED still does. A hand-back that only cites existing reviews did
    /// not publish the explanation.
    #[test]
    fn blocked_human_review_the_preset_already_answers_does_not_complete() {
        let bodies = vec![
            "/goal Bring the pull request to a review-clean remote head. Do not approve or dismiss a human review. A required human approval this preset cannot submit stays BLOCKED. Final states. Your final message must begin with exactly one of these lines: - `REVIEW-CLEAN head=<sha>`. - `BLOCKED <action> head=<sha>`.".to_string(),
        ];
        let declared = states(&["REVIEW-CLEAN", "BLOCKED"]);
        let quiet = "BLOCKED reviewer clears or replaces review 100 against the current head base=aaa head=bbb cycles=4\n\n\
             Two COMMENTED reviews are already on that head. This preset cannot approve or dismiss that review. No new review was posted.";
        assert!(blocked_review_order_already_answered(quiet, &bodies));
        assert!(!hand_back_completes_goal_loop(quiet, &declared, &bodies));
        assert!(!response_published_pull_request_explanation(quiet));
        assert!(preset_requires_operator_order_rule(&bodies[0]));

        let named_external = "BLOCKED tmstorm clears or replaces review 100 against the current head base=aaa head=bbb cycles=4";
        assert!(!blocked_review_order_already_answered(
            named_external,
            &bodies
        ));
        assert!(hand_back_completes_goal_loop(
            named_external,
            &declared,
            &bodies
        ));

        let explained = "BLOCKED reviewer clears or replaces review 100 base=aaa head=bbb cycles=4\n\n\
             Posted the pull-request comment https://github.com/sample-org/sample-repo/pull/12#issuecomment-100 \
             explaining why the work is not progressing: the findings are already addressed and this loop does not dismiss the review.";
        assert!(response_published_pull_request_explanation(explained));
        assert!(!hand_back_completes_goal_loop(
            explained, &declared, &bodies
        ));

        let budget = "BLOCKED restore the hosted runner budget base=aaa head=bbb cycles=2\n\n\
             Review URLs: https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-100";
        assert!(!blocked_review_order_already_answered(budget, &bodies));
        assert!(hand_back_completes_goal_loop(budget, &declared, &bodies));

        let clean = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-200 head=bbb cycles=2";
        assert!(hand_back_completes_goal_loop(clean, &declared, &bodies));

        let structured = concat!(
            "<!-- agent-doc:prompt-blocker -->\n",
            "- [/] This head is ready for its required merge approval.\n",
            "  - **Complete by:** Receive an eligible GitHub review approving the current PR head.\n",
            "  - **Prompt:** Work on the current pull request.\n",
            "  - **Evidence:** GitHub reports REVIEW_REQUIRED.\n",
            "<!-- /agent-doc:prompt-blocker -->\n",
        );
        assert!(blocked_review_order_already_answered(structured, &bodies));
        let merge_goal = [bodies[0].replace("REVIEW-CLEAN", "MERGED")];
        assert!(!blocked_review_order_already_answered(
            structured,
            &merge_goal
        ));
    }

    /// `#adversarialselfreview`: REVIEW-CLEAN that admits this cycle posted no
    /// plain COMMENTED review does not complete. A posted review, a review
    /// already on the head, a body that does not require that review, and a
    /// BLOCKED opening still do.
    #[test]
    fn review_clean_that_posted_no_commented_review_does_not_complete() {
        let bodies = vec![
            "/goal Bring the pull request to an independently review-clean head. The fresh reviewer posts exactly one plain COMMENTED review and must post that review on the exact head. Final states. Your final message must begin with exactly one of these lines: - `REVIEW-CLEAN head=<sha>`. - `BLOCKED <action> head=<sha>`.".to_string(),
        ];
        let declared = states(&["REVIEW-CLEAN", "BLOCKED"]);
        let posted_nothing = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-1 head=abc cycles=1\n\n\
             This run posted nothing because `gh api user` is the head author. An APPROVED review is already on that head.";
        assert!(review_clean_withheld_independent_review(
            posted_nothing,
            &bodies
        ));
        assert!(!hand_back_completes_goal_loop(
            posted_nothing,
            &declared,
            &bodies
        ));
        let no_second = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/13#pullrequestreview-2 head=def cycles=2\n\n\
             No second review was posted. This cycle did not post a review. `gh api user` is the head author.";
        assert!(!hand_back_completes_goal_loop(
            no_second, &declared, &bodies
        ));

        let posted = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-3 head=abc cycles=1\n\n\
             Posted one plain COMMENTED review on the exact head.";
        assert!(hand_back_completes_goal_loop(posted, &declared, &bodies));
        let both = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-4 head=abc cycles=1\n\n\
             This run posted nothing earlier. Posted one plain COMMENTED review on the exact head.";
        assert!(hand_back_completes_goal_loop(both, &declared, &bodies));
        let already = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-5 head=abc cycles=2\n\n\
             No second review was posted. The verdict-bearing plain COMMENTED review is already on the exact head.";
        assert!(hand_back_completes_goal_loop(already, &declared, &bodies));
        let author_only = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-6 head=abc cycles=1\n\n\
             `gh api user` is the head author.";
        assert!(hand_back_completes_goal_loop(
            author_only,
            &declared,
            &bodies
        ));
        let cannot_post = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-7 head=abc cycles=1\n\n\
             `gh api user` is the head author and that login cannot post.";
        assert!(!hand_back_completes_goal_loop(
            cannot_post,
            &declared,
            &bodies
        ));
        let refusing = "REVIEW-CLEAN https://github.com/sample-org/sample-repo/pull/12#pullrequestreview-8 head=abc cycles=1\n\n\
             Refusing the independent review because `gh api user` is the head author.";
        assert!(!hand_back_completes_goal_loop(refusing, &declared, &bodies));

        let other = vec![
            "/goal Bring the pull request to a review-clean remote head. Do not approve or dismiss a human review. Final states. Your final message must begin with exactly one of these lines: - `REVIEW-CLEAN head=<sha>`. - `BLOCKED <action> head=<sha>`.".to_string(),
        ];
        assert!(hand_back_completes_goal_loop(
            posted_nothing,
            &declared,
            &other
        ));
        let budget = "BLOCKED restore the hosted runner budget head=abc cycles=1\n\nThis run posted nothing.";
        assert!(hand_back_completes_goal_loop(budget, &declared, &bodies));
        assert!(item_mentions_adversarial_preset(
            "#fix-ci the #address then #adversarial-pr"
        ));
        assert!(!item_mentions_adversarial_preset("#address"));
        assert!(!item_mentions_adversarial_preset(
            "do not run `#adversarial-pr` in this note"
        ));
    }

    #[test]
    fn installed_presets_override_document_frontmatter_until_dropped() {
        let content = "---\nprompt_presets:\n  '#loop': 'plain body'\n---\n";
        assert!(head_final_states(content, "#loop").is_empty());
        let inherited = agent_doc_frontmatter::frontmatter::parse(&format!(
            "---\nprompt_presets:\n  '#loop': '{}'\n---\n",
            FOLDED_BODY.replace('\'', "''")
        ))
        .unwrap()
        .0
        .prompt_presets;
        {
            let _guard = InheritedPresetsGuard::install(&inherited);
            assert_eq!(
                head_final_states(content, "https://example.com/pull/1: #loop"),
                states(&["REVIEW-CLEAN", "BLOCKED"])
            );
        }
        assert!(head_final_states(content, "#loop").is_empty());
    }

    /// `#multiharnessreview`: REVIEW-CLEAN needs one receipt per named harness
    /// on the same target. BLOCKED does not. A missing roster, one harness,
    /// or `install_resolved` leaves the hand-back as it was.
    #[test]
    fn review_clean_requires_one_receipt_per_named_harness() {
        let raw = "---\nprompt_presets:\n  '#adversarial':\n    default: \"/goal Review. Final states. Your final message must begin with exactly one of these lines: - `REVIEW-CLEAN head=<sha>`. - `BLOCKED <action> head=<sha>`.\"\n    reviewers:\n      - claude\n      - codex\n---\n";
        let presets = agent_doc_frontmatter::frontmatter::parse(raw)
            .unwrap()
            .0
            .prompt_presets;
        let bodies = vec![presets.get("#adversarial").unwrap().clone()];
        let declared = states(&["REVIEW-CLEAN", "BLOCKED"]);
        let clean = "REVIEW-CLEAN head=abc1234 cycles=1";
        let covered = "REVIEW-CLEAN head=abc1234 cycles=1\n\
             - HARNESS-REVIEW claude tree=abc1234\n\
             HARNESS-REVIEW codex head=abc1234\n";
        let mixed = "REVIEW-CLEAN head=abc1234 cycles=1\n\
             HARNESS-REVIEW claude tree=abc1234\n\
             HARNESS-REVIEW codex head=def56789\n";
        let quoted = "REVIEW-CLEAN head=abc1234 cycles=1\n\
             > HARNESS-REVIEW claude tree=abc1234\n\
             > HARNESS-REVIEW codex tree=abc1234\n";
        let placeholder = "REVIEW-CLEAN head=abc1234 cycles=1\n\
             HARNESS-REVIEW claude tree=<sha>\n\
             HARNESS-REVIEW codex tree=abc1234\n";
        let blocked = "BLOCKED restore the hosted runner budget head=abc1234 cycles=1";
        {
            let _guard = InheritedPresetsGuard::install(&presets);
            assert!(
                !hand_back_completes_goal_loop(clean, &declared, &bodies),
                "REVIEW-CLEAN without receipts stays open"
            );
            assert!(hand_back_completes_goal_loop(covered, &declared, &bodies));
            assert!(!hand_back_completes_goal_loop(mixed, &declared, &bodies));
            assert!(!hand_back_completes_goal_loop(quoted, &declared, &bodies));
            assert!(!hand_back_completes_goal_loop(
                placeholder,
                &declared,
                &bodies
            ));
            assert!(hand_back_completes_goal_loop(blocked, &declared, &bodies));
        }
        assert!(
            hand_back_completes_goal_loop(clean, &declared, &bodies),
            "no installed roster does not gate"
        );
        {
            let _guard = InheritedPresetsGuard::install_resolved(resolved_presets(&presets));
            assert!(hand_back_completes_goal_loop(clean, &declared, &bodies));
        }
        {
            let _stage = StageReviewersGuard::install_from_rows(["#adversarial reviewers=claude"]);
            assert!(hand_back_completes_goal_loop(clean, &declared, &bodies));
        }
        {
            let _stage =
                StageReviewersGuard::install_from_rows(["#adversarial reviewers=claude+grok"]);
            assert!(!hand_back_completes_goal_loop(clean, &declared, &bodies));
            assert!(hand_back_completes_goal_loop(blocked, &declared, &bodies));
        }
    }
}
