//! Deterministic `#address` completion (`#addressproof`).
//!
//! `FIX-ON-HEAD` and `NO-WRITTEN-FIX` are the worker's claim. They are not
//! proof that the address changed the reviewed head or posted a review reply.
//! Completion reads an observation of the pull request. A worker hand-back is
//! never that observation. An independent validator's observation counts only
//! when the remote itself could not be read.
//!
//! "Nothing to address" is an observation too (`#noopaddress`): the current
//! head has no unresolved review thread, no changes-requested review, no
//! unanswered pull-request conversation comment (`#addressconversation`), and
//! no failing or unfinished required check. That read proves a no-op address, so
//! a no-op hand-back settles without an operator deleting its row.
//!
//! A review can ask for something other than code (`#addressproof`):
//! a pull-request description fix answered with a conversation comment. The
//! head stays put and the review thread has no reply, yet the address ran. A
//! changed pull-request description, or a new conversation comment from the
//! observing account, measured against this attempt's before observation, is
//! that observed effect. Neither counts without a before observation.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A GitHub pull request named by an `#address` item, plus the review thread
/// when the item names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressTarget {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub discussion_id: Option<u64>,
    pub review_id: Option<u64>,
}

impl AddressTarget {
    /// Stable key for one target. Discussion and review ids stay in the key so
    /// two threads on the same pull request do not share a baseline.
    pub fn key(&self) -> String {
        format!(
            "{}/{}/{}#d{}#r{}",
            self.owner,
            self.repo,
            self.number,
            self.discussion_id.unwrap_or(0),
            self.review_id.unwrap_or(0),
        )
    }

    /// The item names one review thread, so a reply on that thread is proof
    /// even when no earlier baseline was stored.
    pub fn thread_named(&self) -> bool {
        self.discussion_id.is_some() || self.review_id.is_some()
    }
}

/// One read of a pull request's head and the replies on its addressed thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressSnapshot {
    pub head_sha: String,
    pub reply_ids: Vec<u64>,
    /// Commit the addressed review comment is attached to, when the remote
    /// reported one. Used only when no earlier baseline exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_commit: Option<String>,
    /// `true` when the queue item named one discussion or review thread.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread_named: bool,
    /// The pull request's review state on `head_sha`, when the remote reported
    /// all of it (`#noopaddress`). `None` when it could not be read whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Boxed so an observation stays small (`clippy::large_enum_variant`).
    pub review_state: Option<Box<AddressReviewState>>,
    /// `#addressproof`: the description and the observing account's
    /// conversation comments. `None` on every observation stored before this
    /// field existed, so an old baseline never looks edited or answered.
    /// Boxed so an observation stays small (`clippy::large_enum_variant`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_effects: Option<Box<AddressAuthorEffects>>,
}

impl AddressSnapshot {
    /// Content hash of the pull-request description, when it was read.
    pub fn description_digest(&self) -> Option<&str> {
        self.author_effects
            .as_deref()?
            .description_digest
            .as_deref()
    }

    /// Ids of the observing account's conversation comments, when read whole.
    pub fn own_conversation_comment_ids(&self) -> Option<&[u64]> {
        self.author_effects
            .as_deref()?
            .own_conversation_comment_ids
            .as_deref()
    }
}

/// `#addressproof`: what an address that changes no code leaves on a
/// pull request. Each field is `None` when it was not read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressAuthorEffects {
    /// Content hash of the pull-request description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_digest: Option<String>,
    /// Ids of the pull-request conversation comments (issue comments) the
    /// observing account posted. `None` unless every page was read, so an
    /// existing comment never looks new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_conversation_comment_ids: Option<Vec<u64>>,
}

