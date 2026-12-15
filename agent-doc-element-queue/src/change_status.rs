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
//! | [`ChangeStatus::ChangesRequested`] | `%% changes requested %%` | a reviewer requested changes |
//! | [`ChangeStatus::UnresolvedThreads`] | `%% unresolved threads %%` | review threads are still open |
//! | [`ChangeStatus::Approved`] | `%% approved %%` | approved, nothing unresolved |
//! | [`ChangeStatus::ReviewRequired`] | `%% review required %%` | a required review or approval is missing |
//! | [`ChangeStatus::Open`] | `%% open %%` | open, no review requirement or verdict |
//!
//! Precedence is the table order: the first status whose condition holds
//! wins. A terminal lifecycle beats every review state, a draft is not yet
//! asking for review, and anything left to address (requested changes, then
//! unresolved threads) beats an approval.

use serde::{Deserialize, Serialize};

/// The workflow status of one pull request or merge request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Merged,
    Closed,
    Draft,
    ChangesRequested,
    UnresolvedThreads,
    Approved,
    ReviewRequired,
    Open,
}

impl ChangeStatus {
    /// Every status, in precedence order.
    pub const ALL: [Self; 8] = [
        Self::Merged,
        Self::Closed,
        Self::Draft,
        Self::ChangesRequested,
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
    /// Head branch (`headRefName` / `source_branch`). Absent when the lookup
    /// did not report one. Not `Copy`: a branch name is owned text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

impl ChangeObservation {
    /// An observation that knows only the lifecycle.
    pub const fn lifecycle_only(lifecycle: ChangeLifecycle) -> Self {
        Self {
            lifecycle,
            draft: false,
            decision: None,
            unresolved_threads: false,
            branch: None,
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
            branch: None,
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
        assert_eq!(display_branch("feat: add thing"), None);
        assert_eq!(display_branch(""), None);
        assert!(!comment_is_branch_marker("%% author: someone %%"));
        assert!(!comment_is_branch_marker("%% parked %%"));
    }
}
