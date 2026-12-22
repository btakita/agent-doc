//! Pull-request / merge-request workflow status (`#prstatusmarker`).
//!
//! One status names what a change request needs next. It is derived from a
//! forge observation ([`ChangeObservation`]) by precedence, and written as
//! one `%% <status> %%` child comment of a pull-request queue tree.
//!
//! | status | marker | meaning |
//! |---|---|---|
//! | [`ChangeStatus::Merged`] | `%% merged %%` | merged |
//! | [`ChangeStatus::Closed`] | `%% closed %%` | closed without merging |
//! | [`ChangeStatus::Draft`] | `%% draft %%` | open, marked draft |
//! | [`ChangeStatus::ChangesRequested`] | `%% changes requested %%` | a reviewer requested changes that are not yet addressed |
//! | [`ChangeStatus::ReviewRequested`] | `%% review requested %%` | changes were requested, later commits exist, and the review threads are resolved |
//! | [`ChangeStatus::UnresolvedThreads`] | `%% unresolved threads %%` | review threads are still open |
//! | [`ChangeStatus::Approved`] | `%% approved %%` | approved, nothing unresolved |
//! | [`ChangeStatus::ReviewRequired`] | `%% review required %%` | a required review or approval is missing |
//! | [`ChangeStatus::Open`] | `%% open %%` | open, no review requirement or verdict |
//!
//! Precedence is the table order: the first status whose condition holds
//! wins. A terminal lifecycle beats every review state, a draft is not yet
//! asking for review, and anything left to address (requested changes, then
//! unresolved threads) beats an approval. Once later commits exist and no
//! review thread is unresolved, a changes-requested decision is review
//! requested: the next step is the re-review, not another address.

use serde::{Deserialize, Serialize};

/// The workflow status of one pull request or merge request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Merged,
    Closed,
    Draft,
    ChangesRequested,
    ReviewRequested,
    UnresolvedThreads,
    Approved,
    ReviewRequired,
    Open,
}

impl ChangeStatus {
    /// Every status, in precedence order.
    pub const ALL: [Self; 9] = [
        Self::Merged,
        Self::Closed,
        Self::Draft,
        Self::ChangesRequested,
        Self::ReviewRequested,
        Self::UnresolvedThreads,
        Self::Approved,
        Self::ReviewRequired,
        Self::Open,
    ];

    /// The marker spelling (`changes requested`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Draft => "draft",
            Self::ChangesRequested => "changes requested",
            Self::ReviewRequested => "review requested",
            Self::UnresolvedThreads => "unresolved threads",
            Self::Approved => "approved",
            Self::ReviewRequired => "review required",
            Self::Open => "open",
        }
    }

    /// Merged and closed never change on their own.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Closed)
    }

    /// The `%% <status> %%` comment body.
    pub fn marker(self) -> String {
        format!("%% {} %%", self.as_str())
    }

    /// The status a spelling names: the marker spelling in any case, with
    /// `-`, `_` or spaces between words, plus the aliases an operator may
    /// type (`unapproved`, `review items`, `awaiting review`, `wip`, ...), so
    /// a hand-written marker is recognized and replaced in place.
    pub fn parse(text: &str) -> Option<Self> {
        let words: Vec<String> = text
            .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
            .filter(|word| !word.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        let key = words.join(" ");
        Some(match key.as_str() {
            "merged" => Self::Merged,
            "closed" => Self::Closed,
            "draft" | "wip" => Self::Draft,
            "changes requested" | "requested changes" => Self::ChangesRequested,
            "review requested" | "re review" | "rereview" => Self::ReviewRequested,
            "unresolved threads" | "unresolved" | "review items" | "unresolved discussions" => {
                Self::UnresolvedThreads
            }
            "approved" => Self::Approved,
            "review required" | "unapproved" | "awaiting review" | "needs review" => {
                Self::ReviewRequired
            }
            "open" | "opened" => Self::Open,
            _ => return None,
        })
    }

    /// The status a status comment body (`%% merged %%`) names.
    pub fn parse_comment(body: &str) -> Option<Self> {
        let inner = body.trim().strip_prefix("%%")?.strip_suffix("%%")?;
        Self::parse(inner)
    }
}

/// Whether a change request is open, merged, or closed unmerged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeLifecycle {
    Open,
    Merged,
    Closed,
}

/// The overall review verdict a forge reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