/// What still asks for work on one pull-request head (`#noopaddress`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressReviewState {
    /// Review threads that are not resolved.
    pub unresolved_threads: u64,
    /// A reviewer's latest opinionated review requests changes.
    pub changes_requested: bool,
    /// Required checks on the head that concluded in failure.
    pub failing_required_checks: u64,
    /// Required checks on the head that have not finished.
    pub pending_required_checks: u64,
    /// `#addressconversation`: plain pull-request conversation comments (issue
    /// comments, such as a bot review posted as a comment) from another
    /// account, posted after the head commit, that the pull-request author has
    /// not answered with a later comment. A review thread is not the only
    /// place review feedback lands.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unanswered_conversation_comments: u64,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

impl AddressReviewState {
    /// Nothing on this head asks for an address: no unresolved thread, no
    /// changes-requested review, no unanswered conversation comment, and
    /// every required check finished without failing.
    pub fn nothing_to_address(&self) -> bool {
        self.unresolved_threads == 0
            && !self.changes_requested
            && self.unanswered_conversation_comments == 0
            && self.failing_required_checks == 0
            && self.pending_required_checks == 0
    }
}

/// What the binary could read about an address target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressObservation {
    /// `baseline` is an earlier read, when one was stored before this check.
    Seen {
        baseline: Option<AddressSnapshot>,
        current: AddressSnapshot,
    },
    /// The remote could not be read. This is not a worker claim.
    Unseen,
    /// The exact admitted execution has no before observation. A current or
    /// historical remote read cannot establish that this execution caused it.
    MissingBaseline,
    /// `#pushedaddresseffect`: this exact worker generation has no usable
    /// before observation, but its queue lineage carries a verified `pushed`
    /// or `integrated` receipt, and that commit is the pull request's current
    /// head whenever the pull request can be read. The push is the effect.
    VerifiedPush { sha: String },
}

/// The fact that lets an `#address` run complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressProof {
    /// The pull-request head SHA changed.
    HeadChanged { from: String, to: String },
    /// A review reply was posted on the addressed thread.
    ReviewReply { reply_id: u64 },
    /// `#addressproof`: the observing account posted a pull-request
    /// conversation comment after the before observation.
    ConversationReply { comment_id: u64 },
    /// `#addressproof`: the pull-request description changed after the
    /// before observation.
    DescriptionChanged,
    /// The current head has nothing to address (`#noopaddress`): no
    /// unresolved review thread, no changes-requested review, no unanswered
    /// conversation comment (`#addressconversation`), and no failing
    /// or unfinished required check.
    NothingToAddress { head: String },
    /// `#pushedaddresseffect`: a verified lineage push of this generation.
    VerifiedPush { sha: String },
}

/// Whether an `#address` run may complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressCompletion {
    /// The observation shows a head change, a review reply, a conversation
    /// reply, a description edit, or nothing to address.
    Proven(AddressProof),
    /// The head is unchanged and no review reply was posted.
    NoEffect { head: String },
    /// The remote was not read, and no independent validator supplied a read.
    Unseen,
}

/// Facts installed for the strike and report decisions on this thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AddressEffectFacts {
    pub by_key: BTreeMap<String, AddressObservation>,
    /// Honored only for an [`AddressObservation::Unseen`] target.
    pub validator: Option<AddressObservation>,
}

thread_local! {
    static FACTS: RefCell<Option<AddressEffectFacts>> = const { RefCell::new(None) };
    static FORCED: RefCell<Option<AddressObservation>> = const { RefCell::new(None) };
}

/// Installs address observations until dropped. Nested installs restore the
/// previous facts.
#[derive(Debug)]
#[must_use]
pub struct AddressEffectGuard {
    previous: Option<AddressEffectFacts>,
}

impl AddressEffectGuard {
    pub fn install(facts: AddressEffectFacts) -> Self {
        let previous = FACTS.with(|slot| slot.borrow_mut().replace(facts));
        Self { previous }
    }