/// One forge observation of a change request: the inputs
/// [`ChangeObservation::status`] derives the status from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeObservation {
    pub lifecycle: ChangeLifecycle,
    #[serde(default)]
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ReviewDecision>,
    /// At least one review thread (GitHub) or resolvable discussion
    /// (GitLab) is unresolved.
    #[serde(default)]
    pub unresolved_threads: bool,
    /// The head commit differs from the commit of every current
    /// changes-requested review, so later changes exist. False when the
    /// lookup cannot see those commits. With
    /// [`ReviewDecision::ChangesRequested`] and no unresolved threads, the
    /// status is [`ChangeStatus::ReviewRequested`].
    #[serde(default)]
    pub head_moved_since_changes_requested: bool,
    /// Head branch (`headRefName` / `source_branch`). Absent when the lookup
    /// did not report one. Not `Copy`: a branch name is owned text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Request title (`title`). Absent when the lookup did not report one
    /// that can be shown inside a `%% %%` comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl ChangeObservation {
    /// An observation that knows only the lifecycle.
    pub const fn lifecycle_only(lifecycle: ChangeLifecycle) -> Self {
        Self {
            lifecycle,
            draft: false,
            decision: None,
            unresolved_threads: false,
            head_moved_since_changes_requested: false,
            branch: None,
            title: None,
        }
    }

    /// The status by precedence (see the module table).
    pub fn status(&self) -> ChangeStatus {
        match self.lifecycle {
            ChangeLifecycle::Merged => return ChangeStatus::Merged,
            ChangeLifecycle::Closed => return ChangeStatus::Closed,
            ChangeLifecycle::Open => {}
        }
        if self.draft {
            return ChangeStatus::Draft;
        }
        if self.decision == Some(ReviewDecision::ChangesRequested) {
            // Later commits with nothing left unresolved mean the change
            // request was addressed. The review decision stays
            // CHANGES_REQUESTED until a reviewer looks again.
            if self.head_moved_since_changes_requested && !self.unresolved_threads {
                return ChangeStatus::ReviewRequested;
            }
            return ChangeStatus::ChangesRequested;
        }
        if self.unresolved_threads {
            return ChangeStatus::UnresolvedThreads;
        }
        match self.decision {
            Some(ReviewDecision::Approved) => ChangeStatus::Approved,
            Some(ReviewDecision::ReviewRequired) => ChangeStatus::ReviewRequired,
            Some(ReviewDecision::ChangesRequested) | None => ChangeStatus::Open,
        }
    }
}

/// The inner text of a one-line `%% note %%` comment, if it has one.
pub fn comment_inner(body: &str) -> Option<&str> {
    let body = body.trim();
    let inner = body.strip_prefix("%%")?.strip_suffix("%%")?.trim();
    if inner.is_empty() || inner.contains('\n') || inner.contains("%%") {
        return None;
    }
    Some(inner)
}

/// Whether `name` is a single git ref we can show unchanged inside `%% %%`.
///
/// Status words and `parked` are refused: those comments already hold a
/// parent or name a workflow status, so a branch of the same spelling must
/// not be written as a second meaning.
pub fn display_branch(name: &str) -> Option<&str> {
    let name = name.trim();
    if !is_branch_name(name)
        || name.eq_ignore_ascii_case("parked")
        || ChangeStatus::parse(name).is_some()
    {
        return None;
    }
    Some(name)
}

/// `%% <branch> %%` for a [`display_branch`] name.
pub fn branch_marker(name: &str) -> Option<String> {
    display_branch(name).map(|name| format!("%% {name} %%"))
}

/// Whether `body` is a branch-name comment (`%% feat/add-thing %%`).
pub fn comment_is_branch_marker(body: &str) -> bool {
    comment_inner(body).and_then(display_branch).is_some()
}

/// Trailing mark on a binary-owned title comment, so a title rewrite is
/// bookkeeping in the prompt diff and not an operator note.
pub const PR_TITLE_MARK: &str = "<!-- agent-doc:pr-title -->";

/// Whether `title` can be shown unchanged inside `%% %%`.
///
/// Status words, `parked`, and `author:` notes already name something else.
/// A newline, `%%`, or `<!--` would break the comment.
pub fn display_title(title: &str) -> Option<&str> {
    let title = title.trim();
    if title.is_empty()
        || title.len() > 512
        || title.contains(['\n', '\r'])
        || title.contains("%%")
        || title.contains("<!--")
        || title.eq_ignore_ascii_case("parked")
        || title.to_ascii_lowercase().starts_with("author:")
        || ChangeStatus::parse(title).is_some()
    {
        return None;
    }
    Some(title)
}

/// `%% <title> %% <!-- agent-doc:pr-title -->` for a [`display_title`].
pub fn title_marker(title: &str) -> Option<String> {
    display_title(title).map(|title| format!("%% {title} %% {PR_TITLE_MARK}"))
}

/// The title inside a binary-owned title comment, if `body` is one.
///
/// A claim marker, a strike, a tree-delete glyph, a trailing `⟦effect:N⟧`,
/// and a trailing generated `[#q-…]` are projection, not the comment. The
/// mark may also sit inside the `%% %%` pair. The title is read after those
/// strips, so a title that itself starts with a lifecycle glyph stays intact.
pub fn title_comment_inner(body: &str) -> Option<&str> {
    let normalized = title_comment_payload(body);
    title_comment_inner_exact(normalized).or_else(|| title_comment_inner_mark_inside(normalized))
}

fn title_comment_inner_exact(body: &str) -> Option<&str> {
    let bare = body.trim().strip_suffix(PR_TITLE_MARK)?.trim();
    // `%% title %% [#q-…] <!-- mark -->`: the id sits between the comment
    // and the mark, so it is still there after the mark is removed.
    let bare = strip_title_annotations(bare);
    comment_inner(bare).and_then(display_title)
}

/// `%% <title> <!-- agent-doc:pr-title --> %%`.
fn title_comment_inner_mark_inside(body: &str) -> Option<&str> {
    let body = body.trim();
    let rest = body.strip_prefix("%%")?.trim_start();
    let (title, after) = rest.split_once(PR_TITLE_MARK)?;
    if after.trim() != "%%" {
        return None;
    }
    display_title(title.trim())
}

/// Title-comment bytes with claim, strike, heading, and trailing-id projection removed.
fn title_comment_payload(body: &str) -> &str {
    let mut text = body.trim();
    for _ in 0..4 {
        let next = strip_title_annotations(text);
        let next = strip_note_heading(next);
        let next = crate::subprompts::unwrap_struck_parent(next).trim();
        let next = strip_title_annotations(next);
        let next = strip_note_heading(next);
        let next = crate::strip_attempt_projection_prefix(next).trim();
        let next = strip_note_heading(next);
        let next = strip_title_annotations(next);
        if next.len() == text.len() {
            return next;
        }
        text = next;
    }
    text
}

/// A nested `### ` heading is presentation, the same as a top-level one.
fn strip_note_heading(text: &str) -> &str {
    text.trim().strip_prefix("### ").unwrap_or(text).trim()
}

fn strip_title_annotations(text: &str) -> &str {
    let mut text = text.trim();
    for _ in 0..4 {
        let next = strip_one_title_annotation(text);
        if next.len() == text.len() {
            break;
        }
        text = next.trim();
    }
    text
}

fn strip_one_title_annotation(text: &str) -> &str {
    if let Some(work) = text.strip_suffix('⟧')
        && let Some((head, raw)) = work.rsplit_once(" ⟦effect:")
        && !raw.is_empty()
        && raw.bytes().all(|byte| byte.is_ascii_digit())
    {
        return head.trim_end();
    }
    if let Some((work, annotation)) = text.rsplit_once(" [#")
        && let Some(id) = annotation.strip_suffix(']')
        && id.starts_with("q-")
        && !work.trim().is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return work.trim_end();
    }
    text
}

/// Whether `body` is a binary-owned title comment.
pub fn comment_is_title_marker(body: &str) -> bool {
    title_comment_inner(body).is_some()
}

/// Whether `body` is a list comment after one layer of queue projection.
///
/// A `%% %%` note, a title comment, and any row that still carries
/// [`PR_TITLE_MARK`] stay comments when a claim glyph, a strike, a tree-delete
/// glyph, a `### ` heading, or a trailing `[#q-…]` is wrapped around them.
/// `📥 real work` and `~~real work~~` stay work: peeling that projection does
/// not leave a comment.
pub fn comment_is_projected_note(body: &str) -> bool {
    note_after_projection(body.trim(), 0)
}

fn note_after_projection(text: &str, depth: u8) -> bool {
    if text.is_empty() || depth > 6 {
        return false;
    }
    if text.contains(PR_TITLE_MARK) || text.contains("&lt;!-- agent-doc:pr-title --&gt;") {
        return true;
    }
    if text.len() >= 4 && text.starts_with("%%") && text.ends_with("%%") {
        return true;
    }
    if comment_is_title_marker(text) {
        return true;
    }
    let next = peel_one_note_layer(text);
    if next.len() < text.len() {
        return note_after_projection(next, depth + 1);
    }
    false
}