    /// One item's observation. An item that is not an address target is recorded
    /// under its own text so a missing parse cannot look proven.
    pub fn install_item(item: &str, observation: AddressObservation) -> Self {
        let mut by_key = BTreeMap::new();
        by_key.insert(address_prompt_revision(item), observation);
        Self::install(AddressEffectFacts {
            by_key,
            validator: None,
        })
    }
}

impl Drop for AddressEffectGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        FACTS.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Forces the observation `report-complete` reads, until dropped.
///
/// Tests use this instead of the network. Production leaves it unset and reads
/// the remote.
#[derive(Debug)]
#[must_use]
pub struct ForcedObservation {
    previous: Option<AddressObservation>,
}

impl ForcedObservation {
    pub fn install(observation: AddressObservation) -> Self {
        let previous = FORCED.with(|slot| slot.borrow_mut().replace(observation));
        Self { previous }
    }
}

impl Drop for ForcedObservation {
    fn drop(&mut self) {
        let previous = self.previous.take();
        FORCED.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// The observation a test forced onto this thread, if any.
pub fn forced_observation() -> Option<AddressObservation> {
    FORCED.with(|slot| slot.borrow().clone())
}

/// The pull-request target of an `#address` item, when it names one.
///
/// `#compositepreset`: the `#address` token is read through the document's
/// composite chains (`composites`, from
/// [`crate::composite_preset::composites`]), so a row that calls
/// `#address-adversarial-push` (authored `#address |> #adversarial | #push`)
/// is an address row exactly as the written chain is. The target and the
/// revision key still come from the row as written.
pub fn address_review_target(item: &str, composites: &[(String, String)]) -> Option<AddressTarget> {
    let lineage_end = [
        crate::document_queue::LATEST_REPLY_LABEL,
        crate::document_queue::PROMPT_TREE_HEADER,
    ]
    .iter()
    .filter_map(|label| item.find(&format!("\n{label}")))
    .min();
    let item = lineage_end.map_or(item, |at| &item[..at]);
    let chain = crate::composite_preset::expand_composite_presets(item, composites);
    if !crate::address_fix_on_head::item_mentions_address_preset(&chain) {
        return None;
    }
    let mut found = None;
    for target in pull_targets(item) {
        if target.thread_named() {
            return Some(target);
        }
        if found.is_none() {
            found = Some(target);
        }
    }
    found
}

/// Prompt lineage with queue-owned presentation stripped. Preserve the
/// semantic text and occurrence tokens used to distinguish repeated work.
pub fn address_prompt_revision(item: &str) -> String {
    // The newest operator reply changes the admitted instructions, even
    // though target selection still uses only the selected ancestry.
    let item = item
        .split_once(&format!("\n{}", crate::document_queue::PROMPT_TREE_HEADER))
        .map_or(item, |(without_tree, _)| without_tree);
    let work = agent_doc_document::queue_projection::strip_in_progress_marker(item.trim());
    let work = crate::document_queue::render_queue_effect_report_state_annotation(&work, None);
    let work = agent_doc_element_queue::strip_priority_markers(work.trim());
    crate::document_queue::without_binary_markers(work.trim())
}

/// True when a named address has no proved head change or reply.
/// `composites` are the document's composite chains (`#compositepreset`).
pub fn address_effect_unproven(item: &str, composites: &[(String, String)]) -> bool {
    address_completion_for_item(item, composites)
        .is_some_and(|completion| !matches!(completion, AddressCompletion::Proven(_)))
}

fn address_completion_for_item(
    item: &str,
    composites: &[(String, String)],
) -> Option<AddressCompletion> {
    let revision = address_prompt_revision(item);
    address_review_target(&revision, composites)?;
    Some(FACTS.with(|slot| {
        let facts = slot.borrow();
        let Some(facts) = facts.as_ref() else {
            return AddressCompletion::Unseen;
        };
        let Some(observation) = facts.by_key.get(&revision) else {
            return AddressCompletion::Unseen;
        };
        judge_address_completion(observation, facts.validator.as_ref())
    }))
}

/// Evaluate a concrete queue row using the same submitted lineage as admission.
pub fn queued_address_completion(content: &str, item: &str) -> Option<AddressCompletion> {
    let submitted = crate::queue_response::submitted_continuation_prompt(content, item, |_| false);
    address_completion_for_item(
        &submitted,
        &crate::goal_preset_terminal::effective_composites_for_content(content),
    )
}

pub fn queued_address_effect_unproven(content: &str, item: &str) -> bool {
    queued_address_completion(content, item)
        .is_some_and(|completion| !matches!(completion, AddressCompletion::Proven(_)))
}

/// Decide completion from a remote read.
///
/// `independent_validator` is used only when `observation` is
/// [`AddressObservation::Unseen`]. A seen read that shows no head change and
/// no review reply stays [`AddressCompletion::NoEffect`] even if the validator
/// claims otherwise.
pub fn judge_address_completion(
    observation: &AddressObservation,
    independent_validator: Option<&AddressObservation>,
) -> AddressCompletion {
    match observation {
        AddressObservation::Seen { baseline, current } => judge_seen(baseline.as_ref(), current),
        AddressObservation::MissingBaseline => AddressCompletion::Unseen,
        AddressObservation::VerifiedPush { sha } => {
            AddressCompletion::Proven(AddressProof::VerifiedPush { sha: sha.clone() })
        }
        AddressObservation::Unseen => match independent_validator {
            Some(AddressObservation::Seen { baseline, current }) => {
                judge_seen(baseline.as_ref(), current)
            }
            _ => AddressCompletion::Unseen,
        },
    }
}

fn judge_seen(baseline: Option<&AddressSnapshot>, current: &AddressSnapshot) -> AddressCompletion {
    if let Some(baseline) = baseline {
        if head_changed(&baseline.head_sha, &current.head_sha) {
            return AddressCompletion::Proven(AddressProof::HeadChanged {
                from: baseline.head_sha.clone(),
                to: current.head_sha.clone(),
            });
        }
        if let Some(reply_id) = new_reply(&baseline.reply_ids, &current.reply_ids) {
            return AddressCompletion::Proven(AddressProof::ReviewReply { reply_id });
        }
        if let (Some(before), Some(after)) = (
            baseline.own_conversation_comment_ids(),
            current.own_conversation_comment_ids(),
        ) && let Some(comment_id) = new_reply(before, after)
        {
            return AddressCompletion::Proven(AddressProof::ConversationReply { comment_id });
        }
        if let (Some(before), Some(after)) =
            (baseline.description_digest(), current.description_digest())
            && before != after
        {
            return AddressCompletion::Proven(AddressProof::DescriptionChanged);
        }
        return nothing_to_address(current);
    }
    if current.thread_named
        && let Some(reply_id) = current.reply_ids.iter().copied().min()
    {
        return AddressCompletion::Proven(AddressProof::ReviewReply { reply_id });
    }
    if current.thread_named
        && let Some(comment) = current.comment_commit.as_deref()
        && head_changed(comment, &current.head_sha)
    {
        return AddressCompletion::Proven(AddressProof::HeadChanged {
            from: comment.to_string(),
            to: current.head_sha.clone(),
        });
    }
    nothing_to_address(current)
}

/// `#noopaddress`: an unchanged head with no new reply completes only when the
/// same read shows nothing left to address on that head. The proof is the
/// remote state, not causation, so it needs no before observation.
fn nothing_to_address(current: &AddressSnapshot) -> AddressCompletion {
    let head = current.head_sha.trim();
    if !head.is_empty()
        && current
            .review_state
            .as_deref()
            .is_some_and(AddressReviewState::nothing_to_address)
    {
        return AddressCompletion::Proven(AddressProof::NothingToAddress {
            head: head.to_string(),
        });
    }
    AddressCompletion::NoEffect {
        head: current.head_sha.clone(),
    }
}

fn new_reply(baseline: &[u64], current: &[u64]) -> Option<u64> {
    current
        .iter()
        .copied()
        .filter(|id| !baseline.contains(id))
        .min()
}

fn head_changed(from: &str, to: &str) -> bool {
    let from = from.trim();
    let to = to.trim();
    !from.is_empty() && !to.is_empty() && !same_sha(from, to)
}

fn same_sha(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

fn pull_targets(item: &str) -> Vec<AddressTarget> {
    const PREFIX: &str = "https://github.com/";
    let mut targets = Vec::new();
    let mut rest = item;
    while let Some(offset) = rest.find(PREFIX) {
        let after = &rest[offset + PREFIX.len()..];
        if let Some(target) = one_pull_target(after) {
            targets.push(target);
        }
        rest = &rest[offset + PREFIX.len()..];
    }
    targets
}

fn one_pull_target(rest: &str) -> Option<AddressTarget> {
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind = parts.next()?;
    let number_and_tail = parts.next()?;
    if kind != "pull" || !github_slug(owner) || !github_slug(repo) {
        return None;
    }
    let digits = number_and_tail
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let number: u64 = number_and_tail[..digits].parse().ok()?;
    let tail = &number_and_tail[digits..];
    if tail
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    let (discussion_id, review_id) = fragment_ids(tail);
    Some(AddressTarget {
        owner: owner.to_string(),
        repo: repo.to_string(),
        number,
        discussion_id,
        review_id,
    })
}

fn fragment_ids(tail: &str) -> (Option<u64>, Option<u64>) {
    let discussion_id = fragment_number(tail, "discussion_r");
    let review_id = fragment_number(tail, "pullrequestreview-");
    (discussion_id, review_id)
}

fn fragment_number(tail: &str, marker: &str) -> Option<u64> {
    let start = tail.find(marker)? + marker.len();
    let digits = tail[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    tail[start..start + digits].parse().ok()
}

fn github_slug(part: &str) -> bool {
    let mut chars = part.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && part
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && !part.ends_with('.')
        && !part.contains("..")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: &str =
        "#address https://github.com/sample-org/sample-repo/pull/302#discussion_r4606896223";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn snap(head: &str, replies: &[u64], comment: Option<&str>) -> AddressSnapshot {
        AddressSnapshot {
            head_sha: head.to_string(),
            reply_ids: replies.to_vec(),
            comment_commit: comment.map(str::to_string),
            thread_named: true,
            review_state: None,
            author_effects: None,
        }
    }

    fn clean() -> AddressReviewState {
        AddressReviewState::default()
    }

    fn seen(baseline: Option<AddressSnapshot>, current: AddressSnapshot) -> AddressObservation {
        AddressObservation::Seen { baseline, current }
    }

    #[test]
    fn a_discussion_address_parses_its_thread() {
        let target = address_review_target(ITEM, &[]).expect("discussion address");
        assert_eq!(target.owner, "sample-org");
        assert_eq!(target.repo, "sample-repo");
        assert_eq!(target.number, 302);
        assert_eq!(target.discussion_id, Some(4_606_896_223));
        assert_eq!(target.review_id, None);
        assert!(target.thread_named());
        assert!(address_review_target("do [#other]", &[]).is_none());
        assert!(
            address_review_target(
                "#adversarial-pr https://github.com/sample-org/sample-repo/pull/302",
                &[]
            )
            .is_none()
        );
    }

    /// `#compositepreset`: a row that calls a composite preset whose authored
    /// chain calls `#address` is an address row, so an observation with no
    /// head change, no reply and no clean review state leaves it unproven.
    /// Read by its literal tokens, `#address-adversarial-push` named no
    /// `#address` and skipped the before/after proof entirely.
    #[test]
    fn a_composite_address_row_needs_the_remote_effect_proof() {
        let composites = vec![
            (
                "#address-adversarial-push".to_string(),
                "#address |> #adversarial | #push".to_string(),
            ),
            (
                "#adversarial-push".to_string(),
                "#adversarial | #push".to_string(),
            ),
        ];
        let item = "https://github.com/sample-org/sample-repo/pull/533: #address-adversarial-push";
        assert!(address_review_target(item, &[]).is_none());
        let target = address_review_target(item, &composites).expect("composite address row");
        assert_eq!(target.number, 533);
        assert!(
            address_review_target(
                "https://github.com/sample-org/sample-repo/pull/533: #adversarial-push",
                &composites
            )
            .is_none(),
            "a composite that does not chain #address is not an address row"
        );
        assert!(
            address_review_target(
                "https://github.com/sample-org/sample-repo/pull/533: `#address-adversarial-push`",
                &composites
            )
            .is_none(),
            "a code-span mention is not a call"
        );
        assert!(address_effect_unproven(item, &composites));
        let unchanged = seen(
            Some(snap(HEAD, &[], Some(HEAD))),
            snap(HEAD, &[], Some(HEAD)),
        );
        let _guard = AddressEffectGuard::install_item(item, unchanged);
        assert!(address_effect_unproven(item, &composites));
        let content = concat!(
            "---\npresets:\n",
            "  '#address': 'Address every actionable review item.'\n",
            "  '#adversarial': 'Review it.'\n",
            "  '#push': 'Commit and push.'\n",
            "  '#address-adversarial-push': '#address |> #adversarial | #push'\n",
            "---\n",
        );
        assert!(matches!(
            queued_address_completion(content, item),
            Some(AddressCompletion::NoEffect { .. })
        ));
    }

    #[test]
    fn no_commit_and_no_reply_does_not_complete() {
        let current = snap(HEAD, &[], Some(HEAD));
        let same = seen(Some(snap(HEAD, &[], Some(HEAD))), current.clone());
        assert_eq!(
            judge_address_completion(&same, None),
            AddressCompletion::NoEffect {
                head: HEAD.to_string()
            }
        );
        let first_sight = seen(None, current);
        assert_eq!(
            judge_address_completion(&first_sight, None),
            AddressCompletion::NoEffect {
                head: HEAD.to_string()
            }
        );
        let item = ITEM;
        assert!(address_effect_unproven(item, &[]));
        let _guard = AddressEffectGuard::install_item(item, same);
        assert!(
            address_effect_unproven(item, &[]),
            "a receipt-shaped claim is not installed here; the seen read has no effect"
        );
    }

    #[test]
    fn a_changed_head_completes() {
        let observation = seen(Some(snap(HEAD, &[], None)), snap(NEXT, &[], None));
        assert_eq!(
            judge_address_completion(&observation, None),
            AddressCompletion::Proven(AddressProof::HeadChanged {
                from: HEAD.to_string(),
                to: NEXT.to_string(),
            })
        );
        let _guard = AddressEffectGuard::install_item(ITEM, observation);
        assert!(!address_effect_unproven(ITEM, &[]));
    }

    #[test]
    fn a_posted_review_reply_completes() {
        let observation = seen(Some(snap(HEAD, &[], None)), snap(HEAD, &[99], None));
        assert_eq!(
            judge_address_completion(&observation, None),
            AddressCompletion::Proven(AddressProof::ReviewReply { reply_id: 99 })
        );
        let first_sight = seen(None, snap(HEAD, &[99], Some(HEAD)));
        assert_eq!(
            judge_address_completion(&first_sight, None),
            AddressCompletion::Proven(AddressProof::ReviewReply { reply_id: 99 })
        );
    }

    #[test]
    fn a_head_that_moved_past_the_review_comment_completes_without_a_baseline() {
        let observation = seen(None, snap(NEXT, &[], Some(HEAD)));
        assert_eq!(
            judge_address_completion(&observation, None),
            AddressCompletion::Proven(AddressProof::HeadChanged {
                from: HEAD.to_string(),
                to: NEXT.to_string(),
            })
        );
    }

    #[test]
    fn an_unseen_remote_does_not_complete_unless_a_validator_saw_the_effect() {
        assert_eq!(
            judge_address_completion(&AddressObservation::Unseen, None),
            AddressCompletion::Unseen
        );
        let lying = seen(Some(snap(HEAD, &[], None)), snap(NEXT, &[], None));
        let seen_idle = seen(Some(snap(HEAD, &[], None)), snap(HEAD, &[], Some(HEAD)));
        assert_eq!(
            judge_address_completion(&seen_idle, Some(&lying)),
            AddressCompletion::NoEffect {
                head: HEAD.to_string()
            },
            "a validator does not override a remote read that shows no effect"
        );
        assert_eq!(
            judge_address_completion(&AddressObservation::Unseen, Some(&lying)),
            AddressCompletion::Proven(AddressProof::HeadChanged {
                from: HEAD.to_string(),
                to: NEXT.to_string(),
            })
        );
        let idle_validator = seen(Some(snap(HEAD, &[], None)), snap(HEAD, &[], None));
        assert_eq!(
            judge_address_completion(&AddressObservation::Unseen, Some(&idle_validator)),
            AddressCompletion::NoEffect {
                head: HEAD.to_string()
            }
        );
    }

    #[test]
    fn a_pull_request_without_a_named_thread_needs_a_baseline_delta() {
        let mut current = snap(NEXT, &[7], Some(HEAD));
        current.thread_named = false;
        let first_sight = seen(None, current.clone());
        assert_eq!(
            judge_address_completion(&first_sight, None),
            AddressCompletion::NoEffect {
                head: NEXT.to_string()
            },
            "an existing reply or an old commit is not proof for a whole pull request"
        );
        let moved = seen(
            Some(snap(HEAD, &[], None)),
            AddressSnapshot {
                thread_named: false,
                ..current
            },
        );
        assert!(matches!(
            judge_address_completion(&moved, None),
            AddressCompletion::Proven(AddressProof::HeadChanged { .. })
        ));
    }

    /// `#noopaddress`: a no-op address on a head with nothing to address is a
    /// provable agent outcome. sdk-dev `#address` under PR #389 (2026-11-23)
    /// requeued forever because its no-op hand-back had no head change and no
    /// review reply, and the agent told the operator to delete the row.
    #[test]
    fn a_clean_head_proves_nothing_to_address() {
        let mut current = snap(HEAD, &[], Some(HEAD));
        current.review_state = Some(Box::new(clean()));
        for baseline in [Some(snap(HEAD, &[], Some(HEAD))), None] {
            let observation = seen(baseline, current.clone());
            assert_eq!(
                judge_address_completion(&observation, None),
                AddressCompletion::Proven(AddressProof::NothingToAddress {
                    head: HEAD.to_string()
                })
            );
            let _guard = AddressEffectGuard::install_item(ITEM, observation);
            assert!(!address_effect_unproven(ITEM, &[]));
        }
        let mut whole_pr = current.clone();
        whole_pr.thread_named = false;
        assert!(matches!(
            judge_address_completion(&seen(None, whole_pr), None),
            AddressCompletion::Proven(AddressProof::NothingToAddress { .. })
        ));
    }

    #[test]
    fn remaining_review_work_keeps_a_no_op_address_open() {
        let dirty = [
            AddressReviewState {
                unresolved_threads: 1,
                ..clean()
            },
            AddressReviewState {
                changes_requested: true,
                ..clean()
            },
            AddressReviewState {
                failing_required_checks: 1,
                ..clean()
            },
            AddressReviewState {
                pending_required_checks: 1,
                ..clean()
            },
            AddressReviewState {
                unanswered_conversation_comments: 1,
                ..clean()
            },
        ];
        for state in dirty {
            let mut current = snap(HEAD, &[], Some(HEAD));
            current.review_state = Some(Box::new(state.clone()));
            let observation = seen(Some(snap(HEAD, &[], Some(HEAD))), current);
            assert_eq!(
                judge_address_completion(&observation, None),
                AddressCompletion::NoEffect {
                    head: HEAD.to_string()
                },
                "{state:?} still asks for work"
            );
        }
        let unread = seen(Some(snap(HEAD, &[], None)), snap(HEAD, &[], None));
        assert!(matches!(
            judge_address_completion(&unread, None),
            AddressCompletion::NoEffect { .. }
        ));
    }

    /// `#addressproof`: haiven-sdk PR #539. A review that asks only
    /// for a description fix is addressed by republishing the description and
    /// answering in the conversation. The head and the changes-requested
    /// review do not move, so the before/after delta on the description or
    /// the observing account's conversation comments is the effect.
    #[test]
    fn a_description_edit_or_conversation_reply_after_the_baseline_completes() {
        let requested = || {
            Some(Box::new(AddressReviewState {
                changes_requested: true,
                ..clean()
            }))
        };
        let pr = |digest: Option<&str>, own: Option<&[u64]>| AddressSnapshot {
            thread_named: false,
            review_state: requested(),
            author_effects: Some(Box::new(AddressAuthorEffects {
                description_digest: digest.map(str::to_string),
                own_conversation_comment_ids: own.map(<[u64]>::to_vec),
            })),
            ..snap(HEAD, &[], None)
        };
        let before = pr(Some("d1"), Some(&[10]));
        assert_eq!(
            judge_address_completion(
                &seen(Some(before.clone()), pr(Some("d1"), Some(&[10, 42]))),
                None
            ),
            AddressCompletion::Proven(AddressProof::ConversationReply { comment_id: 42 })
        );
        assert_eq!(
            judge_address_completion(
                &seen(Some(before.clone()), pr(Some("d2"), Some(&[10]))),
                None
            ),
            AddressCompletion::Proven(AddressProof::DescriptionChanged)
        );
        let unchanged = seen(Some(before.clone()), pr(Some("d1"), Some(&[10])));
        assert_eq!(
            judge_address_completion(&unchanged, None),
            AddressCompletion::NoEffect {
                head: HEAD.to_string()
            },
            "an attempt that changed nothing observable still does not complete"
        );
        let item = "https://github.com/sample-org/sample-sdk/pull/539: #address";
        let _guard = AddressEffectGuard::install_item(item, unchanged);
        assert!(address_effect_unproven(item, &[]));
        // Without a before observation of the same field, nothing is
        // attributable to this attempt.
        for (baseline, current) in [
            (pr(None, None), pr(Some("d2"), Some(&[10, 42]))),
            (pr(Some("d1"), Some(&[10])), pr(None, None)),
        ] {
            assert!(matches!(
                judge_address_completion(&seen(Some(baseline), current), None),
                AddressCompletion::NoEffect { .. }
            ));
        }
        assert!(matches!(
            judge_address_completion(&seen(None, pr(Some("d2"), Some(&[10, 42]))), None),
            AddressCompletion::NoEffect { .. }
        ));
    }

    #[test]
    fn a_snapshot_without_review_state_keeps_its_stored_shape() {
        let json = serde_json::to_string(&snap(HEAD, &[], None)).unwrap();
        assert!(!json.contains("review_state"), "{json}");
        let old: AddressSnapshot =
            serde_json::from_str(&format!("{{\"head_sha\":\"{HEAD}\",\"reply_ids\":[]}}")).unwrap();
        assert_eq!(old.review_state, None);
        assert_eq!(old.author_effects, None);
        assert_eq!(old.description_digest(), None);
        assert!(!json.contains("author_effects"), "{json}");
    }
}