/// One presentation wrapper off `text`. Unchanged when `text` has none.
fn peel_one_note_layer(text: &str) -> &str {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("### ") {
        return rest.trim();
    }
    let unstruck = crate::subprompts::unwrap_struck_parent(text);
    if unstruck.len() < text.len() {
        return unstruck.trim();
    }
    let projected = crate::strip_attempt_projection_prefix(text).trim();
    if projected.len() < text.len() {
        return projected;
    }
    strip_title_annotations(text)
}

fn is_branch_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.contains("//")
        || name.contains("..")
        || name.contains("@{")
        || name.contains("%%")
    {
        return false;
    }
    !name.chars().any(|ch| {
        ch.is_whitespace()
            || ch.is_control()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> ChangeObservation {
        ChangeObservation::lifecycle_only(ChangeLifecycle::Open)
    }

    #[test]
    fn prstatusmarker_precedence() {
        let all = ChangeObservation {
            lifecycle: ChangeLifecycle::Open,
            draft: true,
            decision: Some(ReviewDecision::ChangesRequested),
            unresolved_threads: true,
            head_moved_since_changes_requested: false,
            branch: None,
            title: None,
        };
        assert_eq!(all.status(), ChangeStatus::Draft);
        assert_eq!(
            ChangeObservation {
                lifecycle: ChangeLifecycle::Merged,
                ..all.clone()
            }
            .status(),
            ChangeStatus::Merged
        );
        assert_eq!(
            ChangeObservation {
                lifecycle: ChangeLifecycle::Closed,
                ..all.clone()
            }
            .status(),
            ChangeStatus::Closed
        );
        let ready = ChangeObservation {
            draft: false,
            ..all
        };
        assert_eq!(ready.status(), ChangeStatus::ChangesRequested);
        let addressed = ChangeObservation {
            unresolved_threads: false,
            head_moved_since_changes_requested: true,
            ..ready.clone()
        };
        assert_eq!(addressed.status(), ChangeStatus::ReviewRequested);
        let same_head = ChangeObservation {
            head_moved_since_changes_requested: false,
            ..addressed.clone()
        };
        assert_eq!(same_head.status(), ChangeStatus::ChangesRequested);
        let threads_still_open = ChangeObservation {
            unresolved_threads: true,
            ..addressed
        };
        assert_eq!(threads_still_open.status(), ChangeStatus::ChangesRequested);
        let approved_with_threads = ChangeObservation {
            decision: Some(ReviewDecision::Approved),
            ..ready
        };
        assert_eq!(
            approved_with_threads.status(),
            ChangeStatus::UnresolvedThreads
        );
        let approved = ChangeObservation {
            unresolved_threads: false,
            ..approved_with_threads
        };
        assert_eq!(approved.status(), ChangeStatus::Approved);
        let required = ChangeObservation {
            decision: Some(ReviewDecision::ReviewRequired),
            ..approved
        };
        assert_eq!(required.status(), ChangeStatus::ReviewRequired);
        assert_eq!(open().status(), ChangeStatus::Open);
    }

    #[test]
    fn prstatusmarker_spellings_round_trip_and_aliases_parse() {
        for status in ChangeStatus::ALL {
            assert_eq!(ChangeStatus::parse_comment(&status.marker()), Some(status));
            assert_eq!(
                ChangeStatus::parse(&status.as_str().to_ascii_uppercase().replace(' ', "-")),
                Some(status)
            );
        }
        assert_eq!(
            ChangeStatus::parse_comment("%%unapproved%%"),
            Some(ChangeStatus::ReviewRequired)
        );
        assert_eq!(
            ChangeStatus::parse_comment("%% re-review %%"),
            Some(ChangeStatus::ReviewRequested)
        );
        assert_eq!(
            ChangeStatus::parse("rereview"),
            Some(ChangeStatus::ReviewRequested)
        );
        assert_eq!(
            ChangeStatus::parse("review required"),
            Some(ChangeStatus::ReviewRequired)
        );
        assert_eq!(
            ChangeStatus::parse_comment("%% review items %%"),
            Some(ChangeStatus::UnresolvedThreads)
        );
        assert_eq!(ChangeStatus::parse_comment("%% open the PR %%"), None);
        assert_eq!(ChangeStatus::parse_comment("open"), None);
    }

    #[test]
    fn prstatusmarker_branch_marker_keeps_a_ref_and_refuses_sentinels() {
        assert_eq!(display_branch("feat/add-thing"), Some("feat/add-thing"));
        assert_eq!(
            branch_marker("feat/add-thing").as_deref(),
            Some("%% feat/add-thing %%")
        );
        assert!(comment_is_branch_marker("%% feat/add-thing %%"));
        assert_eq!(display_branch("parked"), None);
        assert_eq!(display_branch("merged"), None);
        assert_eq!(display_branch("changes requested"), None);
        assert_eq!(display_branch("review-requested"), None);
        assert_eq!(display_branch("feat: add thing"), None);
        assert_eq!(display_branch(""), None);
        assert!(!comment_is_branch_marker("%% author: someone %%"));
        assert!(!comment_is_branch_marker("%% parked %%"));
    }

    #[test]
    fn prstatusmarker_title_marker_keeps_the_title_and_refuses_sentinels() {
        assert_eq!(
            display_title("  feat: add widgets  "),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_marker("feat: add widgets").as_deref(),
            Some("%% feat: add widgets %% <!-- agent-doc:pr-title -->")
        );
        assert_eq!(
            title_comment_inner("%% feat: add widgets %% <!-- agent-doc:pr-title -->"),
            Some("feat: add widgets")
        );
        assert!(comment_is_title_marker(
            "%% feat: add widgets %% <!-- agent-doc:pr-title -->"
        ));
        assert_eq!(
            title_comment_inner("📥 %% feat: add widgets %% <!-- agent-doc:pr-title -->"),
            Some("feat: add widgets")
        );
        assert!(comment_is_title_marker(
            "👀 [#subagent:worker#1] %% feat: add widgets %% <!-- agent-doc:pr-title -->"
        ));
        assert_eq!(
            title_comment_inner("%% 📥 keep %% <!-- agent-doc:pr-title -->"),
            Some("📥 keep")
        );
        assert_eq!(
            title_comment_inner("~~%% feat: add widgets %% <!-- agent-doc:pr-title -->~~"),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner("~~🗑️ %% feat: add widgets %% <!-- agent-doc:pr-title -->~~"),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner(
                "📥 %% feat: add widgets %% <!-- agent-doc:pr-title --> [#q-0123456789ab]"
            ),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner(
                "~~%% feat: add widgets %% <!-- agent-doc:pr-title --> [#q-abcdef012345]~~"
            ),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner(
                "~~%% feat: add widgets %% <!-- agent-doc:pr-title --> ⟦effect:1⟧ [#q-111122223333]~~"
            ),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner("%% feat: add widgets <!-- agent-doc:pr-title --> %%"),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner(
                "%% feat: add widgets %% [#q-0123456789ab] <!-- agent-doc:pr-title -->"
            ),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner("### %% feat: add widgets %% <!-- agent-doc:pr-title -->"),
            Some("feat: add widgets")
        );
        assert_eq!(
            title_comment_inner("~~### %% feat: add widgets %% <!-- agent-doc:pr-title -->~~"),
            Some("feat: add widgets")
        );
        assert!(!comment_is_title_marker("%% feat: add widgets %%"));
        assert!(!comment_is_title_marker("📥 %% feat: add widgets %%"));
        assert!(!comment_is_title_marker("~~%% feat: add widgets %%~~"));
        assert!(comment_is_projected_note("📥 %% feat: add widgets %%"));
        assert!(comment_is_projected_note("~~🗑️ %% feat: add widgets %%~~"));
        assert!(comment_is_projected_note(
            "~~%% feat: add widgets %% [#q-abcdef012345]~~"
        ));
        assert!(comment_is_projected_note(
            "https://gitlab.example/group/project/-/merge_requests/7 [#q-aaaaaaaaaaaa]: %% Draft: Add the widget %% <!-- agent-doc:pr-title -->"
        ));
        assert!(comment_is_projected_note(
            "%% Draft: Add the widget %% &lt;!-- agent-doc:pr-title --&gt;"
        ));
        assert!(!comment_is_projected_note("📥 real work"));
        assert!(!comment_is_projected_note("~~real work~~"));
        assert!(!comment_is_projected_note("work then %%obsidian note%%"));
        assert!(!comment_is_projected_note("### real work"));
        assert_eq!(display_title("merged"), None);
        assert_eq!(display_title("parked"), None);
        assert_eq!(display_title("author: someone"), None);
        assert_eq!(display_title("a %% b"), None);
        assert_eq!(display_title("a <!-- b"), None);
        assert_eq!(display_title(""), None);
    }
}
